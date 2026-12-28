//! Python schemas and the conversion of Python records to prepared records.

use std::hash::{Hash, Hasher};
use std::sync::Arc;

use pyo3::exceptions::PyException;
use pyo3::prelude::*;
use pyo3::types::{PyBool, PyDict, PyFloat, PyInt, PyList, PyString};
use rayon::prelude::*;
use univo_core::{
    Conflict, Error, Exact, ExactNormalizer, FieldKind, FieldPath, Limits, Map, PreparedRecord,
    RecordId, RepeatedTexts, Schema, Text, TextMode, Value, prepare, prepare_repeated,
};
use univo_engine::Label;

use crate::errors::to_py_err;
use crate::models::Model;
use crate::pool::run;

type FieldSpec = (String, String, String, f32, bool, bool, String);

#[derive(Debug, Clone)]
#[pyclass(frozen, skip_from_py_object, module = "univo._univo", name = "Schema")]
pub(crate) struct PySchema {
    pub(crate) schema: Schema,
}

#[pymethods]
impl PySchema {
    #[new]
    #[pyo3(signature = (fields=None, id_field=None, partition_by=Vec::new(), limits=(64,16,1_048_576)))]
    fn new(
        py: Python<'_>,
        fields: Option<Vec<FieldSpec>>,
        id_field: Option<String>,
        partition_by: Vec<String>,
        limits: (usize, usize, usize),
    ) -> PyResult<Self> {
        let result = (|| {
            let Some(fields) = fields else {
                return Ok(Schema::strings());
            };
            let mut builder = Schema::builder().limits(Limits {
                max_fields: limits.0,
                max_depth: limits.1,
                max_selected_bytes: limits.2,
            });
            if let Some(id) = id_field {
                builder = builder.id_field(FieldPath::parse(&id)?);
            }
            for path in partition_by {
                builder = builder.partition_by(FieldPath::parse(&path)?);
            }
            for (path, kind, mode, weight, required, case_fold, conflict) in fields {
                let path = FieldPath::parse(&path)?;
                builder = match kind.as_str() {
                    "text" => builder.text(
                        path,
                        Text {
                            mode: match mode.as_str() {
                                "hybrid" => TextMode::Hybrid,
                                "lexical" => TextMode::Lexical,
                                "semantic" => TextMode::Semantic,
                                "edit" => TextMode::Edit,
                                _ => {
                                    return Err(Error::invalid_option(
                                        "mode",
                                        "lexical, semantic, hybrid or edit",
                                    ));
                                }
                            },
                            weight,
                            required,
                            case_fold,
                        },
                    ),
                    "exact" => builder.exact(
                        path,
                        Exact {
                            normalizer: match mode.as_str() {
                                "identity" => ExactNormalizer::Identity,
                                "hostname" => ExactNormalizer::Hostname,
                                _ => {
                                    return Err(Error::invalid_option(
                                        "normalizer",
                                        "identity or hostname",
                                    ));
                                }
                            },
                            weight,
                            required,
                            conflict: match conflict.as_str() {
                                "evidence" => Conflict::Evidence,
                                "reject" => Conflict::Reject,
                                _ => {
                                    return Err(Error::invalid_option(
                                        "conflict",
                                        "evidence or reject",
                                    ));
                                }
                            },
                        },
                    ),
                    _ => return Err(Error::invalid_option("fields", "Text or Exact fields")),
                };
            }
            builder.build()
        })();
        result
            .map(|schema| Self { schema })
            .map_err(|e| to_py_err(py, &e))
    }
    #[getter]
    fn needs_model(&self) -> bool {
        has_semantic(&self.schema)
    }
    fn check_mutation(&self, py: Python<'_>, operation: &str) -> PyResult<()> {
        if self.schema.id_field().is_none() {
            return Err(to_py_err(
                py,
                &Error::invalid_option(operation, "a schema with id_field"),
            ));
        }
        Ok(())
    }

