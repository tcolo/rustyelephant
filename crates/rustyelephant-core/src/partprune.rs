//! Which partitions can have rows for a query's conditions
//! (partitioning/partprune.c). PostgreSQL first makes pruning steps of the
//! conditions and then performs them; here the steps are performed as they
//! are found, both when the query is planned and when it runs.
//!
//! Portions Copyright (c) 1996-2026, PostgreSQL Global Development Group
//! Portions Copyright (c) 1994, Regents of the University of California

use crate::partition::{Bound, KeyPart, PartDesc, RangeDatum, conjuncts, hash_values, same_type, trimmed};
use crate::plan::{BExpr, CmpOp};
use crate::types::{DataType, Datum, compare_datums};
use std::cmp::Ordering;

/// The value of an expression that is the same for all rows, if it is known
/// now
type Value<'v> = &'v dyn Fn(&BExpr) -> Option<Datum>;

/// PruneStepResult
#[derive(Clone)]
struct Found {
    /// among the places in `Bounds::indexes`
    offsets: Vec<bool>,
    null: bool,
    default: bool,
}

/// No row can meet the conditions
struct Contradiction;

/// PartClauseInfo
struct Clause {
    key: usize,
    op: CmpOp,
    value: Datum,
}

/// What match_clause_to_partition_key() makes of a condition
enum Match {
    Clause(Clause),
    Null(bool),
    Steps(Vec<Found>),
    Nothing,
}

/// PartitionBoundInfo of a range partitioned table: all bounds in order,
/// and for each the partition that ends there. One that starts where
/// another ends has no entry for its start.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Bounds {
    datums: Vec<Vec<RangeDatum>>,
    indexes: Vec<Option<usize>>,
}

impl Bounds {
    pub fn new(parts: &[(u32, Bound)], key: &[KeyPart]) -> Bounds {
        let mut b = Bounds::default();
        // a char(n) compares without its trailing spaces
        let side = |v: &[RangeDatum]| -> Vec<RangeDatum> { v.iter().zip(key).map(|(d, k)| match d { RangeDatum::Value(d) if matches!(k.ty, DataType::Char(_)) => RangeDatum::Value(trimmed(d)), d => d.clone() }).collect() };
        for (i, (_, p)) in parts.iter().enumerate() {
            let Bound::Range(l, u) = p else { continue };
            let l = side(l);
            if b.datums.last() != Some(&l) {
                b.datums.push(l);
                b.indexes.push(None);
            }
            b.datums.push(side(u));
            b.indexes.push(Some(i));
        }
        b.indexes.push(None);
        b
    }

    /// The partition with a row that has these values in its key
    pub fn find(&self, vals: &[Datum]) -> Option<usize> {
        self.indexes[(self.search(vals).0 + 1) as usize]
    }

    /// partition_rbound_datum_cmp()
    fn cmp(&self, i: usize, vals: &[Datum]) -> Ordering {
        for (b, v) in self.datums[i].iter().zip(vals) {
            let c = match b {
                RangeDatum::Min => Ordering::Less,
                RangeDatum::Max => Ordering::Greater,
                RangeDatum::Value(b) => compare_datums(b, v),
            };
            if c != Ordering::Equal {
                return c;
            }
        }
        Ordering::Equal
    }

    /// partition_range_datum_bsearch(): the last bound that is not after the
    /// values, or -1
    fn search(&self, vals: &[Datum]) -> (isize, bool) {
        let (mut lo, mut hi) = (-1, self.datums.len() as isize - 1);
        while lo < hi {
            let mid = (lo + hi + 1) / 2;
            match self.cmp(mid as usize, vals) {
                Ordering::Greater => hi = mid - 1,
                Ordering::Equal => return (mid, true),
                Ordering::Less => lo = mid,
            }
        }
        (lo, false)
    }

    /// The last bound that is equal to the values, going that way
    fn last_equal(&self, mut off: isize, step: isize, vals: &[Datum]) -> isize {
        while off + step >= 0 && off + step < self.datums.len() as isize && self.cmp((off + step) as usize, vals) == Ordering::Equal {
            off += step;
        }
        off
    }
}

