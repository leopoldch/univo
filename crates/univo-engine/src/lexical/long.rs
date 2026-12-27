//! The pairs of long texts that may reach a Jaccard index, found without
//! reading the postings of single trigrams, which most long texts share.
//!
//! Two sets of `a` and `b` trigrams whose Jaccard index reaches `t` share at
//! least `s = ⌈t / (1 + t)·(a + b)⌉` of them, so at most `d = a + b - 2s`
//! trigrams are in one only. Deal every trigram into `k` groups of `p`
//! parts, the same way for all records, with `k` the first number above
//! `d / (m + 1)`. One group then holds at most `m` of those trigrams, and all
//! its parts but `m` are the same on both sides: the pair shares the key of
//! one choice of `p - m` parts (`PartEnum`, Arasu et al., VLDB 2006). Such a
//! key stands for several trigrams at once, and few unrelated texts agree on
//! all of them.
//!
//! `d` grows with the sizes, so records are paired by classes of the larger
//! size. A part is kept as a 16-bit sum of its trigrams' hashes: equal parts
//! have equal sums, and a collision only adds a pair. The sums of all the
//! parts then reject most pairs that share a key by chance, as at most `d`
//! parts may differ. What remains goes through the scoring function.

use std::sync::atomic::{AtomicUsize, Ordering};

use univo_core::partition_fingerprint;

use super::join::{MULTIPLIER, RANKED_TRIGRAMS, by_range, frequency_slot, mix};
use super::{LexicalIndex, ceil_count, exact, floor_count, indexed_text};
use crate::store::RecordStore;

/// Parts of a group, and those of them that may differ. Each shape has more
/// keys than the one before, of more parts, which fewer texts share: worth
/// it for lower thresholds and more texts.
const SHAPES: [Shape; 4] = [
    Shape { parts: 5, apart: 2 },
    Shape { parts: 6, apart: 3 },
    Shape { parts: 8, apart: 4 },
    Shape {
        parts: 10,
        apart: 5,
    },
];
/// Cost of comparing two texts that share a key, which reads memory at
/// random; that of sorting a text under a key is 1.
const PAIR_COST: usize = 2;
/// Keys read to estimate what those of a shape cost.
const SAMPLED: usize = 8;
/// Pairs that share a key read at most, per long text, above one for each
/// record of the index: with more, the postings of rare trigrams read less.
const READ: usize = 4_096;
/// Pairs kept at most: per long text, and whatever their number.
const KEPT: usize = 64;
const KEPT_AT_LEAST: usize = 1 << 22;
/// Pairs a task reads before it tells the others.
const TOLD: usize = 1 << 16;

#[derive(Clone, Copy)]
struct Shape {
    parts: usize,
    apart: usize,
}

/// For each record, the others whose similarity with it may reach the
/// threshold, when the larger of the two is long: of more than
/// [`RANKED_TRIGRAMS`] by Jaccard index, or than the characters of one word
/// by edit distance ([`super::edits`]).
#[derive(Default)]
pub(super) struct LongPairs {
    /// Where the partners of each slot start, and the end of the last ones;
    /// empty without long texts.
    starts: Vec<u32>,
    partners: Vec<u32>,
    /// Pairs read per long text, on average.
    pub(super) read: usize,
}

