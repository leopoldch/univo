//! The pairs of texts that may reach an edit similarity, when the longer one
//! is too long for the keys of [`super::join`].
//!
//! Let `d` be the largest distance that the longer text, of `n` characters,
//! may have. Choose `d + 1` substrings of `q` characters in it, none
//! overlapping another: an edit changes at most one of them, so that one at
//! least is in the shorter text too, at a place shifted by at most `d` (the
//! chunks of Qin et al., SIGMOD 2011, which cut the text at multiples of
//! `q`). Any choice will do. The one here is the choice of the least total
//! frequency, the frequency of a substring being what the texts that hold it
//! read when they look it up.
//!
//! Every text then looks up all its own substrings of `q` characters among
//! those chosen in the texts as long as it, or longer. `q` is the length that
//! costs a sample of the texts the least, among those that leave room for
//! `d + 1` substrings in every text. A text with room for `d + 2` is filed
//! under as many, and then shares two with each of its matches.
//!
//! A pair met this way goes through the bound on its characters, then through
//! the distance itself, which gives up after a few characters on most
//! unrelated texts.

use std::ops::Range;
use std::sync::atomic::{AtomicUsize, Ordering};

use univo_core::{EditPattern, MAX_EDIT_CHARS, partition_fingerprint};

use super::join::{MULTIPLIER, counters, for_each_range, mix, plain};
use super::long::LongPairs;
use super::{Indexed, LexicalIndex, bag_distance, ceil_count, exact, indexed_text, most_edits};
use crate::store::RecordStore;

/// Lengths of the substrings tried: shorter ones are in most texts, and
/// longer ones are no rarer.
const LENGTHS: Range<usize> = 3..11;
/// Bits of the hash that counts substrings.
const COUNTED_BITS: u32 = 20;
/// Texts whose substrings are counted: at most this many, evenly spread.
const COUNTED: usize = 1 << 17;
/// As [`COUNTED`], and texts whose substrings are chosen, to compare lengths.
const COMPARED: usize = 1 << 14;
const CHOSEN: usize = 256;
/// Characters of a text above which a position does not fit its entry.
const MOST_CHARS: usize = 1 << 15;
/// Pairs with a text that long above which the index is searched instead.
const MOST_COMPARED: usize = 1 << 16;
/// Substrings a pair shares at least, in the texts with room to be filed
/// under as many more: few unrelated texts share a second one, while a third
/// is more to read.
const SHARED: usize = 2;
/// Texts that look up their substrings in one task.
const TASK: usize = 1_024;

/// The texts of an index by length, for one threshold.
struct Texts<'a> {
    index: &'a LexicalIndex,
    store: &'a RecordStore,
    threshold: f64,
    /// Characters and slot of each, shortest first.
    held: Vec<(u32, u32)>,
}

/// A substring chosen in a text: the place of the text in [`Texts::held`],
/// then 16 bits of its position and 16 of its hash.
type Entry = u64;

impl LongPairs {
    /// As [`Self::new`], for the edit similarity.
    pub(super) fn by_edits(
        (index, store, threshold): (&LexicalIndex, &RecordStore, f32),
        filed: &(dyn Fn(usize) -> bool + Sync),
        effort: usize,
    ) -> Option<Self> {
        let threshold = f64::from(threshold);
        let shortest = ceil_count(threshold * exact(MAX_EDIT_CHARS + 1) - 1e-3);
        let mut held: Vec<(u32, u32)> = index
            .outlines
            .iter()
            .zip(0u32..)
            .filter(|&(entry, slot)| {
                entry.trigrams > 0 && entry.chars as usize >= shortest && filed(slot as usize)
            })
            .map(|(entry, slot)| (entry.chars, slot))
            .collect();
        held.sort_unstable();
        let long = held.partition_point(|text| text.0 as usize <= MAX_EDIT_CHARS);
        if long == held.len() {
            return Some(Self::default());
        }
        if effort == 0 {
            return None;
        }
        // Texts too long for the entries are compared with every text that
        // is long enough to match them.
        let longest = held.partition_point(|text| (text.0 as usize) < MOST_CHARS);
        let near = ceil_count(threshold * exact(MOST_CHARS) - 1e-3);
        let near = held.partition_point(|text| (text.0 as usize) < near);
        if (held.len() - longest) * (held.len() - near) > MOST_COMPARED {
            return None;
        }
        let over = &held[near..];
        let texts = |held: &[(u32, u32)]| Texts {
            index,
            store,
            threshold,
            held: held.to_vec(),
        };
        let mut found = texts(over).longest_pairs(longest - near);
        let mut read = 0;
        if long < longest {
            let texts = texts(&held[..longest]);
            let length = texts.cheapest_length(long)?;
            let (pairs, entries) = texts.pairs(long, length)?;
            found.extend(pairs);
            read = entries;
        }
        let long_texts = &held[long..];
        Self::of(index.len(), &found, long_texts, read / long_texts.len())
    }
}

