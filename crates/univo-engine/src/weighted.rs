//! All-pairs reports decided by weights learned from the records
//! themselves ([`univo_core::Weights`]), without labels.
//!
//! A pair is a candidate when a lane of the search proposes it at
//! [`PARTIAL_SIMILARITY`]: a field at least partially alike, or an equal
//! exact value, whatever the mean of its similarities. The report is made in
//! two passes:
//!
//! 1. **Learn.** Chance agreement is counted over pairs of one partition
//!    taken at random, every pair when the index has at most a million.
//!    Agreement inside an entity comes from the candidates of at most
//!    [`FIT_QUERIES`] records drawn over the index with a fixed seed: the
//!    order of the records does not choose which pairs are learned from.
//! 2. **Decide.** Every candidate gets the bits of its fields, an equal
//!    value weighing by how common it is among the active records, and a
//!    probability. The pairs reaching the minimum probability are counted
//!    and the heaviest are kept, so memory follows the limit, not the
//!    candidates.
//!
//! A common value, or a loose likeness, proposes many pairs. In the second
//! pass, each record leaves out the partial likenesses of some fields and
//! the lanes of its most common values, as long as what is left out could
//! not bring a pair to the minimum probability: a pair that reaches it then
//! agrees on something else too, whose lane proposes it. No pair that
//! reaches the minimum is lost to this
//! ([`Scale::lanes`]).
//!
//! Fields without embeddings nor objects are read by their distinct values
//! ([`pairs`]), which finds the same pairs; the others search every record.
//!
//! Vetoes and partitions apply as in any search: a vetoed pair is not a
//! candidate.

use std::cmp::Ordering;
use std::collections::{BTreeMap, BinaryHeap, HashMap};

use rayon::prelude::*;
use rustc_hash::FxBuildHasher;
use univo_core::{
    CLOSE_SIMILARITY, Comparison, Conflict, Error, FieldKind, Fit, Level, NormalizedValue,
    PARTIAL_SIMILARITY, Result, StateView, ValueView, Weights, field_similarity,
    partition_fingerprint,
};

mod contained;
mod entities;
mod held;
mod labels;
mod pairs;

pub(crate) use contained::Contained;
pub use entities::Learned;
use held::{CODES, HELD, Held, confirmed, learned};
pub(crate) use labels::Labels;
pub use labels::{Label, LabelsUse};

use crate::SearchIndex;
use crate::lexical::{LexicalIndex, Lists, Reach};
use crate::order::{sort_by_numbers, sort_few};
use crate::search::{Candidates, Draws, lane_threshold, one_in};

/// Pairs taken at random to count chance agreement.
const CHANCE_PAIRS: usize = 1_000_000;

/// Batches the random pairs are drawn in, each with its own seed, so that
/// the counts do not depend on the threads.
const CHANCE_BATCHES: usize = 64;

/// Records whose candidates the weights are learned from, at most.
pub const FIT_QUERIES: usize = 1024;

/// Index entries one lane reads for one of these records.
const FIT_ENTRIES: usize = 4096;

/// Seed of the draw of the records the weights are learned from.
const FIT_SEED: u64 = 0xF175_EED0_F7E5_7A11;

/// Seed of the pairs taken at random, one sequence per batch.
const CHANCE_SEED: u64 = 0x9E37_79B9_7F4A_7C15;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct WeightedOptions {
    /// Lowest probability returned, in `(0, 1]`.
    pub min_probability: f64,
    pub limit: usize,
    pub max_entries: usize,
    /// Read every lane of every record from [`PARTIAL_SIMILARITY`], leaving
    /// nothing out. For tests and measurements: the report does not depend
    /// on it.
    pub every_lane: bool,
}

/// A pair, why it matches and what each field weighs.
#[derive(Debug, Clone, PartialEq)]
pub struct WeightedMatch {
    pub left: usize,
    pub right: usize,
    pub comparison: Comparison,
    /// Bits each field adds, in schema order; `None` without evidence.
    pub bits: Box<[Option<f64>]>,
    /// Sum of the bits, before the prior.
    pub weight: f64,
    pub probability: f64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct WeightedReport {
    /// Heaviest first, then by slots.
    pub matches: Vec<WeightedMatch>,
    /// Pairs reaching the minimum probability.
    pub total_matches: usize,
    /// Pairs the candidate search scored.
    pub candidates: usize,
    pub candidate_truncated: bool,
    pub approximate: bool,
    /// Whether the minimum is so low that a pair whose fields all differ, or
    /// are missing, may reach it: only an exhaustive report reads those.
    pub unlike_left_out: bool,
    pub weights: Weights,
    pub fit: Fit,
}

/// A kept pair. The greatest is the worst kept: the lightest, then the
/// latest slots.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Ranked {
    weight: f64,
    left: usize,
    right: usize,
    score: f32,
}

impl Eq for Ranked {}

impl Ord for Ranked {
    fn cmp(&self, other: &Self) -> Ordering {
        other
            .weight
            .total_cmp(&self.weight)
            .then_with(|| (self.left, self.right).cmp(&(other.left, other.right)))
    }
}

impl PartialOrd for Ranked {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// The counts of a set of queries and their heaviest `limit` pairs.
struct Kept {
    heap: BinaryHeap<Ranked>,
    limit: usize,
    total: usize,
    scored: usize,
    truncated: bool,
    approximate: bool,
}

impl Kept {
    fn new(limit: usize) -> Self {
        Self {
            heap: BinaryHeap::with_capacity(limit.min(1024).saturating_add(1)),
            limit,
            total: 0,
            scored: 0,
            truncated: false,
            approximate: false,
        }
    }

    fn keep(&mut self, pair: Ranked) {
        self.total += 1;
        if self.heap.len() < self.limit {
            self.heap.push(pair);
        } else if self.heap.peek().is_some_and(|worst| pair < *worst) {
            self.heap.pop();
            self.heap.push(pair);
        }
    }

    fn merge(mut self, mut other: Self) -> Self {
        if other.heap.len() > self.heap.len() {
            std::mem::swap(&mut self.heap, &mut other.heap);
        }
        let total = self.total + other.total;
        for pair in other.heap {
            self.keep(pair);
        }
        self.total = total;
        self.scored += other.scored;
        self.truncated |= other.truncated;
        self.approximate |= other.approximate;
        self
    }
}

/// What deciding needs beyond the index: the weights and how common each
/// value of each field is among the active records.
struct Scale {
    weights: Weights,
    /// How many active records hold the value of each record, by field then
    /// by slot; 0 without a value.
    counts: Vec<Vec<u32>>,
    valued: Vec<u32>,
    /// Fields compared by equality.
    exact: Vec<bool>,
    /// Bits the fields of a pair can add while all different.
    different: f64,
}

impl Scale {
    /// Reads from the weights what all-different fields can add.
    fn set_different(&mut self) {
        let fields = self.weights.fields.iter();
        let bits = fields.map(|field| field.bits[Level::Different as usize].max(0.0));
        self.different = bits.sum();
    }

