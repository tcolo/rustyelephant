//! BRIN indexes, after src/backend/access/brin (PostgreSQL 19.0): the
//! classes of brin_minmax.c, brin_minmax_multi.c, brin_bloom.c and
//! brin_inclusion.c, and the summarizing of brin.c.
//!
//! A table is a tree in the order of its key here, not blocks of a heap. So
//! a range is a run of neighboring keys: all behind the start of the range,
//! up to and with the start of the next one. It has about as many rows as
//! `pages_per_range` pages would have when it is made.
//!
//! The entries are in an ordered tree like those of every other index, so
//! that transactions, recovery and checkpoints need nothing of their own:
//!
//!   0 | column | writer                 the first range
//!   1 | key it starts behind | column | writer
//!
//! with what is known of the column's values. Column -1 has the number of
//! rows, or -1 if the range is not summarized. The entries of writer 0 are
//! those of the summary. A transaction that brings a value which they do
//! not cover does not change them but adds an entry of its own: so nobody
//! waits for another, and a rollback takes it away again. What a range has
//! is the union of its entries.
//!
//! Who writes looks at the newest entries, not at those of its snapshot: a
//! range may have been summarized since. To summarize takes a lock that
//! keeps writers out, so no row can be missed.
//!
//! Portions Copyright (c) 1996-2026, PostgreSQL Global Development Group
//! Portions Copyright (c) 1994, Regents of the University of California

use crate::adt::geo::{self, Geo};
use crate::adt::hashfn;
use crate::adt::rangetypes::{RangeOp, RangeVal, call, cmp_lower, cmp_upper};
use crate::catalog::{Index, IndexMore, Row};
use crate::error::PgResult;
use crate::gist::{Search, Strategy, Union};
use crate::plan::CmpOp;
use crate::storage::codec::{self, Key, KeyRange};
use crate::storage::{Storage, Txn, WriteMode};
use crate::types::{DataType, Datum, compare_datums};
use std::cmp::Ordering;

pub const BRIN: u32 = 3580;

/// The kinds of operator classes
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Kind {
    MinMax,
    Multi,
    Bloom,
    /// (true: of ranges, which it can compare, too)
    Inclusion(bool),
}

impl Kind {
    pub fn searchable(self, s: Strategy) -> bool {
        use CmpOp::*;
        match (self, s) {
            (_, Strategy::Null | Strategy::NotNull) => true,
            (Kind::MinMax | Kind::Multi | Kind::Inclusion(true), Strategy::Cmp(op)) => matches!(op, Lt | Le | Eq | Ge | Gt),
            (_, Strategy::Cmp(op)) => op == Eq,
            (Kind::Inclusion(_), Strategy::Op(_) | Strategy::Geo(_) | Strategy::Net(_)) => true,
            _ => false,
        }
    }
}

pub fn kind_of(more: Option<&IndexMore>, column: usize, ty: &DataType) -> Kind {
    let named = more.and_then(|m| m.options.get(column)?.opclass.as_deref()).map(crate::names::bare).unwrap_or_default();
    let base = crate::pgtype::base_type(ty);
    if named.ends_with("_minmax_multi_ops") {
        Kind::Multi
    } else if named.ends_with("_bloom_ops") {
        Kind::Bloom
    } else if matches!(base, DataType::Range(_)) {
        Kind::Inclusion(true)
    } else if matches!(base, DataType::Geo(_)) || matches!(base, DataType::Basic(crate::adt::basic::BasicType::Inet | crate::adt::basic::BasicType::Cidr)) && !named.ends_with("_minmax_ops") {
        Kind::Inclusion(false)
    } else {
        Kind::MinMax
    }
}

/// What a class needs to know to make summaries
#[derive(Debug, Clone, Copy)]
struct Class {
    kind: Kind,
    /// character(n): trailing blanks do not count
    blanks: bool,
    /// values_per_range
    values: usize,
    /// n_distinct_per_range and false_positive_rate
    distinct: f64,
    rate: f64,
}

fn classes(i: &Index, types: &[DataType]) -> Vec<Class> {
    let more = i.more.as_deref();
    types
        .iter()
        .enumerate()
        .map(|(k, ty)| {
            let number = |n: &str, or: f64| more.and_then(|m| m.options.get(k)?.params.iter().find(|p| p.name == n)?.value.as_deref()?.parse().ok()).unwrap_or(or);
            Class { kind: kind_of(more, k, ty), blanks: matches!(crate::pgtype::base_type(ty), DataType::Char(_)), values: number("values_per_range", 32.0) as usize, distinct: number("n_distinct_per_range", -0.1), rate: number("false_positive_rate", 0.01) }
        })
        .collect()
}

/// BrinGetPagesPerRange()
pub fn pages_per_range(more: Option<&IndexMore>) -> f64 {
    more.and_then(|m| m.with.iter().find(|o| o.name == "pages_per_range")?.value.as_deref()?.trim().parse().ok()).unwrap_or(128.0)
}

