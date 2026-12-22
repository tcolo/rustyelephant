//! Executor: evaluates plans (src/backend/executor/node*.c) and expressions
//! (execExprInterp.c). Plans are fully materialized for now; a pull-based
//! iterator model can replace this without changing the plan shape.

use crate::analyze::{SessionInfo, is_correlated};
use crate::ast::SetOp;
use crate::catalog::{Catalog, Row};
use crate::error::{PgError, PgResult, code};
use crate::pg_err;
use crate::plan::*;
use crate::storage::KeyRange;
use crate::types::{DataType, Datum, cast_datum, compare_datums};
use std::cell::RefCell;
use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::rc::Rc;

/// Where scans get their rows: the storage engine under a transaction snapshot.
pub trait RowSource {
    fn scan(&self, table: &str) -> PgResult<Vec<Row>>;
    /// rows found through an index (primary key or secondary) whose key
    /// falls in the range, in index order
    fn index_scan(&self, table: &str, index: &str, range: &KeyRange) -> PgResult<Vec<Row>>;
    /// the session that the given session waits for
    fn blocking_pid(&self, _pid: i32) -> Option<i32> {
        None
    }
}

/// A source with no tables (DEFAULT expressions and the like).
pub struct NoRows;
impl RowSource for NoRows {
    fn scan(&self, table: &str) -> PgResult<Vec<Row>> {
        Err(PgError::new(code::UNDEFINED_TABLE, format!("relation \"{table}\" does not exist")))
    }
    fn index_scan(&self, table: &str, _: &str, _: &KeyRange) -> PgResult<Vec<Row>> {
        self.scan(table)
    }
}

/// Evaluate a key range for one execution; None if a bound is NULL
/// (a comparison with NULL matches nothing).
pub fn eval_range(r: &KeyRangeExpr, ctx: &ExecCtx, outer: Option<&Outer>) -> PgResult<Option<KeyRange>> {
    let empty = vec![];
    let mut prefix = Vec::with_capacity(r.prefix.len());
    for e in &r.prefix {
        let d = eval(e, &empty, ctx, outer)?;
        if d.is_null() {
            return Ok(None);
        }
        prefix.push(d);
    }
    let bound = |b: &Option<(BExpr, bool)>| -> PgResult<Result<Option<(Vec<Datum>, bool)>, ()>> {
        match b {
            None => Ok(Ok(if prefix.is_empty() { None } else { Some((prefix.clone(), true)) })),
            Some((e, incl)) => {
                let d = eval(e, &empty, ctx, outer)?;
                if d.is_null() {
                    return Ok(Err(()));
                }
                let mut k = prefix.clone();
                k.push(d);
                Ok(Ok(Some((k, *incl))))
            }
        }
    };
    let (Ok(lo), Ok(hi)) = (bound(&r.lower)?, bound(&r.upper)?) else { return Ok(None) };
    Ok(Some(KeyRange { lo, hi }))
}

pub struct ExecCtx<'a> {
    pub catalog: &'a Catalog,
    pub rows: &'a dyn RowSource,
    pub params: &'a [Datum],
    pub session: &'a SessionInfo,
    /// results of uncorrelated subqueries (InitPlans), keyed by plan address
    cache: RefCell<HashMap<usize, Rc<Vec<Row>>>>,
    /// the work tables of running recursive unions
    worktables: RefCell<HashMap<usize, Rc<Vec<Row>>>>,
}

impl<'a> ExecCtx<'a> {
    pub fn new(catalog: &'a Catalog, rows: &'a dyn RowSource, params: &'a [Datum], session: &'a SessionInfo) -> Self {
        ExecCtx { catalog, rows, params, session, cache: RefCell::new(HashMap::new()), worktables: RefCell::new(HashMap::new()) }
    }
}

/// Stack of enclosing rows for correlated subqueries.
pub struct Outer<'o> {
    row: &'o Row,
    parent: Option<&'o Outer<'o>>,
}

/// Row wrapper with SQL ordering (NULLs equal to each other), used for
/// grouping, DISTINCT and set operations.
#[derive(Clone, Debug)]
struct Key(Vec<Datum>);
impl PartialEq for Key {
    fn eq(&self, o: &Self) -> bool {
        self.cmp(o) == Ordering::Equal
    }
}
impl Eq for Key {}
impl PartialOrd for Key {
    fn partial_cmp(&self, o: &Self) -> Option<Ordering> {
        Some(self.cmp(o))
    }
}
impl Ord for Key {
    fn cmp(&self, o: &Self) -> Ordering {
        for (a, b) in self.0.iter().zip(&o.0) {
            let c = compare_datums(a, b);
            if c != Ordering::Equal {
                return c;
            }
        }
        self.0.len().cmp(&o.0.len())
    }
}

pub fn exec_query(q: &Query, ctx: &ExecCtx, outer: Option<&Outer>) -> PgResult<Vec<Row>> {
    exec_plan(&q.plan, ctx, outer)
}

