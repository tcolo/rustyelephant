//! A first planner pass over the analyzed plan (in the spirit of
//! optimizer/path/indxpath.c and joinpath.c, without costs yet):
//!
//! * `Filter(SeqScan t)` whose qual restricts t's primary key — equality on
//!   a leading prefix of the key columns, then a range or an IN list — becomes
//!   `Filter(IndexScan t)`. The full qual is kept as a recheck filter, so the
//!   index only has to narrow the scan, never decide the result.
//! * WHERE quals above an inner join are merged into the join qual.
//! * A nested loop whose inner side is a sequential scan, joined on equality
//!   with every primary-key column, becomes a parameterized primary-key
//!   lookup per outer row (`IndexNestLoop`).
//! * Correlated subqueries benefit automatically: outer references are
//!   constants for one execution of the subquery.
//!
//! The same condition extraction serves UPDATE and DELETE.

use crate::catalog::{Catalog, Table};
use crate::plan::*;
use crate::types::DataType;

#[derive(Debug, Clone)]
pub struct Settings {
    /// enable_indexscan
    pub index_scans: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Settings { index_scans: true }
    }
}

pub fn optimize_query(q: Query, cat: &Catalog, s: &Settings) -> Query {
    Query { plan: optimize(q.plan, cat, s), columns: q.columns }
}

fn bx(p: Plan, cat: &Catalog, s: &Settings) -> Box<Plan> {
    Box::new(optimize(p, cat, s))
}

