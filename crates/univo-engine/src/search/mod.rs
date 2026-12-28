//! Search for the records whose score against a query reaches a minimum,
//! by the union of one candidate lane per field, then scoring.
//!
//! A record's score is a weighted mean of its field similarities, so a
//! score of at least `s` needs one field with a similarity of at least `s`.
//! Each lane finds every record that can reach `s` on its field:
//!
//! - lexical and hybrid text: the trigram index of [`crate::lexical`];
//! - semantic text: exhaustive vector search in the query's partition;
//! - exact values: equal values, or for objects one equal leaf;
//! - every text field, when the minimum allows it: the acronym of the
//!   query's words, or the words whose acronym the query is, from
//!   [`crate::acronyms`];
//!
//! Lanes lower the minimum by a relative 10⁻⁶ against rounding, and
//! records equal to the query on every field are always included
//! through the exact index, whatever the work limit. Without truncation the
//! result is exactly the one of [`SearchIndex::search_exhaustive`], which
//! scores every record of the partition: the oracle, at `O(n)` per query.

use std::collections::HashMap;
use std::ops::Range;
use std::sync::{Arc, OnceLock};

use univo_core::{
    Comparison, Error, FieldKind, FieldView, PreparedRecord, RecordId, RecordView, Records, Result,
    Schema, TextMode, partition_fingerprint,
};
use univo_embed::Embedder;

use crate::acronyms::AcronymIndex;
use crate::exact::ExactIndex;
use crate::lexical::join::LexicalJoin;
use crate::lexical::{LexicalIndex, Lists};
use crate::store::RecordStore;
use crate::values::ValueIndex;
use crate::vectors::{RecordVectors, is_embedded};
use crate::{EmbeddingCache, embed_records_cached};

mod check;
mod lanes;
mod scoring;
pub use check::{CheckOrAdd, Decision, QueryEncoder};
pub(crate) use scoring::{Candidates, Draws, one_in};

/// Relative margin by which lanes lower the minimum score, so that rounding
/// in the weighted mean never drops a record that reaches it. Relative, so
/// that the lowered minimum stays positive for every positive minimum.
const ROUNDING_MARGIN: f32 = 1e-6;

/// Search decision version, independent of pairwise scoring. Version 1
/// preserves verified whole-record equality when embeddings give no evidence.
pub const SEARCH_VERSION: u32 = 1;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SearchOptions {
    /// Records scoring at least this are returned; `0 < min_score ≤ 1`.
    pub min_score: f32,
    /// Matches returned; `total_matches` still counts all of them.
    pub limit: usize,
    /// Index entries one lane may read before stopping, which may lose
    /// matches and is reported as truncation. The exact lane and the
    /// semantic lane, which scans the partition, are not limited.
    pub max_entries: usize,
}

/// A record whose score reaches the minimum, with its explanation.
#[derive(Debug, Clone, PartialEq)]
pub struct SearchMatch {
    pub slot: usize,
    pub comparison: Comparison,
}

/// Candidates each lane proposed, before deduplication.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct LaneCounts {
    pub exact: usize,
    pub lexical: usize,
    pub semantic: usize,
    pub values: usize,
    pub acronyms: usize,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct SearchResult {
    /// Highest score first, then by ID, or by slot without IDs.
    pub matches: Vec<SearchMatch>,
    /// Every match found, including those beyond the limit.
    pub total_matches: usize,
    /// Distinct records scored.
    pub candidates: usize,
    pub lanes: LaneCounts,
    /// A lane reached its work limit: matches may be missing.
    pub truncated: bool,
    /// An HNSW lane was used; absence of saturation does not imply completeness.
    pub approximate: bool,
}

