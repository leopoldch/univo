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
use std::sync::atomic::{AtomicU32, Ordering};

use univo_core::{MAX_EDIT_CHARS, PreparedRecord, lexical_similarity, partition_fingerprint};
use univo_simd::exclusive_bits;

use super::long::LongPairs;
use super::{
    BATCH, Entry, LexicalIndex, LexicalMatch, LexicalSearch, SizeFilter, Sketch, Summary,
    ceil_count, edit_bands, exact, indexed_text,
};
use crate::store::RecordStore;

/// Lowest threshold the join serves: below it, texts are cut into segments
/// of one or two characters, which too many records share. A little under
/// 0.6, which the lanes of a search lower against rounding.
const MIN_THRESHOLD: f32 = 0.599;

/// Largest trigram set a query may have when long texts are not paired: with
/// more, a record is found under many keys, and the index, which skips the
/// records already read, is faster.
const MAX_TRIGRAMS: usize = 160;

/// Records counted or filed by one task.
const TASK_RECORDS: usize = 2_048;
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
    /// Largest edit distance of two texts, by the length of the longer one.
    distances: [usize; MAX_EDIT_CHARS + 1],
    /// Lengths a text of each length can match by edit similarity.
    lengths: Vec<Range<usize>>,
    /// Bit `d` is set when a text of this length is filed for distance `d`.
    filed: [u64; MAX_EDIT_CHARS + 1],
    /// Occurrences of each trigram, by hash: the order of the prefixes.
    frequencies: Vec<u32>,
    /// Where each bucket starts in `slots`, and the end of the last one.
    starts: Vec<u32>,
    slots: Vec<u32>,
    /// The pairs of long texts by Jaccard index, which have no key then;
    /// `None` when they would be too many, or left to the index.
    long: Option<LongPairs>,
}

impl LexicalJoin {
    /// The join of the active records of `index` at `threshold`, built in
    /// parallel inside a Rayon pool; `None` when the lists of the index
    /// serve the report better, or the entries exceed what a `u32` counts.
    pub(crate) fn new(index: &LexicalIndex, store: &RecordStore, threshold: f32) -> Option<Self> {
        Self::among(index, store, threshold, &|slot| store.is_active(slot))
    }

    /// [`Self::new`] over the records of `index` that `filed` keeps, all of
    /// them active: a search then finds no other record.
    pub(crate) fn among(
        index: &LexicalIndex,
        store: &RecordStore,
        threshold: f32,
        filed: &(dyn Fn(usize) -> bool + Sync),
    ) -> Option<Self> {
        if !(MIN_THRESHOLD..=1.0).contains(&threshold) {
            return None;
        }
        Self::build(index, store, threshold, filed, 1)
    }