pub fn optimize(p: Plan, cat: &Catalog, s: &Settings) -> Plan {
    // children (and subqueries inside expressions) first
    let p = match p {
        Plan::SubqueryScan { query } => Plan::SubqueryScan { query: Box::new(optimize_query(*query, cat, s)) },
        Plan::NestLoop { join, left, right, qual, left_width, right_width } => Plan::NestLoop {
            join,
            left: bx(*left, cat, s),
            right: bx(*right, cat, s),
            qual: qual.map(|q| expr(q, cat, s)),
            left_width,
            right_width,
        },
        Plan::Filter { input, qual } => {
            let input = bx(*input, cat, s);
            let qual = expr(qual, cat, s);
            // gating quals: those that do not depend on the input's rows
            let once = |c: &BExpr| s.index_scans && !matches!(c, BExpr::Const(_)) && !crate::analyze::reads_row(c) && !has_volatile(c);
            let (gate, rest): (Vec<&BExpr>, Vec<&BExpr>) = conjuncts(&qual).into_iter().partition(|c| once(c));
            let and_all = |v: Vec<&BExpr>| v.into_iter().cloned().reduce(|a, b| BExpr::And(Box::new(a), Box::new(b)));
            match (and_all(gate), and_all(rest)) {
                (None, _) => Plan::Filter { input, qual },
                (Some(g), None) => return Plan::OneTimeFilter { input, qual: g },
                (Some(g), Some(q)) => {
                    let p = optimize(Plan::Filter { input, qual: q }, cat, s);
                    return Plan::OneTimeFilter { input: Box::new(p), qual: g };
                }
            }
        }
        Plan::OneTimeFilter { input, qual } => Plan::OneTimeFilter { input: bx(*input, cat, s), qual: expr(qual, cat, s) },
        Plan::Agg { input, group_keys, aggs } => Plan::Agg {
            input: bx(*input, cat, s),
            group_keys: group_keys.into_iter().map(|e| expr(e, cat, s)).collect(),
            aggs: aggs
                .into_iter()
                .map(|mut a| {
                    a.args = a.args.into_iter().map(|e| expr(e, cat, s)).collect();
                    a.filter = a.filter.map(|e| expr(e, cat, s));
                    a.order = a.order.into_iter().map(|k| SortKey { expr: expr(k.expr, cat, s), ..k }).collect();
                    a
                })
                .collect(),
        },
        Plan::Project { input, exprs } => {
            Plan::Project { input: bx(*input, cat, s), exprs: exprs.into_iter().map(|e| expr(e, cat, s)).collect() }
        }
        Plan::WindowAgg { input, windows, funcs } => Plan::WindowAgg { input: bx(*input, cat, s), windows, funcs },
        Plan::Unique { input, width } => Plan::Unique { input: bx(*input, cat, s), width },
        Plan::DistinctOn { input, keys } => Plan::DistinctOn { input: bx(*input, cat, s), keys },
        Plan::Sort { input, keys } => Plan::Sort {
            input: bx(*input, cat, s),
            keys: keys.into_iter().map(|k| SortKey { expr: expr(k.expr, cat, s), ..k }).collect(),
        },
        Plan::Limit { input, limit, offset } => Plan::Limit { input: bx(*input, cat, s), limit, offset },
        Plan::SetOp { op, all, left, right } => Plan::SetOp { op, all, left: bx(*left, cat, s), right: bx(*right, cat, s) },
        Plan::Trim { input, width } => Plan::Trim { input: bx(*input, cat, s), width },
        Plan::RecursiveUnion { id, all, nonrec, rec } => Plan::RecursiveUnion { id, all, nonrec: bx(*nonrec, cat, s), rec: bx(*rec, cat, s) },
        Plan::ValuesScan { rows } => Plan::ValuesScan { rows: rows.into_iter().map(|r| r.into_iter().map(|e| expr(e, cat, s)).collect()).collect() },
        other => other,
    };
    if !s.index_scans {
        return p;
    }
    match p {
        // WHERE over an inner join: evaluate it as part of the join
        Plan::Filter { input, qual } if matches!(&*input, Plan::NestLoop { join: JoinType::Inner, .. }) => {
            let Plan::NestLoop { join, left, right, qual: jq, left_width, right_width } = *input else { unreachable!() };
            let qual = match jq {
                Some(j) => BExpr::And(Box::new(j), Box::new(qual)),
                None => qual,
            };
            let p = push_down(Plan::NestLoop { join, left, right, qual: Some(qual), left_width, right_width }, cat, s);
            index_join(p, cat)
        }
        Plan::Filter { input, qual } => {
            if let Plan::SeqScan { table } = &*input {
                if let Some(t) = cat.tables.get(table) {
                    if let Some(ch) = best_index(t, &qual, 0) {
                        return Plan::Filter { input: Box::new(Plan::IndexScan { table: table.clone(), index: ch.index, ranges: ch.ranges }), qual };
                    }
                }
            }
            Plan::Filter { input, qual }
        }
        p @ Plan::NestLoop { .. } => index_join(push_down(p, cat, s), cat),
        other => other,
    }
}

