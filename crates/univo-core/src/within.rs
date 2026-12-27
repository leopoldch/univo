//! Texts whose words another one holds: "3393 peachtree rd." and "3393
//! peachtree rd., lenox square mall", "four seasons" and "four seasons grill
//! room". Their similarity is low, since the longer one has much of its own,
//! yet one source often writes what another leaves out.
//!
//! Only learned weights read this ([`Level::Partial`](crate::Level)): how much
//! it says depends on the field, which they measure. No similarity nor score
//! changes. The texts that hold a given one are found by equal hashes
//! ([`word_sequence`], [`word_runs`]), not by comparing it with each.

use std::hash::Hasher;

use rustc_hash::FxHasher;

use crate::acronym::{is_skippable, words};
use crate::distinct::MAX_WORDS;

/// Letters and digits the shorter text has at least: "st" or "12" is in too
/// many others.
const LEAST_CHARS: usize = 3;

/// The words of a text, or `None` when it has more than [`MAX_WORDS`]:
/// descriptions hold too much by chance.
fn read<'a, T: Copy>(
    text: &'a str,
    buffer: &mut [T; MAX_WORDS],
    each: impl Fn(&'a str) -> T,
) -> Option<usize> {
    let mut len = 0;
    for word in words(text) {
        *buffer.get_mut(len)? = each(word);
        len += 1;
    }
    Some(len)
}

fn hash_of(word: &str) -> u64 {
    let mut hasher = FxHasher::default();
    hasher.write(word.as_bytes());
    hasher.finish()
}

/// The hash of a run of words that grows at its end, and whether it says
/// enough: a word that is no article nor preposition, and [`LEAST_CHARS`].
#[derive(Default)]
struct Run {
    hasher: FxHasher,
    chars: usize,
    content: bool,
}

impl Run {
    fn push(&mut self, word: &str, hash: u64) {
        self.hasher.write_u64(hash);
        if self.chars < LEAST_CHARS {
            self.chars += word.chars().take(LEAST_CHARS).count();
        }
        self.content = self.content || !is_skippable(word);
    }

    /// Never 0.
    fn hash(&self) -> Option<u64> {
        (self.content && self.chars >= LEAST_CHARS).then(|| self.hasher.finish().max(1))
    }
}

/// The hash of the words of one text ([`word_sequence`]) when they follow each
/// other, in order, among those of the other, which has more. Case, punctuation and spaces are those of
/// normalized texts: only letters and digits make words.
pub fn held_words(left: &str, right: &str) -> Option<u64> {
    let (mut a, mut b) = ([""; MAX_WORDS], [""; MAX_WORDS]);
    let a_len = read(left, &mut a, |word| word)?;
    let b_len = read(right, &mut b, |word| word)?;
    let (short, long) = if a_len < b_len {
        (&a[..a_len], &b[..b_len])
    } else {
        (&b[..b_len], &a[..a_len])
    };
    if short.is_empty() || short.len() == long.len() {
        return None;
    }
    if !long.windows(short.len()).any(|run| run == short) {
        return None;
    }
    let mut run = Run::default();
    for word in short {
        run.push(word, hash_of(word));
    }
    run.hash()
}

/// The words of a text, for the others that may hold them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WordSequence {
    /// Their hash, never 0, or `None` when no text can hold them.
    pub hash: Option<u64>,
    /// Whether it has several words: another text may then be one of its runs.
    pub several: bool,
}

/// The words of `text` as [`word_runs`] of another one gives them.
pub fn word_sequence(text: &str) -> WordSequence {
    let mut run = Run::default();
    let mut count = 0;
    for word in words(text) {
        count += 1;
        // The other one has more words, and at most MAX_WORDS.
        if count == MAX_WORDS {
            return WordSequence {
                hash: None,
                several: true,
            };
        }
        run.push(word, hash_of(word));
    }
    WordSequence {
        hash: run.hash(),
        several: count > 1,
    }
}

/// Calls `visit` with the hash of each run of words of `text` that may be a
/// whole other text ([`word_sequence`]). At most 135 of them.
pub fn word_runs(text: &str, mut visit: impl FnMut(u64)) {
    let mut buffer = [("", 0); MAX_WORDS];
    let Some(len) = read(text, &mut buffer, |word| (word, hash_of(word))) else {
        return;
    };
    for first in 0..len {
        let mut run = Run::default();
        for (last, &(word, hash)) in buffer[..len].iter().enumerate().skip(first) {
            run.push(word, hash);
            if last + 1 - first == len {
                break;
            }
            if let Some(hash) = run.hash() {
                visit(hash);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HELD: &[(&str, &str)] = &[
        ("3393 peachtree rd.", "3393 peachtree rd. lenox square mall"),
        ("four seasons", "four seasons grill room"),
        ("grill room", "four seasons (grill-room)"),
        ("new york", "new york city"),
        ("école", "l'école du nord"),
        ("東京都", "東京都 港区"),
        ("a b c", "x a b c"),
    ];
    const APART: &[(&str, &str)] = &[
        // Not whole words, not in order, not next to each other.
        ("four season", "four seasons grill room"),
        ("seasons four", "four seasons grill room"),
        ("four grill", "four seasons grill room"),
        // As many words, or none.
        ("four seasons", "four seasons"),
        ("four seasons", "four-seasons."),
        ("", "four seasons"),
        ("...", "four seasons"),
        // Too little to say anything.
        ("12", "12 main street"),
        ("of the", "bank of the west"),
        // A description.
        ("a b c", "a b c d e f g h i j k l m n o p q"),
    ];

    #[test]
    fn a_text_holds_the_words_of_another_in_order() {
        for (pairs, expected) in [(HELD, true), (APART, false)] {
            for (a, b) in pairs {
                assert_eq!(held_words(a, b).is_some(), expected, "{a} / {b}");
                assert_eq!(held_words(b, a), held_words(a, b), "{b} / {a}");
            }
        }
    }

    #[test]
    fn hashes_find_what_the_words_say() {
        let mut texts: Vec<String> = HELD
            .iter()
            .chain(APART)
            .flat_map(|&(a, b)| [a.to_owned(), b.to_owned()])
            .collect();
        // Runs of three words, up to one more than the longest name.
        let words = ["of", "ka", "lyon"];
        for number in 0..3usize.pow(5) {
            let digits = std::iter::successors(Some(number), |rest| Some(rest / 3));
            let chosen = digits.map(|rest| words[rest % 3]).take(number % 5 + 1);
            texts.push(chosen.collect::<Vec<_>>().join(" "));
        }
        for len in MAX_WORDS - 2..=MAX_WORDS + 1 {
            texts.push(vec!["lyon"; len].join(" "));
        }
        let mut held = 0;
        for a in &texts {
            let WordSequence { hash, several } = word_sequence(a);
            assert_eq!(several, words_of(a) > 1, "{a}");
            for b in &texts {
                let mut found = false;
                word_runs(b, |run| found |= Some(run) == hash);
                let longer = words_of(b) > words_of(a);
                let expected = held_words(a, b).filter(|_| longer);
                assert_eq!(found.then_some(hash).flatten(), expected, "{a} / {b}");
                held += usize::from(found);
            }
        }
        assert!(held > 1_000, "{held}");
    }

    fn words_of(text: &str) -> usize {
        words(text).count()
    }
}
