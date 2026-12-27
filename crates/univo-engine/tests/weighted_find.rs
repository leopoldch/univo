//! Reports by learned weights: what they find on records with planted
//! duplicates, and what must hold whatever was learned: the same pairs with
//! or without leaving lanes out, on any number of threads, within vetoes,
//! partitions and removals.

use std::collections::HashSet;

use univo_core::{
    Conflict, Exact, FieldPath, Map, PreparedRecord, RecordId, Schema, Text, TextMode, Value,
    prepare,
};
use univo_engine::{GroupOptions, SearchIndex, WeightedOptions, WeightedReport};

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
}

fn path(dotted: &str) -> FieldPath {
    FieldPath::parse(dotted).unwrap()
}

/// A name, a birth date, a city from a short list, a trade from a shorter
/// one, a contact object whose keys come and go, and a sex that never
/// differs inside a person.
fn schema() -> Schema {
    Schema::builder()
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
        )
        .build()
        .unwrap()
}

/// `persons` persons in two countries, each with one to four records: a
/// typo in the name or the date now and then, values missing, the city or
/// the trade sometimes another. Returns the records and the person of each.
fn records(schema: &Schema, persons: usize, seed: u64) -> (Vec<PreparedRecord>, Vec<usize>) {
    const CITIES: &[&str] = &["lyon", "paris", "lille", "nantes", "brest", "nice", "metz"];
    const TRADES: &[&str] = &["baker", "smith", "clerk"];
    let mut rng = Rng(seed);
    let (mut prepared, mut person_of) = (Vec::new(), Vec::new());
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
        for _ in 0..=rng.below(3) {
            let typo = |text: &str, rng: &mut Rng| {
                let mut letters: Vec<char> = text.chars().collect();
                if rng.below(3) == 0 {
                    let at = rng.below(letters.len());
                    letters[at] = ['x', '7', 'e'][rng.below(3)];
                }
                letters.into_iter().collect::<String>()
            };
            let mut entries = vec![
                (
                    "id".to_owned(),
                    Value::Int(i64::try_from(prepared.len()).unwrap()),
                ),
                ("country".to_owned(), Value::Str(country.into())),
                ("sex".to_owned(), Value::Str(sex.into())),
                ("name".to_owned(), Value::Str(typo(&name, &mut rng))),
            ];
            if rng.below(5) != 0 {
                entries.push(("birth".to_owned(), Value::Str(typo(&birth, &mut rng))));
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
            // An object: a phone of the person, a region shared by many, and
            // a note that is sometimes another, each present or not.
            let mut contact = Vec::new();
            if rng.below(3) != 0 {
                contact.push((
                    "phone".to_owned(),
                    Value::Int(i64::try_from(person).unwrap()),
                ));
            }
            if rng.below(2) != 0 {
                contact.push(("region".to_owned(), Value::Str(country.into())));
            }
            if rng.below(3) == 0 {
                let note = ["x", "y"][rng.below(2)];
                contact.push(("note".to_owned(), Value::Str(note.into())));
            }
            if !contact.is_empty() {
                entries.push(("contact".to_owned(), Value::Map(Map::new(contact).unwrap())));
            }
            prepared.push(prepare(schema, &Value::Map(Map::new(entries).unwrap())).unwrap());
            person_of.push(person);
        }
    }
    (prepared, person_of)
}

fn index(persons: usize, seed: u64) -> (SearchIndex, Vec<usize>) {
    let schema = schema();
    let (prepared, person_of) = records(&schema, persons, seed);
    let mut index = SearchIndex::new(schema, 100_000, None).unwrap();
    index.add(prepared).unwrap();
    (index, person_of)
}

fn options(min_probability: f64) -> WeightedOptions {
    WeightedOptions {
        min_probability,
        limit: usize::MAX,
        max_entries: usize::MAX,
        every_lane: false,
    }
}

fn find(index: &SearchIndex, options: WeightedOptions) -> WeightedReport {
    index
        .find_weighted(options, false, usize::MAX, usize::MAX)
        .unwrap()
}

fn on<T: Send>(threads: usize, work: impl FnOnce() -> T + Send) -> T {
    rayon::ThreadPoolBuilder::new()
        .num_threads(threads)
        .build()
        .unwrap()
        .install(work)
}

