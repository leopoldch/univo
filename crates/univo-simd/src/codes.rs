//! Dot products of short int8 codes: many rows against 32 queries at a time.
//!
//! A row and a query each have two code vectors, one per stage. The first
//! stage decides whether any query of the group can reach its limit; only
//! then is the second one, which is more precise, computed. Both share their
//! first [`SHARED_CODES`] codes, whose products are summed once.
//!
//! Sums are 16-bit and wrap: they are right whenever the final sum fits,
//! whatever the partial ones.

/// Queries of a [`CodeGroup`].
pub const GROUP: usize = 32;
/// Codes both stages start with.
pub const SHARED_CODES: usize = 32;
/// Codes of the first stage after the shared ones.
pub const FIRST_CODES: usize = 4;
/// Codes of the second stage after the shared ones.
pub const SECOND_CODES: usize = 32;

/// Codes multiplied and summed together, in each 32-bit lane.
const QUAD: usize = 4;
const SHARED: usize = SHARED_CODES / QUAD;
const FIRST: usize = FIRST_CODES / QUAD;
const SECOND: usize = SECOND_CODES / QUAD;

/// The codes of a row, below 128 for the sums not to saturate, and how much
/// lower than the scan's its limit is in each stage.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RowCodes {
    pub shared: [u8; SHARED_CODES],
    pub first: [u8; FIRST_CODES],
    pub second: [u8; SECOND_CODES],
    pub slacks: [i16; 2],
}

impl RowCodes {
    /// Codes and slacks of 0.
    pub const ZERO: Self = Self {
        shared: [0; SHARED_CODES],
        first: [0; FIRST_CODES],
        second: [0; SECOND_CODES],
        slacks: [0; 2],
    };
}

/// The codes of a query, and what is added to its sum in each stage.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QueryCodes {
    pub shared: [i8; SHARED_CODES],
    pub first: [i8; FIRST_CODES],
    pub second: [i8; SECOND_CODES],
    pub offsets: [i16; 2],
}

/// 32 bytes, aligned for the vector loads not to cross cache lines.
#[derive(Debug, Clone, Copy)]
#[repr(align(32))]
struct Bytes([i8; 32]);

#[derive(Debug, Clone, Copy)]
#[repr(align(32))]
struct Words([i16; 16]);

/// For each query, four consecutive codes: eight queries per vector.
type Quad = [Bytes; 4];

/// Up to [`GROUP`] queries, stored four codes at a time for all of them.
#[derive(Debug, Clone)]
pub struct CodeGroup {
    shared: [Quad; SHARED],
    first: [Quad; FIRST],
    second: [Quad; SECOND],
    offsets: [[Words; 2]; 2],
    /// The queries the group has.
    present: u32,
}

impl CodeGroup {
    /// # Panics
    ///
    /// With more than [`GROUP`] queries.
    pub fn new(queries: &[QueryCodes]) -> Self {
        assert!(queries.len() <= GROUP, "too many queries");
        let zero = [Bytes([0; 32]); 4];
        let mut group = Self {
            shared: [zero; SHARED],
            first: [zero; FIRST],
            second: [zero; SECOND],
            offsets: [[Words([0; 16]); 2]; 2],
            present: 0,
        };
        for (index, query) in queries.iter().enumerate() {
            group.present |= 1 << index;
            // Where the kernel's horizontal sums and packs, which work on
            // halves of vectors, bring query `index` to bit `index`.
            let half = index / 16;
            let (vector, lane) = (index % 16 / 4, index % 4 + 4 * half);
            let place = |quads: &mut [Quad], codes: &[i8]| {
                for (quad, codes) in quads.iter_mut().zip(codes.as_chunks::<QUAD>().0) {
                    quad[vector].0[lane * QUAD..(lane + 1) * QUAD].copy_from_slice(codes);
                }
            };
            place(&mut group.shared, &query.shared);
            place(&mut group.first, &query.first);
            place(&mut group.second, &query.second);
            for (offsets, offset) in group.offsets.iter_mut().zip(query.offsets) {
                offsets[index % 16 / 8].0[index % 8 + 8 * half] = offset;
            }
        }
        group
    }
}

