//! The lexical candidates of an all-pairs report, from an index built for
//! its threshold.
//!
//! A search reads the postings of a few trigrams of the query, which hold
//! every record with one of them: a constant share of the partition. When
//! every record is a query, both sides of a pair are known in advance, and
//! each can be filed under the few keys that a match must share with it:
//!
//! - **Edit similarity.** Let `d` be the largest edit distance that two
//!   texts of `m` and `n` characters may have. The text of `n` characters is
//!   filed under its `d + 1` disjoint segments, each with `n`, `d` and its
//!   rank. The edits before, in and after each segment add up to at most
//!   `d`, so one segment `i` is intact with exactly `i` edits before it and
//!   at most `d - i` after it: take the first `i` for which segments `0..=i`
//!   hold at most `i` edits. It then appears in the other text shifted by at
//!   most `i` positions, and by at most `d - i` from the end. Those few
//!   substrings are looked up (the segments and the multi-match-aware
//!   selection of Pass-Join, Li et al., VLDB 2011).
//! - **Edit similarity of short texts.** Segments of one or two characters
//!   say little. Two texts of `m ≤ n` characters at a distance of at most
//!   `d` hold a common subsequence of at least `n - d` characters: `s`
//!   substitutions, `x` characters only in the longer text and `y` only in
//!   the shorter one leave `n - s - x`, with `s + x + y ≤ d`. Removing more
//!   of the characters in common leaves one of exactly `n - d`. The longer
//!   text without `d` of its characters, and the shorter one without
//!   `d - (n - m)`, then give a same text for some choice of them: each text
//!   is filed under all it gives, in either role (the deletion neighborhoods
//!   of Bocek et al., Fast Similarity Search in Large Dictionaries, 2007, at
//!   one length).
//! - **Jaccard index.** Sort trigrams by any order common to all records.
//!   Two sets that share at least `⌈t·|A|⌉` trigrams of `A` and `⌈t·|B|⌉` of
//!   `B` share one among the first `|A| - ⌈t·|A|⌉ + 1` of `A` and the first
//!   `|B| - ⌈t·|B|⌉ + 1` of `B` (prefix filtering, Chaudhuri et al., ICDE
//!   2006). The rarest come first, so that few records share a key. When
//!   both sizes are known, the pair shares at least
//!   `s = ⌈t / (1 + t)·(|A| + |B|)⌉` trigrams, and `|A| - s + 1` and
//!   `|B| - s + 1` are enough: a small set is filed with its size and the
//!   rank of the trigram, for the ranks its partner's size excludes not to
//!   be read.
//!
//! Texts of more than [`RANKED_TRIGRAMS`] trigrams share many of them with
//! most others, rare ones included: their pairs are found beforehand, by keys
//! of several trigrams each ([`super::long`]), and they have no Jaccard key.
//! Only when that would take too much work are they filed under their rare
//! trigrams, with their class of sizes.
//!
//! Keys are hashed into buckets of slots. A collision only adds a
//! candidate, and every candidate goes through the bounds and the scoring
//! function as in a search: the matches are the same.

use std::ops::Range;
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
use std::sync::{Mutex, PoisonError};

use univo_core::{MAX_EDIT_CHARS, RecordView, partition_fingerprint};
use univo_simd::{Near, Tagged, exclusive_bits, keep_near, read_ahead};

use super::long::LongPairs;
use super::{
    BATCH, BUCKETS, Compared, Entry, Indexed, LexicalIndex, LexicalMatch, LexicalSearch, Rule,
    SizeFilter, Sketch, Summary, ceil_count, edit_bands, exact, indexed_text, ratio,
};
use crate::store::RecordStore;

/// Lowest threshold the join serves: below it, texts are cut into segments
/// of one or two characters, which too many records share. A little under
/// 0.6, which the lanes of a search lower against rounding.
const MIN_THRESHOLD: f32 = 0.599;

/// Largest trigram set a query may have when long texts are not paired: with
/// more, a record is found under many keys, and the index, which skips the
/// records already read, is faster.
pub(super) const MAX_TRIGRAMS: usize = 160;

/// Slots remembered at most by a search, a power of two: 64 KB.
const MOST_MET: usize = 1 << 14;
/// Shortened texts one text is filed under at most for a length of the other.
const MOST_SHORTENED: usize = 128;
/// Entries of segments a search must be spared for each of them.
const SHORTENED_COST: usize = 32;
/// Texts of each length whose segments are compared to choose.
const SAMPLED: usize = 1_024;
/// Records counted or filed by one task.
const TASK_RECORDS: usize = 2_048;
/// Those of a range of [`by_range`].
const RANGE: usize = TASK_RECORDS * 16;
/// Entries that a join of all the records files at once: so many for each
/// record, between these bounds.
const FILED_EACH: usize = 3;
const FILED_AT_LEAST: usize = 1 << 21;
const FILED: usize = 1 << 23;
/// Pairs that the searches done ahead keep, for each record. The matches of a
/// text that thousands of records share grow with their square: beyond, each
/// search is done when it is asked for.
const FOUND_EACH: usize = 8;
/// Largest edit distance for which texts are filed under two segments.
const MOST_COUPLED: usize = 8;
/// Records, and similarity, from which it is worth asking whether they are:
/// below, even two parts at once are common.
const COUPLED_FROM: usize = 1 << 16;
const COUPLED_AT: f32 = 0.69;
/// Entries that a search must be spared for each key made of two, then when
/// each entry is rejected in the list itself.
const COUPLE_COST: usize = 8;
const TAGGED_COUPLE_COST: usize = 20;
/// Largest trigram set filed with its size and ranks: the keys to look up
/// grow with the cube of the size.
pub(super) const RANKED_TRIGRAMS: usize = 48;
/// Bits of the hash that counts trigrams.
const FREQUENCY_BITS: u32 = 16;
pub(super) const MULTIPLIER: u64 = 0x9E37_79B9_7F4A_7C15;

/// The active records of a [`LexicalIndex`] by the keys their matches at one
/// threshold share.
pub(crate) struct LexicalJoin {
    threshold: f32,
    rule: Rule,
    /// Largest edit distance of two texts, by the length of the longer one.
    distances: [usize; MAX_EDIT_CHARS + 1],
    /// Lengths a text of each length can match by edit similarity.
    lengths: Vec<Range<usize>>,
    /// Bit `d` is set when a text of this length is filed for distance `d`.
    filed: [u64; MAX_EDIT_CHARS + 1],
    /// Whether pairs whose longer text has this length are found by what is
    /// left of both without a few characters, not by segments.
    shortened: [bool; MAX_EDIT_CHARS + 1],
    /// Bit `d` is set when a text of this length is filed for distance `d`
    /// under two segments at once.
    coupled: [u64; MAX_EDIT_CHARS + 1],
    /// Whether a set of this many trigrams is filed under two at once.
    paired: [bool; RANKED_TRIGRAMS + 1],
    /// Occurrences of each trigram, by hash: the order of the prefixes.
    frequencies: Vec<u32>,
    limits: Limits,
    /// Whether each pair is found from one of its texts only, whatever their
    /// slots: the larger of two sets, the shorter of two texts a few edits
    /// apart, or the first of two of a size. Half of the keys are then looked up,
    /// and fewer are filed.
    one_way: bool,
    /// Where each bucket starts in `slots`, and the end of the last one.
    starts: Vec<u32>,
    slots: Vec<u32>,
    /// The slots instead, each with its [`Tags`], when the keys are filed part
    /// after part: most of what a search reads is then rejected in place.
    tagged: Vec<Tagged>,
    /// The pairs of long texts, by Jaccard index or by edit distance, which
    /// have no key then; `None` when they would be too many, or left to the
    /// index.
    long: Option<LongPairs>,
    /// The group of each slot, when only records of one are paired.
    groups: Vec<u32>,
    /// The part of the keys that is filed, and that of each key.
    part: usize,
    parts: Parts,
    /// What every search finds, when the keys are filed part after part.
    ahead: Option<Ahead>,
}

/// The matches of every record of a report, searched for ahead: the keys of
/// a large join are then filed one part at a time, in a table that stays small.
struct Ahead {
    /// By [`TASK_RECORDS`] slots.
    tasks: Vec<Matches>,
    /// Where the second of two linked sources starts.
    second: Option<usize>,
}

/// The matches of consecutive slots.
#[derive(Default)]
struct Matches {
    /// Where those of each slot end in `slots`.
    ends: Vec<u32>,
    slots: Vec<u32>,
    /// The entries read for each; [`LEFT`] when the index is to serve it.
    read: Vec<u32>,
}

const LEFT: u32 = u32::MAX;

/// The parts of the keys of a join, when they are filed one after the other:
/// all those of a size, or of a length and a distance, are in one, so that a
/// search passes over the others at once. No other key is, but in the first.
#[derive(Default)]
struct Parts {
    /// By trigrams of the text filed.
    sizes: Vec<usize>,
    /// By characters of the text filed, then by distance.
    lengths: Vec<Vec<usize>>,
    /// Entries of each part, estimated.
    entries: Vec<usize>,
}

impl Parts {
    /// The parts of at most about `most` of the `entries` of `join`, unless a
    /// size or a length alone has more.
    fn new(join: &LexicalJoin, index: &LexicalIndex, filed: &Filed<'_>, most: usize) -> Self {
        let counts = by_range(filed.places(), |places| {
            let mut counts = [[0usize; MAX_EDIT_CHARS + 1]; 2];
            for slot in places.filter_map(|place| filed.at(place)) {
                let entry = index.outlines.entry(slot);
                for (counts, size) in counts.iter_mut().zip([entry.trigrams, entry.chars]) {
                    if let Some(count) = counts.get_mut(size as usize) {
                        *count += 1;
                    }
                }
            }
            counts
        });
        let count = |of: usize, size: usize| counts.iter().map(|counts| counts[of][size]).sum();
        let mut parts = Self {
            entries: vec![0],
            ..Self::default()
        };
        let mut put = |entries: usize| {
            let last = parts.entries.len() - 1;
            if parts.entries[last] > 0 && parts.entries[last] + entries > most {
                parts.entries.push(entries);
            } else {
                parts.entries[last] += entries;
            }
            parts.entries.len() - 1
        };
        let sizes = (0..=RANKED_TRIGRAMS).map(|size| {
            let texts: usize = count(0, size);
            put(texts * join.ranked_keys(size))
        });
        parts.sizes = sizes.collect();
        let lengths = (0..=MAX_EDIT_CHARS).map(|chars| {
            let texts: usize = count(1, chars);
            let filed = |distance| join.filed[chars] >> distance & 1 == 1;
            (0..=MAX_EDIT_CHARS.min(63))
                .map(|distance| {
                    if filed(distance) {
                        put(texts * join.segment_keys(chars, distance))
                    } else {
                        0
                    }
                })
                .collect()
        });
        parts.lengths = lengths.collect();
        parts
    }
}

impl Matches {
    fn of(&self, place: usize) -> &[u32] {
        let start = place.checked_sub(1).map_or(0, |before| self.ends[before]);
        &self.slots[start as usize..self.ends[place] as usize]
    }
}

/// The pairs that the searches of a join find, in any order.
struct Pairs {
    /// By [`TASK_RECORDS`] slots: the place of the first record among them,
    /// then the slot of the other.
    tasks: Vec<Mutex<Vec<(u32, u32)>>>,
    /// What [`Matches`] says of each slot.
    read: Vec<AtomicU32>,
    /// How many were added, by whole searches.
    count: AtomicUsize,
}

impl Pairs {
    fn new(slots: usize) -> Self {
        let tasks = std::iter::repeat_with(Mutex::default);
        Self {
            tasks: tasks.take(slots.div_ceil(TASK_RECORDS)).collect(),
            read: counters(slots),
            count: AtomicUsize::new(0),
        }
    }

    /// Whether too many were found: some of them are then missing.
    fn is_full(&self) -> bool {
        self.count.load(Ordering::Relaxed) > self.read.len() * FOUND_EACH
    }

    #[allow(clippy::cast_possible_truncation)] // Slots.
    fn add(&self, first: usize, second: usize) {
        let task = &self.tasks[first / TASK_RECORDS];
        let mut pairs = task.lock().unwrap_or_else(PoisonError::into_inner);
        pairs.push(((first % TASK_RECORDS) as u32, second as u32));
    }

    fn by_slot(self) -> Vec<Matches> {
        crate::in_parallel(self.tasks.len(), |task| {
            let mut pairs = self.tasks[task].lock();
            let pairs = pairs.as_deref_mut().map(std::mem::take);
            let mut pairs = pairs.unwrap_or_default();
            pairs.sort_unstable();
            pairs.dedup();
            let first = task * TASK_RECORDS;
            let read = &self.read[first..(first + TASK_RECORDS).min(self.read.len())];
            // Far below 2^32 in a task.
            #[allow(clippy::cast_possible_truncation)]
            let end = |place| pairs.partition_point(|&(first, _)| first <= place) as u32;
            Matches {
                ends: (0..).zip(read).map(|(place, _)| end(place)).collect(),
                slots: pairs.iter().map(|&(_, second)| second).collect(),
                read: read
                    .iter()
                    .map(|read| read.load(Ordering::Relaxed))
                    .collect(),
            }
        })
    }
}

/// The slots a join is built from, in order.
struct Filed<'a> {
    keeps: &'a (dyn Fn(usize) -> bool + Sync),
    /// Those `keeps` is asked of, when they are not `picked`.
    slots: Range<usize>,
    picked: Option<&'a [u32]>,
}

/// The keys that a few queries look up, by hash: a join that serves no other
/// query leaves out the entries under the rest. Some of them may be kept,
/// none that is looked up is left out.
struct Asked {
    bits: Vec<u32>,
    mask: usize,
}

impl Asked {
    /// The keys `join` looks up for `queries`, in twice as many bits as it
    /// would file `entries`.
    fn new(
        join: &LexicalJoin,
        (index, store): (&LexicalIndex, &RecordStore),
        queries: &[u32],
        entries: usize,
    ) -> Self {
        let words = (entries / 16).max(1).next_power_of_two();
        let mask = words * 32 - 1;
        let bits = counters(words);
        let size = queries.len().div_ceil(TASK_RECORDS / 32);
        crate::in_parallel(size, |part| {
            let first = part * (TASK_RECORDS / 32);
            let last = (first + TASK_RECORDS / 32).min(queries.len());
            for &slot in &queries[first..last] {
                let query = store.record(slot as usize);
                let Some(indexed) = indexed_text(query, index.field) else {
                    continue;
                };
                let entry = index.outlines.entry(slot as usize);
                let (chars, own) = (entry.chars as usize, entry.trigrams as usize);
                let sizes = SizeFilter::new(chars, own, join.threshold, join.rule);
                let partition = partition_fingerprint(query);
                join.for_each_probe(partition, (indexed, own), &sizes, &mut |key, _| {
                    let at = bucket(key, mask);
                    let (word, bit) = (&bits[at / 32], 1 << (at % 32));
                    if word.load(Ordering::Relaxed) & bit == 0 {
                        word.fetch_or(bit, Ordering::Relaxed);
                    }
                });
            }
        });
        Self {
            bits: plain(bits),
            mask,
        }
    }

