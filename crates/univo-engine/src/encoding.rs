//! Encoding of the distinct texts of one semantic field, in place: each
//! batch writes its rows and their int8 codes in the field's own buffers.
//!
//! Inside a Rayon pool, batches are encoded in parallel; elsewhere, in
//! order. The rows are the same either way.

use rayon::prelude::*;
use univo_core::{Error, Result};
use univo_embed::{Embedder, ModelDescriptor};

use crate::EmbeddingCache;
use crate::embedding_cache::Row;
use crate::quantized::{RowBound, quantize};
use crate::vectors::{FieldVectors, MAX_ROWS};

/// About 1 MiB of floats, with at most 1,024 texts per call: what an
/// embedder that cannot write in place holds for each batch.
const MAX_BATCH_VALUES: usize = 256 * 1024;

/// Consecutive texts, the cached rows among them and where theirs go.
struct Batch<'a> {
    start: usize,
    texts: &'a [&'a str],
    cached: &'a [(usize, Row)],
    data: &'a mut [f32],
    codes: &'a mut [i8],
    bounds: &'a mut [RowBound],
}

/// The vectors of `texts`, which are distinct, and the row of each: none for
/// a text without any token the model knows. No record is assigned a row.
///
/// Batches that precede a failure stay in the cache.
pub(crate) fn encode_texts(
    texts: &[&str],
    embedder: &dyn Embedder,
    model: &ModelDescriptor,
    cache: Option<&EmbeddingCache>,
) -> Result<(FieldVectors, Vec<Option<u32>>)> {
    let dimension = model.dimension;
    let mut vectors = FieldVectors::new(dimension);
    if texts.is_empty() {
        return Ok((vectors, Vec::new()));
    }
    if texts.len() > MAX_ROWS {
        return Err(Error::index_capacity(texts.len(), MAX_ROWS));
    }
    let cached = match cache {
        Some(cache) => cache.lookup(texts)?,
        None => Vec::new(),
    };
    vectors.data = vec![0.0; texts.len() * dimension];
    vectors.codes = vec![0; vectors.data.len()];
    vectors.bounds = vec![RowBound::default(); texts.len()];

    let batch_rows = (MAX_BATCH_VALUES / dimension).clamp(1, 1024);
    let batches: Vec<Batch<'_>> = texts
        .chunks(batch_rows)
        .zip((0..).step_by(batch_rows))
        .zip(vectors.data.chunks_mut(batch_rows * dimension))
        .zip(vectors.codes.chunks_mut(batch_rows * dimension))
        .zip(vectors.bounds.chunks_mut(batch_rows))
        .map(|((((texts, start), data), codes), bounds)| {
            let first = cached.partition_point(|(position, _)| *position < start);
            let end = cached.partition_point(|(position, _)| *position < start + texts.len());
            Batch {
                start,
                texts,
                cached: &cached[first..end],
                data,
                codes,
                bounds,
            }
        })
        .collect();
    let encode = |batch: Batch<'_>| batch.encode(embedder, model, cache.is_some());
    // In order, nothing is encoded after a failure.
    let outcomes: Vec<Result<Vec<usize>>> =
        if batches.len() > 1 && rayon::current_thread_index().is_some() {
            batches.into_par_iter().map(encode).collect()
        } else {
            let mut failed = false;
            batches
                .into_iter()
                .map_while(|batch| {
                    let outcome = (!failed).then(|| encode(batch))?;
                    failed = outcome.is_err();
                    Some(outcome)
                })
                .collect()
        };

    let mut absent = Vec::new();
    let mut encoded = 0;
    let mut failure = None;
    for outcome in outcomes {
        match outcome {
            Ok(rows) => {
                absent.extend(rows);
                encoded = (encoded + batch_rows).min(texts.len());
            }
            Err(error) => {
                failure = Some(error);
                break;
            }
        }
    }
    if let Some(cache) = cache {
        let mut hits = cached.iter().map(|(position, _)| *position).peekable();
        let mut missing = absent.iter().copied().peekable();
        let fresh: Vec<(&str, Option<&[f32]>)> = texts[..encoded]
            .iter()
            .zip(vectors.data.chunks_exact(dimension))
            .enumerate()
            .filter_map(|(position, (text, row))| {
                let known = missing.next_if_eq(&position).is_none();
                let new = hits.next_if_eq(&position).is_none();
                new.then_some((*text, known.then_some(row)))
            })
            .collect();
        cache.publish(&fresh)?;
    }
    if let Some(error) = failure {
        return Err(error);
    }

    let rows = number_rows(texts.len(), &absent)?;
    if !absent.is_empty() {
        close_gaps(&mut vectors.data, dimension, &rows);
        close_gaps(&mut vectors.codes, dimension, &rows);
        close_gaps(&mut vectors.bounds, 1, &rows);
    }
    Ok((vectors, rows))
}

