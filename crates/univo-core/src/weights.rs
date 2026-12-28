//! Weights learned from the records themselves, without labels: how much
//! each field's similarity says about two records being one entity.
//!
//! This is the model of probabilistic record linkage (Fellegi and Sunter,
//! 1969). A field similarity is read as one of four [`Level`]s. For each
//! field and level, `m` is how often the level occurs between two records of
//! one entity, and `u` how often it occurs between two records of different
//! entities. A level then weighs `log2(m / u)` bits: positive when it is
//! more common inside an entity than by chance, negative otherwise. The
//! weight of a pair is the sum over its fields, a missing value adding
//! nothing, and with the prior it gives a probability.
//!
//! - **u** is counted over pairs of records taken at random, nearly all of
//!   different entities ([`FieldWeights::chance`]).
//! - **Equal values** use the frequency of the value in place of `u`, when
//!   the caller gives it: sharing a rare value weighs more than sharing a
//!   common one.
//! - **m** comes from candidate pairs, split in two classes by expectation
//!   maximisation ([`Weights::fit`]): the class that agrees gives `m`. The
//!   other class is discarded, because candidates were selected for
//!   agreeing and do not describe unrelated records.
//! - When that class agrees on hardly more than one field, the two classes
//!   told a common value, such as one of few cities, from the rest. The
//!   candidates are then split again beside every pair they were drawn from,
//!   the class that differs being held at `u`.
//!
//! Fields are assumed independent given the class, as in the original
//! model: two fields that always agree together are counted twice.

/// Levels of a field similarity.
pub const LEVELS: usize = 4;

/// Similarity from which two values are [`Level::Equal`]: 1 up to rounding.
const EQUAL: f32 = 0.9999;
/// Similarity from which two values are [`Level::Close`].
pub const CLOSE_SIMILARITY: f32 = 0.88;
/// Similarity from which two values are [`Level::Partial`]: below it, a
/// field counts as different.
pub const PARTIAL_SIMILARITY: f32 = 0.7;

/// Lowest probability of a level: a level never seen is not impossible.
const FLOOR: f64 = 1e-4;
/// Observations below which a level borrows the weight of the next one.
const SUPPORT: f64 = 5.0;
/// Rounds of expectation maximisation at most.
const ROUNDS: usize = 500;
/// Share of the candidates in the class that agrees, before the first round.
///
/// Among many records, a common value proposes thousands of unrelated pairs
/// for each pair of one entity. Were the class sought large at first, the
/// pairs that share a city would fill it, and the rounds would settle on
/// telling one common value from another. Starting rare, it holds only the
/// pairs that agree on more, and grows from there when they are many.
const RARE: f64 = 0.001;
/// The same when nothing tells two classes apart, with one field or one
/// combination of levels: the rounds then hardly move from where they start.
const UNKNOWN: f64 = 0.3;
/// Fields on which the pairs of one entity agree at least, on average, for
/// the two classes to be those sought. A pair that agrees on one field only
/// is what any shared value gives.
const AGREED: f64 = 1.25;
/// Largest change of a parameter at which the rounds stop.
const CONVERGED: f64 = 1e-6;

/// How far labels are expected to correct the weight of a level, in natural
/// units: about a bit and a half. Chosen on validation data, as the next one: see
/// `docs/design/labels.md`.
const LEVEL_SPREAD: f64 = 1.0;
/// The same for the prior: about three bits.
const PRIOR_SPREAD: f64 = 2.0;
/// Rounds to find the corrections, at most.
const CORRECTION_ROUNDS: usize = 5_000;

/// How alike the two values of a field are: the same value, or a
/// similarity of at least [`CLOSE_SIMILARITY`], of at least
/// [`PARTIAL_SIMILARITY`], or less.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Level {
    Equal = 0,
    Close = 1,
    Partial = 2,
    Different = 3,
}

impl Level {
    pub const ALL: [Self; LEVELS] = [Self::Equal, Self::Close, Self::Partial, Self::Different];

    /// The level of a field similarity in `[0, 1]`. Two values are equal
    /// only when they are the same value, which `same` says and is asked
    /// only at a similarity of 1: two objects whose shared keys agree, or
    /// two texts a model cannot tell apart, are close, not equal. The level
    /// then does not depend on which record comes first, and the frequency
    /// of an equal value is that of both.
    pub fn of(similarity: f32, same: impl FnOnce() -> bool) -> Self {
        if similarity >= EQUAL && same() {
            Self::Equal
        } else if similarity >= CLOSE_SIMILARITY {
            Self::Close
        } else if similarity >= PARTIAL_SIMILARITY {
            Self::Partial
        } else {
            Self::Different
        }
    }

    /// The level as stored in a row of [`Weights::fit`]: 1 to 4, 0 being a
    /// field without evidence.
    pub fn code(level: Option<Self>) -> u8 {
        level.map_or(0, |level| level as u8 + 1)
    }

    /// The level of a code of [`Self::code`].
    pub fn from_code(code: u8) -> Option<Self> {
        Self::ALL.get(usize::from(code).checked_sub(1)?).copied()
    }

