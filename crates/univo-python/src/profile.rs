//! The fields to compare suggested for the records of Python.

use pyo3::prelude::*;
use pyo3::types::{PyDict, PyString};
use univo_core::{ColumnUse, Error, FieldPath, Limits, Profile, Seen};

use crate::errors::to_py_err;
use crate::schema::{child_path, convert};

/// Records read between two checks for an interruption.
const WINDOW: usize = 1 << 16;

/// The path, use and reason of each column of `inputs`.
#[pyfunction]
pub(crate) fn suggest_fields(
    py: Python<'_>,
    inputs: &Bound<'_, PyAny>,
) -> PyResult<Vec<(String, &'static str, String)>> {
    let mut profile = Profile::default();
    if let Some(stream) = crate::table::whole_stream(inputs)? {
        crate::table::profile(py, stream, &mut profile)?;
    } else {
        for (position, input) in inputs.try_iter()?.enumerate() {
            let entries = match seen(&input?, &FieldPath::root()) {
                Ok(Seen::Object(entries)) => Ok(entries),
                Ok(_) => Err(not_an_object(position)),
                Err(error) => Err(error),
            };
            entries
                .and_then(|entries| profile.add(&entries))
                .map_err(|error| to_py_err(py, &error.with_record(position, None)))?;
            if (position + 1) % WINDOW == 0 {
                py.check_signals()?;
            }
        }
    }
    Ok(profile
        .suggest()
        .into_iter()
        .map(|column| {
            let suggested = match column.suggested {
                ColumnUse::Id => "id",
                ColumnUse::Text => "text",
                ColumnUse::Exact => "exact",
                ColumnUse::LeftOut => "left_out",
            };
            (column.path, suggested, column.reason)
        })
        .collect())
}

pub(crate) fn not_an_object(position: usize) -> Error {
    Error::wrong_shape(&FieldPath::root(), "an object", "non-object").with_record(position, None)
}

/// What a Python value holds, an unreadable one being the reason. Keys that
/// are not texts, and too many levels, are errors.
fn seen(value: &Bound<'_, PyAny>, path: &FieldPath) -> univo_core::Result<Seen> {
    let limits = Limits::default();
    let depth = path.keys().len();
    let Ok(dict) = value.cast::<PyDict>() else {
        return Ok(match convert(value, path, depth, limits, &mut 0) {
            Ok(value) => Seen::Value(value),
            Err(error) => Seen::Unreadable(error.message().to_owned()),
        });
    };
    if depth >= limits.max_depth {
        return Err(Error::nesting_too_deep(path, limits.max_depth));
    }
    let mut entries = Vec::with_capacity(dict.len());
    for (key, value) in dict.iter() {
        let key = key
            .cast::<PyString>()
            .map_err(|_| Error::unsupported_type(path, "non-string object key"))?
            .to_str()
            .map_err(|_| Error::unsupported_type(path, "non-UTF-8 key"))?;
        entries.push((key.to_owned(), seen(&value, &child_path(path, key)?)?));
    }
    Ok(Seen::Object(entries))
}