/// About how many bytes PostgreSQL's entry of a range has, for columns of
/// these widths
pub fn width(more: Option<&IndexMore>, columns: &[f64]) -> f64 {
    let per_range = pages_per_range(more);
    let of = |k: usize| {
        let o = more.and_then(|m| m.options.get(k));
        let name = o.and_then(|o| o.opclass.as_deref()).unwrap_or_default();
        let number = |n: &str, or: f64| o.and_then(|o| o.params.iter().find(|p| p.name == n)?.value.as_deref()?.parse().ok()).unwrap_or(or);
        if name.ends_with("_minmax_multi_ops") {
            number("values_per_range", 32.0) * 8.0
        } else if name.ends_with("_bloom_ops") {
            // MaxHeapTuplesPerPage
            let (d, most) = (number("n_distinct_per_range", -0.1), 291.0 * per_range);
            let d = if d < 0.0 { -d * most } else { d }.max(16.0).min(most);
            -(d * number("false_positive_rate", 0.01).ln()) / 0.4804530139182014 / 8.0
        } else {
            2.0 * columns[k]
        }
    };
    12.0 + (0..columns.len()).map(of).sum::<f64>()
}

// ----------------------------------------------------------------------
// Summaries
// ----------------------------------------------------------------------

/// A Bloom filter
#[derive(Debug, Clone, PartialEq)]
struct Bits {
    hashes: u32,
    data: Vec<u8>,
}

/// The largest filter, in bytes: an entry has to fit into half a page
const LARGEST: usize = 2000;
/// So many hash values are kept as they are in the entry of a writer
const FEW: usize = 300;

impl Bits {
    /// bloom_init()
    fn new(distinct: f64, rate: f64) -> Bits {
        let ln2 = std::f64::consts::LN_2;
        let bits = (-(distinct * rate.ln()) / (ln2 * ln2)).ceil();
        let bytes = ((bits / 8.0).ceil() as usize).clamp(1, LARGEST);
        let hashes = (ln2 * (bytes * 8) as f64 / distinct).round().clamp(1.0, 32.0) as u32;
        Bits { hashes, data: vec![0; bytes] }
    }

    fn each(&self, h: u32) -> impl Iterator<Item = (usize, u8)> {
        let n = self.data.len() as u64 * 8;
        let (a, b) = (hashfn::hash_uint32_extended(h, 0x71d924af) % n, hashfn::hash_uint32_extended(h, 0xba48b314) % n);
        (0..self.hashes as u64).map(move |i| (a + i * b) % n).map(|bit| ((bit / 8) as usize, 1 << (bit % 8)))
    }

    fn add(&mut self, h: u32) {
        for (at, bit) in self.each(h).collect::<Vec<_>>() {
            self.data[at] |= bit;
        }
    }

    fn has(&self, h: u32) -> bool {
        self.each(h).all(|(at, bit)| self.data[at] & bit != 0)
    }
}

/// What is known of the values of a column that are not NULL
#[derive(Debug, Clone, PartialEq)]
enum Values {
    /// (NULL: there is no bound)
    MinMax(Datum, Datum),
    /// intervals in their order; a single value is one, too
    Multi(Vec<(Datum, Datum)>),
    /// filters, and hash values that are in none of them
    Bloom(Vec<Bits>, Vec<u32>),
    /// what has all others in it, as gist::Union makes it again: a span, a
    /// box, or the first and the last address; and an empty range
    Around(Vec<Datum>, bool),
    /// inclusion_get_strategy...: they cannot be merged (NaN)
    Anything,
}

#[derive(Debug, Clone, Default, PartialEq)]
struct Summary {
    nulls: bool,
    values: Option<Values>,
}

/// So many bytes of a string are kept
const PREFIX: usize = 120;

/// Not more than `d` (`upper`: not less), and short. NULL: no bound
fn bound(d: &Datum, upper: bool) -> Datum {
    match d {
        Datum::Text(s) if s.len() > PREFIX => {
            let end = (0..=PREFIX).rev().find(|e| s.is_char_boundary(*e)).unwrap_or(0);
            match (upper, s[end..].chars().next()) {
                (false, _) => Datum::Text(s[..end].into()),
                (true, Some(char::MAX)) => Datum::Null,
                (true, _) => Datum::Text(format!("{}{}", &s[..end], char::MAX)),
            }
        }
        Datum::Bytea(b) if b.len() > PREFIX => match (upper, b[PREFIX]) {
            (false, _) => crate::adt::bytea::datum(b[..PREFIX].to_vec()),
            (true, 255) => Datum::Null,
            _ => crate::adt::bytea::datum(b[..PREFIX].iter().copied().chain([255]).collect()),
        },
        d if codec::encoded_len(std::slice::from_ref(d)) > 4 * PREFIX => Datum::Null,
        d => d.clone(),
    }
}