    pub fn name(self) -> &'static str {
        ["equal", "close", "partial", "different"][self as usize]
    }
}

/// The weights of one field.
#[derive(Debug, Clone, PartialEq)]
pub struct FieldWeights {
    /// Probability of each level between two records of one entity.
    pub m: [f64; LEVELS],
    /// Probability of each level between two records of different entities.
    pub u: [f64; LEVELS],
    /// Bits each level adds to a pair, `log2(m / u)` where the level was
    /// observed often enough.
    pub bits: [f64; LEVELS],
    /// Bits that labels add to an equal value weighed by its frequency, which
    /// `bits` does not describe; 0 without labels.
    pub labelled: f64,
}

impl FieldWeights {
    /// `u` from the levels counted over random pairs with both values.
    pub fn chance(counts: [u64; LEVELS]) -> [f64; LEVELS] {
        let total: u64 = counts.iter().sum();
        let mut u = [0.0; LEVELS];
        if total == 0 {
            // Nothing observed: no level tells anything.
            return [0.25; LEVELS];
        }
        for (probability, &count) in u.iter_mut().zip(&counts) {
            *probability = (exact(count) + 0.5) / (exact(total) + 0.5 * exact(LEVELS as u64));
        }
        u
    }

    /// The bits a level adds. `frequency` is the share of records holding
    /// the equal value, when known: it then replaces `u` for
    /// [`Level::Equal`], never below what one record in a billion gives.
    pub fn weight(&self, level: Level, frequency: Option<f64>) -> f64 {
        let index = level as usize;
        match (level, frequency) {
            (Level::Equal, Some(frequency)) if self.m[index] > 0.0 => {
                (self.m[index] / frequency.clamp(1e-9, 1.0)).log2() + self.labelled
            }
            _ => self.bits[index],
        }
    }
}

/// The weights of every field of a schema, in schema order, and the prior.
#[derive(Debug, Clone, PartialEq)]
pub struct Weights {
    pub fields: Vec<FieldWeights>,
    /// Bits before any evidence: `log2` of the odds that two records taken
    /// at random are one entity.
    pub prior: f64,
}

/// What [`Weights::fit`] learned beyond the weights.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Fit {
    /// Candidate pairs the weights were learned from.
    pub rows: usize,
    /// Share of the candidates in the class that agrees.
    pub share: f64,
    pub rounds: usize,
    /// Whether the class that agrees does so on hardly more than one field:
    /// the weights then describe records that share a value, not entities.
    pub one_field: bool,
    /// Pairs labelled as one entity that these weights, before labels correct
    /// them, give less than one chance in a thousand.
    pub unlikely: usize,
}

impl Weights {
    /// Learns the weights of `fields` fields.
    ///
    /// `chance[f]` is `u` of field `f` ([`FieldWeights::chance`]).
    /// `candidates` holds one row of `fields` codes ([`Level::code`]) per
    /// distinct combination of levels among the candidate pairs, and
    /// `counts` how many pairs have each: memory follows the combinations,
    /// not the pairs. `pairs` is the number of pairs the candidates were
    /// drawn from, for the prior.
    ///
    /// # Panics
    ///
    /// When `chance`, the rows or `counts` do not agree on their sizes.
    pub fn fit(
        chance: &[[f64; LEVELS]],
        candidates: &[u8],
        counts: &[u64],
        pairs: f64,
    ) -> (Self, Fit) {
        let fields = chance.len();
        assert!(
            fields > 0 && candidates.len() == counts.len() * fields,
            "rows of {fields} codes, one count each"
        );
        let rows: u64 = counts.iter().sum();
        let mut classes = Classes::split(fields, candidates, counts);
        if classes.one_field() {
            let again = Classes::beside_chance(chance, candidates, counts, pairs);
            if !again.one_field() {
                classes = again;
            }
        }
        let fields = classes
            .agreeing
            .iter()
            .zip(chance)
            .zip(&classes.observed)
            .map(|((&m, &u), observed)| {
                let mut bits = [0.0; LEVELS];
                // From the least similar level up: a level with too few
                // observations of the agreeing class takes the weight of the
                // level below it, never a weight of its own.
                for level in (0..LEVELS).rev() {
                    bits[level] = if observed[level] >= SUPPORT || level == LEVELS - 1 {
                        (m[level] / u[level]).log2()
                    } else {
                        bits[level + 1]
                    };
                }
                FieldWeights {
                    m,
                    u,
                    bits,
                    labelled: 0.0,
                }
            })
            .collect();
        let matches = classes.share * exact(rows);
        let odds = if pairs > matches && matches > 0.0 {
            matches / (pairs - matches)
        } else {
            1e-9
        };
        (
            Self {
                fields,
                prior: odds.max(1e-12).log2(),
            },
            Fit {
                rows: usize::try_from(rows).unwrap_or(usize::MAX),
                share: classes.share,
                rounds: classes.rounds,
                one_field: classes.one_field(),
                unlikely: 0,
            },
        )
    }