/// Records with their candidate lanes, appended in batches.
pub struct SearchIndex {
    exact: ExactIndex,
    pub(crate) ann_options: Option<crate::AnnOptions>,
    /// Candidates one all-pairs block may hold ([`crate::blocks`]).
    pub(crate) dense_block_budget: usize,
    /// Pairs per query from which an all-pairs report sketches its fields.
    pub(crate) dense_sketch_pairs: usize,
    ann: crate::ann::AnnIndex,
    pub(crate) lexical: Vec<LexicalIndex>,
    values: Vec<ValueIndex>,
    pub(crate) acronyms: Vec<AcronymIndex>,
    /// Semantic fields, by schema index.
    pub(crate) semantic: Vec<usize>,
    embedder: Option<Arc<dyn Embedder>>,
    pub(crate) vectors: Option<RecordVectors>,
    cache: Option<Arc<EmbeddingCache>>,
    /// Slots of each partition, in order.
    pub(crate) partitions: HashMap<u64, Vec<u32>>,
    /// What reports by learned weights take into account.
    pub(crate) labels: crate::weighted::Labels,
    /// The texts that others hold, once a report by learned weights reads them.
    pub(crate) contained: OnceLock<Vec<crate::weighted::Contained>>,
}

impl std::fmt::Debug for SearchIndex {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SearchIndex")
            .field("records", &self.len())
            .field(
                "model",
                &self
                    .embedder
                    .as_ref()
                    .map(|model| model.descriptor().name()),
            )
            .finish_non_exhaustive()
    }
}

/// For each lexical index, its join for one report, if it has one.
pub(crate) type LexicalJoins = [Option<LexicalJoin>];

/// The query, its embeddings and what it must not match: its own slot and
/// typed ID.
struct Query<'a> {
    record: RecordView<'a>,
    vectors: Vec<Option<&'a [f32]>>,
    slot: Option<usize>,
    min_slot: usize,
    /// The dense candidates of each semantic field, when an all-pairs
    /// report computed them for a block of queries ([`crate::blocks`]).
    dense: Option<&'a [Vec<u32>]>,
    /// The join of each lexical index, when an all-pairs report built them.
    joins: Option<&'a LexicalJoins>,
    /// For each lexical index, the lists to read instead of its own.
    lists: &'a [Option<Lists>],
    /// The lowest similarity at which the lanes of each field propose
    /// candidates, by schema index, when it is not the search's own:
    /// infinite for a field whose lanes propose nothing.
    lanes: Option<&'a [f32]>,
    /// The texts of each field that others hold, for learned weights: the
    /// lanes from a partial likeness propose them.
    contained: &'a [crate::weighted::Contained],
}

impl Query<'_> {
    /// The threshold of the lanes of `field`, at least `threshold`; `None`
    /// when they propose nothing.
    fn lane(&self, field: usize, threshold: f32) -> Option<f32> {
        match self.lanes.and_then(|lanes| lanes.get(field)) {
            Some(lane) if lane.is_infinite() => None,
            Some(&lane) => Some(threshold.max(lane_threshold(lane))),
            None => Some(threshold),
        }
    }
}

impl SearchIndex {
    /// An empty index of at most `max_records` records, at most 2^32.
    /// `embedder` encodes the semantic fields; it is required when the
    /// schema has any.
    ///
    /// # Errors
    ///
    /// Returns `limit.index_capacity` for a limit above 2^32 records, and
    /// `model.unavailable` for a schema with semantic fields and no embedder.
    pub fn new(
        schema: Schema,
        max_records: usize,
        embedder: Option<Arc<dyn Embedder>>,
    ) -> Result<Self> {
        // Slots are stored as u32: checking the limit here keeps every
        // later step of `add` infallible on that account.
        if u32::try_from(max_records).is_err() {
            return Err(Error::index_capacity(max_records, u32::MAX as usize));
        }
        let semantic: Vec<usize> = (0..schema.fields().len())
            .filter(|&index| is_embedded(&schema, index))
            .collect();
        if !semantic.is_empty() && embedder.is_none() {
            return Err(Error::model_not_available(
                "none",
                "the schema has semantic fields, which need a model",
            ));
        }
        let exact = ExactIndex::new(schema, max_records);
        let mut lexical = Vec::new();
        let mut values = Vec::new();
        let mut acronyms = Vec::new();
        for (index, field) in exact.schema().fields().iter().enumerate() {
            match field.kind {
                FieldKind::Text(text) => {
                    if text.mode != TextMode::Semantic {
                        lexical.push(LexicalIndex::new(exact.store(), index)?);
                    }
                    acronyms.push(AcronymIndex::new(index));
                }
                FieldKind::Exact(_) => values.push(ValueIndex::new(index)),
            }
        }
        if let Some(model) = &embedder
            && !semantic.is_empty()
            && model.descriptor().dimension == 0
        {
            return Err(Error::corrupt_model(
                &model.descriptor().name(),
                "zero embedding dimension",
            ));
        }
        let vectors = match &embedder {
            Some(model) if !semantic.is_empty() => Some(RecordVectors::empty(
                exact.schema(),
                model.descriptor().clone(),
            )),
            _ => None,
        };
        Ok(Self {
            exact,
            ann_options: None,
            dense_block_budget: crate::blocks::DENSE_BLOCK_BUDGET,
            dense_sketch_pairs: crate::sketch::SKETCH_PAIRS_PER_ROW,
            ann: crate::ann::AnnIndex::default(),
            lexical,
            values,
            acronyms,
            semantic,
            embedder,
            vectors,
            partitions: HashMap::new(),
            labels: crate::weighted::Labels::default(),
            contained: OnceLock::new(),
            cache: None,
        })
    }

