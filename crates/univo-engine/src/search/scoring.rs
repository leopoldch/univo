//! Scoring candidates against a query: admissibility, scores without
//! explanations, bounded ranking, and explanations of the kept matches.

use std::cmp::Ordering;
use std::collections::BinaryHeap;

use univo_core::{
    Comparison, Error, PARTIAL_SIMILARITY, PreparedRecord, RecordId, Result, Schema, Signal,
    compare_with_vectors, has_value, is_exact_match, score_with_vectors, similarities_with_vectors,
};

use super::{Query, SearchIndex, SearchMatch, SearchOptions, SearchResult, check_options};
use crate::vectors::RecordVectors;

/// A record searched for that the index need not store, with its
/// embeddings: what [`SearchIndex::probe`] checked.
pub(crate) struct Probe<'a>(Query<'a>);

impl Probe<'_> {
    pub(crate) fn record(&self) -> &PreparedRecord {
        self.0.record
    }
}

/// Which records [`SearchIndex::visit_candidates`] hands over.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Candidates {
    /// Lowest field similarity at which a lane proposes a record.
    pub lane: f32,
    pub max_entries: usize,
    /// Every record of the partition, without lanes.
    pub exhaustive: bool,
    /// Only the records after the query's slot: each pair once.
    pub later: bool,
    /// Records handed over at most. Above it, one record in so many is
    /// kept, drawn by [`one_in`] from the slot of the query: the same
    /// records for the same index, whatever the threads.
    pub at_most: usize,
}

impl Candidates {
    /// One record in how many is handed over, of `proposed`.
    fn stride(&self, proposed: usize) -> usize {
        proposed.div_ceil(self.at_most.max(1)).max(1)
    }
}

/// How many records the lanes proposed for a query, and how many of them
/// [`Candidates::at_most`] kept.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Proposed {
    pub proposed: usize,
    pub kept: usize,
}

/// Seed of the draws that thin the candidates of a query.
const CANDIDATE_SEED: u64 = 0x5EED_CA9D_1DA7_E5A1;

/// A sequence of numbers that depends only on its seed (`SplitMix64`). Seeds
/// that differ by one bit give unrelated sequences from the first number.
pub(crate) struct Draws(u64);

impl Draws {
    pub(crate) fn new(seed: u64) -> Self {
        Self(seed)
    }

