//! How many rows a condition lets through: a port of
//! src/backend/utils/adt/selfuncs.c, src/backend/optimizer/path/clausesel.c
//! and the selectivity functions of like_support.c.
//!
//! Conditions are parse-analysis nodes, whose columns ([`Node::Var`] of the
//! query itself) are looked up in [`Estimator::cols`]; columns of enclosing
//! queries are values that are not known yet. What PostgreSQL finds in its
//! operator classes (is this operator = or <?) is found by the names of the
//! operators' estimators (pg_operator.oprrest).
//!
//! Portions Copyright (c) 1996-2026, PostgreSQL Global Development Group
//! Portions Copyright (c) 1994, Regents of the University of California

use crate::nodes::{BoolOp, BoolTestType, Node, expr_type, expr_typmod};
use crate::pgcat::{self, data};
use crate::statistics::{ColumnStats, KIND_HISTOGRAM, KIND_MCV};
use crate::types::{Datum, compare_datums};
use std::cmp::Ordering;
use crate::fast::HashMap;
use std::collections::BTreeSet;
use std::rc::Rc;
use std::sync::Arc;

pub const DEFAULT_EQ_SEL: f64 = 0.005;
pub const DEFAULT_INEQ_SEL: f64 = 0.3333333333333333;
pub const DEFAULT_RANGE_INEQ_SEL: f64 = 0.005;
pub const DEFAULT_MATCH_SEL: f64 = 0.005;
pub const DEFAULT_MATCHING_SEL: f64 = 0.010;
pub const DEFAULT_NUM_DISTINCT: f64 = 200.0;
pub const DEFAULT_UNK_SEL: f64 = 0.005;

fn clamp(p: f64) -> f64 {
    p.clamp(0.0, 1.0)
}

/// clamp_row_est()
pub fn clamp_row_est(n: f64) -> f64 {
    if n.is_nan() || n > 1e100 {
        1e100
    } else if n <= 1.0 {
        1.0
    } else {
        n.round_ties_even()
    }
}

/// RelOptInfo: what is known of a relation in FROM
#[derive(Debug, Clone, Default)]
pub struct RelInfo {
    /// allvisfrac
    pub seen: f64,
    pub tuples: f64,
    /// those that pass its own conditions
    pub rows: f64,
    pub pages: f64,
    /// RTE_VALUES
    pub values: bool,
    /// statlist
    pub ext: Vec<crate::statext_sel::ExtInfo>,
}

/// The statistics of a column, among those of its table
#[derive(Debug, Clone)]
pub struct StatsRef(Arc<crate::statistics::TableStats>, usize);

impl StatsRef {
    pub fn find(s: &Arc<crate::statistics::TableStats>, t: &crate::catalog::Table, i: usize, inherited: bool) -> Option<StatsRef> {
        s.position(t, i, inherited).map(|p| StatsRef(s.clone(), p))
    }

    /// Of an expression of CREATE STATISTICS
    pub fn of_statistics(s: &Arc<crate::statistics::TableStats>, object: u32, at: usize, inherited: bool) -> Option<StatsRef> {
        let name = crate::statistics::index_column(object, at);
        s.columns().iter().position(|c| c.name == name && c.inherited == inherited).map(|p| StatsRef(s.clone(), p))
    }

    /// Of an expression that is a key of an index
    pub fn of_index(s: &Arc<crate::statistics::TableStats>, index: u32, key: usize) -> Option<StatsRef> {
        let name = crate::statistics::index_column(index, key);
        s.columns().iter().position(|c| c.name == name).map(|p| StatsRef(s.clone(), p))
    }
}

impl std::ops::Deref for StatsRef {
    type Target = ColumnStats;
    fn deref(&self) -> &ColumnStats {
        &self.0.columns()[self.1]
    }
}

/// The least and greatest value of the first column of an index, looked up
/// when they are needed
#[derive(Debug, Clone)]
pub struct Ends(crate::catalog::StorageRef, u32, Rc<std::cell::OnceCell<Option<(Datum, Datum)>>>);

impl Ends {
    pub fn of(storage: &crate::catalog::StorageRef, index: u32) -> Ends {
        Ends(storage.clone(), index, Rc::default())
    }

    fn get(&self) -> Option<&(Datum, Datum)> {
        self.2.get_or_init(|| self.0.0.as_ref().and_then(|s| s.ends(self.1))).as_ref()
    }
}

/// A column of one of them
#[derive(Debug, Clone)]
pub struct ColInfo {
    pub rel: usize,
    pub stats: Option<StatsRef>,
    /// no two rows have the same value
    pub unique: bool,
    /// its least and greatest value, from an index that starts with it
    pub ends: Option<Ends>,
    pub width: i32,
}

/// The kind of join a condition belongs to
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum JoinSel<'a> {
    Inner,
    /// JOIN_SEMI, with these relations and this many rows inside
    Semi(&'a BTreeSet<usize>, f64),
}

#[derive(Default)]
pub struct Estimator {
    pub rels: Vec<RelInfo>,
    /// by the index of the Var
    pub cols: HashMap<usize, ColInfo>,
    /// columns of subqueries, by the expressions that they are
    pub exprs: Vec<(Node, ColInfo)>,
    /// extended statistics are not to be used now
    pub simple: std::cell::Cell<bool>,
}

/// VariableStatData
struct Variable<'a> {
    stats: Option<&'a ColumnStats>,
    rel: Option<&'a RelInfo>,
    /// it has columns at all
    vars: bool,
    unique: bool,
    /// character(n)
    blanks: bool,
    ends: Option<&'a Ends>,
    ty: u32,
}

/// Its expressions one level down
pub fn children(n: &Node) -> Vec<Node> {
    let mut top = true;
    let mut out = Vec::new();
    n.clone().map(&mut |x| {
        if std::mem::take(&mut top) {
            return None;
        }
        out.push(x.clone());
        Some(Node::Const { ty: 16, typmod: -1, value: Datum::Null })
    });
    out
}

/// Without RelabelType around it
pub fn strip(n: &Node) -> &Node {
    match n {
        Node::RelabelType { arg, .. } => strip(arg),
        Node::Below(x) => strip(x),
        n => n,
    }
}

/// (oprrest, oprjoin)
pub fn estimators(opno: u32) -> (&'static str, &'static str) {
    if opno >= pgcat::FIRST_NORMAL_OID {
        // (one that a user made cannot be asked)
        let name = |f: u32| if f < pgcat::FIRST_NORMAL_OID { pgcat::proc_row(f).map_or("", |p| p.name) } else { "" };
        return pgcat::user_opers().iter().find(|o| o.row.oid == opno).map_or(("", ""), |o| (name(o.rest), name(o.join)));
    }
    data::OPERATOR_SELECTIVITY.binary_search_by_key(&opno, |o| o.0).map_or(("", ""), |i| (data::OPERATOR_SELECTIVITY[i].1, data::OPERATOR_SELECTIVITY[i].2))
}

fn operator(opno: u32) -> Option<&'static pgcat::PgOperator> {
    pgcat::oper_row(opno)
}

/// compare_datums(), for texts of character(n) without their blanks
fn compare(v: &Variable, a: &Datum, b: &Datum) -> Ordering {
    match (a, b) {
        (Datum::Text(x), Datum::Text(y)) if v.blanks => x.trim_end_matches(' ').cmp(y.trim_end_matches(' ')),
        _ => compare_datums(a, b),
    }
}

fn numbers(s: Option<&ColumnStats>, kind: i16) -> &[f32] {
    s.and_then(|s| s.slot(kind)).map_or(&[], |s| &s.numbers)
}

fn values(s: Option<&ColumnStats>, kind: i16) -> &[Datum] {
    s.and_then(|s| s.slot(kind)).map_or(&[], |s| &s.values)
}

#[derive(Clone, Copy, PartialEq)]
pub(crate) enum Pattern {
    Like,
    LikeIc,
    Regex,
    RegexIc,
    Prefix,
}

impl Estimator {
    fn made(&self, n: &Node) -> Option<&ColInfo> {
        self.exprs.iter().find(|e| e.0 == *n).map(|e| &e.1)
    }

