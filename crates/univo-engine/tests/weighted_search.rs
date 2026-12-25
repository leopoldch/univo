//! Weights kept with an index: one record searched for weighs each pair as
//! the all-pairs report weighs it, stored or not, before and after the
//! index changes, and nothing learns the weights again but a fit.

use std::collections::HashMap;
use std::sync::Arc;

use univo_core::{
    Conflict, ErrorCode, Exact, FieldPath, Map, PreparedRecord, RecordId, Schema, Text, TextMode,
    Value, prepare,
};
use univo_embed::{Embedder, Embeddings, ModelDescriptor, ModelSource};
use univo_engine::{
    Decision, SearchIndex, WeightedMatch, WeightedOptions, WeightedReport, WeightedSearch,
};

struct Rng(u64);

impl Rng {
    fn below(&mut self, bound: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        usize::try_from(self.0 % bound as u64).unwrap()
    }

    fn word(&mut self, syllables: usize) -> String {
        const SYLLABLES: &[&str] = &[
            "ka", "lo", "mi", "ne", "ra", "to", "vi", "su", "dor", "pel", "ban", "tri", "gon",
            "zu", "fa", "re", "qui", "mo", "sel", "an",
        ];
        (0..syllables)
            .map(|_| SYLLABLES[self.below(SYLLABLES.len())])
            .collect()
    }

    /// `text`, one time in three with a letter replaced.
    fn typo(&mut self, text: &str) -> String {
        let mut letters: Vec<char> = text.chars().collect();
        if self.below(3) == 0 {
            let at = self.below(letters.len());
            letters[at] = ['x', '7', 'e'][self.below(3)];
        }
        letters.into_iter().collect()
    }
}

fn path(dotted: &str) -> FieldPath {
    FieldPath::parse(dotted).unwrap()
}

/// A name, a birth date, a city from a short list, a trade from a shorter
/// one, a contact object whose keys come and go and a sex that never
/// differs inside a person, in two countries that are never compared. The
/// note is compared by its embedding when `semantic`.
fn schema(semantic: bool) -> Schema {
    let mut builder = Schema::builder()
        .id_field(path("id"))
        .partition_by(path("country"))
        .text(path("name"), Text::default())
        .text(path("birth"), Text::default())
        .text(path("city"), Text::default())
        .exact(path("trade"), Exact::default())
        .exact(path("contact"), Exact::default())
        .exact(
            path("sex"),
            Exact {
                conflict: Conflict::Reject,
                ..Exact::default()
            },
        );
    if semantic {
        let mode = TextMode::Semantic;
        builder = builder.text(
            path("note"),
            Text {
                mode,
                ..Text::default()
            },
        );
    }
    builder.build().unwrap()
}

type Row = Vec<(String, Value)>;

fn record(schema: &Schema, row: Row) -> PreparedRecord {
    prepare(schema, &Value::Map(Map::new(row).unwrap())).unwrap()
}

fn records(schema: &Schema, persons: usize, seed: u64) -> Vec<PreparedRecord> {
    let rows = rows(persons, seed).into_iter();
    rows.map(|row| record(schema, row)).collect()
}

