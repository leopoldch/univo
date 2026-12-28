//! Slots kept in a list with a few bits of what they hold, so that most are
//! rejected without reading anything else.

use std::ops::Range;

/// A slot, then its 96 bits.
pub type Tagged = [u32; 4];

/// Some of the entries, the most bits that one may lack of those searched for,
/// then have beside them, and the first slot asked for.
pub type Near = (Range<usize>, [u8; 2], u32);

/// Adds to `kept` the slots of the entries of each of
/// `lists` that are as near to `own` as it asks, in order.
///
/// # Panics
/// When a list is not within `entries`.
pub fn keep_near(own: [u32; 3], entries: &[Tagged], lists: &[Near], kept: &mut Vec<u32>) {
    #[cfg(target_arch = "x86_64")]
    if std::arch::is_x86_feature_detected!("popcnt") {
        if std::arch::is_x86_feature_detected!("avx2") {
            // SAFETY: the CPU has `popcnt` and `avx2`, the only features the
            // function enables; it accepts any arguments.
            #[allow(unsafe_code)]
            return unsafe { with_avx2(own, entries, lists, kept) };
        }
        // SAFETY: the CPU has `popcnt`, the only feature the function
        // enables; it accepts any arguments.
        #[allow(unsafe_code)]
        return unsafe { with_popcnt(own, entries, lists, kept) };
    }
    keep(own, entries, lists, kept);
}

/// [`keep`], compiled for CPUs with `popcnt`.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "popcnt")]
fn with_popcnt(own: [u32; 3], entries: &[Tagged], lists: &[Near], kept: &mut Vec<u32>) {
    keep(own, entries, lists, kept);
}

/// [`keep`], four entries at once: most groups have none to keep.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "popcnt,avx2")]
fn with_avx2(own: [u32; 3], entries: &[Tagged], lists: &[Near], kept: &mut Vec<u32>) {
    use std::arch::x86_64::{
        __m256i, _mm256_add_epi8, _mm256_add_epi32, _mm256_and_si256, _mm256_andnot_si256,
        _mm256_castsi256_ps, _mm256_cmpgt_epi32, _mm256_loadu_si256, _mm256_movemask_ps,
        _mm256_or_si256, _mm256_permute4x64_epi64, _mm256_sad_epu8, _mm256_set1_epi8,
        _mm256_set1_epi64x, _mm256_setr_epi8, _mm256_setr_epi32, _mm256_setzero_si256,
        _mm256_shuffle_epi8, _mm256_slli_epi64, _mm256_srli_epi16, _mm256_unpackhi_epi64,
        _mm256_unpacklo_epi64,
    };
    let [a, b, c] = own.map(u32::cast_signed);
    // The slot counts neither in what one has alone nor in the other.
    let has = _mm256_setr_epi32(0, a, b, c, 0, a, b, c);
    let may_have = _mm256_setr_epi32(-1, a, b, c, -1, a, b, c);
    #[rustfmt::skip]
    let ones = _mm256_setr_epi8(
        0, 1, 1, 2, 1, 2, 2, 3, 1, 2, 2, 3, 2, 3, 3, 4,
        0, 1, 1, 2, 1, 2, 2, 3, 1, 2, 2, 3, 2, 3, 3, 4,
    );
    let half = _mm256_set1_epi8(15);
    // The bits of each half of two entries.
    let count = |bits: __m256i| {
        let low = _mm256_shuffle_epi8(ones, _mm256_and_si256(bits, half));
        let high = _mm256_and_si256(_mm256_srli_epi16::<4>(bits), half);
        let bytes = _mm256_add_epi8(low, _mm256_shuffle_epi8(ones, high));
        _mm256_sad_epu8(bytes, _mm256_setzero_si256())
    };
    // Those `own` has alone, then those it lacks above them.
    let both = |two: __m256i| {
        let lacked = count(_mm256_andnot_si256(may_have, two));
        let alone = count(_mm256_andnot_si256(two, has));
        _mm256_or_si256(alone, _mm256_slli_epi64::<32>(lacked))
    };
    for (list, most, first) in lists {
        let (fours, rest) = entries[list.clone()].as_chunks::<4>();
        // The last ones, before others that are not read.
        let mut last = [[0; 4]; 4];
        last[..rest.len()].copy_from_slice(rest);
        let last = (!rest.is_empty()).then_some((&last, (1 << (2 * rest.len())) - 1));
        let limit = _mm256_set1_epi64x(i64::from(most[1]) << 32 | i64::from(most[0]));
        for (four, held) in fours.iter().map(|four| (four, 0xFF)).chain(last) {
            let (twos, _) = four.as_chunks::<2>();
            let [low, high] = [&twos[0], &twos[1]].map(|two| {
                #[allow(clippy::cast_ptr_alignment)] // Read without any.
                let two = std::ptr::from_ref(two).cast::<__m256i>();
                // SAFETY: two entries are 32 bytes, those read. The
                // instruction needs no alignment.
                #[allow(unsafe_code)]
                both(unsafe { _mm256_loadu_si256(two) })
            });
            let halves = [
                _mm256_unpacklo_epi64(low, high),
                _mm256_unpackhi_epi64(low, high),
            ];
            let sums = _mm256_add_epi32(halves[0], halves[1]);
            let sums = _mm256_permute4x64_epi64::<0b11_01_10_00>(sums);
            let above = _mm256_castsi256_ps(_mm256_cmpgt_epi32(sums, limit));
            let above = _mm256_movemask_ps(above);
            // Two bits for each entry, none set when it is near.
            let mut near = !(above | above >> 1) & 0b0101_0101 & held;
            while near != 0 {
                let slot = four[near.trailing_zeros() as usize / 2][0];
                near &= near - 1;
                if slot >= *first {
                    kept.push(slot);
                }
            }
        }
    }
}

