//! The matches of a report. They stay in Rust until they are read: as Python
//! objects, or as the batches of an Arrow stream.

use std::collections::HashMap;
use std::ops::Range;
use std::sync::Arc;

use pyo3::prelude::*;
use pyo3::types::{PyCapsule, PyDict, PyList, PyString, PyTuple};
use univo_core::{
    Comparison, Error, ExactMatch, RecordId, RecordView, Signal, Transforms, central,
};
use univo_engine::{SearchIndex, WeightedMatch};
use univo_simd::arrow::{Texts, Values, export};

use crate::errors::to_py_err;
use crate::schema::external_id;

/// The place of the text most similar to all of `texts`, among those that
/// count the most.
#[pyfunction]
#[allow(clippy::needless_pass_by_value)] // Owned: read without Python.
pub(crate) fn central_text(py: Python<'_>, texts: Vec<String>, counts: Vec<u32>) -> usize {
    let texts: Vec<(String, u32)> = texts.into_iter().zip(counts).collect();
    py.detach(|| central(&texts))
}

/// A record identifier as Python receives it.
#[derive(Debug, Clone)]
pub(crate) enum OutputId {
    Id(RecordId),
    Slot(usize),
}

impl OutputId {
    pub(crate) fn of(record: RecordView<'_>, slot: usize) -> Self {
        record.id().cloned().map_or(Self::Slot(slot), Self::Id)
    }

    pub(crate) fn to_py(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        match self {
            Self::Id(id) => external_id(py, id),
            Self::Slot(slot) => Ok(slot.into_pyobject(py)?.into_any().unbind()),
        }
    }

    fn is_text(&self) -> bool {
        matches!(self, Self::Id(RecordId::Str(_)))
    }
}

/// A match, built under the index lock and converted after it.
#[derive(Debug)]
pub(crate) struct MatchData {
    pub(crate) left: OutputId,
    pub(crate) right: OutputId,
    pub(crate) comparison: Comparison,
    pub(crate) exact: Option<ExactMatch>,
}

impl MatchData {
    fn kind(&self) -> &'static str {
        self.exact.as_ref().map_or("candidate", |_| "exact")
    }

    /// Why the pair matches: a signal by field, then the steps that made two
    /// values equal.
    fn reasons(&self) -> impl Iterator<Item = (usize, Why)> {
        let signals = self.comparison.fields.iter().map(|field| Ok(field.signal));
        let exact = self.exact.iter().flat_map(|exact| &exact.normalized_fields);
        let steps = exact.map(|&(field, steps)| (field, Err(steps)));
        signals.enumerate().chain(steps)
    }

    fn conflicts(&self) -> impl Iterator<Item = usize> {
        let fields = self.comparison.fields.iter().enumerate();
        fields.filter_map(|(field, compared)| compared.contradiction.then_some(field))
    }
}

type Why = Result<Signal, Transforms>;

/// `why` after the path of its field and a colon.
fn explained(why: Why) -> String {
    match why {
        Ok(signal) => signal.name().to_owned(),
        Err(steps) => {
            let steps = steps.names().collect::<Vec<_>>().join(", ");
            format!("normalized ({steps})")
        }
    }
}

/// What learned weights say of a match.
#[derive(Debug)]
pub(crate) struct Weighed {
    probability: f64,
    weight: f64,
    /// By field.
    bits: Box<[Option<f64>]>,
}

impl Weighed {
    pub(crate) fn take(found: &mut WeightedMatch) -> Self {
        Self {
            probability: found.probability,
            weight: found.weight,
            bits: std::mem::take(&mut found.bits),
        }
    }
}

/// The path of each field.
pub(crate) fn paths(index: &SearchIndex) -> Vec<String> {
    let fields = index.schema().fields().iter();
    fields.map(|field| field.path.to_string()).collect()
}

#[derive(Debug)]
pub(crate) struct Matches {
    paths: Vec<String>,
    list: Vec<MatchData>,
    /// One per match, in a report by probability.
    weighed: Option<Vec<Weighed>>,
    /// Whether the IDs of the left and right records are texts.
    text_ids: [bool; 2],
}