impl LongPairs {
    /// The pairs of the records that `filed` keeps, or `None` when finding
    /// them would read or keep too many. `frequencies` counts trigrams by
    /// [`frequency_slot`], and `effort` scales the limits. Parallel inside a
    /// Rayon pool.
    pub(super) fn new(
        (index, store, threshold): (&LexicalIndex, &RecordStore, f32),
        filed: &(dyn Fn(usize) -> bool + Sync),
        frequencies: &[u32],
        effort: usize,
    ) -> Option<Self> {
        let threshold = f64::from(threshold);
        let smallest = ceil_count(threshold * exact(RANKED_TRIGRAMS + 1) - 1e-3);
        // Smallest texts first: each class is a range of them.
        let texts = by_range(index.len(), |slots| {
            let sized = slots.map(|slot| (index.outlines.entry(slot).trigrams, slot));
            // Slots are below 2^32: the index checked it.
            #[allow(clippy::cast_possible_truncation)]
            let texts: Vec<(u32, u32)> = sized
                .filter(|&(size, slot)| size as usize >= smallest && filed(slot))
                .map(|(size, slot)| (size, slot as u32))
                .collect();
            texts
        });
        let mut texts = texts.concat();
        texts.sort_unstable();
        let size = |place: usize| texts[place].0 as usize;
        let mut from = texts.partition_point(|text| text.0 as usize <= RANKED_TRIGRAMS);
        if from == texts.len() {
            return Some(Self::default());
        }
        let long = texts.len() - from;

        // Common trigrams first, dealt in turn: every part differs as often.
        let rarity = frequencies.iter().map(|&count| u32::MAX - count);
        let mut order: Vec<(u32, u32)> = rarity.zip(0..).collect();
        order.sort_unstable();
        let order: Vec<usize> = order.into_iter().map(|(_, slot)| slot as usize).collect();
        let read = Limit::new((index.len() + READ).saturating_mul(effort * texts.len()));
        let kept = Limit::new((KEPT * texts.len()).max(KEPT_AT_LEAST) * effort);

        let mut found: Vec<(u32, u32)> = Vec::new();
        while from < texts.len() {
            // Sizes up to an eighth above the first.
            let largest = size(from) + size(from) / 8;
            let to = texts.partition_point(|text| text.0 as usize <= largest);
            let least = ceil_count(threshold * exact(size(from)) - 1e-3);
            let first = texts.partition_point(|text| (text.0 as usize) < least);
            let class = Class::cheapest(
                (index, store, threshold),
                &texts[first..to],
                from - first,
                &order,
            );
            found.extend(class.pairs(&read, &kept)?);
            from = to;
        }

        let long_texts = &texts[texts.len() - long..];
        let read = read.spent.into_inner() * 2 / long;
        Self::of(index.len(), &found, long_texts, read)
    }

    /// The `found` pairs of slots, and each of the long texts, by size and
    /// slot, with itself.
    pub(super) fn of(
        slots: usize,
        found: &[(u32, u32)],
        long_texts: &[(u32, u32)],
        read: usize,
    ) -> Option<Self> {
        let mut starts = vec![0u32; slots + 2];
        let both = || {
            let own = long_texts.iter().map(|&(_, slot)| (slot, slot));
            found.iter().flat_map(|&(a, b)| [(a, b), (b, a)]).chain(own)
        };
        for (slot, _) in both() {
            starts[slot as usize + 2] += 1;
        }
        let mut total = 0u32;
        for start in &mut starts {
            total = total.checked_add(*start)?;
            *start = total;
        }
        let mut partners = vec![0u32; total as usize];
        for (slot, partner) in both() {
            let place = &mut starts[slot as usize + 1];
            partners[*place as usize] = partner;
            *place += 1;
        }
        starts.pop();
        Some(Self {
            starts,
            partners,
            read,
        })
    }

    /// The records to compare with the one at `slot`, itself included when
    /// its text is long, in no particular order.
    pub(super) fn partners(&self, slot: usize) -> &[u32] {
        match self.starts.get(slot..slot + 2) {
            Some(bounds) => &self.partners[bounds[0] as usize..bounds[1] as usize],
            None => &[],
        }
    }
}

/// The place of a text in its class, below the hash of its key.
#[allow(clippy::cast_possible_truncation)] // The low half.
fn place(key: u64) -> usize {
    key as u32 as usize
}

/// What `task` gives for each number below `count`, in order: in parallel
/// inside a Rayon pool.
fn in_parallel<T: Send>(count: usize, task: impl Fn(usize) -> T + Sync + Send) -> Vec<T> {
    use rayon::prelude::*;
    if rayon::current_thread_index().is_some() {
        (0..count).into_par_iter().map(task).collect()
    } else {
        (0..count).map(task).collect()
    }
}

/// Work shared by the tasks of a join, up to a limit.
struct Limit {
    spent: AtomicUsize,
    limit: usize,
}

impl Limit {
    fn new(limit: usize) -> Self {
        Self {
            spent: AtomicUsize::new(0),
            limit,
        }
    }

    /// Adds `amount`, or returns `None` beyond the limit.
    fn spend(&self, amount: usize) -> Option<()> {
        let before = self.spent.fetch_add(amount, Ordering::Relaxed);
        (before.saturating_add(amount) <= self.limit).then_some(())
    }
}