#[test]
fn planted_duplicates_are_found_and_strangers_are_not() {
    let (index, person_of) = index(1500, 3);
    let report = on(4, || find(&index, options(0.9)));
    let truth: usize = {
        let mut sizes = vec![0usize; 1500];
        for &person in &person_of {
            sizes[person] += 1;
        }
        sizes.iter().map(|size| size * (size - 1) / 2).sum()
    };
    let correct = report
        .matches
        .iter()
        .filter(|found| person_of[found.left] == person_of[found.right])
        .count();
    assert_eq!(report.total_matches, report.matches.len());
    assert!(
        correct * 100 >= report.matches.len() * 97,
        "{correct} of {}",
        report.matches.len()
    );
    // A value in four is missing and one in three has a typo: not every
    // pair can be told from a stranger.
    assert!(correct * 100 >= truth * 65, "{correct} of {truth} pairs");
    // What was learned reads as expected: agreement adds, a difference
    // removes, and a city or a trade shared by many says less than a name.
    let bits: Vec<[f64; 4]> = report
        .weights
        .fields
        .iter()
        .map(|field| field.bits)
        .collect();
    for (field, learned) in bits.iter().take(4).enumerate() {
        assert!(learned[0] > 0.0 && learned[3] < 0.0, "{field}: {learned:?}");
    }
    assert!(bits[0][0] > 5.0 && bits[1][0] > 5.0, "{bits:?}");
    assert!(
        bits[2][0] < bits[0][0] && bits[3][0] < bits[2][0],
        "{bits:?}"
    );
    assert!(report.weights.prior < -5.0);
}

#[test]
fn leaving_lanes_out_loses_no_pair() {
    let (index, _) = index(700, 11);
    let mut saved = 0;
    for min_probability in [0.01, 0.3, 0.9, 0.999, 1.0] {
        let report = on(4, || find(&index, options(min_probability)));
        let every = on(4, || {
            find(
                &index,
                WeightedOptions {
                    every_lane: true,
                    ..options(min_probability)
                },
            )
        });
        assert_eq!(report.matches, every.matches, "{min_probability}");
        assert_eq!(report.total_matches, every.total_matches);
        assert_eq!(report.weights, every.weights);
        assert!(report.candidates <= every.candidates);
        saved += every.candidates - report.candidates;
    }
    assert!(saved > 50_000, "lanes must also be left out: {saved}");
}

/// Records of texts and codes without objects, the ones a report pairs by
/// their values: short names with typos, cities from a short list, values
/// missing or blank, institutes and their acronyms, in two countries of
/// very different sizes.
fn by_value(persons: usize, seed: u64) -> SearchIndex {
    const CITIES: &[&str] = &["lyon", "lyons", "paris", "lille", "nantes", "  ", "brest"];
    const INSTITUTES: &[&str] = &[
        "national institute for occupational safety and health",
        "niosh",
        "royal observatory of upper silesia",
        "institute of rare earths",
    ];
    let schema = Schema::builder()
        .id_field(path("id"))
        .partition_by(path("country"))
        .text(path("first"), Text::default())
        .text(path("last"), Text::default())
        .text(path("birth"), Text::default())
        .text(path("city"), Text::default())
        .text(path("employer"), Text::default())
        .exact(path("code"), Exact::default())
        .exact(
            path("sex"),
            Exact {
                conflict: Conflict::Reject,
                ..Exact::default()
            },
        )
        .build()
        .unwrap();
    let mut rng = Rng(seed);
    let mut prepared = Vec::new();
    for person in 0..persons {
        let values = [
            ("first", rng.word(1 + person % 2)),
            ("last", rng.word(3)),
            (
                "birth",
                format!(
                    "{}-{:02}-{:02}",
                    1900 + rng.below(60),
                    1 + rng.below(12),
                    1 + rng.below(28)
                ),
            ),
            ("city", CITIES[rng.below(CITIES.len())].to_owned()),
            (
                "employer",
                INSTITUTES[rng.below(INSTITUTES.len())].to_owned(),
            ),
            ("code", format!("{}", rng.below(persons * 2))),
        ];
        let country = if person % 9 == 0 { "be" } else { "fr" };
        let sex = ["f", "m"][rng.below(2)];
        for _ in 0..=rng.below(3) {
            let mut entries = vec![
                (
                    "id".to_owned(),
                    Value::Int(i64::try_from(prepared.len()).unwrap()),
                ),
                ("country".to_owned(), Value::Str(country.into())),
                ("sex".to_owned(), Value::Str(sex.into())),
            ];
            for (name, value) in &values {
                let mut letters: Vec<char> = value.chars().collect();
                match rng.below(6) {
                    0 => continue,
                    1 if *name != "employer" => {
                        let at = rng.below(letters.len());
                        letters[at] = ['x', '7', 'e'][rng.below(3)];
                    }
                    _ => {}
                }
                let value = if *name == "employer" && rng.below(3) == 0 {
                    INSTITUTES[rng.below(2)].to_owned()
                } else {
                    letters.into_iter().collect()
                };
                entries.push(((*name).to_owned(), Value::Str(value)));
            }
            prepared.push(prepare(&schema, &Value::Map(Map::new(entries).unwrap())).unwrap());
        }
    }
    let mut index = SearchIndex::new(schema, 100_000, None).unwrap();
    index.add(prepared).unwrap();
    let removed: Vec<RecordId> = (0..index.len())
        .step_by(13)
        .map(|id| RecordId::Int(i64::try_from(id).unwrap()))
        .collect();
    index.remove(&removed).unwrap();
    index
}