    /// A number below `bound`, which is at least one.
    pub(crate) fn below(&mut self, bound: usize) -> usize {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut mixed = self.0;
        mixed = (mixed ^ (mixed >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        mixed = (mixed ^ (mixed >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        mixed ^= mixed >> 31;
        // The high bits of the product: below `bound`, so it fits.
        #[allow(clippy::cast_possible_truncation)]
        let drawn = ((u128::from(mixed) * bound as u128) >> 64) as usize;
        drawn
    }
}

/// One item in `stride`, each with the same chance: of every `stride`
/// consecutive items, the one at a place drawn anew from `seed`. A fixed
/// place would follow any pattern of that period in the order of the items:
/// with duplicates stored next to each other, one record in two from the
/// first keeps the even places and never a record's neighbour.
pub(crate) fn one_in<T>(
    items: impl Iterator<Item = T>,
    stride: usize,
    seed: u64,
) -> impl Iterator<Item = T> {
    let stride = stride.max(1);
    let mut draws = Draws::new(seed);
    let mut place = 0;
    items.enumerate().filter_map(move |(position, item)| {
        if stride == 1 {
            return Some(item);
        }
        if position % stride == 0 {
            place = draws.below(stride);
        }
        (position % stride == place).then_some(item)
    })
}

impl SearchIndex {
    /// What `slot` is against the query, scored without explanations.
    /// Records equal to the query without a score, such as unknown semantic
    /// texts, score as exact. `vectors` is a buffer reused across
    /// candidates.
    fn qualifying<'a>(
        &'a self,
        query: &Query<'_>,
        slot: usize,
        vectors: &mut Vec<Option<&'a [f32]>>,
    ) -> Result<Candidate> {
        if !self.store().is_active(slot) || slot < query.min_slot || Some(slot) == query.slot {
            return Ok(Candidate::Excluded);
        }
        let record = &self.store().records()[slot];
        if query.record.id().is_some() && query.record.id() == record.id() {
            return Ok(Candidate::Excluded);
        }
        match &self.vectors {
            Some(stored) => stored.record_into(slot, vectors),
            None => vectors.clear(),
        }
        let Some(scored) =
            score_with_vectors(self.schema(), query.record, &query.vectors, record, vectors)?
        else {
            return Ok(Candidate::NoMatch);
        };
        let score = match scored.score {
            Some(score) => score,
            None if is_exact_match(self.schema(), query.record, record)? => 1.0,
            None => return Ok(Candidate::NoMatch),
        };
        Ok(if scored.vetoed {
            Candidate::NoMatch
        } else {
            Candidate::Scored(score)
        })
    }

    /// The explanation of a match [`Self::qualifying`] scored, computed
    /// again: only the matches kept are explained.
    fn explain(&self, query: &Query<'_>, slot: usize, score: f32) -> Result<Comparison> {
        let record = &self.store().records()[slot];
        let vectors = self
            .vectors
            .as_ref()
            .map_or_else(Vec::new, |vectors| vectors.record(slot));
        // Same inputs as the score: same partition, so never `None`.
        let mut comparison = compare_with_vectors(
            self.schema(),
            query.record,
            &query.vectors,
            record,
            &vectors,
        )?
        .ok_or_else(Error::schema_mismatch)?;
        if comparison.score.is_none() && is_exact_match(self.schema(), query.record, record)? {
            exact_evidence(self.schema(), query.record, &mut comparison);
        }
        debug_assert_eq!(comparison.score.map(f32::to_bits), Some(score.to_bits()));
        Ok(comparison)
    }

    /// Hands `visit` each record a lane proposes for the stored record at
    /// `slot` with a field similarity of at least `wanted.lane`, with its
    /// score, whatever that score: the pairs that share evidence, for a
    /// decision the mean of similarities does not make. `lanes` raises the
    /// similarity at which the lanes of each field propose records, to
    /// infinity for none. Counts and flags are returned as by
    /// [`Self::visit_pairs`], with the records proposed and those
    /// `wanted.at_most` kept of them.
    pub(crate) fn visit_candidates(
        &self,
        slot: usize,
        wanted: Candidates,
        lanes: Option<&[f32]>,
        dense: Option<&[Vec<u32>]>,
        visit: &mut dyn FnMut(usize, f32) -> Result<()>,
    ) -> Result<(SearchResult, Proposed)> {
        let options = SearchOptions {
            min_score: wanted.lane,
            limit: usize::MAX,
            max_entries: wanted.max_entries,
        };
        check_options(options)?;
        let mut query = self.stored_query(slot)?;
        query.min_slot = if wanted.later { slot + 1 } else { 0 };
        query.dense = dense;
        query.lanes = lanes;
        let mut result = SearchResult::default();
        let seed = CANDIDATE_SEED ^ slot as u64;
        let mut kept = 0;
        let proposed = if wanted.exhaustive {
            let partition = self.partition(query.record);
            let from = partition.partition_point(|&slot| (slot as usize) < query.min_slot);
            let proposed = partition.len() - from;
            let others = partition[from..].iter().map(|&slot| slot as usize);
            let drawn = one_in(others, wanted.stride(proposed), seed).inspect(|_| kept += 1);
            self.score_each(&query, drawn, 0.0, &mut result, visit)?;
            proposed
        } else {
            let candidates = self.candidates(&query, options, &mut result)?;
            let proposed = candidates.len();
            let drawn = one_in(candidates.into_iter(), wanted.stride(proposed), seed)
                .inspect(|_| kept += 1);
            self.score_each(&query, drawn, 0.0, &mut result, visit)?;
            proposed
        };
        Ok((result, Proposed { proposed, kept }))
    }

    /// A record to search for, checked once: of this schema, with
    /// embeddings of the index's model exactly when it stores some.
    ///
    /// # Errors
    ///
    /// Returns `state.schema_mismatch` and `state.model_mismatch` as
    /// [`SearchIndex::search_encoded`].
    pub(crate) fn probe<'a>(
        &'a self,
        record: &'a PreparedRecord,
        vectors: Option<&'a RecordVectors>,
    ) -> Result<Probe<'a>> {
        if !record.is_prepared_with(self.schema()) {
            return Err(Error::schema_mismatch());
        }
        self.check_encoded(vectors, 1)?;
        Ok(Probe(Query {
            record,
            vectors: vectors.map_or_else(Vec::new, |vectors| vectors.record(0)),
            slot: None,
            min_slot: 0,
            dense: None,
            lanes: None,
        }))
    }

    /// [`Self::visit_candidates`] for a record that need not be stored:
    /// every record a lane proposes for it, or every record of its
    /// partition when `exhaustive`, with its score, whatever that score.
    pub(crate) fn visit_probe(
        &self,
        probe: &Probe<'_>,
        (max_entries, exhaustive): (usize, bool),
        lanes: Option<&[f32]>,
        visit: &mut dyn FnMut(usize, f32) -> Result<()>,
    ) -> Result<SearchResult> {
        let options = SearchOptions {
            min_score: PARTIAL_SIMILARITY,
            limit: usize::MAX,
            max_entries,
        };
        let query = Query {
            record: probe.0.record,
            vectors: probe.0.vectors.clone(),
            slot: None,
            min_slot: 0,
            dense: None,
            lanes,
        };
        let mut result = SearchResult::default();
        if exhaustive {
            let partition = self.partition(query.record);
            let others = partition.iter().map(|&slot| slot as usize);
            self.score_each(&query, others, 0.0, &mut result, visit)?;
        } else {
            let candidates = self.candidates(&query, options, &mut result)?;
            self.score_each(&query, candidates.into_iter(), 0.0, &mut result, visit)?;
        }
        Ok(result)
    }

    /// [`Self::similarities`] between the record searched for and the
    /// stored record at `right`.
    pub(crate) fn probe_similarities(
        &self,
        probe: &Probe<'_>,
        right: usize,
        read: &mut dyn FnMut(usize, Option<f32>),
    ) -> Result<()> {
        let vectors = self
            .vectors
            .as_ref()
            .map_or_else(Vec::new, |vectors| vectors.record(right));
        let found = similarities_with_vectors(
            self.schema(),
            probe.0.record,
            &probe.0.vectors,
            &self.store().records()[right],
            &vectors,
        )?;
        for (field, similarity) in found.into_iter().flatten().enumerate() {
            read(field, similarity);
        }
        Ok(())
    }

    /// The explanation of the match of the record searched for and the
    /// stored record at `right`, which [`Self::visit_probe`] scored.
    pub(crate) fn explain_probe(
        &self,
        probe: &Probe<'_>,
        right: usize,
        score: f32,
    ) -> Result<Comparison> {
        self.explain(&probe.0, right, score)
    }

    /// Hands `read` the similarity of each field of stored records `left`
    /// and `right`, in schema order, without allocating for them; nothing
    /// for records of different partitions.
    pub(crate) fn similarities(
        &self,
        left: usize,
        right: usize,
        read: &mut dyn FnMut(usize, Option<f32>),
    ) -> Result<()> {
        let query = self.stored_query(left)?;
        let vectors = self
            .vectors
            .as_ref()
            .map_or_else(Vec::new, |vectors| vectors.record(right));
        let found = similarities_with_vectors(
            self.schema(),
            query.record,
            &query.vectors,
            &self.store().records()[right],
            &vectors,
        )?;
        for (field, similarity) in found.into_iter().flatten().enumerate() {
            read(field, similarity);
        }
        Ok(())
    }

    /// The comparison of stored records `left` and `right`, whatever their
    /// score; `None` for records of different partitions.
    pub(crate) fn compare_pair(&self, left: usize, right: usize) -> Result<Option<Comparison>> {
        let query = self.stored_query(left)?;
        let vectors = self
            .vectors
            .as_ref()
            .map_or_else(Vec::new, |vectors| vectors.record(right));
        compare_with_vectors(
            self.schema(),
            query.record,
            &query.vectors,
            &self.store().records()[right],
            &vectors,
        )
    }

    /// The explanation of the match of stored records `left` and `right`.
    pub(crate) fn explain_pair(&self, left: usize, right: usize, score: f32) -> Result<Comparison> {
        self.explain(&self.stored_query(left)?, right, score)
    }

    /// Scores `slots`, each given once, against the query, and hands each
    /// match to `visit` without explaining it.
    fn score_each(
        &self,
        query: &Query<'_>,
        slots: impl Iterator<Item = usize>,
        min_score: f32,
        result: &mut SearchResult,
        visit: &mut dyn FnMut(usize, f32) -> Result<()>,
    ) -> Result<()> {
        let mut vectors = Vec::new();
        for slot in slots {
            match self.qualifying(query, slot, &mut vectors)? {
                Candidate::Excluded => {}
                Candidate::NoMatch => result.candidates += 1,
                Candidate::Scored(score) => {
                    result.candidates += 1;
                    if score >= min_score {
                        result.total_matches += 1;
                        visit(slot, score)?;
                    }
                }
            }
        }
        Ok(())
    }

    /// Scores `slots`, each given once, against the query. Every match is
    /// counted, and only the best `limit` are kept, in a bounded heap, then
    /// explained: a large group of duplicates costs `O(limit)` memory and
    /// explanations, not one per match.
    pub(super) fn score(
        &self,
        query: &Query<'_>,
        slots: impl Iterator<Item = usize>,
        options: SearchOptions,
        result: &mut SearchResult,
    ) -> Result<()> {
        let records = self.store().records();
        let mut kept: BinaryHeap<Ranked<'_>> =
            BinaryHeap::with_capacity(options.limit.min(1024).saturating_add(1));
        self.score_each(
            query,
            slots,
            options.min_score,
            result,
            &mut |slot, score| {
                let candidate = Ranked {
                    score,
                    id: records[slot].id(),
                    slot,
                };
                if kept.len() < options.limit {
                    kept.push(candidate);
                } else if kept.peek().is_some_and(|worst| candidate < *worst) {
                    kept.pop();
                    kept.push(candidate);
                }
                Ok(())
            },
        )?;
        result.matches = kept
            .into_sorted_vec()
            .into_iter()
            .map(|ranked| {
                Ok(SearchMatch {
                    slot: ranked.slot,
                    comparison: self.explain(query, ranked.slot, ranked.score)?,
                })
            })
            .collect::<Result<_>>()?;
        Ok(())
    }

    /// Hands each match of the stored record at `slot` with a higher slot to
    /// `visit`, without keeping explanations: what all-pairs reports need
    /// when their own budget, not a limit, bounds memory. The returned
    /// result holds the counts and flags, without matches.
    pub(crate) fn visit_pairs(
        &self,
        slot: usize,
        options: SearchOptions,
        exhaustive: bool,
        dense: Option<&[Vec<u32>]>,
        visit: &mut dyn FnMut(usize, f32) -> Result<()>,
    ) -> Result<SearchResult> {
        check_options(options)?;
        let mut query = self.stored_query(slot)?;
        query.min_slot = slot + 1;
        query.dense = dense;
        let mut result = SearchResult::default();
        if exhaustive {
            // Partitions list slots in increasing order; the earlier ones
            // are excluded anyway.
            let partition = self.partition(query.record);
            let later = partition
                [partition.partition_point(|&slot| (slot as usize) < query.min_slot)..]
                .iter()
                .map(|&slot| slot as usize);
            self.score_each(&query, later, options.min_score, &mut result, visit)?;
        } else {
            let candidates = self.candidates(&query, options, &mut result)?;
            self.score_each(
                &query,
                candidates.into_iter(),
                options.min_score,
                &mut result,
                visit,
            )?;
        }
        Ok(result)
    }

    /// The score of stored records `left` and `right` as search scores
    /// them, or `None` when they cannot match: no score, or a veto.
    pub(crate) fn pair_score(&self, left: usize, right: usize) -> Result<Option<f32>> {
        let query = self.stored_query(left)?;
        Ok(match self.qualifying(&query, right, &mut Vec::new())? {
            Candidate::Scored(score) => Some(score),
            Candidate::Excluded | Candidate::NoMatch => None,
        })
    }
}

/// A candidate seen from a query.
enum Candidate {
    /// Not admissible: inactive, the query itself or its typed ID.
    Excluded,
    /// Compared, but it cannot match: no score, or a veto.
    NoMatch,
    Scored(f32),
}

/// A kept match. The greatest is the worst: lowest score, then highest
/// typed ID (strings before integers), then highest slot.
struct Ranked<'a> {
    score: f32,
    id: Option<&'a RecordId>,
    slot: usize,
}

