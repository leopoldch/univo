//! Int8 sketches of one field's embeddings, for the dense lane of all-pairs
//! reports on CPUs with the vector instructions they need
//! ([`univo_simd::scan_is_fast`]). Elsewhere, [`crate::sketch`] applies.
//!
//! As there, a row is reduced to its coordinates on orthonormal directions
//! and the norm of what they leave out, and the dot product of two rows is
//! at most that of these reduced vectors. Here there are two reductions, on
//! the first [`FIRST`] directions and on all [`WIDTH`]: the first rules out
//! most groups of queries, the second nearly all the pairs left. A pair both
//! admit is compared on the rows themselves, so reports do not depend on
//! the sketch.
//!
//! # Rounding
//!
//! Let `x` be the reduced vector of a unit row, of norm 1 at most, `x̂` its
//! codes divided by their scale and `E` the norm of `x − x̂`. The codes of
//! the rest norm are rounded up and those norms are positive, so their part
//! of the product is never too small and counts for nothing in `E`. Then
//!
//! `a·b ≤ â·b̂ + E(a) + E(b) + E(a)·E(b) ≤ â·b̂ + e(a) + e(b)`,
//! with `e = E + E²/2`.
//!
//! In units of the product of the two scales, `â·b̂` is an integer, `e(a)` is
//! added to the sum of the query and `e(b)` subtracted from the limit of the
//! row, both rounded up.
//!
//! The rest norm takes two codes, each for the norm divided by `√2`: no
//! value of a reduced vector then exceeds [`LARGEST`], except coordinates
//! along a direction that is nearly the row itself, whose codes are clamped
//! and whose `E` says so. With these scales a sum is below 1.7 × 15,808 in
//! magnitude, `e` included: it fits in 16 bits.

use rayon::prelude::*;
use univo_simd::{FIRST_CODES, QueryCodes, RowCodes, SECOND_CODES, SHARED_CODES};

use crate::sketch::{directions, dot};
use crate::vectors::FieldVectors;

/// Codes of a rest norm.
const RESTS: usize = 2;
/// Directions of the first reduction.
const FIRST: usize = SHARED_CODES + FIRST_CODES - RESTS;
/// Directions of the second one.
const WIDTH: usize = SHARED_CODES + SECOND_CODES - RESTS;

/// Just above `1/√2`.
const LARGEST: f64 = 0.7072;
/// Codes of queries are within ±127.
const QUERY_SCALE: f64 = 126.5 / LARGEST;
/// Codes of rows are within ±63, and stored with [`ROW_BIAS`] added.
const ROW_SCALE: f64 = 62.5 / LARGEST;
const ROW_BIAS: i16 = 64;
/// What rounding in `f64` and norms slightly above 1 add to an error.
const FUZZ: f64 = 1.001;

/// Distance to 1 of the squared norm of a row, above which a field is not
/// sketched: the bound holds for unit rows.
const UNIT: f64 = 1e-4;

/// The int8 sketch of each row of a field.
#[derive(Debug)]
pub(crate) struct CodeSketch {
    directions: Vec<f64>,
    dimension: usize,
    pub(crate) rows: Vec<RowCodes>,
}

/// The two reductions of a row.
struct Reduced {
    coordinates: [f64; WIDTH],
    /// Rest norms after [`FIRST`] and [`WIDTH`] directions, divided by `√2`.
    rests: [f64; 2],
}

impl CodeSketch {
    /// The sketches of `vectors`, or `None` when its rows are too short,
    /// span too few directions or are not unit vectors.
    pub(crate) fn new(vectors: &FieldVectors) -> Option<Self> {
        let dimension = vectors.dimension;
        if dimension < WIDTH {
            return None;
        }
        let directions = directions(&vectors.data, dimension, WIDTH)?;
        // Filled in place: collecting in parallel holds the rows twice.
        let mut rows = vec![RowCodes::ZERO; vectors.data.len() / dimension];
        let fill = |(codes, row): (&mut RowCodes, &[f32])| {
            *codes = row_codes(&reduce(&directions, row)?);
            Some(())
        };
        if rayon::current_thread_index().is_some() {
            rows.par_iter_mut()
                .zip(vectors.data.par_chunks_exact(dimension))
                .try_for_each(fill)?;
        } else {
            rows.iter_mut()
                .zip(vectors.data.chunks_exact(dimension))
                .try_for_each(fill)?;
        }
        Some(Self {
            directions,
            dimension,
            rows,
        })
    }

    /// The codes of a row of the field as a query.
    pub(crate) fn query(&self, vector: &[f32]) -> QueryCodes {
        debug_assert_eq!(vector.len(), self.dimension);
        // Every row of the field was reduced once already.
        reduce(&self.directions, vector).map_or_else(everything, |reduced| query_codes(&reduced))
    }

