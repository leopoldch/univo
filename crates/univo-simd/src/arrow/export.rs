//! Giving rows to other libraries through the Arrow C stream interface.
//!
//! What is exported is plain Rust data, moved into the structures of the
//! interface and freed by their release callbacks: a consumer may read and
//! release it from any thread, without the interpreter.

use std::any::Any;
use std::ffi::{CString, c_char, c_int, c_void};
use std::ops::Range;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::ptr;

use pyo3::prelude::*;
use pyo3::types::PyCapsule;

use super::{Kind, RawArray, RawSchema, RawStream, Type};

/// Rows of a batch, unless it is the last.
const BATCH: usize = 1 << 16;

/// `ARROW_FLAG_NULLABLE`.
const NULLABLE: i64 = 2;

/// `EIO`, what a callback returns when a batch could not be made.
const FAILED: c_int = 5;

/// The values of a column, of one type. Every constructor gives buffers as
/// long as the format requires, which the consumer trusts.
#[derive(Debug)]
pub struct Values {
    len: usize,
    nulls: usize,
    kind: Kind,
    buffers: Vec<Buffer>,
    children: Vec<Values>,
}

#[derive(Debug)]
enum Buffer {
    /// Every row has a value.
    AllValid,
    Bytes(Vec<u8>),
    Integers(Vec<i64>),
    Floats(Vec<f64>),
}

impl Buffer {
    fn pointer(&self) -> *const c_void {
        match self {
            Self::AllValid => ptr::null(),
            Self::Bytes(values) => values.as_ptr().cast(),
            Self::Integers(values) => values.as_ptr().cast(),
            Self::Floats(values) => values.as_ptr().cast(),
        }
    }
}

/// `value` as the format writes lengths and offsets.
fn signed(value: usize) -> i64 {
    i64::try_from(value).expect("a length in memory is below 2^63")
}

impl Values {
    pub fn integers(values: Vec<i64>) -> Self {
        Self {
            len: values.len(),
            nulls: 0,
            kind: Kind::Int(8),
            buffers: vec![Buffer::AllValid, Buffer::Integers(values)],
            children: Vec::new(),
        }
    }

    /// Numbers, `None` where there is no value.
    pub fn floats(values: impl IntoIterator<Item = Option<f64>>) -> Self {
        let mut numbers = Vec::new();
        let (mut validity, mut nulls) = (Vec::new(), 0);
        for (row, value) in values.into_iter().enumerate() {
            if row % 8 == 0 {
                validity.push(0u8);
            }
            validity[row / 8] |= u8::from(value.is_some()) << (row % 8);
            nulls += usize::from(value.is_none());
            numbers.push(value.unwrap_or(0.0));
        }
        let validity = match nulls {
            0 => Buffer::AllValid,
            _ => Buffer::Bytes(validity),
        };
        Self {
            len: numbers.len(),
            nulls,
            kind: Kind::Float(8),
            buffers: vec![validity, Buffer::Floats(numbers)],
            children: Vec::new(),
        }
    }

    pub fn texts(texts: Texts) -> Self {
        Self {
            len: texts.ends.len() - 1,
            nulls: 0,
            kind: Kind::Text(8),
            buffers: vec![
                Buffer::AllValid,
                Buffer::Integers(texts.ends),
                Buffer::Bytes(texts.bytes),
            ],
            children: Vec::new(),
        }
    }

    /// Lists of consecutive `items`, by the length of each.
    ///
    /// # Panics
    ///
    /// Panics if the lengths do not add up to the number of items.
    pub fn lists(lengths: impl IntoIterator<Item = usize>, items: Self) -> Self {
        let (mut offsets, mut end) = (vec![0], 0usize);
        for length in lengths {
            end = end.checked_add(length).expect("more items than memory");
            offsets.push(signed(end));
        }
        assert_eq!(end, items.len, "lists of other items");
        Self {
            len: offsets.len() - 1,
            nulls: 0,
            kind: Kind::List(8, Box::new(items.kind.clone())),
            buffers: vec![Buffer::AllValid, Buffer::Integers(offsets)],
            children: vec![items],
        }
    }

    /// Rows of named columns.
    ///
    /// # Panics
    ///
    /// Panics if a column does not have `len` rows.
    pub fn columns<N: Into<String>>(
        len: usize,
        columns: impl IntoIterator<Item = (N, Self)>,
    ) -> Self {
        let (mut fields, mut children) = (Vec::new(), Vec::new());
        for (name, values) in columns {
            assert_eq!(values.len, len, "columns of different lengths");
            fields.push((name.into(), Type(values.kind.clone())));
            children.push(values);
        }
        Self {
            len,
            nulls: 0,
            kind: Kind::Struct(fields),
            buffers: vec![Buffer::AllValid],
            children,
        }
    }

