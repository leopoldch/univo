//! Many prepared records in columns, and the views through which records are
//! read, whether they are kept that way or one by one.
//!
//! A [`PreparedRecord`] holds a pointer to each of its fields, and each field
//! its own text: a person of six short fields takes several hundred bytes,
//! most of them pointers and headers of the heap. In [`Records`], a record is
//! one number of 4 bytes for each field, that of its value among the values of
//! the field, and the texts of a field follow each other in one buffer.

use std::borrow::Cow;
use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::sync::Arc;

use rustc_hash::FxBuildHasher;

use crate::acronym::AcronymKeys;
use crate::error::{Error, Result};
use crate::fingerprint::Stages;
use crate::lexical::Trigrams;
use crate::normalize::{NormalizedValue, Transforms};
use crate::prepare::{FieldState, PreparedField, PreparedRecord, RecordId};
use crate::schema::Schema;

/// The numbers of the fields without a value, above those of the values.
const ABSENT: u32 = u32::MAX;
const NULL: u32 = u32::MAX - 1;

/// Prepared records of one schema, by position.
#[derive(Debug)]
pub struct Records {
    schema: u64,
    len: usize,
    /// None when the schema has no ID.
    ids: Vec<RecordId>,
    /// None when the schema has no partition.
    partitions: Vec<Box<[NormalizedValue]>>,
    columns: Vec<Column>,
}

/// The values of one field.
#[derive(Debug, Default)]
pub struct Column {
    /// The number of the value of each record.
    numbers: Vec<u32>,
    values: Vec<Kept>,
    /// The text of each value that is one.
    texts: String,
    /// The other values.
    others: Vec<NormalizedValue>,
    /// By number; empty while no value has any.
    stages: Vec<Stages>,
    trigrams: Vec<Option<Trigrams>>,
    /// The number of each field that several records share, by address.
    shared: HashMap<usize, u32, FxBuildHasher>,
    /// These fields, in lists that several threads can free: while they are
    /// held, their addresses cannot become those of others.
    held: Vec<Vec<Arc<PreparedField>>>,
}

/// One value, 32 bytes.
#[derive(Debug, Clone, Copy)]
struct Kept {
    word_bits: u64,
    /// Where it starts in the texts, on 48 bits, or its place in the others.
    start: u32,
    start_high: u16,
    kind: Kind,
    transforms: Transforms,
    len: u32,
    acronyms: AcronymKeys,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Kind {
    Text,
    ExactText,
    Other,
}

/// A record, wherever it is kept.
#[derive(Debug, Clone, Copy)]
pub enum RecordView<'a> {
    Row(&'a PreparedRecord),
    Column(&'a Records, usize),
}

/// A field of a record, wherever it is kept: what a [`PreparedField`] holds.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FieldView<'a> {
    pub state: StateView<'a>,
    /// Normalization steps that changed the original value.
    pub transforms: Transforms,
    pub(crate) stages: Option<&'a Stages>,
    pub(crate) trigrams: Option<&'a Trigrams>,
    pub(crate) acronyms: AcronymKeys,
    pub(crate) word_bits: u64,
}

/// What a [`FieldState`] holds.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum StateView<'a> {
    Absent,
    Null,
    Text(&'a str),
    Exact(ValueView<'a>),
}

/// What a [`NormalizedValue`] holds: `Other` is never a string.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ValueView<'a> {
    Str(&'a str),
    Other(&'a NormalizedValue),
}

impl<'a> From<&'a PreparedRecord> for RecordView<'a> {
    fn from(record: &'a PreparedRecord) -> Self {
        Self::Row(record)
    }
}

impl<'a> From<&'a NormalizedValue> for ValueView<'a> {
    fn from(value: &'a NormalizedValue) -> Self {
        match value {
            NormalizedValue::Str(text) => Self::Str(text),
            other => Self::Other(other),
        }
    }
}

impl<'a> From<&'a FieldState> for StateView<'a> {
    #[inline]
    fn from(state: &'a FieldState) -> Self {
        match state {
            FieldState::Absent => Self::Absent,
            FieldState::Null => Self::Null,
            FieldState::Text(text) => Self::Text(text),
            FieldState::Exact(value) => Self::Exact(value.into()),
        }
    }
}

