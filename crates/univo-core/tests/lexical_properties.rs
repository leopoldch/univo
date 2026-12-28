//! Lexical primitives against naive reference implementations.

// Symmetry and reflexivity must hold exactly, not within a tolerance.
#![allow(clippy::float_cmp)]

use std::collections::BTreeSet;

use proptest::prelude::*;
use univo_core::{
    EditPattern, MAX_EDIT_CHARS, Trigrams, edit_similarity, full_edit_similarity, jaccard,
};

/// Textbook Levenshtein distance over characters, with a full matrix.
fn reference_levenshtein(a: &[char], b: &[char]) -> usize {
    let mut matrix = vec![vec![0usize; b.len() + 1]; a.len() + 1];
    for (i, row) in matrix.iter_mut().enumerate() {
        row[0] = i;
    }
    for (j, cell) in matrix[0].iter_mut().enumerate() {
        *cell = j;
    }
    for i in 1..=a.len() {
        for j in 1..=b.len() {
            let substitution = matrix[i - 1][j - 1] + usize::from(a[i - 1] != b[j - 1]);
            matrix[i][j] = substitution
                .min(matrix[i - 1][j] + 1)
                .min(matrix[i][j - 1] + 1);
        }
    }
    matrix[a.len()][b.len()]
}

/// Padded trigrams as strings, in a set.
fn reference_trigrams(text: &str) -> BTreeSet<String> {
    let padded: Vec<char> = format!("  {text}  ").chars().collect();
    padded
        .windows(3)
        .map(|window| window.iter().collect())
        .collect()
}

#[allow(clippy::cast_precision_loss)]
fn reference_jaccard(a: &str, b: &str) -> f64 {
    let (a, b) = (reference_trigrams(a), reference_trigrams(b));
    let union = a.union(&b).count();
    if union == 0 {
        0.0
    } else {
        a.intersection(&b).count() as f64 / union as f64
    }
}

fn text() -> impl Strategy<Value = String> {
    prop::collection::vec(
        prop_oneof![
            prop::char::range('a', 'f'),
            Just(' '),
            Just('é'),
            Just('ß'),
            any::<char>(),
        ],
        0..24,
    )
    .prop_map(|characters| characters.into_iter().collect())
}

