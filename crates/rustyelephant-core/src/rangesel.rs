//! Port of src/backend/utils/adt/rangetypes_selfuncs.c and
//! multirangetypes_selfuncs.c (PostgreSQL 19.0): how many rows the
//! operators of ranges find.
//!
//! Portions Copyright (c) 1996-2026, PostgreSQL Global Development Group
//! Portions Copyright (c) 1994, Regents of the University of California

use crate::adt::rangetypes::{Bound, cmp_bounds, distance, whole};
use crate::pgcat::{self, get_multirange_range};
use crate::statistics::{ColumnStats, KIND_RANGE_BOUNDS, KIND_RANGE_LENGTHS};
use crate::types::Datum;
use std::cmp::Ordering;

/// default_range_selectivity()
pub fn default(op: &str) -> f64 {
    match op {
        // (contained by, with an element: DEFAULT_RANGE_INEQ_SEL)
        "@>" | "<@" => 0.005,
        "<" | "<=" | ">" | ">=" | "<<" | ">>" | "&<" | "&>" => 0.3333333333333333,
        _ => 0.01,
    }
}

/// A bound, and is it a lower one?
type End<'a> = (&'a Bound, bool);

struct Hist<'a> {
    /// of the type of ranges
    oid: u32,
    lower: Vec<&'a Bound>,
    upper: Vec<&'a Bound>,
    lengths: Vec<f64>,
}

/// rangesel() and multirangesel(), for a constant on the right: the column
/// has values of the type `ty`
pub fn restriction(op: &str, ty: u32, stats: Option<&ColumnStats>, value: &Datum) -> f64 {
    if value.is_null() {
        return 0.0;
    }
    let ty = crate::pgtype::base_oid(ty);
    let multi = get_multirange_range(ty);
    let oid = if multi != 0 { multi } else { ty };
    let elem;
    let span = match value {
        Datum::Range(r) if r.oid == oid => whole(value),
        Datum::Multirange(m) if multi != 0 && m.oid == ty => whole(value),
        Datum::Range(_) | Datum::Multirange(_) => return default(op),
        // an element is the range with nothing else in it
        d if op == "@>" => {
            elem = Bound { val: Some(d.clone()), inc: true };
            Some((elem.clone(), elem))
        }
        _ => return default(op),
    };
    let one = matches!(value, Datum::Range(_) | Datum::Multirange(_));
    let nulls = stats.map_or(0.0, |s| s.null_frac as f64);
    let empty = stats.and_then(|s| s.slot(KIND_RANGE_LENGTHS)).and_then(|s| s.numbers.first()).map_or(0.0, |f| *f as f64);
    let share = match span {
        None => match op {
            "<@" | "<=" => empty,
            "@>" | ">=" => 1.0,
            ">" => 1.0 - empty,
            _ => 0.0,
        },
        Some((lower, upper)) => {
            let found = histogram(op, oid, stats, &lower, &upper, one).unwrap_or_else(|| default(op));
            if op == "<@" { (1.0 - empty) * found + empty } else { (1.0 - empty) * found }
        }
    };
    (share * (1.0 - nulls)).clamp(0.0, 1.0)
}