impl Texts<'_> {
    /// The hash of each substring of `length` characters of the text at
    /// `place`, in order.
    fn substrings(&self, place: usize, length: usize, hashes: &mut Vec<u64>) {
        hashes.clear();
        let record = self.store.record(self.held[place].1 as usize);
        let Some(Indexed { text, .. }) = indexed_text(record, self.index.field) else {
            return;
        };
        let seed = mix(partition_fingerprint(record));
        let power = (0..length).fold(1u64, |power, _| power.wrapping_mul(MULTIPLIER));
        let mut hash = 0u64;
        let mut first = text.chars();
        for (position, character) in text.chars().enumerate() {
            let code = |character: char| u64::from(u32::from(character)) + 1;
            hash = hash.wrapping_mul(MULTIPLIER).wrapping_add(code(character));
            if position >= length {
                let gone = first.next().map_or(0, code);
                hash = hash.wrapping_sub(gone.wrapping_mul(power));
            }
            if position + 1 >= length {
                hashes.push(mix(hash ^ seed).wrapping_mul(MULTIPLIER));
            }
        }
    }

    /// How often each substring occurs, by hash, in one text of `stride`.
    fn count(&self, length: usize, stride: usize) -> Vec<u32> {
        let counts = counters(1 << COUNTED_BITS);
        for_each_range(self.held.len().div_ceil(stride), &|range| {
            let mut hashes = Vec::new();
            for sample in range {
                self.substrings(sample * stride, length, &mut hashes);
                for &hash in &hashes {
                    counts[counted(hash)].fetch_add(1, Ordering::Relaxed);
                }
            }
        });
        plain(counts)
    }

    /// The length of substrings that a sample says reads the least, or `None`
    /// when some text has no room for enough of them.
    fn cheapest_length(&self, long: usize) -> Option<usize> {
        let room = |&(chars, _): &(u32, u32)| {
            let chars = chars as usize;
            chars / (most_edits(chars, self.threshold) + 1)
        };
        let largest = self.held[long..].iter().map(room).min()?;
        let lengths: Vec<usize> = LENGTHS.filter(|&length| length <= largest).collect();
        let stride = self.held.len().div_ceil(COMPARED);
        let step = (self.held.len() - long).div_ceil(CHOSEN);
        let cost = |&length: &usize| {
            let counts = self.count(length, stride);
            let costs = crate::in_parallel((self.held.len() - long).div_ceil(step), |sample| {
                let mut choice = Choice::default();
                self.choose(long + sample * step, length, &counts, &mut choice);
                let cost = |&position: &usize| u64::from(choice.costs[position]);
                choice.chosen.iter().map(cost).sum::<u64>()
            });
            costs.into_iter().sum::<u64>()
        };
        if lengths.len() < 2 {
            return lengths.first().copied();
        }
        // The longer the better, but for the room they leave to choose.
        lengths
            .iter()
            .min_by_key(|length| (cost(length), std::cmp::Reverse(**length)))
            .copied()
    }

    /// Substrings that a text of `chars` characters shares at least with its
    /// matches: those it is filed under beyond its largest distance.
    fn shared(&self, chars: usize, length: usize) -> usize {
        (chars / length)
            .saturating_sub(most_edits(chars, self.threshold))
            .clamp(1, SHARED)
    }

    /// Chooses the substrings the text at `place` is filed under.
    fn choose(&self, place: usize, length: usize, counts: &[u32], choice: &mut Choice) {
        self.substrings(place, length, &mut choice.hashes);
        choice.costs.clear();
        let costs = choice.hashes.iter().map(|&hash| counts[counted(hash)]);
        choice.costs.extend(costs);
        let chars = self.held[place].0 as usize;
        let wanted = most_edits(chars, self.threshold) + self.shared(chars, length);
        choice.cheapest(length, wanted);
    }

    /// The pairs of slots within the distance, each once, and the entries
    /// read to find them; `None` when they exceed what a `u32` counts.
    fn pairs(&self, long: usize, length: usize) -> Option<(Vec<(u32, u32)>, usize)> {
        let counts = self.count(length, self.held.len().div_ceil(COUNTED));
        let texts = self.held.len() - long;
        let filed: Vec<Vec<(u64, Entry)>> = crate::in_parallel(texts.div_ceil(TASK), |task| {
            let (mut choice, mut entries) = (Choice::default(), Vec::new());
            for place in long + task * TASK..(long + (task + 1) * TASK).min(self.held.len()) {
                self.choose(place, length, &counts, &mut choice);
                entries.extend(choice.chosen.iter().map(|&position| {
                    let hash = choice.hashes[position];
                    (hash, (place as u64) << 32 | entry_of(position, hash))
                }));
            }
            entries
        });
        drop(counts);
        let index = Entries::new(filed)?;

        let read = AtomicUsize::new(0);
        let found = crate::in_parallel(self.held.len().div_ceil(TASK), |task| {
            let (mut hashes, mut met, mut found) =
                (Vec::new(), Met::new(self.held.len()), Vec::new());
            let mut entries = 0;
            for place in task * TASK..((task + 1) * TASK).min(self.held.len()) {
                self.substrings(place, length, &mut hashes);
                entries += self.meet(place, (long, length), &hashes, &index, &mut met);
                self.verify(place, met.take(), &mut found);
            }
            read.fetch_add(entries, Ordering::Relaxed);
            found
        });
        Some((found.concat(), read.into_inner()))
    }

    /// The pairs of slots within the distance whose longer text is at `from`
    /// or after, each once, found by comparing them all.
    fn longest_pairs(&self, from: usize) -> Vec<(u32, u32)> {
        let partition =
            |place: usize| partition_fingerprint(self.store.record(self.held[place].1 as usize));
        let texts = if from == self.held.len() {
            0
        } else {
            self.held.len()
        };
        let found = crate::in_parallel(texts, |place| {
            let chars = f64::from(self.held[place].0);
            let others: Vec<u32> = (0u32..)
                .zip(&self.held)
                .skip(from.max(place + 1))
                .take_while(|(_, other)| f64::from(other.0) * self.threshold <= chars + 1e-3)
                .filter(|&(other, _)| partition(other as usize) == partition(place))
                .map(|(other, _)| other)
                .collect();
            let mut found = Vec::new();
            self.verify(place, &others, &mut found);
            found
        });
        found.concat()
    }

    /// Counts the substrings that the texts after `place` share with it, about
    /// where both have them. Returns the entries read.
    fn meet(
        &self,
        place: usize,
        (long, length): (usize, usize),
        hashes: &[u64],
        index: &Entries,
        met: &mut Met,
    ) -> usize {
        met.counted.clear();
        let chars = self.held[place].0 as usize;
        // The longest text that may match, and its distance.
        let longest = super::floor_count(exact(chars) / self.threshold + 1e-3);
        let most = most_edits(longest, self.threshold);
        let end = self.held.partition_point(|text| text.0 as usize <= longest);
        let from = ((place + 1).max(long) as u64) << 32;
        let to = (end as u64) << 32;
        let mut read = 0;
        for (position, &hash) in hashes.iter().enumerate() {
            let entries = index.bucket(hash);
            // Entries are by place: those of shorter texts are skipped.
            let skipped = if entries.len() > 16 {
                entries.partition_point(|&entry| entry < from)
            } else {
                0
            };
            for &entry in &entries[skipped..] {
                if entry >= to {
                    break;
                }
                read += 1;
                let shifted = (entry >> 16 & 0xFFFF) as usize;
                let before = shifted.abs_diff(position);
                if (entry ^ hash) & 0xFFFF != 0 || before > most || entry < from {
                    continue;
                }
                #[allow(clippy::cast_possible_truncation)] // The high half.
                let other = (entry >> 32) as u32;
                let longer = self.held[other as usize].0 as usize;
                // As many edits before the substring as it is shifted, and
                // after it as the ends then are, at least.
                let after = (longer + position).abs_diff(chars + shifted);
                if before + after <= most_edits(longer, self.threshold) {
                    met.count(other, self.shared(longer, length));
                }
            }
        }
        read
    }

    /// Keeps the pairs of the text at `place` and those met that are within
    /// the distance.
    fn verify(&self, place: usize, met: &[u32], found: &mut Vec<(u32, u32)>) {
        if met.is_empty() {
            return;
        }
        let text = |place: usize| {
            let (chars, slot) = self.held[place];
            indexed_text(self.store.record(slot as usize), self.index.field)
                .map(|found| (found.text, chars as usize, slot))
        };
        let Some((own, _, slot)) = text(place) else {
            return;
        };
        let characters = |slot: u32| self.index.outlines.characters(slot as usize);
        let mut pattern = None;
        for &other in met {
            let (chars, other_slot) = self.held[other as usize];
            let most = most_edits(chars as usize, self.threshold);
            let (left, right) = (characters(slot), characters(other_slot));
            if bag_distance(left, right) > most {
                continue;
            }
            let Some((other, chars, _)) = text(other as usize) else {
                continue;
            };
            let within = pattern
                .get_or_insert_with(|| EditPattern::new(own))
                .within(other, chars, most);
            if within.is_some() {
                found.push((slot, other_slot));
            }
        }
    }
}

