//! Weights learned once from the records of an index and kept with it
//! ([`SearchIndex::fit`]), and the search of one record they decide
//! ([`SearchIndex::search_weighted`], [`SearchIndex::check_or_add_weighted`]).
//!
//! A fit freezes one part of what a decision needs and leaves the other to
//! follow the index:
//!
//! - **`m`, `u` and the prior** stay as learned until the next fit, whatever
//!   is added or removed in between. Nothing learns them again on its own.
//! - **How common a value is** is counted over the records the index holds
//!   when the pair is weighed, as an all-pairs report counts it: after a
//!   change, the first decision counts the values again.
//!
//! A pair weighs the same here as in [`SearchIndex::find_weighted`] over the
//! same records by the same weights: the same levels, the same counts, the
//! same sum in the same order. A record that is not stored is weighed as if
//! it were: it counts among the records holding its values, so a pair keeps
//! its bits once the record is added. A record with the ID of a stored one
//! is weighed in its place, as after an upsert.

use std::cmp::Ordering;
use std::collections::BinaryHeap;
use std::ops::Range;
use std::sync::OnceLock;

use univo_core::{
    Comparison, Error, FieldState, Fit, Level, NormalizedValue, PreparedRecord, RecordId, Result,
    Weights,
};

use super::{Scale, WeightedOptions};
use crate::search::Probe;
use crate::vectors::RecordVectors;
use crate::{Decision, SearchIndex};

/// Weights learned from the records of an index, and what they were learned
/// from.
#[derive(Debug, Clone, PartialEq)]
pub struct Fitted {
    pub weights: Weights,
    pub fit: Fit,
    /// Active records of the index when the weights were learned.
    pub records: usize,
    /// Generation of the index then, as its owner counts them.
    pub generation: u64,
}

impl Fitted {
    /// Whether an index of `records` active records has outgrown the
    /// weights: it holds more than twice, or less than half, the records
    /// they were learned from. The prior is then the part that moved: an
    /// index twice as large through entities it never held has half the
    /// share of pairs that are one entity, one bit less than the prior
    /// kept (`benchmarks/spikes/weights-stability`). Nothing is learned
    /// again on its own: this only tells a report to say so.
    #[must_use]
    pub fn outgrown(&self, records: usize) -> bool {
        records > self.records.saturating_mul(2) || records.saturating_mul(2) < self.records
    }
}

/// The weights of an index with how common each value is among its active
/// records, as [`SearchIndex::find_weighted`] counts them for a report.
pub(crate) struct Counted(Scale);

impl Counted {
    /// Estimated heap bytes of the counts.
    pub(crate) fn heap_bytes(&self) -> usize {
        let entry = size_of::<(u64, u32)>() + 1;
        let counts = self.0.counts.iter();
        counts.map(|values| values.capacity() * entry).sum()
    }
}

/// A stored record that is one entity with the record searched for, why,
/// and what each field weighs.
#[derive(Debug, Clone, PartialEq)]
pub struct WeightedHit {
    pub slot: usize,
    pub comparison: Comparison,
    /// Bits each field adds, in schema order; `None` without evidence.
    pub bits: Box<[Option<f64>]>,
    /// Sum of the bits, before the prior.
    pub weight: f64,
    pub probability: f64,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct WeightedSearch {
    /// Heaviest first, then by ID, or by slot without IDs.
    pub matches: Vec<WeightedHit>,
    /// Records reaching the minimum probability, beyond the limit too.
    pub total_matches: usize,
    /// Distinct records weighed.
    pub candidates: usize,
    /// A lane reached its work limit: matches may be missing.
    pub truncated: bool,
    /// An HNSW lane was used: matches may be missing.
    pub approximate: bool,
}

/// What [`SearchIndex::check_or_add_weighted`] decided.
#[derive(Debug, Clone, PartialEq)]
pub struct WeightedCheck {
    pub decision: Decision,
    /// The new record's slot, when inserted.
    pub slot: Option<usize>,
    /// Matches found before deciding: empty when inserted.
    pub result: WeightedSearch,
}

/// A kept match. The greatest is the worst kept: the lightest, then the
/// highest typed ID (strings before integers), then the highest slot.
struct Ranked<'a> {
    weight: f64,
    id: Option<&'a RecordId>,
    slot: usize,
    score: f32,
}

impl Ord for Ranked<'_> {
    fn cmp(&self, other: &Self) -> Ordering {
        other
            .weight
            .total_cmp(&self.weight)
            .then_with(|| self.id.cmp(&other.id))
            .then_with(|| self.slot.cmp(&other.slot))
    }
}

impl PartialOrd for Ranked<'_> {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl PartialEq for Ranked<'_> {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}

impl Eq for Ranked<'_> {}