impl PartDesc {
    /// get_matching_partitions(): those with rows for which all the
    /// conditions can be true
    pub fn prune(&self, quals: &[&BExpr], value: Value) -> Vec<bool> {
        let mut out = vec![false; self.parts.len()];
        // two values for one part of the key: an equivalence class with two
        // constants, which no row is in
        let mut equal: Vec<Option<Datum>> = vec![None; self.key.len()];
        for q in quals.iter().flat_map(|q| conjuncts(q)) {
            for k in 0..self.key.len() {
                if let Ok(Match::Clause(Clause { op: CmpOp::Eq, value: v, .. })) = self.match_clause(q, k, value) {
                    if equal[k].as_ref().is_some_and(|x| compare_datums(x, &v) != Ordering::Equal) {
                        return out;
                    }
                    equal[k] = Some(v);
                }
            }
        }
        let Ok(steps) = self.steps(quals, value) else { return out };
        let Some(last) = steps.last() else { return vec![true; self.parts.len()] };
        let mut default = last.default;
        for (i, _) in last.offsets.iter().enumerate().filter(|x| *x.1) {
            match self.at(i) {
                Some(p) => out[p] = true,
                None => default = true,
            }
        }
        if let Some(i) = self.null.filter(|_| last.null) {
            out[i] = true;
        }
        if let Some(i) = self.default.filter(|_| default) {
            out[i] = true;
        }
        out
    }

    /// boundinfo->indexes
    fn at(&self, i: usize) -> Option<usize> {
        match self.strategy {
            'l' => Some(self.values[i].1),
            'h' => self.remainders[i],
            _ => self.ranges.indexes[i],
        }
    }

    fn places(&self) -> usize {
        match self.strategy {
            'l' => self.values.len(),
            'h' => self.remainders.len(),
            _ => self.ranges.indexes.len(),
        }
    }

    fn none(&self) -> Found {
        Found { offsets: vec![false; self.places()], null: false, default: false }
    }

    fn everything(&self) -> Found {
        Found { offsets: vec![true; self.places()], null: self.null.is_some(), default: self.default.is_some() }
    }

    /// The places `from..=to`
    fn between(&self, from: isize, to: isize, default: bool) -> Found {
        let mut f = Found { default, ..self.none() };
        for i in from.max(0)..=to.min(self.places() as isize - 1) {
            f.offsets[i as usize] = true;
        }
        f
    }

    /// Which part of the key is it?
    fn key_part(&self, e: &BExpr) -> Option<usize> {
        // char(n) to text, which only leaves the trailing spaces out
        let e = match e {
            BExpr::Cast { expr, from: DataType::Char(_), to: DataType::Text | DataType::Varchar(None), .. } => expr,
            e => e,
        };
        let col = crate::optimizer::key_column(e);
        self.key.iter().position(|k: &KeyPart| *e == k.expr || (col.is_some() && col == k.column))
    }

    /// gen_partprune_steps_internal(). The last step is the result; without
    /// steps the conditions say nothing
    fn steps(&self, quals: &[&BExpr], value: Value) -> Result<Vec<Found>, Contradiction> {
        // what this table has rows for, by its own bounds
        if let Some((above, i, map)) = &self.above
            && self.default.is_some()
        {
            let mapped: Vec<BExpr> = quals.iter().map(|q| map.as_ref().map_or_else(|| (*q).clone(), |m| q.map_columns(&|c| m[c]))).collect();
            if !above.prune(&mapped.iter().collect::<Vec<_>>(), value)[*i] {
                return Err(Contradiction);
            }
        }
        let n = self.key.len();
        let mut clauses: Vec<Clause> = vec![];
        let (mut nulls, mut not_nulls) = (vec![false; n], vec![false; n]);
        let mut result = vec![];
        for q in quals.iter().flat_map(|q| conjuncts(q)) {
            if matches!(q, BExpr::Const(Datum::Null | Datum::Bool(false))) {
                return Err(Contradiction);
            }
            if let BExpr::Or(..) = q {
                let mut args = vec![];
                disjuncts(q, &mut args);
                let mut union: Option<Found> = None;
                for a in args {
                    let Ok(s) = self.steps(&[a], value) else { continue };
                    let s = s.last().cloned().unwrap_or_else(|| self.everything());
                    union = Some(match union {
                        Some(u) => combine(u, &s, |a, b| a || b),
                        None => s,
                    });
                }
                result.push(union.ok_or(Contradiction)?);
                continue;
            }
            for k in 0..n {
                match self.match_clause(q, k, value)? {
                    Match::Nothing => continue,
                    Match::Clause(c) => {
                        if nulls[k] {
                            return Err(Contradiction);
                        }
                        clauses.push(c);
                    }
                    Match::Null(true) => {
                        if not_nulls[k] || clauses.iter().any(|c| c.key == k) {
                            return Err(Contradiction);
                        }
                        nulls[k] = true;
                    }
                    Match::Null(false) => {
                        if nulls[k] {
                            return Err(Contradiction);
                        }
                        not_nulls[k] = true;
                    }
                    Match::Steps(s) => result.extend(s),
                }
                break;
            }
        }
        if nulls.iter().any(|x| *x) && (self.strategy != 'h' || nulls.iter().all(|x| *x)) {
            result.push(self.base_step(CmpOp::Eq, &[], &nulls));
        } else if !clauses.is_empty() {
            result.extend(self.opexps(&clauses, &nulls));
        } else if not_nulls.iter().all(|x| *x) {
            result.push(self.base_step(CmpOp::Eq, &[], &[]));
        }
        if result.len() > 1 {
            let all = result[1..].iter().fold(result[0].clone(), |a, b| combine(a, b, |a, b| a && b));
            result.push(all);
        }
        Ok(result)
    }