/// Optimize the plans of subqueries inside an expression.
pub fn expr(e: BExpr, cat: &Catalog, s: &Settings) -> BExpr {
    let r = |x: Box<BExpr>| Box::new(expr(*x, cat, s));
    match e {
        BExpr::SubLink { kind, plan, test, negated } => {
            let q = optimize_query(std::sync::Arc::unwrap_or_clone(plan), cat, s);
            if kind == SubLinkKind::Exists
                && s.index_scans
                && let Some((q, keys)) = hashed_exists(&q)
            {
                let info = RowInfo { desc: Default::default(), nullable: false };
                return BExpr::SubLink { kind: SubLinkKind::HashExists, plan: q.into(), test: Some(Box::new(BExpr::Row(keys, info))), negated };
            }
            BExpr::SubLink { kind, plan: q.into(), test: test.map(r), negated }
        }
        BExpr::Arith { op, ty, left, right } => BExpr::Arith { op, ty, left: r(left), right: r(right) },
        BExpr::Neg { ty, expr: x } => BExpr::Neg { ty, expr: r(x) },
        BExpr::Cmp { op, left, right } => BExpr::Cmp { op, left: r(left), right: r(right) },
        BExpr::Concat(a, b) => BExpr::Concat(r(a), r(b)),
        BExpr::And(a, b) => BExpr::And(r(a), r(b)),
        BExpr::Or(a, b) => BExpr::Or(r(a), r(b)),
        BExpr::Not(a) => BExpr::Not(r(a)),
        BExpr::IsNull { expr: x, negated } => BExpr::IsNull { expr: r(x), negated },
        BExpr::IsBool { expr: x, value, negated } => BExpr::IsBool { expr: r(x), value, negated },
        BExpr::IsDistinct { left, right, negated } => BExpr::IsDistinct { left: r(left), right: r(right), negated },
        BExpr::InList { expr: x, list, negated } => {
            BExpr::InList { expr: r(x), list: list.into_iter().map(|y| expr(y, cat, s)).collect(), negated }
        }
        BExpr::Like { expr: x, pattern, case_insensitive, negated } => {
            BExpr::Like { expr: r(x), pattern: r(pattern), case_insensitive, negated }
        }
        BExpr::Case { whens, else_expr } => BExpr::Case {
            whens: whens.into_iter().map(|(a, b)| (expr(a, cat, s), expr(b, cat, s))).collect(),
            else_expr: else_expr.map(r),
        },
        BExpr::Cast { expr: x, from, to, explicit } => BExpr::Cast { expr: r(x), from, to, explicit },
        BExpr::Func { func, args, ty } => BExpr::Func { func, args: args.into_iter().map(|y| expr(y, cat, s)).collect(), ty },
        BExpr::Cat { func, args, ty } => BExpr::Cat { func, args: args.into_iter().map(|y| expr(y, cat, s)).collect(), ty },
        BExpr::SrfCall { func, args } => BExpr::SrfCall { func, args: args.into_iter().map(|y| expr(y, cat, s)).collect() },
        BExpr::ArrayCons { items, elem } => BExpr::ArrayCons { items: items.into_iter().map(|y| expr(y, cat, s)).collect(), elem },
        BExpr::Row(items, info) => BExpr::Row(items.into_iter().map(|y| expr(y, cat, s)).collect(), info),
        BExpr::JsonConv { conv, args, ty } => BExpr::JsonConv { conv, args: args.into_iter().map(|y| expr(y, cat, s)).collect(), ty },
        BExpr::RowCompare { eqs, ops, or_equal } => BExpr::RowCompare {
            eqs: eqs.into_iter().map(|y| expr(y, cat, s)).collect(),
            ops: ops.into_iter().map(|y| expr(y, cat, s)).collect(),
            or_equal,
        },
        BExpr::Subscript { expr: x, index } => BExpr::Subscript { expr: r(x), index: r(index) },
        BExpr::ScalarArrayOp { op, left, right, all } => BExpr::ScalarArrayOp { op, left: r(left), right: r(right), all },
        BExpr::Regex { expr: x, pattern, case_insensitive, negated } => BExpr::Regex { expr: r(x), pattern: r(pattern), case_insensitive, negated },
        other => other,
    }
}

