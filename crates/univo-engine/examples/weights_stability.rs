//! How far weights learned from part of the records hold for all of them:
//! the measurement behind `benchmarks/spikes/weights-stability`.
//!
//! On the **validation** half of a record dataset, weights are learned from
//! a sample and applied to every record, next to weights learned from all:
//!
//! - `records`: the sample is a share of the records taken at random, the
//!   index of a table loaded in part;
//! - `entities`: the sample is every record of a share of the entities, the
//!   index that later grows with entities it never held.
//!
//! The shares are 10%, 30%, 50% and 80% unless `--shares` gives others.
//!
//! Each sample gives up to three reports over all the records, compared
//! with the report by weights and counts of all of them:
//!
//! - `kept`: weights of the sample, values counted over all the records,
//!   which is what keeping a fit does;
//! - `counts`: weights of all, values counted over the sample only, as if
//!   the counts were kept too (with `--frozen` seeds);
//! - `both`: weights and counts of the sample.
//!
//! ```text
//! cargo run --release -p univo-engine --example weights_stability -- \
//!     --cache /tmp/records-data --dataset historical_50k --output /tmp/historical_50k.json
//! ```
//!
//! `--cache` is the directory `benchmarks/records/record_datasets.py`
//! writes. No label is read to learn; labels only measure.

use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::time::Instant;

use serde_json::{Value as Json, json};
use sha2::{Digest, Sha256};
use univo_core::{
    Exact, FieldPath, Fit, Level, Map, PreparedRecord, Schema, Text, Value, Weights, prepare,
};
use univo_engine::{SearchIndex, WeightedOptions, WeightedReport};

/// Lowest probability a report returns.
const MIN_PROBABILITY: f64 = 0.05;
/// Minimum probabilities a user would decide at.
const DECISIONS: [f64; 3] = [0.5, 0.9, 0.99];
/// Bounds of the classes of the probabilities against labels.
const CLASSES: [f64; 6] = [0.05, 0.5, 0.9, 0.99, 0.999, f64::INFINITY];

/// The text fields of each dataset, then its exact ones: the schemas the
/// record benchmark chose by probability on this half.
fn columns(dataset: &str) -> (&'static [&'static str], &'static [&'static str]) {
    match dataset {
        "historical_50k" => (
            &[
                "first_name",
                "surname",
                "dob",
                "postcode_fake",
                "birth_place",
            ],
            &["occupation"],
        ),
        "febrl3" => (
            &[
                "given_name",
                "surname",
                "date_of_birth",
                "soc_sec_id",
                "street_number",
                "address_1",
                "address_2",
                "suburb",
                "postcode",
            ],
            &["state"],
        ),
        other => panic!("no schema for {other}: historical_50k or febrl3"),
    }
}

/// A sequence of numbers that depends only on its seed (`SplitMix64`).
struct Draws(u64);

