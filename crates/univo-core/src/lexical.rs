//! Lexical similarity of normalized text, as defined in `docs/reference/scoring.md`.
//!
//! The character trigrams of a long text are extracted once per prepared field
//! and kept sorted, so that comparing two of them is a linear merge. Those of a
//! short text take more memory than it does, and are read from it when it is
//! compared. Edit distance is computed at comparison time and only on short
//! strings, where it is cheap and where trigrams are least informative.

use std::borrow::Cow;

/// Strings with more characters than this are compared by trigrams only.
pub const MAX_EDIT_CHARS: usize = 64;

/// Padding added at both ends so that short strings and word boundaries
/// produce trigrams.
const PADDING: char = ' ';

/// Character trigrams of `text` padded with two spaces at each end, in
/// position order: `text.chars().count() + 2` codes. Each trigram is encoded
/// exactly in a `u64`: three 21-bit code points, so equal codes mean equal
/// trigrams.
pub fn positional_trigrams(text: &str) -> Vec<u64> {
    let mut codes = Vec::with_capacity(text.len() + 2);
    codes.extend(trigram_codes(text));
    codes
}

/// [`positional_trigrams`] one by one, without allocating.
pub fn trigram_codes(text: &str) -> impl Iterator<Item = u64> + '_ {
    let padding = u64::from(u32::from(PADDING));
    let mut code = padding << 21 | padding;
    text.chars().chain([PADDING; 2]).map(move |character| {
        code = (code << 21 | u64::from(u32::from(character))) & ((1 << 63) - 1);
        code
    })
}

/// The distinct character trigrams of a text padded with two spaces at each
/// end, sorted; see [`positional_trigrams`].
///
/// Most texts only have characters below U+0400, those of Latin and Greek
/// scripts: a trigram of them takes 30 bits, in the same order. A set with any
/// other character starts with [`WIDE`], then has two halves for each trigram.
#[derive(Clone, PartialEq, Eq)]
pub struct Trigrams(Box<[u32]>);

/// Above every trigram of 30 bits.
const WIDE: u32 = u32::MAX;
/// Above every byte of a text whose characters are all below U+0400.
const NARROW_BYTES: u8 = 0xD0;
/// Bits of a character in a trigram of 30 bits.
const NARROW: u32 = 10;

impl Trigrams {
    /// The trigrams of `text`.
    pub fn new(text: &str) -> Self {
        // Below U+0400, a character takes two bytes at most, the first one
        // below 0xD0.
        if text.bytes().all(|byte| byte < NARROW_BYTES) {
            // Most texts are short: sorted in place, then copied once.
            let (mut short, mut long) = ([0; MAX_EDIT_CHARS + 2], Vec::new());
            let codes = if let Some(short) = short.get_mut(..text.len() + 2) {
                short
            } else {
                long.resize(text.len() + 2, 0);
                long.as_mut_slice()
            };
            let mut count = 0;
            let mut code = u32::from(PADDING) << NARROW | u32::from(PADDING);
            for (place, character) in codes.iter_mut().zip(text.chars().chain([PADDING; 2])) {
                code = (code << NARROW | u32::from(character)) & ((1 << (3 * NARROW)) - 1);
                *place = code;
                count += 1;
            }
            let codes = &mut codes[..count];
            codes.sort_unstable();
            let mut distinct = 0;
            for place in 0..codes.len() {
                if place == 0 || codes[place] != codes[distinct - 1] {
                    codes[distinct] = codes[place];
                    distinct += 1;
                }
            }
            return Self((&codes[..distinct]).into());
        }
        let mut codes = positional_trigrams(text);
        codes.sort_unstable();
        codes.dedup();
        #[allow(clippy::cast_possible_truncation)] // The two halves of a code.
        let halves = codes
            .iter()
            .flat_map(|&code| [(code >> 32) as u32, code as u32]);
        Self(std::iter::once(WIDE).chain(halves).collect())
    }

    /// The two halves of each trigram, when some take more than 30 bits.
    fn wide(&self) -> Option<&[[u32; 2]]> {
        let (&WIDE, halves) = self.0.split_first()? else {
            return None;
        };
        Some(halves.as_chunks().0)
    }