    fn holds(&self, key: u64) -> bool {
        let at = bucket(key, self.mask);
        self.bits[at / 32] & 1 << (at % 32) != 0
    }

    /// Keys told apart.
    fn len(&self) -> usize {
        let ones = self.bits.iter().map(|word| word.count_ones() as usize);
        ones.sum()
    }
}

/// The slots below `len` that `filed` keeps, when they are few: a join of the
/// distinct values of a field, or of a sample of them, then does not ask it of
/// every record at each step.
fn pick(len: usize, filed: &(dyn Fn(usize) -> bool + Sync)) -> Option<Vec<u32>> {
    let parts = by_range(len, |slots| {
        // Slots are below 2^32: the index checked it.
        #[allow(clippy::cast_possible_truncation)]
        let kept: Vec<u32> = slots
            .filter(|&slot| filed(slot))
            .map(|slot| slot as u32)
            .collect();
        kept
    });
    let kept: usize = parts.iter().map(Vec::len).sum();
    (kept <= len / 2).then(|| parts.concat())
}

/// What `make` gives for ranges that cover `0..len`, in order: in parallel
/// inside a Rayon pool.
pub(super) fn by_range<T: Send>(
    len: usize,
    make: impl Fn(Range<usize>) -> T + Sync + Send,
) -> Vec<T> {
    crate::in_parallel(len.div_ceil(RANGE), |part| {
        make(part * RANGE..((part + 1) * RANGE).min(len))
    })
}

/// About `most` of the slots of each class, below `classes`, and how many are
/// in each.
fn sample(
    filed: &Filed<'_>,
    classes: usize,
    most: usize,
    class: &(dyn Fn(usize) -> Option<usize> + Sync),
) -> (Vec<(usize, usize)>, Vec<usize>) {
    let of = |places: Range<usize>| {
        let slots = places.filter_map(|place| filed.at(place));
        slots.filter_map(|slot| Some((slot, class(slot)?)))
    };
    let counts = by_range(filed.places(), |places| {
        let mut held = vec![0usize; classes];
        of(places).for_each(|(_, class)| held[class] += 1);
        held
    });
    // Those of each class before each range, then in all.
    let mut before = vec![vec![0usize; classes]];
    for counts in counts {
        let sums = before[before.len() - 1].iter().zip(counts);
        let sums = sums.map(|(before, count)| before + count).collect();
        before.push(sums);
    }
    let held = before[before.len() - 1].clone();
    let sampled = by_range(filed.places(), |places| {
        let mut met = before[places.start / RANGE].clone();
        let mut sampled = Vec::new();
        for (slot, class) in of(places) {
            if met[class].is_multiple_of(held[class].div_ceil(most)) {
                sampled.push((slot, class));
            }
            met[class] += 1;
        }
        sampled
    });
    (sampled.concat(), held)
}

/// Sorts each of the buckets that start at `starts` in `entries`, if any.
fn sort_each<T: Ord + Send>(starts: &[u32], entries: &mut [T]) {
    use rayon::prelude::*;
    let mut tasks = Vec::new();
    let mut rest = entries;
    let buckets = if rest.is_empty() { 0 } else { starts.len() - 1 };
    for first in (0..buckets).step_by(TASK_RECORDS) {
        let last = (first + TASK_RECORDS).min(buckets);
        let starts = &starts[first..=last];
        let (task, after) = rest.split_at_mut((starts[starts.len() - 1] - starts[0]) as usize);
        rest = after;
        tasks.push((starts, task));
    }
    tasks.into_par_iter().for_each(|(starts, mut entries)| {
        for bounds in starts.windows(2) {
            let (bucket, after) = entries.split_at_mut((bounds[1] - bounds[0]) as usize);
            bucket.sort_unstable();
            entries = after;
        }
    });
}

fn by_class(sampled: Vec<(usize, usize)>, classes: usize) -> Vec<Vec<usize>> {
    let mut slots = vec![Vec::new(); classes];
    for (slot, class) in sampled {
        slots[class].push(slot);
    }
    slots
}

/// Entries that a search reads on average among `held` texts, from the keys of
/// `sampled` of them, by rank: each is looked up `times` its rank says.
fn read_each(
    mut keys: Vec<(usize, u64)>,
    times: &dyn Fn(usize) -> usize,
    sampled: usize,
    held: usize,
) -> usize {
    keys.sort_unstable();
    let same = keys.chunk_by(|a, b| a == b);
    let shared: usize = same
        .map(|same| same.len() * (same.len() - 1) * times(same[0].0))
        .sum();
    let read = shared as u128 * held as u128 / (sampled * (sampled - 1)).max(1) as u128;
    usize::try_from(read).unwrap_or(usize::MAX)
}

impl<'a> Filed<'a> {
    /// Those from the slot `first` on.
    fn from(&self, first: usize) -> Filed<'a> {
        let before = |slots: &[u32]| slots.partition_point(|&slot| (slot as usize) < first);
        Filed {
            keeps: self.keeps,
            slots: first..self.slots.end,
            picked: self.picked.map(|slots| &slots[before(slots)..]),
        }
    }

    /// Places that [`Self::at`] may be asked for.
    fn places(&self) -> usize {
        self.picked.map_or(self.slots.len(), <[u32]>::len)
    }

    /// The slot at `place`, if it is one of them.
    fn at(&self, place: usize) -> Option<usize> {
        match self.picked {
            Some(slots) => Some(slots[place] as usize),
            None => Some(self.slots.start + place).filter(|&slot| (self.keeps)(slot)),
        }
    }
}

impl LexicalJoin {
    /// The join of the active records of `index` at `threshold`, those of the
    /// second of two linked sources for searches from the first, built in
    /// parallel inside a Rayon pool; `None` when the lists of the index
    /// serve the report better, or the entries exceed what a `u32` counts.
    pub(crate) fn new(index: &LexicalIndex, store: &RecordStore, threshold: f32) -> Option<Self> {
        if !(MIN_THRESHOLD..=1.0).contains(&threshold) {
            return None;
        }
        let from = store.second().unwrap_or(0);
        let active = |slot: usize| store.is_active(slot);
        let all = (Vec::new(), from, None);
        let every = (index, store, threshold);
        let most = (FILED_EACH * store.len()).clamp(FILED_AT_LEAST, FILED);
        Self::build_ahead(every, (&active, 1), 1, all, most)
    }

    /// [`Self::new`] over the records of `index` that `filed` keeps, all of
    /// them active: a search then finds no other record. Each stands for
    /// `share` of them, more than one in a sample, which then has the keys of
    /// the join of all.
    pub(crate) fn among(
        index: &LexicalIndex,
        store: &RecordStore,
        threshold: f32,
        filed: &(dyn Fn(usize) -> bool + Sync),
        share: usize,
    ) -> Option<Self> {
        if !(MIN_THRESHOLD..=1.0).contains(&threshold) {
            return None;
        }
        Self::build(index, store, threshold, (filed, share), 1)
    }

    /// [`Self::among`] for searches by `queries` only, slots that `filed` need
    /// not keep: a search for another record may miss what it matches.
    pub(crate) fn asked_by(
        index: &LexicalIndex,
        store: &RecordStore,
        threshold: f32,
        filed: &(dyn Fn(usize) -> bool + Sync),
        queries: &[u32],
    ) -> Option<Self> {
        if !(MIN_THRESHOLD..=1.0).contains(&threshold) {
            return None;
        }
        let asked = (Vec::new(), 0, Some(queries));
        Self::build_within(index, store, threshold, (filed, 1), 1, asked)
    }

    /// [`Self::among`] by group, that of each slot being in `groups`: a search
    /// asks for the records of one ([`Self::candidates_within`]). `None` with a
    /// text too long for keys of its own.
    pub(crate) fn within(
        index: &LexicalIndex,
        store: &RecordStore,
        threshold: f32,
        filed: &(dyn Fn(usize) -> bool + Sync),
        groups: Vec<u32>,
    ) -> Option<Self> {
        let long = |entry: &Entry| match index.rule {
            Rule::Larger => entry.trigrams as usize > RANKED_TRIGRAMS,
            Rule::Edit => entry.chars as usize > MAX_EDIT_CHARS,
        };
        if !(MIN_THRESHOLD..=1.0).contains(&threshold) || index.outlines.entries.iter().any(long) {
            return None;
        }
        Self::build_within(index, store, threshold, (filed, 1), 0, (groups, 0, None))
    }

    /// `effort` scales the work that pairing long texts may take: none in
    /// tests of what replaces it.
    fn build(
        index: &LexicalIndex,
        store: &RecordStore,
        threshold: f32,
        filed: (&(dyn Fn(usize) -> bool + Sync), usize),
        effort: usize,
    ) -> Option<Self> {
        Self::build_within(
            index,
            store,
            threshold,
            filed,
            effort,
            (Vec::new(), 0, None),
        )
    }

    /// [`Self::build`] by group, if there are any. Records before the slot
    /// `from` are only searched for: they have no key of their own. With
    /// `queries`, only what those look up is filed.
    #[allow(clippy::too_many_lines)] // One step after the other.
    fn build_within(
        index: &LexicalIndex,
        store: &RecordStore,
        threshold: f32,
        (filed, share): (&(dyn Fn(usize) -> bool + Sync), usize),
        effort: usize,
        filed_for: (Vec<u32>, usize, Option<&[u32]>),
    ) -> Option<Self> {
        let source = (index, store, threshold);
        Self::build_ahead(source, (filed, share), effort, filed_for, usize::MAX)
    }

