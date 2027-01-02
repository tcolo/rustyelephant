//! What the planner does to a query before scans and joins are chosen (in
//! the spirit of optimizer/prep and optimizer/util/clauses.c): conditions
//! move down to where they can be checked first, subqueries that only select
//! become part of the query around them, and expressions are simplified.
//!
//! Trees of joins and tables with conditions then go to planner.rs, which
//! chooses by cost. Each plan above says what it wants of the rows below it
//! ([`Want`]): their order, how many of them, and which columns.
//!
//! The matching of conditions with indexes (indxpath.c) is here, too.
//!
//! Portions Copyright (c) 1996-2026, PostgreSQL Global Development Group
//! Portions Copyright (c) 1994, Regents of the University of California

use crate::catalog::{Catalog, Table};
use crate::plan::*;
use crate::planner::{self, Sorted, Want};
use crate::types::{DataType, Datum};

#[derive(Debug, Clone)]
pub struct Settings {
    /// a table of the query has conditions of row-level security
    pub secured: bool,
    /// measure the tables as they are now, not as they were lately
    pub exact: bool,
    pub config: crate::costsize::Config,
    pub enable: Enable,
    /// plan_cache_mode = force_generic_plan: the plan of a prepared statement
    /// is made without the values of its parameters
    pub generic: bool,
    pub exclusion: crate::constraint_exclusion::Exclusion,
    /// the statement can have parallel plans; and is one wanted in any case
    /// (debug_parallel_query)?
    pub parallel: bool,
    pub force_gather: bool,
    /// of a statement that is kept
    pub choices: Option<std::sync::Arc<Choices>>,
}

/// The enable_* settings: what is off is used only if there is no other way
#[derive(Debug, Clone, Copy)]
pub struct Enable {
    pub seqscan: bool,
    pub indexscan: bool,
    pub bitmapscan: bool,
    pub nestloop: bool,
    pub hashjoin: bool,
    pub mergejoin: bool,
    pub material: bool,
    pub sort: bool,
    /// off: an index scan reads the table, too
    pub indexonlyscan: bool,
    pub hashagg: bool,
    pub incsort: bool,
    pub memoize: bool,
    /// remove joins of a table with itself
    pub selfjoin: bool,
    /// find the best order of the keys of GROUP BY and DISTINCT
    pub groupkeys: bool,
    pub distinctkeys: bool,
    pub partwise_join: bool,
    pub partwise_agg: bool,
    /// partial aggregates below joins
    pub eager: bool,
    pub pruning: bool,
    pub parallel_append: bool,
    pub parallel_hash: bool,
    pub gathermerge: bool,
}

impl Enable {
    /// Is no kind of node off? (Then the costs alone decide)
    fn every_way(&self) -> bool {
        self.seqscan && self.indexscan && self.bitmapscan && self.indexonlyscan && self.nestloop && self.hashjoin && self.mergejoin && self.sort && self.hashagg
    }
}

impl Default for Settings {
    fn default() -> Self {
        let enable = Enable { seqscan: true, indexscan: true, bitmapscan: true, nestloop: true, hashjoin: true, mergejoin: true, material: true, sort: true, indexonlyscan: true, hashagg: true, incsort: true, memoize: true, selfjoin: true, groupkeys: true, distinctkeys: true, partwise_join: false, partwise_agg: false, eager: true, pruning: true, parallel_append: true, parallel_hash: true, gathermerge: true };
        Settings { secured: false, exact: false, generic: false, exclusion: Default::default(), config: crate::costsize::Config::new(&|_| None), enable, parallel: false, force_gather: false, choices: None }
    }
}

/// The rows to change or to lock keep a relation of their own
pub fn no_self_joins(s: &Settings) -> Settings {
    Settings { enable: Enable { selfjoin: false, ..s.enable }, ..s.clone() }
}

pub fn optimize_query(q: Query, cat: &Catalog, s: &Settings) -> Query {
    query_for(q, cat, s, 0.0)
}

/// pull_up_constant_function(): what an immutable function gives for
/// constants, in FROM, is a constant
pub fn constant_functions(q: &mut Query, eval: &dyn Fn(&BExpr) -> crate::error::PgResult<Datum>) -> crate::error::PgResult<()> {
    fn known(args: &[BExpr], width: usize) -> bool {
        matches!(args, [BExpr::UserFn { call, args }] if width == 1 && call.func.volatile == 'i' && !call.func.retset && call.columns.is_none() && args.iter().all(|a| matches!(constant(a), BExpr::Const(_))))
    }
    fn any(p: &Plan) -> bool {
        match p {
            Plan::FunctionScan { args, ordinality: false, rel, .. } if known(args, rel.cols.len()) => return true,
            Plan::LateralFunction { args, ordinality: false, width, .. } if known(args, *width) => return true,
            _ => {}
        }
        p.inputs().into_iter().any(any)
    }
    if !any(&q.plan) {
        return Ok(());
    }
    let error = std::cell::RefCell::new(None);
    let value = |e: &BExpr| match eval(e) {
        Ok(d) => Some(Plan::Project { input: Box::new(Plan::Result), exprs: vec![BExpr::Const(d)] }),
        Err(e) => {
            error.borrow_mut().get_or_insert(e);
            None
        }
    };
    fn go(p: &Plan, value: &dyn Fn(&BExpr) -> Option<Plan>) -> Option<Plan> {
        match p {
            Plan::FunctionScan { args, ordinality: false, rel, .. } if known(args, rel.cols.len()) => value(&args[0]),
            Plan::LateralFunction { left, args, ordinality: false, qual, outer, width, .. } if known(args, *width) => {
                let left_width = width_of(left)?;
                let left = crate::rewrite::rewrite_plans(left, 0, &|_, _| None, &|p, _| go(p, value));
                let join = if *outer { JoinType::Left } else { JoinType::Inner };
                Some(Plan::NestLoop { join, left: Box::new(left), right: Box::new(value(&args[0])?), qual: qual.clone(), left_width, right_width: *width, method: Method::Auto })
            }
            _ => None,
        }
    }
    q.plan = crate::rewrite::rewrite_plans(&q.plan, 0, &|_, _| None, &|p, _| go(p, &value));
    error.into_inner().map_or(Ok(()), Err)
}

/// The same for a statement that only reads (CURSOR_OPT_PARALLEL_OK): there
/// can be workers
pub fn optimize_select(q: Query, cat: &Catalog, s: &Settings) -> Query {
    if s.config.workers == 0 || !crate::parallel::is_allowed(&q.plan) {
        return optimize_query(q, cat, s);
    }
    // (a plan that costs less than to start workers is not looked for twice.
    // To plan a join of many is what takes long)
    fn relations(p: &Plan, plain: &mut bool, nested: &mut bool) -> usize {
        *nested |= matches!(p, Plan::SubqueryScan { .. });
        *plain &= !matches!(p, Plan::With { .. } | Plan::RecursiveUnion { .. }) && !p.exprs().into_iter().any(has_sublink);
        usize::from(matches!(p, Plan::SeqScan { .. })) + p.inputs().into_iter().map(|p| relations(p, plain, nested)).sum::<usize>()
    }
    let (setup, mut plain, mut nested) = (s.config.parallel_setup, true, false);
    let n = relations(&q.plan, &mut plain, &mut nested);
    if n == 0 && plain && !s.force_gather {
        return optimize_query(q, cat, s);
    }
    if setup > 0.0 && !s.force_gather && s.enable.every_way() && n <= 3 {
        planner::take_chosen();
        let alone = optimize_query(q.clone(), cat, s);
        let (total, rows) = planner::take_chosen();
        // (what is above so few rows does not cost much)
        let little = plain && !nested && total > 0.0 && total <= setup / 4.0 && rows <= setup;
        if little || crate::explain::estimate(cat, s, &alone.plan, 0).0.total <= setup {
            return alone;
        }
    }
    let mut q = optimize_query(q, cat, &Settings { parallel: true, ..s.clone() });
    // standard_planner(): debug_parallel_query
    if s.force_gather && crate::parallel::safe_plan(&q.plan) {
        q.plan = Plan::Gather(Box::new(Gather { input: q.plan, workers: 1, merge: None, single: true }));
    }
    q
}

/// A select list over a plan. That of a Gather is computed by the workers,
/// if they can (apply_projection_to_path())
pub fn project(input: Plan, exprs: Vec<BExpr>) -> Plan {
    let Plan::Gather(mut g) = input else { return Plan::Project { input: Box::new(input), exprs } };
    // (the keys, by the new columns)
    let moved = |k: &SortKey| exprs.iter().position(|e| *e == k.expr).map(|c| SortKey { expr: BExpr::Column(c), ..k.clone() });
    let merge: Option<Option<Vec<SortKey>>> = g.merge.as_ref().map(|keys| keys.iter().map(moved).collect());
    if merge == Some(None) || !exprs.iter().all(crate::parallel::is_safe) {
        return Plan::Project { input: Box::new(Plan::Gather(g)), exprs };
    }
    g.merge = merge.flatten();
    g.input = Plan::Project { input: Box::new(std::mem::replace(&mut g.input, Plan::Result)), exprs };
    Plan::Gather(g)
}

/// The rows of a partial plan in one process, in the order that they have
/// with their workers (how many of `order`), or none
fn gather(input: Plan, merge: Option<Vec<SortKey>>) -> Plan {
    let workers = crate::parallel::planned(&input);
    Plan::Gather(Box::new(Gather { input, workers, merge, single: false }))
}

thread_local! {
    /// how many rows the non-recursive terms have, around what is planned
    static WORK_ROWS: std::cell::RefCell<Vec<f64>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// The rows of the non-recursive term, for the scan of the work table
pub(crate) fn work_rows() -> f64 {
    WORK_ROWS.with(|w| w.borrow().last().copied().unwrap_or(1.0))
}

/// `limit`: how many rows, or which share of them, are read (0: all)
fn query_for(q: Query, cat: &Catalog, s: &Settings, limit: f64) -> Query {
    SHARED.with(|m| m.borrow_mut().depth += 1);
    let s = &Settings { secured: has_secured(&q.plan), ..s.clone() };
    let mut q = q;
    unions(&mut q.plan, cat);
    let mut q = Query { plan: optimize_with(q.plan, cat, s, &Want { limit, ..Want::default() }).0, columns: q.columns };
    SHARED.with(|m| {
        let mut m = m.borrow_mut();
        m.depth -= 1;
        if m.depth == 0 {
            m.done.clear();
        }
    });
    crate::narrow::query(&mut q);
    q
}

/// pull_up_simple_union_all(): subqueries in FROM that are UNION ALL of
/// columns of tables become an Append of these
fn unions(p: &mut Plan, cat: &Catalog) {
    match p {
        Plan::SubqueryScan { query, rel } => match union_of_tables(query, cat).filter(|_| !rel.barrier) {
            Some(made) => *p = made,
            None => unions(&mut query.plan, cat),
        },
        Plan::NestLoop { left, right, .. } | Plan::Lateral { left, right, .. } => {
            unions(left, cat);
            unions(right, cat);
        }
        Plan::LateralFunction { left: input, .. }
        | Plan::With { input, .. }
        | Plan::Filter { input, .. }
        | Plan::OneTimeFilter { input, .. }
        | Plan::Agg { input, .. }
        | Plan::Project { input, .. }
        | Plan::WindowAgg { input, .. }
        | Plan::Unique { input, .. }
        | Plan::DistinctOn { input, .. }
        | Plan::Sort { input, .. }
        | Plan::Limit { input, .. }
        | Plan::LockRows { input, .. }
        | Plan::Trim { input, .. } => unions(input, cat),
        _ => {}
    }
}

fn union_of_tables(q: &Query, cat: &Catalog) -> Option<Plan> {
    use crate::ast::SetOp::Union;
    fn arms<'p>(p: &'p Plan, out: &mut Vec<&'p Plan>) {
        match p {
            Plan::SetOp { op: Union, all: true, left, right, .. } => {
                arms(left, out);
                arms(right, out);
            }
            Plan::Project { input, exprs } if exprs.iter().enumerate().all(|(i, e)| *e == BExpr::Column(i)) && matches!(&**input, Plan::SubqueryScan { query, rel } if rel.alias == "*SELECT*" && query.columns.len() == exprs.len() && matches!(query.plan, Plan::SetOp { op: Union, all: true, .. })) => {
                let Plan::SubqueryScan { query, .. } = &**input else { unreachable!("tested") };
                arms(&query.plan, out);
            }
            p => out.push(p),
        }
    }
    if !matches!(q.plan, Plan::SetOp { op: Union, all: true, .. }) {
        return None;
    }
    let mut all = Vec::new();
    arms(&q.plan, &mut all);
    let width = q.columns.len();
    let mut parts: Vec<AppendPart> = Vec::new();
    let mut names = Vec::new();
    for p in all {
        let (from, map) = match p {
            Plan::Project { input, exprs } => (&**input, exprs.iter().map(|e| if let BExpr::Column(c) = e { Some(*c) } else { None }).collect::<Option<Vec<usize>>>()?),
            p => (p, (0..width).collect()),
        };
        // (is_safe_append_member(): without conditions)
        let Plan::SeqScan { table, rel } = from else { return None };
        cat.scanned(table).filter(|t| t.partition_by.is_none() && rel.virt.is_none() && !rel.rule)?;
        if map.len() != width || map.iter().zip(&q.columns).any(|(m, c)| rel.cols.get(*m).is_none_or(|x| x.1 != c.ty)) {
            return None;
        }
        if names.is_empty() {
            names = map.iter().map(|m| rel.cols[*m].clone()).collect();
        }
        // (a number: the same table may be there twice, and nobody reads its
        // tableoid)
        parts.push(AppendPart { plan: from.clone(), oid: parts.len() as u32 + 1, map: Some(map), key: vec![] });
    }
    let rel = Rel { cols: names, ..Default::default() };
    let a = Append { parts, rel: std::sync::Arc::new(rel), tag: Tag::Oid, steps: vec![], removed: 0, joined: None, order: vec![], merge: false, within: false, arms: true, parallel: 0, alone: 0, places: vec![] };
    Some(Plan::Project { input: Box::new(Plan::Append(Box::new(a))), exprs: (0..width).map(BExpr::Column).collect() })
}

/// Are there conditions of row-level security in this query (not in those
/// inside it)?
fn has_secured(p: &Plan) -> bool {
    match p {
        Plan::Filter { input, qual } => conjuncts(qual).iter().any(|c| matches!(c, BExpr::Secure { .. })) || has_secured(input),
        Plan::NestLoop { left, right, .. } | Plan::Lateral { left, right, .. } => has_secured(left) || has_secured(right),
        Plan::LateralFunction { left, .. } => has_secured(left),
        Plan::Agg { input, .. }
        | Plan::OneTimeFilter { input, .. }
        | Plan::Project { input, .. }
        | Plan::WindowAgg { input, .. }
        | Plan::Unique { input, .. }
        | Plan::DistinctOn { input, .. }
        | Plan::Sort { input, .. }
        | Plan::Limit { input, .. }
        | Plan::LockRows { input, .. }
        | Plan::Trim { input, .. } => has_secured(input),
        Plan::Gather(g) => has_secured(&g.input),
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
    optimize_with(p, cat, s, &Want::default()).0
}

/// preprocess_minmax_aggregates(): min() and max() as the first values of
/// indexes: that plan, its columns and its cost
fn min_max(input: &Plan, aggs: &[AggSpec], cat: &Catalog, s: &Settings) -> Option<(Plan, usize, f64)> {
    let mut from = input;
    while let Plan::Filter { input, .. } = from {
        from = input;
    }
    // (a table, one with others below it, or a UNION ALL of tables)
    let many = |p: &Plan| matches!(p, Plan::Append(a) if a.joined.is_none() && a.tag == Tag::Oid);
    let fits = match from {
        Plan::SeqScan { table, .. } => cat.scanned(table).is_some(),
        Plan::Project { input, .. } => matches!(&**input, Plan::Append(a) if a.arms),
        p => many(p),
    };
    if !fits || aggs.is_empty() {
        return None;
    }
    let outer = crate::analyze::plan_refs_outer(input, 0) || aggs.iter().any(|a| a.args.iter().any(|x| crate::analyze::expr_refs_outer(x, 0)));
    // (a disabled scan does not win over one that is not)
    if !s.enable.indexscan && s.enable.seqscan {
        return None;
    }
    // (only plans that need no sort)
    let mut s = s.clone();
    s.enable.sort = false;
    let sort_op = |a: &AggSpec| {
        let op = crate::pgcat::data::AGGREGATES.iter().find(|x| x.func == a.def.aggfnoid)?.sortop;
        crate::pgcat::oper_row(op).filter(|o| o.oid < crate::pgcat::FIRST_NORMAL_OID).map(|o| o.name)
    };
    let (mut row, mut cost) = (Vec::new(), s.config.cpu_tuple);
    for a in aggs {
        let [arg] = &a.args[..] else { return None };
        if a.filter.is_some() || !a.order.is_empty() || has_volatile(arg) || has_sublink(arg) {
            return None;
        }
        let max = match sort_op(a)? {
            "<" => false,
            ">" => true,
            _ => return None,
        };
        let there = BExpr::IsNull { expr: Box::new(arg.clone()), negated: true };
        // (each scans a relation of its own)
        fn own(p: &Plan) -> Plan {
            match p {
                Plan::Filter { input, qual } => Plan::Filter { input: Box::new(own(input)), qual: qual.clone() },
                Plan::SeqScan { table, rel } => Plan::SeqScan { table: table.clone(), rel: std::sync::Arc::new((**rel).clone()) },
                Plan::Project { input, exprs } => Plan::Project { input: Box::new(own(input)), exprs: exprs.clone() },
                Plan::Append(a) => {
                    let mut a = a.clone();
                    a.rel = std::sync::Arc::new((*a.rel).clone());
                    a.parts.iter_mut().for_each(|p| p.plan = own(&p.plan));
                    Plan::Append(a)
                }
                p => p.clone(),
            }
        }
        // (build_minmax_path(): the new condition comes first)
        let from = match own(input) {
            Plan::Filter { input, qual } => Plan::Filter { input, qual: BExpr::And(Box::new(there), Box::new(qual)) },
            p => filter(p, vec![there]),
        };
        let rows = Plan::Project { input: Box::new(from), exprs: vec![arg.clone()] };
        let sorted = Plan::Sort { input: Box::new(rows), keys: vec![SortKey { expr: BExpr::Column(0), desc: max, nulls_first: max, collation: Default::default() }], presorted: 0, keep: None };
        let p = Plan::Limit { input: Box::new(sorted), limit: Some(BExpr::Const(Datum::Int8(1))), offset: None };
        let columns = vec![OutputColumn { name: "agg_target".into(), ty: a.result_type.clone(), table_oid: None, attnum: None, collation: Default::default() }];
        let q = Query { plan: p, columns };
        // (one level further down)
        let q = if outer { crate::rewrite::deeper(&q, 1) } else { q };
        let q = optimize_query(q, cat, &s);
        let mut below = &q.plan;
        loop {
            below = match below {
                Plan::Limit { input, .. } | Plan::Project { input, .. } | Plan::Filter { input, .. } | Plan::OneTimeFilter { input, .. } => input,
                Plan::IndexScan { order: ScanOrder::Forward | ScanOrder::Backward, .. } => break,
                Plan::Append(a) if !a.order.is_empty() => break,
                _ => return None,
            };
        }
        cost += crate::explain::estimate(cat, &s, &q.plan, 1).0.total;
        row.push(BExpr::SubLink { kind: SubLinkKind::MinMax, plan: q.into(), test: None, negated: false });
    }
    Some((Plan::ValuesScan { rows: vec![row] }, aggs.len(), cost))
}

/// The rows of `exprs` over those of a plan that only picks columns
fn over(input: Plan, exprs: Vec<BExpr>) -> (Plan, Vec<BExpr>) {
    match input {
        Plan::Project { input, exprs: below } if below.iter().all(|e| matches!(e, BExpr::Column(_))) => {
            let exprs = exprs.iter().map(|e| crate::rewrite::substitute(e, &below)).collect();
            (*input, exprs)
        }
        input => (input, exprs),
    }
}

/// References to whole rows of relations in expressions
fn rows_of<'e>(exprs: impl IntoIterator<Item = &'e BExpr>) -> Vec<BExpr> {
    let mut found = Vec::new();
    for e in exprs {
        e.transform(&mut |x| {
            if matches!(x, BExpr::Row(_, info) if info.typ != 0) {
                found.push(x.clone());
            }
            None
        });
    }
    found
}

