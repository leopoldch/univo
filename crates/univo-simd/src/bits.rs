//! Bits set in one of two 128-bit signatures and not in the other.
//!
//! Without `popcnt`, which not every x86-64 CPU has, counting the bits of a
//! word takes a dozen instructions.

/// Signatures compared at once.
pub const SIGNATURES: usize = 32;

/// For each of `others`, the bits `signature` alone has, then those the
/// other alone has.
pub fn exclusive_bits(signature: u128, others: &[u128; SIGNATURES]) -> [[u8; 2]; SIGNATURES] {
    #[cfg(target_arch = "x86_64")]
    if std::arch::is_x86_feature_detected!("popcnt") {
        // SAFETY: the CPU has `popcnt`, the only feature the function
        // enables; it accepts any arguments.
        #[allow(unsafe_code)]
        return unsafe { with_popcnt(signature, others) };
    }
    count(signature, others)
}

/// [`count`], compiled for CPUs with `popcnt`.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "popcnt")]
fn with_popcnt(signature: u128, others: &[u128; SIGNATURES]) -> [[u8; 2]; SIGNATURES] {
    count(signature, others)
}

#[inline(always)]
#[allow(clippy::inline_always)] // To be compiled with the caller's features.
fn count(signature: u128, others: &[u128; SIGNATURES]) -> [[u8; 2]; SIGNATURES] {
    // At most 128: the conversions are exact.
    #[allow(clippy::cast_possible_truncation)]
    others.map(|other| {
        [
            (signature & !other).count_ones() as u8,
            (other & !signature).count_ones() as u8,
        ]
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_version_counts_each_bit_once() {
        let mut state = 0x9E37_79B9_7F4A_7C15_u128;
        let mut next = || {
            state = state
                .wrapping_mul(0x2360_ED05_1FC6_5DA4_4385_DF64_9FCC_F645)
                .wrapping_add(0x5851_F42D_4C95_7F2D_1405_7B7E_F767_814F);
            state ^ (state >> 61)
        };
        for round in 0..200 {
            let signature = match round {
                0 => 0,
                1 => u128::MAX,
                _ => next(),
            };
            let mut others: [u128; SIGNATURES] = std::array::from_fn(|_| next());
            others[0] = signature;
            others[1] = !signature;
            others[2] = 0;
            others[3] = u128::MAX;
            let expected = others.map(|other| {
                let alone = |a: u128, b: u128| {
                    let bits = (0..128).filter(|bit| a >> bit & 1 == 1 && b >> bit & 1 == 0);
                    u8::try_from(bits.count()).unwrap()
                };
                [alone(signature, other), alone(other, signature)]
            });
            assert_eq!(exclusive_bits(signature, &others), expected);
            assert_eq!(count(signature, &others), expected);
        }
    }
}