    /// [`Self::build_within`], with the searches of every record done ahead
    /// when more than `most` entries are to be filed: a report asks for the
    /// later ones only ([`RecordStore::partners_from`]). Not when they find more
    /// than [`FOUND_EACH`] pairs for each record.
    #[allow(clippy::too_many_lines)] // One step after the other.
    fn build_ahead(
        (index, store, threshold): (&LexicalIndex, &RecordStore, f32),
        (filed, share): (&(dyn Fn(usize) -> bool + Sync), usize),
        effort: usize,
        (groups, from, queries): (Vec<u32>, usize, Option<&[u32]>),
        most: usize,
    ) -> Option<Self> {
        let slots = store.len();
        let picked = pick(slots, filed);
        let picked = picked.as_deref();
        let every = Filed {
            keeps: filed,
            slots: 0..slots,
            picked,
        };
        let keyed = every.from(from);
        let mut join = Self {
            threshold,
            rule: index.rule,
            distances: [0; MAX_EDIT_CHARS + 1],
            lengths: vec![0..0; MAX_EDIT_CHARS + 1],
            filed: [0; MAX_EDIT_CHARS + 1],
            shortened: [false; MAX_EDIT_CHARS + 1],
            coupled: [0; MAX_EDIT_CHARS + 1],
            paired: [false; RANKED_TRIGRAMS + 1],
            frequencies: Vec::new(),
            limits: Limits::new(threshold, index.rule),
            one_way: false,
            starts: Vec::new(),
            slots: Vec::new(),
            tagged: Vec::new(),
            long: None,
            groups,
            part: 0,
            parts: Parts::default(),
            ahead: None,
        };
        for chars in 1..=MAX_EDIT_CHARS {
            for (distance, lengths) in edit_bands(chars, threshold, MAX_EDIT_CHARS) {
                for other in lengths {
                    join.distances[chars.max(other)] = distance;
                }
            }
        }
        // Few records of a group share a segment.
        if join.groups.is_empty() {
            join.shortened = join.choose_shortened(index, store, (&keyed, share));
        }
        let edited = index.rule == Rule::Edit;
        let many = threshold >= COUPLED_AT && keyed.places().saturating_mul(share) >= COUPLED_FROM;
        let frequencies = counters(1 << FREQUENCY_BITS);
        let each = |filed: &Filed<'_>, visit: &(dyn Fn(usize, RecordView<'_>) + Sync)| {
            for_each_range(filed.places(), &|range| {
                for slot in range.filter_map(|place| filed.at(place)) {
                    visit(slot, store.record(slot));
                }
            });
        };
        if edited && !join.groups.is_empty() {
            // No text is long.
        } else if edited {
            join.long = LongPairs::by_edits((index, store, threshold), filed, effort);
        } else {
            each(&every, &|_, record| {
                if let Some(indexed) = indexed_text(record, index.field) {
                    indexed.for_each_trigram(|trigram| {
                        frequencies[frequency_slot(trigram)].fetch_add(1, Ordering::Relaxed);
                    });
                }
            });
            join.frequencies = plain(frequencies);
            if join.groups.is_empty() {
                let index = (index, store, threshold);
                join.long = LongPairs::new(index, filed, &join.frequencies, effort);
            }
        }
        // The index, which serves the texts left to it, finds the later slots
        // only, and a link asks for the partners of its first source.
        let is_large = keyed.places().saturating_mul(share) >= COUPLED_FROM;
        join.one_way =
            most < usize::MAX && is_large && join.long.is_some() && store.second().is_none();
        for chars in 1..=MAX_EDIT_CHARS {
            let bands = edit_bands(chars, threshold, MAX_EDIT_CHARS);
            let (first, last) = (bands.first()?, bands.last()?);
            join.lengths[chars] = *first.1.start()..*last.1.end() + 1;
            for (distance, lengths) in bands {
                for other in lengths {
                    // One way, the text filed is the longer.
                    let is_filed = !join.one_way || chars <= other;
                    if is_filed && !join.shortened[chars.max(other)] {
                        join.filed[other] |= 1 << distance;
                    }
                }
            }
        }

        if join.groups.is_empty() && many {
            join.coupled = join.choose_coupled(index, store, (&keyed, share));
        }
        if !edited && join.groups.is_empty() && many {
            join.paired = join.choose_paired(index, store, (&keyed, share));
        }
        let long = |entry: &&Entry| {
            if edited {
                entry.chars as usize > MAX_EDIT_CHARS
            } else {
                entry.trigrams as usize > MAX_TRIGRAMS
            }
        };
        if join.long.is_none() && index.outlines.iter().filter(long).count() > index.len() / 2 {
            return None;
        }

        // One bucket for every two entries, estimated from the texts.
        let entries = by_range(keyed.places(), |places| {
            places
                .filter_map(|place| keyed.at(place))
                .map(|slot| join.entries_of(index.outlines.entry(slot)))
                .fold(0, usize::saturating_add)
        });
        let entries = entries.into_iter().fold(0, usize::saturating_add);
        u32::try_from(entries).ok()?;
        let asked = queries.map(|queries| Asked::new(&join, (index, store), queries, entries));
        let looked_up = asked.as_ref().map_or(usize::MAX, Asked::len);
        // More keys than a table holds are filed part after part.
        // Without a key of two, as many as before are read whatever is filed.
        let is_together = join.coupled.iter().any(|&d| d != 0) || join.paired.contains(&true);
        let is_ahead = join.one_way || entries > most && is_together;
        if is_ahead {
            join.parts = Parts::new(&join, index, &keyed, most);
        }
        let parts = join.parts.entries.len().max(1);
        let file = |join: &mut Self, part: usize| {
            join.part = part;
            let entries = *join.parts.entries.get(part).unwrap_or(&entries);
            let buckets = (entries / 2)
                .min(looked_up.saturating_mul(4))
                .max(1)
                .next_power_of_two();
            // Counted one bucket further, then summed: `starts[b + 1]` is where
            // bucket `b` starts, and filing moves it to where it ends.
            let starts = counters(buckets + 2);
            let mask = buckets - 1;
            let is_kept = |key| asked.as_ref().is_none_or(|asked| asked.holds(key));
            each(&keyed, &|slot, record| {
                join.for_each_key((record, slot), index, &mut |key, _| {
                    if is_kept(key) {
                        starts[bucket(key, mask) + 2].fetch_add(1, Ordering::Relaxed);
                    }
                });
            });
            let mut total = 0;
            for start in &starts {
                total += start.load(Ordering::Relaxed);
                start.store(total, Ordering::Relaxed);
            }
            let is_tagged = is_ahead;
            let [plain_len, tagged_len] = if is_tagged { [0, total] } else { [total, 0] };
            let slots = counters(plain_len as usize);
            let tagged = std::iter::repeat_with(|| [const { AtomicU32::new(0) }; 4]);
            let tagged: Vec<[AtomicU32; 4]> = tagged.take(tagged_len as usize).collect();
            each(&keyed, &|filed, record| {
                // Slots are below 2^32: the index checked it.
                #[allow(clippy::cast_possible_truncation)]
                let slot = filed as u32;
                let mut tags = Tags::new(index, filed);
                join.for_each_key((record, filed), index, &mut |key, kind| {
                    if is_kept(key) {
                        let place = starts[bucket(key, mask) + 1].fetch_add(1, Ordering::Relaxed);
                        let place = place as usize;
                        if is_tagged {
                            let [a, b, c] = tags.of(kind);
                            for (to, value) in tagged[place].iter().zip([slot, a, b, c]) {
                                to.store(value, Ordering::Relaxed);
                            }
                        } else {
                            slots[place].store(slot, Ordering::Relaxed);
                        }
                    }
                });
            });
            join.starts = plain(starts);
            join.starts.truncate(buckets + 1);
            join.slots = plain(slots);
            let tagged = tagged.into_iter();
            join.tagged = tagged
                .map(|entry| entry.map(AtomicU32::into_inner))
                .collect();
            join.sort_buckets();
        };
        if !is_ahead {
            file(&mut join, 0);
            return Some(join);
        }
        let found = Pairs::new(slots);
        for part in 0..parts {
            (join.starts, join.tagged) = (Vec::new(), Vec::new());
            file(&mut join, part);
            for_each_range(slots, &|slots| {
                join.search_ahead(index, store, slots, &found);
            });
            if found.is_full() {
                let filed_for = (std::mem::take(&mut join.groups), from, queries);
                drop((join, found));
                let source = (index, store, threshold);
                return Self::build_ahead(source, (filed, share), effort, filed_for, usize::MAX);
            }
        }
        let tasks = found.by_slot();
        (join.starts, join.tagged) = (Vec::new(), Vec::new());
        let second = store.second();
        join.ahead = Some(Ahead { tasks, second });
        Some(join)
    }

    /// Adds to `found` what the part of the keys filed gives for `slots`.
    fn search_ahead(
        &self,
        index: &LexicalIndex,
        store: &RecordStore,
        slots: Range<usize>,
        found: &Pairs,
    ) {
        // Only records of the first of two sources are searched for.
        let second = store.second().unwrap_or(usize::MAX);
        for slot in slots.filter(|&slot| slot < second && store.is_active(slot)) {
            if found.is_full() {
                return;
            }
            let query = store.record(slot);
            let partition = partition_fingerprint(query);
            let from = store.partners_from(slot);
            let search = self.found(index, (query, Some(slot)), partition, usize::MAX, from);
            let Some((slots, entries)) = search else {
                found.read[slot].store(LEFT, Ordering::Relaxed);
                continue;
            };
            let entries = u32::try_from(entries).unwrap_or(LEFT);
            let read = found.read[slot].load(Ordering::Relaxed);
            let read = read.saturating_add(entries).min(LEFT - 1);
            found.read[slot].store(read, Ordering::Relaxed);
            // Of the candidates, far more, only the matches are kept: they are
            // few, and compared again when read.
            let mut pairs = 0;
            self.verify((index, store), query, &slots, &mut |matched| {
                found.add(slot.min(matched.slot), slot.max(matched.slot));
                pairs += 1;
            });
            if pairs > 0 {
                found.count.fetch_add(pairs, Ordering::Relaxed);
            }
        }
    }

    /// The lengths of the longer text for which pairs are found by their
    /// shortened texts: those whose segments a sample says too many share.
    fn choose_shortened(
        &self,
        index: &LexicalIndex,
        store: &RecordStore,
        (filed, share): (&Filed<'_>, usize),
    ) -> [bool; MAX_EDIT_CHARS + 1] {
        let mut shortened = [false; MAX_EDIT_CHARS + 1];
        let may = |chars: usize| {
            let ways = subsets(chars, self.distances[chars]);
            chars < 3 * (self.distances[chars] + 1) && (2..=MOST_SHORTENED).contains(&ways)
        };
        let (sampled, held) = sample(filed, MAX_EDIT_CHARS + 1, SAMPLED, &|slot| {
            let chars = index.outlines.entry(slot).chars as usize;
            ((1..=MAX_EDIT_CHARS).contains(&chars) && may(chars)).then_some(chars)
        });
        // Their segments, by rank.
        let mut found = vec![Vec::new(); MAX_EDIT_CHARS + 1];
        for (slot, chars) in sampled {
            let record = store.record(slot);
            if let Some(text) =
                indexed_text(record, index.field).and_then(|found| Rolling::new(found.text))
            {
                let seed = partition_fingerprint(record);
                let cut = segments(chars, self.distances[chars]);
                found[chars]
                    .extend(cut.enumerate().map(|(rank, segment)| {
                        (rank, segment_key(seed, rank, text.hash(segment)))
                    }));
            }
        }
        for (chars, keys) in found.into_iter().enumerate() {
            let distance = self.distances[chars];
            let sampled = keys.len() / (distance + 1);
            if sampled < 2 {
                continue;
            }
            // Each pair that shares a segment is met as many times as a search
            // looks it up, shifted.
            let shifts = |rank: usize| 2 * rank.min(distance - rank) + 1;
            let read = read_each(keys, &shifts, sampled, held[chars] * share);
            shortened[chars] = read > subsets(chars, distance) * SHORTENED_COST;
        }
        shortened
    }

    /// The distances for which texts of each length are filed under two
    /// segments: those where a sample says too many share one.
    fn choose_coupled(
        &self,
        index: &LexicalIndex,
        store: &RecordStore,
        (filed, share): (&Filed<'_>, usize),
    ) -> [u64; MAX_EDIT_CHARS + 1] {
        let (sampled, held) = sample(filed, MAX_EDIT_CHARS + 1, SAMPLED / 2, &|slot| {
            let chars = index.outlines.entry(slot).chars as usize;
            (1..=MAX_EDIT_CHARS).contains(&chars).then_some(chars)
        });
        let texts = by_class(sampled, MAX_EDIT_CHARS + 1);
        let coupled = crate::in_parallel(MAX_EDIT_CHARS + 1, |chars| {
            let (texts, held) = (&texts[chars], held[chars] * share);
            let mut coupled = 0;
            let mut distances = self.filed[chars];
            while texts.len() > 1 && distances != 0 {
                let distance = distances.trailing_zeros() as usize;
                distances &= distances - 1;
                if distance == 0 || distance > MOST_COUPLED || chars < distance + 2 {
                    continue;
                }
                // As many as for a text of the same length: others look up fewer.
                let mut keys_of_two = together(distance + 2);
                let mut looked_up = [0usize; 256];
                for_each_couple((chars, chars), distance, &mut |(first, last), _| {
                    keys_of_two += 1;
                    looked_up[first << 4 | last] += 1;
                });
                let least = self.couple_cost() * keys_of_two;
                if held <= least {
                    continue;
                }
                // The keys of the sample, of one segment or of two.
                let keys =
                    |two: bool| {
                        let mut keys = Vec::with_capacity(texts.len() * (distance + 1));
                        for &slot in texts {
                            let record = store.record(slot);
                            let text = indexed_text(record, index.field);
                            let Some(text) = text.and_then(|found| Rolling::new(found.text)) else {
                                continue;
                            };
                            let seed = partition_fingerprint(record);
                            if !two {
                                let cut = segments(chars, distance).enumerate();
                                keys.extend(cut.map(|(rank, at)| {
                                    (rank, segment_key(seed, rank, text.hash(at)))
                                }));
                                continue;
                            }
                            let count = distance + 2;
                            for last in 1..count {
                                let after = text.hash(segment(chars, count, last));
                                for first in 0..last {
                                    let before = text.hash(segment(chars, count, first));
                                    let key = couple_key(seed, (first, last), (before, after));
                                    keys.push((first << 4 | last, key));
                                }
                            }
                        }
                        keys
                    };
                let shifts = |rank: usize| 2 * rank.min(distance - rank) + 1;
                let one = read_each(keys(false), &shifts, texts.len(), held);
                // Two parts of a template are in all its texts, as one is.
                if one > least {
                    let two = read_each(keys(true), &|rank| looked_up[rank], texts.len(), held);
                    if one.saturating_sub(two) > least {
                        coupled |= 1 << distance;
                    }
                }
            }
            coupled
        });
        std::array::from_fn(|chars| coupled[chars])
    }

    fn couple_cost(&self) -> usize {
        if self.one_way {
            TAGGED_COUPLE_COST
        } else {
            COUPLE_COST
        }
    }

    /// The sizes of the sets filed under two trigrams, chosen likewise.
    fn choose_paired(
        &self,
        index: &LexicalIndex,
        store: &RecordStore,
        (filed, share): (&Filed<'_>, usize),
    ) -> [bool; RANKED_TRIGRAMS + 1] {
        let (sampled, held) = sample(filed, RANKED_TRIGRAMS + 1, SAMPLED / 2, &|slot| {
            let size = index.outlines.entry(slot).trigrams as usize;
            (4..=RANKED_TRIGRAMS).contains(&size).then_some(size)
        });
        let sets = by_class(sampled, RANKED_TRIGRAMS + 1);
        let paired = crate::in_parallel(RANKED_TRIGRAMS + 1, |size| {
            let (sets, held) = (&sets[size], held[size] * share);
            // Of two sets of this size: the keys filed, and those looked up.
            let ranks = size + 1 - shared_trigrams(2 * size, self.threshold).min(size);
            let least = self.couple_cost() * (self.pairs_filed(size) + together(ranks + 1).pow(2));
            if sets.len() < 2 || held <= least {
                return false;
            }
            let read =
                |two: bool| {
                    let mut keys = Vec::with_capacity(sets.len() * ranks);
                    for &slot in sets {
                        let record = store.record(slot);
                        let Some(indexed) = indexed_text(record, index.field) else {
                            continue;
                        };
                        let seed = partition_fingerprint(record);
                        let rarest = self.rarest(indexed, size, ranks + usize::from(two));
                        for (rank, &trigram) in rarest.iter().enumerate() {
                            if two {
                                let before = rarest[..rank].iter();
                                // Whatever their ranks: each is looked up at all.
                                keys.extend(before.map(|&first| {
                                    (0, pair_key(seed, size, (0, 0), (first, trigram)))
                                }));
                            } else {
                                keys.push((0, trigram_key(seed, trigram)));
                            }
                        }
                    }
                    read_each(keys, &|_| 1, sets.len(), held)
                };
            let one = read(false);
            one > least && one.saturating_sub(read(true)) > least
        });
        std::array::from_fn(|size| paired[size])
    }

    /// Entries that [`Self::for_each_key`] files for a text.
    fn entries_of(&self, entry: &Entry) -> usize {
        let trigrams = entry.trigrams as usize;
        if trigrams == 0 {
            return 0;
        }
        let mut distances = self
            .filed
            .get(entry.chars as usize)
            .copied()
            .unwrap_or_default();
        let mut segments = 0;
        while distances != 0 {
            let distance = distances.trailing_zeros() as usize;
            distances &= distances - 1;
            segments += self.segment_keys(entry.chars as usize, distance);
        }
        let chars = entry.chars as usize;
        if chars <= MAX_EDIT_CHARS {
            let left = |longest: usize| subsets(chars, self.distances[longest] - (longest - chars));
            segments += self.longer_filed(chars).map(left).sum::<usize>();
        }
        if self.rule == Rule::Edit || trigrams > RANKED_TRIGRAMS && self.long.is_some() {
            return segments;
        }
        segments + self.ranked_keys(trigrams)
    }

    /// Keys of a set of `size` trigrams.
    fn ranked_keys(&self, size: usize) -> usize {
        let ranks = if size == 0 { 0 } else { self.ranks_filed(size) };
        if self.is_paired_size(size) {
            return self.pairs_filed(size);
        }
        ranks
    }

    /// Those of two trigrams.
    fn pairs_filed(&self, size: usize) -> usize {
        together((self.ranks_filed(size) + 1).min(size))
    }

    /// Keys of the segments of a text of `chars` characters for a distance.
    fn segment_keys(&self, chars: usize, distance: usize) -> usize {
        if self.coupled[chars] >> distance & 1 == 1 {
            together(distance + 2)
        } else {
            distance + 1
        }
    }

    /// Whether the keys of a set of `size` trigrams are in the part filed.
    fn has_size(&self, size: usize) -> bool {
        self.parts.sizes.get(size).copied().unwrap_or(0) == self.part
    }

    /// Whether those of a text of `chars` characters for a distance are.
    fn has_length(&self, chars: usize, distance: usize) -> bool {
        let lengths = self.parts.lengths.get(chars);
        lengths.map_or(0, |parts| parts[distance]) == self.part
    }

    /// Whether a set of `size` trigrams is filed under two at once.
    fn is_paired_size(&self, size: usize) -> bool {
        self.paired.get(size).is_some_and(|&paired| paired)
    }

    /// The lengths, from `chars` up, of the longer text of the pairs a text of
    /// `chars` characters is in that are found by their shortened texts.
    fn longer(&self, chars: usize) -> impl Iterator<Item = usize> {
        let longest = self.lengths[chars].end.max(chars + 1);
        (chars..longest).filter(|&longest| self.shortened[longest])
    }

    /// Those for which it is filed.
    fn longer_filed(&self, chars: usize) -> impl Iterator<Item = usize> {
        let longer = self.longer(chars);
        longer.filter(move |&longest| !self.one_way || longest == chars)
    }

    /// The trigrams, rarest first, of which a match shares one with a set of
    /// `size` that is filed.
    fn ranks_filed(&self, size: usize) -> usize {
        if self.one_way && size <= RANKED_TRIGRAMS {
            // The other set is as large at least.
            return (size + 1).saturating_sub(shared_trigrams(2 * size, self.threshold));
        }
        prefix_len(size, self.threshold)
    }

    /// Puts the slots of each bucket in order, whichever worker filed them.
    fn sort_buckets(&mut self) {
        // One thread filed them in order.
        if rayon::current_thread_index().is_some() {
            sort_each(&self.starts, &mut self.slots);
            sort_each(&self.starts, &mut self.tagged);
        }
    }

    /// The keys `record` is filed under, with what a match by each shares.
    fn for_each_key(
        &self,
        (record, slot): (RecordView<'_>, usize),
        index: &LexicalIndex,
        visit: &mut dyn FnMut(u64, Kind),
    ) {
        let Some(indexed) = indexed_text(record, index.field) else {
            return;
        };
        let mut partition = partition_fingerprint(record);
        if let Some(&group) = self.groups.get(slot) {
            partition = group_partition(partition, group);
        }
        let size = index.outlines.entry(slot).trigrams as usize;
        if self.rule == Rule::Larger && self.has_size(size) {
            let paired = self.is_paired_size(size);
            let rarest = if size <= RANKED_TRIGRAMS || self.long.is_none() {
                // One more, for two in common.
                self.rarest(indexed, size, self.ranks_filed(size) + usize::from(paired))
            } else {
                Vec::new()
            };
            if paired {
                for (rank, &trigram) in rarest.iter().enumerate() {
                    for (before, &first) in rarest[..rank].iter().enumerate() {
                        let key = pair_key(partition, size, (before, rank), (first, trigram));
                        visit(key, Kind::Set);
                    }
                }
            }
            let rarest = if paired { Vec::new() } else { rarest };
            for (rank, trigram) in rarest.into_iter().enumerate() {
                let seed = if size <= RANKED_TRIGRAMS {
                    ranked_seed(partition, size, rank)
                } else {
                    class_seed(partition, size_class(size))
                };
                visit(trigram_key(seed, trigram), Kind::Set);
            }
        }
        let Some(text) = Rolling::new(indexed.text) else {
            return;
        };
        let mut distances = self.filed[text.len];
        while distances != 0 {
            let distance = distances.trailing_zeros() as usize;
            distances &= distances - 1;
            if !self.has_length(text.len, distance) {
                continue;
            }
            if self.coupled[text.len] >> distance & 1 == 1 {
                let seed = couple_seed(partition, text.len, distance);
                for last in 1..distance + 2 {
                    let after = text.hash(segment(text.len, distance + 2, last));
                    for first in 0..last {
                        let before = text.hash(segment(text.len, distance + 2, first));
                        visit(
                            couple_key(seed, (first, last), (before, after)),
                            Kind::Edits,
                        );
                    }
                }
                continue;
            }
            let seed = segment_seed(partition, text.len, distance);
            for (rank, segment) in segments(text.len, distance).enumerate() {
                visit(segment_key(seed, rank, text.hash(segment)), Kind::Edits);
            }
        }
        if self.part > 0 {
            return;
        }
        for longest in self.longer_filed(text.len) {
            let seed = shortened_seed(partition, longest, longest == text.len);
            let removed = self.distances[longest] - (longest - text.len);
            text.for_each_shortened(removed, &mut |hash| {
                visit(segment_key(seed, 0, hash), Kind::Edits);
            });
        }
    }

    /// The keys under which every match of a query is filed at least once, with
    /// what is known of the match. One way, those of a match that this
    /// query is to find.
    fn for_each_probe(
        &self,
        partition: u64,
        (indexed, own_size): (Indexed<'_>, usize),
        sizes: &SizeFilter,
        visit: &mut dyn FnMut(u64, Bound),
    ) {
        self.for_each_ranked_probe(partition, (indexed, own_size), sizes, visit);
        self.for_each_edit_probe(partition, indexed, visit);
    }

    /// Those of every match by Jaccard index.
    fn for_each_ranked_probe(
        &self,
        partition: u64,
        (indexed, own_size): (Indexed<'_>, usize),
        sizes: &SizeFilter,
        visit: &mut dyn FnMut(u64, Bound),
    ) {
        let (smallest, mut largest) = (*sizes.trigrams.start(), *sizes.trigrams.end());
        if self.one_way {
            largest = largest.min(own_size);
        }
        let keyed =
            self.rule == Rule::Larger && (smallest <= RANKED_TRIGRAMS || self.long.is_none());
        let keyed = keyed && (smallest..=largest).any(|size| self.has_size(size));
        let rarest = if keyed {
            self.rarest(indexed, own_size, prefix_len(own_size, self.threshold) + 1)
        } else {
            Vec::new()
        };
        for size in smallest.max(1)..=largest.min(RANKED_TRIGRAMS) {
            if !self.has_size(size) {
                continue;
            }
            let shared = shared_trigrams(own_size + size, self.threshold);
            let own = (own_size + 1).saturating_sub(shared).min(rarest.len());
            let ranks = (size + 1).saturating_sub(shared).min(size);
            let bound = Bound {
                most: [own_size, size].map(|size| few(size.saturating_sub(shared))),
                is_same: size == own_size,
            };
            if self.paired[size] {
                // The two rarest in common: as many after them as the others.
                for (place, &trigram) in rarest.iter().enumerate().take(own + 1) {
                    for &first in &rarest[..place] {
                        for rank in 1..(ranks + 1).min(size) {
                            for before in 0..rank {
                                let ranks = (before, rank);
                                visit(pair_key(partition, size, ranks, (first, trigram)), bound);
                            }
                        }
                    }
                }
                continue;
            }
            for rank in 0..ranks {
                let seed = ranked_seed(partition, size, rank);
                for &trigram in &rarest[..own] {
                    visit(trigram_key(seed, trigram), bound);
                }
            }
        }
        if largest > RANKED_TRIGRAMS && self.long.is_none() && self.part == 0 {
            let first = size_class(smallest.max(RANKED_TRIGRAMS + 1));
            for class in first..=size_class(largest) {
                let seed = class_seed(partition, class);
                for &trigram in &rarest[..prefix_len(own_size, self.threshold).min(rarest.len())] {
                    visit(trigram_key(seed, trigram), Bound::edits(usize::MAX, false));
                }
            }
        }
    }

    /// Those of every match by edit similarity.
    fn for_each_edit_probe(
        &self,
        partition: u64,
        indexed: Indexed<'_>,
        visit: &mut dyn FnMut(u64, Bound),
    ) {
        let Some(text) = Rolling::new(indexed.text) else {
            return;
        };
        // The query is the shorter text, or as long as the other.
        let longer = self.longer(text.len).filter(|_| self.part == 0);
        for longest in longer {
            let seed = shortened_seed(partition, longest, true);
            let removed = self.distances[longest] - (longest - text.len);
            let bound = Bound::edits(self.distances[longest], longest == text.len);
            text.for_each_shortened(removed, &mut |hash| {
                visit(segment_key(seed, 0, hash), bound);
            });
        }
        if self.shortened[text.len] && self.part == 0 && !self.one_way {
            let seed = shortened_seed(partition, text.len, false);
            let distance = self.distances[text.len];
            text.for_each_shortened(distance, &mut |hash| {
                visit(segment_key(seed, 0, hash), Bound::edits(distance, false));
            });
        }
        let mut lengths = self.lengths[text.len].clone();
        if self.one_way {
            lengths.start = text.len;
        }
        for chars in lengths {
            if self.shortened[text.len.max(chars)] {
                continue;
            }
            let distance = self.distances[text.len.max(chars)];
            if !self.has_length(chars, distance) {
                continue;
            }
            let bound = Bound::edits(distance, chars == text.len);
            if self.coupled[chars] >> distance & 1 == 1 {
                let seed = couple_seed(partition, chars, distance);
                for_each_couple((chars, text.len), distance, &mut |ranks, [first, last]| {
                    let hashes = (text.hash(first), text.hash(last));
                    visit(couple_key(seed, ranks, hashes), bound);
                });
                continue;
            }
            let seed = segment_seed(partition, chars, distance);
            for (before, segment) in segments(chars, distance).enumerate() {
                let after = distance - before;
                // Starts, in the query, that `before` edits on the left and
                // `after` on the right allow; shifts are `start - segment.start`.
                let first = segment
                    .start
                    .saturating_sub(before)
                    .max((segment.start + text.len).saturating_sub(chars + after));
                let last = (segment.start + before)
                    .min((segment.start + text.len + after).saturating_sub(chars));
                let last = last.min(text.len.saturating_sub(segment.len()));
                if segment.len() > text.len || segment.start + text.len + after < chars {
                    continue;
                }
                for start in first..=last {
                    let hash = text.hash(start..start + segment.len());
                    visit(segment_key(seed, before, hash), bound);
                }
            }
        }
    }

    /// Whether a text of these sizes may have pairs found beforehand.
    fn is_paired(&self, sizes: &SizeFilter) -> bool {
        match self.rule {
            Rule::Larger => *sizes.trigrams.end() > RANKED_TRIGRAMS,
            Rule::Edit => sizes
                .chars
                .as_ref()
                .is_some_and(|chars| *chars.end() > MAX_EDIT_CHARS),
        }
    }

    /// Whether the index serves a text of these sizes when long texts are not
    /// paired.
    fn is_left(&self, sizes: &SizeFilter, trigrams: usize) -> bool {
        match self.rule {
            Rule::Larger => trigrams > MAX_TRIGRAMS,
            Rule::Edit => self.is_paired(sizes),
        }
    }

    /// The `kept` rarest of the `size` trigrams of a text, rarest first.
    fn rarest(&self, indexed: Indexed<'_>, size: usize, kept: usize) -> Vec<u64> {
        let mut ranked: Vec<(u32, u64)> = Vec::with_capacity(size);
        indexed.for_each_trigram(|trigram| {
            ranked.push((self.frequencies[frequency_slot(trigram)], trigram));
        });
        let kept = kept.min(size);
        // Only those kept are put in order, with as many more as are met again.
        let most = kept + ranked.len().saturating_sub(size);
        if most < ranked.len() {
            ranked.select_nth_unstable(most);
            ranked.truncate(most);
        }
        ranked.sort_unstable();
        ranked.dedup();
        ranked.truncate(kept);
        ranked.into_iter().map(|(_, trigram)| trigram).collect()
    }

    /// Entries that a search for `query` reads, on average for a long text;
    /// `None` for one the join does not serve.
    pub(crate) fn entries_read(
        &self,
        index: &LexicalIndex,
        query: RecordView<'_>,
    ) -> Option<usize> {
        let Some(indexed) = indexed_text(query, index.field) else {
            return Some(0);
        };
        let (chars, size) = (indexed.text.chars().count(), indexed.trigrams().len());
        let sizes = SizeFilter::new(chars, size, self.threshold, self.rule);
        if self.long.is_none() && self.is_left(&sizes, size) {
            return None;
        }
        let mask = self.starts.len() - 2;
        let mut read = match &self.long {
            Some(long) if self.rule == Rule::Edit && self.is_paired(&sizes) => long.read,
            Some(long) if size > RANKED_TRIGRAMS => long.read,
            _ => 0,
        };
        let partition = partition_fingerprint(query);
        self.for_each_probe(partition, (indexed, size), &sizes, &mut |key, _| {
            let bucket = bucket(key, mask);
            read += (self.starts[bucket + 1] - self.starts[bucket]) as usize;
        });
        Some(read)
    }

    /// What [`LexicalIndex::search_from`] finds for `query` at the join's
    /// threshold without a work limit, by slot; `None` at another threshold,
    /// when more than `max_entries` entries would be read, or for a text the
    /// join does not serve: a long one that no slot holds, or of more than
    /// [`MAX_TRIGRAMS`] when long texts are not paired. A `slot` given holds
    /// the query, among the records filed.
    pub(crate) fn search_from(
        &self,
        index: &LexicalIndex,
        store: &RecordStore,
        (query, slot): (RecordView<'_>, Option<usize>),
        threshold: f32,
        max_entries: usize,
        min_slot: usize,
    ) -> Option<LexicalSearch> {
        if threshold.to_bits() != self.threshold.to_bits() {
            return None;
        }
        let (passed, entries_read) =
            self.candidates(index, (query, slot), max_entries, min_slot)?;
        let mut result = LexicalSearch {
            entries_read,
            ..LexicalSearch::default()
        };
        result.candidates_verified = self.verify((index, store), query, &passed, &mut |found| {
            result.matches.push(found);
        });
        Some(result)
    }

    /// Hands to `visit` those of `slots` that match `query`, and returns how
    /// many were compared.
    fn verify(
        &self,
        (index, store): (&LexicalIndex, &RecordStore),
        query: RecordView<'_>,
        slots: &[u32],
        visit: &mut dyn FnMut(LexicalMatch),
    ) -> usize {
        let Some(indexed) = indexed_text(query, index.field) else {
            return 0;
        };
        let chars = indexed.text.chars().count();
        let mut compared = Compared::new(self.rule, indexed);
        let mut verified = 0;
        for &slot in slots {
            let slot = slot as usize;
            let candidate = store.record(slot);
            if candidate.partition() != query.partition() {
                continue;
            }
            let Some(other) = indexed_text(candidate, index.field) else {
                continue;
            };
            verified += 1;
            let other = (other, index.outlines.entry(slot));
            if let Some((similarity, signal)) = compared.reaching(other, chars, self.threshold) {
                visit(LexicalMatch {
                    slot,
                    similarity,
                    signal,
                });
            }
        }
        verified
    }

    /// The slots [`Self::search_from`] compares with the query, in order, and
    /// the entries read to find them. A few may be of other partitions.
    pub(crate) fn candidates(
        &self,
        index: &LexicalIndex,
        (query, slot): (RecordView<'_>, Option<usize>),
        max_entries: usize,
        min_slot: usize,
    ) -> Option<(Vec<u32>, usize)> {
        if let Some(ahead) = &self.ahead {
            // A search for no record of the index, or not for the later ones
            // only, is left to it.
            let slot = slot.filter(|slot| min_slot >= ahead.second.unwrap_or(slot + 1))?;
            let task = &ahead.tasks[slot / TASK_RECORDS];
            let read = task.read[slot % TASK_RECORDS];
            if read == LEFT || read as usize > max_entries {
                return None;
            }
            let slots = task.of(slot % TASK_RECORDS);
            let skipped = slots.partition_point(|&slot| (slot as usize) < min_slot);
            return Some((slots[skipped..].to_vec(), read as usize));
        }
        let partition = partition_fingerprint(query);
        self.found(index, (query, slot), partition, max_entries, min_slot)
    }

    /// The slots of `group` whose text may be alike that of `query`, in order,
    /// in a join of [`Self::within`]. A few may be of other groups.
    pub(crate) fn candidates_within(
        &self,
        index: &LexicalIndex,
        query: RecordView<'_>,
        group: u32,
    ) -> Vec<u32> {
        let partition = group_partition(partition_fingerprint(query), group);
        let found = self.found(index, (query, None), partition, usize::MAX, 0);
        found.map_or_else(Vec::new, |(slots, _)| slots)
    }

    /// [`Self::candidates`] with keys that start from `partition`.
    #[allow(clippy::too_many_lines)] // One step after the other.
    fn found(
        &self,
        index: &LexicalIndex,
        (query, slot): (RecordView<'_>, Option<usize>),
        partition: u64,
        max_entries: usize,
        min_slot: usize,
    ) -> Option<(Vec<u32>, usize)> {
        let threshold = self.threshold;
        let mut entries_read = 0;
        let Some(indexed) = indexed_text(query, index.field) else {
            return Some((Vec::new(), 0));
        };
        let chars = indexed.text.chars().count();
        let (size, summary) = if let Some(slot) = slot {
            let (entry, characters) = (index.outlines.entry(slot), index.outlines.characters(slot));
            let summary = Summary {
                signature: entry.signature,
                characters: *characters,
            };
            (entry.trigrams as usize, summary)
        } else {
            let (summary, size) = Summary::of(indexed, self.rule.longest());
            (size, summary)
        };
        let sizes = SizeFilter::new(chars, size, threshold, self.rule);
        // Few candidates pass the bounds: those found under several keys
        // are told apart afterwards.
        let mut passed: Vec<u32> = Vec::new();
        match &self.long {
            // Once for all the parts of the keys.
            Some(_) if self.is_paired(&sizes) && self.part > 0 => {}
            Some(long) if self.is_paired(&sizes) => {
                let partners = long.partners(slot?);
                entries_read += partners.len();
                passed.extend(partners.iter().filter(|&&slot| slot as usize >= min_slot));
            }
            // By group, no text is long: none is left to the index.
            None if self.groups.is_empty() && self.is_left(&sizes, size) => {
                return None;
            }
            _ => {}
        }
        let mask = self.starts.len() - 2;
        // The buckets are far apart in memory: all are asked for before any is
        // read, then the first slots of each.
        let mut buckets: Vec<(usize, Bound)> = Vec::with_capacity(256);
        let ask = |buckets: &mut Vec<(usize, Bound)>, key, bound| {
            let at = bucket(key, mask);
            read_ahead(&self.starts, at);
            buckets.push((at, bound));
        };
        self.for_each_ranked_probe(partition, (indexed, size), &sizes, &mut |key, bound| {
            ask(&mut buckets, key, bound);
        });
        let ranked = buckets.len();
        self.for_each_edit_probe(partition, indexed, &mut |key, bound| {
            ask(&mut buckets, key, bound);
        });
        let from = few_slots(min_slot);
        let mut lists: Vec<Near> = Vec::with_capacity(buckets.len());
        // The lists of trigrams come first.
        let mut by_sets = 0;
        for (place, (bucket, bound)) in buckets.into_iter().enumerate() {
            let (start, end) = (self.starts[bucket], self.starts[bucket + 1]);
            if start < end {
                let list = start as usize..end as usize;
                entries_read += list.len();
                read_ahead(&self.slots, list.start);
                read_ahead(&self.tagged, list.start);
                // One way, a partner of another size may be before the query.
                let is_any = self.one_way && !bound.is_same;
                lists.push((list, bound.most, if is_any { 0 } else { from }));
                by_sets += usize::from(place < ranked);
            }
        }
        if entries_read > max_entries {
            return None;
        }
        if lists.is_empty() && passed.is_empty() {
            return Some((passed, entries_read));
        }

        let sketch = Sketch {
            rule: self.rule,
            chars,
            trigrams: size,
            characters: &summary.characters,
        };
        let most_alone = self.limits.of(chars, size);
        let mut check = |slots: &[u32], sets: bool| {
            let entries = index.fetch(slots);
            let signatures = entries.map(|entry| entry.signature);
            let alone = exclusive_bits(summary.signature, &signatures);
            let (mut sure, mut may) = most_alone.admit(&entries, &alone);
            // A match by its set is in the lists of trigrams, and one by its
            // edits in the others: each needs the bound of one only.
            if most_alone.exact {
                (sure, may) = if sets { (sure, 0) } else { (0, may) };
            }
            while sure | may != 0 {
                let place = (sure | may).trailing_zeros() as usize;
                let bit = 1 << place;
                let known = sure & bit != 0;
                (sure, may) = (sure & !bit, may & !bit);
                let Some(&slot) = slots.get(place) else {
                    break;
                };
                let entry = &entries[place];
                let characters = || index.outlines.characters(slot as usize);
                let may_match = if entry.chars as usize > MAX_EDIT_CHARS || !most_alone.exact {
                    let other = Sketch {
                        rule: self.rule,
                        chars: entry.chars as usize,
                        trigrams: entry.trigrams as usize,
                        characters: characters(),
                    };
                    sizes.admits((entry.chars, entry.trigrams))
                        && sketch.may_reach(&other, alone[place], threshold)
                } else {
                    let edits = most_alone.edits[entry.chars as usize];
                    known || 3 * short_bag_distance(sketch.characters, characters()) <= edits
                };
                if may_match {
                    passed.push(slot);
                }
            }
        };
        // Most lists hold a few slots: batches are filled across them. One is
        // checked when the next is full: its entries had time to come.
        let (mut batches, mut held) = ([[0; BATCH]; 2], 0);
        let mut waiting = false;
        // Two texts have many shortened ones in common: a slot already met is
        // mostly not checked again, the last of each remainder being known.
        let mut met = Vec::new();
        if self.shortened.contains(&true) {
            met.resize(
                entries_read.next_power_of_two().clamp(1, MOST_MET),
                u32::MAX,
            );
        }
        let (by_sets, by_edits) = lists.split_at(by_sets);
        let mut near = Vec::new();
        for (lists, sets) in [(by_sets, true), (by_edits, false)] {
            met.fill(u32::MAX);
            near.clear();
            if !self.tagged.is_empty() {
                let kind = if sets { Kind::Set } else { Kind::Edits };
                let own = Tags::from(&summary).of(kind);
                keep_near(own, &self.tagged, lists, &mut near);
            }
            let whole = [(0..near.len(), [0; 2], 0)];
            let (lists, slots) = if self.tagged.is_empty() {
                (lists, &self.slots)
            } else {
                (&whole[..], &near)
            };
            for (list, _, from) in lists {
                let slots = &slots[list.clone()];
                let skipped = slots.partition_point(|slot| slot < from);
                for &slot in &slots[skipped..] {
                    batches[1][held] = slot;
                    index.fetch_ahead(slot);
                    if met.is_empty() {
                        held += 1;
                    } else {
                        // Without a branch, which nothing would predict.
                        let place = slot as usize & (met.len() - 1);
                        held += usize::from(met[place] != slot);
                        met[place] = slot;
                    }
                    if held == BATCH {
                        if waiting {
                            check(&batches[0], sets);
                        }
                        batches[0] = batches[1];
                        (waiting, held) = (true, 0);
                    }
                }
            }
            if waiting {
                check(&batches[0], sets);
            }
            check(&batches[1][..held], sets);
            (waiting, held) = (false, 0);
        }
        passed.sort_unstable();
        passed.dedup();
        Some((passed, entries_read))
    }
}

/// What the matches found by a key share.
#[derive(Clone, Copy)]
enum Kind {
    /// Trigrams.
    Set,
    /// All their characters but a few edits.
    Edits,
}

/// What a query knows of the matches it finds by a key.
#[derive(Clone, Copy)]
struct Bound {
    /// The most bits that its tag, then theirs, have alone.
    most: [u8; 2],
    /// Whether their text is of the size of its own.
    is_same: bool,
}

impl Bound {
    fn edits(most: usize, is_same: bool) -> Self {
        Self {
            most: [few(most); 2],
            is_same,
        }
    }
}

/// `slot`, or the last there may be.
fn few_slots(slot: usize) -> u32 {
    u32::try_from(slot).unwrap_or(u32::MAX)
}

fn few(count: usize) -> u8 {
    u8::try_from(count).unwrap_or(u8::MAX)
}

/// What is kept of a text beside its slot, by [`Kind`] of the key: bits of
/// which each stands for something of the text, so that a match lacks few.
struct Tags {
    signature: u128,
    characters: [u8; BUCKETS],
    /// By kind, once asked for.
    known: [Option<[u32; 3]>; 2],
}

impl Tags {
    fn new(index: &LexicalIndex, slot: usize) -> Self {
        let (entry, characters) = (index.outlines.entry(slot), index.outlines.characters(slot));
        Self::from(&Summary {
            signature: entry.signature,
            characters: *characters,
        })
    }

    fn from(summary: &Summary) -> Self {
        Self {
            signature: summary.signature,
            characters: summary.characters,
            known: [None; 2],
        }
    }

    fn of(&mut self, kind: Kind) -> [u32; 3] {
        let (signature, characters) = (self.signature, &self.characters);
        *self.known[kind as usize].get_or_insert_with(|| match kind {
            // One bit or none for each trigram: folded, a bit alone still
            // stands for a trigram alone.
            #[allow(clippy::cast_possible_truncation)] // Taken apart.
            Kind::Set => [
                signature | signature >> 96,
                signature >> 32,
                signature >> 64,
            ]
            .map(|bits| bits as u32),
            // Whether each bucket has one character, two, three: the bits
            // alone are the characters in excess, or fewer.
            Kind::Edits => [1, 2, 3].map(|least| {
                let bits = characters.iter().enumerate();
                bits.fold(0, |bits, (at, &count)| {
                    bits | u32::from(count >= least) << at
                })
            }),
        })
    }
}

/// The bounds of [`Sketch::may_reach`] at one threshold, inverted once for all
/// searches: most candidates are then rejected by comparing small integers,
/// without a division or a branch for each.
struct Limits {
    /// The most bits one signature may have and the other lack, three for each
    /// edit, by the length of the longer text.
    alone: [i16; MAX_EDIT_CHARS + 1],
    /// The fewest trigrams two sets share, by the sum of their sizes.
    shared: [i16; 2 * COUNTED],
    /// Whether every candidate of more characters is left to the bounds.
    longer: bool,
}

/// Trigrams from which a set is left to the bounds themselves.
const COUNTED: usize = MAX_EDIT_CHARS + 3;
/// More bits than a signature has.
const ANY: i16 = i16::MAX;

/// The most bits that the signatures of a query and of a candidate may have
/// alone, by the sizes of the candidate; below 0 when it is rejected anyway.
struct MostAlone {
    /// By characters, one signature or the other.
    edits: [i16; MAX_EDIT_CHARS + 2],
    /// By trigrams, that of the query, then that of the candidate.
    trigrams: [[i16; 2]; COUNTED + 1],
    /// Whether the limits say all that the bounds do of a candidate of at most
    /// [`MAX_EDIT_CHARS`] characters.
    exact: bool,
}

impl Limits {
    #[allow(clippy::cast_possible_truncation, clippy::cast_possible_wrap)] // All below 200.
    fn new(threshold: f32, rule: Rule) -> Self {
        let mut alone = [ANY; MAX_EDIT_CHARS + 1];
        for (longest, alone) in alone.iter_mut().enumerate().skip(1) {
            let reaches = |&edits: &usize| 1.0 - ratio(edits, longest) >= threshold;
            let most = (0..=longest).take_while(reaches).last();
            *alone = most.map_or(-1, |edits| 3 * edits as i16);
        }
        let mut shared = [ANY; 2 * COUNTED];
        if rule == Rule::Larger {
            for (sizes, shared) in shared.iter_mut().enumerate().skip(1) {
                let reaches = |&shared: &usize| ratio(shared, sizes - shared) >= threshold;
                *shared = (0..=sizes / 2)
                    .find(reaches)
                    .map_or(ANY, |least| least as i16);
            }
        }
        Self {
            alone,
            shared,
            longer: rule == Rule::Edit,
        }
    }

    /// The limits for a query of `chars` characters and `trigrams` trigrams.
    #[allow(clippy::cast_possible_truncation, clippy::cast_possible_wrap)] // Below COUNTED.
    fn of(&self, chars: usize, trigrams: usize) -> MostAlone {
        let mut most = MostAlone {
            edits: [-1; MAX_EDIT_CHARS + 2],
            trigrams: [[-1; 2]; COUNTED + 1],
            exact: chars <= MAX_EDIT_CHARS && trigrams < COUNTED,
        };
        if chars <= MAX_EDIT_CHARS {
            for (other, most) in most.edits[..=MAX_EDIT_CHARS].iter_mut().enumerate() {
                let bits = self.alone[chars.max(other)];
                let apart = 3 * chars.abs_diff(other) as i16;
                *most = if apart <= bits { bits } else { -1 };
            }
        }
        if self.longer {
            most.edits[MAX_EDIT_CHARS + 1] = ANY;
            if chars > MAX_EDIT_CHARS {
                most.edits = [ANY; MAX_EDIT_CHARS + 2];
            }
        }
        if trigrams < COUNTED {
            for (other, most) in most.trigrams[..COUNTED].iter_mut().enumerate() {
                let shared = self.shared[trigrams + other];
                *most = [trigrams, other].map(|size| size as i16 - shared);
            }
            most.trigrams[COUNTED] = [ANY; 2];
        } else {
            most.trigrams = [[ANY; 2]; COUNTED + 1];
        }
        most
    }
}

impl MostAlone {
    /// The candidates whose sets may be alike enough, then those whose texts
    /// may be few enough edits apart, one bit each.
    #[allow(clippy::needless_bitwise_bool)] // Without branches.
    fn admit(&self, entries: &[Entry; BATCH], alone: &[[u8; 2]; BATCH]) -> (u32, u32) {
        let (mut sets, mut texts) = (0, 0);
        for (place, (entry, alone)) in entries.iter().zip(alone).enumerate() {
            let [own, other] = alone.map(i16::from);
            let edits = self.edits[(entry.chars as usize).min(MAX_EDIT_CHARS + 1)];
            let [most, most_other] = self.trigrams[(entry.trigrams as usize).min(COUNTED)];
            sets |= u32::from((own <= most) & (other <= most_other)) << place;
            texts |= u32::from(own.max(other) <= edits) << place;
        }
        (sets, texts)
    }
}

/// [`bag_distance`](super::bag_distance) of two texts of at most
/// [`MAX_EDIT_CHARS`] characters: a byte holds each sum.
fn short_bag_distance(characters: &[u8; BUCKETS], other: &[u8; BUCKETS]) -> i16 {
    let (mut excess, mut missing) = (0u8, 0u8);
    for (&a, &b) in characters.iter().zip(other) {
        excess = excess.wrapping_add(a.saturating_sub(b));
        missing = missing.wrapping_add(b.saturating_sub(a));
    }
    i16::from(excess.max(missing))
}

/// Runs `visit` over ranges that cover `0..len`: in parallel inside a Rayon
/// pool, in order otherwise.
pub(super) fn for_each_range(len: usize, visit: &(dyn Fn(Range<usize>) + Sync)) {
    use rayon::prelude::*;
    if rayon::current_thread_index().is_none() {
        visit(0..len);
        return;
    }
    (0..len.div_ceil(TASK_RECORDS))
        .into_par_iter()
        .for_each(|task| {
            let start = task * TASK_RECORDS;
            visit(start..(start + TASK_RECORDS).min(len));
        });
}

pub(super) fn counters(len: usize) -> Vec<AtomicU32> {
    std::iter::repeat_with(|| AtomicU32::new(0))
        .take(len)
        .collect()
}

pub(super) fn plain(counters: Vec<AtomicU32>) -> Vec<u32> {
    counters.into_iter().map(AtomicU32::into_inner).collect()
}

/// Trigrams of a set of `size` that a match at `threshold` shares one of,
/// whichever they are.
fn prefix_len(size: usize, threshold: f32) -> usize {
    let shared = ceil_count(f64::from(threshold) * exact(size) - 1e-4).max(1);
    (size.saturating_sub(shared) + 1).min(size)
}

/// Trigrams that two sets of `sizes` trigrams in all share at least when
/// their Jaccard index reaches `threshold`: `s ≥ t·(sizes - s)`.
fn shared_trigrams(sizes: usize, threshold: f32) -> usize {
    let threshold = f64::from(threshold);
    ceil_count(threshold / (1.0 + threshold) * exact(sizes) - 1e-4).max(1)
}

/// Classes of set sizes, four per power of two: they grow with the size, so
/// the sizes of a range are in the classes between those of its ends.
fn size_class(size: usize) -> u64 {
    if size < 4 {
        return size as u64;
    }
    let power = size.ilog2();
    u64::from(power * 4) + (size as u64 >> (power - 2) & 3)
}

/// The `distance + 1` segments of a text of `chars` characters, the longer
/// ones first; empty ones when there are fewer characters than segments.
fn segments(chars: usize, distance: usize) -> impl Iterator<Item = Range<usize>> {
    (0..=distance).map(move |rank| segment(chars, distance + 1, rank))
}

/// The segment at `rank` of `count`.
fn segment(chars: usize, count: usize, rank: usize) -> Range<usize> {
    let (length, longer) = (chars / count, chars % count);
    let start = rank * length + rank.min(longer);
    start..start + length + usize::from(rank < longer)
}

/// Where two of the `distance + 2` segments of a text of `chars` characters
/// may be in one of `own` at most `distance` edits apart, with their ranks: two
/// places are enough for some pair of segments, whatever the edits.
///
/// Take away one from the edits in each segment: the sums over the first
/// segments end at -2 or less, and go down by one at a time. Let `i` be the
/// segment where they first reach -1 and `j` where they first reach -2. No edit
/// is in either, `i` are before `i`, `j - i - 1` between the two, and at most
/// `distance - j + 1` after `j`: each shifts what follows by one at most.
#[allow(clippy::cast_possible_wrap, clippy::cast_sign_loss)] // All below 128.
fn for_each_couple(
    (chars, own): (usize, usize),
    distance: usize,
    visit: &mut dyn FnMut((usize, usize), [Range<usize>; 2]),
) {
    let count = distance + 2;
    let longer = own as isize - chars as isize;
    for last in 1..count {
        let end = segment(chars, count, last);
        let (before, after) = ((last - 1) as isize, (count - 1 - last) as isize);
        for shift in (longer - after).max(-before)..=(longer + after).min(before) {
            let start = end.start as isize + shift;
            if start < 0 || start as usize + end.len() > own {
                continue;
            }
            let end = start as usize..start as usize + end.len();
            for first in 0..last {
                let from = segment(chars, count, first);
                let (first_most, between) = (first as isize, (last - first - 1) as isize);
                for shift in (shift - between).max(-first_most)..=(shift + between).min(first_most)
                {
                    let start = from.start as isize + shift;
                    if start < 0 || start as usize + from.len() > end.start {
                        continue;
                    }
                    let from = start as usize..start as usize + from.len();
                    visit((first, last), [from, end.clone()]);
                }
            }
        }
    }
}

/// Hashes of the prefixes of a text of 1 to [`MAX_EDIT_CHARS`] characters,
/// which give the hash of any substring at once.
struct Rolling {
    prefixes: [u64; MAX_EDIT_CHARS + 1],
    len: usize,
}

/// Powers of [`MULTIPLIER`].
const POWERS: [u64; MAX_EDIT_CHARS + 1] = {
    let mut powers = [1u64; MAX_EDIT_CHARS + 1];
    let mut index = 1;
    while index < powers.len() {
        powers[index] = powers[index - 1].wrapping_mul(MULTIPLIER);
        index += 1;
    }
    powers
};

impl Rolling {
    fn new(text: &str) -> Option<Self> {
        let mut prefixes = [0u64; MAX_EDIT_CHARS + 1];
        let mut len = 0;
        for character in text.chars() {
            let next = prefixes[len]
                .wrapping_mul(MULTIPLIER)
                .wrapping_add(u64::from(u32::from(character)) + 1);
            len += 1;
            *prefixes.get_mut(len)? = next;
        }
        (len > 0).then_some(Self { prefixes, len })
    }

    fn hash(&self, range: Range<usize>) -> u64 {
        let before = self.prefixes[range.start].wrapping_mul(POWERS[range.len()]);
        self.prefixes[range.end].wrapping_sub(before)
    }

    /// The hashes of the texts left by removing `removed` characters, for each
    /// choice of their places.
    fn for_each_shortened(&self, removed: usize, visit: &mut dyn FnMut(u64)) {
        self.shorten(0, 0, removed, visit);
    }

    /// [`Self::for_each_shortened`] after a text of hash `kept`, from the
    /// character at `from`.
    fn shorten(&self, kept: u64, from: usize, removed: usize, visit: &mut dyn FnMut(u64)) {
        let append = |to: usize| {
            kept.wrapping_mul(POWERS[to - from])
                .wrapping_add(self.hash(from..to))
        };
        if removed == 0 {
            visit(append(self.len));
            return;
        }
        for place in from..=self.len - removed {
            self.shorten(append(place), place + 1, removed - 1, visit);
        }
    }
}

pub(super) fn mix(value: u64) -> u64 {
    let value = (value ^ (value >> 32)).wrapping_mul(MULTIPLIER);
    value ^ (value >> 29)
}

/// What the keys of a group start from: only its records share one.
fn group_partition(partition: u64, group: u32) -> u64 {
    mix(partition ^ mix(u64::from(group) + 1))
}

fn class_seed(partition: u64, class: u64) -> u64 {
    mix(partition ^ (class << 32))
}

fn ranked_seed(partition: u64, size: usize, rank: usize) -> u64 {
    mix(partition ^ (1 << 63 | (size as u64) << 32 | (rank as u64) << 48))
}

fn trigram_key(seed: u64, trigram: u64) -> u64 {
    mix(seed.wrapping_add(trigram))
}

fn segment_seed(partition: u64, chars: usize, distance: usize) -> u64 {
    mix(!partition ^ ((chars as u64) << 32 | (distance as u64) << 48))
}

fn shortened_seed(partition: u64, longest: usize, longer: bool) -> u64 {
    mix(!partition ^ (1 << 63 | (longest as u64) << 32 | u64::from(longer) << 48))
}

fn couple_seed(partition: u64, chars: usize, distance: usize) -> u64 {
    mix(!partition ^ (1 << 62 | (chars as u64) << 32 | (distance as u64) << 48))
}

/// The key of two segments of these ranks, below 16, and hashes.
fn couple_key(seed: u64, (first, last): (usize, usize), (before, after): (u64, u64)) -> u64 {
    segment_key(seed, first << 4 | last, mix(before).wrapping_add(after))
}

/// The key of two trigrams of a set of `size`, at these ranks, below 64.
fn pair_key(
    partition: u64,
    size: usize,
    (before, rank): (usize, usize),
    (first, trigram): (u64, u64),
) -> u64 {
    let seed = ranked_seed(partition, size, 1 << 13 | before << 6 | rank);
    trigram_key(seed, mix(first).wrapping_add(trigram))
}

/// Pairs of `count` parts.
fn together(count: usize) -> usize {
    count * count.saturating_sub(1) / 2
}

/// Ways to choose `count` of `len` places, at most [`usize::MAX`].
fn subsets(len: usize, count: usize) -> usize {
    (0..count).fold(1usize, |ways, chosen| {
        ways.saturating_mul(len - chosen) / (chosen + 1)
    })
}

fn segment_key(seed: u64, rank: usize, hash: u64) -> u64 {
    mix(seed.wrapping_add(hash) ^ (rank as u64) << 56)
}

/// The bucket of a key among `mask + 1`, a power of two.
#[allow(clippy::cast_possible_truncation)]
fn bucket(key: u64, mask: usize) -> usize {
    (key.wrapping_mul(MULTIPLIER) >> 32) as usize & mask
}

pub(super) fn frequency_slot(trigram: u64) -> usize {
    (trigram.wrapping_mul(MULTIPLIER) >> (64 - FREQUENCY_BITS)) as usize
}

#[cfg(test)]
mod tests {
    use super::*;
    use univo_core::{
        FieldPath, Map, Schema, Text, TextMode, Value, full_edit_similarity, lexical_similarity,
        prepare,
    };

    struct Random(u64);

    impl Random {
        fn below(&mut self, bound: usize) -> usize {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            usize::try_from(self.0 % bound as u64).unwrap()
        }
    }

    fn store(texts: &[(usize, String)]) -> (RecordStore, LexicalIndex) {
        store_of(TextMode::Hybrid, texts)
    }

    fn store_of(mode: TextMode, texts: &[(usize, String)]) -> (RecordStore, LexicalIndex) {
        let text = Text {
            mode,
            ..Text::default()
        };
        let schema = Schema::builder()
            .partition_by(FieldPath::parse("tenant").unwrap())
            .text(FieldPath::parse("name").unwrap(), text)
            .build()
            .unwrap();
        let records = texts
            .iter()
            .map(|(tenant, name)| {
                let value = Map::new(vec![
                    ("tenant".into(), Value::Str(format!("t{tenant}"))),
                    ("name".into(), Value::Str(name.clone())),
                ])
                .unwrap();
                prepare(&schema, &Value::Map(value)).unwrap()
            })
            .collect();
        let mut store = RecordStore::new(schema, usize::MAX);
        store.append(records).unwrap();
        let index = LexicalIndex::new(&store, 0).unwrap();
        (store, index)
    }

    /// Families of texts a few edits, or a few swapped words, apart: of
    /// every length up to beyond the edit limit, over a small alphabet for
    /// segments to repeat, blank ones included.
    fn families(random: &mut Random, count: usize) -> Vec<(usize, String)> {
        let alphabet = ['a', 'b', 'c', 'é', ' ', '1'];
        let mut texts = Vec::new();
        while texts.len() < count {
            let length = random.below(72);
            let letters = 2 + random.below(alphabet.len() - 1);
            let base: Vec<char> = (0..length)
                .map(|_| alphabet[random.below(letters)])
                .collect();
            for _ in 0..4 {
                let mut text = base.clone();
                if random.below(4) == 0 && length > 0 {
                    text.rotate_left(random.below(length));
                }
                for _ in 0..random.below(2 + length / 4) {
                    let at = random.below(text.len() + 1);
                    let letter = alphabet[random.below(alphabet.len())];
                    match random.below(3) {
                        0 => text.insert(at, letter),
                        1 if at < text.len() => text[at] = letter,
                        _ if at < text.len() => drop(text.remove(at)),
                        _ => text.push(letter),
                    }
                }
                texts.push((random.below(8) / 7, text.into_iter().collect()));
            }
        }
        texts
    }

    /// Records each text stands for, for too many to share its segments.
    const MANY: usize = 1 << 20;
    const THRESHOLDS: [f32; 8] = [0.6, 0.7, 0.75, 0.799_999, 0.8, 0.9, 0.95, 1.0];

    /// Every record as a query, from slot 0 and from the slot after it: the
    /// join finds what scoring every record finds. Returns the matches between
    /// different records.
    fn check(store: &RecordStore, index: &LexicalIndex, join: &LexicalJoin) -> usize {
        let mut matches = 0;
        let threshold = join.threshold;
        let records = store.records();
        for (slot, query) in records.iter().enumerate() {
            let expected: Vec<_> = indexed_text(query.into(), 0)
                .into_iter()
                .flat_map(|own| {
                    records.iter().enumerate().filter_map(move |(slot, other)| {
                        let found = indexed_text(other.into(), 0)?;
                        let (similarity, signal) = if index.rule == Rule::Edit {
                            let similarity = full_edit_similarity(own.text, found.text);
                            (similarity, univo_core::Signal::EditDistance)
                        } else {
                            lexical_similarity(own.kept(), found.kept())
                        };
                        (store.is_active(slot)
                            && other.partition() == query.partition()
                            && similarity >= threshold)
                            .then_some(LexicalMatch {
                                slot,
                                similarity,
                                signal,
                            })
                    })
                })
                .collect();
            for from in [0, slot + 1] {
                let search = (query.into(), Some(slot));
                let found = join.search_from(index, store, search, threshold, usize::MAX, from);
                // Long texts by edit distance may be left to the index.
                assert!(found.is_some() || index.rule == Rule::Edit && join.long.is_none());
                let found = found.unwrap_or_else(|| {
                    let found = index.search_from(store, query.into(), threshold, usize::MAX, from);
                    let mut found = found.unwrap();
                    found.matches.sort_by_key(|found| found.slot);
                    found
                });
                let later: Vec<_> = expected
                    .iter()
                    .filter(|found| found.slot >= from)
                    .copied()
                    .collect();
                assert_eq!(found.matches, later, "{query:?} {threshold} from {from}");
                assert!(!found.truncated);
            }
            matches += expected.iter().filter(|found| found.slot != slot).count();
        }
        matches
    }

    #[test]
    fn the_limits_say_what_the_bounds_do() {
        let mut random = Random(0xA076_1D64_78BD_642F);
        let mut admitted = [0usize; 2];
        for (threshold, rule) in THRESHOLDS
            .into_iter()
            .chain([0.699_999_3, 0.879_999_1])
            .flat_map(|threshold| [(threshold, Rule::Larger), (threshold, Rule::Edit)])
        {
            let limits = Limits::new(threshold, rule);
            for _ in 0..1_000 {
                let mut text = |near: Option<usize>| {
                    let chars = near.map_or(1 + random.below(70), |chars| {
                        (chars + random.below(12)).saturating_sub(6).max(1)
                    });
                    let mut characters = [0; BUCKETS];
                    for _ in 0..chars {
                        characters[random.below(BUCKETS)] += 1;
                    }
                    let trigrams = 1 + random.below(chars + 2);
                    (chars, trigrams, characters)
                };
                let (chars, trigrams, characters) = text(None);
                let others: [_; BATCH] = std::array::from_fn(|_| text(Some(chars)));
                let alone: [[u8; 2]; BATCH] = std::array::from_fn(|_| {
                    let most = 1 + random.below(60);
                    [0; 2].map(|_| u8::try_from(random.below(most)).unwrap())
                });
                let entries = others.map(|(chars, trigrams, _)| Entry {
                    signature: 0,
                    chars: u32::try_from(chars).unwrap(),
                    trigrams: u32::try_from(trigrams).unwrap(),
                    ..Entry::default()
                });
                let most = limits.of(chars, trigrams);
                let (sets, texts) = most.admit(&entries, &alone);
                for (place, (other, alone)) in others.iter().zip(alone).enumerate() {
                    let sketch = |chars, trigrams, characters| Sketch {
                        rule,
                        chars,
                        trigrams,
                        characters,
                    };
                    let expected = sketch(chars, trigrams, &characters).may_reach(
                        &sketch(other.0, other.1, &other.2),
                        alone,
                        threshold,
                    );
                    let [sets, texts] = [sets, texts].map(|found| found >> place & 1 == 1);
                    assert!(sets || texts || !expected);
                    if most.exact && other.0 <= MAX_EDIT_CHARS {
                        let bag = short_bag_distance(&characters, &other.2);
                        let near = texts && 3 * bag <= most.edits[other.0];
                        assert_eq!(sets || near, expected, "{chars} {other:?} {threshold}");
                        admitted[usize::from(expected)] += 1;
                    }
                }
            }
        }
        assert!(admitted.iter().all(|&count| count > 10_000), "{admitted:?}");
    }

    #[test]
    fn the_join_finds_what_scoring_every_pair_finds() {
        let mut random = Random(0x2545_F491_4F6C_DD1D);
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(4)
            .build()
            .unwrap();
        for threshold in THRESHOLDS {
            let texts = families(&mut random, 360);
            let (store, index) = store(&texts);
            let join = LexicalJoin::build(
                &index,
                &store,
                threshold,
                (&|slot| store.is_active(slot), 1),
                1,
            )
            .unwrap();
            let shared = pool
                .install(|| {
                    LexicalJoin::build(
                        &index,
                        &store,
                        threshold,
                        (&|slot| store.is_active(slot), 1),
                        1,
                    )
                })
                .unwrap();
            assert_eq!(join.starts, shared.starts);
            assert_eq!(join.slots, shared.slots);
            let entries: usize = index.outlines.iter().map(|e| join.entries_of(e)).sum();
            assert_eq!(entries, join.slots.len());
            let matches = check(&store, &index, &join);
            assert!(matches > 10, "{threshold}: {matches}");
        }
    }

    /// The lengths, then the sizes, that `join` files under two parts at once.
    fn filed_together(join: &LexicalJoin) -> [usize; 2] {
        let segments = join.coupled.iter().filter(|&&distances| distances != 0);
        let sets = join.paired.iter().filter(|&&paired| paired);
        [segments.count(), sets.count()]
    }

    #[test]
    fn two_segments_are_intact_where_they_are_looked_for() {
        let mut random = Random(0x8EBC_6AF0_9C88_C6E3);
        let letter =
            |random: &mut Random| char::from(b'a' + u8::try_from(random.below(3)).unwrap());
        let mut found = 0;
        for _ in 0..60_000 {
            let distance = 1 + random.below(MOST_COUPLED);
            let chars = distance + 2 + random.below(30);
            let filed: Vec<char> = (0..chars).map(|_| letter(&mut random)).collect();
            let mut own = filed.clone();
            // As many edits as allowed, often side by side.
            let mut at = 0;
            for _ in 0..distance {
                at = match random.below(3) {
                    0 => (at + 1).min(own.len()),
                    _ => random.below(own.len() + 1),
                };
                match random.below(3) {
                    0 => own.insert(at, letter(&mut random)),
                    1 if at < own.len() => own[at] = letter(&mut random),
                    _ if at < own.len() => drop(own.remove(at)),
                    _ => own.push(letter(&mut random)),
                }
            }
            if own.is_empty() {
                continue;
            }
            let mut met = false;
            for_each_couple(
                (chars, own.len()),
                distance,
                &mut |(first, last), [a, b]| {
                    assert!(first < last && a.end <= b.start && b.end <= own.len());
                    let same = |rank, at: &Range<usize>| {
                        filed[segment(chars, distance + 2, rank)] == own[at.clone()]
                    };
                    met |= same(first, &a) && same(last, &b);
                },
            );
            assert!(met, "{filed:?} {own:?} {distance}");
            found += 1;
        }
        assert!(found > 50_000);
    }

    #[test]
    fn keys_of_two_segments_or_trigrams_lose_no_match() {
        let mut random = Random(0x5895_67A3_0F1C_44D7);
        let (mut kinds, mut matches) = ([0; 2], 0);
        for mode in [TextMode::Hybrid, TextMode::Edit] {
            for threshold in THRESHOLDS {
                let (store, index) = store_of(mode, &families(&mut random, 240));
                let join = LexicalJoin::build(&index, &store, threshold, (&|_| true, MANY), 1);
                let join = join.unwrap();
                for (kind, count) in kinds.iter_mut().zip(filed_together(&join)) {
                    *kind += count;
                }
                let entries: usize = index.outlines.iter().map(|e| join.entries_of(e)).sum();
                assert_eq!(entries, join.slots.len());
                matches += check(&store, &index, &join);
            }
        }
        assert!(matches > 1_000, "{matches}");
        assert!(kinds.iter().all(|&count| count > 60), "{kinds:?}");
    }

    #[test]
    fn searches_done_ahead_find_what_each_does() {
        let mut random = Random(0xC2B2_AE3D_27D4_EB4F);
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(4)
            .build()
            .unwrap();
        for (mode, linked) in [
            (TextMode::Hybrid, false),
            (TextMode::Hybrid, true),
            (TextMode::Edit, false),
            (TextMode::Edit, true),
        ] {
            // Long texts paired beforehand, then left to the index.
            for (threshold, share, effort) in [(0.7, MANY, 1), (0.8, MANY, 1), (0.8, MANY, 0)] {
                // More than one task of slots; some have no text.
                let mut texts = families(&mut random, 320);
                texts.extend(long_families(&mut random, 40, 60));
                let blank = (0, String::new());
                let mut texts: Vec<_> = texts
                    .into_iter()
                    .flat_map(|text| std::iter::once(text).chain(vec![blank.clone(); 6]))
                    .collect();
                // Those alike in both sources.
                for last in (1..texts.len()).rev() {
                    texts.swap(last, random.below(last + 1));
                }
                assert!(texts.len() > TASK_RECORDS);
                let (mut store, _) = store_of(mode, &texts[..0]);
                let (records, _) = store_of(mode, &texts);
                let mut records = records.records().to_vec();
                let later = records.split_off(1_100);
                store.append(records).unwrap();
                if linked {
                    store.begin_second();
                }
                store.append(later).unwrap();
                for slot in (0..store.len()).step_by(11) {
                    store.deactivate(slot);
                }
                let index = LexicalIndex::new(&store, 0).unwrap();
                let from = store.second().unwrap_or(0);
                let build = |most| {
                    let source = (&index, &store, threshold);
                    let active = |slot: usize| store.is_active(slot);
                    let all = (Vec::new(), from, None);
                    LexicalJoin::build_ahead(source, (&active, share), effort, all, most).unwrap()
                };
                let whole = build(usize::MAX);
                assert!(whole.ahead.is_none() && !whole.one_way);
                let ahead = [build(700), pool.install(|| build(1_000))];
                let (mut matches, mut left) = (0, 0);
                for join in &ahead {
                    assert!(join.ahead.is_some() && join.parts.entries.len() > 2);
                    assert_eq!(join.one_way, effort > 0 && !linked);
                    for slot in store.active_slots().filter(|&slot| slot < from || !linked) {
                        let query = (store.record(slot), Some(slot));
                        let later = store.partners_from(slot);
                        let search = |join: &LexicalJoin, most| {
                            join.search_from(&index, &store, query, threshold, most, later)
                        };
                        let found = search(join, usize::MAX);
                        let expected = search(&whole, usize::MAX);
                        assert_eq!(found.is_some(), expected.is_some());
                        let (Some(found), Some(expected)) = (found, expected) else {
                            left += 1;
                            continue;
                        };
                        assert_eq!(found.matches, expected.matches);
                        matches += found.matches.len();
                        // Beyond the work limit, or for other records than the
                        // later ones, a search is left to the index.
                        assert!(found.entries_read == 0 || search(join, 0).is_none());
                        let every = join.candidates(&index, query, usize::MAX, 0);
                        assert!(every.is_none());
                    }
                }
                assert!(matches > 40, "{matches}");
                if effort == 1 {
                    assert_eq!(left, 0);
                } else if mode == TextMode::Edit {
                    assert!(left > 0);
                }
            }
        }
    }

    #[test]
    fn segments_are_not_filed_by_two_where_that_reads_as_much() {
        // A number inside a sentence: two segments of the sentence are in every
        // text, as one is. Where one part varies with it, two spare a lot.
        let mut random = Random(0x5851_F42D_4C95_7F2D);
        for mode in [TextMode::Hybrid, TextMode::Edit] {
            let texts: Vec<_> = (0..3_000)
                .map(|_| {
                    let number = random.below(10_000_000);
                    let text = format!("invoice number {number:07} payment received");
                    (0, text)
                })
                .collect();
            let (store, index) = store_of(mode, &texts);
            let build = |store: &RecordStore, index: &LexicalIndex, threshold| {
                let all = (Vec::new(), 0, None);
                let source = (index, store, threshold);
                LexicalJoin::build_ahead(source, (&|_| true, MANY), 1, all, 1 << 21).unwrap()
            };
            let join = build(&store, &index, 0.95);
            assert_eq!(filed_together(&join)[0], 0);
            let (store, index) = store_of(mode, &families(&mut random, 600));
            let join = build(&store, &index, 0.8);
            assert!(filed_together(&join)[0] > 0);
        }
    }

    #[test]
    fn searches_that_find_too_many_pairs_are_not_done_ahead() {
        let mut random = Random(0x9E37_79B9_7F4A_7C15);
        for mode in [TextMode::Hybrid, TextMode::Edit] {
            // The copies of one name: as many pairs as may be kept, or more.
            for (copies, is_kept) in [(40, true), (400, false)] {
                let mut texts = families(&mut random, 300);
                texts.extend(vec![(0, "unknown company name".to_owned()); copies]);
                let (store, index) = store_of(mode, &texts);
                let build = |most| {
                    let source = (&index, &store, 0.8);
                    let all = (Vec::new(), 0, None);
                    LexicalJoin::build_ahead(source, (&|_| true, MANY), 1, all, most).unwrap()
                };
                let (join, whole) = (build(1 << 20), build(usize::MAX));
                assert_eq!(join.ahead.is_some(), is_kept, "{} records", store.len());
                for slot in 0..store.len() {
                    let search = |join: &LexicalJoin| {
                        let query = (store.record(slot), Some(slot));
                        let later = store.partners_from(slot);
                        join.search_from(&index, &store, query, 0.8, usize::MAX, later)
                    };
                    let (found, expected) = (search(&join).unwrap(), search(&whole).unwrap());
                    assert_eq!(found.matches, expected.matches);
                }
            }
        }
    }

    #[test]
    fn a_join_for_a_few_queries_serves_them_as_one_of_all() {
        let mut random = Random(0xA24B_AED4_963E_E407);
        for (mode, threshold) in [
            (TextMode::Hybrid, 0.7),
            (TextMode::Edit, 0.7),
            (TextMode::Hybrid, 0.88),
        ] {
            let (store, index) = store_of(mode, &families(&mut random, 1_200));
            let queries: Vec<u32> = (0..1_200).step_by(40).collect();
            let filed = |slot: usize| !slot.is_multiple_of(3);
            let all = LexicalJoin::among(&index, &store, threshold, &filed, 1).unwrap();
            let few = LexicalJoin::asked_by(&index, &store, threshold, &filed, &queries).unwrap();
            assert!(few.slots.len() * 2 < all.slots.len());
            let mut matches = 0;
            for slot in queries {
                let query = (store.record(slot as usize), Some(slot as usize));
                let search = |join: &LexicalJoin| {
                    let found = join.search_from(&index, &store, query, threshold, usize::MAX, 0);
                    found.unwrap().matches
                };
                assert_eq!(search(&few), search(&all));
                matches += search(&few).len();
            }
            assert!(matches > 20, "{matches}");
        }
    }

    #[test]
    fn a_join_by_group_finds_every_match_of_a_group() {
        let mut random = Random(0x9E37_79B9_7F4A_7C15);
        for (mode, threshold) in [
            (TextMode::Hybrid, 0.7),
            (TextMode::Edit, 0.7),
            (TextMode::Edit, 0.88),
            (TextMode::Hybrid, 0.88),
        ] {
            let mut texts = families(&mut random, 600);
            texts.retain(|(_, text)| text.chars().count() <= 48);
            let (store, index) = store_of(mode, &texts);
            let groups: Vec<u32> = (0u32..)
                .take(store.len())
                .map(|slot| slot / 2 % 3)
                .collect();
            let filed = |slot: usize| !slot.is_multiple_of(11);
            let within = |groups| LexicalJoin::within(&index, &store, threshold, &filed, groups);
            let join = within(groups.clone()).unwrap();
            let mut matches = 0;
            for (left, query) in store.records().iter().enumerate() {
                let Some(own) = indexed_text(query.into(), 0) else {
                    continue;
                };
                let text = own.text;
                let mut compared = Compared::new(index.rule, own);
                for group in 0..3 {
                    let found = join.candidates_within(&index, query.into(), group);
                    assert!(found.is_sorted());
                    for (right, other) in store.records().iter().enumerate() {
                        let Some(other_text) = indexed_text(other.into(), 0) else {
                            continue;
                        };
                        let other_text = (other_text, index.outlines.entry(right));
                        let chars = text.chars().count();
                        let expected = filed(right)
                            && groups[right] == group
                            && query.partition() == other.partition()
                            && compared.reaching(other_text, chars, threshold).is_some();
                        if expected {
                            matches += usize::from(left != right);
                            assert!(
                                found.contains(&u32::try_from(right).unwrap()),
                                "{left} {right} {text:?}"
                            );
                        }
                    }
                }
            }
            assert!(matches > 100, "{matches}");
        }
        // A text of its own length has no key.
        let (store, index) = store_of(TextMode::Edit, &[(0, "ab cd ".repeat(40))]);
        assert!(LexicalJoin::within(&index, &store, 0.8, &|_| true, vec![0]).is_none());
    }

    /// Families of texts of up to `most` characters, a few edits apart, of
    /// words that many share.
    fn edited_families(random: &mut Random, count: usize, most: usize) -> Vec<(usize, String)> {
        let words = [
            "the", "report", "année", "of", "漢字", "market", "said", "1999",
        ];
        let mut texts = Vec::new();
        while texts.len() < count {
            let length = 1 + random.below(most);
            let mut base: Vec<char> = Vec::new();
            while base.len() < length {
                let number = random.below(4).pow(3).to_string();
                let word = words[random.below(words.len())];
                base.extend(if random.below(3) == 0 { &number } else { word }.chars());
                base.push(' ');
            }
            base.truncate(length);
            for _ in 0..4 {
                let mut text = base.clone();
                let copied = random.below(3) == 0;
                let edits = if copied {
                    0
                } else {
                    random.below(2 + length / 6)
                };
                for _ in 0..edits {
                    let at = random.below(text.len());
                    match random.below(3) {
                        0 => text.insert(at, 'x'),
                        1 if text.len() > 1 => drop(text.remove(at)),
                        _ => text[at] = 'e',
                    }
                }
                texts.push((random.below(8) / 7, text.into_iter().collect()));
            }
        }
        texts
    }

    #[test]
    fn edits_are_found_as_scoring_every_pair_does() {
        std::thread::scope(|scope| {
            for threshold in THRESHOLDS.into_iter().chain([0.85]) {
                for most in [90, 300] {
                    scope.spawn(move || check_edits(threshold, most));
                }
            }
        });
    }

    fn check_edits(threshold: f32, most: usize) {
        let mut random = Random(0x94D0_49BB_1331_11EB ^ u64::from(threshold.to_bits()));
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(4)
            .build()
            .unwrap();
        let mut texts = edited_families(&mut random, 160, most);
        // More of a character than a count holds.
        for length in [500, 520, 560] {
            texts.push((0, "ab".repeat(length)));
            texts.push((0, "a".repeat(length)));
        }
        let (store, index) = store_of(TextMode::Edit, &texts);
        let build = |filed: &(dyn Fn(usize) -> bool + Sync), effort| {
            LexicalJoin::build(&index, &store, threshold, (filed, 1), effort)
        };
        // The index alone, with bounds that let through every match.
        let mut block = super::super::TextBlock::default();
        let slots: Vec<u32> = (0u32..).take(store.len()).collect();
        index.fill(&mut block, &slots, false);
        let queries: Vec<usize> = (0..store.len()).step_by(7).collect();
        index.release_lists();
        let lists = index.lists_for(&store, &queries, usize::MAX).unwrap();
        for &left in &queries {
            let query = store.record(left);
            let text = indexed_text(query, 0).map_or("", |found| found.text);
            let mut expected = Vec::new();
            for (right, other) in store.records().iter().enumerate() {
                let Some(Indexed {
                    text: other_text, ..
                }) = indexed_text(other.into(), 0)
                else {
                    continue;
                };
                let similarity = full_edit_similarity(text, other_text);
                if text.is_empty() || similarity < threshold {
                    continue;
                }
                assert!(index.may_reach(left, right, threshold));
                let (signatures, sizes) = block.read(|place| right + place);
                let most = index.most_similar_block(left, (&signatures, &sizes));
                assert!(most[0] >= threshold);
                if query.partition() == other.partition() {
                    expected.push((right, similarity));
                }
            }
            for found in [
                index.search_from(&store, query, threshold, usize::MAX, 0),
                index.search_lists(&lists, &store, query, threshold, usize::MAX, 0),
            ] {
                let found = found.unwrap().matches;
                let mut found: Vec<_> = found.iter().map(|m| (m.slot, m.similarity)).collect();
                found.sort_by_key(|&(slot, _)| slot);
                assert_eq!(found, expected);
            }
        }

        // With pairs of long texts found beforehand, then without:
        // the index finds them.
        let mut matches = Vec::new();
        for effort in [1, 0] {
            if let Some(join) = build(&|_| true, effort) {
                let paired = effort == 1 && threshold >= 0.7;
                assert_eq!(join.long.is_some(), paired, "{threshold}");
                matches.push(check(&store, &index, &join));
            }
        }
        let same = matches
            .iter()
            .all(|&count| count == matches[0] && count > 4);
        assert!(same, "{threshold} {most}: {matches:?}");
        // In parallel, and without some records.
        if threshold >= 0.7 {
            let join = build(&|_| true, 1).unwrap();
            let shared = pool.install(|| build(&|slot| slot % 3 != 0, 1)).unwrap();
            for (slot, query) in store.records().iter().enumerate() {
                if slot % 3 == 0 {
                    continue;
                }
                let search = |join: &LexicalJoin| {
                    let query = (query.into(), Some(slot));
                    let found = join.search_from(&index, &store, query, threshold, usize::MAX, 0);
                    found.unwrap().matches
                };
                let mut expected = search(&join);
                expected.retain(|found| found.slot % 3 != 0);
                assert_eq!(search(&shared), expected);
            }
        }
    }

    #[test]
    fn as_many_edits_as_allowed_spread_evenly_leave_a_pair_to_find() {
        // They change every substring but in one part of the text.
        let mut random = Random(0xD6E8_FEB8_6659_FD93);
        for threshold in [0.7, 0.8, 0.85, 0.9, 0.95] {
            let mut texts = Vec::new();
            for length in (65..=160).step_by(3) {
                let letters = |random: &mut Random, from: char| {
                    char::from_u32(from as u32 + u32::try_from(random.below(26)).unwrap()).unwrap()
                };
                let base: Vec<char> = (0..length).map(|_| letters(&mut random, 'a')).collect();
                let edits = super::super::most_edits(length, f64::from(threshold));
                let apart = length / (edits + 1);
                // The part left alone: at the start, at the end or within.
                let left = random.below(edits + 1);
                let mut text = base.clone();
                for edit in 0..edits {
                    // `apart - 1` letters between two edits, and before the
                    // first or after the last; the rest around the part left.
                    let place = if edit < left {
                        (edit + 1) * apart - 1
                    } else {
                        length - (edits - edit) * apart
                    };
                    text[place] = letters(&mut random, 'α');
                }
                if length % 2 == 0 {
                    // Removed: the other text is as much longer.
                    text.retain(char::is_ascii);
                }
                texts.push((0, base.into_iter().collect()));
                texts.push((0, text.into_iter().collect()));
            }
            let (store, index) = store_of(TextMode::Edit, &texts);
            let join = LexicalJoin::build(&index, &store, threshold, (&|_| true, 1), 1).unwrap();
            assert!(join.long.is_some());
            // Each text and its edited copy, from both sides.
            assert_eq!(check(&store, &index, &join), texts.len(), "{threshold}");
            for (slot, query) in store.records().iter().enumerate() {
                let found = index.search_from(&store, query.into(), threshold, usize::MAX, 0);
                let mut found: Vec<_> = found.unwrap().matches.iter().map(|m| m.slot).collect();
                found.sort_unstable();
                assert_eq!(found, [slot & !1, slot | 1], "{threshold}");
            }
        }
    }

    #[test]
    fn short_texts_are_all_compared() {
        // Every text of up to four letters among two, where segments have
        // one or two characters.
        let texts: Vec<_> = (1..=4u32)
            .flat_map(|length| {
                (0..2usize.pow(length)).map(move |bits| {
                    let text = (0..length).map(|i| if bits >> i & 1 == 0 { 'a' } else { 'b' });
                    (0, text.collect())
                })
            })
            .collect();
        let (store, index) = store(&texts);
        let all = |slot| store.is_active(slot);
        for (threshold, share) in THRESHOLDS.into_iter().flat_map(|t| [(t, 1), (t, MANY)]) {
            let join = LexicalJoin::build(&index, &store, threshold, (&all, share), 1).unwrap();
            check(&store, &index, &join);
        }
    }

    #[test]
    fn codes_a_few_edits_apart_are_found_by_their_shortened_texts() {
        let mut random = Random(0xD1B5_4A32_D192_ED03);
        let letters: Vec<char> = "abcdé0123 -".chars().collect();
        for threshold in THRESHOLDS {
            let mut texts = Vec::new();
            while texts.len() < 400 {
                let length = 3 + random.below(11);
                let base: Vec<char> = (0..length)
                    .map(|_| letters[random.below(letters.len())])
                    .collect();
                for _ in 0..5 {
                    let mut text = base.clone();
                    for _ in 0..random.below(5) {
                        let at = random.below(text.len());
                        let letter = letters[random.below(letters.len())];
                        match random.below(3) {
                            0 => text.insert(at, letter),
                            1 if text.len() > 1 => drop(text.remove(at)),
                            _ => text[at] = letter,
                        }
                    }
                    texts.push((random.below(8) / 7, text.into_iter().collect()));
                }
            }
            let (store, index) = store(&texts);
            let all = |slot| store.is_active(slot);
            let join = LexicalJoin::build(&index, &store, threshold, (&all, MANY), 1).unwrap();
            let matches = check(&store, &index, &join);
            assert!(matches > 10, "{threshold}: {matches}");
            let shortened = join.shortened.iter().filter(|&&found| found).count();
            assert_eq!(shortened > 0, threshold <= 0.8, "{threshold}");
            // Few texts are found faster by their segments.
            let few = LexicalJoin::build(&index, &store, threshold, (&all, 1), 1).unwrap();
            assert!(!few.shortened.contains(&true));
        }
    }

    #[test]
    fn a_text_is_shortened_in_every_way() {
        let text = Rolling::new("abcab").unwrap();
        let hash = |text: &str| Rolling::new(text).map_or(0, |text| text.prefixes[text.len]);
        for (removed, left) in [
            (0, vec!["abcab"]),
            (1, vec!["bcab", "acab", "abab", "abcb", "abca"]),
            (4, vec!["a", "b", "c", "a", "b"]),
            (5, vec![""]),
        ] {
            let mut found = Vec::new();
            text.for_each_shortened(removed, &mut |hash| found.push(hash));
            let mut left: Vec<u64> = left.into_iter().map(hash).collect();
            assert_eq!(found.len(), subsets(5, removed));
            found.sort_unstable();
            left.sort_unstable();
            assert_eq!(found, left);
        }
    }

    /// Families of texts of 20 to 400 characters, a few words apart: of few
    /// words for unrelated ones to share trigrams.
    fn long_families(random: &mut Random, count: usize, most: usize) -> Vec<(usize, String)> {
        let syllables = [
            "ka", "lo", "mi", "né", "ra", "to", "vi", "su", "dor", "pel", "9",
        ];
        let word = |random: &mut Random| -> String {
            (0..2 + random.below(2))
                .map(|_| syllables[random.below(syllables.len())])
                .collect()
        };
        let mut texts = Vec::new();
        while texts.len() < count {
            let words = 4 + random.below(most);
            let base: Vec<String> = (0..words).map(|_| word(random)).collect();
            for _ in 0..4 {
                let mut text = base.clone();
                for _ in 0..random.below(2 + words / 6) {
                    let at = random.below(text.len());
                    match random.below(3) {
                        0 => text.insert(at, word(random)),
                        1 if text.len() > 1 => drop(text.remove(at)),
                        _ => text[at] = word(random),
                    }
                }
                texts.push((random.below(8) / 7, text.join(" ")));
            }
        }
        texts
    }

    #[test]
    fn long_texts_are_paired_as_scoring_every_pair_does() {
        let mut random = Random(0x9E37_79B9_7F4A_7C15);
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(4)
            .build()
            .unwrap();
        let sorted = |join: &LexicalJoin, slot| {
            let mut partners = join.long.as_ref().unwrap().partners(slot).to_vec();
            partners.sort_unstable();
            partners
        };
        for threshold in THRESHOLDS {
            let (store, index) = store(&long_families(&mut random, 280, 60));
            let build = |filed: &(dyn Fn(usize) -> bool + Sync)| {
                LexicalJoin::build(&index, &store, threshold, (filed, 1), 1).unwrap()
            };
            let join = build(&|_| true);
            let shared = pool.install(|| build(&|_| true));
            let without = build(&|slot| slot % 3 != 0);
            let mut pairs = 0;
            for slot in 0..store.len() {
                let partners = sorted(&join, slot);
                // Each partner once, however many keys it shares.
                assert!(partners.windows(2).all(|pair| pair[0] < pair[1]));
                assert_eq!(partners, sorted(&shared, slot));
                pairs += partners.len();
                if slot % 3 == 0 {
                    assert_eq!(sorted(&without, slot), [] as [u32; 0]);
                    continue;
                }
                // Only the records filed, whatever the others.
                let query = (store.record(slot), Some(slot));
                let matches = |join: &LexicalJoin| {
                    let found = join.search_from(&index, &store, query, threshold, usize::MAX, 0);
                    found.unwrap().matches
                };
                let mut expected = matches(&join);
                expected.retain(|found| found.slot % 3 != 0);
                assert_eq!(matches(&without), expected);
            }
            let matches = check(&store, &index, &join);
            assert!(matches > 10, "{threshold}: {matches}");
            // Few other texts are left to score.
            assert!(
                pairs < matches * 2 + store.len(),
                "{threshold}: {pairs} {matches}"
            );
        }
    }

    #[test]
    fn long_texts_that_take_too_much_work_are_filed_under_rare_trigrams() {
        let mut random = Random(0xBF58_476D_1CE4_E5B9);
        for threshold in THRESHOLDS {
            // At most MAX_TRIGRAMS, for the join to serve them.
            let (store, index) = store(&long_families(&mut random, 200, 16));
            let join = LexicalJoin::build(&index, &store, threshold, (&|_| true, 1), 0).unwrap();
            assert!(join.long.is_none());
            let entries: usize = index.outlines.iter().map(|e| join.entries_of(e)).sum();
            assert_eq!(entries, join.slots.len());
            assert!(check(&store, &index, &join) > 10, "{threshold}");
        }
    }

    #[test]
    fn a_search_above_the_work_limit_is_left_to_the_index() {
        let texts = vec![(0, "acme corporation".to_owned()); 20];
        let (store, index) = store(&texts);
        let join =
            LexicalJoin::build(&index, &store, 0.8, (&|slot| store.is_active(slot), 1), 1).unwrap();
        let query = store.record(0);
        let search = |threshold, entries| {
            join.search_from(&index, &store, (query, Some(0)), threshold, entries, 0)
        };
        let found = search(0.8, usize::MAX).unwrap();
        assert_eq!(found.matches.len(), 20);
        assert!(search(0.8, found.entries_read).is_some());
        assert!(search(0.8, found.entries_read - 1).is_none());
        // Built for one threshold only.
        assert!(search(0.9, usize::MAX).is_none());
    }

    #[test]
    fn the_join_serves_high_thresholds_and_as_many_pairs_as_it_may_keep() {
        const TEXTS: usize = 6_000;
        let built = |(store, index): &(RecordStore, LexicalIndex), threshold| {
            LexicalJoin::new(index, store, threshold).is_some()
        };
        let mut texts: Vec<_> = (0..TEXTS).map(|i| (i % 3, format!("name {i}"))).collect();
        let names = store(&texts);
        assert!(built(&names, crate::search::lane_threshold(0.6)));
        assert!(built(&names, 1.0));
        assert!(!built(&names, 0.59));
        assert!(built(&store(&[]), 0.8));

        // Texts of more trigrams than keys of rare ones serve.
        let long: String = (0..200u32)
            .filter_map(|i| char::from_u32(0x4E00 + i))
            .collect();
        for (place, (_, text)) in texts.iter_mut().enumerate() {
            *text = long.chars().cycle().skip(place % 200).take(180).collect();
            text.push_str(&place.to_string());
        }
        assert!(built(&store(&texts), 0.95));
        // The same one everywhere: too many pairs to keep.
        for (tenant, text) in &mut texts {
            (*tenant, *text) = (0, long.clone());
        }
        assert!(!built(&store(&texts), 0.8));

        // Without the pairs of long texts, only shorter ones are served.
        let mut texts = vec![(0, "name 1".to_owned()); 6];
        for (_, text) in &mut texts[..2] {
            text.clone_from(&long);
        }
        let (store, index) = store(&texts);
        let join = LexicalJoin::build(&index, &store, 0.8, (&|_| true, 1), 0).unwrap();
        let search = |slot: usize| {
            let query = store.record(slot);
            join.search_from(&index, &store, (query, Some(slot)), 0.8, usize::MAX, 0)
        };
        assert!(search(1).is_none());
        assert_eq!(search(2).unwrap().matches.len(), 4);
    }

    #[test]
    fn size_classes_grow_with_the_size() {
        for size in 1..5_000 {
            assert!(size_class(size) <= size_class(size + 1), "{size}");
        }
    }

    #[test]
    fn segments_cover_the_text_in_order() {
        for chars in 1..=MAX_EDIT_CHARS {
            for distance in 0..chars {
                let mut end = 0;
                for segment in segments(chars, distance) {
                    assert_eq!(segment.start, end);
                    assert!(!segment.is_empty());
                    end = segment.end;
                }
                assert_eq!(end, chars);
            }
        }
    }
}