/// Where a hash is counted.
fn counted(hash: u64) -> usize {
    high_bits(hash, 64 - COUNTED_BITS)
}

#[allow(clippy::cast_possible_truncation)] // At most 32 bits are left.
fn high_bits(hash: u64, shift: u32) -> usize {
    (hash >> shift) as usize
}

/// The low half of an [`Entry`]. Its bits of the hash are not those of its
/// bucket.
fn entry_of(position: usize, hash: u64) -> u64 {
    (position as u64) << 16 | (hash & 0xFFFF)
}

/// How many substrings one text shares with each of the others.
struct Met {
    counts: Vec<u8>,
    /// The places counted, and those counted often enough.
    counted: Vec<u32>,
    enough: Vec<u32>,
}

impl Met {
    fn new(texts: usize) -> Self {
        Self {
            counts: vec![0; texts],
            counted: Vec::new(),
            enough: Vec::new(),
        }
    }

    fn count(&mut self, place: u32, enough: usize) {
        let count = &mut self.counts[place as usize];
        if *count == 0 {
            self.counted.push(place);
        }
        *count = count.saturating_add(1);
        if usize::from(*count) == enough {
            self.enough.push(place);
        }
    }

    /// Those counted often enough, and forgets every count.
    fn take(&mut self) -> &[u32] {
        std::mem::swap(&mut self.counted, &mut self.enough);
        // Now the other way around: `enough` holds the places counted.
        for place in self.enough.drain(..) {
            self.counts[place as usize] = 0;
        }
        &self.counted
    }
}

