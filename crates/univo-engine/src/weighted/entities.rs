//! Groups of records proposed as entities, from the pairs of a report by
//! learned weights.
//!
//! Two records of one entity often share too little to match: one has no
//! birth date, the other no postcode, and a third links them. Asking every
//! pair of a group to qualify, as [`crate::groups`] does by score, breaks
//! such entities; closing the pairs transitively lets one wrong pair join
//! two of them, then a third. The rule is between the two: pairs are taken
//! heaviest first, and one joins the groups of its records only when
//!
//! - the probabilities of all the pairs across the two groups are
//!   [`COHESION`] or more on average, those below the minimum included, or
//!   the minimum itself when it is lower;
//! - none of these pairs is vetoed;
//! - the group stays within its size limit.
//!
//! The order is that of the report, so the result is deterministic.

use std::collections::HashMap;

use rustc_hash::FxBuildHasher;
use univo_core::{Error, Fit, Result, Weights};

use super::{Scale, WeightedOptions};
use crate::{Group, GroupOptions, GroupReport, SearchIndex};

/// Lowest mean probability of the pairs across two groups that a pair joins.
/// Chosen on validation data: see `docs/design/groups.md`.
const COHESION: f64 = 0.2;

/// What a report of entities learned, beside its groups.
#[derive(Debug, Clone, PartialEq)]
pub struct Learned {
    pub weights: Weights,
    pub fit: Fit,
    /// As in [`super::WeightedReport`].
    pub unlike_left_out: bool,
}

/// A group under construction, and the sum of the probabilities of its pairs.
/// Once joined to another it keeps its place in the group made of both: its
/// members are then a run of theirs.
struct Building {
    /// Empty once joined.
    members: Vec<usize>,
    size: usize,
    /// The two groups it was made of, in the order of its members.
    parts: Option<(usize, usize)>,
    /// Whether it, or one it was made of, was refused to another group.
    refused: bool,
    probabilities: f64,
    min_score: f32,
}

impl Building {
    fn alone(slot: usize) -> Self {
        Self {
            members: vec![slot],
            size: 1,
            parts: None,
            refused: false,
            probabilities: 0.0,
            min_score: 1.0,
        }
    }
}

/// The pairs across two groups.
#[derive(Debug, Clone, Copy)]
struct Across {
    probabilities: f64,
    /// The lowest score among those that have one, at most 1.
    min_score: f32,
}

/// Groups by number, and what was read across those refused to each other;
/// `None` for a veto. Two groups are compared again when one has grown: only
/// the pairs never read are, so that each pair of records is read once.
#[derive(Default)]
struct Buildings {
    groups: Vec<Building>,
    across: HashMap<(usize, usize), Option<Across>, FxBuildHasher>,
}

impl Buildings {
    fn add(&mut self, group: Building) -> usize {
        self.groups.push(group);
        self.groups.len() - 1
    }

    /// Joins two groups, and gives the number of the group they make.
    fn join(&mut self, left: usize, right: usize, across: Across) -> usize {
        let mut members = std::mem::take(&mut self.groups[left].members);
        members.append(&mut self.groups[right].members);
        let (first, second) = (&self.groups[left], &self.groups[right]);
        let joined = Building {
            size: members.len(),
            members,
            parts: Some((left, right)),
            refused: first.refused || second.refused,
            probabilities: first.probabilities + second.probabilities + across.probabilities,
            min_score: first.min_score.min(second.min_score).min(across.min_score),
        };
        self.add(joined)
    }

    /// Remembers what is across two groups that stay apart.
    fn refuse(&mut self, left: usize, right: usize, across: Option<Across>) {
        self.across.insert(ordered(left, right), across);
        self.groups[left].refused = true;
        self.groups[right].refused = true;
    }

