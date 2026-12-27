//! Lexical candidates for one text field: every record whose lexical
//! similarity to a query reaches a threshold, found through an inverted
//! index of character trigrams instead of comparing every pair.
//!
//! The search is complete for the field's similarity, the larger of the
//! edit similarity and the trigram Jaccard index, or in the edit mode the edit
//! similarity alone (`docs/reference/scoring.md`), unless
//! the work limit truncates it, which the result reports. Two filters give
//! the guarantee, where `A` is the query's trigram set:
//!
//! - Jaccard index `≥ t` implies sharing at least `⌈t·|A|⌉` trigrams, so a
//!   match shares one of any `|A| - ⌈t·|A|⌉ + 1` trigrams of `A`.
//! - Edit distance `≤ k`: cut the padded query into `k + 1` disjoint
//!   segments of at least three characters. Each edit destroys at most one
//!   segment, so one survives intact in the match, with all its trigrams:
//!   the match has one of the trigrams chosen in each segment. When the
//!   query is too short for `k + 1` such segments, the records of the
//!   lengths concerned are scanned instead.
//!
//! The rarest trigrams are chosen, so frequent ones are rarely read, and
//! every candidate is verified with the scoring function itself, unless its
//! signature proves it cannot reach the threshold:
//!
//! - Each record keeps a 128-bit signature, one bit per hashed trigram. A
//!   bit of `A` absent from `B` stands for at least one trigram of `A`
//!   missing from `B`; collisions only hide missing trigrams. This bounds
//!   the shared trigrams, hence the Jaccard index, from above.
//! - One edit destroys at most three trigram positions, so `m` trigrams
//!   missing from either side need at least `⌈m / 3⌉` edits (the q-gram
//!   bound, Ukkonen 1992).
//! - One edit removes at most one character and adds at most one, so at
//!   least as many edits are needed as characters one side has in excess
//!   (the bag distance). Each short text also keeps its character counts
//!   by hashed bucket; merging characters into buckets can only hide
//!   differences. With the trigram bound, this bounds the edit similarity
//!   from above.
//!
//! A candidate is rejected only when both bounds are below the threshold:
//! the search is exact, not approximate.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::ops::RangeInclusive;
use std::sync::{PoisonError, RwLock, RwLockReadGuard};

use univo_core::{
    EditPattern, Error, FieldKind, MAX_EDIT_CHARS, RecordView, Result, ShortText, Signal, TextMode,
    Trigrams, edit_similarity, lexical_similarity, partition_fingerprint, positional_trigrams,
    trigram_codes,
};

use rustc_hash::FxBuildHasher;
use univo_simd::SIGNATURES;

use crate::store::RecordStore;

mod edits;
pub(crate) mod join;
mod long;

/// A record whose text is similar enough to the query's.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LexicalMatch {
    pub slot: usize,
    pub similarity: f32,
    pub signal: Signal,
}

/// Matches with the work done to find them.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct LexicalSearch {
    /// Most similar first, then by slot.
    pub matches: Vec<LexicalMatch>,
    /// Posting and length-bucket entries read.
    pub entries_read: usize,
    /// Distinct records checked against the threshold: scored, or
    /// rejected by their signature.
    pub candidates_verified: usize,
    /// The work limit stopped the search: matches may be missing.
    pub truncated: bool,
}

/// The similarity an index finds texts by.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Rule {
    /// The larger of the edit similarity, for texts of at most
    /// [`MAX_EDIT_CHARS`] characters, and the trigram Jaccard index.
    Larger,
    /// The edit similarity, whatever the length.
    Edit,
}

impl Rule {
    /// Characters of the longest text compared by edit distance.
    fn longest(self) -> usize {
        match self {
            Self::Larger => MAX_EDIT_CHARS,
            Self::Edit => usize::MAX,
        }
    }
}

/// One text compared with many others by a [`Rule`].
pub(crate) struct Compared<'a> {
    rule: Rule,
    text: Indexed<'a>,
    /// The text, when [`Rule::Larger`] compares it and it is a plain one.
    short: Option<ShortText>,
    /// The positions of the characters of `text`, for the first long text it
    /// is compared with to compute.
    pattern: Option<EditPattern>,
}

impl<'a> Compared<'a> {
    fn new(rule: Rule, text: Indexed<'a>) -> Self {
        Self {
            rule,
            text,
            short: (rule == Rule::Larger)
                .then(|| ShortText::new(text.text))
                .flatten(),
            pattern: None,
        }
    }

    /// The similarity with another text of `chars` characters, when it is at
    /// least `threshold`.
    fn reaching(
        &mut self,
        (other, entry): (Indexed<'_>, &Entry),
        own_chars: usize,
        threshold: f32,
    ) -> Option<(f32, Signal)> {
        let found = if self.rule == Rule::Larger {
            let short = self.short.as_ref();
            match short.and_then(|text| text.similarity(other.text, entry.trigrams as usize)) {
                Some((edit, true)) => (edit, Signal::EditDistance),
                Some((overlap, false)) => (overlap, Signal::Trigrams),
                None => lexical_similarity(self.text.kept(), other.kept()),
            }
        } else if let Some(similarity) = edit_similarity(self.text.text, other.text) {
            (similarity, Signal::EditDistance)
        } else {
            let chars = entry.chars as usize;
            let longest = chars.max(own_chars);
            let distance = self
                .pattern
                .get_or_insert_with(|| EditPattern::new(self.text.text))
                .within(other.text, chars, most_edits(longest, f64::from(threshold)))?;
            (1.0 - ratio(distance, longest), Signal::EditDistance)
        };
        (found.0 >= threshold).then_some(found)
    }
}

/// An inverted index of the trigrams of one text field that is not semantic,
/// per partition, covering the first records of one [`RecordStore`].
#[derive(Debug)]
pub struct LexicalIndex {
    store: u64,
    field: usize,
    rule: Rule,
    /// Indexed records of each partition.
    partition_sizes: HashMap<u64, usize>,
    /// What the bounds read of each record's text.
    outlines: Outlines,
    /// The lists a search reads, built at once by the first one when
    /// `deferred`.
    lists: RwLock<Option<Lists>>,
    deferred: bool,
}

/// The records of each partition by what a search looks them up with, in
/// increasing order of slot.
#[derive(Debug, Default)]
pub(crate) struct Lists {
    postings: HashMap<(u64, u64), Vec<u32>>,
    /// Records by character count, for texts short enough to be compared by
    /// edit distance.
    lengths: HashMap<(u64, u32), Vec<u32>>,
    /// The largest of these counts, in any partition.
    longest: u32,
    /// How many records each posting list stands for, when it holds the first
    /// ones only ([`LexicalIndex::lists_for`]).
    frequencies: Option<HashMap<(u64, u64), u32>>,
}

/// A list to fill: a trigram or, above every trigram code, a length.
const LENGTH_KEY: u64 = 1 << 63;

/// Parts the records are read in to fill the lists of a few queries.
const LIST_PARTS: usize = 32;

/// Texts shared by records that one task reads for them.
const SHARED_TEXTS: usize = 1024;

impl Lists {
    fn add(&mut self, record: RecordView<'_>, (field, rule): (usize, Rule), slot: u32) {
        let Some(indexed) = indexed_text(record, field) else {
            return;
        };
        let partition = partition_fingerprint(record);
        indexed.for_each_trigram(|trigram| {
            let list = self.postings.entry((partition, trigram)).or_default();
            // Met again in the same text.
            if list.last() != Some(&slot) {
                list.push(slot);
            }
        });
        let chars = indexed.text.chars().count();
        if let Ok(length) = u32::try_from(chars)
            && chars <= rule.longest()
        {
            let list = self.lengths.entry((partition, length)).or_default();
            list.push(slot);
            self.longest = self.longest.max(length);
        }
    }

    fn postings(&self, partition: u64, trigram: u64) -> &[u32] {
        self.postings
            .get(&(partition, trigram))
            .map_or(&[], Vec::as_slice)
    }

