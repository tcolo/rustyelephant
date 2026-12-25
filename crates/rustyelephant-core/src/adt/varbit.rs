//! Port of src/backend/utils/adt/varbit.c (PostgreSQL 19.0): the bit(n) and
//! bit varying(n) types.
//!
//! A bit string is its length in bits and the bits packed into bytes, most
//! significant bit first, with the unused low bits of the last byte zero
//! (VARBIT_PAD), as in the C struct; comparisons use bit_cmp()'s memcmp
//! order.
//!
//! Portions Copyright (c) 1996-2026, PostgreSQL Global Development Group
//! Portions Copyright (c) 1994, Regents of the University of California

use crate::error::{PgError, PgResult, code};
use crate::types::Datum;
use std::cmp::Ordering;
use std::sync::Arc;

/// VARBITMAXLEN: the largest bit length a varlena can hold
pub const VARBITMAXLEN: i64 = i32::MAX as i64 - 7;

/// VarBit
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct VarBit {
    pub len: usize,
    pub bytes: Vec<u8>,
}

impl VarBit {
    /// a zeroed bit string of `len` bits
    pub fn zeroed(len: usize) -> VarBit {
        VarBit { len, bytes: vec![0; len.div_ceil(8)] }
    }

    pub fn get(&self, i: usize) -> bool {
        self.bytes[i / 8] & (0x80 >> (i % 8)) != 0
    }

    pub fn set(&mut self, i: usize, v: bool) {
        let m = 0x80 >> (i % 8);
        if v {
            self.bytes[i / 8] |= m;
        } else {
            self.bytes[i / 8] &= !m;
        }
    }

    /// VARBIT_PAD(): clear the bits past the end
    fn pad(&mut self) {
        let pad = self.bytes.len() * 8 - self.len;
        if pad > 0
            && let Some(last) = self.bytes.last_mut()
        {
            *last &= 0xFFu8 << pad;
        }
    }

    fn from_bits(bits: impl Iterator<Item = bool>, len: usize) -> VarBit {
        let mut v = VarBit::zeroed(len);
        for (i, b) in bits.take(len).enumerate() {
            v.set(i, b);
        }
        v
    }

    fn bits(&self) -> impl Iterator<Item = bool> + '_ {
        (0..self.len).map(|i| self.get(i))
    }
}

pub fn datum(v: VarBit) -> Datum {
    Datum::Bit(Arc::new(v))
}

/// The digits of bit_in() and varbit_in(): a leading b/B (binary) or x/X
/// (hexadecimal), else binary
fn parse(input: &str) -> PgResult<VarBit> {
    let (binary, digits) = match input.as_bytes().first() {
        Some(b'b' | b'B') => (true, &input[1..]),
        Some(b'x' | b'X') => (false, &input[1..]),
        _ => (true, input),
    };
    if binary {
        let mut v = VarBit::zeroed(digits.len());
        for (i, c) in digits.chars().enumerate() {
            match c {
                '1' => v.set(i, true),
                '0' => {}
                _ => {
                    return Err(PgError::new(code::INVALID_TEXT_REPRESENTATION, format!("\"{c}\" is not a valid binary digit")));
                }
            }
        }
        // a multibyte character counts as one digit position per byte in C,
        // but any one is already an error
        Ok(v)
    } else {
        if digits.len() as i64 > VARBITMAXLEN / 4 {
            return Err(PgError::new(code::PROGRAM_LIMIT_EXCEEDED, format!("bit string length exceeds the maximum allowed ({VARBITMAXLEN})")));
        }
        let mut v = VarBit::zeroed(digits.len() * 4);
        for (i, c) in digits.chars().enumerate() {
            let Some(x) = c.to_digit(16) else {
                return Err(PgError::new(code::INVALID_TEXT_REPRESENTATION, format!("\"{c}\" is not a valid hexadecimal digit")));
            };
            if i % 2 == 0 {
                v.bytes[i / 2] = (x as u8) << 4;
            } else {
                v.bytes[i / 2] |= x as u8;
            }
        }
        Ok(v)
    }
}

