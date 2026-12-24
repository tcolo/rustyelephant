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
use crate::types::{DataType, Datum};

#[derive(Debug, Clone)]
pub struct Settings {
    /// enable_indexscan
    pub index_scans: bool,
    /// rustyelephant.diamond_join
    pub diamond_join: crate::diamond::Mode,
    /// a table of the query has conditions of row-level security
    pub secured: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Settings { index_scans: true, diamond_join: Default::default(), secured: false }
    }
}

pub fn optimize_query(q: Query, cat: &Catalog, s: &Settings) -> Query {
    SHARED.with(|m| m.borrow_mut().depth += 1);
    let s = &Settings { secured: has_secured(&q.plan), ..*s };
    let mut q = Query { plan: optimize(q.plan, cat, s), columns: q.columns };
    crate::diamond::choose(&mut q.plan, s.diamond_join);
    SHARED.with(|m| {
        let mut m = m.borrow_mut();
        m.depth -= 1;
        if m.depth == 0 {
            m.done.clear();
        }
    });
    q
}

/// Are there conditions of row-level security in this query (not in those
/// inside it)?
fn has_secured(p: &Plan) -> bool {
    match p {
        Plan::Filter { input, qual } => conjuncts(qual).iter().any(|c| matches!(c, BExpr::Secure { .. })) || has_secured(input),
        Plan::NestLoop { left, right, .. } | Plan::Lateral { left, right, .. } => has_secured(left) || has_secured(right),
        Plan::LateralFunction { left, .. } => has_secured(left),
        Plan::Agg { input, .. }
        | Plan::DiamondJoin { tree: input, .. }
        | Plan::OneTimeFilter { input, .. }
        | Plan::Project { input, .. }
        | Plan::WindowAgg { input, .. }
        | Plan::Unique { input, .. }
        | Plan::DistinctOn { input, .. }
        | Plan::Sort { input, .. }
        | Plan::Limit { input, .. }
        | Plan::LockRows { input, .. }
        | Plan::Trim { input, .. } => has_secured(input),
        _ => false,
    }
}

/// The subqueries optimized so far, by the address of what they were. Each
/// partition gets the conditions of the query: their subqueries stay the
/// same ones, and so run once.
#[derive(Default)]
struct Shared {
    depth: usize,
    done: std::collections::HashMap<usize, (std::sync::Arc<Query>, std::sync::Arc<Query>)>,
}

thread_local! {
    static SHARED: std::cell::RefCell<Shared> = Default::default();
}

fn bx(p: Plan, cat: &Catalog, s: &Settings) -> Box<Plan> {
    Box::new(optimize(p, cat, s))
}

pub fn optimize(p: Plan, cat: &Catalog, s: &Settings) -> Plan {
    let p = if s.index_scans { move_quals(p) } else { p };
    // (planned already: conditions from above may change how it is joined)
    let p = if let Plan::DiamondJoin { tree, .. } = p { *tree } else { p };
    let p = if s.index_scans { pull_up(p) } else { p };
    // children (and subqueries inside expressions) first
    let p = match p {
        Plan::SubqueryScan { query, rel } => Plan::SubqueryScan { query: Box::new(optimize_query(*query, cat, s)), rel },
        Plan::Lateral { join, left, right, qual, base, left_width, right_width } => Plan::Lateral {
            join,
            left: bx(*left, cat, s),
            right: bx(*right, cat, s),
            qual: qual.map(|q| expr(q, cat, s)),
            base,
            left_width,
            right_width,
        },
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
            let qual = expr(if s.index_scans { simplify_qual(qual) } else { qual }, cat, s);
            let qual = if s.index_scans { null_tests(qual, &input, cat) } else { qual };
            // gating quals: those that do not depend on the input's rows
            let once = |c: &BExpr| s.index_scans && !matches!(c, BExpr::Const(_)) && !crate::analyze::reads_row(c) && !has_volatile(c);
            // a condition that is never true: no rows, whatever the others say
            if s.index_scans && conjuncts(&qual).iter().any(|c| matches!(c.bare(), BExpr::Const(Datum::Null | Datum::Bool(false)))) {
                return Plan::OneTimeFilter { input, qual: BExpr::Const(Datum::Bool(false)) };
            }
            let (gate, rest): (Vec<&BExpr>, Vec<&BExpr>) = conjuncts(&qual).into_iter().filter(|c| **c != BExpr::Const(Datum::Bool(true))).partition(|c| once(c));
            if gate.is_empty() && rest.is_empty() {
                return *input;
            }
            let dropped = gate.len() + rest.len() < conjuncts(&qual).len();
            let all = |v: Vec<&BExpr>| and_all(v.into_iter().cloned().collect());
            match (all(gate), all(rest)) {
                (None, Some(q)) if dropped => Plan::Filter { input, qual: q },
                (None, _) => Plan::Filter { input, qual },
                (Some(g), None) => return Plan::OneTimeFilter { input, qual: g },
                (Some(g), Some(q)) => {
                    let p = optimize(Plan::Filter { input, qual: q }, cat, s);
                    return Plan::OneTimeFilter { input: Box::new(p), qual: g };
                }
            }
        }
        Plan::OneTimeFilter { input, qual } => Plan::OneTimeFilter { input: bx(*input, cat, s), qual: expr(qual, cat, s) },
        Plan::Agg { input, group_keys, sets, aggs } => Plan::Agg {
            sets,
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
        Plan::WindowAgg { input, mut windows, funcs } => {
            // optimize_window_clauses(): the ranking functions do not look
            // at the frame, so it can be the cheapest one
            for (i, w) in windows.iter_mut().enumerate() {
                let ranking = |k: &WinKind| matches!(k, WinKind::RowNumber | WinKind::Rank | WinKind::DenseRank | WinKind::PercentRank | WinKind::CumeDist | WinKind::Ntile);
                if funcs.iter().filter(|f| f.winref == i).all(|f| ranking(&f.kind)) {
                    w.frame = WindowFrame {
                        mode: crate::ast::FrameMode::Rows,
                        start: FrameBoundSpec::UnboundedPreceding,
                        end: FrameBoundSpec::CurrentRow,
                        exclude: crate::ast::FrameExclude::NoOthers,
                    };
                }
            }
            Plan::WindowAgg { input: bx(*input, cat, s), windows, funcs }
        }
        Plan::Unique { input, width } => Plan::Unique { input: bx(*input, cat, s), width },
        Plan::DistinctOn { input, keys } => Plan::DistinctOn { input: bx(*input, cat, s), keys },
        Plan::Sort { input, keys } => Plan::Sort {
            input: bx(*input, cat, s),
            keys: keys.into_iter().map(|k| SortKey { expr: expr(k.expr, cat, s), ..k }).collect(),
        },
        Plan::Limit { input, limit, offset } => Plan::Limit { input: bx(*input, cat, s), limit, offset },
        Plan::SetOp { op, all, left, right } => Plan::SetOp { op, all, left: bx(*left, cat, s), right: bx(*right, cat, s) },
        Plan::Trim { input, width } => Plan::Trim { input: bx(*input, cat, s), width },
        Plan::LockRows { input, marks, alone } => Plan::LockRows { input: bx(*input, cat, s), marks, alone },
        Plan::RecursiveUnion { id, all, nonrec, rec } => Plan::RecursiveUnion { id, all, nonrec: bx(*nonrec, cat, s), rec: bx(*rec, cat, s) },
        Plan::ValuesScan { rows } => Plan::ValuesScan { rows: rows.into_iter().map(|r| r.into_iter().map(|e| expr(e, cat, s)).collect()).collect() },
        Plan::Append(mut a) => {
            for p in &mut a.parts {
                p.plan = optimize(std::mem::replace(&mut p.plan, Plan::Result), cat, s);
            }
            Plan::Append(a)
        }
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
        // conditions on the left side of a lateral join go there
        Plan::Filter { input, qual } if matches!(&*input, Plan::Lateral { .. }) => {
            let Plan::Lateral { join, left, right, qual: on, base, left_width, right_width } = *input else { unreachable!() };
            let (down, stay): (Vec<BExpr>, Vec<BExpr>) = conjuncts(&qual).into_iter().cloned().partition(|c| !has_volatile(c) && c.columns_used().is_some_and(|v| !v.is_empty() && v.iter().all(|&i| i < left_width)));
            let left = if down.is_empty() { left } else { Box::new(optimize(filter(*left, down), cat, s)) };
            filter(Plan::Lateral { join, left, right, qual: on, base, left_width, right_width }, stay)
        }
        Plan::Filter { input, qual } => {
            if let Plan::Append(a) = *input {
                return filter_append(*a, qual, cat, s);
            }
            let qual = order_quals(qual, !matches!(*input, Plan::Agg { .. }), s.secured);
            if let Plan::SeqScan { table, rel } = &*input {
                if let Some(t) = cat.scanned(table) {
                    if let Some(ch) = best_index(cat, t, &qual, 0) {
                        return Plan::Filter { input: Box::new(Plan::IndexScan { table: table.clone(), index: ch.index, ranges: ch.ranges, rel: rel.clone() }), qual };
                    }
                }
            }
            Plan::Filter { input, qual }
        }
        // (one without a partition reads nothing)
        Plan::Append(a) if a.parts.is_empty() => Plan::OneTimeFilter { input: Box::new(Plan::Append(a)), qual: BExpr::Const(Datum::Bool(false)) },
        p @ Plan::NestLoop { .. } => index_join(push_down(p, cat, s), cat),
        other => other,
    }
}