/// The columns that expressions read
fn read<'e>(exprs: impl IntoIterator<Item = &'e BExpr>) -> Option<std::collections::BTreeSet<usize>> {
    Some(exprs.into_iter().flat_map(crate::rewrite::row_columns).collect())
}

/// preprocess_limit()
fn rows_wanted(limit: &Option<BExpr>, offset: &Option<BExpr>, outer: f64) -> f64 {
    // None: not known
    let number = |e: &Option<BExpr>| match e.as_ref().map(constant) {
        None | Some(BExpr::Const(Datum::Null)) => Some(-1.0),
        Some(BExpr::Const(d)) => d.as_i64().map(|n| n.max(0) as f64),
        _ => None,
    };
    let own = match (number(limit), number(offset)) {
        (Some(-1.0), _) => return if outer >= 1.0 { number(offset).map_or(0.1, |o| outer + o.max(0.0)) } else { outer },
        (Some(n), Some(o)) => n.max(1.0) + o.max(0.0),
        _ => 0.1,
    };
    if outer > 0.0 && (outer < 1.0) == (own < 1.0) { own.min(outer) } else { own }
}

/// The best plan for `p`, and how far its rows are in the order that is
/// wanted
pub fn optimize_with(p: Plan, cat: &Catalog, s: &Settings, w: &Want) -> (Plan, Sorted) {
    if w.partial {
        // (never chosen)
        let width = width_of(&p).unwrap_or(0);
        return partial_of(p, cat, s, w).unwrap_or_else(|| (Plan::ValuesScan { rows: vec![vec![BExpr::Const(Datum::Null); width]] }, Sorted { disabled: 1 << 20, ..Default::default() }));
    }
    // (the partitions of one table by themselves)
    if s.parallel && w.eager.is_none() && w.picks.is_empty() && w.any == 0 {
        let mut below = &p;
        while let Plan::Filter { input, .. } = below {
            below = input;
        }
        if matches!(below, Plan::Append(a) if a.tag == Tag::Oid && a.joined.is_none() && a.order.is_empty() && a.parallel == 0) {
            let serial = optimize_whole(p.clone(), cat, s, w);
            if crate::explain::estimate(cat, s, &serial.0, 0).0.total <= s.config.parallel_setup && serial.1.disabled == 0 {
                return serial;
            }
            let Some((q, there)) = partial_of(p, cat, s, &Want { partial: true, ..w.clone() }) else { return serial };
            let mut best = better(serial, (gather(q.clone(), None), Sorted { disabled: there.disabled, ..Default::default() }), w, cat, s);
            let plain = |k: &SortKey| crate::parallel::is_safe(&k.expr);
            if !w.order.is_empty() && w.order.iter().all(plain) {
                let presorted = if there.keys == w.order.len() || s.enable.incsort { there.keys } else { 0 };
                let disabled = there.disabled + u32::from(presorted == 0 && !s.enable.sort) + u32::from(!s.enable.gathermerge);
                let q = if there.keys == w.order.len() { q } else { Plan::Sort { input: Box::new(q), keys: w.order.clone(), presorted, keep: kept(&w.columns, &w.order) } };
                best = better(best, (gather(q, Some(w.order.clone())), Sorted { keys: w.order.len(), disabled, ..Default::default() }), w, cat, s);
            }
            return best;
        }
    }
    optimize_whole(p, cat, s, w)
}

/// The best partial path of a scan, a join, or a select list over one
fn partial_of(p: Plan, cat: &Catalog, s: &Settings, w: &Want) -> Option<(Plan, Sorted)> {
    if !s.parallel || matches!(p, Plan::Gather(_)) {
        return None;
    }
    let p = pull_up(move_quals(p));
    if let Some(done) = planner::plan(&p, cat, s, w) {
        return (crate::parallel::planned(&done.0) > 0).then_some(done);
    }
    let Plan::Project { input, exprs } = p else { return None };
    if !exprs.iter().all(crate::parallel::is_safe) {
        return None;
    }
    let order: Vec<SortKey> = w.order.iter().map(|k| SortKey { expr: crate::rewrite::substitute(&k.expr, &exprs), ..k.clone() }).collect();
    let order = if order.iter().all(|k| !has_volatile(&k.expr) && !has_sublink(&k.expr)) { order } else { vec![] };
    let known = !order.is_empty();
    let below = Want { order, any: w.any, whole: w.whole, limit: w.limit, columns: read(&exprs), rows: rows_of(&exprs), picks: w.picks.clone(), eager: None, partial: true };
    let (input, sorted) = partial_of(*input, cat, s, &below)?;
    let (input, exprs) = over(input, exprs);
    Some((Plan::Project { input: Box::new(input), exprs: exprs.into_iter().map(|e| expr(e, cat, s)).collect() }, if known { sorted } else { Sorted { disabled: sorted.disabled, ..Default::default() } }))
}

/// (without looking for workers for the partitions of a table)
pub(crate) fn optimize_whole(p: Plan, cat: &Catalog, s: &Settings, w: &Want) -> (Plan, Sorted) {
    if let Plan::Gather(g) = &p {
        let keys = g.merge.as_ref().map_or(0, |m| w.order.iter().zip(m).take_while(|(x, y)| x == y).count());
        return (p, Sorted { keys, ..Default::default() });
    }
    // (what is planned already stays as it is)
    if matches!(&p, Plan::IndexScan { .. } | Plan::IndexNestLoop { .. } | Plan::PartNestLoop(_)) || matches!(&p, Plan::NestLoop { method, .. } if *method != Method::Auto) {
        return (p, Sorted::default());
    }
    if let Plan::Append(a) = &p
        && (a.joined.is_some() || !a.order.is_empty())
    {
        let keys = w.order.iter().zip(&a.order).take_while(|(x, y)| x == y).count();
        return (p, Sorted { keys, ..Default::default() });
    }
    let p = pull_up(move_quals(p));
    if let Some(done) = planner::plan(&p, cat, s, w) {
        return done;
    }
    if let Some(e) = &w.eager {
        // (has_eager() said that there is one: never chosen)
        let width = width_of(&p).unwrap_or(0) + e.aggs.len();
        return (Plan::ValuesScan { rows: vec![vec![BExpr::Const(Datum::Null); width]] }, Sorted { disabled: 1 << 20, ..Default::default() });
    }
    let p = match p {
        Plan::SubqueryScan { query, rel } => {
            let order = order_of(&query.plan);
            let keys = w.order.iter().zip(&order).take_while(|(a, b)| a == b).count();
            return (Plan::SubqueryScan { query: Box::new(query_for(*query, cat, s, w.limit)), rel }, Sorted { keys, ..Default::default() });
        }
        Plan::Lateral { join, left, right, qual, base, left_width, right_width } => Plan::Lateral {
            join,
            left: bx(*left, cat, s),
            right: bx(*right, cat, s),
            qual: qual.map(|q| expr(q, cat, s)),
            base,
            left_width,
            right_width,
        },
        Plan::NestLoop { join, left, right, qual, left_width, right_width, method } => Plan::NestLoop {
            join,
            left: bx(*left, cat, s),
            right: bx(*right, cat, s),
            qual: qual.map(|q| expr(q, cat, s)),
            left_width,
            right_width,
            method,
        },
        Plan::Filter { input, qual } => return optimize_filter(*input, qual, cat, s, w),
        Plan::OneTimeFilter { input, qual } => {
            let (input, sorted) = optimize_with(*input, cat, s, w);
            return (Plan::OneTimeFilter { input: Box::new(input), qual: expr(qual, cat, s) }, sorted);
        }
        Plan::Agg { input, group_keys, sets, aggs, .. } => return aggregate(*input, group_keys, sets, aggs, cat, s, w),
        Plan::Project { input, exprs } => {
            let sets = exprs.iter().any(BExpr::returns_set);
            let plain = |e: &BExpr| !has_volatile(e) && !has_sublink(e) && !has_set(e);
            // (a set makes several rows of one, in its order)
            let order: Vec<SortKey> = w.order.iter().map(|k| SortKey { expr: crate::rewrite::substitute(&k.expr, &exprs), ..k.clone() }).collect();
            let order = if order.iter().all(|k| plain(&k.expr)) { order } else { vec![] };
            let known = !order.is_empty();
            let below = Want { order, any: w.any, whole: w.whole, limit: if sets && w.limit >= 1.0 { 0.0 } else { w.limit }, columns: read(&exprs), rows: rows_of(&exprs), picks: w.picks.clone(), eager: None, partial: false };
            let (input, sorted) = optimize_with(*input, cat, s, &below);
            // eval_const_expressions() of the select list
            let columns = match &input {
                Plan::Filter { input, .. } => crate::simplify::not_null_columns(input, cat),
                p => crate::simplify::not_null_columns(p, cat),
            };
            let not_null = |c: usize| columns.get(c).copied().unwrap_or(false);
            let (input, exprs) = over(input, exprs.iter().map(|e| crate::simplify::fold(e, &not_null)).collect());
            return (project(input, exprs.into_iter().map(|e| expr(e, cat, s)).collect()), if known { sorted } else { Sorted::default() });
        }
        Plan::WindowAgg { input, mut windows, funcs, .. } => {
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
            return window_agg(*input, windows, funcs, cat, s, w);
        }
        Plan::Unique { input, width } => return distinct(*input, width, cat, s, w),
        Plan::DistinctOn { input, keys, .. } => {
            return distinct_on(*input, keys, cat, s, w);
        }
        Plan::Sort { input, keys, .. } => {
            let sorted = Sorted { keys: keys.iter().zip(&w.order).take_while(|(a, b)| a == b).count(), ..Default::default() };
            let (input, there) = optimize_with(*input, cat, s, &Want { order: keys.clone(), limit: w.limit, columns: w.columns.clone(), ..Want::default() });
            if there.keys == keys.len() {
                return (input, sorted);
            }
            let presorted = (0..there.keys).filter(|k| !there.same.contains(k)).count();
            let keys = keys.into_iter().enumerate().filter(|(i, _)| !there.same.contains(i)).map(|k| k.1);
            let keys: Vec<SortKey> = keys.map(|k| SortKey { expr: expr(k.expr, cat, s), ..k }).collect();
            let keep = kept(&w.columns, &keys);
            return (Plan::Sort { input: Box::new(input), keys, presorted, keep }, sorted);
        }
        Plan::Limit { input, limit, offset } => {
            let (input, sorted) = optimize_with(*input, cat, s, &Want { limit: rows_wanted(&limit, &offset, w.limit), ..w.clone() });
            // limit_needed(): OFFSET 0 only keeps the subquery as it is
            let nothing = |e: &Option<BExpr>, zero: bool| match e.as_ref().map(constant) {
                None | Some(BExpr::Const(Datum::Null)) => true,
                Some(BExpr::Const(d)) => zero && d.as_i64() == Some(0),
                _ => false,
            };
            if nothing(&limit, false) && nothing(&offset, true) {
                return (input, sorted);
            }
            return (Plan::Limit { input: Box::new(input), limit, offset }, sorted);
        }
        Plan::SetOp { op: crate::ast::SetOp::Union, all, left, right, by } => return union(all, *left, *right, by, cat, s, w),
        Plan::SetOp { op, all, left, right, by } => return intersect_except(op, all, *left, *right, by, cat, s, w),
        Plan::Trim { input, width } => {
            let mut below = w.clone();
            below.columns = Some(w.columns.clone().unwrap_or_else(|| (0..width).collect()));
            let (input, sorted) = optimize_with(*input, cat, s, &below);
            return (Plan::Trim { input: Box::new(input), width }, sorted);
        }
        Plan::LockRows { input, marks, alone } => {
            let s = &no_self_joins(s);
            let (input, sorted) = optimize_with(*input, cat, s, &Want { columns: None, ..w.clone() });
            return (Plan::LockRows { input: Box::new(input), marks, alone }, sorted);
        }
        Plan::With { ctes, input } => {
            // (they are planned first: how many rows they have matters to
            // those who read them)
            let mut input = *input;
            let mut ctes = ctes;
            for k in 0..ctes.len() {
                let q = query_for((*ctes[k].query).clone(), cat, s, 0.0);
                let rows = crate::explain::estimate(cat, s, &q.plan, q.columns.len()).0.rows;
                let (id, correlated) = (ctes[k].id, ctes[k].correlated);
                let known = |up: usize, rel: &std::sync::Arc<crate::plan::Rel>| Plan::CteScan { id, up, correlated, rows: Some(rows), rel: rel.clone() };
                input = crate::rewrite::replace_scans(&input, id, &known);
                for c in &mut ctes[k + 1..] {
                    c.query = std::sync::Arc::new(Query { plan: crate::rewrite::replace_scans(&c.query.plan, id, &known), columns: c.query.columns.clone() });
                }
                ctes[k].query = std::sync::Arc::new(q);
            }
            let (input, sorted) = optimize_with(input, cat, s, w);
            return (Plan::With { ctes, input: Box::new(input) }, sorted);
        }
        Plan::RecursiveUnion { id, all, nonrec, rec } => {
            let nonrec = bx(*nonrec, cat, s);
            let width = width_of(&nonrec).unwrap_or(0);
            let rows = crate::explain::estimate(cat, s, &nonrec, width).0.rows;
            WORK_ROWS.with(|w| w.borrow_mut().push(rows));
            let rec = bx(*rec, cat, s);
            WORK_ROWS.with(|w| w.borrow_mut().pop());
            Plan::RecursiveUnion { id, all, nonrec, rec }
        }
        Plan::ValuesScan { rows } => Plan::ValuesScan { rows: rows.into_iter().map(|r| r.into_iter().map(|e| expr(e, cat, s)).collect()).collect() },
        // (one without a partition reads nothing)
        Plan::Append(a) if a.parts.is_empty() => Plan::OneTimeFilter { input: Box::new(Plan::Append(a)), qual: BExpr::Const(Datum::Bool(false)) },
        Plan::Append(mut a) => {
            let width = a.rel.cols.len();
            for p in &mut a.parts {
                let want = Want { limit: w.limit, columns: part_columns(p, width, &w.columns), ..Want::default() };
                // (they are no relations of their own: no Gather below an Append)
                let own = Settings { parallel: s.parallel && matches!(part_scan(&p.plan), Plan::SubqueryScan { .. }), ..s.clone() };
                p.plan = optimize_with(std::mem::replace(&mut p.plan, Plan::Result), cat, &own, &want).0;
            }
            Plan::Append(a)
        }
        other => other,
    };
    (p, Sorted::default())
}

fn part_scan(p: &Plan) -> &Plan {
    match p {
        Plan::Filter { input, .. } | Plan::Project { input, .. } => part_scan(input),
        p => p,
    }
}

/// The columns that a sort by `keys` keeps
fn kept(columns: &Columns, keys: &[SortKey]) -> Kept {
    let mut c = columns.clone()?;
    c.extend(keys.iter().flat_map(|k| crate::rewrite::row_columns(&k.expr)));
    Some(std::sync::Arc::new(c.into_iter().collect()))
}

/// A plan whose rows are in the order `order`, of which the first `any` keys
/// can be in any order (make_ordered_path()), and `exprs` over its rows
struct Ordered {
    plan: Plan,
    exprs: Vec<BExpr>,
    /// the keys it is sorted by, but for those that say nothing
    keys: Vec<usize>,
    disabled: u32,
}

fn in_order(input: Plan, exprs: Vec<BExpr>, order: &[SortKey], w: Want, cat: &Catalog, s: &Settings) -> Ordered {
    let columns = w.columns.clone();
    let (p, there) = optimize_with(input, cat, s, &Want { order: order.to_vec(), whole: true, ..w });
    let new = |k: &usize| !there.same.contains(k) && !matches!(order[*k].expr, BExpr::Const(_)) && !order[..*k].iter().any(|o| o.expr == order[*k].expr);
    let presorted = match there.order {
        Some(_) => there.keys,
        None => (0..there.keys).filter(new).count(),
    };
    let keys: Vec<usize> = there.order.clone().unwrap_or_else(|| (0..order.len()).filter(new).collect());
    let n = exprs.len();
    let all = exprs.into_iter().chain(keys.iter().map(|k| order[*k].expr.clone())).collect();
    // (without expressions the rows are wanted as they are)
    let (p, mut all) = if n > 0 { over(p, all) } else { (p, all) };
    let by = all.split_off(n);
    let mut disabled = there.disabled;
    let mut plan = p;
    if presorted < keys.len() {
        disabled += u32::from(presorted == 0 && !s.enable.sort);
        let by: Vec<SortKey> = keys.iter().zip(by).map(|(k, e)| SortKey { expr: expr(e, cat, s), ..order[*k].clone() }).collect();
        // (what the plan above reads: by its expressions, if there are any)
        let keep = if n > 0 { kept(&read(&all), &by) } else { kept(&columns, &by) };
        plan = Plan::Sort { input: Box::new(plan), keys: by, presorted, keep };
    }
    Ordered { plan, exprs: all, keys, disabled }
}