    /// How many active records hold the value of `field` in the record at
    /// `slot`, and the share of the other records it is; `None` without a
    /// value.
    fn common(&self, field: usize, slot: usize) -> Option<(u32, f64)> {
        let (count, valued) = (self.counts[field][slot], self.valued[field]);
        if count == 0 {
            return None;
        }
        let others = f64::from(valued.saturating_sub(1).max(1));
        let share =
            (f64::from(count.saturating_sub(1)) / others).max(1.0 / f64::from(valued.max(1)));
        Some((count, share))
    }

    /// The bits `field` adds to the pair at `similarity`. An equal value
    /// weighs by how common it is, the same for both records: the bits do
    /// not depend on which one is on the left.
    fn field_bits(
        &self,
        index: &SearchIndex,
        field: usize,
        (left, right): (usize, usize),
        similarity: f32,
    ) -> f64 {
        let level = level(index, field, left, right, similarity);
        let share = (level == Level::Equal)
            .then(|| self.common(field, left))
            .flatten()
            .map(|(_, share)| share);
        self.weights.fields[field].weight(level, share)
    }

    /// The bits each field of the pair adds, in schema order.
    fn bits(&self, index: &SearchIndex, left: usize, right: usize) -> Result<Box<[Option<f64>]>> {
        let mut bits = vec![None; self.weights.fields.len()];
        index.similarities(left, right, &mut |field, similarity| {
            bits[field] = similarity
                .map(|similarity| self.field_bits(index, field, (left, right), similarity));
        })?;
        Ok(bits.into_boxed_slice())
    }

    /// The sum of [`Self::bits`], without allocating.
    fn weight(&self, index: &SearchIndex, left: usize, right: usize) -> Result<f64> {
        let mut weight = 0.0;
        index.similarities(left, right, &mut |field, similarity| {
            if let Some(similarity) = similarity {
                weight += self.field_bits(index, field, (left, right), similarity);
            }
        })?;
        Ok(weight)
    }

    /// The similarity from which the lanes of each field propose candidates
    /// for the record at `slot`, into `lanes`, so that every pair weighing
    /// at least `needed` bits is still proposed.
    ///
    /// A pair that no lane proposes agrees only on what was left out: a
    /// partial likeness where the lane starts at [`CLOSE_SIMILARITY`], any
    /// agreement where the field is left out whole. It weighs at most the
    /// bits left out, plus what different fields can add. Partial
    /// likenesses are left out first, the lightest first, then whole
    /// fields, the most common values first, as long as that sum stays
    /// below `needed`.
    fn lanes(&self, index: &SearchIndex, slot: usize, needed: f64, lanes: &mut Vec<f32>) {
        let fields = self.weights.fields.len();
        lanes.clear();
        lanes.resize(fields, PARTIAL_SIMILARITY);
        let valued: Vec<Option<(u32, f64)>> =
            (0..fields).map(|field| self.common(field, slot)).collect();
        let mut left_out = vec![0.0f64; fields];
        let mut spent = self.different;

        let mut partial: Vec<(f64, usize)> = (0..fields)
            .filter(|&field| valued[field].is_some() && !self.exact[field])
            .map(|field| {
                let bits = self.weights.fields[field].bits[Level::Partial as usize];
                (bits.max(0.0), field)
            })
            .collect();
        least_first(&mut partial);
        for (bits, field) in partial {
            if spent + bits < needed - 1e-9 {
                spent += bits;
                left_out[field] = bits;
                lanes[field] = CLOSE_SIMILARITY;
            }
        }

        let mut whole: Vec<(u32, usize)> = (0..fields)
            .map(|field| (valued[field].map_or(u32::MAX, |(count, _)| count), field))
            .collect();
        sort_few(&mut whole, |a, b| a.0 > b.0);
        for (_, field) in whole {
            // Without a value, the lanes of the field propose nothing.
            let best = valued[field].map_or(0.0, |(_, share)| {
                self.at_best(field, share, is_object(index, field, slot))
            });
            if spent - left_out[field] + best < needed - 1e-9 {
                spent += best - left_out[field];
                lanes[field] = f32::INFINITY;
            }
        }
    }

    /// The most bits `field` adds to a pair that agrees on it, for a record
    /// whose value is `share` of the others: those of the same value, or
    /// of a close or partial likeness where the field can give one. A text
    /// can, and an `object` compared key by key; any other exact value is
    /// equal or different.
    fn at_best(&self, field: usize, share: f64, object: bool) -> f64 {
        let learned = &self.weights.fields[field];
        let mut best = learned.weight(Level::Equal, Some(share)).max(0.0);
        if !self.exact[field] || object {
            best = best
                .max(learned.bits[Level::Close as usize])
                .max(learned.bits[Level::Partial as usize]);
        }
        best
    }
}

/// The level of `field` between two stored records at `similarity`: equal
/// only when both hold the same value ([`Level::of`]), and at least partial
/// when the words of one text are held by the other.
fn level(index: &SearchIndex, field: usize, left: usize, right: usize, similarity: f32) -> Level {
    let found = level_alone(index, field, left, right, similarity);
    if found == Level::Different && index.contains(field, left, right) {
        return Level::Partial;
    }
    found
}

/// The same, whatever words are held.
fn level_alone(
    index: &SearchIndex,
    field: usize,
    left: usize,
    right: usize,
    similarity: f32,
) -> Level {
    Level::of(similarity, || {
        let store = index.store();
        store.record(left).field(field).value_key() == store.record(right).field(field).value_key()
    })
}

/// Orders fields by a number of bits, then by place.
fn least_first(fields: &mut [(f64, usize)]) {
    sort_few(fields, |a, b| {
        a.0.total_cmp(&b.0).then(a.1.cmp(&b.1)).is_lt()
    });
}

/// Whether the record at `slot` holds an object in `field`.
fn is_object(index: &SearchIndex, field: usize, slot: usize) -> bool {
    matches!(
        index.store().record(slot).field(field).state,
        StateView::Exact(ValueView::Other(NormalizedValue::Map(_)))
    )
}

/// The records whose candidates weights are learned from, and how to read them.
struct Learning<'a> {
    sample: Vec<usize>,
    held: Held<'a>,
    exhaustive: bool,
    lists: Vec<Option<Lists>>,
    /// Whether a field can veto a pair.
    vetoes: bool,
    lexical: Vec<Option<usize>>,
}

/// The levels of the candidates of one record, and what a thread keeps from one
/// record to the next to find them.
#[derive(Default)]
struct Levels {
    /// One row for each candidate, one after the other.
    rows: Vec<u8>,
    /// The level of each text of a field that records share, or [`UNTOLD`]:
    /// all of them between two fields.
    told: Vec<u8>,
}

/// No [`Level::code`].
const UNTOLD: u8 = u8::MAX;

