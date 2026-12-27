//! The texts that come back from one record of a batch to another: cities,
//! dates, first names. Each is prepared once, and its records share the result.

use std::collections::HashMap;
use std::hash::{BuildHasher, Hasher};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use rustc_hash::{FxBuildHasher, FxHasher};

use crate::error::Result;
use crate::normalize::{NormalizedValue, Transforms};
use crate::prepare::{FieldState, PreparedField};
use crate::schema::Schema;

/// Parts of the texts of a field, each under its own lock.
const PARTS: usize = 64;
/// Texts looked up in a part before deciding whether it is worth its memory.
const TRIED: u32 = 1024;
/// It is when at least one of so many had been met.
const WORTH: u32 = 8;
/// Texts after which a part is left alone already, if fewer than two had been
/// met: names and descriptions that are nearly all different.
const FIRST: u32 = 128;

/// The texts met so far in each field of a batch, for the threads that
/// prepare it. A field whose texts hardly ever come back is soon left alone.
///
/// The records are those [`prepare`](crate::prepare) gives: only their memory,
/// and the time to prepare them, change.
#[derive(Debug)]
pub struct RepeatedTexts {
    /// [`PARTS`] for each field, in schema order.
    parts: Vec<Part>,
}

/// What was met of one part of a field.
#[derive(Debug, Default)]
pub struct Part {
    left_alone: AtomicBool,
    met: Mutex<Met>,
}

#[derive(Debug, Default)]
struct Met {
    looked_up: u32,
    found: u32,
    /// By hash. Of two texts with the same one, only the first is kept.
    fields: HashMap<u64, Known, FxBuildHasher>,
}

#[derive(Debug)]
struct Known {
    /// The original text, when it is not the normalized one.
    original: Option<Box<str>>,
    field: Arc<PreparedField>,
}

impl Known {
    fn is_of(&self, text: &str) -> bool {
        match (&self.original, &self.field.state) {
            (Some(original), _)
            | (
                None,
                FieldState::Text(original) | FieldState::Exact(NormalizedValue::Str(original)),
            ) => **original == *text,
            (None, _) => false,
        }
    }
}

impl RepeatedTexts {
    pub fn new(schema: &Schema) -> Self {
        let parts = schema.fields().len() * PARTS;
        Self {
            parts: std::iter::repeat_with(Part::default).take(parts).collect(),
        }
    }

    /// What it holds, in parts that several threads can free.
    pub fn into_parts(self) -> Vec<Part> {
        self.parts
    }

    /// What `make` gives for `text`, the text of the field `field`: made now,
    /// or for an earlier record. An error is never kept.
    ///
    /// # Errors
    ///
    /// Those of `make`.
    pub(crate) fn field(
        &self,
        field: usize,
        text: &str,
        make: &dyn Fn() -> Result<PreparedField>,
    ) -> Result<Arc<PreparedField>> {
        let mut hasher: FxHasher = FxBuildHasher.build_hasher();
        hasher.write(text.as_bytes());
        let hash = hasher.finish();
        // The map reads the lowest and the highest bits.
        #[allow(clippy::cast_possible_truncation)]
        let part = &self.parts[field * PARTS + (hash >> 32) as usize % PARTS];
        if part.left_alone.load(Ordering::Relaxed) {
            return make().map(Arc::new);
        }
        let lock = || part.met.lock().unwrap_or_else(PoisonError::into_inner);
        {
            let mut met = lock();
            let known = met.fields.get(&hash).filter(|known| known.is_of(text));
            let known = known.map(|known| Arc::clone(&known.field));
            if met.looked_up < TRIED {
                met.looked_up += 1;
                met.found += u32::from(known.is_some());
                let few = match met.looked_up {
                    FIRST => met.found < 2,
                    TRIED => met.found < TRIED / WORTH,
                    _ => false,
                };
                if few {
                    part.left_alone.store(true, Ordering::Relaxed);
                    met.fields = HashMap::default();
                }
            }
            if let Some(known) = known {
                return Ok(known);
            }
        }
        // Prepared outside the lock: another thread may do the same, which
        // costs its memory once more and nothing else.
        let new = Arc::new(make()?);
        if !part.left_alone.load(Ordering::Relaxed) {
            let original = (new.transforms != Transforms::NONE).then(|| text.into());
            lock().fields.entry(hash).or_insert_with(|| Known {
                original,
                field: Arc::clone(&new),
            });
        }
        Ok(new)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Exact, FieldPath, Map, Text, TextMode, Value, prepare, prepare_repeated};

    fn schema(case_fold: bool) -> Schema {
        let text = |mode| Text {
            mode,
            case_fold,
            ..Text::default()
        };
        Schema::builder()
            .text(FieldPath::parse("a").unwrap(), text(TextMode::Lexical))
            .text(FieldPath::parse("b").unwrap(), text(TextMode::Edit))
            .exact(FieldPath::parse("c").unwrap(), Exact::default())
            .build()
            .unwrap()
    }

