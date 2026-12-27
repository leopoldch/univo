//! Tables and series of other libraries, read through the Arrow C stream:
//! the same records as their rows given as dicts, without making the dicts.

use std::sync::Arc;

use pyo3::exceptions::{PyException, PyRuntimeError};
use pyo3::prelude::*;
use pyo3::types::{PyBool, PyCapsule, PyDict, PyList};
use rayon::prelude::*;
use univo_core::{
    Error, FieldPath, Limits, Map, PreparedRecord, Profile, RepeatedTexts, Schema, Seen, Value,
    prepare_repeated,
};
use univo_simd::arrow::{Cell, Column, Stream, StreamError, Type};

use crate::errors::to_py_err;
use crate::pool::run;
use crate::profile::not_an_object;
use crate::schema::{Selected, child_path, selected};

/// Rows prepared between two checks for an interruption.
const WINDOW: usize = 1 << 16;

/// The Arrow stream of `inputs`, or `None` to iterate over it.
pub(crate) fn stream(schema: &Schema, inputs: &Bound<'_, PyAny>) -> PyResult<Option<Stream>> {
    if inputs.getattr_opt("__arrow_c_stream__")?.is_none() {
        return Ok(None);
    }
    let keys = selected(schema, |_| ()).map_err(|error| to_py_err(inputs.py(), &error))?;
    if !keys.is_empty() && holds_dicts(inputs)? {
        return Ok(None);
    }
    open(&selected_columns(inputs, &keys)?)
}

/// As [`stream`], with every column.
pub(crate) fn whole_stream(inputs: &Bound<'_, PyAny>) -> PyResult<Option<Stream>> {
    if inputs.getattr_opt("__arrow_c_stream__")?.is_none() || holds_dicts(inputs)? {
        return Ok(None);
    }
    open(inputs)
}

fn open(inputs: &Bound<'_, PyAny>) -> PyResult<Option<Stream>> {
    let export = inputs.getattr("__arrow_c_stream__")?;
    match export.call0() {
        Ok(capsule) => Stream::take(capsule.cast::<PyCapsule>()?).map(Some),
        // A series that cannot be exported still iterates over its values:
        // pandas without PyArrow, or values of several types. A table
        // iterates over the names of its columns.
        Err(error)
            if error.is_instance_of::<PyException>(inputs.py())
                && !inputs.hasattr("columns")? =>
        {
            Ok(None)
        }
        Err(error) => Err(error),
    }
}

/// Whether `inputs` is a series of dicts. Its export gives every dict the
/// same keys and types, an integer beside a float becoming a float: other
/// records than those the caller gave.
fn holds_dicts(inputs: &Bound<'_, PyAny>) -> PyResult<bool> {
    if inputs.hasattr("columns")? || !inputs.hasattr("__len__")? {
        return Ok(false);
    }
    let first = inputs.try_iter()?.next().transpose()?;
    Ok(first.is_some_and(|value| value.is_instance_of::<PyDict>()))
}

/// A pandas frame without the columns the schema does not read: one of
/// mixed values, which has no Arrow type, would fail the export of all.
/// Other libraries type their columns, and export them without a copy.
fn selected_columns<'py>(
    inputs: &Bound<'py, PyAny>,
    keys: &[Selected<'_, ()>],
) -> PyResult<Bound<'py, PyAny>> {
    if keys.is_empty() || !inputs.hasattr("iloc")? || !inputs.hasattr("columns")? {
        return Ok(inputs.clone());
    }
    let py = inputs.py();
    let mask = PyList::empty(py);
    for label in inputs.getattr("columns")?.try_iter()? {
        // The export names a column by the text of its label.
        let name = label?.str()?;
        let name = name.to_cow()?;
        mask.append(PyBool::new(py, keys.iter().any(|key| key.key == name)))?;
    }
    let every_row = py.get_type::<pyo3::types::PySlice>().call1((py.None(),))?;
    inputs.getattr("loc")?.get_item((every_row, mask))
}

/// Why reading a table stopped.
enum Failure {
    Record(Error),
    Stream(StreamError),
    Python(PyErr),
}

impl From<Error> for Failure {
    fn from(error: Error) -> Self {
        Self::Record(error)
    }
}

impl From<StreamError> for Failure {
    fn from(error: StreamError) -> Self {
        Self::Stream(error)
    }
}

/// The prepared records of the rows of a stream. It runs detached: the
/// producer may need the interpreter, from another thread too.
pub(crate) fn batch(
    py: Python<'_>,
    schema: &Schema,
    stream: Stream,
    max: usize,
    workers: impl Fn(usize) -> univo_core::Result<Option<Arc<rayon::ThreadPool>>> + Sync,
) -> PyResult<Vec<PreparedRecord>> {
    py.detach(|| read(schema, stream, max, &workers))
        .map_err(|failure| raised(py, failure))
}