/// Conditions on the rows of an Append: they go to its parts, and leave
/// some of the partitions out. What cannot go there comes back
fn filter_append(a: Append, qual: BExpr, cat: &Catalog, s: &Settings) -> Plan {
    let width = a.rel.cols.len();
    let own = |c: &BExpr| match c.columns_used() {
        Some(v) => v.iter().all(|&i| i <= width),
        // a subquery that reads the row
        None => false,
    };
    let (down, stay): (Vec<BExpr>, Vec<BExpr>) = conjuncts(&qual).into_iter().cloned().partition(|c| !has_volatile(c) && own(c));
    let mut a = a;
    // (before the parts get them, so that their subqueries are the same)
    let down: Vec<BExpr> = down.into_iter().map(|c| expr(c, cat, s)).collect();
    if !down.is_empty() {
        for step in &mut a.steps {
            let there = |i: usize| step.map.as_ref().map_or(i, |m| m[i]);
            // (not those about tableoid)
            step.quals.extend(down.iter().filter(|c| c.columns_used().is_some_and(|v| v.iter().all(|&i| i < width))).map(|c| c.map_columns(&there)));
        }
        let known = |e: &BExpr| match constant(e) {
            BExpr::Const(d) => Some(d),
            _ => None,
        };
        let gone = prune_now(&a, &known);
        a.parts.retain(|p| !gone.contains(&p.oid));
        // what is left to find out when it runs
        for step in &mut a.steps {
            step.quals.retain(|q| !matches!(q, BExpr::Const(_)) && later(q));
        }
        a.parts = a
            .parts
            .into_iter()
            .map(|p| {
                let quals: Vec<BExpr> = down
                    .iter()
                    .map(|c| {
                        c.transform(&mut |e| match e {
                            BExpr::Column(i) if *i == width => Some(BExpr::Const(Datum::Oid(p.oid))),
                            BExpr::Column(i) => Some(BExpr::Column(p.map.as_ref().map_or(*i, |m| m[*i]))),
                            _ => None,
                        })
                    })
                    .collect();
                AppendPart { plan: optimize(filter(p.plan, quals), cat, s), ..p }
            })
            // relation_excluded_by_constraints()
            .filter(|p| !matches!(&p.plan, Plan::OneTimeFilter { qual: BExpr::Const(Datum::Bool(false)), .. }))
            .collect();
    }
    if a.parts.is_empty() {
        return Plan::OneTimeFilter { input: Box::new(Plan::Append(Box::new(a))), qual: BExpr::Const(Datum::Bool(false)) };
    }
    filter(Plan::Append(Box::new(a)), stay)
}

/// eval_const_expressions(), as far as pruning needs it: a cast of a
/// constant
pub(crate) fn constant(e: &BExpr) -> BExpr {
    // casts whose result does not depend on settings
    fn plain(t: &DataType) -> bool {
        match t {
            DataType::Array(e) => plain(e),
            DataType::Text | DataType::Varchar(_) | DataType::Char(_) | DataType::Numeric(_) | DataType::Bool => true,
            t => t.is_integer(),
        }
    }
    if let BExpr::Cast { expr, from, to, explicit } = e
        && let BExpr::Const(d) = constant(expr)
        && plain(from)
        && plain(to)
        && let Ok(d) = crate::types::cast_datum(d, from, to, *explicit)
    {
        return BExpr::Const(d);
    }
    e.clone()
}

/// The Append nodes of a plan, but not those of the subqueries in its
/// expressions
fn appends(p: &mut Plan, f: &mut dyn FnMut(&mut Plan)) {
    match p {
        Plan::Append(a) => {
            a.parts.iter_mut().for_each(|x| appends(&mut x.plan, f));
            f(p);
        }
        Plan::SubqueryScan { query, .. } => appends(&mut query.plan, f),
        Plan::NestLoop { left, right, .. } | Plan::Lateral { left, right, .. } | Plan::SetOp { left, right, .. } => {
            appends(left, f);
            appends(right, f);
        }
        Plan::RecursiveUnion { nonrec, rec, .. } => {
            appends(nonrec, f);
            appends(rec, f);
        }
        Plan::IndexNestLoop { left, .. } | Plan::LateralFunction { left, .. } => appends(left, f),
        Plan::Filter { input, .. }
        | Plan::DiamondJoin { tree: input, .. }
        | Plan::OneTimeFilter { input, .. }
        | Plan::Agg { input, .. }
        | Plan::Project { input, .. }
        | Plan::WindowAgg { input, .. }
        | Plan::Unique { input, .. }
        | Plan::DistinctOn { input, .. }
        | Plan::Sort { input, .. }
        | Plan::Limit { input, .. }
        | Plan::LockRows { input, .. }
        | Plan::Trim { input, .. } => appends(input, f),
        _ => {}
    }
}

