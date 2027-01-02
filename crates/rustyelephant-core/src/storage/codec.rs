//! Binary encoding of rows and keys, and CRC-32C for pages and WAL records.

use crate::numeric::Numeric;
use crate::types::{Datum, compare_datums};
use std::cmp::Ordering;

pub type Key = Vec<Datum>;

pub fn put_u16(out: &mut Vec<u8>, v: u16) {
    out.extend_from_slice(&v.to_le_bytes());
}
pub fn put_u32(out: &mut Vec<u8>, v: u32) {
    out.extend_from_slice(&v.to_le_bytes());
}
pub fn put_u64(out: &mut Vec<u8>, v: u64) {
    out.extend_from_slice(&v.to_le_bytes());
}
pub fn put_bytes(out: &mut Vec<u8>, b: &[u8]) {
    put_u32(out, b.len() as u32);
    out.extend_from_slice(b);
}

/// Cursor over a byte slice; every read is bounds-checked.
pub struct Reader<'a> {
    pub buf: &'a [u8],
    pub pos: usize,
}

impl<'a> Reader<'a> {
    pub fn new(buf: &'a [u8]) -> Self {
        Reader { buf, pos: 0 }
    }
    pub fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        if self.pos + n > self.buf.len() {
            return None;
        }
        let s = &self.buf[self.pos..self.pos + n];
        self.pos += n;
        Some(s)
    }
    pub fn peek(&self) -> Option<u8> {
        self.buf.get(self.pos).copied()
    }
    pub fn u8(&mut self) -> Option<u8> {
        self.take(1).map(|b| b[0])
    }
    pub fn u16(&mut self) -> Option<u16> {
        self.take(2).map(|b| u16::from_le_bytes([b[0], b[1]]))
    }
    pub fn u32(&mut self) -> Option<u32> {
        self.take(4).map(|b| u32::from_le_bytes(b.try_into().unwrap()))
    }
    pub fn u64(&mut self) -> Option<u64> {
        self.take(8).map(|b| u64::from_le_bytes(b.try_into().unwrap()))
    }
    pub fn bytes(&mut self) -> Option<&'a [u8]> {
        let n = self.u32()? as usize;
        self.take(n)
    }
    pub fn done(&self) -> bool {
        self.pos >= self.buf.len()
    }
}

const T_NULL: u8 = 0;
const T_BOOL: u8 = 1;
const T_INT2: u8 = 2;
const T_INT4: u8 = 3;
const T_INT8: u8 = 4;
const T_FLOAT4: u8 = 5;
const T_FLOAT8: u8 = 6;
const T_NUMERIC: u8 = 7;
const T_TEXT: u8 = 8;
const T_DATE: u8 = 9;
const T_TIME: u8 = 10;
const T_TIMESTAMP: u8 = 11;
const T_TIMESTAMPTZ: u8 = 12;
const T_INTERVAL: u8 = 13;
const T_TIMETZ: u8 = 22;
const T_JSONPATH: u8 = 23;
const T_OID: u8 = 14;
/// reg* value: stored as its oid, like PostgreSQL
const T_REG: u8 = 15;
/// with its kind
const T_REG_OF: u8 = 26;
const T_ARRAY: u8 = 16;
const T_BIT: u8 = 17;
const T_BYTEA: u8 = 18;
const T_JSONB: u8 = 19;
const T_ENUM: u8 = 20;
const T_RECORD: u8 = 21;
const T_RANGE: u8 = 24;
const T_MULTIRANGE: u8 = 25;
const T_GEO: u8 = 27;
/// a large value: compressed here, or in chunks
const T_STORED: u8 = 28;
const T_TSVECTOR: u8 = 29;
const T_TSQUERY: u8 = 30;
const T_BASIC: u8 = 31;

/// A range: its flags, and the bounds it has
fn encode_span(out: &mut Vec<u8>, s: Option<&(crate::adt::rangetypes::Bound, crate::adt::rangetypes::Bound)>) {
    out.push(crate::adt::rangetypes::flags(s));
    if let Some((l, u)) = s {
        for v in [&l.val, &u.val].into_iter().flatten() {
            encode_datum(out, v);
        }
    }
}

