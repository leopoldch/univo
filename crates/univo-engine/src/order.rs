//! Orders shared by many types, so that few copies of the sort are compiled:
//! the standard one takes about 5 KB of the wheel for each type and order.

/// What items are ordered by, then their place: the type that the values of a
/// report are sorted by too.
pub(crate) type Key = (u64, u64, u32);

/// Sorts `items` by two numbers, and equal ones by their place.
pub(crate) fn sort_by_numbers<T>(items: &mut Vec<T>, numbers: impl Fn(&T) -> (u64, u64)) {
    let mut keys: Vec<Key> = items
        .iter()
        .zip(0u32..)
        .map(|(item, place)| {
            let (first, second) = numbers(item);
            (first, second, place)
        })
        .collect();
    debug_assert_eq!(keys.len(), items.len());
    if keys.is_sorted() {
        return;
    }
    keys.sort_unstable();
    let mut taken: Vec<Option<T>> = items.drain(..).map(Some).collect();
    let ordered = keys.iter().map(|&(_, _, place)| place as usize);
    items.extend(ordered.filter_map(|place| taken[place].take()));
}

/// Sorts a few items in place, in a time that grows with the square of their
/// count: for the fields of a record.
pub(crate) fn sort_few<T>(items: &mut [T], before: impl Fn(&T, &T) -> bool) {
    for end in 1..items.len() {
        let mut at = end;
        while at > 0 && before(&items[at], &items[at - 1]) {
            items.swap(at, at - 1);
            at -= 1;
        }
    }
}

/// A number in the order of [`f64::total_cmp`].
pub(crate) fn rank(value: f64) -> u64 {
    let bits = value.to_bits();
    if value.is_sign_negative() {
        !bits
    } else {
        bits | 1 << 63
    }
}

/// Two slots as one number, in the order of the pair.
pub(crate) fn pair_rank((first, second): (usize, usize)) -> u64 {
    debug_assert!(first >> 32 == 0 && second >> 32 == 0);
    (first as u64) << 32 | second as u64
}

/// The slots of [`pair_rank`].
pub(crate) fn unranked(pair: u64) -> (usize, usize) {
    #[allow(clippy::cast_possible_truncation)] // Each half is a slot.
    ((pair >> 32) as usize, pair as u32 as usize)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_rank_as_their_total_order() {
        let values = [
            f64::NEG_INFINITY,
            -2.5,
            -f64::MIN_POSITIVE,
            -0.0,
            0.0,
            f64::from_bits(1),
            1.0,
            f64::INFINITY,
            f64::NAN,
        ];
        for left in values {
            for right in values {
                assert_eq!(rank(left).cmp(&rank(right)), left.total_cmp(&right));
            }
        }
    }

    #[test]
    fn items_sort_by_two_numbers_then_by_place() {
        let mut state = 7u64;
        let mut random = |below: u64| {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1);
            (state >> 33) % below
        };
        for len in [0, 1, 2, 3, 40, 500] {
            let items: Vec<(u64, u64, String)> = (0..len)
                .map(|place| (random(5), random(4), format!("item {place}")))
                .collect();
            let mut expected = items.clone();
            expected.sort_by_key(|item| (item.0, item.1));
            let mut sorted = items.clone();
            sort_by_numbers(&mut sorted, |item| (item.0, item.1));
            assert_eq!(sorted, expected);
            let mut few = items;
            sort_few(&mut few, |a, b| (a.0, a.1) < (b.0, b.1));
            assert_eq!(few, expected);
        }
    }

    #[test]
    fn pairs_rank_by_their_first_slot() {
        let last = u32::MAX as usize;
        let pairs = [(0, 0), (0, last), (1, 0), (1, 2), (last, 0), (last, last)];
        assert!(pairs.map(pair_rank).is_sorted_by(|a, b| a < b));
        assert_eq!(pairs.map(pair_rank).map(unranked), pairs);
    }
}
