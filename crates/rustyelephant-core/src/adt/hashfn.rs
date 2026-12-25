//! Port of Bob Jenkins' hash (hash_bytes, hash_bytes_uint32) from
//! src/common/hashfn.c and of the hash support functions of
//! src/backend/access/hash/hashfunc.c and numeric.c (hash_numeric)
//! (PostgreSQL 19.0), so that hashint4(), hashtext(), hash_numeric() and
//! the rest give PostgreSQL's values (on a little-endian machine).
//!
//! Portions Copyright (c) 1996-2026, PostgreSQL Global Development Group
//! Portions Copyright (c) 1994, Regents of the University of California
//! hashfn.c is based on lookup3.c by Bob Jenkins (public domain).

use crate::error::PgResult;
use crate::types::Datum;

fn mix(a: &mut u32, b: &mut u32, c: &mut u32) {
    *a = a.wrapping_sub(*c);
    *a ^= c.rotate_left(4);
    *c = c.wrapping_add(*b);
    *b = b.wrapping_sub(*a);
    *b ^= a.rotate_left(6);
    *a = a.wrapping_add(*c);
    *c = c.wrapping_sub(*b);
    *c ^= b.rotate_left(8);
    *b = b.wrapping_add(*a);
    *a = a.wrapping_sub(*c);
    *a ^= c.rotate_left(16);
    *c = c.wrapping_add(*b);
    *b = b.wrapping_sub(*a);
    *b ^= a.rotate_left(19);
    *a = a.wrapping_add(*c);
    *c = c.wrapping_sub(*b);
    *c ^= b.rotate_left(4);
    *b = b.wrapping_add(*a);
}

fn finalize(a: &mut u32, b: &mut u32, c: &mut u32) {
    *c ^= *b;
    *c = c.wrapping_sub(b.rotate_left(14));
    *a ^= *c;
    *a = a.wrapping_sub(c.rotate_left(11));
    *b ^= *a;
    *b = b.wrapping_sub(a.rotate_left(25));
    *c ^= *b;
    *c = c.wrapping_sub(b.rotate_left(16));
    *a ^= *c;
    *a = a.wrapping_sub(c.rotate_left(4));
    *b ^= *a;
    *b = b.wrapping_sub(a.rotate_left(14));
    *c ^= *b;
    *c = c.wrapping_sub(b.rotate_left(24));
}

/// hash_bytes(): hash a variable-length key into a 32-bit value. The
/// aligned and unaligned paths of the C code agree on a little-endian
/// machine: bytes are read as little-endian words, a short tail padded
/// with zero bytes.
pub fn hash_bytes(k: &[u8]) -> u32 {
    let len = k.len() as u32;
    let init = 0x9e3779b9u32.wrapping_add(len).wrapping_add(3923095);
    let (mut a, mut b, mut c) = (init, init, init);
    let word = |s: &[u8]| -> u32 {
        let mut w = [0u8; 4];
        w[..s.len()].copy_from_slice(s);
        u32::from_le_bytes(w)
    };
    let mut rest = k;
    // handle most of the key
    while rest.len() >= 12 {
        a = a.wrapping_add(word(&rest[0..4]));
        b = b.wrapping_add(word(&rest[4..8]));
        c = c.wrapping_add(word(&rest[8..12]));
        mix(&mut a, &mut b, &mut c);
        rest = &rest[12..];
    }
    // handle the last 11 bytes
    let n = rest.len();
    if n > 8 {
        c = c.wrapping_add(word(&rest[8..]) << 8);
    }
    if n > 4 {
        b = b.wrapping_add(word(&rest[4..n.min(8)]));
    }
    if n > 0 {
        a = a.wrapping_add(word(&rest[..n.min(4)]));
    }
    finalize(&mut a, &mut b, &mut c);
    c
}

/// hash_bytes_uint32(): hash a single 32-bit value
pub fn hash_uint32(k: u32) -> u32 {
    let init = 0x9e3779b9u32.wrapping_add(4).wrapping_add(3923095);
    let (mut a, mut b, mut c) = (init, init, init);
    a = a.wrapping_add(k);
    finalize(&mut a, &mut b, &mut c);
    c
}

/// hash_bytes_extended()
pub fn hash_bytes_extended(k: &[u8], seed: u64) -> u64 {
    let init = 0x9e3779b9u32.wrapping_add(k.len() as u32).wrapping_add(3923095);
    let (mut a, mut b, mut c) = (init, init, init);
    if seed != 0 {
        a = a.wrapping_add((seed >> 32) as u32);
        b = b.wrapping_add(seed as u32);
        mix(&mut a, &mut b, &mut c);
    }
    let word = |s: &[u8]| -> u32 {
        let mut w = [0u8; 4];
        w[..s.len()].copy_from_slice(s);
        u32::from_le_bytes(w)
    };
    let mut rest = k;
    while rest.len() >= 12 {
        a = a.wrapping_add(word(&rest[0..4]));
        b = b.wrapping_add(word(&rest[4..8]));
        c = c.wrapping_add(word(&rest[8..12]));
        mix(&mut a, &mut b, &mut c);
        rest = &rest[12..];
    }
    let n = rest.len();
    if n > 8 {
        c = c.wrapping_add(word(&rest[8..]) << 8);
    }
    if n > 4 {
        b = b.wrapping_add(word(&rest[4..n.min(8)]));
    }
    if n > 0 {
        a = a.wrapping_add(word(&rest[..n.min(4)]));
    }
    finalize(&mut a, &mut b, &mut c);
    ((b as u64) << 32) | c as u64
}