/// bit_in(): `typmod` <= 0 takes the input's length; else it must match
pub fn bit_in(input: &str, typmod: i32) -> PgResult<VarBit> {
    // (the length is looked at before the digits)
    let len = match input.strip_prefix(['x', 'X']) {
        Some(d) => d.len() * 4,
        None => input.strip_prefix(['b', 'B']).unwrap_or(input).len(),
    };
    if typmod > 0 && len != typmod as usize {
        return Err(PgError::new(code::STRING_DATA_LENGTH_MISMATCH, format!("bit string length {len} does not match type bit({typmod})")));
    }
    parse(input)
}

/// varbit_in(): at most `typmod` bits
pub fn varbit_in(input: &str, typmod: i32) -> PgResult<VarBit> {
    let v = parse(input)?;
    if typmod > 0 && v.len > typmod as usize {
        return Err(PgError::new(code::STRING_DATA_RIGHT_TRUNCATION, format!("bit string too long for type bit varying({typmod})")));
    }
    Ok(v)
}

/// varbit_out() (bit_out is the same)
pub fn varbit_out(v: &VarBit) -> String {
    v.bits().map(|b| if b { '1' } else { '0' }).collect()
}

/// bit(): the length coercion to bit(len); an implicit one must match,
/// an explicit one truncates or zero-pads
pub fn bit_coerce(v: &VarBit, len: i32, explicit: bool) -> PgResult<VarBit> {
    if len <= 0 || len as i64 > VARBITMAXLEN || len as usize == v.len {
        return Ok(v.clone());
    }
    if !explicit {
        return Err(PgError::new(code::STRING_DATA_LENGTH_MISMATCH, format!("bit string length {} does not match type bit({len})", v.len)));
    }
    let mut r = VarBit::zeroed(len as usize);
    let n = r.bytes.len().min(v.bytes.len());
    r.bytes[..n].copy_from_slice(&v.bytes[..n]);
    r.pad();
    Ok(r)
}

/// varbit(): the length coercion to bit varying(len)
pub fn varbit_coerce(v: &VarBit, len: i32, explicit: bool) -> PgResult<VarBit> {
    if len <= 0 || len as usize >= v.len {
        return Ok(v.clone());
    }
    if !explicit {
        return Err(PgError::new(code::STRING_DATA_RIGHT_TRUNCATION, format!("bit string too long for type bit varying({len})")));
    }
    let mut r = VarBit::zeroed(len as usize);
    let n = r.bytes.len();
    r.bytes.copy_from_slice(&v.bytes[..n]);
    r.pad();
    Ok(r)
}

/// bit_cmp(): memcmp of the common bytes, then the bit length
pub fn bit_cmp(a: &VarBit, b: &VarBit) -> Ordering {
    let n = a.bytes.len().min(b.bytes.len());
    match a.bytes[..n].cmp(&b.bytes[..n]) {
        Ordering::Equal => a.len.cmp(&b.len),
        c => c,
    }
}

/// bit_catenate()
fn catenate(a: &VarBit, b: &VarBit) -> PgResult<VarBit> {
    if a.len as i64 > VARBITMAXLEN - b.len as i64 {
        return Err(PgError::new(code::PROGRAM_LIMIT_EXCEEDED, format!("bit string length exceeds the maximum allowed ({VARBITMAXLEN})")));
    }
    Ok(VarBit::from_bits(a.bits().chain(b.bits()), a.len + b.len))
}

/// bitsubstring(): `l` None for the form without a length
fn substring(v: &VarBit, s: i32, l: Option<i32>) -> PgResult<VarBit> {
    let bitlen = v.len as i64;
    let s1 = (s as i64).max(1);
    let e1 = match l {
        None => bitlen + 1,
        Some(l) if l < 0 => return Err(PgError::new(code::SUBSTRING_ERROR, "negative substring length not allowed")),
        Some(l) => (s as i64 + l as i64).min(bitlen + 1),
    };
    if s1 > bitlen || e1 <= s1 {
        return Ok(VarBit::zeroed(0));
    }
    let n = (e1 - s1) as usize;
    Ok(VarBit::from_bits(v.bits().skip((s1 - 1) as usize), n))
}