fn decode_span(r: &mut Reader) -> Option<crate::adt::rangetypes::Span> {
    use crate::adt::rangetypes::Bound;
    let f = r.u8()?;
    if f & 0x01 != 0 {
        return Some(None);
    }
    let mut bound = |inc: u8, inf: u8| Some(Bound { val: if f & inf != 0 { None } else { Some(decode_datum(r)?) }, inc: f & inc != 0 });
    let lower = bound(0x02, 0x08)?;
    Some(Some((lower, bound(0x04, 0x10)?)))
}

pub fn encode_datum(out: &mut Vec<u8>, d: &Datum) {
    match d {
        Datum::Null => out.push(T_NULL),
        Datum::Bool(b) => {
            out.push(T_BOOL);
            out.push(*b as u8);
        }
        Datum::Int2(v) => {
            out.push(T_INT2);
            out.extend_from_slice(&v.to_le_bytes());
        }
        Datum::Int4(v) => {
            out.push(T_INT4);
            out.extend_from_slice(&v.to_le_bytes());
        }
        Datum::Int8(v) => {
            out.push(T_INT8);
            out.extend_from_slice(&v.to_le_bytes());
        }
        Datum::Float4(v) => {
            out.push(T_FLOAT4);
            out.extend_from_slice(&v.to_le_bytes());
        }
        Datum::Float8(v) => {
            out.push(T_FLOAT8);
            out.extend_from_slice(&v.to_le_bytes());
        }
        Datum::Numeric(n) => {
            // text form keeps the display scale exactly
            out.push(T_NUMERIC);
            put_bytes(out, n.to_string().as_bytes());
        }
        Datum::Text(s) => {
            out.push(T_TEXT);
            put_bytes(out, s.as_bytes());
        }
        Datum::Date(v) => {
            out.push(T_DATE);
            out.extend_from_slice(&v.to_le_bytes());
        }
        Datum::Time(v) | Datum::Timestamp(v) | Datum::TimestampTz(v) => {
            out.push(match d {
                Datum::Time(_) => T_TIME,
                Datum::Timestamp(_) => T_TIMESTAMP,
                _ => T_TIMESTAMPTZ,
            });
            out.extend_from_slice(&v.to_le_bytes());
        }
        Datum::TimeTz(t, z) => {
            out.push(T_TIMETZ);
            out.extend_from_slice(&t.to_le_bytes());
            out.extend_from_slice(&z.to_le_bytes());
        }
        Datum::Interval(v) => {
            out.push(T_INTERVAL);
            out.extend_from_slice(&v.months.to_le_bytes());
            out.extend_from_slice(&v.days.to_le_bytes());
            out.extend_from_slice(&v.micros.to_le_bytes());
        }
        Datum::Reg(o, crate::types::RegName::Of(k)) => {
            out.push(T_REG_OF);
            out.extend_from_slice(&o.to_le_bytes());
            out.push(k.code());
        }
        Datum::Oid(o) | Datum::Reg(o, _) => {
            out.push(if matches!(d, Datum::Oid(_)) { T_OID } else { T_REG });
            out.extend_from_slice(&o.to_le_bytes());
        }
        Datum::Bytea(v) => {
            out.push(T_BYTEA);
            put_bytes(out, v);
        }
        Datum::JsonPath(p) => {
            out.push(T_JSONPATH);
            put_bytes(out, p.to_stored().as_bytes());
        }
        Datum::Jsonb(j) => {
            out.push(T_JSONB);
            let mut b = Vec::new();
            j.encode(&mut b);
            put_bytes(out, &b);
        }
        Datum::Bit(v) => {
            out.push(T_BIT);
            out.extend_from_slice(&(v.len as u32).to_le_bytes());
            out.extend_from_slice(&v.bytes);
        }
        Datum::TsVector(v) => {
            out.push(T_TSVECTOR);
            put_u32(out, v.encoded_len() as u32);
            v.encode(out);
        }
        Datum::Basic(b) => {
            out.push(T_BASIC);
            put_u32(out, crate::adt::basic::type_of(b).oid());
            put_bytes(out, &crate::adt::basic::send(b));
        }
        Datum::TsQuery(q) => {
            out.push(T_TSQUERY);
            put_bytes(out, &crate::adt::tsquery::pack(q));
        }
        Datum::Geo(g) => {
            out.push(T_GEO);
            put_bytes(out, &crate::adt::geo::to_stored(g));
        }
        Datum::Enum(o, order) => {
            out.push(T_ENUM);
            out.extend_from_slice(&o.to_le_bytes());
            out.extend_from_slice(&order.to_le_bytes());
        }
        Datum::Range(r) => {
            out.push(T_RANGE);
            out.extend_from_slice(&r.oid.to_le_bytes());
            encode_span(out, r.span.as_ref());
        }
        Datum::Multirange(m) => {
            out.push(T_MULTIRANGE);
            out.extend_from_slice(&m.oid.to_le_bytes());
            out.extend_from_slice(&(m.ranges.len() as u32).to_le_bytes());
            m.ranges.iter().for_each(|r| encode_span(out, Some(r)));
        }
        Datum::Stored(s) => {
            use super::toast::Place;
            out.push(T_STORED);
            put_u32(out, s.raw);
            out.push(s.pglz as u8 | (matches!(s.at, Place::Chunks { .. }) as u8) << 1);
            match &s.at {
                Place::Row(b) => put_bytes(out, b),
                Place::Chunks { version, size } => {
                    put_u32(out, *version);
                    put_u32(out, *size);
                }
            }
        }
        // (what is stored is of a composite type, never anonymous)
        Datum::Record(r) => {
            out.push(T_RECORD);
            out.extend_from_slice(&r.typ.to_le_bytes());
            encode_row(out, &r.vals);
        }
        Datum::Array(a) => {
            out.push(T_ARRAY);
            out.extend_from_slice(&a.lower.to_le_bytes());
            out.extend_from_slice(&a.elem_oid.to_le_bytes());
            put_dims(out, a);
            out.extend_from_slice(&(a.items.len() as u32).to_le_bytes());
            for it in &a.items {
                encode_datum(out, it);
            }
        }
    }
}

