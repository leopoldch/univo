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
use std::sync::atomic::{AtomicU32, Ordering};

use univo_core::{MAX_EDIT_CHARS, PreparedRecord, partition_fingerprint};
use univo_simd::exclusive_bits;

use super::long::LongPairs;
use super::{
    BATCH, Compared, Entry, Indexed, LexicalIndex, LexicalMatch, LexicalSearch, Rule, SizeFilter,
    Sketch, Summary, ceil_count, edit_bands, exact, indexed_text,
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
    /// Occurrences of each trigram, by hash: the order of the prefixes.
    frequencies: Vec<u32>,
    /// Where each bucket starts in `slots`, and the end of the last one.
    starts: Vec<u32>,
    slots: Vec<u32>,
    /// The pairs of long texts, by Jaccard index or by edit distance, which
    /// have no key then; `None` when they would be too many, or left to the
    /// index.
    long: Option<LongPairs>,
    /// The group of each slot, when only records of one are paired.
    groups: Vec<u32>,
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
        Self::build_within(index, store, threshold, (&active, 1), 1, (Vec::new(), from))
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
        Self::build_within(index, store, threshold, (filed, 1), 0, (groups, 0))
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
        Self::build_within(index, store, threshold, filed, effort, (Vec::new(), 0))
    }

    /// [`Self::build`] by group, if there are any. Records before the slot
    /// `from` are only searched for: they have no key of their own.
    #[allow(clippy::too_many_lines)] // One step after the other.
    fn build_within(
        index: &LexicalIndex,
        store: &RecordStore,
        threshold: f32,
        (filed, share): (&(dyn Fn(usize) -> bool + Sync), usize),
        effort: usize,
        (groups, from): (Vec<u32>, usize),
    ) -> Option<Self> {
        let keyed = |slot: usize| slot >= from && filed(slot);
        let mut join = Self {
            threshold,
            rule: index.rule,
            distances: [0; MAX_EDIT_CHARS + 1],
            lengths: vec![0..0; MAX_EDIT_CHARS + 1],
            filed: [0; MAX_EDIT_CHARS + 1],
            shortened: [false; MAX_EDIT_CHARS + 1],
            frequencies: Vec::new(),
            starts: Vec::new(),
            slots: Vec::new(),
            long: None,
            groups,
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
        for chars in 1..=MAX_EDIT_CHARS {
            let bands = edit_bands(chars, threshold, MAX_EDIT_CHARS);
            let (first, last) = (bands.first()?, bands.last()?);
            join.lengths[chars] = *first.1.start()..*last.1.end() + 1;
            for (distance, lengths) in bands {
                for other in lengths {
                    if !join.shortened[chars.max(other)] {
                        join.filed[other] |= 1 << distance;
                    }
                }
            }
        }

        let edited = index.rule == Rule::Edit;
        let frequencies = counters(1 << FREQUENCY_BITS);
        let records = store.records();
        let each = |from: usize, visit: &(dyn Fn(usize, &PreparedRecord) + Sync)| {
            for_each_range(records.len() - from, &|range| {
                for slot in range.map(|place| place + from) {
                    if filed(slot) {
                        visit(slot, &records[slot]);
                    }
                }
            });
        };
        if edited && !join.groups.is_empty() {
            // No text is long.
        } else if edited {
            join.long = LongPairs::by_edits((index, store, threshold), filed, effort);
        } else {
            each(0, &|_, record| {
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
        let entries: usize = index
            .outlines
            .iter()
            .enumerate()
            .filter(|&(slot, _)| keyed(slot))
            .map(|(_, entry)| join.entries_of(entry))
            .fold(0, usize::saturating_add);
        u32::try_from(entries).ok()?;
        let buckets = (entries / 2).max(1).next_power_of_two();
        // Counted one bucket further, then summed: `starts[b + 1]` is where
        // bucket `b` starts, and filing moves it to where it ends.
        let starts = counters(buckets + 2);
        let mask = buckets - 1;
        each(from, &|slot, record| {
            join.for_each_key((record, slot), index, &mut |key| {
                starts[bucket(key, mask) + 2].fetch_add(1, Ordering::Relaxed);
            });
        });
        let mut total = 0;
        for start in &starts {
            total += start.load(Ordering::Relaxed);
            start.store(total, Ordering::Relaxed);
        }
        let slots = counters(total as usize);
        each(from, &|filed, record| {
            // Slots are below 2^32: the index checked it.
            #[allow(clippy::cast_possible_truncation)]
            let slot = filed as u32;
            join.for_each_key((record, filed), index, &mut |key| {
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

    /// The lengths of the longer text for which pairs are found by their
    /// shortened texts: those whose segments a sample says too many share.
    fn choose_shortened(
        &self,
        index: &LexicalIndex,
        store: &RecordStore,
        (filed, share): (&(dyn Fn(usize) -> bool + Sync), usize),
    ) -> [bool; MAX_EDIT_CHARS + 1] {
        let mut shortened = [false; MAX_EDIT_CHARS + 1];
        let mut held = [0usize; MAX_EDIT_CHARS + 1];
        let may = |chars: usize| {
            let ways = subsets(chars, self.distances[chars]);
            chars < 3 * (self.distances[chars] + 1) && (2..=MOST_SHORTENED).contains(&ways)
        };
        let lengths = || {
            let entries = index.outlines.iter().enumerate();
            entries
                .map(|(slot, entry)| (slot, entry.chars as usize))
                .filter(|&(slot, chars)| {
                    (1..=MAX_EDIT_CHARS).contains(&chars) && may(chars) && filed(slot)
                })
        };
        for (_, chars) in lengths() {
            held[chars] += 1;
        }
        // The segments of about SAMPLED texts of each length, by rank.
        let mut met = [0usize; MAX_EDIT_CHARS + 1];
        let mut found = vec![Vec::new(); MAX_EDIT_CHARS + 1];
        for (slot, chars) in lengths() {
            met[chars] += 1;
            if !(met[chars] - 1).is_multiple_of(held[chars].div_ceil(SAMPLED)) {
                continue;
            }
            let record = &store.records()[slot];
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
        for (chars, mut keys) in found.into_iter().enumerate() {
            let distance = self.distances[chars];
            let sampled = keys.len() / (distance + 1);
            if sampled < 2 {
                continue;
            }
            keys.sort_unstable();
            // Pairs of the sample that share a segment, each as many times as
            // a search looks it up, shifted.
            let shared: usize = keys
                .chunk_by(|a, b| a == b)
                .map(|same| {
                    let rank = same[0].0;
                    same.len() * (same.len() - 1) * (2 * rank.min(distance - rank) + 1)
                })
                .sum();
            let read =
                shared as u128 * (held[chars] * share) as u128 / (sampled * (sampled - 1)) as u128;
            shortened[chars] = read > (subsets(chars, distance) * SHORTENED_COST) as u128;
        }
        shortened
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
        let chars = entry.chars as usize;
        if chars <= MAX_EDIT_CHARS {
            let left = |longest: usize| subsets(chars, self.distances[longest] - (longest - chars));
            segments += self.longer(chars).map(left).sum::<usize>();
        }
        if self.rule == Rule::Edit || trigrams > RANKED_TRIGRAMS && self.long.is_some() {
            return segments;
        }
        segments + prefix_len(trigrams, self.threshold)
    }

    /// The lengths, from `chars` up, of the longer text of the pairs a text of
    /// `chars` characters is in that are found by their shortened texts.
    fn longer(&self, chars: usize) -> impl Iterator<Item = usize> {
        let longest = self.lengths[chars].end.max(chars + 1);
        (chars..longest).filter(|&longest| self.shortened[longest])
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
    fn for_each_key(
        &self,
        (record, slot): (&PreparedRecord, usize),
        index: &LexicalIndex,
        visit: &mut dyn FnMut(u64),
    ) {
        let Some(indexed) = indexed_text(record, index.field) else {
            return;
        };
        let mut partition = partition_fingerprint(record);
        if let Some(&group) = self.groups.get(slot) {
            partition = group_partition(partition, group);
        }
        if self.rule == Rule::Larger {
            let size = index.outlines.entry(slot).trigrams as usize;
            let rarest = if size <= RANKED_TRIGRAMS || self.long.is_none() {
                self.rarest(indexed, size)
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
        }
        let Some(text) = Rolling::new(indexed.text) else {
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
        for longest in self.longer(text.len) {
            let seed = shortened_seed(partition, longest, longest == text.len);
            let removed = self.distances[longest] - (longest - text.len);
            text.for_each_shortened(removed, &mut |hash| visit(segment_key(seed, 0, hash)));
        }
    }

    /// The keys under which every match of a query is filed at least once.
    fn for_each_probe(
        &self,
        partition: u64,
        (indexed, own_size): (Indexed<'_>, usize),
        sizes: &SizeFilter,
        visit: &mut dyn FnMut(u64),
    ) {
        let (smallest, largest) = (*sizes.trigrams.start(), *sizes.trigrams.end());
        let keyed =
            self.rule == Rule::Larger && (smallest <= RANKED_TRIGRAMS || self.long.is_none());
        let rarest = if keyed {
            self.rarest(indexed, own_size)
        } else {
            Vec::new()
        };
        for size in smallest.max(1)..=largest.min(RANKED_TRIGRAMS) {
            let shared = shared_trigrams(own_size + size, self.threshold);
            let own = (own_size + 1).saturating_sub(shared).min(rarest.len());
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
        let Some(text) = Rolling::new(indexed.text) else {
            return;
        };
        // The query is the shorter text, or as long as the other.
        for longest in self.longer(text.len) {
            let seed = shortened_seed(partition, longest, true);
            let removed = self.distances[longest] - (longest - text.len);
            text.for_each_shortened(removed, &mut |hash| visit(segment_key(seed, 0, hash)));
        }
        if self.shortened[text.len] {
            let seed = shortened_seed(partition, text.len, false);
            text.for_each_shortened(self.distances[text.len], &mut |hash| {
                visit(segment_key(seed, 0, hash));
            });
        }
        for chars in self.lengths[text.len].clone() {
            if self.shortened[text.len.max(chars)] {
                continue;
            }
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

    /// The rarest of the `size` trigrams of a text, rarest first, as many as
    /// the Jaccard filter needs whatever the size of the other set.
    fn rarest(&self, indexed: Indexed<'_>, size: usize) -> Vec<u64> {
        let mut ranked: Vec<(u32, u64)> = Vec::with_capacity(size);
        indexed.for_each_trigram(|trigram| {
            ranked.push((self.frequencies[frequency_slot(trigram)], trigram));
        });
        let kept = prefix_len(size, self.threshold);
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
        query: &PreparedRecord,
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
        self.for_each_probe(partition, (indexed, size), &sizes, &mut |key| {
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
        let (passed, entries_read) =
            self.candidates(index, (query, slot), max_entries, min_slot)?;
        let mut result = LexicalSearch {
            entries_read,
            ..LexicalSearch::default()
        };
        let Some(indexed) = indexed_text(query, index.field) else {
            return Some(result);
        };
        let chars = indexed.text.chars().count();
        let mut compared = Compared::new(self.rule, indexed);
        for slot in passed {
            let slot = slot as usize;
            let candidate = &store.records()[slot];
            if candidate.partition() != query.partition() {
                continue;
            }
            let Some(other) = indexed_text(candidate, index.field) else {
                continue;
            };
            result.candidates_verified += 1;
            let other = (other, index.outlines.entry(slot));
            if let Some((similarity, signal)) = compared.reaching(other, chars, threshold) {
                result.matches.push(LexicalMatch {
                    slot,
                    similarity,
                    signal,
                });
            }
        }
        Some(result)
    }

    /// The slots [`Self::search_from`] compares with the query, in order, and
    /// the entries read to find them. A few may be of other partitions.
    pub(crate) fn candidates(
        &self,
        index: &LexicalIndex,
        (query, slot): (&PreparedRecord, Option<usize>),
        max_entries: usize,
        min_slot: usize,
    ) -> Option<(Vec<u32>, usize)> {
        let partition = partition_fingerprint(query);
        self.found(index, (query, slot), partition, max_entries, min_slot)
    }

    /// The slots of `group` whose text may be alike that of `query`, in order,
    /// in a join of [`Self::within`]. A few may be of other groups.
    pub(crate) fn candidates_within(
        &self,
        index: &LexicalIndex,
        query: &PreparedRecord,
        group: u32,
    ) -> Vec<u32> {
        let partition = group_partition(partition_fingerprint(query), group);
        let found = self.found(index, (query, None), partition, usize::MAX, 0);
        found.map_or_else(Vec::new, |(slots, _)| slots)
    }

    /// [`Self::candidates`] with keys that start from `partition`.
    fn found(
        &self,
        index: &LexicalIndex,
        (query, slot): (&PreparedRecord, Option<usize>),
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
        let mut lists: Vec<&[u32]> = Vec::with_capacity(128);
        self.for_each_probe(partition, (indexed, size), &sizes, &mut |key| {
            let bucket = bucket(key, mask);
            let (start, end) = (self.starts[bucket], self.starts[bucket + 1]);
            if start < end {
                entries_read += (end - start) as usize;
                lists.push(&self.slots[start as usize..end as usize]);
            }
        });
        if entries_read > max_entries {
            return None;
        }

        let sketch = Sketch {
            rule: self.rule,
            chars,
            trigrams: size,
            characters: &summary.characters,
        };
        let mut check = |slots: &[u32]| {
            let entries = index.fetch(slots);
            let signatures = entries.map(|entry| entry.signature);
            let alone = exclusive_bits(summary.signature, &signatures);
            for ((entry, &alone), &slot) in entries.iter().zip(&alone).zip(slots) {
                let other = Sketch {
                    rule: self.rule,
                    chars: entry.chars as usize,
                    trigrams: entry.trigrams as usize,
                    characters: index.outlines.characters(slot as usize),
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
        // Two texts have many shortened ones in common: a slot already met is
        // mostly not checked again, the last of each remainder being known.
        let mut met = Vec::new();
        if self.shortened.contains(&true) {
            met.resize(
                entries_read.next_power_of_two().clamp(1, MOST_MET),
                u32::MAX,
            );
        }
        for slots in lists {
            let skipped = slots.partition_point(|&slot| (slot as usize) < min_slot);
            for &slot in &slots[skipped..] {
                if !met.is_empty() {
                    let place = slot as usize & (met.len() - 1);
                    if met[place] == slot {
                        continue;
                    }
                    met[place] = slot;
                }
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
        Some((passed, entries_read))
    }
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
            let expected: Vec<_> = indexed_text(query, 0)
                .into_iter()
                .flat_map(|own| {
                    records.iter().enumerate().filter_map(move |(slot, other)| {
                        let found = indexed_text(other, 0)?;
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
                let search = (query, Some(slot));
                let found = join.search_from(index, store, search, threshold, usize::MAX, from);
                // Long texts by edit distance may be left to the index.
                assert!(found.is_some() || index.rule == Rule::Edit && join.long.is_none());
                let found = found.unwrap_or_else(|| {
                    let found = index.search_from(store, query, threshold, usize::MAX, from);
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
                let Some(own) = indexed_text(query, 0) else {
                    continue;
                };
                let text = own.text;
                let mut compared = Compared::new(index.rule, own);
                for group in 0..3 {
                    let found = join.candidates_within(&index, query, group);
                    assert!(found.is_sorted());
                    for (right, other) in store.records().iter().enumerate() {
                        let Some(other_text) = indexed_text(other, 0) else {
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
            let query = &store.records()[left];
            let text = indexed_text(query, 0).map_or("", |found| found.text);
            let mut expected = Vec::new();
            for (right, other) in store.records().iter().enumerate() {
                let Some(Indexed {
                    text: other_text, ..
                }) = indexed_text(other, 0)
                else {
                    continue;
                };
                let similarity = full_edit_similarity(text, other_text);
                if text.is_empty() || similarity < threshold {
                    continue;
                }
                assert!(index.may_reach(left, right, threshold));
                assert!(index.most_similar_block(left, &block, right)[0] >= threshold);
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
                    let query = (query, Some(slot));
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
                let found = index.search_from(&store, query, threshold, usize::MAX, 0);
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
        let join = LexicalJoin::build(&index, &store, 0.8, (&|_| true, 1), 0).unwrap();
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