    /// Corrects the weights by pairs labelled as one entity or not, starting
    /// from those already learned.
    ///
    /// `rows` holds the codes of each pair, one after the other, `bits` what
    /// it weighs before the prior and `same` its label. Each level of each
    /// field, and the prior, get a correction: the one that makes the labels
    /// most likely while staying small, as a logistic regression with a
    /// normal prior around no correction does. A few labels move the levels
    /// they show, and a level no label shows keeps its weight. A value that
    /// differs never becomes evidence for one entity.
    ///
    /// The result does not depend on how the pairs were chosen, as long as
    /// their labels did not choose them.
    ///
    /// # Panics
    ///
    /// When `rows`, `bits` and `same` do not agree on their sizes.
    pub fn correct(&mut self, rows: &[u8], bits: &[f64], same: &[bool]) {
        let fields = self.fields.len();
        assert!(
            bits.len() == same.len() && rows.len() == bits.len() * fields,
            "rows of {fields} codes, one weight and one label each"
        );
        // The levels met, each with its place among the corrections; the
        // prior comes first.
        let mut places = vec![None; fields * LEVELS];
        let mut met = vec![usize::MAX];
        let mut seen: Vec<Vec<usize>> = rows
            .chunks_exact(fields)
            .map(|row| {
                let levels = row.iter().enumerate().filter(|(_, code)| **code > 0);
                let levels = levels.map(|(field, &code)| {
                    let level = field * LEVELS + usize::from(code) - 1;
                    *places[level].get_or_insert_with(|| {
                        met.push(level);
                        met.len() - 1
                    })
                });
                std::iter::once(0).chain(levels).collect()
            })
            .collect();
        let mut start: Vec<f64> = bits
            .iter()
            .map(|bits| (bits + self.prior) * std::f64::consts::LN_2)
            .collect();
        // What a difference may gain at most. One that would gain more is set
        // there, and the others are sought again with it.
        let most: Vec<f64> = met
            .iter()
            .map(|&level| match self.fields.get(level / LEVELS) {
                Some(field) if level % LEVELS == Level::Different as usize => {
                    (-field.bits[Level::Different as usize]).max(0.0) * std::f64::consts::LN_2
                }
                _ => f64::INFINITY,
            })
            .collect();
        let mut set = vec![None; met.len()];
        let corrected = loop {
            let found = corrections(&seen, &start, same, met.len());
            let over = |&place: &usize| set[place].is_none() && found[place] > most[place];
            let over: Vec<usize> = (1..met.len()).filter(over).collect();
            if over.is_empty() {
                break found
                    .into_iter()
                    .zip(set)
                    .map(|(found, set)| set.unwrap_or(found));
            }
            for place in over {
                set[place] = Some(most[place]);
                for (places, start) in seen.iter_mut().zip(&mut start) {
                    if let Some(at) = places.iter().position(|&held| held == place) {
                        places.swap_remove(at);
                        *start += most[place];
                    }
                }
            }
        };
        for (&level, correction) in met.iter().zip(corrected) {
            let correction = correction / std::f64::consts::LN_2;
            let Some(field) = self.fields.get_mut(level / LEVELS) else {
                self.prior += correction;
                continue;
            };
            field.bits[level % LEVELS] += correction;
            if level % LEVELS == Level::Equal as usize {
                field.labelled += correction;
            }
        }
    }

    /// The probability that a pair weighing `bits` in all is one entity.
    pub fn probability(&self, bits: f64) -> f64 {
        1.0 / (1.0 + (-(bits + self.prior)).exp2())
    }
}

/// The corrections of [`Weights::correct`], in natural units: `seen` holds the
/// places each pair adds up, below `size`, the prior at 0, and `start` what the
/// pair weighs without them.
///
/// Every step goes down a parabola that lies above what is minimised, whose
/// curvature is at most a quarter of the pairs that share two places: each
/// one improves it, and no search along a line is needed.
fn corrections(seen: &[Vec<usize>], start: &[f64], same: &[bool], size: usize) -> Vec<f64> {
    let held: Vec<f64> = (0..size)
        .map(|place| {
            let spread = if place == 0 {
                PRIOR_SPREAD
            } else {
                LEVEL_SPREAD
            };
            1.0 / (spread * spread)
        })
        .collect();
    // The lower half of the curvature, then its Cholesky factor in place.
    let mut factor = vec![0.0f64; size * size];
    for places in seen {
        for &a in places {
            for &b in places {
                factor[a * size + b] += 0.25;
            }
        }
    }
    for a in 0..size {
        factor[a * size + a] += held[a];
        for b in 0..=a {
            let known: f64 = (0..b)
                .map(|c| factor[a * size + c] * factor[b * size + c])
                .sum();
            let left = factor[a * size + b] - known;
            factor[a * size + b] = if a == b {
                left.sqrt()
            } else {
                left / factor[b * size + b]
            };
        }
    }
    let mut found = vec![0.0f64; size];
    for _ in 0..CORRECTION_ROUNDS {
        let mut step: Vec<f64> = found
            .iter()
            .zip(&held)
            .map(|(at, held)| at * held)
            .collect();
        for ((places, start), &same) in seen.iter().zip(start).zip(same) {
            let logit = start + places.iter().map(|&place| found[place]).sum::<f64>();
            let error = 1.0 / (1.0 + (-logit).exp()) - f64::from(u8::from(same));
            for &place in places {
                step[place] += error;
            }
        }
        for a in 0..size {
            let known: f64 = (0..a).map(|c| factor[a * size + c] * step[c]).sum();
            step[a] = (step[a] - known) / factor[a * size + a];
        }
        for a in (0..size).rev() {
            let known: f64 = (a + 1..size).map(|c| factor[c * size + a] * step[c]).sum();
            step[a] = (step[a] - known) / factor[a * size + a];
        }
        let mut moved = 0.0f64;
        for (at, step) in found.iter_mut().zip(&step) {
            *at -= step;
            moved = moved.max(step.abs());
        }
        if moved < CONVERGED {
            break;
        }
    }
    found
}