pub fn exec_plan(p: &Plan, ctx: &ExecCtx, outer: Option<&Outer>) -> PgResult<Vec<Row>> {
    crate::stack::check_stack_depth()?;
    match p {
        Plan::Result => Ok(vec![vec![]]),
        Plan::Values { rows } => Ok(rows.clone()),
        Plan::ValuesScan { rows } => {
            let none: Row = vec![];
            rows.iter().map(|r| r.iter().map(|e| eval(e, &none, ctx, outer)).collect()).collect()
        }
        Plan::WorkTableScan { id } => Ok(ctx.worktables.borrow().get(id).map(|r| (**r).clone()).unwrap_or_default()),
        Plan::RecursiveUnion { id, all, nonrec, rec } => {
            // ExecRecursiveUnion()
            let mut seen = BTreeSet::new();
            let mut out = Vec::new();
            let mut work = Vec::new();
            for r in exec_plan(nonrec, ctx, outer)? {
                if *all || seen.insert(Key(r.clone())) {
                    out.push(r.clone());
                    work.push(r);
                }
            }
            while !work.is_empty() {
                ctx.worktables.borrow_mut().insert(*id, Rc::new(std::mem::take(&mut work)));
                for r in exec_plan(rec, ctx, outer)? {
                    if *all || seen.insert(Key(r.clone())) {
                        out.push(r.clone());
                        work.push(r);
                    }
                }
            }
            ctx.worktables.borrow_mut().remove(id);
            Ok(out)
        }
        Plan::FunctionScan { func, args, ordinality } => {
            let empty: Row = vec![];
            let mut vals = Vec::with_capacity(args.len());
            for a in args {
                vals.push(eval(a, &empty, ctx, outer)?);
            }
            let out = srf_eval(*func, &vals, ctx)?;
            Ok(out
                .into_iter()
                .enumerate()
                .map(|(i, d)| {
                    let mut row = srf_row(*func, d);
                    if *ordinality {
                        row.push(Datum::Int8(i as i64 + 1));
                    }
                    row
                })
                .collect())
        }
        Plan::LateralFunction { left, func, args, ordinality, qual, outer: left_join, width } => {
            let mut out = Vec::new();
            for lr in exec_plan(left, ctx, outer)? {
                let mut vals = Vec::with_capacity(args.len());
                for a in args {
                    vals.push(eval(a, &lr, ctx, outer)?);
                }
                let before = out.len();
                for (i, d) in srf_eval(*func, &vals, ctx)?.into_iter().enumerate() {
                    crate::interrupt::check_for_interrupts()?;
                    let mut row = lr.clone();
                    row.extend(srf_row(*func, d));
                    if *ordinality {
                        row.push(Datum::Int8(i as i64 + 1));
                    }
                    if let Some(q) = qual
                        && eval(q, &row, ctx, outer)? != Datum::Bool(true)
                    {
                        continue;
                    }
                    out.push(row);
                }
                if *left_join && out.len() == before {
                    let mut row = lr;
                    row.extend(std::iter::repeat_n(Datum::Null, *width));
                    out.push(row);
                }
            }
            Ok(out)
        }
        Plan::SeqScan { table } => ctx.rows.scan(table),
        Plan::IndexScan { table, index, ranges } => {
            let mut evaluated = Vec::new();
            for r in ranges {
                if let Some(kr) = eval_range(r, ctx, outer)? {
                    evaluated.push(kr);
                }
            }
            if evaluated.len() > 1 {
                // IN (1, 1, 2): scan each distinct key once, in key order
                evaluated.sort_by(|a, b| match (&a.lo, &b.lo) {
                    (Some((x, _)), Some((y, _))) => Key(x.clone()).cmp(&Key(y.clone())),
                    _ => Ordering::Equal,
                });
                evaluated.dedup();
            }
            let mut out = Vec::new();
            for kr in &evaluated {
                out.extend(ctx.rows.index_scan(table, index, kr)?);
            }
            Ok(out)
        }
        Plan::IndexNestLoop { join, left, table, index, keys, qual, right_width, .. } => {
            let l = exec_plan(left, ctx, outer)?;
            let mut out = Vec::new();
            for lr in &l {
                let mut key = Vec::with_capacity(keys.len());
                let mut null = false;
                for k in keys {
                    let d = eval(k, lr, ctx, outer)?;
                    null |= d.is_null();
                    key.push(d);
                }
                let mut matched = false;
                if !null {
                    let range = KeyRange { lo: Some((key.clone(), true)), hi: Some((key, true)) };
                    for rr in ctx.rows.index_scan(table, index, &range)? {
                        let mut row = lr.clone();
                        row.extend(rr);
                        let ok = match qual {
                            None => true,
                            Some(q) => eval(q, &row, ctx, outer)? == Datum::Bool(true),
                        };
                        if ok {
                            matched = true;
                            out.push(row);
                        }
                    }
                }
                if !matched && *join == JoinType::Left {
                    let mut row = lr.clone();
                    row.extend(std::iter::repeat_n(Datum::Null, *right_width));
                    out.push(row);
                }
            }
            Ok(out)
        }
        Plan::SubqueryScan { query } => {
            // the enclosing query is a level of its own for references
            // further out; its columns are not visible (there is no LATERAL)
            let none: Row = vec![];
            exec_query(query, ctx, Some(&Outer { row: &none, parent: outer }))
        }
        Plan::Filter { input, qual } => {
            let rows = exec_plan(input, ctx, outer)?;
            let mut out = Vec::with_capacity(rows.len());
            for r in rows {
                if eval(qual, &r, ctx, outer)? == Datum::Bool(true) {
                    out.push(r);
                }
            }
            Ok(out)
        }
        Plan::NestLoop { join, left, right, qual, left_width, right_width } => {
            let l = exec_plan(left, ctx, outer)?;
            let r = exec_plan(right, ctx, outer)?;
            if matches!(join, JoinType::Inner | JoinType::Left) {
                if let Some(q) = qual {
                    if let Some(keys) = hash_keys(q, *left_width) {
                        return hash_join(*join, &l, &r, q, &keys, *right_width, ctx, outer);
                    }
                }
            }
            let mut out = Vec::new();
            let mut right_matched = vec![false; r.len()];
            for lr in &l {
                let mut matched = false;
                for (ri, rr) in r.iter().enumerate() {
                    crate::interrupt::check_for_interrupts()?;
                    let mut row = lr.clone();
                    row.extend(rr.iter().cloned());
                    let ok = match qual {
                        None => true,
                        Some(q) => eval(q, &row, ctx, outer)? == Datum::Bool(true),
                    };
                    if ok {
                        matched = true;
                        right_matched[ri] = true;
                        out.push(row);
                    }
                }
                if !matched && matches!(join, JoinType::Left | JoinType::Full) {
                    let mut row = lr.clone();
                    row.extend(std::iter::repeat_n(Datum::Null, *right_width));
                    out.push(row);
                }
            }
            if matches!(join, JoinType::Right | JoinType::Full) {
                for (ri, rr) in r.iter().enumerate() {
                    if !right_matched[ri] {
                        let mut row = vec![Datum::Null; *left_width];
                        row.extend(rr.iter().cloned());
                        out.push(row);
                    }
                }
            }
            Ok(out)
        }
        Plan::Agg { input, group_keys, aggs } => {
            let rows = exec_plan(input, ctx, outer)?;
            exec_agg(rows, group_keys, aggs, ctx, outer)
        }
        Plan::WindowAgg { input, windows, funcs } => {
            let rows = exec_plan(input, ctx, outer)?;
            crate::node_window::exec_window_agg(rows, windows, funcs, ctx, outer)
        }
        Plan::Project { input, exprs } if exprs.iter().any(|e| matches!(e, BExpr::SrfCall { .. })) => {
            // ProjectSet: set-returning functions run in lockstep; shorter
            // results are padded with NULLs
            let rows = exec_plan(input, ctx, outer)?;
            let mut out = Vec::new();
            for r in rows {
                let mut cols: Vec<Result<Datum, Vec<Datum>>> = Vec::with_capacity(exprs.len());
                for e in exprs {
                    cols.push(match e {
                        BExpr::SrfCall { func, args } => {
                            let mut vals = Vec::with_capacity(args.len());
                            for a in args {
                                vals.push(eval(a, &r, ctx, outer)?);
                            }
                            Err(srf_eval(*func, &vals, ctx)?)
                        }
                        other => Ok(eval(other, &r, ctx, outer)?),
                    });
                }
                let n = cols.iter().filter_map(|c| c.as_ref().err().map(|v| v.len())).max().unwrap_or(0);
                for i in 0..n {
                    out.push(
                        cols.iter()
                            .map(|c| match c {
                                Ok(d) => d.clone(),
                                Err(v) => v.get(i).cloned().unwrap_or(Datum::Null),
                            })
                            .collect(),
                    );
                }
            }
            Ok(out)
        }
        Plan::Project { input, exprs } => {
            let rows = exec_plan(input, ctx, outer)?;
            let mut out = Vec::with_capacity(rows.len());
            for r in rows {
                let mut o = Vec::with_capacity(exprs.len());
                for e in exprs {
                    o.push(eval(e, &r, ctx, outer)?);
                }
                out.push(o);
            }
            Ok(out)
        }
        Plan::DistinctOn { input, keys } => {
            let rows = exec_plan(input, ctx, outer)?;
            let mut seen = BTreeSet::new();
            Ok(rows.into_iter().filter(|r| seen.insert(Key(keys.iter().map(|&k| r[k].clone()).collect()))).collect())
        }
        Plan::Unique { input, width } => {
            let rows = exec_plan(input, ctx, outer)?;
            let mut seen = BTreeSet::new();
            Ok(rows.into_iter().filter(|r| seen.insert(Key(r[..*width].to_vec()))).collect())
        }
        Plan::Sort { input, keys } => {
            let rows = exec_plan(input, ctx, outer)?;
            let mut keyed = Vec::with_capacity(rows.len());
            for r in rows {
                let mut k = Vec::with_capacity(keys.len());
                for key in keys {
                    k.push(eval(&key.expr, &r, ctx, outer)?);
                }
                keyed.push((k, r));
            }
            keyed.sort_by(|(a, _), (b, _)| {
                for (i, key) in keys.iter().enumerate() {
                    let c = sort_cmp(&a[i], &b[i], key.desc, key.nulls_first);
                    if c != Ordering::Equal {
                        return c;
                    }
                }
                Ordering::Equal
            });
            Ok(keyed.into_iter().map(|(_, r)| r).collect())
        }
        Plan::Limit { input, limit, offset } => {
            let empty = vec![];
            let lim = match limit {
                Some(e) => match eval(e, &empty, ctx, outer)? {
                    Datum::Null => None,
                    d => {
                        let v = d.as_i64().unwrap_or(0);
                        if v < 0 {
                            return pg_err!(code::INVALID_ROW_COUNT, "LIMIT must not be negative");
                        }
                        Some(v as usize)
                    }
                },
                None => None,
            };
            let off = match offset {
                Some(e) => match eval(e, &empty, ctx, outer)? {
                    Datum::Null => 0,
                    d => {
                        let v = d.as_i64().unwrap_or(0);
                        if v < 0 {
                            return pg_err!("2201X", "OFFSET must not be negative");
                        }
                        v as usize
                    }
                },
                None => 0,
            };
            let rows = exec_plan(input, ctx, outer)?;
            let it = rows.into_iter().skip(off);
            Ok(match lim {
                Some(n) => it.take(n).collect(),
                None => it.collect(),
            })
        }
        Plan::Trim { input, width } => {
            let rows = exec_plan(input, ctx, outer)?;
            Ok(rows.into_iter().map(|mut r| {
                r.truncate(*width);
                r
            }).collect())
        }
        Plan::SetOp { op, all, left, right } => {
            let l = exec_plan(left, ctx, outer)?;
            let r = exec_plan(right, ctx, outer)?;
            Ok(set_op(*op, *all, l, r))
        }
    }
}