impl<'a> From<&'a PreparedField> for FieldView<'a> {
    fn from(field: &'a PreparedField) -> Self {
        Self {
            state: StateView::from(&field.state),
            transforms: field.transforms,
            stages: Some(&field.stages),
            trigrams: field.trigrams.as_ref(),
            acronyms: field.acronyms,
            word_bits: field.word_bits,
        }
    }
}

impl FieldView<'_> {
    const fn missing(state: StateView<'static>) -> FieldView<'static> {
        FieldView {
            state,
            transforms: Transforms::NONE,
            stages: None,
            trigrams: None,
            acronyms: AcronymKeys {
                acronym: 0,
                initials: [0; 2],
            },
            word_bits: 0,
        }
    }
}

impl<'a> FieldView<'a> {
    /// As [`PreparedField::trigrams`].
    pub fn trigrams(&self) -> Option<Cow<'a, Trigrams>> {
        match (self.trigrams, self.state) {
            (Some(kept), _) => Some(Cow::Borrowed(kept)),
            (None, StateView::Text(text)) => Some(Cow::Owned(Trigrams::new(text))),
            _ => None,
        }
    }

    /// The trigrams the field keeps: those of a long text compared by them.
    pub fn kept_trigrams(&self) -> Option<&'a Trigrams> {
        self.trigrams
    }

    /// Hashes of the acronym and initials of the normalized text.
    pub fn acronym_keys(&self) -> AcronymKeys {
        self.acronyms
    }

    /// As [`PreparedField::value_key`].
    pub fn value_key(&self) -> Option<u64> {
        match self.state {
            StateView::Text(text) => Some(crate::fingerprint::text(text)),
            StateView::Exact(value) => Some(crate::fingerprint::value_view(value)),
            StateView::Absent | StateView::Null => None,
        }
    }
}

impl<'a> RecordView<'a> {
    pub(crate) fn schema(self) -> u64 {
        match self {
            Self::Row(record) => record.schema,
            Self::Column(records, _) => records.schema,
        }
    }