    /// The records of the partition with this trigram, listed or not.
    fn frequency(&self, partition: u64, trigram: u64) -> usize {
        match &self.frequencies {
            Some(counts) => counts.get(&(partition, trigram)).map_or(0, |&n| n as usize),
            None => self.postings(partition, trigram).len(),
        }
    }
}

/// The [`Entry`] and character counts of each record's text, once for the
/// records that share a prepared field.
#[derive(Debug, Default)]
struct Outlines {
    slots: usize,
    /// Where those of each slot are; empty while each has its own, in order.
    places: Vec<u32>,
    /// What a search reads first.
    entries: Vec<Entry>,
    /// Character counts ([`Summary`]), read only for the candidates their
    /// [`Entry`] does not reject.
    characters: Vec<[u8; BUCKETS]>,
}

/// The place given to each field that records share.
#[derive(Default)]
struct Known {
    /// By number, for records in columns: 0 for none, else one more.
    numbered: Vec<u32>,
    /// By address, for the others.
    others: HashMap<usize, u32, FxBuildHasher>,
}

impl Known {
    /// The place of `field`, `next` when it has none yet. `numbers` is above
    /// every number of a field in columns.
    fn place(&mut self, field: usize, next: u32, numbers: usize) -> u32 {
        if field >= numbers {
            return *self.others.entry(field).or_insert(next);
        }
        if self.numbered.is_empty() {
            self.numbered.resize(numbers, 0);
        }
        let place = &mut self.numbered[field];
        if *place == 0 {
            *place = next + 1;
        }
        *place - 1
    }
}

impl Outlines {
    fn place(&self, slot: usize) -> usize {
        self.places.get(slot).map_or(slot, |&place| place as usize)
    }

    fn entry(&self, slot: usize) -> &Entry {
        &self.entries[self.place(slot)]
    }

    fn characters(&self, slot: usize) -> &[u8; BUCKETS] {
        &self.characters[self.place(slot)]
    }

    /// The first slot of each place, when there are at most half as many places
    /// as slots.
    fn shared(&self) -> Option<Vec<u32>> {
        if self.places.is_empty() || self.entries.len() > self.slots / 2 {
            return None;
        }
        let mut firsts = vec![u32::MAX; self.entries.len()];
        for (slot, &place) in (0..).zip(&self.places) {
            let first = &mut firsts[place as usize];
            *first = slot.min(*first);
        }
        Some(firsts)
    }

    /// The entry of each slot, in order.
    fn iter(&self) -> impl Iterator<Item = &Entry> {
        (0..self.slots).map(|slot| self.entry(slot))
    }

    /// Adds those of `field` in `records`, the next slots.
    fn extend(&mut self, store: &RecordStore, (field, rule): (usize, Rule)) {
        let start = self.slots;
        let records = store.len() - start;
        let first = self.entries.len();
        let mut known = Known::default();
        // The first record of each new place.
        let mut firsts: Vec<u32> = Vec::new();
        #[allow(clippy::cast_possible_truncation)] // At most one for each slot.
        let places: Vec<u32> = (0..records)
            .map(|position| {
                let next = (first + firsts.len()) as u32;
                let shared = store.record(start + position).shared(field);
                let place = shared.map_or(next, |value| known.place(value, next, store.len() + 2));
                if place == next {
                    firsts.push(position as u32);
                }
                place
            })
            .collect();
        // Not worth reading a place before each entry for a few of them.
        let shares = firsts.len() < records / 4 * 3;
        if shares && self.places.is_empty() {
            #[allow(clippy::cast_possible_truncation)] // Slots.
            self.places.extend(0..self.slots as u32);
        }
        if shares || !self.places.is_empty() {
            self.places.extend(places);
        } else {
            firsts.clear();
        }
        let added = if self.places.is_empty() {
            records
        } else {
            firsts.len()
        };
        self.slots += records;
        self.entries.resize(first + added, Entry::default());
        self.characters.resize(first + added, [0; BUCKETS]);
        let fill = |(at, (entry, characters)): (usize, (&mut Entry, &mut [u8; BUCKETS]))| {
            let position = firsts.get(at).map_or(at, |&first| first as usize);
            let record = store.record(start + position);
            if let Some(indexed) = indexed_text(record, field) {
                let (summary, trigrams) = Summary::of(indexed, rule.longest());
                (entry.signature, *characters) = (summary.signature, summary.characters);
                let chars = indexed.text.chars().count();
                entry.chars = u32::try_from(chars).unwrap_or(u32::MAX);
                entry.trigrams = u32::try_from(trigrams).unwrap_or(u32::MAX);
                let keys = record.acronym_keys(field);
                entry.acronym = keys.acronym != 0;
                entry.initials = keys.initials != [0; 2];
            }
        };
        let entries = &mut self.entries[first..];
        let characters = &mut self.characters[first..];
        if rayon::current_thread_index().is_some() {
            use rayon::prelude::*;
            let filled = entries.par_iter_mut().zip(characters).enumerate();
            filled.with_min_len(1024).for_each(fill);
        } else {
            entries
                .iter_mut()
                .zip(characters)
                .enumerate()
                .for_each(fill);
        }
    }

    fn heap_bytes(&self) -> usize {
        self.places.capacity() * size_of::<u32>()
            + self.entries.capacity() * size_of::<Entry>()
            + self.characters.capacity() * BUCKETS
    }
}

/// A normalized text that gives lexical evidence.
#[derive(Clone, Copy)]
struct Indexed<'a> {
    text: &'a str,
    /// Those its field keeps.
    trigrams: Option<&'a Trigrams>,
}

impl<'a> Indexed<'a> {
    /// Its trigrams, computed at each call for a short text.
    fn trigrams(self) -> Cow<'a, Trigrams> {
        let kept = self.trigrams.map(Cow::Borrowed);
        kept.unwrap_or_else(|| Cow::Owned(Trigrams::new(self.text)))
    }

    /// Calls `visit` with its trigrams in no particular order, some of a short
    /// text more than once: nothing is computed twice nor kept.
    fn for_each_trigram(self, visit: impl FnMut(u64)) {
        match self.trigrams {
            Some(kept) => kept.iter().for_each(visit),
            None => trigram_codes(self.text).for_each(visit),
        }
    }

    /// What [`lexical_similarity`] compares.
    fn kept(self) -> (&'a str, Option<&'a Trigrams>) {
        (self.text, self.trigrams)
    }
}

