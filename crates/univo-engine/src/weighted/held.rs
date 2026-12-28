//! Whether held words mean something in a field.
//!
//! "Four Seasons Grill Room" may be "Four Seasons", but "Acme Holdings" is
//! not "Acme": the text alone does not tell. The other fields do. Weights are
//! learned first as if such texts were plainly different, and the rule stays
//! only in the fields where these weights, without the field itself, find that
//! enough of its pairs are one entity. Elsewhere the report is the one without
//! the rule.

use std::collections::BTreeMap;

use univo_core::{FieldWeights, Fit, LEVELS, Level, Weights};

use super::{Contained, level_alone};
use crate::SearchIndex;

/// Codes of a field with evidence: one for each level, and [`HELD`].
pub(super) const CODES: usize = LEVELS + 1;

/// The code of two different texts of which one holds the words of the other,
/// while it is not known whether that counts. It follows those of the levels.
#[allow(clippy::cast_possible_truncation)] // 5.
pub(super) const HELD: u8 = CODES as u8;

/// Share of the pairs of a field with held words that the other fields find to
/// be one entity, at least, for these words to count. Chosen on validation data:
/// see `docs/design/search.md`. It is reached only where the other fields can
/// tell entities apart, and they then weigh against the pairs that are not one.
const CONFIRMED: f64 = 0.1;

/// The texts whose words others hold, and the code of such a pair.
#[derive(Clone, Copy)]
pub(super) struct Held<'a> {
    pub(super) contained: &'a [Contained],
    pub(super) code: u8,
}

impl Held<'_> {
    /// The code of `field` between two stored records at `similarity`.
    pub(super) fn code(
        self,
        index: &SearchIndex,
        field: usize,
        pair: (usize, usize),
        similarity: f32,
    ) -> u8 {
        let level = level_alone(index, field, pair.0, pair.1, similarity);
        if level == Level::Different && self.contained[field].between(index, field, pair) {
            return self.code;
        }
        Level::code(Some(level))
    }
}

/// The code of a level that is not [`HELD`], given whether held words count.
fn read(code: u8, counts: bool) -> u8 {
    match (code, counts) {
        (HELD, true) => Level::code(Some(Level::Partial)),
        (HELD, false) => Level::code(Some(Level::Different)),
        _ => code,
    }
}

/// The weights learned when held words count in the fields of `kept` only.
/// `chance` counts the codes of random pairs, and `combinations` those of the
/// candidates.
pub(super) fn learned(
    chance: &[[u64; CODES]],
    combinations: &BTreeMap<Box<[u8]>, u64>,
    pairs: f64,
    kept: &[bool],
) -> (Weights, Fit) {
    let chance: Vec<[f64; LEVELS]> = chance
        .iter()
        .zip(kept)
        .map(|(counts, &kept)| {
            let mut levels = [0; LEVELS];
            for (code, count) in (1..=HELD).zip(counts) {
                levels[usize::from(read(code, kept)) - 1] += count;
            }
            FieldWeights::chance(levels)
        })
        .collect();
    let different = Level::code(Some(Level::Different));
    let mut read_as = BTreeMap::<Box<[u8]>, u64>::new();
    for (row, count) in combinations {
        let codes = row.iter().zip(kept).map(|(&code, &kept)| read(code, kept));
        let codes: Box<[u8]> = codes.collect();
        // Proposed by held words alone, which do not count: no candidate.
        let alike = codes.iter().any(|&code| code != 0 && code != different);
        if alike || !row.contains(&HELD) {
            *read_as.entry(codes).or_default() += count;
        }
    }
    let rows: Vec<u8> = read_as.keys().flat_map(|row| row.iter().copied()).collect();
    let counts: Vec<u64> = read_as.into_values().collect();
    Weights::fit(&chance, &rows, &counts, pairs)
}

/// The fields where held words count: by `weights`, learned without them, the
/// other fields find enough of their pairs among the candidates to be one
/// entity.
pub(super) fn confirmed(weights: &Weights, combinations: &BTreeMap<Box<[u8]>, u64>) -> Vec<bool> {
    let share = |field: usize| {
        let (mut same, mut all) = (0.0, 0.0);
        for (row, &count) in combinations.iter().filter(|(row, _)| row[field] == HELD) {
            let others = row.iter().zip(&weights.fields).enumerate();
            let bits = others.filter(|&(other, _)| other != field);
            let bits = bits.filter_map(|(_, (&code, learned))| {
                let level = Level::from_code(read(code, false))?;
                Some(learned.weight(level, None))
            });
            #[allow(clippy::cast_precision_loss)] // Far below 2^52.
            let count = count as f64;
            same += count * weights.probability(bits.sum());
            all += count;
        }
        all > 0.0 && same >= CONFIRMED * all
    };
    (0..weights.fields.len()).map(share).collect()
}