    /// The relations whose columns are in an expression (pull_varnos())
    pub fn relids(&self, n: &Node) -> BTreeSet<usize> {
        let mut out = BTreeSet::new();
        self.collect(n, &mut out);
        out
    }

    fn collect(&self, n: &Node, out: &mut BTreeSet<usize>) {
        n.clone().map(&mut |x| {
            if let Some(c) = self.made(x) {
                out.insert(c.rel);
                return Some(x.clone());
            }
            if let Node::Var { index, levels_up: 0, .. } = x {
                out.extend(self.cols.get(index).map(|c| c.rel));
            }
            if let Node::Aggref { args, .. } = x {
                args.iter().for_each(|a| self.collect(a, out));
            }
            None
        });
    }

    fn column<'a>(&'a self, c: &'a ColInfo, base: &Node, ty: u32) -> Variable<'a> {
        Variable { stats: c.stats.as_deref(), rel: self.rels.get(c.rel), vars: true, unique: c.unique, blanks: expr_type(base) == 1042, ends: c.ends.as_ref(), ty }
    }

    /// examine_variable()
    fn examine(&self, n: &Node) -> Variable<'_> {
        let ty = expr_type(n);
        let base = strip(n);
        if let Node::Var { index, levels_up: 0, .. } = base
            && let Some(c) = self.cols.get(index)
        {
            return self.column(c, base, ty);
        }
        if let Some(c) = self.made(base) {
            return self.column(c, base, ty);
        }
        let rels = self.relids(base);
        let rel = if rels.len() == 1 { rels.first().and_then(|r| self.rels.get(*r)) } else { None };
        Variable { stats: None, rel, vars: !rels.is_empty(), unique: false, blanks: false, ends: None, ty }
    }

    /// get_variable_numdistinct(), and is it a guess?
    fn num_distinct(&self, v: &Variable) -> (f64, bool) {
        let (mut d, mut nulls) = (0.0, 0.0);
        if let Some(s) = v.stats {
            d = s.distinct as f64;
            nulls = s.null_frac as f64;
        } else if v.ty == pgcat::BOOLOID {
            d = 2.0;
        } else if v.rel.is_some_and(|r| r.values) {
            d = -1.0;
        }
        if v.unique {
            d = -(1.0 - nulls);
        }
        if d > 0.0 {
            return (clamp_row_est(d), false);
        }
        let tuples = v.rel.map_or(0.0, |r| r.tuples);
        if tuples <= 0.0 {
            return (DEFAULT_NUM_DISTINCT, true);
        }
        if d < 0.0 {
            return (clamp_row_est(-d * tuples), false);
        }
        if tuples < DEFAULT_NUM_DISTINCT {
            return (clamp_row_est(tuples), false);
        }
        (DEFAULT_NUM_DISTINCT, true)
    }

    // ------------------------------------------------------------------
    // Lists of conditions (clausesel.c)
    // ------------------------------------------------------------------

    /// clauselist_selectivity(): all of them are true
    pub fn clauselist(&self, clauses: &[&Node], join: Option<JoinSel>) -> f64 {
        if let [one] = clauses {
            return self.clause(one, join);
        }
        struct Range {
            var: Node,
            lo: Option<f64>,
            hi: Option<f64>,
        }
        let mut s1 = 1.0;
        let mut done = BTreeSet::new();
        if let Some(rel) = self.single_relation(clauses) {
            s1 = self.extended(clauses, join, rel, &mut done, false);
        }
        let mut ranges: Vec<Range> = Vec::new();
        for (_, c) in clauses.iter().enumerate().filter(|(i, _)| !done.contains(i)) {
            let s2 = self.clause(c, join);
            if let Node::OpExpr { opno, args, .. } = c
                && let [l, r] = &args[..]
                && self.relids(c).len() == 1
            {
                let left = self.relids(r).is_empty();
                if left || self.relids(l).is_empty() {
                    let less = match estimators(*opno).0 {
                        "scalarltsel" | "scalarlesel" => true,
                        "scalargtsel" | "scalargesel" => false,
                        _ => {
                            s1 *= s2;
                            continue;
                        }
                    };
                    // addRangeClause()
                    let var = if left { l } else { r };
                    let low = less != left;
                    let at = ranges.iter().position(|r| r.var == *var).unwrap_or_else(|| {
                        ranges.push(Range { var: var.clone(), lo: None, hi: None });
                        ranges.len() - 1
                    });
                    let bound = if low { &mut ranges[at].lo } else { &mut ranges[at].hi };
                    *bound = Some(bound.map_or(s2, |b| b.min(s2)));
                    continue;
                }
            }
            s1 *= s2;
        }
        for r in ranges.into_iter().rev() {
            s1 *= match (r.lo, r.hi) {
                (Some(lo), Some(hi)) if lo == DEFAULT_INEQ_SEL || hi == DEFAULT_INEQ_SEL => DEFAULT_RANGE_INEQ_SEL,
                (Some(lo), Some(hi)) => {
                    let s2 = hi + lo - 1.0 + self.null_test(&r.var, true);
                    if s2 > 0.0 {
                        s2
                    } else if s2 < -0.01 {
                        DEFAULT_RANGE_INEQ_SEL
                    } else {
                        1.0e-10
                    }
                }
                (lo, hi) => lo.or(hi).unwrap_or(1.0),
            };
        }
        s1
    }

    /// The same, with conditions that compare with values of other relations
    /// (two of those are no range)
    pub fn with_params(&self, own: &[&Node], join: &[&Node]) -> f64 {
        self.clauselist(own, None) * join.iter().map(|n| self.clause(n, None)).product::<f64>()
    }

    /// clause_selectivity()
    pub fn clause(&self, n: &Node, join: Option<JoinSel>) -> f64 {
        let joins = |n: &Node| join.filter(|_| self.relids(n).len() > 1);
        match n {
            Node::Const { value, .. } => {
                if *value == Datum::Bool(true) { 1.0 } else { 0.0 }
            }
            Node::Param { .. } => 0.5,
            Node::BoolExpr { op: BoolOp::Not, args } => 1.0 - self.clause(&args[0], join),
            Node::BoolExpr { op: BoolOp::And, args } => self.clauselist(&args.iter().collect::<Vec<_>>(), join),
            Node::BoolExpr { args, .. } => {
                // clauselist_selectivity_or()
                let list: Vec<&Node> = args.iter().collect();
                let mut done = BTreeSet::new();
                let start = self.single_relation(&list).map_or(0.0, |rel| self.extended(&list, join, rel, &mut done, true));
                list.iter().enumerate().filter(|(i, _)| !done.contains(i)).fold(start, |s1, (_, a)| {
                    let s2 = self.clause(a, join);
                    s1 + s2 - s1 * s2
                })
            }
            Node::OpExpr { opno, args, .. } => match joins(n) {
                Some(j) => self.operator_join(*opno, args, j),
                None => self.operator(*opno, args),
            },
            Node::DistinctExpr { opno, args } => {
                1.0 - match joins(n) {
                    Some(j) => self.operator_join(*opno, args, j),
                    None => self.operator(*opno, args),
                }
            }
            Node::ScalarArrayOpExpr { opno, use_or, args } => self.scalar_array(*opno, *use_or, args, joins(n)),
            // rowcomparesel(): the first columns decide
            Node::RowCompare { ops, .. } if !ops.is_empty() => self.clause(&ops[0], join),
            Node::NullTest { arg, is_null, .. } => self.null_test(arg, *is_null),
            Node::BooleanTest { arg, kind } => self.bool_test(arg, *kind, join),
            Node::RelabelType { arg, .. } | Node::CoerceToDomain { arg, .. } => self.clause(arg, join),
            Node::FuncExpr { funcid, args, .. } => {
                // text_starts_with_support()
                if pgcat::proc_row(*funcid).is_some_and(|p| p.src == "text_starts_with") && args.len() == 2 && joins(n).is_none() {
                    return self.pattern(args, Pattern::Prefix, false);
                }
                self.bool_variable(n, 0.3333333)
            }
            n => self.bool_variable(n, 0.5),
        }
    }

    // ------------------------------------------------------------------
    // Conditions on one relation
    // ------------------------------------------------------------------

    /// boolvarsel()
    fn bool_variable(&self, n: &Node, unknown: f64) -> f64 {
        if matches!(n, Node::Var { levels_up, .. } if *levels_up > 0) {
            return 0.5;
        }
        let v = self.examine(n);
        if v.stats.is_some() { self.equal_const(&v, &Datum::Bool(true), false) } else { unknown }
    }

    /// restriction_selectivity()
    fn operator(&self, opno: u32, args: &[Node]) -> f64 {
        match estimators(opno).0 {
            "eqsel" => self.equal(args, false),
            "neqsel" => self.equal(args, true),
            "scalarltsel" => self.unequal(args, false, false),
            "scalarlesel" => self.unequal(args, false, true),
            "scalargtsel" => self.unequal(args, true, false),
            "scalargesel" => self.unequal(args, true, true),
            "likesel" => self.pattern(args, Pattern::Like, false),
            "nlikesel" => self.pattern(args, Pattern::Like, true),
            "iclikesel" => self.pattern(args, Pattern::LikeIc, false),
            "icnlikesel" => self.pattern(args, Pattern::LikeIc, true),
            "regexeqsel" => self.pattern(args, Pattern::Regex, false),
            "regexnesel" => self.pattern(args, Pattern::Regex, true),
            "icregexeqsel" => self.pattern(args, Pattern::RegexIc, false),
            "icregexnesel" => self.pattern(args, Pattern::RegexIc, true),
            "prefixsel" => self.pattern(args, Pattern::Prefix, false),
            "matchingsel" => self.matching(opno, args),
            "arraycontsel" => self.elements(opno, args),
            "contsel" => 0.001,
            "positionsel" => 0.1,
            "rangesel" | "multirangesel" => self.ranges(opno, args),
            "" => 0.5,
            // areasel, networksel, ...
            _ => 0.005,
        }
    }

    /// get_restriction_variable(): (variable, the other operand, is the
    /// variable on the left?)
    fn restriction<'n>(&self, args: &'n [Node]) -> Option<(Variable<'_>, &'n Node, bool)> {
        let [l, r] = args else { return None };
        let (a, b) = (self.examine(l), self.examine(r));
        match (a.vars && a.rel.is_some(), b.vars && b.rel.is_some()) {
            (true, _) if !b.vars => Some((a, strip(r), true)),
            (_, true) if !a.vars => Some((b, strip(l), false)),
            _ => None,
        }
    }

    /// arraycontsel()
    fn elements(&self, opno: u32, args: &[Node]) -> f64 {
        let op = pgcat::oper_row(opno).map_or("", |o| o.name);
        let Some((v, Node::Const { ty, value, .. }, left)) = self.restriction(args) else { return crate::arraysel::default(op) };
        let op = match op {
            "@>" if !left => "<@",
            "<@" if !left => "@>",
            op => op,
        };
        match value {
            Datum::Null => 0.0,
            Datum::Array(a) if pgcat::get_element_type(*ty) == pgcat::get_element_type(crate::pgtype::base_oid(v.ty)) => crate::arraysel::restriction(op, v.stats, &a.items),
            _ => crate::arraysel::default(op),
        }
    }

    /// tsmatchsel()
    fn text_match(&self, args: &[Node]) -> f64 {
        match self.restriction(args) {
            Some((_, Node::Const { value: Datum::Null, .. }, _)) => 0.0,
            Some((v, Node::Const { value: Datum::TsQuery(q), .. }, _)) if crate::pgtype::base_oid(v.ty) == 3614 => crate::arraysel::text_restriction(v.stats, q),
            _ => 0.001,
        }
    }

    /// matchingsel(): generic_restriction_selectivity() of the operators of
    /// jsonb
    fn matching(&self, opno: u32, args: &[Node]) -> f64 {
        use crate::adt::json::{self, JsonOp};
        use crate::adt::jsonpath_exec::{self, PathOp};
        let Some((v, Node::Const { value, .. }, left)) = self.restriction(args) else { return DEFAULT_MATCHING_SEL };
        if value.is_null() {
            return 0.0;
        }
        let Some(o) = pgcat::oper_row(opno).filter(|_| crate::pgtype::base_oid(v.ty) == crate::types::DataType::Jsonb.oid()) else { return DEFAULT_MATCHING_SEL };
        let passes = |d: &Datum| {
            let pair = if left { [d.clone(), value.clone()] } else { [value.clone(), d.clone()] };
            let json = |op| json::call(op, &pair);
            let path = |op| jsonpath_exec::call(op, &pair, &mut vec![]);
            let r = match o.name {
                "@>" => json(JsonOp::Contains),
                "<@" => json(JsonOp::Contained),
                "?" => json(JsonOp::Exists),
                "?|" => json(JsonOp::ExistsAny),
                "?&" => json(JsonOp::ExistsAll),
                "@?" => path(PathOp::Exists { tz: false }),
                _ => path(PathOp::Match { tz: false }),
            };
            matches!(r, Ok(Datum::Bool(true)))
        };
        let h = values(v.stats, KIND_HISTOGRAM);
        let mut s = DEFAULT_MATCHING_SEL;
        if h.len() >= 10 {
            let found = h[1..h.len() - 1].iter().filter(|d| passes(d)).count() as f64 / (h.len() - 2) as f64;
            let weight = (h.len() as f64 / 100.0).min(1.0);
            s = found * weight + s * (1.0 - weight);
        }
        let (mcv, common) = self.common(&v, &passes);
        clamp(s.clamp(0.0001, 0.9999) * (1.0 - v.stats.map_or(0.0, |s| s.null_frac as f64) - common) + mcv)
    }

    /// rangesel() and multirangesel()
    fn ranges(&self, opno: u32, args: &[Node]) -> f64 {
        let name = pgcat::oper_row(opno).map_or("", |o| o.name);
        let Some((v, other, left)) = self.restriction(args) else { return crate::rangesel::default(name) };
        let Node::Const { value, .. } = other else { return crate::rangesel::default(name) };
        let Some(name) = (if left { Some(name) } else { crate::rangesel::commuted(opno) }) else { return 0.01 };
        crate::rangesel::restriction(name, v.ty, v.stats, value)
    }

    /// eqsel_internal()
    fn equal(&self, args: &[Node], negate: bool) -> f64 {
        let Some((v, other, _)) = self.restriction(args) else {
            return if negate { 1.0 - DEFAULT_EQ_SEL } else { DEFAULT_EQ_SEL };
        };
        match other {
            Node::Const { value, .. } => self.equal_const(&v, value, negate),
            _ => self.equal_unknown(&v, negate),
        }
    }

    /// var_eq_const()
    fn equal_const(&self, v: &Variable, value: &Datum, negate: bool) -> f64 {
        if value.is_null() {
            return 0.0;
        }
        let nulls = v.stats.map_or(0.0, |s| s.null_frac as f64);
        let mut s;
        if let Some(r) = v.rel.filter(|r| v.unique && r.tuples >= 1.0) {
            s = 1.0 / r.tuples;
        } else if v.stats.is_some() {
            let (vals, freqs) = (values(v.stats, KIND_MCV), numbers(v.stats, KIND_MCV));
            match vals.iter().position(|x| compare(v, x, value) == Ordering::Equal) {
                Some(i) => s = freqs[i] as f64,
                None => {
                    let common: f64 = freqs.iter().map(|&f| f as f64).sum();
                    s = clamp(1.0 - common - nulls);
                    let others = self.num_distinct(v).0 - freqs.len() as f64;
                    if others > 1.0 {
                        s /= others;
                    }
                    if let Some(&last) = freqs.last() {
                        s = s.min(last as f64);
                    }
                }
            }
        } else {
            s = 1.0 / self.num_distinct(v).0;
        }
        clamp(if negate { 1.0 - s - nulls } else { s })
    }

    /// var_eq_non_const()
    fn equal_unknown(&self, v: &Variable, negate: bool) -> f64 {
        let nulls = v.stats.map_or(0.0, |s| s.null_frac as f64);
        let mut s;
        if let Some(r) = v.rel.filter(|r| v.unique && r.tuples >= 1.0) {
            s = 1.0 / r.tuples;
        } else if v.stats.is_some() {
            s = 1.0 - nulls;
            let d = self.num_distinct(v).0;
            if d > 1.0 {
                s /= d;
            }
            if let Some(&first) = numbers(v.stats, KIND_MCV).first() {
                s = s.min(first as f64);
            }
        } else {
            s = 1.0 / self.num_distinct(v).0;
        }
        clamp(if negate { 1.0 - s - nulls } else { s })
    }

    /// scalarineqsel_wrapper()
    fn unequal(&self, args: &[Node], greater: bool, or_equal: bool) -> f64 {
        let Some((v, other, left)) = self.restriction(args) else { return DEFAULT_INEQ_SEL };
        let Node::Const { value, .. } = other else { return DEFAULT_INEQ_SEL };
        if value.is_null() {
            return 0.0;
        }
        self.scalar_ineq(&v, value, greater != !left, or_equal)
    }

    /// scalarineqsel()
    fn scalar_ineq(&self, v: &Variable, value: &Datum, greater: bool, or_equal: bool) -> f64 {
        let Some(stats) = v.stats else { return DEFAULT_INEQ_SEL };
        let passes = |x: &Datum| match compare(v, x, value) {
            Ordering::Equal => or_equal,
            Ordering::Less => !greater,
            Ordering::Greater => greater,
        };
        let (mcv, common) = self.common(v, &passes);
        let s = 1.0 - stats.null_frac as f64 - common;
        clamp(s * self.histogram(v, value, greater, or_equal).unwrap_or(0.5) + mcv)
    }

    /// mcv_selectivity(): the frequency of the common values that pass, and
    /// of all of them
    fn common(&self, v: &Variable, passes: &dyn Fn(&Datum) -> bool) -> (f64, f64) {
        let mut out = (0.0, 0.0);
        for (x, &f) in values(v.stats, KIND_MCV).iter().zip(numbers(v.stats, KIND_MCV)) {
            if passes(x) {
                out.0 += f as f64;
            }
            out.1 += f as f64;
        }
        out
    }

    /// ineq_histogram_selectivity()
    fn histogram(&self, v: &Variable, value: &Datum, greater: bool, or_equal: bool) -> Option<f64> {
        let h = values(v.stats, KIND_HISTOGRAM);
        let n = h.len();
        if n < 2 {
            return None;
        }
        // get_actual_variable_range(): the ends as they are now
        let end = |i: usize| match v.ends.filter(|_| i == 0 || i == n - 1).and_then(|e| e.get()) {
            Some((first, _)) if i == 0 => first,
            Some((_, last)) => last,
            _ => &h[i],
        };
        let known = || v.ends.is_some_and(|e| e.get().is_some());
        let mut have_end = n == 2 && known();
        let (mut lo, mut hi) = (0, n);
        while lo < hi {
            let probe = (lo + hi) / 2;
            if (probe == 0 || probe == n - 1) && n > 2 {
                have_end = known();
            }
            let below = match compare(v, end(probe), value) {
                Ordering::Equal => or_equal != greater,
                o => o == Ordering::Less,
            };
            if below { lo = probe + 1 } else { hi = probe }
        }
        let frac = if lo == 0 {
            0.0
        } else if lo >= n {
            1.0
        } else {
            let mut eq = 0.0;
            if lo == 1 || greater == or_equal {
                let others = self.num_distinct(v).0 - numbers(v.stats, KIND_MCV).len() as f64;
                if others > 1.0 {
                    eq = 1.0 / others;
                }
            }
            let bin = match scalars(value, end(lo - 1), end(lo)) {
                Some((x, low, high)) => {
                    if high <= low {
                        0.5
                    } else if x <= low {
                        0.0
                    } else if x >= high {
                        1.0
                    } else {
                        let b = (x - low) / (high - low);
                        if (0.0..=1.0).contains(&b) { b } else { 0.5 }
                    }
                }
                None => 0.5,
            };
            let mut f = ((lo - 1) as f64 + bin) / (n - 1) as f64;
            if lo == 1 {
                f += eq * (1.0 - bin);
            }
            if greater == or_equal {
                f -= eq;
            }
            f
        };
        let s = if greater { 1.0 - frac } else { frac };
        Some(if have_end {
            clamp(s)
        } else {
            let cutoff = 0.01 / (n - 1) as f64;
            s.max(cutoff).min(1.0 - cutoff)
        })
    }

    /// nulltestsel()
    fn null_test(&self, arg: &Node, is_null: bool) -> f64 {
        let nulls = self.examine(arg).stats.map_or(DEFAULT_UNK_SEL, |s| s.null_frac as f64);
        clamp(if is_null { nulls } else { 1.0 - nulls })
    }

    /// booltestsel()
    fn bool_test(&self, arg: &Node, kind: BoolTestType, join: Option<JoinSel>) -> f64 {
        use BoolTestType::*;
        let v = self.examine(arg);
        let Some(s) = v.stats else {
            return clamp(match kind {
                IsUnknown => DEFAULT_UNK_SEL,
                IsNotUnknown => 1.0 - DEFAULT_UNK_SEL,
                IsTrue | IsNotFalse => self.clause(arg, join),
                IsFalse | IsNotTrue => 1.0 - self.clause(arg, join),
            });
        };
        let nulls = s.null_frac as f64;
        let (t, f) = match (values(v.stats, KIND_MCV).first(), numbers(v.stats, KIND_MCV).first()) {
            (Some(x), Some(&n)) => {
                let t = if *x == Datum::Bool(true) { n as f64 } else { 1.0 - n as f64 - nulls };
                (t, 1.0 - t - nulls)
            }
            _ => ((1.0 - nulls) / 2.0, (1.0 - nulls) / 2.0),
        };
        clamp(match kind {
            IsUnknown => nulls,
            IsNotUnknown => 1.0 - nulls,
            IsTrue => t,
            IsNotTrue => 1.0 - t,
            IsFalse => f,
            IsNotFalse => 1.0 - f,
        })
    }

    /// scalararraysel()
    fn scalar_array(&self, opno: u32, any: bool, args: &[Node], join: Option<JoinSel>) -> f64 {
        let [left, right] = args else { return 0.5 };
        let (rest, joinsel) = estimators(opno);
        let name = if join.is_some() { joinsel } else { rest };
        if name.is_empty() {
            return 0.5;
        }
        let (eq, ne) = (matches!(name, "eqsel" | "eqjoinsel"), matches!(name, "neqsel" | "neqjoinsel"));
        // scalararraysel_containment(): value = ANY(column)
        if (eq || ne)
            && join.is_none()
            && let Node::Const { value, .. } = strip(left)
        {
            let v = self.examine(right);
            if v.vars && v.rel.is_some() {
                if value.is_null() {
                    return 0.0;
                }
                let s = crate::arraysel::restriction(if any == eq { "@>" } else { "<@" }, v.stats, std::slice::from_ref(value));
                return clamp(if ne { 1.0 - s } else { s });
            }
        }
        let one = |e: Node| {
            let pair = [left.clone(), e];
            match join {
                Some(j) => self.operator_join(opno, &pair, j),
                None => self.operator(opno, &pair),
            }
        };
        let elements: Vec<Node> = match strip(right) {
            Node::Const { value: Datum::Null, .. } => return 0.0,
            Node::Const { value: Datum::Array(a), .. } => a.items.iter().map(|d| Node::Const { ty: a.elem_oid, typmod: -1, value: d.clone() }).collect(),
            Node::ArrayExpr { elements, multidims: false, .. } => elements.clone(),
            _ => {
                let s2 = one(Node::CaseTestExpr { ty: pgcat::get_element_type(expr_type(right)), typmod: -1 });
                let s = (0..10).fold(if any { 0.0 } else { 1.0 }, |s1, _| if any { s1 + s2 - s1 * s2 } else { s1 * s2 });
                return clamp(s);
            }
        };
        if !any && elements.iter().any(|e| matches!(e, Node::Const { value: Datum::Null, .. })) {
            return 0.0;
        }
        let start = if any { 0.0 } else { 1.0 };
        let (mut s1, mut disjoint) = (start, start);
        for e in elements {
            let s2 = one(e);
            if any {
                s1 = s1 + s2 - s1 * s2;
                disjoint += s2;
            } else {
                s1 *= s2;
                disjoint += s2 - 1.0;
            }
        }
        if (if any { eq } else { ne }) && (0.0..=1.0).contains(&disjoint) {
            s1 = disjoint;
        }
        clamp(s1)
    }

    // ------------------------------------------------------------------
    // Patterns (like_support.c)
    // ------------------------------------------------------------------

    /// patternsel_common()
    fn pattern(&self, args: &[Node], kind: Pattern, negate: bool) -> f64 {
        let unknown = if negate { 1.0 - DEFAULT_MATCH_SEL } else { DEFAULT_MATCH_SEL };
        let Some((v, other, true)) = self.restriction(args) else { return unknown };
        let Node::Const { value, .. } = other else { return unknown };
        let pat = match value {
            Datum::Null => return 0.0,
            Datum::Text(p) => p.as_str(),
            _ => return unknown,
        };
        // text, name and bpchar, also as what they were before RelabelType
        if !matches!(expr_type(strip(&args[0])), 25 | 19 | 1042 | 1043) {
            return unknown;
        }
        let nulls = v.stats.map_or(0.0, |s| s.null_frac as f64);
        let (prefix, exact, rest) = fixed_prefix(pat, kind);
        let mut s = if exact {
            self.equal_const(&v, &Datum::Text(prefix.clone()), false)
        } else {
            let passes = |d: &Datum| {
                let Datum::Text(x) = d else { return false };
                match kind {
                    Pattern::Like => crate::adt::like::like(x, pat, false),
                    Pattern::LikeIc => crate::adt::like::like(x, pat, true),
                    Pattern::Regex => crate::exec::regex_match(x, pat, false),
                    Pattern::RegexIc => crate::exec::regex_match(x, pat, true),
                    Pattern::Prefix => Ok(x.starts_with(pat)),
                }
                .unwrap_or(false)
            };
            // histogram_selectivity()
            let h = values(v.stats, KIND_HISTOGRAM);
            let mut s = if h.len() >= 10 { h[1..h.len() - 1].iter().filter(|d| passes(d)).count() as f64 / (h.len() - 2) as f64 } else { -1.0 };
            if h.len() < 100 {
                let guess = if prefix.is_empty() { 1.0 } else { self.prefix(&v, &prefix) } * rest;
                s = if s < 0.0 {
                    guess
                } else {
                    let w = h.len() as f64 / 100.0;
                    s * w + guess * (1.0 - w)
                };
            }
            s = s.clamp(0.0001, 0.9999);
            let (mcv, common) = self.common(&v, &passes);
            s * (1.0 - nulls - common) + mcv
        };
        if negate {
            s = 1.0 - s - nulls;
        }
        clamp(s)
    }

    /// prefix_selectivity()
    fn prefix(&self, v: &Variable, prefix: &str) -> f64 {
        let from = Datum::Text(prefix.into());
        let Some(mut s) = self.histogram(v, &from, true, true) else { return DEFAULT_MATCH_SEL };
        if let Some(to) = greater_string(prefix) {
            let to = Datum::Text(to);
            s += self.histogram(v, &to, false, false).unwrap_or(1.0) - 1.0;
        }
        s.max(self.equal_const(v, &from, false))
    }

    // ------------------------------------------------------------------
    // Joins
    // ------------------------------------------------------------------

    /// join_selectivity()
    fn operator_join(&self, opno: u32, args: &[Node], join: JoinSel) -> f64 {
        match estimators(opno).1 {
            "eqjoinsel" => self.equal_join(args, join),
            "neqjoinsel" => match join {
                JoinSel::Inner => 1.0 - self.equal_join(args, join),
                JoinSel::Semi(inner, _) => {
                    let side = usize::from(!self.relids(&args[0]).is_disjoint(inner));
                    1.0 - args.get(side).and_then(|a| self.examine(a).stats).map_or(0.0, |s| s.null_frac as f64)
                }
            },
            "scalarltjoinsel" | "scalarlejoinsel" | "scalargtjoinsel" | "scalargejoinsel" => DEFAULT_INEQ_SEL,
            "nlikejoinsel" | "regexnejoinsel" | "icnlikejoinsel" | "icregexnejoinsel" => 1.0 - DEFAULT_MATCH_SEL,
            "matchingjoinsel" => DEFAULT_MATCHING_SEL,
            "arraycontjoinsel" => crate::arraysel::default(pgcat::oper_row(opno).map_or("", |o| o.name)),
            "tsmatchsel" => self.text_match(args),
            "contjoinsel" | "tsmatchjoinsel" => 0.001,
            "positionjoinsel" => 0.1,
            "rangesel" | "multirangesel" => self.ranges(opno, args),
            "" => 0.5,
            _ => 0.005,
        }
    }

    /// eqjoinsel()
    fn equal_join(&self, args: &[Node], join: JoinSel) -> f64 {
        let [l, r] = args else { return DEFAULT_EQ_SEL };
        let (a, b) = (self.examine(l), self.examine(r));
        let inner = self.equal_inner(&a, &b);
        clamp(match join {
            JoinSel::Inner => inner,
            JoinSel::Semi(rels, rows) => {
                let reversed = !self.relids(l).is_disjoint(rels);
                let s = if reversed { self.equal_semi(&b, &a, rows) } else { self.equal_semi(&a, &b, rows) };
                s.min(rows * inner)
            }
        })
    }

    /// eqjoinsel_find_matches(): the pairs of equal common values
    fn matches(&self, a: &Variable, b: &Variable, limit: usize) -> (Vec<bool>, Vec<bool>, usize, f64) {
        let (va, vb) = (values(a.stats, KIND_MCV), values(b.stats, KIND_MCV));
        let vb = &vb[..vb.len().min(limit)];
        let (mut ha, mut hb, mut n, mut product) = (vec![false; va.len()], vec![false; vb.len()], 0, 0.0);
        let mut order: Vec<usize> = (0..vb.len()).collect();
        order.sort_by(|&x, &y| compare_datums(&vb[x], &vb[y]));
        for (i, x) in va.iter().enumerate() {
            if let Ok(k) = order.binary_search_by(|&j| compare_datums(&vb[j], x)) {
                let j = order[k];
                ha[i] = true;
                hb[j] = true;
                n += 1;
                product += numbers(a.stats, KIND_MCV)[i] as f64 * numbers(b.stats, KIND_MCV)[j] as f64;
            }
        }
        (ha, hb, n, product)
    }

    /// eqjoinsel_inner()
    fn equal_inner(&self, a: &Variable, b: &Variable) -> f64 {
        let (d1, d2) = (self.num_distinct(a).0, self.num_distinct(b).0);
        let nulls = |v: &Variable| v.stats.map_or(0.0, |s| s.null_frac as f64);
        let (n1, n2) = (values(a.stats, KIND_MCV).len(), values(b.stats, KIND_MCV).len());
        if n1 == 0 || n2 == 0 {
            return (1.0 - nulls(a)) * (1.0 - nulls(b)) / d1.max(d2);
        }
        let (ha, hb, n, product) = self.matches(a, b, usize::MAX);
        let product = clamp(product);
        let split = |v: &Variable, h: &[bool]| {
            let (mut yes, mut no) = (0.0, 0.0);
            for (&f, &hit) in numbers(v.stats, KIND_MCV).iter().zip(h) {
                if hit { yes += f as f64 } else { no += f as f64 }
            }
            (clamp(yes), clamp(no))
        };
        let ((m1, u1), (m2, u2)) = (split(a, &ha), split(b, &hb));
        let (o1, o2) = (clamp(1.0 - nulls(a) - m1 - u1), clamp(1.0 - nulls(b) - m2 - u2));
        let total = |u1: f64, o1: f64, u2: f64, o2: f64, d2: f64, n2: usize| {
            let mut t = product;
            if d2 > n2 as f64 {
                t += u1 * o2 / (d2 - n2 as f64);
            }
            if d2 > n as f64 {
                t += o1 * (o2 + u2) / (d2 - n as f64);
            }
            t
        };
        total(u1, o1, u2, o2, d2, n2).min(total(u2, o2, u1, o1, d1, n1))
    }

    /// eqjoinsel_semi(): `rows` in the inner relation
    fn equal_semi(&self, a: &Variable, b: &Variable, rows: f64) -> f64 {
        let ((mut d1, guess1), (mut d2, mut guess2)) = (self.num_distinct(a), self.num_distinct(b));
        for r in [b.rel.map(|r| r.rows), Some(rows)].into_iter().flatten() {
            if d2 >= r {
                d2 = r;
                guess2 = false;
            }
        }
        let nulls = a.stats.map_or(0.0, |s| s.null_frac as f64);
        let known = !guess1 && !guess2;
        if values(a.stats, KIND_MCV).is_empty() || values(b.stats, KIND_MCV).is_empty() {
            return if !known {
                0.5 * (1.0 - nulls)
            } else if d1 <= d2 || d2 < 0.0 {
                1.0 - nulls
            } else {
                d2 / d1 * (1.0 - nulls)
            };
        }
        let (ha, _, n, _) = self.matches(a, b, d2 as usize);
        let matched = clamp(numbers(a.stats, KIND_MCV).iter().zip(ha).filter(|x| x.1).map(|x| *x.0 as f64).sum());
        let share = if known {
            d1 -= n as f64;
            d2 -= n as f64;
            if d1 <= d2 || d2 < 0.0 { 1.0 } else { d2 / d1 }
        } else {
            0.5
        };
        matched + share * clamp(1.0 - matched - nulls)
    }

    /// mergejoinscansel(): the shares of the outer side's rows before the
    /// first and up to the last that can match, and of the inner side's.
    /// `left`: the outer side is on the left of the condition. A side whose
    /// rows are all kept is read whole
    pub fn merge_range(&self, clause: &Node, left: bool, desc: bool, all_outer: bool, all_inner: bool) -> [f64; 4] {
        let whole = [0.0, 1.0, 0.0, 1.0];
        let Node::OpExpr { args, .. } = clause else { return whole };
        let [l, r] = &args[..] else { return whole };
        let (a, b) = if left { (self.examine(l), self.examine(r)) } else { (self.examine(r), self.examine(l)) };
        let (Some((mut a0, mut a1)), Some((mut b0, mut b1))) = (range(&a), range(&b)) else { return whole };
        if desc {
            std::mem::swap(&mut a0, &mut a1);
            std::mem::swap(&mut b0, &mut b1);
        }
        let share = |v: &Variable, x: &Datum, or_equal: bool, default: f64| {
            let s = self.scalar_ineq(v, x, desc, or_equal);
            if s == DEFAULT_INEQ_SEL { default } else { s }
        };
        let (mut ae, mut be) = (share(&a, b1, true, 1.0), share(&b, a1, true, 1.0));
        if ae > be {
            ae = 1.0;
        } else if ae < be {
            be = 1.0;
        } else {
            (ae, be) = (1.0, 1.0);
        }
        let (mut a_s, mut b_s) = (share(&a, b0, false, 0.0), share(&b, a0, false, 0.0));
        if a_s < b_s {
            a_s = 0.0;
        } else if a_s > b_s {
            b_s = 0.0;
        } else {
            (a_s, b_s) = (0.0, 0.0);
        }
        // (descending: NULLs first)
        if desc {
            let nulls = |v: &Variable| v.stats.map_or(0.0, |s| s.null_frac as f64);
            (a_s, ae) = (clamp(a_s + nulls(&a)), clamp(ae + nulls(&a)));
            (b_s, be) = (clamp(b_s + nulls(&b)), clamp(be + nulls(&b)));
        }
        if a_s >= ae || all_outer {
            (a_s, ae) = (0.0, 1.0);
        }
        if b_s >= be || all_inner {
            (b_s, be) = (0.0, 1.0);
        }
        [a_s, ae, b_s, be]
    }

    /// calc_joinrel_size_estimate(). `pushed`: conditions on the rows of an
    /// outer join; `tables`: of each relation, if it is one
    #[allow(clippy::too_many_arguments)]
    pub fn join_rows(&self, tables: &[Option<(&crate::catalog::Table, usize)>], join: &str, left: f64, right: f64, lrels: &BTreeSet<usize>, rrels: &BTreeSet<usize>, clauses: &[&Node], pushed: &[Node]) -> f64 {
        // get_foreign_key_join_selectivity()
        let mut rest: Vec<&Node> = clauses.to_vec();
        let mut share = 1.0;
        let semi = matches!(join, "Semi" | "Anti");
        for (a, b) in lrels.iter().flat_map(|l| rrels.iter().flat_map(move |r| [(*l, *r), (*r, *l)])) {
            if semi && (rrels.len() > 1 || !rrels.contains(&b)) {
                continue;
            }
            let (Some(Some((from, fb))), Some(Some((to, tb)))) = (tables.get(a), tables.get(b)) else { continue };
            for fk in from.fkeys.iter().filter(|f| f.ref_table == to.name) {
                let pairs: Vec<(usize, usize)> = fk.columns.iter().zip(&fk.ref_columns).filter_map(|(x, y)| Some((fb + x, tb + to.columns.iter().position(|c| c.name == *y)?))).collect();
                let hit = |n: &Node| {
                    let var = |n: &Node| if let Node::Var { index, .. } = strip(n) { Some(*index) } else { None };
                    let (x, y) = equality(n).and_then(|(l, r)| Some((var(l)?, var(r)?)))?;
                    pairs.iter().position(|p| *p == (x, y) || *p == (y, x))
                };
                let found: BTreeSet<usize> = rest.iter().filter_map(|n| hit(n)).collect();
                if found.len() == pairs.len() {
                    rest.retain(|n| hit(n).is_none());
                    share *= if semi { self.rels[b].rows } else { 1.0 } / self.rels[b].tuples.max(1.0);
                }
            }
        }
        if semi {
            let s = clamp(share) * self.clauselist(&rest, Some(JoinSel::Semi(rrels, right)));
            let above = self.clauselist(&pushed.iter().collect::<Vec<_>>(), Some(JoinSel::Inner));
            return clamp_row_est(if join == "Semi" { left * s } else { left * (1.0 - s) * above });
        }
        let n = left * right * clamp(share) * self.clauselist(&rest, Some(JoinSel::Inner));
        let above = || self.clauselist(&pushed.iter().collect::<Vec<_>>(), Some(JoinSel::Inner));
        clamp_row_est(match join {
            "Left" => n.max(left) * above(),
            "Right" => n.max(right) * above(),
            "Full" => n.max(left).max(right) * above(),
            _ => n * above(),
        })
    }

    /// compute_semi_anti_join_factors(): the share of the outer rows that
    /// have a match, and how many. `semi`: the join is, or comes from, a
    /// semi-join or anti-join with these relations of so many rows inside
    pub fn semi_factors(&self, clauses: &[&Node], semi: Option<(&BTreeSet<usize>, f64)>, inner_rows: f64) -> (f64, f64) {
        // (otherwise eqjoinsel() looks at the kind of join itself, so that
        // this is not the share of rows with a match, as is meant, but the
        // selectivity of the join)
        let all = self.clauselist(clauses, Some(JoinSel::Inner));
        let s = semi.map_or(all, |(r, n)| self.clauselist(clauses, Some(JoinSel::Semi(r, n))));
        (s, if s > 0.0 { (all * inner_rows / s).max(1.0) } else { 1.0 })
    }

    // ------------------------------------------------------------------
    // Groups
    // ------------------------------------------------------------------

    /// estimate_num_groups()
    pub fn num_groups(&self, exprs: &[&Node], rows: f64, set_rows: &dyn Fn(&Node) -> f64) -> f64 {
        self.groups(exprs, rows, set_rows).0
    }

    /// The same, and is it a guess (SELFLAG_USED_DEFAULT)?
    pub fn groups(&self, exprs: &[&Node], rows: f64, set_rows: &dyn Fn(&Node) -> f64) -> (f64, bool) {
        let rows = clamp_row_est(rows);
        if exprs.is_empty() {
            return (1.0, false);
        }
        let (mut n, mut times) = (1.0, 1.0f64);
        let mut found: Vec<(Node, usize, f64, bool)> = Vec::new();
        let mut guess = false;
        let mut add = |this: &Self, e: &Node| {
            let rels = this.relids(e);
            let Some(&rel) = rels.first() else { return };
            if !found.iter().any(|f| f.0 == *e) {
                let (n, default) = this.num_distinct(&this.examine(e));
                found.push((e.clone(), rel, n, default));
            }
        };
        for e in exprs {
            let e = strip(e);
            times = times.max(set_rows(e));
            if expr_type(e) == pgcat::BOOLOID {
                n *= 2.0;
                continue;
            }
            let v = self.examine(e);
            if v.stats.is_some() || v.unique || self.made(e).is_some() {
                add(self, e);
                continue;
            }
            let mut vars: Vec<Node> = Vec::new();
            e.clone().map(&mut |x| {
                if let Node::Var { levels_up: 0, .. } = x {
                    vars.push(x.clone());
                }
                None
            });
            if vars.is_empty() && volatile(e) {
                return (rows, false);
            }
            vars.iter().for_each(|v| add(self, v));
        }
        while let Some(rel) = found.first().map(|f| f.1) {
            let (mine, others): (Vec<_>, Vec<_>) = found.into_iter().partition(|f| f.1 == rel);
            found = others;
            let (mut distinct, mut most, mut count) = (1.0, 1.0f64, 0);
            let mut mine = mine;
            while mine.len() > 1
                && let Some((used, n)) = self.distinct_together(&mine.iter().map(|m| &m.0).collect::<Vec<_>>(), rel)
            {
                (distinct, most, count) = (distinct * n, most.max(n), count + 1);
                let mut i = 0;
                mine.retain(|_| {
                    i += 1;
                    !used.contains(&(i - 1))
                });
            }
            for m in &mine {
                (distinct, most, count) = (distinct * m.2, most.max(m.2), count + 1);
                guess |= m.3;
            }
            let r = &self.rels[rel];
            if r.tuples > 0.0 {
                let mut limit = r.tuples;
                if count > 1 {
                    limit = (limit * 0.1).max(most).min(r.tuples);
                }
                distinct = distinct.min(limit);
                if distinct > 0.0 && r.rows < r.tuples {
                    distinct *= 1.0 - ((r.tuples - r.rows) / r.tuples).powf(r.tuples / distinct);
                }
                n *= clamp_row_est(distinct);
            }
        }
        ((n * times).ceil().min(rows).max(1.0), guess)
    }

    /// estimate_hash_bucket_stats(): (frequency of the most common value,
    /// share of the rows in a bucket)
    pub fn bucket_stats(&self, key: &Node, buckets: f64) -> (f64, f64) {
        let v = self.examine(key);
        let mut common = 0.0;
        if let Some(&f) = numbers(v.stats, KIND_MCV).first() {
            common = f as f64;
        } else if !values(v.stats, KIND_HISTOGRAM).is_empty()
            && let Some(r) = v.rel.filter(|r| r.tuples > 0.0)
        {
            common = 1.0 / r.tuples;
        }
        let (mut d, guess) = self.num_distinct(&v);
        if guess {
            return (common, common.max(0.1));
        }
        if let Some(r) = v.rel.filter(|r| r.tuples > 0.0) {
            d = clamp_row_est(d * r.rows / r.tuples);
        }
        (common, (1.0 / d.min(buckets)).max(common))
    }

    /// Correlation of a column's values with the order of the table
    pub fn correlation(&self, n: &Node) -> f64 {
        self.examine(n).stats.and_then(|s| s.correlation()).unwrap_or(0.0) as f64
    }

    /// The distinct values of an index's column that no condition is on
    /// (None: not known)
    pub fn skippable(&self, n: &Node) -> Option<f64> {
        let (d, guess) = self.num_distinct(&self.examine(n));
        (!guess).then_some(d)
    }

    /// get_expr_width()
    pub fn width(&self, n: &Node) -> i32 {
        let n = strip_below(n);
        if let Some(c) = self.made(n) {
            return c.width;
        }
        match n {
            Node::Var { index, .. } if self.cols.contains_key(index) => self.cols[index].width,
            Node::Var { ty, .. } => type_width(ty.oid(), crate::syscat::typmod_of(ty)),
            n => type_width(expr_type(n), expr_typmod(n)),
        }
    }
}