/// The normalized text of a field, if it gives lexical evidence.
#[inline]
fn indexed_text(record: RecordView<'_>, field: usize) -> Option<Indexed<'_>> {
    let (text, trigrams) = record.text(field)?;
    (!text.trim().is_empty()).then_some(Indexed { text, trigrams })
}

fn slot_number(slot: usize) -> Result<u32> {
    u32::try_from(slot).map_err(|_| Error::index_capacity(slot + 1, u32::MAX as usize))
}

impl LexicalIndex {
    /// An index of field `field` of `store`'s schema, which must be a
    /// text field that is not semantic, covering the records already stored.
    ///
    /// # Errors
    ///
    /// Returns `state.schema_mismatch` for any other field.
    pub fn new(store: &RecordStore, field: usize) -> Result<Self> {
        let rule = match store.schema().fields().get(field).map(|field| &field.kind) {
            Some(FieldKind::Text(text)) => match text.mode {
                TextMode::Lexical | TextMode::Hybrid => Rule::Larger,
                TextMode::Edit => Rule::Edit,
                TextMode::Semantic => return Err(Error::schema_mismatch()),
            },
            _ => return Err(Error::schema_mismatch()),
        };
        let mut index = Self {
            store: store.id(),
            field,
            rule,
            partition_sizes: HashMap::new(),
            outlines: Outlines::default(),
            lists: RwLock::new(None),
            deferred: false,
        };
        index.update(store)?;
        Ok(index)
    }

    /// Leaves the lists of an empty index to the first search that reads
    /// them: a report by a [`join::LexicalJoin`] reads none.
    pub(crate) fn defer_lists(&mut self) {
        if self.is_empty() {
            self.release_lists();
            self.deferred = true;
        }
    }

    /// Builds the lists now if no search has.
    pub(crate) fn build_lists(&self, store: &RecordStore) {
        drop(self.lists(store));
    }

    /// The lists, built if they are not: [`Self::held_lists`] then has them,
    /// until they are released.
    fn lists(&self, store: &RecordStore) -> RwLockReadGuard<'_, Option<Lists>> {
        loop {
            let held = self.held_lists();
            if held.is_some() {
                return held;
            }
            drop(held);
            let mut held = self.lists.write().unwrap_or_else(PoisonError::into_inner);
            held.get_or_insert_with(|| {
                let mut lists = Lists::default();
                for slot in 0..self.len() {
                    let record = store.record(slot);
                    // Slots are below 2^32, checked by `update`.
                    #[allow(clippy::cast_possible_truncation)]
                    let slot = slot as u32;
                    lists.add(record, (self.field, self.rule), slot);
                }
                lists
            });
        }
    }

    /// The lists that searches from the records at `slots` read, each cut
    /// after what a search of at most `max_entries` entries can read of it:
    /// such a search finds the same as with every list. `None` when the
    /// lists are built already.
    #[allow(clippy::too_many_lines)] // One step after the other.
    pub(crate) fn lists_for(
        &self,
        store: &RecordStore,
        slots: &[usize],
        max_entries: usize,
    ) -> Option<Lists> {
        if self.held_lists().is_some() {
            return None;
        }
        // Every list wanted, numbered.
        let mut numbers: HashMap<(u64, u64), u32, _> = HashMap::with_hasher(FxBuildHasher);
        let mut number = |key| {
            let next = u32::try_from(numbers.len()).unwrap_or(u32::MAX);
            numbers.entry(key).or_insert(next);
        };
        // Lengths above those compared by edit distance in every mode.
        let mut long: Vec<u64> = Vec::new();
        if self.rule == Rule::Edit {
            let chars = self.outlines.iter().map(|entry| u64::from(entry.chars));
            long.extend(chars.filter(|&chars| chars > MAX_EDIT_CHARS as u64));
            long.sort_unstable();
            long.dedup();
        }
        for &slot in slots {
            let Some(indexed) = indexed_text(store.record(slot), self.field) else {
                continue;
            };
            let partition = partition_fingerprint(store.record(slot));
            let lengths = (1..=MAX_EDIT_CHARS as u64).map(|length| LENGTH_KEY | length);
            for code in indexed.trigrams().iter().chain(lengths) {
                number((partition, code));
            }
            for &length in &long {
                number((partition, LENGTH_KEY | length));
            }
        }
        let read = |slot: usize, visit: &mut dyn FnMut(usize)| {
            let Some(indexed) = indexed_text(store.record(slot), self.field) else {
                return;
            };
            let partition = partition_fingerprint(store.record(slot));
            let length = LENGTH_KEY | u64::from(self.outlines.entry(slot).chars);
            for code in indexed.trigrams().iter().chain([length]) {
                if let Some(&number) = numbers.get(&(partition, code)) {
                    visit(number as usize);
                }
            }
        };
        let shared = self.read_shared(&read);
        let wanted = |slot: usize, visit: &mut dyn FnMut(usize)| {
            let Some(shared) = &shared else {
                return read(slot, visit);
            };
            let place = self.outlines.place(slot);
            let (ends, numbers) = &shared[place / SHARED_TEXTS];
            let at = place % SHARED_TEXTS;
            let start = if at == 0 { 0 } else { ends[at - 1] };
            numbers[start..ends[at]].iter().copied().for_each(visit);
        };
        let size = self.len().div_ceil(LIST_PARTS).max(1);
        let part = |part: usize| part * size..((part + 1) * size).min(self.len());
        let parts = self.len().div_ceil(size);

        // Counted first: a part then knows what the ones before it list.
        let mut before: Vec<Vec<u32>> = crate::in_parallel(parts, |position| {
            let mut counts = vec![0u32; numbers.len()];
            part(position).for_each(|slot| wanted(slot, &mut |number| counts[number] += 1));
            counts
        });
        let mut totals = vec![0u32; numbers.len()];
        for counts in &mut before {
            for (count, total) in counts.iter_mut().zip(&mut totals) {
                (*count, *total) = (*total, *total + *count);
            }
        }
        // One more than a search reads, so that it knows it was stopped.
        let most = max_entries.saturating_add(1);
        let found: Vec<Vec<(u32, u32)>> = crate::in_parallel(parts, |position| {
            let mut counts = before[position].clone();
            let mut found = Vec::new();
            for slot in part(position) {
                wanted(slot, &mut |number| {
                    if (counts[number] as usize) < most {
                        counts[number] += 1;
                        // Both fit: records are numbered on 32 bits.
                        #[allow(clippy::cast_possible_truncation)]
                        found.push((number as u32, slot as u32));
                    }
                });
            }
            found
        });
        let mut filled: Vec<Vec<u32>> = totals
            .iter()
            .map(|&total| Vec::with_capacity((total as usize).min(most)))
            .collect();
        for (number, slot) in found.into_iter().flatten() {
            filled[number as usize].push(slot);
        }
        let mut lists = Lists::default();
        let mut frequencies = HashMap::with_capacity(numbers.len());
        for ((partition, code), number) in numbers {
            let slots = std::mem::take(&mut filled[number as usize]);
            if code & LENGTH_KEY == 0 {
                frequencies.insert((partition, code), totals[number as usize]);
                lists.postings.insert((partition, code), slots);
            } else if let Ok(length) = u32::try_from(code ^ LENGTH_KEY) {
                if !slots.is_empty() {
                    lists.longest = lists.longest.max(length);
                }
                lists.lengths.insert((partition, length), slots);
            }
        }
        lists.frequencies = Some(frequencies);
        Some(lists)
    }

    /// What `read` gives for each text, by place, when many records share them
    /// and all are of one partition: [`SHARED_TEXTS`] places after the other,
    /// with where what each one gives ends.
    fn read_shared(
        &self,
        read: &(impl Fn(usize, &mut dyn FnMut(usize)) + Sync),
    ) -> Option<Vec<(Vec<usize>, Vec<usize>)>> {
        if self.partition_sizes.len() != 1 {
            return None;
        }
        let firsts = self.outlines.shared()?;
        let parts = firsts.len().div_ceil(SHARED_TEXTS);
        Some(crate::in_parallel(parts, |part| {
            let from = part * SHARED_TEXTS;
            let texts = &firsts[from..firsts.len().min(from + SHARED_TEXTS)];
            let (mut ends, mut given) = (Vec::with_capacity(texts.len()), Vec::new());
            for &slot in texts {
                read(slot as usize, &mut |number| given.push(number));
                ends.push(given.len());
            }
            (ends, given)
        }))
    }

    fn held_lists(&self) -> RwLockReadGuard<'_, Option<Lists>> {
        self.lists.read().unwrap_or_else(PoisonError::into_inner)
    }

    /// Frees the lists; the next search that reads them builds them again.
    fn release_lists(&self) {
        *self.lists.write().unwrap_or_else(PoisonError::into_inner) = None;
    }

    /// Whether a join serves every text of the index.
    pub(crate) fn is_joined(&self) -> bool {
        let joined = |entry: &Entry| entry.trigrams as usize <= join::MAX_TRIGRAMS;
        self.outlines.entries.iter().all(joined)
    }

    /// The schema field indexed.
    pub(crate) fn field(&self) -> usize {
        self.field
    }

    /// Number of records, indexed or not.
    pub fn len(&self) -> usize {
        self.outlines.slots
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Estimated heap bytes: posting entries, hash-map entries, the
    /// per-partition counts and the per-record tables.
    pub fn heap_bytes(&self) -> usize {
        let lists = |map: &HashMap<(u64, u64), Vec<u32>>| -> usize {
            map.values()
                .map(|slots| slots.capacity() * 4)
                .sum::<usize>()
                + map.capacity() * (size_of::<(u64, u64)>() + size_of::<Vec<u32>>() + 1)
        };
        let lengths = |map: &HashMap<(u64, u32), Vec<u32>>| -> usize {
            map.values()
                .map(|slots| slots.capacity() * 4)
                .sum::<usize>()
                + map.capacity() * (size_of::<(u64, u32)>() + size_of::<Vec<u32>>() + 1)
        };
        self.held_lists()
            .as_ref()
            .map_or(0, |held| lists(&held.postings) + lengths(&held.lengths))
            + self.partition_sizes.capacity() * (size_of::<(u64, usize)>() + 1)
            + self.outlines.heap_bytes()
    }

    /// Indexes the records appended to `store` since the last update.
    ///
    /// # Errors
    ///
    /// Returns `state.index_out_of_sync` for another store, and
    /// `limit.index_capacity` beyond 2^32 records.
    pub fn update(&mut self, store: &RecordStore) -> Result<()> {
        if store.id() != self.store {
            return Err(Error::index_out_of_sync(self.len(), store.len(), false));
        }
        slot_number(store.len())?;
        let first = self.len();
        let held = self.lists.get_mut();
        let mut lists = held.unwrap_or_else(PoisonError::into_inner).take();
        if lists.is_none() && !self.deferred {
            lists = Some(Lists::default());
        }
        self.outlines.extend(store, (self.field, self.rule));
        if let Some(lists) = &mut lists {
            for slot in first..store.len() {
                lists.add(
                    store.record(slot),
                    (self.field, self.rule),
                    slot_number(slot)?,
                );
            }
        }
        // Neighbours often share a partition: counted by runs.
        let mut run = first;
        for slot in first + 1..=store.len() {
            let same = || store.record(slot).partition() == store.record(run).partition();
            if slot == store.len() || !same() {
                let partition = partition_fingerprint(store.record(run));
                *self.partition_sizes.entry(partition).or_default() += slot - run;
                run = slot;
            }
        }
        self.lists = RwLock::new(lists);
        Ok(())
    }

    /// Every record of the query's partition whose lexical similarity to
    /// `query` is at least `threshold`, reading at most `max_entries` index
    /// entries. `store` must be the store the index covers, updated.
    ///
    /// # Errors
    ///
    /// Returns `parameter.threshold` unless `0 < threshold ≤ 1`,
    /// `state.index_out_of_sync` for another store or records appended
    /// since the last update, and `state.schema_mismatch` when `query` was
    /// prepared with another schema.
    pub fn search<'q>(
        &self,
        store: &RecordStore,
        query: impl Into<RecordView<'q>>,
        threshold: f32,
        max_entries: usize,
    ) -> Result<LexicalSearch> {
        let query = query.into();
        let mut result = self.search_from(store, query, threshold, max_entries, 0)?;
        result.matches.sort_by(|a, b| {
            b.similarity
                .total_cmp(&a.similarity)
                .then_with(|| a.slot.cmp(&b.slot))
        });
        Ok(result)
    }

    /// [`Self::search`] restricted to slots from `min_slot`, with matches in
    /// no particular order: all-pairs searches find each pair from its lower
    /// slot only. Lists hold slots in increasing order, so lower slots are
    /// skipped at once, yet still counted against `max_entries`: truncation
    /// does not depend on `min_slot`.
    pub(crate) fn search_from(
        &self,
        store: &RecordStore,
        query: RecordView<'_>,
        threshold: f32,
        max_entries: usize,
        min_slot: usize,
    ) -> Result<LexicalSearch> {
        let lists = self.lists(store);
        match lists.as_ref() {
            Some(lists) => self.search_lists(lists, store, query, threshold, max_entries, min_slot),
            None => Ok(LexicalSearch::default()), // Never: `lists` builds them.
        }
    }

    /// [`Self::search_from`] reading `lists`.
    pub(crate) fn search_lists(
        &self,
        lists: &Lists,
        store: &RecordStore,
        query: RecordView<'_>,
        threshold: f32,
        max_entries: usize,
        min_slot: usize,
    ) -> Result<LexicalSearch> {
        if !(threshold > 0.0 && threshold <= 1.0) {
            return Err(Error::invalid_threshold(threshold));
        }
        if store.id() != self.store || store.len() != self.len() {
            return Err(Error::index_out_of_sync(
                self.len(),
                store.len(),
                store.id() == self.store,
            ));
        }
        if !query.is_prepared_with(store.schema()) {
            return Err(Error::schema_mismatch());
        }
        let mut result = LexicalSearch::default();
        let Some(indexed) = indexed_text(query, self.field) else {
            return Ok(result);
        };
        let (text, trigrams) = (indexed.text, &*indexed.trigrams());
        let partition = partition_fingerprint(query);
        let lists = lists.plan(partition, (text, trigrams, self.rule), threshold);

        let chars = text.chars().count();
        let filter = SizeFilter::new(chars, trigrams.len(), threshold, self.rule);
        let summary = Summary::new(text, trigrams, self.rule.longest());
        let mut compared = Compared::new(self.rule, indexed);
        let sketch = Sketch {
            rule: self.rule,
            chars,
            trigrams: trigrams.len(),
            characters: &summary.characters,
        };
        let mut seen = Seen::new(
            self.len(),
            self.partition_sizes.get(&partition).copied().unwrap_or(0),
        );
        'lists: for slots in lists {
            debug_assert!(slots.is_sorted());
            let skipped = slots.partition_point(|&slot| (slot as usize) < min_slot);
            if skipped > max_entries - result.entries_read {
                result.entries_read = max_entries;
                result.truncated = true;
                break;
            }
            result.entries_read += skipped;
            let slots = &slots[skipped..];
            let allowed = slots.len().min(max_entries - result.entries_read);
            result.entries_read += allowed;
            // Lists are keyed by partition fingerprint: every slot read here
            // has the query's. The entry decides for most candidates, so
            // the record itself is read last. Entries are fetched a batch
            // ahead of the decisions, which depend on one another: in a
            // large index each fetch waits for memory, and the fetches of
            // a batch wait together.
            for batch in slots[..allowed].chunks(BATCH) {
                let entries = self.fetch(batch);
                for (entry, &slot) in entries.iter().zip(batch) {
                    if !seen.insert(slot) {
                        continue;
                    }
                    let slot = slot as usize;
                    if !filter.admits((entry.chars, entry.trigrams)) || !store.is_active(slot) {
                        continue;
                    }
                    let other = Sketch {
                        rule: self.rule,
                        chars: entry.chars as usize,
                        trigrams: entry.trigrams as usize,
                        characters: self.outlines.characters(slot),
                    };
                    // The size filter admits indexed texts only: a rejected
                    // candidate counts as verified, as it would have been.
                    let alone = [
                        summary.signature & !entry.signature,
                        entry.signature & !summary.signature,
                    ];
                    if !sketch.may_reach(&other, alone.map(count_bits), threshold) {
                        result.candidates_verified += 1;
                        continue;
                    }
                    let candidate = store.record(slot);
                    if candidate.partition() != query.partition() {
                        continue;
                    }
                    let Some(other) = indexed_text(candidate, self.field) else {
                        continue;
                    };
                    result.candidates_verified += 1;
                    let other = (other, entry);
                    if let Some((similarity, signal)) = compared.reaching(other, chars, threshold) {
                        result.matches.push(LexicalMatch {
                            slot,
                            similarity,
                            signal,
                        });
                    }
                }
            }
            if allowed < slots.len() {
                result.truncated = true;
                break 'lists;
            }
        }
        Ok(result)
    }

    /// How many texts the records share, when they share some, and the one of
    /// each slot: two slots with the same one have equal fields.
    pub(crate) fn shared(&self) -> Option<(usize, &[u32])> {
        let Outlines {
            places, entries, ..
        } = &self.outlines;
        (!places.is_empty()).then_some((entries.len(), places))
    }

    /// What the bounds tell of the text of `left` and that of each of
    /// `others`, pushed to `reach`.
    pub(crate) fn reach_each(
        &self,
        left: usize,
        others: &[u32],
        threshold: f32,
        reach: &mut Vec<Reach>,
    ) {
        let entry = *self.outlines.entry(left);
        // Entries are far apart in memory: those of a batch wait together.
        for batch in others.chunks(BATCH) {
            let entries = self.fetch(batch);
            let alone = univo_simd::exclusive_bits(entry.signature, &entries.map(|e| e.signature));
            let told = batch.iter().zip(&entries).zip(alone);
            reach.extend(told.map(|((&slot, other), alone)| {
                self.told((&entry, left), (other, slot as usize), alone, threshold)
            }));
        }
    }

    /// The text of `record`, to be compared with others by [`Self::reaches`].
    pub(crate) fn compared<'a>(&self, record: RecordView<'a>) -> Option<Compared<'a>> {
        indexed_text(record, self.field).map(|text| Compared::new(self.rule, text))
    }

    /// Whether the lexical similarity of `text`, that of the record at `left`,
    /// and the text of `other`, stored at `right`, is at least `threshold`. That of their fields is never above it, acronyms aside.
    pub(crate) fn reaches(
        &self,
        (text, left): (&mut Compared<'_>, usize),
        (other, right): (RecordView<'_>, usize),
        threshold: f32,
    ) -> bool {
        let chars = self.outlines.entry(left).chars as usize;
        indexed_text(other, self.field).is_some_and(|other| {
            let other = (other, self.outlines.entry(right));
            text.reaching(other, chars, threshold).is_some()
        })
    }

    /// [`Self::reach_each`] for one text.
    pub(crate) fn reach(&self, left: usize, right: usize, threshold: f32) -> Reach {
        let (a, b) = (self.outlines.entry(left), self.outlines.entry(right));
        let alone = [a.signature & !b.signature, b.signature & !a.signature].map(count_bits);
        self.told((a, left), (b, right), alone, threshold)
    }

    fn told(
        &self,
        (a, left): (&Entry, usize),
        (b, right): (&Entry, usize),
        alone: [u8; 2],
        threshold: f32,
    ) -> Reach {
        if a.trigrams == 0 || b.trigrams == 0 {
            Reach::Missing
        } else if self.bounded((a, left), (b, right), alone, threshold) {
            Reach::Alike
        } else if a.may_be_acronym_of(b) || b.may_be_acronym_of(a) {
            Reach::Acronym
        } else {
            Reach::Different
        }
    }

    /// Whether the texts of two indexed records may have a lexical
    /// similarity of at least `threshold`: `false` only when the bounds of
    /// their sizes and summaries prove they do not.
    pub(crate) fn may_reach(&self, left: usize, right: usize, threshold: f32) -> bool {
        let (a, b) = (self.outlines.entry(left), self.outlines.entry(right));
        let alone = [a.signature & !b.signature, b.signature & !a.signature].map(count_bits);
        self.bounded((a, left), (b, right), alone, threshold)
    }

    /// [`Self::may_reach`] of two entries and their slots, given the bits that
    /// each signature has alone.
    fn bounded(
        &self,
        (a, left): (&Entry, usize),
        (b, right): (&Entry, usize),
        alone: [u8; 2],
        threshold: f32,
    ) -> bool {
        let sketch = |entry: &Entry, slot: usize| Sketch {
            rule: self.rule,
            chars: entry.chars as usize,
            trigrams: entry.trigrams as usize,
            characters: self.outlines.characters(slot),
        };
        sketch(a, left).may_reach(&sketch(b, right), alone, threshold)
    }

    /// The bounds of the texts of `slots`, in that order, with a batch of
    /// nothing after the last.
    pub(crate) fn fill(&self, texts: &mut TextBlock, slots: &[u32], parallel: bool) {
        use rayon::prelude::*;
        let bounds = |&slot: &u32| {
            let entry = self.outlines.entry(slot as usize);
            (entry.signature, entry.sizes())
        };
        let TextBlock { signatures, sizes } = texts;
        if parallel {
            let slots = slots.par_iter().map(bounds);
            slots.unzip_into_vecs(signatures, sizes);
        } else {
            signatures.clear();
            sizes.clear();
            for (signature, size) in slots.iter().map(bounds) {
                signatures.push(signature);
                sizes.push(size);
            }
        }
        signatures.extend([0; BATCH]);
        sizes.extend([[0.0; 2]; BATCH]);
    }

    /// The most the text of `left` may be similar to [`BATCH`] texts, given
    /// their signatures and sizes ([`TextBlock`]): the bound of [`Self::may_reach`] without the
    /// character counts, which only let more pairs through.
    #[allow(clippy::needless_bitwise_bool)] // Without branches, by several at once.
    pub(crate) fn most_similar_block(
        &self,
        left: usize,
        (signatures, sizes): (&[u128; BATCH], &[[f32; 2]; BATCH]),
    ) -> [f32; BATCH] {
        #[allow(clippy::cast_precision_loss)]
        let longest_edited = self.rule.longest() as f32;
        let trigrams_count = self.rule == Rule::Larger;
        let entry = self.outlines.entry(left);
        let [chars, trigrams] = entry.sizes();
        let alone = univo_simd::exclusive_bits(entry.signature, signatures);
        let mut most = [0.0; BATCH];
        // The arithmetic of `Sketch::may_reach` on the same whole numbers,
        // as floats and without branches.
        for ((most, &[other_chars, other_trigrams]), &[missing, other_missing]) in
            most.iter_mut().zip(sizes).zip(&alone)
        {
            let shared = (trigrams - f32::from(missing))
                .max(0.0)
                .min((other_trigrams - f32::from(other_missing)).max(0.0));
            let union = trigrams + other_trigrams - shared;
            let longest = chars.max(other_chars);
            let edits =
                f32::from(missing.max(other_missing).div_ceil(3)).max((chars - other_chars).abs());
            let jaccard = if union == 0.0 { 1.0 } else { shared / union };
            let jaccard = if trigrams_count { jaccard } else { 0.0 };
            let edited = if longest == 0.0 {
                1.0
            } else {
                1.0 - edits / longest
            };
            let edited = if longest <= longest_edited {
                edited
            } else {
                0.0
            };
            *most = f32::max(jaccard, edited);
        }
        most
    }

    /// Begins to read the entry of `slot`, for [`Self::fetch`].
    #[inline]
    fn fetch_ahead(&self, slot: u32) {
        if self.outlines.places.is_empty() {
            univo_simd::read_ahead(&self.outlines.entries, slot as usize);
        }
    }

    /// The entries of at most [`BATCH`] slots.
    fn fetch(&self, slots: &[u32]) -> [Entry; BATCH] {
        let mut entries = [Entry::default(); BATCH];
        let Outlines {
            places,
            entries: held,
            ..
        } = &self.outlines;
        // Asked once: this is the most frequent read of a report.
        if places.is_empty() {
            for (entry, &slot) in entries.iter_mut().zip(slots) {
                *entry = held[slot as usize];
            }
        } else {
            for (entry, &slot) in entries.iter_mut().zip(slots) {
                *entry = held[places[slot as usize] as usize];
            }
        }
        entries
    }
}

impl Lists {
    /// The posting lists and length buckets one search must read, rarest
    /// first.
    fn plan(
        &self,
        partition: u64,
        (text, trigrams, rule): (&str, &Trigrams, Rule),
        threshold: f32,
    ) -> Vec<&[u32]> {
        let frequency = |trigram: u64| (self.frequency(partition, trigram), trigram);
        let mut chosen: Vec<u64> = Vec::new();

        // Jaccard filter: the rarest trigrams of the query.
        if rule == Rule::Larger {
            let size = trigrams.len();
            let shared = ceil_count(f64::from(threshold) * exact(size) - 1e-4).max(1);
            let mut rarest = trigrams.iter().collect::<Vec<_>>();
            rarest.sort_unstable_by_key(|trigram| frequency(*trigram));
            chosen.extend(&rarest[..(size.saturating_sub(shared) + 1).min(size)]);
        }

        // Edit filter, for each edit distance the candidate lengths allow.
        let mut scanned = Vec::new();
        let chars = text.chars().count();
        if chars <= rule.longest() {
            let positions = positional_trigrams(text);
            let padded = chars + 4;
            let mut bands = edit_bands(chars, threshold, self.longest as usize);
            let scan = bands.partition_point(|(distance, _)| 3 * (distance + 1) <= padded);
            scanned.extend(bands.drain(scan..).map(|(_, lengths)| lengths));
            if chars > MAX_EDIT_CHARS {
                // What the largest distance reads is enough for the others.
                bands.drain(..bands.len().saturating_sub(1));
            }
            for (distance, _) in bands {
                let segments = distance + 1;
                let (base, longer) = (padded / segments, padded % segments);
                let mut start = 0;
                for segment in 0..segments {
                    let end = start + base + usize::from(segment < longer);
                    // Trigrams starting at `start..=end - 3` lie inside.
                    let best = positions[start..=end - 3]
                        .iter()
                        .copied()
                        .min_by_key(|trigram| frequency(*trigram));
                    chosen.extend(best);
                    start = end;
                }
            }
        }

        chosen.sort_unstable_by_key(|trigram| frequency(*trigram));
        chosen.dedup();
        let mut lists: Vec<&[u32]> = chosen
            .into_iter()
            .map(|trigram| self.postings(partition, trigram))
            .collect();
        for lengths in scanned {
            lists.extend(lengths.filter_map(|length| {
                let length = u32::try_from(length).ok()?;
                self.lengths.get(&(partition, length)).map(Vec::as_slice)
            }));
        }
        lists
    }
}

/// For a query of `chars` characters, the lengths a text can have while its
/// edit similarity reaches `threshold`, grouped by the largest edit
/// distance each allows: `1 - d / max(m, n) ≥ t` gives `t·m ≤ n ≤ m / t`
/// and `d ≤ (1 - t)·max(m, n)`. Lengths stop at `most`. Bounds are widened slightly against
/// rounding.
fn edit_bands(chars: usize, threshold: f32, most: usize) -> Vec<(usize, RangeInclusive<usize>)> {
    let (length, threshold) = (exact(chars), f64::from(threshold));
    let shortest = ceil_count(threshold * length - 1e-3).max(1);
    let longest = floor_count(length / threshold + 1e-3).min(most).max(chars);
    let mut bands: Vec<(usize, RangeInclusive<usize>)> = Vec::new();
    for other in shortest..=longest {
        let distance = most_edits(chars.max(other), threshold);
        match bands.last_mut() {
            Some((last, lengths)) if *last == distance => *lengths = *lengths.start()..=other,
            _ => bands.push((distance, other..=other)),
        }
    }
    bands
}

/// The largest distance of two texts, the longer one of `longest`
/// characters, whose edit similarity reaches `threshold`.
fn most_edits(longest: usize, threshold: f64) -> usize {
    floor_count((1.0 - threshold) * exact(longest) + 1e-3)
}

/// Records already read during one search: a bitmap over every slot when
/// the partition is a large share of the index, a hash set otherwise, so
/// that a search in a small partition does not allocate for the whole index.
enum Seen {
    Bitmap(Vec<u64>),
    Set(HashSet<u32>),
}

impl Seen {
    fn new(slots: usize, partition: usize) -> Self {
        if partition.saturating_mul(32) >= slots {
            Self::Bitmap(vec![0; slots.div_ceil(64)])
        } else {
            Self::Set(HashSet::with_capacity(partition.min(1024)))
        }
    }

    /// Records `slot`, and returns whether it was new.
    fn insert(&mut self, slot: u32) -> bool {
        match self {
            Self::Bitmap(words) => {
                let (word, bit) = (slot as usize / 64, 1u64 << (slot % 64));
                let new = words[word] & bit == 0;
                words[word] |= bit;
                new
            }
            Self::Set(set) => set.insert(slot),
        }
    }
}

/// Sizes a candidate needs before its text is read: a Jaccard index of `t`
/// needs `t·|A| ≤ |B| ≤ |A| / t`, and an edit similarity of `t` needs
/// `t·m ≤ n ≤ m / t` characters, both texts within the edit limit.
struct SizeFilter {
    trigrams: RangeInclusive<usize>,
    chars: Option<RangeInclusive<usize>>,
}

impl SizeFilter {
    fn new(chars: usize, trigrams: usize, threshold: f32, rule: Rule) -> Self {
        let threshold = f64::from(threshold);
        let range = |size: usize| {
            ceil_count(threshold * exact(size) - 1e-3)..=floor_count(exact(size) / threshold + 1e-3)
        };
        Self {
            trigrams: match rule {
                Rule::Larger => range(trigrams),
                // The size of no text.
                Rule::Edit => usize::MAX..=usize::MAX,
            },
            chars: (chars <= rule.longest()).then(|| {
                let lengths = range(chars);
                *lengths.start()..=(*lengths.end()).min(rule.longest())
            }),
        }
    }

    fn admits(&self, (chars, trigrams): (u32, u32)) -> bool {
        let (chars, trigrams) = (chars as usize, trigrams as usize);
        trigrams > 0
            && (self.trigrams.contains(&trigrams)
                || self
                    .chars
                    .as_ref()
                    .is_some_and(|lengths| lengths.contains(&chars)))
    }
}

/// What a search reads first of a record, 32 bytes that never straddle a
/// cache line: the signature of its text's trigrams ([`Summary`]), and the
/// characters and distinct trigrams of the text. Zero trigrams, and an
/// empty signature, when the record has no indexed text. Most candidates
/// are rejected on these alone.
#[derive(Debug, Clone, Copy, Default)]
#[repr(align(32))]
struct Entry {
    signature: u128,
    chars: u32,
    trigrams: u32,
    /// Whether the text has the form of an acronym, and whether it has words
    /// whose initials make one ([`univo_core::AcronymKeys`]).
    acronym: bool,
    initials: bool,
}

/// What the bounds tell of two texts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Reach {
    /// One of them is missing.
    Missing,
    /// Too different to be alike, and none has the form of an acronym of the
    /// other.
    Different,
    /// Too different to be alike, unless one is the acronym of the other.
    Acronym,
    /// Perhaps alike.
    Alike,
}