fn set_op(op: SetOp, all: bool, l: Vec<Row>, r: Vec<Row>) -> Vec<Row> {
    match (op, all) {
        (SetOp::Union, true) => {
            let mut l = l;
            l.extend(r);
            l
        }
        (SetOp::Union, false) => {
            let mut seen = BTreeSet::new();
            l.into_iter().chain(r).filter(|x| seen.insert(Key(x.clone()))).collect()
        }
        (SetOp::Intersect | SetOp::Except, _) => {
            let mut counts: BTreeMap<Key, usize> = BTreeMap::new();
            for x in r {
                *counts.entry(Key(x)).or_default() += 1;
            }
            let mut out = Vec::new();
            let mut emitted = BTreeSet::new();
            for x in l {
                let k = Key(x.clone());
                let c = counts.get(&k).copied().unwrap_or(0);
                match op {
                    SetOp::Intersect => {
                        if c > 0 {
                            if all {
                                *counts.get_mut(&k).unwrap() -= 1;
                                out.push(x);
                            } else if emitted.insert(k) {
                                out.push(x);
                            }
                        }
                    }
                    _ => {
                        if all {
                            if c > 0 {
                                *counts.get_mut(&k).unwrap() -= 1;
                            } else {
                                out.push(x);
                            }
                        } else if c == 0 && emitted.insert(k) {
                            out.push(x);
                        }
                    }
                }
            }
            out
        }
    }
}

pub fn sort_cmp(a: &Datum, b: &Datum, desc: bool, nulls_first: bool) -> Ordering {
    match (a.is_null(), b.is_null()) {
        (true, true) => Ordering::Equal,
        (true, false) => if nulls_first { Ordering::Less } else { Ordering::Greater },
        (false, true) => if nulls_first { Ordering::Greater } else { Ordering::Less },
        _ => {
            let c = compare_datums(a, b);
            if desc { c.reverse() } else { c }
        }
    }
}