pub fn strip_below(n: &Node) -> &Node {
    match n {
        Node::Below(x) => strip_below(x),
        n => n,
    }
}

/// contain_volatile_functions()
pub fn volatile(n: &Node) -> bool {
    let mut found = false;
    n.clone().map(&mut |x| {
        if let Node::FuncExpr { funcid, .. } = x {
            found |= pgcat::proc_row(*funcid).is_some_and(|p| p.volatile == 'v');
        }
        None
    });
    found
}

/// get_typavgwidth()
pub fn type_width(oid: u32, typmod: i32) -> i32 {
    if let Some(t) = pgcat::type_row(oid)
        && t.len > 0
    {
        return t.len as i32;
    }
    // type_maximum_size()
    let most = match oid {
        _ if typmod < 0 => -1,
        1042 | 1043 => (typmod - 4) * 4 + 4,
        1700 => {
            // numeric_maximum_size()
            let precision = (typmod - 4) >> 16 & 0xffff;
            (precision + 2 * 3) / 4 * 2 + 8
        }
        1560 | 1562 => (typmod + 7) / 8 + 8,
        _ => -1,
    };
    match most {
        m if m <= 0 => 32,
        m if oid == 1042 || m <= 32 => m,
        m if m < 1000 => 32 + (m - 32) / 2,
        _ => 32 + (1000 - 32) / 2,
    }
}