/// convert_EXISTS_to_ANY(): EXISTS (SELECT ... FROM t WHERE t.a = outer.x
/// AND ...) whose only references to the outer query are such equalities
/// runs once, as a hash table of t.a. Returns the subquery producing the
/// keys and the outer expressions to look up. An index lookup per outer
/// row, if the subquery already has one, is kept.
fn hashed_exists(q: &Query) -> Option<(Query, Vec<BExpr>)> {
    use crate::analyze::{expr_refs_outer, plan_refs_outer};
    let mut p = &q.plan;
    // the select list and the order do not matter to EXISTS
    loop {
        p = match p {
            Plan::Project { input, exprs } if !exprs.iter().any(|e| matches!(e, BExpr::SrfCall { .. })) => input,
            Plan::Trim { input, .. } | Plan::Sort { input, .. } => input,
            _ => break,
        }
    }
    let Plan::Filter { input, qual } = p else { return None };
    if plan_refs_outer(input, 0) || has_volatile(qual) {
        return None;
    }
    let (mut inner, mut outer, mut rest) = (Vec::new(), Vec::new(), Vec::new());
    for c in conjuncts(qual) {
        if !expr_refs_outer(c, 0) {
            rest.push(c.clone());
            continue;
        }
        let BExpr::Cmp { op: CmpOp::Eq, left, right } = c else { return None };
        let is_inner = |e: &BExpr| !expr_refs_outer(e, 0) && e.columns_used().is_some_and(|c| !c.is_empty());
        let is_outer = |e: &BExpr| e.columns_used().is_some_and(|c| c.is_empty()) && !has_sublink(e);
        let (i, o) = if is_inner(left) && is_outer(right) {
            (left, right)
        } else if is_inner(right) && is_outer(left) {
            (right, left)
        } else {
            return None;
        };
        inner.push((**i).clone());
        outer.push(o.transform(&mut |e| match e {
            BExpr::OuterColumn { levels_up: 1, index } => Some(BExpr::Column(*index)),
            BExpr::OuterColumn { levels_up, index } => Some(BExpr::OuterColumn { levels_up: levels_up - 1, index: *index }),
            _ => None,
        }));
    }
    if inner.is_empty() {
        return None;
    }
    let input = match rest.into_iter().reduce(|a, b| BExpr::And(Box::new(a), Box::new(b))) {
        Some(qual) => Box::new(Plan::Filter { input: input.clone(), qual }),
        None => input.clone(),
    };
    Some((Query { plan: Plan::Project { input, exprs: inner }, columns: vec![] }, outer))
}

fn has_sublink(e: &BExpr) -> bool {
    let mut found = false;
    e.transform(&mut |x| {
        found |= matches!(x, BExpr::SubLink { .. });
        None
    });
    found
}

fn has_volatile(e: &BExpr) -> bool {
    let mut found = false;
    e.transform(&mut |x| {
        found |= matches!(x, BExpr::Func { func, .. } if volatile(*func)) || matches!(x, BExpr::Cat { .. });
        None
    });
    found
}

/// Push conjuncts of an inner join's qual that read only one side down to
/// that side (as a Filter, which is optimized again there). Joins of
/// catalog relations depend on this: psql's queries list several relations
/// in FROM and put every condition in WHERE.
fn push_down(p: Plan, cat: &Catalog, s: &Settings) -> Plan {
    let Plan::NestLoop { join: JoinType::Inner, left, right, qual: Some(qual), left_width, right_width } = p else { return p };
    let mut keep = Vec::new();
    let (mut lq, mut rq) = (Vec::new(), Vec::new());
    for c in conjuncts(&qual) {
        match c.columns_used() {
            Some(cols) if !cols.is_empty() && cols.iter().all(|&i| i < left_width) => lq.push(c.clone()),
            Some(cols) if !cols.is_empty() && cols.iter().all(|&i| i >= left_width) => rq.push(c.map_columns(&|i| i - left_width)),
            _ => keep.push(c.clone()),
        }
    }
    if lq.is_empty() && rq.is_empty() {
        return Plan::NestLoop { join: JoinType::Inner, left, right, qual: Some(qual), left_width, right_width };
    }
    let and_all = |v: Vec<BExpr>| v.into_iter().reduce(|a, b| BExpr::And(Box::new(a), Box::new(b)));
    let left = match and_all(lq) {
        Some(q) => Box::new(optimize(Plan::Filter { input: left, qual: q }, cat, s)),
        None => left,
    };
    let right = match and_all(rq) {
        Some(q) => Box::new(optimize(Plan::Filter { input: right, qual: q }, cat, s)),
        None => right,
    };
    Plan::NestLoop { join: JoinType::Inner, left, right, qual: and_all(keep), left_width, right_width }
}

fn volatile(f: ScalarFunc) -> bool {
    matches!(f, ScalarFunc::Random(_) | ScalarFunc::Dt(crate::datetime_ops::DtOp::ClockTimestamp))
}