/// What the executor's start does to a plan that EXPLAIN shows
/// (ExecInitPartitionExecPruning()): partitions that the values of
/// parameters and stable functions leave out are not there
pub fn prune_at_start(p: &mut Plan, value: &dyn Fn(&BExpr) -> Option<Datum>) {
    let only = |e: &BExpr, ok: &dyn Fn(&BExpr) -> bool| {
        let mut all = true;
        e.transform(&mut |x| {
            all &= ok(x);
            None
        });
        all
    };
    appends(p, &mut |p| {
        let Plan::Append(a) = p else { return };
        // a plan made for the parameters knows them when it is made
        let gone = prune_now(a, &|e| if only(e, &|x| matches!(x, BExpr::Param(_) | BExpr::Const(_) | BExpr::Cast { .. } | BExpr::ArrayCons { .. })) { value(e) } else { None });
        a.parts.retain(|x| !gone.contains(&x.oid));
        if a.parts.is_empty() {
            *p = Plan::OneTimeFilter { input: Box::new(p.clone()), qual: BExpr::Const(Datum::Bool(false)) };
            return;
        }
        let gone = prune_now(a, &|e| if only(e, &|x| !matches!(x, BExpr::SubLink { .. } | BExpr::OuterColumn { .. })) { value(e) } else { None });
        let before = a.parts.len();
        a.parts.retain(|x| !gone.contains(&x.oid));
        a.removed = before - a.parts.len();
    });
}

/// Does it have a part that is only known when the query runs?
fn later(e: &BExpr) -> bool {
    let mut found = false;
    e.transform(&mut |x| {
        found |= !matches!(x, BExpr::Column(_) | BExpr::Const(_)) && is_const(x);
        None
    });
    found
}

/// The parts of an Append that no row can come from, given what is known
/// of its conditions
pub fn prune_now(a: &Append, value: &dyn Fn(&BExpr) -> Option<Datum>) -> Vec<u32> {
    let mut gone = Vec::new();
    let known = |e: &BExpr| match e {
        BExpr::Const(d) => Some(d.clone()),
        e if is_const(e) => value(e),
        BExpr::ArrayCons { items, .. } if items.iter().all(is_const) => value(e),
        _ => None,
    };
    for step in a.steps.iter().filter(|s| !s.quals.is_empty()) {
        let set = step.desc.prune(&step.quals.iter().collect::<Vec<_>>(), &known);
        for (stays, below) in set.iter().zip(&step.below) {
            if !stays {
                gone.extend(below);
            }
        }
    }
    gone
}

/// Optimize the plans of subqueries inside an expression.
pub fn expr(e: BExpr, cat: &Catalog, s: &Settings) -> BExpr {
    let r = |x: Box<BExpr>| Box::new(expr(*x, cat, s));
    match e {
        BExpr::SubLink { kind, plan, test, negated } => {
            let key = std::sync::Arc::as_ptr(&plan) as usize;
            let known = SHARED.with(|m| m.borrow().done.get(&key).map(|x| x.1.clone()));
            let q = match known {
                Some(q) => q,
                None => {
                    let q = std::sync::Arc::new(optimize_query((*plan).clone(), cat, s));
                    SHARED.with(|m| {
                        let done = &mut m.borrow_mut().done;
                        // what is optimized already stays as it is
                        done.insert(std::sync::Arc::as_ptr(&q) as usize, (q.clone(), q.clone()));
                        done.insert(key, (plan, q.clone()));
                    });
                    q
                }
            };
            if kind == SubLinkKind::Exists
                && s.index_scans
                && let Some((q, keys)) = hashed_exists(&q)
            {
                let info = RowInfo { desc: Default::default(), nullable: false, typ: 0 };
                return BExpr::SubLink { kind: SubLinkKind::HashExists, plan: q.into(), test: Some(Box::new(BExpr::Row(keys, info))), negated };
            }
            BExpr::SubLink { kind, plan: q, test: test.map(r), negated }
        }
        BExpr::Arith { op, ty, left, right } => BExpr::Arith { op, ty, left: r(left), right: r(right) },
        BExpr::Neg { ty, expr: x } => BExpr::Neg { ty, expr: r(x) },
        // simplify_boolean_equality()
        BExpr::Cmp { op: op @ (CmpOp::Eq | CmpOp::Ne), left, right } if matches!(*right, BExpr::Const(Datum::Bool(_))) => {
            let x = r(left);
            if *right == BExpr::Const(Datum::Bool(op == CmpOp::Eq)) { *x } else { BExpr::Not(x) }
        }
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
        // (each condition on its own)
        BExpr::Secure { level, expr: x } => secured(level, *r(x)),
        BExpr::Domain { expr: x, checks } => BExpr::Domain { expr: r(x), checks },
        BExpr::Cast { expr: x, from, to, explicit } => BExpr::Cast { expr: r(x), from, to, explicit },
        BExpr::Func { func, args, ty } => BExpr::Func { func, args: args.into_iter().map(|y| expr(y, cat, s)).collect(), ty },
        BExpr::Cat { func, args, ty } => BExpr::Cat { func, args: args.into_iter().map(|y| expr(y, cat, s)).collect(), ty },
        BExpr::UserFn { call, args } => BExpr::UserFn { call, args: args.into_iter().map(|y| expr(y, cat, s)).collect() },
        BExpr::SrfCall { func, args } => BExpr::SrfCall { func, args: args.into_iter().map(|y| expr(y, cat, s)).collect() },
        BExpr::ArrayCons { items, elem } => BExpr::ArrayCons { items: items.into_iter().map(|y| expr(y, cat, s)).collect(), elem },
        BExpr::Row(items, info) => BExpr::Row(items.into_iter().map(|y| expr(y, cat, s)).collect(), info),
        BExpr::JsonConv { conv, args, ty } => BExpr::JsonConv { conv, args: args.into_iter().map(|y| expr(y, cat, s)).collect(), ty },
        BExpr::RowCompare { eqs, ops, or_equal } => BExpr::RowCompare {
            eqs: eqs.into_iter().map(|y| expr(y, cat, s)).collect(),
            ops: ops.into_iter().map(|y| expr(y, cat, s)).collect(),
            or_equal,
        },
        BExpr::Field { expr: x, index } => BExpr::Field { expr: r(x), index },
        BExpr::FieldStore { expr: x, index, value, typ } => BExpr::FieldStore { expr: r(x), index, value: r(value), typ },
        BExpr::ElementStore { expr: x, index, value, elem_oid } => BExpr::ElementStore { expr: r(x), index: r(index), value: r(value), elem_oid },
        BExpr::RowIsNull { expr: x, not } => BExpr::RowIsNull { expr: r(x), not },
        BExpr::Subscript { expr: x, index } => BExpr::Subscript { expr: r(x), index: r(index) },
        BExpr::ScalarArrayOp { op, left, right, all } => BExpr::ScalarArrayOp { op, left: r(left), right: r(right), all },
        BExpr::Regex { expr: x, pattern, case_insensitive, negated } => BExpr::Regex { expr: r(x), pattern: r(pattern), case_insensitive, negated },
        other => other,
    }
}

