//! Exact matches: equality of every selected field after normalization.

use std::hash::Hasher;

use rustc_hash::FxHasher;

use crate::error::{Error, Result};
use crate::fingerprint::{self, Trace};
use crate::normalize::Transforms;
use crate::records::{FieldView, RecordView, StateView, ValueView};
use crate::schema::{ExactNormalizer, FieldKind, Schema};

/// Evidence that two records are an exact match.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ExactMatch {
    /// Fields whose original values differ, with the normalization steps
    /// that were needed to make them equal. Empty when the selected
    /// originals are identical.
    pub normalized_fields: Vec<(usize, Transforms)>,
}

/// In-memory key of a normalized value: equal values have equal keys, and a
/// collision is never evidence. Not a persistent format.
pub fn value_fingerprint<'a>(value: impl Into<ValueView<'a>>) -> u64 {
    fingerprint::value_view(value.into())
}

/// In-memory key of a record's partition values: records of one partition
/// have equal keys, but a collision is never evidence, so candidates must
/// still be checked with [`RecordView::partition`] equality. Not a
/// persistent format.
pub fn partition_fingerprint<'a>(record: impl Into<RecordView<'a>>) -> u64 {
    let partition = record.into().partition();
    let mut hasher = FxHasher::default();
    hasher.write_usize(partition.len());
    for value in partition {
        fingerprint::write_normalized(&mut hasher, value);
    }
    hasher.finish()
}

/// In-memory candidate key for a record's partition and selected fields.
///
/// IDs and normalization explanations do not participate. Types, missing
/// states and lengths do. Equal records have equal keys, but a key collision
/// is never evidence: every candidate must be checked with [`exact_match`].
/// This key is not a persistent format or a cryptographic digest.
///
/// # Errors
///
/// Returns `state.schema_mismatch` for a record prepared with another schema.
pub fn exact_fingerprint<'a>(schema: &Schema, record: impl Into<RecordView<'a>>) -> Result<u64> {
    let record = record.into();
    if record.schema() != schema.preparation_fingerprint() {
        return Err(Error::schema_mismatch());
    }
    let mut hasher = FxHasher::default();
    hasher.write_u64(record.schema());
    hasher.write_usize(record.partition().len());
    for value in record.partition() {
        fingerprint::write_normalized(&mut hasher, value);
    }
    hasher.write_usize(record.width());
    for field in record.fields() {
        match field.state {
            StateView::Absent => hasher.write_u8(0),
            StateView::Null => hasher.write_u8(1),
            StateView::Text(text) => {
                hasher.write_u8(2);
                fingerprint::write_str(&mut hasher, text);
            }
            StateView::Exact(value) => {
                hasher.write_u8(3);
                fingerprint::write_view(&mut hasher, value);
            }
        }
    }
    Ok(hasher.finish())
}

/// Whether `record` holds a value that can make it an exact match: two
/// records without one, such as blank strings, are never exact matches,
/// even with equal states. Cheap enough to skip their fingerprint bucket.
///
/// # Errors
///
/// Returns `state.schema_mismatch` for a record prepared with another
/// schema.
pub fn has_exact_evidence<'a>(schema: &Schema, record: impl Into<RecordView<'a>>) -> Result<bool> {
    let record = record.into();
    if record.schema() != schema.preparation_fingerprint() {
        return Err(Error::schema_mismatch());
    }
    Ok(schema
        .fields()
        .iter()
        .zip(record.fields())
        .any(|(field, prepared)| is_informative(&field.kind, prepared.state)))
}

/// Whether two records are an exact match, as [`exact_match`] decides,
/// without building the explanation: no allocation, for candidate lanes
/// that only need the answer.
///
/// # Errors
///
/// As [`exact_match`].
pub fn is_exact_match<'a, 'b>(
    schema: &Schema,
    left: impl Into<RecordView<'a>>,
    right: impl Into<RecordView<'b>>,
) -> Result<bool> {
    let (left, right) = (left.into(), right.into());
    let expected = schema.preparation_fingerprint();
    if left.schema() != expected || right.schema() != expected {
        return Err(Error::schema_mismatch());
    }
    if left.partition() != right.partition() {
        return Ok(false);
    }
    let mut informative = false;
    let pairs = left.fields().zip(right.fields());
    for (field, (a, b)) in schema.fields().iter().zip(pairs) {
        if a.state != b.state {
            return Ok(false);
        }
        informative |= is_informative(&field.kind, a.state);
    }
    Ok(informative)
}

/// Returns the exact match between two records prepared with `schema`, if
/// any.
///
/// # Errors
///
/// Returns a `state.schema_mismatch` error if either record was prepared with a
/// schema whose [`Schema::preparation_fingerprint`] differs from `schema`'s.
///
/// Both records must share their partition, every field must be in the same
/// missing state with equal normalized values, and at least one informative
/// field must be present: identifiers and partition keys are not evidence.
pub fn exact_match<'a, 'b>(
    schema: &Schema,
    left: impl Into<RecordView<'a>>,
    right: impl Into<RecordView<'b>>,
) -> Result<Option<ExactMatch>> {
    let (left, right) = (left.into(), right.into());
    let expected = schema.preparation_fingerprint();
    if left.schema() != expected || right.schema() != expected {
        return Err(Error::schema_mismatch());
    }
    if left.partition() != right.partition() {
        return Ok(None);
    }
    let mut informative = false;
    let mut normalized_fields = Vec::new();
    let pairs = left.fields().zip(right.fields());
    for (index, (field, (a, b))) in schema.fields().iter().zip(pairs).enumerate() {
        if a.state != b.state {
            return Ok(None);
        }
        informative |= is_informative(&field.kind, a.state);
        if a.transforms.is_empty() && b.transforms.is_empty() {
            continue;
        }
        let steps = fingerprint::steps(&field.kind);
        let needed =
            fingerprint::needed_steps(steps, trace(&field.kind, &a), trace(&field.kind, &b));
        if !needed.is_empty() {
            normalized_fields.push((index, needed));
        }
    }
    Ok(informative.then_some(ExactMatch { normalized_fields }))
}

/// Fingerprints of every normalization stage of a field.
fn trace(kind: &FieldKind, field: &FieldView<'_>) -> Trace {
    let normalized = match field.state {
        StateView::Text(text) => fingerprint::text(text),
        StateView::Exact(ValueView::Str(text)) if is_hostname(kind) => fingerprint::text(text),
        StateView::Exact(value) => fingerprint::value_view(value),
        StateView::Absent | StateView::Null => 0,
    };
    Trace::complete(
        fingerprint::steps(kind),
        field.transforms,
        field.stages.copied().unwrap_or_default(),
        normalized,
    )
}

fn is_hostname(kind: &FieldKind) -> bool {
    matches!(kind, FieldKind::Exact(exact) if exact.normalizer == ExactNormalizer::Hostname)
}

fn is_informative(kind: &FieldKind, state: StateView<'_>) -> bool {
    match (kind, state) {
        (_, StateView::Absent | StateView::Null) => false,
        (FieldKind::Text(_), StateView::Text(text)) => !text.trim().is_empty(),
        (FieldKind::Exact(exact), StateView::Exact(ValueView::Str(text))) => {
            exact.normalizer != ExactNormalizer::Hostname || !text.trim().is_empty()
        }
        _ => true,
    }
}