/// Where a value is, for the distances of brin_minmax_multi_distance_*().
/// They only say which gaps are worth to be kept
fn place(d: &Datum) -> f64 {
    use crate::adt::basic::Basic;
    let bytes = |b: &[u8]| b.iter().take(16).fold((0.0, 1.0), |(v, unit), x| (v + *x as f64 * unit, unit / 256.0)).0;
    match d {
        Datum::Date(v) => *v as f64,
        Datum::Time(v) | Datum::Timestamp(v) | Datum::TimestampTz(v) => *v as f64,
        Datum::TimeTz(t, zone) => *t as f64 + *zone as f64 * 1e6,
        Datum::Interval(i) => i.span() as f64,
        Datum::Oid(v) => *v as f64,
        Datum::Basic(b) => match b {
            Basic::Lsn(v) => *v as f64,
            b => match crate::adt::basic::hash_key(b) {
                crate::adt::basic::Hashed::Bytes(b) => bytes(&b),
                crate::adt::basic::Hashed::Int4(v) => v as f64,
                crate::adt::basic::Hashed::Int8(v) => v as f64,
            },
        },
        d => d.as_f64().unwrap_or(0.0),
    }
}

/// count_values()
fn count(v: &[(Datum, Datum)]) -> usize {
    v.iter().map(|(a, b)| if compare_datums(a, b).is_eq() { 1 } else { 2 }).sum()
}

/// compactify_ranges(): only the largest gaps are left
fn compact(v: &mut Vec<(Datum, Datum)>, most: usize) {
    if count(v) <= most {
        return;
    }
    let keep = (most / 2).max(1) - 1;
    let gap = |i: usize| {
        let d = place(&v[i + 1].0) - place(&v[i].1);
        if d.is_nan() { f64::INFINITY } else { d }
    };
    let mut gaps: Vec<(f64, usize)> = (0..v.len() - 1).map(|i| (gap(i), i)).collect();
    gaps.sort_by(|a, b| b.0.total_cmp(&a.0).then(a.1.cmp(&b.1)));
    let mut cuts: Vec<usize> = gaps.into_iter().take(keep).map(|g| g.1).collect();
    cuts.sort_unstable();
    let (mut out, mut from) = (Vec::with_capacity(keep + 1), 0);
    for to in cuts.into_iter().chain([v.len() - 1]) {
        out.push((v[from].0.clone(), v[to].1.clone()));
        from = to + 1;
    }
    *v = out;
}

/// Add an interval to others; false if it was in one of them
fn insert(v: &mut Vec<(Datum, Datum)>, a: &Datum, b: &Datum) -> bool {
    // (those that end before it, and those that do not begin behind it)
    let from = v.partition_point(|x| compare_datums(&x.1, a).is_lt());
    let to = v.partition_point(|x| compare_datums(&x.0, b).is_le());
    if from >= to {
        v.insert(from, (a.clone(), b.clone()));
        return true;
    }
    let (low, high) = (v[from].0.clone(), v[to - 1].1.clone());
    let (less, more) = (compare_datums(a, &low).is_lt(), compare_datums(b, &high).is_gt());
    if to - from == 1 && !less && !more {
        return false;
    }
    v.splice(from..to, [(if less { a.clone() } else { low }, if more { b.clone() } else { high })]);
    true
}

/// hash_any() and the others of the bloom classes: equal values have the
/// same one
fn hash(d: &Datum) -> u32 {
    let ty = DataType::Text;
    // (all integers of a column have the same type, but the value that is
    // looked for may have another)
    match d {
        Datum::Int2(v) => hashfn::hash_uint32(*v as i32 as u32),
        Datum::Int4(v) => hashfn::hash_uint32(*v as u32),
        Datum::Int8(v) if i32::try_from(*v).is_ok() => hashfn::hash_uint32(*v as i32 as u32),
        d => hashfn::hash_extended(d, &ty, 0) as u32,
    }
}

fn union_of(all: &[Datum], empty: bool) -> Union {
    let mut u = Union::default();
    all.iter().for_each(|d| u.add(d));
    if empty && let Some(Datum::Range(r)) = all.first() {
        u.add(&Datum::Range(std::sync::Arc::new(RangeVal { oid: r.oid, span: None })));
    }
    u
}