/// Every pair `index` holds at `min_probability`, by value and by searching
/// every lane, on one thread and on four.
fn same_as_every_lane(index: &SearchIndex, min_probability: f64) -> usize {
    let every = WeightedOptions {
        every_lane: true,
        ..options(min_probability)
    };
    let every = on(4, || find(index, every));
    for report in [
        find(index, options(min_probability)),
        on(4, || find(index, options(min_probability))),
    ] {
        assert_eq!(report.matches, every.matches, "{min_probability}");
        assert_eq!(report.total_matches, every.total_matches);
        assert!(!report.candidate_truncated);
    }
    every.total_matches
}

#[test]
fn pairs_by_value_are_those_of_every_lane() {
    let mut found = 0;
    for seed in [5, 17, 40, 41, 42] {
        let index = by_value(90, seed);
        for min_probability in [1e-6, 0.3, 0.9, 1.0] {
            found += same_as_every_lane(&index, min_probability);
        }
    }
    assert!(found > 1_000, "{found}");
}

/// The records of `index` that are not removed, in two sources of which the
/// first has one record in `share`; the same IDs come back in both.
fn linked(index: &SearchIndex, share: usize) -> SearchIndex {
    let records = index.store().active_slots();
    let records = records.map(|slot| index.store().records()[slot].clone());
    let (mut first, mut second) = (Vec::new(), Vec::new());
    for (place, record) in records.enumerate() {
        if place % share == 0 {
            first.push(record);
        } else {
            second.push(record);
        }
    }
    let mut both = SearchIndex::new(index.schema().clone(), 100_000, None).unwrap();
    both.add(first).unwrap();
    both.begin_second_source();
    both.add(second).unwrap();
    both
}

#[test]
fn linked_sources_give_the_pairs_of_every_lane_across_them() {
    let mut found = 0;
    for (seed, share, minimums) in [(5, 2, &[0.3, 0.9][..]), (40, 6, &[0.3]), (41, 1, &[0.9])] {
        let alone = by_value(90, seed);
        let index = linked(&alone, share);
        let second = index.len().div_ceil(share);
        for &min_probability in minimums {
            found += same_as_every_lane(&index, min_probability);
            let options = options(min_probability);
            let report = find(&index, options);
            let across = |left: usize, right: usize| left < second && right >= second;
            assert!(report.matches.iter().all(|m| across(m.left, m.right)));
            let oracle = index
                .find_weighted(options, true, usize::MAX, usize::MAX)
                .unwrap();
            assert_eq!(report.matches, oracle.matches);
        }
    }
    assert!(found > 100, "{found}");
}

#[test]
fn a_low_minimum_keeps_pairs_that_agree_on_no_field() {
    // Names alike by their letters and apart by their numbers: the lanes
    // propose them, and their level is `Different`.
    let schema = Schema::builder()
        .id_field(path("id"))
        .text(path("name"), Text::default())
        .exact(path("code"), Exact::default())
        .build()
        .unwrap();
    let mut found = 0;
    for seed in 1..4 {
        let mut rng = Rng(seed);
        let prepared = (0..80).map(|id| {
            let shop = ["store", "shop north", "main depot"][rng.below(3)];
            let entries = vec![
                ("id".to_owned(), Value::Int(id)),
                (
                    "name".to_owned(),
                    Value::Str(format!("{shop} {}", 10 + rng.below(40))),
                ),
                ("code".to_owned(), Value::Str(format!("{}", rng.below(30)))),
            ];
            prepare(&schema, &Value::Map(Map::new(entries).unwrap())).unwrap()
        });
        let prepared = prepared.collect();
        let mut index = SearchIndex::new(schema.clone(), 100, None).unwrap();
        index.add(prepared).unwrap();
        for min_probability in [1e-9, 1e-3, 0.01, 0.05, 0.1, 0.2, 0.5] {
            found += same_as_every_lane(&index, min_probability);
        }
    }
    assert!(found > 500, "{found}");
}