    /// Share a bounded semantic cache across compatible indexes.
    ///
    /// # Errors
    /// Refuses a cache bound to another model.
    pub fn with_embedding_cache(mut self, cache: Arc<EmbeddingCache>) -> Result<Self> {
        if self
            .embedder
            .as_ref()
            .is_none_or(|m| m.descriptor() != cache.model())
        {
            return Err(Error::model_mismatch("index", &cache.model().name()));
        }
        self.cache = Some(cache);
        Ok(self)
    }

    /// Opt into HNSW routing before insertion; the exact oracle stays available.
    /// # Errors
    /// Refuses invalid budgets and a non-empty index.
    pub fn with_ann(mut self, options: crate::AnnOptions) -> Result<Self> {
        options.validate()?;
        if !self.store().is_empty() {
            return Err(Error::invalid_option("ann", "an empty index"));
        }
        self.ann_options = Some(options);
        Ok(self)
    }

    /// Leaves out of `add` what only searches of one record read, and builds
    /// it if one comes: for an index that reports on its records once.
    #[must_use]
    pub fn for_reports(mut self) -> Self {
        self.exact.for_reports();
        self.lexical.iter_mut().for_each(LexicalIndex::defer_lists);
        self
    }

    /// Makes the records added from here on those of a second source, linked
    /// with the ones before: `find` and `find_weighted` then report pairs with
    /// one record of each source, the first one on the left. The same ID in
    /// both names two records. For an index that only serves such reports.
    pub fn begin_second_source(&mut self) {
        self.exact.begin_second();
    }

    /// The position of the record at `slot` in the source it was added from,
    /// its slot when no second one began.
    pub fn position(&self, slot: usize) -> usize {
        match self.store().second() {
            Some(second) if slot >= second => slot - second,
            _ => slot,
        }
    }

    /// Frees every record, once the index has served: it accepts no other.
    ///
    /// # Errors
    ///
    /// Those of [`Self::new`], none for a schema and a model it accepted.
    pub fn release(&mut self) -> Result<()> {
        let records = self.store().len();
        *self = Self::new(self.schema().clone(), 0, self.embedder.clone())?;
        release_after(records);
        Ok(())
    }

    /// Builds what [`Self::for_reports`] left out of the indexes `read`
    /// chooses, one field per thread inside a Rayon pool, for searches about
    /// to read all of it.
    pub(crate) fn build_lists(&self, read: impl Fn(&LexicalIndex) -> bool + Sync) {
        use rayon::prelude::*;
        if rayon::current_thread_index().is_some() {
            let store = self.store();
            let indexes = self.lexical.par_iter().filter(|index| read(index));
            indexes.for_each(|index| index.build_lists(store));
        }
    }

    /// Sets the candidates one all-pairs block may hold before it is split,
    /// [`crate::blocks::DENSE_BLOCK_BUDGET`] by default. For tests and
    /// measurements; results do not depend on it.
    #[doc(hidden)]
    #[must_use]
    pub fn with_dense_block_budget(mut self, candidates: usize) -> Self {
        self.dense_block_budget = candidates;
        self
    }