/// convert_to_scalar(): a value and the ends of its bin of the histogram as
/// numbers
fn scalars(value: &Datum, lo: &Datum, hi: &Datum) -> Option<(f64, f64, f64)> {
    if let (Datum::Text(v), Datum::Text(l), Datum::Text(h)) = (value, lo, hi) {
        return Some(string_scalars(v.as_bytes(), l.as_bytes(), h.as_bytes(), true));
    }
    if let (Datum::Bytea(v), Datum::Bytea(l), Datum::Bytea(h)) = (value, lo, hi) {
        return Some(string_scalars(v, l, h, false));
    }
    let one = |d: &Datum| -> Option<f64> {
        Some(match d {
            Datum::Bool(b) => *b as i32 as f64,
            Datum::Oid(o) | Datum::Reg(o, _) => *o as f64,
            // convert_timevalue_to_scalar(): in microseconds
            Datum::Date(d) => *d as f64 * 86_400_000_000.0,
            Datum::Time(t) | Datum::Timestamp(t) | Datum::TimestampTz(t) => *t as f64,
            Datum::Interval(i) => i.micros as f64 + i.days as f64 * 86_400_000_000.0 + i.months as f64 * (365.25 / 12.0 * 86_400_000_000.0),
            Datum::Basic(b) => return crate::adt::basic::scalar(b),
            d => return d.as_f64(),
        })
    };
    Some((one(value)?, one(lo)?, one(hi)?))
}