/// hash_bytes_uint32_extended()
pub fn hash_uint32_extended(k: u32, seed: u64) -> u64 {
    let init = 0x9e3779b9u32.wrapping_add(4).wrapping_add(3923095);
    let (mut a, mut b, mut c) = (init, init, init);
    if seed != 0 {
        a = a.wrapping_add((seed >> 32) as u32);
        b = b.wrapping_add(seed as u32);
        mix(&mut a, &mut b, &mut c);
    }
    a = a.wrapping_add(k);
    finalize(&mut a, &mut b, &mut c);
    ((b as u64) << 32) | c as u64
}

fn hash_int8_extended(val: i64, seed: u64) -> u64 {
    let hihalf = (val >> 32) as u32;
    hash_uint32_extended(val as u32 ^ if val >= 0 { hihalf } else { !hihalf }, seed)
}

/// The extended hash function of a type's default operator class, for a
/// value that is not NULL
pub fn hash_extended(d: &Datum, ty: &crate::types::DataType, seed: u64) -> u64 {
    use crate::types::DataType;
    match d {
        Datum::Bool(v) => hash_uint32_extended(*v as u32, seed),
        Datum::Int2(v) => hash_uint32_extended(*v as i32 as u32, seed),
        Datum::Int4(v) | Datum::Date(v) => hash_uint32_extended(*v as u32, seed),
        Datum::Oid(v) | Datum::Reg(v, _) | Datum::Enum(v, _) => hash_uint32_extended(*v, seed),
        // timetz_hash(): the time and the zone, by separate hashes
        Datum::TimeTz(t, z) => hash_int8_extended(*t, seed) ^ hash_uint32_extended(-*z as u32, seed),
        Datum::Int8(v) | Datum::Time(v) | Datum::Timestamp(v) | Datum::TimestampTz(v) => hash_int8_extended(*v, seed),
        Datum::Float4(_) | Datum::Float8(_) => {
            let key = d.as_f64().unwrap_or(0.0);
            if key == 0.0 {
                return seed;
            }
            let key = if key.is_nan() { f64::NAN } else { key };
            hash_bytes_extended(&key.to_ne_bytes(), seed)
        }
        Datum::Numeric(n) => {
            if !n.is_finite() {
                seed
            } else if n.is_zero() {
                seed.wrapping_sub(1)
            } else {
                let (weight, _, _, digits) = n.to_nbase();
                let bytes: Vec<u8> = digits.iter().flat_map(|d| d.to_ne_bytes()).collect();
                hash_bytes_extended(&bytes, seed) ^ (weight as i64 as u64)
            }
        }
        // interval_hash_extended(): the low half of interval_cmp_value()
        Datum::Interval(i) => hash_int8_extended(i.span() as i64, seed),
        Datum::Bytea(b) => hash_bytes_extended(b, seed),
        Datum::Basic(v) => match crate::adt::basic::hash_key(v) {
            crate::adt::basic::Hashed::Bytes(b) => hash_bytes_extended(&b, seed),
            crate::adt::basic::Hashed::Int4(v) => hash_uint32_extended(v, seed),
            crate::adt::basic::Hashed::Int8(v) => hash_int8_extended(v, seed),
        },
        // hash_array_extended()
        Datum::Array(a) => {
            let mut result: u64 = 1;
            for i in &a.items {
                let h = if i.is_null() { 0 } else { hash_extended(i, ty, seed) };
                result = (result << 5).wrapping_sub(result).wrapping_add(h);
            }
            result
        }
        Datum::Range(r) => hash_span_extended(r.span.as_ref(), seed),
        // hash_multirange_extended()
        Datum::Multirange(m) => m.ranges.iter().fold(1u64, |h, r| (h << 5).wrapping_sub(h).wrapping_add(hash_span_extended(Some(r), seed))),
        // hash_record_extended()
        Datum::Record(r) => {
            let mut result: u64 = 0;
            for i in &r.vals {
                let h = if i.is_null() { 0 } else { hash_extended(i, ty, seed) };
                result = (result << 5).wrapping_sub(result).wrapping_add(h);
            }
            result
        }
        d => {
            let s = d.to_text().unwrap_or_default();
            let s = if matches!(ty, DataType::Char(_)) { s.trim_end_matches(' ') } else { &s };
            hash_bytes_extended(s.as_bytes(), seed)
        }
    }
}

type Pair = (crate::adt::rangetypes::Bound, crate::adt::rangetypes::Bound);

fn hash_bound(b: Option<&crate::adt::rangetypes::Bound>, seed: u64) -> u64 {
    b.and_then(|b| b.val.as_ref()).map_or(0, |v| hash_extended(v, &crate::types::DataType::Unknown, seed))
}