    /// What is across two groups given with their members; `None` when
    /// `read`, which gives it for one pair of records, meets a veto.
    ///
    /// The younger group is taken apart first: when two groups were refused
    /// to each other neither of their parents existed, so this comes to them.
    /// A group may be as deep as it is large: no recursion.
    fn read(
        &mut self,
        left: (usize, &[usize]),
        right: (usize, &[usize]),
        read: &mut dyn FnMut(usize, usize) -> Result<Option<Across>>,
    ) -> Result<Option<Across>> {
        let mut total = Across {
            probabilities: 0.0,
            min_score: 1.0,
        };
        let mut add = |across: Across| {
            total.probabilities += across.probabilities;
            total.min_score = total.min_score.min(across.min_score);
        };
        let mut left_to_read = vec![(left, right)];
        while let Some((left, right)) = left_to_read.pop() {
            let mut parts = None;
            if self.groups[left.0].refused && self.groups[right.0].refused {
                // Taken out: the caller remembers groups that hold both.
                match self.across.remove(&ordered(left.0, right.0)) {
                    Some(Some(known)) => {
                        add(known);
                        continue;
                    }
                    Some(None) => return Ok(None),
                    None => {}
                }
                let (young, old) = if left.0 > right.0 {
                    (left, right)
                } else {
                    (right, left)
                };
                let split = |group: (usize, _)| self.groups[group.0].parts;
                parts = split(young)
                    .map(|parts| (parts, young.1, old))
                    .or_else(|| split(old).map(|parts| (parts, old.1, young)));
            }
            if let Some(((first, second), members, other)) = parts {
                let (firsts, seconds) = members.split_at(self.groups[first].size);
                left_to_read.push(((second, seconds), other));
                left_to_read.push(((first, firsts), other));
                continue;
            }
            for &a in left.1 {
                for &b in right.1 {
                    let Some(across) = read(a, b)? else {
                        return Ok(None);
                    };
                    add(across);
                }
            }
        }
        Ok(Some(total))
    }
}

fn ordered(left: usize, right: usize) -> (usize, usize) {
    (left.min(right), left.max(right))
}

impl SearchIndex {
    /// Exact groups of the active records, and groups proposed as entities
    /// from the pairs of at least `min_probability`. `options.min_score` is
    /// not used.
    ///
    /// # Errors
    ///
    /// Those of [`Self::find_weighted`], and `limit.group_pairs` when more
    /// than `max_pairs` pairs reach the minimum.
    pub fn entities(
        &self,
        min_probability: f64,
        options: GroupOptions,
    ) -> Result<(GroupReport, Learned)> {
        let (kept, scale, learned) = self.weigh(
            WeightedOptions {
                min_probability,
                limit: options.max_pairs,
                max_entries: options.max_entries,
                every_lane: false,
            },
            options.exhaustive,
            options.max_exhaustive_pairs,
            options.max_semantic_comparisons,
        )?;
        if kept.total > options.max_pairs {
            return Err(Error::group_pair_limit(kept.total, options.max_pairs));
        }
        let mut report = GroupReport {
            exact: self.exact_groups(1.0)?.groups,
            qualifying_pairs: kept.total,
            candidates: kept.scored,
            truncated: kept.truncated,
            approximate: kept.approximate,
            ..GroupReport::default()
        };

        // A pair that is enough for the caller is enough to join two records.
        let cohesion = COHESION.min(min_probability);
        let ranked = kept.heap.into_sorted_vec();
        let mut groups = Buildings::default();
        let mut group_of: HashMap<usize, usize> = HashMap::new();
        for pair in &ranked {
            let [left, right] = [pair.left, pair.right].map(|slot| {
                *group_of
                    .entry(slot)
                    .or_insert_with(|| groups.add(Building::alone(slot)))
            });
            let size = groups.groups[left].size + groups.groups[right].size;
            // A group that is refused may be accepted once grown.
            if left == right
                || size > options.max_group_size
                || groups.across.contains_key(&ordered(left, right))
            {
                continue;
            }
            let across = if size == 2 {
                Some(Across {
                    probabilities: scale.weights.probability(pair.weight),
                    min_score: pair.score,
                })
            } else {
                let [lefts, rights] =
                    [left, right].map(|group| std::mem::take(&mut groups.groups[group].members));
                let read = &mut |a, b| self.across(&scale, a, b);
                let across = groups.read((left, &lefts), (right, &rights), read)?;
                groups.groups[left].members = lefts;
                groups.groups[right].members = rights;
                across
            };
            #[allow(clippy::cast_precision_loss)]
            let least = cohesion * (groups.groups[left].size * groups.groups[right].size) as f64;
            let Some(across) = across.filter(|across| size == 2 || across.probabilities >= least)
            else {
                groups.refuse(left, right, across);
                continue;
            };
            let joined = groups.join(left, right, across);
            for &slot in &groups.groups[joined].members {
                group_of.insert(slot, joined);
            }
        }

        report.split_pairs = ranked
            .iter()
            .filter(|pair| group_of[&pair.left] != group_of[&pair.right])
            .count();
        report.groups = groups
            .groups
            .into_iter()
            .filter(|group| group.members.len() > 1)
            .map(|mut group| {
                group.members.sort_unstable();
                let size = group.members.len();
                #[allow(clippy::cast_precision_loss)]
                let pairs = (size * (size - 1) / 2) as f64;
                Group {
                    members: group.members,
                    min_score: group.min_score,
                    probability: Some(group.probabilities / pairs),
                }
            })
            .collect();
        report.groups.sort_unstable_by_key(|group| group.members[0]);
        Ok((report, learned))
    }