    /// How many there are: at least one, that of an empty text.
    #[allow(clippy::len_without_is_empty)] // Never empty.
    pub fn len(&self) -> usize {
        self.wide().map_or(self.0.len(), <[_]>::len)
    }

    /// The code of each trigram as [`positional_trigrams`] gives it, in order.
    pub fn iter(&self) -> impl Iterator<Item = u64> + '_ {
        let (narrow, wide) = match self.wide() {
            Some(wide) => (&[][..], wide),
            None => (&*self.0, &[][..]),
        };
        let narrow = narrow.iter().map(|&code| {
            let character = |place: u32| u64::from(code >> (place * NARROW) & ((1 << NARROW) - 1));
            character(2) << 42 | character(1) << 21 | character(0)
        });
        narrow.chain(wide.iter().map(|&halves| joined(halves)))
    }
}

impl std::fmt::Debug for Trigrams {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_list().entries(self.iter()).finish()
    }
}

fn joined([high, low]: [u32; 2]) -> u64 {
    u64::from(high) << 32 | u64::from(low)
}

/// Jaccard index of the trigrams of two texts.
pub fn jaccard(left: &Trigrams, right: &Trigrams) -> f32 {
    let shared = match (left.wide(), right.wide()) {
        (None, None) => shared(&left.0, &right.0),
        (Some(left), Some(right)) => shared(left, right),
        // A trigram of one may still be in the other.
        _ => {
            let [left, right] = [left, right].map(|set| set.iter().collect::<Vec<_>>());
            shared(&left, &right)
        }
    };
    ratio(shared, left.len() + right.len() - shared)
}

/// The trigrams a prepared field keeps of its text: those of a text too long
/// for an edit distance.
pub(crate) fn kept_trigrams(text: &str) -> Option<Trigrams> {
    text.chars()
        .nth(MAX_EDIT_CHARS)
        .is_some()
        .then(|| Trigrams::new(text))
}

/// The larger of the edit similarity of two texts of at most
/// [`MAX_EDIT_CHARS`] characters and of the Jaccard index of their trigrams,
/// and whether it is the first; the second alone for longer texts, whose
/// trigrams are given when they are kept.
pub(crate) fn similarity(
    (left, left_kept): (&str, Option<&Trigrams>),
    (right, right_kept): (&str, Option<&Trigrams>),
) -> (f32, bool) {
    let Some(edit) = edit_similarity(left, right) else {
        let set = |text, kept| match kept {
            Some(kept) => Cow::Borrowed(kept),
            None => Cow::Owned(Trigrams::new(text)),
        };
        let (left, right) = (set(left, left_kept), set(right, right_kept));
        return (jaccard(&left, &right), false);
    };
    // Equal texts, which most fields of a duplicate are.
    if left == right {
        return (edit, true);
    }
    let narrow = |text: &str| text.bytes().all(|byte| byte < NARROW_BYTES);
    let trigrams = if narrow(left) && narrow(right) {
        short_jaccard(left, right, |code: u32, character| {
            (code << NARROW | u32::from(character)) & ((1 << (3 * NARROW)) - 1)
        })
    } else {
        short_jaccard(left, right, |code: u64, character| {
            (code << 21 | u64::from(u32::from(character))) & ((1 << 63) - 1)
        })
    };
    if edit >= trigrams {
        (edit, true)
    } else {
        (trigrams, false)
    }
}

/// An ASCII text of at most [`MAX_EDIT_CHARS`] characters, ready to be compared
/// with many others.
pub struct ShortText {
    pattern: AsciiPattern,
    /// Its distinct trigrams by hash, and how many there are.
    codes: [u32; SHORT_PLACES],
    /// The number of the trigram in each place, from 1; 0 for none.
    numbers: [u8; SHORT_PLACES],
    trigrams: usize,
}

/// Places of the table of a [`ShortText`]: about a quarter are taken.
const SHORT_PLACES: usize = 256;