fn and_all(v: Vec<BExpr>) -> Option<BExpr> {
    v.into_iter().reduce(|a, b| BExpr::And(Box::new(a), Box::new(b)))
}

fn filter(input: Plan, quals: Vec<BExpr>) -> Plan {
    match and_all(quals) {
        Some(qual) => Plan::Filter { input: Box::new(input), qual },
        None => input,
    }
}

/// The number of columns of a FROM item's rows, if it is easily seen
fn width_of(p: &Plan) -> Option<usize> {
    Some(match p {
        Plan::Result => 0,
        Plan::SeqScan { table, rel } => rel.cols.len() + table.starts_with(crate::catalog::KEYED) as usize,
        Plan::Append(a) => a.rel.cols.len() + if a.tag == Tag::Key { 2 } else { 1 },
        Plan::SubqueryScan { query, .. } => query.columns.len(),
        Plan::FunctionScan { rel, .. } | Plan::Values { rel, .. } => rel.cols.len(),
        Plan::NestLoop { left_width, right_width, .. } => left_width + right_width,
        Plan::Project { exprs, .. } => exprs.len(),
        Plan::Filter { input, .. } | Plan::DiamondJoin { tree: input, .. } => width_of(input)?,
        _ => return None,
    })
}

/// pull_up_simple_subquery() for LATERAL: a subquery that only selects from
/// its FROM list becomes an ordinary join with it
fn pull_up(p: Plan) -> Plan {
    let Plan::Lateral { join, left, right, qual, base, left_width, right_width } = p else { return p };
    // A, (B JOIN LATERAL C) where B does not read A: (A, B) JOIN LATERAL C
    if join == JoinType::Inner {
        // (where C reads A only, that is an ordinary join)
        let parts = match &*right {
            Plan::Lateral { join: j, left: b, right: c, qual: q, base: from, left_width: bw, right_width: cw } if *from == base + left_width => Some((j, b, c, q, bw, cw)),
            Plan::NestLoop { join: j @ (JoinType::Inner | JoinType::Left), left: b, right: c, qual: q, left_width: bw, right_width: cw } => Some((j, b, c, q, bw, cw)),
            _ => None,
        };
        if let Some((j, b, c, q, bw, cw)) = parts {
            if crate::rewrite::lateral_columns(b).is_empty() {
                let a = left.clone();
                let left = Box::new(Plan::NestLoop { join, left, right: b.clone(), qual: None, left_width, right_width: *bw });
                let q = q.as_ref().map(|q| q.map_columns(&|i| i + left_width));
                let p = pull_up(Plan::Lateral { join: *j, left, right: c.clone(), qual: q, base, left_width: left_width + bw, right_width: *cw });
                // (what stays lateral would run for each pair of rows)
                if matches!(p, Plan::Project { .. }) {
                    return filter(p, qual.into_iter().collect());
                }
                let Plan::Lateral { .. } = p else { unreachable!() };
                return Plan::Lateral { join, left: a, right, qual, base, left_width, right_width };
            }
        }
    }
    let made = (|| {
        let Plan::SubqueryScan { query, rel } = &*right else { return None };
        if rel.barrier {
            return None;
        }
        let (from, inner, exprs) = match &query.plan {
            Plan::Project { input, exprs } => match &**input {
                Plan::Filter { input, qual } => (&**input, Some(qual), exprs),
                p => (p, None, exprs),
            },
            // is_simple_values()
            Plan::ValuesScan { rows } if rows.len() == 1 => (&Plan::Result, None, &rows[0]),
            _ => return None,
        };
        let width = width_of(from)?;
        let simple = |e: &BExpr| !has_volatile(e) && !has_sublink(e) && !has_set(e);
        if exprs.len() != right_width || !exprs.iter().chain(inner).chain(&qual).all(simple) || crate::analyze::plan_refs_outer(from, 0) {
            return None;
        }
        // an outer join has NULLs for them
        if join != JoinType::Inner && !exprs.iter().all(|e| (0..width).any(|i| crate::predtest::strict_for(e, &BExpr::Column(i), false))) {
            return None;
        }
        // (it reads the left side only)
        if crate::rewrite::lateral_columns(&right).iter().any(|&i| i < base) {
            return None;
        }
        let up = |e: &BExpr| {
            e.transform(&mut |x| match x {
                BExpr::Column(i) => Some(BExpr::Column(left_width + i)),
                BExpr::OuterColumn { levels_up: 1, index } => Some(BExpr::Column(index - base)),
                BExpr::OuterColumn { levels_up, index } => Some(BExpr::OuterColumn { levels_up: levels_up - 1, index: *index }),
                _ => None,
            })
        };
        let row: Vec<BExpr> = (0..left_width).map(BExpr::Column).chain(exprs.iter().map(up)).collect();
        let on: Vec<BExpr> = inner.map(up).into_iter().chain(qual.iter().map(|q| crate::rewrite::substitute(q, &row))).collect();
        let from = Box::new(from.clone());
        let input = if *from == Plan::Result && join == JoinType::Inner {
            filter((*left).clone(), on)
        } else {
            Plan::NestLoop { join, left: left.clone(), right: from, qual: and_all(on), left_width, right_width: width }
        };
        Some(Plan::Project { input: Box::new(input), exprs: row })
    })();
    made.unwrap_or(Plan::Lateral { join, left, right, qual, base, left_width, right_width })
}

/// Does it have a set-returning function?
pub(crate) fn has_set(e: &BExpr) -> bool {
    let mut found = false;
    e.transform(&mut |x| {
        found |= x.returns_set();
        None
    });
    found
}

