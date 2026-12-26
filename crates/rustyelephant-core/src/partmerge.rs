//! The bounds of partitioned tables, and of joins of them: which partitions
//! of two sides can have rows that match.
//!
//! Ported from partbounds.c of PostgreSQL.
//!
//! Portions Copyright (c) 1996-2026, PostgreSQL Global Development Group
//! Portions Copyright (c) 1994, Regents of the University of California

use crate::partition::{Bound, PartDesc, RangeDatum, cmp_bounds};
use crate::plan::JoinType;
use crate::types::{Datum, compare_datums};
use std::cmp::Ordering;

/// PartitionBoundInfo
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Bounds {
    pub count: usize,
    strategy: char,
    /// lists: the values in order, and the partition of each
    values: Vec<(Datum, usize)>,
    null: Option<usize>,
    default: Option<usize>,
    /// ranges in order: from, to, the partition
    ranges: Vec<(Vec<RangeDatum>, Vec<RangeDatum>, usize)>,
    remainders: Vec<Option<usize>>,
}

/// The partitions that make up each partition of a join
pub type Pairs = Vec<(Option<usize>, Option<usize>)>;

impl Bounds {
    pub fn of(d: &PartDesc) -> Bounds {
        let ranges = d.parts.iter().enumerate().filter_map(|(i, p)| if let Bound::Range(l, u) = &p.1 { Some((l.clone(), u.clone(), i)) } else { None }).collect();
        Bounds { count: d.parts.len(), strategy: d.strategy, values: d.values.clone(), null: d.null, default: d.default, ranges, remainders: d.remainders.clone() }
    }

    /// partitions_are_ordered(): is every row of a partition before those of
    /// the next one? `live`: the partitions that are read
    pub fn ordered(&self, live: &[usize]) -> bool {
        if self.default.is_some_and(|d| live.contains(&d)) {
            return false;
        }
        match self.strategy {
            'r' => true,
            // (interleaved_parts: one with values around those of others, or
            // with NULL and other values)
            'l' => !live.iter().any(|p| {
                let runs = self.values.iter().enumerate().filter(|(i, v)| v.1 == *p && (*i == 0 || self.values[i - 1].1 != *p)).count();
                runs > 1 || (self.null == Some(*p) && runs > 0)
            }),
            _ => false,
        }
    }
}

/// PartitionMap: where the partitions of one side of the join went
struct Map {
    merged: Vec<Option<usize>>,
    /// with a partition of the other side
    both: Vec<bool>,
    old: Vec<Option<usize>>,
    moved: bool,
}

impl Map {
    /// init_partition_map()
    fn new(n: usize) -> Map {
        Map { merged: vec![None; n], both: vec![false; n], old: vec![None; n], moved: false }
    }

    /// merge_partition_with_dummy()
    fn alone(&mut self, i: usize, next: &mut usize) -> usize {
        self.merged[i] = Some(*next);
        *next += 1;
        *next - 1
    }
}

/// merge_matching_partitions()
fn matching(o: &mut Map, i: &mut Map, x: usize, y: usize, next: &mut usize) -> Option<usize> {
    match (o.merged[x], i.merged[y]) {
        (Some(a), Some(b)) if a == b => Some(a),
        (Some(a), Some(b)) => {
            if o.both[x] || i.both[y] {
                return None;
            }
            (o.both[x], i.both[y]) = (true, true);
            if a < b {
                i.merged[y] = Some(a);
                i.moved = true;
                i.old[y] = Some(b);
            } else {
                o.merged[x] = Some(b);
                o.moved = true;
                o.old[x] = Some(a);
            }
            Some(a.min(b))
        }
        (None, None) => {
            let m = *next;
            *next += 1;
            (o.merged[x], i.merged[y]) = (Some(m), Some(m));
            (o.both[x], i.both[y]) = (true, true);
            Some(m)
        }
        (Some(a), None) if !o.both[x] => {
            i.merged[y] = Some(a);
            (o.both[x], i.both[y]) = (true, true);
            Some(a)
        }
        (None, Some(b)) if !i.both[y] => {
            o.merged[x] = Some(b);
            (o.both[x], i.both[y]) = (true, true);
            Some(b)
        }
        _ => None,
    }
}

struct Merge {
    outer: Map,
    inner: Map,
    outer_default: Option<usize>,
    inner_default: Option<usize>,
    next: usize,
    default: Option<usize>,
    full: bool,
    /// IS_OUTER_JOIN()
    outside: bool,
}