impl Values {
    /// Add a value; false if it changes nothing
    fn add(&mut self, d: &Datum, c: &Class, many: bool) -> bool {
        match self {
            Values::Anything => false,
            Values::MinMax(low, high) => {
                let less = !low.is_null() && compare_datums(d, low).is_lt();
                let more = !high.is_null() && compare_datums(d, high).is_gt();
                if less {
                    *low = bound(d, false);
                }
                if more {
                    *high = bound(d, true);
                }
                less || more
            }
            Values::Multi(v) => {
                let new = insert(v, d, d);
                if new && v.len() > c.values * if many { 10 } else { 1 } {
                    compact(v, c.values);
                }
                new
            }
            Values::Bloom(bits, few) => {
                let h = hash(d);
                if few.contains(&h) || bits.iter().any(|b| b.has(h)) {
                    return false;
                }
                match bits.first_mut() {
                    Some(b) => b.add(h),
                    None => few.push(h),
                }
                if few.len() > FEW {
                    let mut b = Bits::new(c.distinct.abs().max(4.0 * FEW as f64), c.rate);
                    few.drain(..).for_each(|h| b.add(h));
                    bits.push(b);
                }
                true
            }
            Values::Around(all, empty) => match d {
                Datum::Range(r) => {
                    let Some((low, high)) = &r.span else {
                        return !std::mem::replace(empty, true);
                    };
                    let Some(Datum::Range(have)) = all.first() else { return false };
                    let Some((a, b)) = &have.span else {
                        all[0] = d.clone();
                        return true;
                    };
                    let (less, more) = (cmp_lower(low, a).is_lt(), cmp_upper(high, b).is_gt());
                    if less || more {
                        let span = (if less { low.clone() } else { a.clone() }, if more { high.clone() } else { b.clone() });
                        all[0] = Datum::Range(std::sync::Arc::new(RangeVal { oid: r.oid, span: Some(span) }));
                    }
                    less || more
                }
                Datum::Geo(g) => {
                    let (Some(b), Some(Datum::Geo(have))) = (geo::bounds(g), all.first()) else {
                        *self = Values::Anything;
                        return true;
                    };
                    let Some(a) = geo::bounds(have) else { return false };
                    let wide = geo::Rect {
                        high: geo::Point { x: a.high.x.max(b.high.x), y: a.high.y.max(b.high.y) },
                        low: geo::Point { x: a.low.x.min(b.low.x), y: a.low.y.min(b.low.y) },
                    };
                    let same = [(wide.high, a.high), (wide.low, a.low)].iter().all(|(p, q)| p.x == q.x && p.y == q.y);
                    if !same {
                        all[0] = Datum::Geo(std::sync::Arc::new(Geo::Box(wide)));
                    }
                    !same
                }
                d => {
                    let [first, last] = all.as_mut_slice() else { return false };
                    if compare_datums(d, first).is_lt() {
                        *first = d.clone();
                    } else if compare_datums(d, last).is_gt() {
                        *last = d.clone();
                    } else {
                        return false;
                    }
                    true
                }
            },
        }
    }

    /// The summary of one value
    fn of(d: &Datum, c: &Class, bits: Option<Bits>) -> Values {
        match c.kind {
            Kind::MinMax => Values::MinMax(bound(d, false), bound(d, true)),
            Kind::Multi => Values::Multi(vec![(d.clone(), d.clone())]),
            Kind::Bloom => {
                let mut v = Values::Bloom(bits.into_iter().collect(), vec![]);
                v.add(d, c, true);
                v
            }
            Kind::Inclusion(_) => match d {
                Datum::Range(r) => Values::Around(vec![d.clone()], r.span.is_none()),
                Datum::Geo(g) => geo::bounds(g).map_or(Values::Anything, |b| Values::Around(vec![Datum::Geo(std::sync::Arc::new(Geo::Box(b)))], false)),
                d => Values::Around(vec![d.clone(), d.clone()], false),
            },
        }
    }

    /// brin_*_union()
    fn join(&mut self, o: Values, c: &Class) {
        match (&mut *self, o) {
            (Values::Anything, _) => {}
            (_, Values::Anything) => *self = Values::Anything,
            (Values::MinMax(a, b), Values::MinMax(x, y)) => {
                if x.is_null() || !a.is_null() && compare_datums(&x, a).is_lt() {
                    *a = x;
                }
                if y.is_null() || !b.is_null() && compare_datums(&y, b).is_gt() {
                    *b = y;
                }
            }
            (Values::Multi(v), Values::Multi(w)) => w.iter().for_each(|(a, b)| {
                insert(v, a, b);
            }),
            (Values::Bloom(bits, few), Values::Bloom(more, hashes)) => {
                bits.extend(more);
                few.extend(hashes);
            }
            (Values::Around(_, e), Values::Around(all, empty)) => {
                *e |= empty;
                for d in all.iter().filter(|d| !matches!(d, Datum::Range(r) if r.span.is_none())) {
                    self.add(d, c, true);
                }
            }
            _ => *self = Values::Anything,
        }
    }