impl Matches {
    /// The matches of a report on `index`, whose left records are `query` or
    /// indexed ones.
    pub(crate) fn new(
        index: &SearchIndex,
        query: Option<&OutputId>,
        matches: Vec<MatchData>,
        weighed: Option<Vec<Weighed>>,
    ) -> Self {
        // Without a match, the type of the IDs is that of the records. The
        // last one is of the second source, if there are two.
        let store = index.store();
        let text = |record: Option<RecordView<'_>>| {
            record.is_some_and(|record| OutputId::of(record, 0).is_text())
        };
        let text_ids = match matches.first() {
            Some(found) => [found.left.is_text(), found.right.is_text()],
            None => [
                query.map_or_else(|| text(store.get(0)), OutputId::is_text),
                text(store.get(store.len().wrapping_sub(1))),
            ],
        };
        Self {
            paths: paths(index),
            list: matches,
            weighed,
            text_ids,
        }
    }

    pub(crate) fn len(&self) -> usize {
        self.list.len()
    }

    pub(crate) fn paths(&self) -> &[String] {
        &self.paths
    }

    /// The matches of `range` as columns, named as the attributes of `Match`.
    fn columns(&self, range: Range<usize>) -> Values {
        let matches = &self.list[range.clone()];
        let by_field = |value: &dyn Fn(usize, usize) -> Option<f64>| {
            let fields = self.paths.iter().enumerate().map(|(field, path)| {
                let values = (0..matches.len()).map(|row| value(row, field));
                (path.as_str(), Values::floats(values))
            });
            Values::columns(matches.len(), fields)
        };
        let mut kinds = Texts::default();
        let (mut reasons, mut conflicts) = (Texts::default(), Texts::default());
        for found in matches {
            kinds.push(&[found.kind()]);
            for (field, why) in found.reasons() {
                match why {
                    Ok(signal) => reasons.push(&[&self.paths[field], ": ", signal.name()]),
                    Err(_) => reasons.push(&[&self.paths[field], ": ", &explained(why)]),
                }
            }
            for field in found.conflicts() {
                conflicts.push(&[&self.paths[field]]);
            }
        }
        let score = |found: &MatchData| found.comparison.score.map(f64::from);
        let coverage = |found: &MatchData| Some(f64::from(found.comparison.coverage));
        let similarity = |row: usize, field: usize| {
            let similarity = matches[row].comparison.fields[field].similarity;
            similarity.map(f64::from)
        };
        let mut columns = vec![
            (
                "left_id",
                ids(self.text_ids[0], matches, |found| &found.left),
            ),
            (
                "right_id",
                ids(self.text_ids[1], matches, |found| &found.right),
            ),
            ("score", Values::floats(matches.iter().map(score))),
            ("kind", Values::texts(kinds)),
            ("field_scores", by_field(&similarity)),
            (
                "reasons",
                Values::lists(
                    matches.iter().map(|found| found.reasons().count()),
                    Values::texts(reasons),
                ),
            ),
            (
                "conflicts",
                Values::lists(
                    matches.iter().map(|found| found.conflicts().count()),
                    Values::texts(conflicts),
                ),
            ),
            ("coverage", Values::floats(matches.iter().map(coverage))),
        ];
        if let Some(weighed) = &self.weighed {
            let weighed = &weighed[range];
            let probability = weighed.iter().map(|found| Some(found.probability));
            columns.push(("probability", Values::floats(probability)));
            let weight = weighed.iter().map(|found| Some(found.weight));
            columns.push(("weight", Values::floats(weight)));
            let bits = |row: usize, field: usize| weighed[row].bits[field];
            columns.push(("field_weights", by_field(&bits)));
        }
        Values::columns(matches.len(), columns)
    }

    /// Refuses IDs of two types in one column.
    fn check_ids(&self) -> univo_core::Result<()> {
        let mixed = self
            .list
            .iter()
            .any(|found| [found.left.is_text(), found.right.is_text()] != self.text_ids);
        if mixed {
            return Err(Error::invalid_option(
                "report",
                "IDs that are all texts or all integers, to make a table; read `matches`",
            ));
        }
        Ok(())
    }
}

