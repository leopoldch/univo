//! Reading tables of other libraries through the Arrow C stream interface:
//! pandas, Polars, `PyArrow` and `DuckDB` all export it, without a copy and
//! without Univo depending on any of them. [`export`] gives them tables.
//!
//! The structures come from
//! <https://arrow.apache.org/docs/format/CStreamInterface.html>. What only
//! the producer can guarantee is trusted, as every consumer must: that the
//! pointers are valid and the buffers as long as the format says. Everything
//! read from the buffers is checked: offsets, lengths, indexes and UTF-8.

use std::ffi::{CStr, c_char, c_int, c_void};
use std::ops::Range;
use std::ptr;
use std::sync::Arc;

use pyo3::prelude::*;
use pyo3::types::{PyCapsule, PyCapsuleMethods};

mod export;

pub use export::{Texts, Values, export};

/// Nesting read, above which a type is [`Kind::Other`]: views are built and
/// dropped by recursion.
const MAX_DEPTH: usize = 64;

#[repr(C)]
struct RawSchema {
    format: *const c_char,
    name: *const c_char,
    metadata: *const c_char,
    flags: i64,
    n_children: i64,
    children: *mut *mut RawSchema,
    dictionary: *mut RawSchema,
    release: Option<unsafe extern "C" fn(*mut RawSchema)>,
    private_data: *mut c_void,
}

#[repr(C)]
struct RawArray {
    length: i64,
    null_count: i64,
    offset: i64,
    n_buffers: i64,
    n_children: i64,
    buffers: *mut *const c_void,
    children: *mut *mut RawArray,
    dictionary: *mut RawArray,
    release: Option<unsafe extern "C" fn(*mut RawArray)>,
    private_data: *mut c_void,
}

#[repr(C)]
struct RawStream {
    get_schema: Option<unsafe extern "C" fn(*mut RawStream, *mut RawSchema) -> c_int>,
    get_next: Option<unsafe extern "C" fn(*mut RawStream, *mut RawArray) -> c_int>,
    get_last_error: Option<unsafe extern "C" fn(*mut RawStream) -> *const c_char>,
    release: Option<unsafe extern "C" fn(*mut RawStream)>,
    private_data: *mut c_void,
}

/// Declares the released state of a structure, and its release on drop.
macro_rules! released_on_drop {
    ($name:ident { $($field:ident: $empty:expr),+ $(,)? }) => {
        impl $name {
            /// A structure that holds nothing, for a producer to fill.
            fn released() -> Self {
                Self { $($field: $empty,)+ release: None, private_data: ptr::null_mut() }
            }
        }

        impl Drop for $name {
            fn drop(&mut self) {
                if let Some(release) = self.release {
                    // SAFETY: the structure is not released, since its
                    // callback is set, and is never used again.
                    #[allow(unsafe_code)]
                    unsafe {
                        release(self);
                    }
                }
            }
        }
    };
}

released_on_drop!(RawSchema {
    format: ptr::null(),
    name: ptr::null(),
    metadata: ptr::null(),
    flags: 0,
    n_children: 0,
    children: ptr::null_mut(),
    dictionary: ptr::null_mut(),
});
released_on_drop!(RawArray {
    length: 0,
    null_count: 0,
    offset: 0,
    n_buffers: 0,
    n_children: 0,
    buffers: ptr::null_mut(),
    children: ptr::null_mut(),
    dictionary: ptr::null_mut(),
});
released_on_drop!(RawStream {
    get_schema: None,
    get_next: None,
    get_last_error: None,
});

/// Why a stream could not be read, in the producer's words if it gave any.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamError(pub String);

impl StreamError {
    fn malformed(what: &str) -> Self {
        Self(format!("malformed Arrow data: {what}"))
    }
}

type Result<T> = std::result::Result<T, StreamError>;

/// The type of a column.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Type(Kind);

