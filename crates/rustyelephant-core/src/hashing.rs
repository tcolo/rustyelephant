//! Hash tables over the values of rows: the work of common/hashfn.c,
//! lib/simplehash.h and execGrouping.c for hash joins, hash aggregates,
//! DISTINCT and hashed subqueries. The hash values are not PostgreSQL's
//! (partition.rs has those, for hash partitions); they need only be equal
//! where compare_datums() says that the values are.
//!
//! Portions Copyright (c) 1996-2026, PostgreSQL Global Development Group
//! Portions Copyright (c) 1994, Regents of the University of California

use crate::adt::json::Jb;
use crate::adt::rangetypes::Bound;
use crate::types::{Datum, compare_datums};
use std::cmp::Ordering;

const K: u64 = 0x9e37_79b9_7f4a_7c15;

#[inline(always)]
fn mix(h: u64, x: u64) -> u64 {
    let m = u128::from(h ^ x) * u128::from(K ^ (h << 1 | 1));
    (m as u64) ^ (m >> 64) as u64
}

fn bytes(mut h: u64, b: &[u8]) -> u64 {
    let mut c = b.chunks_exact(8);
    for x in &mut c {
        h = mix(h, u64::from_le_bytes(x.try_into().expect("8 bytes")));
    }
    let mut last = [0; 8];
    last[..c.remainder().len()].copy_from_slice(c.remainder());
    mix(mix(h, u64::from_le_bytes(last)), b.len() as u64)
}

/// Numbers of different types can be equal
fn number(h: u64, v: f64) -> u64 {
    mix(h, if v.is_nan() { 1 } else { (v + 0.0).to_bits() })
}

fn json(h: u64, j: &Jb) -> u64 {
    match j {
        Jb::Null => mix(h, 2),
        Jb::Str(s) => bytes(h, s.as_bytes()),
        Jb::Num(n) => number(h, n.to_f64()),
        Jb::Bool(b) => mix(h, 3 + u64::from(*b)),
        Jb::Arr(v) => v.iter().fold(mix(h, 5), json),
        Jb::Obj(v) => v.iter().fold(mix(h, 6), |h, (k, x)| json(bytes(h, k.as_bytes()), x)),
    }
}

#[inline]
fn value(h: u64, d: &Datum) -> u64 {
    match d {
        Datum::Null => mix(h, 7),
        Datum::Int4(v) => number(h, f64::from(*v)),
        Datum::Int8(v) => number(h, *v as f64),
        Datum::Text(s) => bytes(h, s.as_bytes()),
        Datum::Bytea(b) => bytes(h, b),
        Datum::Date(v) => mix(h, *v as u64),
        Datum::Time(v) | Datum::Timestamp(v) | Datum::TimestampTz(v) => mix(h, *v as u64),
        Datum::Bool(b) => mix(h, 3 + u64::from(*b)),
        d => other(h, d),
    }
}

/// hash_range(): the values of the bounds, and which of them are in it
fn pair(h: u64, (lower, upper): &(Bound, Bound)) -> u64 {
    [lower, upper].into_iter().fold(h, |h, b| b.val.as_ref().map_or(mix(h, 10), |v| value(mix(h, u64::from(b.inc)), v)))
}

fn other(h: u64, d: &Datum) -> u64 {
    match d {
        Datum::TimeTz(t, zone) => mix(mix(h, (t - i64::from(*zone) * 1_000_000) as u64), *zone as u64),
        Datum::Interval(i) => {
            let s = i.span();
            mix(mix(h, s as u64), (s >> 64) as u64)
        }
        Datum::Oid(o) | Datum::Reg(o, _) => number(h, f64::from(*o)),
        Datum::Enum(_, place) => number(h, *place),
        Datum::Array(a) => mix(a.items.iter().fold(h, value), a.items.len() as u64),
        Datum::Record(r) => mix(r.vals.iter().fold(h, value), r.vals.len() as u64),
        Datum::Jsonb(j) => json(h, j),
        Datum::Range(r) => r.span.iter().fold(mix(h, 8), pair),
        Datum::Multirange(r) => r.ranges.iter().fold(mix(h, 9), pair),
        Datum::Bit(b) => mix(bytes(h, &b.bytes), b.len as u64),
        Datum::Basic(v) => match crate::adt::basic::hash_key(v) {
            crate::adt::basic::Hashed::Bytes(b) => bytes(h, &b),
            crate::adt::basic::Hashed::Int4(v) => mix(h, u64::from(v)),
            crate::adt::basic::Hashed::Int8(v) => mix(h, v as u64),
        },
        d => d.as_f64().map_or(h, |v| number(h, v)),
    }
}

/// A hash value of some values: equal for values that are equal
#[inline]
pub fn hash<'d>(vals: impl IntoIterator<Item = &'d Datum>) -> u64 {
    finish(vals.into_iter().fold(SEED, add))
}

/// The same step by step: from SEED on, one value after the other
pub const SEED: u64 = 0x2545_f491_4f6c_dd1d;

#[inline]
pub fn add(h: u64, d: &Datum) -> u64 {
    value(h, d)
}

#[inline]
pub fn finish(h: u64) -> u64 {
    // (tables look at the upper half, batches at the lowest bits)
    let h = (h ^ (h >> 32)).wrapping_mul(0xff51_afd7_ed55_8ccd);
    h ^ (h >> 33)
}