impl ShortText {
    /// `None` for a text that is not ASCII, or too long.
    pub fn new(text: &str) -> Option<Self> {
        if !text.is_ascii() || text.len() > MAX_EDIT_CHARS {
            return None;
        }
        let mut short = Self {
            pattern: AsciiPattern::new(text.as_bytes()),
            codes: [0; SHORT_PLACES],
            numbers: [0; SHORT_PLACES],
            trigrams: 0,
        };
        for code in ascii_trigrams(text) {
            let place = short.place(code);
            if short.numbers[place] == 0 {
                short.trigrams += 1;
                short.codes[place] = code;
                #[allow(clippy::cast_possible_truncation)] // At most two more than characters.
                let number = short.trigrams as u8;
                short.numbers[place] = number;
            }
        }
        Some(short)
    }

    /// Where a trigram is, or would be.
    fn place(&self, code: u32) -> usize {
        let mut place = (code.wrapping_mul(0x9E37_79B9) >> 24) as usize;
        while self.numbers[place] != 0 && self.codes[place] != code {
            place = (place + 1) % SHORT_PLACES;
        }
        place
    }

    /// What `lexical_similarity` gives for this text and `other`, which has so
    /// many distinct `trigrams`, and whether it is the edit similarity; `None`
    /// when `other` is not ASCII, or too long.
    pub fn similarity(&self, other: &str, trigrams: usize) -> Option<(f32, bool)> {
        if !other.is_ascii() || other.len() > MAX_EDIT_CHARS {
            return None;
        }
        let longest = self.pattern.len.max(other.len());
        let edit = match longest {
            0 => 1.0,
            _ => 1.0 - ratio(self.pattern.distance(other.as_bytes()), longest),
        };
        // One bit for each trigram of this text; the lowest for no trigram.
        let mut found = 0u128;
        for code in ascii_trigrams(other) {
            found |= 1 << self.numbers[self.place(code)];
        }
        let shared = (found >> 1).count_ones() as usize;
        let overlap = ratio(shared, self.trigrams + trigrams - shared);
        Some(if edit >= overlap {
            (edit, true)
        } else {
            (overlap, false)
        })
    }
}

impl std::fmt::Debug for ShortText {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let trigrams = self.trigrams;
        f.debug_struct("ShortText")
            .field("trigrams", &trigrams)
            .finish_non_exhaustive()
    }
}

/// The trigrams of an ASCII text in order of position, as codes of their own.
fn ascii_trigrams(text: &str) -> impl Iterator<Item = u32> + '_ {
    let mut code = u32::from(b' ') << 8 | u32::from(b' ');
    text.bytes().chain([b' '; 2]).map(move |byte| {
        code = (code << 8 | u32::from(byte)) & 0x00FF_FFFF;
        code
    })
}

/// Places of the table of [`short_jaccard`]: at most half of them are taken.
const PLACES: usize = 4 * MAX_EDIT_CHARS + 8;

/// [`jaccard`] of two texts of at most [`MAX_EDIT_CHARS`] characters, without
/// allocating: each trigram is put once in a small table, where the other text
/// finds it. `next` gives the code of a trigram from the one before and its last
/// character.
fn short_jaccard<T: Copy + Default + PartialEq + Into<u64>>(
    left: &str,
    right: &str,
    next: impl Fn(T, char) -> T,
) -> f32 {
    let mut codes = [T::default(); PLACES];
    // Which of the two texts have the trigram: one bit each.
    let mut held = [0u8; PLACES];
    let (mut union, mut shared) = (0, 0);
    let padding = next(next(T::default(), PADDING), PADDING);
    for (text, own) in [(left, 1u8), (right, 2)] {
        let mut code = padding;
        for character in text.chars().chain([PADDING; 2]) {
            code = next(code, character);
            #[allow(clippy::cast_possible_truncation)] // Below PLACES.
            let mut place = (((code.into().wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 32)
                * PLACES as u64)
                >> 32) as usize;
            while held[place] != 0 && codes[place] != code {
                place = (place + 1) % PLACES;
            }
            if held[place] & own == 0 {
                union += usize::from(held[place] == 0);
                shared += usize::from(held[place] != 0);
                codes[place] = code;
                held[place] |= own;
            }
        }
    }
    ratio(shared, union)
}

