//! Edit distance of texts of any length, for the text mode that compares by
//! it alone (`docs/reference/scoring.md`).
//!
//! Both algorithms keep the differences between neighbouring cells of a
//! column of the dynamic-programming matrix in machine words (Myers, 1999,
//! in the formulation of Hyyrö, 2003). When few edits are allowed, only the
//! cells that many diagonals away from the main one matter: they fit in one
//! word, which slides down one row per character, and the distance along
//! its last diagonal never decreases, so that unrelated texts are told apart
//! after a few characters. When more edits are allowed, the same cells take
//! several words.

use crate::lexical::{edit_similarity, ratio};

/// Edits up to which one word holds every diagonal that matters.
const NARROW: usize = 63;
/// Empty words before the positions of a character, for a window to start
/// above the first row, and after them.
const BEFORE: usize = 2;
const AFTER: usize = 2;
/// Characters after which a distance above the limit is looked for.
const CHECKED: usize = 32;

/// The positions of each character in a text, to compare it with others.
#[derive(Debug, Clone)]
pub struct EditPattern {
    /// Characters of the text.
    len: usize,
    /// Words of a row of `masks`.
    row: usize,
    /// The row of each ASCII character, 0 for one the text lacks.
    ascii: [u16; 128],
    /// The rows of the other characters, in order.
    others: Vec<(char, u32)>,
    /// A bit for each position, row by row; the first one is empty.
    masks: Vec<u64>,
}

impl EditPattern {
    pub fn new(text: &str) -> Self {
        let mut others: Vec<(char, u32)> = text
            .chars()
            .filter(|character| !character.is_ascii())
            .map(|character| (character, 0))
            .collect();
        others.sort_unstable();
        others.dedup();
        let len = text.chars().count();
        let row = len.div_ceil(64) + BEFORE + AFTER;
        let mut pattern = Self {
            len,
            row,
            ascii: [0; 128],
            others,
            masks: vec![0; row],
        };
        // Rows of the ASCII characters present, then of the others.
        let mut rows = 1u16;
        for byte in text.bytes().filter(u8::is_ascii) {
            let known = &mut pattern.ascii[usize::from(byte)];
            if *known == 0 {
                *known = rows;
                rows += 1;
            }
        }
        for (other, row) in pattern.others.iter_mut().zip(u32::from(rows)..) {
            other.1 = row;
        }
        let total = usize::from(rows) + pattern.others.len();
        pattern.masks.resize(total * row, 0);
        for (position, character) in text.chars().enumerate() {
            let start = pattern.start(character);
            pattern.masks[start + BEFORE + position / 64] |= 1 << (position % 64);
        }
        pattern
    }

    /// Where the row of a character starts.
    fn start(&self, character: char) -> usize {
        let row = if character.is_ascii() {
            usize::from(self.ascii[character as usize])
        } else {
            self.others
                .binary_search_by_key(&character, |other| other.0)
                .map_or(0, |place| self.others[place].1 as usize)
        };
        row * self.row
    }

    /// The Levenshtein distance to `text`, of `len` characters, or `None`
    /// above `limit`.
    pub fn within(&self, text: &str, len: usize, limit: usize) -> Option<usize> {
        if self.len.abs_diff(len) > limit {
            return None;
        }
        if self.len == 0 || len == 0 {
            return Some(self.len.max(len));
        }
        if limit <= NARROW && self.len > limit {
            return self.narrow(text, len, limit);
        }
        self.banded(text, len, limit)
    }

    /// [`Self::within`] for at most [`NARROW`] edits, fewer than characters.
    /// Bit 127 of the window is `limit` rows below the main diagonal.
    fn narrow(&self, text: &str, len: usize, limit: usize) -> Option<usize> {
        let mut positive = u128::MAX << (127 - limit);
        let mut negative = 0u128;
        let mut distance = limit;
        // The distance between the two texts is at least that of a cell less
        // the diagonals between them.
        let most = 2 * limit + len - self.len;
        // The window at the first character starts `127 - limit` rows above.
        let first = BEFORE * 64 + limit - 127;
        let diagonal = self.len - limit;
        for (column, character) in text.chars().enumerate() {
            let place = self.start(character) + (first + column) / 64;
            let shift = (first + column) % 64;
            let words = &self.masks[place..place + 3];
            let window = |low: u64, high: u64| (low >> shift) | (high << 1 << (63 - shift));
            let equal = u128::from(window(words[0], words[1]))
                | u128::from(window(words[1], words[2])) << 64;
            let same = ((equal & positive).wrapping_add(positive) ^ positive) | equal | negative;
            let right_up = negative | !(same | positive);
            let right_down = same & positive;
            if column < diagonal {
                distance += usize::from(same >> 127 == 0);
            } else {
                // The last row, one bit lower at each character.
                let last = 126 - (column - diagonal);
                distance += usize::from(right_up >> last & 1 == 1);
                distance -= usize::from(right_down >> last & 1 == 1);
            }
            if distance > most {
                return None;
            }
            positive = right_down | !((same >> 1) | right_up);
            negative = (same >> 1) & right_up;
        }
        (distance <= limit).then_some(distance)
    }