/// The substrings of one text, and those chosen.
#[derive(Default)]
struct Choice {
    hashes: Vec<u64>,
    /// How often each occurs.
    costs: Vec<u32>,
    /// Positions, none within `length` of another.
    chosen: Vec<usize>,
    /// The best sum and number of substrings up to each position.
    best: Vec<(i64, u32)>,
}

impl Choice {
    /// Chooses `wanted` substrings that do not overlap, or as many as there
    /// are, for about the least sum of costs.
    ///
    /// A bonus for each one chosen turns the number wanted into a price: the
    /// more it is, the more are chosen, and for each bonus one pass gives the
    /// best sum. The bonus is searched among the powers of the fourth root of
    /// two.
    fn cheapest(&mut self, length: usize, wanted: usize) {
        let (mut low, mut high) = (0u32, 4 * 33);
        while low < high {
            let middle = u32::midpoint(low, high);
            if self.total(length, bonus(middle)) >= wanted {
                high = middle;
            } else {
                low = middle + 1;
            }
        }
        self.total(length, bonus(low));
        self.chosen.clear();
        let mut end = self.costs.len();
        while end > 0 {
            if self.best[end] == self.best[end - 1] {
                end -= 1;
            } else {
                self.chosen.push(end - 1);
                end = end.saturating_sub(length);
            }
        }
        if self.chosen.len() < wanted {
            // Costs beyond the largest bonus: any choice is complete.
            self.chosen = (0..self.costs.len()).step_by(length).collect();
        }
        // More than wanted: the most frequent ones are left out.
        if self.chosen.len() > wanted {
            let costs = self.chosen.iter();
            let mut costs: Vec<u64> = costs
                .map(|&at| u64::from(self.costs[at]) << 32 | at as u64)
                .collect();
            costs.sort_unstable();
            self.chosen.clear();
            let least = costs[..wanted].iter();
            #[allow(clippy::cast_possible_truncation)] // The low half.
            self.chosen.extend(least.map(|&cost| cost as u32 as usize));
        }
    }

