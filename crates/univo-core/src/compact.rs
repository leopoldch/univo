//! The distinct texts of one field next to each other, to compare each with
//! many others: what [`field_similarity`](crate::field_similarity) reads of a
//! text is otherwise spread over the memory of its record.

use crate::compare::has_value;
use crate::distinct::{DISTINCT_WORDS_FACTOR, MAX_WORDS, content_words, is_description, related};
use crate::lexical::{AsciiPattern, MAX_EDIT_CHARS, ratio};
use crate::records::{FieldView, StateView};
use crate::schema::{Field, FieldKind, TextMode};

/// Texts of one field compared lexically, by number.
///
/// Only *plain* texts are held: ASCII, short enough for an edit distance, and
/// neither descriptions nor names whose initials spell an acronym.
#[derive(Debug, Default)]
pub struct CompactTexts {
    texts: String,
    words: Vec<Word>,
    places: Vec<Place>,
}

/// A content word: where it starts in its text, and its length.
#[derive(Debug, Clone, Copy)]
struct Word {
    start: u8,
    len: u8,
}

#[derive(Debug, Clone, Copy, Default)]
struct Place {
    /// One bit for the hash of each trigram.
    signature: u128,
    start: u32,
    words: u32,
    trigrams: u8,
    /// Characters, 0 for a text that is not plain.
    len: u8,
    word_count: u8,
}

/// One text of a [`CompactTexts`], ready to be compared with the others.
#[allow(missing_debug_implementations)] // A table of positions.
pub struct CompactQuery<'a> {
    texts: &'a CompactTexts,
    place: &'a Place,
    pattern: AsciiPattern,
}

impl CompactTexts {
    /// The values of `field`, in order.
    pub fn new<'a>(field: &Field, values: impl Iterator<Item = FieldView<'a>>) -> Self {
        let mut held = Self::default();
        for value in values {
            let place = held.place(field, &value).unwrap_or_default();
            held.places.push(place);
        }
        held
    }

    /// The values of `parts`, one after the other.
    #[must_use]
    pub fn join(parts: Vec<Self>) -> Self {
        let mut parts = parts.into_iter();
        let mut held = parts.next().unwrap_or_default();
        for part in parts {
            let starts = (
                u32::try_from(held.texts.len()),
                u32::try_from(held.words.len()),
            );
            held.places.extend(part.places.into_iter().map(|place| {
                // A text beyond what the positions count is not plain.
                let moved = |start: u32, by| start.checked_add(by);
                let (Ok(texts), Ok(words)) = starts else {
                    return Place::default();
                };
                match (moved(place.start, texts), moved(place.words, words)) {
                    (Some(start), Some(words)) => Place {
                        start,
                        words,
                        ..place
                    },
                    _ => Place::default(),
                }
            }));
            held.texts.push_str(&part.texts);
            held.words.extend(part.words);
        }
        held
    }

    // Lengths are at most MAX_EDIT_CHARS, and trigrams two more.
    #[allow(clippy::cast_possible_truncation)]
    fn place(&mut self, field: &Field, value: &FieldView<'_>) -> Option<Place> {
        let (FieldKind::Text(kind), StateView::Text(text)) = (&field.kind, value.state) else {
            return None;
        };
        let trigrams = value.trigrams()?;
        let plain = matches!(kind.mode, TextMode::Lexical | TextMode::Hybrid)
            && has_value(field, value)
            && text.is_ascii()
            && text.len() <= MAX_EDIT_CHARS
            && value.acronyms.initials == [0; 2]
            && !is_description(text)
            && content_words(text).nth(MAX_WORDS).is_none();
        if !plain {
            return None;
        }
        let place = Place {
            signature: trigrams.iter().fold(0, |bits, trigram| {
                bits | 1 << (trigram.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 57)
            }),
            start: u32::try_from(self.texts.len()).ok()?,
            words: u32::try_from(self.words.len()).ok()?,
            trigrams: trigrams.len() as u8,
            len: text.len() as u8,
            word_count: content_words(text).count() as u8,
        };
        self.words.extend(content_words(text).map(|word| Word {
            start: (word.as_ptr() as usize - text.as_ptr() as usize) as u8,
            len: word.len() as u8,
        }));
        self.texts.push_str(text);
        Some(place)
    }

    /// The text `number`, or `None` when it is not plain.
    pub fn query(&self, number: usize) -> Option<CompactQuery<'_>> {
        let place = self.places.get(number).filter(|place| place.len > 0)?;
        Some(CompactQuery {
            texts: self,
            place,
            pattern: AsciiPattern::new(self.text(place).as_bytes()),
        })
    }

    fn text(&self, place: &Place) -> &str {
        let start = place.start as usize;
        &self.texts[start..start + usize::from(place.len)]
    }

    fn words(&self, place: &Place) -> impl Iterator<Item = &str> + Clone {
        let text = self.text(place);
        let first = place.words as usize;
        self.words[first..first + usize::from(place.word_count)]
            .iter()
            .map(move |word| &text[usize::from(word.start)..usize::from(word.start + word.len)])
    }

    /// [`distinct_words`](crate::distinct_words) of two plain texts that differ.
    fn distinct_words(&self, left: &Place, right: &Place) -> bool {
        // One word each: shared, neither has its own.
        if left.word_count.max(right.word_count) < 2 {
            return false;
        }
        let (left, right) = (self.words(left), self.words(right));
        let shared = left
            .clone()
            .any(|word| right.clone().any(|other| other == word));
        shared
            && !left
                .clone()
                .all(|word| right.clone().any(|other| related(word, other)))
            && !right
                .clone()
                .all(|word| left.clone().any(|other| related(word, other)))
    }
}

