//! Extended statistics in the planner's estimates: a port of the parts of
//! src/backend/statistics/extended_stats.c, dependencies.c and mcv.c that
//! estimate conditions, and of estimate_multivariate_ndistinct() and
//! estimate_multivariate_bucketsize() of src/backend/utils/adt/selfuncs.c
//! (PostgreSQL 19.0).
//!
//! Portions Copyright (c) 1996-2026, PostgreSQL Global Development Group
//! Portions Copyright (c) 1994, Regents of the University of California

use crate::catalog::{Catalog, EXPR, Table};
use crate::nodes::{BoolOp, Node, expr_type};
use crate::selfuncs::{ColInfo, Estimator, JoinSel, StatsRef, estimators, strip, type_width};
use crate::statext::{Data, Item, Statext};
use crate::types::{Datum, compare_datums};
use std::cmp::Ordering;
use std::collections::BTreeSet;
use std::sync::Arc;

/// StatisticExtInfo: an object's statistics for a relation of the query
#[derive(Debug, Clone)]
pub struct ExtInfo {
    data: Arc<Data>,
    /// its columns and expressions as the query's conditions have them
    keys: Vec<Node>,
}

/// Is it the same column or expression?
fn same(a: &Node, b: &Node) -> bool {
    match (a, b) {
        (Node::Var { index: a, levels_up: 0, .. }, Node::Var { index: b, levels_up: 0, .. }) => a == b,
        _ => a == b,
    }
}

fn is_column(n: &Node) -> bool {
    matches!(n, Node::Var { levels_up: 0, .. })
}

fn clamp(p: f64) -> f64 {
    p.clamp(0.0, 1.0)
}

/// mcv_combine_selectivities()
fn combine(simple: f64, mcv: f64, base: f64, total: f64) -> f64 {
    clamp(mcv + clamp(simple - base).min(1.0 - total))
}

/// examine_opclause_args(): the expression, the constant, and is the
/// expression on the left?
fn with_constant(args: &[Node]) -> Option<(&Node, &Datum, bool)> {
    let [l, r] = args else { return None };
    match (strip(l), strip(r)) {
        (l, Node::Const { value, .. }) => Some((l, value, true)),
        (Node::Const { value, .. }, r) => Some((r, value, false)),
        _ => None,
    }
}

/// The operators whose estimators this looks at
fn comparison(opno: u32) -> bool {
    matches!(estimators(opno).0, "eqsel" | "neqsel" | "scalarltsel" | "scalarlesel" | "scalargtsel" | "scalargesel")
}

fn holds(opno: u32, a: &Datum, b: &Datum, blanks: bool) -> bool {
    let o = match (a, b) {
        (Datum::Text(x), Datum::Text(y)) if blanks => x.trim_end_matches(' ').cmp(y.trim_end_matches(' ')),
        _ => compare_datums(a, b),
    };
    match estimators(opno).0 {
        "eqsel" => o == Ordering::Equal,
        "neqsel" => o != Ordering::Equal,
        "scalarltsel" => o == Ordering::Less,
        "scalarlesel" => o != Ordering::Greater,
        "scalargtsel" => o == Ordering::Greater,
        _ => o != Ordering::Less,
    }
}

/// The columns and expressions of a condition
#[derive(Default, Clone)]
struct Parts {
    columns: Vec<Node>,
    exprs: Vec<Node>,
}

impl Parts {
    fn column(&mut self, n: &Node) {
        if !self.columns.iter().any(|c| same(c, n)) {
            self.columns.push(n.clone());
        }
    }

    fn is_empty(&self) -> bool {
        self.columns.is_empty() && self.exprs.is_empty()
    }

    /// Does it have only one?
    fn simple(&self) -> bool {
        self.columns.len() + self.exprs.len() == 1
    }
}

impl ExtInfo {
    fn place(&self, n: &Node) -> Option<usize> {
        self.keys.iter().position(|k| same(k, n))
    }

    /// The places of all of them, if it has all
    fn covers(&self, p: &Parts) -> Option<Vec<usize>> {
        p.columns.iter().chain(&p.exprs).map(|n| self.place(n)).collect()
    }
}