impl Entry {
    /// `false` when it is not. The keys, in the records, tell more.
    fn may_be_acronym_of(&self, other: &Self) -> bool {
        self.acronym && other.initials
    }

    /// Characters and trigrams as floats, exact below 2^24.
    #[allow(clippy::cast_precision_loss)]
    fn sizes(&self) -> [f32; 2] {
        [self.chars as f32, self.trigrams as f32]
    }
}

/// What the bounds read first of several texts, copied next to each other: a
/// text compared with all of them then reads memory in order.
#[derive(Default)]
pub(crate) struct TextBlock {
    signatures: Vec<u128>,
    sizes: Vec<[f32; 2]>,
}

impl TextBlock {
    /// Those at the places `at` gives for each of a batch.
    #[inline]
    pub(crate) fn read(&self, at: impl Fn(usize) -> usize) -> ([u128; BATCH], [[f32; 2]; BATCH]) {
        let (mut signatures, mut sizes) = ([0; BATCH], [[0.0; 2]; BATCH]);
        for (place, (signature, size)) in signatures.iter_mut().zip(&mut sizes).enumerate() {
            let at = at(place);
            (*signature, *size) = (self.signatures[at], self.sizes[at]);
        }
        (signatures, sizes)
    }
}

/// Entries fetched together by a search.
pub(crate) const BATCH: usize = SIGNATURES;