    /// brin_*_consistent(): can there be a value for all of these?
    fn consistent(&self, all: &[&Search]) -> bool {
        // (no error: what cannot be compared is looked at)
        let between = |low: &Datum, high: &Datum, s: &Search| {
            let above = |strict: bool| low.is_null() || matches!((compare_datums(low, &s.value), strict), (Ordering::Less, _) | (Ordering::Equal, false));
            let below = |strict: bool| high.is_null() || matches!((compare_datums(high, &s.value), strict), (Ordering::Greater, _) | (Ordering::Equal, false));
            match s.strategy {
                Strategy::Cmp(CmpOp::Lt) => above(true),
                Strategy::Cmp(CmpOp::Le) => above(false),
                Strategy::Cmp(CmpOp::Eq) => above(false) && below(false),
                Strategy::Cmp(CmpOp::Ge) => below(false),
                Strategy::Cmp(CmpOp::Gt) => below(true),
                _ => true,
            }
        };
        match self {
            Values::Anything => true,
            Values::MinMax(a, b) => all.iter().all(|s| between(a, b, s)),
            Values::Multi(v) => v.iter().any(|(a, b)| all.iter().all(|s| between(a, b, s))),
            Values::Bloom(bits, few) => all.iter().all(|s| {
                let h = hash(&s.value);
                few.contains(&h) || bits.iter().any(|b| b.has(h))
            }),
            Values::Around(v, empty) => {
                let page = [union_of(v, *empty)];
                all.iter().all(|s| match (s.strategy, v.first()) {
                    (Strategy::Cmp(CmpOp::Eq), _) => crate::gist::may_match(&page, &[Search { column: 0, strategy: Strategy::Equal, value: s.value.clone() }]),
                    (Strategy::Cmp(op), Some(r @ Datum::Range(_))) => {
                        let not = |o: RangeOp| call(o, &[r.clone(), s.value.clone()], &DataType::Bool).map_or(true, |d| d != Datum::Bool(true));
                        *empty || not(if matches!(op, CmpOp::Lt | CmpOp::Le) { RangeOp::After } else { RangeOp::Before })
                    }
                    _ => crate::gist::may_match(&page, &[Search { column: 0, ..(*s).clone() }]),
                })
            }
        }
    }
}

impl Summary {
    /// brin_memtuple's column: true if the value is new to it
    fn add(&mut self, d: &Datum, c: &Class, bits: Option<&Bits>) -> bool {
        if d.is_null() {
            return !std::mem::replace(&mut self.nulls, true);
        }
        let d = &if c.blanks { trimmed(d) } else { d.clone() };
        match &mut self.values {
            Some(v) => v.add(d, c, bits.is_some()),
            none => {
                *none = Some(Values::of(d, c, bits.cloned()));
                true
            }
        }
    }

    fn join(&mut self, o: Summary, c: &Class) {
        self.nulls |= o.nulls;
        match (&mut self.values, o.values) {
            (Some(a), Some(b)) => a.join(b, c),
            (a @ None, b) => *a = b,
            _ => {}
        }
    }

    /// The row of its entry
    fn row(mut self, c: &Class) -> Row {
        if let Some(Values::Multi(v)) = &mut self.values {
            compact(v, c.values);
        }
        let mut row = vec![Datum::Bool(self.nulls)];
        let Some(v) = self.values else { return row };
        let (tag, rest): (i16, Vec<Datum>) = match v {
            Values::MinMax(a, b) => (1, vec![a, b]),
            Values::Multi(v) => (2, v.into_iter().flat_map(|(a, b)| [a, b]).collect()),
            Values::Bloom(bits, few) => {
                let head = Datum::Int4(bits.len() as i32);
                (3, std::iter::once(head).chain(bits.into_iter().flat_map(|b| [Datum::Int4(b.hashes as i32), crate::adt::bytea::datum(b.data)])).chain(few.into_iter().map(|h| Datum::Oid(h))).collect())
            }
            Values::Around(all, empty) => (4, std::iter::once(Datum::Bool(empty)).chain(all).collect()),
            Values::Anything => (5, vec![]),
        };
        row.push(Datum::Int2(tag));
        row.extend(rest);
        row
    }

    fn read(row: &Row) -> Summary {
        let nulls = row.first() == Some(&Datum::Bool(true));
        let Some(Datum::Int2(tag)) = row.get(1) else { return Summary { nulls, values: None } };
        let rest = &row[2..];
        let values = match (tag, rest) {
            (1, [a, b]) => Values::MinMax(a.clone(), b.clone()),
            (2, v) => Values::Multi(v.chunks_exact(2).map(|p| (p[0].clone(), p[1].clone())).collect()),
            (3, [Datum::Int4(n), rest @ ..]) => {
                let (bits, few) = rest.split_at((*n as usize * 2).min(rest.len()));
                let bits = bits
                    .chunks_exact(2)
                    .filter_map(|p| match p {
                        [Datum::Int4(h), Datum::Bytea(b)] => Some(Bits { hashes: *h as u32, data: b.to_vec() }),
                        _ => None,
                    })
                    .collect();
                Values::Bloom(bits, few.iter().filter_map(|d| d.as_oid()).collect())
            }
            (4, [empty, all @ ..]) => Values::Around(all.to_vec(), *empty == Datum::Bool(true)),
            _ => Values::Anything,
        };
        Summary { nulls, values: Some(values) }
    }
}

fn trimmed(d: &Datum) -> Datum {
    match d {
        Datum::Text(s) if s.ends_with(' ') => Datum::Text(s.trim_end_matches(' ').into()),
        d => d.clone(),
    }
}