/// Merge a condition with the one below it, or move it into the subquery
/// it reads
fn move_quals(p: Plan) -> Plan {
    let Plan::Filter { mut input, qual } = p else { return p };
    // reduce_outer_joins(): the condition is not true for a row without a
    // match
    if let Plan::Lateral { join, left_width, right_width, .. } | Plan::NestLoop { join, left_width, right_width, .. } = &mut *input {
        let mut right = *left_width..*left_width + *right_width;
        if *join == JoinType::Left && right.any(|i| conjuncts(&qual).iter().any(|c| crate::predtest::strict_for(c, &BExpr::Column(i), true))) {
            *join = JoinType::Inner;
        }
    }
    match *input {
        Plan::Filter { input, qual: first } => move_quals(Plan::Filter { input, qual: BExpr::And(Box::new(first), Box::new(qual)) }),
        Plan::Lateral { .. } => {
            // (what is pulled up is an ordinary join)
            match pull_up(*input) {
                p @ Plan::Project { .. } => move_quals(Plan::Filter { input: Box::new(p), qual }),
                input => Plan::Filter { input: Box::new(input), qual },
            }
        }
        // the columns of a join in FROM (those that USING merges)
        Plan::Project { input, exprs } if matches!(*input, Plan::NestLoop { .. } | Plan::DiamondJoin { .. } | Plan::Filter { .. }) && !has_sublink(&qual) && !exprs.iter().any(|e| has_volatile(e) || has_sublink(e) || has_set(e)) => {
            Plan::Project { input: Box::new(move_quals(Plan::Filter { input, qual: crate::rewrite::substitute(&qual, &exprs) })), exprs }
        }
        Plan::SubqueryScan { query, rel } => {
            // subquery_is_pushdown_safe(), qual_is_pushdown_safe(). (One that
            // only selects is part of the query)
            let simple = !rel.barrier && crate::explain::is_simple(&query.plan);
            let (safe, rest): (Vec<BExpr>, Vec<BExpr>) = conjuncts(&qual).into_iter().cloned().partition(|c| !has_sublink(c) && (simple || !has_volatile(c)) && !(rel.barrier && leaks(c)));
            // one query level down
            let safe = safe
                .into_iter()
                .map(|c| {
                    c.transform(&mut |e| match e {
                        BExpr::OuterColumn { levels_up, index } => Some(BExpr::OuterColumn { levels_up: levels_up + 1, index: *index }),
                        _ => None,
                    })
                })
                .collect();
            let (plan, left) = push_into(query.plan, safe);
            let left = left.into_iter().map(|c| {
                c.transform(&mut |e| match e {
                    BExpr::OuterColumn { levels_up, index } => Some(BExpr::OuterColumn { levels_up: levels_up - 1, index: *index }),
                    _ => None,
                })
            });
            let quals = left.chain(rest).collect();
            filter(Plan::SubqueryScan { query: Box::new(Query { plan, columns: query.columns }), rel }, quals)
        }
        input => Plan::Filter { input: Box::new(input), qual },
    }
}

/// subquery_push_qual(): conditions on a query's output columns, moved
/// down as far as its result stays the same; also those that cannot be
fn push_into(p: Plan, quals: Vec<BExpr>) -> (Plan, Vec<BExpr>) {
    if quals.is_empty() {
        return (p, quals);
    }
    match p {
        Plan::Sort { input, keys } => {
            let (input, left) = push_into(*input, quals);
            (Plan::Sort { input: Box::new(input), keys }, left)
        }
        Plan::Trim { input, width } => {
            let (input, left) = push_into(*input, quals);
            (Plan::Trim { input: Box::new(input), width }, left)
        }
        Plan::LockRows { input, marks, alone: false } => {
            let (input, left) = push_into(*input, quals);
            (Plan::LockRows { input: Box::new(input), marks, alone: false }, left)
        }
        // DISTINCT: any of the equal rows will do
        Plan::Unique { input, width } => {
            let (input, left) = push_into(*input, quals);
            (Plan::Unique { input: Box::new(input), width }, left)
        }
        Plan::SetOp { op, all, left, right } => {
            let arm = |p: Plan| {
                let (p, left) = push_into(p, quals.clone());
                filter(p, left)
            };
            (Plan::SetOp { op, all, left: Box::new(arm(*left)), right: Box::new(arm(*right)) }, vec![])
        }
        // (check_output_expressions(): not a condition on a set)
        Plan::Project { input, exprs } if !matches!(*input, Plan::WindowAgg { .. }) => {
            let sets = exprs.iter().any(BExpr::returns_set);
            let ok = |c: &BExpr| c.columns_used().is_some_and(|v| (!sets || !v.is_empty()) && v.iter().all(|&i| exprs.get(i).is_some_and(|e| !has_volatile(e) && !has_sublink(e) && !has_set(e))));
            let (down, left): (Vec<BExpr>, Vec<BExpr>) = quals.into_iter().partition(ok);
            let down = down
                .into_iter()
                .map(|c| {
                    c.transform(&mut |e| match e {
                        BExpr::Column(i) => Some(exprs[*i].clone()),
                        _ => None,
                    })
                })
                .collect();
            let input = push_rows(*input, down);
            (Plan::Project { input: Box::new(input), exprs }, left)
        }
        p => (p, quals),
    }
}

/// Conditions on the rows a select list is computed from. Those on the
/// GROUP BY columns alone choose groups, and can choose their rows instead
fn push_rows(input: Plan, quals: Vec<BExpr>) -> Plan {
    match input {
        Plan::Agg { input, group_keys, sets, aggs } => {
            // (a grouping set has rows where a key is NULL)
            let on_keys = |c: &BExpr| sets.is_empty() && c.columns_used().is_some_and(|v| !v.is_empty() && v.iter().all(|&i| i < group_keys.len() && !has_volatile(&group_keys[i]) && !has_sublink(&group_keys[i])));
            let (down, stay): (Vec<BExpr>, Vec<BExpr>) = quals.into_iter().partition(on_keys);
            let down = down
                .into_iter()
                .map(|c| {
                    c.transform(&mut |e| match e {
                        BExpr::Column(i) => Some(group_keys[*i].clone()),
                        _ => None,
                    })
                })
                .collect();
            filter(Plan::Agg { input: Box::new(filter(*input, down)), group_keys, sets, aggs }, stay)
        }
        Plan::Filter { input, qual } if matches!(*input, Plan::Agg { .. }) => {
            let input = push_rows(*input, quals);
            match input {
                Plan::Filter { input, qual: more } => Plan::Filter { input, qual: BExpr::And(Box::new(qual), Box::new(more)) },
                input => Plan::Filter { input: Box::new(input), qual },
            }
        }
        // below the sets that expressions are made of
        input @ Plan::Project { .. } if matches!(&input, Plan::Project { exprs, .. } if exprs.iter().any(BExpr::returns_set)) => {
            let (input, left) = push_into(input, quals);
            filter(input, left)
        }
        input => filter(input, quals),
    }
}

/// canonicalize_qual() and negate_clause(): NOT goes down to the
/// comparisons
fn simplify_qual(e: BExpr) -> BExpr {
    match e {
        BExpr::And(a, b) => BExpr::And(Box::new(simplify_qual(*a)), Box::new(simplify_qual(*b))),
        BExpr::Or(a, b) => BExpr::Or(Box::new(simplify_qual(*a)), Box::new(simplify_qual(*b))),
        // (what is never NULL needs no IS TRUE: expr_is_nonnullable())
        BExpr::IsBool { expr, value: Some(true), negated: false } if matches!(*expr, BExpr::IsNull { .. } | BExpr::IsBool { .. } | BExpr::IsDistinct { .. } | BExpr::RowIsNull { .. }) => simplify_qual(*expr),
        BExpr::Not(x) => negate(*x),
        BExpr::Secure { level, expr } => secured(level, simplify_qual(*expr)),
        // never true
        BExpr::Cmp { left, right, .. } if [&left, &right].iter().any(|x| matches!(***x, BExpr::Const(Datum::Null))) => BExpr::Const(Datum::Bool(false)),
        e => e,
    }
}

/// Conditions of a security level
fn secured(level: u32, e: BExpr) -> BExpr {
    match e {
        BExpr::And(a, b) => BExpr::And(Box::new(secured(level, *a)), Box::new(secured(level, *b))),
        e @ (BExpr::Const(_) | BExpr::Secure { .. }) => e,
        e => BExpr::Secure { level, expr: Box::new(e) },
    }
}