/// How many values two sorted sets have in common. Without a branch on their
/// order, which nothing predicts.
fn shared<T: Ord>(left: &[T], right: &[T]) -> usize {
    let (mut i, mut j, mut shared) = (0, 0, 0);
    while i < left.len() && j < right.len() {
        let (a, b) = (&left[i], &right[j]);
        shared += usize::from(a == b);
        i += usize::from(a <= b);
        j += usize::from(b <= a);
    }
    shared
}

/// `1 - levenshtein(a, b) / max(len)` over characters, or `None` when either
/// string is longer than [`MAX_EDIT_CHARS`].
pub fn edit_similarity(left: &str, right: &str) -> Option<f32> {
    if left.is_ascii() && right.is_ascii() {
        if left.len() > MAX_EDIT_CHARS || right.len() > MAX_EDIT_CHARS {
            return None;
        }
        let longest = left.len().max(right.len());
        if longest == 0 {
            return Some(1.0);
        }
        return Some(
            1.0 - ratio(
                levenshtein_ascii(left.as_bytes(), right.as_bytes()),
                longest,
            ),
        );
    }
    let mut a = [char::MIN; MAX_EDIT_CHARS];
    let mut b = [char::MIN; MAX_EDIT_CHARS];
    let a = fill(&mut a, left)?;
    let b = fill(&mut b, right)?;
    let longest = a.len().max(b.len());
    if longest == 0 {
        return Some(1.0);
    }
    Some(1.0 - ratio(levenshtein(a, b), longest))
}

fn fill<'a>(buffer: &'a mut [char; MAX_EDIT_CHARS], text: &str) -> Option<&'a [char]> {
    let mut length = 0;
    for character in text.chars() {
        *buffer.get_mut(length)? = character;
        length += 1;
    }
    Some(&buffer[..length])
}

/// Levenshtein distance by Myers' bit-parallel algorithm, in Hyyro's
/// formulation for the global distance: one machine word holds a column of
/// the dynamic-programming matrix, so the cost is linear in the text length.
/// The pattern has at most [`MAX_EDIT_CHARS`] = 64 characters.
fn levenshtein(pattern: &[char], text: &[char]) -> usize {
    if pattern.is_empty() {
        return text.len();
    }
    let masks = PatternMasks::new(pattern);
    bit_parallel(
        pattern.len(),
        text.iter().map(|&character| masks.get(character)),
    )
}

/// [`levenshtein`] for ASCII text, with the position masks in a table
/// indexed by byte instead of a search per character.
fn levenshtein_ascii(pattern: &[u8], text: &[u8]) -> usize {
    AsciiPattern::new(pattern).distance(text)
}

/// The positions of each byte in an ASCII text of at most [`MAX_EDIT_CHARS`],
/// to compare it with others.
pub(crate) struct AsciiPattern {
    masks: [u64; 128],
    len: usize,
}

impl AsciiPattern {
    pub(crate) fn new(pattern: &[u8]) -> Self {
        let mut masks = [0u64; 128];
        for (position, &byte) in pattern.iter().enumerate() {
            masks[usize::from(byte & 0x7F)] |= 1 << position;
        }
        Self {
            masks,
            len: pattern.len(),
        }
    }

    /// The Levenshtein distance to an ASCII `text`.
    pub(crate) fn distance(&self, text: &[u8]) -> usize {
        if self.len == 0 {
            return text.len();
        }
        let masks = text
            .iter()
            .map(|&byte| self.masks[usize::from(byte & 0x7F)]);
        bit_parallel(self.len, masks)
    }
}