impl SearchIndex {
    /// Every pair of stored records that is one entity with a probability
    /// of at least `options.min_probability`, by weights learned from the
    /// index.
    ///
    /// Queries run in parallel when called inside a Rayon pool, and the
    /// result does not depend on the number of threads.
    ///
    /// # Errors
    ///
    /// Returns `parameter.threshold` unless `0 < min_probability ≤ 1`, the
    /// scan budget errors of `find`, and search errors.
    pub fn find_weighted(
        &self,
        options: WeightedOptions,
        exhaustive: bool,
        max_exhaustive_pairs: usize,
        max_semantic_comparisons: usize,
    ) -> Result<WeightedReport> {
        let (kept, scale, learned) = self.weigh(
            options,
            exhaustive,
            max_exhaustive_pairs,
            max_semantic_comparisons,
        )?;
        self.weighted_report(kept, &scale, learned)
    }

    /// The pairs of [`Self::find_weighted`], before they are explained, with
    /// what weighed them.
    fn weigh(
        &self,
        options: WeightedOptions,
        exhaustive: bool,
        max_exhaustive_pairs: usize,
        max_semantic_comparisons: usize,
    ) -> Result<(Kept, Scale, Learned)> {
        if !(options.min_probability > 0.0 && options.min_probability <= 1.0) {
            #[allow(clippy::cast_possible_truncation)]
            return Err(Error::invalid_threshold(options.min_probability as f32));
        }
        self.check_scan(exhaustive, max_exhaustive_pairs, max_semantic_comparisons)?;
        let queries = self.store().queries();
        // Learned from the lanes in either mode, so that an exhaustive report
        // decides by the same weights and checks which pairs are read.
        let (weights, mut fit) = self.fit_weights(&self.learned_from(), false)?;
        crate::search::release_after(self.store().len());
        let mut scale = self.scale(weights);
        self.apply_labels(&mut scale, &mut fit)?;
        // Bits a pair needs: the odds of the minimum, less the prior.
        let certain = options.min_probability.min(1.0 - f64::EPSILON);
        let needed = (certain / (1.0 - certain)).log2() - scale.weights.prior;

        let by_value = if exhaustive {
            None
        } else {
            self.pairs_by_value(&scale, needed, options)?
        };
        let kept = if let Some(kept) = by_value {
            kept
        } else {
            if !exhaustive {
                self.build_lists(|_| true);
            }
            self.pairs_by_search(&scale, needed, options, exhaustive, &queries)?
        };
        let learned = Learned {
            weights: scale.weights.clone(),
            fit,
            unlike_left_out: !exhaustive && needed <= scale.different,
        };
        Ok((kept, scale, learned))
    }

    /// The records whose candidates the weights are learned from: all, or the
    /// smaller of two linked sources, whose every pair is then one of theirs.
    /// The second one when they are equal: work limits cut lists after the
    /// first slots, those of the other source.
    fn learned_from(&self) -> Vec<usize> {
        let store = self.store();
        let queries = store.queries();
        match store.second() {
            Some(second) if store.active_len() - queries.len() <= queries.len() => {
                let slots = store.active_slots();
                slots.skip_while(|&slot| slot < second).collect()
            }
            _ => queries,
        }
    }

    /// The pairs a search from every record finds.
    fn pairs_by_search(
        &self,
        scale: &Scale,
        needed: f64,
        options: WeightedOptions,
        exhaustive: bool,
        queries: &[usize],
    ) -> Result<Kept> {
        let sketches = self.dense_sketches(queries.len(), exhaustive);
        let wanted = Candidates {
            lane: PARTIAL_SIMILARITY,
            max_entries: options.max_entries,
            exhaustive,
            later: true,
        };
        let kept = crate::fold_queries(
            self.query_blocks(queries),
            || (Kept::new(options.limit), Vec::new()),
            |(mut kept, mut lanes), block| {
                self.for_each_in_block(
                    &block,
                    PARTIAL_SIMILARITY,
                    exhaustive,
                    &sketches,
                    &mut |left, dense| {
                        if !options.every_lane {
                            scale.lanes(self, left, needed, &mut lanes);
                        }
                        let pairs = &mut kept;
                        let result = self.visit_candidates(
                            left,
                            wanted,
                            (!options.every_lane).then_some(lanes.as_slice()),
                            dense,
                            &mut |right, score| {
                                let weight = scale.weight(self, left, right)?;
                                if scale.weights.probability(weight) >= options.min_probability {
                                    pairs.keep(Ranked {
                                        weight,
                                        left,
                                        right,
                                        score,
                                    });
                                }
                                Ok(())
                            },
                        )?;
                        kept.scored += result.candidates;
                        kept.truncated |= result.truncated;
                        kept.approximate |= result.approximate;
                        Ok(())
                    },
                )?;
                Ok((kept, lanes))
            },
            |(kept, lanes), (other, _)| (kept.merge(other), lanes),
        )?
        .0;
        Ok(kept)
    }

    /// Each pair of `ranked`, explained.
    fn explained(&self, ranked: &[Ranked], scale: &Scale) -> Result<Vec<WeightedMatch>> {
        let explain = |ranked: &Ranked| {
            Ok(WeightedMatch {
                left: ranked.left,
                right: ranked.right,
                bits: scale.bits(self, ranked.left, ranked.right)?,
                weight: ranked.weight,
                probability: scale.weights.probability(ranked.weight),
                comparison: self.explain_pair(ranked.left, ranked.right, ranked.score)?,
            })
        };
        if rayon::current_thread_index().is_some() {
            ranked.par_iter().map(explain).collect()
        } else {
            ranked.iter().map(explain).collect()
        }
    }

    /// Explains the pairs kept.
    fn weighted_report(
        &self,
        kept: Kept,
        scale: &Scale,
        learned: Learned,
    ) -> Result<WeightedReport> {
        let matches = self.explained(&kept.heap.into_sorted_vec(), scale)?;
        Ok(WeightedReport {
            matches,
            total_matches: kept.total,
            candidates: kept.scored,
            candidate_truncated: kept.truncated,
            approximate: kept.approximate,
            unlike_left_out: learned.unlike_left_out,
            weights: learned.weights,
            fit: learned.fit,
        })
    }

