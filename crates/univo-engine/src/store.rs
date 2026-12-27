//! Stable slots with typed active IDs and tombstones for obsolete versions.

use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::sync::atomic::{AtomicU64, Ordering};

use univo_core::{Error, PreparedRecord, RecordId, Result, Schema};

/// Prepared records in stable slots. Tombstones retain their data until the
/// owning search index compacts; secondary indexes filter the active mask.
/// Store identity prevents indexing another store by accident.
#[derive(Debug)]
pub struct RecordStore {
    id: u64,
    schema: Schema,
    max_records: usize,
    records: Vec<PreparedRecord>,
    /// The slot of each active ID; empty between two batches when `for_reports`.
    ids: HashMap<RecordId, usize>,
    for_reports: bool,
    active: Vec<bool>,
    live: usize,
    /// The first slot of the second source, when two are linked.
    second: Option<usize>,
}

impl RecordStore {
    pub fn new(schema: Schema, max_records: usize) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        Self {
            id: NEXT.fetch_add(1, Ordering::Relaxed),
            schema,
            max_records,
            records: Vec::new(),
            ids: HashMap::new(),
            for_reports: false,
            active: Vec::new(),
            live: 0,
            second: None,
        }
    }

    /// Keeps the IDs in their records only, once each batch is checked: a
    /// report never looks a record up by its ID.
    pub(crate) fn for_reports(&mut self) {
        self.for_reports = true;
        self.ids = HashMap::new();
    }

    /// The active records of the source being filled, with their slots.
    fn filled(&self) -> impl Iterator<Item = (usize, &PreparedRecord)> {
        let slots = self.second.unwrap_or(0)..self.records.len();
        let slots = slots.filter(|&slot| self.active[slot]);
        slots.map(|slot| (slot, &self.records[slot]))
    }

    /// The records appended from here on are those of a second source, to be
    /// linked with the ones before: a pair has one of each, and an ID of one
    /// source says nothing of the same ID in the other. For a store that
    /// serves reports: removing by ID only knows the second source.
    pub(crate) fn begin_second(&mut self) {
        self.second = Some(self.records.len());
        self.ids = HashMap::new();
    }

    /// The first slot of the second source, when two are linked.
    pub(crate) fn second(&self) -> Option<usize> {
        self.second
    }

    /// The active slots from which a report reads pairs, each once, with
    /// those from [`Self::partners_from`] on.
    pub(crate) fn queries(&self) -> Vec<usize> {
        let end = self.second.unwrap_or(self.records.len());
        self.active_slots().take_while(|&slot| slot < end).collect()
    }

    /// The first slot that a query of a report is paired with.
    pub(crate) fn partners_from(&self, query: usize) -> usize {
        self.second.unwrap_or(query + 1)
    }

    /// Leaves out the record at `slot`, as removing it by its ID does.
    #[cfg(test)]
    pub(crate) fn deactivate(&mut self, slot: usize) {
        self.live -= usize::from(std::mem::take(&mut self.active[slot]));
    }

    /// Whether two records may be a pair: not when both are of one of two
    /// linked sources.
    pub(crate) fn may_pair(&self, left: usize, right: usize) -> bool {
        self.second
            .is_none_or(|second| (left < second) != (right < second))
    }

    /// Whether two records are one record given twice: the same ID, unless
    /// two sources are linked.
    pub(crate) fn same_id(&self, left: &PreparedRecord, right: &PreparedRecord) -> bool {
        self.second.is_none() && left.id().is_some() && left.id() == right.id()
    }

    /// The pairs of the active records among `slots`, those of one partition
    /// in order, that a report may hold.
    pub(crate) fn pairs_among(&self, slots: &[u32]) -> usize {
        let active = |slots: &[u32]| {
            let active = slots.iter().filter(|&&slot| self.is_active(slot as usize));
            active.count()
        };
        match self.second {
            None => {
                let count = active(slots);
                count.saturating_mul(count.saturating_sub(1)) / 2
            }
            Some(second) => {
                let (left, right) =
                    slots.split_at(slots.partition_point(|&slot| (slot as usize) < second));
                active(left).saturating_mul(active(right))
            }
        }
    }

    pub(crate) fn id(&self) -> u64 {
        self.id
    }

    pub fn schema(&self) -> &Schema {
        &self.schema
    }

    pub fn max_records(&self) -> usize {
        self.max_records
    }

    pub fn len(&self) -> usize {
        self.records.len()
    }

    pub fn is_empty(&self) -> bool {
        self.records.is_empty()
    }

    pub fn get(&self, slot: usize) -> Option<&PreparedRecord> {
        self.records.get(slot)
    }

    pub fn active_len(&self) -> usize {
        self.live
    }

    pub fn is_active(&self, slot: usize) -> bool {
        self.active.get(slot).copied().unwrap_or(false)
    }

    pub fn active_slots(&self) -> impl Iterator<Item = usize> + '_ {
        self.active
            .iter()
            .enumerate()
            .filter_map(|(slot, &active)| active.then_some(slot))
    }

    pub fn contains_id(&self, id: &RecordId) -> bool {
        self.slot(id).is_some()
    }

    pub(crate) fn slot(&self, id: &RecordId) -> Option<usize> {
        if self.for_reports {
            let mut filled = self.filled();
            return filled.find_map(|(slot, record)| (record.id() == Some(id)).then_some(slot));
        }
        self.ids.get(id).copied()
    }

    /// Validate replacement IDs and capacity before encoding or publication.
    pub(crate) fn replacements(&self, records: &[PreparedRecord]) -> Result<Vec<Option<usize>>> {
        if self.schema.id_field().is_none() {
            return Err(Error::invalid_option("upsert", "a schema with id_field"));
        }
        let mut seen = HashSet::new();
        let mut slots = Vec::with_capacity(records.len());
        for (position, record) in records.iter().enumerate() {
            let locate = |error: Error| error.with_record(position, record.id().cloned());
            if !record.is_prepared_with(&self.schema) {
                return Err(locate(Error::schema_mismatch()));
            }
            let id = record
                .id()
                .ok_or_else(|| locate(Error::invalid_option("upsert", "records with IDs")))?;
            if !seen.insert(id) {
                return Err(locate(Error::duplicate_id()));
            }
            slots.push(self.slot(id));
        }
        let total = self
            .live
            .saturating_add(slots.iter().filter(|slot| slot.is_none()).count());
        if total > self.max_records {
            return Err(Error::index_capacity(total, self.max_records));
        }
        if self.len().saturating_add(records.len()) > u32::MAX as usize {
            return Err(Error::index_capacity(
                self.len().saturating_add(records.len()),
                u32::MAX as usize,
            ));
        }
        Ok(slots)
    }

    pub(crate) fn upsert(&mut self, records: Vec<PreparedRecord>) -> Result<Range<usize>> {
        let old = self.replacements(&records)?;
        for slot in old.into_iter().flatten() {
            self.remove_slot(slot);
        }
        self.append(records)
    }

    pub(crate) fn remove(&mut self, ids: &[RecordId]) -> Result<Vec<RecordId>> {
        if self.schema.id_field().is_none() {
            return Err(Error::invalid_option("remove", "a schema with id_field"));
        }
        let missing = ids
            .iter()
            .filter(|id| !self.contains_id(id))
            .cloned()
            .collect();
        for id in ids {
            if let Some(slot) = self.slot(id) {
                self.remove_slot(slot);
            }
        }
        Ok(missing)
    }

    fn remove_slot(&mut self, slot: usize) {
        self.active[slot] = false;
        self.live -= 1;
        if let Some(id) = self.records[slot].id() {
            self.ids.remove(id);
        }
    }

    /// Estimated heap bytes of the ID set, string IDs included; the records
    /// themselves are not counted.
    pub fn id_heap_bytes(&self) -> usize {
        self.ids.capacity() * (size_of::<RecordId>() + size_of::<usize>() + 1)
            + id_text_bytes(self.ids.keys())
            + self.active.capacity()
    }

    /// The records, by slot.
    pub fn records(&self) -> &[PreparedRecord] {
        &self.records
    }

    /// Appends `records` as the next slots and returns them. The whole
    /// batch is checked first: on error the store is unchanged.
    ///
    /// # Errors
    ///
    /// Returns `limit.index_capacity` beyond the record limit, and, located
    /// at the offending record, `state.schema_mismatch` for a record
    /// prepared with another schema and `record.duplicate_id` for an ID
    /// already stored or repeated in the batch.
    pub fn append(&mut self, records: Vec<PreparedRecord>) -> Result<Range<usize>> {
        let start = self.records.len();
        let end = start.saturating_add(records.len());
        if records.len() > self.max_records.saturating_sub(self.live) {
            return Err(Error::index_capacity(
                self.live.saturating_add(records.len()),
                self.max_records,
            ));
        }
        if self.schema.id_field().is_some() {
            if self.for_reports {
                let ids = self.filled();
                let ids = ids.filter_map(|(slot, record)| Some((record.id()?.clone(), slot)));
                self.ids = ids.collect();
            }
            self.ids.reserve(records.len());
        }
        for (index, record) in records.iter().enumerate() {
            let refused = if !record.is_prepared_with(&self.schema) {
                Error::schema_mismatch()
            } else if let Some(id) = record.id() {
                match self.ids.entry(id.clone()) {
                    Entry::Vacant(free) => {
                        free.insert(start + index);
                        continue;
                    }
                    Entry::Occupied(_) => Error::duplicate_id(),
                }
            } else {
                continue;
            };
            // The IDs inserted so far were new: without them, the store is
            // as it was.
            for id in records[..index].iter().filter_map(PreparedRecord::id) {
                self.ids.remove(id);
            }
            if self.for_reports {
                self.ids = HashMap::new();
            }
            return Err(refused.with_record(index, record.id().cloned()));
        }
        self.active.extend(std::iter::repeat_n(true, records.len()));
        self.live += records.len();
        self.records.extend(records);
        if self.for_reports {
            self.ids = HashMap::new();
        }
        Ok(start..end)
    }
}

/// Heap bytes of the text of string IDs.
pub(crate) fn id_text_bytes<'a>(ids: impl Iterator<Item = &'a RecordId>) -> usize {
    ids.map(|id| match id {
        RecordId::Str(text) => text.len(),
        RecordId::Int(_) => 0,
    })
    .sum()
}