/// The recurrence of Myers' algorithm over the position masks of each text
/// character in the pattern, for a pattern of `length` <= 64 characters.
fn bit_parallel(length: usize, text_masks: impl Iterator<Item = u64>) -> usize {
    let last = 1u64 << (length - 1);
    let mut positive = if length == 64 {
        u64::MAX
    } else {
        (1u64 << length) - 1
    };
    let mut negative = 0u64;
    let mut distance = length;
    for equal in text_masks {
        let vertical = equal | negative;
        let horizontal = ((equal & positive).wrapping_add(positive) ^ positive) | equal;
        let mut horizontal_positive = negative | !(horizontal | positive);
        let mut horizontal_negative = positive & horizontal;
        if horizontal_positive & last != 0 {
            distance += 1;
        }
        if horizontal_negative & last != 0 {
            distance -= 1;
        }
        horizontal_positive = (horizontal_positive << 1) | 1;
        horizontal_negative <<= 1;
        positive = horizontal_negative | !(vertical | horizontal_positive);
        negative = horizontal_positive & vertical;
    }
    distance
}

/// For each pattern character, the bit mask of its positions: a table for
/// ASCII characters, the bulk of most text, and a short list for the others.
struct PatternMasks {
    ascii: [u64; 128],
    others: [(char, u64); MAX_EDIT_CHARS],
    len: usize,
}

impl PatternMasks {
    fn new(pattern: &[char]) -> Self {
        let mut table = Self {
            ascii: [0; 128],
            others: [(char::MIN, 0); MAX_EDIT_CHARS],
            len: 0,
        };
        for (position, &character) in pattern.iter().enumerate() {
            let bit = 1 << position;
            if character.is_ascii() {
                table.ascii[character as usize] |= bit;
                continue;
            }
            if let Some((_, mask)) = table.others[..table.len]
                .iter_mut()
                .find(|(known, _)| *known == character)
            {
                *mask |= bit;
            } else {
                table.others[table.len] = (character, bit);
                table.len += 1;
            }
        }
        table
    }

    fn get(&self, character: char) -> u64 {
        if character.is_ascii() {
            return self.ascii[character as usize];
        }
        self.others[..self.len]
            .iter()
            .find_map(|&(known, mask)| (known == character).then_some(mask))
            .unwrap_or(0)
    }
}