/// What it costs to have the rows that are wanted, in their order: (nodes
/// that are disabled, startup, total)
fn final_cost(p: &Plan, sorted: &Sorted, w: &Want, cat: &Catalog, s: &Settings) -> (u32, f64, f64) {
    let mut p = p.clone();
    let mut disabled = sorted.disabled;
    if sorted.keys < w.order.len() {
        let there = if s.enable.incsort { sorted.keys } else { 0 };
        let keys: Vec<SortKey> = w.order.iter().enumerate().filter(|(k, _)| !sorted.same.contains(k)).map(|k| k.1.clone()).collect();
        let presorted = (0..there).filter(|k| !sorted.same.contains(k)).count();
        disabled += u32::from(presorted == 0 && !s.enable.sort);
        p = Plan::Sort { input: Box::new(p), keys, presorted, keep: None };
    }
    let mut share = w.limit;
    if w.limit >= 1.0 {
        if !w.whole {
            p = Plan::Limit { input: Box::new(p), limit: Some(BExpr::Const(Datum::Int8(w.limit as i64))), offset: None };
            let c = crate::explain::estimate(cat, s, &p, 0).0;
            return (disabled, c.startup, c.total);
        }
    }
    let c = crate::explain::estimate(cat, s, &p, 0).0;
    if share >= 1.0 {
        share = share / c.rows.max(1.0);
    }
    (disabled, c.startup, if share > 0.0 && share < 1.0 { c.startup + share * (c.total - c.startup) } else { c.total })
}

/// add_path() and get_cheapest_fractional_path(), of the rows sorted (`a`)
/// or in a hash table
fn better(a: (Plan, Sorted), b: (Plan, Sorted), w: &Want, cat: &Catalog, s: &Settings) -> (Plan, Sorted) {
    let (x, y) = (final_cost(&a.0, &a.1, w, cat, s), final_cost(&b.0, &b.1, w, cat, s));
    let first = if x.0 != y.0 { x.0 < y.0 } else { x.2 <= y.2 || (w.limit == 0.0 && x.2 <= y.2 * 1.01 && x.1 <= y.1 * 1.01) };
    if first { a } else { b }
}

/// How far rows that are sorted by the columns `by` are in the order wanted.
/// `one`: columns that have one value
fn order_there(by: &[SortKey], one: &dyn Fn(usize) -> bool, w: &Want) -> Sorted {
    let (mut out, mut next) = (Sorted::default(), 0);
    for (j, k) in w.order.iter().enumerate() {
        if matches!(k.expr, BExpr::Column(c) if one(c)) || by[..next].iter().any(|b| b.expr == k.expr) {
            out.same.push(j);
        } else if by.get(next) == Some(k) {
            next += 1;
        } else {
            break;
        }
        out.keys = j + 1;
    }
    out
}

/// The first `n` columns, as ORDER BY has them (preprocess_groupclause())
fn columns_in_order(n: usize, w: &Want) -> Vec<SortKey> {
    let mut v: Vec<SortKey> = Vec::new();
    for k in &w.order {
        match k.expr {
            BExpr::Column(c) if c < n => {
                if !v.iter().any(|x| x.expr == k.expr) {
                    v.push(k.clone());
                }
            }
            _ => break,
        }
    }
    for c in (0..n).map(BExpr::Column) {
        if !v.iter().any(|x| x.expr == c) {
            // (the direction is that of ORDER BY)
            v.push(w.order.iter().find(|k| k.expr == c).cloned().unwrap_or(SortKey { expr: c, desc: false, nulls_first: false, collation: Default::default() }));
        }
    }
    v
}

fn column(k: &SortKey) -> usize {
    if let BExpr::Column(c) = k.expr { c } else { unreachable!("a column") }
}

/// create_grouping_paths()
fn aggregate(input: Plan, group_keys: Vec<BExpr>, sets: Vec<Vec<usize>>, aggs: Vec<AggSpec>, cat: &Catalog, s: &Settings, w: &Want) -> (Plan, Sorted) {
    // int8inc_support(): count(x) of what is never NULL counts the rows
    let mut aggs = aggs;
    if aggs.iter().any(|a| a.def.aggfnoid == 2147 && !a.distinct && a.order.is_empty()) {
        let columns = crate::simplify::not_null_columns(&input, cat);
        let known = |c: usize| columns.get(c).copied().unwrap_or(false);
        for a in aggs.iter_mut().filter(|a| a.def.aggfnoid == 2147 && !a.distinct && a.order.is_empty()) {
            if a.args.iter().all(|x| crate::simplify::nonnull(x, &known))
                && let Ok(Some(def)) = crate::node_agg::agg_def(2803, &[])
            {
                (a.def, a.args) = (def, vec![]);
            }
        }
    }
    let parts = if s.enable.partwise_agg && sets.is_empty() && !group_keys.is_empty() { by_partition(&input, &group_keys, &aggs, cat, s, w) } else { vec![] };
    let split = if sets.is_empty() { eager(&input, &group_keys, &aggs, cat, s, w) } else { None };
    let shared = if sets.is_empty() { parallel_groups(&input, &group_keys, &aggs, cat, s, w) } else { vec![] };
    let mut best = aggregate_all(input, group_keys, sets, aggs, cat, s, w);
    if let Some(p) = split {
        best = better(best, p, w, cat, s);
    }
    for p in parts {
        best = better(best, p, w, cat, s);
    }
    for p in shared {
        best = if w.limit == 0.0 { cheaper(best, p, w, cat, s) } else { better(best, p, w, cat, s) };
    }
    best
}

/// (groups without aggregates do not show that they are only a part)
fn marked_as(mut p: Plan, split: Split) -> Plan {
    if let Plan::Agg { how, .. } = &mut p {
        how.split = split;
    }
    p
}

/// create_partial_grouping_paths(), gather_grouping_paths(): each worker
/// groups its rows, and the leader takes their groups together
fn parallel_groups(input: &Plan, group_keys: &[BExpr], aggs: &[AggSpec], cat: &Catalog, s: &Settings, w: &Want) -> Vec<(Plan, Sorted)> {
    let n = group_keys.len();
    if !s.parallel || w.partial || w.eager.is_some() || n + aggs.len() == 0 || matches!(input, Plan::Gather(_)) {
        return vec![];
    }
    let splits = |a: &AggSpec| planner::splits(a) && a.def.calls.is_none() && a.args.iter().chain(&a.filter).all(crate::parallel::is_safe);
    if !aggs.iter().all(splits) || !group_keys.iter().all(crate::parallel::is_safe) {
        return vec![];
    }
    let states: Vec<AggSpec> = aggs.iter().map(|a| AggSpec { split: Split::Partial, result_type: crate::node_agg::state_type(&a.def), ..a.clone() }).collect();
    let part = |order: Vec<SortKey>| {
        let (p, there) = aggregate_all(input.clone(), group_keys.to_vec(), vec![], states.clone(), cat, s, &Want { partial: true, picks: w.picks.clone(), order, ..Want::default() });
        (crate::parallel::planned(&p) > 0).then_some((marked_as(p, Split::Partial), there))
    };
    let Some((p, there)) = part(vec![]) else { return vec![] };
    let keys: Vec<BExpr> = (0..n).map(BExpr::Column).collect();
    let finish = |p: Plan, disabled: u32| {
        let (p, sorted) = aggregate_all(p, keys.clone(), vec![], finals(aggs, n, true), cat, s, w);
        (marked_as(p, Split::Final), Sorted { disabled: sorted.disabled + disabled, ..sorted })
    };
    let mut out = vec![finish(gather(p, None), there.disabled)];
    if n > 0 {
        let surplus = useless_keys(input, group_keys, cat);
        let mut order = columns_in_order(n, w);
        order.retain(|k| !surplus.contains(&column(k)));
        if let Some((p, there)) = part(order.clone()) {
            order = order.into_iter().enumerate().filter(|(k, _)| !there.same.contains(k)).map(|k| k.1).collect();
            let presorted = (0..there.keys).filter(|k| !there.same.contains(k)).count();
            let done = presorted == order.len();
            let presorted = if done || s.enable.incsort { presorted } else { 0 };
            let p = if done { p } else { Plan::Sort { input: Box::new(p), keys: order.clone(), presorted, keep: None } };
            if !order.is_empty() {
                out.push(finish(gather(p, Some(order)), there.disabled + u32::from(!done && presorted == 0 && !s.enable.sort) + u32::from(!s.enable.gathermerge)));
            }
        }
    }
    out
}

/// Rows with partial aggregates from below a join: what to ask for, if there
/// is such a plan. The states come after the columns of `input`
fn eager_want(input: &Plan, group_keys: &[BExpr], aggs: &[AggSpec], cat: &Catalog, s: &Settings, w: &Want) -> Option<Want> {
    let (others, own): (Vec<&AggSpec>, Vec<&AggSpec>) = aggs.iter().partition(|a| a.split == Split::Column);
    if !s.enable.eager || group_keys.is_empty() || own.is_empty() || !own.iter().all(|a| planner::splits_small(a)) {
        return None;
    }
    let surplus = useless_keys(input, group_keys, cat);
    let (extra, keys): (Vec<_>, Vec<_>) = group_keys.iter().enumerate().partition(|(k, _)| surplus.contains(k));
    let others = extra.into_iter().map(|k| k.1).chain(others.into_iter().flat_map(|a| &a.args)).cloned().collect();
    let e = planner::Eager { keys: keys.into_iter().map(|k| k.1.clone()).collect(), others, aggs: own.into_iter().cloned().collect() };
    let columns = Some(e.reads().into_iter().collect());
    let w = Want { columns, eager: Some(std::sync::Arc::new(e)), ..w.clone() };
    let plain = pull_up(move_quals(input.clone()));
    planner::has_eager(&plain, cat, s, &Want { columns: w.columns.clone(), eager: w.eager.clone(), picks: w.picks.clone(), ..Want::default() }).then_some(w)
}

/// The aggregates that take in the states that partial ones made: the
/// columns from `next` on
fn finals(aggs: &[AggSpec], mut next: usize, all: bool) -> Vec<AggSpec> {
    let finish = |a: &AggSpec| {
        if a.split == Split::Column && !all {
            return a.clone();
        }
        next += 1;
        let split = if a.split == Split::Column { Split::Column } else { Split::Final };
        AggSpec { split, args: vec![BExpr::Column(next - 1)], filter: None, ..a.clone() }
    };
    aggs.iter().map(finish).collect()
}

/// The aggregation of such rows
fn eager(input: &Plan, group_keys: &[BExpr], aggs: &[AggSpec], cat: &Catalog, s: &Settings, w: &Want) -> Option<(Plan, Sorted)> {
    let width = width_of(input)?;
    let w = eager_want(input, group_keys, aggs, cat, s, w)?;
    Some(aggregate_all(input.clone(), group_keys.to_vec(), vec![], finals(aggs, width, false), cat, s, &w))
}

/// create_partial_grouping_paths() of a partition: groups with the states of
/// their aggregates, in the order that is wanted if that is by keys
fn partial(input: &Plan, group_keys: &[BExpr], aggs: &[AggSpec], cat: &Catalog, s: &Settings, w: &Want) -> (Plan, Sorted) {
    let part = |a: &AggSpec| if a.split == Split::Column { a.clone() } else { AggSpec { split: Split::Partial, result_type: crate::node_agg::state_type(&a.def), ..a.clone() } };
    let mut best = aggregate_all(input.clone(), group_keys.to_vec(), vec![], aggs.iter().map(part).collect(), cat, s, w);
    if let (Some(width), Some(below)) = (width_of(input), eager_want(input, group_keys, aggs, cat, s, w)) {
        let order = w.order.iter().map(|k| SortKey { expr: crate::rewrite::substitute(&k.expr, group_keys), ..k.clone() }).collect();
        let (p, sorted) = optimize_with(input.clone(), cat, s, &Want { order, ..below });
        let mut next = width;
        let states = aggs.iter().map(|a| {
            if a.split == Split::Column {
                return a.args[0].clone();
            }
            next += 1;
            BExpr::Column(next - 1)
        });
        let (p, exprs) = over(p, group_keys.iter().cloned().chain(states).collect());
        best = better(best, (Plan::Project { input: Box::new(p), exprs }, sorted), w, cat, s);
    }
    best.0 = marked_as(best.0, Split::Partial);
    for p in partial_parts(input, group_keys, aggs, cat, s, w) {
        best = better(best, p, w, cat, s);
    }
    best
}

/// The same for all partitions
fn partial_parts(input: &Plan, group_keys: &[BExpr], aggs: &[AggSpec], cat: &Catalog, s: &Settings, w: &Want) -> Vec<(Plan, Sorted)> {
    match parts_of(input, group_keys, aggs, cat, s, w) {
        Some(g) if g.parts.len() > 1 => appended(&g, group_keys.len(), aggs.len(), s, w, &|picks, w| partial(input, group_keys, aggs, cat, s, &Want { picks: w.picks.iter().cloned().chain([picks.clone()]).collect(), ..w.clone() })),
        _ => vec![],
    }
}

fn parts_of(input: &Plan, group_keys: &[BExpr], aggs: &[AggSpec], cat: &Catalog, s: &Settings, w: &Want) -> Option<planner::Grouped> {
    let all: Vec<&BExpr> = group_keys.iter().chain(aggs.iter().flat_map(|a| a.args.iter().chain(&a.filter).chain(a.order.iter().map(|k| &k.expr)))).collect();
    let plain = pull_up(move_quals(input.clone()));
    planner::grouped(&plain, group_keys, cat, s, &Want { columns: read(all.iter().copied()), rows: rows_of(all.iter().copied()), picks: w.picks.clone(), ..Want::default() }).filter(|g| !g.parts.is_empty())
}

/// create_partitionwise_grouping_paths(): each partition's groups by
/// themselves, if no group is in two of them
fn by_partition(input: &Plan, group_keys: &[BExpr], aggs: &[AggSpec], cat: &Catalog, s: &Settings, w: &Want) -> Vec<(Plan, Sorted)> {
    let n = group_keys.len();
    let Some(g) = parts_of(input, group_keys, aggs, cat, s, w) else { return vec![] };
    if !g.full {
        // PARTITIONWISE_AGGREGATE_PARTIAL: finished above all of them
        if !aggs.iter().all(|a| a.split == Split::Column || planner::splits(a)) {
            return vec![];
        }
        let keys: Vec<BExpr> = (0..n).map(BExpr::Column).collect();
        let finish = |p: Plan| aggregate_all(p, keys.clone(), vec![], finals(aggs, n, true), cat, s, w);
        // (in the order of the keys, too)
        let order = columns_in_order(n, w);
        let sorted = partial_parts(input, group_keys, aggs, cat, s, &Want { picks: w.picks.clone(), order, ..Want::default() });
        return sorted.into_iter().map(|p| finish(p.0)).map(|(p, there)| (marked_as(p, Split::Final), there)).collect();
    }
    let of = |picks: &planner::Picks, w: &Want| {
        let picks = w.picks.iter().cloned().chain([picks.clone()]).collect();
        aggregate(input.clone(), group_keys.to_vec(), vec![], aggs.to_vec(), cat, s, &Want { picks, ..w.clone() })
    };
    if let [one] = &g.parts[..] {
        return vec![of(one, w)];
    }
    appended(&g, n, aggs.len(), s, w, &of)
}

/// add_paths_to_append_rel(), of what `of` makes of each partition: `n` keys
/// and the results of `aggs` aggregates
fn appended(g: &planner::Grouped, n: usize, aggs: usize, s: &Settings, w: &Want, of: &dyn Fn(&planner::Picks, &Want) -> (Plan, Sorted)) -> Vec<(Plan, Sorted)> {
    let width = n + aggs;
    let append = |plans: Vec<Plan>, order: Vec<SortKey>| {
        let mut parts = Vec::new();
        for plan in plans {
            // accumulate_append_subpath()
            match plan {
                Plan::Append(a) if a.joined.as_ref().is_some_and(|j| j.groups) => parts.extend(a.parts),
                plan => parts.push(AppendPart { plan, oid: 0, map: None, key: vec![] }),
            }
        }
        let joined = Joined { set: false, tables: g.tables.clone(), columns: vec![], order: vec![], groups: true };
        let rel = Rel { cols: vec![(String::new(), DataType::Text); width], ..Default::default() };
        let merge = !order.is_empty();
        Plan::Append(Box::new(Append { parts, rel: std::sync::Arc::new(rel), tag: Tag::Oid, steps: vec![], removed: 0, joined: Some(Box::new(joined)), order, merge, within: false, arms: false, parallel: 0, alone: 0, places: vec![] }))
    };
    let cheapest: Vec<(Plan, Sorted)> = g.parts.iter().map(|p| of(p, &Want { picks: w.picks.clone(), limit: if w.limit < 1.0 { w.limit } else { 0.0 }, ..Want::default() })).collect();
    let mut out = Vec::new();
    // (add_paths_to_append_rel(): an order that one of them has)
    let keys: Vec<SortKey> = w.order.iter().take_while(|k| matches!(k.expr, BExpr::Column(c) if c < n)).cloned().collect();
    if !keys.is_empty() && keys.len() == w.order.len() {
        let sorted: Vec<(Plan, Sorted)> = g.parts.iter().map(|p| of(p, &Want { picks: w.picks.clone(), order: keys.clone(), limit: w.limit, ..Want::default() })).collect();
        if sorted.iter().any(|p| p.1.keys == keys.len()) {
            let disabled = sorted.iter().map(|p| p.1.disabled).sum();
            let same = sorted[0].1.same.clone();
            let by: Vec<SortKey> = keys.iter().enumerate().filter(|(k, _)| !same.contains(k)).map(|k| k.1.clone()).collect();
            let plans = sorted
                .into_iter()
                .map(|(p, there)| {
                    if there.keys == keys.len() {
                        return p;
                    }
                    let presorted = if s.enable.incsort { (0..there.keys).filter(|k| !same.contains(k)).count() } else { 0 };
                    Plan::Sort { input: Box::new(p), keys: by.clone(), presorted, keep: None }
                })
                .collect();
            out.push((append(plans, by), Sorted { keys: keys.len(), same, order: None, disabled }));
        }
    }
    let disabled = cheapest.iter().map(|p| p.1.disabled).sum();
    let same = cheapest[0].1.same.clone();
    out.push((append(cheapest.into_iter().map(|p| p.0).collect(), vec![]), Sorted { disabled, same: if w.order.is_empty() { vec![] } else { same }, ..Default::default() }));
    out
}