// ----------------------------------------------------------------------
// Entries
// ----------------------------------------------------------------------

/// What a range starts behind (None: it is the first)
type Start = Option<Key>;

fn entry(start: &Start, column: i16, writer: i64) -> Key {
    let mut k = vec![Datum::Int2(start.is_some() as i16)];
    k.extend(start.iter().flatten().cloned());
    k.extend([Datum::Int2(column), Datum::Int8(writer)]);
    k
}

/// The start, the column and the writer
fn parts(key: &Key) -> Option<(Start, i16, i64)> {
    let [first, pk @ .., Datum::Int2(column), Datum::Int8(writer)] = key.as_slice() else { return None };
    Some(((*first == Datum::Int2(1)).then(|| pk.to_vec()), *column, *writer))
}

/// A range, with all that is known of it
struct Range {
    start: Start,
    /// -1: not summarized
    rows: i32,
    columns: Vec<Summary>,
    keys: Vec<Key>,
}

/// Put entries that come in their order together
fn ranges(entries: Vec<(Key, Row)>, classes: &[Class]) -> Vec<Range> {
    let mut out: Vec<Range> = Vec::new();
    for (key, row) in entries {
        let Some((start, column, _)) = parts(&key) else { continue };
        if out.last().is_none_or(|r| r.start != start) {
            out.push(Range { start, rows: -1, columns: vec![Summary::default(); classes.len()], keys: vec![] });
        }
        let r = out.last_mut().expect("just made");
        r.keys.push(key);
        match usize::try_from(column) {
            Err(_) => r.rows = if let Some(Datum::Int4(n)) = row.first() { *n } else { -1 },
            Ok(k) if k < classes.len() => r.columns[k].join(Summary::read(&row), &classes[k]),
            _ => {}
        }
    }
    out
}

/// bringetbitmap(): the ranges of the table's key that can have a match, for
/// one of these lists of conditions
pub fn search(storage: &Storage, txn: &Txn, i: &Index, types: &[DataType], lists: &[KeyRange]) -> PgResult<Vec<KeyRange>> {
    let classes = classes(i, types);
    let all = ranges(storage.scan_range(txn, i.oid, &KeyRange::default())?, &classes);
    let clean = |s: &Search| if classes.get(s.column).is_some_and(|c| c.blanks) { Search { value: trimmed(&s.value), ..s.clone() } } else { s.clone() };
    let lists: Vec<Vec<Search>> = lists.iter().map(|l| l.search.iter().map(clean).collect()).collect();
    let one = |r: &Range, conds: &[Search]| {
        r.columns.iter().enumerate().all(|(k, c)| {
                let mine: Vec<&Search> = conds.iter().filter(|s| s.column == k).collect();
                let (nulls, others): (Vec<&Search>, Vec<&Search>) = mine.into_iter().partition(|s| matches!(s.strategy, Strategy::Null | Strategy::NotNull));
                nulls.iter().all(|s| if s.strategy == Strategy::Null { c.nulls } else { c.values.is_some() }) && (others.is_empty() || c.values.as_ref().is_some_and(|v| v.consistent(&others)))
            })
    };
    let matches = |r: &Range| r.rows < 0 || lists.iter().any(|l| one(r, l));
    let mut out: Vec<KeyRange> = Vec::new();
    let mut open = false;
    for (n, r) in all.iter().enumerate() {
        if !matches(r) {
            open = false;
            continue;
        }
        let hi = all.get(n + 1).and_then(|r| r.start.clone()).map(|k| (k, true));
        match out.last_mut().filter(|_| open) {
            Some(last) => last.hi = hi,
            None => out.push(KeyRange { lo: r.start.clone().map(|k| (k, false)), hi, ..Default::default() }),
        }
        open = true;
    }
    Ok(out)
}

/// brininsert()
pub fn add(storage: &Storage, txn: &Txn, i: &Index, types: &[DataType], key: &[Datum], vals: &[Datum]) -> PgResult<()> {
    storage.with_newest(txn, || {
        // the range that the row is in: it starts before the key
        let mut before = KeyRange { hi: Some((std::iter::once(Datum::Int2(1)).chain(key.iter().cloned()).collect(), false)), ..Default::default() };
        let last = loop {
            let (found, next) = storage.scan_some(txn, i.oid, &before, true, 1, None)?;
            match (found.into_iter().next(), next) {
                (Some((k, _)), _) => break k,
                (None, Some(k)) => before.hi = Some((k, false)),
                (None, None) => return Ok(()),
            }
        };
        let Some((start, ..)) = parts(&last) else { return Ok(()) };
        let mut prefix = entry(&start, 0, 0);
        prefix.truncate(prefix.len() - 2);
        let entries = storage.scan_range(txn, i.oid, &KeyRange { lo: Some((prefix.clone(), true)), hi: Some((prefix, true)), ..Default::default() })?;
        let classes = classes(i, types);
        let own: Vec<(Key, Row)> = entries.iter().filter(|e| parts(&e.0).is_some_and(|p| p.2 == txn.oxid() as i64)).cloned().collect();
        let Some(range) = ranges(entries, &classes).pop().filter(|r| r.rows >= 0) else { return Ok(()) };
        for (k, ((d, mut have), c)) in vals.iter().zip(range.columns).zip(&classes).enumerate() {
            if !have.add(d, c, None) {
                continue;
            }
            let key = entry(&start, k as i16, txn.oxid() as i64);
            let old = own.iter().find(|e| e.0 == key);
            let mut mine = old.map(|e| Summary::read(&e.1)).unwrap_or_default();
            mine.add(d, c, None);
            storage.write(txn, i.oid, key, if old.is_some() { WriteMode::Update } else { WriteMode::Insert }, Some(mine.row(c)))?;
        }
        Ok(())
    })
}