/// calc_hist_selectivity()
fn histogram(op: &str, oid: u32, stats: Option<&ColumnStats>, lower: &Bound, upper: &Bound, range: bool) -> Option<f64> {
    let s = stats?;
    let bounds: Vec<&(Bound, Bound)> = s.slot(KIND_RANGE_BOUNDS)?.values.iter().filter_map(|d| if let Datum::Range(r) = d { r.span.as_ref() } else { None }).collect();
    if bounds.len() < 2 {
        return None;
    }
    let mut h = Hist { oid, lower: bounds.iter().map(|b| &b.0).collect(), upper: bounds.iter().map(|b| &b.1).collect(), lengths: vec![] };
    if range && matches!(op, "@>" | "<@") {
        h.lengths = s.slot(KIND_RANGE_LENGTHS)?.values.iter().filter_map(|d| if let Datum::Float8(f) = d { Some(*f) } else { None }).collect();
        if h.lengths.len() < 2 {
            return None;
        }
    }
    let (lo, hi) = ((lower, true), (upper, false));
    Some(match op {
        "<" => h.scalar(lo, true, false),
        "<=" => h.scalar(lo, true, true),
        ">" => 1.0 - h.scalar(lo, true, false),
        ">=" => 1.0 - h.scalar(lo, true, true),
        "<<" => h.scalar(lo, false, false),
        ">>" => 1.0 - h.scalar(hi, true, true),
        "&>" => 1.0 - h.scalar(lo, true, false),
        "&<" => h.scalar(hi, false, true),
        "&&" => 1.0 - (h.scalar(lo, false, false) + (1.0 - h.scalar(hi, true, true))),
        "@>" if !range => 1.0 - (h.scalar(lo, false, false) + (1.0 - h.scalar(hi, true, true))),
        "@>" => h.contains(lo, hi),
        "<@" if lower.val.is_none() => h.scalar(hi, false, true),
        "<@" if upper.val.is_none() => 1.0 - h.scalar(lo, true, false),
        "<@" => h.contained(lo, upper),
        _ => return None,
    })
}