    pub fn id(self) -> Option<&'a RecordId> {
        match self {
            Self::Row(record) => record.id(),
            Self::Column(records, position) => records.ids.get(position),
        }
    }

    pub fn partition(self) -> &'a [NormalizedValue] {
        match self {
            Self::Row(record) => record.partition(),
            Self::Column(records, position) => {
                records.partitions.get(position).map_or(&[], |of| of)
            }
        }
    }

    /// Whether the record was prepared with a schema equivalent to `schema`.
    pub fn is_prepared_with(self, schema: &Schema) -> bool {
        self.schema() == schema.preparation_fingerprint()
    }

    /// The field at `index` in the schema.
    #[inline]
    pub fn field(self, index: usize) -> FieldView<'a> {
        match self {
            Self::Row(record) => FieldView::from(&*record.fields[index]),
            Self::Column(records, position) => records.columns[index].field(position),
        }
    }

    /// [`FieldView::state`] of the field at `index`, without the rest.
    #[inline]
    pub fn state(self, index: usize) -> StateView<'a> {
        match self {
            Self::Row(record) => StateView::from(&record.fields[index].state),
            Self::Column(records, position) => {
                let column = &records.columns[index];
                match column.numbers[position] {
                    ABSENT => StateView::Absent,
                    NULL => StateView::Null,
                    number => column.state(&column.values[number as usize]),
                }
            }
        }
    }

    /// Whether two records kept together hold the same text at `index`, when
    /// both hold one compared by equality. The texts are read last: most pairs
    /// are told apart by their lengths, without waiting for the memory.
    #[inline]
    pub(crate) fn same_exact_text(self, other: Self, index: usize) -> Option<bool> {
        let (Self::Column(records, left), Self::Column(others, right)) = (self, other) else {
            return None;
        };
        if !std::ptr::eq(records, others) {
            return None;
        }
        let column = &records.columns[index];
        let [a, b] = [left, right].map(|position| column.numbers[position] as usize);
        // Above every value when there is none.
        let (left, right) = (column.values.get(a)?, column.values.get(b)?);
        if left.kind != Kind::ExactText || right.kind != Kind::ExactText {
            return None;
        }
        let bytes = |value: &Kept| {
            let start = value.start();
            &column.texts.as_bytes()[start..start + value.len as usize]
        };
        Some(a == b || left.len == right.len && bytes(left) == bytes(right))
    }

    /// The text at `index`, when it holds one that is compared as such, and
    /// [`FieldView::kept_trigrams`], without the rest.
    #[inline]
    pub fn text(self, index: usize) -> Option<(&'a str, Option<&'a Trigrams>)> {
        match self {
            Self::Row(record) => {
                let field = &*record.fields[index];
                match &field.state {
                    FieldState::Text(text) => Some((text, field.trigrams.as_ref())),
                    _ => None,
                }
            }
            Self::Column(records, position) => {
                let column = &records.columns[index];
                let number = column.numbers[position] as usize;
                // Above every value when there is none.
                let value = column.values.get(number)?;
                let trigrams = column.trigrams.get(number).and_then(Option::as_ref);
                (value.kind == Kind::Text).then(|| (column.text(value), trigrams))
            }
        }
    }

    /// [`FieldView::acronym_keys`] of the field at `index`, without the rest.
    #[inline]
    pub fn acronym_keys(self, index: usize) -> AcronymKeys {
        match self {
            Self::Row(record) => record.fields[index].acronyms,
            Self::Column(records, position) => {
                let column = &records.columns[index];
                let value = column.values.get(column.numbers[position] as usize);
                value.map_or(AcronymKeys::default(), |value| value.acronyms)
            }
        }
    }

    /// A key that two records have in common at `index` only when their values
    /// are the same, though equal values may have several: as
    /// [`FieldView::value_key`], without reading the value when it has a
    /// number. Keys of records kept in different ways do not compare.
    #[inline]
    pub fn met_key(self, index: usize) -> Option<u64> {
        match self {
            Self::Row(record) => FieldView::from(&*record.fields[index]).value_key(),
            Self::Column(records, position) => {
                let number = records.columns[index].numbers[position];
                (number < NULL).then_some(u64::from(number))
            }
        }
    }

    /// The fields, in schema order.
    pub fn fields(self) -> impl Iterator<Item = FieldView<'a>> {
        (0..self.width()).map(move |index| self.field(index))
    }

    /// How many fields there are.
    pub(crate) fn width(self) -> usize {
        match self {
            Self::Row(record) => record.fields.len(),
            Self::Column(records, _) => records.columns.len(),
        }
    }

    /// The record itself, copied when it is kept in columns.
    #[must_use]
    pub fn to_record(self) -> PreparedRecord {
        let field = |field: FieldView<'_>| {
            Arc::new(PreparedField {
                state: match field.state {
                    StateView::Absent => FieldState::Absent,
                    StateView::Null => FieldState::Null,
                    StateView::Text(text) => FieldState::Text(text.into()),
                    StateView::Exact(ValueView::Str(text)) => {
                        FieldState::Exact(NormalizedValue::Str(text.into()))
                    }
                    StateView::Exact(ValueView::Other(value)) => FieldState::Exact(value.clone()),
                },
                transforms: field.transforms,
                stages: field.stages.copied().unwrap_or_default(),
                trigrams: field.trigrams.cloned(),
                acronyms: field.acronyms,
                word_bits: field.word_bits,
            })
        };
        match self {
            Self::Row(record) => record.clone(),
            Self::Column(..) => PreparedRecord {
                schema: self.schema(),
                id: self.id().cloned(),
                partition: self.partition().into(),
                fields: self.fields().map(field).collect(),
            },
        }
    }

    /// What tells the field at `index` from that of other records: equal for
    /// two records that share it, and in columns, below two more than the
    /// records. `None` for one that no other record shares, or in columns, when
    /// fewer than a quarter come back.
    pub fn shared(self, index: usize) -> Option<usize> {
        match self {
            Self::Row(record) => {
                let field = &record.fields[index];
                (Arc::strong_count(field) > 1).then_some(Arc::as_ptr(field) as usize)
            }
            Self::Column(records, position) => {
                let column = &records.columns[index];
                // The missing ones, the last numbers, come first.
                (column.values.len() / 3 < records.len / 4)
                    .then(|| column.numbers[position].wrapping_add(2) as usize)
            }
        }
    }
}