/// Buckets of the character counts a [`Summary`] keeps.
const BUCKETS: usize = 32;

/// What the bounds of [`Sketch::may_reach`] read from a text, 48 bytes.
#[derive(Debug, Clone, Copy, Default)]
struct Summary {
    /// The bit of each trigram's hash.
    signature: u128,
    /// Characters by hashed bucket, for the texts that are compared by edit
    /// distance, zeros for the others. A count stops at 255, which only
    /// hides differences.
    characters: [u8; BUCKETS],
}

impl Summary {
    /// The summary of a text, and how many distinct trigrams it has.
    fn of(indexed: Indexed<'_>, longest: usize) -> (Self, usize) {
        let text = indexed.text;
        let mut distinct = [0u64; MAX_EDIT_CHARS + 2];
        if text.len() + 2 > distinct.len() {
            let trigrams = indexed.trigrams();
            return (Self::new(text, &trigrams, longest), trigrams.len());
        }
        // Without sorting them: one whose bit is not set yet is new, and few
        // others are looked for among those before.
        let (mut signature, mut count) = (0, 0);
        for trigram in trigram_codes(text) {
            let bit = signature_bit(trigram);
            if signature & bit == 0 || !distinct[..count].contains(&trigram) {
                distinct[count] = trigram;
                count += 1;
            }
            signature |= bit;
        }
        (Self::with(signature, text, longest), count)
    }