/// The candidates as two classes, by expectation maximisation.
struct Classes {
    /// Probability of each level in the class that agrees, by field.
    agreeing: Vec<[f64; LEVELS]>,
    /// Expected rows of that class at each level, by field.
    observed: Vec<[f64; LEVELS]>,
    /// Share of the rows in that class.
    share: f64,
    rounds: usize,
}

impl Classes {
    fn split(fields: usize, candidates: &[u8], counts: &[u64]) -> Self {
        let apart = fields > 1 && counts.len() > 1;
        let start = if apart { RARE } else { UNKNOWN };
        let mut other = vec![[0.15, 0.05, 0.2, 0.6]; fields];
        let mut classes = Self::rounds(candidates, counts, start, &mut other, true);
        // The class that agrees is the one that differs less.
        let differs = |class: &[[f64; LEVELS]]| -> f64 {
            class
                .iter()
                .map(|levels| levels[Level::Different as usize])
                .sum()
        };
        if differs(&classes.agreeing) > differs(&other) {
            classes.agreeing = other;
            classes.share = 1.0 - classes.share;
            classes.observed = vec![[SUPPORT; LEVELS]; fields];
        }
        classes
    }

    /// The same, with the class that differs held at `chance`. The candidates
    /// were chosen for agreeing, which chance does not describe: the other
    /// `pairs`, all different as far as the lanes tell, are counted with them.
    fn beside_chance(
        chance: &[[f64; LEVELS]],
        candidates: &[u8],
        counts: &[u64],
        pairs: f64,
    ) -> Self {
        let rows: u64 = counts.iter().sum();
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let unread = (pairs - exact(rows)).max(0.0) as u64;
        let mut every = candidates.to_vec();
        every.resize(
            candidates.len() + chance.len(),
            Level::code(Some(Level::Different)),
        );
        let mut each = counts.to_vec();
        each.push(unread);
        let among = exact(rows) / exact(rows + unread).max(1.0);
        let mut other = chance.to_vec();
        let mut classes = Self::rounds(&every, &each, RARE * among, &mut other, false);
        // Its pairs are among the candidates.
        classes.share = (classes.share / among).min(1.0);
        classes
    }

    /// Whether the class that agrees does so on hardly more than one field,
    /// where a pair has more.
    fn one_field(&self) -> bool {
        let agreed = |levels: &[f64; LEVELS]| 1.0 - levels[Level::Different as usize];
        self.rounds > 0
            && self.agreeing.len() > 1
            && self.agreeing.iter().map(agreed).sum::<f64>() < AGREED
    }

    /// Rounds from `share` until nothing moves. `other`, the class that
    /// differs, is learned too when `free`.
    fn rounds(
        candidates: &[u8],
        counts: &[u64],
        mut share: f64,
        other: &mut [[f64; LEVELS]],
        free: bool,
    ) -> Self {
        let fields = other.len();
        let rows: u64 = counts.iter().sum();
        // Below one pair in a million of all of them, a class is lost.
        let least = share.min(1e-3) * 1e-3;
        let mut m = vec![[0.6, 0.2, 0.12, 0.08]; fields];
        let mut observed = vec![[0.0f64; LEVELS]; fields];
        let mut rounds = 0;
        while rows > 0 && rounds < ROUNDS {
            rounds += 1;
            let mut agree = vec![[0.0f64; LEVELS]; fields];
            let mut differ = vec![[0.0f64; LEVELS]; fields];
            let mut matched = 0.0;
            for (row, &count) in candidates.chunks_exact(fields).zip(counts) {
                let count = exact(count);
                let (mut same, mut distinct) = (share, 1.0 - share);
                for (field, &code) in row.iter().enumerate() {
                    if let Some(level) = Level::from_code(code) {
                        same *= m[field][level as usize];
                        distinct *= other[field][level as usize];
                    }
                }
                let probability = if same + distinct > 0.0 {
                    same / (same + distinct)
                } else {
                    0.0
                };
                matched += count * probability;
                for (field, &code) in row.iter().enumerate() {
                    if let Some(level) = Level::from_code(code) {
                        agree[field][level as usize] += count * probability;
                        differ[field][level as usize] += count * (1.0 - probability);
                    }
                }
            }
            let previous = (share, m.clone());
            share = (matched / exact(rows)).clamp(least, 1.0 - 1e-6);
            let learned = if free { fields } else { 0 };
            for (table, counts) in m
                .iter_mut()
                .zip(&agree)
                .chain(other.iter_mut().zip(&differ).take(learned))
            {
                let evidence: f64 = counts.iter().sum();
                if evidence > 0.0 {
                    for (probability, count) in table.iter_mut().zip(counts) {
                        *probability = (count / evidence).max(FLOOR);
                    }
                }
            }
            observed = agree;
            let moved = m
                .iter()
                .flatten()
                .zip(previous.1.iter().flatten())
                .map(|(new, old)| (new - old).abs())
                .fold((share - previous.0).abs(), f64::max);
            if moved < CONVERGED {
                break;
            }
        }
        Self {
            agreeing: m,
            observed,
            share,
            rounds,
        }
    }
}

