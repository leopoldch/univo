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

use std::collections::{HashMap, HashSet};
use std::ops::RangeInclusive;
use std::sync::{PoisonError, RwLock, RwLockReadGuard};

use univo_core::{
    EditPattern, Error, FieldKind, FieldState, MAX_EDIT_CHARS, PreparedRecord, Result, Signal,
    TextMode, edit_similarity, lexical_similarity, partition_fingerprint, positional_trigrams,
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
struct Compared<'a> {
    rule: Rule,
    text: &'a str,
    trigrams: &'a [u64],
    /// The positions of the characters of `text`, for the first long text it
    /// is compared with to compute.
    pattern: Option<EditPattern>,
}

impl<'a> Compared<'a> {
    fn new(rule: Rule, text: &'a str, trigrams: &'a [u64]) -> Self {
        Self {
            rule,
            text,
            trigrams,
            pattern: None,
        }
    }

    /// The similarity with another text of `chars` characters, when it is at
    /// least `threshold`.
    fn reaching(
        &mut self,
        (other, trigrams, chars): (&str, &[u64], usize),
        own_chars: usize,
        threshold: f32,
    ) -> Option<(f32, Signal)> {
        let found = if self.rule == Rule::Larger {
            lexical_similarity(self.text, self.trigrams, other, trigrams)
        } else if let Some(similarity) = edit_similarity(self.text, other) {
            (similarity, Signal::EditDistance)
        } else {
            let longest = chars.max(own_chars);
            let distance = self
                .pattern
                .get_or_insert_with(|| EditPattern::new(self.text))
                .within(other, chars, most_edits(longest, f64::from(threshold)))?;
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
    /// What a search reads first of each record, by slot.
    entries: Vec<Entry>,
    /// Character counts of each record's text, by slot ([`Summary`]); read
    /// only for the candidates their [`Entry`] does not reject.
    characters: Vec<[u8; BUCKETS]>,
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

impl Lists {
    fn add(&mut self, record: &PreparedRecord, (field, rule): (usize, Rule), slot: u32) {
        let Some((text, trigrams)) = indexed_text(record, field) else {
            return;
        };
        let partition = partition_fingerprint(record);
        for trigram in trigrams {
            let list = self.postings.entry((partition, *trigram)).or_default();
            list.push(slot);
        }
        let chars = text.chars().count();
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

/// A record, with the entry and character counts to fill from it.
type Filled<'a> = ((&'a PreparedRecord, &'a mut Entry), &'a mut [u8; BUCKETS]);

/// The normalized text and trigrams of a field that gives lexical evidence.
fn indexed_text(record: &PreparedRecord, field: usize) -> Option<(&str, &[u64])> {
    let prepared = &record.fields()[field];
    match &prepared.state {
        FieldState::Text(text) if !text.trim().is_empty() => Some((text, prepared.trigrams()?)),
        _ => None,
    }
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
            entries: Vec::new(),
            characters: Vec::new(),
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
                for (record, slot) in store.records()[..self.len()].iter().zip(0..) {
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
    pub(crate) fn lists_for(
        &self,
        store: &RecordStore,
        slots: &[usize],
        max_entries: usize,
    ) -> Option<Lists> {
        if self.held_lists().is_some() {
            return None;
        }
        let records = &store.records()[..self.len()];
        // Every list wanted, numbered.
        let mut numbers: HashMap<(u64, u64), u32, _> = HashMap::with_hasher(FxBuildHasher);
        let mut number = |key| {
            let next = u32::try_from(numbers.len()).unwrap_or(u32::MAX);
            numbers.entry(key).or_insert(next);
        };
        // Lengths above those compared by edit distance in every mode.
        let mut long: Vec<u64> = Vec::new();
        if self.rule == Rule::Edit {
            let chars = self.entries.iter().map(|entry| u64::from(entry.chars));
            long.extend(chars.filter(|&chars| chars > MAX_EDIT_CHARS as u64));
            long.sort_unstable();
            long.dedup();
        }
        for &slot in slots {
            let Some((_, trigrams)) = indexed_text(&records[slot], self.field) else {
                continue;
            };
            let partition = partition_fingerprint(&records[slot]);
            let lengths = (1..=MAX_EDIT_CHARS as u64).map(|length| LENGTH_KEY | length);
            for code in trigrams.iter().copied().chain(lengths) {
                number((partition, code));
            }
            for &length in &long {
                number((partition, LENGTH_KEY | length));
            }
        }
        let wanted = |slot: usize, visit: &mut dyn FnMut(usize)| {
            let Some((_, trigrams)) = indexed_text(&records[slot], self.field) else {
                return;
            };
            let partition = partition_fingerprint(&records[slot]);
            let length = LENGTH_KEY | u64::from(self.entries[slot].chars);
            for &code in trigrams.iter().chain([&length]) {
                if let Some(&number) = numbers.get(&(partition, code)) {
                    visit(number as usize);
                }
            }
        };
        let size = records.len().div_ceil(LIST_PARTS).max(1);
        let part = |part: usize| part * size..((part + 1) * size).min(records.len());
        let parts = records.len().div_ceil(size);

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
        self.entries.iter().all(joined)
    }

    /// The schema field indexed.
    pub(crate) fn field(&self) -> usize {
        self.field
    }

    /// Number of records, indexed or not.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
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
            + self.entries.capacity() * size_of::<Entry>()
            + self.characters.capacity() * BUCKETS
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
        let first = self.entries.len();
        let records = &store.records()[first..];
        let held = self.lists.get_mut();
        let mut lists = held.unwrap_or_else(PoisonError::into_inner).take();
        if lists.is_none() && !self.deferred {
            lists = Some(Lists::default());
        }
        self.entries.resize(store.len(), Entry::default());
        self.characters.resize(store.len(), [0; BUCKETS]);
        let (field, longest) = (self.field, self.rule.longest());
        let fill = |((record, entry), characters): Filled<'_>| {
            if let Some((text, trigrams)) = indexed_text(record, field) {
                let summary = Summary::new(text, trigrams, longest);
                (entry.signature, *characters) = (summary.signature, summary.characters);
                let chars = text.chars().count();
                entry.chars = u32::try_from(chars).unwrap_or(u32::MAX);
                entry.trigrams = u32::try_from(trigrams.len()).unwrap_or(u32::MAX);
            }
        };
        let entries = &mut self.entries[first..];
        let characters = &mut self.characters[first..];
        if rayon::current_thread_index().is_some() {
            use rayon::prelude::*;
            let filled = records.par_iter().zip(entries).zip(characters);
            filled.with_min_len(1024).for_each(fill);
        } else {
            records.iter().zip(entries).zip(characters).for_each(fill);
        }
        if let Some(lists) = &mut lists {
            for (record, slot) in records.iter().zip(first..) {
                lists.add(record, (field, self.rule), slot_number(slot)?);
            }
        }
        // Neighbours often share a partition: counted by runs.
        for run in records.chunk_by(|a, b| a.partition() == b.partition()) {
            let partition = partition_fingerprint(&run[0]);
            *self.partition_sizes.entry(partition).or_default() += run.len();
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
    pub fn search(
        &self,
        store: &RecordStore,
        query: &PreparedRecord,
        threshold: f32,
        max_entries: usize,
    ) -> Result<LexicalSearch> {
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
        query: &PreparedRecord,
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
        query: &PreparedRecord,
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
        let records = store.records();
        let mut result = LexicalSearch::default();
        let Some((text, trigrams)) = indexed_text(query, self.field) else {
            return Ok(result);
        };
        let partition = partition_fingerprint(query);
        let lists = lists.plan(partition, (text, trigrams, self.rule), threshold);

        let chars = text.chars().count();
        let filter = SizeFilter::new(chars, trigrams.len(), threshold, self.rule);
        let summary = Summary::new(text, trigrams, self.rule.longest());
        let mut compared = Compared::new(self.rule, text, trigrams);
        let sketch = Sketch {
            rule: self.rule,
            chars,
            trigrams: trigrams.len(),
            characters: &summary.characters,
        };
        let mut seen = Seen::new(
            self.entries.len(),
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
                        characters: &self.characters[slot],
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
                    let candidate = &records[slot];
                    if candidate.partition() != query.partition() {
                        continue;
                    }
                    let Some((other, other_trigrams)) = indexed_text(candidate, self.field) else {
                        continue;
                    };
                    result.candidates_verified += 1;
                    let other = (other, other_trigrams, entry.chars as usize);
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

    /// [`Self::may_reach`] of the text of `left` with that of each of
    /// `others`, pushed to `reach`; `None` when one has no text.
    pub(crate) fn reach_each(
        &self,
        left: usize,
        others: &[usize],
        threshold: f32,
        reach: &mut Vec<Option<bool>>,
    ) {
        let texts = |slot: usize| self.entries[slot].trigrams > 0;
        if !texts(left) {
            reach.resize(reach.len() + others.len(), None);
            return;
        }
        reach.extend(
            others
                .iter()
                .map(|&other| texts(other).then(|| self.may_reach(left, other, threshold))),
        );
    }

    /// Whether the texts of two indexed records may have a lexical
    /// similarity of at least `threshold`: `false` only when the bounds of
    /// their sizes and summaries prove they do not.
    pub(crate) fn may_reach(&self, left: usize, right: usize, threshold: f32) -> bool {
        let (a, b) = (&self.entries[left], &self.entries[right]);
        let alone = [a.signature & !b.signature, b.signature & !a.signature].map(count_bits);
        let sketch = |entry: &Entry, slot: usize| Sketch {
            rule: self.rule,
            chars: entry.chars as usize,
            trigrams: entry.trigrams as usize,
            characters: &self.characters[slot],
        };
        sketch(a, left).may_reach(&sketch(b, right), alone, threshold)
    }

    /// The bounds of the texts of `slots`, in that order, with a batch of
    /// nothing after the last.
    pub(crate) fn fill(&self, texts: &mut TextBlock, slots: &[u32], parallel: bool) {
        use rayon::prelude::*;
        let bounds = |&slot: &u32| {
            let entry = &self.entries[slot as usize];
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

    /// The most the text of `left` may be similar to [`BATCH`] texts of
    /// `block` from `first`: the bound of [`Self::may_reach`] without the
    /// character counts, which only let more pairs through.
    #[allow(clippy::needless_bitwise_bool)] // Without branches, by several at once.
    pub(crate) fn most_similar_block(
        &self,
        left: usize,
        block: &TextBlock,
        first: usize,
    ) -> [f32; BATCH] {
        #[allow(clippy::cast_precision_loss)]
        let longest_edited = self.rule.longest() as f32;
        let trigrams_count = self.rule == Rule::Larger;
        let entry = &self.entries[left];
        let [chars, trigrams] = entry.sizes();
        let mut signatures = [0; BATCH];
        signatures.copy_from_slice(&block.signatures[first..first + BATCH]);
        let alone = univo_simd::exclusive_bits(entry.signature, &signatures);
        let sizes = &block.sizes[first..first + BATCH];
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

    /// The entries of at most [`BATCH`] slots.
    fn fetch(&self, slots: &[u32]) -> [Entry; BATCH] {
        let mut entries = [Entry::default(); BATCH];
        for (entry, &slot) in entries.iter_mut().zip(slots) {
            *entry = self.entries[slot as usize];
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
        (text, trigrams, rule): (&str, &[u64], Rule),
        threshold: f32,
    ) -> Vec<&[u32]> {
        let frequency = |trigram: u64| (self.frequency(partition, trigram), trigram);
        let mut chosen: Vec<u64> = Vec::new();

        // Jaccard filter: the rarest trigrams of the query.
        if rule == Rule::Larger {
            let size = trigrams.len();
            let shared = ceil_count(f64::from(threshold) * exact(size) - 1e-4).max(1);
            let mut rarest = trigrams.to_vec();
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
}

impl Entry {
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
    fn new(text: &str, trigrams: &[u64], longest: usize) -> Self {
        let signature = trigrams.iter().fold(0, |bits, &trigram| {
            bits | 1 << (trigram.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 57)
        });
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
    use univo_core::{FieldPath, Map, RecordId, Schema, Text, Value, prepare, trigrams};

    fn summary(text: &str) -> (Summary, Box<[u64]>) {
        let grams = trigrams(text);
        (Summary::new(text, &grams, MAX_EDIT_CHARS), grams)
    }

    fn sketch<'a>(text: &str, (summary, grams): &'a (Summary, Box<[u64]>)) -> Sketch<'a> {
        Sketch {
            rule: Rule::Larger,
            chars: text.chars().count(),
            trigrams: grams.len(),
            characters: &summary.characters,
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
                let (score, _) = lexical_similarity(a, &a_summary.1, b, &b_summary.1);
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
                    let most = index.most_similar_block(left, &block, first);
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
                .search_from(&store, query, 0.5, usize::MAX, 0)
                .unwrap();
            for max_entries in 0..=all.entries_read + 1 {
                let from_zero = index
                    .search_from(&store, query, 0.5, max_entries, 0)
                    .unwrap();
                truncations += usize::from(from_zero.truncated);
                for min_slot in [0, 1, 7, 30, 59, 60] {
                    let from = index
                        .search_from(&store, query, 0.5, max_entries, min_slot)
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