/// contain_leaked_vars(): could evaluating it tell something about a row,
/// by an error or a side effect?
fn leaks(e: &BExpr) -> bool {
    if e.columns_used().is_some_and(|c| c.is_empty()) {
        return false;
    }
    let mut found = false;
    e.transform(&mut |x| {
        found |= match x {
            BExpr::Column(_) | BExpr::Const(_) | BExpr::Param(_) | BExpr::OuterColumn { .. } | BExpr::TableOid | BExpr::SubValue(_) => false,
            BExpr::And(..) | BExpr::Or(..) | BExpr::Not(_) | BExpr::IsNull { .. } | BExpr::IsBool { .. } | BExpr::Case { .. } | BExpr::Secure { .. } | BExpr::Func { func: ScalarFunc::Coalesce, .. } => false,
            // (the comparisons of numeric, arrays and so on may fail)
            BExpr::Cmp { left, right, .. } | BExpr::IsDistinct { left, right, .. } => [left, right].iter().any(|x| matches!(***x, BExpr::Const(Datum::Numeric(_) | Datum::Array(_) | Datum::Record(_)))),
            BExpr::InList { .. } | BExpr::ScalarArrayOp { .. } | BExpr::ArrayCons { .. } => false,
            BExpr::Cast { from, to, .. } => !(from == to || keeps_order(from, to)),
            BExpr::UserFn { call, .. } => !call.func.leakproof,
            _ => true,
        };
        None
    });
    found
}

/// The conditions that may choose rows before all others are evaluated
/// (restriction_is_securely_promotable())
fn promotable<'a>(conds: Vec<&'a BExpr>) -> Vec<&'a BExpr> {
    let level = |c: &BExpr| if let BExpr::Secure { level, .. } = c { *level } else { u32::MAX };
    let least = conds.iter().map(|c| level(c)).min().unwrap_or(0);
    conds.into_iter().filter(|c| level(c) == least || !leaks(c)).map(BExpr::bare).collect()
}

/// restriction_is_always_true() and ..._false(): IS NULL and IS NOT NULL of
/// a NOT NULL column of the table that is scanned
fn null_tests(q: BExpr, input: &Plan, cat: &Catalog) -> BExpr {
    let rel = match input {
        Plan::SeqScan { rel, .. } | Plan::IndexScan { rel, .. } => rel,
        Plan::Append(a) => &a.rel,
        _ => return q,
    };
    let Some(t) = (if rel.system || rel.cte { None } else { cat.tables.get(&rel.name) }) else { return q };
    // (the tables below have it only if they inherit it)
    let below = matches!(input, Plan::Append(_));
    let known = |c: usize| t.columns.get(c).is_some_and(|c| c.not_null && !(below && c.inh.no_inherit));
    fn walk(q: BExpr, known: &dyn Fn(usize) -> bool) -> BExpr {
        let is = |x: &BExpr, v: bool| *x == BExpr::Const(Datum::Bool(v));
        match q {
            BExpr::Secure { level, expr } => secured(level, walk(*expr, known)),
            BExpr::IsNull { expr, negated } if matches!(*expr, BExpr::Column(c) if known(c)) => BExpr::Const(Datum::Bool(negated)),
            BExpr::And(a, b) => BExpr::And(Box::new(walk(*a, known)), Box::new(walk(*b, known))),
            BExpr::Or(a, b) => match (walk(*a, known), walk(*b, known)) {
                (a, b) if is(&a, true) || is(&b, true) => BExpr::Const(Datum::Bool(true)),
                (a, b) if is(&a, false) && is(&b, false) => BExpr::Const(Datum::Bool(false)),
                (a, b) => BExpr::Or(Box::new(a), Box::new(b)),
            },
            q => q,
        }
    }
    walk(q, &known)
}

/// negate_clause()
fn negate(e: BExpr) -> BExpr {
    let b = Box::new;
    match e {
        BExpr::Not(x) => *x,
        BExpr::And(x, y) => BExpr::Or(b(negate(*x)), b(negate(*y))),
        BExpr::Or(x, y) => BExpr::And(b(negate(*x)), b(negate(*y))),
        BExpr::Cmp { op, left, right } => {
            let op = match op {
                CmpOp::Eq => CmpOp::Ne,
                CmpOp::Ne => CmpOp::Eq,
                CmpOp::Lt => CmpOp::Ge,
                CmpOp::Le => CmpOp::Gt,
                CmpOp::Gt => CmpOp::Le,
                CmpOp::Ge => CmpOp::Lt,
            };
            BExpr::Cmp { op, left, right }
        }
        BExpr::IsNull { expr, negated } => BExpr::IsNull { expr, negated: !negated },
        BExpr::InList { expr, list, negated } => BExpr::InList { expr, list, negated: !negated },
        BExpr::Like { expr, pattern, case_insensitive, negated } => BExpr::Like { expr, pattern, case_insensitive, negated: !negated },
        e => BExpr::Not(b(e)),
    }
}

/// order_qual_clauses(): the cheap conditions first, otherwise as written.
/// `equal_last`: comparisons of a column with a constant come after the
/// others of the same cost, as those made from equivalence classes do
pub fn order_quals(qual: BExpr, equal_last: bool, secured: bool) -> BExpr {
    let quals = conjuncts(&qual);
    if quals.len() < 2 {
        return qual;
    }
    let late = |c: &BExpr| match c.bare() {
        BExpr::Cmp { op: CmpOp::Eq, left, right } if equal_last && !has_volatile(c) => (is_const(left) || is_const(right)) && !(is_const(left) && is_const(right)),
        _ => false,
    };
    let (last, first): (Vec<&BExpr>, Vec<&BExpr>) = quals.into_iter().partition(|c| late(c));
    // (those that cannot tell anything about hidden rows come first if they
    // are cheap)
    let any = secured || first.iter().chain(&last).any(|c| matches!(c, BExpr::Secure { .. }));
    let level = |c: &BExpr, cost: u32| match c {
        _ if !any || cost < 20 && !leaks(c) => 0,
        BExpr::Secure { level, .. } => *level,
        _ => u32::MAX,
    };
    let mut all: Vec<((u32, u32), BExpr)> = first.into_iter().chain(last).map(|c| (eval_cost(c), c)).map(|(n, c)| ((level(c, n), n), c.clone())).collect();
    all.sort_by_key(|c| c.0);
    and_all(all.into_iter().map(|c| c.1).collect()).expect("there are several")
}