impl Records {
    pub fn new(schema: &Schema) -> Self {
        Self {
            schema: schema.preparation_fingerprint(),
            len: 0,
            ids: Vec::new(),
            partitions: Vec::new(),
            columns: schema.fields().iter().map(|_| Column::default()).collect(),
        }
    }

    /// The columns, for [`Column::finish`].
    pub fn columns_mut(&mut self) -> &mut [Column] {
        &mut self.columns
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// The record at `position`, which must be below [`Self::len`].
    #[inline]
    pub fn get(&self, position: usize) -> RecordView<'_> {
        RecordView::Column(self, position)
    }

    /// Adds `record`, the next one.
    ///
    /// # Errors
    ///
    /// Returns `state.schema_mismatch`, with nothing added, when it was
    /// prepared with another schema or has other fields, and
    /// `limit.index_capacity` beyond the numbers of 4 bytes.
    pub fn push(&mut self, record: PreparedRecord) -> Result<()> {
        if record.schema != self.schema || record.fields.len() != self.columns.len() {
            return Err(Error::schema_mismatch());
        }
        self.reserve(1)?;
        for (column, field) in self.columns.iter_mut().zip(&record.fields) {
            column.push(field);
        }
        self.ids.extend(record.id);
        if !record.partition.is_empty() {
            self.partitions.push(record.partition);
        }
        self.len += 1;
        Ok(())
    }

    /// Checks that `count` more records have numbers.
    fn reserve(&self, count: usize) -> Result<()> {
        let len = self.len.saturating_add(count);
        if len > NULL as usize {
            return Err(Error::index_capacity(len, NULL as usize));
        }
        Ok(())
    }

    /// Adds the records of `parts` after these, in order. `each` runs what it
    /// is given on every column and what it takes, from any threads. Room is
    /// made for `expected` records in all, 0 when unknown, as if those to come
    /// were like these.
    ///
    /// # Errors
    ///
    /// As [`Self::push`], with nothing added.
    pub fn join(
        &mut self,
        mut parts: Vec<Self>,
        expected: usize,
        each: impl FnOnce(Vec<Joined<'_>>, &(dyn Fn(Joined<'_>) + Sync)),
    ) -> Result<()> {
        if parts.iter().any(|part| part.schema != self.schema) {
            return Err(Error::schema_mismatch());
        }
        self.reserve(parts.iter().map(Self::len).sum())?;
        if self.is_empty() && parts.len() == 1 {
            *self = parts.remove(0);
            return Ok(());
        }
        let mut columns: Vec<_> = self.columns.iter_mut().map(|to| (to, Vec::new())).collect();
        for part in parts {
            self.len += part.len;
            self.ids.extend(part.ids);
            self.partitions.extend(part.partitions);
            for ((_, taken), column) in columns.iter_mut().zip(part.columns) {
                taken.push(column);
            }
        }
        let len = self.len;
        each(columns, &|(column, taken)| {
            let sum = |of: fn(&Column) -> usize| taken.iter().map(of).sum::<usize>();
            // At once, rather than as they come: these grow by copies.
            let room = |held: usize, of| ahead(held, sum(of), len, expected);
            let numbers = room(column.numbers.len(), |other| other.numbers.len());
            column.numbers.reserve(numbers);
            let values = room(column.values.len(), |other| other.values.len());
            column.values.reserve(values);
            let texts = room(column.texts.len(), |other| other.texts.len());
            column.texts.reserve(texts);
            column.shared.reserve(sum(|other| other.shared.len()));
            for other in taken {
                column.append(other);
            }
        });
        Ok(())
    }
}

/// A column, and those that [`Records::join`] adds to it.
pub type Joined<'a> = (&'a mut Column, Vec<Column>);

/// The room to make in a table of `held` entries where `added` come with the
/// last of `len` records, when `expected` are to come in all: a little more
/// than what these need in proportion, and at most eight times as much as
/// there is: the first texts may be the longest by far.
fn ahead(held: usize, added: usize, len: usize, expected: usize) -> usize {
    // Nothing to go by without a record: an invalid one may come first.
    if len == 0 || expected <= len {
        return added;
    }
    let all = held + added;
    let share = (all as u64).saturating_mul(expected as u64) / len as u64;
    let most = all.saturating_mul(8);
    let room =
        usize::try_from(share.saturating_add(share / 32)).map_or(most, |room| room.min(most));
    added.max(room - held)
}