    /// [`Self::within`] for any number of edits, at least the difference of
    /// the lengths: words of 64 rows, of which each character reads those
    /// that a distance of `limit` can go through.
    ///
    /// A path through row `i` and column `j` has at least `|i - j|` edits
    /// before that cell, and after it as many as the ends then differ: when
    /// both add up to more than `limit`, the cell is out of the band. A word
    /// that enters the band below is taken to grow by one a row, and one
    /// that leaves it above, by one a column: never less than the real
    /// cells, and what the band holds of a path within `limit` stays exact.
    fn banded(&self, text: &str, len: usize, limit: usize) -> Option<usize> {
        let limit = limit.min(len.max(self.len));
        let words = self.len.div_ceil(64);
        let rows = |word: usize| (self.len - word * 64).min(64);
        // Rows of the band above and below the diagonal of the start.
        let above = (limit + len - self.len) / 2;
        let below = (limit + self.len - len) / 2;
        // For each word, its rows as differences, and its last cell.
        let mut columns = vec![(u64::MAX, 0u64, 0usize); words];
        let mut ready = 0;
        for (column, character) in (1usize..).zip(text.chars()) {
            let first = column.saturating_sub(above + 1) / 64;
            let last = ((column + below).min(self.len) - 1) / 64;
            while ready <= last {
                let before = ready.checked_sub(1).map_or(0, |word| columns[word].2);
                columns[ready].2 = before + rows(ready);
                ready += 1;
            }
            let start = self.start(character) + BEFORE;
            let masks = &self.masks[start + first..=start + last];
            let (mut up, mut down) = (1u64, 0u64);
            for (word, (&mask, (positive, negative, cell))) in
                (first..).zip(masks.iter().zip(&mut columns[first..=last]))
            {
                let equal = mask | down;
                let same =
                    ((equal & *positive).wrapping_add(*positive) ^ *positive) | equal | *negative;
                let right_up = *negative | !(same | *positive);
                let right_down = same & *positive;
                let bottom = if word + 1 == words {
                    (self.len - 1) % 64
                } else {
                    63
                };
                let (above_up, above_down) = (up, down);
                (up, down) = (right_up >> bottom & 1, right_down >> bottom & 1);
                *cell = *cell + usize::from(up == 1) - usize::from(down == 1);
                let right_up = right_up << 1 | above_up;
                *positive = right_down << 1 | above_down | !(same | right_up);
                *negative = right_up & same;
            }
            // Neighbouring cells differ by one at most: two ends of a word
            // bound those between them.
            if column % CHECKED == 0 {
                let hopeless = (first..=last).all(|word| {
                    let (cell, height) = (columns[word].2, rows(word));
                    let top = if word == first {
                        cell.saturating_sub(height)
                    } else {
                        columns[word - 1].2
                    };
                    let lowest = (top + cell).saturating_sub(height) / 2;
                    // The row of the word nearest to the diagonal of the end.
                    let end = (column + self.len).saturating_sub(len);
                    let nearest = end.clamp(word * 64, word * 64 + height);
                    lowest + nearest.abs_diff(end) > limit
                });
                if hopeless {
                    return None;
                }
            }
        }
        Some(columns[words - 1].2).filter(|&distance| distance <= limit)
    }
}

/// `1 - levenshtein(a, b) / max(len)` over characters, 1 for two empty texts:
/// [`edit_similarity`] without its limit of length. Its cost grows with the
/// length times the distance.
pub fn full_edit_similarity(left: &str, right: &str) -> f32 {
    edit_similarity_from(left, right, 0.0)
}