    fn into_raw(self) -> RawArray {
        let children = self.children.into_iter().map(Self::into_raw);
        let mut owned = Box::new(Owned {
            pointers: self.buffers.iter().map(Buffer::pointer).collect(),
            children: children
                .map(|child| Box::into_raw(Box::new(child)))
                .collect(),
            data: self.buffers,
        });
        RawArray {
            length: signed(self.len),
            null_count: signed(self.nulls),
            offset: 0,
            n_buffers: signed(owned.pointers.len()),
            n_children: signed(owned.children.len()),
            buffers: owned.pointers.as_mut_ptr(),
            children: owned.children.as_mut_ptr(),
            dictionary: ptr::null_mut(),
            release: Some(release_array),
            private_data: Box::into_raw(owned).cast(),
        }
    }
}

/// Texts one after the other.
#[derive(Debug)]
pub struct Texts {
    ends: Vec<i64>,
    bytes: Vec<u8>,
}

impl Default for Texts {
    fn default() -> Self {
        Self {
            ends: vec![0],
            bytes: Vec::new(),
        }
    }
}

impl Texts {
    /// Adds the text made of `parts`.
    pub fn push(&mut self, parts: &[&str]) {
        for part in parts {
            self.bytes.extend_from_slice(part.as_bytes());
        }
        self.ends.push(signed(self.bytes.len()));
    }
}

/// What a raw structure points to. `children` come from `Box::into_raw` and
/// are freed here: a consumer that takes one leaves a released structure.
struct Owned<D, T> {
    #[allow(dead_code)] // Read through `pointers`, by the consumer.
    data: D,
    pointers: Vec<*const c_void>,
    children: Vec<*mut T>,
}

type OwnedArray = Owned<Vec<Buffer>, RawArray>;
/// The format and the name.
type OwnedSchema = Owned<[CString; 2], RawSchema>;

impl<D, T> Drop for Owned<D, T> {
    fn drop(&mut self) {
        for &child in &self.children {
            // SAFETY: made by `Box::into_raw` and freed only here, once. The
            // consumer may have replaced the structure, never freed it.
            #[allow(unsafe_code)]
            drop(unsafe { Box::from_raw(child) });
        }
    }
}

/// # Safety
///
/// `array` is a structure made by [`Values::into_raw`] and not released.
#[allow(unsafe_code)]
unsafe extern "C" fn release_array(array: *mut RawArray) {
    // SAFETY: not released, so `private_data` is the box `into_raw` left,
    // taken once: the structure is then marked released.
    unsafe {
        drop(Box::from_raw((*array).private_data.cast::<OwnedArray>()));
        (*array).release = None;
    }
}

/// # Safety
///
/// `schema` is a structure made by [`raw_schema`] and not released.
#[allow(unsafe_code)]
unsafe extern "C" fn release_schema(schema: *mut RawSchema) {
    // SAFETY: as in `release_array`, for the box of `raw_schema`.
    unsafe {
        drop(Box::from_raw((*schema).private_data.cast::<OwnedSchema>()));
        (*schema).release = None;
    }
}

/// The schema of a type [`Values`] can have. A name holding a NUL, which C
/// cannot represent, stops at it.
fn raw_schema(name: &str, kind: &Kind) -> RawSchema {
    let (format, nested): (_, Vec<(&str, &Kind)>) = match kind {
        Kind::Int(_) => (c"l", Vec::new()),
        Kind::Float(_) => (c"g", Vec::new()),
        Kind::Text(_) => (c"U", Vec::new()),
        Kind::List(_, items) => (c"+L", vec![("item", items)]),
        Kind::Struct(fields) => {
            let fields = fields.iter().map(|(name, kind)| (name.as_str(), &kind.0));
            (c"+s", fields.collect())
        }
        _ => unreachable!("no constructor of `Values` gives this type"),
    };
    let name = name.split('\0').next().unwrap_or_default();
    let name = CString::new(name).expect("cut at the first NUL");
    let children = nested
        .into_iter()
        .map(|(name, kind)| raw_schema(name, kind));
    let mut owned = Box::new(Owned {
        data: [format.to_owned(), name],
        pointers: Vec::new(),
        children: children
            .map(|child| Box::into_raw(Box::new(child)))
            .collect::<Vec<_>>(),
    });
    RawSchema {
        format: owned.data[0].as_ptr(),
        name: owned.data[1].as_ptr(),
        metadata: ptr::null(),
        flags: NULLABLE,
        n_children: signed(owned.children.len()),
        children: owned.children.as_mut_ptr(),
        dictionary: ptr::null_mut(),
        release: Some(release_schema),
        private_data: Box::into_raw(owned).cast(),
    }
}