// ----------------------------------------------------------------------
// Aggregation (nodeAgg.c)
// ----------------------------------------------------------------------

/// A pathkey of the presorted-aggregate choice: expression and direction
#[derive(Clone, Copy)]
struct PathKey<'a> {
    expr: &'a BExpr,
    desc: bool,
    nulls_first: bool,
}

impl PartialEq for PathKey<'_> {
    fn eq(&self, o: &Self) -> bool {
        self.expr == o.expr && self.desc == o.desc && self.nulls_first == o.nulls_first
    }
}

/// make_pathkeys_for_sortclauses() / append_pathkeys(): constants and
/// repeated expressions are redundant
fn append_pathkeys<'a>(mut target: Vec<PathKey<'a>>, source: impl IntoIterator<Item = PathKey<'a>>) -> Vec<PathKey<'a>> {
    for k in source {
        if matches!(k.expr, BExpr::Const(_)) || target.iter().any(|t| t.expr == k.expr) {
            continue;
        }
        target.push(k);
    }
    target
}

/// The sort an ordered or DISTINCT aggregate wants of its input
fn agg_pathkeys(a: &AggSpec) -> Vec<PathKey<'_>> {
    if a.distinct {
        append_pathkeys(vec![], a.args.iter().map(|e| PathKey { expr: e, desc: false, nulls_first: false }))
    } else {
        append_pathkeys(vec![], a.order.iter().map(|k| PathKey { expr: &k.expr, desc: k.desc, nulls_first: k.nulls_first }))
    }
}

#[derive(PartialEq)]
enum PathkeysCmp {
    Equal,
    Better1,
    Better2,
    Different,
}

/// compare_pathkeys()
fn compare_pathkeys(a: &[PathKey], b: &[PathKey]) -> PathkeysCmp {
    for (x, y) in a.iter().zip(b) {
        if x != y {
            return PathkeysCmp::Different;
        }
    }
    match a.len().cmp(&b.len()) {
        Ordering::Equal => PathkeysCmp::Equal,
        Ordering::Greater => PathkeysCmp::Better1,
        Ordering::Less => PathkeysCmp::Better2,
    }
}

/// planner.c adjust_group_pathkeys_for_groupagg(): the input sort that
/// serves the most ordered/DISTINCT aggregates, and which aggregates it
/// presorts
fn presorted_aggregates<'a>(keys: &'a [BExpr], aggs: &'a [AggSpec]) -> (Vec<PathKey<'a>>, Vec<bool>) {
    let group: Vec<PathKey> = append_pathkeys(vec![], keys.iter().map(|e| PathKey { expr: e, desc: false, nulls_first: false }));
    let mut unprocessed: Vec<usize> = aggs
        .iter()
        .enumerate()
        .filter(|(_, a)| a.distinct || !a.order.is_empty())
        // a FILTER is only allowed when the arguments are plain columns or
        // constants
        .filter(|(_, a)| a.filter.is_none() || a.args.iter().all(|e| matches!(e, BExpr::Column(_) | BExpr::Const(_))))
        .map(|(i, _)| i)
        .collect();
    let mut best: Vec<PathKey> = vec![];
    let mut best_aggs: Vec<usize> = vec![];
    while unprocessed.len() > best_aggs.len() {
        let mut curr: Option<Vec<PathKey>> = None;
        let mut indexes = vec![];
        for &i in &unprocessed {
            let pk = append_pathkeys(group.clone(), agg_pathkeys(&aggs[i]));
            match &curr {
                None => {
                    curr = Some(pk);
                    indexes.push(i);
                }
                Some(c) => match compare_pathkeys(c, &pk) {
                    PathkeysCmp::Better2 => {
                        curr = Some(pk);
                        indexes.push(i);
                    }
                    PathkeysCmp::Better1 | PathkeysCmp::Equal => indexes.push(i),
                    PathkeysCmp::Different => {}
                },
            }
        }
        unprocessed.retain(|i| !indexes.contains(i));
        if indexes.len() > best_aggs.len() {
            best_aggs = indexes;
            best = curr.unwrap_or_default();
        }
    }
    let presorted = (0..aggs.len()).map(|i| best_aggs.contains(&i)).collect();
    (best, presorted)
}