/// One to four records of each of `persons` persons, the ID first: a typo
/// in the name or the date now and then, values missing, the city sometimes
/// another.
fn rows(persons: usize, seed: u64) -> Vec<Row> {
    const CITIES: &[&str] = &["lyon", "paris", "lille", "nantes", "brest", "nice", "metz"];
    const TRADES: &[&str] = &["baker", "smith", "clerk"];
    let mut rng = Rng(seed);
    let mut prepared = Vec::new();
    for person in 0..persons {
        let name = format!("{} {}", rng.word(2), rng.word(3));
        let birth = format!(
            "{}-{:02}-{:02}",
            1800 + rng.below(150),
            1 + rng.below(12),
            1 + rng.below(28)
        );
        let (city, trade) = (CITIES[rng.below(CITIES.len())], TRADES[rng.below(3)]);
        let (country, sex) = (["fr", "be"][person % 2], ["f", "m"][rng.below(2)]);
        let note = format!("{} {}", rng.word(1), rng.word(1));
        for _ in 0..=rng.below(3) {
            let id = i64::try_from(prepared.len()).unwrap();
            let mut entries = vec![
                ("id".to_owned(), Value::Int(id)),
                ("country".to_owned(), Value::Str(country.into())),
                ("sex".to_owned(), Value::Str(sex.into())),
                ("name".to_owned(), Value::Str(rng.typo(&name))),
            ];
            if rng.below(5) != 0 {
                entries.push(("birth".to_owned(), Value::Str(rng.typo(&birth))));
            }
            if rng.below(4) != 0 {
                let city = if rng.below(8) == 0 {
                    CITIES[rng.below(CITIES.len())]
                } else {
                    city
                };
                entries.push(("city".to_owned(), Value::Str(city.into())));
            }
            if rng.below(4) != 0 {
                entries.push(("trade".to_owned(), Value::Str(trade.into())));
            }
            if rng.below(3) != 0 {
                entries.push(("note".to_owned(), Value::Str(rng.typo(&note))));
            }
            // An object: a phone of the person and a region shared by many,
            // each present or not.
            let mut contact = Vec::new();
            if rng.below(3) != 0 {
                let phone = Value::Int(i64::try_from(person).unwrap());
                contact.push(("phone".to_owned(), phone));
            }
            if rng.below(2) != 0 {
                contact.push(("region".to_owned(), Value::Str(country.into())));
            }
            if !contact.is_empty() {
                entries.push(("contact".to_owned(), Value::Map(Map::new(contact).unwrap())));
            }
            prepared.push(entries);
        }
    }
    prepared
}

/// Unit vectors from the letters of a text: texts of the same letters are
/// close, whatever their order.
struct LetterEmbedder(ModelDescriptor);

impl Embedder for LetterEmbedder {
    fn descriptor(&self) -> &ModelDescriptor {
        &self.0
    }

    fn encode_batch(&self, texts: &[&str]) -> univo_core::Result<Embeddings> {
        let mut data = Vec::with_capacity(texts.len() * 16);
        for text in texts {
            let mut vector = [0.05f32; 16];
            for byte in text.bytes() {
                vector[usize::from(byte) % 16] += 1.0;
            }
            let norm = vector.iter().map(|x| x * x).sum::<f32>().sqrt();
            data.extend(vector.iter().map(|x| x / norm));
        }
        Embeddings::new("letters", data, 16)
    }
}

/// An index of the records of `persons` persons, with weights learned from
/// them and kept.
fn fitted(persons: usize, seed: u64, semantic: bool) -> SearchIndex {
    let schema = schema(semantic);
    let prepared = records(&schema, persons, seed);
    let model = semantic.then(|| {
        let descriptor = ModelDescriptor {
            source: ModelSource::Local {
                path: "letters".into(),
                files: Vec::new(),
            },
            dimension: 16,
            backend: "letters",
        };
        Arc::new(LetterEmbedder(descriptor)) as Arc<dyn Embedder>
    });
    let mut index = SearchIndex::new(schema, 100_000, model).unwrap();
    index.add(prepared).unwrap();
    let weights = index.fit(7).unwrap();
    index.set_weights(Some(weights)).unwrap();
    index
}

fn options(min_probability: f64) -> WeightedOptions {
    WeightedOptions {
        min_probability,
        limit: usize::MAX,
        max_entries: usize::MAX,
        every_lane: false,
    }
}

fn search(index: &SearchIndex, query: &PreparedRecord, options: WeightedOptions) -> WeightedSearch {
    let vectors = index.encoder().encode(query).unwrap();
    index
        .search_weighted(query, vectors.as_ref(), options, false)
        .unwrap()
}

/// The report over the records of the index by the weights it keeps.
fn report(index: &SearchIndex, min_probability: f64) -> WeightedReport {
    let kept = index.weights().unwrap();
    let learned = Some((kept.weights.clone(), kept.fit));
    let budgets = (usize::MAX, usize::MAX);
    index
        .find_weighted_as(learned, index, options(min_probability), false, budgets)
        .unwrap()
}

