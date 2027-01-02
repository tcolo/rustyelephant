//! Small functions of several files of src/backend/utils/adt (PostgreSQL
//! 19.0): misc.c, dbsize.c, mbutils.c, arrayfuncs.c, array_userfuncs.c, and
//! the binary output functions of float.c and int.c.
//!
//! Portions Copyright (c) 1996-2026, PostgreSQL Global Development Group
//! Portions Copyright (c) 1994, Regents of the University of California

use std::cmp::Ordering;
use std::sync::Arc;

use crate::error::{code, PgError, PgResult};
use crate::numeric::Numeric;
use crate::types::{compare_datums, ArrayVal, DataType, Datum};

const ARRAY_SUBSCRIPT_ERROR: &str = "2202E";

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum MiscOp {
    /// pg_num_nulls(), pg_num_nonnulls(); `variadic`: called with VARIADIC
    NumNulls { nulls: bool, variadic: bool },
    ErrorOnNull,
    DatabaseEncoding,
    SizeBytes,
    TimeOfDay,
    /// float4send(), int4send() and the like: the value in network order
    Send,
    ArrayDims,
    ArrayNdims,
    ArrayReplace,
    ArrayPositions,
    ArrayPositionStart,
    ArrayReverse,
    ArraySort,
    TrimArray,
    ArrayFill,
    WidthBucket,
    /// pg_char_to_encoding(), pg_encoding_to_char()
    CharToEnc,
    EncToChar,
    ClientEncoding,
    /// the support functions of btree: btint4cmp() and the like
    Cmp,
    Larger,
    Smaller,
}

/// pg_enc2name_tbl, by number
const ENC_NAMES: &[&str] = &[
    "SQL_ASCII", "EUC_JP", "EUC_CN", "EUC_KR", "EUC_TW", "EUC_JIS_2004", "UTF8", "", "LATIN1", "LATIN2", "LATIN3", "LATIN4", "LATIN5", "LATIN6", "LATIN7", "LATIN8", "LATIN9", "LATIN10", "WIN1256", "WIN1258", "WIN866", "WIN874", "KOI8R", "WIN1251", "WIN1252", "ISO_8859_5", "ISO_8859_6", "ISO_8859_7", "ISO_8859_8", "WIN1250", "WIN1253", "WIN1254", "WIN1255", "WIN1257", "KOI8U", "SJIS", "BIG5", "GBK", "UHC", "GB18030", "JOHAB", "SHIFT_JIS_2004",
];

/// pg_encname_tbl: names without punctuation, in lower case
const ENC_ALIASES: &[(&str, i32)] = &[
    ("abc", 19), ("alt", 20), ("big5", 36), ("euccn", 2), ("eucjis2004", 5), ("eucjp", 1), ("euckr", 3), ("euctw", 4), ("gb18030", 39), ("gbk", 37), ("iso88591", 8), ("iso885910", 13), ("iso885913", 14), ("iso885914", 15), ("iso885915", 16), ("iso885916", 17), ("iso88592", 9), ("iso88593", 10), ("iso88594", 11), ("iso88595", 25), ("iso88596", 26), ("iso88597", 27), ("iso88598", 28), ("iso88599", 12), ("johab", 40), ("koi8", 22), ("koi8r", 22), ("koi8u", 34), ("latin1", 8), ("latin10", 17), ("latin2", 9), ("latin3", 10), ("latin4", 11), ("latin5", 12), ("latin6", 13), ("latin7", 14), ("latin8", 15), ("latin9", 16), ("mskanji", 35), ("shiftjis", 35), ("shiftjis2004", 41), ("sjis", 35), ("sqlascii", 0), ("tcvn", 19), ("tcvn5712", 19), ("uhc", 38), ("unicode", 6), ("utf8", 6), ("vscii", 19), ("win", 23), ("win1250", 29), ("win1251", 23), ("win1252", 24), ("win1253", 30), ("win1254", 31), ("win1255", 32), ("win1256", 18), ("win1257", 33), ("win1258", 19), ("win866", 20), ("win874", 21), ("win932", 35), ("win936", 37), ("win949", 38), ("win950", 36), ("windows1250", 29), ("windows1251", 23), ("windows1252", 24), ("windows1253", 30), ("windows1254", 31), ("windows1255", 32), ("windows1256", 18), ("windows1257", 33), ("windows1258", 19), ("windows866", 20), ("windows874", 21), ("windows932", 35), ("windows936", 37), ("windows949", 38), ("windows950", 36),
];