pub fn pk_name(t: &Table) -> String {
    t.unique.iter().find(|u| u.primary).map(|u| u.name.clone()).unwrap_or_default()
}

fn conjuncts(e: &BExpr) -> Vec<&BExpr> {
    match e {
        BExpr::And(a, b) => {
            let mut v = conjuncts(a);
            v.extend(conjuncts(b));
            v
        }
        other => vec![other],
    }
}

fn disjuncts(e: &BExpr) -> Vec<&BExpr> {
    match e {
        BExpr::Or(a, b) => {
            let mut v = disjuncts(a);
            v.extend(disjuncts(b));
            v
        }
        other => vec![other],
    }
}

/// Is the expression a constant for one execution (no current-row column,
/// no subquery)?
fn is_const(e: &BExpr) -> bool {
    match e {
        BExpr::Const(_) | BExpr::Param(_) | BExpr::OuterColumn { .. } => true,
        BExpr::Column(_) | BExpr::SubLink { .. } => false,
        BExpr::Arith { left, right, .. } | BExpr::Concat(left, right) => is_const(left) && is_const(right),
        BExpr::Neg { expr, .. } | BExpr::Cast { expr, .. } => is_const(expr),
        BExpr::Func { func, args, .. } => !volatile(*func) && args.iter().all(is_const),
        BExpr::Case { whens, else_expr } => {
            whens.iter().all(|(a, b)| is_const(a) && is_const(b)) && else_expr.as_ref().is_none_or(|x| is_const(x))
        }
        _ => false,
    }
}

/// A column reference usable as an index key: the column itself, or a cast
/// that preserves btree ordering (integer widening, varchar -> text).
fn key_column(e: &BExpr) -> Option<usize> {
    match e {
        BExpr::Column(i) => Some(*i),
        BExpr::Cast { expr, from, to, .. } => {
            let ok = (from.is_integer() && to.is_integer())
                || (matches!(from, DataType::Text | DataType::Varchar(_)) && matches!(to, DataType::Text | DataType::Varchar(_)));
            if ok { key_column(expr) } else { None }
        }
        _ => None,
    }
}

/// (column, op, constant), with the operator flipped when the column is on the right.
fn column_condition(c: &BExpr) -> Option<(usize, CmpOp, &BExpr)> {
    let BExpr::Cmp { op, left, right } = c else { return None };
    if let Some(col) = key_column(left) {
        if is_const(right) {
            return Some((col, *op, right));
        }
    }
    if let Some(col) = key_column(right) {
        if is_const(left) {
            let flipped = match op {
                CmpOp::Lt => CmpOp::Gt,
                CmpOp::Le => CmpOp::Ge,
                CmpOp::Gt => CmpOp::Lt,
                CmpOp::Ge => CmpOp::Le,
                o => *o,
            };
            return Some((col, flipped, left));
        }
    }
    None
}

/// An index the planner chose, with the key ranges to visit.
#[derive(Debug, Clone)]
pub struct IndexChoice {
    pub index: String,
    pub ranges: Vec<KeyRangeExpr>,
}

/// Indexes of a table as (name, key columns, unique); the primary key first.
fn candidate_indexes(t: &Table) -> Vec<(String, Vec<usize>, bool)> {
    let mut v = Vec::new();
    if let Some(pk) = t.pk_columns() {
        v.push((pk_name(t), pk.to_vec(), true));
    }
    for i in &t.indexes {
        v.push((i.name.clone(), i.columns.clone(), i.unique));
    }
    v
}