/// get_relation_statistics(): what is known of the objects of a table, and
/// of their expressions. `node`: an expression by its object and its place in
/// that, as the query's conditions have it
pub fn relation(cat: &Catalog, est: &mut Estimator, t: &Table, base: usize, rel: usize, inherited: bool, node: &dyn Fn(&Statext, usize) -> Option<Node>) {
    let Some(stats) = cat.stats.get(&t.oid) else { return };
    for s in crate::statext::of(cat, t.oid) {
        let Some(data) = stats.extended(s.oid, inherited) else { continue };
        let Some(index) = s.as_index(t) else { continue };
        let mut keys = Vec::new();
        for (k, &c) in index.columns.iter().enumerate() {
            if c != EXPR {
                keys.push(Node::Var { index: base + c, levels_up: 0, ty: t.columns[c].ty.clone() });
                continue;
            }
            // (one that no condition can be)
            let Some(n) = node(s, k) else {
                keys.push(Node::Raw(format!("\u{1}{} {k}", s.oid), crate::types::DataType::Unknown));
                continue;
            };
            let n = strip(&n).clone();
            // examine_variable(): the statistics of an index come first
            if let Some(found) = StatsRef::of_statistics(stats, s.oid, k, inherited) {
                match est.exprs.iter_mut().find(|e| e.0 == n && e.1.rel == rel) {
                    Some(e) if e.1.stats.is_none() => e.1.stats = Some(found),
                    Some(_) => {}
                    None => {
                        let width = type_width(expr_type(&n), crate::nodes::expr_typmod(&n));
                        est.exprs.push((n.clone(), ColInfo { rel, stats: Some(found), unique: false, ends: None, width }));
                    }
                }
            }
            keys.push(n);
        }
        est.rels[rel].ext.push(ExtInfo { data: data.clone(), keys });
    }
}

impl Estimator {
    /// Without extended statistics (use_extended_stats)
    fn simply<T>(&self, f: impl FnOnce(&Self) -> T) -> T {
        let before = self.simple.replace(true);
        let r = f(self);
        self.simple.set(before);
        r
    }

    /// find_single_rel_for_clauses(), if that has extended statistics
    pub(crate) fn single_relation(&self, clauses: &[&Node]) -> Option<usize> {
        if self.simple.get() || self.rels.iter().all(|r| r.ext.is_empty()) {
            return None;
        }
        let mut found = None;
        for c in clauses {
            let rels = self.relids(c);
            match (rels.len(), rels.first()) {
                (0, _) => {}
                (1, Some(r)) if found.is_none_or(|f| f == *r) => found = Some(*r),
                _ => return None,
            }
        }
        found.filter(|r| !self.rels[*r].ext.is_empty())
    }

    /// statext_clauselist_selectivity(). `done`: the conditions that it has
    /// estimated
    pub(crate) fn extended(&self, clauses: &[&Node], join: Option<JoinSel>, rel: usize, done: &mut BTreeSet<usize>, or: bool) -> f64 {
        let s = self.by_items(clauses, join, rel, done, or);
        if or { s } else { s * self.by_dependencies(clauses, join, rel, done) }
    }

    /// statext_is_compatible_clause()
    fn compatible(&self, n: &Node, rel: usize, p: &mut Parts) -> bool {
        if let Node::BoolExpr { op: BoolOp::And, args } = n {
            return args.iter().all(|a| self.compatible(a, rel, p));
        }
        self.relids(n) == BTreeSet::from([rel]) && Self::parts(n, p)
    }

    /// statext_is_compatible_clause_internal()
    fn parts(n: &Node, p: &mut Parts) -> bool {
        let n = strip(n);
        let mut add = |x: &Node| if is_column(x) { p.column(x) } else { p.exprs.push(x.clone()) };
        match n {
            Node::OpExpr { opno, args, .. } => match with_constant(args) {
                Some((x, _, _)) if comparison(*opno) => add(x),
                _ => return false,
            },
            Node::ScalarArrayOpExpr { opno, args, .. } => match with_constant(args) {
                Some((x, _, true)) if comparison(*opno) => add(x),
                _ => return false,
            },
            Node::BoolExpr { args, .. } => return args.iter().all(|a| Self::parts(a, p)),
            Node::NullTest { arg, .. } => add(strip(arg)),
            n => add(n),
        }
        true
    }

    // ------------------------------------------------------------------
    // Most common values
    // ------------------------------------------------------------------