/// A row that some queries of a group reach.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Hit {
    /// Position of the row in the list given to [`scan`].
    pub position: u32,
    /// Position of the group.
    pub group: u32,
    /// Bit `i` is set when query `i` exceeds the row's limits.
    pub queries: u32,
}

/// Whether [`scan`] runs on vector instructions on this CPU.
pub fn scan_is_fast() -> bool {
    #[cfg(target_arch = "x86_64")]
    {
        std::arch::is_x86_feature_detected!("avx2")
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        false
    }
}

/// Appends to `hits`, by row then group, the queries of `groups` whose sum
/// exceeds the row's limit in the second stage, among the groups where one
/// does in the first. The limit of a row is `limits` less its slack.
/// `picked` lists the rows to compare, in `rows`.
///
/// # Panics
///
/// When a picked row is not in `rows`.
pub fn scan(
    groups: &[CodeGroup],
    rows: &[RowCodes],
    limits: [i16; 2],
    picked: &[u32],
    hits: &mut Vec<Hit>,
) {
    #[cfg(target_arch = "x86_64")]
    if std::arch::is_x86_feature_detected!("avx2") {
        // SAFETY: the CPU has AVX2, the only feature the function enables;
        // it accepts any arguments.
        #[allow(unsafe_code)]
        unsafe {
            avx2::scan(groups, rows, limits, picked, hits);
        }
        return;
    }
    portable(groups, rows, limits, picked, hits);
}

/// [`scan`] without vector instructions: what every version computes.
fn portable(
    groups: &[CodeGroup],
    rows: &[RowCodes],
    limits: [i16; 2],
    picked: &[u32],
    hits: &mut Vec<Hit>,
) {
    for (position, &row) in (0u32..).zip(picked) {
        let row = &rows[row as usize];
        let limits = row_limits(limits, row);
        for (number, group) in (0u32..).zip(groups) {
            let shared = add([0; GROUP], &group.shared, &row.shared);
            let first = add(shared, &group.first, &row.first);
            if above(&first, &group.offsets[0], limits[0]) & group.present == 0 {
                continue;
            }
            let second = add(shared, &group.second, &row.second);
            let queries = above(&second, &group.offsets[1], limits[1]) & group.present;
            if queries != 0 {
                hits.push(Hit {
                    position,
                    group: number,
                    queries,
                });
            }
        }
    }
}

#[inline]
fn row_limits(limits: [i16; 2], row: &RowCodes) -> [i16; 2] {
    [
        limits[0].saturating_sub(row.slacks[0]),
        limits[1].saturating_sub(row.slacks[1]),
    ]
}

/// `sums`, one per query, plus the products of the codes.
fn add(mut sums: [i16; GROUP], quads: &[Quad], row: &[u8]) -> [i16; GROUP] {
    for (quad, row) in quads.iter().zip(row.as_chunks::<QUAD>().0) {
        for (index, sum) in sums.iter_mut().enumerate() {
            let start = (index % 4 + 4 * (index / 16)) * QUAD;
            let codes = &quad[index % 16 / 4].0[start..start + QUAD];
            for (codes, row) in codes.as_chunks::<2>().0.iter().zip(row.as_chunks::<2>().0) {
                let pair = i32::from(codes[0]) * i32::from(row[0])
                    + i32::from(codes[1]) * i32::from(row[1]);
                #[allow(clippy::cast_possible_truncation)]
                let pair = pair.clamp(i16::MIN.into(), i16::MAX.into()) as i16;
                *sum = sum.wrapping_add(pair);
            }
        }
    }
    sums
}

/// The queries whose sum, with their offset, exceeds `limit`.
fn above(sums: &[i16; GROUP], offsets: &[Words; 2], limit: i16) -> u32 {
    sums.iter().enumerate().fold(0, |mask, (index, sum)| {
        let offset = offsets[index % 16 / 8].0[index % 8 + 8 * (index / 16)];
        mask | u32::from(sum.wrapping_add(offset) > limit) << index
    })
}