/// summarize_range(): the entries of a range with these rows
fn write(storage: &Storage, txn: &Txn, i: &Index, classes: &[Class], start: &Start, rows: Option<&[Vec<Datum>]>) -> PgResult<()> {
    let count = Datum::Int4(rows.map_or(-1, |r| r.len() as i32));
    storage.write(txn, i.oid, entry(start, -1, 0), WriteMode::Insert, Some(vec![count]))?;
    let Some(rows) = rows else { return Ok(()) };
    for (k, c) in classes.iter().enumerate() {
        // brin_bloom_get_ndistinct()
        let most = rows.len().max(1) as f64;
        let distinct = if c.distinct < 0.0 { -c.distinct * most } else { c.distinct }.max(16.0).min(most.max(16.0));
        let bits = Bits::new(distinct, c.rate);
        let mut s = Summary::default();
        for r in rows {
            crate::interrupt::check_for_interrupts()?;
            s.add(&r[k], c, Some(&bits));
        }
        storage.write(txn, i.oid, entry(start, k as i16, 0), WriteMode::Insert, Some(s.row(c)))?;
    }
    Ok(())
}

/// The keys and values of rows in their order: ranges of `size` rows are
/// made of them, those that `wanted` says (by their number from here) are
/// summarized; then an open one for what comes later. `partial`: also what
/// is left at the end. How many were summarized
fn cut(storage: &Storage, txn: &Txn, i: &Index, classes: &[Class], start: Start, rows: &[(&Key, Vec<Datum>)], size: usize, partial: bool, wanted: &dyn Fn(usize) -> bool) -> PgResult<i32> {
    let (mut start, mut done) = (start, 0);
    for (n, chunk) in rows.chunks(size.max(1)).enumerate() {
        if chunk.len() < size && !partial {
            break;
        }
        let vals: Vec<Vec<Datum>> = chunk.iter().map(|r| r.1.clone()).collect();
        let yes = wanted(n);
        write(storage, txn, i, classes, &start, yes.then_some(&vals))?;
        done += yes as i32;
        start = chunk.last().map(|r| r.0.clone());
    }
    write(storage, txn, i, classes, &start, None)?;
    Ok(done)
}

/// How many rows make a range
fn size(t: &crate::catalog::Table, i: &Index, rows: &[(Key, Row)]) -> usize {
    if rows.is_empty() {
        return 1;
    }
    let (n, pages) = crate::statistics::heap_size(t, rows.iter().map(|r| &r.1));
    ((pages_per_range(i.more.as_deref()) * n as f64 / pages.max(1) as f64).round() as usize).max(1)
}

type Valued<'v> = &'v dyn Fn(&Row) -> PgResult<Option<Vec<Datum>>>;

/// The rows that the index has something of
fn valued<'r>(rows: &'r [(Key, Row)], values: Valued) -> PgResult<Vec<(&'r Key, Vec<Datum>)>> {
    let mut out = Vec::with_capacity(rows.len());
    for (k, row) in rows {
        if let Some(v) = values(row)? {
            out.push((k, v));
        }
    }
    Ok(out)
}

/// brinbuild()
pub fn build(storage: &Storage, txn: &Txn, t: &crate::catalog::Table, i: &Index, types: &[DataType], rows: &[(Key, Row)], values: Valued) -> PgResult<()> {
    cut(storage, txn, i, &classes(i, types), None, &valued(rows, values)?, size(t, i, rows), true, &|_| true).map(|_| ())
}