impl Batch<'_> {
    /// Fills the rows, codes and bounds; returns the positions of the texts
    /// without a vector, in increasing order. Rows to `retain` in a cache
    /// must come from its model: it is checked again once they are encoded.
    fn encode(
        mut self,
        embedder: &dyn Embedder,
        model: &ModelDescriptor,
        retain: bool,
    ) -> Result<Vec<usize>> {
        let dimension = model.dimension;
        let check_model = || {
            if embedder.descriptor() == model {
                Ok(())
            } else {
                Err(Error::model_mismatch(
                    &model.name(),
                    &embedder.descriptor().name(),
                ))
            }
        };
        check_model()?;
        let mut absent = if self.cached.is_empty() {
            embedder.encode_into(self.texts, self.data)?
        } else {
            self.encode_missing(embedder, dimension)?
        };
        if retain {
            check_model()?;
        }
        for ((row, codes), bound) in self
            .data
            .chunks_exact(dimension)
            .zip(self.codes.chunks_exact_mut(dimension))
            .zip(self.bounds)
        {
            *bound = quantize(row, codes);
        }
        for position in &mut absent {
            *position += self.start;
        }
        Ok(absent)
    }

    /// Encodes the texts that are not cached and copies the cached rows.
    fn encode_missing(&mut self, embedder: &dyn Embedder, dimension: usize) -> Result<Vec<usize>> {
        let mut hits = self.cached.iter().peekable();
        let missing: Vec<usize> = (0..self.texts.len())
            .filter(|position| {
                hits.next_if(|(hit, _)| *hit == self.start + position)
                    .is_none()
            })
            .collect();
        let mut absent = Vec::new();
        if !missing.is_empty() {
            let texts: Vec<&str> = missing
                .iter()
                .map(|&position| self.texts[position])
                .collect();
            // Encoded in the first rows, then moved to their own from the
            // last one: a row only moves forward, past those still to move.
            let encoded = &mut self.data[..texts.len() * dimension];
            absent.extend(
                embedder
                    .encode_into(&texts, encoded)?
                    .into_iter()
                    .map(|row| missing[row]),
            );
            for (row, &position) in missing.iter().enumerate().rev() {
                let start = row * dimension;
                self.data
                    .copy_within(start..start + dimension, position * dimension);
            }
        }
        for (position, row) in self.cached {
            let position = position - self.start;
            let out = &mut self.data[position * dimension..(position + 1) * dimension];
            if let Some(row) = row {
                out.copy_from_slice(row);
            } else {
                out.fill(0.0);
                absent.push(position);
            }
        }
        absent.sort_unstable();
        Ok(absent)
    }
}

/// The row of each of `count` texts once the `absent` ones have none.
fn number_rows(count: usize, absent: &[usize]) -> Result<Vec<Option<u32>>> {
    let mut absent = absent.iter().copied().peekable();
    let mut next = 0usize;
    (0..count)
        .map(|position| {
            if absent.next_if_eq(&position).is_some() {
                return Ok(None);
            }
            let row = u32::try_from(next).map_err(|_| Error::index_capacity(next, MAX_ROWS))?;
            next += 1;
            Ok(Some(row))
        })
        .collect()
}

/// Moves each kept row of `width` values to its number in `rows`, over the
/// rows that have none.
fn close_gaps<T: Copy>(values: &mut Vec<T>, width: usize, rows: &[Option<u32>]) {
    let mut kept = 0;
    for position in (0..rows.len()).filter(|&position| rows[position].is_some()) {
        let start = position * width;
        values.copy_within(start..start + width, kept * width);
        kept += 1;
    }
    values.truncate(kept * width);
}