    fn row(a: Option<&str>, b: Option<&str>) -> Value {
        let value = |text: Option<&str>| text.map_or(Value::Null, |text| Value::Str(text.into()));
        let mut entries = vec![("b".into(), value(b)), ("c".into(), value(a))];
        if a.is_some() {
            entries.push(("a".into(), value(a)));
        }
        Value::Map(Map::new(entries).unwrap())
    }

    #[test]
    fn records_are_those_prepared_one_by_one() {
        let texts = [
            Some("Paris"),
            Some("paris"),
            Some("PARIS"),
            // One composed letter, then a letter and its accent.
            Some("\u{e9}cole"),
            Some("e\u{301}cole"),
            Some("\u{c9}COLE"),
            Some(""),
            Some("  "),
            None,
        ];
        for case_fold in [true, false] {
            let schema = schema(case_fold);
            let repeated = RepeatedTexts::new(&schema);
            for _ in 0..2 {
                for a in texts {
                    for b in texts {
                        let row = row(a, b);
                        let shared = prepare_repeated(&schema, &row, &repeated).unwrap();
                        assert_eq!(shared, prepare(&schema, &row).unwrap(), "{a:?} {b:?}");
                    }
                }
            }
        }
    }

    #[test]
    fn equal_texts_share_their_memory_within_a_field() {
        let schema = schema(true);
        let repeated = RepeatedTexts::new(&schema);
        let prepare = |a, b| prepare_repeated(&schema, &row(Some(a), Some(b)), &repeated).unwrap();
        let (first, second) = (prepare("Lyon", "lyon"), prepare("Lyon", "Lyon"));
        let same = |field: usize| Arc::ptr_eq(&first.fields()[field], &second.fields()[field]);
        assert!(same(0));
        // Another original text, whose explanation differs.
        assert!(!same(1));
        assert!(!Arc::ptr_eq(&first.fields()[0], &first.fields()[1]));
    }

    #[test]
    fn a_hash_shared_by_two_texts_gives_each_its_own_field() {
        let schema = schema(true);
        let repeated = RepeatedTexts::new(&schema);
        let first = prepare_repeated(&schema, &row(Some("lyon"), None), &repeated).unwrap();
        // The entry of "lyon" now stands under the hash of every text.
        for part in &repeated.parts {
            let mut met = part.met.lock().unwrap();
            for text in ["nice", "Nice"] {
                let mut hasher: FxHasher = FxBuildHasher.build_hasher();
                hasher.write(text.as_bytes());
                met.fields.insert(
                    hasher.finish(),
                    Known {
                        original: None,
                        field: Arc::clone(&first.fields()[0]),
                    },
                );
            }
        }
        for text in ["nice", "Nice"] {
            let row = row(Some(text), None);
            let shared = prepare_repeated(&schema, &row, &repeated).unwrap();
            assert_eq!(shared, prepare(&schema, &row).unwrap());
        }
    }

    #[test]
    fn a_field_of_distinct_texts_is_left_alone() {
        let schema = schema(true);
        let repeated = RepeatedTexts::new(&schema);
        let cities = ["lyon", "nice", "lille"];
        for number in 0..20_000 {
            let row = row(Some(&format!("n {number}")), Some(cities[number % 3]));
            prepare_repeated(&schema, &row, &repeated).unwrap();
        }
        let (distinct, common) = repeated.parts[..2 * PARTS].split_at(PARTS);
        let held = |parts: &[Part]| -> usize {
            let sizes = parts
                .iter()
                .map(|part| part.met.lock().unwrap().fields.len());
            sizes.sum()
        };
        assert!(
            distinct
                .iter()
                .all(|part| part.left_alone.load(Ordering::Relaxed))
        );
        assert_eq!((held(distinct), held(common)), (0, 3));
    }

    #[test]
    fn a_field_whose_texts_come_back_too_rarely_is_left_alone_later() {
        let schema = schema(true);
        let repeated = RepeatedTexts::new(&schema);
        let left_alone = || {
            let parts = repeated.parts[..PARTS].iter();
            let left = parts.filter(|part| part.left_alone.load(Ordering::Relaxed));
            left.count()
        };
        for number in 0..100_000 {
            // One text in sixteen is that of the record before.
            let text = format!("n {}", number - usize::from(number % 16 == 1));
            prepare_repeated(&schema, &row(Some(&text), None), &repeated).unwrap();
            if number == 20_000 {
                assert!(left_alone() < PARTS / 4);
            }
        }
        assert_eq!(left_alone(), PARTS);
    }
}