    /// match_clause_to_partition_key()
    fn match_clause(&self, e: &BExpr, k: usize, value: Value) -> Result<Match, Contradiction> {
        let is_key = |x: &BExpr| self.key_part(x) == Some(k);
        let boolean = self.key[k].ty == DataType::Bool;
        let is = |v: bool| Match::Clause(Clause { key: k, op: CmpOp::Eq, value: Datum::Bool(v) });
        Ok(match e {
            BExpr::IsBool { expr, value: Some(v), negated: false } if boolean && is_key(expr) => is(*v),
            BExpr::IsBool { expr, value: Some(v), negated: true } if boolean && is_key(expr) => {
                // IS NOT TRUE: false or null
                let other = BExpr::Or(
                    Box::new(BExpr::IsBool { expr: expr.clone(), value: Some(!v), negated: false }),
                    Box::new(BExpr::IsNull { expr: expr.clone(), negated: false }),
                );
                Match::Steps(self.steps(&[&other], value)?)
            }
            BExpr::IsBool { expr, value: None, negated } if boolean && is_key(expr) => Match::Null(!negated),
            BExpr::Not(x) if boolean && is_key(x) => is(false),
            x if boolean && is_key(x) => is(true),
            // the key is NOT that
            x if boolean && matches!(&self.key[k].expr, BExpr::Not(y) if **y == *x) => is(false),
            BExpr::Cmp { op, left, right } => {
                let (op, other) = if is_key(left) {
                    (*op, right)
                } else if is_key(right) {
                    (crate::partition::flip(*op), left)
                } else {
                    return Ok(Match::Nothing);
                };
                if op == CmpOp::Ne && self.strategy != 'l' || op != CmpOp::Eq && self.strategy == 'h' {
                    return Ok(Match::Nothing);
                }
                match value(other) {
                    Some(value) => Match::Clause(Clause { key: k, op, value }),
                    None => Match::Nothing,
                }
            }
            BExpr::IsNull { expr, negated } if is_key(expr) => Match::Null(!negated),
            BExpr::InList { expr, list, negated } if is_key(expr) => {
                let Some(items) = list.iter().map(value).collect::<Option<Vec<_>>>() else { return Ok(Match::Nothing) };
                self.match_array(e, expr, if *negated { CmpOp::Ne } else { CmpOp::Eq }, &items, *negated, value)?
            }
            BExpr::ScalarArrayOp { op, left, right, all } if is_key(left) => match value(right) {
                None => Match::Nothing,
                Some(Datum::Array(a)) => self.match_array(e, left, *op, &a.items, *all, value)?,
                Some(_) => return Err(Contradiction),
            },
            _ => Match::Nothing,
        })
    }

    fn match_array(&self, _e: &BExpr, key: &BExpr, op: CmpOp, items: &[Datum], all: bool, value: Value) -> Result<Match, Contradiction> {
        if op == CmpOp::Ne && self.strategy != 'l' || op != CmpOp::Eq && self.strategy == 'h' {
            return Ok(Match::Nothing);
        }
        if all && items.iter().any(Datum::is_null) {
            return Err(Contradiction);
        }
        let one: Vec<BExpr> = items
            .iter()
            .filter(|d| !d.is_null())
            .map(|d| BExpr::Cmp { op, left: Box::new(key.clone()), right: Box::new(BExpr::Const(d.clone())) })
            .collect();
        let steps = if all {
            self.steps(&one.iter().collect::<Vec<_>>(), value)?
        } else {
            match one.into_iter().reduce(|a, b| BExpr::Or(Box::new(a), Box::new(b))) {
                Some(e) => self.steps(&[&e], value)?,
                None => vec![],
            }
        };
        Ok(if steps.is_empty() { Match::Nothing } else { Match::Steps(steps) })
    }