    fn missing_ids(
        &self,
        py: Python<'_>,
        inputs: &Bound<'_, PyAny>,
        max: usize,
    ) -> PyResult<Vec<Py<PyAny>>> {
        ids(py, &self.schema, inputs, max)?
            .iter()
            .map(|value| external_id(py, value))
            .collect()
    }

    #[pyo3(signature = (model_ref, model=None, ann=None))]
    fn configuration_fingerprint(
        &self,
        model_ref: &str,
        model: Option<&Model>,
        ann: Option<(usize, usize)>,
    ) -> String {
        let mut hash = std::collections::hash_map::DefaultHasher::new();
        format!("{:?}:{}", self.schema, univo_core::SCORING_VERSION).hash(&mut hash);
        univo_engine::SEARCH_VERSION.hash(&mut hash);
        model_ref.hash(&mut hash);
        if let Some(options) = ann {
            univo_engine::ann::BACKEND.hash(&mut hash);
            options.hash(&mut hash);
        }
        if let Some(model) = model {
            use univo_embed::Embedder;
            format!("{:?}", model.embedder.descriptor()).hash(&mut hash);
        }
        format!("{:016x}", hash.finish())
    }
}

pub(crate) fn child_path(path: &FieldPath, key: &str) -> univo_core::Result<FieldPath> {
    if key.is_empty() {
        return Ok(path.clone());
    }
    FieldPath::from_keys(
        path.keys()
            .iter()
            .map(AsRef::as_ref)
            .chain(std::iter::once(key)),
    )
}

pub(crate) fn convert(
    value: &Bound<'_, PyAny>,
    path: &FieldPath,
    depth: usize,
    limits: Limits,
    used: &mut usize,
) -> univo_core::Result<Value> {
    *used = used.saturating_add(8);
    if *used > limits.max_selected_bytes {
        return Err(Error::record_too_large(
            path,
            limits.max_selected_bytes,
            *used,
        ));
    }
    if value.is_none() {
        return Ok(Value::Null);
    }
    if let Ok(v) = value.cast::<PyBool>() {
        return Ok(Value::Bool(v.is_true()));
    }
    if let Ok(v) = value.cast::<PyInt>() {
        return v
            .extract::<i64>()
            .map(Value::Int)
            .map_err(|_| Error::integer_out_of_range(path));
    }
    if let Ok(v) = value.cast::<PyFloat>() {
        return Value::float(v.value()).ok_or_else(|| Error::non_finite_number(path));
    }
    if let Ok(v) = value.cast::<PyString>() {
        let text = v
            .to_str()
            .map_err(|_| Error::unsupported_type(path, "non-UTF-8 string"))?;
        *used = used.saturating_add(text.len());
        if *used > limits.max_selected_bytes {
            return Err(Error::record_too_large(
                path,
                limits.max_selected_bytes,
                *used,
            ));
        }
        return Ok(Value::Str(text.to_owned()));
    }
    if depth >= limits.max_depth {
        return Err(Error::nesting_too_deep(path, limits.max_depth));
    }
    if let Ok(v) = value.cast::<PyList>() {
        let items = v
            .iter()
            .map(|item| convert(&item, path, depth + 1, limits, used))
            .collect::<univo_core::Result<_>>()?;
        return Ok(Value::List(items));
    }
    if let Ok(v) = value.cast::<PyDict>() {
        let mut entries = Vec::new();
        for (key, item) in v.iter() {
            let key = key
                .cast::<PyString>()
                .map_err(|_| Error::unsupported_type(path, "non-string object key"))?
                .to_str()
                .map_err(|_| Error::unsupported_type(path, "non-UTF-8 key"))?;
            *used = used.saturating_add(key.len());
            if *used > limits.max_selected_bytes {
                return Err(Error::record_too_large(
                    path,
                    limits.max_selected_bytes,
                    *used,
                ));
            }
            let child = child_path(path, key)?;
            entries.push((
                key.to_owned(),
                convert(&item, &child, depth + 1, limits, used)?,
            ));
        }
        return Map::new(entries)
            .map(Value::Map)
            .map_err(|e| Error::duplicate_key(path, &e.0));
    }
    Err(Error::unsupported_type(path, &type_name(value)))
}