    /// The weights of the index: chance agreement from random pairs,
    /// agreement inside an entity from the candidates of records drawn
    /// over `queries`.
    fn fit_weights(&self, queries: &[usize], exhaustive: bool) -> Result<(Weights, Fit)> {
        // Now, not from the workers of the loops that read them.
        let decided = self.contained.get();
        let found = decided.is_none().then(|| Contained::all(self));
        let held = match (decided, &found) {
            (None, Some(found)) => Held {
                contained: found,
                code: HELD,
            },
            _ => self.held(),
        };
        let chance = self.chance(held)?;
        let fields = self.schema().fields().len();
        let learning = self.learning(queries, exhaustive, held);
        let sample = &learning.sample;
        // The candidates as counts of their combinations of levels: memory
        // follows the combinations, not the pairs.
        let combinations = crate::fold_queries(
            sample.clone(),
            || (BTreeMap::<Box<[u8]>, u64>::new(), Levels::default()),
            |(mut combinations, mut levels), left| {
                self.learned_candidates(&learning, left, &mut levels)?;
                for row in levels.rows.chunks_exact(fields) {
                    match combinations.get_mut(row) {
                        Some(count) => *count += 1,
                        None => {
                            combinations.insert(row.into(), 1);
                        }
                    }
                }
                Ok((combinations, levels))
            },
            |(mut combinations, levels), (others, _)| {
                for (row, count) in others {
                    *combinations.entry(row).or_default() += count;
                }
                (combinations, levels)
            },
        )?
        .0;
        // Each sampled record against every other record of its partition.
        let store = self.store();
        let mut others: HashMap<u64, usize> = HashMap::new();
        let compared: usize = sample
            .iter()
            .map(|&slot| {
                let partition = partition_fingerprint(store.record(slot));
                *others.entry(partition).or_insert_with(|| {
                    let slots = self.partition(store.record(slot)).iter();
                    let paired = slots.map(|&other| other as usize).filter(|&other| {
                        let store = self.store();
                        other != slot && store.is_active(other) && store.may_pair(slot, other)
                    });
                    paired.count()
                })
            })
            .sum();
        #[allow(clippy::cast_precision_loss)]
        let pairs = compared as f64;
        // Without held words first: the other fields then say, for each one,
        // whether they mean something there.
        let without = vec![false; fields];
        let (weights, fit) = learned(&chance, &combinations, pairs, &without);
        let kept = confirmed(&weights, &combinations);
        if let Some(mut found) = found {
            for (contained, _) in found.iter_mut().zip(&kept).filter(|(_, kept)| !**kept) {
                *contained = Contained::default();
            }
            // Another thread learned the same, if one did.
            let _ = self.contained.set(found);
        }
        if kept == without {
            return Ok((weights, fit));
        }
        Ok(learned(&chance, &combinations, pairs, &kept))
    }