impl CompactQuery<'_> {
    /// What [`field_similarity`](crate::field_similarity) gives for this text
    /// and the text `number`, or `None` when it is below `least`. `compare`
    /// is that function on the two records, called when these texts cannot
    /// tell.
    pub fn similarity(
        &self,
        number: usize,
        least: f32,
        compare: impl FnOnce() -> Option<f32>,
    ) -> Option<f32> {
        let (left, right) = (self.place, &self.texts.places[number]);
        if right.len == 0 {
            return compare().filter(|&similarity| similarity >= least);
        }
        let longest = usize::from(left.len.max(right.len));
        let edits = self.pattern.distance(self.texts.text(right).as_bytes());
        let edit = 1.0 - ratio(edits, longest);
        // A bit that one signature alone has stands for a trigram the other
        // text lacks.
        let shared = |place: &Place, other: &Place| {
            let alone = (place.signature & !other.signature).count_ones();
            usize::from(place.trigrams).saturating_sub(alone as usize)
        };
        let shared = shared(left, right).min(shared(right, left));
        let union = usize::from(left.trigrams) + usize::from(right.trigrams) - shared;
        let overlap = ratio(shared, union.max(1));
        if edit.max(overlap) < least {
            return None;
        }
        if overlap > edit {
            return compare().filter(|&similarity| similarity >= least);
        }
        let distinct = edit > 0.0 && edits > 0 && self.texts.distinct_words(left, right);
        let similarity = if distinct {
            edit * DISTINCT_WORDS_FACTOR
        } else {
            edit
        };
        (similarity >= least).then_some(similarity)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{FieldPath, Map, PreparedRecord, Schema, Text, Value, field_similarity, prepare};

    fn view(record: &PreparedRecord) -> FieldView<'_> {
        FieldView::from(&*record.fields()[0])
    }

    #[test]
    #[allow(clippy::too_many_lines)] // Its texts.
    fn compact_texts_compare_as_the_records_do() {
        let schema = Schema::builder()
            .text(
                FieldPath::parse("t").unwrap(),
                Text {
                    mode: TextMode::Lexical,
                    ..Text::default()
                },
            )
            .build()
            .unwrap();
        let long = "word ".repeat(30);
        let mut texts: Vec<String> = [
            "a",
            "ab",
            "1987-03-14",
            "1987-03-15",
            "1987-04-14",
            "1978-03-14",
            "ab12 3cd",
            "ab12 3ce",
            "ab21 3cd",
            "of the",
            "the of",
            "university of tokyo",
            "univ of tokyo",
            "national institute of oncology",
            "national institute of epidemiology",
            "niosh",
            "national institute for occupational safety and health",
            "école supérieure",
            "ecole superieure",
            "aaaa aaaa",
            "aaaaaaaaa",
            "john.smith12@gmail.com",
            "jon.smith12@gmail.com",
            "- -",
            "x-y",
            "y-x",
        ]
        .map(String::from)
        .into();
        texts.extend([
            long.clone(),
            "a".repeat(64),
            "a".repeat(65),
            "a-".repeat(20),
        ]);
        // Dates and codes, where most pairs share or lack a word.
        let mut state = 7u64;
        let mut next = |bound: u64| {
            state = state.wrapping_mul(0x5851_F42D_4C95_7F2D).wrapping_add(1);
            (state >> 33) % bound
        };
        for _ in 0..150 {
            texts.push(format!("19{}-0{}-1{}", 80 + next(4), 1 + next(3), next(10)));
            texts.push(format!(
                "ab{} {}c{}",
                next(20),
                next(9),
                ["d", "e", "fg"][usize::try_from(next(3)).unwrap()]
            ));
        }
        let records: Vec<_> = texts
            .iter()
            .map(|text| {
                let row = Map::new(vec![("t".into(), Value::Str(text.clone()))]);
                prepare(&schema, &Value::Map(row.unwrap())).unwrap()
            })
            .collect();
        let field = &schema.fields()[0];
        let compact = CompactTexts::new(field, records.iter().map(view));
        let joined = CompactTexts::join(
            records
                .chunks(37)
                .map(|part| CompactTexts::new(field, part.iter().map(view)))
                .collect(),
        );
        assert_eq!(joined.places.len(), records.len());
        let (mut told, mut below) = (0, 0);
        for (a, left) in records.iter().enumerate() {
            assert_eq!(compact.query(a).is_some(), joined.query(a).is_some());
            let Some(query) = compact.query(a) else {
                continue;
            };
            for (b, right) in records.iter().enumerate() {
                let expected = field_similarity(field, &view(left), &view(right));
                for least in [0.0, 0.7, 0.88, 1.0] {
                    let mut asked = false;
                    let found = query.similarity(b, least, || {
                        asked = true;
                        expected
                    });
                    let wanted = expected.filter(|&similarity| similarity >= least);
                    assert_eq!(found, wanted, "{:?} {:?} {least}", texts[a], texts[b]);
                    if let Some(query) = joined.query(a) {
                        assert_eq!(query.similarity(b, least, || expected), wanted);
                    }
                    told += usize::from(!asked);
                    below += usize::from(wanted.is_none());
                }
            }
        }
        assert!(told > 100_000 && below > 100_000, "{told} {below}");
    }
}