/// pg_char_to_encoding(); -1: no such encoding
pub fn char_to_encoding(name: &str) -> i32 {
    // clean_encoding_name()
    let n: String = name.chars().filter(|c| c.is_ascii_alphanumeric()).map(|c| c.to_ascii_lowercase()).collect();
    ENC_ALIASES.iter().find(|e| e.0 == n).map_or(-1, |e| e.1)
}

/// pg_encoding_to_char(); empty: no such encoding
pub fn encoding_to_char(enc: i32) -> &'static str {
    usize::try_from(enc).ok().and_then(|i| ENC_NAMES.get(i)).copied().unwrap_or("")
}

fn invalid(m: impl Into<String>) -> PgError {
    PgError::new(code::INVALID_PARAMETER_VALUE, m.into())
}

fn no_null(m: &str) -> PgError {
    PgError::new(code::NULL_VALUE_NOT_ALLOWED, m)
}

fn array(d: &Datum) -> Option<&Arc<ArrayVal>> {
    match d {
        Datum::Array(a) => Some(a),
        _ => None,
    }
}

fn int(d: &Datum) -> i64 {
    d.as_i64().unwrap_or(0)
}

/// The same array with other parts in its first dimension
pub fn with_items(a: &ArrayVal, parts: Vec<Datum>, lower: i32) -> Datum {
    let Some(d) = a.dims.as_ref().filter(|_| !a.items.is_empty()) else {
        let lower = if parts.is_empty() { 1 } else { lower };
        return Datum::Array(Arc::new(ArrayVal { lower, items: parts, elem_oid: a.elem_oid, vector: false, dims: None }));
    };
    let mut dims = d.to_vec();
    dims[0] = (parts.len() as i32, lower);
    let items = parts.iter().filter_map(array).flat_map(|p| p.items.iter().cloned()).collect();
    Datum::Array(Arc::new(ArrayVal::with_dims(items, &dims, a.elem_oid)))
}

/// array_position() and others want one dimension
fn one_dimension(a: &ArrayVal) -> PgResult<()> {
    if a.ndim() > 1 {
        return Err(PgError::new(code::FEATURE_NOT_SUPPORTED, "searching for elements in multidimensional arrays is not supported"));
    }
    Ok(())
}

/// Are two elements equal, or both NULL?
fn same(a: &Datum, b: &Datum) -> bool {
    match (a.is_null(), b.is_null()) {
        (false, false) => compare_datums(a, b) == Ordering::Equal,
        (a, b) => a && b,
    }
}