fn aggregate_all(input: Plan, group_keys: Vec<BExpr>, sets: Vec<Vec<usize>>, aggs: Vec<AggSpec>, cat: &Catalog, s: &Settings, w: &Want) -> (Plan, Sorted) {
    let n = group_keys.len();
    // create_degenerate_grouping_paths(): one row, whatever the input has
    if n == 0 && sets.is_empty() && aggs.is_empty() {
        return (Plan::ValuesScan { rows: vec![vec![]] }, Sorted { keys: w.order.len(), ..Default::default() });
    }
    let surplus = if sets.is_empty() { useless_keys(&input, &group_keys, cat) } else { vec![] };
    let first = if n == 0 && sets.is_empty() && !w.partial && aggs.iter().all(|a| a.split == Split::Simple) { min_max(&input, &aggs, cat, s) } else { None };
    let mut all: Vec<BExpr> = group_keys.clone();
    for a in &aggs {
        all.extend(a.args.iter().chain(&a.filter).chain(a.order.iter().map(|k| &k.expr)).cloned());
    }
    let mut columns = read(&all);
    if let (Some(c), Some(e)) = (&mut columns, &w.eager) {
        c.extend(e.reads());
    }
    let rows = rows_of(&all);
    let make = |input: Plan, all: Vec<BExpr>, sets: Vec<Vec<usize>>, how: Grouping| {
        let mut all = all.into_iter().map(|e| expr(e, cat, s));
        let mut next = || all.next().expect("as many as before");
        let group_keys = (0..n).map(|_| next()).collect();
        let mut aggs = aggs.clone();
        for a in &mut aggs {
            a.direct.iter_mut().for_each(|x| *x = expr(x.clone(), cat, s));
            a.args.iter_mut().for_each(|x| *x = next());
            a.filter.iter_mut().for_each(|x| *x = next());
            a.order.iter_mut().for_each(|k| k.expr = next());
        }
        Plan::Agg { sets, input: Box::new(input), group_keys, aggs, how }
    };
    // what aggregates with ORDER BY or DISTINCT want after the keys
    // (adjust_group_pathkeys_for_groupagg())
    let more: Vec<SortKey> = match sets.is_empty() {
        true => crate::exec::presorted_aggregates(&group_keys, &aggs).0.iter().filter(|k| !group_keys.contains(k.expr)).map(|k| SortKey { expr: k.expr.clone(), desc: k.desc, nulls_first: k.nulls_first, collation: Default::default() }).collect(),
        false => vec![],
    };
    let ordered = sets.is_empty() && aggs.iter().any(|a| a.distinct || !a.order.is_empty());
    let cheapest = |input: Plan| {
        let (input, there) = optimize_with(input, cat, s, &Want { columns: columns.clone(), rows: rows.clone(), picks: w.picks.clone(), eager: w.eager.clone(), partial: w.partial, ..Want::default() });
        let (input, all) = over(input, all.clone());
        (input, all, there.disabled)
    };
    if !sets.is_empty() || (n == 0 && more.is_empty()) {
        let (input, all, disabled) = cheapest(input);
        if w.partial {
            return (make(input, all, sets, Grouping::default()), Sorted { disabled, ..Default::default() });
        }
        let plan = make(input, all, sets, Grouping::default());
        return match first {
            Some((p, n, cost)) if cost < crate::explain::estimate(cat, s, &plan, n).0.total => (p, Sorted::default()),
            _ => (plan, Sorted::default()),
        };
    }
    let mut by = columns_in_order(n, w);
    by.retain(|k| !surplus.contains(&column(k)));
    let order: Vec<SortKey> = by.iter().map(|k| SortKey { expr: group_keys[column(k)].clone(), ..k.clone() }).chain(more).collect();
    let hashed = if ordered { None } else { Some(cheapest(input.clone())) };
    // (the groups come one after the other: LIMIT can stop early)
    let mut limit = 0.0;
    if w.limit > 0.0 && w.order.iter().all(|k| matches!(k.expr, BExpr::Column(c) if c < n)) {
        limit = w.limit;
        if limit >= 1.0 {
            limit = match &hashed {
                Some((input, all, _)) => {
                    let p = make(input.clone(), all.clone(), vec![], Grouping::default());
                    (limit / crate::explain::estimate(cat, s, &p, 0).0.rows.max(1.0)).min(0.999)
                }
                None => 0.0,
            };
        }
    }
    let any = if s.enable.groupkeys { by.len() } else { 0 };
    let sort = |any: usize| {
        let o = in_order(input.clone(), all.clone(), &order, Want { any, limit, columns: columns.clone(), rows: rows.clone(), picks: w.picks.clone(), eager: w.eager.clone(), partial: w.partial, ..Want::default() }, cat, s);
        let keys = |list: &[usize]| list.iter().filter(|k| **k < by.len()).map(|k| column(&by[*k])).collect::<Vec<usize>>();
    let own = keys(&o.keys);
    let there: Vec<SortKey> = o.keys.iter().filter(|k| **k < by.len()).map(|k| by[*k].clone()).collect();
    let sorted = Sorted { disabled: o.disabled, ..order_there(&there, &|c| c < n && !own.contains(&c) && !surplus.contains(&c), w) };
        let plan = make(o.plan, o.exprs, vec![], Grouping { sorted: true, by: Some(own.clone()), split: Split::Simple });
        ((plan, sorted), own, o.keys.is_sorted())
    };
    let (mut a, own, plain) = sort(any);
    if !plain && !w.order.is_empty() {
        // (in the order of the query, too)
        a = better(sort(0).0, a, w, cat, s);
    }
    let Some((input, all, disabled)) = hashed else { return a };
    let plain: Vec<usize> = by.iter().map(column).filter(|c| own.contains(c)).collect();
    let b = make(input, all, vec![], Grouping { sorted: false, by: Some(plain), split: Split::Simple });
    // (a key that is equal to another one is no key to sort by)
    let same = (0..w.order.len()).filter(|k| matches!(w.order[*k].expr, BExpr::Column(c) if c < n && !own.contains(&c) && !surplus.contains(&c))).collect();
    better(a, (b, Sorted { disabled: disabled + u32::from(!s.enable.hashagg), same, ..Default::default() }), w, cat, s)
}

/// remove_useless_groupby_columns(): the keys that depend on others, which
/// are the columns of a unique index
fn useless_keys(input: &Plan, keys: &[BExpr], cat: &Catalog) -> Vec<usize> {
    // the relation that a column is of, its place there, and can an outer
    // join make it NULL?
    fn origin(p: &Plan, c: usize) -> Option<(*const Plan, &str, usize, bool)> {
        match p {
            Plan::SeqScan { table, .. } => Some((p, table, c, false)),
            Plan::Append(a) => Some((p, &a.rel.name, c, false)),
            Plan::Filter { input, .. } | Plan::OneTimeFilter { input, .. } => origin(input, c),
            Plan::Project { input, exprs } => match exprs.get(c)? {
                BExpr::Column(c) => origin(input, *c),
                _ => None,
            },
            Plan::NestLoop { join, left, right, left_width, .. } => {
                let (o, nulled) = if c < *left_width { (origin(left, c)?, matches!(join, JoinType::Right | JoinType::Full)) } else { (origin(right, c - left_width)?, matches!(join, JoinType::Left | JoinType::Full)) };
                Some((o.0, o.1, o.2, o.3 || nulled))
            }
            Plan::SubqueryScan { query, .. } if crate::explain::is_simple(&query.plan) => origin(&query.plan, c),
            _ => None,
        }
    }
    let mut out = Vec::new();
    if keys.len() < 2 {
        return out;
    }
    let found: Vec<_> = keys.iter().map(|k| if let BExpr::Column(c) = k { origin(input, *c) } else { None }).collect();
    for (i, f) in found.iter().enumerate() {
        let Some((rel, table, ..)) = f else { continue };
        if found[..i].iter().flatten().any(|o| o.0 == *rel) {
            continue;
        }
        let Some(t) = cat.tables.get(*table) else { continue };
        // (a table that others inherit from has their rows, too)
        if t.partition_by.is_none() && is_append(input, *rel) {
            continue;
        }
        let own: Vec<(usize, usize, bool)> = found.iter().enumerate().filter_map(|(k, o)| o.filter(|o| o.0 == *rel).map(|o| (k, o.2, o.3))).collect();
        let nulled = own.iter().any(|o| o.2);
        let columns: std::collections::BTreeSet<usize> = own.iter().map(|o| o.1).collect();
        if columns.len() < 2 {
            continue;
        }
        let pk = t.unique.iter().find(|u| u.primary && !u.deferrable).and(t.pk_columns()).map(|c| (c.to_vec(), false));
        let deferred = |i: &crate::catalog::Index| t.unique.iter().any(|u| u.name == i.name && u.deferrable);
        let others = t.indexes.iter().filter(|i| i.unique && i.plain() && !deferred(i)).map(|i| (i.columns.clone(), i.more.as_ref().is_some_and(|m| m.nulls_not_distinct)));
        let mut best: Option<Vec<usize>> = None;
        for (c, same) in pk.into_iter().chain(others) {
            let sure = |c: &usize| (same && !nulled) || t.columns[*c].never_null();
            if !c.is_empty() && c.len() < columns.len() && c.iter().all(|c| columns.contains(c) && sure(c)) && best.as_ref().is_none_or(|b| c.len() < b.len()) {
                best = Some(c);
            }
        }
        if let Some(b) = best {
            out.extend(own.iter().filter(|o| !b.contains(&o.1)).map(|o| o.0));
        }
    }
    out
}

/// The Append nodes that a plan reads
pub fn append_of<'p>(p: &'p Plan, out: &mut Vec<&'p Append>) {
    match p {
        Plan::Append(a) => out.push(a),
        Plan::Filter { input, .. } | Plan::OneTimeFilter { input, .. } | Plan::Project { input, .. } => append_of(input, out),
        _ => {}
    }
}

/// Is this node of the plan an Append?
fn is_append(p: &Plan, node: *const Plan) -> bool {
    if std::ptr::eq(p, node) {
        return matches!(p, Plan::Append(_));
    }
    match p {
        Plan::Filter { input, .. } | Plan::OneTimeFilter { input, .. } | Plan::Project { input, .. } => is_append(input, node),
        Plan::NestLoop { left, right, .. } => is_append(left, node) || is_append(right, node),
        Plan::SubqueryScan { query, .. } => is_append(&query.plan, node),
        _ => false,
    }
}

/// create_distinct_paths()
fn distinct(input: Plan, width: usize, cat: &Catalog, s: &Settings, w: &Want) -> (Plan, Sorted) {
    let mut best = distinct_of(input.clone(), width, cat, s, w);
    // create_partial_distinct_paths()
    if !s.parallel || w.partial || matches!(input, Plan::Gather(_)) || matches!(best.0, Plan::Limit { .. }) {
        return best;
    }
    let part = |order: Vec<SortKey>| {
        let (p, there) = distinct_of(input.clone(), width, cat, s, &Want { partial: true, order, ..Want::default() });
        (crate::parallel::planned(&p) > 0 && !matches!(p, Plan::Limit { .. })).then_some((p, there))
    };
    let Some((p, there)) = part(vec![]) else { return best };
    let finish = |p: Plan, disabled: u32| {
        let (p, sorted) = distinct_of(p, width, cat, s, w);
        (p, Sorted { disabled: sorted.disabled + disabled, ..sorted })
    };
    best = better(best, finish(gather(p, None), there.disabled), w, cat, s);
    let order = columns_in_order(width, w);
    if let Some((p, there)) = part(order.clone()) {
        let order: Vec<SortKey> = order.into_iter().enumerate().filter(|(k, _)| !there.same.contains(k)).map(|k| k.1).collect();
        let presorted = (0..there.keys).filter(|k| !there.same.contains(k)).count();
        let done = presorted == order.len();
        let presorted = if done || s.enable.incsort { presorted } else { 0 };
        let p = if done { p } else { Plan::Sort { input: Box::new(p), keys: order.clone(), presorted, keep: None } };
        let disabled = there.disabled + u32::from(!done && presorted == 0 && !s.enable.sort) + u32::from(!s.enable.gathermerge);
        best = better(best, finish(gather(p, Some(order)), disabled), w, cat, s);
    }
    best
}

fn distinct_of(input: Plan, width: usize, cat: &Catalog, s: &Settings, w: &Want) -> (Plan, Sorted) {
    let order = columns_in_order(width, w);
    let hashed = optimize_with(input.clone(), cat, s, &Want { partial: w.partial, ..Want::default() });
    let mut limit = 0.0;
    if w.limit > 0.0 && w.order.iter().all(|k| matches!(k.expr, BExpr::Column(c) if c < width)) {
        limit = w.limit;
        if limit >= 1.0 {
            let p = Plan::Unique { input: Box::new(hashed.0.clone()), width };
            limit = (limit / crate::explain::estimate(cat, s, &p, 0).0.rows.max(1.0)).min(0.999);
        }
    }
    let any = if s.enable.distinctkeys { width } else { 0 };
    let sort = |any: usize| {
        let o = in_order(input.clone(), vec![], &order, Want { any, limit, partial: w.partial, ..Want::default() }, cat, s);
    let own: Vec<usize> = o.keys.iter().map(|k| column(&order[*k])).collect();
    let there: Vec<SortKey> = o.keys.iter().map(|k| order[*k].clone()).collect();
        let sorted = Sorted { disabled: o.disabled, ..order_there(&there, &|c| c < width && !own.contains(&c), w) };
        ((Plan::DistinctOn { input: Box::new(o.plan), keys: own.clone(), sorted: true }, sorted), own, o.keys.is_sorted())
    };
    let (mut a, own, plain) = sort(any);
    if own.is_empty() && width > 0 {
        // all rows are the same
        let sorted = Sorted { keys: w.order.len(), ..Default::default() };
        return (Plan::Limit { input: Box::new(hashed.0), limit: Some(BExpr::Const(Datum::Int8(1))), offset: None }, sorted);
    }
    if !plain && !w.order.is_empty() {
        a = better(sort(0).0, a, w, cat, s);
    }
    if !s.enable.hashagg {
        return a;
    }
    let b = Plan::Unique { input: Box::new(hashed.0), width };
    better(a, (b, Sorted { disabled: hashed.1.disabled, ..Default::default() }), w, cat, s)
}

/// Which columns of a subquery are constants?
fn constant_columns(p: &Plan) -> Vec<usize> {
    match p {
        Plan::Project { exprs, .. } => exprs.iter().enumerate().filter(|(_, e)| is_const(e) || matches!(e, BExpr::ArrayCons { items, .. } if items.iter().all(is_const)) || matches!(constant(e), BExpr::Const(_)) || matches!(e, BExpr::Row(..) if e.columns_used().is_some_and(|c| c.is_empty()))).map(|e| e.0).collect(),
        Plan::Trim { input, .. } | Plan::Sort { input, .. } | Plan::Limit { input, .. } => constant_columns(input),
        _ => vec![],
    }
}

/// add_path() of two with the same order: compare_path_costs_fuzzily()
fn cheaper(a: (Plan, Sorted), b: (Plan, Sorted), w: &Want, cat: &Catalog, s: &Settings) -> (Plan, Sorted) {
    let (x, y) = (final_cost(&a.0, &a.1, w, cat, s), final_cost(&b.0, &b.1, w, cat, s));
    let less = |x: f64, y: f64| y > x * 1.01;
    let first = if x.0 != y.0 {
        x.0 < y.0
    } else if less(x.2, y.2) || less(y.2, x.2) {
        x.2 < y.2
    } else if less(x.1, y.1) || less(y.1, x.1) {
        x.1 < y.1
    } else {
        x.2 <= y.2
    };
    if first { a } else { b }
}

