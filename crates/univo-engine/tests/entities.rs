//! Proposed entities: what one wrong link does to them, and what must hold
//! on any records: every promise of an entity checked again from the pairs
//! of `find_weighted`, on any number of threads.

use std::collections::{HashMap, HashSet};

use univo_core::{
    Conflict, ErrorCode, Exact, FieldPath, Map, PreparedRecord, RecordId, Schema, Text, Value,
    prepare, vetoed,
};
use univo_engine::{EntityOptions, EntityReport, SearchIndex, WeightedOptions};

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

fn schema() -> Schema {
    Schema::builder()
        .id_field(path("id"))
        .partition_by(path("country"))
        .text(path("name"), Text::default())
        .text(path("birth"), Text::default())
        .text(path("street"), Text::default())
        .exact(path("email"), Exact::default())
        .exact(path("phone"), Exact::default())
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

/// Records under construction, with what each one describes.
struct Table {
    schema: Schema,
    rng: Rng,
    records: Vec<PreparedRecord>,
    person_of: Vec<usize>,
}

#[derive(Clone)]
struct Person {
    name: String,
    birth: String,
    street: String,
    email: String,
    phone: String,
    sex: &'static str,
    country: &'static str,
}

impl Table {
    fn new(seed: u64) -> Self {
        Self {
            schema: schema(),
            rng: Rng(seed),
            records: Vec::new(),
            person_of: Vec::new(),
        }
    }

    fn person(&mut self) -> Person {
        let rng = &mut self.rng;
        Person {
            name: format!("{} {}", rng.word(3), rng.word(3)),
            birth: format!(
                "{}-{:02}-{:02}",
                1800 + rng.below(150),
                1 + rng.below(12),
                1 + rng.below(28)
            ),
            street: rng.word(4),
            email: format!("{}@example.org", rng.word(5)),
            phone: format!("{:07}", rng.below(10_000_000)),
            sex: ["f", "m"][rng.below(2)],
            country: "fr",
        }
    }

    /// Adds a record with the given values, `None` when missing.
    fn add(&mut self, person: usize, country: &str, values: [(&str, Option<&str>); 6]) -> usize {
        let slot = self.records.len();
        let mut entries = vec![
            ("id".to_owned(), Value::Int(i64::try_from(slot).unwrap())),
            ("country".to_owned(), Value::Str(country.into())),
        ];
        for (field, value) in values {
            if let Some(value) = value {
                entries.push((field.to_owned(), Value::Str(value.into())));
            }
        }
        let record = Value::Map(Map::new(entries).unwrap());
        self.records.push(prepare(&self.schema, &record).unwrap());
        self.person_of.push(person);
        slot
    }

    /// `persons` persons with one to five records each. A record misses
    /// values, has typos, has the phone of the person before one time in
    /// `shared`, and one time in thirty the other sex.
    fn people(&mut self, persons: usize, shared: usize) {
        let mut before: Option<Person> = None;
        for number in 0..persons {
            let mut person = self.person();
            person.country = ["fr", "be"][number / 2 % 2];
            for _ in 0..=self.rng.below(5) {
                let rng = &mut self.rng;
                let mut typo = |text: &str| {
                    let mut letters: Vec<char> = text.chars().collect();
                    if rng.below(4) == 0 {
                        let at = rng.below(letters.len());
                        letters[at] = ['x', '7', 'e'][rng.below(3)];
                    }
                    letters.into_iter().collect::<String>()
                };
                let (name, birth) = (typo(&person.name), typo(&person.birth));
                let phone = match &before {
                    Some(before) if self.rng.below(shared) == 0 => before.phone.clone(),
                    _ => person.phone.clone(),
                };
                let sex = match self.rng.below(30) {
                    0 if person.sex == "f" => "m",
                    0 => "f",
                    _ => person.sex,
                };
                let mut given = |chances: usize| self.rng.below(chances) != 0;
                let values = [
                    ("name", given(6).then_some(name.as_str())),
                    ("birth", given(4).then_some(birth.as_str())),
                    ("street", given(2).then_some(person.street.as_str())),
                    ("email", given(3).then_some(person.email.as_str())),
                    ("phone", given(3).then_some(phone.as_str())),
                    ("sex", given(3).then_some(sex)),
                ];
                self.add(number, person.country, values);
            }
            before = Some(person);
        }
    }

    /// A person of `count` records with every value but the phone.
    fn complete(&mut self, number: usize, person: &Person, count: usize) -> Vec<usize> {
        (0..count)
            .map(|_| {
                let values = [
                    ("name", Some(person.name.as_str())),
                    ("birth", Some(person.birth.as_str())),
                    ("street", Some(person.street.as_str())),
                    ("email", Some(person.email.as_str())),
                    ("phone", None),
                    ("sex", None),
                ];
                self.add(number, person.country, values)
            })
            .collect()
    }

    fn index(self) -> (SearchIndex, Vec<usize>) {
        let mut index = SearchIndex::new(self.schema, 100_000, None).unwrap();
        index.add(self.records).unwrap();
        (index, self.person_of)
    }
}

fn options() -> EntityOptions {
    EntityOptions {
        min_probability: 0.5,
        min_completeness: 0.3,
        max_entity_size: 100,
        max_pairs: 1_000_000,
        limit: usize::MAX,
        max_entries: usize::MAX,
        exhaustive: false,
        max_exhaustive_pairs: usize::MAX,
        max_semantic_comparisons: usize::MAX,
    }
}

fn on<T: Send>(threads: usize, work: impl FnOnce() -> T + Send) -> T {
    rayon::ThreadPoolBuilder::new()
        .num_threads(threads)
        .build()
        .unwrap()
        .install(work)
}

/// Pairs reaching the minimum probability, from `find_weighted`.
fn links(index: &SearchIndex, min_probability: f64) -> HashMap<(usize, usize), f64> {
    let options = WeightedOptions {
        min_probability,
        limit: usize::MAX,
        max_entries: usize::MAX,
        every_lane: false,
    };
    let report = index.find_weighted(options, false, usize::MAX, usize::MAX);
    let matches = report.unwrap().matches.into_iter();
    matches
        .map(|found| ((found.left, found.right), found.probability))
        .collect()
}

fn entity_of(report: &EntityReport) -> HashMap<usize, usize> {
    let mut of = HashMap::new();
    for (number, entity) in report.entities.iter().enumerate() {
        for &slot in &entity.members {
            assert!(of.insert(slot, number).is_none(), "{slot} is in two");
        }
    }
    of
}

/// Checks every promise of a report against the pairs of `find_weighted`.
fn check(index: &SearchIndex, options: EntityOptions, report: &EntityReport) {
    let links = links(index, options.min_probability);
    let records = index.store().records();
    let entity_of = entity_of(report);
    for entity in &report.entities {
        let members = &entity.members;
        assert!((2..=options.max_entity_size).contains(&members.len()));
        assert!(members.is_sorted());
        let mut inside = Vec::new();
        for (at, &left) in members.iter().enumerate() {
            assert!(index.store().is_active(left));
            for &right in &members[at + 1..] {
                let (a, b) = (&records[left], &records[right]);
                assert_eq!(a.partition(), b.partition());
                assert!(!vetoed(index.schema(), a, b).unwrap(), "{left} {right}");
                if let Some(&probability) = links.get(&(left, right)) {
                    inside.push((left, right, probability));
                }
            }
        }
        #[allow(clippy::cast_precision_loss)]
        let completeness = inside.len() as f64 / (members.len() * (members.len() - 1) / 2) as f64;
        assert!((entity.completeness - completeness).abs() < 1e-12);
        assert!(completeness >= options.min_completeness, "{completeness}");
        let weakest = inside.iter().map(|link| link.2).fold(1.0, f64::min);
        assert!((entity.min_probability - weakest).abs() < 1e-15);
        // In one piece by its links.
        let mut reached = HashSet::from([members[0]]);
        while let Some(&(left, right, _)) = inside
            .iter()
            .find(|(left, right, _)| reached.contains(left) != reached.contains(right))
        {
            reached.extend([left, right]);
        }
        assert_eq!(reached.len(), members.len());
    }
    assert!(report.entities.is_sorted_by_key(|entity| entity.members[0]));
    let split: HashSet<(usize, usize)> = links
        .keys()
        .filter(|(left, right)| {
            let held = entity_of.get(left);
            held.is_none() || held != entity_of.get(right)
        })
        .copied()
        .collect();
    assert_eq!(report.qualifying_pairs, links.len());
    assert_eq!(report.split_pairs, split.len());
    let given: HashSet<_> = report.split.iter().map(|p| (p.left, p.right)).collect();
    assert_eq!(given.len(), report.split.len());
    if options.limit >= split.len() {
        assert_eq!(given, split);
    } else {
        assert!(given.is_subset(&split) && given.len() == options.limit);
    }
    assert!(report.split.is_sorted_by(|a, b| a.weight >= b.weight));
}

#[test]
fn one_wrong_link_does_not_join_two_entities_of_ten() {
    let mut table = Table::new(5);
    table.people(200, usize::MAX);
    let (ada, bob) = (table.person(), table.person());
    let mut first = table.complete(200, &ada, 9);
    let mut second = table.complete(201, &bob, 9);
    // The tenth records share a phone and compare on nothing else, as two
    // people of one house whose records are incomplete.
    let shared = Some("5550001");
    let of_ada = [
        ("name", Some(ada.name.as_str())),
        ("birth", None),
        ("street", None),
        ("email", Some(ada.email.as_str())),
        ("phone", shared),
        ("sex", None),
    ];
    let of_bob = [
        ("name", None),
        ("birth", Some(bob.birth.as_str())),
        ("street", Some(bob.street.as_str())),
        ("email", None),
        ("phone", shared),
        ("sex", None),
    ];
    first.push(table.add(200, "fr", of_ada));
    second.push(table.add(201, "fr", of_bob));
    let (index, _) = table.index();

    let links = links(&index, 0.5);
    let across: Vec<_> = links
        .keys()
        .filter(|(left, right)| first.contains(left) && second.contains(right))
        .collect();
    assert_eq!(across, [&(first[9], second[9])]);
    let true_links = |of: &[usize]| {
        let inside = |(left, right): &&(usize, usize)| of.contains(left) && of.contains(right);
        links.keys().filter(inside).count()
    };
    assert_eq!((true_links(&first), true_links(&second)), (45, 45));
    // Following every link would make one entity of the twenty records.
    let report = index.entities(options()).unwrap();
    check(&index, options(), &report);
    let members: Vec<_> = report.entities.iter().map(|e| &e.members).collect();
    assert!(members.contains(&&first) && members.contains(&&second));
    assert!(
        report
            .split
            .iter()
            .any(|pair| (pair.left, pair.right) == (first[9], second[9]))
    );
}

#[test]
fn entities_keep_their_promises() {
    for seed in [3, 17] {
        let mut table = Table::new(seed);
        table.people(300, 6);
        let (mut index, person_of) = table.index();
        let removed: Vec<RecordId> = (0..i64::try_from(person_of.len()).unwrap())
            .step_by(11)
            .map(RecordId::Int)
            .collect();
        index.remove(&removed).unwrap();
        for changed in [
            options(),
            EntityOptions {
                min_completeness: 0.05,
                min_probability: 0.05,
                ..options()
            },
            EntityOptions {
                min_completeness: 1.0,
                ..options()
            },
            EntityOptions {
                max_entity_size: 3,
                limit: 7,
                ..options()
            },
        ] {
            let report = on(4, || index.entities(changed)).unwrap();
            assert!(report.entities.len() > 100 && report.split_pairs > 7);
            check(&index, changed, &report);
        }
        // Most pairs inside entities are of one person.
        let report = index.entities(options()).unwrap();
        let (mut right, mut wrong) = (0, 0);
        for entity in &report.entities {
            for (at, &left) in entity.members.iter().enumerate() {
                for &other in &entity.members[at + 1..] {
                    if person_of[left] == person_of[other] {
                        right += 1;
                    } else {
                        wrong += 1;
                    }
                }
            }
        }
        assert!(right > 20 * wrong, "{right} right, {wrong} wrong");
    }
}

#[test]
fn entities_do_not_depend_on_the_threads() {
    let mut table = Table::new(8);
    table.people(900, 6);
    let (index, _) = table.index();
    let alone = index.entities(options()).unwrap();
    for threads in [1, 3, 8] {
        let report = on(threads, || index.entities(options())).unwrap();
        assert_eq!(report, alone, "{threads}");
    }
}

#[test]
fn a_veto_keeps_apart_what_a_third_record_links() {
    let mut table = Table::new(12);
    table.people(500, usize::MAX);
    let person = table.person();
    let values = |sex| {
        [
            ("name", Some(person.name.as_str())),
            ("birth", Some(person.birth.as_str())),
            ("street", Some(person.street.as_str())),
            ("email", Some(person.email.as_str())),
            ("phone", Some(person.phone.as_str())),
            ("sex", sex),
        ]
    };
    let slots = [Some("f"), Some("f"), None, Some("m"), Some("m")]
        .map(|sex| table.add(500, "fr", values(sex)));
    let (index, _) = table.index();
    // The record without a sex matches the four others, fully.
    let report = index.entities(options()).unwrap();
    check(&index, options(), &report);
    let of = entity_of(&report);
    assert_eq!(of[&slots[0]], of[&slots[1]]);
    assert_eq!(of[&slots[3]], of[&slots[4]]);
    assert_ne!(of[&slots[0]], of[&slots[3]]);
}

#[test]
fn limits_are_typed_errors_and_exact() {
    let mut table = Table::new(2);
    table.people(400, 6);
    let (index, _) = table.index();
    let pairs = index.entities(options()).unwrap().qualifying_pairs;
    let at_most = |max_pairs| EntityOptions {
        max_pairs,
        ..options()
    };
    assert!(index.entities(at_most(pairs)).is_ok());
    for max_pairs in [0, pairs - 1] {
        let alone = index.entities(at_most(max_pairs)).unwrap_err();
        assert_eq!(alone.code(), ErrorCode::EntityPairLimit);
        let shared = on(8, || index.entities(at_most(max_pairs))).unwrap_err();
        assert_eq!(shared, alone);
    }
    for min_completeness in [0.0, -1.0, 1.1, f64::NAN] {
        let refused = EntityOptions {
            min_completeness,
            ..options()
        };
        let error = index.entities(refused).unwrap_err();
        assert_eq!(error.code(), ErrorCode::InvalidOption);
    }
    let refused = EntityOptions {
        min_probability: 0.0,
        ..options()
    };
    let error = index.entities(refused).unwrap_err();
    assert_eq!(error.code(), ErrorCode::InvalidThreshold);
    let refused = EntityOptions {
        exhaustive: true,
        max_exhaustive_pairs: 10,
        ..options()
    };
    let error = index.entities(refused).unwrap_err();
    assert_eq!(error.code(), ErrorCode::PairLimit);
    // A limit of one record per entity, or none, proposes nothing.
    for max_entity_size in [0, 1] {
        let alone = EntityOptions {
            max_entity_size,
            ..options()
        };
        let report = index.entities(alone).unwrap();
        assert!(report.entities.is_empty() && report.split_pairs == pairs);
    }
}

#[test]
fn an_empty_index_proposes_nothing() {
    let index = SearchIndex::new(schema(), 10, None).unwrap();
    let report = index.entities(options()).unwrap();
    assert!(report.entities.is_empty() && report.split.is_empty());
    assert_eq!((report.qualifying_pairs, report.split_pairs), (0, 0));
}