/// The best index for `qual` on table `t` (columns at `offset` in the row):
/// most leading equalities, then a range or IN list; a unique index fully
/// matched by equalities wins; the primary key wins ties (no extra lookup).
pub fn best_index(t: &Table, qual: &BExpr, offset: usize) -> Option<IndexChoice> {
    let conds = conjuncts(qual);
    let mut best: Option<((usize, usize, bool, bool), IndexChoice)> = None;
    for (pos, (name, cols, unique)) in candidate_indexes(t).into_iter().enumerate() {
        let Some((ranges, eq, bounded)) = ranges_for_columns(&cols, &conds, offset) else { continue };
        let full_unique = unique && eq == cols.len();
        let score = (full_unique as usize, eq, bounded, pos == 0 && t.pk_columns().is_some());
        if best.as_ref().is_none_or(|(b, _)| score > *b) {
            best = Some((score, IndexChoice { index: name, ranges }));
        }
    }
    best.map(|(_, c)| c)
}

/// Kept for callers that only care about the primary key.
pub fn index_ranges(t: &Table, qual: &BExpr, offset: usize) -> Option<Vec<KeyRangeExpr>> {
    let pk = t.pk_columns()?;
    ranges_for_columns(pk, &conjuncts(qual), offset).map(|(r, _, _)| r)
}

/// Ranges on an index over `cols`: (ranges, leading equalities, has range/IN).
fn ranges_for_columns(cols: &[usize], conds: &[&BExpr], offset: usize) -> Option<(Vec<KeyRangeExpr>, usize, bool)> {
    let at = |k: usize| offset + cols[k];
    let mut prefix = Vec::new();
    for k in 0..cols.len() {
        let eq = conds.iter().find_map(|c| match column_condition(c) {
            Some((col, CmpOp::Eq, v)) if col == at(k) => Some(v.clone()),
            _ => None,
        });
        match eq {
            Some(v) => prefix.push(v),
            None => break,
        }
    }
    let eqs = prefix.len();
    if eqs < cols.len() {
        let next = at(eqs);
        // IN (constants) on the next key column: one range per value
        if let Some(list) = conds.iter().find_map(|c| match c {
            BExpr::InList { expr, list, negated: false } if key_column(expr) == Some(next) && list.iter().all(is_const) => Some(list),
            _ => None,
        }) {
            if list.len() <= 1000 {
                let ranges = list
                    .iter()
                    .map(|v| {
                        let mut p = prefix.clone();
                        p.push(v.clone());
                        KeyRangeExpr { prefix: p, lower: None, upper: None }
                    })
                    .collect();
                return Some((ranges, eqs, true));
            }
        }
        let mut lower = None;
        let mut upper = None;
        for c in conds {
            if let Some((col, op, v)) = column_condition(c) {
                if col != next {
                    continue;
                }
                match op {
                    CmpOp::Gt if lower.is_none() => lower = Some((v.clone(), false)),
                    CmpOp::Ge if lower.is_none() => lower = Some((v.clone(), true)),
                    CmpOp::Lt if upper.is_none() => upper = Some((v.clone(), false)),
                    CmpOp::Le if upper.is_none() => upper = Some((v.clone(), true)),
                    _ => {}
                }
            }
        }
        let bounded = lower.is_some() || upper.is_some();
        if eqs == 0 && !bounded {
            return None;
        }
        return Some((vec![KeyRangeExpr { prefix, lower, upper }], eqs, bounded));
    }
    Some((vec![KeyRangeExpr { prefix, lower: None, upper: None }], eqs, false))
}