    /// Sets the pairs per query from which all-pairs reports sketch their
    /// semantic fields: 0 always, `usize::MAX` never. For tests and
    /// measurements; results do not depend on it.
    #[doc(hidden)]
    #[must_use]
    pub fn with_dense_sketch_pairs(mut self, pairs: usize) -> Self {
        self.dense_sketch_pairs = pairs;
        self
    }

    pub fn ann_bytes(&self) -> usize {
        self.ann.heap_bytes()
    }
    pub fn ann_nodes(&self) -> usize {
        self.ann.nodes()
    }

    pub fn len(&self) -> usize {
        self.store().active_len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn schema(&self) -> &Schema {
        self.exact.schema()
    }

    pub fn store(&self) -> &RecordStore {
        self.exact.store()
    }

    /// Reject an oversized temporary ANN report before encoding/graph building.
    /// The final find guard also counts actual graph levels and adaptive retries.
    ///
    /// # Errors
    /// Requires an empty index, or the start of a second source, and refuses
    /// the minimum semantic comparison bound.
    pub fn check_find_batch(&self, records: &[PreparedRecord], budget: usize) -> Result<()> {
        if self.ann_options.is_none() || self.semantic.is_empty() {
            return Ok(());
        }
        let linked = self.store().second() == Some(self.store().len());
        if !linked && !self.store().is_empty() {
            return Err(Error::invalid_option("find_batch", "an empty index"));
        }
        let mut partitions = HashMap::<u64, usize>::new();
        for record in records {
            *partitions.entry(partition_fingerprint(record)).or_default() += 1;
        }
        let comparisons = partitions.iter().fold(0usize, |total, (partition, count)| {
            let queries = if linked {
                self.partitions.get(partition).map_or(0, Vec::len)
            } else {
                *count
            };
            total.saturating_add(
                queries
                    .saturating_mul(*count)
                    .saturating_mul(self.semantic.len()),
            )
        });
        if comparisons > budget {
            return Err(Error::semantic_comparison_limit(comparisons, budget));
        }
        Ok(())
    }

    /// Embeds and appends `records`, returning their slots. The batch is
    /// embedded and every check is made before anything is stored: on error
    /// the index is unchanged.
    ///
    /// # Errors
    ///
    /// Returns the errors of [`RecordStore::append`] and of the embedder,
    /// and `state.model_mismatch` when the embedder no longer describes the
    /// model of the stored embeddings.
    pub fn add(&mut self, records: Vec<PreparedRecord>) -> Result<Range<usize>> {
        self.compact_if_needed(records.len())?;
        let batch = match (&self.embedder, &self.vectors) {
            (Some(model), Some(_)) => {
                let batch = embed_records_cached(
                    self.schema(),
                    &records,
                    model.as_ref(),
                    self.cache.as_deref(),
                )?;
                Some(batch)
            }
            _ => None,
        };
        self.add_preembedded(records, batch)
    }

    /// Replace typed IDs atomically after validation and encoding. New IDs are inserted.
    ///
    /// # Errors
    /// Rejects absent/repeated IDs, incompatible schemas/models, capacity or encoding failures.
    pub fn upsert(&mut self, records: Vec<PreparedRecord>) -> Result<Vec<usize>> {
        self.store().replacements(&records)?;
        if records.is_empty() {
            return Ok(Vec::new());
        }
        self.compact_if_needed(records.len())?;
        let old = self.store().replacements(&records)?;
        let batch = match (&self.embedder, &self.vectors) {
            (Some(model), Some(previous)) => {
                let mut batch = crate::vectors::embed_records_selected(
                    self.schema(),
                    &records,
                    model.as_ref(),
                    self.cache.as_deref(),
                    |position, field| {
                        old[position].is_none_or(|slot| {
                            let given = FieldView::from(&*records[position].fields()[field]);
                            given.state != self.store().record(slot).field(field).state
                        })
                    },
                )?;
                // Check compatibility before copying; reuse can add rows, so
                // capacity must also be checked afterward.
                previous.check_extend(&batch)?;
                batch.reuse(previous, &old, &records, self.store())?;
                previous.check_extend(&batch)?;
                Some(batch)
            }
            _ => None,
        };
        let slots = self.exact.upsert(records)?;
        self.publish_vectors(slots.clone(), batch)?;
        self.update_lanes(slots.clone())?;
        Ok(slots.collect())
    }

    /// Missing IDs are returned in input order. Removed slots are masked in every lane.
    ///
    /// # Errors
    /// Requires a schema with external IDs.
    pub fn remove(&mut self, ids: &[RecordId]) -> Result<Vec<RecordId>> {
        self.contained.take();
        self.exact.remove(ids)
    }

    /// Rebuild when obsolete slots would grow beyond an amortized bound.
    /// Layout changes do not change the logical generation or encode records.
    fn compact_if_needed(&mut self, incoming: usize) -> Result<()> {
        let dead = self.store().len() - self.len();
        if dead == 0
            || (dead < self.len().div_ceil(2).max(64)
                && self.store().len().saturating_add(incoming)
                    <= self
                        .store()
                        .max_records()
                        .saturating_mul(2)
                        .min(u32::MAX as usize))
        {
            return Ok(());
        }
        let slots: Vec<_> = self.store().active_slots().collect();
        let records = slots
            .iter()
            .map(|&slot| self.store().record(slot).to_record())
            .collect();
        let vectors = self
            .vectors
            .as_ref()
            .map(|vectors| vectors.select(&slots))
            .transpose()?;
        let mut fresh = Self::new(
            self.schema().clone(),
            self.store().max_records(),
            self.embedder.clone(),
        )?;
        fresh.cache.clone_from(&self.cache);
        fresh.ann_options = self.ann_options;
        fresh.dense_block_budget = self.dense_block_budget;
        fresh.dense_sketch_pairs = self.dense_sketch_pairs;
        fresh.add_preembedded(records, vectors)?;
        *self = fresh;
        Ok(())
    }

    fn publish_vectors(&mut self, slots: Range<usize>, batch: Option<RecordVectors>) -> Result<()> {
        if let (Some(vectors), Some(batch)) = (&mut self.vectors, batch) {
            if slots.start == 0 {
                *vectors = batch;
            } else {
                vectors.extend(batch)?;
            }
        }
        Ok(())
    }

    fn update_lanes(&mut self, slots: Range<usize>) -> Result<()> {
        self.contained.take();
        let store = self.exact.store();
        let added = slots.clone();
        if rayon::current_thread_index().is_some() {
            use rayon::prelude::*;
            let lexical = &mut self.lexical;
            let (values, acronyms) = (&mut self.values, &mut self.acronyms);
            let (lexical, others) = rayon::join(
                || lexical.par_iter_mut().try_for_each(|i| i.update(store)),
                || {
                    let acronyms = acronyms.par_iter_mut();
                    acronyms.try_for_each(|index| index.update(store))?;
                    values.par_iter_mut().try_for_each(|i| i.update(store))
                },
            );
            lexical.and(others)?;
        } else {
            for index in &mut self.lexical {
                index.update(store)?;
            }
            for index in &mut self.values {
                index.update(store)?;
            }
            for index in &mut self.acronyms {
                index.update(store)?;
            }
        }
        for slot in slots {
            let partition = partition_fingerprint(store.record(slot));
            self.partitions
                .entry(partition)
                .or_default()
                .push(u32::try_from(slot).unwrap_or(u32::MAX));
        }
        if self.ann_options.is_some()
            && let Some(vectors) = &self.vectors
        {
            self.ann.update(store, vectors, &self.partitions, added);
        }
        Ok(())
    }

    pub(crate) fn add_preembedded(
        &mut self,
        records: Vec<PreparedRecord>,
        batch: Option<RecordVectors>,
    ) -> Result<Range<usize>> {
        match (&self.vectors, &batch) {
            (Some(vectors), Some(batch)) => vectors.check_extend(batch)?,
            (None, None) => {}
            _ => return Err(Error::schema_mismatch()),
        }
        // Every check is done: from here on nothing can fail but the store's
        // own validation, which changes nothing when it fails.
        let slots = self.exact.add(records)?;
        self.publish_vectors(slots.clone(), batch)?;
        self.update_lanes(slots.clone())?;
        Ok(slots)
    }

    /// [`Self::add`] for records in columns, to an index that only serves
    /// reports and has no semantic field.
    ///
    /// # Errors
    ///
    /// As [`Self::add`], `parameter.option` for an index that also serves
    /// searches, and `state.schema_mismatch` for one that stores embeddings.
    pub fn add_columns(&mut self, records: Records) -> Result<Range<usize>> {
        if self.vectors.is_some() {
            return Err(Error::schema_mismatch());
        }
        let slots = self.exact.add_columns(records)?;
        // What preparing the records took and freed.
        release_after(slots.len());
        self.update_lanes(slots.clone())?;
        Ok(slots)
    }

    /// Estimated heap bytes of every index, the ID set and the embeddings,
    /// excluding the records and the model.
    pub fn heap_bytes(&self) -> usize {
        self.exact.heap_bytes()
            + self.ann_bytes()
            + self
                .lexical
                .iter()
                .map(LexicalIndex::heap_bytes)
                .sum::<usize>()
            + self
                .values
                .iter()
                .map(ValueIndex::heap_bytes)
                .sum::<usize>()
            + self
                .acronyms
                .iter()
                .map(AcronymIndex::heap_bytes)
                .sum::<usize>()
            + self.vectors.as_ref().map_or(0, RecordVectors::heap_bytes)
            + self
                .partitions
                .values()
                .map(|slots| slots.capacity() * 4)
                .sum::<usize>()
    }

    /// Records whose score against `query` reaches `options.min_score`,
    /// excluding records with the query's typed ID.
    ///
    /// # Errors
    ///
    /// Returns `parameter.threshold` for a minimum score outside `(0, 1]`,
    /// `state.schema_mismatch` for a query of another schema, and the
    /// embedder's errors.
    pub fn search(&self, query: &PreparedRecord, options: SearchOptions) -> Result<SearchResult> {
        let embedded = self.embed_query(query)?;
        let query = Query {
            record: query.into(),
            vectors: embedded
                .as_ref()
                .map_or_else(Vec::new, |vectors| vectors.record(0)),
            slot: None,
            min_slot: 0,
            dense: None,
            joins: None,
            lists: &[],
            lanes: None,
            contained: &[],
        };
        self.search_candidates(&query, options)
    }

    /// Records whose score against the record at `slot` reaches the
    /// minimum, excluding that record; its stored embeddings are reused.
    ///
    /// # Errors
    ///
    /// Returns `parameter.threshold` for a minimum score outside `(0, 1]`
    /// and `limit.index_capacity` for a slot beyond the records.
    pub fn search_slot(&self, slot: usize, options: SearchOptions) -> Result<SearchResult> {
        let query = self.stored_query(slot)?;
        self.search_candidates(&query, options)
    }

    /// The oracle of [`SearchIndex::search`]: every record of the query's
    /// partition is scored, with no index and no work limit.
    ///
    /// # Errors
    ///
    /// As [`SearchIndex::search`].
    pub fn search_exhaustive(
        &self,
        query: &PreparedRecord,
        options: SearchOptions,
    ) -> Result<SearchResult> {
        check_options(options)?;
        if !query.is_prepared_with(self.schema()) {
            return Err(Error::schema_mismatch());
        }
        let embedded = self.embed_query(query)?;
        let query = Query {
            record: query.into(),
            vectors: embedded
                .as_ref()
                .map_or_else(Vec::new, |vectors| vectors.record(0)),
            slot: None,
            min_slot: 0,
            dense: None,
            joins: None,
            lists: &[],
            lanes: None,
            contained: &[],
        };
        let slots = self
            .partition(query.record)
            .iter()
            .map(|&slot| slot as usize);
        let mut result = SearchResult::default();
        self.score(&query, slots, options, &mut result)?;
        Ok(result)
    }

    /// [`SearchIndex::search_exhaustive`] for the record at `slot`.
    ///
    /// # Errors
    ///
    /// As [`SearchIndex::search_slot`].
    pub fn search_slot_exhaustive(
        &self,
        slot: usize,
        options: SearchOptions,
    ) -> Result<SearchResult> {
        check_options(options)?;
        let query = self.stored_query(slot)?;
        let slots = self
            .partition(query.record)
            .iter()
            .map(|&slot| slot as usize);
        let mut result = SearchResult::default();
        self.score(&query, slots, options, &mut result)?;
        Ok(result)
    }

    pub(crate) fn pair_count(&self) -> usize {
        self.partitions
            .values()
            .map(|slots| self.store().pairs_among(slots))
            .fold(0, usize::saturating_add)
    }

    /// Conservative semantic comparison bound for all active queries.
    /// Dense scans include tombstones; ANN also accounts for levels/retries.
    pub(crate) fn semantic_scan_count(&self) -> usize {
        let second = self.store().second();
        self.partitions
            .iter()
            .map(|(&partition, slots)| {
                // Of two linked sources, the first is compared with the other.
                let first = second.map_or(slots.len(), |second| {
                    slots.partition_point(|&slot| (slot as usize) < second)
                });
                let queries = slots[..first]
                    .iter()
                    .filter(|&&slot| self.store().is_active(slot as usize))
                    .count();
                let scanned = second.map_or(slots.len(), |_| slots.len() - first);
                let per_query = self
                    .semantic
                    .iter()
                    .map(|&field| {
                        self.ann_options.map_or(scanned, |options| {
                            self.ann
                                .comparison_bound(field, partition, slots.len(), options)
                        })
                    })
                    .fold(0, usize::saturating_add);
                queries.saturating_mul(per_query)
            })
            .fold(0, usize::saturating_add)
    }

    fn stored_query(&self, slot: usize) -> Result<Query<'_>> {
        let record = self
            .store()
            .get(slot)
            .filter(|_| self.store().is_active(slot))
            .ok_or_else(|| Error::index_capacity(slot.saturating_add(1), self.len()))?;
        let vectors = self
            .vectors
            .as_ref()
            .map_or_else(Vec::new, |vectors| vectors.record(slot));
        Ok(Query {
            record,
            vectors,
            slot: Some(slot),
            min_slot: 0,
            dense: None,
            joins: None,
            lists: &[],
            lanes: None,
            contained: &[],
        })
    }