/// The type of a value as its error names it, such as `datetime.date`.
fn type_name(value: &Bound<'_, PyAny>) -> String {
    value
        .get_type()
        .fully_qualified_name()
        .map_or_else(|_| "unknown".to_owned(), |name| name.to_string())
}

/// One selected key of an object: a value to copy, or an object of which
/// some keys are selected.
pub(crate) struct Selected<'a, K> {
    pub(crate) key: &'a str,
    /// What finds the key in a record: for a dict, the key as a Python
    /// string made once, since its hash is kept with it.
    pub(crate) lookup: K,
    /// The first selected path through this key.
    pub(crate) path: &'a FieldPath,
    /// The keys selected below, none to copy the value.
    pub(crate) nested: Vec<Selected<'a, K>>,
}

/// The keys at `depth` of `paths`, which share their first `depth` keys.
fn select<'a, K>(
    paths: &[&'a FieldPath],
    depth: usize,
    lookup: &impl Fn(&str) -> K,
) -> Vec<Selected<'a, K>> {
    let mut groups: Vec<(&str, Vec<&FieldPath>)> = Vec::new();
    for path in paths {
        let key = path.keys()[depth].as_ref();
        if let Some((_, group)) = groups.iter_mut().find(|(k, _)| *k == key) {
            group.push(path);
        } else {
            groups.push((key, vec![path]));
        }
    }
    groups
        .into_iter()
        .map(|(key, group)| Selected {
            key,
            lookup: lookup(key),
            path: group[0],
            nested: if group[0].keys().len() == depth + 1 {
                Vec::new()
            } else {
                select(&group, depth + 1, lookup)
            },
        })
        .collect()
}

fn project(
    input: &Bound<'_, PyAny>,
    selected: &[Selected<'_, Bound<'_, PyString>>],
    depth: usize,
    limits: Limits,
    used: &mut usize,
) -> univo_core::Result<Value> {
    let parent = || selected[0].path.prefix(depth);
    let dict = input
        .cast::<PyDict>()
        .map_err(|_| Error::wrong_shape(&parent(), "an object", "non-object"))?;
    let mut entries = Vec::with_capacity(selected.len());
    for selected in selected {
        if let Some(value) = dict
            .get_item(&selected.lookup)
            .map_err(|_| Error::unsupported_type(&parent(), "object lookup"))?
        {
            let value = if selected.nested.is_empty() {
                convert(&value, selected.path, 0, limits, used)?
            } else {
                project(&value, &selected.nested, depth + 1, limits, used)?
            };
            entries.push((selected.key.to_owned(), value));
        }
    }
    Map::new(entries)
        .map(Value::Map)
        .map_err(|e| Error::duplicate_key(&parent(), &e.0))
}

/// The keys to read in the records of `schema`, none for a schema that
/// compares the whole record.
pub(crate) fn selected<K>(
    schema: &Schema,
    lookup: impl Fn(&str) -> K,
) -> univo_core::Result<Vec<Selected<'_, K>>> {
    if schema.compares_whole_record() {
        return Ok(Vec::new());
    }
    let paths: Vec<_> = schema
        .id_field()
        .into_iter()
        .chain(schema.partition_by())
        .chain(schema.fields().iter().map(|f| &f.path))
        .collect();
    for path in &paths {
        if path.keys().len() > univo_core::MAX_NESTING_DEPTH {
            return Err(Error::nesting_too_deep(path, univo_core::MAX_NESTING_DEPTH));
        }
    }
    Ok(select(&paths, 0, &lookup))
}

/// Where a schema's records are read: the selected keys, or the whole
/// record when there are none.
struct Selection<'a, 'py> {
    keys: Vec<Selected<'a, Bound<'py, PyString>>>,
    limits: Limits,
}

impl<'a, 'py> Selection<'a, 'py> {
    fn new(py: Python<'py>, schema: &'a Schema) -> univo_core::Result<Self> {
        Ok(Self {
            keys: selected(schema, |key| PyString::new(py, key))?,
            limits: schema.limits(),
        })
    }