/// 0: one dimension, 1: a vector, 2 to 6: so many dimensions, and what they are
pub fn put_dims(out: &mut Vec<u8>, a: &crate::types::ArrayVal) {
    let Some(d) = &a.dims else { return out.push(a.vector as u8) };
    out.push(d.len() as u8);
    for (len, lower) in d.iter() {
        out.extend_from_slice(&len.to_le_bytes());
        out.extend_from_slice(&lower.to_le_bytes());
    }
}

#[allow(clippy::type_complexity)]
pub fn get_dims(r: &mut Reader) -> Option<(bool, Option<Box<[(i32, i32)]>>)> {
    let n = r.u8()?;
    if n < 2 {
        return Some((n == 1, None));
    }
    let mut int = || Some(i32::from_le_bytes(r.take(4)?.try_into().ok()?));
    Some((false, Some((0..n).map(|_| Some((int()?, int()?))).collect::<Option<_>>()?)))
}

pub fn decode_datum(r: &mut Reader) -> Option<Datum> {
    Some(match r.u8()? {
        T_NULL => Datum::Null,
        T_BOOL => Datum::Bool(r.u8()? != 0),
        T_INT2 => Datum::Int2(i16::from_le_bytes(r.take(2)?.try_into().ok()?)),
        T_INT4 => Datum::Int4(i32::from_le_bytes(r.take(4)?.try_into().ok()?)),
        T_INT8 => Datum::Int8(i64::from_le_bytes(r.take(8)?.try_into().ok()?)),
        T_FLOAT4 => Datum::Float4(f32::from_le_bytes(r.take(4)?.try_into().ok()?)),
        T_FLOAT8 => Datum::Float8(f64::from_le_bytes(r.take(8)?.try_into().ok()?)),
        T_NUMERIC => Datum::Numeric(Numeric::parse(std::str::from_utf8(r.bytes()?).ok()?).ok()?),
        T_TEXT => Datum::Text(String::from_utf8(r.bytes()?.to_vec()).ok()?),
        T_DATE => Datum::Date(i32::from_le_bytes(r.take(4)?.try_into().ok()?)),
        T_JSONPATH => crate::adt::jsonpath::jsonpath_in(std::str::from_utf8(r.bytes()?).ok()?).ok()?,
        T_TIMETZ => Datum::TimeTz(i64::from_le_bytes(r.take(8)?.try_into().ok()?), i32::from_le_bytes(r.take(4)?.try_into().ok()?)),
        T_TIME => Datum::Time(i64::from_le_bytes(r.take(8)?.try_into().ok()?)),
        T_TIMESTAMP => Datum::Timestamp(i64::from_le_bytes(r.take(8)?.try_into().ok()?)),
        T_TIMESTAMPTZ => Datum::TimestampTz(i64::from_le_bytes(r.take(8)?.try_into().ok()?)),
        T_INTERVAL => Datum::Interval(crate::datetime::Interval {
            months: i32::from_le_bytes(r.take(4)?.try_into().ok()?),
            days: i32::from_le_bytes(r.take(4)?.try_into().ok()?),
            micros: i64::from_le_bytes(r.take(8)?.try_into().ok()?),
        }),
        T_OID => Datum::Oid(u32::from_le_bytes(r.take(4)?.try_into().ok()?)),
        T_REG => Datum::Reg(u32::from_le_bytes(r.take(4)?.try_into().ok()?), crate::types::RegName::Unknown),
        T_REG_OF => {
            let oid = u32::from_le_bytes(r.take(4)?.try_into().ok()?);
            Datum::Reg(oid, crate::types::RegName::Of(crate::types::RegKind::of_code(r.take(1)?[0])?))
        }
        T_ARRAY => {
            let lower = i32::from_le_bytes(r.take(4)?.try_into().ok()?);
            let elem_oid = u32::from_le_bytes(r.take(4)?.try_into().ok()?);
            let (vector, dims) = get_dims(r)?;
            let n = u32::from_le_bytes(r.take(4)?.try_into().ok()?) as usize;
            let mut items = Vec::with_capacity(n.min(4096));
            for _ in 0..n {
                items.push(decode_datum(r)?);
            }
            Datum::Array(std::sync::Arc::new(crate::types::ArrayVal { lower, items, elem_oid, vector, dims }))
        }
        T_STORED => {
            use super::toast::{Place, Stored};
            let raw = r.u32()?;
            let f = r.u8()?;
            let at = if f & 2 != 0 { Place::Chunks { version: r.u32()?, size: r.u32()? } } else { Place::Row(r.bytes()?.to_vec()) };
            Datum::Stored(std::sync::Arc::new(Stored { raw, pglz: f & 1 != 0, at }))
        }
        T_BIT => {
            let len = u32::from_le_bytes(r.take(4)?.try_into().ok()?) as usize;
            let bytes = r.take(len.div_ceil(8))?.to_vec();
            Datum::Bit(std::sync::Arc::new(crate::adt::varbit::VarBit { len, bytes }))
        }
        T_BYTEA => Datum::Bytea(std::sync::Arc::new(r.bytes()?.to_vec())),
        T_TSVECTOR => crate::adt::tsvector::datum(crate::adt::tsvector::TsVector::decode(r.bytes()?)?),
        T_TSQUERY => Datum::TsQuery(std::sync::Arc::new(crate::adt::tsquery::unpack(r.bytes()?).ok()?)),
        T_GEO => crate::adt::geo::datum(crate::adt::geo::from_stored(r.bytes()?)?),
        T_BASIC => {
            let ty = crate::adt::basic::BasicType::from_oid(u32::from_le_bytes(r.take(4)?.try_into().ok()?))?;
            crate::adt::basic::recv(ty, r.bytes()?).ok()?
        }
        T_ENUM => Datum::Enum(u32::from_le_bytes(r.take(4)?.try_into().ok()?), f64::from_le_bytes(r.take(8)?.try_into().ok()?)),
        T_RANGE => {
            let oid = u32::from_le_bytes(r.take(4)?.try_into().ok()?);
            crate::adt::rangetypes::range(oid, decode_span(r)?)
        }
        T_MULTIRANGE => {
            let oid = u32::from_le_bytes(r.take(4)?.try_into().ok()?);
            let n = u32::from_le_bytes(r.take(4)?.try_into().ok()?);
            let ranges = (0..n).map(|_| decode_span(r)?).collect::<Option<Vec<_>>>()?;
            Datum::Multirange(std::sync::Arc::new(crate::adt::rangetypes::MultirangeVal { oid, ranges }))
        }
        T_RECORD => {
            let typ = u32::from_le_bytes(r.take(4)?.try_into().ok()?);
            crate::types::RecordVal::of_type(decode_row(r)?, typ)
        }
        T_JSONB => Datum::Jsonb(std::sync::Arc::new(crate::adt::json::Jb::decode(&mut r.bytes()?)?)),
        _ => return None,
    })
}