/// convert_string_to_scalar(), convert_bytea_to_scalar()
fn string_scalars(mut v: &[u8], mut lo: &[u8], mut hi: &[u8], text: bool) -> (f64, f64, f64) {
    let (mut from, mut to) = (0i32, 255i32);
    if text {
        let all = || lo.iter().chain(hi).map(|&b| b as i32);
        from = all().min().unwrap_or(0);
        to = all().max().unwrap_or(0);
        for (a, z) in [(b'A', b'Z'), (b'a', b'z'), (b'0', b'9')] {
            if from <= z as i32 && to >= a as i32 {
                from = from.min(a as i32);
                to = to.max(z as i32);
            }
        }
        if to - from < 9 {
            (from, to) = (b' ' as i32, 127);
        }
    }
    while let (Some(a), Some(b), Some(c)) = (lo.first(), hi.first(), v.first())
        && a == b
        && a == c
    {
        (lo, hi, v) = (&lo[1..], &hi[1..], &v[1..]);
    }
    let one = |s: &[u8]| {
        let base = (to - from + 1) as f64;
        let (mut n, mut denom) = (0.0, base);
        for &c in s.iter().take(if text { 12 } else { 10 }) {
            let c = (c as i32).clamp(from - 1, to + 1);
            n += (c - from) as f64 / denom;
            denom *= base;
        }
        n
    };
    (one(v), one(lo), one(hi))
}