    /// mcv_get_match_bitmap()
    fn hits(clauses: &[&Node], e: &ExtInfo, items: &[Item], or: bool) -> Vec<bool> {
        let mut out = vec![!or; items.len()];
        for c in clauses {
            let c = strip(c);
            let at = |n: &Node| e.place(n).unwrap_or(0);
            let one: Vec<bool> = match c {
                Node::OpExpr { opno, args, .. } => {
                    let (x, value, left) = with_constant(args).expect("it was looked at");
                    let (k, blanks) = (at(x), expr_type(x) == 1042);
                    items.iter().map(|i| !i.values[k].is_null() && !value.is_null() && if left { holds(*opno, &i.values[k], value, blanks) } else { holds(*opno, value, &i.values[k], blanks) }).collect()
                }
                Node::ScalarArrayOpExpr { opno, use_or, args } => {
                    let (x, value, _) = with_constant(args).expect("it was looked at");
                    let (k, blanks) = (at(x), expr_type(x) == 1042);
                    let list: &[Datum] = if let Datum::Array(a) = value { &a.items } else { &[] };
                    let hit = |v: &Datum, d: &Datum| !d.is_null() && holds(*opno, v, d, blanks);
                    items.iter().map(|i| !i.values[k].is_null() && !value.is_null() && if *use_or { list.iter().any(|d| hit(&i.values[k], d)) } else { list.iter().all(|d| hit(&i.values[k], d)) }).collect()
                }
                Node::NullTest { arg, is_null, .. } => {
                    let k = at(strip(arg));
                    items.iter().map(|i| i.values[k].is_null() == *is_null).collect()
                }
                Node::BoolExpr { op: BoolOp::Not, args } => Self::hits(&args.iter().collect::<Vec<_>>(), e, items, false).into_iter().map(|b| !b).collect(),
                Node::BoolExpr { op, args } => Self::hits(&args.iter().collect::<Vec<_>>(), e, items, *op == BoolOp::Or),
                n => {
                    let k = at(n);
                    items.iter().map(|i| i.values[k] == Datum::Bool(true)).collect()
                }
            };
            out.iter_mut().zip(one).for_each(|(o, b)| *o = if or { *o || b } else { *o && b });
        }
        out
    }

    /// statext_mcv_clauselist_selectivity()
    fn by_items(&self, clauses: &[&Node], join: Option<JoinSel>, rel: usize, done: &mut BTreeSet<usize>, or: bool) -> f64 {
        let ext: Vec<(&ExtInfo, &[Item])> = self.rels[rel].ext.iter().filter_map(|e| Some((e, e.data.mcv.as_deref()?))).collect();
        let mut sel = if or { 0.0 } else { 1.0 };
        if ext.is_empty() {
            return sel;
        }
        let mut list: Vec<Option<Parts>> = clauses
            .iter()
            .enumerate()
            .map(|(i, c)| {
                let mut p = Parts::default();
                (!done.contains(&i) && self.compatible(c, rel, &mut p) && !p.is_empty()).then_some(p)
            })
            .collect();
        loop {
            // choose_best_statistics()
            let mut best: Option<(&ExtInfo, &[Item])> = None;
            let (mut matched, mut size) = (2, 9);
            for &(e, items) in &ext {
                let hit: BTreeSet<usize> = list.iter().flatten().filter_map(|p| e.covers(p)).flatten().collect();
                if hit.len() > matched || hit.len() == matched && e.keys.len() < size {
                    (best, matched, size) = (Some((e, items)), hit.len(), e.keys.len());
                }
            }
            let Some((e, items)) = best else { return sel };
            // (with: is it about one column or expression only?)
            let mut mine: Vec<(&Node, bool)> = Vec::new();
            for (i, p) in list.iter_mut().enumerate() {
                if let Some(x) = p
                    && e.covers(x).is_some()
                {
                    mine.push((clauses[i], x.simple()));
                    done.insert(i);
                    *p = None;
                }
            }
            let total: f64 = items.iter().map(|i| i.frequency).sum();
            let sum = |hit: &dyn Fn(usize) -> bool| items.iter().enumerate().filter(|(i, _)| hit(*i)).fold((0.0, 0.0), |a, (_, x)| (a.0 + x.frequency, a.1 + x.base));
            if !or {
                let all: Vec<&Node> = mine.iter().map(|m| m.0).collect();
                let simple = self.simply(|s| s.clauselist(&all, join));
                let hit = Self::hits(&all, e, items, false);
                let (mcv, base) = sum(&|i| hit[i]);
                sel *= combine(simple, mcv, base, total);
                continue;
            }
            let mut before = vec![false; items.len()];
            let (mut simple_or, mut stat) = (0.0, 0.0);
            for (c, single) in mine {
                let simple = self.simply(|s| s.clause(c, join));
                let overlap_simple = simple_or * simple;
                simple_or = clamp(simple_or + simple - overlap_simple);
                // mcv_clause_selectivity_or()
                let hit = Self::hits(&[c], e, items, false);
                let (mcv, base) = sum(&|i| hit[i]);
                let (both, both_base) = sum(&|i| hit[i] && before[i]);
                before.iter_mut().zip(&hit).for_each(|(b, h)| *b |= h);
                let one = if single { simple } else { combine(simple, mcv, base, total) };
                stat = clamp(stat + one - combine(overlap_simple, both, both_base, total));
            }
            sel = sel + stat - sel * stat;
        }
    }