/// The rows left to export.
struct Rows {
    left: Range<usize>,
    kind: Kind,
    batch: Box<dyn Fn(Range<usize>) -> Values + Send>,
}

impl Rows {
    fn next(&mut self) -> RawArray {
        if self.left.is_empty() {
            return RawArray::released();
        }
        let end = self.left.end.min(self.left.start + BATCH);
        let values = (self.batch)(self.left.start..end);
        assert_eq!(values.kind, self.kind, "batches of different types");
        self.left.start = end;
        values.into_raw()
    }
}

/// Runs `make` and writes what it gives to `out`: a panic becomes an error
/// code, since it must not cross into the consumer.
///
/// # Safety
///
/// `out` is valid for a write; what it holds is not read.
#[allow(unsafe_code)]
unsafe fn fill<T>(out: *mut T, make: impl FnOnce() -> T) -> c_int {
    match catch_unwind(AssertUnwindSafe(make)) {
        Ok(value) => {
            // SAFETY: promised by the caller.
            unsafe { out.write(value) };
            0
        }
        Err(panic) => {
            // The message may itself panic when it is dropped.
            std::mem::forget::<Box<dyn Any + Send>>(panic);
            FAILED
        }
    }
}

/// # Safety
///
/// `stream` was made by [`stream`] and is not released, and `out` is valid
/// for a write.
#[allow(unsafe_code)]
unsafe extern "C" fn get_schema(stream: *mut RawStream, out: *mut RawSchema) -> c_int {
    // SAFETY: not released, so `private_data` is the `Rows` of `stream`; the
    // interface forbids two calls at once.
    let rows = unsafe { &*(*stream).private_data.cast::<Rows>() };
    // SAFETY: promised by the caller.
    unsafe { fill(out, || raw_schema("", &rows.kind)) }
}

/// # Safety
///
/// As [`get_schema`].
#[allow(unsafe_code)]
unsafe extern "C" fn get_next(stream: *mut RawStream, out: *mut RawArray) -> c_int {
    // SAFETY: as in `get_schema`, and nothing else refers to the rows.
    let rows = unsafe { &mut *(*stream).private_data.cast::<Rows>() };
    // SAFETY: promised by the caller.
    unsafe { fill(out, || rows.next()) }
}

/// The only failure there is.
#[allow(unsafe_code)]
unsafe extern "C" fn get_last_error(_: *mut RawStream) -> *const c_char {
    c"Univo could not make a batch: this is a bug, please report it".as_ptr()
}

/// # Safety
///
/// `stream` was made by [`stream`] and is not released.
#[allow(unsafe_code)]
unsafe extern "C" fn release_stream(stream: *mut RawStream) {
    // SAFETY: as in `release_array`, for the box of `stream`.
    unsafe {
        drop(Box::from_raw((*stream).private_data.cast::<Rows>()));
        (*stream).release = None;
    }
}

fn stream(rows: usize, batch: Box<dyn Fn(Range<usize>) -> Values + Send>) -> RawStream {
    let kind = batch(0..0).kind;
    let rows = Rows {
        left: 0..rows,
        kind,
        batch,
    };
    RawStream {
        get_schema: Some(get_schema),
        get_next: Some(get_next),
        get_last_error: Some(get_last_error),
        release: Some(release_stream),
        private_data: Box::into_raw(Box::new(rows)).cast(),
    }
}

/// A stream a capsule can own.
#[repr(transparent)]
struct Exported(RawStream);

// SAFETY: the stream was made by `stream`, whose rows are `Send`.
#[allow(unsafe_code)]
unsafe impl Send for Exported {}