impl Type {
    /// The names and types of the fields of a struct, such as the columns of
    /// a table.
    pub fn fields(&self) -> Option<&[(String, Type)]> {
        match &self.0 {
            Kind::Struct(fields) => Some(fields),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Kind {
    Null,
    Bool,
    /// Numbers of this many bytes.
    Int(usize),
    Uint(usize),
    Float(usize),
    /// Text with offsets of this many bytes.
    Text(usize),
    TextView,
    List(usize, Box<Kind>),
    Struct(Vec<(String, Type)>),
    /// Integers of the first kind, positions in values of the second.
    Dictionary(Box<Kind>, Box<Kind>),
    /// A type Univo does not read, by its Arrow format string.
    Other(String),
}

/// A stream of batches of rows, taken from a Python object.
pub struct Stream {
    raw: RawStream,
    kind: Option<Arc<Type>>,
}

// SAFETY: the interface lets any thread call the callbacks, one at a time;
// `Stream` is not `Sync` and calls them through `&mut self`.
#[allow(unsafe_code)]
unsafe impl Send for Stream {}

impl std::fmt::Debug for Stream {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Stream")
            .field("kind", &self.kind)
            .finish_non_exhaustive()
    }
}

impl Stream {
    /// Takes the stream out of the capsule `__arrow_c_stream__` returned.
    ///
    /// # Errors
    ///
    /// Fails if the capsule has another name or was already consumed.
    pub fn take(capsule: &Bound<'_, PyCapsule>) -> PyResult<Self> {
        let pointer = capsule
            .pointer_checked(Some(c"arrow_array_stream"))?
            .cast::<RawStream>();
        // SAFETY: a capsule of this name holds a valid, aligned
        // `ArrowArrayStream`: that is the PyCapsule interface. The
        // interpreter is attached and no Python code runs here, so nobody
        // else uses the structure. Putting a released structure in its place
        // is the move the interface describes: the capsule's destructor then
        // releases nothing.
        #[allow(unsafe_code)]
        let raw = unsafe { ptr::replace(pointer.as_ptr(), RawStream::released()) };
        if raw.release.is_none() {
            return Err(pyo3::exceptions::PyValueError::new_err(
                "the Arrow stream was already consumed",
            ));
        }
        Ok(Self { raw, kind: None })
    }

    /// The type of the rows, the same in every batch. May take the
    /// interpreter's lock: call it detached.
    ///
    /// # Errors
    ///
    /// As [`Stream::next_batch`].
    pub fn rows_type(&mut self) -> Result<Arc<Type>> {
        if let Some(kind) = &self.kind {
            return Ok(Arc::clone(kind));
        }
        let mut schema = RawSchema::released();
        let callback = self.raw.get_schema;
        self.call(callback, &mut schema)?;
        if schema.release.is_none() {
            return Err(StreamError::malformed("no schema"));
        }
        let kind = Arc::new(Type(kind_of(&schema, 0)?));
        Ok(Arc::clone(self.kind.insert(kind)))
    }

    /// The next batch, `None` at the end. May take the interpreter's lock:
    /// call it detached.
    ///
    /// # Errors
    ///
    /// Fails when the producer does, or gives data that is not valid Arrow.
    pub fn next_batch(&mut self) -> Result<Option<Batch>> {
        let kind = self.rows_type()?;
        let mut raw = RawArray::released();
        let callback = self.raw.get_next;
        self.call(callback, &mut raw)?;
        Ok(raw.release.is_some().then_some(Batch { raw, kind }))
    }

    /// Lets a callback of the stream fill `out`.
    fn call<T>(
        &mut self,
        callback: Option<unsafe extern "C" fn(*mut RawStream, *mut T) -> c_int>,
        out: &mut T,
    ) -> Result<()> {
        let callback = callback.ok_or_else(|| StreamError::malformed("no callback"))?;
        // SAFETY: the stream is not released before it is dropped, and `out`
        // is a structure of the type this callback fills.
        #[allow(unsafe_code)]
        let status = unsafe { callback(&raw mut self.raw, out) };
        if status == 0 {
            return Ok(());
        }
        let message = self.raw.get_last_error.and_then(|last_error| {
            // SAFETY: the last call on the stream failed, the one condition
            // to ask for its error; the string is copied before any other.
            #[allow(unsafe_code)]
            unsafe {
                text(last_error(&raw mut self.raw))
            }
        });
        Err(StreamError(
            message.unwrap_or_else(|| format!("error code {status}")),
        ))
    }
}

/// A copy of a C string, `None` if null.
///
/// # Safety
///
/// `pointer` is null or a valid C string.
#[allow(unsafe_code)]
unsafe fn text(pointer: *const c_char) -> Option<String> {
    if pointer.is_null() {
        return None;
    }
    // SAFETY: not null, so a valid C string.
    let string = unsafe { CStr::from_ptr(pointer) };
    Some(string.to_string_lossy().into_owned())
}

/// The children of a structure.
///
/// # Safety
///
/// `children` holds `count` pointers to valid structures that live for `'a`.
#[allow(unsafe_code)]
unsafe fn children<'a, T>(children: *mut *mut T, count: i64) -> Result<Vec<&'a T>> {
    let count = usize::try_from(count).map_err(|_| StreamError::malformed("child count"))?;
    if count > 0 && children.is_null() {
        return Err(StreamError::malformed("no children"));
    }
    (0..count)
        .map(|child| {
            // SAFETY: `child` is below the length of the array of pointers,
            // each null or valid.
            unsafe { (*children.add(child)).as_ref() }
                .ok_or_else(|| StreamError::malformed("no child"))
        })
        .collect()
}

fn kind_of(schema: &RawSchema, depth: usize) -> Result<Kind> {
    // SAFETY: in a schema not released, `format` is a C string, `name` a C
    // string or null, `dictionary` a schema or null, and `children` holds
    // `n_children` schemas. All live as long as `schema`.
    #[allow(unsafe_code)]
    let (format, dictionary, nested) = unsafe {
        (
            text(schema.format).ok_or_else(|| StreamError::malformed("no format"))?,
            schema.dictionary.as_ref(),
            children(schema.children, schema.n_children)?,
        )
    };
    if depth >= MAX_DEPTH {
        return Ok(Kind::Other(format));
    }
    let only_child = || match nested[..] {
        [child] => kind_of(child, depth + 1).map(Box::new),
        _ => Err(StreamError::malformed("a list without one child")),
    };
    let kind = match format.as_str() {
        "n" => Kind::Null,
        "b" => Kind::Bool,
        "c" => Kind::Int(1),
        "s" => Kind::Int(2),
        "i" => Kind::Int(4),
        "l" => Kind::Int(8),
        "C" => Kind::Uint(1),
        "S" => Kind::Uint(2),
        "I" => Kind::Uint(4),
        "L" => Kind::Uint(8),
        "f" => Kind::Float(4),
        "g" => Kind::Float(8),
        "u" => Kind::Text(4),
        "U" => Kind::Text(8),
        "vu" => Kind::TextView,
        "+l" => Kind::List(4, only_child()?),
        "+L" => Kind::List(8, only_child()?),
        "+s" => Kind::Struct(
            nested
                .iter()
                .map(|child| {
                    // SAFETY: as above, for the child.
                    #[allow(unsafe_code)]
                    let name = unsafe { text(child.name) };
                    Ok((name.unwrap_or_default(), Type(kind_of(child, depth + 1)?)))
                })
                .collect::<Result<_>>()?,
        ),
        _ => Kind::Other(format),
    };
    match dictionary {
        Some(_) if !matches!(kind, Kind::Int(_) | Kind::Uint(_)) => {
            Err(StreamError::malformed("dictionary indexes"))
        }
        Some(values) => Ok(Kind::Dictionary(
            Box::new(kind),
            Box::new(kind_of(values, depth + 1)?),
        )),
        None => Ok(kind),
    }
}

/// Some rows of a stream. It owns its data, whatever becomes of the stream.
pub struct Batch {
    raw: RawArray,
    kind: Arc<Type>,
}

// SAFETY: the data of an exported array does not change, and it is released
// once, by the owner of the batch.
#[allow(unsafe_code)]
unsafe impl Send for Batch {}

impl std::fmt::Debug for Batch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Batch")
            .field("kind", &self.kind)
            .finish_non_exhaustive()
    }
}