fn exec_agg(mut rows: Vec<Row>, keys: &[BExpr], aggs: &[AggSpec], ctx: &ExecCtx, outer: Option<&Outer>) -> PgResult<Vec<Row>> {
    use crate::node_agg as na;
    struct Group {
        states: Vec<na::PerGroup>,
        /// presorted DISTINCT aggregates: the previous input
        last: Vec<Option<Vec<Datum>>>,
        /// inputs of aggregates that sort for themselves: (sort values,
        /// arguments)
        pending: Vec<Vec<(Vec<Datum>, Vec<Datum>)>>,
    }
    let (sort, presorted) = presorted_aggregates(keys, aggs);
    if !sort.is_empty() {
        // the Sort below the Agg node
        let mut keyed = Vec::with_capacity(rows.len());
        for r in rows {
            let mut k = Vec::with_capacity(sort.len());
            for p in &sort {
                k.push(eval(p.expr, &r, ctx, outer)?);
            }
            keyed.push((k, r));
        }
        keyed.sort_by(|x, y| {
            for (n, p) in sort.iter().enumerate() {
                let c = sort_cmp(&x.0[n], &y.0[n], p.desc, p.nulls_first);
                if c != Ordering::Equal {
                    return c;
                }
            }
            Ordering::Equal
        });
        rows = keyed.into_iter().map(|(_, r)| r).collect();
    }
    let new_group = || Group {
        states: aggs.iter().map(|a| na::initialize(&a.def)).collect(),
        last: vec![None; aggs.len()],
        pending: vec![Vec::new(); aggs.len()],
    };
    let same = |a: &[Datum], b: &[Datum]| a.iter().zip(b).all(|(x, y)| (x.is_null() && y.is_null()) || (!x.is_null() && !y.is_null() && compare_datums(x, y) == Ordering::Equal));
    let mut groups: BTreeMap<Key, Group> = BTreeMap::new();
    for r in &rows {
        let mut k = Vec::with_capacity(keys.len());
        for e in keys {
            k.push(eval(e, r, ctx, outer)?);
        }
        let g = groups.entry(Key(k)).or_insert_with(new_group);
        for (i, a) in aggs.iter().enumerate() {
            if let Some(f) = &a.filter
                && eval(f, r, ctx, outer)? != Datum::Bool(true) {
                    continue;
                }
            let mut args = Vec::with_capacity(a.args.len());
            for e in &a.args {
                args.push(eval(e, r, ctx, outer)?);
            }
            if presorted[i] || (!a.distinct && a.order.is_empty()) {
                if a.distinct {
                    // presorted: duplicates are adjacent
                    if g.last[i].as_ref().is_some_and(|p| same(p, &args)) {
                        continue;
                    }
                    g.last[i] = Some(args.clone());
                }
                na::advance(&a.def, &mut g.states[i], &args, &a.arg_type)?;
                continue;
            }
            // process_ordered_aggregate_*(): sort the inputs (by the
            // arguments for DISTINCT), then skip duplicates
            let sort_vals = if a.distinct && a.order.is_empty() {
                args.clone()
            } else {
                let mut v = Vec::with_capacity(a.order.len());
                for k in &a.order {
                    v.push(eval(&k.expr, r, ctx, outer)?);
                }
                v
            };
            g.pending[i].push((sort_vals, args));
        }
    }
    // plain aggregation over an empty input still yields one row
    if keys.is_empty() && groups.is_empty() {
        groups.insert(Key(vec![]), new_group());
    }
    let mut out = Vec::with_capacity(groups.len());
    for (k, mut g) in groups {
        for (i, a) in aggs.iter().enumerate() {
            if g.pending[i].is_empty() {
                continue;
            }
            let mut inputs = std::mem::take(&mut g.pending[i]);
            let dirs: Vec<(bool, bool)> =
                if a.distinct && a.order.is_empty() { vec![(false, false); a.args.len()] } else { a.order.iter().map(|k| (k.desc, k.nulls_first)).collect() };
            inputs.sort_by(|x, y| {
                for (n, (desc, nf)) in dirs.iter().enumerate() {
                    let c = sort_cmp(&x.0[n], &y.0[n], *desc, *nf);
                    if c != Ordering::Equal {
                        return c;
                    }
                }
                Ordering::Equal
            });
            let mut prev: Option<Vec<Datum>> = None;
            for (_, args) in inputs {
                if a.distinct {
                    if prev.as_ref().is_some_and(|p| same(p, &args)) {
                        continue;
                    }
                    prev = Some(args.clone());
                }
                na::advance(&a.def, &mut g.states[i], &args, &a.arg_type)?;
            }
        }
        let mut row = k.0;
        for (a, s) in aggs.iter().zip(&g.states) {
            row.push(na::finalize(&a.def, s, &a.arg_type)?);
        }
        out.push(row);
    }
    Ok(out)
}

// ----------------------------------------------------------------------
// Expression evaluation
// ----------------------------------------------------------------------