/// Puts `value` at `number` in a table by number that is filled only where
/// needed.
fn put<T: Clone>(table: &mut Vec<T>, number: usize, none: T, value: T) {
    table.resize(number, none);
    table.push(value);
}

impl Column {
    /// Forgets what only serves to add records, once the last one is there, and
    /// returns what of it takes long to free.
    pub fn finish(&mut self) -> Vec<Vec<Arc<PreparedField>>> {
        self.shared = HashMap::default();
        std::mem::take(&mut self.held)
    }

    fn push(&mut self, field: &Arc<PreparedField>) {
        let number = match field.state {
            FieldState::Absent => ABSENT,
            FieldState::Null => NULL,
            FieldState::Text(_) | FieldState::Exact(_) if Arc::strong_count(field) > 1 => {
                let address = Arc::as_ptr(field) as usize;
                if let Some(&number) = self.shared.get(&address) {
                    number
                } else {
                    let number = self.keep(field);
                    self.shared.insert(address, number);
                    if self.held.is_empty() {
                        self.held.push(Vec::new());
                    }
                    self.held[0].push(Arc::clone(field));
                    number
                }
            }
            FieldState::Text(_) | FieldState::Exact(_) => self.keep(field),
        };
        self.numbers.push(number);
    }

    /// Adds the value of `field`, and gives its number.
    #[allow(clippy::cast_possible_truncation)] // Split on purpose, or few.
    fn keep(&mut self, field: &PreparedField) -> u32 {
        let number = self.values.len();
        let view = FieldView::from(field);
        let (kind, start, len) = match view.state {
            StateView::Exact(ValueView::Other(value)) => {
                self.others.push(value.clone());
                (Kind::Other, self.others.len() - 1, 0)
            }
            StateView::Text(text) | StateView::Exact(ValueView::Str(text)) => {
                self.texts.push_str(text);
                let exact = matches!(view.state, StateView::Exact(_));
                let kind = if exact { Kind::ExactText } else { Kind::Text };
                (kind, self.texts.len() - text.len(), text.len())
            }
            // Never: these have no number of their own.
            StateView::Absent | StateView::Null => (Kind::Text, 0, 0),
        };
        if field.stages != Stages::default() {
            put(&mut self.stages, number, Stages::default(), field.stages);
        }
        if let Some(trigrams) = &field.trigrams {
            put(&mut self.trigrams, number, None, Some(trigrams.clone()));
        }
        self.values.push(Kept {
            word_bits: field.word_bits,
            start: start as u32,
            start_high: (start as u64 >> 32) as u16,
            kind,
            transforms: field.transforms,
            // A text is far below 4 GiB: the limits of a schema see to it.
            len: len as u32,
            acronyms: field.acronyms,
        });
        number as u32
    }

    #[allow(clippy::cast_possible_truncation)] // As above.
    fn append(&mut self, other: Self) {
        let (values, texts, others) = (self.values.len(), self.texts.len(), self.others.len());
        // The values that both hold keep the number they have here.
        let mut known: Vec<(u32, u32)> = Vec::new();
        for (&address, &number) in &other.shared {
            match self.shared.entry(address) {
                Entry::Occupied(here) => known.push((number, *here.get())),
                Entry::Vacant(free) => {
                    free.insert(number + values as u32);
                }
            }
        }
        if !known.is_empty() {
            self.append_new(other, known);
            return;
        }
        self.held.extend(other.held);
        let numbers = other.numbers.iter().map(|&number| match number {
            ABSENT | NULL => number,
            _ => number + values as u32,
        });
        self.numbers.extend(numbers);
        self.values.extend(other.values.into_iter().map(|value| {
            let first = if value.kind == Kind::Other {
                others
            } else {
                texts
            };
            value.at(first + value.start())
        }));
        self.texts.push_str(&other.texts);
        self.others.extend(other.others);
        if !other.stages.is_empty() {
            self.stages.resize(values, Stages::default());
            self.stages.extend(other.stages);
        }
        if !other.trigrams.is_empty() {
            self.trigrams.resize(values, None);
            self.trigrams.extend(other.trigrams);
        }
    }