/// A text of up to 300 characters and another some edits away, more often
/// close to it than not.
fn edited_text() -> impl Strategy<Value = (Vec<char>, Vec<char>)> {
    let letter = prop_oneof![
        8 => prop::char::range('a', 'e'),
        1 => Just(' '),
        1 => prop_oneof![Just('é'), Just('ß'), Just('漢'), Just('字')],
    ];
    let edits = prop_oneof![0..12usize, 0..90usize].prop_flat_map({
        let letter = letter.clone();
        move |count| {
            let edit = (any::<prop::sample::Index>(), 0..3u8, letter.clone());
            prop::collection::vec(edit, count)
        }
    });
    (prop::collection::vec(letter, 1..300), edits).prop_map(|(text, edits)| {
        let mut other = text.clone();
        for (place, kind, letter) in edits {
            let place = place.index(other.len());
            match kind {
                0 => other[place] = letter,
                1 => other.insert(place, letter),
                _ if other.len() > 1 => drop(other.remove(place)),
                _ => {}
            }
        }
        (text, other)
    })
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(1024))]

    #[test]
    #[allow(clippy::cast_precision_loss)]
    fn edits_of_long_texts_match_the_reference(
        (left, right) in edited_text(),
        limit in 0..140usize,
    ) {
        let distance = reference_levenshtein(&left, &right);
        let (a, b): (String, String) = (left.iter().collect(), right.iter().collect());
        let pattern = EditPattern::new(&a);
        for limit in [limit, distance, distance.saturating_sub(1), distance + 1, usize::MAX] {
            let expected = (distance <= limit).then_some(distance);
            prop_assert_eq!(pattern.within(&b, right.len(), limit), expected, "{}", limit);
        }
        let similarity = 1.0 - distance as f32 / left.len().max(right.len()) as f32;
        prop_assert_eq!(full_edit_similarity(&a, &b), similarity);
        prop_assert_eq!(full_edit_similarity(&b, &a), similarity);
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(48))]

    /// Bands of several words, which leave the first rows and enter the last
    /// ones on the way: random texts, near copies, and ends moved apart.
    #[test]
    fn many_edits_match_the_reference(
        text in prop::collection::vec(prop::char::range('a', 'd'), 300..900),
        other in prop::collection::vec(prop::char::range('a', 'd'), 0..900),
        edits in prop::collection::vec((any::<prop::sample::Index>(), prop::char::range('a', 'd')), 0..400),
        moved in 0..300usize,
        copied in any::<bool>(),
    ) {
        let other = if copied {
            let mut copy = text.clone();
            for (place, letter) in edits {
                let place = place.index(copy.len());
                copy[place] = letter;
            }
            copy.rotate_left(moved % text.len());
            copy
        } else {
            other
        };
        let distance = reference_levenshtein(&text, &other);
        let (a, b): (String, String) = (text.iter().collect(), other.iter().collect());
        for (own, other, len) in [(&a, &b, other.len()), (&b, &a, text.len())] {
            let pattern = EditPattern::new(own);
            for limit in [64, distance / 2, distance.saturating_sub(1), distance, distance + 1, distance + 70, 5000] {
                let expected = (distance <= limit).then_some(distance);
                prop_assert_eq!(pattern.within(other, len, limit), expected, "{}", limit);
            }
        }
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(4096))]

    #[test]
    #[allow(clippy::cast_precision_loss)]
    fn edit_similarity_matches_the_reference(a in text(), b in text()) {
        let (left, right): (Vec<char>, Vec<char>) = (a.chars().collect(), b.chars().collect());
        let longest = left.len().max(right.len());
        let expected = if longest == 0 {
            1.0
        } else {
            1.0 - reference_levenshtein(&left, &right) as f64 / longest as f64
        };
        let actual = f64::from(edit_similarity(&a, &b).unwrap());
        prop_assert!((actual - expected).abs() < 1e-6, "{actual} != {expected}");
    }

    #[test]
    fn jaccard_of_trigrams_matches_the_reference(a in text(), b in text()) {
        let actual = f64::from(jaccard(&Trigrams::new(&a), &Trigrams::new(&b)));
        prop_assert!((actual - reference_jaccard(&a, &b)).abs() < 1e-6);
    }

    #[test]
    fn similarities_are_symmetric_bounded_and_reflexive(a in text(), b in text()) {
        let edit = edit_similarity(&a, &b).unwrap();
        prop_assert_eq!(edit, edit_similarity(&b, &a).unwrap());
        prop_assert!((0.0..=1.0).contains(&edit));
        prop_assert_eq!(edit_similarity(&a, &a), Some(1.0));
        let overlap = jaccard(&Trigrams::new(&a), &Trigrams::new(&b));
        prop_assert_eq!(overlap, jaccard(&Trigrams::new(&b), &Trigrams::new(&a)));
        prop_assert!((0.0..=1.0).contains(&overlap));
        prop_assert_eq!(jaccard(&Trigrams::new(&a), &Trigrams::new(&a)), 1.0);
    }
}

#[test]
fn an_empty_text_is_as_far_as_the_other_is_long() {
    for len in [1, 63, 64, 65, 431] {
        let text = "a".repeat(len);
        for limit in [len, len + 1, usize::MAX] {
            assert_eq!(EditPattern::new(&text).within("", 0, limit), Some(len));
            assert_eq!(EditPattern::new("").within(&text, len, limit), Some(len));
        }
        assert_eq!(EditPattern::new(&text).within("", 0, len - 1), None);
    }
}

#[test]
fn edit_distance_stops_at_the_length_bound() {
    let at_bound = "x".repeat(MAX_EDIT_CHARS);
    let above = "x".repeat(MAX_EDIT_CHARS + 1);
    assert_eq!(edit_similarity(&at_bound, &at_bound), Some(1.0));
    assert_eq!(edit_similarity(&above, "x"), None);
    assert_eq!(edit_similarity("x", &above), None);
}
