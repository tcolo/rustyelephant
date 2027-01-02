//! Port of src/backend/utils/adt/{uuid,network,mac,mac8,cash,xid,xid8funcs,
//! tid,pg_lsn,oid8}.c, inet_net_pton.c, inet_cidr_ntop.c and
//! src/port/inet_net_ntop.c (PostgreSQL 19.0): the types whose values are a
//! few bytes, uuid, inet, cidr, macaddr, macaddr8, money, xid, xid8, cid,
//! tid, pg_lsn, oid8 and the snapshot types. money is as in the locale C.
//!
//! Portions Copyright (c) 1996-2026, PostgreSQL Global Development Group
//! Portions Copyright (c) 1994, Regents of the University of California
//! The parsing and printing of addresses is based on ISC code:
//! Copyright (c) 2004 by Internet Systems Consortium, Inc. ("ISC")
//! Copyright (c) 1996,1999 by Internet Software Consortium.

use crate::error::{PgError, PgResult, code};
use crate::numeric::Numeric;
use crate::types::Datum;
use std::cmp::Ordering;
use std::sync::Arc;

/// The types, with their pg_type oids
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BasicType {
    Uuid = 2950,
    Inet = 869,
    Cidr = 650,
    MacAddr = 829,
    MacAddr8 = 774,
    Money = 790,
    Xid = 28,
    Cid = 29,
    Xid8 = 5069,
    Oid8 = 6437,
    Tid = 27,
    PgLsn = 3220,
    Snapshot = 5038,
    TxidSnapshot = 2970,
}

use BasicType as T;

impl BasicType {
    pub const ALL: [BasicType; 14] = [T::Uuid, T::Inet, T::Cidr, T::MacAddr, T::MacAddr8, T::Money, T::Xid, T::Cid, T::Xid8, T::Oid8, T::Tid, T::PgLsn, T::Snapshot, T::TxidSnapshot];

    pub fn oid(self) -> u32 {
        self as u32
    }

    pub fn from_oid(oid: u32) -> Option<BasicType> {
        Self::ALL.into_iter().find(|t| t.oid() == oid)
    }

    pub fn array_oid(self) -> u32 {
        crate::pgcat::get_array_type(self.oid())
    }

    pub fn name(self) -> &'static str {
        match self {
            T::Uuid => "uuid",
            T::Inet => "inet",
            T::Cidr => "cidr",
            T::MacAddr => "macaddr",
            T::MacAddr8 => "macaddr8",
            T::Money => "money",
            T::Xid => "xid",
            T::Cid => "cid",
            T::Xid8 => "xid8",
            T::Oid8 => "oid8",
            T::Tid => "tid",
            T::PgLsn => "pg_lsn",
            T::Snapshot => "pg_snapshot",
            T::TxidSnapshot => "txid_snapshot",
        }
    }

    pub fn array_name(self) -> &'static str {
        crate::pgcat::type_row(self.array_oid()).map_or("???", |r| r.name)
    }

    /// Has it an operator class for btree?
    pub fn has_order(self) -> bool {
        !matches!(self, T::Xid | T::Cid | T::Snapshot | T::TxidSnapshot)
    }

    pub fn has_hash(self) -> bool {
        !matches!(self, T::Snapshot | T::TxidSnapshot)
    }
}