impl Scale {
    /// Counts one more active record, as the loop of [`SearchIndex::scale`]
    /// counts each of them: a change there is one here, which
    /// `tests/weighted_search.rs` checks after records were appended.
    fn count(&mut self, record: &PreparedRecord) {
        for (field, prepared) in record.fields().iter().enumerate() {
            if let Some(key) = prepared.value_key() {
                *self.counts[field].entry(key).or_default() += 1;
                self.valued[field] += 1;
            }
        }
    }

    /// [`Self::common`] for the record searched for, counted as if it were
    /// stored: among the records holding its value, and in place of the
    /// stored record with its ID, if any. With the value of that record, it
    /// is that record's count.
    ///
    /// The count and the share follow [`Self::common`] and
    /// [`SearchIndex::scale`]: a change there is one here, which
    /// `tests/weighted_search.rs` checks on every pair of an index.
    fn common_of(
        &self,
        index: &SearchIndex,
        field: usize,
        record: &PreparedRecord,
        stored: Option<usize>,
    ) -> Option<(u32, f64)> {
        let key = record.fields()[field].value_key()?;
        let replaced = stored.map(|slot| index.store().records()[slot].fields()[field].value_key());
        if replaced == Some(Some(key)) {
            return self.common(index, field, stored?);
        }
        let held = self.counts[field].get(&key).copied().unwrap_or(0);
        let count = held.saturating_add(1);
        // One more record with a value, unless it replaces one that had one.
        let valued =
            self.valued[field].saturating_add(1) - u32::from(matches!(replaced, Some(Some(_))));
        let others = f64::from(valued.saturating_sub(1).max(1));
        let share = (f64::from(held) / others).max(1.0 / f64::from(valued.max(1)));
        Some((count, share))
    }

    /// The bits `field` adds between the record searched for and the stored
    /// record at `right` at `similarity`, as [`Self::field_bits`] between
    /// two stored records. `valued` is [`Self::common_of`] of each field.
    fn probe_bits(
        &self,
        index: &SearchIndex,
        probe: &Probe<'_>,
        valued: &[Option<(u32, f64)>],
        (field, right): (usize, usize),
        similarity: f32,
    ) -> f64 {
        let level = Level::of(similarity, || {
            probe.record().fields()[field].value_key()
                == index.store().records()[right].fields()[field].value_key()
        });
        let share = (level == Level::Equal)
            .then(|| valued[field])
            .flatten()
            .map(|(_, share)| share);
        self.weights.fields[field].weight(level, share)
    }
}

impl SearchIndex {
    /// Learns the weights of the index from its active records, as
    /// [`Self::find_weighted`] learns them for a report, without keeping
    /// them: a long read that changes nothing. `generation` is the index's,
    /// as its owner counts them; [`Self::set_weights`] keeps the result.
    ///
    /// Queries run in parallel when called inside a Rayon pool, and the
    /// weights do not depend on the number of threads.
    ///
    /// # Errors
    ///
    /// Returns search errors.
    pub fn fit(&self, generation: u64) -> Result<Fitted> {
        let queries: Vec<usize> = self.store().active_slots().collect();
        let (weights, fit) = self.fit_weights(&queries, false)?;
        Ok(Fitted {
            weights,
            fit,
            records: queries.len(),
            generation,
        })
    }

    /// Keeps `fitted` as the weights of the index, in place of any it had,
    /// or none. They stay until the next call, whatever happens to the
    /// records.
    ///
    /// # Errors
    ///
    /// Returns `state.schema_mismatch` for weights of another number of
    /// fields than the schema's; the index then keeps what it had.
    pub fn set_weights(&mut self, fitted: Option<Fitted>) -> Result<()> {
        if fitted
            .as_ref()
            .is_some_and(|fitted| fitted.weights.fields.len() != self.schema().fields().len())
        {
            return Err(Error::schema_mismatch());
        }
        self.fitted = fitted;
        self.counted = OnceLock::new();
        Ok(())
    }

    /// Counts the values of the records appended at `slots`, if the values
    /// of the index are counted: an insertion then costs its own fields, not
    /// a count of every record again. A replacement or a removal drops the
    /// counts instead, and the next decision by probability counts again.
    pub(crate) fn count_added(&mut self, slots: Range<usize>) {
        let Some(mut counted) = self.counted.take() else {
            return;
        };
        for record in &self.store().records()[slots] {
            counted.0.count(record);
        }
        self.counted = OnceLock::from(counted);
    }

    /// The weights [`Self::set_weights`] kept, if any.
    pub fn weights(&self) -> Option<&Fitted> {
        self.fitted.as_ref()
    }