#[test]
fn acronyms_are_alike_values_too() {
    // Each institute under its full name and its acronym, which share no
    // trigram: only the acronyms propose the pair, as the towns are few.
    let schema = Schema::builder()
        .id_field(path("id"))
        .text(path("name"), Text::default())
        .exact(path("town"), Exact::default())
        .exact(path("year"), Exact::default())
        .build()
        .unwrap();
    let mut rng = Rng(77);
    let mut prepared = Vec::new();
    for _ in 0..400 {
        let words: Vec<String> = (0..6)
            .map(|_| {
                let first = char::from(b'a' + u8::try_from(rng.below(26)).unwrap());
                format!("{first}{}", rng.word(2))
            })
            .collect();
        let acronym: String = words
            .iter()
            .filter_map(|word| word.chars().next())
            .collect();
        let (town, year) = (rng.below(30), rng.below(40));
        for name in [words.join(" "), acronym] {
            let entries = vec![
                (
                    "id".to_owned(),
                    Value::Int(i64::try_from(prepared.len()).unwrap()),
                ),
                ("name".to_owned(), Value::Str(name)),
                ("town".to_owned(), Value::Int(i64::try_from(town).unwrap())),
                ("year".to_owned(), Value::Int(i64::try_from(year).unwrap())),
            ];
            prepared.push(prepare(&schema, &Value::Map(Map::new(entries).unwrap())).unwrap());
        }
    }
    let mut index = SearchIndex::new(schema, 1_000, None).unwrap();
    index.add(prepared).unwrap();
    assert!(same_as_every_lane(&index, 0.5) >= 390);
}

#[test]
fn joined_values_give_the_pairs_of_every_lane() {
    // Large enough for the lanes of a field to be sampled and shared out.
    let index = by_value(2_700, 3);
    let every = WeightedOptions {
        every_lane: true,
        ..options(0.9)
    };
    let (report, every) = on(8, || (find(&index, options(0.9)), find(&index, every)));
    assert_eq!(report.matches, every.matches);
    assert!(every.total_matches > 1_000, "{}", every.total_matches);
}

/// Persons with a name and a description of up to 200 characters, both
/// compared by edit distance, with typos.
fn described(persons: usize, seed: u64) -> SearchIndex {
    let edit = Text {
        mode: TextMode::Edit,
        ..Text::default()
    };
    let schema = Schema::builder()
        .text(path("name"), edit)
        .text(path("about"), edit)
        .build()
        .unwrap();
    let mut rng = Rng(seed);
    let mut prepared = Vec::new();
    for person in 0..persons {
        let name = format!("{} {}", rng.word(2), rng.word(3));
        let about: Vec<String> = (0..2 + person % 25).map(|_| rng.word(3)).collect();
        for _ in 0..=rng.below(3) {
            let entries = [("name", &name), ("about", &about.join(" "))].map(|(field, text)| {
                let mut letters: Vec<char> = text.chars().collect();
                for _ in 0..rng.below(1 + letters.len() / 14) {
                    let at = rng.below(letters.len());
                    letters[at] = 'x';
                }
                (field.to_owned(), Value::Str(letters.into_iter().collect()))
            });
            let record = Value::Map(Map::new(entries.into()).unwrap());
            prepared.push(prepare(&schema, &record).unwrap());
        }
    }
    let mut index = SearchIndex::new(schema, 100_000, None).unwrap();
    index.add(prepared).unwrap();
    index
}

#[test]
fn texts_compared_by_edit_distance_are_all_found_whatever_their_length() {
    let index = described(80, 23);
    let all = index.find_weighted(options(0.9), true, usize::MAX, usize::MAX);
    let all = all.unwrap();
    assert!(all.total_matches > 50, "{}", all.total_matches);
    assert_eq!(on(4, || find(&index, options(0.9))).matches, all.matches);
    same_as_every_lane(&index, 0.9);
}

#[test]
fn a_work_limit_still_searches_record_by_record() {
    let index = by_value(500, 8);
    let report = find(
        &index,
        WeightedOptions {
            max_entries: 3,
            ..options(0.9)
        },
    );
    assert!(report.candidate_truncated);
}