/// The texts whose pairs have their larger one among the last of them.
struct Class<'a> {
    /// Size and slot of each text, by size.
    texts: &'a [(u32, u32)],
    /// The first text that may be the larger of a pair.
    larger: usize,
    threshold: f64,
    shape: Shape,
    groups: usize,
    /// Parts of a group that a key stands for, one bit each.
    choices: Vec<u32>,
    /// The sums of the parts of each text, group by group.
    sums: Vec<u16>,
    partitions: Vec<u64>,
}

impl<'a> Class<'a> {
    /// The class with the shape that a few of its keys tell the fastest.
    fn cheapest(
        source: (&LexicalIndex, &RecordStore, f64),
        texts: &'a [(u32, u32)],
        larger: usize,
        order: &[usize],
    ) -> Self {
        let mut best = Self::new(source, texts, larger, order, SHAPES[0]);
        let mut cost = best.cost();
        for shape in &SHAPES[1..] {
            // The next ones have more keys, and at best no pair to compare.
            if cost.1 <= cost.0 {
                break;
            }
            let class = Self::new(source, texts, larger, order, *shape);
            let next = class.cost();
            if next.0 + next.1 >= cost.0 + cost.1 {
                break;
            }
            (best, cost) = (class, next);
        }
        best
    }

    /// What sorting the texts under every key costs, and an estimate of what
    /// comparing those that share one does.
    fn cost(&self) -> (usize, usize) {
        let sampled = self.groups.min(SAMPLED);
        let shared = |sample: usize| -> usize {
            let group = sample * self.groups / sampled;
            let choice = self.choices[sample * self.choices.len() / sampled];
            self.runs((group, choice))
                .chunk_by(|a, b| a >> 32 == b >> 32)
                .map(|run| {
                    let smaller = run.partition_point(|&key| place(key) < self.larger);
                    let pairs = |texts: usize| texts * texts.saturating_sub(1) / 2;
                    pairs(run.len()) - pairs(smaller)
                })
                .sum()
        };
        let shared: usize = in_parallel(sampled, shared).into_iter().sum();
        let keys = self.groups * self.choices.len();
        (
            self.texts.len() * keys,
            (PAIR_COST * shared).saturating_mul(keys) / sampled,
        )
    }

    fn new(
        (index, store, threshold): (&LexicalIndex, &RecordStore, f64),
        texts: &'a [(u32, u32)],
        larger: usize,
        order: &[usize],
        shape: Shape,
    ) -> Self {
        let largest = texts.last().map_or(0, |text| text.0 as usize);
        let groups = most_apart(2 * largest, threshold) / (shape.apart + 1) + 1;
        let parts = groups * shape.parts;
        // Dealt forwards, then backwards, for the parts to weigh the same;
        // part `i` is at place `i / groups` of group `i % groups`.
        let mut places = vec![0; order.len()];
        for (rank, &slot) in order.iter().enumerate() {
            let (round, turn) = (rank / parts, rank % parts);
            let part = if round % 2 == 0 {
                turn
            } else {
                parts - 1 - turn
            };
            places[slot] = part % groups * shape.parts + part / groups;
        }
        let mut sums = vec![0u16; texts.len() * parts];
        let mut partitions = vec![0; texts.len()];
        let fill = |((sums, partition), &(_, slot)): ((&mut [u16], &mut u64), &(u32, u32))| {
            let record = &store.records()[slot as usize];
            *partition = partition_fingerprint(record);
            let Some(indexed) = indexed_text(record, index.field) else {
                return;
            };
            for trigram in indexed.trigrams().iter() {
                let sum = &mut sums[places[frequency_slot(trigram)]];
                // The high bits of the product, 16 of them.
                #[allow(clippy::cast_possible_truncation)]
                let hash = (mix(trigram).wrapping_mul(MULTIPLIER) >> 48) as u16;
                *sum = sum.wrapping_add(hash);
            }
        };
        if rayon::current_thread_index().is_some() {
            use rayon::prelude::*;
            sums.par_chunks_mut(parts)
                .zip(&mut partitions)
                .zip(texts)
                .for_each(fill);
        } else {
            sums.chunks_mut(parts)
                .zip(&mut partitions)
                .zip(texts)
                .for_each(fill);
        }
        Self {
            texts,
            larger,
            threshold,
            shape,
            groups,
            choices: (0..1u32 << shape.parts)
                .filter(|choice| choice.count_ones() as usize == shape.parts - shape.apart)
                .collect(),
            sums,
            partitions,
        }
    }