pub fn encode_row(out: &mut Vec<u8>, row: &[Datum]) {
    put_u16(out, row.len() as u16);
    for d in row {
        encode_datum(out, d);
    }
}

pub fn decode_row(r: &mut Reader) -> Option<Vec<Datum>> {
    let n = r.u16()? as usize;
    let mut v = Vec::with_capacity(n);
    for _ in 0..n {
        v.push(decode_datum(r)?);
    }
    Some(v)
}

pub fn row_bytes(row: &[Datum]) -> Vec<u8> {
    let mut v = Vec::new();
    encode_row(&mut v, row);
    v
}

/// Encoded size, used for page fill accounting.
pub fn encoded_len(row: &[Datum]) -> usize {
    2 + row
        .iter()
        .map(|d| match d {
            Datum::Null => 1,
            Datum::Bool(_) => 2,
            Datum::Enum(..) => 13,
            Datum::Record(r) => 5 + encoded_len(&r.vals),
            Datum::Bit(v) => 5 + v.bytes.len(),
            Datum::Bytea(v) => 5 + v.len(),
            Datum::Stored(s) => match &s.at {
                super::toast::Place::Row(b) => 10 + b.len(),
                super::toast::Place::Chunks { .. } => 14,
            },
            Datum::Geo(g) => 9 + crate::adt::geo::size(g),
            Datum::Jsonb(j) => j.size(),
            Datum::Basic(b) => 9 + crate::adt::basic::send(b).len(),
            Datum::TsVector(v) => 5 + v.encoded_len(),
            Datum::TsQuery(q) => 5 + crate::adt::tsquery::pack(q).len(),
            Datum::JsonPath(p) => 5 + p.to_stored().len(),
            Datum::Int2(_) => 3,
            Datum::Int4(_) | Datum::Float4(_) => 5,
            Datum::Int8(_) | Datum::Float8(_) => 9,
            Datum::Numeric(n) => 5 + n.to_string().len(),
            Datum::Text(s) => 5 + s.len(),
            Datum::Date(_) => 5,
            Datum::Time(_) | Datum::Timestamp(_) | Datum::TimestampTz(_) => 9,
            Datum::TimeTz(..) => 13,
            Datum::Interval(_) => 17,
            Datum::Reg(_, crate::types::RegName::Of(_)) => 6,
            Datum::Oid(_) | Datum::Reg(..) => 5,
            Datum::Array(_) | Datum::Range(_) | Datum::Multirange(_) => {
                let mut v = Vec::new();
                encode_datum(&mut v, d);
                v.len()
            }
        })
        .sum::<usize>()
}