pub fn eval(e: &BExpr, row: &Row, ctx: &ExecCtx, outer: Option<&Outer>) -> PgResult<Datum> {
    // every loop over rows comes through here
    crate::interrupt::check_for_interrupts()?;
    match e {
        BExpr::Const(d) => Ok(d.clone()),
        BExpr::Column(i) => Ok(row[*i].clone()),
        BExpr::WindowRef(k) => Ok(crate::node_window::window_ref(row, *k)),
        BExpr::OuterColumn { levels_up, index } => {
            let mut o = outer;
            for _ in 1..*levels_up {
                o = o.and_then(|x| x.parent);
            }
            Ok(o.map(|x| x.row[*index].clone()).unwrap_or(Datum::Null))
        }
        BExpr::Param(i) => ctx
            .params
            .get(*i)
            .cloned()
            .ok_or_else(|| PgError::new(code::UNDEFINED_PARAMETER, format!("there is no parameter ${}", i + 1))),
        BExpr::Arith { op, ty, left, right } => {
            let l = eval(left, row, ctx, outer)?;
            let r = eval(right, row, ctx, outer)?;
            if l.is_null() || r.is_null() {
                return Ok(Datum::Null);
            }
            arith(*op, ty, &l, &r)
        }
        BExpr::Neg { ty, expr } => {
            let v = eval(expr, row, ctx, outer)?;
            if v.is_null() {
                return Ok(v);
            }
            if ty.is_integer() {
                let i = v.as_i64().unwrap();
                make_int(i.checked_neg().ok_or_else(|| int_range(ty))?, ty)
            } else if ty.is_decimal() {
                Ok(Datum::Numeric(v.as_numeric().unwrap().neg()))
            } else {
                Ok(make_float(-v.as_f64().unwrap(), ty))
            }
        }
        BExpr::Cmp { op, left, right } => {
            let l = eval(left, row, ctx, outer)?;
            let r = eval(right, row, ctx, outer)?;
            if l.is_null() || r.is_null() {
                return Ok(Datum::Null);
            }
            let c = compare_datums(&l, &r);
            Ok(Datum::Bool(match op {
                CmpOp::Eq => c == Ordering::Equal,
                CmpOp::Ne => c != Ordering::Equal,
                CmpOp::Lt => c == Ordering::Less,
                CmpOp::Le => c != Ordering::Greater,
                CmpOp::Gt => c == Ordering::Greater,
                CmpOp::Ge => c != Ordering::Less,
            }))
        }
        BExpr::Concat(l, r) => {
            let l = eval(l, row, ctx, outer)?;
            let r = eval(r, row, ctx, outer)?;
            match (l.to_text(), r.to_text()) {
                (Some(a), Some(b)) => {
                    crate::memory::check_alloc_size(a.len() + b.len())?;
                    Ok(Datum::Text(a + &b))
                }
                _ => Ok(Datum::Null),
            }
        }
        BExpr::And(l, r) => {
            let a = eval(l, row, ctx, outer)?;
            if a == Datum::Bool(false) {
                return Ok(a);
            }
            let b = eval(r, row, ctx, outer)?;
            Ok(match (a, b) {
                (_, Datum::Bool(false)) => Datum::Bool(false),
                (Datum::Bool(true), Datum::Bool(true)) => Datum::Bool(true),
                _ => Datum::Null,
            })
        }
        BExpr::Or(l, r) => {
            let a = eval(l, row, ctx, outer)?;
            if a == Datum::Bool(true) {
                return Ok(a);
            }
            let b = eval(r, row, ctx, outer)?;
            Ok(match (a, b) {
                (_, Datum::Bool(true)) => Datum::Bool(true),
                (Datum::Bool(false), Datum::Bool(false)) => Datum::Bool(false),
                _ => Datum::Null,
            })
        }
        BExpr::Not(x) => Ok(match eval(x, row, ctx, outer)? {
            Datum::Bool(b) => Datum::Bool(!b),
            _ => Datum::Null,
        }),
        BExpr::IsNull { expr, negated } => Ok(Datum::Bool(eval(expr, row, ctx, outer)?.is_null() != *negated)),
        BExpr::IsBool { expr, value, negated } => {
            let v = eval(expr, row, ctx, outer)?;
            let r = match (value, &v) {
                (None, Datum::Null) => true,
                (Some(b), Datum::Bool(x)) => b == x,
                _ => false,
            };
            Ok(Datum::Bool(r != *negated))
        }
        BExpr::IsDistinct { left, right, negated } => {
            let l = eval(left, row, ctx, outer)?;
            let r = eval(right, row, ctx, outer)?;
            let distinct = match (l.is_null(), r.is_null()) {
                (true, true) => false,
                (true, false) | (false, true) => true,
                _ => compare_datums(&l, &r) != Ordering::Equal,
            };
            Ok(Datum::Bool(distinct != *negated))
        }
        BExpr::InList { expr, list, negated } => {
            let v = eval(expr, row, ctx, outer)?;
            if v.is_null() {
                return Ok(Datum::Null);
            }
            let mut saw_null = false;
            for x in list {
                let d = eval(x, row, ctx, outer)?;
                if d.is_null() {
                    saw_null = true;
                } else if compare_datums(&v, &d) == Ordering::Equal {
                    return Ok(Datum::Bool(!*negated));
                }
            }
            Ok(if saw_null { Datum::Null } else { Datum::Bool(*negated) })
        }
        BExpr::Like { expr, pattern, case_insensitive, negated } => {
            let v = eval(expr, row, ctx, outer)?;
            let p = eval(pattern, row, ctx, outer)?;
            let (Some(v), Some(p)) = (v.to_text(), p.to_text()) else { return Ok(Datum::Null) };
            let m = crate::adt::like::like(&v, &p, *case_insensitive)?;
            Ok(Datum::Bool(m != *negated))
        }
        BExpr::Case { whens, else_expr } => {
            for (c, r) in whens {
                if eval(c, row, ctx, outer)? == Datum::Bool(true) {
                    return eval(r, row, ctx, outer);
                }
            }
            match else_expr {
                Some(e) => eval(e, row, ctx, outer),
                None => Ok(Datum::Null),
            }
        }
        BExpr::Cast { expr, from, to, explicit } => {
            let v = eval(expr, row, ctx, outer)?;
            if let DataType::Reg(k) = to {
                if v.is_null() {
                    return Ok(v);
                }
                if from.is_string() || *from == DataType::Unknown {
                    return crate::syscat::datum_in(ctx.catalog, ctx.session, &v.to_text().unwrap_or_default(), to);
                }
                let d = cast_datum(v, from, to, *explicit)?;
                return Ok(crate::syscat::reg_fill(ctx.catalog, ctx.session, *k, d));
            }
            cast_datum(v, from, to, *explicit)
        }
        BExpr::ArrayCons { items, elem } => {
            let mut vals = Vec::with_capacity(items.len());
            for x in items {
                vals.push(eval(x, row, ctx, outer)?);
            }
            Ok(crate::types::ArrayVal::new(vals, elem))
        }
        BExpr::Subscript { expr, index } => {
            let a = eval(expr, row, ctx, outer)?;
            let i = eval(index, row, ctx, outer)?;
            match (a, i.as_i64()) {
                (Datum::Array(a), Some(i)) => Ok(a.get(i)),
                // name[i]: its bytes, from 0 to NAMEDATALEN - 1
                (Datum::Text(s), Some(i)) if (0..64).contains(&i) => {
                    Ok(Datum::Text(s.as_bytes().get(i as usize).map(|b| (*b as char).to_string()).unwrap_or_default()))
                }
                _ => Ok(Datum::Null),
            }
        }
        BExpr::ScalarArrayOp { op, left, right, all } => {
            let l = eval(left, row, ctx, outer)?;
            let r = eval(right, row, ctx, outer)?;
            let Datum::Array(a) = r else { return Ok(Datum::Null) };
            if a.items.is_empty() {
                return Ok(Datum::Bool(*all));
            }
            if l.is_null() {
                return Ok(Datum::Null);
            }
            let mut saw_null = false;
            for d in &a.items {
                if d.is_null() {
                    saw_null = true;
                    continue;
                }
                let c = compare_datums(&l, d);
                let m = match op {
                    CmpOp::Eq => c == Ordering::Equal,
                    CmpOp::Ne => c != Ordering::Equal,
                    CmpOp::Lt => c == Ordering::Less,
                    CmpOp::Le => c != Ordering::Greater,
                    CmpOp::Gt => c == Ordering::Greater,
                    CmpOp::Ge => c != Ordering::Less,
                };
                if m != *all {
                    return Ok(Datum::Bool(m));
                }
            }
            Ok(if saw_null { Datum::Null } else { Datum::Bool(*all) })
        }
        BExpr::Regex { expr, pattern, case_insensitive, negated } => {
            let v = eval(expr, row, ctx, outer)?;
            let p = eval(pattern, row, ctx, outer)?;
            let (Some(v), Some(p)) = (v.to_text(), p.to_text()) else { return Ok(Datum::Null) };
            let m = regex_match(&v, &p, *case_insensitive)?;
            Ok(Datum::Bool(m != *negated))
        }
        BExpr::Context { expr, context } => eval(expr, row, ctx, outer).map_err(|e| e.with_context(context.clone())),
        BExpr::Row(items, info) => {
            let mut vals = Vec::with_capacity(items.len());
            for i in items {
                vals.push(eval(i, row, ctx, outer)?);
            }
            if info.nullable && vals.iter().all(|v| v.is_null()) {
                return Ok(Datum::Null);
            }
            Ok(crate::types::RecordVal::datum(vals, info.desc.clone()))
        }
        BExpr::JsonConv { conv, args, ty } => {
            let mut vals = Vec::with_capacity(args.len());
            for a in args {
                vals.push(eval(a, row, ctx, outer)?);
            }
            crate::adt::json::convert(*conv, &vals, ty)
        }
        BExpr::RowCompare { eqs, ops, or_equal } => {
            for (eq, op) in eqs.iter().zip(ops) {
                match eval(eq, row, ctx, outer)? {
                    Datum::Bool(true) => continue,
                    Datum::Null => return Ok(Datum::Null),
                    _ => return eval(op, row, ctx, outer),
                }
            }
            Ok(Datum::Bool(*or_equal))
        }
        BExpr::SrfCall { .. } => pg_err!(code::FEATURE_NOT_SUPPORTED, "set-returning functions are only implemented at the top of a select list"),
        BExpr::Cat { func, args, ty } => {
            let mut vals = Vec::with_capacity(args.len());
            for a in args {
                vals.push(eval(a, row, ctx, outer)?);
            }
            crate::syscat::call(*func, vals, ty, ctx)
        }
        BExpr::Func { func, args, ty } => {
            let mut vals = Vec::with_capacity(args.len());
            for a in args {
                vals.push(eval(a, row, ctx, outer)?);
            }
            crate::funcs::call(*func, vals, ty, ctx.session)
        }
        BExpr::SubLink { kind, plan, test, negated } => {
            let rows = run_sublink(plan, row, ctx, outer)?;
            match kind {
                SubLinkKind::Exists => Ok(Datum::Bool(!rows.is_empty() != *negated)),
                SubLinkKind::Quantified => unreachable!("a quantified sublink runs as its ScalarArrayOp"),
                SubLinkKind::Array => {
                    let elem = plan.columns[0].ty.clone();
                    Ok(crate::types::ArrayVal::new(rows.iter().map(|r| r[0].clone()).collect(), &elem))
                }
                SubLinkKind::Scalar => {
                    if rows.len() > 1 {
                        return pg_err!(code::CARDINALITY_VIOLATION, "more than one row returned by a subquery used as an expression");
                    }
                    Ok(rows.first().map(|r| r[0].clone()).unwrap_or(Datum::Null))
                }
                SubLinkKind::Any => {
                    let v = eval(test.as_ref().unwrap(), row, ctx, outer)?;
                    if rows.is_empty() {
                        return Ok(Datum::Bool(*negated));
                    }
                    if v.is_null() {
                        return Ok(Datum::Null);
                    }
                    let mut saw_null = false;
                    for r in rows.iter() {
                        if r[0].is_null() {
                            saw_null = true;
                        } else if compare_datums(&v, &r[0]) == Ordering::Equal {
                            return Ok(Datum::Bool(!*negated));
                        }
                    }
                    Ok(if saw_null { Datum::Null } else { Datum::Bool(*negated) })
                }
            }
        }
    }
}