/// Checks that each record of the index, searched for, finds the pairs of
/// the report it is in and no other, each with the bits, the weight and the
/// probability the report gives it. Returns the pairs of the report.
fn assert_searches_are_the_report(index: &SearchIndex, min_probability: f64) -> usize {
    let report = report(index, min_probability);
    let pairs: HashMap<(usize, usize), &WeightedMatch> = report
        .matches
        .iter()
        .map(|found| ((found.left, found.right), found))
        .collect();
    let mut seen = 0;
    for slot in index.store().active_slots() {
        let query = &index.store().records()[slot];
        let found = search(index, query, options(min_probability));
        assert_eq!(found.total_matches, found.matches.len());
        for hit in &found.matches {
            let pair = (slot.min(hit.slot), slot.max(hit.slot));
            let expected = pairs
                .get(&pair)
                .unwrap_or_else(|| panic!("{pair:?} at {min_probability} is not in the report"));
            assert_eq!(hit.bits, expected.bits, "{pair:?}");
            assert_eq!(hit.weight.to_bits(), expected.weight.to_bits(), "{pair:?}");
            assert_eq!(hit.probability.to_bits(), expected.probability.to_bits());
            assert_eq!(hit.comparison.score, expected.comparison.score);
            seen += 1;
        }
    }
    // Each pair is found from both of its records.
    assert_eq!(seen, 2 * report.matches.len(), "{min_probability}");
    report.matches.len()
}

/// What a search found, by the ID of each record: its weight and its bits.
fn by_id(index: &SearchIndex, found: &WeightedSearch) -> Vec<(RecordId, u64, Vec<Option<u64>>)> {
    let mut hits: Vec<_> = found
        .matches
        .iter()
        .map(|hit| {
            let id = index.store().records()[hit.slot].id().unwrap().clone();
            let bits = hit.bits.iter().map(|bits| bits.map(f64::to_bits)).collect();
            (id, hit.weight.to_bits(), bits)
        })
        .collect();
    hits.sort();
    hits
}

#[test]
fn a_search_weighs_every_pair_as_the_report_does() {
    let index = fitted(700, 11, false);
    // The values are counted at the first decision, and their memory with them.
    let uncounted = index.heap_bytes();
    search(&index, &index.store().records()[0], options(0.5));
    assert!(index.heap_bytes() > uncounted);
    // The weights a fit keeps are those a report learns for itself.
    let own = index
        .find_weighted(options(0.5), false, usize::MAX, usize::MAX)
        .unwrap();
    assert_eq!(own, report(&index, 0.5));
    assert_eq!(index.weights().unwrap().records, index.len());
    assert_eq!(index.weights().unwrap().generation, 7);

    let mut pairs = Vec::new();
    for min_probability in [0.02, 0.5, 0.9, 0.999, 1.0] {
        pairs.push(assert_searches_are_the_report(&index, min_probability));
    }
    assert!(pairs[0] > pairs[3] && pairs[3] > 300, "{pairs:?}");
}

#[test]
fn a_search_weighs_embeddings_as_the_report_does() {
    let index = fitted(400, 17, true);
    let note = index.weights().unwrap().weights.fields[6].bits;
    assert!(note[0] > 0.0, "the note must be evidence: {note:?}");
    for min_probability in [0.05, 0.9] {
        let pairs = assert_searches_are_the_report(&index, min_probability);
        assert!(pairs > 150, "{pairs}");
    }
}

#[test]
fn leaving_lanes_out_loses_no_match() {
    let index = fitted(600, 23, false);
    let records = index.store().records();
    let (mut matches, mut saved) = (0, 0);
    for slot in (0..records.len()).step_by(3) {
        for min_probability in [0.3, 0.99] {
            let found = search(&index, &records[slot], options(min_probability));
            let every_lane = WeightedOptions {
                every_lane: true,
                ..options(min_probability)
            };
            let every = search(&index, &records[slot], every_lane);
            assert_eq!(found.matches, every.matches, "{slot} at {min_probability}");
            assert_eq!(found.total_matches, every.total_matches);
            assert!(found.candidates <= every.candidates);
            saved += every.candidates - found.candidates;
            // Every record of the partition, weighed: no other match.
            let all = index
                .search_weighted(&records[slot], None, options(min_probability), true)
                .unwrap();
            assert_eq!(found.matches, all.matches, "{slot} at {min_probability}");
            matches += found.matches.len();
        }
    }
    assert!(matches > 300, "{matches}");
    assert!(saved > 10_000, "lanes must also be left out: {saved}");
}