/// cost_qual_eval(), in halves of cpu_operator_cost
fn eval_cost(e: &BExpr) -> u32 {
    let mut cost = 0u32;
    e.transform(&mut |x| {
        let textual = |t: &DataType| matches!(t, DataType::Text | DataType::Varchar(_) | DataType::Name | DataType::Char(_) | DataType::Unknown);
        cost = cost.saturating_add(match x {
            BExpr::Arith { .. } | BExpr::Neg { .. } | BExpr::Cmp { .. } | BExpr::Concat(..) | BExpr::Like { .. } | BExpr::Regex { .. } | BExpr::IsDistinct { .. } => 2,
            BExpr::Func { func: ScalarFunc::Coalesce, .. } => 0,
            BExpr::Func { .. } | BExpr::Cat { .. } | BExpr::JsonConv { .. } => 2,
            BExpr::UserFn { call, .. } => (call.func.cost * 2.0) as u32,
            BExpr::Cast { from, to, .. } if (textual(from) && textual(to)) || from.oid() == to.oid() => 0,
            BExpr::Cast { expr, .. } if matches!(**expr, BExpr::Const(_)) => 0,
            BExpr::Cast { from, to, .. } if textual(from) || textual(to) => 4,
            // (the operators have variants for operands of different types)
            BExpr::Cast { from, to, explicit: false, .. } if (from.is_integer() && to.is_integer()) || (*from == DataType::Float4 && *to == DataType::Float8) => 0,
            BExpr::Cast { .. } => 2,
            BExpr::InList { list, .. } => if list.len() < 9 { list.len() as u32 } else { 4 },
            BExpr::ScalarArrayOp { right, .. } => match &**right {
                BExpr::Const(Datum::Array(a)) => a.items.len() as u32,
                BExpr::ArrayCons { items, .. } => items.len() as u32,
                _ => 10,
            },
            BExpr::RowCompare { ops, .. } => 2 * ops.len() as u32,
            BExpr::SubLink { kind, plan, .. } => match (kind, crate::analyze::is_correlated(plan)) {
                (SubLinkKind::Any | SubLinkKind::HashExists, false) => 2,
                (_, false) => 0,
                _ => 100_000,
            },
            _ => 0,
        });
        // the eqs of a row comparison repeat its operands
        matches!(x, BExpr::RowCompare { .. }).then(|| x.clone())
    });
    cost
}