impl Draws {
    fn below(&mut self, bound: usize) -> usize {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut mixed = self.0;
        mixed = (mixed ^ (mixed >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        mixed = (mixed ^ (mixed >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        mixed ^= mixed >> 31;
        #[allow(clippy::cast_possible_truncation)]
        let drawn = ((u128::from(mixed) * bound as u128) >> 64) as usize;
        drawn
    }

    /// `count` of `items`, each with the same chance.
    fn sample<T: Copy>(&mut self, items: &[T], count: usize) -> Vec<T> {
        let mut items = items.to_vec();
        for position in 0..count.min(items.len()) {
            let other = position + self.below(items.len() - position);
            items.swap(position, other);
        }
        items.truncate(count);
        items
    }
}

/// The validation half of a dataset: its records in file order, prepared,
/// and the entity of each.
struct Half {
    schema: Schema,
    records: Vec<PreparedRecord>,
    entities: Vec<String>,
}

impl Half {
    fn load(cache: &std::path::Path, dataset: &str) -> Self {
        let (texts, exacts) = columns(dataset);
        let path = |name: &str| FieldPath::parse(name).expect("a path");
        let mut builder = Schema::builder().id_field(path("id"));
        for name in texts {
            builder = builder.text(path(name), Text::default());
        }
        for name in exacts {
            builder = builder.exact(path(name), Exact::default());
        }
        let schema = builder.build().expect("a schema");
        let file = cache.join(format!("{dataset}.jsonl"));
        let content = std::fs::read_to_string(&file)
            .unwrap_or_else(|error| panic!("{}: {error}", file.display()));
        let (mut records, mut entities) = (Vec::new(), Vec::new());
        // The first line describes the dataset.
        for line in content.lines().skip(1) {
            let row: Json = serde_json::from_str(line).expect("a record");
            let entity = match &row["entity"] {
                Json::String(text) => text.clone(),
                other => other.to_string(),
            };
            // As `record_datasets.half_of`: validation on an even first byte.
            if Sha256::digest(entity.as_bytes())[0] % 2 != 0 {
                continue;
            }
            let entries = std::iter::once("id")
                .chain(texts.iter().copied())
                .chain(exacts.iter().copied())
                .map(|name| {
                    let value = match &row[name] {
                        Json::String(text) => Value::Str(text.clone()),
                        Json::Null => Value::Null,
                        other => panic!("{name}: unexpected {other}"),
                    };
                    (name.to_owned(), value)
                })
                .collect();
            let record = Value::Map(Map::new(entries).expect("distinct keys"));
            records.push(prepare(&schema, &record).expect("a valid record"));
            entities.push(entity);
        }
        Self {
            schema,
            records,
            entities,
        }
    }

    /// An index of the records at `positions`, in file order.
    fn index(&self, positions: &[usize]) -> SearchIndex {
        let mut positions = positions.to_vec();
        positions.sort_unstable();
        let records = positions
            .iter()
            .map(|&position| self.records[position].clone())
            .collect();
        let mut index = SearchIndex::new(self.schema.clone(), self.records.len(), None)
            .expect("an index without a model");
        index.add(records).expect("distinct IDs");
        index
    }

    /// Pairs of records of one entity.
    fn true_pairs(&self) -> usize {
        let mut sizes = HashMap::<&str, usize>::new();
        for entity in &self.entities {
            *sizes.entry(entity).or_default() += 1;
        }
        sizes.values().map(|size| size * (size - 1) / 2).sum()
    }

    /// The positions of a sample: `share` of the records, or every record
    /// of `share` of the entities.
    fn sample(&self, by_entity: bool, share: f64, seed: u64) -> Vec<usize> {
        let mut draws = Draws(seed);
        if !by_entity {
            let all: Vec<usize> = (0..self.records.len()).collect();
            return draws.sample(&all, count(share, all.len()));
        }
        let mut distinct: Vec<&str> = self.entities.iter().map(String::as_str).collect();
        distinct.sort_unstable();
        distinct.dedup();
        let kept: std::collections::HashSet<&str> = draws
            .sample(&distinct, count(share, distinct.len()))
            .into_iter()
            .collect();
        (0..self.records.len())
            .filter(|&position| kept.contains(self.entities[position].as_str()))
            .collect()
    }
}

#[allow(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss
)]
fn count(share: f64, of: usize) -> usize {
    (share * of as f64).round() as usize
}

#[allow(clippy::cast_precision_loss)]
fn ratio(part: usize, whole: usize) -> f64 {
    if whole == 0 {
        0.0
    } else {
        part as f64 / whole as f64
    }
}

fn f1(precision: f64, recall: f64) -> f64 {
    if precision + recall > 0.0 {
        2.0 * precision * recall / (precision + recall)
    } else {
        0.0
    }
}

/// A pair of a report: its weight, its probability, whether it is true.
type Scored = (f64, f64, bool);

/// What a report says against labels, and how far its pairs weigh from
/// those of the report by weights and counts of all the records.
fn measure(
    half: &Half,
    report: &WeightedReport,
    reference: Option<&HashMap<(usize, usize), f64>>,
) -> Json {
    let truth = half.true_pairs();
    let mut pairs: Vec<Scored> = report
        .matches
        .iter()
        .map(|found| {
            let same = half.entities[found.left] == half.entities[found.right];
            (found.weight, found.probability, same)
        })
        .collect();
    pairs.sort_by(|a, b| b.0.total_cmp(&a.0));
    let point = |kept: usize, correct: usize| {
        let (precision, recall) = (
            if kept == 0 { 1.0 } else { ratio(correct, kept) },
            ratio(correct, truth),
        );
        json!({"pairs": kept, "precision": precision, "recall": recall, "f1": f1(precision, recall)})
    };
    let decisions: BTreeMap<String, Json> = DECISIONS
        .iter()
        .map(|&minimum| {
            let kept: Vec<&Scored> = pairs.iter().filter(|pair| pair.1 >= minimum).collect();
            let correct = kept.iter().filter(|pair| pair.2).count();
            (minimum.to_string(), point(kept.len(), correct))
        })
        .collect();
    // The best threshold on the weight, which only ranks: what the ranking
    // could give, apart from where a probability puts the threshold.
    let (mut best, mut correct) = (json!(null), 0);
    for (position, pair) in pairs.iter().enumerate() {
        correct += usize::from(pair.2);
        if pairs.get(position + 1).is_some_and(|next| next.0 == pair.0) {
            continue;
        }
        let candidate = point(position + 1, correct);
        if best.is_null() || candidate["f1"].as_f64() > best["f1"].as_f64() {
            best = candidate;
            best["weight"] = json!(pair.0);
        }
    }
    let classes: Vec<Json> = CLASSES
        .windows(2)
        .map(|bounds| {
            let inside: Vec<&Scored> = pairs
                .iter()
                .filter(|pair| pair.1 >= bounds[0] && pair.1 < bounds[1])
                .collect();
            let given: f64 = inside.iter().map(|pair| pair.1).sum();
            #[allow(clippy::cast_precision_loss)]
            let mean = if inside.is_empty() {
                0.0
            } else {
                given / inside.len() as f64
            };
            json!({
                "from": bounds[0],
                "pairs": inside.len(),
                "mean_given": mean,
                "true": ratio(inside.iter().filter(|pair| pair.2).count(), inside.len()),
            })
        })
        .collect();
    let mut measured = json!({
        "pairs_written": pairs.len(),
        "candidates": report.candidates,
        "decisions": decisions,
        "best_f1": best,
        "probabilities": classes,
    });
    if let Some(reference) = reference {
        // Pairs in both reports: how many bits the fields of a pair moved.
        let mut moved: Vec<f64> = report
            .matches
            .iter()
            .filter_map(|found| {
                reference
                    .get(&(found.left, found.right))
                    .map(|weight| found.weight - weight)
            })
            .collect();
        moved.sort_by(f64::total_cmp);
        let absolute = {
            let mut absolute: Vec<f64> = moved.iter().map(|bits| bits.abs()).collect();
            absolute.sort_by(f64::total_cmp);
            absolute
        };
        let at = |sorted: &[f64], share: f64| {
            sorted
                .get(count(share, sorted.len().saturating_sub(1)))
                .copied()
                .unwrap_or(0.0)
        };
        #[allow(clippy::cast_precision_loss)]
        let mean = moved.iter().sum::<f64>() / moved.len().max(1) as f64;
        measured["bits_moved"] = json!({
            "pairs_in_both": moved.len(),
            "mean": mean,
            "median_absolute": at(&absolute, 0.5),
            "p95_absolute": at(&absolute, 0.95),
            "largest_absolute": absolute.last().copied().unwrap_or(0.0),
        });
    }
    measured
}

/// The weights of all the records, field by field.
fn weights_json(half: &Half, weights: &Weights, fit: Fit) -> Json {
    let fields: BTreeMap<String, Json> = half
        .schema
        .fields()
        .iter()
        .zip(&weights.fields)
        .map(|(field, learned)| {
            (
                field.path.to_string(),
                json!({"m": learned.m, "u": learned.u, "bits": learned.bits}),
            )
        })
        .collect();
    let mut learned = fit_json(weights, fit);
    learned["fields"] = json!(fields);
    learned
}

fn fit_json(weights: &Weights, fit: Fit) -> Json {
    json!({
        "prior": weights.prior,
        "rows": fit.rows,
        "share": fit.share,
        "rounds": fit.rounds,
    })
}

/// How far the weights of a sample are from those of all the records: the
/// prior, and over every field and level the bits, `m` and `u`, the last
/// two as the bits their ratio is worth.
fn distance(sample: &Weights, all: &Weights) -> Json {
    let (mut bits, mut m, mut u) = (Vec::new(), Vec::new(), Vec::new());
    for (learned, reference) in sample.fields.iter().zip(&all.fields) {
        for level in Level::ALL {
            let level = level as usize;
            bits.push((learned.bits[level] - reference.bits[level]).abs());
            m.push((learned.m[level] / reference.m[level]).log2().abs());
            u.push((learned.u[level] / reference.u[level]).log2().abs());
        }
    }
    let summary = |values: &[f64]| {
        #[allow(clippy::cast_precision_loss)]
        let mean = values.iter().sum::<f64>() / values.len().max(1) as f64;
        json!({"mean": mean, "largest": values.iter().copied().fold(0.0, f64::max)})
    };
    json!({
        "prior": sample.prior - all.prior,
        "bits": summary(&bits),
        "m": summary(&m),
        "u": summary(&u),
    })
}

struct Arguments {
    cache: PathBuf,
    dataset: String,
    output: PathBuf,
    threads: usize,
    shares: Vec<f64>,
    seeds: u64,
    frozen: u64,
}

fn arguments() -> Arguments {
    let mut parsed = Arguments {
        cache: PathBuf::new(),
        dataset: String::new(),
        output: PathBuf::new(),
        threads: 4,
        shares: vec![0.1, 0.3, 0.5, 0.8],
        seeds: 3,
        frozen: 1,
    };
    let mut given = std::env::args().skip(1);
    while let Some(name) = given.next() {
        let value = given
            .next()
            .unwrap_or_else(|| panic!("{name} needs a value"));
        match name.as_str() {
            "--cache" => parsed.cache = value.into(),
            "--dataset" => parsed.dataset = value,
            "--output" => parsed.output = value.into(),
            "--threads" => parsed.threads = value.parse().expect("a number of threads"),
            "--shares" => {
                let shares = value
                    .split(',')
                    .map(|share| share.parse().expect("a share"));
                parsed.shares = shares.collect();
            }
            "--seeds" => parsed.seeds = value.parse().expect("a number of samples"),
            "--frozen" => parsed.frozen = value.parse().expect("a number of samples"),
            other => panic!("unknown option {other}"),
        }
    }
    assert!(
        !parsed.dataset.is_empty() && parsed.cache.is_dir() && parsed.output.parent().is_some(),
        "usage: --cache DIR --dataset NAME --output FILE [--threads 4] [--shares 0.1,0.3,0.5,0.8] \
         [--seeds 3] [--frozen 1]"
    );
    parsed
}

fn main() {
    let arguments = arguments();
    let half = Half::load(&arguments.cache, &arguments.dataset);
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(arguments.threads)
        .build()
        .expect("a pool");
    let options = WeightedOptions {
        min_probability: MIN_PROBABILITY,
        limit: usize::MAX,
        max_entries: usize::MAX,
        every_lane: false,
    };
    let report = |index: &SearchIndex, weights: &(Weights, Fit), counted: &SearchIndex| {
        let learned = Some(weights.clone());
        let budgets = (usize::MAX, usize::MAX);
        pool.install(|| index.find_weighted_as(learned, counted, options, false, budgets))
            .expect("a report")
    };
    let fit = |index: &SearchIndex| {
        let fitted = pool.install(|| index.fit(0)).expect("weights");
        (fitted.weights, fitted.fit)
    };

    let everything: Vec<usize> = (0..half.records.len()).collect();
    let all = half.index(&everything);
    let started = Instant::now();
    let learned = fit(&all);
    let fit_seconds = started.elapsed().as_secs_f64();
    let started = Instant::now();
    let reference = report(&all, &learned, &all);
    let report_seconds = started.elapsed().as_secs_f64();
    // Weights given are those the index learns: the report is its own.
    let own = pool
        .install(|| all.find_weighted(options, false, usize::MAX, usize::MAX))
        .expect("a report");
    assert!(own == reference, "weights given are not applied as learned");
    let weighed: HashMap<(usize, usize), f64> = reference
        .matches
        .iter()
        .map(|found| ((found.left, found.right), found.weight))
        .collect();
    eprintln!(
        "{}: {} records, {} true pairs, {} pairs written",
        arguments.dataset,
        half.records.len(),
        half.true_pairs(),
        reference.matches.len()
    );

    let mut runs = Vec::new();
    for (protocol, by_entity) in [("records", false), ("entities", true)] {
        for &share in &arguments.shares {
            for seed in 0..arguments.seeds {
                let positions = half.sample(by_entity, share, 0x5A11_D0E5 ^ seed);
                let sample = half.index(&positions);
                let sampled = fit(&sample);
                let mut run = json!({
                    "protocol": protocol,
                    "share": share,
                    "seed": seed,
                    "sample_records": positions.len(),
                    "weights": fit_json(&sampled.0, sampled.1),
                    "distance": distance(&sampled.0, &learned.0),
                    "kept": measure(&half, &report(&all, &sampled, &all), Some(&weighed)),
                });
                if seed < arguments.frozen {
                    let counts = report(&all, &learned, &sample);
                    run["counts"] = measure(&half, &counts, Some(&weighed));
                    let both = report(&all, &sampled, &sample);
                    run["both"] = measure(&half, &both, Some(&weighed));
                }
                eprintln!(
                    "{protocol} {share} #{seed}: {} records, prior {:+.2}, F1 at 0.9 {:.4}",
                    positions.len(),
                    run["distance"]["prior"].as_f64().unwrap_or(0.0),
                    run["kept"]["decisions"]["0.9"]["f1"]
                        .as_f64()
                        .unwrap_or(0.0)
                );
                runs.push(run);
            }
        }
    }
    let result = json!({
        "dataset": arguments.dataset,
        "half": "validation",
        "records": half.records.len(),
        "true_pairs": half.true_pairs(),
        "min_probability": MIN_PROBABILITY,
        "threads": arguments.threads,
        "indicative_seconds": {"fit": fit_seconds, "report": report_seconds},
        "all": {
            "weights": weights_json(&half, &learned.0, learned.1),
            "measured": measure(&half, &reference, None),
        },
        "runs": runs,
    });
    let text = serde_json::to_string(&result).expect("a result") + "\n";
    std::fs::write(&arguments.output, text).expect("the output file");
}
