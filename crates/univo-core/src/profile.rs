//! What the columns of a table hold, and the fields to compare it suggests.
//!
//! The rules and what they were chosen on: `docs/design/suggested-schema.md`.

use std::collections::HashSet;
use std::fmt::Write as _;

use rustc_hash::FxBuildHasher;

use crate::error::{Error, Result};
use crate::fingerprint;
use crate::path::FieldPath;
use crate::schema::Limits;
use crate::value::Value;

/// Columns read, nested ones included.
const MAX_COLUMNS: usize = 1024;
/// Different values counted in a column where a later repeat changes nothing.
const COUNTED: usize = 1 << 16;
/// Records whose texts are kept to find the columns that repeat others.
const SAMPLED: usize = 1000;
/// Fewest records with both columns to say that one repeats the other.
const SHARED_RECORDS: usize = 10;
/// Fewest values from which a column that never repeats one is no evidence.
const MANY: usize = 50;
/// Most different values of a category, and fewest records for each.
const CATEGORIES: usize = 20;
const PER_CATEGORY: usize = 50;

/// Why a column named as an identifier is compared: it may say who a record is
/// about, or number the rows of a table that holds some of them twice.
const NOT_AN_ID: &str = "repeated or missing: remove it if it numbers the records";

/// A value of a record, as a binding could read it.
#[derive(Debug, Clone)]
pub enum Seen {
    Value(Value),
    Object(Vec<(String, Seen)>),
    /// Why the value cannot be read. It must not quote the value.
    Unreadable(String),
}

/// What to do with a column.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ColumnUse {
    Id,
    Text,
    Exact,
    LeftOut,
}

/// A column, what to do with it, and why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SuggestedColumn {
    pub path: String,
    pub suggested: ColumnUse,
    pub reason: String,
}

#[derive(Debug, Default)]
struct Column {
    key: Box<str>,
    /// One more than the last record that has the column.
    last: usize,
    nested: Vec<Column>,
    objects: usize,
    /// Nulls and blank texts.
    missing: usize,
    unreadable: Option<String>,
    texts: usize,
    emails: usize,
    integers: usize,
    floats: usize,
    others: usize,
    distinct: HashSet<u64, FxBuildHasher>,
    repeats: bool,
    /// Texts of the first records, in lower case, with their positions.
    sample: Vec<(usize, String)>,
}

/// What the columns of the records added so far hold.
#[derive(Debug, Default)]
pub struct Profile {
    records: usize,
    columns: usize,
    root: Vec<Column>,
}

impl Profile {
    /// Reads one more record, given as its keys and values.
    ///
    /// # Errors
    ///
    /// Returns an error for a key given twice, and above 1,024 columns.
    pub fn add(&mut self, record: &[(String, Seen)]) -> Result<()> {
        read(&mut self.root, record, self.records, &mut self.columns)?;
        self.records += 1;
        Ok(())
    }

    /// The use suggested for each column, in the order they were first seen.
    #[must_use]
    pub fn suggest(&self) -> Vec<SuggestedColumn> {
        let mut found = Vec::new();
        list(&self.root, "", &mut found);
        let id = found
            .iter()
            .position(|(path, column)| path == "id" && column.identifies(self.records))
            .or_else(|| {
                found
                    .iter()
                    .position(|(_, column)| column.identifies(self.records))
            });
        let mut uses: Vec<_> = found
            .iter()
            .enumerate()
            .map(|(at, (_, column))| {
                if Some(at) == id {
                    (ColumnUse::Id, "a different one in every record".to_owned())
                } else {
                    column.suggested(self.records)
                }
            })
            .collect();
        for (at, reason) in repeating(&found, &uses) {
            uses[at] = (ColumnUse::LeftOut, reason);
        }
        let limit = Limits::default().max_fields;
        let mut fields = 0;
        found
            .into_iter()
            .zip(uses)
            .map(|((path, column), (mut suggested, mut reason))| {
                if matches!(suggested, ColumnUse::Text | ColumnUse::Exact) {
                    fields += 1;
                    if fields > limit {
                        suggested = ColumnUse::LeftOut;
                        reason = format!("beyond the {limit} fields of a schema");
                    } else if column.count() < self.records {
                        let missing = (self.records - column.count()) * 100;
                        let percent = missing.div_ceil(self.records);
                        let _ = write!(reason, ", missing in {percent}% of the records");
                    }
                }
                SuggestedColumn {
                    path,
                    suggested,
                    reason,
                }
            })
            .collect()
    }
}