/// make_greater_string()
pub(crate) fn greater_string(prefix: &str) -> Option<String> {
    let mut next: Vec<char> = prefix.chars().collect();
    while let Some(c) = next.pop() {
        if let Some(c) = (c as u32 + 1..=0x10ffff).take(0x900).find_map(char::from_u32) {
            next.push(c);
            return Some(next.into_iter().collect());
        }
    }
    None
}

/// pattern_fixed_prefix(): what every match starts with, is that all, and
/// the selectivity of the rest of the pattern
pub(crate) fn fixed_prefix(pat: &str, kind: Pattern) -> (String, bool, f64) {
    let mut p: Vec<char> = pat.chars().collect();
    // (^(name)$, as psql writes it)
    if matches!(kind, Pattern::Regex | Pattern::RegexIc) && p.starts_with(&['^', '(']) && p.ends_with(&[')', '$']) && p.len() > 4 && !p[2..p.len() - 2].iter().any(|c| "\\^$.[]()|*+?{}".contains(*c)) {
        p.remove(p.len() - 2);
        p.remove(1);
    }
    let mut out = String::new();
    match kind {
        Pattern::Prefix => (pat.into(), false, 1.0),
        Pattern::Like | Pattern::LikeIc => {
            let mut i = 0;
            while i < p.len() && !matches!(p[i], '%' | '_') {
                if p[i] == '\\' {
                    i += 1;
                    if i >= p.len() {
                        break;
                    }
                }
                if kind == Pattern::LikeIc && p[i].is_alphabetic() {
                    break;
                }
                out.push(p[i]);
                i += 1;
            }
            let rest = like_selectivity(&p[i.min(p.len())..]);
            (out, i >= p.len(), rest)
        }
        Pattern::Regex | Pattern::RegexIc => {
            let ic = kind == Pattern::RegexIc;
            // regexp_fixed_prefix()
            let mut i = 1;
            if p.first() == Some(&'^') && !p.contains(&'|') {
                while i < p.len() && !"\\^$.[]()|*+?{}".contains(p[i]) && !(ic && p[i].is_alphabetic()) {
                    out.push(p[i]);
                    i += 1;
                }
                if i < p.len() && matches!(p[i], '*' | '?' | '{') {
                    out.pop();
                }
            }
            if out.is_empty() {
                return (out, false, regex_selectivity(&p, 0));
            }
            let exact = p[i..] == ['$'];
            let n = out.chars().count();
            (out, exact, if exact { 1.0 } else { regex_selectivity(&p, n) })
        }
    }
}