#[cfg(target_arch = "x86_64")]
mod avx2 {
    use std::arch::x86_64::{
        __m256i, _mm256_add_epi16, _mm256_cmpgt_epi16, _mm256_hadd_epi16, _mm256_load_si256,
        _mm256_maddubs_epi16, _mm256_movemask_epi8, _mm256_packs_epi16, _mm256_set1_epi16,
        _mm256_set1_epi32, _mm256_setzero_si256,
    };

    use super::{Bytes, CodeGroup, Hit, QUAD, Quad, RowCodes, Words, row_limits};

    #[target_feature(enable = "avx2")]
    pub(super) fn scan(
        groups: &[CodeGroup],
        rows: &[RowCodes],
        limits: [i16; 2],
        picked: &[u32],
        hits: &mut Vec<Hit>,
    ) {
        for (position, &row) in (0u32..).zip(picked) {
            let row = &rows[row as usize];
            let limits = row_limits(limits, row);
            for (number, group) in (0u32..).zip(groups) {
                let shared = add([_mm256_setzero_si256(); 4], &group.shared, &row.shared);
                let first = add(shared, &group.first, &row.first);
                if above(first, &group.offsets[0], limits[0]) & group.present == 0 {
                    continue;
                }
                let second = add(shared, &group.second, &row.second);
                let queries = above(second, &group.offsets[1], limits[1]) & group.present;
                if queries != 0 {
                    hits.push(Hit {
                        position,
                        group: number,
                        queries,
                    });
                }
            }
        }
    }

    /// Two sums per query, eight queries per vector.
    #[target_feature(enable = "avx2")]
    #[inline]
    fn add(mut sums: [__m256i; 4], quads: &[Quad], row: &[u8]) -> [__m256i; 4] {
        for (quad, row) in quads.iter().zip(row.as_chunks::<QUAD>().0) {
            let row = _mm256_set1_epi32(i32::from_ne_bytes(*row));
            for (sum, codes) in sums.iter_mut().zip(quad) {
                *sum = _mm256_add_epi16(*sum, _mm256_maddubs_epi16(row, bytes(codes)));
            }
        }
        sums
    }

    #[target_feature(enable = "avx2")]
    #[inline]
    fn above(sums: [__m256i; 4], offsets: &[Words; 2], limit: i16) -> u32 {
        let limit = _mm256_set1_epi16(limit);
        let low = _mm256_add_epi16(_mm256_hadd_epi16(sums[0], sums[1]), words(&offsets[0]));
        let high = _mm256_add_epi16(_mm256_hadd_epi16(sums[2], sums[3]), words(&offsets[1]));
        let above = _mm256_packs_epi16(
            _mm256_cmpgt_epi16(low, limit),
            _mm256_cmpgt_epi16(high, limit),
        );
        _mm256_movemask_epi8(above).cast_unsigned()
    }

    #[target_feature(enable = "avx2")]
    #[inline]
    fn bytes(value: &Bytes) -> __m256i {
        // SAFETY: the reference covers 32 readable bytes, aligned to 32 by
        // the type.
        #[allow(unsafe_code)]
        unsafe {
            _mm256_load_si256(std::ptr::from_ref(value).cast())
        }
    }