#[cfg(test)]
mod tests {
    use univo_core::{FieldPath, Map, Schema, Text, Value, prepare};

    use super::*;
    use crate::search::Draws;
    use crate::weighted::WeightedOptions;

    /// Companies of two rare words in one of 12 cities, a fifth of them written
    /// twice with a letter changed, and as many again with another word: a
    /// subsidiary, with its own phone, or the same company, with its phone.
    /// Then the pairs found, as (held words, of one company).
    fn found(tenants: usize, phone: bool, subsidiaries: bool) -> Vec<(bool, bool)> {
        let path = |name: &str| FieldPath::parse(name).unwrap();
        let mut schema = Schema::builder()
            .id_field(path("id"))
            .partition_by(path("tenant"))
            .text(path("name"), Text::default())
            .text(path("city"), Text::default());
        if phone {
            schema = schema.text(path("phone"), Text::default());
        }
        let mut index = SearchIndex::new(schema.build().unwrap(), 100_000, None).unwrap();
        let mut rows: Vec<(String, usize, usize)> = Vec::new();
        let mut draws = Draws::new(3);
        let mut word = || -> String {
            (0..7)
                .map(|_| char::from(b"bcdfghjklmnpqrstvwxz"[draws.below(20)]))
                .collect()
        };
        for company in 0..400 {
            let name = format!("{} {}", word(), word());
            if company % 5 == 0 {
                rows.push((format!("{name}a"), company, company));
            }
            if company % 5 == 1 {
                let phone = if subsidiaries {
                    company + 1_000
                } else {
                    company
                };
                rows.push((format!("{name} {}", word()), company, phone));
            }
            rows.push((name, company, company));
        }
        let mut records = Vec::new();
        for tenant in 0..tenants {
            for (name, company, phone) in &rows {
                let number = phone * 7_919 % 1_000_003 * 9_973;
                let text = |text: String| Value::Str(text);
                let entries = vec![
                    (
                        "id".into(),
                        Value::Int(i64::try_from(records.len()).unwrap()),
                    ),
                    ("tenant".into(), text(tenant.to_string())),
                    ("name".into(), text(name.clone())),
                    (
                        "city".into(),
                        text(format!("city{:03}", company * 37 % 12 * 71)),
                    ),
                    ("phone".into(), text(format!("{number:010}"))),
                ];
                let map = Value::Map(Map::new(entries).unwrap());
                records.push(prepare(index.schema(), &map).unwrap());
            }
        }
        index.add(records).unwrap();
        let options = WeightedOptions {
            limit: usize::MAX,
            max_entries: usize::MAX,
            min_probability: 0.9,
            every_lane: false,
        };
        let report = index
            .find_weighted(options, false, usize::MAX, usize::MAX)
            .unwrap();
        let row = |slot: usize| &rows[slot % rows.len()];
        let pairs = report.matches.iter().map(|found| {
            assert_eq!(found.left / rows.len(), found.right / rows.len());
            let (a, b) = (row(found.left), row(found.right));
            (univo_core::held_words(&a.0, &b.0).is_some(), a.2 == b.2)
        });
        pairs.collect()
    }

    fn held(pairs: &[(bool, bool)]) -> usize {
        pairs.iter().filter(|(held, _)| *held).count()
    }

    #[test]
    fn subsidiaries_are_not_their_company() {
        for phone in [false, true] {
            let pairs = found(1, phone, true);
            assert_eq!(held(&pairs), 0, "phone: {phone}");
            assert!(pairs.len() >= 70, "{} pairs, phone: {phone}", pairs.len());
        }
    }

    #[test]
    fn texts_that_say_more_match_when_other_fields_confirm_it() {
        let pairs = found(1, true, false);
        assert!(held(&pairs) >= 75, "{} of 80", held(&pairs));
        assert!(pairs.iter().all(|&(_, same)| same));
        // The city alone does not tell.
        assert_eq!(held(&found(1, false, false)), 0);
    }

    #[test]
    fn the_records_of_a_partition_do_not_make_the_words_of_another_common() {
        let one = held(&found(1, true, false));
        assert_eq!(held(&found(12, true, false)), 12 * one);
    }
}