/// bit_overlay()
fn overlay(t1: &VarBit, t2: &VarBit, sp: i32, sl: i32) -> PgResult<VarBit> {
    if sp <= 0 {
        return Err(PgError::new(code::SUBSTRING_ERROR, "negative substring length not allowed"));
    }
    let Some(sp_pl_sl) = sp.checked_add(sl) else {
        return Err(PgError::new(code::NUMERIC_VALUE_OUT_OF_RANGE, "integer out of range"));
    };
    let s1 = substring(t1, 1, Some(sp - 1))?;
    let s2 = substring(t1, sp_pl_sl, None)?;
    catenate(&catenate(&s1, t2)?, &s2)
}

/// bitshiftleft() / bitshiftright(): the length stays, vacated bits are 0
fn shift(v: &VarBit, n: i32, left: bool) -> VarBit {
    let n = n.max(-(VARBITMAXLEN as i32)) as i64;
    let (n, left) = if n < 0 { (-n, !left) } else { (n, left) };
    let len = v.len as i64;
    let mut r = VarBit::zeroed(v.len);
    if n >= len {
        return r;
    }
    for i in 0..len {
        let src = if left { i + n } else { i - n };
        if src >= 0 && src < len && v.get(src as usize) {
            r.set(i as usize, true);
        }
    }
    r
}

/// bitfromint4() / bitfromint8(): the low `typmod` bits of the value,
/// sign-extended when the string is wider than the integer
fn from_int(a: i64, width: u32, typmod: i32) -> VarBit {
    let len = if typmod <= 0 || typmod as i64 > VARBITMAXLEN { 1 } else { typmod as usize };
    let mut r = VarBit::zeroed(len);
    for i in 0..len {
        // bit number counted from the least significant end
        let k = (len - 1 - i) as u32;
        let bit = if k >= width { a < 0 } else { (a >> k) & 1 == 1 };
        r.set(i, bit);
    }
    r
}

/// bittoint4() / bittoint8(): the bits as an unsigned number
fn to_int(v: &VarBit, width: usize) -> PgResult<i64> {
    if v.len > width {
        let msg = if width == 32 { "integer out of range" } else { "bigint out of range" };
        return Err(PgError::new(code::NUMERIC_VALUE_OUT_OF_RANGE, msg));
    }
    let mut x: u64 = 0;
    for b in v.bits() {
        x = (x << 1) | b as u64;
    }
    Ok(if width == 32 { x as u32 as i32 as i64 } else { x as i64 })
}

/// bitposition(): 1-based position of the first occurrence, 0 if none
fn position(s: &VarBit, sub: &VarBit) -> i32 {
    if s.len == 0 || sub.len > s.len {
        return 0;
    }
    if sub.len == 0 {
        return 1;
    }
    for start in 0..=(s.len - sub.len) {
        if (0..sub.len).all(|j| s.get(start + j) == sub.get(j)) {
            return start as i32 + 1;
        }
    }
    0
}

fn check_index(v: &VarBit, n: i32) -> PgResult<usize> {
    if n < 0 || n as usize >= v.len {
        return Err(PgError::new(code::ARRAY_SUBSCRIPT_ERROR, format!("bit index {n} out of valid range (0..{})", v.len as i64 - 1)));
    }
    Ok(n as usize)
}

/// The varbit.c functions, by prosrc
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BitOp {
    Cat,
    And,
    Or,
    Xor,
    Not,
    ShiftLeft,
    ShiftRight,
    Length,
    OctetLength,
    BitCount,
    GetBit,
    SetBit,
    Substr,
    SubstrNoLen,
    Overlay,
    OverlayNoLen,
    Position,
    Cmp,
}