    /// The stored records that are one entity with `query` with a
    /// probability of at least `options.min_probability`, by the weights of
    /// the index, excluding records with the query's typed ID. `vectors`
    /// are the query's embeddings from [`crate::QueryEncoder::encode`].
    ///
    /// Candidates are those of [`Self::find_weighted`]: every record a lane
    /// proposes, less the lanes that cannot bring a pair to the minimum, or
    /// every record of the partition when `exhaustive`.
    ///
    /// # Errors
    ///
    /// Returns `parameter.threshold` unless `0 < min_probability ≤ 1`,
    /// `state.not_fitted` for an index without weights, and the errors of
    /// [`Self::search_encoded`].
    pub fn search_weighted(
        &self,
        query: &PreparedRecord,
        vectors: Option<&RecordVectors>,
        options: WeightedOptions,
        exhaustive: bool,
    ) -> Result<WeightedSearch> {
        options.check()?;
        let fitted = self.fitted.as_ref().ok_or_else(Error::not_fitted)?;
        let probe = self.probe(query, vectors)?;
        let counted = self
            .counted
            .get_or_init(|| Counted(self.scale(fitted.weights.clone())));
        let scale = &counted.0;
        let fields = scale.weights.fields.len();
        let stored = query.id().and_then(|id| self.store().slot(id));
        let valued: Vec<Option<(u32, f64)>> = (0..fields)
            .map(|field| scale.common_of(self, field, query, stored))
            .collect();
        // Bits a pair needs: the odds of the minimum, less the prior.
        let certain = options.min_probability.min(1.0 - f64::EPSILON);
        let needed = (certain / (1.0 - certain)).log2() - scale.weights.prior;
        let mut lanes = Vec::new();
        if !options.every_lane {
            let object = |field: usize| {
                matches!(
                    query.fields()[field].state,
                    FieldState::Exact(NormalizedValue::Map(_))
                )
            };
            scale.lanes_of(&valued, &object, needed, &mut lanes);
        }

        let records = self.store().records();
        let mut kept: BinaryHeap<Ranked<'_>> =
            BinaryHeap::with_capacity(options.limit.min(1024).saturating_add(1));
        let mut total = 0usize;
        let found = self.visit_probe(
            &probe,
            (options.max_entries, exhaustive),
            (!options.every_lane).then_some(lanes.as_slice()),
            &mut |right, score| {
                let mut weight = 0.0;
                self.probe_similarities(&probe, right, &mut |field, similarity| {
                    if let Some(similarity) = similarity {
                        weight +=
                            scale.probe_bits(self, &probe, &valued, (field, right), similarity);
                    }
                })?;
                if scale.weights.probability(weight) >= options.min_probability {
                    total += 1;
                    let pair = Ranked {
                        weight,
                        id: records[right].id(),
                        slot: right,
                        score,
                    };
                    if kept.len() < options.limit {
                        kept.push(pair);
                    } else if kept.peek().is_some_and(|worst| pair < *worst) {
                        kept.pop();
                        kept.push(pair);
                    }
                }
                Ok(())
            },
        )?;

        let matches = kept
            .into_sorted_vec()
            .into_iter()
            .map(|ranked| {
                let mut bits = vec![None; fields];
                self.probe_similarities(&probe, ranked.slot, &mut |field, similarity| {
                    bits[field] = similarity.map(|similarity| {
                        scale.probe_bits(self, &probe, &valued, (field, ranked.slot), similarity)
                    });
                })?;
                Ok(WeightedHit {
                    slot: ranked.slot,
                    comparison: self.explain_probe(&probe, ranked.slot, ranked.score)?,
                    bits: bits.into_boxed_slice(),
                    weight: ranked.weight,
                    probability: scale.weights.probability(ranked.weight),
                })
            })
            .collect::<Result<_>>()?;
        Ok(WeightedSearch {
            matches,
            total_matches: total,
            candidates: found.candidates,
            truncated: found.truncated,
            approximate: found.approximate,
        })
    }

    /// [`Self::check_or_add`] decided by the weights of the index: `record`
    /// is inserted only if no stored record is one entity with it with a
    /// probability of at least `options.min_probability`, and none equals
    /// it on every selected field, whatever the probability of that pair.
    /// The weights are not learned again from the record added.
    ///
    /// # Errors
    ///
    /// As [`Self::search_weighted`] and [`Self::add`]: on error nothing is
    /// inserted.
    pub fn check_or_add_weighted(
        &mut self,
        record: PreparedRecord,
        vectors: Option<RecordVectors>,
        options: WeightedOptions,
        exhaustive: bool,
    ) -> Result<WeightedCheck> {
        options.check()?;
        if self.fitted.is_none() {
            return Err(Error::not_fitted());
        }
        self.probe(&record, vectors.as_ref())?;
        // Compaction renumbers slots: it runs before the search, so that the
        // decision and the insertion see the same layout.
        self.compact_if_needed(1)?;
        let result = self.search_weighted(&record, vectors.as_ref(), options, exhaustive)?;
        let (decision, slot) = self.decide(record, vectors, result.total_matches > 0)?;
        Ok(WeightedCheck {
            decision,
            slot,
            result,
        })
    }
}