#[test]
fn the_report_does_not_depend_on_the_threads() {
    let (index, _) = index(900, 5);
    let alone = find(&index, options(0.5));
    assert!(alone.total_matches > 300, "{}", alone.total_matches);
    for threads in [1, 3, 8] {
        let report = on(threads, || find(&index, options(0.5)));
        assert_eq!(report, alone, "{threads}");
    }
}

#[test]
fn matches_are_the_heaviest_within_the_limit() {
    let (index, _) = index(600, 9);
    let all = find(&index, options(0.2));
    assert!(all.matches.len() > 200);
    for found in &all.matches {
        let bits: f64 = found.bits.iter().flatten().sum();
        assert!((bits - found.weight).abs() < 1e-9);
        assert!((0.2..=1.0).contains(&found.probability));
        assert_eq!(found.probability, all.weights.probability(found.weight));
        assert!(found.left < found.right);
    }
    assert!(
        all.matches
            .windows(2)
            .all(|pair| pair[0].weight >= pair[1].weight)
    );
    for limit in [0, 1, 50] {
        let limited = on(4, || {
            find(
                &index,
                WeightedOptions {
                    limit,
                    ..options(0.2)
                },
            )
        });
        assert_eq!(limited.matches, all.matches[..limit]);
        assert_eq!(limited.total_matches, all.total_matches);
    }
}

#[test]
fn vetoes_partitions_and_removals_hold() {
    let (mut index, person_of) = index(800, 21);
    let removed: Vec<RecordId> = (0..i64::try_from(person_of.len()).unwrap())
        .step_by(7)
        .map(RecordId::Int)
        .collect();
    index.remove(&removed).unwrap();
    let records = index.store().records();
    let report = on(4, || find(&index, options(0.01)));
    assert!(report.total_matches > 200);
    let mut seen = HashSet::new();
    for found in &report.matches {
        let (left, right) = (&records[found.left], &records[found.right]);
        assert!(index.store().is_active(found.left) && index.store().is_active(found.right));
        assert_eq!(left.partition(), right.partition());
        // The sex is the last field: a difference is a veto.
        assert!(!found.comparison.fields[5].veto && !found.comparison.vetoed);
        assert!(seen.insert((found.left, found.right)));
    }
}

#[test]
fn a_minimum_outside_the_unit_interval_is_refused() {
    let (index, _) = index(20, 1);
    for min_probability in [0.0, -0.5, 1.5, f64::NAN] {
        let error = index
            .find_weighted(options(min_probability), false, usize::MAX, usize::MAX)
            .unwrap_err();
        assert_eq!(error.code(), univo_core::ErrorCode::InvalidThreshold);
    }
    // The budgets of `find` apply before any work.
    let error = index
        .find_weighted(options(0.5), true, 10, usize::MAX)
        .unwrap_err();
    assert_eq!(error.code(), univo_core::ErrorCode::PairLimit);
}

#[test]
fn an_exhaustive_report_weighs_every_pair() {
    let (index, person_of) = index(150, 13);
    let report = index
        .find_weighted(options(0.9), true, usize::MAX, usize::MAX)
        .unwrap();
    let correct = report
        .matches
        .iter()
        .filter(|found| person_of[found.left] == person_of[found.right])
        .count();
    assert!(correct > 100 && correct * 100 >= report.matches.len() * 95);
    // Every pair of each partition was scored, vetoed ones included.
    let half = |country: usize| person_of.iter().filter(|&&p| p % 2 == country).count();
    let pairs = |records: usize| records * (records - 1) / 2;
    assert_eq!(report.candidates, pairs(half(0)) + pairs(half(1)));
    assert!(index.is_empty() || !report.weights.fields.is_empty());
    // It decides by the weights of the default mode, so it is its reference.
    assert_eq!(report.weights, find(&index, options(0.9)).weights);
}

#[test]
fn an_empty_index_gives_an_empty_report() {
    let index = SearchIndex::new(schema(), 10, None).unwrap();
    let report = find(&index, options(0.5));
    assert!(report.matches.is_empty() && report.total_matches == 0);
    assert_eq!(report.weights.fields.len(), 6);
}

fn grouping(max_group_size: usize) -> GroupOptions {
    GroupOptions {
        min_score: 0.0,
        max_entries: usize::MAX,
        exhaustive: false,
        max_group_size,
        max_pairs: usize::MAX,
        max_exhaustive_pairs: usize::MAX,
        max_semantic_comparisons: usize::MAX,
    }
}