#[inline(always)]
#[allow(clippy::inline_always)] // To be compiled with the caller's features.
#[allow(clippy::needless_bitwise_bool)] // Without a branch, which nothing would predict.
fn keep([a, b, c]: [u32; 3], entries: &[Tagged], lists: &[Near], kept: &mut Vec<u32>) {
    let wide = |low: u32, high: u32| u64::from(high) << 32 | u64::from(low);
    let own = [wide(0, a), wide(b, c)];
    let mut count = kept.len();
    for (list, most, first) in lists {
        let list = &entries[list.clone()];
        if kept.len() < count + list.len() {
            kept.resize(2 * (count + list.len()), 0);
        }
        let to = &mut kept[count..];
        let [most_alone, most_lacked] = most.map(u32::from);
        let mut near = 0;
        for &[slot, a, b, c] in list {
            let other = [wide(0, a), wide(b, c)];
            let alone = (own[0] & !other[0]).count_ones() + (own[1] & !other[1]).count_ones();
            let lacked = (other[0] & !own[0]).count_ones() + (other[1] & !own[1]).count_ones();
            to[near] = slot;
            let is_near = (alone <= most_alone) & (lacked <= most_lacked) & (slot >= *first);
            near += usize::from(is_near);
        }
        count += near;
    }
    kept.truncate(count);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_version_keeps_those_that_lack_few_bits() {
        let mut state = 0x9E37_79B9_7F4A_7C15_u64;
        let mut next = || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            u32::try_from(state >> 32).unwrap()
        };
        let mut met = [0; 2];
        for round in 0..300 {
            // All kinds of bits, or so few that nothing is far from none.
            let sparse = if round % 5 == 0 {
                1 << (next() % 32)
            } else {
                u32::MAX
            };
            let own = [next(), next(), next()].map(|bits| bits & sparse);
            let entries: Vec<Tagged> = (0..round % 40)
                .map(|slot| {
                    // A few bits apart, or any.
                    let mut bits = if next() % 4 == 0 { [next(); 3] } else { own };
                    for _ in 0..next() % 12 {
                        bits[next() as usize % 3] ^= 1 << (next() % 32);
                    }
                    [slot, bits[0], bits[1], bits[2]]
                })
                .collect();
            let lists: Vec<Near> = (0..next() % 4)
                .map(|_| {
                    let end = next() as usize % (entries.len() + 1);
                    let limit = if next() % 8 == 0 { 256 } else { 9 };
                    let most = [next(), next()].map(|most| u8::try_from(most % limit).unwrap());
                    (next() as usize % (end + 1)..end, most, next() % 20)
                })
                .collect();
            let mut expected = vec![7];
            for (list, most, first) in &lists {
                for &[slot, a, b, c] in &entries[list.clone()] {
                    let bits = |x: [u32; 3], y: [u32; 3]| {
                        let pairs = x.into_iter().zip(y);
                        pairs.map(|(x, y)| (x & !y).count_ones()).sum::<u32>()
                    };
                    let other = [a, b, c];
                    let near = bits(own, other) <= most[0].into()
                        && bits(other, own) <= most[1].into()
                        && slot >= *first;
                    met[usize::from(near)] += 1;
                    if near {
                        expected.push(slot);
                    }
                }
            }
            for version in [keep_near, keep] {
                let mut kept = vec![7];
                version(own, &entries, &lists, &mut kept);
                assert_eq!(kept, expected);
            }
        }
        assert!(met[0] > 100 && met[1] > 100);
    }
}