/// generate_union_paths()
#[allow(clippy::too_many_arguments)]
fn union(all: bool, left: Plan, right: Plan, by: SetBy, cat: &Catalog, s: &Settings, w: &Want) -> (Plan, Sorted) {
    use crate::ast::SetOp::Union;
    // plan_union_children()
    fn arms(p: Plan, top: bool, out: &mut Vec<Plan>) {
        // (a chain of three is a subquery with two of them)
        fn chained(p: &Plan, top: bool) -> bool {
            match p {
                Plan::SetOp { op: Union, all, .. } => *all == top,
                Plan::Project { input, exprs } => exprs.iter().enumerate().all(|(i, e)| *e == BExpr::Column(i)) && matches!(&**input, Plan::SubqueryScan { query, rel } if rel.alias == "*SELECT*" && query.columns.len() == exprs.len() && chained(&query.plan, top)),
                _ => false,
            }
        }
        match p {
            Plan::Project { input, exprs } if chained(&Plan::Project { input: input.clone(), exprs: exprs.clone() }, top) => {
                let Plan::SubqueryScan { query, .. } = *input else { unreachable!("tested") };
                arms(query.plan, top, out)
            }
            Plan::SetOp { op: Union, all, left, right, .. } if all || all == top => {
                arms(*left, top, out);
                arms(*right, top, out);
            }
            p => out.push(p),
        }
    }
    let mut parts = Vec::new();
    arms(left, all, &mut parts);
    arms(right, all, &mut parts);
    let below = Want { limit: if all { w.limit } else { 0.0 }, ..Want::default() };
    let cheapest: Vec<(Plan, Sorted)> = parts.iter().map(|p| optimize_with(p.clone(), cat, s, &below)).collect();
    // (is_dummy_rel(): arms without rows are left out)
    fn dummy(p: &Plan) -> bool {
        match p {
            Plan::Project { input, .. } | Plan::Filter { input, .. } | Plan::Trim { input, .. } => dummy(input),
            Plan::OneTimeFilter { qual, .. } => *qual == BExpr::Const(Datum::Bool(false)),
            _ => false,
        }
    }
    let live: Vec<bool> = cheapest.iter().map(|p| !dummy(&p.0)).collect();
    let count = live.iter().filter(|l| **l).count();
    let (cheapest, parts): (Vec<(Plan, Sorted)>, Vec<Plan>) = match count {
        1 if all => {
            let i = live.iter().position(|l| *l).expect("counted");
            return optimize_with(parts.swap_remove(i), cat, s, w);
        }
        n if n < 2 => (cheapest, parts),
        _ => cheapest.into_iter().zip(parts).zip(&live).filter(|p| *p.1).map(|p| p.0).unzip(),
    };
    let disabled: u32 = cheapest.iter().map(|p| p.1.disabled).sum();
    let shared = union_of_partial(&parts, by.width, cat, s, w);
    let mut chain = cheapest.into_iter().map(|p| p.0);
    let first = chain.next().expect("two at least");
    let n = parts.len();
    let chain = |last: bool| chain.clone().enumerate().fold(first.clone(), |left, (i, right)| Plan::SetOp { op: Union, all: last || i + 2 < n, left: Box::new(left), right: Box::new(right), by });
    // a Merge Append of all, and does one of them have the order anyway?
    let merged = |order: &[SortKey]| {
        let of = |p: &Plan| in_order(p.clone(), vec![], order, below.clone(), cat, s);
        let parts: Vec<Ordered> = parts.iter().map(of).collect();
        let there = parts.iter().any(|p| !matches!(&p.plan, Plan::Sort { presorted: 0, .. }));
        let whole = parts.iter().all(|p| p.keys.len() == order.len());
        let disabled = parts.iter().map(|p| p.disabled).sum::<u32>();
        let parts = parts.into_iter().map(|p| AppendPart { plan: p.plan, oid: 0, map: None, key: vec![] }).collect();
        let joined = Joined { set: true, tables: vec![], columns: vec![], order: vec![], groups: false };
        let rel = Rel { cols: vec![(String::new(), DataType::Text); by.width], ..Default::default() };
        let p = Append { parts, rel: std::sync::Arc::new(rel), tag: Tag::Oid, steps: vec![], removed: 0, joined: Some(Box::new(joined)), order: order.to_vec(), merge: true, within: false, arms: false, parallel: 0, alone: 0, places: vec![] };
        (Plan::Append(Box::new(p)), disabled, there, whole)
    };
    if all {
        let mut plain = (chain(true), Sorted { disabled, ..Default::default() });
        if let Some(p) = shared {
            plain = cheaper(plain, p, &Want { limit: w.limit, ..Want::default() }, cat, s);
        }
        if w.order.is_empty() || !w.order.iter().all(|k| matches!(k.expr, BExpr::Column(c) if c < by.width)) {
            return plain;
        }
        // (generate_orderedappend_paths())
        let (p, disabled, there, _) = merged(&w.order);
        return if there { better((p, Sorted { keys: w.order.len(), disabled, ..Default::default() }), plain, w, cat, s) } else { plain };
    }
    let hashed = (chain(false), Sorted { disabled: disabled + u32::from(!s.enable.hashagg), ..Default::default() });
    if !by.sort {
        return hashed;
    }
    let order: Vec<SortKey> = (0..by.width).map(|c| SortKey { expr: BExpr::Column(c), desc: false, nulls_first: false, collation: Default::default() }).collect();
    let once = |p: Plan, disabled: u32| (Plan::DistinctOn { input: Box::new(p), keys: (0..by.width).collect(), sorted: true }, Sorted { disabled, ..order_there(&order, &|_| false, w) });
    let sort = Plan::Sort { input: Box::new(chain(true)), keys: order.clone(), presorted: 0, keep: None };
    let mut sorted = once(sort, disabled + u32::from(!s.enable.sort));
    // (a column with one value has no place in the order of a subquery)
    if parts.iter().all(|p| constant_columns(p).is_empty())
        && let (merge, there, _, true) = merged(&order)
    {
        sorted = cheaper(sorted, once(merge, there), w, cat, s);
    }
    let mut best = if by.hash { better(sorted, hashed, w, cat, s) } else { sorted };
    if let Some((p, there)) = shared {
        let keys: Vec<usize> = (0..by.width).collect();
        let sort = Plan::Sort { input: Box::new(p.clone()), keys: order.clone(), presorted: 0, keep: None };
        best = cheaper(best, once(sort, there.disabled + u32::from(!s.enable.sort)), w, cat, s);
        if by.hash {
            let disabled = there.disabled + u32::from(!s.enable.hashagg);
            best = cheaper(best, (Plan::DistinctOn { input: Box::new(p), keys, sorted: false }, Sorted { disabled, ..Default::default() }), w, cat, s);
        }
    }
    best
}

/// The partial paths of generate_union_paths(): each worker takes a part of
/// the rows of all
fn union_of_partial(parts: &[Plan], width: usize, cat: &Catalog, s: &Settings, w: &Want) -> Option<(Plan, Sorted)> {
    if !s.parallel || w.partial {
        return None;
    }
    // (SS_charge_for_initplans(): these belong to the plan that has them)
    if parts.iter().any(crate::parallel::has_init_plans) {
        return None;
    }
    let below = Want { partial: true, ..Want::default() };
    let all: Vec<(Plan, Sorted)> = parts.iter().map(|p| partial_of(p.clone(), cat, s, &below)).collect::<Option<_>>()?;
    let disabled = all.iter().map(|p| p.1.disabled).sum();
    let mut workers = all.iter().map(|p| crate::parallel::planned(&p.0)).max()?;
    if s.enable.parallel_append {
        workers = workers.max(usize::BITS - all.len().leading_zeros()).min(s.config.workers);
    }
    let parts = all.into_iter().map(|p| AppendPart { plan: p.0, oid: 0, map: None, key: vec![] }).collect();
    let joined = Joined { set: true, tables: vec![], columns: vec![], order: vec![], groups: false };
    let rel = Rel { cols: vec![(String::new(), DataType::Text); width], ..Default::default() };
    let parallel = if s.enable.parallel_append { workers } else { 0 };
    let p = Append { parts, rel: std::sync::Arc::new(rel), tag: Tag::Oid, steps: vec![], removed: 0, joined: Some(Box::new(joined)), order: vec![], merge: false, within: false, arms: false, parallel, alone: 0, places: vec![] };
    Some((gather(Plan::Append(Box::new(p)), None), Sorted { disabled, ..Default::default() }))
}

/// generate_nonunion_paths()
#[allow(clippy::too_many_arguments)]
fn intersect_except(op: crate::ast::SetOp, all: bool, left: Plan, right: Plan, by: SetBy, cat: &Catalog, s: &Settings, w: &Want) -> (Plan, Sorted) {
    let arm = |p: &Plan| optimize_with(p.clone(), cat, s, &Want::default());
    let make = |l: Plan, r: Plan, sorted: bool| Plan::SetOp { op, all, left: Box::new(l), right: Box::new(r), by: SetBy { sorted, ..by } };
    let (mut l, mut r) = ((arm(&left), left), (arm(&right), right));
    // (the side with fewer groups comes first)
    if op == crate::ast::SetOp::Intersect && crate::explain::set_op_swaps(cat, s, &make(l.0.0.clone(), r.0.0.clone(), false)) {
        std::mem::swap(&mut l, &mut r);
    }
    let hashed = (make(l.0.0, r.0.0, false), Sorted { disabled: l.0.1.disabled + r.0.1.disabled + u32::from(!s.enable.hashagg), ..Default::default() });
    if !by.sort {
        return hashed;
    }
    let order: Vec<SortKey> = (0..by.width).map(|c| SortKey { expr: BExpr::Column(c), desc: false, nulls_first: false, collation: Default::default() }).collect();
    let side = |p: Plan| {
        let fixed = constant_columns(&p);
        let order: Vec<SortKey> = order.iter().enumerate().filter(|(i, _)| !fixed.contains(i)).map(|k| k.1.clone()).collect();
        let o = in_order(p.clone(), vec![], &order, Want::default(), cat, s);
        if o.keys.len() == order.len() {
            return o;
        }
        let (plan, there) = optimize_with(p, cat, s, &Want::default());
        Ordered { plan: Plan::Sort { input: Box::new(plan), keys: order, presorted: 0, keep: None }, exprs: vec![], keys: vec![], disabled: there.disabled + u32::from(!s.enable.sort) }
    };
    let (l, r) = (side(l.1), side(r.1));
    let sorted = (make(l.plan, r.plan, true), Sorted { disabled: l.disabled + r.disabled, ..order_there(&order, &|_| false, w) });
    if by.hash { better(sorted, hashed, w, cat, s) } else { sorted }
}

/// create_distinct_paths() for DISTINCT ON
fn distinct_on(input: Plan, keys: Vec<usize>, cat: &Catalog, s: &Settings, w: &Want) -> (Plan, Sorted) {
    let (input, own) = match input {
        Plan::Sort { input, keys, .. } => (*input, keys),
        input => (input, vec![]),
    };
    // (what ORDER BY does not say comes after it)
    let mut order = own.clone();
    for k in &keys {
        if !order.iter().any(|o| o.expr == BExpr::Column(*k)) {
            order.push(SortKey { expr: BExpr::Column(*k), desc: false, nulls_first: false, collation: Default::default() });
        }
    }
    let on = |k: &SortKey| matches!(k.expr, BExpr::Column(c) if keys.contains(&c));
    let n = order.iter().take_while(|k| on(k)).count();
    let columns: Columns = w.columns.as_ref().map(|c| c.iter().chain(&keys).copied().chain(order.iter().flat_map(|k| crate::rewrite::row_columns(&k.expr))).collect());
    let sort = |any: usize| {
        let o = in_order(input.clone(), vec![], &order, Want { any, limit: if w.limit > 0.0 && w.limit < 1.0 { w.limit } else { 0.0 }, columns: columns.clone(), ..Want::default() }, cat, s);
        let there: Vec<SortKey> = o.keys.iter().filter(|k| on(&order[**k])).map(|k| order[*k].clone()).collect();
        let left: Vec<usize> = there.iter().map(column).collect();
        let is = |w: &Want| Sorted { disabled: o.disabled, ..order_there(&there, &|c| keys.contains(&c) && !left.contains(&c), w) };
        let below = Want { order: own.clone(), limit: w.limit, whole: w.whole, ..Want::default() };
        // (the rows come out in the whole order, as the query has it)
        let sorted = if o.keys.is_sorted() { Sorted { keys: own.len(), disabled: o.disabled, ..Default::default() } } else { is(&below) };
        let plan = match left.is_empty() {
            // all are the same
            true => Plan::Limit { input: Box::new(o.plan), limit: Some(BExpr::Const(Datum::Int8(1))), offset: None },
            false => Plan::DistinctOn { input: Box::new(o.plan), keys: left, sorted: true },
        };
        ((plan, sorted), below, o.keys.is_sorted())
    };
    let any = if s.enable.distinctkeys { n } else { 0 };
    let (mut a, below, plain) = sort(any);
    if !plain {
        a = better(sort(0).0, a, &below, cat, s);
    }
    let (mut p, sorted) = a;
    if sorted.keys < own.len() {
        p = Plan::Sort { input: Box::new(p), keys: own.clone(), presorted: if s.enable.incsort { sorted.keys } else { 0 }, keep: None };
    }
    (p, Sorted { keys: own.iter().zip(&w.order).take_while(|(a, b)| a == b).count(), ..Default::default() })
}

/// create_window_paths()
fn window_agg(input: Plan, windows: Vec<WindowClause>, funcs: Vec<WinFunc>, cat: &Catalog, s: &Settings, w: &Want) -> (Plan, Sorted) {
    // make_pathkeys_for_window(): a column of which there is one value says
    // nothing
    let mut windows = windows;
    if let Plan::Filter { qual, .. } = &input {
        let one = |e: &BExpr| {
            conjuncts(qual).into_iter().any(|c| match c {
                BExpr::Cmp { op: CmpOp::Eq, left, right } => (key_core(left) == key_core(e) && is_const(right)) || (key_core(right) == key_core(e) && is_const(left)),
                _ => false,
            })
        };
        windows.iter_mut().for_each(|w| w.partition.retain(|e| !one(e)));
    }
    // make_pathkeys_for_window()
    let keys = |c: &WindowClause| {
        let part = c.partition.iter().map(|e| SortKey { expr: e.clone(), desc: false, nulls_first: false, collation: Default::default() });
        part.chain(c.order.iter().cloned()).fold(Vec::new(), |mut v: Vec<SortKey>, k| {
            if !v.iter().any(|x| x.expr == k.expr) {
                v.push(k);
            }
            v
        })
    };
    let first = windows.first().map(keys).unwrap_or_default();
    // what is read of the input
    let columns = w.columns.as_ref().map(|c| {
        let bound = |b: &FrameBoundSpec| if let FrameBoundSpec::Preceding(e) | FrameBoundSpec::Following(e) = b { crate::rewrite::row_columns(e) } else { Default::default() };
        let mut c = c.clone();
        for x in &windows {
            c.extend(x.partition.iter().chain(x.order.iter().map(|k| &k.expr)).flat_map(crate::rewrite::row_columns));
            c.extend(bound(&x.frame.start));
            c.extend(bound(&x.frame.end));
        }
        c.extend(funcs.iter().flat_map(|f| f.args.iter().chain(&f.filter)).flat_map(crate::rewrite::row_columns));
        c
    });
    let last = windows.iter().map(keys).rfind(|k| !k.is_empty()).unwrap_or_default();
    let sorted = order_there(&last, &|_| false, w);
    if first.is_empty() {
        let input = optimize_with(input, cat, s, &Want { columns, ..Want::default() }).0;
        return (Plan::WindowAgg { input: Box::new(input), windows, funcs, sorted: false }, sorted);
    }
    let limit = if sorted.keys == w.order.len() { w.limit } else { 0.0 };
    // (no projection is taken away: the columns stay)
    let (p, there) = optimize_with(input, cat, s, &Want { order: first.clone(), whole: true, limit, columns: columns.clone(), ..Want::default() });
    let mut p = p;
    if there.keys < first.len() {
        let presorted = (0..there.keys).filter(|k| !there.same.contains(k)).count();
        let keys = first.into_iter().enumerate().filter(|(k, _)| !there.same.contains(k)).map(|k| SortKey { expr: expr(k.1.expr, cat, s), ..k.1 }).collect::<Vec<_>>();
        let keep = kept(&columns, &keys);
        p = Plan::Sort { input: Box::new(p), keys, presorted, keep };
    }
    (Plan::WindowAgg { input: Box::new(p), windows, funcs, sorted: true }, sorted)
}

/// The order of a plan's rows, as the query says it
pub(crate) fn order_of(p: &Plan) -> Vec<SortKey> {
    match p {
        Plan::Sort { keys, .. } => keys.clone(),
        Plan::Limit { input, .. } | Plan::LockRows { input, .. } | Plan::OneTimeFilter { input, .. } | Plan::With { input, .. } => order_of(input),
        Plan::Trim { input, width } => order_of(input).into_iter().take_while(|k| crate::rewrite::row_columns(&k.expr).iter().all(|c| c < width)).collect(),
        Plan::Filter { input, .. } if matches!(**input, Plan::SubqueryScan { .. }) => order_of(input),
        // (the scan of a subquery gives its rows as they come)
        Plan::SubqueryScan { query, .. } => order_of(&query.plan),
        _ => vec![],
    }
}

/// Conditions on the rows of what is no table and no join
fn optimize_filter(input: Plan, qual: BExpr, cat: &Catalog, s: &Settings, w: &Want) -> (Plan, Sorted) {
    // conditions on the left side of a lateral join go there
    if let Plan::Lateral { join, left, right, qual: on, base, left_width, right_width } = input {
        let (down, stay): (Vec<BExpr>, Vec<BExpr>) = conjuncts(&qual).into_iter().cloned().partition(|c| c.columns_used().is_some_and(|v| !v.is_empty() && v.iter().all(|&i| i < left_width)));
        let input = Plan::Lateral { join, left: Box::new(filter(*left, down)), right, qual: on, base, left_width, right_width };
        return match and_all(stay) {
            Some(q) => filter_over(optimize(input, cat, s), q, cat, s, &None),
            None => (optimize(input, cat, s), Sorted::default()),
        };
    }
    // (an Append gives them to its parts first)
    if matches!(input, Plan::Append(_)) {
        return filter_over(input, qual, cat, s, &w.columns);
    }
    let (input, sorted) = optimize_with(input, cat, s, &Want { limit: 0.0, columns: None, ..w.clone() });
    let (p, _) = filter_over(input, qual, cat, s, &None);
    (p, sorted)
}

fn filter_over(input: Plan, qual: BExpr, cat: &Catalog, s: &Settings, columns: &Columns) -> (Plan, Sorted) {
    let input = Box::new(input);
    let qual = expr(simplify_qual(qual), cat, s);
    let qual = null_tests(qual, &input, cat);
    let whole = |p: Box<Plan>| match *p {
        p @ Plan::Append(_) => optimize_with(p, cat, s, &Want { columns: columns.clone(), ..Want::default() }).0,
        p => p,
    };
    // gating quals: those that do not depend on the input's rows
    let once = |c: &BExpr| !matches!(c, BExpr::Const(_)) && !crate::analyze::reads_row(c) && !has_volatile(c);
    // a condition that is never true: no rows, whatever the others say
    if conjuncts(&qual).iter().any(|c| matches!(c.bare(), BExpr::Const(Datum::Null | Datum::Bool(false)))) {
        return (Plan::OneTimeFilter { input: Box::new(whole(input)), qual: BExpr::Const(Datum::Bool(false)) }, Sorted::default());
    }
    let (gate, rest): (Vec<&BExpr>, Vec<&BExpr>) = conjuncts(&qual).into_iter().filter(|c| **c != BExpr::Const(Datum::Bool(true))).partition(|c| once(c));
    let all = |v: Vec<&BExpr>| and_all(v.into_iter().cloned().collect());
    let p = match all(rest) {
        None => whole(input),
        Some(q) => match *input {
            // (HAVING goes to the groups of each partition)
            Plan::Append(mut a) if a.joined.as_ref().is_some_and(|j| j.groups) => {
                let q = order_quals(q, false, s.secured);
                for p in &mut a.parts {
                    let plan = std::mem::replace(&mut p.plan, Plan::Result);
                    p.plan = match plan {
                        Plan::Sort { input, keys, presorted, keep } => Plan::Sort { input: Box::new(filter(*input, vec![q.clone()])), keys, presorted, keep },
                        plan => filter(plan, vec![q.clone()]),
                    };
                }
                Plan::Append(a)
            }
            Plan::Append(a) => filter_append(*a, q, cat, s, columns),
            input => {
                let qual = order_quals(q, !matches!(input, Plan::Agg { .. }), s.secured);
                Plan::Filter { input: Box::new(input), qual }
            }
        },
    };
    let p = match all(gate) {
        Some(g) => Plan::OneTimeFilter { input: Box::new(p), qual: g },
        None => p,
    };
    (p, Sorted::default())
}

/// Conditions on the rows of an Append: they go to its parts, and leave
/// some of the partitions out. What cannot go there comes back
/// What a part of an Append has to give, if `columns` of all are read
fn part_columns(p: &AppendPart, width: usize, columns: &Columns) -> Columns {
    columns.as_ref().map(|c| c.iter().filter(|c| **c < width).map(|c| p.map.as_ref().map_or(*c, |m| m[*c])).collect())
}