fn read(
    level: &mut Vec<Column>,
    entries: &[(String, Seen)],
    record: usize,
    columns: &mut usize,
) -> Result<()> {
    for (place, (key, seen)) in entries.iter().enumerate() {
        // Records nearly always have the same keys in the same order.
        let at = match level.get(place) {
            Some(column) if *column.key == **key => place,
            _ => match level.iter().position(|column| *column.key == **key) {
                Some(at) => at,
                None if *columns == MAX_COLUMNS => {
                    return Err(Error::invalid_option(
                        "records",
                        "a table of at most 1024 columns, nested ones included: keep those to \
                         compare",
                    ));
                }
                None => {
                    *columns += 1;
                    level.push(Column {
                        key: key.as_str().into(),
                        ..Column::default()
                    });
                    level.len() - 1
                }
            },
        };
        let column = &mut level[at];
        if column.last > record {
            return Err(Error::duplicate_key(&FieldPath::root(), key));
        }
        column.last = record + 1;
        match seen {
            Seen::Value(value) => column.add(value, record),
            Seen::Object(entries) => {
                column.objects += 1;
                read(&mut column.nested, entries, record, columns)?;
            }
            Seen::Unreadable(reason) => {
                column.unreadable.get_or_insert_with(|| reason.clone());
            }
        }
    }
    Ok(())
}

impl Column {
    fn add(&mut self, value: &Value, record: usize) {
        match value {
            Value::Null => {
                self.missing += 1;
                return;
            }
            Value::Str(text) if text.trim().is_empty() => {
                self.missing += 1;
                return;
            }
            Value::Str(text) => {
                self.texts += 1;
                self.emails += usize::from(is_email(text));
                if record < SAMPLED {
                    self.sample.push((record, text.to_lowercase()));
                }
            }
            Value::Int(_) => self.integers += 1,
            Value::Float(_) => self.floats += 1,
            Value::Bool(_) | Value::List(_) | Value::Map(_) => self.others += 1,
        }
        if self.distinct.len() < COUNTED || self.awaits_repeat() {
            self.repeats |= !self.distinct.insert(fingerprint::value(value, false));
            if self.repeats && self.distinct.len() > COUNTED {
                self.distinct = self.distinct.iter().copied().take(COUNTED).collect();
            }
        }
    }

    /// Whether the use of the column still depends on a value coming back:
    /// it does for identifiers, and for columns without texts.
    fn awaits_repeat(&self) -> bool {
        !self.repeats && (self.texts == 0 || named_as_identifier(&self.key))
    }

    /// Values, missing ones left out.
    fn count(&self) -> usize {
        self.texts + self.integers + self.floats + self.others
    }

    /// Whether no path can name the key.
    fn unnamed(&self) -> bool {
        self.key.is_empty() || self.key.contains('.')
    }

    /// Whether the column is named as an identifier and is one.
    fn identifies(&self, records: usize) -> bool {
        self.unreadable.is_none()
            && self.objects == 0
            && !self.repeats
            && !self.unnamed()
            && records > 0
            && self.texts + self.integers == records
            && named_as_identifier(&self.key)
    }