    // ------------------------------------------------------------------
    // Functional dependencies
    // ------------------------------------------------------------------

    /// dependency_is_compatible_clause() and
    /// dependency_is_compatible_expression(): what it compares with a value
    fn equal_to_value(&self, n: &Node, ext: &[&ExtInfo]) -> Option<Node> {
        // is_pseudo_constant_clause()
        let value = |x: &Node| self.relids(x).is_empty() && !crate::selfuncs::volatile(x);
        let x = match n {
            Node::OpExpr { opno, args, .. } => {
                let [l, r] = &args[..] else { return None };
                if estimators(*opno).0 != "eqsel" {
                    return None;
                }
                if value(r) {
                    l
                } else if value(l) {
                    r
                } else {
                    return None;
                }
            }
            Node::ScalarArrayOpExpr { opno, use_or: true, args } if args.len() == 2 && value(&args[1]) && estimators(*opno).0 == "eqsel" => &args[0],
            Node::ScalarArrayOpExpr { .. } => return None,
            Node::BoolExpr { op: BoolOp::Or, args } => {
                let first = self.equal_to_value(args.first()?, ext)?;
                return args[1..].iter().all(|a| self.equal_to_value(a, ext).is_some_and(|x| same(&x, &first))).then_some(first);
            }
            Node::BoolExpr { op: BoolOp::Not, args } => &args[0],
            n => n,
        };
        let x = strip(x);
        (is_column(x) || ext.iter().any(|e| e.place(x).is_some())).then(|| x.clone())
    }

    /// dependencies_clauselist_selectivity()
    fn by_dependencies(&self, clauses: &[&Node], join: Option<JoinSel>, rel: usize, done: &mut BTreeSet<usize>) -> f64 {
        let ext: Vec<&ExtInfo> = self.rels[rel].ext.iter().filter(|e| e.data.dependencies.is_some()).collect();
        if ext.is_empty() {
            return 1.0;
        }
        // what the conditions are about, and which one each is about
        let mut parts: Vec<Node> = Vec::new();
        let about: Vec<Option<usize>> = clauses
            .iter()
            .enumerate()
            .map(|(i, c)| {
                if done.contains(&i) || self.relids(c).len() != 1 {
                    return None;
                }
                let x = self.equal_to_value(c, &ext)?;
                Some(parts.iter().position(|p| same(p, &x)).unwrap_or_else(|| {
                    parts.push(x);
                    parts.len() - 1
                }))
            })
            .collect();
        if parts.len() < 2 {
            return 1.0;
        }
        // those between them
        let all: Vec<(Vec<usize>, f64)> = ext
            .iter()
            .flat_map(|e| e.data.dependencies.iter().flatten().filter_map(|(at, degree)| Some((at.iter().map(|&k| parts.iter().position(|p| same(p, &e.keys[k]))).collect::<Option<Vec<_>>>()?, *degree))))
            .collect();
        let mut left: BTreeSet<usize> = (0..parts.len()).collect();
        let mut chosen: Vec<&(Vec<usize>, f64)> = Vec::new();
        loop {
            // find_strongest_dependency()
            let mut best: Option<&(Vec<usize>, f64)> = None;
            for d in all.iter().filter(|d| d.0.iter().all(|k| left.contains(k))) {
                if best.is_none_or(|b| d.0.len() > b.0.len() || d.0.len() == b.0.len() && d.1 >= b.1) {
                    best = Some(d);
                }
            }
            let Some(d) = best else { break };
            chosen.push(d);
            left.remove(d.0.last().expect("two or more"));
        }
        if chosen.is_empty() {
            return 1.0;
        }
        // clauselist_apply_dependencies()
        let used: BTreeSet<usize> = chosen.iter().flat_map(|d| d.0.iter().copied()).collect();
        let mut sel = vec![1.0; parts.len()];
        for &k in &used {
            let mine: Vec<usize> = (0..clauses.len()).filter(|&i| about[i] == Some(k)).collect();
            let list: Vec<&Node> = mine.iter().map(|&i| clauses[i]).collect();
            sel[k] = self.simply(|s| s.clauselist(&list, join));
            done.extend(mine);
        }
        for (at, f) in chosen.iter().rev() {
            let (last, first) = at.split_last().expect("two or more");
            let s1: f64 = first.iter().map(|k| sel[*k]).product();
            let s2 = sel[*last];
            sel[*last] = if s1 <= s2 { f + (1.0 - f) * s2 } else { f * s2 / s1 + (1.0 - f) * s2 };
        }
        clamp(used.iter().map(|k| sel[*k]).product())
    }