    /// `effort` scales the work that pairing long texts may take: none in
    /// tests of what replaces it.
    fn build(
        index: &LexicalIndex,
        store: &RecordStore,
        threshold: f32,
        filed: &(dyn Fn(usize) -> bool + Sync),
        effort: usize,
    ) -> Option<Self> {
        let mut join = Self {
            threshold,
            distances: [0; MAX_EDIT_CHARS + 1],
            lengths: vec![0..0; MAX_EDIT_CHARS + 1],
            filed: [0; MAX_EDIT_CHARS + 1],
            frequencies: Vec::new(),
            starts: Vec::new(),
            slots: Vec::new(),
            long: None,
        };
        for chars in 1..=MAX_EDIT_CHARS {
            let bands = edit_bands(chars, threshold);
            let (first, last) = (bands.first()?, bands.last()?);
            join.lengths[chars] = *first.1.start()..*last.1.end() + 1;
            for (distance, lengths) in bands {
                for other in lengths {
                    join.distances[chars.max(other)] = distance;
                    join.filed[other] |= 1 << distance;
                }
            }
        }

        let frequencies = counters(1 << FREQUENCY_BITS);
        let records = store.records();
        let each = |visit: &(dyn Fn(usize, &PreparedRecord) + Sync)| {
            for_each_range(records.len(), &|range| {
                for slot in range {
                    if filed(slot) {
                        visit(slot, &records[slot]);
                    }
                }
            });
        };
        each(&|_, record| {
            if let Some((_, trigrams)) = indexed_text(record, index.field) {
                for &trigram in trigrams {
                    frequencies[frequency_slot(trigram)].fetch_add(1, Ordering::Relaxed);
                }
            }
        });
        join.frequencies = plain(frequencies);
        join.long = LongPairs::new((index, store, threshold), filed, &join.frequencies, effort);
        let long = |entry: &&Entry| entry.trigrams as usize > MAX_TRIGRAMS;
        if join.long.is_none() && index.entries.iter().filter(long).count() > index.len() / 2 {
            return None;
        }

        // One bucket for every two entries, estimated from the texts.
        let entries: usize = index
            .entries
            .iter()
            .enumerate()
            .filter(|&(slot, _)| filed(slot))
            .map(|(_, entry)| join.entries_of(entry))
            .fold(0, usize::saturating_add);
        u32::try_from(entries).ok()?;
        let buckets = (entries / 2).max(1).next_power_of_two();
        // Counted one bucket further, then summed: `starts[b + 1]` is where
        // bucket `b` starts, and filing moves it to where it ends.
        let starts = counters(buckets + 2);
        let mask = buckets - 1;
        each(&|_, record| {
            join.for_each_key(record, index.field, &mut |key| {
                starts[bucket(key, mask) + 2].fetch_add(1, Ordering::Relaxed);
            });
        });
        let mut total = 0;
        for start in &starts {
            total += start.load(Ordering::Relaxed);
            start.store(total, Ordering::Relaxed);
        }
        let slots = counters(total as usize);
        each(&|slot, record| {
            // Slots are below 2^32: the index checked it.
            #[allow(clippy::cast_possible_truncation)]
            let slot = slot as u32;
            join.for_each_key(record, index.field, &mut |key| {
                let place = starts[bucket(key, mask) + 1].fetch_add(1, Ordering::Relaxed);
                slots[place as usize].store(slot, Ordering::Relaxed);
            });
        });
        join.starts = plain(starts);
        join.starts.truncate(buckets + 1);
        join.slots = plain(slots);
        join.sort_buckets();
        Some(join)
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
            segments += distances.trailing_zeros() as usize + 1;
            distances &= distances - 1;
        }
        if trigrams > RANKED_TRIGRAMS && self.long.is_some() {
            return segments;
        }
        segments + prefix_len(trigrams, self.threshold)
    }

    /// Puts the slots of each bucket in order, whichever worker filed them.
    fn sort_buckets(&mut self) {
        use rayon::prelude::*;
        if rayon::current_thread_index().is_none() {
            // One thread filed them in order.
            return;
        }
        let mut tasks = Vec::new();
        let mut rest = self.slots.as_mut_slice();
        let buckets = self.starts.len() - 1;
        for first in (0..buckets).step_by(TASK_RECORDS) {
            let last = (first + TASK_RECORDS).min(buckets);
            let starts = &self.starts[first..=last];
            let (task, after) = rest.split_at_mut((starts[starts.len() - 1] - starts[0]) as usize);
            rest = after;
            tasks.push((starts, task));
        }
        tasks.into_par_iter().for_each(|(starts, mut slots)| {
            for bounds in starts.windows(2) {
                let (bucket, after) = slots.split_at_mut((bounds[1] - bounds[0]) as usize);
                bucket.sort_unstable();
                slots = after;
            }
        });
    }

    /// The keys `record` is filed under.
    fn for_each_key(&self, record: &PreparedRecord, field: usize, visit: &mut dyn FnMut(u64)) {
        let Some((text, trigrams)) = indexed_text(record, field) else {
            return;
        };
        let partition = partition_fingerprint(record);
        let size = trigrams.len();
        let keyed = size <= RANKED_TRIGRAMS || self.long.is_none();
        let rarest = if keyed {
            self.rarest(trigrams)
        } else {
            Vec::new()
        };
        for (rank, trigram) in rarest.into_iter().enumerate() {
            visit(if size <= RANKED_TRIGRAMS {
                trigram_key(ranked_seed(partition, size, rank), trigram)
            } else {
                trigram_key(class_seed(partition, size_class(size)), trigram)
            });
        }
        let Some(text) = Rolling::new(text) else {
            return;
        };
        let mut distances = self.filed[text.len];
        while distances != 0 {
            let distance = distances.trailing_zeros() as usize;
            distances &= distances - 1;
            let seed = segment_seed(partition, text.len, distance);
            for (rank, segment) in segments(text.len, distance).enumerate() {
                visit(segment_key(seed, rank, text.hash(segment)));
            }
        }
    }

    /// The keys under which every match of a query is filed at least once.
    fn for_each_probe(
        &self,
        partition: u64,
        text: &str,
        trigrams: &[u64],
        sizes: &SizeFilter,
        visit: &mut dyn FnMut(u64),
    ) {
        let (smallest, largest) = (*sizes.trigrams.start(), *sizes.trigrams.end());
        let keyed = smallest <= RANKED_TRIGRAMS || self.long.is_none();
        let rarest = if keyed {
            self.rarest(trigrams)
        } else {
            Vec::new()
        };
        for size in smallest.max(1)..=largest.min(RANKED_TRIGRAMS) {
            let shared = shared_trigrams(trigrams.len() + size, self.threshold);
            let own = (trigrams.len() + 1)
                .saturating_sub(shared)
                .min(rarest.len());
            let ranks = (size + 1).saturating_sub(shared).min(size);
            for rank in 0..ranks {
                let seed = ranked_seed(partition, size, rank);
                for &trigram in &rarest[..own] {
                    visit(trigram_key(seed, trigram));
                }
            }
        }
        if largest > RANKED_TRIGRAMS && self.long.is_none() {
            let first = size_class(smallest.max(RANKED_TRIGRAMS + 1));
            for class in first..=size_class(largest) {
                let seed = class_seed(partition, class);
                for &trigram in &rarest {
                    visit(trigram_key(seed, trigram));
                }
            }
        }
        let Some(text) = Rolling::new(text) else {
            return;
        };
        for chars in self.lengths[text.len].clone() {
            let distance = self.distances[text.len.max(chars)];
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
                    visit(segment_key(seed, before, hash));
                }
            }
        }
    }

    /// The rarest trigrams of a set, rarest first, as many as the Jaccard
    /// filter needs whatever the size of the other set.
    fn rarest(&self, trigrams: &[u64]) -> Vec<u64> {
        let mut ranked: Vec<(u32, u64)> = trigrams
            .iter()
            .map(|&trigram| (self.frequencies[frequency_slot(trigram)], trigram))
            .collect();
        let kept = prefix_len(trigrams.len(), self.threshold);
        if kept < ranked.len() {
            ranked.select_nth_unstable(kept);
            ranked.truncate(kept);
        }
        ranked.sort_unstable();
        ranked.into_iter().map(|(_, trigram)| trigram).collect()
    }

    /// Entries that a search for `query` reads, on average for a long text;
    /// `None` for one the join does not serve.
    pub(crate) fn entries_read(
        &self,
        index: &LexicalIndex,
        query: &PreparedRecord,
    ) -> Option<usize> {
        let Some((text, trigrams)) = indexed_text(query, index.field) else {
            return Some(0);
        };
        if trigrams.len() > MAX_TRIGRAMS && self.long.is_none() {
            return None;
        }
        let sizes = SizeFilter::new(text.chars().count(), trigrams.len(), self.threshold);
        let mask = self.starts.len() - 2;
        let mut read = match &self.long {
            Some(long) if trigrams.len() > RANKED_TRIGRAMS => long.read,
            _ => 0,
        };
        let partition = partition_fingerprint(query);
        self.for_each_probe(partition, text, trigrams, &sizes, &mut |key| {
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
        (query, slot): (&PreparedRecord, Option<usize>),
        threshold: f32,
        max_entries: usize,
        min_slot: usize,
    ) -> Option<LexicalSearch> {
        if threshold.to_bits() != self.threshold.to_bits() {
            return None;
        }
        let mut result = LexicalSearch::default();
        let Some((text, trigrams)) = indexed_text(query, index.field) else {
            return Some(result);
        };
        let chars = text.chars().count();
        let sizes = SizeFilter::new(chars, trigrams.len(), threshold);
        // Few candidates pass the bounds: those found under several keys
        // are told apart afterwards.
        let mut passed: Vec<u32> = Vec::new();
        match &self.long {
            Some(long) if *sizes.trigrams.end() > RANKED_TRIGRAMS => {
                let partners = long.partners(slot?);
                result.entries_read += partners.len();
                passed.extend(partners.iter().filter(|&&slot| slot as usize >= min_slot));
            }
            None if trigrams.len() > MAX_TRIGRAMS => return None,
            _ => {}
        }
        let mask = self.starts.len() - 2;
        let mut lists: Vec<&[u32]> = Vec::with_capacity(128);
        self.for_each_probe(
            partition_fingerprint(query),
            text,
            trigrams,
            &sizes,
            &mut |key| {
                let bucket = bucket(key, mask);
                let (start, end) = (self.starts[bucket], self.starts[bucket + 1]);
                if start < end {
                    result.entries_read += (end - start) as usize;
                    lists.push(&self.slots[start as usize..end as usize]);
                }
            },
        );
        if result.entries_read > max_entries {
            return None;
        }

        let summary = Summary::new(text, trigrams);
        let sketch = Sketch {
            chars,
            trigrams: trigrams.len(),
            characters: &summary.characters,
        };
        let mut check = |slots: &[u32]| {
            let entries = index.fetch(slots);
            let signatures = entries.map(|entry| entry.signature);
            let alone = exclusive_bits(summary.signature, &signatures);
            for ((entry, &alone), &slot) in entries.iter().zip(&alone).zip(slots) {
                let other = Sketch {
                    chars: entry.chars as usize,
                    trigrams: entry.trigrams as usize,
                    characters: &index.characters[slot as usize],
                };
                if sizes.admits((entry.chars, entry.trigrams))
                    && sketch.may_reach(&other, alone, threshold)
                {
                    passed.push(slot);
                }
            }
        };
        // Most lists hold a few slots: batches are filled across them.
        let (mut batch, mut held) = ([0; BATCH], 0);
        for slots in lists {
            let skipped = slots.partition_point(|&slot| (slot as usize) < min_slot);
            for &slot in &slots[skipped..] {
                batch[held] = slot;
                held += 1;
                if held == BATCH {
                    check(&batch);
                    held = 0;
                }
            }
        }
        check(&batch[..held]);
        passed.sort_unstable();
        passed.dedup();
        for slot in passed {
            let slot = slot as usize;
            let candidate = &store.records()[slot];
            if candidate.partition() != query.partition() {
                continue;
            }
            let Some((other, other_trigrams)) = indexed_text(candidate, index.field) else {
                continue;
            };
            result.candidates_verified += 1;
            let (similarity, signal) = lexical_similarity(text, trigrams, other, other_trigrams);
            if similarity >= threshold {
                result.matches.push(LexicalMatch {
                    slot,
                    similarity,
                    signal,
                });
            }
        }
        Some(result)
    }
}

/// Runs `visit` over ranges that cover `0..len`: in parallel inside a Rayon
/// pool, in order otherwise.
fn for_each_range(len: usize, visit: &(dyn Fn(Range<usize>) + Sync)) {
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

fn counters(len: usize) -> Vec<AtomicU32> {
    std::iter::repeat_with(|| AtomicU32::new(0))
        .take(len)
        .collect()
}

fn plain(counters: Vec<AtomicU32>) -> Vec<u32> {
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
    let count = distance + 1;
    let (length, longer) = (chars / count, chars % count);
    (0..count).map(move |rank| {
        let start = rank * length + rank.min(longer);
        start..start + length + usize::from(rank < longer)
    })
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
}

pub(super) fn mix(value: u64) -> u64 {
    let value = (value ^ (value >> 32)).wrapping_mul(MULTIPLIER);
    value ^ (value >> 29)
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
    use univo_core::{FieldPath, Map, Schema, Text, Value, prepare};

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
        let schema = Schema::builder()
            .partition_by(FieldPath::parse("tenant").unwrap())
            .text(FieldPath::parse("name").unwrap(), Text::default())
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

    const THRESHOLDS: [f32; 8] = [0.6, 0.7, 0.75, 0.799_999, 0.8, 0.9, 0.95, 1.0];

    /// Every record as a query, from slot 0 and from the slot after it: the
    /// join finds what scoring every record finds. Returns the matches between
    /// different records.
    fn check(store: &RecordStore, index: &LexicalIndex, join: &LexicalJoin) -> usize {
        let mut matches = 0;
        let threshold = join.threshold;
        let records = store.records();
        for (slot, query) in records.iter().enumerate() {
            let expected: Vec<_> = indexed_text(query, 0)
                .into_iter()
                .flat_map(|(text, trigrams)| {
                    records.iter().enumerate().filter_map(move |(slot, other)| {
                        let (other_text, other_trigrams) = indexed_text(other, 0)?;
                        let (similarity, signal) =
                            lexical_similarity(text, trigrams, other_text, other_trigrams);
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
                let found = join
                    .search_from(
                        index,
                        store,
                        (query, Some(slot)),
                        threshold,
                        usize::MAX,
                        from,
                    )
                    .unwrap();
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
    fn the_join_finds_what_scoring_every_pair_finds() {
        let mut random = Random(0x2545_F491_4F6C_DD1D);
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(4)
            .build()
            .unwrap();
        for threshold in THRESHOLDS {
            let texts = families(&mut random, 360);
            let (store, index) = store(&texts);
            let join =
                LexicalJoin::build(&index, &store, threshold, &|slot| store.is_active(slot), 1)
                    .unwrap();
            let shared = pool
                .install(|| {
                    LexicalJoin::build(&index, &store, threshold, &|slot| store.is_active(slot), 1)
                })
                .unwrap();
            assert_eq!(join.starts, shared.starts);
            assert_eq!(join.slots, shared.slots);
            let entries: usize = index.entries.iter().map(|e| join.entries_of(e)).sum();
            assert_eq!(entries, join.slots.len());
            let matches = check(&store, &index, &join);
            assert!(matches > 10, "{threshold}: {matches}");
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
        for threshold in THRESHOLDS {
            check(
                &store,
                &index,
                &LexicalJoin::build(&index, &store, threshold, &|slot| store.is_active(slot), 1)
                    .unwrap(),
            );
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
                LexicalJoin::build(&index, &store, threshold, filed, 1).unwrap()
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
                let query = (&store.records()[slot], Some(slot));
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
            let join = LexicalJoin::build(&index, &store, threshold, &|_| true, 0).unwrap();
            assert!(join.long.is_none());
            let entries: usize = index.entries.iter().map(|e| join.entries_of(e)).sum();
            assert_eq!(entries, join.slots.len());
            assert!(check(&store, &index, &join) > 10, "{threshold}");
        }
    }

    #[test]
    fn a_search_above_the_work_limit_is_left_to_the_index() {
        let texts = vec![(0, "acme corporation".to_owned()); 20];
        let (store, index) = store(&texts);
        let join =
            LexicalJoin::build(&index, &store, 0.8, &|slot| store.is_active(slot), 1).unwrap();
        let query = &store.records()[0];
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
        let join = LexicalJoin::build(&index, &store, 0.8, &|_| true, 0).unwrap();
        let search = |slot: usize| {
            let query = &store.records()[slot];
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