/// Persons of up to nine records, from few names, dates and towns: fields
/// missing often, and a sex missing or wrong now and then, so that chains of
/// pairs cross persons, vetoes and size limits. A first name is never
/// missing: any two records have evidence.
fn families(persons: usize, seed: u64) -> (Schema, SearchIndex) {
    let reject = Exact {
        conflict: Conflict::Reject,
        ..Exact::default()
    };
    let schema = Schema::builder()
        .text(path("first"), Text::default())
        .text(path("last"), Text::default())
        .text(path("born"), Text::default())
        .text(path("town"), Text::default())
        .exact(path("sex"), reject)
        .build()
        .unwrap();
    let mut rng = Rng(seed);
    let firsts: Vec<String> = (0..12).map(|_| rng.word(2)).collect();
    let lasts: Vec<String> = (0..25).map(|_| rng.word(3)).collect();
    let towns: Vec<String> = (0..8).map(|_| rng.word(4)).collect();
    let mut prepared = Vec::new();
    for _ in 0..persons {
        let first = &firsts[rng.below(firsts.len())];
        let last = &lasts[rng.below(lasts.len())];
        let town = &towns[rng.below(towns.len())];
        let born = format!(
            "19{}-0{}-1{}",
            10 + rng.below(80),
            1 + rng.below(9),
            rng.below(9)
        );
        let sex = rng.below(2);
        for _ in 0..=rng.below(9) {
            let mut entries = vec![("first".to_owned(), Value::Str(first.clone()))];
            for (name, value) in [("last", last), ("born", &born), ("town", town)] {
                if rng.below(5) > 1 {
                    let typo = if rng.below(4) == 0 { "x" } else { "" };
                    entries.push((name.to_owned(), Value::Str(format!("{value}{typo}"))));
                }
            }
            if rng.below(2) == 0 {
                let sex = if rng.below(10) == 0 { 1 - sex } else { sex };
                entries.push(("sex".to_owned(), Value::Str(["f", "m"][sex].into())));
            }
            prepared.push(prepare(&schema, &Value::Map(Map::new(entries).unwrap())).unwrap());
        }
    }
    let mut index = SearchIndex::new(schema.clone(), 10_000, None).unwrap();
    index.add(prepared).unwrap();
    (schema, index)
}

/// The rule of [`SearchIndex::entities`] written plainly over the
/// probability of every pair, `None` for a pair that must stay apart.
fn plain_entities(
    pairs: &[(usize, usize, f64)],
    probability: &dyn Fn(usize, usize) -> Option<f64>,
    cohesion: f64,
    max_group_size: usize,
) -> Vec<(Vec<usize>, f64)> {
    let mut groups: Vec<Vec<usize>> = Vec::new();
    for &(left, right, _) in pairs {
        let mut take = |slot: usize| {
            let at = groups.iter().position(|group| group.contains(&slot));
            at.map_or_else(|| vec![slot], |at| groups.swap_remove(at))
        };
        let first = take(left);
        if first.contains(&right) {
            groups.push(first);
            continue;
        }
        let second = take(right);
        let across: Option<Vec<f64>> = first
            .iter()
            .flat_map(|&a| second.iter().map(move |&b| (a, b)))
            .map(|(a, b)| probability(a.min(b), a.max(b)))
            .collect();
        let likely = across.is_some_and(|across| {
            across.iter().sum::<f64>() >= cohesion * f64::from(u32::try_from(across.len()).unwrap())
        });
        if likely && first.len() + second.len() <= max_group_size {
            groups.push([first, second].concat());
        } else {
            groups.push(first);
            groups.push(second);
        }
    }
    groups.retain(|group| group.len() > 1);
    let mut groups: Vec<_> = groups
        .into_iter()
        .map(|mut group| {
            group.sort_unstable();
            let mut inside = Vec::new();
            for (at, &a) in group.iter().enumerate() {
                inside.extend(group[at + 1..].iter().map(|&b| probability(a, b).unwrap()));
            }
            let mean = inside.iter().sum::<f64>() / f64::from(u32::try_from(inside.len()).unwrap());
            (group, mean)
        })
        .collect();
    groups.sort_unstable_by_key(|(group, _)| group[0]);
    groups
}