    #[target_feature(enable = "avx2")]
    #[inline]
    fn words(value: &Words) -> __m256i {
        // SAFETY: as in `bytes`, with 16 values of two bytes.
        #[allow(unsafe_code)]
        unsafe {
            _mm256_load_si256(std::ptr::from_ref(value).cast())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Random(u64);

    impl Random {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }

        fn byte(&mut self) -> u8 {
            self.next().to_le_bytes()[3]
        }

        fn word(&mut self) -> i16 {
            i16::from_le_bytes([self.byte(), self.byte()])
        }

        fn query(&mut self, shift: u32) -> QueryCodes {
            let mut code = |_| self.byte().cast_signed() >> shift;
            QueryCodes {
                shared: std::array::from_fn(&mut code),
                first: std::array::from_fn(&mut code),
                second: std::array::from_fn(&mut code),
                offsets: [self.word() / 8, self.word() / 8],
            }
        }

        fn row(&mut self, mask: u8) -> RowCodes {
            let mut code = |_| self.byte() & mask;
            RowCodes {
                shared: std::array::from_fn(&mut code),
                first: std::array::from_fn(&mut code),
                second: std::array::from_fn(&mut code),
                slacks: [self.word() / 8, self.word() / 8],
            }
        }
    }

    /// The queries above the limits, straight from the definition; valid
    /// for rows below 128, whose pairs do not saturate.
    fn expected(queries: &[QueryCodes], limits: [i16; 2], row: &RowCodes) -> u32 {
        let sum = |query: &[i8], row: &[u8]| -> i64 {
            query
                .iter()
                .zip(row)
                .map(|(a, b)| i64::from(*a) * i64::from(*b))
                .sum()
        };
        let mask = |stage: usize| {
            queries.iter().enumerate().fold(0u32, |mask, (i, query)| {
                let rest = if stage == 0 {
                    sum(&query.first, &row.first)
                } else {
                    sum(&query.second, &row.second)
                };
                let total =
                    sum(&query.shared, &row.shared) + rest + i64::from(query.offsets[stage]);
                #[allow(clippy::cast_possible_truncation)]
                let wrapped = total as i16;
                let limit = i32::from(limits[stage]) - i32::from(row.slacks[stage]);
                mask | u32::from(i32::from(wrapped) > limit) << i
            })
        };
        if mask(0) == 0 { 0 } else { mask(1) }
    }

    #[test]
    fn every_version_finds_what_the_definition_gives() {
        let mut random = Random(0x9E37_79B9_7F4A_7C15);
        let (mut some, mut none) = (0, 0);
        for round in 0..60usize {
            let shift = [0, 2, 4][round % 3];
            let limits = [random.word() / 2, random.word() / 2];
            let rows: Vec<RowCodes> = (0..50).map(|_| random.row(127)).collect();
            let queries: Vec<QueryCodes> = (0..GROUP + round % 33)
                .map(|_| random.query(shift))
                .collect();
            let groups: Vec<CodeGroup> = queries.chunks(GROUP).map(CodeGroup::new).collect();
            let picked: Vec<u32> = (0..50).rev().filter(|row| row % 7 != 3).collect();
            let mut wanted = Vec::new();
            for (position, &row) in (0u32..).zip(&picked) {
                for (group, queries) in (0u32..).zip(queries.chunks(GROUP)) {
                    let queries = expected(queries, limits, &rows[row as usize]);
                    if queries == 0 {
                        none += 1;
                    } else {
                        some += 1;
                        wanted.push(Hit {
                            position,
                            group,
                            queries,
                        });
                    }
                }
            }
            let (mut found, mut plain) = (Vec::new(), Vec::new());
            scan(&groups, &rows, limits, &picked, &mut found);
            portable(&groups, &rows, limits, &picked, &mut plain);
            assert_eq!(plain, wanted);
            assert_eq!(found, wanted);
        }
        assert!(some > 100 && none > 100, "{some} {none}");
    }

    #[test]
    fn versions_agree_on_codes_that_saturate() {
        let mut random = Random(77);
        let mut hits = 0;
        for _ in 0..100 {
            let limits = [random.word() / 2, random.word() / 2];
            let rows: Vec<RowCodes> = (0..20).map(|_| random.row(255)).collect();
            let queries: Vec<QueryCodes> = (0..GROUP).map(|_| random.query(0)).collect();
            let groups = [CodeGroup::new(&queries)];
            let picked: Vec<u32> = (0..20).collect();
            let (mut found, mut plain) = (Vec::new(), Vec::new());
            scan(&groups, &rows, limits, &picked, &mut found);
            portable(&groups, &rows, limits, &picked, &mut plain);
            assert_eq!(found, plain);
            hits += found.len();
        }
        assert!(hits > 0);
    }

    #[test]
    #[should_panic(expected = "index out of bounds")]
    fn a_missing_row_is_refused() {
        let mut random = Random(5);
        let groups = [CodeGroup::new(&[random.query(0)])];
        scan(&groups, &[random.row(127)], [0; 2], &[1], &mut Vec::new());
    }

    #[test]
    #[should_panic(expected = "too many queries")]
    fn a_group_refuses_a_thirty_third_query() {
        let mut random = Random(6);
        let queries: Vec<_> = (0..=GROUP).map(|_| random.query(0)).collect();
        let _ = CodeGroup::new(&queries);
    }
}