fn run_sublink(q: &Query, row: &Row, ctx: &ExecCtx, outer: Option<&Outer>) -> PgResult<Rc<Vec<Row>>> {
    let key = q as *const Query as usize;
    if let Some(r) = ctx.cache.borrow().get(&key) {
        return Ok(r.clone());
    }
    let o = Outer { row, parent: outer };
    let rows = Rc::new(exec_query(q, ctx, Some(&o))?);
    if !is_correlated(q) {
        ctx.cache.borrow_mut().insert(key, rows.clone());
    }
    Ok(rows)
}

/// Rows of a set-returning function; the result type follows the arguments.
/// A function result as FROM columns: a record's fields, or the value
fn srf_row(func: crate::syscat::Srf, d: Datum) -> Row {
    match (crate::syscat::srf_columns(func), d) {
        (Some(_), Datum::Record(r)) => r.vals.clone(),
        (None, Datum::Record(r)) if func.returns_record() => r.vals.clone(),
        (Some(cs), _) => vec![Datum::Null; cs.len()],
        (None, d) => vec![d],
    }
}

fn srf_eval(func: crate::syscat::Srf, vals: &[Datum], ctx: &ExecCtx) -> PgResult<Vec<Datum>> {
    if func == crate::syscat::Srf::PgGetSequenceData {
        // pg_get_sequence_data(): NULLs for a relation that is not a sequence
        let s = vals.first().and_then(|d| d.as_oid()).and_then(|o| ctx.catalog.sequence_by_oid(o));
        let data = match (s, &ctx.session.seq) {
            (Some(s), Some(ss)) => {
                let v = crate::sequence::read_state(&ss.db.storage, s);
                vec![Datum::Int8(v.last), Datum::Bool(v.called)]
            }
            _ => vec![Datum::Null, Datum::Null],
        };
        let desc = crate::syscat::srf_desc(func);
        return Ok(vec![crate::types::RecordVal::datum(data, desc)]);
    }
    let ty = match func {
        crate::syscat::Srf::GenerateSeries => match vals.first() {
            Some(Datum::Int8(_)) => DataType::Int8,
            Some(Datum::Numeric(_)) => DataType::Numeric(None),
            _ => DataType::Int4,
        },
        crate::syscat::Srf::GenerateSeriesTs => match vals.first() {
            Some(Datum::TimestampTz(_)) => DataType::TimestampTz(None),
            _ => DataType::Timestamp(None),
        },
        _ => DataType::Unknown,
    };
    crate::syscat::srf_rows(func, vals, &ty)
}