fn ids(text: bool, matches: &[MatchData], id: impl Fn(&MatchData) -> &OutputId) -> Values {
    if text {
        let mut texts = Texts::default();
        for found in matches {
            match id(found) {
                OutputId::Id(RecordId::Str(id)) => texts.push(&[id]),
                _ => unreachable!("checked before the stream"),
            }
        }
        return Values::texts(texts);
    }
    let integer = |found| match id(found) {
        OutputId::Id(RecordId::Int(id)) => *id,
        OutputId::Slot(slot) => i64::try_from(*slot).expect("slots are below 2^32"),
        OutputId::Id(RecordId::Str(_)) => unreachable!("checked before the stream"),
    };
    Values::integers(matches.iter().map(integer).collect())
}

/// The strings of the matches of a report, each made once: a report of many
/// matches would otherwise hold as many copies of a few.
struct Names<'a, 'py> {
    py: Python<'py>,
    paths: &'a [String],
    keys: Vec<Bound<'py, PyString>>,
    kinds: [Bound<'py, PyString>; 2],
    reasons: HashMap<(usize, Why), Bound<'py, PyString>>,
}

impl<'a, 'py> Names<'a, 'py> {
    fn new(py: Python<'py>, paths: &'a [String]) -> Self {
        Self {
            py,
            paths,
            keys: paths.iter().map(|p| PyString::intern(py, p)).collect(),
            kinds: ["candidate", "exact"].map(|kind| PyString::intern(py, kind)),
            reasons: HashMap::new(),
        }
    }

    fn reason(&mut self, field: usize, why: Why) -> Bound<'py, PyString> {
        let made = self.reasons.entry((field, why)).or_insert_with(|| {
            let reason = format!("{}: {}", self.paths[field], explained(why));
            PyString::new(self.py, &reason)
        });
        made.clone()
    }

    fn by_field<T: IntoPyObject<'py>>(
        &self,
        values: impl Iterator<Item = T>,
    ) -> PyResult<Bound<'py, PyDict>> {
        let out = PyDict::new(self.py);
        for (key, value) in self.keys.iter().zip(values) {
            out.set_item(key, value)?;
        }
        Ok(out)
    }

    /// `make` of the attributes of `Match`, in their order.
    fn build(
        &mut self,
        make: &Bound<'py, PyAny>,
        found: &MatchData,
        weighed: Option<&Weighed>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let py = self.py;
        let (reasons, conflicts) = (PyList::empty(py), PyList::empty(py));
        for (field, why) in found.reasons() {
            reasons.append(self.reason(field, why))?;
        }
        for field in found.conflicts() {
            conflicts.append(&self.keys[field])?;
        }
        let compared = &found.comparison;
        let similarities = compared.fields.iter().map(|field| field.similarity);
        make.call1((
            found.left.to_py(py)?,
            found.right.to_py(py)?,
            compared.score,
            &self.kinds[usize::from(found.exact.is_some())],
            self.by_field(similarities)?,
            reasons,
            conflicts,
            compared.coverage,
            weighed.map(|found| found.probability),
            weighed.map(|found| found.weight),
            weighed
                .map(|found| self.by_field(found.bits.iter().copied()))
                .transpose()?,
        ))
    }
}

/// The matches of a report, read when Python asks for them.
#[derive(Debug)]
#[pyclass(frozen, module = "univo._univo", name = "Matches")]
pub(crate) struct NativeMatches(Arc<Matches>);

impl From<Matches> for NativeMatches {
    fn from(matches: Matches) -> Self {
        Self(Arc::new(matches))
    }
}

#[pymethods]
impl NativeMatches {
    fn __len__(&self) -> usize {
        self.0.len()
    }

    /// A tuple of `match` called with the attributes of each match.
    fn build<'py>(&self, r#match: &Bound<'py, PyAny>) -> PyResult<Bound<'py, PyTuple>> {
        let py = r#match.py();
        let mut names = Names::new(py, &self.0.paths);
        let weighed = self.0.weighed.as_deref();
        let made =
            self.0.list.iter().enumerate().map(|(row, found)| {
                names.build(r#match, found, weighed.map(|weighed| &weighed[row]))
            });
        PyTuple::new(py, made.collect::<PyResult<Vec<_>>>()?)
    }

    /// The capsule of an Arrow stream of the matches.
    fn stream<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyCapsule>> {
        self.0.check_ids().map_err(|error| to_py_err(py, &error))?;
        let matches = Arc::clone(&self.0);
        export(py, matches.len(), move |range| matches.columns(range))
    }
}