/// hash_range_extended()
fn hash_span_extended(s: Option<&Pair>, seed: u64) -> u64 {
    let mut h = hash_uint32_extended(crate::adt::rangetypes::flags(s) as u32, seed) ^ hash_bound(s.map(|s| &s.0), seed);
    // ROTATE_HIGH_AND_LOW_32BITS()
    h = ((h << 1) & 0xffff_fffe_ffff_fffe) | ((h >> 31) & 0x0000_0001_0000_0001);
    h ^ hash_bound(s.map(|s| &s.1), seed)
}

/// hash_range(): the hash functions without a seed give the low half of
/// the extended ones with the seed 0
fn hash_span(s: Option<&Pair>) -> u32 {
    let h = hash_uint32(crate::adt::rangetypes::flags(s) as u32) ^ hash_bound(s.map(|s| &s.0), 0) as u32;
    h.rotate_left(1) ^ hash_bound(s.map(|s| &s.1), 0) as u32
}

/// The hash support functions, by C name
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum HashOp {
    /// hashint2, hashint4, hashoid, hashchar, hashbool: hash_uint32 of the
    /// value widened to int32
    Int32,
    Int8,
    Float4,
    Float8,
    /// hashtext, hashname, hashbpchar (deterministic collations)
    Text,
    Numeric,
    /// hashint4extended and the like: with a seed
    Extended,
    /// hash_range, hash_multirange
    Range,
    Array,
    /// interval_hash, timetz_hash
    Low,
}

/// Run a hash support function; results are int4, as in pg_proc
pub fn call(op: HashOp, a: &[Datum]) -> PgResult<Datum> {
    if a[0].is_null() {
        return Ok(Datum::Null);
    }
    if op == HashOp::Extended {
        let Datum::Int8(seed) = a[1] else { return Ok(Datum::Null) };
        return Ok(Datum::Int8(hash_extended(&a[0], &crate::types::DataType::Unknown, seed as u64) as i64));
    }
    let h: u32 = match op {
        HashOp::Extended => 0,
        HashOp::Low => hash_extended(&a[0], &crate::types::DataType::Unknown, 0) as u32,
        // hash_array()
        HashOp::Array => match &a[0] {
            Datum::Array(v) => v.items.iter().fold(1u32, |h, d| (h << 5).wrapping_sub(h).wrapping_add(if d.is_null() { 0 } else { hash_extended(d, &crate::types::DataType::from_oid(v.elem_oid).unwrap_or(crate::types::DataType::Unknown), 0) as u32 })),
            _ => 0,
        },
        HashOp::Range => match &a[0] {
            Datum::Range(r) => hash_span(r.span.as_ref()),
            Datum::Multirange(m) => m.ranges.iter().fold(1u32, |h, r| (h << 5).wrapping_sub(h).wrapping_add(hash_span(Some(r)))),
            _ => 0,
        },
        HashOp::Int32 => match &a[0] {
            Datum::Bool(v) => hash_uint32(*v as u32),
            d => hash_uint32(d.as_i64().unwrap_or(0) as i32 as u32),
        },
        HashOp::Int8 => {
            // hashint8: hash the low half xor the high half (complemented
            // for negative values), so that values fitting int4 hash as
            // hashint4 does
            let val = a[0].as_i64().unwrap();
            let lohalf = val as u32;
            let hihalf = (val >> 32) as u32;
            hash_uint32(lohalf ^ if val >= 0 { hihalf } else { !hihalf })
        }
        HashOp::Float4 | HashOp::Float8 => {
            // hashfloat4 widens to float8 so that cross-type equal values
            // hash alike; +0 and -0 hash as 0, and all NaNs alike
            let key = a[0].as_f64().unwrap();
            if key == 0.0 {
                0
            } else {
                let key = if key.is_nan() { f64::NAN } else { key };
                hash_bytes(&key.to_ne_bytes())
            }
        }
        HashOp::Text => {
            let s = a[0].to_text().unwrap_or_default();
            // hashbpchar ignores trailing blanks
            hash_bytes(s.as_bytes())
        }
        HashOp::Numeric => {
            let n = a[0].as_numeric().unwrap();
            // hash_numeric(): NaN and infinities hash as 0, zero as -1;
            // otherwise the significant NBASE digits, xor the weight of the
            // first one (the scale is not hashed: 1.0 = 1.00)
            if !n.is_finite() {
                0
            } else if n.is_zero() {
                u32::MAX
            } else {
                let (weight, _, _, digits) = n.to_nbase();
                let mut bytes = Vec::with_capacity(digits.len() * 2);
                for d in &digits {
                    bytes.extend_from_slice(&d.to_ne_bytes());
                }
                hash_bytes(&bytes) ^ (weight as i32 as u32)
            }
        }
    };
    Ok(Datum::Int4(h as i32))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hashes_like_postgres() {
        // values from PostgreSQL 19.0 (x86-64)
        assert_eq!(hash_uint32(42) as i32, 1509752520);
        assert_eq!(hash_bytes(b"abc") as i32, -785388649);
    }
}