#[test]
fn entities_follow_the_rule_on_every_number_of_threads() {
    let (mut split, mut below, mut full) = (0, 0, 0);
    for (seed, max_group_size) in [(3, 100), (8, 100), (21, 4)] {
        let (schema, index) = families(45, seed);
        let records = index.store().records();
        // The probability of every pair, from an exhaustive report. A pair
        // it leaves out is vetoed by the sex.
        let every = index
            .find_weighted(options(f64::MIN_POSITIVE), true, usize::MAX, usize::MAX)
            .unwrap();
        let known: std::collections::HashMap<(usize, usize), f64> = every
            .matches
            .iter()
            .map(|found| ((found.left, found.right), found.probability))
            .collect();
        for min_probability in [0.05, 0.9] {
            let pairs: Vec<_> = find(&index, options(min_probability))
                .matches
                .iter()
                .map(|found| (found.left, found.right, found.probability))
                .collect();
            let expected = plain_entities(
                &pairs,
                &|a, b| known.get(&(a, b)).copied(),
                min_probability.min(0.2),
                max_group_size,
            );
            let mut reports = [1, 4].map(|threads| {
                on(threads, || {
                    index.entities(min_probability, grouping(max_group_size))
                })
                .unwrap()
                .0
            });
            assert_eq!(reports[0], reports[1]);
            let report = std::mem::take(&mut reports[0]);
            assert_eq!(report.qualifying_pairs, pairs.len());
            assert_eq!(report.groups.len(), expected.len());
            let mut group_of = vec![usize::MAX; records.len()];
            for (number, (group, (members, mean))) in
                report.groups.iter().zip(&expected).enumerate()
            {
                assert_eq!(&group.members, members);
                assert!((group.probability.unwrap() - mean).abs() < 1e-9);
                full += usize::from(members.len() == max_group_size);
                let mut lowest = 1.0f32;
                for (at, &a) in members.iter().enumerate() {
                    group_of[a] = number;
                    for &b in &members[at + 1..] {
                        let compared =
                            univo_core::compare(&schema, &records[a], &records[b]).unwrap();
                        let compared = compared.expect("one partition");
                        assert!(!compared.vetoed, "{a} {b}");
                        lowest = lowest.min(compared.score.unwrap_or(1.0));
                        below += usize::from(known[&(a, b)] < min_probability);
                    }
                }
                assert!((group.min_score - lowest).abs() < 1e-6);
            }
            let apart = pairs
                .iter()
                .filter(|(a, b, _)| group_of[*a] == usize::MAX || group_of[*a] != group_of[*b])
                .count();
            assert_eq!(report.split_pairs, apart);
            split += apart;
        }
    }
    // Each clause of the rule is met: groups with a pair below the minimum,
    // pairs refused, groups at their size limit.
    assert!(
        split > 10 && below > 10 && full > 10,
        "{split} {below} {full}"
    );
}

#[test]
fn entities_hold_no_more_pairs_than_allowed() {
    let (index, _) = index(200, 5);
    let pairs = find(&index, options(0.5)).total_matches;
    let limited = |max_pairs| {
        index.entities(
            0.5,
            GroupOptions {
                max_pairs,
                ..grouping(100)
            },
        )
    };
    assert_eq!(limited(pairs).unwrap().0.qualifying_pairs, pairs);
    for max_pairs in [0, pairs - 1] {
        let error = limited(max_pairs).unwrap_err();
        assert_eq!(error.code(), univo_core::ErrorCode::GroupPairLimit);
    }
    for wrong in [0.0, 1.5, f64::NAN] {
        assert!(index.entities(wrong, grouping(100)).is_err());
    }
}

/// The true answer for the pairs of a report.
fn answers(report: &WeightedReport, person_of: &[usize]) -> Vec<(RecordId, RecordId, bool)> {
    let id = |slot: usize| RecordId::Int(i64::try_from(slot).unwrap());
    let pairs = report.matches.iter();
    pairs
        .map(|found| {
            let same = person_of[found.left] == person_of[found.right];
            (id(found.left), id(found.right), same)
        })
        .collect()
}