    /// The selected values of a Python record, adding their size to `used`.
    fn read(&self, input: &Bound<'_, PyAny>, used: &mut usize) -> univo_core::Result<Value> {
        let mut size = 0;
        let value = if self.keys.is_empty() {
            convert(input, &FieldPath::root(), 0, self.limits, &mut size)
        } else {
            project(input, &self.keys, 0, self.limits, &mut size)
        };
        *used = used.saturating_add(size);
        value
    }
}

pub(crate) fn record(
    schema: &Schema,
    input: &Bound<'_, PyAny>,
) -> univo_core::Result<PreparedRecord> {
    prepare(
        schema,
        &Selection::new(input.py(), schema)?.read(input, &mut 0)?,
    )
}

/// Records whose Python values are copied before they are prepared, unless
/// the copies reach [`WINDOW_BYTES`] first.
const WINDOW: usize = 8192;
const WINDOW_BYTES: usize = 16 << 20;
/// Records of a batch from which their repeated texts are shared: records
/// added one by one do not pay for the tables that find them.
const SHARING: usize = 512;

/// The prepared records of a Python iterable, a window at a time: values are
/// copied with the interpreter held, then prepared without it, in parallel
/// on the pool `workers` gives for the size of the window, if any. The error
/// returned is that of the first invalid record.
///
/// Tables and series that export the Arrow C stream are read through it.
pub(crate) fn batch(
    py: Python<'_>,
    schema: &Schema,
    inputs: &Bound<'_, PyAny>,
    max: usize,
    workers: impl Fn(usize) -> univo_core::Result<Option<Arc<rayon::ThreadPool>>> + Sync,
) -> PyResult<Vec<PreparedRecord>> {
    if let Some(stream) = crate::table::stream(schema, inputs)? {
        return crate::table::batch(py, schema, stream, max, workers);
    }
    let selection = Selection::new(py, schema);
    let mut repeated = None;
    let mut inputs = inputs.try_iter()?;
    let mut records: Vec<PreparedRecord> = Vec::new();
    loop {
        let mut values = Vec::new();
        let mut size = 0;
        let mut next = |position: usize, size: &mut usize| -> PyResult<Option<Value>> {
            let Some(input) = inputs.next() else {
                return Ok(None);
            };
            if position >= max {
                return Err(to_py_err(
                    py,
                    &Error::index_capacity(position.saturating_add(1), max),
                ));
            }
            let input = input?;
            selection
                .as_ref()
                .map_err(Clone::clone)
                .and_then(|selection| selection.read(&input, size))
                .map(Some)
                .map_err(|e| to_py_err(py, &e.with_record(position, None)))
        };
        let mut end = None;
        while values.len() < WINDOW && size < WINDOW_BYTES {
            match next(records.len() + values.len(), &mut size) {
                Ok(Some(value)) => values.push(value),
                Ok(None) => {
                    end = Some(Ok(()));
                    break;
                }
                Err(error) => {
                    end = Some(Err(error));
                    break;
                }
            }
        }
        // An interruption or an exit comes before any error of a record.
        if matches!(&end, Some(Err(error)) if !error.is_instance_of::<PyException>(py)) {
            return end.unwrap_or(Ok(())).map(|()| records);
        }
        // The records before an invalid one may hold an earlier error.
        let start = records.len();
        if values.len() >= SHARING {
            repeated.get_or_insert_with(|| RepeatedTexts::new(schema));
        }
        let prepared = py
            .detach(|| prepare_all(schema, &values, repeated.as_ref(), &workers))
            .map_err(|e| to_py_err(py, &e))?;
        for (offset, record) in prepared.into_iter().enumerate() {
            records.push(record.map_err(|e| to_py_err(py, &e.with_record(start + offset, None)))?);
        }
        if let Some(end) = end {
            return end.map(|()| records);
        }
    }
}