/// B-tree key order: column-wise btree comparison.
pub fn cmp_keys(a: &[Datum], b: &[Datum]) -> Ordering {
    for (x, y) in a.iter().zip(b) {
        let c = compare_datums(x, y);
        if c != Ordering::Equal {
            return c;
        }
    }
    a.len().cmp(&b.len())
}

/// Compare only the first `bound.len()` columns of `key` with `bound`
/// (range scans on a key prefix).
pub fn cmp_prefix(key: &[Datum], bound: &[Datum]) -> Ordering {
    for (x, y) in key.iter().zip(bound) {
        let c = compare_datums(x, y);
        if c != Ordering::Equal {
            return c;
        }
    }
    Ordering::Equal
}

/// What a column of an index entry is compared for
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Test {
    Cmp(crate::plan::CmpOp),
    Null,
    NotNull,
}

/// A condition on one column of the entries: that it is so compared with
/// one of these values
#[derive(Debug, Clone, PartialEq)]
pub struct Check {
    pub column: usize,
    pub test: Test,
    pub values: Vec<Datum>,
}

impl Check {
    fn holds(&self, key: &[Datum]) -> bool {
        use crate::plan::CmpOp as C;
        let Some(d) = key.get(self.column) else { return true };
        match self.test {
            Test::Null => d.is_null(),
            Test::NotNull => !d.is_null(),
            Test::Cmp(_) if d.is_null() => false,
            Test::Cmp(op) => self.values.iter().any(|v| {
                let c = cmp_prefix(std::slice::from_ref(d), std::slice::from_ref(v));
                match op {
                    C::Eq => c.is_eq(),
                    C::Ne => c.is_ne(),
                    C::Lt => c.is_lt(),
                    C::Le => c.is_le(),
                    C::Gt => c.is_gt(),
                    C::Ge => c.is_ge(),
                }
            }),
        }
    }

