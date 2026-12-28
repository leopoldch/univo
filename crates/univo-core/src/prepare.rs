//! Validation and normalization of one record against a schema, before any
//! comparison.

use std::borrow::Cow;
use std::sync::{Arc, LazyLock};

use crate::acronym::AcronymKeys;
use crate::budget::Budget;
use crate::distinct::word_bits;
use crate::error::{Error, Result};
use crate::fingerprint::{self, Stages};
use crate::lexical::{Trigrams, kept_trigrams};
use crate::normalize::{
    NormalizedValue, Transforms, normalize_hostname, normalize_text_observed, normalize_value,
    push_nfc,
};
use crate::path::FieldPath;
use crate::repeated::RepeatedTexts;
use crate::schema::{ExactNormalizer, FieldKind, Schema, Text, TextMode};
use crate::value::{Lookup, Value};

/// External identifier of a record; never normalized, typed.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum RecordId {
    Str(Box<str>),
    Int(i64),
}

/// A record reduced to its selected, normalized fields.
#[derive(Debug, Clone, PartialEq)]
pub struct PreparedRecord {
    /// [`Schema::preparation_fingerprint`] of the schema used.
    pub(crate) schema: u64,
    pub(crate) id: Option<RecordId>,
    pub(crate) partition: Box<[NormalizedValue]>,
    /// Shared with the other records of the same value ([`RepeatedTexts`]).
    pub(crate) fields: Box<[Arc<PreparedField>]>,
}

/// One compared field, in schema order.
#[derive(Debug, Clone, PartialEq)]
pub struct PreparedField {
    pub state: FieldState,
    /// Normalization steps that changed the original value.
    pub transforms: Transforms,
    /// Fingerprints before the steps in `transforms`, to explain exact
    /// matches.
    pub(crate) stages: Stages,
    /// Character trigrams of a normalized text that is compared by them alone,
    /// being too long for an edit distance.
    pub(crate) trigrams: Option<Trigrams>,
    /// Acronym and initials of normalized text, zero for other values.
    pub(crate) acronyms: AcronymKeys,
    /// [`word_bits`] of normalized text, zero for other values.
    pub(crate) word_bits: u64,
}