/// NestLoop(left, SeqScan t) joined on equality with the leading columns
/// of one of t's indexes → per-row index lookups. The primary key fully
/// matched is best; otherwise the index with the most matched columns.
fn index_join(p: Plan, cat: &Catalog) -> Plan {
    let Plan::NestLoop { join, left, right, qual, left_width, right_width } = p else { return p };
    let usable = matches!(join, JoinType::Inner | JoinType::Left);
    if let (true, Plan::SeqScan { table }, Some(q)) = (usable, &*right, &qual) {
        if let Some(t) = cat.tables.get(table) {
            let conds = conjuncts(q);
            let mut best: Option<((bool, usize, bool), String, Vec<BExpr>)> = None;
            for (pos, (name, cols, unique)) in candidate_indexes(t).into_iter().enumerate() {
                let mut keys = Vec::new();
                for &c in &cols {
                    let target = left_width + c;
                    let found = conds.iter().find_map(|cond| {
                        let BExpr::Cmp { op: CmpOp::Eq, left: a, right: b } = cond else { return None };
                        let outer_side = |x: &BExpr| refs_only_left(x, left_width);
                        if key_column(b) == Some(target) && outer_side(a) {
                            Some((**a).clone())
                        } else if key_column(a) == Some(target) && outer_side(b) {
                            Some((**b).clone())
                        } else {
                            None
                        }
                    });
                    match found {
                        Some(k) => keys.push(k),
                        None => break,
                    }
                }
                if keys.is_empty() {
                    continue;
                }
                let score = (unique && keys.len() == cols.len(), keys.len(), pos == 0 && t.pk_columns().is_some());
                if best.as_ref().is_none_or(|(b, _, _)| score > *b) {
                    best = Some((score, name, keys));
                }
            }
            if let Some((_, index, keys)) = best {
                return Plan::IndexNestLoop { join, left, table: table.clone(), index, keys: vec![keys], qual, left_width, right_width };
            }
            // a = outer.x OR a = outer.y OR ...: a lookup for each
            for (index, cols, _) in candidate_indexes(t) {
                let target = left_width + cols[0];
                let keys = conds.iter().find_map(|c| {
                    let arms = disjuncts(c);
                    if arms.len() < 2 {
                        return None;
                    }
                    arms.into_iter()
                        .map(|arm| {
                            conjuncts(arm).into_iter().find_map(|c| {
                                let BExpr::Cmp { op: CmpOp::Eq, left: a, right: b } = c else { return None };
                                if key_column(b) == Some(target) && refs_only_left(a, left_width) {
                                    Some(vec![(**a).clone()])
                                } else if key_column(a) == Some(target) && refs_only_left(b, left_width) {
                                    Some(vec![(**b).clone()])
                                } else {
                                    None
                                }
                            })
                        })
                        .collect::<Option<Vec<_>>>()
                });
                if let Some(keys) = keys {
                    return Plan::IndexNestLoop { join, left, table: table.clone(), index, keys, qual, left_width, right_width };
                }
            }
        }
    }
    Plan::NestLoop { join, left, right, qual, left_width, right_width }
}

/// Does the expression use only columns of the left input (and constants)?
fn refs_only_left(e: &BExpr, left_width: usize) -> bool {
    match e {
        BExpr::Column(i) => *i < left_width,
        BExpr::Const(_) | BExpr::Param(_) | BExpr::OuterColumn { .. } => true,
        BExpr::SubLink { .. } => false,
        BExpr::Cast { expr, .. } | BExpr::Neg { expr, .. } => refs_only_left(expr, left_width),
        BExpr::Arith { left, right, .. } | BExpr::Concat(left, right) => refs_only_left(left, left_width) && refs_only_left(right, left_width),
        BExpr::Func { func, args, .. } => !volatile(*func) && args.iter().all(|a| refs_only_left(a, left_width)),
        _ => false,
    }
}

// ----------------------------------------------------------------------
// EXPLAIN (node structure only; no costs yet)
// ----------------------------------------------------------------------

pub fn explain(p: &Plan) -> Vec<String> {
    let mut out = Vec::new();
    walk(p, 0, &mut out);
    out
}

fn line(out: &mut Vec<String>, depth: usize, s: String) {
    if depth == 0 {
        out.push(s);
    } else {
        out.push(format!("{}->  {s}", " ".repeat(depth * 6 - 4)));
    }
}

fn detail(out: &mut Vec<String>, depth: usize, s: &str) {
    let pad = if depth == 0 { 2 } else { depth * 6 + 2 };
    out.push(format!("{}{s}", " ".repeat(pad)));
}