/// Equality conjuncts of a join qual with one side reading only the left
/// input and the other only the right: (left expr, right expr over the
/// right row alone).
fn hash_keys(q: &BExpr, lw: usize) -> Option<Vec<(BExpr, BExpr)>> {
    fn conj<'a>(e: &'a BExpr, v: &mut Vec<&'a BExpr>) {
        match e {
            BExpr::And(a, b) => {
                conj(a, v);
                conj(b, v);
            }
            other => v.push(other),
        }
    }
    let mut cs = Vec::new();
    conj(q, &mut cs);
    let side = |e: &BExpr| -> Option<bool> {
        let cols = e.columns_used()?;
        if cols.is_empty() {
            None
        } else if cols.iter().all(|&i| i < lw) {
            Some(true)
        } else if cols.iter().all(|&i| i >= lw) {
            Some(false)
        } else {
            None
        }
    };
    let mut keys = Vec::new();
    for c in cs {
        if let BExpr::Cmp { op: CmpOp::Eq, left, right } = c {
            match (side(left), side(right)) {
                (Some(true), Some(false)) => keys.push(((**left).clone(), right.map_columns(&|i| i - lw))),
                (Some(false), Some(true)) => keys.push(((**right).clone(), left.map_columns(&|i| i - lw))),
                _ => {}
            }
        }
    }
    if keys.is_empty() { None } else { Some(keys) }
}

/// Hash join for inner and left joins: right rows are grouped by their key
/// values; the full qual is still checked on every candidate pair.
#[allow(clippy::too_many_arguments)]
fn hash_join(
    join: JoinType,
    l: &[Row],
    r: &[Row],
    qual: &BExpr,
    keys: &[(BExpr, BExpr)],
    right_width: usize,
    ctx: &ExecCtx,
    outer: Option<&Outer>,
) -> PgResult<Vec<Row>> {
    let mut table: BTreeMap<Key, Vec<usize>> = BTreeMap::new();
    'rows: for (i, rr) in r.iter().enumerate() {
        let mut k = Vec::with_capacity(keys.len());
        for (_, re) in keys {
            let v = eval(re, rr, ctx, outer)?;
            if v.is_null() {
                continue 'rows;
            }
            k.push(v);
        }
        table.entry(Key(k)).or_default().push(i);
    }
    let mut out = Vec::new();
    for lr in l {
        let mut k = Vec::with_capacity(keys.len());
        let mut null = false;
        for (le, _) in keys {
            let v = eval(le, lr, ctx, outer)?;
            null |= v.is_null();
            k.push(v);
        }
        let mut matched = false;
        if !null {
            if let Some(ix) = table.get(&Key(k)) {
                for &i in ix {
                    let mut row = lr.clone();
                    row.extend(r[i].iter().cloned());
                    if eval(qual, &row, ctx, outer)? == Datum::Bool(true) {
                        matched = true;
                        out.push(row);
                    }
                }
            }
        }
        if !matched && join == JoinType::Left {
            let mut row = lr.clone();
            row.extend(std::iter::repeat_n(Datum::Null, right_width));
            out.push(row);
        }
    }
    Ok(out)
}

/// textregexeq / texticregexeq (adt::regexp)
pub fn regex_match(s: &str, pattern: &str, case_insensitive: bool) -> PgResult<bool> {
    let flags = crate::adt::regexp::REG_ADVANCED | if case_insensitive { crate::adt::regexp::REG_ICASE } else { 0 };
    crate::adt::regexp::re_match(s, pattern, flags)
}

pub fn int_range(ty: &DataType) -> PgError {
    let n = match ty {
        DataType::Int2 => "smallint",
        DataType::Int8 => "bigint",
        _ => "integer",
    };
    PgError::new(code::NUMERIC_VALUE_OUT_OF_RANGE, format!("{n} out of range"))
}

pub fn make_int(v: i64, ty: &DataType) -> PgResult<Datum> {
    Ok(match ty {
        DataType::Int2 => Datum::Int2(i16::try_from(v).map_err(|_| int_range(ty))?),
        DataType::Int4 => Datum::Int4(i32::try_from(v).map_err(|_| int_range(ty))?),
        _ => Datum::Int8(v),
    })
}

fn make_float(v: f64, ty: &DataType) -> Datum {
    if *ty == DataType::Float4 { Datum::Float4(v as f32) } else { Datum::Float8(v) }
}

fn arith(op: ArithOp, ty: &DataType, l: &Datum, r: &Datum) -> PgResult<Datum> {
    let div0 = || PgError::new(code::DIVISION_BY_ZERO, "division by zero");
    if ty.is_decimal() {
        let (a, b) = (l.as_numeric().unwrap(), r.as_numeric().unwrap());
        return Ok(Datum::Numeric(match op {
            ArithOp::Add => a.add(&b)?,
            ArithOp::Sub => a.sub(&b)?,
            ArithOp::Mul => a.mul(&b)?,
            ArithOp::Div => a.div(&b)?,
            ArithOp::Mod => a.rem(&b)?,
            ArithOp::Pow => a.power(&b)?,
        }
        .check_format()?));
    }
    if ty.is_integer() {
        let (a, b) = (l.as_i64().unwrap(), r.as_i64().unwrap());
        let v = match op {
            ArithOp::Add => a.checked_add(b),
            ArithOp::Sub => a.checked_sub(b),
            ArithOp::Mul => a.checked_mul(b),
            ArithOp::Div => {
                if b == 0 {
                    return Err(div0());
                }
                a.checked_div(b)
            }
            ArithOp::Mod => {
                if b == 0 {
                    return Err(div0());
                }
                Some(a.checked_rem(b).unwrap_or(0))
            }
            ArithOp::Pow => unreachable!("no integer ^ operator"),
        };
        return make_int(v.ok_or_else(|| int_range(ty))?, ty);
    }
    // float.h: float4_pl ... float8_div with their overflow, underflow
    // and division checks; ^ is dpow()
    use crate::adt::float::{ArithKind, FloatOp, float4_arith, float8_arith};
    let (a, b) = (l.as_f64().unwrap(), r.as_f64().unwrap());
    let kind = match op {
        ArithOp::Add => ArithKind::Add,
        ArithOp::Sub => ArithKind::Sub,
        ArithOp::Mul => ArithKind::Mul,
        ArithOp::Div => ArithKind::Div,
        ArithOp::Mod => unreachable!("no float %"),
        ArithOp::Pow => return Ok(make_float(crate::adt::float::call(FloatOp::Pow, &[a, b], 0)?, ty)),
    };
    if *ty == DataType::Float4 {
        return Ok(Datum::Float4(float4_arith(kind, a as f32, b as f32)?));
    }
    Ok(make_float(float8_arith(kind, a, b)?, ty))
}