fn raised(py: Python<'_>, failure: Failure) -> PyErr {
    match failure {
        Failure::Record(error) => to_py_err(py, &error),
        Failure::Stream(StreamError(message)) => {
            PyRuntimeError::new_err(format!("the Arrow stream of the records failed: {message}"))
        }
        Failure::Python(error) => error,
    }
}

/// Adds the rows of a stream to `profile`, detached as in [`batch`].
pub(crate) fn profile(py: Python<'_>, mut stream: Stream, profile: &mut Profile) -> PyResult<()> {
    py.detach(|| {
        let mut position = 0;
        while let Some(batch) = stream.next_batch()? {
            let rows = batch.rows()?;
            for row in 0..rows.len() {
                let Seen::Object(entries) = seen(&rows.get(row), &FieldPath::root())? else {
                    return Err(not_an_object(position).into());
                };
                profile
                    .add(&entries)
                    .map_err(|error| error.with_record(position, None))?;
                position += 1;
                if position % WINDOW == 0 {
                    #[allow(clippy::redundant_closure_for_method_calls)] // The lifetimes need it.
                    Python::attach(|py| py.check_signals()).map_err(Failure::Python)?;
                }
            }
        }
        Ok(())
    })
    .map_err(|failure| raised(py, failure))
}

/// As `seen` in `profile.rs`, which reads dicts.
fn seen(cell: &Cell<'_, '_>, path: &FieldPath) -> univo_core::Result<Seen> {
    let limits = Limits::default();
    let Cell::Struct(fields, row) = cell else {
        return Ok(
            match convert(cell, path, path.keys().len(), limits, &mut 0) {
                Ok(value) => Seen::Value(value),
                Err(error) => Seen::Unreadable(error.message().to_owned()),
            },
        );
    };
    if path.keys().len() >= limits.max_depth {
        return Err(Error::nesting_too_deep(path, limits.max_depth));
    }
    let mut entries = Vec::with_capacity(fields.len());
    for (key, column) in *fields {
        entries.push((
            (*key).to_owned(),
            seen(&column.get(*row), &child_path(path, key)?)?,
        ));
    }
    Ok(Seen::Object(entries))
}

fn read(
    schema: &Schema,
    mut stream: Stream,
    max: usize,
    workers: impl Fn(usize) -> univo_core::Result<Option<Arc<rayon::ThreadPool>>>,
) -> Result<Vec<PreparedRecord>, Failure> {
    let keys = selected(schema, |_| ())?;
    check_columns(&*stream.rows_type()?, &keys)?;
    let repeated = RepeatedTexts::new(schema);
    let mut records: Vec<PreparedRecord> = Vec::new();
    while let Some(batch) = stream.next_batch()? {
        let rows = batch.rows()?;
        let one = |row: usize| {
            let record = record(&rows, row, &keys, schema.limits())?;
            prepare_repeated(schema, &record, &repeated)
        };
        // A row above the capacity is refused after the errors before it.
        let len = rows.len().min(max - records.len());
        for start in (0..len).step_by(WINDOW) {
            let window = start..len.min(start + WINDOW);
            let prepared: Vec<_> = match workers(window.len())? {
                Some(pool) => run(Some(&pool), || {
                    window.into_par_iter().with_min_len(64).map(one).collect()
                }),
                None => window.map(one).collect(),
            };
            for record in prepared {
                let position = records.len();
                records.push(record.map_err(|error| error.with_record(position, None))?);
            }
            #[allow(clippy::redundant_closure_for_method_calls)] // The lifetimes need it.
            Python::attach(|py| py.check_signals()).map_err(Failure::Python)?;
        }
        if rows.len() > len {
            return Err(Error::index_capacity(max.saturating_add(1), max).into());
        }
    }
    Ok(records)
}