    /// The texts whose words others hold, once [`Self::fit_weights`] told the
    /// fields where they mean something.
    fn held(&self) -> Held<'_> {
        Held {
            contained: self.contained(),
            code: Level::code(Some(Level::Partial)),
        }
    }

    /// What the candidates that weights are learned from are read with:
    /// those of at most [`FIT_QUERIES`] records drawn over `queries`.
    fn learning<'a>(&self, queries: &[usize], exhaustive: bool, held: Held<'a>) -> Learning<'a> {
        let sample: Vec<usize> = one_in(
            queries.iter().copied(),
            queries.len().div_ceil(FIT_QUERIES),
            FIT_SEED,
        )
        .collect();
        let lists = if exhaustive {
            Vec::new()
        } else {
            crate::in_parallel(self.lexical.len(), |position| {
                self.lexical[position].lists_for(self.store(), &sample, FIT_ENTRIES)
            })
        };
        Learning {
            sample,
            held,
            exhaustive,
            lists,
            vetoes: self.schema().fields().iter().any(|field| {
                matches!(&field.kind, FieldKind::Exact(exact) if exact.conflict == Conflict::Reject)
            }),
            lexical: self.lexical_positions(),
        }
    }

    /// The candidates of the record at `left`, vetoed ones left out, and the
    /// levels of each into `levels` ([`Self::level_codes`]).
    fn learned_candidates(
        &self,
        learning: &Learning<'_>,
        left: usize,
        levels: &mut Levels,
    ) -> Result<Vec<usize>> {
        let (lane, entries) = (PARTIAL_SIMILARITY, FIT_ENTRIES);
        let lists = &learning.lists;
        let contained = learning.held.contained;
        let mut found =
            self.proposed(left, lane, entries, learning.exhaustive, lists, contained)?;
        if learning.vetoes {
            let mut allowed = Vec::with_capacity(found.len());
            for right in found {
                if self.pair_score(left, right)?.is_some() {
                    allowed.push(right);
                }
            }
            found = allowed;
        }
        self.level_codes(left, &found, &learning.lexical, learning.held, levels)?;
        Ok(found)
    }

    /// The lexical index of each field, if it has one, by schema index.
    fn lexical_positions(&self) -> Vec<Option<usize>> {
        let position = |field| self.lexical.iter().position(|lane| lane.field() == field);
        (0..self.schema().fields().len()).map(position).collect()
    }

    /// The level of each field between the stored record `left` and each of
    /// `others`, into its rows as [`Level::code`], one row after the other;
    /// zeros for different partitions. `lexical` is
    /// [`Self::lexical_positions`].
    ///
    /// Most texts of a candidate differ, and the bounds of the lexical index
    /// tell most of them without comparing: only a text that may be alike, or
    /// the acronym of the other, is compared. Fields are read one after the
    /// other, so that the records of a batch are fetched together.
    fn level_codes(
        &self,
        left: usize,
        others: &[usize],
        lexical: &[Option<usize>],
        held: Held<'_>,
        Levels { rows, told }: &mut Levels,
    ) -> Result<()> {
        let fields = lexical.len();
        rows.clear();
        rows.resize(others.len() * fields, 0);
        let code = |field, right, similarity: Option<f32>| {
            similarity.map_or(0, |found| held.code(self, field, (left, right), found))
        };
        if self.vectors.is_some() {
            for (&right, row) in others.iter().zip(rows.chunks_exact_mut(fields)) {
                self.similarities(left, right, &mut |field, similarity| {
                    row[field] = code(field, right, similarity);
                })?;
            }
            return Ok(());
        }
        let store = self.store();
        let record = store.record(left);
        let threshold = lane_threshold(PARTIAL_SIMILARITY);
        let mut reach = Vec::new();
        #[allow(clippy::cast_possible_truncation)] // Slots.
        let others_slots: Vec<u32> = others.iter().map(|&other| other as u32).collect();
        // Those of texts not met yet.
        let mut firsts: Vec<u32> = Vec::new();
        // The codes of the values met: names and cities come back often.
        let mut known: HashMap<u64, u8, _> = HashMap::with_hasher(FxBuildHasher);
        for (field, described) in self.schema().fields().iter().enumerate() {
            let value = &record.field(field);
            let lane = lexical[field].map(|position| &self.lexical[position]);
            let mut compared = lane.and_then(|lane| Some((lane, lane.compared(record)?)));
            let mut told_by = |right: u32, reach: Reach, known: &mut HashMap<u64, u8, _>| {
                let right = right as usize;
                let other = store.record(right);
                let acronym = || value.acronym_keys().may_match(&other.acronym_keys(field));
                let alike = match (reach, &mut compared) {
                    (Reach::Missing, _) => return 0,
                    (Reach::Different, _) => false,
                    (Reach::Acronym, _) => acronym(),
                    (Reach::Alike, Some((lane, text))) => {
                        lane.reaches((text, left), (other, right), threshold) || acronym()
                    }
                    (Reach::Alike, None) => true,
                };
                if !alike {
                    return code(field, right, Some(0.0));
                }
                let compare = || {
                    let similarity = field_similarity(described, value, &other.field(field));
                    code(field, right, similarity)
                };
                match other.met_key(field) {
                    Some(key) => *known.entry(key).or_insert_with(compare),
                    None => compare(),
                }
            };
            reach.clear();
            known.clear();
            // Records that share a text are compared once for all of them.
            if let Some((texts, places)) = lane.and_then(LexicalIndex::shared) {
                told.resize(told.len().max(texts), UNTOLD);
                firsts.clear();
                for &right in &others_slots {
                    let told = &mut told[places[right as usize] as usize];
                    if *told == UNTOLD {
                        *told = 0;
                        firsts.push(right);
                    }
                }
                if let Some(lane) = lane {
                    lane.reach_each(left, &firsts, threshold, &mut reach);
                }
                for (&right, &reach) in firsts.iter().zip(&reach) {
                    told[places[right as usize] as usize] = told_by(right, reach, &mut known);
                }
                for (&right, row) in others.iter().zip(rows.chunks_exact_mut(fields)) {
                    row[field] = told[places[right] as usize];
                }
                for &right in &firsts {
                    told[places[right as usize] as usize] = UNTOLD;
                }
                continue;
            }
            match lane {
                Some(lane) => lane.reach_each(left, &others_slots, threshold, &mut reach),
                None => reach.resize(others.len(), Reach::Alike),
            }
            let cells = rows.iter_mut().skip(field).step_by(fields);
            for ((&right, &reach), cell) in others_slots.iter().zip(&reach).zip(cells) {
                *cell = told_by(right, reach, &mut known);
            }
        }
        for (&right, row) in others.iter().zip(rows.chunks_exact_mut(fields)) {
            if store.record(right).partition() != record.partition() {
                row.fill(0);
            }
        }
        Ok(())
    }

    /// Adds the level of each field between two stored records of one
    /// partition to `counts`, in schema order. As in [`Self::level_codes`],
    /// bounds tell most texts that differ; `lexical` is
    /// [`Self::lexical_positions`].
    fn count_levels(
        &self,
        counts: &mut [[u64; CODES]],
        lexical: &[Option<usize>],
        held: Held<'_>,
        (left, right): (u32, u32),
    ) -> Result<()> {
        let (left, right) = (left as usize, right as usize);
        let mut count = |field: usize, similarity: Option<f32>| {
            if let Some(similarity) = similarity {
                let code = held.code(self, field, (left, right), similarity);
                counts[field][usize::from(code) - 1] += 1;
            }
        };
        if self.vectors.is_some() {
            return self.similarities(left, right, &mut count);
        }
        let store = self.store();
        let (a, b) = (store.record(left), store.record(right));
        let threshold = lane_threshold(PARTIAL_SIMILARITY);
        for (field, described) in self.schema().fields().iter().enumerate() {
            let acronym = || a.acronym_keys(field).may_match(&b.acronym_keys(field));
            let reach = match lexical[field] {
                Some(position) => self.lexical[position].reach(left, right, threshold),
                None => Reach::Alike,
            };
            let similarity = match reach {
                Reach::Missing => None,
                Reach::Different => Some(0.0),
                Reach::Acronym if !acronym() => Some(0.0),
                Reach::Acronym | Reach::Alike => {
                    field_similarity(described, &a.field(field), &b.field(field))
                }
            };
            count(field, similarity);
        }
        Ok(())
    }

    /// What `u` of each field is made of: its levels over pairs of one partition taken at
    /// random, or over every pair when there are few.
    fn chance(&self, held: Held<'_>) -> Result<Vec<[u64; CODES]>> {
        let fields = self.schema().fields().len();
        let mut partitions: Vec<Vec<u32>> = self
            .partitions
            .values()
            .map(|slots| {
                slots
                    .iter()
                    .copied()
                    .filter(|&slot| self.store().is_active(slot as usize))
                    .collect::<Vec<u32>>()
            })
            .filter(|slots| self.store().pairs_among(slots) > 0)
            .collect();
        sort_by_numbers(&mut partitions, |slots| (u64::from(slots[0]), 0));
        // The records of a partition that are of the first source.
        let second = self.store().second();
        let first = |slots: &[u32]| {
            second.map(|second| slots.partition_point(|&slot| (slot as usize) < second))
        };
        // Pairs before each partition, to draw a partition by its pairs.
        let mut before = Vec::with_capacity(partitions.len());
        let mut pairs = 0usize;
        for slots in &partitions {
            before.push(pairs);
            pairs = pairs.saturating_add(self.store().pairs_among(slots));
        }
        let lexical = self.lexical_positions();
        let batch = |number: usize| -> Result<Vec<[u64; CODES]>> {
            let mut counts = vec![[0u64; CODES]; fields];
            if pairs <= CHANCE_PAIRS {
                // Few pairs: every one. A batch takes whole partitions when
                // there are many, else one record in as many of each.
                let whole = partitions.len() > 16 * CHANCE_BATCHES;
                let (from, every) = if whole {
                    (number, CHANCE_BATCHES)
                } else {
                    (0, 1)
                };
                for slots in partitions.iter().skip(from).step_by(every) {
                    let first = first(slots);
                    let lefts = &slots[..first.unwrap_or(slots.len())];
                    let (from, every) = if whole {
                        (0, 1)
                    } else {
                        (number, CHANCE_BATCHES)
                    };
                    for (position, &left) in lefts.iter().enumerate().skip(from).step_by(every) {
                        for &right in &slots[first.unwrap_or(position + 1)..] {
                            self.count_levels(&mut counts, &lexical, held, (left, right))?;
                        }
                    }
                }
                return Ok(counts);
            }
            let mut random = Draws::new(CHANCE_SEED ^ number as u64);
            for _ in 0..CHANCE_PAIRS / CHANCE_BATCHES {
                let drawn = random.below(pairs);
                let slots = &partitions[before.partition_point(|&start| start <= drawn) - 1];
                let (left, right) = if let Some(first) = first(slots) {
                    let left = random.below(first);
                    (left, first + random.below(slots.len() - first))
                } else {
                    let left = random.below(slots.len());
                    let right = (left + 1 + random.below(slots.len() - 1)) % slots.len();
                    (left, right)
                };
                let pair = (slots[left], slots[right]);
                self.count_levels(&mut counts, &lexical, held, pair)?;
            }
            Ok(counts)
        };
        let add = |mut total: Vec<[u64; CODES]>, counts: Vec<[u64; CODES]>| {
            for (field, counted) in total.iter_mut().zip(counts) {
                for (sum, count) in field.iter_mut().zip(counted) {
                    *sum += count;
                }
            }
            total
        };
        let zero = || vec![[0u64; CODES]; fields];
        let counts = if rayon::current_thread_index().is_some() {
            (0..CHANCE_BATCHES)
                .into_par_iter()
                .map(batch)
                .try_reduce(zero, |a, b| Ok(add(a, b)))?
        } else {
            (0..CHANCE_BATCHES)
                .map(batch)
                .try_fold(zero(), |a, b| b.map(|b| add(a, b)))?
        };
        Ok(counts)
    }

    fn scale(&self, weights: Weights) -> Scale {
        let fields = self.schema().fields().len();
        let store = self.store();
        let counted = crate::in_parallel(fields, |field| {
            // The first record of each value, which counts for all.
            let mut firsts: HashMap<u64, u32, _> = HashMap::with_hasher(FxBuildHasher);
            let mut counts = vec![0u32; store.len()];
            let (mut first, mut valued) = (vec![u32::MAX; store.len()], 0);
            for slot in self.store().active_slots() {
                if let Some(key) = store.record(slot).field(field).value_key() {
                    #[allow(clippy::cast_possible_truncation)] // Slots are below 2^32.
                    let own = *firsts.entry(key).or_insert(slot as u32);
                    first[slot] = own;
                    counts[own as usize] += 1;
                    valued += 1;
                }
            }
            for (slot, first) in first.into_iter().enumerate() {
                if first != u32::MAX {
                    counts[slot] = counts[first as usize];
                }
            }
            (counts, valued)
        });
        let (counts, valued) = counted.into_iter().unzip();
        let mut scale = Scale {
            weights,
            valued,
            counts,
            exact: self
                .schema()
                .fields()
                .iter()
                .map(|field| matches!(field.kind, FieldKind::Exact(_)))
                .collect(),
            different: 0.0,
        };
        scale.set_different();
        scale
    }
}