    /// [`Self::append`] without the values of `known`, each with its number
    /// here, and with those of the others in `shared` made right.
    #[allow(clippy::cast_possible_truncation)] // As above.
    fn append_new(&mut self, other: Self, mut known: Vec<(u32, u32)>) {
        known.sort_unstable();
        let mut known = known.into_iter().peekable();
        let mut numbers = Vec::with_capacity(other.values.len());
        for (number, value) in other.values.iter().enumerate() {
            if let Some((_, here)) = known.next_if(|&(there, _)| there as usize == number) {
                numbers.push(here);
                continue;
            }
            let own = self.values.len();
            let start = if value.kind == Kind::Other {
                self.others.push(other.others[value.start()].clone());
                self.others.len() - 1
            } else {
                self.texts.push_str(other.text(value));
                self.texts.len() - value.len as usize
            };
            self.values.push(value.at(start));
            if let Some(&stages) = other.stages.get(number)
                && stages != Stages::default()
            {
                put(&mut self.stages, own, Stages::default(), stages);
            }
            if let Some(Some(trigrams)) = other.trigrams.get(number) {
                put(&mut self.trigrams, own, None, Some(trigrams.clone()));
            }
            numbers.push(own as u32);
        }
        for (address, number) in other.shared {
            self.shared.insert(address, numbers[number as usize]);
        }
        self.held.extend(other.held);
        self.numbers
            .extend(other.numbers.iter().map(|&number| match number {
                ABSENT | NULL => number,
                _ => numbers[number as usize],
            }));
    }

    fn text(&self, value: &Kept) -> &str {
        &self.texts[value.start()..value.start() + value.len as usize]
    }

    #[inline]
    fn state(&self, value: &Kept) -> StateView<'_> {
        match value.kind {
            Kind::Text => StateView::Text(self.text(value)),
            Kind::ExactText => StateView::Exact(ValueView::Str(self.text(value))),
            Kind::Other => StateView::Exact(ValueView::Other(&self.others[value.start()])),
        }
    }

    #[inline]
    fn field(&self, position: usize) -> FieldView<'_> {
        let number = match self.numbers[position] {
            ABSENT => return FieldView::missing(StateView::Absent),
            NULL => return FieldView::missing(StateView::Null),
            number => number as usize,
        };
        let value = &self.values[number];
        FieldView {
            state: self.state(value),
            transforms: value.transforms,
            stages: self.stages.get(number),
            trigrams: self.trigrams.get(number).and_then(Option::as_ref),
            acronyms: value.acronyms,
            word_bits: value.word_bits,
        }
    }
}

impl Kept {
    /// The same value, that starts at `start`.
    #[allow(clippy::cast_possible_truncation)] // Split on purpose.
    fn at(self, start: usize) -> Self {
        Self {
            start: start as u32,
            start_high: (start as u64 >> 32) as u16,
            ..self
        }
    }

    fn start(&self) -> usize {
        // On 32 bits, no buffer is longer than the low half.
        #[allow(clippy::cast_possible_truncation)]
        let start = (u64::from(self.start_high) << 32 | u64::from(self.start)) as usize;
        start
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        Exact, ExactNormalizer, FieldPath, Map, RepeatedTexts, Text, Value, compare,
        exact_fingerprint, exact_match, partition_fingerprint, prepare_repeated,
    };

    fn schema() -> Schema {
        let path = |name| FieldPath::parse(name).unwrap();
        let host = Exact {
            normalizer: ExactNormalizer::Hostname,
            ..Exact::default()
        };
        Schema::builder()
            .id_field(path("id"))
            .partition_by(path("tenant"))
            .text(path("name"), Text::default())
            .exact(path("code"), Exact::default())
            .exact(path("host"), host)
            .build()
            .unwrap()
    }