/// Are two values the same to GROUP BY? (NULLs are)
#[inline]
pub fn same(a: &Datum, b: &Datum) -> bool {
    match (a, b) {
        (Datum::Int4(x), Datum::Int4(y)) => x == y,
        (Datum::Int8(x), Datum::Int8(y)) => x == y,
        (Datum::Text(x), Datum::Text(y)) => x == y,
        _ => compare_datums(a, b) == Ordering::Equal,
    }
}

/// Which place (0, 1, 2 ...) has a hash value; what is there, its user has
#[derive(Default)]
pub struct Table {
    /// place + 1 (0: empty), and the lower half of the hash value
    slots: Vec<(u32, u32)>,
    hashes: Vec<u64>,
}

impl Table {
    pub fn len(&self) -> usize {
        self.hashes.len()
    }

    /// The place with this hash value for which `eq` is true
    #[inline]
    pub fn find(&self, h: u64, mut eq: impl FnMut(usize) -> bool) -> Option<usize> {
        if self.slots.is_empty() {
            return None;
        }
        let mask = self.slots.len() - 1;
        let mut i = (h >> 32) as usize & mask;
        loop {
            let (place, low) = self.slots[i];
            if place == 0 {
                return None;
            }
            if low == h as u32 && eq(place as usize - 1) {
                return Some(place as usize - 1);
            }
            i = (i + 1) & mask;
        }
    }

    /// The next place gets this hash value
    pub fn add(&mut self, h: u64) -> usize {
        if (self.hashes.len() + 1) * 8 > self.slots.len() * 5 {
            let n = (self.slots.len() * 2).max(16);
            self.slots.clear();
            self.slots.resize(n, (0, 0));
            for (i, h) in self.hashes.iter().enumerate() {
                Table::put(&mut self.slots, *h, i);
            }
        }
        let place = self.hashes.len();
        self.hashes.push(h);
        Table::put(&mut self.slots, h, place);
        place
    }

    fn put(slots: &mut [(u32, u32)], h: u64, place: usize) {
        let mask = slots.len() - 1;
        let mut i = (h >> 32) as usize & mask;
        while slots[i].0 != 0 {
            i = (i + 1) & mask;
        }
        slots[i] = (u32::try_from(place + 1).expect("fewer than 4 billion rows"), h as u32);
    }
}

/// Rows of values with something for each, in the order they came
pub struct Map<V> {
    table: Table,
    pub items: Vec<(Vec<Datum>, V)>,
}

impl<V> Default for Map<V> {
    fn default() -> Self {
        Map { table: Table::default(), items: vec![] }
    }
}

impl<V> Map<V> {
    #[inline]
    pub fn place(&self, h: u64, eq: impl Fn(&[Datum]) -> bool) -> Option<usize> {
        self.table.find(h, |i| eq(&self.items[i].0))
    }

    pub fn find(&self, h: u64, key: &[Datum]) -> Option<usize> {
        self.place(h, |k| k.len() == key.len() && k.iter().zip(key).all(|(a, b)| same(a, b)))
    }

    /// (there is none yet)
    pub fn insert(&mut self, h: u64, key: Vec<Datum>, v: V) -> usize {
        self.items.push((key, v));
        self.table.add(h)
    }

    pub fn len(&self) -> usize {
        self.table.len()
    }
}

/// Rows of values, each once
#[derive(Default)]
pub struct Set(Map<()>);

impl Set {
    pub fn contains(&self, key: &[Datum]) -> bool {
        self.0.find(hash(key), key).is_some()
    }

    /// Is it a new one?
    pub fn insert(&mut self, key: &[Datum]) -> bool {
        let h = hash(key);
        let new = self.0.find(h, key).is_none();
        if new {
            self.0.insert(h, key.to_vec(), ());
        }
        new
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn iter(&self) -> impl Iterator<Item = &Vec<Datum>> {
        self.0.items.iter().map(|i| &i.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::numeric::Numeric;

    /// what is equal has one hash value
    #[test]
    fn equal_values() {
        let n = |s: &str| Datum::Numeric(Numeric::parse(s).unwrap());
        for (a, b) in [
            (n("1.10"), n("1.1")),
            (n("100"), n("1e2")),
            (n("123456789012345678901234567890.50"), n("123456789012345678901234567890.5")),
            (n("0.00"), n("0")),
            (n("7"), Datum::Int4(7)),
            (Datum::Int2(7), Datum::Int8(7)),
            (Datum::Float8(0.0), Datum::Float8(-0.0)),
            (Datum::Float8(f64::NAN), Datum::Float8(-f64::NAN)),
            (Datum::Float4(0.5), Datum::Float8(0.5)),
        ] {
            assert_eq!(compare_datums(&a, &b), Ordering::Equal, "{a:?} {b:?}");
            assert_eq!(hash([&a]), hash([&b]), "{a:?} {b:?}");
        }
    }

    #[test]
    fn many_values() {
        let mut s = Set::default();
        for i in 0..50000 {
            assert!(s.insert(&[Datum::Int4(i), Datum::Text(format!("t{}", i % 7))]));
        }
        for i in 0..50000 {
            assert!(!s.insert(&[Datum::Int4(i), Datum::Text(format!("t{}", i % 7))]));
            assert!(!s.contains(&[Datum::Int4(i), Datum::Text(format!("t{}", i % 7 + 1))]));
        }
        assert_eq!(s.len(), 50000);
    }
}