    /// Can it hold for a key between these two? With the same values before
    /// this column its own is between theirs: other pages are skipped
    fn may_hold(&self, low: &[Datum], high: &[Datum]) -> bool {
        use crate::plan::CmpOp as C;
        let c = self.column;
        if low.len() <= c || high.len() <= c || cmp_prefix(&low[..c], &high[..c]).is_ne() {
            return true;
        }
        let (l, h) = (&low[c..=c], &high[c..=c]);
        match self.test {
            // (NULLs come last)
            Test::Null => h[0].is_null(),
            Test::NotNull => !l[0].is_null(),
            Test::Cmp(op) => self.values.iter().any(|v| {
                let v = std::slice::from_ref(v);
                match op {
                    C::Eq => cmp_prefix(l, v).is_le() && cmp_prefix(h, v).is_ge(),
                    C::Ne => true,
                    C::Lt => cmp_prefix(l, v).is_lt(),
                    C::Le => cmp_prefix(l, v).is_le(),
                    C::Gt => cmp_prefix(h, v).is_gt(),
                    C::Ge => cmp_prefix(h, v).is_ge(),
                }
            }),
        }
    }
}

/// A key range with prefix semantics: (bound, inclusive).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct KeyRange {
    pub lo: Option<(Key, bool)>,
    pub hi: Option<(Key, bool)>,
    /// conditions on other columns
    pub checks: Vec<Check>,
    /// of a GiST index: what the entries match
    pub search: Vec<crate::gist::Search>,
    /// in the order of distances: what to go on after
    pub after: Option<(Vec<crate::gist::Rank>, Key)>,
}

impl KeyRange {
    pub fn contains(&self, key: &[Datum]) -> bool {
        if !self.checks.iter().all(|c| c.holds(key)) {
            return false;
        }
        if let Some((b, incl)) = &self.lo {
            let c = cmp_prefix(key, b);
            if c == Ordering::Less || (!incl && c == Ordering::Equal) {
                return false;
            }
        }
        if let Some((b, incl)) = &self.hi {
            let c = cmp_prefix(key, b);
            if c == Ordering::Greater || (!incl && c == Ordering::Equal) {
                return false;
            }
        }
        self.search.is_empty() || crate::gist::matches(key, &self.search)
    }

    /// Can a subtree whose keys lie in [low_sep, high_sep) hold keys in range?
    pub fn may_overlap(&self, low_sep: Option<&Key>, high_sep: Option<&Key>) -> bool {
        if let (Some((b, _)), Some(h)) = (&self.lo, high_sep) {
            if cmp_prefix(h, b) == Ordering::Less {
                return false;
            }
        }
        if let (Some((b, _)), Some(l)) = (&self.hi, low_sep) {
            if cmp_prefix(l, b) == Ordering::Greater {
                return false;
            }
        }
        if let (Some(l), Some(h)) = (low_sep, high_sep) {
            return self.checks.iter().all(|c| c.may_hold(l, h));
        }
        true
    }
}

/// CRC-32C (Castagnoli), as PostgreSQL uses for WAL and control files.
/// (pg_crc32c_choose(): by the processor if it can)
pub fn crc32c(data: &[u8]) -> u32 {
    !crc32c_more(!0, data)
}

/// The same bit by bit: from !0 on, and inverted in the end
pub fn crc32c_more(crc: u32, data: &[u8]) -> u32 {
    #[cfg(target_arch = "x86_64")]
    if std::arch::is_x86_feature_detected!("sse4.2") {
        // SAFETY: the processor has the instructions
        return unsafe { crc32c_sse42(crc, data) };
    }
    crc32c_sb8(crc, data)
}

