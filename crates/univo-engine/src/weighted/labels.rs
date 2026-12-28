//! Pairs labelled by a person: what they correct in the learned weights, and
//! which pairs to ask about next.
//!
//! Labels correct the weights ([`univo_core::Weights::correct`]), they do not
//! decide: a pair labelled as two entities may still be returned when its
//! fields say one. The pairs to ask about are those the weights are least
//! certain of, among the candidates they were learned from, so the cost does
//! not grow with the pairs of the index. See `docs/design/labels.md`.

use std::collections::{BTreeMap, HashMap};

use univo_core::{Error, Fit, Level, RecordId, Result};

use super::{Levels, Ranked, Scale, WeightedReport};
use crate::SearchIndex;
use crate::order::{pair_rank, rank, sort_by_numbers};

/// Two records and whether they are one entity: by ID, or without an ID
/// field, by their position in their source.
pub type Label = (RecordId, RecordId, bool);

/// How the labels given to an index can be used.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LabelsUse {
    /// Labels whose records are absent, of different partitions or vetoed.
    pub left_out: usize,
    /// Pairs labelled as one entity.
    pub same: usize,
    /// Pairs labelled as two entities.
    pub different: usize,
}

/// The labels an index can learn from, in the order of their slots, the lower
/// one first.
#[derive(Debug, Default)]
pub(crate) struct Labels(Vec<((usize, usize), bool)>);

/// The probability below which a pair labelled as one entity is a surprise.
const UNLIKELY: f64 = 0.001;

/// A pair to ask about, and how far it is from an even chance, in natural
/// units.
#[derive(Debug, Clone, Copy)]
struct Question {
    certainty: f64,
    weight: f64,
    pair: (usize, usize),
}

impl Question {
    /// The least certain first, then by pair.
    fn rank(&self) -> (u64, u64) {
        (rank(self.certainty), pair_rank(self.pair))
    }
}

/// The least certain questions of one combination of levels, at most `limit`
/// once settled.
#[derive(Debug, Default)]
struct Kept {
    questions: Vec<Question>,
    /// Once `limit` of them were settled: the last one, which a new question
    /// must come before.
    last: Option<Question>,
}

impl Kept {
    /// Sorting only once in `limit` additions keeps a large limit fast.
    fn add(&mut self, question: Question, limit: usize) {
        if self.last.is_some_and(|last| last.rank() <= question.rank()) {
            return;
        }
        self.questions.push(question);
        if self.questions.len() >= limit.saturating_mul(2) {
            self.settle(limit);
        }
    }

    fn settle(&mut self, limit: usize) {
        sort_by_numbers(&mut self.questions, Question::rank);
        // The search of either record proposes the pair.
        self.questions.dedup_by_key(|question| question.pair);
        self.questions.truncate(limit);
        if self.questions.len() == limit {
            self.last = self.questions.last().copied();
        }
    }
}

impl SearchIndex {
    /// Sets the labels that reports by learned weights take into account, and
    /// returns how they can be used. For two linked sources, a label names
    /// a record of the first one, then a record of the second one. Slots are
    /// looked up now: call this once every record is added.
    ///
    /// # Errors
    ///
    /// Refuses a pair of a record with itself, and two labels that
    /// contradict each other.
    pub fn set_labels(&mut self, labels: &[Label]) -> Result<LabelsUse> {
        self.labels = Labels::default();
        if labels.is_empty() {
            return Ok(LabelsUse::default());
        }
        let store = self.store();
        let second = store.second();
        // The slot of each record named, by source, then by ID.
        let of_right = usize::from(second.is_some());
        let mut slots = [HashMap::new(), HashMap::new()];
        for (left, right, _) in labels {
            slots[0].insert(left.clone(), None);
            slots[of_right].insert(right.clone(), None);
        }
        for slot in store.active_slots() {
            let source = usize::from(second.is_some_and(|second| slot >= second));
            let position = RecordId::Int(i64::try_from(self.position(slot)).unwrap_or(i64::MAX));
            let id = store.record(slot).id().unwrap_or(&position);
            if let Some(found) = slots[source].get_mut(id) {
                *found = Some(slot);
            }
        }
        // Each answer, and the position of the first label that gives it.
        let mut found = BTreeMap::new();
        let mut used = LabelsUse::default();
        for (position, (left, right, same)) in labels.iter().enumerate() {
            if second.is_none() && left == right {
                return Err(Error::invalid_option("labels", "pairs of two records"));
            }
            let (left, right) = (slots[0][left], slots[of_right][right]);
            let Some((left, right)) = left.zip(right) else {
                used.left_out += 1;
                continue;
            };
            let pair = (left.min(right), left.max(right));
            let compared = self.compare_pair(pair.0, pair.1)?;
            if compared.is_none_or(|compared| compared.vetoed) {
                used.left_out += 1;
                continue;
            }
            if let Some(&(answer, first)) = found.get(&pair) {
                if answer != *same {
                    let expected = format!(
                        "one answer for each pair: those at positions {first} and {position} \
                         contradict each other"
                    );
                    return Err(Error::invalid_option("labels", &expected));
                }
                continue;
            }
            found.insert(pair, (*same, position));
            if *same {
                used.same += 1;
            } else {
                used.different += 1;
            }
        }
        let answers = found.into_iter().map(|(pair, (same, _))| (pair, same));
        self.labels = Labels(answers.collect());
        Ok(used)
    }