    fn new(text: &str, trigrams: &Trigrams, longest: usize) -> Self {
        let bits = trigrams.iter().map(signature_bit);
        Self::with(bits.fold(0, |bits, bit| bits | bit), text, longest)
    }

    fn with(signature: u128, text: &str, longest: usize) -> Self {
        let mut characters = [0u8; BUCKETS];
        if text.chars().nth(longest).is_none() {
            for character in text.chars() {
                let bucket = u32::from(character).wrapping_mul(0x9E37_79B9) >> 27;
                let count = &mut characters[bucket as usize];
                *count = count.saturating_add(1);
            }
        }
        Self {
            signature,
            characters,
        }
    }
}

/// The bit of a trigram in a signature.
fn signature_bit(trigram: u64) -> u128 {
    1 << (trigram.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 57)
}

/// The bits set in part of a signature.
#[allow(clippy::cast_possible_truncation)] // At most 128.
fn count_bits(bits: u128) -> u8 {
    bits.count_ones() as u8
}

/// Edits needed at least between two texts, from their character counts:
/// the larger of the characters each has in excess, bucket by bucket.
fn bag_distance(characters: &[u8; BUCKETS], other: &[u8; BUCKETS]) -> usize {
    let (mut excess, mut missing) = (0u32, 0u32);
    for (&a, &b) in characters.iter().zip(other) {
        excess += u32::from(a.saturating_sub(b));
        missing += u32::from(b.saturating_sub(a));
    }
    excess.max(missing) as usize
}

/// A text as the bounds see it: its characters, distinct trigrams and
/// [`Summary`], but for the signatures, compared a batch at a time. The character counts are behind a reference, so that a
/// candidate rejected without them does not read them.
struct Sketch<'a> {
    rule: Rule,
    chars: usize,
    trigrams: usize,
    characters: &'a [u8; BUCKETS],
}