impl Merge {
    /// process_outer_partition(): a partition of the outer side that has no
    /// match. None: give up; Some(None): it is not in the result
    fn outer_alone(&mut self, x: usize) -> Option<Option<usize>> {
        let Some(d) = self.inner_default else {
            if !self.outside {
                return Some(None);
            }
            return Some(Some(self.outer.merged[x].unwrap_or_else(|| self.outer.alone(x, &mut self.next))));
        };
        if self.outer_default.is_some() {
            return None;
        }
        let m = matching(&mut self.outer, &mut self.inner, x, d, &mut self.next)?;
        if self.full {
            self.default.get_or_insert(m);
        }
        Some(Some(m))
    }

    /// process_inner_partition()
    fn inner_alone(&mut self, y: usize) -> Option<Option<usize>> {
        let Some(d) = self.outer_default else {
            if !self.full {
                return Some(None);
            }
            return Some(Some(self.inner.merged[y].unwrap_or_else(|| self.inner.alone(y, &mut self.next))));
        };
        if self.inner_default.is_some() {
            return None;
        }
        let m = matching(&mut self.outer, &mut self.inner, d, y, &mut self.next)?;
        if self.outside {
            self.default.get_or_insert(m);
        }
        Some(Some(m))
    }

    /// merge_null_partitions()
    fn nulls(&mut self, outer: Option<usize>, inner: Option<usize>) -> Option<usize> {
        let outer = outer.filter(|x| self.outer.merged[*x].is_none());
        let inner = inner.filter(|y| self.inner.merged[*y].is_none());
        match (outer, inner) {
            (Some(x), None) if self.outside => Some(self.outer.alone(x, &mut self.next)),
            (None, Some(y)) if self.full => Some(self.inner.alone(y, &mut self.next)),
            (Some(x), Some(y)) if self.outside => matching(&mut self.outer, &mut self.inner, x, y, &mut self.next),
            _ => None,
        }
    }

    /// merge_default_partitions()
    fn defaults(&mut self) {
        match (self.outer_default, self.inner_default) {
            (Some(x), None) if self.outside && self.outer.merged[x].is_none() => self.default = Some(self.outer.alone(x, &mut self.next)),
            (None, Some(y)) if self.full && self.inner.merged[y].is_none() => self.default = Some(self.inner.alone(y, &mut self.next)),
            (Some(x), Some(y)) => self.default = matching(&mut self.outer, &mut self.inner, x, y, &mut self.next),
            _ => {}
        }
    }

    /// generate_matching_part_pairs()
    fn pairs(&self) -> (Pairs, Vec<Option<usize>>) {
        let mut all: Pairs = vec![(None, None); self.next];
        for (i, m) in self.outer.merged.iter().enumerate() {
            if let Some(m) = m {
                all[*m].0 = Some(i);
            }
        }
        for (i, m) in self.inner.merged.iter().enumerate() {
            if let Some(m) = m {
                all[*m].1 = Some(i);
            }
        }
        // (what was merged with another one later leaves a gap)
        let mut place = Vec::new();
        let mut n = 0;
        for p in &all {
            place.push((*p != (None, None)).then_some(n));
            n += usize::from(*p != (None, None));
        }
        all.retain(|p| *p != (None, None));
        (all, place)
    }
}

/// partition_bounds_merge(). `gone`: is a partition of that side not read?
pub fn merge(outer: &Bounds, inner: &Bounds, outer_gone: &dyn Fn(usize) -> bool, inner_gone: &dyn Fn(usize) -> bool, join: JoinType) -> Option<(Bounds, Pairs)> {
    let mut m = Merge {
        outer: Map::new(outer.count),
        inner: Map::new(inner.count),
        outer_default: outer.default.filter(|d| !outer_gone(*d)),
        inner_default: inner.default.filter(|d| !inner_gone(*d)),
        next: 0,
        default: None,
        full: join == JoinType::Full,
        outside: matches!(join, JoinType::Left | JoinType::Full | JoinType::Anti),
    };
    let mut out = Bounds { strategy: outer.strategy, ..Default::default() };
    match outer.strategy {
        'l' => merge_lists(&mut m, &mut out, outer, inner, outer_gone, inner_gone)?,
        'r' => merge_ranges(&mut m, &mut out, outer, inner, outer_gone, inner_gone, join)?,
        _ => return None,
    }
    if m.next == 0 {
        return None;
    }
    // fix_merged_indexes()
    let mut new: Vec<usize> = (0..m.next).collect();
    for map in [&m.outer, &m.inner] {
        for (old, now) in map.old.iter().zip(&map.merged) {
            if let (Some(o), Some(n)) = (old, now) {
                new[*o] = *n;
            }
        }
    }
    let (pairs, place) = m.pairs();
    let at = |i: usize| place[new[i]].or(place[i]).unwrap_or(0);
    out.values.iter_mut().for_each(|v| v.1 = at(v.1));
    out.ranges.iter_mut().for_each(|v| v.2 = at(v.2));
    out.null = out.null.map(at);
    out.default = m.default.map(at);
    out.count = pairs.len();
    Some((out, pairs))
}