pub fn call(op: MiscOp, a: &[Datum], ty: &DataType) -> PgResult<Datum> {
    use MiscOp as M;
    // the functions that are not strict
    match op {
        M::NumNulls { nulls, variadic } => {
            let items: &[Datum] = if variadic {
                match array(&a[0]) {
                    Some(v) => &v.items,
                    None => return Ok(Datum::Null),
                }
            } else {
                a
            };
            return Ok(Datum::Int4(items.iter().filter(|d| d.is_null() == nulls).count() as i32));
        }
        M::ErrorOnNull => return if a[0].is_null() { Err(no_null("null value not allowed")) } else { Ok(a[0].clone()) },
        M::ArrayReplace => {
            let Some(v) = array(&a[0]) else { return Ok(Datum::Null) };
            let items = v.items.iter().map(|x| if same(x, &a[1]) { a[2].clone() } else { x.clone() }).collect();
            return Ok(Datum::Array(Arc::new(v.like(items, v.elem_oid))));
        }
        M::ArrayPositions => {
            let Some(v) = array(&a[0]) else { return Ok(Datum::Null) };
            one_dimension(v)?;
            let at = v.items.iter().zip(v.lower..).filter(|(x, _)| same(x, &a[1])).map(|(_, i)| Datum::Int4(i)).collect();
            return Ok(ArrayVal::new(at, &DataType::Int4));
        }
        M::ArrayPositionStart => {
            let Some(v) = array(&a[0]) else { return Ok(Datum::Null) };
            one_dimension(v)?;
            if a[2].is_null() {
                return Err(no_null("initial position must not be null"));
            }
            let start = int(&a[2]);
            let at = v.items.iter().zip(v.lower..).find(|(x, i)| *i as i64 >= start && same(x, &a[1]));
            return Ok(at.map_or(Datum::Null, |x| Datum::Int4(x.1)));
        }
        M::ArrayFill => return array_fill(a, ty),
        _ => {}
    }
    if a.iter().any(|d| d.is_null()) {
        return Ok(Datum::Null);
    }
    Ok(match op {
        M::DatabaseEncoding => Datum::Text("UTF8".into()),
        M::SizeBytes => Datum::Int8(size_bytes(&a[0].to_text().unwrap_or_default())?),
        M::TimeOfDay => {
            // "%a %b %d %H:%M:%S.%06d %Y %Z"
            use crate::adt::datetime::{DateOrder, DateStyle};
            let s = crate::datetime::timestamptz_out_as(crate::datetime::now_usecs(), DateStyle::Postgres, DateOrder::Mdy);
            Datum::Text(s)
        }
        M::CharToEnc => Datum::Int4(char_to_encoding(&a[0].to_text().unwrap_or_default())),
        M::EncToChar => Datum::Text(encoding_to_char(int(&a[0]) as i32).into()),
        M::ClientEncoding => Datum::Text(encoding_to_char(crate::encoding::client()).into()),
        M::Cmp => Datum::Int4(compare_datums(&a[0], &a[1]) as i32),
        // (of two equal ones, as '30 days' and '1 mon', the second)
        M::Larger => a[(compare_datums(&a[0], &a[1]) != Ordering::Greater) as usize].clone(),
        M::Smaller => a[(compare_datums(&a[0], &a[1]) != Ordering::Less) as usize].clone(),
        M::Send => super::bytea::datum(match &a[0] {
            Datum::Float4(v) => v.to_be_bytes().to_vec(),
            Datum::Float8(v) => v.to_be_bytes().to_vec(),
            Datum::Int2(v) => v.to_be_bytes().to_vec(),
            Datum::Int4(v) => v.to_be_bytes().to_vec(),
            Datum::Int8(v) => v.to_be_bytes().to_vec(),
            Datum::Bool(v) => vec![*v as u8],
            d => d.to_text().unwrap_or_default().into_bytes(),
        }),
        _ => {
            // the other ones are of arrays
            let (v, x) = if op == M::WidthBucket { (&a[1], &a[0]) } else { (&a[0], a.get(1).unwrap_or(&Datum::Null)) };
            let Some(v) = array(v) else { return Err(PgError::new("XX000", "array argument expected")) };
            let n = v.items.len();
            match op {
                M::ArrayDims if n == 0 => Datum::Null,
                M::ArrayDims => Datum::Text(v.dimensions().iter().map(|d| format!("[{}:{}]", d.1, d.1 + d.0 - 1)).collect()),
                M::ArrayNdims if n == 0 => Datum::Null,
                M::ArrayNdims => Datum::Int4(v.ndim() as i32),
                M::ArrayReverse => with_items(v, v.parts().into_iter().rev().collect(), v.lower),
                M::ArraySort => {
                    // array_sort(array [, descending [, nulls_first]])
                    let desc = a.get(1).is_some_and(|d| d.as_bool() == Some(true));
                    let nulls_first = a.get(2).map_or(desc, |d| d.as_bool() == Some(true));
                    let mut items = v.parts();
                    let e = DataType::from_oid(v.elem_oid).unwrap_or(DataType::Text);
                    if items.len() > 1 && !crate::analyze::has_order(&e) {
                        return Err(PgError::new(code::FEATURE_NOT_SUPPORTED, format!("could not identify a comparison function for type {}", e.name())));
                    }
                    items.sort_by(|a, b| match (a.is_null(), b.is_null()) {
                        (false, false) if desc => compare_datums(b, a),
                        (false, false) => compare_datums(a, b),
                        (x, y) if nulls_first => y.cmp(&x),
                        (x, y) => x.cmp(&y),
                    });
                    with_items(v, items, v.lower)
                }
                M::TrimArray => {
                    let k = int(x);
                    let mut parts = v.parts();
                    let n = parts.len();
                    if !(0..=n as i64).contains(&k) {
                        return Err(PgError::new(ARRAY_SUBSCRIPT_ERROR, format!("number of elements to trim must be between 0 and {n}")));
                    }
                    parts.truncate(n - k as usize);
                    let mut new = with_items(v, parts, 1);
                    // (array_get_slice(): all lower bounds are 1)
                    if let Datum::Array(a) = &mut new
                        && let Some(d) = &mut Arc::make_mut(a).dims
                    {
                        d.iter_mut().for_each(|d| d.1 = 1);
                    }
                    new
                }
                _ => {
                    // width_bucket_array()
                    if v.ndim() > 1 {
                        return Err(PgError::new(ARRAY_SUBSCRIPT_ERROR, "thresholds must be one-dimensional array"));
                    }
                    if v.items.iter().any(|d| d.is_null()) {
                        return Err(no_null("thresholds array must not contain NULLs"));
                    }
                    Datum::Int4(v.items.partition_point(|t| compare_datums(t, x) != Ordering::Greater) as i32)
                }
            }
        }
    })
}