pub fn call(op: BitOp, a: &[Datum]) -> PgResult<Datum> {
    // every varbit.c function is strict
    if a.iter().any(|d| d.is_null()) {
        return Ok(Datum::Null);
    }
    let bit = |i: usize| -> &VarBit {
        match &a[i] {
            Datum::Bit(v) => v,
            other => panic!("bit argument expected, got {other:?}"),
        }
    };
    let int = |i: usize| a[i].as_i64().unwrap_or(0) as i32;
    let binary = |what: &str, f: fn(u8, u8) -> u8| -> PgResult<Datum> {
        let (x, y) = (bit(0), bit(1));
        if x.len != y.len {
            return Err(PgError::new(code::STRING_DATA_LENGTH_MISMATCH, format!("cannot {what} bit strings of different sizes")));
        }
        let bytes = x.bytes.iter().zip(&y.bytes).map(|(p, q)| f(*p, *q)).collect();
        Ok(datum(VarBit { len: x.len, bytes }))
    };
    Ok(match op {
        BitOp::Cat => datum(catenate(bit(0), bit(1))?),
        BitOp::And => return binary("AND", |p, q| p & q),
        BitOp::Or => return binary("OR", |p, q| p | q),
        BitOp::Xor => return binary("XOR", |p, q| p ^ q),
        BitOp::Not => {
            let v = bit(0);
            let mut r = VarBit { len: v.len, bytes: v.bytes.iter().map(|b| !b).collect() };
            r.pad();
            datum(r)
        }
        BitOp::ShiftLeft => datum(shift(bit(0), int(1), true)),
        BitOp::ShiftRight => datum(shift(bit(0), int(1), false)),
        BitOp::Length => Datum::Int4(bit(0).len as i32),
        BitOp::OctetLength => Datum::Int4(bit(0).bytes.len() as i32),
        BitOp::BitCount => Datum::Int8(bit(0).bytes.iter().map(|b| b.count_ones() as i64).sum()),
        BitOp::GetBit => {
            let v = bit(0);
            let i = check_index(v, int(1))?;
            Datum::Int4(v.get(i) as i32)
        }
        BitOp::SetBit => {
            let v = bit(0);
            let i = check_index(v, int(1))?;
            let nb = int(2);
            if nb != 0 && nb != 1 {
                return Err(PgError::new(code::INVALID_PARAMETER_VALUE, "new bit must be 0 or 1"));
            }
            let mut r = v.clone();
            r.set(i, nb == 1);
            datum(r)
        }
        BitOp::Substr => datum(substring(bit(0), int(1), Some(int(2)))?),
        BitOp::SubstrNoLen => datum(substring(bit(0), int(1), None)?),
        BitOp::Overlay => datum(overlay(bit(0), bit(1), int(2), int(3))?),
        BitOp::OverlayNoLen => datum(overlay(bit(0), bit(1), int(2), bit(1).len as i32)?),
        BitOp::Position => Datum::Int4(position(bit(0), bit(1))),
        BitOp::Cmp => Datum::Int4(match bit_cmp(bit(0), bit(1)) {
            Ordering::Less => -1,
            Ordering::Equal => 0,
            Ordering::Greater => 1,
        }),
    })
}

/// The casts between the bit types and the integers (bitfromint4,
/// bitfromint8, bittoint4, bittoint8)
pub fn from_int4(a: i32, typmod: i32) -> VarBit {
    from_int(a as i64, 32, typmod)
}
pub fn from_int8(a: i64, typmod: i32) -> VarBit {
    from_int(a, 64, typmod)
}
pub fn to_int4(v: &VarBit) -> PgResult<i32> {
    Ok(to_int(v, 32)? as i32)
}
pub fn to_int8(v: &VarBit) -> PgResult<i64> {
    to_int(v, 64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn io_and_ops() {
        let v = bit_in("b10110", -1).unwrap();
        assert_eq!(varbit_out(&v), "10110");
        assert_eq!(varbit_out(&bit_in("x1F", -1).unwrap()), "00011111");
        assert_eq!(varbit_out(&shift(&v, 2, true)), "11000");
        assert_eq!(varbit_out(&shift(&v, 2, false)), "00101");
        assert_eq!(varbit_out(&from_int4(-1, 40))[..8], *"11111111");
        assert_eq!(to_int4(&bit_in("101", -1).unwrap()).unwrap(), 5);
        assert_eq!(position(&v, &bit_in("11", -1).unwrap()), 3);
        assert_eq!(varbit_out(&overlay(&v, &bit_in("00", -1).unwrap(), 2, 2).unwrap()), "10010");
    }
}