const FIXED_CHAR_SEL: f64 = 0.20;
const CHAR_RANGE_SEL: f64 = 0.25;
const ANY_CHAR_SEL: f64 = 0.9;
const FULL_WILDCARD_SEL: f64 = 5.0;
const PARTIAL_WILDCARD_SEL: f64 = 2.0;

fn like_selectivity(p: &[char]) -> f64 {
    let mut s = 1.0f64;
    let mut i = p.iter().take_while(|c| matches!(c, '%' | '_')).count();
    while i < p.len() {
        s *= match p[i] {
            '%' => FULL_WILDCARD_SEL,
            '_' => ANY_CHAR_SEL,
            '\\' => {
                i += 1;
                if i >= p.len() {
                    break;
                }
                FIXED_CHAR_SEL
            }
            _ => FIXED_CHAR_SEL,
        };
        i += 1;
    }
    s.min(1.0)
}

fn regex_selectivity(p: &[char], fixed: usize) -> f64 {
    let end = if p.last() == Some(&'$') && (p.len() < 2 || p[p.len() - 2] != '\\') { p.len() - 1 } else { p.len() };
    let mut s = regex_part(&p[..end], 0);
    if end == p.len() {
        s *= FULL_WILDCARD_SEL;
    }
    if fixed > 0 {
        let known = FIXED_CHAR_SEL.powi(fixed as i32);
        if known > 0.0 {
            s /= known;
        }
    }
    clamp(s)
}