/// brinsummarize(). `only`: the range with this number. The caller has a
/// lock that keeps writers out
pub fn summarize(storage: &Storage, txn: &Txn, t: &crate::catalog::Table, i: &Index, types: &[DataType], only: Option<usize>, partial: bool, values: Valued) -> PgResult<i32> {
    storage.with_newest(txn, || {
        let classes = classes(i, types);
        let mut all = ranges(storage.scan_range(txn, i.oid, &KeyRange::default())?, &classes);
        let mut done = 0;
        let rows_of = |start: &Start, end: Option<&Range>| {
            storage.scan_range(txn, t.oid, &KeyRange { lo: start.clone().map(|k| (k, false)), hi: end.and_then(|r| r.start.clone()).map(|k| (k, true)), ..Default::default() })
        };
        let forget = |r: &Range| r.keys.iter().try_for_each(|k| storage.write(txn, i.oid, k.clone(), WriteMode::Delete, None).map(|_| ()));
        // those that were taken out of it
        for n in 0..all.len().saturating_sub(1) {
            if all[n].rows >= 0 || only.is_some_and(|o| o != n) {
                continue;
            }
            let rows = rows_of(&all[n].start, all.get(n + 1))?;
            let vals: Vec<Vec<Datum>> = valued(&rows, values)?.into_iter().map(|r| r.1).collect();
            forget(&all[n])?;
            write(storage, txn, i, &classes, &all[n].start, Some(&vals))?;
            done += 1;
        }
        // and what is behind the last
        let Some(tail) = all.pop() else { return Ok(done) };
        let first = all.len();
        if only.is_some_and(|o| o < first) {
            return Ok(done);
        }
        let mut rows = rows_of(&tail.start, None)?;
        if rows.is_empty() {
            return Ok(done);
        }
        let mut size = size(t, i, &rows);
        let mut from = tail.start.clone();
        // (one that was not full when it was made gets the next rows)
        if only.is_none()
            && let Some(last) = all.last().filter(|r| r.rows >= 0 && (r.rows as usize) < size)
        {
            from = last.start.clone();
            rows = rows_of(&from, None)?;
            size = self::size(t, i, &rows);
            if rows.len() < size && !partial {
                return Ok(done);
            }
            forget(last)?;
        }
        if only.is_some_and(|o| (o - first) * size >= rows.len()) || rows.len() < size && !partial {
            return Ok(done);
        }
        forget(&tail)?;
        Ok(done + cut(storage, txn, i, &classes, from, &valued(&rows, values)?, size, partial, &|n| only.is_none_or(|o| o == first + n))?)
    })
}

/// brinRevmapDesummarizeRange(): every search looks at the range again
pub fn desummarize(storage: &Storage, txn: &Txn, i: &Index, types: &[DataType], n: usize) -> PgResult<()> {
    storage.with_newest(txn, || {
        let classes = classes(i, types);
        let all = ranges(storage.scan_range(txn, i.oid, &KeyRange::default())?, &classes);
        let Some(r) = all.get(n).filter(|r| r.rows >= 0) else { return Ok(()) };
        for k in &r.keys {
            storage.write(txn, i.oid, k.clone(), WriteMode::Delete, None)?;
        }
        write(storage, txn, i, &classes, &r.start, None)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn class(kind: Kind) -> Class {
        Class { kind, blanks: false, values: 8, distinct: 100.0, rate: 0.01 }
    }
    fn look(op: CmpOp, v: Datum) -> Search {
        Search { column: 0, strategy: Strategy::Cmp(op), value: v }
    }

    #[test]
    fn intervals() {
        let c = class(Kind::Multi);
        let mut s = Summary::default();
        for v in (0..100).chain(1000..1100).chain([5000]) {
            s.add(&Datum::Int4(v), &c, None);
        }
        let s = Summary::read(&s.row(&c));
        let v = s.values.unwrap();
        for (x, there) in [(50, true), (500, false), (1050, true), (3000, false), (5000, true), (6000, false)] {
            assert_eq!(v.consistent(&[&look(CmpOp::Eq, Datum::Int4(x))]), there, "{x}");
        }
        assert!(!v.consistent(&[&look(CmpOp::Gt, Datum::Int4(1100)), &look(CmpOp::Lt, Datum::Int4(5000))]));
    }

    #[test]
    fn filters() {
        let c = class(Kind::Bloom);
        let mut s = Summary::default();
        (0..100).for_each(|v| {
            s.add(&Datum::Int8(v * 7), &c, Some(&Bits::new(100.0, 0.01)));
        });
        let s = Summary::read(&s.row(&c)).values.unwrap();
        assert!((0..100).all(|v| s.consistent(&[&look(CmpOp::Eq, Datum::Int4(v * 7))])));
        assert!((0..1000).filter(|v| s.consistent(&[&look(CmpOp::Eq, Datum::Int8(v * 7 + 1))])).count() < 40);
    }

    #[test]
    fn long_strings() {
        let c = class(Kind::MinMax);
        let mut s = Summary::default();
        let long = "é".repeat(500);
        s.add(&Datum::Text(long.as_str().into()), &c, None);
        let v = Summary::read(&s.row(&c)).values.unwrap();
        assert!(v.consistent(&[&look(CmpOp::Eq, Datum::Text(long.into()))]));
        assert!(!v.consistent(&[&look(CmpOp::Lt, Datum::Text("a".into()))]));
    }
}