#[cfg(test)]
mod tests {
    use univo_core::{
        Exact, FieldPath, FieldWeights, LEVELS, Map, PreparedRecord, RecordId, RepeatedTexts,
        Schema, Text, TextMode, Value, prepare, prepare_repeated,
    };

    use super::*;

    fn path(dotted: &str) -> FieldPath {
        FieldPath::parse(dotted).unwrap()
    }

    /// A name, a code and a contact object. Most contacts are the same
    /// `{"city": "lyon"}`; one record in four adds a phone of its own, and
    /// names come in pairs, so that a common object and a rarer one that
    /// agrees with it on every shared key meet in many pairs.
    fn index(records: i64) -> SearchIndex {
        let schema = Schema::builder()
            .id_field(path("id"))
            .text(path("name"), Text::default())
            .exact(path("code"), Exact::default())
            .exact(path("contact"), Exact::default())
            .build()
            .unwrap();
        let prepared = (0..records)
            .map(|id| {
                let mut contact = vec![("city".to_owned(), Value::Str("lyon".into()))];
                if id % 4 == 0 {
                    contact.push(("phone".to_owned(), Value::Int(id)));
                }
                let entries = vec![
                    ("id".to_owned(), Value::Int(id)),
                    ("name".to_owned(), Value::Str(format!("person {}", id / 2))),
                    (
                        "code".to_owned(),
                        Value::Str(["a", "b", "c"][usize::try_from(id % 3).unwrap()].into()),
                    ),
                    ("contact".to_owned(), Value::Map(Map::new(contact).unwrap())),
                ];
                prepare(&schema, &Value::Map(Map::new(entries).unwrap())).unwrap()
            })
            .collect();
        let mut index = SearchIndex::new(schema, 10_000, None).unwrap();
        index.add(prepared).unwrap();
        index
    }

    #[test]
    fn a_pair_weighs_the_same_whichever_record_comes_first() {
        let index = index(240);
        let queries: Vec<usize> = index.store().active_slots().collect();
        let (weights, _) = index.fit_weights(&queries, false).unwrap();
        let scale = index.scale(weights);
        let (mut objects, mut equal) = (0, 0);
        for left in 0..240 {
            for right in left + 1..240 {
                let forward = scale.bits(&index, left, right).unwrap();
                let backward = scale.bits(&index, right, left).unwrap();
                assert_eq!(forward, backward, "{left} {right}");
                // The contact is the third field: shared keys that agree
                // make two different objects close, never equal.
                let same = is_object(&index, 2, left)
                    && index.store().record(left).field(2).value_key()
                        == index.store().record(right).field(2).value_key();
                let found = level(&index, 2, left, right, 1.0);
                assert_eq!(found == Level::Equal, same);
                objects += usize::from(found == Level::Close);
                equal += usize::from(same);
            }
        }
        assert!(objects > 5_000 && equal > 5_000, "{objects} {equal}");
    }

    #[test]
    fn each_record_counts_the_active_ones_of_its_value() {
        let mut index = index(240);
        // The first record of a name and of a phone, then one in the middle.
        index.remove(&[0, 1, 100].map(RecordId::Int)).unwrap();
        let queries: Vec<usize> = index.store().active_slots().collect();
        let (weights, _) = index.fit_weights(&queries, false).unwrap();
        let scale = index.scale(weights);
        let records = index.store().records();
        for field in 0..3 {
            let key = |slot: usize| records[slot].fields()[field].value_key();
            for (slot, &count) in scale.counts[field].iter().enumerate() {
                let same = queries.iter().filter(|&&other| key(other) == key(slot));
                let expected = if index.store().is_active(slot) {
                    same.count()
                } else {
                    0
                };
                assert_eq!(count as usize, expected, "{field} {slot}");
            }
            assert_eq!(scale.valued[field] as usize, queries.len());
        }
        assert_eq!(scale.common(0, 0), None);
    }

    #[test]
    fn linked_sources_are_learned_from_across_them_only() {
        // One town for each source, but for one record in ten of the second:
        // equal towns are most pairs inside a source, a tenth across. Few
        // pairs, all counted, then more than are taken at random.
        let schema = Schema::builder()
            .text(path("name"), Text::default())
            .exact(path("town"), Exact::default())
            .build()
            .unwrap();
        for (first, second) in [(40, 200), (200, 40), (1_500, 1_000)] {
            let source = |count: usize, town: &str| -> Vec<PreparedRecord> {
                let record = |at: usize| {
                    let town = if at.is_multiple_of(10) { "lyon" } else { town };
                    let entries = vec![
                        ("name".to_owned(), Value::Str(format!("person {at}"))),
                        ("town".to_owned(), Value::Str(town.to_owned())),
                    ];
                    prepare(&schema, &Value::Map(Map::new(entries).unwrap())).unwrap()
                };
                (0..count).map(record).collect()
            };
            let mut index = SearchIndex::new(schema.clone(), 10_000, None).unwrap();
            index.add(source(first, "lyon")).unwrap();
            index.begin_second_source();
            index.add(source(second, "paris")).unwrap();
            let counts = index.chance(index.held()).unwrap()[1];
            #[allow(clippy::cast_precision_loss)]
            let equal = counts[0] as f64 / counts.iter().sum::<u64>() as f64;
            assert!((equal - 0.1).abs() < 0.01, "{first} {second}: {equal}");
            // The smaller source is learned from, the second one when equal.
            let from = index.learned_from();
            assert_eq!(from.len(), first.min(second));
            assert_eq!(from[0] >= first, second <= first);
        }
    }