    /// Corrects the weights of `scale` by the labels, and counts in `fit`
    /// those the weights contradicted: many of them say that the labels are
    /// of other records.
    pub(super) fn apply_labels(&self, scale: &mut Scale, fit: &mut Fit) -> Result<()> {
        let labels = &self.labels.0;
        if labels.is_empty() {
            return Ok(());
        }
        let lexical = self.lexical_positions();
        let (mut rows, mut levels) = (Vec::new(), Levels::default());
        let mut bits = Vec::with_capacity(labels.len());
        for &(left, right) in labels.iter().map(|(pair, _)| pair) {
            self.level_codes(left, &[right], &lexical, self.held(), &mut levels)?;
            bits.push(scale.row_weight(left, &levels.rows));
            rows.extend_from_slice(&levels.rows);
        }
        let same: Vec<bool> = labels.iter().map(|&(_, same)| same).collect();
        fit.unlikely = bits
            .iter()
            .zip(&same)
            .filter(|&(&bits, &same)| same && scale.weights.probability(bits) < UNLIKELY)
            .count();
        scale.weights.correct(&rows, &bits, &same);
        scale.set_different();
        Ok(())
    }

    /// The `limit` pairs whose labels would teach the most, the most useful
    /// first, by weights learned from the index and its labels.
    ///
    /// A pair teaches more when its probability is close to one half, and
    /// less after another one that agrees on the same fields.
    ///
    /// # Errors
    ///
    /// The scan budget error of `find`, and search errors.
    pub fn suggest(&self, limit: usize, max_semantic_comparisons: usize) -> Result<WeightedReport> {
        self.check_scan(false, 0, max_semantic_comparisons)?;
        let (weights, mut fit) = self.fit_weights(&self.learned_from(), false)?;
        let mut scale = self.scale(weights);
        self.apply_labels(&mut scale, &mut fit)?;

        let learning = self.learning(&self.learned_from(), false, self.held());
        let fields = self.schema().fields().len();
        let per_combination = crate::fold_queries(
            learning.sample.clone(),
            || (HashMap::<Box<[u8]>, Kept>::new(), Levels::default()),
            |(mut questions, mut levels), left| {
                let others = self.learned_candidates(&learning, left, &mut levels)?;
                for (&right, row) in others.iter().zip(levels.rows.chunks_exact(fields)) {
                    let pair = (left.min(right), left.max(right));
                    let labels = &self.labels.0;
                    if labels.binary_search_by_key(&pair, |label| label.0).is_ok() {
                        continue;
                    }
                    let weight = scale.row_weight(left, row);
                    let question = Question {
                        certainty: (weight + scale.weights.prior).abs() * std::f64::consts::LN_2,
                        weight,
                        pair,
                    };
                    if let Some(kept) = questions.get_mut(row) {
                        kept.add(question, limit);
                    } else {
                        let kept = questions.entry(row.into()).or_default();
                        kept.add(question, limit);
                    }
                }
                Ok((questions, levels))
            },
            |(mut questions, levels), (others, _)| {
                for (row, others) in others {
                    let kept = questions.entry(row).or_default();
                    for question in others.questions {
                        kept.add(question, limit);
                    }
                }
                (questions, levels)
            },
        )?
        .0;
        let mut chosen: Vec<Question> = Vec::new();
        for mut kept in per_combination.into_values() {
            kept.settle(limit);
            #[allow(clippy::cast_precision_loss)] // Below `limit`.
            let later = kept
                .questions
                .into_iter()
                .enumerate()
                .map(|(rank, question)| Question {
                    certainty: question.certainty + rank as f64,
                    ..question
                });
            chosen.extend(later);
        }
        sort_by_numbers(&mut chosen, Question::rank);
        chosen.truncate(limit);
        let ranked: Vec<Ranked> = chosen
            .iter()
            .map(|question| {
                let (left, right) = question.pair;
                Ok(Ranked {
                    weight: question.weight,
                    left,
                    right,
                    score: self.pair_score(left, right)?.unwrap_or(0.0),
                })
            })
            .collect::<Result<_>>()?;
        Ok(WeightedReport {
            total_matches: ranked.len(),
            matches: self.explained(&ranked, &scale)?,
            candidates: fit.rows,
            candidate_truncated: false,
            approximate: false,
            unlike_left_out: false,
            weights: scale.weights,
            fit,
        })
    }
}

impl Scale {
    /// The bits of a pair given by the codes of its levels, `left` being one
    /// of its records.
    fn row_weight(&self, left: usize, row: &[u8]) -> f64 {
        let levels = row.iter().enumerate();
        levels
            .filter_map(|(field, &code)| {
                let level = Level::from_code(code)?;
                let share = (level == Level::Equal)
                    .then(|| self.common(field, left))
                    .flatten()
                    .map(|(_, share)| share);
                Some(self.weights.fields[field].weight(level, share))
            })
            .sum()
    }
}
