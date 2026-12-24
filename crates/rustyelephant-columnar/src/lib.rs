//! Columns of values, in batches, and the files they are kept in. The
//! engine works on these types; that the files are Vortex files is known
//! only here (`file.rs`).
//!
//! Dates and timestamps are counted from PostgreSQL's epoch, 2000-01-01.

mod file;
pub use file::{File, Reader, Writer, create_durable};

use std::ops::Range;
use std::sync::Arc;
pub use vortex::buffer::Buffer;

/// What a column holds
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Bool,
    Int2,
    Int4,
    Int8,
    Float4,
    Float8,
    /// at most 38 digits, `scale` of them after the point
    Decimal { precision: u8, scale: u8 },
    Text,
    Date,
    Timestamp,
    TimestampTz,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Field {
    pub name: String,
    pub kind: Kind,
}

/// Strings, one after the other
#[derive(Debug, Clone, Default)]
pub struct Strings {
    text: Arc<String>,
    /// string `i` is `text[ends[i]..ends[i + 1]]`
    ends: Buffer<u32>,
}

impl Strings {
    pub fn new(text: String, ends: Vec<u32>) -> Strings {
        assert!(ends.last().is_some_and(|&e| e as usize == text.len()));
        Strings { text: Arc::new(text), ends: ends.into() }
    }
    pub fn len(&self) -> usize {
        self.ends.len() - 1
    }
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
    #[inline]
    pub fn get(&self, i: usize) -> &str {
        &self.text[self.ends[i] as usize..self.ends[i + 1] as usize]
    }
}

impl<'a> FromIterator<&'a str> for Strings {
    fn from_iter<I: IntoIterator<Item = &'a str>>(it: I) -> Strings {
        let (mut text, mut ends) = (String::new(), vec![0]);
        for s in it {
            text.push_str(s);
            ends.push(u32::try_from(text.len()).expect("a batch of strings below 4 GB"));
        }
        Strings::new(text, ends)
    }
}

/// Decimals are their unscaled values
#[derive(Debug, Clone)]
pub enum Values {
    Bool(Buffer<bool>),
    Int2(Buffer<i16>),
    Int4(Buffer<i32>),
    Int8(Buffer<i64>),
    Float4(Buffer<f32>),
    Float8(Buffer<f64>),
    Decimal(Buffer<i128>, u8),
    Text(Strings),
    Date(Buffer<i32>),
    Timestamp(Buffer<i64>),
    TimestampTz(Buffer<i64>),
}

#[derive(Debug, Clone)]
pub struct Column {
    pub values: Values,
    /// which are not NULL (None: all). The value of a NULL is unspecified.
    pub valid: Option<Buffer<bool>>,
}

impl Column {
    #[inline]
    pub fn is_valid(&self, i: usize) -> bool {
        self.valid.as_ref().is_none_or(|v| v[i])
    }

    pub fn slice(&self, r: Range<usize>) -> Column {
        let values = match &self.values {
            Values::Bool(v) => Values::Bool(v.slice(r.clone())),
            Values::Int2(v) => Values::Int2(v.slice(r.clone())),
            Values::Int4(v) => Values::Int4(v.slice(r.clone())),
            Values::Int8(v) => Values::Int8(v.slice(r.clone())),
            Values::Float4(v) => Values::Float4(v.slice(r.clone())),
            Values::Float8(v) => Values::Float8(v.slice(r.clone())),
            Values::Decimal(v, s) => Values::Decimal(v.slice(r.clone()), *s),
            Values::Text(v) => Values::Text(Strings { text: v.text.clone(), ends: v.ends.slice(r.start..r.end + 1) }),
            Values::Date(v) => Values::Date(v.slice(r.clone())),
            Values::Timestamp(v) => Values::Timestamp(v.slice(r.clone())),
            Values::TimestampTz(v) => Values::TimestampTz(v.slice(r.clone())),
        };
        Column { values, valid: self.valid.as_ref().map(|v| v.slice(r)) }
    }

    /// The rows with these numbers
    pub fn take(&self, rows: &[u32]) -> Column {
        fn t<T: Copy>(v: &Buffer<T>, rows: &[u32]) -> Buffer<T>
        where
            Buffer<T>: From<Vec<T>>,
        {
            let v = v.as_ref();
            rows.iter().map(|&i| v[i as usize]).collect::<Vec<T>>().into()
        }
        let values = match &self.values {
            Values::Bool(v) => Values::Bool(t(v, rows)),
            Values::Int2(v) => Values::Int2(t(v, rows)),
            Values::Int4(v) => Values::Int4(t(v, rows)),
            Values::Int8(v) => Values::Int8(t(v, rows)),
            Values::Float4(v) => Values::Float4(t(v, rows)),
            Values::Float8(v) => Values::Float8(t(v, rows)),
            Values::Decimal(v, s) => Values::Decimal(t(v, rows), *s),
            Values::Text(v) => Values::Text(rows.iter().map(|&i| v.get(i as usize)).collect()),
            Values::Date(v) => Values::Date(t(v, rows)),
            Values::Timestamp(v) => Values::Timestamp(t(v, rows)),
            Values::TimestampTz(v) => Values::TimestampTz(t(v, rows)),
        };
        Column { values, valid: self.valid.as_ref().map(|v| t(v, rows)) }
    }
}

/// A column that is put together from rows of others of its kind
#[derive(Debug)]
pub struct Builder {
    values: Growing,
    /// (None: no NULL so far)
    valid: Option<Vec<bool>>,
    len: usize,
}