/// Among the texts with the highest count, the place of the one most similar
/// to all of them, each as many times as it counts: of several misspellings,
/// the one with the fewest errors. The first one on a tie.
///
/// Every text meets every other: long ones are compared by their beginnings,
/// 32,768 characters in all, and above 512 texts the first is taken.
pub fn central(texts: &[(String, u32)]) -> usize {
    const COMPARED: usize = 1 << 15;
    const MANY: usize = 512;
    let most = texts.iter().map(|text| text.1).max();
    if texts.len() > MANY {
        return texts
            .iter()
            .position(|text| Some(text.1) == most)
            .unwrap_or(0);
    }
    let length = COMPARED / texts.len().max(1);
    let texts: Vec<(&str, u32)> = texts
        .iter()
        .map(|(text, count)| {
            let end = text
                .char_indices()
                .nth(length)
                .map_or(text.len(), |at| at.0);
            (&text[..end], *count)
        })
        .collect();
    let mut best = (0, f64::NEG_INFINITY);
    for (place, (text, count)) in texts.iter().enumerate() {
        if Some(*count) == most {
            let similarity: f64 = texts
                .iter()
                .map(|(other, count)| {
                    f64::from(full_edit_similarity(text, other)) * f64::from(*count)
                })
                .sum();
            // Not for the rounding of a sum in another order.
            if similarity > best.1 + 1e-6 {
                best = (place, similarity);
            }
        }
    }
    best.0
}

/// [`full_edit_similarity`] where it is at least `floor`, else that or 0:
/// two long texts that share little are told apart early.
pub(crate) fn edit_similarity_from(left: &str, right: &str, floor: f32) -> f32 {
    if let Some(similarity) = edit_similarity(left, right) {
        return similarity;
    }
    if left == right {
        return 1.0;
    }
    let (left_len, right_len) = (left.chars().count(), right.chars().count());
    let (shorter, (longer, len)) = if left_len <= right_len {
        (left, (right, right_len))
    } else {
        (right, (left, left_len))
    };
    let pattern = EditPattern::new(shorter);
    // One edit more than `floor` allows, whatever the rounding.
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_precision_loss,
        clippy::cast_sign_loss
    )]
    let most = ((1.0 - f64::from(floor)) * len as f64) as usize + 1;
    let mut limit = NARROW.min(most);
    let distance = loop {
        if let Some(distance) = pattern.within(longer, len, limit) {
            break distance;
        }
        if limit >= most.min(len) {
            break len;
        }
        limit = (limit * 4).min(most);
    };
    1.0 - ratio(distance, len)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_central_text_is_the_closest_of_those_that_count_the_most() {
        let place = |texts: &[(&str, u32)]| {
            let texts = texts.iter().map(|&(text, count)| (text.to_owned(), count));
            central(&texts.collect::<Vec<_>>())
        };
        assert_eq!(place(&[]), 0);
        assert_eq!(place(&[("martin", 1), ("marten", 1)]), 0);
        assert_eq!(place(&[("mxrtxn", 1), ("martin", 1), ("martxn", 1)]), 2);
        assert_eq!(
            place(&[("marvin", 1), ("smith", 1), ("martin", 1), ("martyn", 1)]),
            2
        );
        // The count comes first, then weighs on the distances.
        assert_eq!(place(&[("martin", 1), ("smith", 2), ("martyn", 1)]), 1);
        assert_eq!(place(&[("ab", 2), ("zzzz", 2), ("zzzy", 1)]), 1);
    }

    #[test]
    fn long_texts_are_compared_by_their_beginnings() {
        let long = |start: &str| (format!("{start}{}", "é".repeat(200_000)), 1);
        assert_eq!(
            central(&[long("mxrtxn"), long("martin"), long("martxn")]),
            2
        );
        let mut many: Vec<_> = (0..600).map(|at| (format!("text {at}"), 1)).collect();
        many[7].1 = 2;
        assert_eq!(central(&many), 7);
    }

    #[test]
    #[allow(clippy::float_cmp)] // The same value, not a close one.
    fn a_floor_only_hides_what_is_below_it() {
        // Copies of a text of 200 characters with 0 to 200 of them replaced.
        let text: String = ('a'..='t').cycle().take(200).collect();
        for edits in 0..=200 {
            let copy = format!("{}{}", "#".repeat(edits), &text[edits..]);
            let exact = full_edit_similarity(&text, &copy);
            for floor in [0.0, 0.5, 0.7, 0.88, 1.0] {
                let found = edit_similarity_from(&text, &copy, floor);
                assert!(
                    found == exact || (found == 0.0 && exact < floor),
                    "{edits} {floor}: {found} {exact}"
                );
            }
        }
        assert_eq!(edit_similarity_from(&text, &"#".repeat(200), 0.7), 0.0);
    }
}