type Columns = Option<std::collections::BTreeSet<usize>>;

fn filter_append(a: Append, qual: BExpr, cat: &Catalog, s: &Settings, columns: &Columns) -> Plan {
    let width = a.rel.cols.len();
    // (volatile ones too: distribute_qual_to_rels())
    let own = |c: &BExpr| match c.columns_used() {
        Some(v) => v.iter().all(|&i| i <= width),
        // a subquery that reads the row
        None => false,
    };
    let (down, stay): (Vec<BExpr>, Vec<BExpr>) = conjuncts(&qual).into_iter().cloned().partition(own);
    let columns: Columns = columns.as_ref().map(|c| c.iter().copied().chain(stay.iter().flat_map(crate::rewrite::row_columns)).collect());
    let mut a = a;
    // (before the parts get them, so that their subqueries are the same)
    let down: Vec<BExpr> = down.into_iter().map(|c| expr(c, cat, s)).collect();
    if !down.is_empty() {
        for step in &mut a.steps {
            let there = |i: usize| step.map.as_ref().map_or(i, |m| m[i]);
            // (not those about tableoid)
            step.quals.extend(down.iter().filter(|c| !has_volatile(c) && c.columns_used().is_some_and(|v| v.iter().all(|&i| i < width))).map(|c| c.map_columns(&there)));
        }
        let known = |e: &BExpr| match constant(e) {
            BExpr::Const(d) => Some(d),
            _ => None,
        };
        let gone = if s.enable.pruning { prune_now(&a, &known) } else { vec![] };
        a.parts.retain(|p| !gone.contains(&p.oid));
        if crate::constraint_exclusion::is_excluded(cat, s, &Plan::SeqScan { table: a.rel.name.clone(), rel: a.rel.clone() }, &down, false) {
            a.parts.clear();
        }
        // what is left to find out when it runs
        // (with all keys of a hash or a range: also those known now)
        for step in &mut a.steps {
            let any = s.enable.pruning && step.quals.iter().any(later);
            step.quals.retain(|q| any && !matches!(q, BExpr::Const(_)));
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
                if crate::constraint_exclusion::is_excluded(cat, s, &p.plan, &quals, true) {
                    return AppendPart { plan: Plan::OneTimeFilter { input: Box::new(p.plan), qual: BExpr::Const(Datum::Bool(false)) }, ..p };
                }
                let want = Want { columns: part_columns(&p, width, &columns), ..Want::default() };
                AppendPart { plan: optimize_with(filter(p.plan, quals), cat, s, &want).0, ..p }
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
    // (floats as text depend on extra_float_digits)
    fn number(t: &DataType) -> bool {
        match t {
            DataType::Array(e) => number(e),
            DataType::Float4 | DataType::Float8 | DataType::Numeric(_) => true,
            t => t.is_integer(),
        }
    }
    if let BExpr::Cast { expr, from, to, explicit } = e
        && let BExpr::Const(d) = constant(expr)
        && (plain(from) && plain(to) || number(from) && number(to))
        && let Ok(d) = crate::types::cast_datum(d, from, to, *explicit)
    {
        return BExpr::Const(d);
    }
    let sides = |l: &BExpr, r: &BExpr| match (constant(l), constant(r)) {
        (BExpr::Const(l), BExpr::Const(r)) if !matches!((&l, &r), (Datum::Record(_), _) | (_, Datum::Record(_))) => Some((l, r)),
        _ => None,
    };
    match e {
        BExpr::Cmp { op, left, right } if let Some((l, r)) = sides(left, right) => {
            if l.is_null() || r.is_null() {
                return BExpr::Const(Datum::Null);
            }
            let c = crate::types::compare_datums(&l, &r);
            return BExpr::Const(Datum::Bool(match op {
                CmpOp::Eq => c.is_eq(),
                CmpOp::Ne => c.is_ne(),
                CmpOp::Lt => c.is_lt(),
                CmpOp::Le => c.is_le(),
                CmpOp::Gt => c.is_gt(),
                CmpOp::Ge => c.is_ge(),
            }));
        }
        BExpr::IsDistinct { left, right, negated } if let Some((l, r)) = sides(left, right) => {
            let same = if l.is_null() || r.is_null() { l.is_null() && r.is_null() } else { crate::types::compare_datums(&l, &r).is_eq() };
            return BExpr::Const(Datum::Bool(same == *negated));
        }
        _ => {}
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
        Plan::With { ctes, input } => {
            ctes.iter_mut().for_each(|c| appends(&mut std::sync::Arc::make_mut(&mut c.query).plan, f));
            appends(input, f);
        }
        Plan::NestLoop { left, right, .. } | Plan::Lateral { left, right, .. } | Plan::SetOp { left, right, .. } => {
            appends(left, f);
            appends(right, f);
        }
        Plan::RecursiveUnion { nonrec, rec, .. } => {
            appends(nonrec, f);
            appends(rec, f);
        }
        Plan::PartNestLoop(j) => {
            appends(&mut j.left, f);
            appends(&mut j.right.plan, f);
        }
        Plan::IndexNestLoop { left, .. } | Plan::LateralFunction { left, .. } => appends(left, f),
        Plan::Filter { input, .. }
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
        Plan::Gather(g) => appends(&mut g.input, f),
        _ => {}
    }
}

/// What the executor's start does to a plan that EXPLAIN shows
/// (ExecInitPartitionExecPruning()): partitions that the values of
/// parameters and stable functions leave out are not there
pub fn prune_at_start(p: &mut Plan, generic: bool, value: &dyn Fn(&BExpr) -> Option<Datum>) {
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
        let gone = prune_now(a, &|e| if !generic && only(e, &|x| matches!(x, BExpr::Param(_) | BExpr::Const(_) | BExpr::Cast { .. } | BExpr::ArrayCons { .. })) { value(e) } else { None });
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
    e.visit(&mut |x| {
        found |= !matches!(x, BExpr::Column(_) | BExpr::Const(_)) && is_steady(x);
    });
    found
}

/// The parts of an Append that no row can come from, given what is known
/// of its conditions
pub fn prune_now(a: &Append, value: &dyn Fn(&BExpr) -> Option<Datum>) -> Vec<u32> {
    let mut gone = Vec::new();
    let known = |e: &BExpr| match e {
        BExpr::Const(d) => Some(d.clone()),
        // (InitPlans, too, but only when it runs)
        e if is_steady(e) => value(e),
        BExpr::ArrayCons { items, .. } if items.iter().all(is_steady) => value(e),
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
                    // make_subplan(): how many rows are read of it
                    let limit = match kind {
                        SubLinkKind::Exists => 1.0,
                        SubLinkKind::Any | SubLinkKind::AnyTest | SubLinkKind::AllTest => 0.5,
                        _ => 0.0,
                    };
                    let short = if kind == SubLinkKind::Exists { simplify_exists(&plan.plan, false) } else { None };
                    let q = match short {
                        Some(p) => Query { plan: p, columns: vec![] },
                        None => (*plan).clone(),
                    };
                    let q = std::sync::Arc::new(query_for(q, cat, s, limit));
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
                && let Some((q, keys)) = hashed_exists(&q)
            {
                let info = RowInfo { desc: Default::default(), nullable: false, typ: 0 };
                return BExpr::SubLink { kind: SubLinkKind::HashExists, plan: q.into(), test: Some(Box::new(BExpr::Row(keys, info))), negated };
            }
            let test = test.map(r);
            // subplan_is_hashable(), testexpr_is_hashable()
            if kind == SubLinkKind::AnyTest
                && !crate::analyze::is_correlated(&q)
                && let Some(t) = test.as_deref().and_then(|t| looked_up(t, q.columns.len()))
            {
                return BExpr::SubLink { kind: SubLinkKind::Any, plan: q, test: Some(Box::new(t)), negated };
            }
            BExpr::SubLink { kind, plan: q, test, negated }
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
        BExpr::SqlJson { op, args, ty } => BExpr::SqlJson { op, args: args.into_iter().map(|y| expr(y, cat, s)).collect(), ty },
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
        BExpr::ArrayTest { left, right, test, all } => BExpr::ArrayTest { left: r(left), right: r(right), test, all },
        BExpr::Regex { expr: x, pattern, case_insensitive, negated } => BExpr::Regex { expr: r(x), pattern: r(pattern), case_insensitive, negated },
        other => other,
    }
}

/// The left sides, if the test on a subquery's row compares each of its
/// columns with something
fn looked_up(test: &BExpr, width: usize) -> Option<BExpr> {
    let list = conjuncts(test);
    if list.len() != width {
        return None;
    }
    let mut keys = Vec::new();
    for (k, c) in list.into_iter().enumerate() {
        let BExpr::Cmp { op: CmpOp::Eq, left, right } = c else { return None };
        // (from the body of a function: any other operator is one that cannot
        // be hashed, or this would not be a test)
        let mut inner = has_volatile(left) || !matches!(**left, BExpr::Cast { explicit: true, .. });
        left.visit(&mut |x| inner |= matches!(x, BExpr::SubValue(_)));
        if inner || **right != BExpr::SubValue(k) {
            return None;
        }
        keys.push((**left).clone());
    }
    if width == 1 {
        return keys.pop();
    }
    Some(BExpr::Row(keys, RowInfo { desc: Default::default(), nullable: false, typ: 0 }))
}

pub(crate) fn and_all(v: Vec<BExpr>) -> Option<BExpr> {
    v.into_iter().reduce(|a, b| BExpr::And(Box::new(a), Box::new(b)))
}

pub(crate) fn filter(input: Plan, quals: Vec<BExpr>) -> Plan {
    match and_all(quals) {
        Some(qual) => Plan::Filter { input: Box::new(input), qual },
        None => input,
    }
}

/// The number of columns of a FROM item's rows, if it is easily seen
pub(crate) fn width_of(p: &Plan) -> Option<usize> {
    Some(match p {
        Plan::Result => 0,
        Plan::SeqScan { table, rel } => rel.cols.len() + table.starts_with(crate::catalog::KEYED) as usize,
        Plan::Append(a) if a.joined.is_some() => a.rel.cols.len(),
        Plan::Append(a) => a.rel.cols.len() + if a.tag == Tag::Key { 2 } else { 1 },
        // (with the keys of the rows that it locks, too)
        Plan::SubqueryScan { query, .. } => width_of(&query.plan).unwrap_or(query.columns.len()),
        Plan::Trim { width, .. } => *width,
        Plan::Gather(g) => return width_of(&g.input),
        Plan::Sort { input, .. } | Plan::Limit { input, .. } | Plan::LockRows { input, .. } | Plan::OneTimeFilter { input, .. } | Plan::With { input, .. } => width_of(input)?,
        Plan::FunctionScan { rel, .. } | Plan::Values { rel, .. } | Plan::CteScan { rel, .. } => rel.cols.len(),
        Plan::NestLoop { left_width, right_width, .. } | Plan::Lateral { left_width, right_width, .. } => left_width + right_width,
        Plan::PartNestLoop(j) => j.left_width + j.right_width,
        Plan::LateralFunction { left, width, .. } => width_of(left)? + width,
        Plan::ValuesScan { rows } => rows.first()?.len(),
        Plan::Project { exprs, .. } => exprs.len(),
        Plan::Filter { input, .. } => width_of(input)?,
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
            Plan::NestLoop { join: j @ (JoinType::Inner | JoinType::Left), left: b, right: c, qual: q, left_width: bw, right_width: cw, .. } => Some((j, b, c, q, bw, cw)),
            _ => None,
        };
        if let Some((j, b, c, q, bw, cw)) = parts {
            if crate::rewrite::lateral_columns(b).is_empty() {
                let a = left.clone();
                let left = Box::new(Plan::NestLoop { join, left, right: b.clone(), qual: None, left_width, right_width: *bw, method: Method::Auto });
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
            Plan::NestLoop { join, left: left.clone(), right: from, qual: and_all(on), left_width, right_width: width, method: Method::Auto }
        };
        Some(Plan::Project { input: Box::new(input), exprs: row })
    })();
    made.unwrap_or(Plan::Lateral { join, left, right, qual, base, left_width, right_width })
}

/// Does it have a set-returning function?
pub(crate) fn has_set(e: &BExpr) -> bool {
    let mut found = false;
    e.visit(&mut |x| {
        found |= x.returns_set();
    });
    found
}

/// Are its subqueries, if there are any, computed once (and without looking
/// at WITH queries, which are counted by levels)? contain_subplans()
fn only_init_plans(e: &BExpr) -> bool {
    let mut fine = true;
    e.transform(&mut |x| {
        if let BExpr::SubLink { plan, .. } = x {
            fine &= is_steady(x) && {
                let cte = std::cell::Cell::new(false);
                crate::rewrite::rewrite_plans(&plan.plan, 0, &|_, _| None, &|p, _| {
                    cte.set(cte.get() || matches!(p, Plan::CteScan { .. } | Plan::With { .. } | Plan::WorkTableScan { .. }));
                    None
                });
                !cte.get()
            };
        }
        None
    });
    fine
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
        Plan::Project { input, exprs } if (matches!(*input, Plan::NestLoop { .. } | Plan::Filter { .. }) && !has_sublink(&qual) || matches!(&*input, Plan::Append(a) if a.arms) && only_init_plans(&qual)) && !exprs.iter().any(|e| has_volatile(e) || has_sublink(e) || has_set(e)) => {
            Plan::Project { input: Box::new(move_quals(Plan::Filter { input, qual: crate::rewrite::substitute(&qual, &exprs) })), exprs }
        }
        Plan::SubqueryScan { query, rel } => {
            // subquery_is_pushdown_safe(), qual_is_pushdown_safe(). (One that
            // only selects is part of the query)
            let simple = !rel.barrier && crate::explain::is_simple(&query.plan);
            let (safe, rest): (Vec<BExpr>, Vec<BExpr>) = conjuncts(&qual).into_iter().cloned().partition(|c| only_init_plans(c) && (simple || !has_volatile(c)) && !(rel.barrier && leaks(c)));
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

/// Does it compare rows byte by byte, or a column by the equality of another
/// type that has the same form (grouping_check_operand())?
pub(crate) fn by_image(e: &BExpr) -> bool {
    fn other(e: &BExpr) -> bool {
        let (mut e, mut found) = (e, false);
        while let BExpr::Cast { expr, from, to, .. } = e {
            let number = |t: &DataType| t.oid() == DataType::Int4.oid();
            let string = |t: &DataType| matches!(t, DataType::Text | DataType::Varchar(_));
            let object = |t: &DataType| t.oid() == 26 || t.typname().starts_with("reg");
            let blank = |t: &DataType| t.oid() == 1042;
            if number(from) && object(to) || object(from) && number(to) || string(from) && blank(to) {
                found = true;
            } else if !(object(from) && object(to) || string(from) && string(to)) {
                return false;
            }
            e = expr;
        }
        found && matches!(e, BExpr::Column(_))
    }
    let mut found = false;
    e.visit(&mut |x| {
        found |= match x {
            BExpr::Cat { func: crate::syscat::CatFunc::RecordImage(_), .. } => true,
            BExpr::Cmp { left, right, .. } => other(left) || other(right),
            _ => false,
        }
    });
    found
}

/// subquery_push_qual(): conditions on a query's output columns, moved
/// down as far as its result stays the same; also those that cannot be
fn push_into(p: Plan, quals: Vec<BExpr>) -> (Plan, Vec<BExpr>) {
    if quals.is_empty() {
        return (p, quals);
    }
    // expression_has_grouping_conflict(): these see a difference between
    // rows that are one group
    let groups = match &p {
        Plan::Unique { .. } | Plan::DistinctOn { .. } | Plan::WindowAgg { .. } | Plan::Agg { .. } => true,
        Plan::SetOp { op, all, .. } => *op != crate::ast::SetOp::Union || !all,
        Plan::Project { input, .. } => matches!(**input, Plan::WindowAgg { .. }),
        _ => false,
    };
    let (finer, quals): (Vec<BExpr>, Vec<BExpr>) = quals.into_iter().partition(|q| groups && by_image(q));
    if !finer.is_empty() {
        let (p, left) = push_into(p, quals);
        return (p, left.into_iter().chain(finer).collect());
    }
    match p {
        Plan::Sort { input, keys, presorted, .. } => {
            let (input, left) = push_into(*input, quals);
            (Plan::Sort { input: Box::new(input), keys, presorted, keep: None }, left)
        }
        Plan::Trim { input, width } => {
            let (input, left) = push_into(*input, quals);
            (Plan::Trim { input: Box::new(input), width }, left)
        }
        Plan::LockRows { input, marks, alone: false } => {
            let (input, left) = push_into(*input, quals);
            (Plan::LockRows { input: Box::new(input), marks, alone: false }, left)
        }
        Plan::With { ctes, input } => {
            let (input, left) = push_into(*input, quals);
            (Plan::With { ctes, input: Box::new(input) }, left)
        }
        // DISTINCT: any of the equal rows will do
        Plan::Unique { input, width } => {
            let (input, left) = push_into(*input, quals);
            (Plan::Unique { input: Box::new(input), width }, left)
        }
        Plan::DistinctOn { input, keys, sorted } => {
            let (down, mut left): (Vec<BExpr>, Vec<BExpr>) = quals.into_iter().partition(|c| !has_volatile(c) && c.columns_used().is_some_and(|v| !v.is_empty() && v.iter().all(|i| keys.contains(i))));
            let (input, more) = push_into(*input, down);
            left.extend(more);
            (Plan::DistinctOn { input: Box::new(input), keys, sorted }, left)
        }
        Plan::SetOp { op, all, left, right, by } => {
            let arm = |p: Plan| {
                let (p, left) = push_into(p, quals.clone());
                filter(p, left)
            };
            (Plan::SetOp { op, all, left: Box::new(arm(*left)), right: Box::new(arm(*right)), by }, vec![])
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
        Plan::Project { input, exprs } => {
            let Plan::WindowAgg { input, mut windows, funcs, sorted } = *input else { unreachable!("tested") };
            let (mut down, mut left) = (vec![], vec![]);
            for c in quals {
                // what all windows are partitioned by chooses partitions
                let parts = |i: &usize| exprs.get(*i).is_some_and(|e| !has_volatile(e) && windows.iter().all(|w| w.partition.contains(e)));
                if !has_volatile(&c) && c.columns_used().is_some_and(|v| !v.is_empty() && v.iter().all(parts)) {
                    down.push(crate::rewrite::substitute(&c, &exprs));
                } else if !run_condition(&c, &exprs, &mut windows, &funcs) {
                    left.push(c);
                }
            }
            let input = Box::new(filter(*input, down));
            (Plan::Project { input: Box::new(Plan::WindowAgg { input, windows, funcs, sorted }), exprs }, left)
        }
        p => (p, quals),
    }
}

/// check_and_push_window_quals(): can a window stop when this condition is
/// not true any more? False: the condition itself has to stay, too
fn run_condition(c: &BExpr, exprs: &[BExpr], windows: &mut [WindowClause], funcs: &[WinFunc]) -> bool {
    use crate::ast::{FrameExclude, FrameMode};
    let BExpr::Cmp { op, left, right } = c else { return false };
    let func = |e: &BExpr| match key_core(e) {
        BExpr::Column(i) => match exprs.get(*i).map(key_core) {
            Some(BExpr::WindowRef(k)) => Some(*k),
            _ => None,
        },
        _ => None,
    };
    let (k, on_left) = match (func(left), func(right)) {
        (Some(k), _) if is_const(right) => (k, true),
        (_, Some(k)) if is_const(left) => (k, false),
        _ => return false,
    };
    let f = &funcs[k];
    if f.args.iter().chain(&f.filter).any(|e| has_sublink(e) || has_volatile(e)) {
        return false;
    }
    let w = &mut windows[f.winref];
    // the support functions: do the values only rise, or only fall?
    let (up, down) = match &f.kind {
        WinKind::RowNumber | WinKind::Rank | WinKind::DenseRank | WinKind::PercentRank | WinKind::CumeDist | WinKind::Ntile => (true, false),
        WinKind::Agg(a) if a.def.transfn.starts_with("int8inc") && a.def.transfn != "int8inc_float8_float8" || matches!(&f.kind, WinKind::Agg(a) if counts(a.def.aggfnoid)) => {
            let star = matches!(&f.kind, WinKind::Agg(a) if a.def.transfn == "int8inc" || (a.args.is_empty() && f.args.is_empty()));
            match w.frame.exclude {
                FrameExclude::NoOthers => {}
                FrameExclude::CurrentRow if star && f.filter.is_none() => {}
                _ => return false,
            }
            if w.order.is_empty() && w.frame.mode == FrameMode::Range { (true, true) } else { (w.frame.start == FrameBoundSpec::UnboundedPreceding, w.frame.end == FrameBoundSpec::UnboundedFollowing) }
        }
        _ => return false,
    };
    let (new, all) = match op {
        CmpOp::Lt | CmpOp::Le if (on_left && up) || (!on_left && down) => (*op, true),
        CmpOp::Gt | CmpOp::Ge if (on_left && down) || (!on_left && up) => (*op, true),
        CmpOp::Eq if up && down => (CmpOp::Eq, true),
        CmpOp::Eq if up => (if on_left { CmpOp::Le } else { CmpOp::Ge }, false),
        CmpOp::Eq if down => (if on_left { CmpOp::Ge } else { CmpOp::Le }, false),
        _ => return false,
    };
    w.run.push(BExpr::Cmp { op: new, left: Box::new(crate::rewrite::substitute(left, exprs)), right: Box::new(crate::rewrite::substitute(right, exprs)) });
    all
}

/// Is it a user's aggregate that counts with int8inc()?
fn counts(aggfnoid: u32) -> bool {
    crate::pgcat::user_aggregate(aggfnoid).is_some_and(|(_, a)| crate::pgcat::proc_row(a.transfn).is_some_and(|p| matches!(&*p.src, "int8inc" | "int8inc_any")))
}

/// Conditions on the rows a select list is computed from. Those on the
/// GROUP BY columns alone choose groups, and can choose their rows instead
fn push_rows(input: Plan, quals: Vec<BExpr>) -> Plan {
    match input {
        Plan::Agg { input, group_keys, sets, aggs, how } => {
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
            filter(Plan::Agg { input: Box::new(filter(*input, down)), group_keys, sets, aggs, how }, stay)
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
/// canonicalize_qual() of a CHECK constraint, which NULL satisfies: only
/// NOT is moved down
pub(crate) fn simplify_check(e: BExpr) -> BExpr {
    match e {
        BExpr::And(a, b) => BExpr::And(Box::new(simplify_check(*a)), Box::new(simplify_check(*b))),
        BExpr::Or(a, b) => BExpr::Or(Box::new(simplify_check(*a)), Box::new(simplify_check(*b))),
        BExpr::Not(x) => negate(*x),
        e => e,
    }
}

pub(crate) fn simplify_qual(e: BExpr) -> BExpr {
    match e {
        BExpr::And(a, b) => BExpr::And(Box::new(simplify_qual(*a)), Box::new(simplify_qual(*b))),
        BExpr::Or(a, b) => BExpr::Or(Box::new(simplify_qual(*a)), Box::new(simplify_qual(*b))),
        // (what is never NULL needs no IS TRUE: expr_is_nonnullable())
        BExpr::IsBool { expr, value: Some(true), negated: false } if matches!(*expr, BExpr::IsNull { .. } | BExpr::IsBool { .. } | BExpr::IsDistinct { .. } | BExpr::RowIsNull { .. }) => simplify_qual(*expr),
        BExpr::Not(x) => negate(*x),
        BExpr::Secure { level, expr } => secured(level, simplify_qual(*expr)),
        BExpr::Cmp { .. } | BExpr::IsDistinct { .. } if let c @ BExpr::Const(_) = constant(&e) => match c {
            BExpr::Const(Datum::Null) => BExpr::Const(Datum::Bool(false)),
            c => c,
        },
        BExpr::IsBool { expr, value: Some(true), negated } if matches!(*expr, BExpr::Cmp { .. } | BExpr::IsDistinct { .. } | BExpr::Const(_)) => match simplify_qual(*expr) {
            BExpr::Const(c) => BExpr::Const(Datum::Bool((c == Datum::Bool(true)) != negated)),
            expr => BExpr::IsBool { expr: Box::new(expr), value: Some(true), negated },
        },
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
            BExpr::Column(_) | BExpr::Const(_) | BExpr::Param(_) | BExpr::OuterColumn { .. } | BExpr::TableOid | BExpr::Ctid | BExpr::SubValue(_) => false,
            BExpr::And(..) | BExpr::Or(..) | BExpr::Not(_) | BExpr::IsNull { .. } | BExpr::IsBool { .. } | BExpr::Case { .. } | BExpr::Secure { .. } | BExpr::Func { func: ScalarFunc::Coalesce, .. } => false,
            // (the comparisons of numeric, arrays and so on may fail)
            BExpr::Cmp { left, right, .. } | BExpr::IsDistinct { left, right, .. } => [left, right].iter().any(|x| matches!(***x, BExpr::Const(Datum::Numeric(_) | Datum::Array(_) | Datum::Record(_)))),
            BExpr::InList { .. } | BExpr::ScalarArrayOp { .. } | BExpr::ArrayCons { .. } => false,
            BExpr::ArrayTest { .. } => true,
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
pub(crate) fn promotable<'a>(conds: Vec<&'a BExpr>) -> Vec<&'a BExpr> {
    let level = |c: &BExpr| if let BExpr::Secure { level, .. } = c { *level } else { u32::MAX };
    let least = conds.iter().map(|c| level(c)).min().unwrap_or(0);
    conds.into_iter().filter(|c| level(c) == least || !leaks(c)).map(BExpr::bare).collect()
}

/// restriction_is_always_true() and ..._false(), and what else depends on
/// the NOT NULL columns of the table that is scanned
pub(crate) fn null_tests(q: BExpr, input: &Plan, cat: &Catalog) -> BExpr {
    let columns = crate::simplify::not_null_columns(input, cat);
    let known = |c: usize| columns.get(c).copied().unwrap_or(false);
    and_all(conjuncts(&q).into_iter().map(|c| match c {
        BExpr::Secure { level, expr } => secured(*level, crate::simplify::qual(expr, &known)),
        c => crate::simplify::qual(c, &known),
    }).collect()).expect("a condition")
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

/// Is it a comparison with a constant, which an equivalence class gives?
fn from_class(c: &BExpr) -> bool {
    match c.bare() {
        BExpr::Cmp { op: CmpOp::Eq, left, right } if !has_volatile(c) => is_steady(left) != is_steady(right),
        _ => false,
    }
}

/// The conditions of a scan as they are known before order_qual_clauses():
/// what equivalence classes give comes last
pub(crate) fn as_given(quals: Vec<BExpr>) -> Vec<BExpr> {
    let (last, first): (Vec<BExpr>, Vec<BExpr>) = quals.into_iter().partition(from_class);
    first.into_iter().chain(last).collect()
}

/// order_qual_clauses(): the cheap conditions first, otherwise as written.
/// `equal_last`: comparisons of a column with a constant come after the
/// others of the same cost, as those made from equivalence classes do
pub fn order_quals(qual: BExpr, equal_last: bool, secured: bool) -> BExpr {
    let quals = conjuncts(&qual);
    if quals.len() < 2 {
        return qual;
    }
    let (last, first): (Vec<&BExpr>, Vec<&BExpr>) = quals.into_iter().partition(|c| equal_last && from_class(c));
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
            BExpr::Func { .. } | BExpr::Cat { .. } | BExpr::JsonConv { .. } | BExpr::SqlJson { .. } => 2,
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
    order_quals(expr(simplify_qual(e), cat, s), true, s.secured)
}

/// convert_EXISTS_to_ANY(): EXISTS (SELECT ... FROM t WHERE t.a = outer.x
/// AND ...) whose only references to the outer query are such equalities
/// runs once, as a hash table of t.a. Returns the subquery producing the
/// keys and the outer expressions to look up. An index lookup per outer
/// row, if the subquery already has one, is kept.
/// simplify_EXISTS_query(): only the rows of FROM and WHERE matter to
/// EXISTS, not the select list, GROUP BY, DISTINCT, ORDER BY, and a LIMIT
/// that lets a row through. `list`: we are below the select list
fn simplify_exists(p: &Plan, list: bool) -> Option<Plan> {
    match p {
        Plan::With { ctes, input } => Some(Plan::With { ctes: ctes.clone(), input: Box::new(simplify_exists(input, list)?) }),
        Plan::Project { exprs, .. } if exprs.iter().any(BExpr::returns_set) => None,
        Plan::Project { input, .. } => simplify_exists(input, true),
        Plan::Trim { input, .. } | Plan::Sort { input, .. } | Plan::Unique { input, .. } | Plan::DistinctOn { input, .. } => simplify_exists(input, list),
        Plan::Limit { input, limit, offset: None } => match limit.as_ref().map(constant) {
            None | Some(BExpr::Const(Datum::Null)) => simplify_exists(input, list),
            Some(BExpr::Const(d)) if d.as_i64().is_some_and(|n| n > 0) => simplify_exists(input, list),
            _ => None,
        },
        _ if !list => None,
        Plan::Agg { input, group_keys, sets, aggs, .. } if !group_keys.is_empty() && sets.is_empty() && aggs.is_empty() => simplify_exists(input, true),
        Plan::Agg { .. } | Plan::WindowAgg { .. } | Plan::SetOp { .. } | Plan::LockRows { .. } | Plan::RecursiveUnion { .. } => None,
        // (HAVING)
        Plan::Filter { input, .. } if matches!(**input, Plan::Agg { .. }) => None,
        p => Some(Plan::Project { input: Box::new(p.clone()), exprs: vec![] }),
    }
}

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

pub(crate) fn has_sublink(e: &BExpr) -> bool {
    let mut found = false;
    e.visit(&mut |x| {
        found |= matches!(x, BExpr::SubLink { .. });
    });
    found
}

pub(crate) fn has_volatile(e: &BExpr) -> bool {
    let mut found = false;
    e.visit(&mut |x| {
        found |= is_volatile(x);
    });
    found
}

fn is_volatile(x: &BExpr) -> bool {
    matches!(x, BExpr::Func { func, .. } if volatile(*func)) || matches!(x, BExpr::Cat { func, .. } if crate::fmgr::cat_volatile(*func)) || matches!(x, BExpr::UserFn { call, .. } if call.func.volatile == 'v')
}

/// What a query of WITH has that matters to where it runs
#[derive(Default, Clone, Copy)]
pub(crate) struct Traits {
    pub volatile: bool,
    /// FOR UPDATE and the like
    pub locks: bool,
    /// the work table of a recursion around it
    pub worktable: bool,
    pub recursive: bool,
}

/// contain_volatile_functions(), contain_dml() and contain_outer_selfref()
/// of a query
pub(crate) fn traits(p: &Plan) -> Traits {
    let t = std::cell::Cell::new(Traits::default());
    crate::rewrite::rewrite_plans(
        p,
        0,
        &|x, _| {
            t.set(Traits { volatile: t.get().volatile || is_volatile(x), ..t.get() });
            None
        },
        &|p, _| {
            let v = t.get();
            t.set(match p {
                Plan::LockRows { .. } => Traits { locks: true, ..v },
                Plan::WorkTableScan { .. } => Traits { worktable: true, ..v },
                Plan::RecursiveUnion { .. } => Traits { recursive: true, ..v },
                _ => v,
            });
            None
        },
    );
    t.get()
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

pub(crate) fn disjuncts(e: &BExpr) -> Vec<&BExpr> {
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
pub(crate) fn is_const(e: &BExpr) -> bool {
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

/// Is it the key as an operator compares it, with a value of a wider type?
/// (the operator families have members for both types)
pub fn is_compared(e: &BExpr, key: &BExpr) -> bool {
    use crate::adt::basic::BasicType;
    let same = |from: &DataType, to: &DataType| matches!((from, to), (DataType::Float4, DataType::Float8) | (DataType::Basic(BasicType::Cidr), DataType::Basic(BasicType::Inet)));
    is_key(e, key) || matches!(e, BExpr::Cast { expr, from, to, explicit: false } if same(from, to) && is_key(expr, key))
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

/// A value that is there before the plan runs: a constant, or what a
/// subquery finds that does not depend on this query (an InitPlan)
pub(crate) fn is_steady(e: &BExpr) -> bool {
    match e {
        BExpr::SubLink { kind: SubLinkKind::Scalar, plan, .. } => !crate::analyze::is_correlated(plan),
        BExpr::Cast { expr, .. } => is_steady(expr),
        e => is_const(e),
    }
}

/// a = b OR a = c OR ...
pub(crate) fn all_equal(c: &BExpr) -> bool {
    let arms = disjuncts(c);
    arms.len() > 1 && arms.iter().all(|a| matches!(a, BExpr::Cmp { op: CmpOp::Eq, .. }))
}

/// match_orclause_to_indexcol(): key = a OR key = b ... as key IN (a, b, ...)
pub fn or_list(c: &BExpr) -> Option<BExpr> {
    let arms = disjuncts(c);
    if arms.len() < 2 {
        return None;
    }
    let mut key: Option<&BExpr> = None;
    let mut list = Vec::new();
    for a in arms {
        let BExpr::Cmp { op: CmpOp::Eq, left, right } = a else { return None };
        let (k, v) = if is_const(right) { (&**left, &**right) } else { (&**right, &**left) };
        if !is_const(v) || is_const(k) || has_volatile(k) || has_sublink(k) || key.is_some_and(|x| x != k) {
            return None;
        }
        key = Some(k);
        list.push(v.clone());
    }
    Some(BExpr::InList { expr: Box::new(key?.clone()), list, negated: false })
}

/// The operator with its operands exchanged
pub(crate) fn flipped(op: CmpOp) -> CmpOp {
    match op {
        CmpOp::Lt => CmpOp::Gt,
        CmpOp::Le => CmpOp::Ge,
        CmpOp::Gt => CmpOp::Lt,
        CmpOp::Ge => CmpOp::Le,
        o => o,
    }
}

/// match_clause_to_indexcol(): "key op constant" as (op, constant, is the
/// key on the left), with the operator flipped if it is on the right
pub fn key_condition<'a>(c: &'a BExpr, key: &BExpr) -> Option<(CmpOp, &'a BExpr, bool)> {
    match c {
        BExpr::Cmp { op, left, right } if is_compared(left, key) && is_steady(right) => Some((*op, right, true)),
        BExpr::Cmp { op, left, right } if is_compared(right, key) && is_steady(left) => {
            Some((flipped(*op), left, false))
        }
        // match_boolean_index_clause()
        c if is_key(c, key) => Some((CmpOp::Eq, &TRUE, true)),
        BExpr::Not(x) if is_key(x, key) => Some((CmpOp::Eq, &FALSE, true)),
        BExpr::IsBool { expr, value: Some(v), negated: false } if is_key(expr, key) => Some((CmpOp::Eq, if *v { &TRUE } else { &FALSE }, true)),
        _ => None,
    }
}

/// The same for comparisons, with a test of one's own for the value
pub fn key_condition_with<'a>(c: &'a BExpr, key: &BExpr, value: &dyn Fn(&BExpr) -> bool) -> Option<(CmpOp, &'a BExpr, bool)> {
    // (character(n) compares without trailing blanks, and a BRIN index has
    // the values like that)
    let mine = |e: &BExpr| is_compared(e, key) || matches!(e, BExpr::Cast { expr, from: DataType::Char(_), to: DataType::Text, .. } if is_key(expr, key));
    match c {
        BExpr::Cmp { op, left, right } if mine(left) && value(right) => Some((*op, right, true)),
        BExpr::Cmp { op, left, right } if mine(right) && value(left) => Some((flipped(*op), left, false)),
        _ => None,
    }
}

/// What a condition that a btree index can check says of its column
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum Found {
    Equal,
    Bound,
    /// one of so many values, if that is known; `equal`: with =
    Array { len: Option<usize>, equal: bool },
    Null,
    NotNull,
    /// a row comparison, whose first column it is
    Row,
}

/// The array of a condition key op ANY (array), if it is a constant
fn elements(e: &BExpr) -> Option<Vec<Datum>> {
    match e {
        BExpr::Const(Datum::Array(a)) => Some(a.items.to_vec()),
        BExpr::Const(Datum::Null) => Some(vec![]),
        BExpr::Cast { expr, .. } if matches!(**expr, BExpr::Const(Datum::Null)) => Some(vec![]),
        e @ BExpr::Cast { .. } => match constant(e) {
            c @ BExpr::Const(_) => elements(&c),
            _ => None,
        },
        BExpr::ArrayCons { items, .. } => items.iter().map(|i| if let BExpr::Const(d) = constant(i) { Some(d) } else { None }).collect(),
        _ => None,
    }
}

/// expand_indexqual_rowcompare(): a row comparison with the row of the key
/// on the left, if all of its columns are in the index
pub(crate) fn row_condition(c: &BExpr, keys: &[BExpr], value: &dyn Fn(&BExpr) -> bool) -> Option<(usize, BExpr)> {
    let BExpr::RowCompare { eqs, ops, or_equal } = c else { return None };
    let turn = |c: &BExpr| match c {
        BExpr::Cmp { op, left, right } => BExpr::Cmp { op: flipped(*op), left: right.clone(), right: left.clone() },
        c => c.clone(),
    };
    let find = |c: &BExpr| match c {
        BExpr::Cmp { op, left, right } if *op != CmpOp::Ne && value(right) => keys.iter().position(|k| is_compared(left, k)),
        _ => None,
    };
    let all = |ops: &[BExpr]| ops.iter().map(find).collect::<Option<Vec<usize>>>().map(|v| v[0]);
    if let Some(k) = all(ops) {
        return Some((k, c.clone()));
    }
    let ops: Vec<BExpr> = ops.iter().map(turn).collect();
    let k = all(&ops)?;
    Some((k, BExpr::RowCompare { eqs: eqs.iter().map(turn).collect(), ops, or_equal: *or_equal }))
}

/// match_clause_to_index() of a btree: the column that a condition is on
pub(crate) fn btree_clause(c: &BExpr, keys: &[BExpr], value: &dyn Fn(&BExpr) -> bool) -> Option<(usize, Found)> {
    let c = c.bare();
    if let BExpr::RowCompare { .. } = c {
        return row_condition(c, keys, value).map(|(k, _)| (k, Found::Row));
    }
    let list = if let BExpr::Or(..) = c { or_list(c) } else { None };
    keys.iter().enumerate().find_map(|(i, k)| {
        let found = match list.as_ref().unwrap_or(c) {
            BExpr::InList { expr, list, negated: false } if is_key(expr, k) && list.iter().all(is_steady) => Found::Array { len: Some(list.len()), equal: true },
            BExpr::ScalarArrayOp { op, left, right, all: false } if *op != CmpOp::Ne && is_key(left, k) && value(right) => Found::Array { len: elements(right).map(|v| v.len()), equal: *op == CmpOp::Eq },
            BExpr::IsNull { expr, negated } if is_key(expr, k) => if *negated { Found::NotNull } else { Found::Null },
            c => match key_condition(c, k).or_else(|| key_condition_with(c, k, value))? {
                (CmpOp::Ne, ..) => return None,
                (CmpOp::Eq, ..) => Found::Equal,
                _ => Found::Bound,
            },
        };
        Some((i, found))
    })
}

/// The conditions on a column of an index that follow from a clause that
/// the index cannot check: a pattern with a fixed start (like_support.c),
/// and one address in the network of another (network.c)
/// (SupportRequestIndexCondition)
pub(crate) fn derived(t: &Table, index: &str, c: &BExpr, pos: usize, key: &BExpr) -> Vec<BExpr> {
    use crate::adt::basic::{Basic, BasicType, scan_bounds};
    use crate::selfuncs::{Pattern, fixed_prefix, greater_string};
    let BExpr::Column(k) = key else { return vec![] };
    let Some(col) = t.columns.get(*k) else { return vec![] };
    // (the family of a class for another type does not know these operators)
    let option = t.indexes.iter().find(|i| i.name == index).and_then(|i| i.more.as_deref()).and_then(|m| m.options.get(pos));
    if option.is_some_and(|o| o.own() || o.opclass.as_deref().is_some_and(|c| c.ends_with("bpchar_ops"))) {
        return vec![];
    }
    let cmp = |op: CmpOp, e: &BExpr, v: Datum| BExpr::Cmp { op, left: Box::new(e.clone()), right: Box::new(BExpr::Const(v)) };
    let pattern = |e: &BExpr, p: &BExpr, kind: Pattern| -> Vec<BExpr> {
        let BExpr::Const(Datum::Text(p)) = p else { return vec![] };
        if !is_key(e, key) || !matches!(col.ty, DataType::Text | DataType::Varchar(_) | DataType::Name) {
            return vec![];
        }
        let (prefix, exact, _) = fixed_prefix(p, kind);
        if exact {
            return vec![cmp(CmpOp::Eq, e, Datum::Text(prefix))];
        }
        if prefix.is_empty() {
            return vec![];
        }
        let next = greater_string(&prefix).map(|n| cmp(CmpOp::Lt, e, Datum::Text(n)));
        std::iter::once(cmp(CmpOp::Ge, e, Datum::Text(prefix))).chain(next).collect()
    };
    match c.bare() {
        BExpr::Like { expr, pattern: p, case_insensitive, negated: false } => pattern(expr, p, if *case_insensitive { Pattern::LikeIc } else { Pattern::Like }),
        BExpr::Regex { expr, pattern: p, case_insensitive, negated: false } => pattern(expr, p, if *case_insensitive { Pattern::RegexIc } else { Pattern::Regex }),
        BExpr::Func { func: crate::plan::ScalarFunc::Text(crate::adt::varlena::TextOp::StartsWith), args, .. } if args.len() == 2 => pattern(&args[0], &args[1], Pattern::Prefix),
        BExpr::Func { func: crate::plan::ScalarFunc::Basic(op), args, .. } if matches!(col.ty, DataType::Basic(BasicType::Inet | BasicType::Cidr)) => {
            let [l, r] = args.as_slice() else { return vec![] };
            let (e, v, equal) = match op.name() {
                "network_sub" => (l, r, false),
                "network_subeq" => (l, r, true),
                "network_sup" => (r, l, false),
                "network_supeq" => (r, l, true),
                _ => return vec![],
            };
            let BExpr::Const(Datum::Basic(Basic::Inet(v))) = v else { return vec![] };
            if !is_key(e, key) {
                return vec![];
            }
            let (first, last) = scan_bounds(v);
            vec![cmp(if equal { CmpOp::Ge } else { CmpOp::Gt }, e, Datum::Basic(Basic::Inet(first))), cmp(CmpOp::Le, e, Datum::Basic(Basic::Inet(last)))]
        }
        _ => vec![],
    }
}

/// An index the planner chose, with the key ranges to visit.
#[derive(Debug, Clone)]
pub struct IndexChoice {
    pub index: String,
    pub ranges: Vec<KeyRangeExpr>,
    pub order: ScanOrder,
    pub tree: Option<std::sync::Arc<BitmapTree>>,
}

/// An index that a query could use
pub(crate) struct Candidate {
    pub name: String,
    /// over the row of the table
    pub keys: Vec<BExpr>,
    pub unique: bool,
    /// the access method
    pub method: u32,
    pub partial: bool,
    /// the parts of its predicate
    pub pred: Vec<BExpr>,
    /// of a GIN index
    pub classes: Vec<crate::gin::Class>,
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
pub(crate) fn candidate_indexes(cat: &Catalog, t: &Table, conds: &[&BExpr], offset: usize) -> Vec<Candidate> {
    let mut v = Vec::new();
    let columns = |c: &[usize]| c.iter().map(|&c| BExpr::Column(offset + c)).collect();
    if let Some(pk) = t.pk_columns() {
        let name = pk_name(t);
        v.push(Candidate { method: t.index_method(&name), name, keys: columns(pk), unique: true, partial: false, pred: vec![], classes: vec![] });
    }
    let shift = |e: &BExpr| if offset == 0 { e.clone() } else { e.map_columns(&|i| i + offset) };
    for i in &t.indexes {
        if i.plain() {
            v.push(Candidate { name: i.name.clone(), keys: columns(&i.columns), unique: i.unique, method: i.method(), partial: false, pred: vec![], classes: vec![] });
            continue;
        }
        let Ok(r) = cat.index_rules.get(cat, t, i) else { continue };
        if !crate::predtest::implied_by(&r.implied.iter().map(&shift).collect::<Vec<_>>(), conds) {
            continue;
        }
        v.push(Candidate { name: i.name.clone(), keys: r.planned.iter().map(&shift).collect(), unique: i.unique, method: i.method(), partial: !r.implied.is_empty(), pred: r.implied.iter().map(&shift).collect(), classes: if crate::opclasscmds::only_bitmaps(i.method()) { r.classes(i) } else { vec![] } });
    }
    v
}

/// The index to find the rows of UPDATE and DELETE by, if that is cheaper
/// than to read the whole table
pub fn best_index(cat: &Catalog, t: &Table, qual: &BExpr, s: &Settings) -> Option<IndexChoice> {
    if t.pk_columns().is_none() && t.indexes.is_empty() {
        return None;
    }
    if let Some(c) = s.choices.as_ref().and_then(|m| m.get(t.oid, qual)) {
        return c;
    }
    let rel = Rel {
        alias: t.name.clone(),
        name: t.name.clone(),
        system: false,
        cte: false,
        cols: t.columns.iter().map(|c| (c.name.clone(), c.ty.clone())).collect(),
        barrier: false,
        pulled: 0,
        keep: None,
        tlist: None,
        rule: false,
        parallel: 0,
        virt: None,
        current: None,
    };
    // (their subqueries are planned already: a parameter stands for the value
    // of each, if it is the same for all rows)
    let mut subs: Vec<BExpr> = Vec::new();
    const FIRST: usize = usize::MAX / 2;
    let conds = conjuncts(qual)
        .into_iter()
        .map(|c| {
            c.transform(&mut |e| {
                (matches!(e, BExpr::SubLink { .. }) && is_steady(e)).then(|| {
                    subs.push(e.clone());
                    BExpr::Param(FIRST + subs.len() - 1)
                })
            })
        })
        .filter(|c| !has_sublink(c))
        .collect();
    let scan = filter(Plan::SeqScan { table: t.name.clone(), rel: std::sync::Arc::new(rel) }, conds);
    let mut s = s.clone();
    s.enable.indexonlyscan = false;
    let mut p = &planner::plan(&scan, cat, &s, &Want::default())?.0;
    let choice = loop {
        p = match p {
            Plan::Filter { input, .. } | Plan::Project { input, .. } => input,
            p @ Plan::IndexScan { .. } => {
                let p = crate::rewrite::rewrite_plan(p, 0, &|e, _| if let BExpr::Param(i) = e { i.checked_sub(FIRST).and_then(|i| subs.get(i).cloned()) } else { None });
                let Plan::IndexScan { index, ranges, order, tree, .. } = p else { unreachable!("the same node") };
                break Some(IndexChoice { index, ranges, order, tree });
            }
            _ => break None,
        }
    };
    if let Some(m) = &s.choices {
        m.put(t.oid, qual, choice.clone());
    }
    choice
}

/// What best_index() has found for a statement that is kept (plancache.rs)
#[derive(Debug, Default)]
#[allow(clippy::type_complexity)]
pub struct Choices(std::sync::Mutex<Vec<(u32, BExpr, Option<IndexChoice>)>>);

impl Choices {
    fn get(&self, table: u32, qual: &BExpr) -> Option<Option<IndexChoice>> {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).iter().find(|c| c.0 == table && c.1 == *qual).map(|c| c.2.clone())
    }

    fn put(&self, table: u32, qual: &BExpr, c: Option<IndexChoice>) {
        let mut v = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if v.len() < 8 {
            v.push((table, qual.clone(), c));
        }
    }
}

/// IN with constants on a column of a BRIN index
pub(crate) fn brin_list(c: &BExpr, cols: &[BExpr]) -> Option<(usize, Vec<BExpr>)> {
    let made = if let BExpr::Or(..) = c { or_list(c) } else { None };
    let BExpr::InList { expr, list, negated: false } = made.as_ref().unwrap_or(c) else { return None };
    let k = cols.iter().position(|k| is_compared(expr, k))?;
    ((1..=1000).contains(&list.len()) && list.iter().all(is_const)).then(|| (k, list.clone()))
}

/// The same for an index of another access method: each condition that one
/// of its columns can be searched for
pub(crate) fn searches_for_keys(method: u32, classes: &[crate::gin::Class], cols: &[BExpr], conds: &[&BExpr]) -> Option<(Vec<KeyRangeExpr>, usize, Vec<*const BExpr>)> {
    if method == crate::opclasscmds::HASH {
        let (c, v) = conds.iter().find_map(|c| match key_condition(c, cols.first()?) {
            Some((CmpOp::Eq, v, _)) => Some((*c, v.clone())),
            _ => None,
        })?;
        return Some((vec![KeyRangeExpr { prefix: vec![v], lower: None, upper: None, not_null: false, nulls: 0, checks: vec![], search: vec![] }], 0, vec![c]));
    }
    let mut search = Vec::new();
    let mut used = Vec::new();
    for (column, key) in cols.iter().enumerate() {
        for c in conds {
            let class = classes.get(column);
            if let Some((strategy, value, _)) = crate::gist::clause_of(method, c, key, &is_steady).filter(|f| class.is_none_or(|c| crate::gin::searchable(*c, f.0))) {
                search.push(crate::gist::SearchExpr { column, strategy, value: value.clone() });
                used.push(*c as *const BExpr);
            }
        }
    }
    let range = |search| KeyRangeExpr { prefix: vec![], lower: None, upper: None, not_null: false, nulls: 0, checks: vec![], search };
    // IN (constants): what one of the values matches
    if method == crate::brin::BRIN
        && let Some((column, list, c)) = conds.iter().find_map(|c| brin_list(c, cols).map(|(k, l)| (k, l, *c)))
    {
        let each = |v: &BExpr| range(search.iter().cloned().chain([crate::gist::SearchExpr { column, strategy: crate::gist::Strategy::Cmp(CmpOp::Eq), value: v.clone() }]).collect());
        used.push(c);
        return Some((list.iter().map(each).collect(), 0, used));
    }
    (!search.is_empty()).then(|| (vec![range(search)], 0, used))
}

/// Ranges on an index over `keys`: (ranges, leading equalities, the
/// conditions that they are made of)
pub(crate) fn ranges_for_keys(cols: &[BExpr], conds: &[&BExpr]) -> Option<(Vec<KeyRangeExpr>, usize, Vec<*const BExpr>)> {
    let found: Vec<(&BExpr, usize, Found)> = conds.iter().filter_map(|c| btree_clause(c, cols, &is_steady).map(|(k, f)| (*c, k, f))).collect();
    if found.is_empty() {
        return None;
    }
    let of = |k: usize| found.iter().filter(move |f| f.1 == k);
    let used = || found.iter().map(|f| f.0 as *const BExpr).collect::<Vec<_>>();
    // what the entries that are read have to match, too
    use crate::storage::codec::Test;
    let checks = |from: usize| -> Vec<CheckExpr> {
        let list = |c: &BExpr| match if let BExpr::Or(..) = c { or_list(c) } else { None }.as_ref().unwrap_or(c) {
            BExpr::InList { list, .. } => Some((CmpOp::Eq, list.clone())),
            BExpr::ScalarArrayOp { op, right, .. } => elements(right).map(|v| (*op, v.into_iter().map(BExpr::Const).collect())),
            _ => None,
        };
        let one = |f: &(&BExpr, usize, Found)| {
            let (test, values) = match f.2 {
                Found::Equal | Found::Bound => key_condition(f.0, &cols[f.1]).map(|(op, v, _)| (Test::Cmp(op), vec![v.clone()]))?,
                Found::Array { len: Some(..=1000), .. } => list(f.0).map(|(op, v)| (Test::Cmp(op), v))?,
                Found::Null => (Test::Null, vec![]),
                Found::NotNull => (Test::NotNull, vec![]),
                _ => return None,
            };
            Some(CheckExpr { column: f.1, test, values })
        };
        found.iter().filter(|f| f.1 >= from).filter_map(one).collect()
    };
    let one = |prefix: Vec<BExpr>, nulls: u32| {
        let checks = checks(prefix.len());
        KeyRangeExpr { prefix, lower: None, upper: None, not_null: false, nulls, checks, search: vec![] }
    };
    let (mut prefix, mut nulls) = (Vec::new(), 0u32);
    for (k, key) in cols.iter().enumerate() {
        if let Some(v) = of(k).filter(|f| f.2 == Found::Equal).find_map(|f| key_condition(f.0, key)) {
            prefix.push(v.1.clone());
        } else if k < 32 && of(k).any(|f| f.2 == Found::Null) {
            nulls |= 1 << k;
            prefix.push(BExpr::Const(Datum::Null));
        } else {
            break;
        }
    }
    let eqs = prefix.len();
    if eqs == cols.len() {
        return Some((vec![one(prefix, nulls)], eqs, used()));
    }
    let next = &cols[eqs];
    // one of several constants: one range per value
    let list = of(eqs).filter(|f| matches!(f.2, Found::Array { len: Some(..=1000), equal: true })).find_map(|f| {
        let made = if let BExpr::Or(..) = f.0 { or_list(f.0) } else { None };
        match made.as_ref().unwrap_or(f.0) {
            BExpr::InList { list, .. } => Some(list.clone()),
            BExpr::ScalarArrayOp { right, .. } => {
                let mut v = elements(right)?;
                v.retain(|d| !d.is_null());
                v.sort_by(crate::types::compare_datums);
                v.dedup_by(|a, b| crate::types::compare_datums(a, b).is_eq());
                // (nothing equals NULL)
                Some(if v.is_empty() { vec![BExpr::Const(Datum::Null)] } else { v.into_iter().map(BExpr::Const).collect() })
            }
            _ => None,
        }
    });
    if let Some(list) = list {
        let ranges = list.iter().map(|v| one(prefix.iter().cloned().chain([v.clone()]).collect(), nulls)).collect();
        return Some((ranges, eqs, used()));
    }
    let (mut lower, mut upper) = (None, None);
    let mut bound = |op: CmpOp, v: &BExpr| match op {
        CmpOp::Gt if lower.is_none() => lower = Some((v.clone(), false)),
        CmpOp::Ge if lower.is_none() => lower = Some((v.clone(), true)),
        CmpOp::Lt if upper.is_none() => upper = Some((v.clone(), false)),
        CmpOp::Le if upper.is_none() => upper = Some((v.clone(), true)),
        _ => {}
    };
    for f in of(eqs) {
        match f.2 {
            Found::Bound => {
                if let Some((op, v, _)) = key_condition(f.0, next) {
                    bound(op, v);
                }
            }
            // (the first columns can be equal)
            Found::Row => {
                if let Some((_, BExpr::RowCompare { ops, .. })) = row_condition(f.0, cols, &is_steady)
                    && let BExpr::Cmp { op, right, .. } = &ops[0]
                {
                    bound(if matches!(op, CmpOp::Lt | CmpOp::Le) { CmpOp::Le } else { CmpOp::Ge }, right);
                }
            }
            _ => {}
        }
    }
    // (with a bound there are no NULLs anyway)
    let not_null = of(eqs).any(|f| f.2 == Found::NotNull);
    let checks = checks(eqs + usize::from(of(eqs).count() < 2));
    Some((vec![KeyRangeExpr { prefix, lower, upper, not_null, nulls, checks, search: vec![] }], eqs, used()))
}