    // ------------------------------------------------------------------
    // Distinct values
    // ------------------------------------------------------------------

    /// estimate_multivariate_ndistinct(): the number of distinct values of
    /// some of these columns and expressions, and which those are
    pub(crate) fn distinct_together(&self, vars: &[&Node], rel: usize) -> Option<(Vec<usize>, f64)> {
        let (mut best, mut columns, mut exprs) = (None, 0, 0);
        for e in &self.rels[rel].ext {
            let Some(list) = &e.data.ndistinct else { continue };
            let shared: Vec<usize> = (0..vars.len()).filter(|&i| e.place(strip(vars[i])).is_some()).collect();
            let c = shared.iter().filter(|&&i| is_column(strip(vars[i]))).count();
            let x = shared.len() - c;
            if shared.len() >= 2 && (x > exprs || x == exprs && c > columns) {
                (best, columns, exprs) = (Some((e, list, shared)), c, x);
            }
        }
        let (e, list, shared) = best?;
        let places: BTreeSet<usize> = shared.iter().filter_map(|&i| e.place(strip(vars[i]))).collect();
        let n = list.iter().find(|(at, _)| at.len() == places.len() && at.iter().all(|k| places.contains(k)))?.1;
        Some((shared, n))
    }

    /// estimate_multivariate_bucketsize(): the share of the rows in a bucket
    /// of a hash table with these keys, and the keys that it leaves
    pub fn bucket_size_together(&self, keys: &[&Node]) -> (f64, Vec<usize>) {
        let all: Vec<usize> = (0..keys.len()).collect();
        if keys.len() < 2 || self.rels.iter().all(|r| r.ext.is_empty()) {
            return (1.0, all);
        }
        let mut distinct = 1.0f64;
        let mut rest: Vec<usize> = Vec::new();
        let mut groups: Vec<(usize, Vec<usize>)> = Vec::new();
        for i in all {
            let rels = self.relids(keys[i]);
            match rels.first() {
                Some(r) if rels.len() == 1 && !self.rels[*r].ext.is_empty() => {
                    let at = groups.iter().position(|g| g.0 == *r).unwrap_or_else(|| {
                        groups.push((*r, vec![]));
                        groups.len() - 1
                    });
                    if !groups[at].1.iter().any(|&k| same(strip(keys[k]), strip(keys[i]))) {
                        groups[at].1.push(i);
                    }
                }
                _ => rest.push(i),
            }
        }
        for (rel, mut vars) in groups {
            while vars.len() > 1 {
                let list: Vec<&Node> = vars.iter().map(|&i| keys[i]).collect();
                let Some((used, n)) = self.distinct_together(&list, rel) else { break };
                distinct = distinct.max(n);
                let mut i = 0;
                vars.retain(|_| {
                    i += 1;
                    !used.contains(&(i - 1))
                });
            }
            rest.extend(vars);
        }
        rest.sort_unstable();
        (1.0 / distinct, rest)
    }
}