impl Hist<'_> {
    fn side(&self, lower: bool) -> &[&Bound] {
        if lower { &self.lower } else { &self.upper }
    }

    /// calc_hist_selectivity_scalar(), over the lower or the upper bounds
    fn scalar(&self, value: End, lower: bool, equal: bool) -> f64 {
        let h = self.side(lower);
        let i = self.search(value, lower, equal);
        let bins = (h.len() - 1) as f64;
        let mut s = i.max(0) as f64 / bins;
        if i >= 0 && (i as usize) < h.len() - 1 {
            s += self.position(value, lower, i as usize) / bins;
        }
        s
    }

    /// rbound_bsearch()
    fn search(&self, value: End, lower: bool, equal: bool) -> isize {
        let before = |b: &&Bound| match cmp_bounds(b, lower, value.0, value.1) {
            Ordering::Less => true,
            Ordering::Equal => equal,
            Ordering::Greater => false,
        };
        self.side(lower).partition_point(|b| before(b)) as isize - 1
    }

    /// The difference of two values by the type's subtype_diff
    fn diff(&self, a: &Datum, b: &Datum) -> Option<f64> {
        distance(self.oid, a, b)
    }

    /// get_position(): where in a bin
    fn position(&self, value: End, lower: bool, bin: usize) -> f64 {
        let h = self.side(lower);
        match (&h[bin].val, &h[bin + 1].val) {
            (Some(a), Some(b)) => {
                let Some(v) = &value.0.val else { return 0.5 };
                let Some(width) = self.diff(b, a).filter(|w| *w > 0.0) else { return 0.5 };
                match self.diff(v, a).map(|d| d / width) {
                    Some(p) if !p.is_nan() => p.clamp(0.0, 1.0),
                    _ => 0.5,
                }
            }
            (None, Some(_)) => if value.0.val.is_none() && value.1 { 0.0 } else { 1.0 },
            (Some(_), None) => if value.0.val.is_none() && !value.1 { 1.0 } else { 0.0 },
            (None, None) => 0.5,
        }
    }

    /// get_distance()
    fn distance(&self, a: End, b: End) -> f64 {
        match (&a.0.val, &b.0.val) {
            (Some(x), Some(y)) => self.diff(y, x).filter(|d| *d >= 0.0).unwrap_or(1.0),
            (None, None) if a.1 == b.1 => 0.0,
            _ => f64::INFINITY,
        }
    }

    /// calc_length_hist_frac(): the average share of lengths that are
    /// below a length between two
    fn shorter(&self, length1: f64, length2: f64, equal: bool) -> f64 {
        let h = &self.lengths;
        let last = h.len() - 1;
        if length2 < 0.0 {
            return 0.0;
        }
        if length2.is_infinite() && equal {
            return 1.0;
        }
        // get_len_position()
        let position = |v: f64, a: f64, b: f64| match (a.is_infinite(), b.is_infinite()) {
            (false, false) => if v.is_infinite() { 0.5 } else { 1.0 - (b - v) / (b - a) },
            (true, false) => 1.0,
            (true, true) => 0.0,
            (false, true) => 0.5,
        };
        // length_hist_bsearch()
        let at = h.partition_point(|x| *x < length1 || equal && *x <= length1);
        if at > last {
            return 1.0;
        }
        let (mut i, pos) = if at == 0 { (0, 0.0) } else { (at - 1, position(length1, h[at - 1], h[at])) };
        let mut pb = (i as f64 + pos) / last as f64;
        let mut b = length1;
        if length2 == length1 {
            return pb;
        }
        let mut area = 0.0;
        let (mut a, mut pa);
        while i < last {
            let end = h[i + 1];
            if !(end < length2 || equal && end <= length2) {
                break;
            }
            (a, pa) = (b, pb);
            b = end;
            pb = i as f64 / last as f64;
            if pa > 0.0 || pb > 0.0 {
                area += 0.5 * (pb + pa) * (b - a);
            }
            i += 1;
        }
        (a, pa) = (b, pb);
        b = length2;
        let pos = if i >= last || h[i] == h[i + 1] { 0.0 } else { position(length2, h[i], h[i + 1]) };
        pb = (i as f64 + pos) / last as f64;
        if pa > 0.0 || pb > 0.0 {
            area += 0.5 * (pb + pa) * (b - a);
        }
        if area.is_infinite() && length2.is_infinite() { 0.5 } else { area / (length2 - length1) }
    }

    /// calc_hist_selectivity_contained(): column <@ constant
    fn contained(&self, lower: End, upper: &Bound) -> f64 {
        // the upper bound as a lower one, to compare it with those
        let turned = Bound { val: upper.val.clone(), inc: !upper.inc };
        let upper = (&turned, true);
        let i = self.search(upper, true, false);
        if i < 0 {
            return 0.0;
        }
        let top = (i as usize).min(self.lower.len() - 2);
        let bins = (self.lower.len() - 1) as f64;
        let mut before = 0.0;
        let mut width = self.position(upper, true, top);
        let mut sum = 0.0;
        for i in (0..=top).rev() {
            let last = cmp_bounds(self.lower[i], true, lower.0, true) == Ordering::Less;
            let dist = if last {
                width = f64::max(width - self.position(lower, true, i), 0.0);
                self.distance(lower, upper)
            } else {
                self.distance((self.lower[i], true), upper)
            };
            sum += self.shorter(before, dist, true) * width / bins;
            if last {
                break;
            }
            width = 1.0;
            before = dist;
        }
        sum
    }

    /// calc_hist_selectivity_contains(): column @> constant
    fn contains(&self, lower: End, upper: End) -> f64 {
        let i = self.search(lower, true, true);
        if i < 0 {
            return 0.0;
        }
        let top = (i as usize).min(self.lower.len() - 2);
        let bins = (self.lower.len() - 1) as f64;
        let mut width = self.position(lower, true, top);
        let mut before = self.distance(lower, upper);
        let mut sum = 0.0;
        for i in (0..=top).rev() {
            let dist = self.distance((self.lower[i], true), upper);
            sum += (1.0 - self.shorter(before, dist, false)) * width / bins;
            width = 1.0;
            before = dist;
        }
        sum
    }
}

/// The operator with the column on its left; None: there is none
pub fn commuted(opno: u32) -> Option<&'static str> {
    pgcat::oper_row(opno).filter(|o| o.com != 0).and_then(|o| pgcat::oper_row(o.com)).map(|o| o.name)
}