    /// Texts of every kind: changed by each step or by none, long enough to
    /// keep trigrams, blank, missing, and values that are no text.
    fn rows() -> Vec<Value> {
        let long = "a description of more than sixty-four characters, by trigrams alone";
        let names = [
            Some("Acme"),
            Some("acme"),
            Some("E\u{301}cole"),
            Some(long),
            Some("  "),
            None,
            Some("National Institute for Occupational Safety"),
            Some("NIOSH"),
        ];
        let codes = [
            Value::Int(3),
            Value::Str("x".into()),
            Value::Null,
            Value::Str("e\u{301}".into()),
            Value::List(vec![Value::Int(1), Value::Str("b".into())]),
            Value::Map(
                Map::new(vec![("b".into(), Value::Int(1)), ("a".into(), Value::Null)]).unwrap(),
            ),
        ];
        let hosts = [Some("Example.org."), Some("example.org"), None];
        let text = |text: Option<&str>| text.map_or(Value::Null, |text| Value::Str(text.into()));
        (0..600usize)
            .map(|row| {
                let mut entries = vec![
                    ("id".into(), Value::Int(i64::try_from(row).unwrap())),
                    ("tenant".into(), Value::Str(["a", "b"][row / 7 % 2].into())),
                    ("code".into(), codes[row % codes.len()].clone()),
                    ("host".into(), text(hosts[row / 5 % hosts.len()])),
                ];
                if row % 11 != 0 {
                    entries.push(("name".into(), text(names[row / 3 % names.len()])));
                }
                Value::Map(Map::new(entries).unwrap())
            })
            .collect()
    }

    fn prepared(schema: &Schema) -> Vec<PreparedRecord> {
        let repeated = RepeatedTexts::new(schema);
        let rows = rows();
        let rows = rows
            .iter()
            .map(|row| prepare_repeated(schema, row, &repeated));
        rows.collect::<Result<_>>().unwrap()
    }

    fn filled(schema: &Schema, records: &[PreparedRecord]) -> Records {
        let mut kept = Records::new(schema);
        for record in records {
            kept.push(record.clone()).unwrap();
        }
        kept
    }