    fn suggested(&self, records: usize) -> (ColumnUse, String) {
        let left_out = |reason: &str| (ColumnUse::LeftOut, reason.to_owned());
        let exact = |reason: &str| (ColumnUse::Exact, reason.to_owned());
        let count = self.count();
        if self.unnamed() {
            return left_out("a path cannot name a key that is empty or holds a dot: rename it");
        }
        if let Some(reason) = &self.unreadable {
            return left_out(reason);
        }
        if self.objects > 0 && count > 0 {
            return left_out("an object in some records, a value in others");
        }
        if self.objects > 0 && self.missing > 0 {
            return left_out(
                "an object in some records, null in others: give these an empty object, or none",
            );
        }
        if count == 0 {
            return left_out("no value");
        }
        if self.distinct.len() == 1 && records > 1 {
            return left_out("no other value than one");
        }
        if self.identifies(records) {
            return left_out("another identifier, different in every record");
        }
        if self.texts < count {
            if self.distinct.len() == count && count >= MANY {
                return left_out("never the same value twice");
            }
            return exact(
                if self.integers == count && named_as_identifier(&self.key) {
                    NOT_AN_ID
                } else if self.integers + self.floats == count {
                    "numbers, equal or not"
                } else if self.others == count {
                    "values, equal or not"
                } else {
                    "values of several types, equal or not"
                },
            );
        }
        if self.emails * 10 >= count * 9 {
            return exact("emails, equal in the same case only");
        }
        let distinct = self.distinct.len();
        if distinct <= CATEGORIES && count >= PER_CATEGORY * distinct {
            return (ColumnUse::Exact, format!("{distinct} categories"));
        }
        let named = named_as_identifier(&self.key);
        (
            ColumnUse::Text,
            if named { NOT_AN_ID } else { "texts" }.to_owned(),
        )
    }
}

/// The columns with their paths, objects replaced by what they hold.
fn list<'a>(level: &'a [Column], parent: &str, found: &mut Vec<(String, &'a Column)>) {
    for column in level {
        let path = if parent.is_empty() {
            column.key.to_string()
        } else {
            format!("{parent}.{}", column.key)
        };
        let object = column.unreadable.is_none() && column.count() + column.missing == 0;
        if object && !column.nested.is_empty() && !column.unnamed() {
            list(&column.nested, &path, found);
        } else {
            found.push((path, column));
        }
    }
}

/// The text columns made of the words of at least two others, and why.
fn repeating(found: &[(String, &Column)], uses: &[(ColumnUse, String)]) -> Vec<(usize, String)> {
    let texts: Vec<_> = (0..found.len())
        .filter(|&at| uses[at].0 == ColumnUse::Text)
        .take(Limits::default().max_fields)
        .map(|at| {
            let mut sample = vec![Vec::new(); SAMPLED];
            for (record, text) in &found[at].1.sample {
                sample[*record] = words(text);
            }
            (at, sample)
        })
        .collect();
    // A column left out covers no other: of three copies, two stay.
    let mut repeating: Vec<(usize, String)> = Vec::new();
    for (whole, wholes) in &texts {
        let parts: Vec<_> = texts
            .iter()
            .filter(|(part, parts)| {
                part != whole
                    && !repeating.iter().any(|(out, _)| out == part)
                    && repeats(wholes, parts)
            })
            .collect();
        if parts.len() < 2 {
            continue;
        }
        let (mut covered, mut total) = (0, 0);
        for (record, held) in wholes.iter().enumerate() {
            total += held.len();
            covered += held
                .iter()
                .filter(|word| parts.iter().any(|(_, part)| part[record].contains(word)))
                .count();
        }
        if covered * 5 >= total * 4 {
            let names: Vec<_> = parts
                .iter()
                .map(|(part, _)| format!("\"{}\"", found[*part].0))
                .collect();
            repeating.push((*whole, format!("repeats {}", names.join(" and "))));
        }
    }
    repeating
}

/// Whether `wholes` holds all the words of `parts` in 8 records of 10.
fn repeats(wholes: &[Vec<&str>], parts: &[Vec<&str>]) -> bool {
    let (mut both, mut held) = (0, 0);
    for (whole, part) in wholes.iter().zip(parts) {
        if !whole.is_empty() && !part.is_empty() {
            both += 1;
            held += usize::from(part.iter().all(|word| whole.contains(word)));
        }
    }
    both >= SHARED_RECORDS && held * 5 >= both * 4
}

fn words(text: &str) -> Vec<&str> {
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .collect()
}

fn is_email(text: &str) -> bool {
    let text = text.trim();
    text.split_once('@')
        .is_some_and(|(name, host)| !name.is_empty() && host.contains('.'))
        && !text.contains(char::is_whitespace)
}