#[test]
fn matches_are_the_heaviest_within_the_limit() {
    let index = fitted(500, 29, false);
    let records = index.store().records();
    let mut limited = 0;
    for (slot, record) in records.iter().enumerate().take(200) {
        let all = search(&index, record, options(0.05));
        assert!(
            all.matches
                .windows(2)
                .all(|pair| pair[0].weight >= pair[1].weight)
        );
        for hit in &all.matches {
            let sum: f64 = hit.bits.iter().flatten().sum();
            assert!((sum - hit.weight).abs() < 1e-9);
            assert!((0.05..=1.0).contains(&hit.probability));
            assert_ne!(hit.slot, slot);
        }
        let one = WeightedOptions {
            limit: 1,
            ..options(0.05)
        };
        let first = search(&index, record, one);
        assert_eq!(first.total_matches, all.total_matches);
        assert_eq!(
            first.matches.as_slice(),
            &all.matches[..all.matches.len().min(1)]
        );
        limited += usize::from(all.matches.len() > 1);
    }
    assert!(limited > 30, "{limited}");
}

#[test]
fn a_record_that_is_not_stored_is_weighed_as_if_it_were() {
    let mut index = fitted(500, 31, false);
    let weights = index.weights().unwrap().clone();
    let mut compared = 0;
    for slot in (0..index.store().len()).step_by(37) {
        let record = index.store().records()[slot].clone();
        let stored = search(&index, &record, options(0.2));
        let stored = by_id(&index, &stored);
        // Without the record, the index counts one holder less of each of
        // its values, and the record searched for counts as that holder.
        index.remove(&[record.id().unwrap().clone()]).unwrap();
        let absent = search(&index, &record, options(0.2));
        assert_eq!(by_id(&index, &absent), stored, "{slot}");
        // Added again, it is weighed as before: appending counts its values.
        index.add(vec![record.clone()]).unwrap();
        let again = search(&index, &record, options(0.2));
        assert_eq!(by_id(&index, &again), stored, "{slot}");
        compared += stored.len();
    }
    assert!(compared > 20, "{compared}");
    // No change learned anything again.
    assert_eq!(index.weights(), Some(&weights));
    assert_searches_are_the_report(&index, 0.2);
}

#[test]
fn a_record_with_a_stored_id_is_weighed_in_its_place() {
    let mut index = fitted(500, 37, false);
    let schema = index.schema().clone();
    let rows = rows(500, 37);
    let mut compared = 0;
    for slot in (0..rows.len() - 60).step_by(41) {
        // The values of a record of another person, under the ID of this
        // one: it takes its place, with other values and maybe a country.
        let mut row = rows[slot + 60].clone();
        row[0].1 = rows[slot][0].1.clone();
        let replacement = record(&schema, row);
        let before = search(&index, &replacement, options(0.05));
        let before = by_id(&index, &before);
        index.upsert(vec![replacement.clone()]).unwrap();
        let after = search(&index, &replacement, options(0.05));
        assert_eq!(by_id(&index, &after), before, "{slot}");
        compared += before.len();
    }
    assert!(compared > 20, "{compared}");
    assert_searches_are_the_report(&index, 0.2);
}

#[test]
fn an_index_without_weights_gives_no_probability() {
    let schema = schema(false);
    let prepared = records(&schema, 50, 41);
    let mut index = SearchIndex::new(schema, 1000, None).unwrap();
    index.add(prepared.clone()).unwrap();
    assert!(index.weights().is_none());
    let error = index
        .search_weighted(&prepared[0], None, options(0.9), false)
        .unwrap_err();
    assert_eq!(error.code(), ErrorCode::NotFitted);
    let error = index
        .check_or_add_weighted(prepared[0].clone(), None, options(0.9), false)
        .unwrap_err();
    assert_eq!(error.code(), ErrorCode::NotFitted);

    let weights = index.fit(1).unwrap();
    index.set_weights(Some(weights)).unwrap();
    for min_probability in [0.0, -0.5, 1.5, f64::NAN] {
        let error = index
            .search_weighted(&prepared[0], None, options(min_probability), false)
            .unwrap_err();
        assert_eq!(error.code(), ErrorCode::InvalidThreshold);
        let error = index
            .check_or_add_weighted(prepared[0].clone(), None, options(min_probability), false)
            .unwrap_err();
        assert_eq!(error.code(), ErrorCode::InvalidThreshold);
    }
    assert_eq!(index.len(), prepared.len());

    // Weights of another number of fields are refused, and those kept stay.
    let mut other = index.weights().unwrap().clone();
    other.weights.fields.pop();
    let error = index.set_weights(Some(other)).unwrap_err();
    assert_eq!(error.code(), ErrorCode::SchemaMismatch);
    assert!(index.weights().is_some());
    index.set_weights(None).unwrap();
    let error = index
        .search_weighted(&prepared[0], None, options(0.9), false)
        .unwrap_err();
    assert_eq!(error.code(), ErrorCode::NotFitted);
}