    fn joined(kept: &mut Records, parts: Vec<Records>, expected: usize) {
        let each = |columns: Vec<Joined<'_>>, add: &(dyn Fn(Joined<'_>) + Sync)| {
            columns.into_iter().for_each(add);
        };
        kept.join(parts, expected, each).unwrap();
    }

    fn assert_same(schema: &Schema, rows: &[PreparedRecord], kept: &Records) {
        assert_eq!(rows.len(), kept.len());
        for (position, row) in rows.iter().enumerate() {
            let (row, kept) = (RecordView::from(row), kept.get(position));
            assert_eq!(rows[position], kept.to_record());
            assert_eq!((row.id(), row.partition()), (kept.id(), kept.partition()));
            for (a, b) in row.fields().zip(kept.fields()) {
                let stages = |view: FieldView<'_>| view.stages.copied().unwrap_or_default();
                assert_eq!(stages(a), stages(b));
                assert_eq!(
                    FieldView { stages: None, ..a },
                    FieldView { stages: None, ..b }
                );
                assert_eq!(a.value_key(), b.value_key());
            }
            assert_eq!(partition_fingerprint(row), partition_fingerprint(kept));
            assert_eq!(
                exact_fingerprint(schema, row).unwrap(),
                exact_fingerprint(schema, kept).unwrap()
            );
        }
    }

    #[test]
    fn records_in_columns_are_those_given() {
        let schema = schema();
        let rows = prepared(&schema);
        let mut kept = filled(&schema, &rows);
        assert_same(&schema, &rows, &kept);
        kept.columns_mut()
            .iter_mut()
            .for_each(|column| drop(column.finish()));
        assert_same(&schema, &rows, &kept);
        // A value that comes back is kept once.
        let counts = kept.columns.iter().map(|column| column.values.len());
        // Of the codes, two are texts: the 300 others are never shared.
        assert_eq!(counts.collect::<Vec<_>>(), [7, 302, 2]);
        for (a, left) in rows.iter().enumerate().step_by(7) {
            for (b, right) in rows.iter().enumerate().step_by(13) {
                let views = (kept.get(a), kept.get(b));
                assert_eq!(
                    compare(&schema, left, right).unwrap(),
                    compare(&schema, views.0, views.1).unwrap()
                );
                assert_eq!(
                    exact_match(&schema, left, right).unwrap(),
                    exact_match(&schema, left, views.1).unwrap()
                );
            }
        }
    }

    #[test]
    fn exact_texts_in_columns_compare_as_alone() {
        let path = |name| FieldPath::parse(name).unwrap();
        let reject = Exact {
            conflict: crate::Conflict::Reject,
            ..Exact::default()
        };
        let schema = Schema::builder()
            .exact(path("a"), Exact::default())
            .exact(path("b"), reject)
            .build()
            .unwrap();
        // The same length or not, the same text shared or not, and none.
        let texts = ["ab", "ac", "abc", "é", "", " "].map(|text| Value::Str(text.into()));
        let mut values: Vec<_> = texts
            .into_iter()
            .chain([Value::Int(2), Value::Null])
            .collect();
        values.extend(values.clone());
        let rows: Vec<PreparedRecord> = (0..values.len() * 3)
            .map(|row| {
                let value = |row: usize| values[row % values.len()].clone();
                let entries = vec![("a".into(), value(row)), ("b".into(), value(row / 3))];
                crate::prepare(&schema, &Value::Map(Map::new(entries).unwrap())).unwrap()
            })
            .collect();
        let kept = filled(&schema, &rows);
        for (a, left) in rows.iter().enumerate() {
            for (b, right) in rows.iter().enumerate() {
                let (x, y) = (kept.get(a), kept.get(b));
                let expected = compare(&schema, left, right).unwrap();
                assert_eq!(compare(&schema, x, y).unwrap(), expected);
                for (index, field) in schema.fields().iter().enumerate() {
                    let alone = crate::field_similarity(
                        field,
                        &RecordView::from(left).field(index),
                        &RecordView::from(right).field(index),
                    );
                    assert_eq!(crate::similarity_at(field, index, x, y), alone);
                }
            }
        }
    }

    #[test]
    fn columns_are_joined_and_added_to() {
        let schema = schema();
        let rows = prepared(&schema);
        // The first part has no value of some kinds, so no table of them.
        for cut in [0, 1, 12, 300, 600] {
            let mut kept = filled(&schema, &rows[..cut]);
            joined(&mut kept, vec![filled(&schema, &rows[cut..])], 0);
            assert_same(&schema, &rows, &kept);
        }
        // In small parts, a value that comes back is still kept once.
        for size in [1, 7, 64] {
            let mut kept = Records::new(&schema);
            for window in rows.chunks(200) {
                let parts = window.chunks(size).map(|part| filled(&schema, part));
                joined(&mut kept, parts.collect(), rows.len());
            }
            assert_same(&schema, &rows, &kept);
            let counts = kept.columns.iter().map(|column| column.values.len());
            // Of the codes, two are texts: the 300 others are never shared.
            assert_eq!(counts.collect::<Vec<_>>(), [7, 302, 2]);
        }
    }

    #[test]
    fn room_is_made_in_proportion() {
        assert_eq!(ahead(0, 0, 0, 100), 0);
        assert_eq!(ahead(10, 5, 15, 0), 5);
        assert_eq!(ahead(10, 5, 15, 15), 5);
        assert_eq!(ahead(0, 64, 64, 256), 264);
        assert_eq!(ahead(300, 20, 640, 641), 30);
        assert_eq!(ahead(0, 1 << 20, 1, 1 << 40), 8 << 20);
        let schema = schema();
        let mut kept = Records::new(&schema);
        joined(&mut kept, Vec::new(), 100);
        joined(
            &mut kept,
            vec![Records::new(&schema), Records::new(&schema)],
            100,
        );
        assert!(kept.is_empty());
    }

    #[test]
    fn a_record_of_another_schema_is_refused() {
        let other = Schema::builder()
            .text(FieldPath::parse("name").unwrap(), Text::default())
            .build()
            .unwrap();
        let mut kept = Records::new(&other);
        assert!(kept.push(prepared(&schema()).remove(0)).is_err());
        let parts = vec![Records::new(&other), Records::new(&schema())];
        assert!(kept.join(parts, 0, |_, _| ()).is_err());
        assert!(kept.is_empty());
    }
}