/// The capsule `__arrow_c_stream__` returns: a table of `rows` rows, which
/// `batch` makes range by range when the consumer asks for them. It gives
/// [`Values::columns`] of the same names and types for any range, the empty
/// one included.
///
/// # Errors
///
/// Fails if Python cannot make the capsule.
pub fn export(
    py: Python<'_>,
    rows: usize,
    batch: impl Fn(Range<usize>) -> Values + Send + 'static,
) -> PyResult<Bound<'_, PyCapsule>> {
    let exported = Exported(stream(rows, Box::new(batch)));
    // The capsule points to the stream. Dropping it releases what no consumer
    // took: one that did has left a released structure.
    PyCapsule::new_with_value_and_destructor(py, exported, c"arrow_array_stream", |stream, _| {
        drop(stream);
    })
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::super::{Batch, Cell, Stream};
    use super::*;

    fn read(raw: RawStream) -> Stream {
        Stream { raw, kind: None }
    }

    fn half(row: usize) -> f64 {
        f64::from(u32::try_from(row).unwrap()) / 2.0
    }

    fn sample(range: Range<usize>) -> Values {
        let mut names = Texts::default();
        let mut words = Texts::default();
        for row in range.clone() {
            names.push(&["é", &row.to_string()]);
            for word in 0..row % 3 {
                words.push(&[&word.to_string()]);
            }
        }
        let float = |row: usize| (!row.is_multiple_of(5)).then(|| half(row));
        let nested = Values::floats(range.clone().map(float));
        Values::columns(
            range.len(),
            [
                (
                    "id",
                    Values::integers(range.clone().map(|row| signed(row) - 7).collect()),
                ),
                ("name", Values::texts(names)),
                ("by.field", Values::columns(range.len(), [("x", nested)])),
                (
                    "words",
                    Values::lists(range.clone().map(|row| row % 3), Values::texts(words)),
                ),
            ],
        )
    }

    fn check(batch: &Batch, first: usize) {
        let rows = batch.rows().unwrap();
        for at in 0..rows.len() {
            let row = first + at;
            let Cell::Struct(fields, at) = rows.get(at) else {
                panic!("not a row");
            };
            assert!(matches!(fields[0].1.get(at), Cell::Int(id) if id == signed(row) - 7));
            let name = format!("é{row}");
            assert!(matches!(fields[1].1.get(at), Cell::Text(text) if text == name.as_bytes()));
            let Cell::Struct(nested, _) = fields[2].1.get(at) else {
                panic!("not a struct");
            };
            match nested[0].1.get(at) {
                Cell::Null => assert_eq!(row % 5, 0),
                Cell::Float(value) => assert!((value - half(row)).abs() < 1e-9),
                other => panic!("{other:?}"),
            }
            let Cell::List(items, range) = fields[3].1.get(at) else {
                panic!("not a list");
            };
            assert_eq!(range.len(), row % 3);
            for (word, item) in range.enumerate() {
                let word = word.to_string();
                assert!(matches!(items.get(item), Cell::Text(text) if text == word.as_bytes()));
            }
        }
    }

    #[test]
    fn a_stream_gives_every_row_once() {
        for rows in [0, 1, 9, BATCH, BATCH + 1] {
            let mut stream = read(stream(rows, Box::new(sample)));
            let kind = stream.rows_type().unwrap();
            let names: Vec<_> = kind.fields().unwrap().iter().map(|(n, _)| n).collect();
            assert_eq!(names, ["id", "name", "by.field", "words"]);
            let mut first = 0;
            while let Some(batch) = stream.next_batch().unwrap() {
                check(&batch, first);
                first += batch.rows().unwrap().len();
            }
            assert_eq!(first, rows);
            assert!(stream.next_batch().unwrap().is_none());
        }
    }

    #[test]
    fn everything_is_freed_whatever_the_consumer_takes() {
        let data = Arc::new(());
        let make = |held: Arc<()>| {
            stream(
                BATCH + 9,
                Box::new(move |range| {
                    let _ = &held;
                    sample(range)
                }),
            )
        };
        drop(make(Arc::clone(&data)));
        assert_eq!(Arc::strong_count(&data), 1);
        let mut stream = read(make(Arc::clone(&data)));
        let batch = stream.next_batch().unwrap().unwrap();
        drop(stream);
        assert_eq!(Arc::strong_count(&data), 1);
        // A batch outlives its stream, and its columns their batch.
        let moved = std::thread::spawn(move || {
            check(&batch, 0);
            batch
        });
        let batch = moved.join().unwrap();
        #[allow(unsafe_code)]
        // SAFETY: a table of four columns, the first of which is taken as the
        // interface describes: a released structure stays in its place.
        let column = unsafe { ptr::replace(*batch.raw.children, RawArray::released()) };
        drop(batch);
        assert_eq!(column.length, 65_536);
        #[allow(unsafe_code)]
        // SAFETY: the second buffer of a column of integers of that length.
        let last = unsafe { *(*column.buffers.add(1)).cast::<i64>().add(65_535) };
        assert_eq!(last, 65_528);
    }

    #[test]
    fn a_batch_that_cannot_be_made_is_an_error() {
        let batch = |range: Range<usize>| {
            assert!(range.is_empty(), "no rows here");
            sample(range)
        };
        let mut stream = read(stream(3, Box::new(batch)));
        assert!(stream.next_batch().unwrap_err().0.contains("a bug"));
        let other = |range: Range<usize>| match range.len() {
            0 => sample(range),
            len => Values::columns(len, [("id", Values::integers(vec![1; len]))]),
        };
        let mut stream = read(super::stream(3, Box::new(other)));
        assert!(stream.next_batch().is_err());
    }

    #[test]
    fn names_stop_at_a_nul() {
        let batch = |range: Range<usize>| Values::columns(range.len(), [("a\0b", sample(range))]);
        let mut stream = read(stream(1, Box::new(batch)));
        assert_eq!(stream.rows_type().unwrap().fields().unwrap()[0].0, "a");
    }
}