    /// Embeds the query, checking that its embeddings come from the model
    /// of the stored ones.
    fn embed_query(&self, query: &PreparedRecord) -> Result<Option<RecordVectors>> {
        let (Some(model), Some(vectors)) = (&self.embedder, &self.vectors) else {
            return Ok(None);
        };
        let embedded = embed_records_cached(
            self.schema(),
            std::slice::from_ref(query),
            model.as_ref(),
            self.cache.as_deref(),
        )?;
        if embedded.model() != vectors.model() {
            return Err(Error::model_mismatch(
                &vectors.model().name(),
                &embedded.model().name(),
            ));
        }
        Ok(Some(embedded))
    }

    pub(crate) fn partition(&self, record: RecordView<'_>) -> &[u32] {
        self.partitions
            .get(&partition_fingerprint(record))
            .map_or(&[], Vec::as_slice)
    }

    fn search_candidates(&self, query: &Query<'_>, options: SearchOptions) -> Result<SearchResult> {
        let mut result = SearchResult::default();
        let candidates = self.candidates(query, options, &mut result)?;
        self.score(query, candidates.into_iter(), options, &mut result)?;
        Ok(result)
    }
}

/// Records from which the memory freed by a step of a report is worth giving
/// back to the system: a gigabyte for a million.
const RELEASED: usize = 1 << 17;

/// Gives the free memory back after a step of a report on `records`.
pub(crate) fn release_after(records: usize) {
    if records >= RELEASED {
        univo_simd::release_free_memory();
    }
}

/// The minimum a lane applies, lowered against rounding.
pub(crate) fn lane_threshold(min_score: f32) -> f32 {
    min_score * (1.0 - ROUNDING_MARGIN)
}

fn check_options(options: SearchOptions) -> Result<()> {
    if options.min_score > 0.0 && options.min_score <= 1.0 {
        Ok(())
    } else {
        Err(Error::invalid_threshold(options.min_score))
    }
}