#[test]
fn check_or_add_decides_by_the_weights_and_keeps_them() {
    let schema = schema(false);
    let prepared = records(&schema, 600, 43);
    // Every fourth record arrives one at a time, after the fit.
    let (later, first): (Vec<_>, Vec<_>) = prepared
        .into_iter()
        .enumerate()
        .partition(|(position, _)| position % 4 == 3);
    let mut index = SearchIndex::new(schema, 100_000, None).unwrap();
    index
        .add(first.into_iter().map(|(_, record)| record).collect())
        .unwrap();
    let weights = index.fit(3).unwrap();
    index.set_weights(Some(weights.clone())).unwrap();

    let (mut inserted, mut review, mut matched) = (0, 0, 0);
    for (_, record) in later {
        let expected = search(&index, &record, options(0.9));
        let before = index.len();
        let outcome = index
            .check_or_add_weighted(record.clone(), None, options(0.9), false)
            .unwrap();
        assert_eq!(by_id(&index, &outcome.result), by_id(&index, &expected));
        match outcome.decision {
            Decision::Inserted => {
                assert_eq!(outcome.result.total_matches, 0);
                assert_eq!(index.len(), before + 1);
                let slot = outcome.slot.unwrap();
                assert_eq!(index.store().records()[slot].id(), record.id());
                inserted += 1;
            }
            Decision::Review => {
                assert!(outcome.result.total_matches > 0 && outcome.slot.is_none());
                assert_eq!(index.len(), before);
                review += 1;
            }
            // A stored record has the same value in every field: nothing
            // is inserted, whatever that pair weighs.
            Decision::Matched => {
                assert_eq!((outcome.slot, index.len()), (None, before));
                matched += 1;
            }
        }
    }
    assert!(inserted > 50 && review > 100, "{inserted} and {review}");
    assert!(matched > 0, "{matched}");
    // The records added changed the counts, not the weights: each pair
    // still weighs what a report over the index as it is gives it.
    assert_eq!(index.weights(), Some(&weights));
    assert!(assert_searches_are_the_report(&index, 0.5) > 100);

    // A record equal to a stored one on every field is matched, whatever
    // the probability asked for.
    let mut copy = rows(600, 43).swap_remove(5);
    copy[0].1 = Value::Int(1_000_000);
    let copy = record(index.schema(), copy);
    let before = index.len();
    let outcome = index
        .check_or_add_weighted(copy, None, options(1.0), false)
        .unwrap();
    assert_eq!(outcome.decision, Decision::Matched);
    assert_eq!((outcome.slot, index.len()), (None, before));
}

#[test]
fn weights_stay_through_changes_and_compaction() {
    let mut index = fitted(300, 47, false);
    let weights = index.weights().unwrap().clone();
    let before = index.len();
    // Replacing every record leaves as many tombstones: the index compacts.
    for _ in 0..3 {
        let all: Vec<PreparedRecord> = index
            .store()
            .active_slots()
            .map(|slot| index.store().records()[slot].clone())
            .collect();
        index.upsert(all).unwrap();
    }
    assert_eq!(index.len(), before);
    assert!(index.store().len() <= 2 * before, "the index must compact");
    assert_eq!(index.weights(), Some(&weights));
    assert_searches_are_the_report(&index, 0.5);

    // Half the records removed: the weights are those learned, and say so.
    let removed: Vec<RecordId> = (0..i64::try_from(before).unwrap())
        .step_by(2)
        .map(RecordId::Int)
        .collect();
    index.remove(&removed).unwrap();
    assert_eq!(index.weights(), Some(&weights));
    assert_eq!(index.weights().unwrap().records, before);
    assert!(!weights.outgrown(before) && !weights.outgrown(before / 2));
    assert!(weights.outgrown(before / 2 - 1) && weights.outgrown(2 * before + 1));
    assert!(!weights.outgrown(2 * before));
    assert_searches_are_the_report(&index, 0.5);
}