    /// Fills `best` for a bonus, and returns how many are chosen.
    fn total(&mut self, length: usize, bonus: i64) -> usize {
        self.best.clear();
        self.best.push((0, 0));
        for (at, &cost) in self.costs.iter().enumerate() {
            let without = self.best[at];
            let before = self.best[(at + 1).saturating_sub(length)];
            let with = (before.0 + bonus - i64::from(cost), before.1 + 1);
            self.best.push(without.max(with));
        }
        self.best.last().map_or(0, |best| best.1 as usize)
    }
}

/// `2^(step / 4)`, at least `step`.
#[allow(clippy::cast_possible_truncation)] // At most 2^33.
fn bonus(step: u32) -> i64 {
    f64::from(step)
        .max(f64::from(step) / 4.0)
        .max((f64::from(step) / 4.0).exp2()) as i64
}

/// Entries by the bucket of their hash, by place in each.
struct Entries {
    /// Bits of the hash that are not the bucket.
    shift: u32,
    starts: Vec<u32>,
    held: Vec<Entry>,
}

impl Entries {
    fn new(filed: Vec<Vec<(u64, Entry)>>) -> Option<Self> {
        let total: usize = filed.iter().map(Vec::len).sum();
        u32::try_from(total).ok()?;
        let bits = total.max(2).next_power_of_two().ilog2();
        let shift = 64 - bits;
        // As in the join: `starts[b + 1]` moves from where bucket `b` starts
        // to where it ends. The tasks are in the order of the places.
        let mut starts = vec![0u32; (1 << bits) + 2];
        for &(hash, _) in filed.iter().flatten() {
            starts[high_bits(hash, shift) + 2] += 1;
        }
        let mut sum = 0;
        for start in &mut starts {
            sum += *start;
            *start = sum;
        }
        let mut held = vec![0; total];
        for (hash, entry) in filed.into_iter().flatten() {
            let place = &mut starts[high_bits(hash, shift) + 1];
            held[*place as usize] = entry;
            *place += 1;
        }
        starts.pop();
        Some(Self {
            shift,
            starts,
            held,
        })
    }

    fn bucket(&self, hash: u64) -> &[Entry] {
        let bucket = high_bits(hash, self.shift);
        &self.held[self.starts[bucket] as usize..self.starts[bucket + 1] as usize]
    }
}