    #[test]
    fn lists_compared_by_blocks_keep_the_pairs_of_acronyms() {
        // Institutes under their name, then under their acronym in another
        // town: a pair needs its acronym and its year, which 40 records
        // share, enough to compare them by blocks.
        let schema = Schema::builder()
            .text(path("name"), Text::default())
            .exact(path("town"), Exact::default())
            .exact(path("year"), Exact::default())
            .build()
            .unwrap();
        let letter = |at: i64| char::from(b'a' + u8::try_from(at % 26).unwrap());
        let prepared = (0..400i64)
            .map(|slot| {
                let institute = slot / 2;
                let first = [1, 3, 7, 11, 17].map(|step| letter(institute * step + institute / 26));
                let name: String = if slot % 2 == 0 {
                    first.map(|first| format!("{first}olum ")).concat()
                } else {
                    first.iter().collect()
                };
                let entries = vec![
                    ("name".to_owned(), Value::Str(name)),
                    ("town".to_owned(), Value::Int(slot % 7)),
                    ("year".to_owned(), Value::Int(institute % 10)),
                ];
                prepare(&schema, &Value::Map(Map::new(entries).unwrap())).unwrap()
            })
            .collect();
        let mut index = SearchIndex::new(schema, 1_000, None).unwrap();
        index.add(prepared).unwrap();
        let field = |bits: [f64; LEVELS]| FieldWeights {
            m: [0.5; LEVELS],
            u: [0.1; LEVELS],
            bits,
            labelled: 0.0,
        };
        let scale = index.scale(Weights {
            fields: vec![
                field([9.0, 8.0, 6.0, -1.0]),
                field([2.0, 2.0, 2.0, -1.0]),
                field([2.0, 2.0, 2.0, -1.0]),
            ],
            prior: -10.0,
        });
        let queries: Vec<usize> = index.store().active_slots().collect();
        let mut acronyms = 0;
        for needed in [0.5, 1.0, 2.0, 3.0, 5.0, 6.0] {
            let options = |every_lane| WeightedOptions {
                min_probability: scale.weights.probability(needed),
                limit: usize::MAX,
                max_entries: usize::MAX,
                every_lane,
            };
            let pairs = |kept: Kept| -> Vec<(usize, usize)> {
                assert_eq!(kept.total, kept.heap.len());
                let mut pairs: Vec<_> = kept.heap.iter().map(|p| (p.left, p.right)).collect();
                pairs.sort_unstable();
                pairs
            };
            let found = index
                .pairs_by_value(&scale, needed, options(false))
                .unwrap();
            let found = pairs(found.expect("read by value"));
            let every = index.pairs_by_search(&scale, needed, options(true), false, &queries);
            assert_eq!(found, pairs(every.unwrap()), "{needed}");
            acronyms += found
                .iter()
                .filter(|(left, right)| left ^ 1 == *right)
                .count();
        }
        assert!(acronyms > 500, "{acronyms}");
    }

    #[test]
    fn an_object_field_is_bounded_by_its_partial_levels_too() {
        let index = index(240);
        let field = |bits: [f64; LEVELS]| FieldWeights {
            m: [0.25; LEVELS],
            u: [0.25; LEVELS],
            bits,
            labelled: 0.0,
        };
        // Closeness weighs more than an equal common value, for the code
        // and for the contact alike; the name weighs nothing.
        let learned = [1.0, 9.0, 6.0, -2.0];
        let scale = index.scale(Weights {
            fields: vec![field([0.0; LEVELS]), field(learned), field(learned)],
            prior: -10.0,
        });
        // A code is equal or different; a contact can be close.
        let common = scale.common(2, 1).unwrap().1;
        assert!(scale.at_best(1, common, false) < 2.0);
        assert!((scale.at_best(2, common, true) - 9.0).abs() < 1e-12);
        let mut lanes = Vec::new();
        scale.lanes(&index, 1, 5.0, &mut lanes);
        assert!(
            lanes[1].is_infinite(),
            "an equal code cannot reach 5 bits: {lanes:?}"
        );
        assert!(lanes[2].is_finite(), "a close contact can: {lanes:?}");
        // With room for both, both are left out.
        scale.lanes(&index, 1, 20.0, &mut lanes);
        assert!(
            lanes[1].is_infinite() && lanes[2].is_infinite(),
            "{lanes:?}"
        );
    }

    #[test]
    fn learning_counts_the_pairs_of_one_combination() {
        // Every record equal to every other: each of the 1,000 sampled
        // records has 1,999 candidates, all of one combination of levels,
        // counted once.
        let schema = Schema::builder()
            .text(path("a"), Text::default())
            .text(path("b"), Text::default())
            .build()
            .unwrap();
        let entries = || {
            vec![
                ("a".to_owned(), Value::Str("same".into())),
                ("b".to_owned(), Value::Str("as ever".into())),
            ]
        };
        let prepared = (0..2000)
            .map(|_| prepare(&schema, &Value::Map(Map::new(entries()).unwrap())).unwrap())
            .collect();
        let mut index = SearchIndex::new(schema, 10_000, None).unwrap();
        index.add(prepared).unwrap();
        let queries: Vec<usize> = index.store().active_slots().collect();
        let (weights, fit) = index.fit_weights(&queries, false).unwrap();
        assert_eq!(fit.rows, 1000 * 1999, "{fit:?}");
        // One combination cannot be split in two classes, so the share is
        // whatever the first rounds left: most pairs match, and the odds are
        // in favour.
        assert!(weights.prior > 1.0, "{fit:?} {}", weights.prior);
    }

    /// 2,048 records of one city, stored as 1,024 pairs of duplicates next
    /// to each other, each pair with three codes of its own.
    fn neighbours() -> SearchIndex {
        let schema = Schema::builder()
            .text(path("city"), Text::default())
            .exact(path("a"), Exact::default())
            .exact(path("b"), Exact::default())
            .exact(path("c"), Exact::default())
            .build()
            .unwrap();
        let prepared = (0..2048i64)
            .map(|slot| {
                let mut entries = vec![("city".to_owned(), Value::Str("lyon".into()))];
                for (code, base) in [("a", 0), ("b", 10_000), ("c", 20_000)] {
                    entries.push((code.to_owned(), Value::Int(base + slot / 2)));
                }
                prepare(&schema, &Value::Map(Map::new(entries).unwrap())).unwrap()
            })
            .collect();
        let mut index = SearchIndex::new(schema, 10_000, None).unwrap();
        index.add(prepared).unwrap();
        index
    }

    #[test]
    fn duplicates_stored_next_to_each_other_are_learned_from() {
        // One record in two is a query, whose 2,047 candidates share its
        // city. Its duplicate is the one that shares anything else.
        let index = neighbours();
        let queries: Vec<usize> = index.store().active_slots().collect();
        let (weights, fit) = index.fit_weights(&queries, false).unwrap();
        // Every query meets its duplicate.
        #[allow(clippy::cast_precision_loss)]
        let agreeing = fit.share * fit.rows as f64;
        assert!((1000.0..=1024.0).contains(&agreeing), "{agreeing} {fit:?}");
        for codes in &weights.fields[1..] {
            assert!(codes.m[Level::Equal as usize] > 0.99, "{codes:?}");
            assert!(codes.bits[Level::Different as usize] < -5.0, "{codes:?}");
        }

        let report = index
            .find_weighted(
                WeightedOptions {
                    min_probability: 0.9,
                    limit: usize::MAX,
                    max_entries: usize::MAX,
                    every_lane: false,
                },
                false,
                usize::MAX,
                usize::MAX,
            )
            .unwrap();
        assert_eq!(report.total_matches, 1024);
        assert!(
            report
                .matches
                .iter()
                .all(|found| found.left % 2 == 0 && found.right == found.left + 1)
        );
        // One pair in 2,047.
        assert!(
            (-11.5..=-10.5).contains(&report.weights.prior),
            "{}",
            report.weights.prior
        );
    }