    /// What the pair of records at `a` and `b` adds across their groups, or
    /// `None` when it is vetoed.
    fn across(&self, scale: &Scale, a: usize, b: usize) -> Result<Option<Across>> {
        let (a, b) = ordered(a, b);
        let Some(comparison) = self.compare_pair(a, b)?.filter(|pair| !pair.vetoed) else {
            return Ok(None);
        };
        let mut weight = 0.0;
        for (field, compared) in comparison.fields.iter().enumerate() {
            if let Some(similarity) = compared.similarity {
                weight += scale.field_bits(self, field, (a, b), similarity);
            }
        }
        Ok(Some(Across {
            probabilities: scale.weights.probability(weight),
            min_score: comparison.score.unwrap_or(1.0).min(1.0),
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Groups joined and refused at random: what is read across two of them
    /// is what reading every pair gives, and no pair is read twice.
    #[test]
    fn each_pair_is_read_once_however_the_groups_grow() {
        let mut state = 11usize;
        let mut next = |bound: usize| {
            state = state.wrapping_mul(0x5851_F42D_4C95_7F2D).wrapping_add(1);
            (state >> 33) % bound
        };
        let value = |a: usize, b: usize| {
            let (a, b) = ordered(a, b);
            // Whole numbers: sums do not depend on their order.
            let (probability, score) = ((a * 7 + b * 13) % 5, (a + b) % 9);
            #[allow(clippy::cast_precision_loss)]
            (!(a * 31 + b * 17).is_multiple_of(997)).then_some(Across {
                probabilities: probability as f64,
                min_score: score as f32 / 9.0,
            })
        };
        let (mut kept, mut vetoed, mut grown) = (0, 0, 0);
        for _ in 0..40 {
            let mut buildings = Buildings::default();
            let mut alive: Vec<usize> = (0..60)
                .map(|slot| buildings.add(Building::alone(slot)))
                .collect();
            let mut met = std::collections::HashSet::new();
            for _ in 0..600 {
                let (a, b) = (next(alive.len()), next(alive.len()));
                let (left, right) = (alive[a], alive[b]);
                if a == b || buildings.across.contains_key(&ordered(left, right)) {
                    continue;
                }
                let members = |group: usize| buildings.groups[group].members.clone();
                let (lefts, rights) = (members(left), members(right));
                let mut expected = Some((0.0, 1.0f32));
                for (&a, &b) in lefts
                    .iter()
                    .flat_map(|a| rights.iter().map(move |b| (a, b)))
                {
                    expected = expected.zip(value(a, b)).map(|((sum, least), across)| {
                        (sum + across.probabilities, least.min(across.min_score))
                    });
                }
                let found = buildings
                    .read((left, &lefts), (right, &rights), &mut |a, b| {
                        assert!(met.insert(ordered(a, b)), "{a} and {b} read twice");
                        Ok(value(a, b))
                    })
                    .unwrap();
                assert_eq!(
                    found.map(|across| (across.probabilities, across.min_score)),
                    expected
                );
                match found {
                    Some(across) if next(4) == 0 && alive.len() > 2 => {
                        grown += 1;
                        let joined = buildings.join(left, right, across);
                        alive.retain(|&group| group != left && group != right);
                        alive.push(joined);
                    }
                    _ => {
                        kept += usize::from(found.is_some());
                        vetoed += usize::from(found.is_none());
                        buildings.refuse(left, right, found);
                    }
                }
            }
        }
        assert!(
            kept > 1_000 && vetoed > 100 && grown > 500,
            "{kept} {vetoed} {grown}"
        );
    }
}