/// pg_comp_crc32c_sse42()
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "sse4.2")]
fn crc32c_sse42(crc: u32, data: &[u8]) -> u32 {
    use std::arch::x86_64::{_mm_crc32_u8, _mm_crc32_u64};
    let mut words = data.chunks_exact(8);
    let mut crc = u64::from(crc);
    for w in &mut words {
        crc = _mm_crc32_u64(crc, u64::from_le_bytes(w.try_into().expect("8 bytes")));
    }
    words.remainder().iter().fold(crc as u32, |crc, b| _mm_crc32_u8(crc, *b))
}

/// pg_comp_crc32c_sb8(): eight bytes at a time, by tables
fn crc32c_sb8(crc: u32, data: &[u8]) -> u32 {
    static TABLES: std::sync::OnceLock<[[u32; 256]; 8]> = std::sync::OnceLock::new();
    let t = TABLES.get_or_init(|| {
        let mut t = [[0u32; 256]; 8];
        for i in 0..256 {
            let mut c = i as u32;
            for _ in 0..8 {
                c = if c & 1 != 0 { 0x82F63B78 ^ (c >> 1) } else { c >> 1 };
            }
            t[0][i] = c;
        }
        for n in 1..8 {
            for i in 0..256 {
                let c = t[n - 1][i];
                t[n][i] = t[0][(c & 0xff) as usize] ^ (c >> 8);
            }
        }
        t
    });
    let mut words = data.chunks_exact(8);
    let mut crc = crc;
    for w in &mut words {
        let x = (u64::from_le_bytes(w.try_into().expect("8 bytes")) ^ u64::from(crc)).to_le_bytes();
        crc = (0..8).fold(0, |c, i| c ^ t[7 - i][x[i] as usize]);
    }
    words.remainder().iter().fold(crc, |crc, b| t[0][((crc ^ u32::from(*b)) & 0xff) as usize] ^ (crc >> 8))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip() {
        let row = vec![
            Datum::Null,
            Datum::Bool(true),
            Datum::Int2(-3),
            Datum::Int4(42),
            Datum::Int8(-1 << 40),
            Datum::Float4(1.5),
            Datum::Float8(-0.25),
            Datum::Numeric(Numeric::parse("123.4500").unwrap()),
            Datum::Text("héllo".into()),
            crate::adt::varbit::datum(crate::adt::varbit::bit_in("10110", -1).unwrap()),
        ];
        let b = row_bytes(&row);
        assert_eq!(b.len(), encoded_len(&row));
        let back = decode_row(&mut Reader::new(&b)).unwrap();
        assert_eq!(back, row);
    }

    #[test]
    fn prefix_ranges() {
        let k = |a: i32, b: i32| vec![Datum::Int4(a), Datum::Int4(b)];
        let r = KeyRange { lo: Some((vec![Datum::Int4(2)], true)), hi: Some((vec![Datum::Int4(2)], true)), ..Default::default() };
        assert!(r.contains(&k(2, 0)) && r.contains(&k(2, 99)) && !r.contains(&k(1, 9)) && !r.contains(&k(3, 0)));
        let r = KeyRange { lo: Some((k(2, 5), false)), ..Default::default() };
        assert!(!r.contains(&k(2, 5)) && r.contains(&k(2, 6)) && r.contains(&k(3, 0)));
        assert!(!r.may_overlap(None, Some(&k(2, 5))) || r.may_overlap(None, Some(&k(2, 5))));
        assert!(!r.may_overlap(None, Some(&k(1, 0))));
    }

    #[test]
    fn crc() {
        assert_eq!(crc32c(b"123456789"), 0xE3069283);
        let data: Vec<u8> = (0..1000u32).map(|i| (i * i % 251) as u8).collect();
        for n in [0, 1, 7, 8, 9, 63, 1000] {
            assert_eq!(crc32c(&data[..n]), !crc32c_sb8(!0, &data[..n]));
            assert_eq!(crc32c(&data), !crc32c_more(crc32c_more(!0, &data[..n]), &data[n..]));
        }
    }
}