fn regex_part(p: &[char], level: usize) -> f64 {
    let mut s = 1.0f64;
    let (mut depth, mut open) = (0, 0);
    let mut i = 0;
    while i < p.len() {
        let one = match p[i] {
            '(' => {
                if depth == 0 {
                    open = i;
                }
                depth += 1;
                1.0
            }
            ')' if depth > 0 => {
                depth -= 1;
                if depth == 0 && level < 100 {
                    s *= regex_part(&p[open + 1..i], level + 1);
                }
                1.0
            }
            '|' if depth == 0 => {
                if level < 100 {
                    s += regex_part(&p[i + 1..], level + 1);
                }
                break;
            }
            '[' => {
                i += 1;
                let not = p.get(i) == Some(&'^');
                i += usize::from(not);
                i += usize::from(p.get(i) == Some(&']'));
                while i < p.len() && p[i] != ']' {
                    i += 1;
                }
                if not { 1.0 - CHAR_RANGE_SEL } else { CHAR_RANGE_SEL }
            }
            '.' => ANY_CHAR_SEL,
            '*' | '?' | '+' => PARTIAL_WILDCARD_SEL,
            '{' => {
                while i < p.len() && p[i] != '}' {
                    i += 1;
                }
                PARTIAL_WILDCARD_SEL
            }
            '\\' => {
                i += 1;
                if i >= p.len() {
                    break;
                }
                FIXED_CHAR_SEL
            }
            _ => FIXED_CHAR_SEL,
        };
        if depth == 0 {
            s *= one;
        }
        i += 1;
    }
    s.min(1.0)
}

/// get_variable_range()
fn range<'v>(v: &Variable<'v>) -> Option<(&'v Datum, &'v Datum)> {
    let s = v.stats?;
    let h = values(v.stats, KIND_HISTOGRAM);
    let mut ends = h.first().zip(h.last());
    let common = numbers(v.stats, KIND_MCV).iter().map(|f| *f as f64).sum::<f64>();
    if ends.is_some() || common + s.null_frac as f64 > 0.99999 {
        for x in values(v.stats, KIND_MCV) {
            ends = Some(match ends {
                None => (x, x),
                Some((lo, hi)) => (if compare_datums(x, lo) == Ordering::Less { x } else { lo }, if compare_datums(x, hi) == Ordering::Greater { x } else { hi }),
            });
        }
    }
    ends
}

/// The two sides of an equality
pub fn equality(n: &Node) -> Option<(&Node, &Node)> {
    let Node::OpExpr { opno, args, .. } = n else { return None };
    let [l, r] = &args[..] else { return None };
    (operator(*opno)?.name == "=").then_some((l, r))
}

/// procost
pub fn function_cost(oid: u32) -> f64 {
    if oid >= pgcat::FIRST_NORMAL_OID {
        return 100.0;
    }
    data::PROC_COSTS.binary_search_by_key(&oid, |p| p.0).map_or(1.0, |i| data::PROC_COSTS[i].1 as f64)
}

/// estimate_array_length()
pub fn array_length(n: &Node, est: Option<&Estimator>) -> f64 {
    match strip(n) {
        Node::Const { value: Datum::Null, .. } => 0.0,
        Node::Const { value: Datum::Array(a), .. } => a.items.len() as f64,
        Node::ArrayExpr { elements, multidims: false, .. } => elements.len() as f64,
        // the average of a column
        n => est
            .and_then(|e| e.examine(n).stats?.slot(crate::statistics::KIND_DISTINCT_COUNTS)?.numbers.last().copied())
            .map_or(10.0, |n| clamp_row_est(n as f64)),
    }
}

/// The function of an operator (get_opcode())
pub fn operator_function(opno: u32) -> u32 {
    operator(opno).map_or(0, |o| o.code)
}