/// Refuses a table without a selected column, or with two selected ones of
/// the same name. A key missing from one dict is a missing value, but a
/// column missing from a table is a schema that does not fit it.
fn check_columns(rows: &Type, keys: &[Selected<'_, ()>]) -> univo_core::Result<()> {
    let Some(columns) = rows.fields() else {
        return Ok(());
    };
    if keys.is_empty() {
        return Err(Error::invalid_option(
            "fields",
            "the names of the columns to compare, to read a table",
        ));
    }
    for selected in keys {
        if !columns.iter().any(|(name, _)| *name == selected.key) {
            return Err(Error::invalid_option(
                "records",
                &format!(
                    "a table with a column `{}`, which the schema reads",
                    selected.key
                ),
            ));
        }
    }
    check_names(columns, keys, 0)
}

/// Refuses two selected fields of the same name, at any depth.
fn check_names(
    fields: &[(String, Type)],
    keys: &[Selected<'_, ()>],
    depth: usize,
) -> univo_core::Result<()> {
    for selected in keys {
        let mut named = fields.iter().filter(|(name, _)| *name == selected.key);
        let field = named.next();
        if named.next().is_some() {
            let parent = selected.path.prefix(depth);
            return Err(Error::duplicate_key(&parent, selected.key));
        }
        if let Some(nested) = field.and_then(|(_, kind)| kind.fields()) {
            check_names(nested, &selected.nested, depth + 1)?;
        }
    }
    Ok(())
}

/// The value of a row that `prepare` takes: the selected fields, or the
/// whole row when `keys` is empty.
fn record(
    rows: &Column<'_>,
    row: usize,
    keys: &[Selected<'_, ()>],
    limits: Limits,
) -> univo_core::Result<Value> {
    let mut used = 0;
    if keys.is_empty() {
        convert(&rows.get(row), &FieldPath::root(), 0, limits, &mut used)
    } else {
        project(&rows.get(row), keys, 0, limits, &mut used)
    }
}

/// As `project` in `schema.rs`, which reads dicts.
fn project(
    cell: &Cell<'_, '_>,
    selected: &[Selected<'_, ()>],
    depth: usize,
    limits: Limits,
    used: &mut usize,
) -> univo_core::Result<Value> {
    let parent = || selected[0].path.prefix(depth);
    let Cell::Struct(fields, row) = cell else {
        return Err(Error::wrong_shape(&parent(), "an object", "non-object"));
    };
    let mut entries = Vec::with_capacity(selected.len());
    for selected in selected {
        let Some((_, column)) = fields.iter().find(|(name, _)| *name == selected.key) else {
            continue;
        };
        let cell = &column.get(*row);
        let value = if selected.nested.is_empty() {
            convert(cell, selected.path, 0, limits, used)?
        } else {
            project(cell, &selected.nested, depth + 1, limits, used)?
        };
        entries.push((selected.key.to_owned(), value));
    }
    Map::new(entries)
        .map(Value::Map)
        .map_err(|e| Error::duplicate_key(&parent(), &e.0))
}

/// As `convert` in `schema.rs`, with the same limits and errors.
fn convert(
    cell: &Cell<'_, '_>,
    path: &FieldPath,
    depth: usize,
    limits: Limits,
    used: &mut usize,
) -> univo_core::Result<Value> {
    let mut charge = |bytes: usize| {
        *used = used.saturating_add(bytes);
        if *used > limits.max_selected_bytes {
            return Err(Error::record_too_large(
                path,
                limits.max_selected_bytes,
                *used,
            ));
        }
        Ok(())
    };
    charge(8)?;
    if matches!(cell, Cell::List(..) | Cell::Struct(..)) && depth >= limits.max_depth {
        return Err(Error::nesting_too_deep(path, limits.max_depth));
    }
    match *cell {
        Cell::Null => Ok(Value::Null),
        Cell::Bool(value) => Ok(Value::Bool(value)),
        Cell::Int(value) => Ok(Value::Int(value)),
        Cell::Uint(value) => i64::try_from(value)
            .map(Value::Int)
            .map_err(|_| Error::integer_out_of_range(path)),
        Cell::Float(value) => Value::float(value).ok_or_else(|| Error::non_finite_number(path)),
        Cell::Text(bytes) => {
            let text = std::str::from_utf8(bytes)
                .map_err(|_| Error::unsupported_type(path, "non-UTF-8 string"))?;
            charge(text.len())?;
            Ok(Value::Str(text.to_owned()))
        }
        Cell::List(items, ref rows) => rows
            .clone()
            .map(|row| convert(&items.get(row), path, depth + 1, limits, used))
            .collect::<univo_core::Result<_>>()
            .map(Value::List),
        Cell::Struct(fields, row) => {
            let mut entries = Vec::with_capacity(fields.len());
            for (key, column) in fields {
                *used = used.saturating_add(key.len());
                let child = child_path(path, key)?;
                let value = convert(&column.get(row), &child, depth + 1, limits, used)?;
                entries.push(((*key).to_owned(), value));
            }
            Map::new(entries)
                .map(Value::Map)
                .map_err(|e| Error::duplicate_key(path, &e.0))
        }
        Cell::Other(format) => Err(Error::unsupported_type(path, &type_name(format))),
        Cell::Malformed => Err(Error::unsupported_type(path, "malformed Arrow value")),
    }
}

/// The name of an Arrow type Univo does not read, from its format string.
fn type_name(format: &str) -> String {
    let name = match format.as_bytes() {
        [b't', b'd', ..] => "date",
        [b't', b's', ..] => "timestamp",
        [b't', b't', ..] => "time",
        [b't', b'D', ..] => "duration",
        [b'd', b':', ..] => "decimal",
        [b'z' | b'Z'] | [b'v', b'z'] | [b'w', b':', ..] => "binary",
        _ => return format!("Arrow {format}"),
    };
    name.to_owned()
}