fn walk(p: &Plan, d: usize, out: &mut Vec<String>) {
    match p {
        Plan::Result => line(out, d, "Result".into()),
        Plan::Values { .. } | Plan::ValuesScan { .. } => line(out, d, "Values Scan".into()),
        Plan::WorkTableScan { .. } => line(out, d, "WorkTable Scan".into()),
        Plan::RecursiveUnion { nonrec, rec, .. } => {
            line(out, d, "Recursive Union".into());
            walk(nonrec, d + 1, out);
            walk(rec, d + 1, out);
        }
        Plan::FunctionScan { func, .. } => line(out, d, format!("Function Scan on {}", func.name())),
        Plan::LateralFunction { left, func, .. } => {
            line(out, d, "Nested Loop".into());
            walk(left, d + 1, out);
            line(out, d + 1, format!("Function Scan on {}", func.name()));
        }
        Plan::SeqScan { table } => line(out, d, format!("Seq Scan on {table}")),
        Plan::IndexScan { table, index, ranges } => {
            line(out, d, format!("Index Scan using {index} on {table}"));
            let kinds: Vec<&str> = ranges
                .iter()
                .map(|r| if r.lower.is_some() || r.upper.is_some() { "range" } else { "equality" })
                .collect();
            let what = if ranges.len() > 1 { format!("{} key lookups", ranges.len()) } else { format!("key {}", kinds[0]) };
            detail(out, d, &format!("Index Cond: {what}"));
        }
        Plan::Filter { input, .. } => {
            // PostgreSQL shows a filter as part of the node below it
            walk(input, d, out);
            detail(out, d, "Filter: (qual)");
        }
        Plan::OneTimeFilter { input, .. } => {
            line(out, d, "Result".into());
            detail(out, d, "One-Time Filter: (qual)");
            walk(input, d + 1, out);
        }
        Plan::Project { input, .. } | Plan::Trim { input, .. } => walk(input, d, out),
        Plan::SubqueryScan { query } => {
            line(out, d, "Subquery Scan".into());
            walk(&query.plan, d + 1, out);
        }
        Plan::NestLoop { join, left, right, .. } => {
            line(out, d, format!("Nested Loop{}", join_suffix(*join)));
            walk(left, d + 1, out);
            walk(right, d + 1, out);
        }
        Plan::IndexNestLoop { join, left, table, index, .. } => {
            line(out, d, format!("Nested Loop{}", join_suffix(*join)));
            walk(left, d + 1, out);
            line(out, d + 1, format!("Index Scan using {index} on {table}"));
            detail(out, d + 1, "Index Cond: key = outer row");
        }
        Plan::Agg { input, group_keys, .. } => {
            line(out, d, if group_keys.is_empty() { "Aggregate".into() } else { "GroupAggregate".into() });
            walk(input, d + 1, out);
        }
        Plan::Unique { input, .. } | Plan::DistinctOn { input, .. } => {
            line(out, d, "Unique".into());
            walk(input, d + 1, out);
        }
        Plan::Sort { input, .. } => {
            line(out, d, "Sort".into());
            walk(input, d + 1, out);
        }
        Plan::WindowAgg { input, .. } => {
            line(out, d, "WindowAgg".into());
            walk(input, d + 1, out);
        }
        Plan::Limit { input, .. } => {
            line(out, d, "Limit".into());
            walk(input, d + 1, out);
        }
        Plan::SetOp { op, left, right, .. } => {
            line(out, d, match op {
                crate::ast::SetOp::Union => "Append".into(),
                crate::ast::SetOp::Intersect => "SetOp Intersect".into(),
                crate::ast::SetOp::Except => "SetOp Except".into(),
            });
            walk(left, d + 1, out);
            walk(right, d + 1, out);
        }
    }
}

fn join_suffix(j: JoinType) -> &'static str {
    match j {
        JoinType::Inner => "",
        JoinType::Left => " Left Join",
        JoinType::Right => " Right Join",
        JoinType::Full => " Full Join",
    }
}