    /// The limits of a scan for the pairs whose dot product, computed in
    /// `f32` with an error of at most `margin`, reaches `threshold`.
    pub(crate) fn limits(threshold: f32, margin: f32) -> [i16; 2] {
        let least = (f64::from(threshold) - f64::from(margin)) * QUERY_SCALE * ROW_SCALE;
        // The scan keeps the sums above its limit, not equal to it.
        #[allow(clippy::cast_possible_truncation)]
        let limit = (least.floor() - 1.0) as i16;
        [limit; 2]
    }
}

/// The reductions of `row`, or `None` when it is not a unit vector.
fn reduce(directions: &[f64], row: &[f32]) -> Option<Reduced> {
    let norm: f64 = row.iter().map(|&value| f64::from(value).powi(2)).sum();
    if norm.is_nan() || (norm - 1.0).abs() > UNIT {
        return None;
    }
    let mut coordinates = [0.0; WIDTH];
    for (coordinate, direction) in coordinates
        .iter_mut()
        .zip(directions.chunks_exact(row.len()))
    {
        *coordinate = dot(direction, row);
    }
    let rest = |width: usize| {
        let kept: f64 = coordinates[..width].iter().map(|value| value * value).sum();
        // Rounded up, past the rounding of the subtraction.
        ((norm - kept).max(0.0).sqrt() + 1e-6) * std::f64::consts::FRAC_1_SQRT_2
    };
    Some(Reduced {
        rests: [rest(FIRST), rest(WIDTH)],
        coordinates,
    })
}

/// The codes of a reduced vector at `scale`, its coordinates then its rest
/// norms, and `e` in units of the product of the scales, for each stage.
fn codes(reduced: &Reduced, scale: f64, largest: f64) -> ([i8; WIDTH], [i8; 2], [i16; 2]) {
    #[allow(clippy::cast_possible_truncation)]
    let coordinates = reduced
        .coordinates
        .map(|value| (value * scale).round().clamp(-largest, largest) as i8);
    #[allow(clippy::cast_possible_truncation)]
    let rests = reduced.rests.map(|value| (value * scale).ceil() as i8);
    let error = |width: usize| {
        let squared: f64 = reduced.coordinates[..width]
            .iter()
            .zip(&coordinates)
            .map(|(value, &code)| (value - f64::from(code) / scale).powi(2))
            .sum();
        let error = squared.sqrt() * FUZZ + 1e-9;
        #[allow(clippy::cast_possible_truncation)]
        let units = ((error + error * error / 2.0) * QUERY_SCALE * ROW_SCALE).ceil() as i16;
        units
    };
    (coordinates, rests, [error(FIRST), error(WIDTH)])
}

fn query_codes(reduced: &Reduced) -> QueryCodes {
    let (coordinates, rests, errors) = codes(reduced, QUERY_SCALE, 127.0);
    let mut query = QueryCodes {
        shared: std::array::from_fn(|i| coordinates[i]),
        first: std::array::from_fn(|i| {
            if SHARED_CODES + i < FIRST {
                coordinates[SHARED_CODES + i]
            } else {
                rests[0]
            }
        }),
        second: std::array::from_fn(|i| {
            if SHARED_CODES + i < WIDTH {
                coordinates[SHARED_CODES + i]
            } else {
                rests[1]
            }
        }),
        offsets: [0; 2],
    };
    // The bias of the rows adds the sum of the query's codes that many
    // times. Sums wrap, and so may this.
    let sum = |codes: &[i8]| codes.iter().map(|&code| i16::from(code)).sum::<i16>();
    let shared = sum(&query.shared);
    query.offsets = [
        errors[0].wrapping_sub(ROW_BIAS.wrapping_mul(shared + sum(&query.first))),
        errors[1].wrapping_sub(ROW_BIAS.wrapping_mul(shared + sum(&query.second))),
    ];
    query
}

/// A query every row reaches.
fn everything() -> QueryCodes {
    QueryCodes {
        shared: [0; SHARED_CODES],
        first: [0; FIRST_CODES],
        second: [0; SECOND_CODES],
        offsets: [i16::MAX; 2],
    }
}

fn row_codes(reduced: &Reduced) -> RowCodes {
    let (coordinates, rests, slacks) = codes(reduced, ROW_SCALE, 63.0);
    let bias = |code: i8| (i16::from(code) + ROW_BIAS).to_le_bytes()[0];
    RowCodes {
        shared: std::array::from_fn(|i| bias(coordinates[i])),
        first: std::array::from_fn(|i| {
            bias(if SHARED_CODES + i < FIRST {
                coordinates[SHARED_CODES + i]
            } else {
                rests[0]
            })
        }),
        second: std::array::from_fn(|i| {
            bias(if SHARED_CODES + i < WIDTH {
                coordinates[SHARED_CODES + i]
            } else {
                rests[1]
            })
        }),
        slacks,
    }
}