impl Sketch<'_> {
    /// Whether the texts may reach `threshold`, given the bits that each
    /// one's signature has and the other's lacks: `false` only when upper
    /// bounds of both their Jaccard index and their edit similarity are
    /// below it (see the module documentation). The bounds use the
    /// comparator's own arithmetic, so a score at the threshold passes.
    fn may_reach(&self, other: &Self, alone: [u8; 2], threshold: f32) -> bool {
        let [missing, other_missing] = alone.map(usize::from);
        let shared = self
            .trigrams
            .saturating_sub(missing)
            .min(other.trigrams.saturating_sub(other_missing));
        let union = self.trigrams + other.trigrams - shared;
        if self.rule == Rule::Larger && (union == 0 || ratio(shared, union) >= threshold) {
            return true;
        }
        let longest = self.chars.max(other.chars);
        if longest > self.rule.longest() {
            return false;
        }
        let reaches = |edits| longest == 0 || 1.0 - ratio(edits, longest) >= threshold;
        let edits = missing
            .max(other_missing)
            .div_ceil(3)
            .max(self.chars.abs_diff(other.chars));
        // The character counts are another cache line: only when needed.
        reaches(edits) && reaches(edits.max(bag_distance(self.characters, other.characters)))
    }
}

/// `numerator / denominator` as `univo_core` computes similarities.
#[allow(clippy::cast_precision_loss)]
fn ratio(numerator: usize, denominator: usize) -> f32 {
    numerator as f32 / denominator as f32
}

/// A count as a float; counts here are character and trigram numbers, far
/// below 2^52, so the conversion is exact.
#[allow(clippy::cast_precision_loss)]
fn exact(count: usize) -> f64 {
    count as f64
}

/// The smallest count at least `value`, 0 for negative values.
#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
fn ceil_count(value: f64) -> usize {
    value.ceil().max(0.0) as usize
}

/// The largest count at most `value`, 0 for negative values.
#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
fn floor_count(value: f64) -> usize {
    value.floor().max(0.0) as usize
}

#[cfg(test)]
mod tests {
    use super::*;
    use univo_core::PreparedRecord;
    use univo_core::{FieldPath, Map, RecordId, Schema, Text, Value, prepare};

    fn summary(text: &str) -> (Summary, Trigrams) {
        let grams = Trigrams::new(text);
        (Summary::new(text, &grams, MAX_EDIT_CHARS), grams)
    }