/// merge_list_bounds()
fn merge_lists(m: &mut Merge, out: &mut Bounds, outer: &Bounds, inner: &Bounds, outer_gone: &dyn Fn(usize) -> bool, inner_gone: &dyn Fn(usize) -> bool) -> Option<()> {
    let mut o = outer.values.iter().filter(|v| !outer_gone(v.1)).peekable();
    let mut i = inner.values.iter().filter(|v| !inner_gone(v.1)).peekable();
    loop {
        let order = match (o.peek(), i.peek()) {
            (None, None) => break,
            (None, _) => Ordering::Greater,
            (_, None) => Ordering::Less,
            (Some(a), Some(b)) => compare_datums(&a.0, &b.0),
        };
        let (value, merged) = match order {
            Ordering::Equal => {
                let (a, b) = (o.next()?, i.next()?);
                (&a.0, Some(matching(&mut m.outer, &mut m.inner, a.1, b.1, &mut m.next)?))
            }
            Ordering::Less => {
                let a = o.next()?;
                (&a.0, m.outer_alone(a.1)?)
            }
            Ordering::Greater => {
                let b = i.next()?;
                (&b.0, m.inner_alone(b.1)?)
            }
        };
        if let Some(k) = merged.filter(|k| m.default != Some(*k)) {
            out.values.push((value.clone(), k));
        }
    }
    let (x, y) = (outer.null.filter(|n| !outer_gone(*n)), inner.null.filter(|n| !inner_gone(*n)));
    out.null = m.nulls(x, y);
    m.defaults();
    Some(())
}

/// merge_range_bounds()
fn merge_ranges(m: &mut Merge, out: &mut Bounds, outer: &Bounds, inner: &Bounds, outer_gone: &dyn Fn(usize) -> bool, inner_gone: &dyn Fn(usize) -> bool, join: JoinType) -> Option<()> {
    let mut o = outer.ranges.iter().filter(|v| !outer_gone(v.2)).peekable();
    let mut i = inner.ranges.iter().filter(|v| !inner_gone(v.2)).peekable();
    let lower = |a: &[RangeDatum], b: &[RangeDatum]| cmp_bounds(a, true, b, true);
    let upper = |a: &[RangeDatum], b: &[RangeDatum]| cmp_bounds(a, false, b, false);
    loop {
        // compare_range_partitions()
        let order = match (o.peek(), i.peek()) {
            (None, None) => break,
            (None, _) => Ordering::Greater,
            (_, None) => Ordering::Less,
            (Some(a), Some(b)) if cmp_bounds(&a.0, true, &b.1, false) > 0 => Ordering::Greater,
            (Some(a), Some(b)) if cmp_bounds(&a.1, false, &b.0, true) < 0 => Ordering::Less,
            _ => Ordering::Equal,
        };
        let (from, to, merged) = match order {
            Ordering::Equal => {
                let (a, b) = (o.next()?, i.next()?);
                let k = matching(&mut m.outer, &mut m.inner, a.2, b.2, &mut m.next)?;
                let (l, u) = (lower(&a.0, &b.0), upper(&a.1, &b.1));
                // the next partition of one side is not to match, too
                if u > 0 && i.peek().is_some_and(|n| cmp_bounds(&a.1, false, &n.0, true) > 0) {
                    return None;
                }
                if u < 0 && o.peek().is_some_and(|n| cmp_bounds(&n.0, true, &b.1, false) < 0) {
                    return None;
                }
                // nor the default partition
                if (m.outer_default.is_some() && (l > 0 || u < 0)) || (m.inner_default.is_some() && (l < 0 || u > 0)) {
                    return None;
                }
                // get_merged_range_bounds()
                let (from, to) = match join {
                    JoinType::Inner | JoinType::Semi => (if l > 0 { &a.0 } else { &b.0 }, if u < 0 { &a.1 } else { &b.1 }),
                    JoinType::Full => (if l < 0 { &a.0 } else { &b.0 }, if u > 0 { &a.1 } else { &b.1 }),
                    _ => (&a.0, &a.1),
                };
                (from, to, Some(k))
            }
            Ordering::Less => {
                let a = o.next()?;
                (&a.0, &a.1, m.outer_alone(a.2)?)
            }
            Ordering::Greater => {
                let b = i.next()?;
                (&b.0, &b.1, m.inner_alone(b.2)?)
            }
        };
        if let Some(k) = merged.filter(|k| m.default != Some(*k)) {
            out.ranges.push((from.clone(), to.clone(), k));
        }
    }
    m.defaults();
    Some(())
}