impl PreparedField {
    /// The distinct character trigrams of the normalized text, `None` for
    /// other values. Those of a short text are computed at each call.
    pub fn trigrams(&self) -> Option<Cow<'_, Trigrams>> {
        match (&self.trigrams, &self.state) {
            (Some(kept), _) => Some(Cow::Borrowed(kept)),
            (None, FieldState::Text(text)) => Some(Cow::Owned(Trigrams::new(text))),
            _ => None,
        }
    }

    /// The trigrams the field keeps: those of a long text compared by them.
    pub fn kept_trigrams(&self) -> Option<&Trigrams> {
        self.trigrams.as_ref()
    }

    /// Hashes of the acronym and initials of the normalized text.
    pub fn acronym_keys(&self) -> AcronymKeys {
        self.acronyms
    }

    /// A fingerprint of the normalized value, equal for equal values of
    /// one field; `None` without a value. For counting how common a value
    /// is, not for comparing records: fingerprints can collide.
    pub fn value_key(&self) -> Option<u64> {
        match &self.state {
            FieldState::Text(text) => Some(crate::fingerprint::text(text)),
            FieldState::Exact(value) => Some(crate::fingerprint::normalized(value)),
            FieldState::Absent | FieldState::Null => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum FieldState {
    Absent,
    Null,
    Text(Box<str>),
    Exact(NormalizedValue),
}

impl PreparedRecord {
    pub fn id(&self) -> Option<&RecordId> {
        self.id.as_ref()
    }

    pub fn partition(&self) -> &[NormalizedValue] {
        &self.partition
    }

    pub fn fields(&self) -> &[Arc<PreparedField>] {
        &self.fields
    }

    /// Whether the record was prepared with a schema equivalent to `schema`.
    pub fn is_prepared_with(&self, schema: &Schema) -> bool {
        self.schema == schema.preparation_fingerprint()
    }
}

/// A field without a value: absent, then null.
static MISSING: LazyLock<[Arc<PreparedField>; 2]> = LazyLock::new(|| {
    [FieldState::Absent, FieldState::Null].map(|state| {
        Arc::new(PreparedField {
            state,
            transforms: Transforms::NONE,
            stages: Stages::default(),
            trigrams: None,
            acronyms: AcronymKeys::default(),
            word_bits: 0,
        })
    })
});

/// Validates `record` against `schema` and normalizes its selected fields.
///
/// Inputs are never coerced: a value of the wrong type is an error naming
/// the field path, not a string conversion. Every value is charged against
/// the resource limits before it is copied or normalized, so an oversized or
/// deeply nested input is rejected without being traversed beyond the limit.
///
/// # Errors
///
/// Returns an error of kind [`crate::ErrorKind::InvalidRecord`] when the
/// record has the wrong shape, a field has the wrong type, a hostname is
/// invalid, object keys collide, or a required field, the identifier or a
/// partition key is missing; of kind [`crate::ErrorKind::ResourceLimit`]
/// when a selected value is nested too deeply or the selected values,
/// identifier and partition keys included, are too large. The error names
/// the field path and carries a hint; see `docs/reference/errors.md`.
pub fn prepare(schema: &Schema, record: &Value) -> Result<PreparedRecord> {
    prepare_with(schema, record, None)
}

/// [`prepare`] for one record of many: it takes the fields whose text
/// `repeated` has met from there, and gives the others to it.
///
/// # Errors
///
/// Those of [`prepare`].
pub fn prepare_repeated(
    schema: &Schema,
    record: &Value,
    repeated: &RepeatedTexts,
) -> Result<PreparedRecord> {
    prepare_with(schema, record, Some(repeated))
}

fn prepare_with(
    schema: &Schema,
    record: &Value,
    repeated: Option<&RepeatedTexts>,
) -> Result<PreparedRecord> {
    let shared = |field: usize, text: &str, make: &dyn Fn() -> Result<PreparedField>| match repeated
    {
        Some(repeated) => repeated.field(field, text, make),
        None => make().map(Arc::new),
    };
    let root = FieldPath::root();
    let mut budget = Budget::new(schema.limits());
    if schema.compares_whole_record() {
        let Value::Str(text) = record else {
            return Err(Error::wrong_shape(&root, "a string", record.type_name()));
        };
        budget.charge_value(&root, record)?;
        let options = match &schema.fields()[0].kind {
            FieldKind::Text(options) => *options,
            FieldKind::Exact(_) => Text::default(),
        };
        let field = shared(0, text, &|| Ok(prepare_text(text, options)))?;
        return Ok(PreparedRecord {
            schema: schema.preparation_fingerprint(),
            id: None,
            partition: Box::new([]),
            fields: Box::new([field]),
        });
    }
    if !matches!(record, Value::Map(_)) {
        return Err(Error::wrong_shape(&root, "an object", record.type_name()));
    }

    let id = match schema.id_field() {
        Some(path) => Some(prepare_id(path, record.lookup(path)?, &mut budget)?),
        None => None,
    };
    let partition = schema
        .partition_by()
        .iter()
        .map(|path| prepare_partition(path, record.lookup(path)?, &mut budget))
        .collect::<Result<_>>()?;

    let mut fields = Vec::with_capacity(schema.fields().len());
    for (index, field) in schema.fields().iter().enumerate() {
        let value = match record.lookup(&field.path)? {
            Lookup::Present(value) if !matches!(value, Value::Null) => value,
            missing => {
                if field.kind.is_required() {
                    let null = matches!(missing, Lookup::Present(_));
                    return Err(Error::missing_required_field(&field.path, null));
                }
                let null = matches!(missing, Lookup::Present(_));
                fields.push(Arc::clone(&MISSING[usize::from(null)]));
                continue;
            }
        };
        if matches!(field.kind, FieldKind::Text(_)) && !matches!(value, Value::Str(_)) {
            return Err(Error::wrong_type(
                &field.path,
                "a string",
                value.type_name(),
            ));
        }
        budget.charge_value(&field.path, value)?;
        fields.push(match (&field.kind, value) {
            (FieldKind::Text(text), Value::Str(input)) => {
                shared(index, input, &|| Ok(prepare_text(input, *text)))?
            }
            (FieldKind::Exact(exact), Value::Str(input)) => shared(index, input, &|| {
                prepare_exact(&field.path, value, exact.normalizer)
            })?,
            (FieldKind::Exact(exact), _) => {
                Arc::new(prepare_exact(&field.path, value, exact.normalizer)?)
            }
            (FieldKind::Text(_), other) => {
                return Err(Error::wrong_type(
                    &field.path,
                    "a string",
                    other.type_name(),
                ));
            }
        });
    }

    Ok(PreparedRecord {
        schema: schema.preparation_fingerprint(),
        id,
        partition,
        fields: fields.into_boxed_slice(),
    })
}

fn prepare_id(path: &FieldPath, lookup: Lookup<'_>, budget: &mut Budget) -> Result<RecordId> {
    let value = match lookup {
        Lookup::Absent => return Err(Error::missing_identifier(path, false)),
        Lookup::Present(Value::Null) => return Err(Error::missing_identifier(path, true)),
        Lookup::Present(value) => value,
    };
    budget.charge_value(path, value)?;
    match value {
        Value::Str(id) => Ok(RecordId::Str(id.as_str().into())),
        Value::Int(id) => Ok(RecordId::Int(*id)),
        other => Err(Error::wrong_type(
            path,
            "a string or an integer",
            other.type_name(),
        )),
    }
}

fn prepare_partition(
    path: &FieldPath,
    lookup: Lookup<'_>,
    budget: &mut Budget,
) -> Result<NormalizedValue> {
    let value = match lookup {
        Lookup::Absent => return Err(Error::missing_partition_key(path, false)),
        Lookup::Present(Value::Null) => return Err(Error::missing_partition_key(path, true)),
        Lookup::Present(value @ (Value::List(_) | Value::Map(_))) => {
            return Err(Error::wrong_type(
                path,
                "a string, number or boolean",
                value.type_name(),
            ));
        }
        Lookup::Present(value) => value,
    };
    budget.charge_value(path, value)?;
    Ok(normalize_value(value)
        .map_err(|collision| Error::key_collision(path, &collision))?
        .0)
}

/// What the rules on acronyms and distinct words read first of a text;
/// nothing in the mode that has neither.
pub(crate) fn name_keys(text: &str, mode: TextMode) -> (AcronymKeys, u64) {
    if mode == TextMode::Edit {
        return (AcronymKeys::default(), 0);
    }
    (AcronymKeys::of(text), word_bits(text))
}

/// The trigrams to keep of a text compared in `mode`.
pub(crate) fn trigrams_of(text: &str, mode: TextMode) -> Option<Trigrams> {
    match mode {
        TextMode::Lexical | TextMode::Hybrid => kept_trigrams(text),
        TextMode::Edit | TextMode::Semantic => None,
    }
}

fn prepare_text(input: &str, options: Text) -> PreparedField {
    let mut out = String::with_capacity(input.len());
    let mut composed = None;
    let transforms = normalize_text_observed(input, options.case_fold, &mut out, |form| {
        composed = Some(fingerprint::text(form));
    });
    let mut stages = Stages::default();
    if transforms.contains(Transforms::UNICODE_FORM) {
        stages.0[0] = fingerprint::text(input);
    }
    if transforms.contains(Transforms::CASE) {
        stages.0[1] = composed.unwrap_or_else(|| fingerprint::text(input));
    }
    let trigrams = trigrams_of(&out, options.mode);
    let (acronyms, word_bits) = name_keys(&out, options.mode);
    PreparedField {
        acronyms,
        word_bits,
        state: FieldState::Text(out.into_boxed_str()),
        transforms,
        stages,
        trigrams,
    }
}

fn prepare_exact(
    path: &FieldPath,
    value: &Value,
    normalizer: ExactNormalizer,
) -> Result<PreparedField> {
    if normalizer == ExactNormalizer::Hostname {
        let Value::Str(input) = value else {
            return Err(Error::wrong_type(
                path,
                "a hostname string",
                value.type_name(),
            ));
        };
        let mut out = String::with_capacity(input.len());
        let transforms =
            normalize_hostname(input, &mut out).map_err(|_| Error::invalid_hostname(path))?;
        let stages = hostname_stages(input, &out, transforms);
        return Ok(PreparedField {
            state: FieldState::Exact(NormalizedValue::Str(out.into_boxed_str())),
            transforms,
            stages,
            trigrams: None,
            acronyms: AcronymKeys::default(),
            word_bits: 0,
        });
    }

    let (canonical, transforms) =
        normalize_value(value).map_err(|collision| Error::key_collision(path, &collision))?;
    let mut stages = Stages::default();
    if transforms.contains(Transforms::UNICODE_FORM) {
        stages.0[0] = fingerprint::value(value, false);
    }
    if transforms.contains(Transforms::KEY_ORDER) {
        stages.0[1] = fingerprint::value(value, true);
    }
    Ok(PreparedField {
        state: FieldState::Exact(canonical),
        transforms,
        stages,
        trigrams: None,
        acronyms: AcronymKeys::default(),
        word_bits: 0,
    })
}

fn hostname_stages(input: &str, out: &str, transforms: Transforms) -> Stages {
    let mut stages = Stages::default();
    if transforms.contains(Transforms::UNICODE_FORM) {
        stages.0[0] = fingerprint::text(input);
    }
    if transforms.contains(Transforms::CASE) {
        stages.0[1] = if transforms.contains(Transforms::UNICODE_FORM) {
            let mut composed = String::with_capacity(input.len());
            push_nfc(input, &mut composed);
            fingerprint::text(&composed)
        } else {
            fingerprint::text(input)
        };
    }
    if transforms.contains(Transforms::TRAILING_DOT) {
        stages.0[2] = fingerprint::text(&format!("{out}."));
    }
    stages
}