    #[test]
    fn the_sample_is_the_same_in_exhaustive_mode() {
        // Without lanes, every record of the partition is a candidate: the
        // same draw, so the same duplicates are met.
        let index = neighbours();
        let queries: Vec<usize> = index.store().active_slots().collect();
        let lanes = index.fit_weights(&queries, false).unwrap();
        let exhaustive = index.fit_weights(&queries, true).unwrap();
        assert_eq!(lanes, exhaustive);
    }

    /// Names of few words in two countries, some missing, some the acronym of
    /// others, with a city and a code; in one country unless `countries`, and
    /// with shared texts if `shared`. Texts are compared by `mode`.
    fn named_records(
        countries: bool,
        shared: bool,
        mode: TextMode,
    ) -> (Schema, Vec<PreparedRecord>) {
        let text = Text {
            mode,
            ..Text::default()
        };
        let mut schema = Schema::builder();
        if countries {
            schema = schema.partition_by(path("country"));
        }
        let schema = schema
            .text(path("name"), text)
            .text(path("city"), text)
            .exact(path("code"), Exact::default())
            .build()
            .unwrap();
        let words = [
            "acme", "acne", "global", "bank", "of", "paris", "united", "nations",
        ];
        let repeated = RepeatedTexts::new(&schema);
        let mut draws = Draws::new(5);
        let records: Vec<_> = (0..3_000)
            .map(|row| {
                let count = 1 + draws.below(6);
                let name: Vec<&str> = (0..count).map(|_| words[draws.below(8)]).collect();
                // Some names are the acronym of others, and some are missing.
                let name = match draws.below(8) {
                    0 => Value::Null,
                    2 => Value::Str("bank acme global paris united".into()),
                    3 => Value::Str("bagpu".into()),
                    1 => Value::Str(name.iter().map(|word| &word[..1]).collect()),
                    _ => Value::Str(name.join(" ")),
                };
                let value = Map::new(vec![
                    ("country".into(), Value::Int(i64::from(row % 7 == 0))),
                    ("name".into(), name),
                    (
                        "city".into(),
                        Value::Str(words[draws.below(8)].repeat(1 + row % 3)),
                    ),
                    (
                        "code".into(),
                        Value::Int(i64::try_from(draws.below(9)).unwrap()),
                    ),
                ]);
                let value = Value::Map(value.unwrap());
                if shared {
                    prepare_repeated(&schema, &value, &repeated).unwrap()
                } else {
                    prepare(&schema, &value).unwrap()
                }
            })
            .collect();
        (schema, records)
    }

    /// The lists of the sampled records alone, cut after what a search reads,
    /// give what every list gives.
    #[test]
    fn learning_reads_the_same_from_fewer_lists() {
        reads_the_same_from_fewer_lists(named_records(true, false, TextMode::Hybrid), 0);
    }

    #[test]
    fn learning_reads_the_same_from_texts_that_records_share() {
        for countries in [false, true] {
            reads_the_same_from_fewer_lists(named_records(countries, true, TextMode::Hybrid), 2);
        }
    }

    fn reads_the_same_from_fewer_lists(
        (schema, records): (Schema, Vec<PreparedRecord>),
        shared: usize,
    ) {
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(4)
            .build()
            .unwrap();
        let mut full = SearchIndex::new(schema.clone(), 3_000, None).unwrap();
        full.add(records.clone()).unwrap();
        let mut deferred = SearchIndex::new(schema, 3_000, None).unwrap().for_reports();
        pool.install(|| deferred.add(records)).unwrap();
        let sharing = deferred.lexical.iter().filter(|lane| {
            let texts = lane.shared().map(|(texts, _)| texts);
            texts.is_some_and(|texts| texts <= 1_500)
        });
        assert_eq!(sharing.count(), shared);

        let sample: Vec<usize> = (0..3_000).step_by(37).collect();
        for entries in [0, 1, 50, 700, usize::MAX] {
            let lists = |index: &SearchIndex| -> Vec<_> {
                let lexical = index.lexical.iter();
                lexical
                    .map(|lane| lane.lists_for(index.store(), &sample, entries))
                    .collect()
            };
            assert!(lists(&full).iter().all(Option::is_none));
            for lists in [lists(&deferred), pool.install(|| lists(&deferred))] {
                assert!(lists.iter().all(Option::is_some));
                for &slot in &sample {
                    let query = full.store().record(slot);
                    for (position, lists) in lists.iter().enumerate() {
                        let expected = full.lexical[position]
                            .search_from(full.store(), query, 0.7, entries, 0)
                            .unwrap();
                        let found = deferred.lexical[position]
                            .search_lists(
                                lists.as_ref().unwrap(),
                                deferred.store(),
                                query,
                                0.7,
                                entries,
                                0,
                            )
                            .unwrap();
                        assert_eq!(found, expected, "{slot} {entries}");
                    }
                    let expected = full.proposed(slot, 0.7, entries, false, &[], &[]).unwrap();
                    let found = deferred
                        .proposed(slot, 0.7, entries, false, &lists, &[])
                        .unwrap();
                    assert_eq!(found, expected, "{slot} {entries}");
                }
            }
        }
    }

    /// Levels told by the bounds are those of whole comparisons.
    #[test]
    fn levels_are_those_of_the_similarities() {
        // Few of these names are partly alike by their edits.
        for (mode, least) in [(TextMode::Hybrid, 50), (TextMode::Edit, 5)] {
            for shared in [false, true] {
                let records = named_records(!shared, shared, mode);
                levels_are_those_of_the_similarities_of(records, shared, least);
            }
        }
    }

    fn levels_are_those_of_the_similarities_of(
        (schema, records): (Schema, Vec<PreparedRecord>),
        shared: bool,
        least: usize,
    ) {
        let mut full = SearchIndex::new(schema, 3_000, None).unwrap();
        full.add(records).unwrap();
        let lexical = full.lexical_positions();
        for lane in &full.lexical {
            assert_eq!(lane.shared().is_some(), shared);
        }
        let mut seen = [0usize; 5];
        // What one record leaves behind must not reach the next.
        let mut levels = Levels::default();
        for left in (0..3_000).step_by(37) {
            let others: Vec<usize> = (0..3_000).rev().collect();
            full.level_codes(left, &others, &lexical, full.held(), &mut levels)
                .unwrap();
            for (&right, row) in others.iter().zip(levels.rows.as_chunks::<3>().0) {
                let mut expected = [0u8; 3];
                full.similarities(left, right, &mut |field, similarity| {
                    let level = similarity.map(|found| level(&full, field, left, right, found));
                    expected[field] = Level::code(level);
                })
                .unwrap();
                assert_eq!(*row, expected, "{left} {right}");
                seen[row[0] as usize] += 1;
            }
        }
        assert!(seen.iter().all(|&count| count > least), "{seen:?}");
    }
}