/// The condition of an UPDATE's or DELETE's scan, as a query would have it
pub fn scan_qual(e: BExpr, cat: &Catalog, s: &Settings) -> BExpr {
    if s.index_scans { order_quals(expr(simplify_qual(e), cat, s), true, s.secured) } else { expr(e, cat, s) }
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
            Plan::Project { input, exprs } if !exprs.iter().any(BExpr::returns_set) => input,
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

pub(crate) fn has_volatile(e: &BExpr) -> bool {
    let mut found = false;
    e.transform(&mut |x| {
        found |= matches!(x, BExpr::Func { func, .. } if volatile(*func)) || matches!(x, BExpr::Cat { .. }) || matches!(x, BExpr::UserFn { call, .. } if call.func.volatile == 'v');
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

pub(crate) fn volatile(f: ScalarFunc) -> bool {
    matches!(f, ScalarFunc::Random(_) | ScalarFunc::Dt(crate::datetime_ops::DtOp::ClockTimestamp | crate::datetime_ops::DtOp::Sleep))
}

pub fn pk_name(t: &Table) -> String {
    t.unique.iter().find(|u| u.primary).map(|u| u.name.clone()).unwrap_or_default()
}

pub(crate) fn conjuncts(e: &BExpr) -> Vec<&BExpr> {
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
        BExpr::Neg { expr, .. } | BExpr::Domain { expr, .. } | BExpr::Cast { expr, .. } => is_const(expr),
        BExpr::Func { func, args, .. } => !volatile(*func) && args.iter().all(is_const),
        BExpr::UserFn { call, args } => call.func.volatile != 'v' && !call.func.retset && args.iter().all(is_const),
        BExpr::Case { whens, else_expr } => {
            whens.iter().all(|(a, b)| is_const(a) && is_const(b)) && else_expr.as_ref().is_none_or(|x| is_const(x))
        }
        _ => false,
    }
}

/// Is it a cast that preserves btree ordering (integer widening, varchar ->
/// text)?
pub(crate) fn keeps_order(from: &DataType, to: &DataType) -> bool {
    (from.is_integer() && to.is_integer()) || (matches!(from, DataType::Text | DataType::Varchar(_)) && matches!(to, DataType::Text | DataType::Varchar(_)))
}

/// An operand usable as an index key, without the casts around it that keep
/// the order
pub fn key_core(e: &BExpr) -> &BExpr {
    match e {
        BExpr::Cast { expr, from, to, .. } if keeps_order(from, to) => key_core(expr),
        e => e,
    }
}

/// match_index_to_operand()
pub fn is_key(e: &BExpr, key: &BExpr) -> bool {
    key_core(e) == key_core(key)
}

/// The column that it is, but for such casts
pub fn key_column(e: &BExpr) -> Option<usize> {
    match key_core(e) {
        BExpr::Column(i) => Some(*i),
        _ => None,
    }
}

const TRUE: BExpr = BExpr::Const(Datum::Bool(true));
const FALSE: BExpr = BExpr::Const(Datum::Bool(false));

/// match_clause_to_indexcol(): "key op constant" as (op, constant, is the
/// key on the left), with the operator flipped if it is on the right
pub fn key_condition<'a>(c: &'a BExpr, key: &BExpr) -> Option<(CmpOp, &'a BExpr, bool)> {
    match c {
        BExpr::Cmp { op, left, right } if is_key(left, key) && is_const(right) => Some((*op, right, true)),
        BExpr::Cmp { op, left, right } if is_key(right, key) && is_const(left) => {
            let flipped = match op {
                CmpOp::Lt => CmpOp::Gt,
                CmpOp::Le => CmpOp::Ge,
                CmpOp::Gt => CmpOp::Lt,
                CmpOp::Ge => CmpOp::Le,
                o => *o,
            };
            Some((flipped, left, false))
        }
        // match_boolean_index_clause()
        c if is_key(c, key) => Some((CmpOp::Eq, &TRUE, true)),
        BExpr::Not(x) if is_key(x, key) => Some((CmpOp::Eq, &FALSE, true)),
        BExpr::IsBool { expr, value: Some(v), negated: false } if is_key(expr, key) => Some((CmpOp::Eq, if *v { &TRUE } else { &FALSE }, true)),
        _ => None,
    }
}

/// An index the planner chose, with the key ranges to visit.
#[derive(Debug, Clone)]
pub struct IndexChoice {
    pub index: String,
    pub ranges: Vec<KeyRangeExpr>,
}

/// An index that a query could use
struct Candidate {
    name: String,
    /// over the row of the table
    keys: Vec<BExpr>,
    unique: bool,
    partial: bool,
}

/// The keys of an index of a table, and the parts of its predicate
pub fn index_keys(cat: &Catalog, t: &Table, index: &str) -> (Vec<BExpr>, Vec<BExpr>) {
    match t.indexes.iter().find(|i| i.name == index) {
        Some(i) if i.plain() => (i.columns.iter().map(|&c| BExpr::Column(c)).collect(), vec![]),
        Some(i) => cat.index_rules.get(cat, t, i).map(|r| (r.planned.clone(), r.implied.clone())).unwrap_or_default(),
        None => (t.pk_columns().unwrap_or(&[]).iter().map(|&c| BExpr::Column(c)).collect(), vec![]),
    }
}

/// The indexes of a table whose columns start at `offset`: the primary key
/// first, and partial ones only if the conditions imply their predicates
/// (check_index_predicates())
fn candidate_indexes(cat: &Catalog, t: &Table, conds: &[&BExpr], offset: usize) -> Vec<Candidate> {
    let mut v = Vec::new();
    let columns = |c: &[usize]| c.iter().map(|&c| BExpr::Column(offset + c)).collect();
    if let Some(pk) = t.pk_columns() {
        v.push(Candidate { name: pk_name(t), keys: columns(pk), unique: true, partial: false });
    }
    let shift = |e: &BExpr| if offset == 0 { e.clone() } else { e.map_columns(&|i| i + offset) };
    for i in &t.indexes {
        if i.plain() {
            v.push(Candidate { name: i.name.clone(), keys: columns(&i.columns), unique: i.unique, partial: false });
            continue;
        }
        let Ok(r) = cat.index_rules.get(cat, t, i) else { continue };
        if !crate::predtest::implied_by(&r.implied.iter().map(&shift).collect::<Vec<_>>(), conds) {
            continue;
        }
        v.push(Candidate { name: i.name.clone(), keys: r.planned.iter().map(&shift).collect(), unique: i.unique, partial: !r.implied.is_empty() });
    }
    v
}

/// The best index for `qual` on table `t` (columns at `offset` in the row):
/// most leading equalities, then a range or IN list; a unique index fully
/// matched by equalities wins; the primary key wins ties (no extra lookup).
/// A partial index can be read as a whole.
pub fn best_index(cat: &Catalog, t: &Table, qual: &BExpr, offset: usize) -> Option<IndexChoice> {
    let conds = promotable(conjuncts(qual));
    let mut best: Option<((usize, usize, bool, bool, bool), IndexChoice)> = None;
    for (pos, c) in candidate_indexes(cat, t, &conds, offset).into_iter().enumerate() {
        let (ranges, eq, bounded) = match ranges_for_keys(&c.keys, &conds) {
            Some(r) => r,
            None if c.partial => (vec![KeyRangeExpr { prefix: vec![], lower: None, upper: None }], 0, false),
            None => continue,
        };
        let full_unique = c.unique && eq == c.keys.len();
        let score = (full_unique as usize, eq, bounded, c.partial, pos == 0 && t.pk_columns().is_some());
        if best.as_ref().is_none_or(|(b, _)| score > *b) {
            best = Some((score, IndexChoice { index: c.name, ranges }));
        }
    }
    best.map(|(_, c)| c)
}

/// Ranges on an index over `keys`: (ranges, leading equalities, has range/IN).
fn ranges_for_keys(cols: &[BExpr], conds: &[&BExpr]) -> Option<(Vec<KeyRangeExpr>, usize, bool)> {
    let mut prefix = Vec::new();
    for key in cols {
        let eq = conds.iter().find_map(|c| match key_condition(c, key) {
            Some((CmpOp::Eq, v, _)) => Some(v.clone()),
            _ => None,
        });
        match eq {
            Some(v) => prefix.push(v),
            None => break,
        }
    }
    let eqs = prefix.len();
    if eqs < cols.len() {
        let next = &cols[eqs];
        // IN (constants) on the next key column: one range per value
        if let Some(list) = conds.iter().find_map(|c| match c {
            BExpr::InList { expr, list, negated: false } if is_key(expr, next) && list.iter().all(is_const) => Some(list),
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
            if let Some((op, v, _)) = key_condition(c, next) {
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
    if let (true, Plan::SeqScan { table, rel }, Some(q)) = (usable, &*right, &qual) {
        if let Some(t) = cat.scanned(table) {
            let conds = promotable(conjuncts(q));
            let mut best: Option<((bool, usize, bool), String, Vec<BExpr>)> = None;
            for (pos, Candidate { name, keys: cols, unique, .. }) in candidate_indexes(cat, t, &conds, left_width).into_iter().enumerate() {
                let mut keys = Vec::new();
                for target in &cols {
                    let found = conds.iter().find_map(|cond| {
                        let BExpr::Cmp { op: CmpOp::Eq, left: a, right: b } = cond else { return None };
                        let outer_side = |x: &BExpr| refs_only_left(x, left_width);
                        if is_key(b, target) && outer_side(a) {
                            Some((**a).clone())
                        } else if is_key(a, target) && outer_side(b) {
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
                return Plan::IndexNestLoop { join, left, table: table.clone(), index, keys: vec![keys], qual, left_width, right_width, rel: rel.clone() };
            }
            // a = outer.x OR a = outer.y OR ...: a lookup for each
            for Candidate { name: index, keys: cols, .. } in candidate_indexes(cat, t, &conds, left_width) {
                let target = &cols[0];
                let keys = conds.iter().find_map(|c| {
                    let arms = disjuncts(c.bare());
                    if arms.len() < 2 {
                        return None;
                    }
                    arms.into_iter()
                        .map(|arm| {
                            conjuncts(arm).into_iter().find_map(|c| {
                                let BExpr::Cmp { op: CmpOp::Eq, left: a, right: b } = c else { return None };
                                if is_key(b, target) && refs_only_left(a, left_width) {
                                    Some(vec![(**a).clone()])
                                } else if is_key(a, target) && refs_only_left(b, left_width) {
                                    Some(vec![(**b).clone()])
                                } else {
                                    None
                                }
                            })
                        })
                        .collect::<Option<Vec<_>>>()
                });
                if let Some(keys) = keys {
                    return Plan::IndexNestLoop { join, left, table: table.clone(), index, keys, qual, left_width, right_width, rel: rel.clone() };
                }
            }
        }
    }
    // the few rows of a VALUES list that reads another item of FROM, and so
    // is there for each of its rows: they are what to look up
    if let (JoinType::Inner, Plan::SeqScan { .. }, Plan::SubqueryScan { query, .. }) = (join, &*left, &*right) {
        if matches!(query.plan, Plan::ValuesScan { .. }) && crate::analyze::plan_refs_outer(&query.plan, 0) {
            let there = |i: usize| if i < left_width { i + right_width } else { i - left_width };
            let turned = Plan::NestLoop { join, left: right.clone(), right: left.clone(), qual: qual.as_ref().map(|q| q.map_columns(&there)), left_width: right_width, right_width: left_width };
            let p = index_join(turned, cat);
            if matches!(p, Plan::IndexNestLoop { .. }) {
                return Plan::Project { input: Box::new(p), exprs: (0..left_width + right_width).map(|i| BExpr::Column(there(i))).collect() };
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
        BExpr::Cast { expr, .. } | BExpr::Domain { expr, .. } | BExpr::Neg { expr, .. } => refs_only_left(expr, left_width),
        BExpr::Arith { left, right, .. } | BExpr::Concat(left, right) => refs_only_left(left, left_width) && refs_only_left(right, left_width),
        BExpr::Func { func, args, .. } => !volatile(*func) && args.iter().all(|a| refs_only_left(a, left_width)),
        _ => false,
    }
}