/// An address of inet or cidr
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Inet {
    pub v6: bool,
    pub bits: u8,
    pub cidr: bool,
    pub addr: [u8; 16],
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Snapshot {
    pub xmin: u64,
    pub xmax: u64,
    pub xip: Vec<u64>,
    /// is it a txid_snapshot?
    pub old: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Basic {
    Uuid([u8; 16]),
    Inet(Inet),
    Mac([u8; 6]),
    Mac8([u8; 8]),
    Money(i64),
    Xid(u32),
    Cid(u32),
    Xid8(u64),
    Oid8(u64),
    Tid(u32, u16),
    Lsn(u64),
    Snapshot(Arc<Snapshot>),
}

pub fn type_of(v: &Basic) -> BasicType {
    match v {
        Basic::Uuid(_) => T::Uuid,
        Basic::Inet(i) => if i.cidr { T::Cidr } else { T::Inet },
        Basic::Mac(_) => T::MacAddr,
        Basic::Mac8(_) => T::MacAddr8,
        Basic::Money(_) => T::Money,
        Basic::Xid(_) => T::Xid,
        Basic::Cid(_) => T::Cid,
        Basic::Xid8(_) => T::Xid8,
        Basic::Oid8(_) => T::Oid8,
        Basic::Tid(..) => T::Tid,
        Basic::Lsn(_) => T::PgLsn,
        Basic::Snapshot(s) => if s.old { T::TxidSnapshot } else { T::Snapshot },
    }
}

/// How long it is in PostgreSQL, and its alignment (None: a varlena, whose
/// length is without the header)
pub fn size(v: &Basic) -> (usize, Option<usize>) {
    match v {
        Basic::Uuid(_) => (16, Some(1)),
        Basic::Inet(i) => (i.size() + 2, None),
        Basic::Mac(_) => (6, Some(4)),
        Basic::Mac8(_) => (8, Some(4)),
        Basic::Xid(_) | Basic::Cid(_) => (4, Some(4)),
        Basic::Tid(..) => (6, Some(2)),
        Basic::Snapshot(s) => (20 + 8 * s.xip.len(), None),
        _ => (8, Some(8)),
    }
}

impl Inet {
    fn size(&self) -> usize {
        if self.v6 { 16 } else { 4 }
    }
    fn max_bits(&self) -> u8 {
        if self.v6 { 128 } else { 32 }
    }
    /// PGSQL_AF_INET, PGSQL_AF_INET6
    fn family(&self) -> u8 {
        if self.v6 { 3 } else { 2 }
    }
    fn bytes(&self) -> &[u8] {
        &self.addr[..self.size()]
    }
}

pub fn cmp(a: &Basic, b: &Basic) -> Ordering {
    match (a, b) {
        (Basic::Uuid(x), Basic::Uuid(y)) => x.cmp(y),
        (Basic::Inet(x), Basic::Inet(y)) => network_cmp(x, y),
        (Basic::Mac(x), Basic::Mac(y)) => x.cmp(y),
        (Basic::Mac8(x), Basic::Mac8(y)) => x.cmp(y),
        (Basic::Money(x), Basic::Money(y)) => x.cmp(y),
        (Basic::Xid(x), Basic::Xid(y)) | (Basic::Cid(x), Basic::Cid(y)) => x.cmp(y),
        (Basic::Xid8(x), Basic::Xid8(y)) | (Basic::Oid8(x), Basic::Oid8(y)) | (Basic::Lsn(x), Basic::Lsn(y)) => x.cmp(y),
        (Basic::Tid(a, b), Basic::Tid(c, d)) => (a, b).cmp(&(c, d)),
        (Basic::Snapshot(x), Basic::Snapshot(y)) => (x.xmin, x.xmax, &x.xip).cmp(&(y.xmin, y.xmax, &y.xip)),
        _ => type_of(a).oid().cmp(&type_of(b).oid()),
    }
}

/// The bytes that the hash functions take: equal for equal values
pub fn hash_key(v: &Basic) -> Hashed {
    match v {
        Basic::Uuid(u) => Hashed::Bytes(u.to_vec()),
        Basic::Inet(i) => {
            let mut b = vec![i.family(), i.bits];
            b.extend_from_slice(i.bytes());
            Hashed::Bytes(b)
        }
        Basic::Mac(m) => Hashed::Bytes(m.to_vec()),
        Basic::Mac8(m) => Hashed::Bytes(m.to_vec()),
        Basic::Xid(x) | Basic::Cid(x) => Hashed::Int4(*x),
        Basic::Money(x) => Hashed::Int8(*x),
        Basic::Xid8(x) | Basic::Oid8(x) | Basic::Lsn(x) => Hashed::Int8(*x as i64),
        // hashtid(): BlockIdData has the high half first
        Basic::Tid(b, o) => Hashed::Bytes([((b >> 16) as u16).to_le_bytes(), (*b as u16).to_le_bytes(), o.to_le_bytes()].concat()),
        Basic::Snapshot(_) => Hashed::Bytes(send(v)),
    }
}

pub enum Hashed {
    Bytes(Vec<u8>),
    Int4(u32),
    Int8(i64),
}

// ----------------------------------------------------------------------
// Input
// ----------------------------------------------------------------------

fn invalid(ty: &str, s: &str) -> PgError {
    PgError::new(code::INVALID_TEXT_REPRESENTATION, format!("invalid input syntax for type {ty}: \"{s}\""))
}

fn out_of_range(ty: &str, s: &str) -> PgError {
    PgError::new(code::NUMERIC_VALUE_OUT_OF_RANGE, format!("value \"{s}\" is out of range for type {ty}"))
}

fn space(c: u8) -> bool {
    matches!(c, b' ' | b'\t'..=b'\r')
}

/// strtoul(s, &end, base): the value, where it ends, and whether it was too
/// large; None if there is no number
fn strtoul(s: &[u8], base: u32) -> Option<(u64, usize, bool)> {
    let mut i = s.iter().take_while(|c| space(**c)).count();
    let neg = s.get(i) == Some(&b'-');
    i += matches!(s.get(i), Some(b'-' | b'+')) as usize;
    let digit = |i: usize, base: u32| s.get(i).and_then(|c| (*c as char).to_digit(base)).map(u64::from);
    let mut base = base;
    if matches!(base, 0 | 16) && s.get(i) == Some(&b'0') && matches!(s.get(i + 1), Some(b'x' | b'X')) && digit(i + 2, 16).is_some() {
        i += 2;
        base = 16;
    } else if base == 0 {
        base = if s.get(i) == Some(&b'0') { 8 } else { 10 };
    }
    let start = i;
    let (mut v, mut over) = (0u64, false);
    while let Some(d) = digit(i, base) {
        match v.checked_mul(u64::from(base)).and_then(|v| v.checked_add(d)) {
            Some(n) => v = n,
            None => over = true,
        }
        i += 1;
    }
    if i == start {
        return None;
    }
    Some((if over { u64::MAX } else if neg { v.wrapping_neg() } else { v }, i, over))
}

/// uint64in_subr()
fn uint64in(s: &str, ty: &str) -> PgResult<u64> {
    let b = s.as_bytes();
    let (v, end, over) = strtoul(b, 0).ok_or_else(|| invalid(ty, s))?;
    if over {
        return Err(out_of_range(ty, s));
    }
    if !b[end..].iter().all(|c| space(*c)) {
        return Err(invalid(ty, s));
    }
    Ok(v)
}

/// uint32in_subr()
/// oidin()
pub fn oidin(s: &str) -> PgResult<u32> {
    uint32in(s, "oid")
}

fn uint32in(s: &str, ty: &str) -> PgResult<u32> {
    let v = uint64in(s, ty)?;
    let r = v as u32;
    if v != u64::from(r) && v != r as i32 as i64 as u64 {
        return Err(out_of_range(ty, s));
    }
    Ok(r)
}

/// string_to_uuid()
fn uuid_in(source: &str) -> PgResult<[u8; 16]> {
    let bad = || invalid("uuid", source);
    let s = source.as_bytes();
    let braces = s.first() == Some(&b'{');
    let mut i = braces as usize;
    let mut out = [0; 16];
    for (k, o) in out.iter_mut().enumerate() {
        let hex = |i: usize| s.get(i).and_then(|c| (*c as char).to_digit(16));
        *o = (hex(i).ok_or_else(bad)? << 4 | hex(i + 1).ok_or_else(bad)?) as u8;
        i += 2;
        if s.get(i) == Some(&b'-') && k % 2 == 1 && k < 15 {
            i += 1;
        }
    }
    if braces {
        if s.get(i) != Some(&b'}') {
            return Err(bad());
        }
        i += 1;
    }
    if i != s.len() { Err(bad()) } else { Ok(out) }
}

/// The digits at `i`, and a value of them that is not above `max`
fn decimal(s: &[u8], i: &mut usize, max: u32) -> Option<u32> {
    let mut v = 0;
    let start = *i;
    while let Some(c) = s.get(*i).filter(|c| c.is_ascii_digit()) {
        v = v * 10 + u32::from(c - b'0');
        if v > max {
            return None;
        }
        *i += 1;
    }
    (*i > start).then_some(v)
}

/// inet_net_pton_ipv4()
fn ipv4_in(s: &[u8]) -> Option<([u8; 16], u8)> {
    let mut a = [0; 16];
    let (mut i, mut n) = (0, 0);
    while s.get(i).is_some_and(u8::is_ascii_digit) {
        let v = decimal(s, &mut i, 255)?;
        if n == 4 {
            return None;
        }
        a[n] = v as u8;
        n += 1;
        match s.get(i) {
            None | Some(b'/') => break,
            Some(b'.') => i += 1,
            _ => return None,
        }
    }
    let mut bits = None;
    if s.get(i) == Some(&b'/') && n > 0 {
        i += 1;
        bits = Some(decimal(s, &mut i, 32)?);
    }
    if i != s.len() || n == 0 {
        return None;
    }
    let bits = match bits {
        Some(b) => b,
        None if n == 4 => 32,
        None => return None,
    };
    if bits as usize / 8 > n {
        return None;
    }
    Some((a, bits as u8))
}

/// inet_cidr_pton_ipv4()
fn cidr4_in(s: &[u8]) -> Option<([u8; 16], u8)> {
    let mut a = [0; 16];
    let (mut i, mut n) = (0, 0);
    let mut put = |n: &mut usize, v: u8| -> Option<()> {
        if *n == 4 {
            return None;
        }
        a[*n] = v;
        *n += 1;
        Some(())
    };
    let hex = |i: usize| s.get(i).and_then(|c| (*c as char).to_digit(16)).map(|v| v as u8);
    if s.first() == Some(&b'0') && matches!(s.get(1), Some(b'x' | b'X')) && hex(2).is_some() {
        i = 2;
        while let Some(h) = hex(i) {
            i += 1;
            match hex(i) {
                Some(l) => {
                    i += 1;
                    put(&mut n, h << 4 | l)?;
                }
                None => put(&mut n, h << 4)?,
            }
        }
    } else {
        loop {
            let v = decimal(s, &mut i, 255)?;
            put(&mut n, v as u8)?;
            match s.get(i) {
                None | Some(b'/') => break,
                Some(b'.') => i += 1,
                _ => return None,
            }
        }
    }
    let mut bits = None;
    if s.get(i) == Some(&b'/') {
        i += 1;
        bits = Some(decimal(s, &mut i, 32)?);
    }
    if i != s.len() {
        return None;
    }
    // if no CIDR spec was given, infer width from net class
    let bits = bits.unwrap_or_else(|| {
        let b = match a[0] {
            240.. => 32,
            224.. => 8,
            192.. => 24,
            128.. => 16,
            _ => 8,
        }
        .max(n as u32 * 8);
        // class D multicast
        if b == 8 && a[0] == 224 { 4 } else { b }
    });
    Some((a, bits as u8))
}

/// getbits()
fn getbits(s: &[u8]) -> Option<u8> {
    if s.is_empty() || (s.len() > 1 && s[0] == b'0') {
        return None;
    }
    let mut i = 0;
    let v = decimal(s, &mut i, 128)?;
    (i == s.len()).then_some(v as u8)
}

/// getv4()
fn getv4(s: &[u8]) -> Option<([u8; 4], Option<u8>)> {
    let mut a = [0; 4];
    let (mut val, mut n, mut at) = (0u32, 0, 0);
    for (i, &c) in s.iter().enumerate() {
        if c.is_ascii_digit() {
            // no leading zeros
            if n != 0 && val == 0 {
                return None;
            }
            n += 1;
            val = val * 10 + u32::from(c - b'0');
            if val > 255 {
                return None;
            }
        } else if c == b'.' || c == b'/' {
            if at > 3 {
                return None;
            }
            a[at] = val as u8;
            at += 1;
            if c == b'/' {
                return getbits(&s[i + 1..]).map(|b| (a, Some(b)));
            }
            (val, n) = (0, 0);
        } else {
            return None;
        }
    }
    if n == 0 || at > 3 {
        return None;
    }
    a[at] = val as u8;
    Some((a, None))
}

/// inet_cidr_pton_ipv6()
fn ipv6_in(s: &[u8]) -> Option<([u8; 16], u8)> {
    let mut tmp = [0u8; 16];
    let (mut tp, mut colon) = (0usize, None);
    let mut i = 0;
    // leading :: requires some special handling
    if s.first() == Some(&b':') {
        i = 1;
        if s.get(1) != Some(&b':') {
            return None;
        }
    }
    let (mut tok, mut saw, mut val, mut digits, mut bits) = (i, false, 0u32, 0, 128);
    while let Some(&c) = s.get(i) {
        i += 1;
        if let Some(d) = (c as char).to_digit(16) {
            val = val << 4 | d;
            digits += 1;
            if digits > 4 {
                return None;
            }
            saw = true;
            continue;
        }
        if c == b':' {
            tok = i;
            if !saw {
                if colon.is_some() {
                    return None;
                }
                colon = Some(tp);
                continue;
            } else if i == s.len() || tp + 2 > 16 {
                return None;
            }
            tmp[tp..tp + 2].copy_from_slice(&(val as u16).to_be_bytes());
            tp += 2;
            (saw, digits, val) = (false, 0, 0);
            continue;
        }
        if c == b'.' && tp + 4 <= 16 {
            if let Some((a, b)) = getv4(&s[tok..]) {
                tmp[tp..tp + 4].copy_from_slice(&a);
                tp += 4;
                saw = false;
                bits = b.unwrap_or(bits);
                break;
            }
        }
        if c == b'/' {
            bits = getbits(&s[i..])?;
            break;
        }
        return None;
    }
    if saw {
        if tp + 2 > 16 {
            return None;
        }
        tmp[tp..tp + 2].copy_from_slice(&(val as u16).to_be_bytes());
        tp += 2;
    }
    if let Some(c) = colon {
        // Since some memmove()'s erroneously fail to handle overlapping regions, ...
        if tp == 16 {
            return None;
        }
        let n = tp - c;
        tmp.copy_within(c..tp, 16 - n);
        tmp[c..16 - n].fill(0);
        tp = 16;
    }
    (tp == 16).then_some((tmp, bits))
}

/// addressOK(): are all bits right of the mask zero?
fn address_ok(a: &Inet) -> bool {
    cidr_set_masklen(a, a.bits).addr == a.addr
}

/// network_in()
pub fn network_in(s: &str, cidr: bool) -> PgResult<Inet> {
    let v6 = s.contains(':');
    let b = s.as_bytes();
    let r = if v6 { ipv6_in(b) } else if cidr { cidr4_in(b) } else { ipv4_in(b) };
    let (addr, bits) = r.ok_or_else(|| invalid(if cidr { "cidr" } else { "inet" }, s))?;
    let a = Inet { v6, bits, cidr, addr };
    if cidr && !address_ok(&a) {
        return Err(PgError::new(code::INVALID_TEXT_REPRESENTATION, format!("invalid cidr value: \"{s}\"")).with_detail("Value has bits set to right of mask."));
    }
    Ok(a)
}

/// One of the formats of macaddr_in(): `width` digits at most for each
/// octet, and what stands after which octet
fn mac_format(s: &[u8], width: usize, seps: &[u8; 5]) -> Option<[i64; 6]> {
    let mut out = [0; 6];
    let mut i = 0;
    for (k, o) in out.iter_mut().enumerate() {
        // %x skips white space, and takes a sign and 0x
        i += s[i..].iter().take_while(|c| space(**c)).count();
        let end = s.len().min(i.saturating_add(width));
        let (v, n, _) = strtoul(&s[i..end], 16)?;
        *o = i64::from(v as u32 as i32);
        i += n;
        if k < 5 && seps[k] != 0 {
            if s.get(i) != Some(&seps[k]) {
                return None;
            }
            i += 1;
        }
    }
    s[i..].iter().all(|c| space(*c)).then_some(out)
}

fn macaddr_in(s: &str) -> PgResult<[u8; 6]> {
    const ANY: usize = usize::MAX;
    let b = s.as_bytes();
    let v = mac_format(b, ANY, b":::::")
        .or_else(|| mac_format(b, ANY, b"-----"))
        .or_else(|| mac_format(b, 2, b"\0\0:\0\0"))
        .or_else(|| mac_format(b, 2, b"\0\0-\0\0"))
        .or_else(|| mac_format(b, 2, b"\0.\0.\0"))
        .or_else(|| mac_format(b, 2, b"\0-\0-\0"))
        .or_else(|| mac_format(b, 2, b"\0\0\0\0\0"))
        .ok_or_else(|| invalid("macaddr", s))?;
    if v.iter().any(|x| !(0..=255).contains(x)) {
        return Err(PgError::new(code::NUMERIC_VALUE_OUT_OF_RANGE, format!("invalid octet value in \"macaddr\" value: \"{s}\"")));
    }
    Ok(v.map(|x| x as u8))
}

fn macaddr8_in(str: &str) -> PgResult<[u8; 8]> {
    let bad = || invalid("macaddr8", str);
    let s = str.as_bytes();
    let mut i = s.iter().take_while(|c| space(**c)).count();
    let mut a = [0u8; 8];
    let (mut count, mut spacer) = (0, None);
    while i + 1 < s.len() {
        count += 1;
        let hex = |i: usize| (s[i] as char).to_digit(16);
        if count > 8 {
            return Err(bad());
        }
        a[count - 1] = (hex(i).ok_or_else(bad)? << 4 | hex(i + 1).ok_or_else(bad)?) as u8;
        i += 2;
        if let Some(c @ (b':' | b'-' | b'.')) = s.get(i) {
            if *spacer.get_or_insert(*c) != *c {
                return Err(bad());
            }
            i += 1;
        }
        // allow trailing whitespace after if we have 6 or 8 sections
        if (count == 6 || count == 8) && s.get(i).is_some_and(|c| space(*c)) {
            i += s[i..].iter().take_while(|c| space(**c)).count();
            if i < s.len() {
                return Err(bad());
            }
        }
    }
    match count {
        6 => Ok([a[0], a[1], a[2], 0xff, 0xfe, a[3], a[4], a[5]]),
        8 => Ok(a),
        _ => Err(bad()),
    }
}

/// cash_in(), in the locale C
fn cash_in(str: &str) -> PgResult<i64> {
    let over = || out_of_range("money", str);
    let s = str.as_bytes();
    let mut i = 0;
    let spaces = |i: &mut usize| *i += s[*i..].iter().take_while(|c| space(**c)).count();
    let eat = |i: &mut usize, c: u8| {
        let is = s.get(*i) == Some(&c);
        *i += is as usize;
        is
    };
    let digit = |i: usize| s.get(i).filter(|c| c.is_ascii_digit()).map(|c| i64::from(c - b'0'));
    let mut neg = false;
    spaces(&mut i);
    eat(&mut i, b'$');
    spaces(&mut i);
    if eat(&mut i, b'-') || eat(&mut i, b'(') {
        neg = true;
    } else {
        eat(&mut i, b'+');
    }
    spaces(&mut i);
    eat(&mut i, b'$');
    spaces(&mut i);
    // the value is built as a negative number
    let (mut v, mut dec, mut dot) = (0i64, 0, false);
    while let Some(&c) = s.get(i) {
        if let Some(d) = digit(i).filter(|_| !dot || dec < 2) {
            v = v.checked_mul(10).and_then(|v| v.checked_sub(d)).ok_or_else(over)?;
            dec += dot as i32;
        } else if c == b'.' && !dot {
            dot = true;
        } else if c != b',' {
            break;
        }
        i += 1;
    }
    // round off if there's another digit
    if digit(i).is_some_and(|d| d >= 5) {
        v = v.checked_sub(1).ok_or_else(over)?;
    }
    for _ in dec..2 {
        v = v.checked_mul(10).ok_or_else(over)?;
    }
    while digit(i).is_some() {
        i += 1;
    }
    while let Some(&c) = s.get(i) {
        match c {
            b'-' => neg = true,
            b')' | b'+' | b'$' => {}
            c if space(c) => {}
            _ => return Err(invalid("money", str)),
        }
        i += 1;
    }
    if neg { Ok(v) } else { v.checked_neg().ok_or_else(over) }
}

fn tid_in(str: &str) -> PgResult<(u32, u16)> {
    let bad = || invalid("tid", str);
    let s = str.as_bytes();
    let mut coord = vec![];
    for (i, c) in s.iter().enumerate() {
        if coord.len() == 2 || *c == b')' {
            break;
        }
        if *c == b',' || (*c == b'(' && coord.is_empty()) {
            coord.push(i + 1);
        }
    }
    let [a, b] = coord[..] else { return Err(bad()) };
    // (without digits, the end is where it began)
    let (v, n, over) = strtoul(&s[a..], 10).unwrap_or((0, 0, false));
    if over || s.get(a + n) != Some(&b',') {
        return Err(bad());
    }
    let block = v as u32;
    if v != u64::from(block) && v != block as i32 as i64 as u64 {
        return Err(bad());
    }
    let (v, n, over) = strtoul(&s[b..], 10).unwrap_or((0, 0, false));
    if over || s.get(b + n) != Some(&b')') || v > 0xffff {
        return Err(bad());
    }
    Ok((block, v as u16))
}

pub(crate) fn lsn_in(str: &str) -> PgResult<u64> {
    let part = |s: &str| (1..=8).contains(&s.len()).then_some(s).filter(|s| s.bytes().all(|c| c.is_ascii_hexdigit())).and_then(|s| u64::from_str_radix(s, 16).ok());
    str.split_once('/').and_then(|(a, b)| Some(part(a)? << 32 | part(b)?)).ok_or_else(|| invalid("pg_lsn", str))
}

/// parse_snapshot()
fn snapshot_in(str: &str, old: bool) -> PgResult<Snapshot> {
    let bad = || invalid("pg_snapshot", str);
    let s = str.as_bytes();
    let mut i = 0;
    let next = |i: &mut usize| {
        let (v, n, _) = strtoul(&s[*i..], 10).unwrap_or((0, 0, false));
        *i += n;
        v
    };
    let xmin = next(&mut i);
    if s.get(i) != Some(&b':') {
        return Err(bad());
    }
    i += 1;
    let xmax = next(&mut i);
    if s.get(i) != Some(&b':') {
        return Err(bad());
    }
    i += 1;
    // (FullTransactionIdIsValid() looks at the lower half)
    if xmin as u32 == 0 || xmax as u32 == 0 || xmax < xmin {
        return Err(bad());
    }
    let (mut xip, mut last) = (vec![], 0);
    while i < s.len() {
        let v = next(&mut i);
        if v < xmin || v >= xmax || v < last {
            return Err(bad());
        }
        if v != last {
            xip.push(v);
        }
        last = v;
        match s.get(i) {
            Some(b',') => i += 1,
            None => {}
            _ => return Err(bad()),
        }
    }
    Ok(Snapshot { xmin, xmax, xip, old })
}

/// The input functions
pub fn input(ty: BasicType, s: &str) -> PgResult<Datum> {
    Ok(Datum::Basic(match ty {
        T::Uuid => Basic::Uuid(uuid_in(s)?),
        T::Inet => Basic::Inet(network_in(s, false)?),
        T::Cidr => Basic::Inet(network_in(s, true)?),
        T::MacAddr => Basic::Mac(macaddr_in(s)?),
        T::MacAddr8 => Basic::Mac8(macaddr8_in(s)?),
        T::Money => Basic::Money(cash_in(s)?),
        T::Xid => Basic::Xid(uint32in(s, "xid")?),
        T::Cid => Basic::Cid(uint32in(s, "cid")?),
        T::Xid8 => Basic::Xid8(uint64in(s, "xid8")?),
        T::Oid8 => Basic::Oid8(uint64in(s, "oid8")?),
        T::Tid => {
            let (b, o) = tid_in(s)?;
            Basic::Tid(b, o)
        }
        T::PgLsn => Basic::Lsn(lsn_in(s)?),
        T::Snapshot | T::TxidSnapshot => Basic::Snapshot(Arc::new(snapshot_in(s, ty == T::TxidSnapshot)?)),
    }))
}

// ----------------------------------------------------------------------
// Output
// ----------------------------------------------------------------------

/// pg_inet_net_ntop()
fn net_ntop(a: &Inet, bits: u8) -> String {
    let dotted = |b: &[u8]| b.iter().map(u8::to_string).collect::<Vec<_>>().join(".");
    let mut out = String::new();
    if !a.v6 {
        out = dotted(&a.addr[..4]);
    } else {
        let words: Vec<u16> = a.addr.chunks(2).map(|w| u16::from_be_bytes([w[0], w[1]])).collect();
        // the longest run of zeros, the first of several
        let (mut base, mut len) = (0, 0);
        let mut i = 0;
        while i < 8 {
            let n = words[i..].iter().take_while(|w| **w == 0).count();
            if n > len {
                (base, len) = (i, n);
            }
            i += n.max(1);
        }
        if len < 2 {
            (base, len) = (8, 0);
        }
        for i in 0..8 {
            if (base..base + len).contains(&i) {
                if i == base {
                    out.push(':');
                }
                continue;
            }
            if i != 0 {
                out.push(':');
            }
            // is this address an encapsulated IPv4?
            if i == 6 && base == 0 && (len == 6 || (len == 7 && words[7] != 1) || (len == 5 && words[5] == 0xffff)) {
                out.push_str(&dotted(&a.addr[12..]));
                break;
            }
            out.push_str(&format!("{:x}", words[i]));
        }
        if len > 0 && base + len == 8 {
            out.push(':');
        }
    }
    if bits != a.max_bits() {
        out.push_str(&format!("/{bits}"));
    }
    out
}

/// pg_inet_cidr_ntop()
fn cidr_ntop(a: &Inet) -> String {
    let bits = a.bits;
    if !a.v6 {
        let mut parts: Vec<String> = a.addr[..bits as usize / 8].iter().map(u8::to_string).collect();
        if bits == 0 {
            parts.push("0".into());
        }
        let b = bits % 8;
        if b > 0 {
            parts.push((a.addr[bits as usize / 8] & (0xffu8 << (8 - b))).to_string());
        }
        return format!("{}/{bits}", parts.join("."));
    }
    let mut out = String::new();
    if bits == 0 {
        out.push_str("::");
    } else {
        let s = cidr_set_masklen(a, bits).addr;
        // how many words we need to display in output
        let words = (bits as usize).div_ceil(16).max(2);
        // (the state of the C loop: the length of a run is not reset where
        // a shorter one than the best ends)
        let (mut zero_s, mut zero_l, mut tmp_s, mut tmp_l) = (0, 0, 0, 0);
        for i in 0..words {
            if s[2 * i] | s[2 * i + 1] == 0 {
                if tmp_l == 0 {
                    tmp_s = i;
                }
                tmp_l += 1;
            } else if tmp_l > 0 && zero_l < tmp_l {
                (zero_s, zero_l) = (tmp_s, tmp_l);
                tmp_l = 0;
            }
        }
        if tmp_l > 0 && zero_l < tmp_l {
            (zero_s, zero_l) = (tmp_s, tmp_l);
        }
        let v4 = zero_l != words && zero_s == 0 && (zero_l == 6 || (zero_l == 5 && s[10] == 0xff && s[11] == 0xff) || (zero_l == 7 && s[14] != 0 && s[15] != 1));
        let mut at = 0;
        for p in 0..words {
            if zero_l != 0 && p >= zero_s && p < zero_s + zero_l {
                if p == zero_s {
                    out.push(':');
                }
                if p == words - 1 {
                    out.push(':');
                }
                at += 2;
                continue;
            }
            if v4 && p > 5 {
                out.push(if p == 6 { ':' } else { '.' });
                out.push_str(&s[at].to_string());
                at += 1;
                // we can potentially drop the last octet
                if p != 7 || bits > 120 {
                    out.push('.');
                    out.push_str(&s[at].to_string());
                    at += 1;
                }
            } else {
                if !out.is_empty() {
                    out.push(':');
                }
                out.push_str(&format!("{:x}", u16::from_be_bytes([s[at], s[at + 1]])));
                at += 2;
            }
        }
    }
    format!("{out}/{bits}")
}

fn network_out(a: &Inet) -> String {
    let mut s = net_ntop(a, a.bits);
    if a.cidr && !s.contains('/') {
        s.push_str(&format!("/{}", a.bits));
    }
    s
}

fn hex(b: &[u8], sep: &str) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect::<Vec<_>>().join(sep)
}

/// cash_out(), in the locale C
fn cash_out(v: i64) -> String {
    let u = v.unsigned_abs();
    let whole = (u / 100).to_string();
    let mut out = String::from(if v < 0 { "-$" } else { "$" });
    for (i, c) in whole.chars().enumerate() {
        if i > 0 && (whole.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(c);
    }
    out.push_str(&format!(".{:02}", u % 100));
    out
}

/// The output functions
pub fn output(v: &Basic) -> String {
    match v {
        Basic::Uuid(u) => [&u[..4], &u[4..6], &u[6..8], &u[8..10], &u[10..]].map(|p| hex(p, "")).join("-"),
        Basic::Inet(i) => network_out(i),
        Basic::Mac(m) => hex(m, ":"),
        Basic::Mac8(m) => hex(m, ":"),
        Basic::Money(m) => cash_out(*m),
        Basic::Xid(x) | Basic::Cid(x) => x.to_string(),
        Basic::Xid8(x) | Basic::Oid8(x) => x.to_string(),
        Basic::Tid(b, o) => format!("({b},{o})"),
        Basic::Lsn(l) => format!("{:X}/{:08X}", l >> 32, l & 0xffff_ffff),
        Basic::Snapshot(s) => format!("{}:{}:{}", s.xmin, s.xmax, s.xip.iter().map(u64::to_string).collect::<Vec<_>>().join(",")),
    }
}

/// The send functions
pub fn send(v: &Basic) -> Vec<u8> {
    match v {
        Basic::Uuid(u) => u.to_vec(),
        Basic::Inet(i) => {
            let mut b = vec![i.family(), i.bits, i.cidr as u8, i.size() as u8];
            b.extend_from_slice(i.bytes());
            b
        }
        Basic::Mac(m) => m.to_vec(),
        Basic::Mac8(m) => m.to_vec(),
        Basic::Money(m) => m.to_be_bytes().to_vec(),
        Basic::Xid(x) | Basic::Cid(x) => x.to_be_bytes().to_vec(),
        Basic::Xid8(x) | Basic::Oid8(x) | Basic::Lsn(x) => x.to_be_bytes().to_vec(),
        Basic::Tid(b, o) => [&b.to_be_bytes()[..], &o.to_be_bytes()].concat(),
        Basic::Snapshot(s) => {
            let mut b = (s.xip.len() as i32).to_be_bytes().to_vec();
            [s.xmin, s.xmax].iter().chain(&s.xip).for_each(|x| b.extend_from_slice(&x.to_be_bytes()));
            b
        }
    }
}

/// The receive functions
pub fn recv(ty: BasicType, b: &[u8]) -> PgResult<Datum> {
    let bad = |m: &str| PgError::new("22P03", m.to_string());
    fn all<const N: usize>(b: &[u8]) -> PgResult<[u8; N]> {
        if b.len() > N {
            return Err(PgError::new("22P03", "incorrect binary data format"));
        }
        b.try_into().map_err(|_| PgError::new("08P01", "insufficient data left in message"))
    }
    Ok(Datum::Basic(match ty {
        T::Uuid => Basic::Uuid(all(b)?),
        T::Inet | T::Cidr => {
            let name = ty.name();
            let [family, bits, _, len, rest @ ..] = b else { return Err(PgError::new("08P01", "no data left in message")) };
            if !matches!(family, 2 | 3) {
                return Err(bad(&format!("invalid address family in external \"{name}\" value")));
            }
            let mut a = Inet { v6: *family == 3, bits: *bits, cidr: ty == T::Cidr, addr: [0; 16] };
            if *bits > a.max_bits() {
                return Err(bad(&format!("invalid bits in external \"{name}\" value")));
            }
            if *len as usize != a.size() || rest.len() < a.size() {
                return Err(bad(&format!("invalid length in external \"{name}\" value")));
            }
            let n = a.size();
            a.addr[..n].copy_from_slice(&rest[..n]);
            if a.cidr && !address_ok(&a) {
                return Err(bad("invalid external \"cidr\" value").with_detail("Value has bits set to right of mask."));
            }
            Basic::Inet(a)
        }
        T::MacAddr => Basic::Mac(all(b)?),
        // (six bytes are a MAC-48 address)
        T::MacAddr8 if b.len() == 6 => Basic::Mac8([b[0], b[1], b[2], 0xff, 0xfe, b[3], b[4], b[5]]),
        T::MacAddr8 => Basic::Mac8(all(b)?),
        T::Money => Basic::Money(i64::from_be_bytes(all(b)?)),
        T::Xid => Basic::Xid(u32::from_be_bytes(all(b)?)),
        T::Cid => Basic::Cid(u32::from_be_bytes(all(b)?)),
        T::Xid8 => Basic::Xid8(u64::from_be_bytes(all(b)?)),
        T::Oid8 => Basic::Oid8(u64::from_be_bytes(all(b)?)),
        T::PgLsn => Basic::Lsn(u64::from_be_bytes(all(b)?)),
        T::Tid => {
            let v: [u8; 6] = all(b)?;
            Basic::Tid(u32::from_be_bytes([v[0], v[1], v[2], v[3]]), u16::from_be_bytes([v[4], v[5]]))
        }
        T::Snapshot | T::TxidSnapshot => {
            let wrong = || bad("invalid external pg_snapshot data");
            let n = b.get(..4).ok_or_else(wrong)?;
            let n = i32::from_be_bytes(n.try_into().expect("four"));
            let v: Vec<u64> = b[4..].chunks_exact(8).map(|c| u64::from_be_bytes(c.try_into().expect("eight"))).collect();
            if n < 0 || v.len() != n as usize + 2 || v[0] as u32 == 0 || v[1] as u32 == 0 || v[1] < v[0] {
                return Err(wrong());
            }
            let (xmin, xmax) = (v[0], v[1]);
            let mut xip = v[2..].to_vec();
            if xip.windows(2).any(|w| w[1] < w[0]) || xip.iter().any(|x| *x < xmin || *x > xmax) {
                return Err(wrong());
            }
            xip.dedup();
            Basic::Snapshot(Arc::new(Snapshot { xmin, xmax, xip, old: ty == T::TxidSnapshot }))
        }
    }))
}

// ----------------------------------------------------------------------
// network.c
// ----------------------------------------------------------------------

/// bitncmp()
fn bitncmp(l: &[u8], r: &[u8], n: u8) -> Ordering {
    let b = n as usize / 8;
    l[..b].cmp(&r[..b]).then_with(|| match n % 8 {
        0 => Ordering::Equal,
        k => (l[b] >> (8 - k)).cmp(&(r[b] >> (8 - k))),
    })
}

fn network_cmp(a: &Inet, b: &Inet) -> Ordering {
    if a.v6 != b.v6 {
        return a.v6.cmp(&b.v6);
    }
    bitncmp(&a.addr, &b.addr, a.bits.min(b.bits)).then(a.bits.cmp(&b.bits)).then_with(|| a.addr.cmp(&b.addr))
}

/// cidr_set_masklen_internal()
fn cidr_set_masklen(a: &Inet, bits: u8) -> Inet {
    let mask = u128::MAX.checked_shl(128 - u32::from(bits)).unwrap_or(0);
    Inet { v6: a.v6, bits, cidr: true, addr: (u128::from_be_bytes(a.addr) & mask).to_be_bytes() }
}

/// (the hostmask in the first bytes)
fn hostmask(a: &Inet) -> [u8; 16] {
    let all = if a.v6 { u128::MAX } else { !(u128::MAX >> 32) };
    (all & u128::MAX.checked_shr(u32::from(a.bits)).unwrap_or(0)).to_be_bytes()
}

/// network_sub() and its relatives: is `a` in `b`?
fn subnet(a: &Inet, b: &Inet, equal: bool) -> bool {
    a.v6 == b.v6 && (if equal { a.bits >= b.bits } else { a.bits > b.bits }) && bitncmp(&a.addr, &b.addr, b.bits).is_eq()
}

pub fn contained(a: &Inet, b: &Inet, equal: bool) -> bool {
    subnet(a, b, equal)
}

pub fn overlap(a: &Inet, b: &Inet) -> bool {
    a.v6 == b.v6 && bitncmp(&a.addr, &b.addr, a.bits.min(b.bits)).is_eq()
}

/// The smallest network that both are in (inet_gist_union()); None: they are
/// of two families
pub fn joined(a: &Inet, b: &Inet) -> Option<Inet> {
    (a.v6 == b.v6).then(|| cidr_set_masklen(a, common_bits(a, b, a.bits.min(b.bits))))
}

/// network_scan_first(), network_scan_last(): the bounds of a network in
/// the order of a btree index
pub fn scan_bounds(a: &Inet) -> (Inet, Inet) {
    let first = Inet { cidr: false, ..cidr_set_masklen(a, a.bits) };
    let last = Inet { bits: a.max_bits(), ..broadcast(a) };
    (first, last)
}

fn broadcast(a: &Inet) -> Inet {
    let m = hostmask(a);
    let mut addr = a.addr;
    addr.iter_mut().zip(m).for_each(|(x, m)| *x |= m);
    Inet { cidr: false, addr, ..*a }
}

fn inetpl(a: &Inet, mut addend: i64) -> PgResult<Datum> {
    let mut out = Inet { cidr: false, ..*a };
    let mut carry = 0i32;
    for x in out.addr[..a.size()].iter_mut().rev() {
        carry += i32::from(*x) + (addend & 0xff) as i32;
        *x = carry as u8;
        carry >>= 8;
        // (an arithmetic shift, written as a division in C)
        addend = (addend & !0xff) / 0x100;
    }
    // at this point we should have addend and carry both zero if original
    // addend was >= 0, or addend -1 and carry 1 if original addend was < 0
    if !((addend == 0 && carry == 0) || (addend == -1 && carry == 1)) {
        return Err(result_range());
    }
    Ok(inet(out))
}

fn result_range() -> PgError {
    PgError::new(code::NUMERIC_VALUE_OUT_OF_RANGE, "result is out of range")
}

fn inetmi(a: &Inet, b: &Inet) -> PgResult<i64> {
    let (mut res, mut carry) = (0i64, 1i32);
    let n = a.size();
    for byte in 0..n {
        let i = n - 1 - byte;
        carry += i32::from(a.addr[i]) + i32::from(!b.addr[i]);
        let low = carry & 0xff;
        if byte < 8 {
            res |= i64::from(low) << (byte * 8);
        } else if if res < 0 { low != 0xff } else { low != 0 } {
            return Err(result_range());
        }
        carry >>= 8;
    }
    // if input is narrower than int64, overflow is not possible, but we
    // have to do proper sign extension
    if carry == 0 && n < 8 {
        res |= -1i64 << (n * 8);
    }
    Ok(res)
}

/// inet_merge(): bitncommon()
fn common_bits(a: &Inet, b: &Inet, n: u8) -> u8 {
    ((u128::from_be_bytes(a.addr) ^ u128::from_be_bytes(b.addr)).leading_zeros() as u8).min(n)
}

/// convert_network_to_scalar()
pub fn scalar(v: &Basic) -> Option<f64> {
    Some(match v {
        Basic::Inet(i) => {
            let len = if i.v6 { 5 } else { 4 };
            i.addr[..len].iter().fold(f64::from(i.family()), |r, b| r * 256.0 + f64::from(*b))
        }
        Basic::Mac(m) => m.iter().fold(0.0, |r, b| r * 256.0 + f64::from(*b)),
        Basic::Mac8(m) => {
            // (its halves are signed in C)
            let half = |b: &[u8]| f64::from(i32::from_be_bytes([b[0], b[1], b[2], b[3]]));
            half(&m[..4]) * 4294967296.0 + half(&m[4..])
        }
        Basic::Oid8(x) => *x as f64,
        _ => return None,
    })
}

// ----------------------------------------------------------------------
// uuid.c
// ----------------------------------------------------------------------

fn random<const N: usize>() -> PgResult<[u8; N]> {
    let mut b = [0; N];
    crate::platform::random_bytes(&mut b).map_err(|_| PgError::new("XX000", "could not generate random values"))?;
    Ok(b)
}

fn with_version(mut u: [u8; 16], version: u8) -> Datum {
    u[6] = (u[6] & 0x0f) | (version << 4);
    u[8] = (u[8] & 0x3f) | 0x80;
    Datum::Basic(Basic::Uuid(u))
}

/// get_real_time_ns_ascending(); between two values of a session at least
/// a step that the 12 bits below the millisecond can show
fn time_ns_ascending() -> i64 {
    const STEP: i64 = 1_000_000 / (1 << 12) + 1;
    thread_local! {
        static PREVIOUS: std::cell::Cell<i64> = const { std::cell::Cell::new(0) };
    }
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos() as i64);
    PREVIOUS.with(|p| {
        let ns = now.max(p.get() + STEP);
        p.set(ns);
        ns
    })
}

fn generate_uuidv7(ms: u64, sub_ms: u32) -> PgResult<Datum> {
    let mut u = [0; 16];
    u[..6].copy_from_slice(&ms.to_be_bytes()[2..]);
    // sub-millisecond timestamp fraction (SUBMS_BITS bits, not SUBMS_MINIMAL_STEP_BITS)
    let precision = ((u64::from(sub_ms) << 12) / 1_000_000) as u16;
    u[6..8].copy_from_slice(&precision.to_be_bytes());
    u[8..].copy_from_slice(&random::<8>()?);
    Ok(with_version(u, 7))
}

const UNIX_EPOCH_US: i64 = 946_684_800_000_000;

fn uuidv7_interval(shift: &crate::datetime::Interval) -> PgResult<Datum> {
    let range = |m: &str, d: &str| PgError::new(code::DATETIME_VALUE_OUT_OF_RANGE, format!("{m} out of range for UUID version 7")).with_detail(d);
    let ns = time_ns_ascending();
    if !shift.is_finite() {
        return Err(range("interval", "UUID version 7 does not support infinite intervals."));
    }
    let ts = crate::datetime::timestamptz_add(ns / 1000 - UNIX_EPOCH_US, shift)?;
    if ts < -UNIX_EPOCH_US || ts > ((1i64 << 48) - 1) * 1000 - UNIX_EPOCH_US {
        return Err(range("timestamp", "UUID version 7 supports timestamps from 1970-01-01 to approximately year 10889."));
    }
    let us = ts + UNIX_EPOCH_US;
    generate_uuidv7((us / 1000) as u64, ((us % 1000) * 1000 + ns % 1000) as u32)
}

fn uuid_extract_timestamp(u: &[u8; 16]) -> Datum {
    // check if RFC 9562 variant
    if u[8] & 0xc0 != 0x80 {
        return Datum::Null;
    }
    let part = |i: std::ops::Range<usize>| u[i].iter().fold(0u64, |v, b| v << 8 | u64::from(*b));
    match u[6] >> 4 {
        1 => {
            let tms = part(0..4) | part(4..6) << 32 | (part(6..8) & 0xfff) << 48;
            // since 1582-10-15, in 100 ns
            Datum::TimestampTz((tms / 10) as i64 - (2_451_545 - 2_299_161) * 86_400 * 1_000_000)
        }
        7 => Datum::TimestampTz((part(0..6) * 1000) as i64 - UNIX_EPOCH_US),
        _ => Datum::Null,
    }
}

// ----------------------------------------------------------------------
// cash.c
// ----------------------------------------------------------------------

fn money_range() -> PgError {
    PgError::new(code::NUMERIC_VALUE_OUT_OF_RANGE, "money out of range")
}

fn division_by_zero() -> PgError {
    PgError::new(code::DIVISION_BY_ZERO, "division by zero")
}

fn cash_float(c: i64, f: f64, div: bool) -> PgResult<Datum> {
    use crate::adt::float::{ArithKind, float8_arith};
    let r = float8_arith(if div { ArithKind::Div } else { ArithKind::Mul }, c as f64, f)?.round_ties_even();
    if r.is_nan() || !(i64::MIN as f64..-(i64::MIN as f64)).contains(&r) {
        return Err(money_range());
    }
    Ok(money(r as i64))
}

fn cash_mul_int(c: i64, i: i64) -> PgResult<Datum> {
    c.checked_mul(i).map(money).ok_or_else(money_range)
}

fn cash_div_int(c: i64, i: i64) -> PgResult<Datum> {
    if i == 0 {
        return Err(division_by_zero());
    }
    c.checked_div(i).map(money).ok_or_else(money_range)
}

/// append_num_word()
fn num_word(out: &mut String, value: u64) {
    const SMALL: [&str; 28] = [
        "zero", "one", "two", "three", "four", "five", "six", "seven", "eight", "nine", "ten", "eleven", "twelve", "thirteen", "fourteen", "fifteen", "sixteen", "seventeen", "eighteen", "nineteen", "twenty", "thirty", "forty",
        "fifty", "sixty", "seventy", "eighty", "ninety",
    ];
    let big = |t: usize| SMALL[18 + t];
    let value = value as usize;
    let tu = value % 100;
    let hundred = || format!("{} hundred", SMALL[value / 100]);
    out.push_str(&if value <= 20 {
        SMALL[value].to_string()
    } else if tu == 0 {
        hundred()
    } else if value > 99 {
        if value % 10 == 0 && tu > 10 {
            format!("{} {}", hundred(), big(tu / 10))
        } else if tu < 20 {
            format!("{} and {}", hundred(), SMALL[tu])
        } else {
            format!("{} {} {}", hundred(), big(tu / 10), SMALL[tu % 10])
        }
    } else if value % 10 == 0 && tu > 10 {
        big(tu / 10).to_string()
    } else if tu < 20 {
        SMALL[tu].to_string()
    } else {
        format!("{} {}", big(tu / 10), SMALL[tu % 10])
    });
}

fn cash_words(v: i64) -> String {
    let mut out = String::new();
    if v < 0 {
        out.push_str("minus ");
    }
    let val = v.unsigned_abs();
    let dollars = val / 100;
    for (unit, name) in [(1_000_000_000_000_000, " quadrillion "), (1_000_000_000_000, " trillion "), (1_000_000_000, " billion "), (1_000_000, " million "), (1000, " thousand "), (1, "")] {
        let m = dollars / unit % 1000;
        if m > 0 {
            num_word(&mut out, m);
            out.push_str(name);
        }
    }
    if dollars == 0 {
        out.push_str("zero");
    }
    out.push_str(if dollars == 1 { " dollar and " } else { " dollars and " });
    num_word(&mut out, val % 100);
    out.push_str(if val % 100 == 1 { " cent" } else { " cents" });
    out[..1].make_ascii_uppercase();
    out
}

fn numeric_cash(n: &Numeric) -> PgResult<Datum> {
    if !n.is_finite() {
        let what = if n.is_nan() { "NaN" } else { "infinity" };
        return Err(PgError::new(code::FEATURE_NOT_SUPPORTED, format!("cannot convert {what} to bigint")));
    }
    n.mul(&Numeric::from_i64(100))?.to_i64().map(money).ok_or_else(|| PgError::new(code::NUMERIC_VALUE_OUT_OF_RANGE, "bigint out of range"))
}

// ----------------------------------------------------------------------
// pg_lsn.c
// ----------------------------------------------------------------------

fn unsigned(v: u64) -> PgResult<Numeric> {
    Numeric::parse(&v.to_string())
}

fn numeric_lsn(n: &Numeric) -> PgResult<Datum> {
    if !n.is_finite() {
        let what = if n.is_nan() { "NaN" } else { "infinity" };
        return Err(PgError::new(code::FEATURE_NOT_SUPPORTED, format!("cannot convert {what} to pg_lsn")));
    }
    n.round(0).to_string().parse().map(|l| Datum::Basic(Basic::Lsn(l))).map_err(|_| PgError::new(code::INVALID_PARAMETER_VALUE, "pg_lsn out of range"))
}

// ----------------------------------------------------------------------
// The functions, by their prosrc
// ----------------------------------------------------------------------

type Run = fn(&[Datum]) -> PgResult<Datum>;

/// A function of this file: its place in FUNCTIONS
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct BasicOp(pub u16);

fn b(v: bool) -> PgResult<Datum> {
    Ok(Datum::Bool(v))
}
fn money(v: i64) -> Datum {
    Datum::Basic(Basic::Money(v))
}
fn inet(v: Inet) -> Datum {
    Datum::Basic(Basic::Inet(v))
}
fn text(s: String) -> PgResult<Datum> {
    Ok(Datum::Text(s))
}
fn ord(a: &[Datum]) -> Ordering {
    match (&a[0], &a[1]) {
        (Datum::Basic(x), Datum::Basic(y)) => cmp(x, y),
        _ => Ordering::Equal,
    }
}
fn pick(a: &[Datum], first: bool) -> PgResult<Datum> {
    Ok(a[if first { 0 } else { 1 }].clone())
}
fn compared(a: &[Datum]) -> PgResult<Datum> {
    Ok(Datum::Int4(ord(a) as i32))
}
fn hashed(a: &[Datum]) -> PgResult<Datum> {
    use crate::adt::hashfn::{hash_bytes, hash_extended};
    let Datum::Basic(v) = &a[0] else { return Ok(Datum::Null) };
    Ok(Datum::Int4(match hash_key(v) {
        Hashed::Bytes(k) => hash_bytes(&k),
        _ => hash_extended(&a[0], &crate::types::DataType::Unknown, 0) as u32,
    } as i32))
}
fn hashed_extended(a: &[Datum]) -> PgResult<Datum> {
    let Datum::Int8(seed) = a[1] else { return Ok(Datum::Null) };
    Ok(Datum::Int8(crate::adt::hashfn::hash_extended(&a[0], &crate::types::DataType::Unknown, seed as u64) as i64))
}
fn ip(a: &[Datum], i: usize) -> Inet {
    match &a[i] {
        Datum::Basic(Basic::Inet(v)) => *v,
        _ => Inet { v6: false, bits: 0, cidr: false, addr: [0; 16] },
    }
}
fn mac(a: &[Datum], i: usize) -> [u8; 6] {
    if let Datum::Basic(Basic::Mac(v)) = &a[i] { *v } else { [0; 6] }
}
fn mac8(a: &[Datum], i: usize) -> [u8; 8] {
    if let Datum::Basic(Basic::Mac8(v)) = &a[i] { *v } else { [0; 8] }
}
fn ca(a: &[Datum], i: usize) -> i64 {
    if let Datum::Basic(Basic::Money(v)) = &a[i] { *v } else { 0 }
}
fn int(a: &[Datum], i: usize) -> i64 {
    a[i].as_i64().unwrap_or(0)
}
fn float(a: &[Datum], i: usize) -> f64 {
    a[i].as_f64().unwrap_or(0.0)
}
fn u8s(a: &[Datum], i: usize) -> u64 {
    match &a[i] {
        Datum::Basic(Basic::Xid8(v) | Basic::Oid8(v) | Basic::Lsn(v)) => *v,
        Datum::Basic(Basic::Xid(v) | Basic::Cid(v)) => u64::from(*v),
        d => d.as_i64().unwrap_or(0) as u64,
    }
}
fn uu(a: &[Datum], i: usize) -> [u8; 16] {
    if let Datum::Basic(Basic::Uuid(v)) = &a[i] { *v } else { [0; 16] }
}
fn num(a: &[Datum], i: usize) -> Numeric {
    a[i].as_numeric().unwrap_or_else(|| Numeric::from_i64(0))
}
fn snap(a: &[Datum], i: usize) -> Arc<Snapshot> {
    match &a[i] {
        Datum::Basic(Basic::Snapshot(s)) => s.clone(),
        _ => Arc::new(Snapshot { xmin: 1, xmax: 1, xip: vec![], old: false }),
    }
}
fn d6(v: [u8; 6]) -> PgResult<Datum> {
    Ok(Datum::Basic(Basic::Mac(v)))
}
fn d8(v: [u8; 8]) -> PgResult<Datum> {
    Ok(Datum::Basic(Basic::Mac8(v)))
}
fn zip<const N: usize>(x: [u8; N], y: [u8; N], f: fn(u8, u8) -> u8) -> [u8; N] {
    std::array::from_fn(|i| f(x[i], y[i]))
}
fn bytes_of(a: &[Datum]) -> PgResult<Datum> {
    let Datum::Basic(v) = &a[0] else { return Ok(Datum::Null) };
    Ok(Datum::Bytea(Arc::new(send(v))))
}
fn same_size(a: &[Datum], what: &str) -> PgResult<(Inet, Inet)> {
    let (x, y) = (ip(a, 0), ip(a, 1));
    if x.v6 != y.v6 {
        return Err(PgError::new(code::INVALID_PARAMETER_VALUE, format!("cannot {what} inet values of different sizes")));
    }
    Ok((x, y))
}
fn masklen(a: &[Datum]) -> PgResult<u8> {
    let (max, bits) = (ip(a, 0).max_bits(), int(a, 1));
    match bits {
        -1 => Ok(max),
        b if (0..=i64::from(max)).contains(&b) => Ok(b as u8),
        b => Err(PgError::new(code::INVALID_PARAMETER_VALUE, format!("invalid mask length: {b}"))),
    }
}
/// is_visible_fxid()
fn visible(v: u64, s: &Snapshot) -> bool {
    v < s.xmin || (v < s.xmax && s.xip.binary_search(&v).is_err())
}

const LT: Run = |a| b(ord(a).is_lt());
const LE: Run = |a| b(ord(a).is_le());
const EQ: Run = |a| b(ord(a).is_eq());
const NE: Run = |a| b(ord(a).is_ne());
const GE: Run = |a| b(ord(a).is_ge());
const GT: Run = |a| b(ord(a).is_gt());
const LARGER: Run = |a| pick(a, ord(a).is_gt());
const SMALLER: Run = |a| pick(a, ord(a).is_lt());

pub static FUNCTIONS: &[(&str, Run)] = &[
    // uuid.c
    ("uuid_lt", LT),
    ("uuid_le", LE),
    ("uuid_eq", EQ),
    ("uuid_ne", NE),
    ("uuid_ge", GE),
    ("uuid_gt", GT),
    ("uuid_cmp", compared),
    ("uuid_hash", hashed),
    ("uuid_hash_extended", hashed_extended),
    ("gen_random_uuid", |_| Ok(with_version(random()?, 4))),
    ("uuidv7", |_| {
        let ns = time_ns_ascending();
        generate_uuidv7((ns / 1_000_000) as u64, (ns % 1_000_000) as u32)
    }),
    ("uuidv7_interval", |a| match &a[0] {
        Datum::Interval(i) => uuidv7_interval(i),
        _ => Ok(Datum::Null),
    }),
    ("uuid_extract_timestamp", |a| Ok(uuid_extract_timestamp(&uu(a, 0)))),
    ("uuid_extract_version", |a| {
        let u = uu(a, 0);
        Ok(if u[8] & 0xc0 != 0x80 { Datum::Null } else { Datum::Int2(i16::from(u[6] >> 4)) })
    }),
    ("uuid_bytea", bytes_of),
    ("bytea_uuid", |a| match &a[0] {
        Datum::Bytea(v) => match v.as_slice().try_into() {
            Ok(u) => Ok(Datum::Basic(Basic::Uuid(u))),
            Err(_) => Err(PgError::new("22P03", "invalid input length for type uuid").with_detail(format!("Expected 16 bytes, got {}.", v.len()))),
        },
        _ => Ok(Datum::Null),
    }),
    ("uuid_send", bytes_of),
    // network.c
    ("network_lt", LT),
    ("network_le", LE),
    ("network_eq", EQ),
    ("network_ne", NE),
    ("network_ge", GE),
    ("network_gt", GT),
    ("network_cmp", compared),
    ("network_larger", LARGER),
    ("network_smaller", SMALLER),
    ("hashinet", hashed),
    ("hashinetextended", hashed_extended),
    ("network_sub", |a| b(subnet(&ip(a, 0), &ip(a, 1), false))),
    ("network_subeq", |a| b(subnet(&ip(a, 0), &ip(a, 1), true))),
    ("network_sup", |a| b(subnet(&ip(a, 1), &ip(a, 0), false))),
    ("network_supeq", |a| b(subnet(&ip(a, 1), &ip(a, 0), true))),
    ("network_overlap", |a| b(overlap(&ip(a, 0), &ip(a, 1)))),
    ("network_host", |a| text(net_ntop(&ip(a, 0), ip(a, 0).max_bits()))),
    ("network_show", |a| text(format!("{}/{}", net_ntop(&ip(a, 0), ip(a, 0).max_bits()), ip(a, 0).bits))),
    ("inet_abbrev", |a| text(net_ntop(&ip(a, 0), ip(a, 0).bits))),
    ("cidr_abbrev", |a| text(cidr_ntop(&ip(a, 0)))),
    ("network_masklen", |a| Ok(Datum::Int4(i32::from(ip(a, 0).bits)))),
    ("network_family", |a| Ok(Datum::Int4(if ip(a, 0).v6 { 6 } else { 4 }))),
    ("network_broadcast", |a| Ok(inet(broadcast(&ip(a, 0))))),
    ("network_network", |a| Ok(inet(cidr_set_masklen(&ip(a, 0), ip(a, 0).bits)))),
    ("network_netmask", |a| {
        let i = ip(a, 0);
        let addr = u128::MAX.checked_shl(128 - u32::from(i.bits)).unwrap_or(0).to_be_bytes();
        Ok(inet(Inet { bits: i.max_bits(), cidr: false, addr, ..i }))
    }),
    ("network_hostmask", |a| {
        let i = ip(a, 0);
        Ok(inet(Inet { bits: i.max_bits(), cidr: false, addr: hostmask(&i), ..i }))
    }),
    ("inet_same_family", |a| b(ip(a, 0).v6 == ip(a, 1).v6)),
    ("inet_merge", |a| {
        let (x, y) = (ip(a, 0), ip(a, 1));
        if x.v6 != y.v6 {
            return Err(PgError::new(code::INVALID_PARAMETER_VALUE, "cannot merge addresses from different families"));
        }
        Ok(inet(cidr_set_masklen(&x, common_bits(&x, &y, x.bits.min(y.bits)))))
    }),
    ("inet_to_cidr", |a| Ok(inet(cidr_set_masklen(&ip(a, 0), ip(a, 0).bits)))),
    ("inet_set_masklen", |a| Ok(inet(Inet { bits: masklen(a)?, ..ip(a, 0) }))),
    ("cidr_set_masklen", |a| Ok(inet(cidr_set_masklen(&ip(a, 0), masklen(a)?)))),
    ("inetnot", |a| {
        let i = ip(a, 0);
        let mut addr = [0; 16];
        addr.iter_mut().zip(i.bytes()).for_each(|(o, x)| *o = !x);
        Ok(inet(Inet { cidr: false, addr, ..i }))
    }),
    ("inetand", |a| {
        let (x, y) = same_size(a, "AND")?;
        Ok(inet(Inet { bits: x.bits.max(y.bits), cidr: false, addr: zip(x.addr, y.addr, |x, y| x & y), ..x }))
    }),
    ("inetor", |a| {
        let (x, y) = same_size(a, "OR")?;
        Ok(inet(Inet { bits: x.bits.max(y.bits), cidr: false, addr: zip(x.addr, y.addr, |x, y| x | y), ..x }))
    }),
    ("inetpl", |a| inetpl(&ip(a, 0), int(a, 1))),
    ("inetmi_int8", |a| inetpl(&ip(a, 0), int(a, 1).wrapping_neg())),
    ("inetmi", |a| {
        let (x, y) = same_size(a, "subtract")?;
        Ok(Datum::Int8(inetmi(&x, &y)?))
    }),
    ("inet_send", bytes_of),
    ("cidr_send", bytes_of),
    // mac.c, mac8.c
    ("macaddr_lt", LT),
    ("macaddr_le", LE),
    ("macaddr_eq", EQ),
    ("macaddr_ne", NE),
    ("macaddr_ge", GE),
    ("macaddr_gt", GT),
    ("macaddr_cmp", compared),
    ("hashmacaddr", hashed),
    ("hashmacaddrextended", hashed_extended),
    ("macaddr_not", |a| d6(mac(a, 0).map(|x| !x))),
    ("macaddr_and", |a| d6(zip(mac(a, 0), mac(a, 1), |x, y| x & y))),
    ("macaddr_or", |a| d6(zip(mac(a, 0), mac(a, 1), |x, y| x | y))),
    ("macaddr_trunc", |a| {
        let m = mac(a, 0);
        d6([m[0], m[1], m[2], 0, 0, 0])
    }),
    ("macaddr_send", bytes_of),
    ("macaddr8_lt", LT),
    ("macaddr8_le", LE),
    ("macaddr8_eq", EQ),
    ("macaddr8_ne", NE),
    ("macaddr8_ge", GE),
    ("macaddr8_gt", GT),
    ("macaddr8_cmp", compared),
    ("hashmacaddr8", hashed),
    ("hashmacaddr8extended", hashed_extended),
    ("macaddr8_not", |a| d8(mac8(a, 0).map(|x| !x))),
    ("macaddr8_and", |a| d8(zip(mac8(a, 0), mac8(a, 1), |x, y| x & y))),
    ("macaddr8_or", |a| d8(zip(mac8(a, 0), mac8(a, 1), |x, y| x | y))),
    ("macaddr8_trunc", |a| {
        let m = mac8(a, 0);
        d8([m[0], m[1], m[2], 0, 0, 0, 0, 0])
    }),
    ("macaddr8_set7bit", |a| {
        let mut m = mac8(a, 0);
        m[0] |= 2;
        d8(m)
    }),
    ("macaddrtomacaddr8", |a| {
        let m = mac(a, 0);
        d8([m[0], m[1], m[2], 0xff, 0xfe, m[3], m[4], m[5]])
    }),
    ("macaddr8tomacaddr", |a| {
        let m = mac8(a, 0);
        if m[3] != 0xff || m[4] != 0xfe {
            return Err(PgError::new(code::NUMERIC_VALUE_OUT_OF_RANGE, "macaddr8 data out of range to convert to macaddr")
                .with_hint("Only addresses that have FF and FE as values in the 4th and 5th bytes from the left, for example xx:xx:xx:ff:fe:xx:xx:xx, are eligible to be converted from macaddr8 to macaddr."));
        }
        d6([m[0], m[1], m[2], m[5], m[6], m[7]])
    }),
    ("macaddr8_send", bytes_of),
    // cash.c
    ("cash_lt", LT),
    ("cash_le", LE),
    ("cash_eq", EQ),
    ("cash_ne", NE),
    ("cash_ge", GE),
    ("cash_gt", GT),
    ("cash_cmp", compared),
    ("cash_pl", |a| ca(a, 0).checked_add(ca(a, 1)).map(money).ok_or_else(money_range)),
    ("cash_mi", |a| ca(a, 0).checked_sub(ca(a, 1)).map(money).ok_or_else(money_range)),
    ("cash_div_cash", |a| match ca(a, 1) {
        0 => Err(division_by_zero()),
        d => Ok(Datum::Float8(ca(a, 0) as f64 / d as f64)),
    }),
    ("cash_mul_flt8", |a| cash_float(ca(a, 0), float(a, 1), false)),
    ("flt8_mul_cash", |a| cash_float(ca(a, 1), float(a, 0), false)),
    ("cash_div_flt8", |a| cash_float(ca(a, 0), float(a, 1), true)),
    ("cash_mul_flt4", |a| cash_float(ca(a, 0), float(a, 1), false)),
    ("flt4_mul_cash", |a| cash_float(ca(a, 1), float(a, 0), false)),
    ("cash_div_flt4", |a| cash_float(ca(a, 0), float(a, 1), true)),
    ("cash_mul_int8", |a| cash_mul_int(ca(a, 0), int(a, 1))),
    ("int8_mul_cash", |a| cash_mul_int(ca(a, 1), int(a, 0))),
    ("cash_div_int8", |a| cash_div_int(ca(a, 0), int(a, 1))),
    ("cash_mul_int4", |a| cash_mul_int(ca(a, 0), int(a, 1))),
    ("int4_mul_cash", |a| cash_mul_int(ca(a, 1), int(a, 0))),
    ("cash_div_int4", |a| cash_div_int(ca(a, 0), int(a, 1))),
    ("cash_mul_int2", |a| cash_mul_int(ca(a, 0), int(a, 1))),
    ("int2_mul_cash", |a| cash_mul_int(ca(a, 1), int(a, 0))),
    ("cash_div_int2", |a| cash_div_int(ca(a, 0), int(a, 1))),
    ("cashlarger", LARGER),
    ("cashsmaller", SMALLER),
    ("cash_words", |a| text(cash_words(ca(a, 0)))),
    ("cash_numeric", |a| {
        let c = ca(a, 0);
        let u = c.unsigned_abs();
        Ok(Datum::Numeric(Numeric::parse(&format!("{}{}.{:02}", if c < 0 { "-" } else { "" }, u / 100, u % 100))?))
    }),
    ("numeric_cash", |a| numeric_cash(&num(a, 0))),
    ("int4_cash", |a| int(a, 0).checked_mul(100).map(money).ok_or_else(|| PgError::new(code::NUMERIC_VALUE_OUT_OF_RANGE, "bigint out of range"))),
    ("int8_cash", |a| int(a, 0).checked_mul(100).map(money).ok_or_else(|| PgError::new(code::NUMERIC_VALUE_OUT_OF_RANGE, "bigint out of range"))),
    ("cash_send", bytes_of),
    // xid.c
    // (also of an xid and an integer, whose bits are taken as an xid)
    ("xideq", |a| b(u8s(a, 0) as u32 == u8s(a, 1) as u32)),
    ("xidneq", |a| b(u8s(a, 0) as u32 != u8s(a, 1) as u32)),
    ("cideq", EQ),
    ("hashxid", hashed),
    ("hashxidextended", hashed_extended),
    ("hashcid", hashed),
    ("hashcidextended", hashed_extended),
    ("xidsend", bytes_of),
    ("cidsend", bytes_of),
    ("xid8toxid", |a| Ok(Datum::Basic(Basic::Xid(u8s(a, 0) as u32)))),
    ("xid8lt", LT),
    ("xid8le", LE),
    ("xid8eq", EQ),
    ("xid8ne", NE),
    ("xid8ge", GE),
    ("xid8gt", GT),
    ("xid8cmp", compared),
    ("xid8_larger", LARGER),
    ("xid8_smaller", SMALLER),
    ("hashxid8", hashed),
    ("hashxid8extended", hashed_extended),
    ("xid8send", bytes_of),
    // xid8funcs.c
    ("pg_visible_in_snapshot", |a| b(visible(u8s(a, 0), &snap(a, 1)))),
    ("pg_snapshot_xmin", |a| Ok(fxid(snap(a, 0).xmin, &snap(a, 0)))),
    ("pg_snapshot_xmax", |a| Ok(fxid(snap(a, 0).xmax, &snap(a, 0)))),
    ("pg_snapshot_send", bytes_of),
    // tid.c
    ("tidlt", LT),
    ("tidle", LE),
    ("tideq", EQ),
    ("tidne", NE),
    ("tidge", GE),
    ("tidgt", GT),
    ("bttidcmp", compared),
    ("tidlarger", LARGER),
    ("tidsmaller", SMALLER),
    ("hashtid", hashed),
    ("hashtidextended", hashed_extended),
    ("tid_block", |a| Ok(if let Datum::Basic(Basic::Tid(b, _)) = &a[0] { Datum::Int8(i64::from(*b)) } else { Datum::Null })),
    ("tid_offset", |a| Ok(if let Datum::Basic(Basic::Tid(_, o)) = &a[0] { Datum::Int4(i32::from(*o)) } else { Datum::Null })),
    ("tidsend", bytes_of),
    // pg_lsn.c
    ("pg_lsn_lt", LT),
    ("pg_lsn_le", LE),
    ("pg_lsn_eq", EQ),
    ("pg_lsn_ne", NE),
    ("pg_lsn_ge", GE),
    ("pg_lsn_gt", GT),
    ("pg_lsn_cmp", compared),
    ("pg_lsn_larger", LARGER),
    ("pg_lsn_smaller", SMALLER),
    ("pg_lsn_hash", hashed),
    ("pg_lsn_hash_extended", hashed_extended),
    ("pg_lsn_mi", |a| Ok(Datum::Numeric(unsigned(u8s(a, 0))?.sub(&unsigned(u8s(a, 1))?)?))),
    ("pg_wal_lsn_diff", |a| Ok(Datum::Numeric(unsigned(u8s(a, 0))?.sub(&unsigned(u8s(a, 1))?)?))),
    ("pg_lsn_pli", |a| {
        let n = num(a, 1);
        if n.is_nan() {
            return Err(PgError::new(code::FEATURE_NOT_SUPPORTED, "cannot add NaN to pg_lsn"));
        }
        numeric_lsn(&unsigned(u8s(a, 0))?.add(&n)?)
    }),
    // (a function in SQL)
    ("numeric_pl_pg_lsn", |a| call(find("pg_lsn_pli").expect("it is here"), &[a[1].clone(), a[0].clone()])),
    ("pg_lsn_mii", |a| {
        let n = num(a, 1);
        if n.is_nan() {
            return Err(PgError::new(code::FEATURE_NOT_SUPPORTED, "cannot subtract NaN from pg_lsn"));
        }
        numeric_lsn(&unsigned(u8s(a, 0))?.sub(&n)?)
    }),
    ("numeric_pg_lsn", |a| numeric_lsn(&num(a, 0))),
    ("pg_lsn_send", bytes_of),
    // oid8.c
    ("oid8lt", LT),
    ("oid8le", LE),
    ("oid8eq", EQ),
    ("oid8ne", NE),
    ("oid8ge", GE),
    ("oid8gt", GT),
    ("btoid8cmp", compared),
    ("oid8larger", LARGER),
    ("oid8smaller", SMALLER),
    ("hashoid8", hashed),
    ("hashoid8extended", hashed_extended),
    ("oidtooid8", |a| Ok(Datum::Basic(Basic::Oid8(a[0].as_oid().map_or(0, u64::from))))),
    ("oid8send", bytes_of),
];

/// (the functions of txid_snapshot give bigint)
fn fxid(v: u64, s: &Snapshot) -> Datum {
    if s.old { Datum::Int8(v as i64) } else { Datum::Basic(Basic::Xid8(v)) }
}

/// pg_snapshot_xip(), txid_snapshot_xip()
pub fn snapshot_xip(d: &Datum) -> Vec<Vec<Datum>> {
    let Datum::Basic(Basic::Snapshot(s)) = d else { return vec![] };
    s.xip.iter().map(|x| vec![fxid(*x, s)]).collect()
}

/// The function with this prosrc
pub fn find(prosrc: &str) -> Option<BasicOp> {
    // (the first one with a name counts)
    static BY_NAME: std::sync::LazyLock<crate::fast::HashMap<&'static str, u16>> = std::sync::LazyLock::new(|| FUNCTIONS.iter().enumerate().rev().map(|(i, f)| (f.0, i as u16)).collect());
    BY_NAME.get(prosrc).map(|i| BasicOp(*i))
}

impl BasicOp {
    pub fn name(self) -> &'static str {
        FUNCTIONS[self.0 as usize].0
    }
}

/// Run one (all are strict)
pub fn call(op: BasicOp, a: &[Datum]) -> PgResult<Datum> {
    if a.iter().any(Datum::is_null) {
        return Ok(Datum::Null);
    }
    FUNCTIONS[op.0 as usize].1(a)
}