    /// The slots of the pairs that may reach the threshold, each once;
    /// `None` beyond the limits.
    fn pairs(&self, read: &Limit, kept: &Limit) -> Option<Vec<(u32, u32)>> {
        let choices = self.choices.len();
        let found: Option<Vec<_>> = in_parallel(self.groups * choices, |key| {
            self.sharing((key / choices, self.choices[key % choices]), read, kept)
        })
        .into_iter()
        .collect();
        Some(found?.concat())
    }

    /// The texts by the hash of their key for one choice of the parts of a
    /// group, above their place: in order.
    fn runs(&self, (group, choice): (usize, u32)) -> Vec<u64> {
        let mut keys: Vec<u64> = (0u32..)
            .zip(&self.partitions)
            .map(|(place, &partition)| {
                let sums = self.group(place as usize, group);
                let hash = sums
                    .iter()
                    .enumerate()
                    .filter(|(part, _)| choice >> part & 1 == 1)
                    .fold(partition, |hash, (_, &sum)| {
                        mix(hash.wrapping_add(u64::from(sum)))
                    });
                hash.wrapping_mul(MULTIPLIER) >> 32 << 32 | u64::from(place)
            })
            .collect();
        keys.sort_unstable();
        keys
    }

    /// The pairs that share a key, but for those that another one finds.
    fn sharing(&self, key: (usize, u32), read: &Limit, kept: &Limit) -> Option<Vec<(u32, u32)>> {
        // Another task may have stopped.
        read.spend(0)?;
        let keys = self.runs(key);
        let (mut found, mut told, mut pairs) = (Vec::new(), 0, 0);
        for run in keys.chunk_by(|a, b| a >> 32 == b >> 32) {
            let larger = run.partition_point(|&key| place(key) < self.larger);
            for (at, &right) in run.iter().enumerate().skip(larger) {
                pairs += at;
                if pairs >= TOLD {
                    read.spend(std::mem::take(&mut pairs))?;
                    kept.spend(found.len() - told)?;
                    told = found.len();
                }
                for &left in &run[..at] {
                    let (left, right) = (place(left), place(right));
                    if self.may_reach(left, right, key) {
                        found.push((self.texts[left].1, self.texts[right].1));
                    }
                }
            }
        }
        read.spend(pairs)?;
        kept.spend(found.len() - told)?;
        Some(found)
    }

    fn group(&self, place: usize, group: usize) -> &[u16] {
        let start = (place * self.groups + group) * self.shape.parts;
        &self.sums[start..start + self.shape.parts]
    }

    /// Whether the texts at two places, the smaller first, may reach the
    /// threshold, and this group and choice are the first that say so.
    fn may_reach(&self, left: usize, right: usize, (group, choice): (usize, u32)) -> bool {
        // One bit for each part of a group that is the same.
        let same = |group: usize| {
            let pairs = self.group(left, group).iter().zip(self.group(right, group));
            pairs.enumerate().fold(0u32, |same, (part, (a, b))| {
                same | u32::from(a == b) << part
            })
        };
        // The first choice is that of the first parts that are the same.
        if same(group) & (u32::MAX >> choice.leading_zeros()) != choice {
            return false;
        }
        let (a, b) = (self.texts[left].0 as usize, self.texts[right].0 as usize);
        if exact(a) < self.threshold * exact(b) - 1e-3 {
            return false;
        }
        let Shape { parts, apart } = self.shape;
        let all = self.groups * parts;
        let row = |place: usize| &self.sums[place * all..(place + 1) * all];
        // Counted in 16 bits, several parts at once; beyond them, a smaller
        // count only lets the pair through.
        let different = row(left)
            .iter()
            .zip(row(right))
            .fold(0u16, |count, (a, b)| count.wrapping_add(u16::from(a != b)));
        usize::from(different) <= most_apart(a + b, self.threshold)
            && (0..group).all(|group| parts - (same(group).count_ones() as usize) > apart)
    }
}

/// Trigrams that only one of two sets of `sizes` trigrams in all has, at
/// most, when their Jaccard index reaches `threshold`; never less for larger
/// sets.
fn most_apart(sizes: usize, threshold: f64) -> usize {
    // `sizes - 2s` for `s ≥ t / (1 + t)·sizes`, widened against rounding.
    floor_count(exact(sizes) * ((1.0 - threshold) / (1.0 + threshold) + 1e-6) + 1e-3)
}