#[test]
fn labelled_reports_lose_no_pair_and_do_not_depend_on_threads() {
    let (mut index, person_of) = index(150, 41);
    let plain = find(&index, options(0.5));
    let mut labels = Vec::new();
    for _ in 0..4 {
        let asked = index.suggest(10, usize::MAX).unwrap();
        assert_eq!(asked.matches.len(), 10);
        labels.extend(answers(&asked, &person_of));
        assert_eq!(index.set_labels(&labels).unwrap().left_out, 0);
    }
    // No pair is asked twice.
    let pairs: HashSet<_> = labels
        .iter()
        .map(|(left, right, _)| (left, right))
        .collect();
    assert_eq!(pairs.len(), 40);
    assert!(labels.iter().any(|label| label.2) && labels.iter().any(|label| !label.2));

    for minimum in [0.05, 0.5] {
        let found = find(&index, options(minimum));
        assert_ne!(found.weights, plain.weights);
        let every = WeightedOptions {
            every_lane: true,
            ..options(minimum)
        };
        assert_eq!(found.matches, find(&index, every).matches, "{minimum}");
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(4)
            .build()
            .unwrap();
        assert_eq!(
            found,
            pool.install(|| find(&index, options(minimum))),
            "{minimum}"
        );
        let asked = index.suggest(25, usize::MAX).unwrap();
        assert_eq!(
            asked,
            pool.install(|| index.suggest(25, usize::MAX).unwrap())
        );
    }
    // Without labels again, the first report.
    index.set_labels(&[]).unwrap();
    assert_eq!(find(&index, options(0.5)), plain);
}

#[test]
fn fewer_suggestions_are_the_first_of_more() {
    let (index, _) = index(150, 41);
    let suggested = |limit| index.suggest(limit, usize::MAX).unwrap().matches;
    let all = suggested(usize::MAX);
    let pairs: HashSet<_> = all.iter().map(|found| (found.left, found.right)).collect();
    assert_eq!(pairs.len(), all.len());
    assert!(all.len() > 500);
    for limit in [1, 2, 3, 10, 100, 500] {
        assert_eq!(suggested(limit), all[..limit]);
    }
}

#[test]
fn labels_that_cannot_be_used_are_counted_or_refused() {
    let (mut index, person_of) = index(100, 43);
    let id = |id: i64| RecordId::Int(id);
    let countries: Vec<bool> = person_of.iter().map(|person| person % 2 == 0).collect();
    let abroad = countries
        .iter()
        .position(|&country| country != countries[0])
        .unwrap();
    let abroad = i64::try_from(abroad).unwrap();
    let absent = (id(0), id(1_000_000), true);
    // Another sex in the same country: a veto.
    let sex = |slot: usize| index.store().records()[slot].fields()[5].value_key();
    let vetoed = (0..person_of.len())
        .find(|&slot| countries[slot] == countries[0] && sex(slot) != sex(0))
        .unwrap();
    let vetoed = i64::try_from(vetoed).unwrap();
    let left_out = [
        absent,
        (id(0), id(abroad), false),
        (id(0), id(vetoed), true),
    ];
    let plain = find(&index, options(0.5));
    let used = index.set_labels(&left_out).unwrap();
    assert_eq!((used.left_out, used.same + used.different), (3, 0));
    assert_eq!(find(&index, options(0.5)), plain);
    let asked = index.suggest(1, usize::MAX).unwrap();
    let (left, right, same) = answers(&asked, &person_of).remove(0);
    for wrong in [
        vec![(id(3), id(3), true)],
        vec![(left.clone(), right.clone(), same), (right, left, !same)],
    ] {
        let error = index.set_labels(&wrong).unwrap_err();
        assert_eq!(error.code().as_str(), "parameter.invalid_option");
    }
}

#[test]
fn labels_of_two_sources_name_a_record_of_each() {
    // The same records on both sides, so that every ID names two of them.
    let schema = schema();
    let (prepared, person_of) = records(&schema, 100, 47);
    let count = prepared.len();
    let mut index = SearchIndex::new(schema, 100_000, None).unwrap();
    index.add(prepared.clone()).unwrap();
    index.begin_second_source();
    index.add(prepared).unwrap();
    let asked = index.suggest(10, usize::MAX).unwrap();
    let id = |slot: usize| RecordId::Int(i64::try_from(slot % count).unwrap());
    let mut labels = Vec::new();
    for found in &asked.matches {
        assert!(found.left < count && found.right >= count);
        let same = person_of[found.left] == person_of[found.right - count];
        labels.push((id(found.left), id(found.right), same));
    }
    assert_eq!(index.set_labels(&labels).unwrap().left_out, 0);
    let again = index.suggest(100_000, usize::MAX).unwrap();
    let pairs = |report: &WeightedReport| -> HashSet<_> {
        let pairs = report.matches.iter();
        pairs.map(|found| (found.left, found.right)).collect()
    };
    assert!(pairs(&asked).is_disjoint(&pairs(&again)));
    // A record and its copy in the other source, of one ID.
    let used = index.set_labels(&[(id(0), id(0), true)]).unwrap();
    assert_eq!((used.left_out, used.same), (0, 1));
}