    /// gen_prune_steps_from_opexps()
    fn opexps(&self, clauses: &[Clause], nulls: &[bool]) -> Vec<Found> {
        let of_key = |k: usize| clauses.iter().filter(move |c| c.key == k);
        let mut used: Vec<&Clause> = vec![];
        for k in 0..self.key.len() {
            if of_key(k).next().is_none() {
                match self.strategy {
                    'r' => break,
                    'h' if !nulls[k] => return vec![],
                    _ => {}
                }
            }
            used.extend(of_key(k));
            if of_key(k).any(|c| matches!(c.op, CmpOp::Lt | CmpOp::Gt)) {
                break;
            }
        }
        let mut out = vec![];
        if self.strategy == 'h' {
            let Some(last) = used.last().map(|c| c.key) else { return out };
            let keys: Vec<usize> = (0..=last).filter(|k| of_key(*k).next().is_some()).collect();
            let lists: Vec<Vec<&Datum>> = keys.iter().map(|k| of_key(*k).map(|c| &c.value).collect()).collect();
            product(&lists, &mut |v| out.push(self.base_step(CmpOp::Eq, v, nulls)));
            return out;
        }
        for strategy in [CmpOp::Lt, CmpOp::Le, CmpOp::Eq, CmpOp::Ne, CmpOp::Ge, CmpOp::Gt] {
            for c in used.iter().filter(|c| c.op == strategy) {
                let also = match strategy {
                    CmpOp::Lt | CmpOp::Le => CmpOp::Le,
                    CmpOp::Gt | CmpOp::Ge => CmpOp::Ge,
                    _ => CmpOp::Eq,
                };
                let mut lists: Vec<Vec<&Datum>> = (0..c.key).map(|k| used.iter().filter(|p| p.key == k && (p.op == CmpOp::Eq || p.op == also)).map(|p| &p.value).collect()).collect();
                if lists.iter().any(Vec::is_empty) {
                    break;
                }
                lists.push(vec![&c.value]);
                product(&lists, &mut |v| out.push(self.base_step(strategy, v, &[])));
            }
        }
        out
    }

    /// perform_pruning_base_step()
    fn base_step(&self, op: CmpOp, vals: &[Datum], nulls: &[bool]) -> Found {
        if vals.iter().any(Datum::is_null) {
            return self.none();
        }
        let short: Vec<Datum>;
        let mut vals = vals;
        if self.strategy != 'h' && self.key.iter().any(|k| matches!(k.ty, DataType::Char(_))) {
            short = vals.iter().zip(&self.key).map(|(d, k)| if matches!(k.ty, DataType::Char(_)) { trimmed(d) } else { d.clone() }).collect();
            vals = &short;
        }
        match self.strategy {
            'h' => self.hash_bounds(vals, nulls),
            'l' => self.list_bounds(op, vals.first(), nulls),
            _ => self.range_bounds(op, vals, nulls),
        }
    }

    /// get_matching_hash_bounds()
    fn hash_bounds(&self, vals: &[Datum], nulls: &[bool]) -> Found {
        let null = |k: usize| nulls.get(k).copied().unwrap_or(false);
        if vals.len() + nulls.iter().filter(|x| **x).count() != self.key.len() || self.remainders.is_empty() {
            return self.everything();
        }
        let mut it = vals.iter();
        // hashed as values of the key's types
        let row: Vec<Datum> = self.key.iter().enumerate().map(|(k, p)| if null(k) { Datum::Null } else { same_type(it.next().cloned().unwrap_or(Datum::Null), &p.ty) }).collect();
        // (a hash function of a user needs the catalog)
        let hash = |cat: Option<&crate::catalog::Catalog>| {
            let info = crate::analyze::SessionInfo::default();
            let ctx = cat.map(|c| crate::exec::ExecCtx::new(c, &crate::exec::NoRows, &[], &info));
            hash_values(&self.key, &row, ctx.as_ref())
        };
        let cat = if self.key.iter().any(|k| k.call.is_some()) { crate::syscat::current_catalog() } else { None };
        let Ok(h) = hash(cat.as_deref()) else { return self.everything() };
        let at = (h % self.remainders.len() as u64) as isize;
        self.between(at, at, false)
    }