    fn sketch<'a>(text: &str, (summary, grams): &'a (Summary, Trigrams)) -> Sketch<'a> {
        Sketch {
            rule: Rule::Larger,
            chars: text.chars().count(),
            trigrams: grams.len(),
            characters: &summary.characters,
        }
    }

    #[test]
    fn trigrams_counted_without_sorting_are_those_of_the_set() {
        let mut texts: Vec<String> = ["a", "aaaa", "abababab", "\u{6771}\u{4EAC} \u{6771}\u{4EAC}"]
            .map(str::to_owned)
            .to_vec();
        texts.extend((0..200u32).map(|number| {
            let letters = (0..number % 70).map(|at| {
                let letter = number.wrapping_mul(at * at + 7) % (2 + number % 25);
                char::from(b'a' + u8::try_from(letter).unwrap())
            });
            format!("x{}", letters.collect::<String>())
        }));
        for mode in [TextMode::Lexical, TextMode::Edit] {
            let kind = Text {
                mode,
                ..Text::default()
            };
            let path = FieldPath::parse("t").unwrap();
            let schema = Schema::builder().text(path, kind).build().unwrap();
            for text in &texts {
                let value = Value::Map(
                    univo_core::Map::new(vec![("t".into(), Value::Str(text.clone()))]).unwrap(),
                );
                let record = univo_core::prepare(&schema, &value).unwrap();
                let indexed = indexed_text((&record).into(), 0).unwrap();
                let set = Trigrams::new(text);
                let (found, count) = Summary::of(indexed, MAX_EDIT_CHARS);
                let expected = Summary::new(text, &set, MAX_EDIT_CHARS);
                assert_eq!(count, set.len(), "{text}");
                assert_eq!(found.signature, expected.signature, "{text}");
                assert_eq!(found.characters, expected.characters, "{text}");
            }
        }
    }

    /// Every pair of `texts` at thresholds around its score: a rejected
    /// pair never reaches the threshold. Returns the rejections.
    fn check_signatures(texts: &[String]) -> usize {
        let summaries: Vec<_> = texts.iter().map(|text| summary(text)).collect();
        let mut rejected = 0;
        for (a, a_summary) in texts.iter().zip(&summaries) {
            let a_sketch = sketch(a, a_summary);
            for (b, b_summary) in texts.iter().zip(&summaries) {
                let b_sketch = sketch(b, b_summary);
                let (a_bits, b_bits) = (a_summary.0.signature, b_summary.0.signature);
                let alone = [a_bits & !b_bits, b_bits & !a_bits].map(count_bits);
                let (score, _) = lexical_similarity((a, None), (b, None));
                for threshold in [
                    0.1,
                    0.5,
                    0.8,
                    0.9,
                    1.0,
                    score,
                    score.next_up(),
                    score.next_down(),
                ] {
                    if !(threshold > 0.0 && threshold <= 1.0) {
                        continue;
                    }
                    if !a_sketch.may_reach(&b_sketch, alone, threshold) {
                        rejected += 1;
                        assert!(score < threshold, "{a:?} {b:?} {score} {threshold}");
                    }
                }
            }
        }
        rejected
    }

    #[test]
    fn signatures_never_reject_short_texts_that_reach_the_threshold() {
        // Every text of up to four characters over a small alphabet with a
        // space and a multibyte letter, and long repetitions around the
        // edit limit.
        let alphabet = ['a', 'b', ' ', 'é'];
        let mut texts = Vec::new();
        for length in 1..=4u32 {
            for mut value in 0..4usize.pow(length) {
                texts.push(
                    (0..length)
                        .map(|_| {
                            let character = alphabet[value % 4];
                            value /= 4;
                            character
                        })
                        .collect(),
                );
            }
        }
        for n in [15, 16, 21, 22, 63, 64, 65, 100] {
            texts.extend(["a".repeat(n), "é".repeat(n), "ab ".repeat(n / 3)]);
            texts.push(format!("{}b", "a".repeat(n - 1)));
        }
        assert!(check_signatures(&texts) > 10_000);
    }

    #[test]
    fn signatures_never_reject_names_that_reach_the_threshold() {
        // Names with typos, swapped and dropped words: the pairs search
        // meets, most of them below the threshold.
        let words = [
            "acme",
            "global",
            "institute",
            "of",
            "technology",
            "université",
            "paris",
            "saclay",
            "national",
            "research",
            "center",
            "société",
            "générale",
            "bank",
        ];
        let mut state = 0x2545_F491_4F6C_DD1Du64;
        let mut next = |bound: usize| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            usize::try_from(state % bound as u64).unwrap()
        };
        let mut texts = Vec::new();
        for _ in 0..160 {
            let count = 1 + next(5);
            let mut name: Vec<char> = (0..count)
                .map(|_| words[next(words.len())])
                .collect::<Vec<_>>()
                .join(" ")
                .chars()
                .collect();
            for _ in 0..next(3) {
                let at = next(name.len());
                match next(3) {
                    0 => {
                        name.remove(at);
                    }
                    1 => name.insert(at, 'x'),
                    _ => name[at] = 'e',
                }
            }
            texts.push(name.into_iter().collect());
        }
        assert!(check_signatures(&texts) > 50_000);
    }

    #[test]
    fn a_block_lets_through_every_text_that_may_reach_the_threshold() {
        let schema = Schema::builder()
            .text(FieldPath::parse("name").unwrap(), Text::default())
            .build()
            .unwrap();
        let words = ["acme", "corp", "génie", "a", "of", "bank", "1950-03-12", ""];
        let texts: Vec<String> = (0..75usize)
            .map(|i| match i % 5 {
                0 => format!("{} {}", words[i % 8], words[i / 8 % 8]),
                1 => format!("{}{}", words[i % 7], i % 11),
                2 => "ab ".repeat(i / 3),
                3 => "a".repeat(i),
                _ => words[i / 5 % 8].to_owned(),
            })
            .collect();
        let record = |text: &String| {
            let value = Map::new(vec![("name".into(), Value::Str(text.clone()))]).unwrap();
            prepare(&schema, &Value::Map(value)).unwrap()
        };
        let mut store = RecordStore::new(schema.clone(), usize::MAX);
        store.append(texts.iter().map(record).collect()).unwrap();
        let index = LexicalIndex::new(&store, 0).unwrap();
        // In another order than the slots, and read from every place.
        let slots: Vec<u32> = (0..75).rev().collect();
        let mut block = TextBlock::default();
        index.fill(&mut block, &slots, false);
        let (mut let_through, mut rejected) = (0, 0);
        for threshold in [0.3, 0.7, 0.88, 1.0] {
            for left in 0..texts.len() {
                for first in 0..slots.len() {
                    let (signatures, sizes) = block.read(|place| first + place);
                    let most = index.most_similar_block(left, (&signatures, &sizes));
                    for (&slot, most) in slots[first..].iter().zip(most) {
                        let reach = most >= threshold;
                        let exact = index.may_reach(left, slot as usize, threshold);
                        assert!(reach || !exact, "{left} {slot} {threshold}");
                        let_through += usize::from(exact);
                        rejected += usize::from(!reach);
                    }
                }
            }
        }
        assert!(
            let_through > 10_000 && rejected > 100_000,
            "{let_through} {rejected}"
        );
    }

    #[test]
    fn lists_left_to_the_first_search_find_the_same() {
        let schema = Schema::builder()
            .text(FieldPath::parse("name").unwrap(), Text::default())
            .build()
            .unwrap();
        let record = |i: usize| {
            let name = format!("{} {}", ["acme corp", "acne", "", "globex"][i % 4], i % 7);
            let value = Map::new(vec![("name".into(), Value::Str(name))]).unwrap();
            prepare(&schema, &Value::Map(value)).unwrap()
        };
        let mut store = RecordStore::new(schema.clone(), usize::MAX);
        let mut index = LexicalIndex::new(&store, 0).unwrap();
        let mut deferred = LexicalIndex::new(&store, 0).unwrap();
        deferred.defer_lists();
        // Appended before the first search, then after it.
        for from in [0, 40] {
            store
                .append((from..from + 40).map(record).collect())
                .unwrap();
            index.update(&store).unwrap();
            deferred.update(&store).unwrap();
            assert_eq!(deferred.held_lists().is_some(), from > 0);
            for query in &store.records()[..10] {
                let found = index.search(&store, query, 0.4, usize::MAX).unwrap();
                let later = deferred.search(&store, query, 0.4, usize::MAX).unwrap();
                assert_eq!(found, later);
            }
        }
        // Too late to forget lists already built.
        index.defer_lists();
        assert!(index.held_lists().is_some());
    }

    #[test]
    fn records_that_share_a_text_share_its_outline() {
        let schema = Schema::builder()
            .text(FieldPath::parse("name").unwrap(), Text::default())
            .build()
            .unwrap();
        let value = |name: &str| {
            let name = Value::Str(name.into());
            Value::Map(Map::new(vec![("name".into(), name)]).unwrap())
        };
        // The first ones come back later, before others that are new.
        let names = |distinct: usize| -> Vec<String> {
            let again = 60 - distinct;
            let name = |i: usize| match i.checked_sub(again).unwrap_or(i % distinct) {
                0 => String::new(),
                number => format!("{} {}", ["acme corp", "acne", "globex"][number % 3], number),
            };
            (0..60).map(name).collect()
        };
        // Batches of 8 or 44 texts that come back, or of 60 that do not.
        let batches = [[8, 60, 44], [60, 8, 60], [44, 44, 8], [60, 60, 60]];
        for (case, distinct) in batches.into_iter().enumerate() {
            let mut stores = [(); 2].map(|()| RecordStore::new(schema.clone(), usize::MAX));
            let mut indexes = [0, 1].map(|at| LexicalIndex::new(&stores[at], 0).unwrap());
            let mut held = 0;
            for (batch, distinct) in distinct.into_iter().enumerate() {
                let names = names(distinct);
                let mut shared: HashMap<&String, PreparedRecord> = HashMap::new();
                let sharing = names.iter().map(|name| {
                    let made = shared.entry(name);
                    made.or_insert_with(|| prepare(&schema, &value(name)).unwrap())
                        .clone()
                });
                let sharing: Vec<_> = sharing.collect();
                let alone = names.iter().map(|n| prepare(&schema, &value(n)).unwrap());
                stores[0].append(sharing).unwrap();
                stores[1].append(alone.collect()).unwrap();
                drop(shared);
                for (index, store) in indexes.iter_mut().zip(&stores) {
                    index.update(store).unwrap();
                }
                held += distinct;
                let [sharing, alone] = &indexes;
                assert_eq!(sharing.len(), alone.len());
                for slot in 0..alone.len() {
                    let of = |index: &LexicalIndex| {
                        let entry = *index.outlines.entry(slot);
                        let characters = *index.outlines.characters(slot);
                        (entry.signature, entry.chars, entry.trigrams, characters)
                    };
                    assert_eq!(of(sharing), of(alone), "{case} {batch} {slot}");
                }
                for query in &stores[1].records()[..alone.len()] {
                    let [found, expected] = [0, 1].map(|at| {
                        let (index, store) = (&indexes[at], &stores[at]);
                        index.search(store, query, 0.5, usize::MAX).unwrap()
                    });
                    assert_eq!(found, expected);
                }
            }
            assert_eq!(indexes[0].outlines.entries.len(), held);
            assert_eq!(indexes[1].outlines.entries.len(), 180);
            // No place is read when no text comes back.
            assert_eq!(indexes[0].outlines.places.is_empty(), case == 3);
            assert_eq!(indexes[1].outlines.places.len(), 0);
        }
    }

    #[test]
    fn lower_slots_are_skipped_but_counted_against_the_work_limit() {
        let schema = Schema::builder()
            .text(FieldPath::parse("name").unwrap(), Text::default())
            .build()
            .unwrap();
        let names = [
            "acme corp",
            "acme corporation",
            "acme co",
            "acne corp",
            "acme",
        ];
        let records: Vec<_> = (0..60)
            .map(|i| {
                let name = format!("{} {}", names[i % names.len()], i % 7);
                let value = Map::new(vec![("name".into(), Value::Str(name))]).unwrap();
                prepare(&schema, &Value::Map(value)).unwrap()
            })
            .collect();
        let mut store = RecordStore::new(schema, usize::MAX);
        store.append(records.clone()).unwrap();
        let index = LexicalIndex::new(&store, 0).unwrap();
        let slots = |found: &LexicalSearch| {
            let mut slots: Vec<_> = found.matches.iter().map(|found| found.slot).collect();
            slots.sort_unstable();
            slots
        };
        let mut truncations = 0;
        for query in &records[..10] {
            let all = index
                .search_from(&store, query.into(), 0.5, usize::MAX, 0)
                .unwrap();
            for max_entries in 0..=all.entries_read + 1 {
                let from_zero = index
                    .search_from(&store, query.into(), 0.5, max_entries, 0)
                    .unwrap();
                truncations += usize::from(from_zero.truncated);
                for min_slot in [0, 1, 7, 30, 59, 60] {
                    let from = index
                        .search_from(&store, query.into(), 0.5, max_entries, min_slot)
                        .unwrap();
                    assert_eq!(from.entries_read, from_zero.entries_read);
                    assert_eq!(from.truncated, from_zero.truncated);
                    let expected: Vec<_> = slots(&from_zero)
                        .into_iter()
                        .filter(|&slot| slot >= min_slot)
                        .collect();
                    assert_eq!(slots(&from), expected);
                }
            }
        }
        assert!(truncations > 100);
    }

    #[test]
    fn removed_records_are_neither_matched_nor_verified() {
        let schema = Schema::builder()
            .id_field(FieldPath::parse("row").unwrap())
            .text(FieldPath::parse("name").unwrap(), Text::default())
            .build()
            .unwrap();
        let record = |row: i64, name: &str| {
            let value = Map::new(vec![
                ("row".into(), Value::Int(row)),
                ("name".into(), Value::Str(name.into())),
            ])
            .unwrap();
            prepare(&schema, &Value::Map(value)).unwrap()
        };
        // The second name passes the size filter, then fails the bounds.
        let names = ["acme corp", "acme xyzw", "acme corp"];
        let mut store = RecordStore::new(schema.clone(), usize::MAX);
        store
            .append(
                names
                    .iter()
                    .zip(0..)
                    .map(|(name, row)| record(row, name))
                    .collect(),
            )
            .unwrap();
        let index = LexicalIndex::new(&store, 0).unwrap();
        let query = record(9, "acme corp");
        let search = |store: &RecordStore| {
            let found = index.search(store, &query, 0.7, usize::MAX).unwrap();
            let slots: Vec<_> = found.matches.iter().map(|found| found.slot).collect();
            (slots, found.candidates_verified)
        };
        assert_eq!(search(&store), (vec![0, 2], 3));
        store.remove(&[RecordId::Int(0)]).unwrap();
        assert_eq!(search(&store), (vec![2], 2));
        store.remove(&[RecordId::Int(1)]).unwrap();
        assert_eq!(search(&store), (vec![2], 1));
    }
}