#[cfg(test)]
mod tests {
    use univo_simd::{CodeGroup, scan};

    use super::*;
    use crate::sketch::tests::{field, rows};

    /// Whether the scan admits rows `a` and `b` at `threshold`.
    fn admits(sketch: &CodeSketch, vectors: &FieldVectors, a: usize, b: usize, t: f32) -> bool {
        let group = CodeGroup::new(&[sketch.query(vectors.get(a).unwrap())]);
        let limits = CodeSketch::limits(t, univo_core::rounding_margin(vectors.dimension()));
        let mut hits = Vec::new();
        let row = u32::try_from(b).unwrap();
        scan(&[group], &sketch.rows, limits, &[row], &mut hits);
        !hits.is_empty()
    }

    #[test]
    fn a_pair_is_admitted_at_its_own_similarity() {
        for (dimension, centers, seed) in [(64, 90, 1), (128, 100, 2), (130, 200, 3), (256, 80, 4)]
        {
            let vectors = field(rows(150, dimension, centers, seed), dimension);
            let sketch = CodeSketch::new(&vectors).expect("enough directions");
            let (mut above, mut ruled_out) = (0, 0);
            for a in 0..150 {
                for b in a..150 {
                    let exact = univo_core::dot(vectors.get(a).unwrap(), vectors.get(b).unwrap());
                    if exact > 0.0 {
                        above += 1;
                        assert!(
                            admits(&sketch, &vectors, a, b, exact.min(1.0)),
                            "{dimension} {a} {b}"
                        );
                    }
                    ruled_out += usize::from(!admits(&sketch, &vectors, a, b, 0.8));
                }
            }
            // The bound is not vacuous.
            assert!(above > 3_000 && ruled_out > 8_000, "{above} {ruled_out}");
        }
    }

    #[test]
    fn rows_along_a_direction_have_clamped_codes_and_a_sound_bound() {
        // Half of the rows are nearly one axis, the main direction: their
        // coordinate along it, close to 1, exceeds the largest code.
        let dimension = 80;
        let mut data = Vec::new();
        for row in 0..160usize {
            let mut vector = vec![0.0f32; dimension];
            vector[if row % 2 == 0 { 0 } else { row / 2 % 70 }] =
                if row % 3 == 0 { -1.0 } else { 1.0 };
            vector[(row * 7 + 1) % 70] += 0.01 * f32::from(u8::try_from(row % 11).unwrap());
            let norm = univo_core::dot(&vector, &vector).sqrt();
            data.extend(vector.iter().map(|value| value / norm));
        }
        let vectors = field(data, dimension);
        let sketch = CodeSketch::new(&vectors).expect("enough directions");
        let coarse = sketch.rows.iter().filter(|row| row.slacks[1] > 2_000);
        assert!(coarse.count() > 0, "no clamped row");
        for a in 0..160 {
            for b in a..160 {
                let exact = univo_core::dot(vectors.get(a).unwrap(), vectors.get(b).unwrap());
                if exact > 0.0 {
                    assert!(admits(&sketch, &vectors, a, b, exact.min(1.0)), "{a} {b}");
                }
            }
        }
    }

    #[test]
    fn unsuitable_fields_have_no_sketch() {
        assert!(CodeSketch::new(&field(rows(200, 48, 100, 1), 48)).is_none());
        assert!(CodeSketch::new(&field(vec![0.125; 64 * 100], 64)).is_none());
        assert!(CodeSketch::new(&field(Vec::new(), 128)).is_none());
        // One row that is not a unit vector.
        for value in [1.0, f32::NAN] {
            let mut data = rows(200, 128, 100, 1);
            data[128 * 77 + 5] = value;
            assert!(CodeSketch::new(&field(data, 128)).is_none());
        }
    }

    #[test]
    fn everything_reaches_every_limit() {
        let group = CodeGroup::new(&[everything()]);
        let vectors = field(rows(100, 128, 100, 1), 128);
        let sketch = CodeSketch::new(&vectors).unwrap();
        let picked: Vec<u32> = (0..100).collect();
        let mut hits = Vec::new();
        let limits = CodeSketch::limits(1.0, 0.0);
        scan(&[group], &sketch.rows, limits, &picked, &mut hits);
        assert_eq!(hits.len(), 100);
    }
}