    /// get_matching_list_bounds()
    fn list_bounds(&self, op: CmpOp, value: Option<&Datum>, nulls: &[bool]) -> Found {
        let default = self.default.is_some();
        if nulls.iter().any(|x| *x) {
            return Found { null: self.null.is_some(), default: self.null.is_none() && default, ..self.none() };
        }
        if self.values.is_empty() {
            return Found { default, ..self.none() };
        }
        let last = self.values.len() as isize - 1;
        let Some(v) = value else { return self.between(0, last, default) };
        // partition_list_bsearch(): the last one that is not after it
        let (off, equal) = match self.values.binary_search_by(|x| compare_datums(&x.0, v)) {
            Ok(i) => (i as isize, true),
            Err(i) => (i as isize - 1, false),
        };
        match op {
            CmpOp::Eq if equal => self.between(off, off, false),
            CmpOp::Eq => Found { default, ..self.none() },
            CmpOp::Ne => {
                let mut f = self.between(0, last, default);
                if equal {
                    f.offsets[off as usize] = false;
                }
                f
            }
            CmpOp::Ge | CmpOp::Gt => self.between(if equal && op == CmpOp::Ge { off } else { off + 1 }, last, default),
            CmpOp::Le | CmpOp::Lt => self.between(0, if equal && op == CmpOp::Lt { off - 1 } else { off }, default),
        }
    }

    /// get_matching_range_bounds()
    fn range_bounds(&self, op: CmpOp, vals: &[Datum], nulls: &[bool]) -> Found {
        let r = &self.ranges;
        let default = self.default.is_some();
        let count = r.datums.len() as isize;
        if count == 0 || nulls.iter().any(|x| *x) {
            return Found { default, ..self.none() };
        }
        if vals.is_empty() {
            return self.between(0, count, default);
        }
        let part = vals.len() < self.key.len();
        let kind = |i: isize| &r.datums[i as usize][vals.len()];
        let (mut min, mut max) = (0, count);
        let (off, equal) = r.search(vals);
        match op {
            CmpOp::Eq => {
                if !equal || !part {
                    return self.between(off + 1, off + 1, part && default);
                }
                min = r.last_equal(off, -1, vals);
                if *kind(min) == RangeDatum::Min {
                    min += 1;
                }
                max = r.last_equal(off, 1, vals);
                if *kind(max) != RangeDatum::Max {
                    max += 1;
                }
                return self.between(min, max, default);
            }
            CmpOp::Ge | CmpOp::Gt => {
                let inclusive = op == CmpOp::Ge;
                if off >= 0 {
                    min = off + 1;
                    if equal && part {
                        let o = r.last_equal(off, if inclusive { -1 } else { 1 }, vals);
                        min = if inclusive { o } else { o + 1 };
                    }
                }
            }
            CmpOp::Le | CmpOp::Lt => {
                let inclusive = op == CmpOp::Le;
                max = off + 1;
                if off >= 0 {
                    if equal && part {
                        let o = r.last_equal(off, if inclusive { 1 } else { -1 }, vals);
                        max = if inclusive { o + 1 } else { o };
                    } else if equal && !inclusive {
                        max = off;
                    }
                }
            }
            CmpOp::Ne => return self.everything(),
        }
        // skip what lies before a first MINVALUE or after a last MAXVALUE:
        // there is nothing
        if vals.len() == 1 {
            if min < count && r.indexes[min as usize].is_none() && r.datums[min as usize][0] == RangeDatum::Min {
                min += 1;
            }
            if max >= 1 && r.indexes[max as usize].is_none() && r.datums[max as usize - 1][0] == RangeDatum::Max {
                max -= 1;
            }
        }
        self.between(min, max, part && default)
    }
}

/// perform_pruning_combine_step()
fn combine(mut a: Found, b: &Found, f: impl Fn(bool, bool) -> bool) -> Found {
    a.offsets.iter_mut().zip(&b.offsets).for_each(|(x, y)| *x = f(*x, *y));
    a.null = f(a.null, b.null);
    a.default = f(a.default, b.default);
    a
}

fn disjuncts<'e>(e: &'e BExpr, out: &mut Vec<&'e BExpr>) {
    match e {
        BExpr::Or(a, b) => {
            disjuncts(a, out);
            disjuncts(b, out);
        }
        e => out.push(e),
    }
}

/// get_steps_using_prefix(): each way to take one value of each list
fn product(lists: &[Vec<&Datum>], f: &mut dyn FnMut(&[Datum])) {
    fn go(lists: &[Vec<&Datum>], vals: &mut Vec<Datum>, f: &mut dyn FnMut(&[Datum])) {
        let Some((first, rest)) = lists.split_first() else { return f(vals) };
        for d in first {
            vals.push((*d).clone());
            go(rest, vals, f);
            vals.pop();
        }
    }
    go(lists, &mut vec![], f);
}