impl Ord for Ranked<'_> {
    fn cmp(&self, other: &Self) -> Ordering {
        other
            .score
            .total_cmp(&self.score)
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

/// Whole-record equality is a proof of normalized equality even if the
/// encoder knows none of the text. Missing fields remain missing evidence.
fn exact_evidence(schema: &Schema, record: &PreparedRecord, comparison: &mut Comparison) {
    let mut total = 0.0f64;
    let mut backed = 0.0f64;
    for ((field, value), evidence) in schema
        .fields()
        .iter()
        .zip(record.fields())
        .zip(comparison.fields.iter_mut())
    {
        let weight = f64::from(field.kind.weight());
        total += weight;
        if has_value(field, value) {
            evidence.similarity = Some(1.0);
            evidence.signal = Signal::Exact;
            evidence.evidence = 1.0;
            backed += weight;
        }
    }
    comparison.score = Some(1.0);
    #[allow(clippy::cast_possible_truncation)]
    {
        comparison.coverage = (backed / total) as f32;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_in_keeps_each_item_with_the_same_chance() {
        // Ten items by runs of three: the last run holds one item, which
        // must be kept as often as any other, one time in three.
        let mut kept = [0usize; 10];
        for seed in 0..6000 {
            let drawn: Vec<usize> = one_in(0..10, 3, seed).collect();
            assert!(drawn.len() <= 4 && drawn.windows(2).all(|pair| pair[0] < pair[1]));
            assert_eq!(drawn, one_in(0..10, 3, seed).collect::<Vec<_>>());
            for item in drawn {
                kept[item] += 1;
            }
        }
        for (item, &count) in kept.iter().enumerate() {
            assert!((1800..=2200).contains(&count), "{item}: {kept:?}");
        }
        assert_eq!(one_in(0..10, 1, 7).count(), 10);
        assert_eq!(one_in(0..10, 0, 7).count(), 10);
        assert_eq!(one_in(0..0, 3, 7).count(), 0);
    }

    #[test]
    fn one_in_does_not_follow_the_places() {
        // One record in two, for queries whose seeds differ by their slot
        // alone: the place of an item says nothing of whether it is kept,
        // whichever the query and whichever the run.
        let mut odd = 0usize;
        let mut neighbour = 0usize;
        for slot in 0..2048usize {
            let drawn: Vec<usize> = one_in(0..2048, 2, CANDIDATE_SEED ^ slot as u64).collect();
            assert_eq!(drawn.len(), 1024);
            odd += drawn.iter().filter(|&&item| item % 2 == 1).count();
            neighbour += usize::from(drawn.contains(&(slot ^ 1)));
        }
        let half = 2048 * 1024 / 2;
        assert!(odd.abs_diff(half) < half / 100, "{odd} of {}", 2 * half);
        assert!((900..=1150).contains(&neighbour), "{neighbour}");
    }
}