#[derive(Debug)]
enum Growing {
    Bool(Vec<bool>),
    Int2(Vec<i16>),
    Int4(Vec<i32>),
    Int8(Vec<i64>),
    Float4(Vec<f32>),
    Float8(Vec<f64>),
    Decimal(Vec<i128>, u8),
    Text(String, Vec<u32>),
    Date(Vec<i32>),
    Timestamp(Vec<i64>),
    TimestampTz(Vec<i64>),
}

impl Builder {
    /// For columns like this one
    pub fn like(c: &Column) -> Builder {
        let values = match &c.values {
            Values::Bool(_) => Growing::Bool(vec![]),
            Values::Int2(_) => Growing::Int2(vec![]),
            Values::Int4(_) => Growing::Int4(vec![]),
            Values::Int8(_) => Growing::Int8(vec![]),
            Values::Float4(_) => Growing::Float4(vec![]),
            Values::Float8(_) => Growing::Float8(vec![]),
            Values::Decimal(_, s) => Growing::Decimal(vec![], *s),
            Values::Text(_) => Growing::Text(String::new(), vec![0]),
            Values::Date(_) => Growing::Date(vec![]),
            Values::Timestamp(_) => Growing::Timestamp(vec![]),
            Values::TimestampTz(_) => Growing::TimestampTz(vec![]),
        };
        Builder { values, valid: None, len: 0 }
    }

    /// Append some rows. False: the column is of another kind, or its text
    /// would be too long; nothing was appended.
    pub fn append(&mut self, c: &Column, rows: &[u32]) -> bool {
        macro_rules! copy {
            ($to:expr, $from:expr) => {
                $to.extend(rows.iter().map(|&i| $from[i as usize]))
            };
        }
        match (&mut self.values, &c.values) {
            (Growing::Bool(to), Values::Bool(v)) => copy!(to, v),
            (Growing::Int2(to), Values::Int2(v)) => copy!(to, v),
            (Growing::Int4(to), Values::Int4(v)) | (Growing::Date(to), Values::Date(v)) => copy!(to, v),
            (Growing::Int8(to), Values::Int8(v)) | (Growing::Timestamp(to), Values::Timestamp(v)) | (Growing::TimestampTz(to), Values::TimestampTz(v)) => copy!(to, v),
            (Growing::Float4(to), Values::Float4(v)) => copy!(to, v),
            (Growing::Float8(to), Values::Float8(v)) => copy!(to, v),
            (Growing::Decimal(to, a), Values::Decimal(v, b)) if a == b => copy!(to, v),
            (Growing::Text(to, ends), Values::Text(v)) => {
                let more: usize = rows.iter().map(|&i| v.get(i as usize).len()).sum();
                if to.len() + more > u32::MAX as usize {
                    return false;
                }
                for &i in rows {
                    to.push_str(v.get(i as usize));
                    ends.push(to.len() as u32);
                }
            }
            _ => return false,
        }
        if c.valid.is_some() || self.valid.is_some() {
            let len = self.len;
            self.valid.get_or_insert_with(|| vec![true; len]).extend(rows.iter().map(|&i| c.is_valid(i as usize)));
        }
        self.len += rows.len();
        true
    }

    pub fn finish(self) -> Column {
        let values = match self.values {
            Growing::Bool(v) => Values::Bool(v.into()),
            Growing::Int2(v) => Values::Int2(v.into()),
            Growing::Int4(v) => Values::Int4(v.into()),
            Growing::Int8(v) => Values::Int8(v.into()),
            Growing::Float4(v) => Values::Float4(v.into()),
            Growing::Float8(v) => Values::Float8(v.into()),
            Growing::Decimal(v, s) => Values::Decimal(v.into(), s),
            Growing::Text(t, ends) => Values::Text(Strings::new(t, ends)),
            Growing::Date(v) => Values::Date(v.into()),
            Growing::Timestamp(v) => Values::Timestamp(v.into()),
            Growing::TimestampTz(v) => Values::TimestampTz(v.into()),
        };
        Column { values, valid: self.valid.map(Into::into) }
    }
}

/// Rows, column by column
#[derive(Debug, Clone)]
pub struct Batch {
    pub columns: Vec<Column>,
    pub len: usize,
}

impl Batch {
    pub fn slice(&self, r: Range<usize>) -> Batch {
        Batch { len: r.len(), columns: self.columns.iter().map(|c| c.slice(r.clone())).collect() }
    }
    pub fn take(&self, rows: &[u32]) -> Batch {
        Batch { len: rows.len(), columns: self.columns.iter().map(|c| c.take(rows)).collect() }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Op {
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
}

/// A value to compare a column with: of the column's kind
#[derive(Debug, Clone, PartialEq)]
pub enum Value {
    Int(i64),
    Decimal(i128),
    Text(String),
}

/// A condition that a file checks while it reads: blocks whose statistics
/// rule it out are not read at all
#[derive(Debug, Clone, PartialEq)]
pub enum Pred {
    /// (true only if the column is not NULL)
    Cmp { column: usize, op: Op, value: Value },
    IsNull { column: usize, negated: bool },
    /// one of some values
    In { column: usize, values: Vec<Value> },
}

/// What went wrong: with the file system, or with what is in the file
#[derive(Debug)]
pub enum Error {
    Io(std::io::Error),
    Data(String),
    /// a column of a type that has no counterpart here
    Type { column: String, what: String },
}

pub type Result<T> = std::result::Result<T, Error>;