/// `numerator / denominator` for counts bounded by the input sizes.
#[allow(clippy::cast_precision_loss)]
pub(crate) fn ratio(numerator: usize, denominator: usize) -> f32 {
    numerator as f32 / denominator as f32
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trigrams_are_padded_sorted_and_unique() {
        let codes = Trigrams::new("aaa");
        // "  aaa  ": "  a", " aa", "aaa", "aa ", "a  "; "aaa" appears once.
        assert_eq!(codes.len(), 5);
        assert!(codes.iter().is_sorted());
        // "    " has the single trigram "   ".
        assert_eq!(Trigrams::new("").len(), 1);
    }

    #[test]
    fn trigrams_are_the_same_on_30_bits_and_on_64() {
        let texts = [
            "",
            "a",
            "paris",
            "\u{3FF}",
            "\u{400}",
            "a\u{3FF}b",
            "a\u{400}b",
            "\u{7FF}",
            "\u{e9}cole \u{3B1}",
            "\u{41C}\u{43E}\u{441}\u{43A}\u{432}\u{430} paris",
            "\u{6771}\u{4EAC} paris",
            "\u{10FFFF}\u{10FFFF}\u{10FFFF}",
            "paris \u{1F600}",
        ];
        let sets = texts.map(|text| {
            let mut codes = positional_trigrams(text);
            codes.sort_unstable();
            codes.dedup();
            let set = Trigrams::new(text);
            assert_eq!(set.iter().collect::<Vec<_>>(), codes, "{text:?}");
            assert_eq!(set.len(), codes.len(), "{text:?}");
            // As documented: on 30 bits below U+0400, and only there.
            assert_eq!(set.wide().is_none(), text.chars().all(|c| c < '\u{400}'));
            (set, codes)
        });
        for (left, left_codes) in &sets {
            for (right, right_codes) in &sets {
                let both = left_codes
                    .iter()
                    .filter(|code| right_codes.contains(code))
                    .count();
                let all = left_codes.len() + right_codes.len() - both;
                assert!((jaccard(left, right) - ratio(both, all)).abs() < f32::EPSILON);
            }
        }
    }

    #[test]
    fn short_texts_are_compared_as_their_kept_trigrams_are() {
        let characters = ['a', 'b', 'c', ' ', '\u{0}', '\u{e9}', '\u{3FF}'];
        let wide = ['\u{400}', '\u{6771}', '\u{10FFFF}'];
        let mut state = 7usize;
        let mut below = |bound: usize| {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1);
            (state >> 33) % bound
        };
        let ascii = &characters[..5];
        let mut texts: Vec<String> = (0..160)
            .map(|number| {
                let length = [0, 1, 2, 5, 9, 27, 63, MAX_EDIT_CHARS][number % 8];
                let characters = match number / 8 % 4 {
                    0 => [&characters[..], &wide].concat(),
                    1 => characters.to_vec(),
                    _ => ascii.to_vec(),
                };
                (0..length)
                    .map(|_| characters[below(characters.len())])
                    .collect()
            })
            .collect();
        // As many different trigrams as two texts can have.
        for first in [' ', '\u{100}', '\u{4E00}', '\u{5E00}'] {
            let first = u32::from(first);
            let text = (first..).filter_map(char::from_u32).take(MAX_EDIT_CHARS);
            texts.push(text.collect());
        }
        let (mut by_trigrams, mut by_edits, mut prepared) = (0, 0, 0);
        for left in &texts {
            for right in &texts {
                let edit = edit_similarity(left, right).unwrap();
                let overlap = jaccard(&Trigrams::new(left), &Trigrams::new(right));
                let (found, edited) = similarity((left, None), (right, None));
                assert_eq!(
                    found.to_bits(),
                    edit.max(overlap).to_bits(),
                    "{left:?} {right:?}"
                );
                assert_eq!(edited, edit >= overlap, "{left:?} {right:?}");
                let short = ShortText::new(left);
                assert_eq!(short.is_some(), left.is_ascii());
                if let Some(short) = short {
                    let expected = right.is_ascii().then_some((found, edited));
                    let trigrams = Trigrams::new(right).len();
                    assert_eq!(
                        short.similarity(right, trigrams),
                        expected,
                        "{left:?} {right:?}"
                    );
                    prepared += 1;
                }
                by_trigrams += usize::from(!edited);
                by_edits += usize::from(edited);
            }
        }
        assert!(
            by_trigrams > 100 && by_edits > 100 && prepared > 5_000,
            "{by_trigrams} {by_edits}"
        );
    }

    #[test]
    fn only_texts_too_long_for_an_edit_distance_keep_their_trigrams() {
        let long = "\u{e9}t".repeat(MAX_EDIT_CHARS / 2);
        assert_eq!(kept_trigrams(&long), None);
        let longer = long.clone() + "s";
        let kept = kept_trigrams(&longer).unwrap();
        assert_eq!(kept, Trigrams::new(&longer));
        // A long text and a short one, whose trigrams are not kept.
        let expected = jaccard(&Trigrams::new(&long), &kept);
        let found = similarity((&long, None), (&longer, Some(&kept)));
        assert_eq!(found, (expected, false));
        let found = similarity((&longer, Some(&kept)), (&long, None));
        assert_eq!(found, (expected, false));
    }

    #[test]
    fn edit_similarity_matches_known_distances() {
        let similarity = |a, b| edit_similarity(a, b).unwrap();
        assert!((similarity("amazon", "amiazon") - (1.0 - 1.0 / 7.0)).abs() < 1e-6);
        assert!((similarity("kitten", "sitting") - (1.0 - 3.0 / 7.0)).abs() < 1e-6);
        assert!((similarity("", "") - 1.0).abs() < f32::EPSILON);
        assert!(similarity("abc", "").abs() < f32::EPSILON);
        assert!((similarity("é", "e") - 0.0).abs() < f32::EPSILON);
    }

    #[test]
    fn long_strings_skip_edit_distance() {
        let long = "a".repeat(MAX_EDIT_CHARS + 1);
        assert_eq!(edit_similarity(&long, "a"), None);
        assert!(edit_similarity(&"a".repeat(MAX_EDIT_CHARS), "a").is_some());
    }
}