impl Batch {
    /// The rows of the batch: a struct column for a table, whose fields are
    /// the columns, or any other column for a series.
    ///
    /// # Errors
    ///
    /// Fails when the structures do not agree with the type of the stream.
    pub fn rows(&self) -> Result<Column<'_>> {
        column(&self.raw, &self.kind.0)
    }
}

/// A column, or the values nested in one, borrowed from its batch.
#[derive(Debug)]
pub struct Column<'a> {
    len: usize,
    /// Position of the first row in the buffers.
    offset: usize,
    /// One bit per row, set when it has a value.
    validity: Option<&'a [u8]>,
    data: Data<'a>,
}

/// The buffers of a column, in bytes: nothing requires them to be aligned.
#[derive(Debug)]
enum Data<'a> {
    Null,
    Bool(&'a [u8]),
    Int(usize, &'a [u8]),
    Uint(usize, &'a [u8]),
    Float(usize, &'a [u8]),
    Text(usize, &'a [u8], &'a [u8]),
    TextView(&'a [u8], Vec<&'a [u8]>),
    List(usize, &'a [u8], Box<Column<'a>>),
    Struct(Vec<(&'a str, Column<'a>)>),
    Dictionary(Box<Column<'a>>, Box<Column<'a>>),
    Other(&'a str),
}

/// One value of a column.
#[derive(Debug)]
pub enum Cell<'c, 'a> {
    Null,
    Bool(bool),
    Int(i64),
    Uint(u64),
    Float(f64),
    /// Text, not yet checked to be UTF-8.
    Text(&'a [u8]),
    /// Some rows of the column of the items.
    List(&'c Column<'a>, Range<usize>),
    /// A row of the columns of the fields.
    Struct(&'c [(&'a str, Column<'a>)], usize),
    /// A value of a type Univo does not read, by its Arrow format string.
    Other(&'a str),
    /// The buffers contradict each other.
    Malformed,
}

/// The buffer at `position`, `len` bytes long.
///
/// # Safety
///
/// `array` is not released, it has a buffer at `position` or fewer buffers,
/// and that buffer is null or holds at least `len` bytes.
#[allow(unsafe_code)]
unsafe fn buffer(array: &RawArray, position: usize, len: usize) -> Result<&[u8]> {
    if usize::try_from(array.n_buffers).map_or(true, |count| position >= count)
        || array.buffers.is_null()
    {
        return Err(StreamError::malformed("missing buffer"));
    }
    // SAFETY: `position` is below the number of buffers.
    let start = unsafe { *array.buffers.add(position) }.cast::<u8>();
    if len == 0 {
        return Ok(&[]);
    }
    if start.is_null() || isize::try_from(len).is_err() {
        return Err(StreamError::malformed("empty buffer"));
    }
    // SAFETY: the buffer holds `len` bytes, at most `isize::MAX`, which do
    // not change while the array is borrowed.
    Ok(unsafe { std::slice::from_raw_parts(start, len) })
}

/// The buffers of a column of views that hold its long texts. Its buffers are
/// the validity, the views, these ones, then their sizes.
fn variadic(array: &RawArray) -> Result<Vec<&[u8]>> {
    let count = usize::try_from(array.n_buffers)
        .ok()
        .and_then(|count| count.checked_sub(3))
        .ok_or_else(|| StreamError::malformed("missing buffer"))?;
    // SAFETY: the last buffer holds a size of 8 bytes for each of the
    // `count` variadic buffers, and each is that long.
    #[allow(unsafe_code)]
    unsafe {
        let sizes = buffer(array, count + 2, count * 8)?;
        (0..count)
            .map(|text| {
                let size =
                    position(sizes, 8, text).ok_or_else(|| StreamError::malformed("size"))?;
                buffer(array, text + 2, size)
            })
            .collect()
    }
}

/// Whether the first buffer of a type Univo does not read is its validity:
/// so in every layout but those of unions and run-end encoding. Only the
/// formats known here are, a later one could differ.
fn has_validity(format: &str) -> bool {
    matches!(format, "e" | "z" | "Z" | "vz" | "+m" | "+vl" | "+vL")
        || ["t", "d:", "w:", "+w:"]
            .iter()
            .any(|start| format.starts_with(start))
}

fn column<'a>(array: &'a RawArray, kind: &'a Kind) -> Result<Column<'a>> {
    let size = |value: i64| usize::try_from(value).map_err(|_| StreamError::malformed("length"));
    let (len, offset) = (size(array.length)?, size(array.offset)?);
    let end = len
        .checked_add(offset)
        .filter(|end| *end < isize::MAX as usize / 16)
        .ok_or_else(|| StreamError::malformed("length"))?;
    // Nothing is read from an empty column, whose buffers may be missing.
    let fixed = |position: usize, width: usize| {
        // SAFETY: a buffer of fixed-size elements holds one for each row,
        // rows skipped by the offset included. Not released: owned by the
        // batch, which is.
        #[allow(unsafe_code)]
        unsafe {
            buffer(array, position, if len == 0 { 0 } else { end * width })
        }
    };
    let bits = |position: usize| {
        // SAFETY: as above, with one bit for each row.
        #[allow(unsafe_code)]
        unsafe {
            buffer(array, position, if len == 0 { 0 } else { end.div_ceil(8) })
        }
    };
    let offsets = |width: usize| -> Result<(&'a [u8], usize)> {
        if len == 0 {
            return Ok((&[], 0));
        }
        // SAFETY: a buffer of offsets holds one more than there are rows.
        #[allow(unsafe_code)]
        let offsets = unsafe { buffer(array, 1, (end + 1) * width)? };
        let last = position(offsets, width, end).ok_or_else(|| StreamError::malformed("offset"))?;
        Ok((offsets, last))
    };
    // SAFETY: as in `kind_of`, for the arrays.
    #[allow(unsafe_code)]
    let (nested, dictionary) = unsafe {
        (
            children(array.children, array.n_children)?,
            array.dictionary.as_ref(),
        )
    };
    let validity = match kind {
        Kind::Null => None,
        Kind::Other(format) if !has_validity(format) => None,
        _ if array.n_buffers < 1 => None,
        _ if array.null_count == 0 || len == 0 => None,
        // SAFETY: the first buffer of every type left is its validity. It has
        // at least one buffer, or a null pointer to them.
        #[allow(unsafe_code)]
        _ if unsafe { array.buffers.as_ref() }.is_none_or(|first| first.is_null()) => None,
        _ => Some(bits(0)?),
    };
    let data = match kind {
        Kind::Null => Data::Null,
        Kind::Bool => Data::Bool(bits(1)?),
        Kind::Int(width) => Data::Int(*width, fixed(1, *width)?),
        Kind::Uint(width) => Data::Uint(*width, fixed(1, *width)?),
        Kind::Float(width) => Data::Float(*width, fixed(1, *width)?),
        Kind::Text(width) => {
            let (offsets, last) = offsets(*width)?;
            // SAFETY: the bytes of the text reach the last offset.
            #[allow(unsafe_code)]
            Data::Text(*width, offsets, unsafe { buffer(array, 2, last)? })
        }
        Kind::TextView => Data::TextView(fixed(1, 16)?, variadic(array)?),
        Kind::List(width, items) => {
            let [child] = nested[..] else {
                return Err(StreamError::malformed("a list without one child"));
            };
            Data::List(*width, offsets(*width)?.0, Box::new(column(child, items)?))
        }
        Kind::Struct(fields) => {
            if fields.len() != nested.len() {
                return Err(StreamError::malformed("columns"));
            }
            Data::Struct(
                fields
                    .iter()
                    .zip(nested)
                    .map(|((name, kind), child)| Ok((name.as_str(), column(child, &kind.0)?)))
                    .collect::<Result<_>>()?,
            )
        }
        Kind::Dictionary(indexes, values) => {
            let dictionary = dictionary.ok_or_else(|| StreamError::malformed("no dictionary"))?;
            Data::Dictionary(
                Box::new(column(array, indexes)?),
                Box::new(column(dictionary, values)?),
            )
        }
        Kind::Other(format) => Data::Other(format),
    };
    Ok(Column {
        len,
        offset,
        validity,
        data,
    })
}

/// The bytes of the element at `row` in a buffer of `N`-byte elements.
fn element<const N: usize>(bytes: &[u8], row: usize) -> Option<[u8; N]> {
    let start = row.checked_mul(N)?;
    bytes.get(start..start.checked_add(N)?)?.try_into().ok()
}

fn signed(bytes: &[u8], width: usize, row: usize) -> Option<i64> {
    Some(match width {
        1 => i8::from_ne_bytes(element(bytes, row)?).into(),
        2 => i16::from_ne_bytes(element(bytes, row)?).into(),
        4 => i32::from_ne_bytes(element(bytes, row)?).into(),
        _ => i64::from_ne_bytes(element(bytes, row)?),
    })
}

fn unsigned(bytes: &[u8], width: usize, row: usize) -> Option<u64> {
    Some(match width {
        1 => u8::from_ne_bytes(element(bytes, row)?).into(),
        2 => u16::from_ne_bytes(element(bytes, row)?).into(),
        4 => u32::from_ne_bytes(element(bytes, row)?).into(),
        _ => u64::from_ne_bytes(element(bytes, row)?),
    })
}

/// The offset at `row`, unless negative.
fn position(offsets: &[u8], width: usize, row: usize) -> Option<usize> {
    usize::try_from(signed(offsets, width, row)?).ok()
}

fn bit(bytes: &[u8], row: usize) -> Option<bool> {
    bytes.get(row / 8).map(|byte| byte >> (row % 8) & 1 == 1)
}

/// The text a 16-byte view designates: up to 12 bytes are in the view, more
/// are in one of `texts`.
fn viewed<'a>(views: &'a [u8], texts: &[&'a [u8]], row: usize) -> Option<&'a [u8]> {
    let start = row.checked_mul(16)?;
    let view = views.get(start..start.checked_add(16)?)?;
    let part = |part: usize| position(view, 4, part);
    let len = part(0)?;
    if len <= 12 {
        return view.get(4..4 + len);
    }
    let start = part(3)?;
    texts.get(part(2)?)?.get(start..start.checked_add(len)?)
}

impl<'a> Column<'a> {
    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// The value at `row`.
    pub fn get(&self, row: usize) -> Cell<'_, 'a> {
        self.read(row).unwrap_or(Cell::Malformed)
    }

    fn read(&self, row: usize) -> Option<Cell<'_, 'a>> {
        if row >= self.len {
            return None;
        }
        let row = row + self.offset;
        if let Some(validity) = self.validity
            && !bit(validity, row)?
        {
            return Some(Cell::Null);
        }
        Some(match &self.data {
            Data::Null => Cell::Null,
            Data::Bool(bits) => Cell::Bool(bit(bits, row)?),
            Data::Int(width, bytes) => Cell::Int(signed(bytes, *width, row)?),
            Data::Uint(width, bytes) => Cell::Uint(unsigned(bytes, *width, row)?),
            Data::Float(4, bytes) => Cell::Float(f32::from_ne_bytes(element(bytes, row)?).into()),
            Data::Float(_, bytes) => Cell::Float(f64::from_ne_bytes(element(bytes, row)?)),
            Data::Text(width, offsets, bytes) => Cell::Text(
                bytes.get(position(offsets, *width, row)?..position(offsets, *width, row + 1)?)?,
            ),
            Data::TextView(views, texts) => Cell::Text(viewed(views, texts, row)?),
            Data::List(width, offsets, items) => {
                let range = position(offsets, *width, row)?..position(offsets, *width, row + 1)?;
                if range.start > range.end || range.end > items.len {
                    return None;
                }
                Cell::List(items, range)
            }
            Data::Struct(fields) => Cell::Struct(fields, row),
            Data::Dictionary(indexes, values) => {
                // The indexes read the same array: same offset and validity.
                let index = match indexes.read(row - self.offset)? {
                    Cell::Int(index) => usize::try_from(index).ok()?,
                    Cell::Uint(index) => usize::try_from(index).ok()?,
                    Cell::Null => return Some(Cell::Null),
                    _ => return None,
                };
                values.read(index)?
            }
            Data::Other(format) => Cell::Other(format),
        })
    }
}