/// array_fill_internal()
fn array_fill(a: &[Datum], ty: &DataType) -> PgResult<Datum> {
    let (Some(dims), Some(lower)) = (array(&a[1]), a.get(2).map_or(Some(None), |l| array(l).map(Some))) else {
        return Err(no_null("dimension array or low bound array cannot be null"));
    };
    super::arrays::fill(&a[0], dims, lower.map(|l| &**l), &ty.elem_type().unwrap_or(DataType::Text))
}

/// pg_size_bytes()
fn size_bytes(arg: &str) -> PgResult<i64> {
    let space = |c: char| matches!(c, ' ' | '\t' | '\n' | '\r' | '\x0b' | '\x0c');
    let s = arg.trim_start_matches(space);
    let digits = |t: &str| t.bytes().take_while(|c| c.is_ascii_digit()).count();
    let mut end = s.starts_with(['-', '+']) as usize;
    let mut n = digits(&s[end..]);
    end += n;
    if s[end..].starts_with('.') {
        let f = digits(&s[end + 1..]);
        end += 1 + f;
        n += f;
    }
    if n == 0 {
        return Err(invalid(format!("invalid size: \"{arg}\"")));
    }
    if s[end..].starts_with(['e', 'E']) {
        // what follows an E can be a unit instead of an exponent
        let sign = s[end + 1..].starts_with(['-', '+']) as usize;
        let e = digits(&s[end + 1 + sign..]);
        if e > 0 {
            end += 1 + sign + e;
        }
    }
    let mut num = Numeric::parse(&s[..end])?;
    let unit = s[end..].trim_matches(space);
    if !unit.is_empty() {
        let Some(k) = ["bytes", "kB", "MB", "GB", "TB", "PB", "B"].iter().position(|u| u.eq_ignore_ascii_case(unit)) else {
            return Err(invalid(format!("invalid size: \"{arg}\""))
                .with_detail(format!("Invalid size unit: \"{unit}\"."))
                .with_hint("Valid units are \"bytes\", \"B\", \"kB\", \"MB\", \"GB\", \"TB\", and \"PB\"."));
        };
        num = Numeric::from_i64(1 << (k % 6 * 10)).mul(&num)?;
    }
    num.to_i64().ok_or_else(|| PgError::new(code::NUMERIC_VALUE_OUT_OF_RANGE, "bigint out of range"))
}