fn prepare_all(
    schema: &Schema,
    values: &[Value],
    repeated: Option<&RepeatedTexts>,
    workers: impl Fn(usize) -> univo_core::Result<Option<Arc<rayon::ThreadPool>>>,
) -> univo_core::Result<Vec<univo_core::Result<PreparedRecord>>> {
    // The caller drops the values, which it allocated: freed by the workers,
    // they would contend for the lock of its heap.
    let one = |value: &Value| match repeated {
        Some(repeated) => prepare_repeated(schema, value, repeated),
        None => prepare(schema, value),
    };
    Ok(match workers(values.len())? {
        Some(pool) => run(Some(&pool), || {
            values.par_iter().with_min_len(64).map(one).collect()
        }),
        None => values.iter().map(one).collect(),
    })
}

pub(crate) fn ids(
    py: Python<'_>,
    schema: &Schema,
    inputs: &Bound<'_, PyAny>,
    max: usize,
) -> PyResult<Vec<RecordId>> {
    let path = schema.id_field().ok_or_else(|| {
        to_py_err(
            py,
            &Error::invalid_option("remove", "a schema with id_field"),
        )
    })?;
    let mut output = Vec::new();
    for (position, input) in inputs.try_iter()?.enumerate() {
        if position >= max {
            return Err(to_py_err(
                py,
                &Error::index_capacity(position.saturating_add(1), max),
            ));
        }
        let converted = record_id(schema, path, &input?)
            .map_err(|error| to_py_err(py, &error.with_record(position, None)))?;
        output.push(converted);
    }
    Ok(output)
}

fn record_id(
    schema: &Schema,
    path: &FieldPath,
    input: &Bound<'_, PyAny>,
) -> univo_core::Result<RecordId> {
    match convert(input, path, 0, schema.limits(), &mut 0)? {
        Value::Str(text) => Ok(RecordId::Str(text.into_boxed_str())),
        Value::Int(value) => Ok(RecordId::Int(value)),
        other => Err(Error::wrong_shape(
            path,
            "a string or an integer",
            other.type_name(),
        )),
    }
}

/// Labelled pairs: the IDs of two records, or their positions when the schema
/// has no ID, and whether they are one entity.
pub(crate) fn labels(
    py: Python<'_>,
    schema: &Schema,
    inputs: &Bound<'_, PyAny>,
) -> PyResult<Vec<Label>> {
    let refused = |expected: &str| to_py_err(py, &Error::invalid_option("labels", expected));
    let position = FieldPath::parse("labels").map_err(|e| to_py_err(py, &e))?;
    let path = schema.id_field().unwrap_or(&position);
    let mut output = Vec::new();
    let expected = "an iterable of (left_id, right_id, same)";
    for (row, input) in inputs
        .try_iter()
        .map_err(|_| refused(expected))?
        .enumerate()
    {
        let input = input?;
        // JSON gives lists back for tuples.
        let label = match input.cast::<PyList>() {
            Ok(list) => list.to_tuple().into_any(),
            Err(_) => input,
        };
        let (left, right, same) = label
            .extract::<(Bound<'_, PyAny>, Bound<'_, PyAny>, bool)>()
            .map_err(|_| {
                refused(&format!(
                    "{expected}, same being True or False: the one at position {row} is not"
                ))
            })?;
        let id = |input| {
            record_id(schema, path, input).map_err(|_| {
                refused(&format!(
                    "pairs of record IDs, texts or 64-bit integers: the one at position {row} is not"
                ))
            })
        };
        output.push((id(&left)?, id(&right)?, same));
    }
    Ok(output)
}

pub(crate) fn external_id(py: Python<'_>, id: &RecordId) -> PyResult<Py<PyAny>> {
    match id {
        RecordId::Str(text) => Ok(text.as_ref().into_pyobject(py)?.into_any().unbind()),
        RecordId::Int(value) => Ok(value.into_pyobject(py)?.into_any().unbind()),
    }
}

pub(crate) fn has_semantic(schema: &Schema) -> bool {
    schema
        .fields()
        .iter()
        .any(|f| matches!(f.kind, FieldKind::Text(t) if t.mode == TextMode::Semantic))
}