/// `id`, `customer_id`, `customer id`, `customerId`, `uuid`, `key`...
fn named_as_identifier(key: &str) -> bool {
    let last = key
        .rsplit(|c: char| !c.is_alphanumeric())
        .next()
        .unwrap_or(key);
    ["id", "uuid", "guid", "key"]
        .iter()
        .any(|name| last.eq_ignore_ascii_case(name))
        || last.ends_with("Id")
        || last.ends_with("ID")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(value: impl Into<String>) -> Seen {
        Seen::Value(Value::Str(value.into()))
    }

    fn number(value: usize) -> Value {
        Value::Int(value.try_into().unwrap())
    }

    /// The suggestions for `count` records, given as the columns of each.
    fn suggest(
        count: usize,
        record: impl Fn(usize) -> Vec<(&'static str, Seen)>,
    ) -> Vec<(String, ColumnUse, String)> {
        let mut profile = Profile::default();
        for at in 0..count {
            let entries: Vec<_> = record(at)
                .into_iter()
                .map(|(key, seen)| (key.to_owned(), seen))
                .collect();
            profile.add(&entries).unwrap();
        }
        profile
            .suggest()
            .into_iter()
            .map(|column| (column.path, column.suggested, column.reason))
            .collect()
    }

    fn uses(found: &[(String, ColumnUse, String)]) -> Vec<(&str, ColumnUse)> {
        found
            .iter()
            .map(|(path, u, _)| (path.as_str(), *u))
            .collect()
    }

    #[test]
    fn each_kind_of_column_has_its_use() {
        let found = suggest(200, |at| {
            vec![
                ("customerId", Seen::Value(number(at))),
                ("id", text(format!("c{at}"))),
                ("name", text(format!("name {}", at / 2))),
                ("email", text(format!("someone{}@example.org", at / 2))),
                ("gender", text(["male", "female"][at % 2])),
                ("row", Seen::Value(number(7 * at))),
                ("born", Seen::Value(number(at / 2))),
                ("country", text("France")),
                ("note", text(" ")),
                ("made", Seen::Unreadable("a date".to_owned())),
            ]
        });
        assert_eq!(
            uses(&found),
            [
                ("customerId", ColumnUse::LeftOut),
                ("id", ColumnUse::Id),
                ("name", ColumnUse::Text),
                ("email", ColumnUse::Exact),
                ("gender", ColumnUse::Exact),
                ("row", ColumnUse::LeftOut),
                ("born", ColumnUse::Exact),
                ("country", ColumnUse::LeftOut),
                ("note", ColumnUse::LeftOut),
                ("made", ColumnUse::LeftOut),
            ]
        );
        assert_eq!(found[9].2, "a date");
    }

    #[test]
    fn an_identifier_is_in_every_record_and_never_repeats() {
        let once = |at: usize| vec![("id", text(at.to_string())), ("n", text("x"))];
        assert_eq!(suggest(60, once)[0].1, ColumnUse::Id);
        // One repeats, one is missing, one is not named as an identifier.
        let twice = |at: usize| vec![("id", text((at / 2).to_string()))];
        assert_eq!(suggest(60, twice)[0].1, ColumnUse::Text);
        assert_eq!(suggest(60, twice)[0].2, NOT_AN_ID);
        let numbers = |at: usize| vec![("id", Seen::Value(number(at / 2)))];
        assert_eq!(suggest(60, numbers)[0].1, ColumnUse::Exact);
        assert_eq!(suggest(60, numbers)[0].2, NOT_AN_ID);
        let absent = |at: usize| match at {
            0 => vec![],
            _ => vec![("id", text(at.to_string()))],
        };
        assert_ne!(suggest(60, absent)[0].1, ColumnUse::Id);
        let paid = |at: usize| vec![("paid", text(at.to_string()))];
        assert_eq!(suggest(60, paid)[0].1, ColumnUse::Text);
    }

    #[test]
    fn a_repeat_after_the_last_counted_value_is_seen() {
        let count = COUNTED + 10;
        let found = suggest(count, |at| {
            vec![("id", text((at % (count - 1)).to_string()))]
        });
        assert_eq!(found[0].1, ColumnUse::Text);
    }

    #[test]
    fn texts_that_cannot_be_an_identifier_are_not_all_counted() {
        let mut profile = Profile::default();
        for at in 0..COUNTED + 10 {
            let record = ["name", "id", "row"].map(|key| {
                let seen = match key {
                    "row" => Seen::Value(number(at)),
                    _ => text(at.to_string()),
                };
                (key.to_owned(), seen)
            });
            profile.add(&record).unwrap();
        }
        let counted: Vec<_> = profile.root.iter().map(|c| c.distinct.len()).collect();
        assert_eq!(counted, [COUNTED, COUNTED + 10, COUNTED + 10]);
        let uses: Vec<_> = profile.suggest().iter().map(|c| c.suggested).collect();
        assert_eq!(uses, [ColumnUse::Text, ColumnUse::Id, ColumnUse::LeftOut]);
    }

    #[test]
    fn a_full_name_repeats_its_parts_but_an_address_keeps_its_street() {
        let found = suggest(100, |at| {
            let (first, last) = (format!("first{}", at % 40), format!("last{}", at % 30));
            let (city, zip) = (format!("city{}", at % 25), format!("{}", 1000 + at % 25));
            vec![
                ("full_name", text(format!("{last}, {first}"))),
                ("first_name", text(first)),
                ("surname", text(last)),
                ("address", text(format!("{at} long street, {zip} {city}"))),
                ("zip", text(zip)),
                ("city", text(city)),
            ]
        });
        let left_out: Vec<_> = found
            .iter()
            .filter(|(_, u, _)| *u == ColumnUse::LeftOut)
            .collect();
        assert_eq!(left_out.len(), 1);
        assert_eq!(left_out[0].0, "full_name");
        assert_eq!(left_out[0].2, "repeats \"first_name\" and \"surname\"");
    }

    #[test]
    fn two_of_three_copies_stay() {
        let found = suggest(100, |at| {
            let name = format!("name{}", at % 40);
            vec![
                ("a", text(name.clone())),
                ("b", text(name.clone())),
                ("c", text(name)),
            ]
        });
        assert_eq!(
            uses(&found),
            [
                ("a", ColumnUse::LeftOut),
                ("b", ColumnUse::Text),
                ("c", ColumnUse::Text)
            ]
        );
    }

    #[test]
    fn objects_are_read_by_path() {
        let object = |city: String| Seen::Object(vec![("city".to_owned(), text(city))]);
        let found = suggest(60, |at| {
            vec![
                ("address", object(format!("city{}", at % 30))),
                (
                    "mixed",
                    if at == 5 {
                        text("x")
                    } else {
                        object("y".into())
                    },
                ),
                ("a.b", object(at.to_string())),
                (
                    // Refused by a Finder that reads `home.city`.
                    "home",
                    if at == 5 {
                        Seen::Value(Value::Null)
                    } else {
                        object(format!("city{}", at % 30))
                    },
                ),
            ]
        });
        assert_eq!(
            uses(&found),
            [
                ("address.city", ColumnUse::Text),
                ("mixed", ColumnUse::LeftOut),
                ("a.b", ColumnUse::LeftOut),
                ("home", ColumnUse::LeftOut)
            ]
        );
    }

    #[test]
    fn a_wide_table_keeps_the_fields_a_schema_holds() {
        const KEYS: usize = MAX_COLUMNS;
        let mut profile = Profile::default();
        for at in 0..3 {
            let mut record: Vec<_> = (0..KEYS)
                .map(|key| (format!("k{key}"), text((at / 2).to_string())))
                .collect();
            profile.add(&record).unwrap();
            record.push(("more".to_owned(), text("x")));
            if at == 2 {
                assert!(profile.add(&record).is_err());
            }
        }
        let fields = profile
            .suggest()
            .iter()
            .filter(|column| column.suggested == ColumnUse::Text)
            .count();
        assert_eq!(fields, Limits::default().max_fields);
    }

    #[test]
    fn a_key_given_twice_is_refused() {
        let twice = [("a".to_owned(), text("x")), ("a".to_owned(), text("y"))];
        let error = Profile::default().add(&twice).unwrap_err();
        assert_eq!(error.code(), crate::ErrorCode::DuplicateKey);
    }
}