/// A count as a float; counts here stay far below 2^52.
#[allow(clippy::cast_precision_loss)]
fn exact(count: u64) -> f64 {
    count as f64
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Rows of `fields` codes drawn from two classes, from a seed: a share
    /// of pairs of one entity, which mostly agree, and others, which
    /// mostly differ; one value in ten is missing.
    fn candidates(rows: usize, fields: usize, share: f64, seed: u64) -> (Vec<u8>, Vec<bool>) {
        let mut state = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
        let mut next = move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            #[allow(clippy::cast_precision_loss)]
            let value = (state % 1_000_000) as f64 / 1e6;
            value
        };
        let draw = |levels: [f64; LEVELS], at: f64| {
            let mut total = 0.0;
            for (level, probability) in levels.iter().enumerate() {
                total += probability;
                if at < total {
                    return u8::try_from(level + 1).unwrap();
                }
            }
            4
        };
        let (mut codes, mut same) = (Vec::new(), Vec::new());
        for _ in 0..rows {
            let entity = next() < share;
            same.push(entity);
            for _ in 0..fields {
                let levels = if entity {
                    [0.7, 0.15, 0.1, 0.05]
                } else {
                    [0.05, 0.05, 0.2, 0.7]
                };
                codes.push(if next() < 0.1 {
                    0
                } else {
                    draw(levels, next())
                });
            }
        }
        (codes, same)
    }

    const CHANCE: [f64; LEVELS] = [0.001, 0.001, 0.01, 0.988];

    /// [`Weights::fit`] on one row per pair.
    fn fit_rows(chance: &[[f64; LEVELS]], codes: &[u8], pairs: f64) -> (Weights, Fit) {
        Weights::fit(chance, codes, &vec![1; codes.len() / chance.len()], pairs)
    }

    #[test]
    fn counted_combinations_fit_like_one_row_per_pair() {
        let (codes, _) = candidates(6_000, 3, 0.4, 13);
        let mut combinations = std::collections::BTreeMap::<[u8; 3], u64>::new();
        for row in codes.as_chunks::<3>().0 {
            *combinations.entry(*row).or_default() += 1;
        }
        assert!(combinations.len() < 200, "{}", combinations.len());
        let counted: Vec<u8> = combinations.keys().flatten().copied().collect();
        let counts: Vec<u64> = combinations.values().copied().collect();
        let (weights, fitted) = Weights::fit(&[CHANCE; 3], &counted, &counts, 1e8);
        let (expected, rows) = fit_rows(&[CHANCE; 3], &codes, 1e8);
        assert_eq!(fitted.rows, 6_000);
        assert!((fitted.share - rows.share).abs() < 1e-9);
        assert!((weights.prior - expected.prior).abs() < 1e-9);
        for (field, other) in weights.fields.iter().zip(&expected.fields) {
            for (bits, wanted) in field.bits.iter().zip(other.bits) {
                assert!(
                    (bits - wanted).abs() < 1e-6,
                    "{:?} {:?}",
                    field.bits,
                    other.bits
                );
            }
        }
    }

    #[test]
    fn levels_follow_their_limits() {
        for (similarity, level) in [
            (1.0, Level::Equal),
            (0.9999, Level::Equal),
            (0.99, Level::Close),
            (0.88, Level::Close),
            (0.879, Level::Partial),
            (0.7, Level::Partial),
            (0.699, Level::Different),
            (0.0, Level::Different),
        ] {
            assert_eq!(Level::of(similarity, || true), level, "{similarity}");
            let other = if level == Level::Equal {
                Level::Close
            } else {
                level
            };
            assert_eq!(Level::of(similarity, || false), other, "{similarity}");
        }
        for level in Level::ALL {
            assert_eq!(Level::from_code(Level::code(Some(level))), Some(level));
        }
        assert_eq!(Level::code(None), 0);
        assert_eq!(Level::from_code(0), None);
        assert_eq!(Level::from_code(5), None);
    }

    #[test]
    fn fitting_recovers_the_class_that_agrees() {
        for (share, seed) in [(0.2, 1), (0.5, 2), (0.8, 3)] {
            let (codes, _) = candidates(20_000, 5, share, seed);
            let (weights, fit) = fit_rows(&[CHANCE; 5], &codes, 1e9);
            assert!((fit.share - share).abs() < 0.03, "{share}: {}", fit.share);
            assert!(fit.rounds < ROUNDS, "{share}: no convergence");
            for field in &weights.fields {
                for (found, expected) in field.m.iter().zip([0.7, 0.15, 0.1, 0.05]) {
                    assert!((found - expected).abs() < 0.03, "{share}: {:?}", field.m);
                }
                // Agreement adds bits, a difference removes some.
                assert!(field.bits[0] > 5.0 && field.bits[1] > 5.0 && field.bits[2] > 2.0);
                assert!(field.bits[3] < -3.0, "{:?}", field.bits);
            }
        }
    }

    #[test]
    fn common_values_do_not_hide_the_pairs_of_one_entity() {
        // Pairs of one entity among two million that share a city, a first
        // name or both, and little else, as in a large file of persons.
        let chance = [
            [0.01, 0.0001, 0.004, 0.9859],
            [0.0003, 0.0001, 0.0005, 0.9991],
            [0.0001, 0.0001, 0.03, 0.9698],
            [0.004, 0.0001, 0.0007, 0.9952],
        ];
        for entities in [500, 5_000, 50_000] {
            let (codes, _) = candidates(entities, 4, 1.0, 17);
            let mut combinations = std::collections::BTreeMap::<[u8; 4], u64>::new();
            for row in codes.as_chunks::<4>().0 {
                *combinations.entry(*row).or_default() += 1;
            }
            for (row, count) in [
                ([1, 4, 4, 4], 1_000_000),
                ([4, 4, 4, 1], 900_000),
                ([4, 4, 3, 4], 90_000),
                ([1, 4, 3, 4], 30_000),
                ([4, 4, 3, 1], 12_000),
                ([1, 4, 4, 1], 4_000),
                ([1, 1, 4, 4], 300),
                ([4, 1, 4, 1], 120),
            ] {
                *combinations.entry(row).or_default() += count;
            }
            let rows: Vec<u8> = combinations.keys().flatten().copied().collect();
            let counts: Vec<u64> = combinations.values().copied().collect();
            let (weights, fit) = Weights::fit(&chance, &rows, &counts, 1e9);
            #[allow(clippy::cast_precision_loss)]
            let (found, expected) = (fit.share * fit.rows as f64, entities as f64);
            assert!((found / expected - 1.0).abs() < 0.2, "{entities}: {found}");
            for field in &weights.fields {
                for (found, expected) in field.m.iter().zip([0.7, 0.15, 0.1, 0.05]) {
                    assert!((found - expected).abs() < 0.1, "{entities}: {field:?}");
                }
            }
        }
    }

    /// The candidates of 1,003 records of a table of 14,000 customers with a
    /// name, a nearly unique phone and one of seven cities: about 620 pairs
    /// are one person. A second class made of "another city" explains them
    /// better than one made of persons.
    #[test]
    fn sharing_one_of_few_cities_is_not_being_one_person() {
        let chance = [
            [1.45e-5, 1.65e-5, 5.35e-5, 0.999_915_5],
            [2.23e-5, 6.4e-7, 6.659e-4, 0.999_311],
            [0.142_773, 5e-7, 5e-7, 0.857_226],
        ];
        let combinations: [([u8; 3], u64); 28] = [
            ([1, 0, 1], 74),
            ([1, 0, 4], 14),
            ([1, 1, 1], 90),
            ([1, 1, 4], 24),
            ([1, 4, 1], 6),
            ([1, 4, 4], 16),
            ([2, 0, 1], 75),
            ([2, 0, 4], 30),
            ([2, 1, 1], 126),
            ([2, 1, 4], 23),
            ([2, 4, 1], 1),
            ([2, 4, 4], 2),
            ([3, 0, 1], 36),
            ([3, 0, 4], 137),
            ([3, 1, 1], 40),
            ([3, 1, 4], 10),
            ([3, 4, 1], 69),
            ([3, 4, 4], 389),
            ([4, 0, 1], 399_154),
            ([4, 0, 4], 528),
            ([4, 1, 1], 39),
            ([4, 1, 4], 6),
            ([4, 2, 1], 1),
            ([4, 2, 4], 6),
            ([4, 3, 1], 872),
            ([4, 3, 4], 5157),
            ([4, 4, 1], 1_611_457),
            ([4, 4, 4], 3267),
        ];
        let rows: Vec<u8> = combinations.iter().flat_map(|row| row.0).collect();
        let counts: Vec<u64> = combinations.iter().map(|row| row.1).collect();
        assert!(Classes::split(3, &rows, &counts).one_field());
        let (weights, fit) = Weights::fit(&chance, &rows, &counts, 14_078_108.0);
        #[allow(clippy::cast_precision_loss)]
        let found = fit.share * fit.rows as f64;
        assert!((400.0..700.0).contains(&found), "{found}");
        assert!(!fit.one_field && weights.prior < -13.0, "{weights:?}");
        let [name, phone, city] = &weights.fields[..] else {
            unreachable!()
        };
        assert!(name.bits[0] > 10.0 && phone.bits[0] > 10.0);
        assert!((1.0..4.0).contains(&city.bits[0]), "{city:?}");
        assert!(name.bits[3] < 0.0 && phone.bits[3] < 0.0 && city.bits[3] < 0.0);
    }

    #[test]
    fn weights_of_one_shared_field_are_told() {
        // Two fields that never agree together: no pair looks like a person.
        let (rows, counts) = ([1, 4, 4, 1], [5_000, 4_000]);
        let (_, fit) = Weights::fit(&[CHANCE; 2], &rows, &counts, 1e9);
        assert!(fit.one_field, "{fit:?}");
        let (codes, _) = candidates(20_000, 5, 0.3, 7);
        assert!(!fit_rows(&[CHANCE; 5], &codes, 1e9).1.one_field);
    }

    #[test]
    fn weights_rank_one_entity_above_the_rest() {
        let (codes, same) = candidates(20_000, 5, 0.3, 7);
        let (weights, _) = fit_rows(&[CHANCE; 5], &codes, 1e9);
        let mut ranked: Vec<(f64, bool)> = codes
            .as_chunks::<5>()
            .0
            .iter()
            .zip(&same)
            .map(|(row, &entity)| {
                let bits = row
                    .iter()
                    .zip(&weights.fields)
                    .filter_map(|(&code, field)| Some(field.weight(Level::from_code(code)?, None)))
                    .sum();
                (bits, entity)
            })
            .collect();
        ranked.sort_by(|a, b| b.0.total_cmp(&a.0));
        // As many rows as there are pairs of one entity, from the top: the
        // other class agrees far more than chance, so its bits are positive
        // too, yet it ranks below.
        let entities = same.iter().filter(|&&entity| entity).count();
        let found = ranked[..entities]
            .iter()
            .filter(|(_, entity)| *entity)
            .count();
        assert!(found * 100 >= entities * 95, "{found} of {entities}");
    }

    #[test]
    fn a_rare_value_weighs_more_than_a_common_one() {
        let (codes, _) = candidates(5_000, 2, 0.4, 11);
        let (weights, _) = fit_rows(&[CHANCE; 2], &codes, 1e9);
        let field = &weights.fields[0];
        let (rare, common) = (
            field.weight(Level::Equal, Some(1e-5)),
            field.weight(Level::Equal, Some(0.2)),
        );
        assert!(
            rare > field.bits[0] && field.bits[0] > common,
            "{rare} {common}"
        );
        // The frequency only concerns equal values, and stays bounded.
        assert_eq!(field.weight(Level::Close, Some(1e-5)), field.bits[1]);
        assert!(field.weight(Level::Equal, Some(0.0)).is_finite());
    }

    #[test]
    fn a_level_never_seen_takes_the_weight_below_it() {
        // No close value in either class: without the rule, two floors
        // would give the level a weight of its own.
        let codes: Vec<u8> = (0..4_000u32)
            .flat_map(|row| if row % 4 == 0 { [1, 1] } else { [4, 4] })
            .collect();
        let chance = FieldWeights::chance([10, 0, 100, 99_890]);
        let (weights, _) = fit_rows(&[chance; 2], &codes, 1e9);
        for field in &weights.fields {
            assert_eq!(field.bits[1], field.bits[2]);
            assert_eq!(field.bits[2], field.bits[3]);
            assert!(
                field.bits[0] > 8.0 && field.bits[3] < 0.0,
                "{:?}",
                field.bits
            );
        }
    }

    #[test]
    fn chance_is_smoothed_and_sums_to_one() {
        let u = FieldWeights::chance([0, 3, 97, 999_900]);
        assert!((u.iter().sum::<f64>() - 1.0).abs() < 1e-12);
        assert!(u[0] > 0.0 && u[0] < u[1] && u[1] < u[2] && u[2] < u[3]);
        assert_eq!(FieldWeights::chance([0; LEVELS]), [0.25; LEVELS]);
    }

    #[test]
    fn probability_grows_with_the_bits_around_the_prior() {
        let (codes, _) = candidates(2_000, 3, 0.5, 5);
        let (weights, fit) = fit_rows(&[CHANCE; 3], &codes, 1e6);
        // About 1,000 matching pairs among a million: ten bits against.
        assert!(
            (weights.prior + 10.0).abs() < 0.5,
            "{} {fit:?}",
            weights.prior
        );
        assert!((weights.probability(-weights.prior) - 0.5).abs() < 1e-12);
        let mut previous = 0.0;
        for bits in [-40.0, -10.0, 0.0, 5.0, 10.0, 20.0, 60.0] {
            let probability = weights.probability(bits);
            assert!((0.0..=1.0).contains(&probability) && probability >= previous);
            previous = probability;
        }
        assert!(weights.probability(60.0) > 0.999_999);
    }

    #[test]
    fn nothing_to_learn_from_gives_neutral_fields() {
        let (weights, fit) = fit_rows(&[[0.25; LEVELS]; 2], &[], 0.0);
        assert_eq!(fit.rounds, 0);
        assert!(weights.prior < -20.0);
        // Every value missing: the starting point is kept, and stays finite.
        let (weights, _) = fit_rows(&[CHANCE; 2], &[0; 200], 1e6);
        assert!(
            weights
                .fields
                .iter()
                .flat_map(|field| field.bits)
                .all(f64::is_finite)
        );
    }

    /// The probability of the pair of `row`, without frequencies.
    fn probability_of(weights: &Weights, row: &[u8]) -> f64 {
        weights.probability(row_bits(weights, row))
    }

    fn row_bits(weights: &Weights, row: &[u8]) -> f64 {
        let fields = row.iter().zip(&weights.fields);
        fields
            .filter_map(|(&code, field)| Some(field.weight(Level::from_code(code)?, None)))
            .sum()
    }

    /// Three fields, the second one saying the same as the first: pairs that
    /// agree on both weigh too much.
    fn overconfident() -> Weights {
        let field = |bits: [f64; LEVELS]| FieldWeights {
            m: [0.7, 0.1, 0.1, 0.1],
            u: [0.01, 0.01, 0.01, 0.97],
            bits,
            labelled: 0.0,
        };
        Weights {
            fields: vec![
                field([6.0, 5.0, 3.0, -3.0]),
                field([6.0, 5.0, 3.0, -3.0]),
                field([6.0, 5.0, 3.0, -3.0]),
            ],
            prior: -7.0,
        }
    }

    #[test]
    fn labels_correct_the_levels_they_show_and_no_other() {
        let before = overconfident();
        // Agreeing on the first two fields only is not being one entity.
        let rows = [[1, 1, 4], [1, 1, 4], [1, 1, 4], [1, 1, 1], [1, 4, 1]];
        let same = [false, false, false, true, true];
        let bits: Vec<f64> = rows.iter().map(|row| row_bits(&before, row)).collect();
        let mut after = before.clone();
        after.correct(rows.as_flattened(), &bits, &same);
        for (row, same) in rows.iter().zip(same) {
            assert_eq!(
                probability_of(&after, row) >= 0.5,
                same,
                "{row:?} {after:?}"
            );
        }
        assert!(probability_of(&before, &[1, 1, 4]) > 0.75);
        // No label shows a close or partial value.
        for (new, old) in after.fields.iter().zip(&before.fields) {
            assert_eq!(new.bits[1..3], old.bits[1..3]);
            // The same correction whether the frequency is known or not.
            let shift = new.bits[0] - old.bits[0];
            assert!((new.labelled - shift).abs() < 1e-12);
            let known = |field: &FieldWeights| field.weight(Level::Equal, Some(0.01));
            assert!((known(new) - known(old) - shift).abs() < 1e-9);
        }
        let mut unlabelled = before.clone();
        unlabelled.correct(&[], &[], &[]);
        assert_eq!(unlabelled, before);
    }

    #[test]
    fn corrections_are_where_nothing_improves() {
        // The gradient of the penalized likelihood is zero, on labels drawn
        // against what the weights say.
        let (codes, same) = candidates(300, 5, 0.4, 23);
        let seen: Vec<Vec<usize>> = codes
            .as_chunks::<5>()
            .0
            .iter()
            .map(|row| {
                let levels = row.iter().enumerate().filter(|(_, code)| **code > 0);
                let places = levels.map(|(field, &code)| field * 4 + usize::from(code));
                std::iter::once(0).chain(places).collect()
            })
            .collect();
        let start: Vec<f64> = (0u32..300).map(|row| f64::from(row % 7) - 3.0).collect();
        let found = corrections(&seen, &start, &same, 21);
        for place in 0..21 {
            let spread = if place == 0 {
                PRIOR_SPREAD
            } else {
                LEVEL_SPREAD
            };
            let mut slope = found[place] / (spread * spread);
            for ((places, start), &same) in seen.iter().zip(&start).zip(&same) {
                if places.contains(&place) {
                    let logit = start + places.iter().map(|&at| found[at]).sum::<f64>();
                    slope += 1.0 / (1.0 + (-logit).exp()) - f64::from(u8::from(same));
                }
            }
            assert!(slope.abs() < 1e-3, "{place}: {slope}");
        }
    }

    #[test]
    fn a_difference_never_becomes_evidence() {
        // Every labelled pair is one entity and differs on the last field.
        let mut weights = overconfident();
        weights.fields[2].bits[3] = -0.5;
        let rows = [[1, 4, 4]; 40];
        let bits: Vec<f64> = rows.iter().map(|row| row_bits(&weights, row)).collect();
        weights.correct(rows.as_flattened(), &bits, &[true; 40]);
        assert!(weights.fields[2].bits[3].abs() < 1e-9, "{weights:?}");
        assert!(weights.fields[1].bits[3] <= 1e-9);
        // What it could not gain, the others did.
        assert!(probability_of(&weights, &rows[0]) > 0.8, "{weights:?}");
    }
}
