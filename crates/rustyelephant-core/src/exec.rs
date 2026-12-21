//! Executor: evaluates plans (src/backend/executor/node*.c) and expressions
//! (execExprInterp.c). Plans are fully materialized for now; a pull-based
//! iterator model can replace this without changing the plan shape.

use crate::analyze::{SessionInfo, is_correlated};
use crate::ast::SetOp;
use crate::catalog::{Catalog, Row};
use crate::error::{PgError, PgResult, code};
use crate::numeric::Numeric;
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
}

impl<'a> ExecCtx<'a> {
    pub fn new(catalog: &'a Catalog, rows: &'a dyn RowSource, params: &'a [Datum], session: &'a SessionInfo) -> Self {
        ExecCtx { catalog, rows, params, session, cache: RefCell::new(HashMap::new()) }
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
    match p {
        Plan::Result => Ok(vec![vec![]]),
        Plan::Values { rows } => Ok(rows.clone()),
        Plan::FunctionScan { func, args, ordinality } => {
            let empty: Row = vec![];
            let mut vals = Vec::with_capacity(args.len());
            for a in args {
                vals.push(eval(a, &empty, ctx, outer)?);
            }
            let out = srf_eval(*func, &vals)?;
            Ok(out
                .into_iter()
                .enumerate()
                .map(|(i, d)| if *ordinality { vec![d, Datum::Int8(i as i64 + 1)] } else { vec![d] })
                .collect())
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
        Plan::SubqueryScan { query } => exec_query(query, ctx, outer),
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
                            Err(srf_eval(*func, &vals)?)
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

fn sort_cmp(a: &Datum, b: &Datum, desc: bool, nulls_first: bool) -> Ordering {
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

#[derive(Clone)]
enum AggState {
    Count(i64),
    SumInt(Option<i128>),
    SumFloat(Option<f64>),
    /// sum(float4) adds in single precision (float4pl)
    SumFloat4(Option<f32>),
    SumNumeric(Option<Numeric>),
    Avg { sum: f64, n: i64 },
    AvgNumeric { sum: Numeric, n: i64 },
    SumInterval(Option<crate::datetime::Interval>),
    AvgInterval { sum: crate::datetime::Interval, n: i64 },
    MinMax(Option<Datum>),
    Bool(Option<bool>),
    Str(Option<String>),
    Arr(Option<Vec<Datum>>),
    FloatAccum(crate::adt::float::Accum),
    /// numeric_accum's NumericAggState: N, sumX, sumX2 and the special
    /// value counts
    NumAccum { n: i64, sum_x: Numeric, sum_x2: Numeric, nan: i64, pinf: i64, ninf: i64 },
    Regr(crate::adt::float::RegrAccum),
}

fn init_state(a: &AggSpec) -> AggState {
    match a.func {
        AggFunc::CountStar | AggFunc::Count => AggState::Count(0),
        AggFunc::Sum => match a.result_type {
            DataType::Interval => AggState::SumInterval(None),
            DataType::Int8 => AggState::SumInt(None),
            DataType::Numeric(_) => AggState::SumNumeric(None),
            DataType::Float4 => AggState::SumFloat4(None),
            _ => AggState::SumFloat(None),
        },
        AggFunc::Avg if a.result_type == DataType::Interval => AggState::AvgInterval { sum: Default::default(), n: 0 },
        AggFunc::Avg => {
            if a.result_type.is_decimal() { AggState::AvgNumeric { sum: Numeric::zero(), n: 0 } } else { AggState::Avg { sum: 0.0, n: 0 } }
        }
        AggFunc::Min | AggFunc::Max => AggState::MinMax(None),
        AggFunc::BoolAnd | AggFunc::BoolOr => AggState::Bool(None),
        AggFunc::StringAgg => AggState::Str(None),
        AggFunc::ArrayAgg => AggState::Arr(None),
        AggFunc::FloatAccum(_) => AggState::FloatAccum(Default::default()),
        AggFunc::NumericAccum(_) => AggState::NumAccum { n: 0, sum_x: Numeric::zero(), sum_x2: Numeric::zero(), nan: 0, pinf: 0, ninf: 0 },
        AggFunc::Regr(_) => AggState::Regr(Default::default()),
    }
}

fn advance(a: &AggSpec, st: &mut AggState, args: &[Datum]) -> PgResult<()> {
    // strict transition functions skip NULL inputs
    // (array_agg is not strict: it keeps NULLs)
    if !matches!(a.func, AggFunc::CountStar | AggFunc::ArrayAgg) && args.first().is_some_and(|d| d.is_null()) {
        return Ok(());
    }
    match st {
        AggState::FloatAccum(acc) => acc.add(args[0].as_f64().unwrap())?,
        AggState::NumAccum { n, sum_x, sum_x2, nan, pinf, ninf } => {
            // do_numeric_accum()
            let x = args[0].as_numeric().unwrap();
            if !x.is_finite() {
                if x.is_nan() {
                    *nan += 1;
                } else if x.is_negative() {
                    *ninf += 1;
                } else {
                    *pinf += 1;
                }
            } else {
                *n += 1;
                *sum_x = sum_x.add(&x)?;
                *sum_x2 = sum_x2.add(&x.mul(&x)?)?;
            }
        }
        AggState::Regr(acc) => {
            // strict in both arguments
            if args[1].is_null() {
                return Ok(());
            }
            acc.add(args[0].as_f64().unwrap(), args[1].as_f64().unwrap())?
        }
        AggState::SumInterval(s) => {
            let Datum::Interval(v) = args[0] else { return Ok(()) };
            *s = Some(match s {
                None => v,
                Some(c) => crate::datetime::interval_add(c, &v)?,
            });
        }
        AggState::AvgInterval { sum, n } => {
            if let Datum::Interval(v) = args[0] {
                *sum = crate::datetime::interval_add(sum, &v)?;
                *n += 1;
            }
        }
        AggState::SumNumeric(s) => {
            let v = args[0].as_numeric().unwrap();
            *s = Some(match s {
                None => v,
                Some(c) => c.add(&v)?,
            });
        }
        AggState::AvgNumeric { sum, n } => {
            *sum = sum.add(&args[0].as_numeric().unwrap())?;
            *n += 1;
        }
        AggState::Count(n) => *n += 1,
        AggState::SumInt(s) => *s = Some(s.unwrap_or(0) + args[0].as_i64().unwrap() as i128),
        AggState::SumFloat(s) => *s = Some(s.unwrap_or(0.0) + args[0].as_f64().unwrap()),
        AggState::SumFloat4(s) => *s = Some(s.unwrap_or(0.0) + args[0].as_f64().unwrap() as f32),
        AggState::Avg { sum, n } => {
            *sum += args[0].as_f64().unwrap();
            *n += 1;
        }
        AggState::MinMax(cur) => {
            let replace = match cur {
                None => true,
                Some(c) => {
                    let o = compare_datums(&args[0], c);
                    if a.func == AggFunc::Min { o == Ordering::Less } else { o == Ordering::Greater }
                }
            };
            if replace {
                *cur = Some(args[0].clone());
            }
        }
        AggState::Bool(cur) => {
            let v = args[0].as_bool().unwrap();
            *cur = Some(match cur {
                None => v,
                Some(c) => if a.func == AggFunc::BoolAnd { *c && v } else { *c || v },
            });
        }
        AggState::Arr(cur) => cur.get_or_insert_with(Vec::new).push(args[0].clone()),
        AggState::Str(cur) => {
            let v = args[0].to_text().unwrap();
            match cur {
                None => *cur = Some(v),
                Some(c) => {
                    if let Some(d) = args.get(1).and_then(|d| d.to_text()) {
                        c.push_str(&d);
                    }
                    c.push_str(&v);
                }
            }
        }
    }
    Ok(())
}

fn finalize(a: &AggSpec, st: &AggState) -> PgResult<Datum> {
    Ok(match st {
        AggState::NumAccum { n, sum_x, sum_x2, nan, pinf, ninf } => {
            use crate::adt::float::AccumFinal as A;
            let AggFunc::NumericAccum(f) = a.func else { unreachable!() };
            let total = n + nan + pinf + ninf;
            let sample = matches!(f, A::VarSamp | A::StddevSamp);
            if total == 0 || (sample && total <= 1) {
                Datum::Null
            } else if nan + pinf + ninf > 0 {
                // NaN or infinite inputs make the result NaN
                Datum::Numeric(Numeric::nan())
            } else {
                match crate::numeric::stddev_internal(*n, sum_x, sum_x2, matches!(f, A::VarPop | A::VarSamp), sample)? {
                    Some(v) => Datum::Numeric(v),
                    None => Datum::Null,
                }
            }
        }
        AggState::FloatAccum(acc) => {
            let AggFunc::FloatAccum(f) = a.func else { unreachable!() };
            acc.finish(f).map(Datum::Float8).unwrap_or(Datum::Null)
        }
        AggState::Regr(acc) => {
            let AggFunc::Regr(f) = a.func else { unreachable!() };
            match (f, acc.finish(f)) {
                (crate::adt::float::RegrFinal::Count, Some(c)) => Datum::Int8(c as i64),
                (_, v) => v.map(Datum::Float8).unwrap_or(Datum::Null),
            }
        }
        AggState::Arr(None) => Datum::Null,
        AggState::Arr(Some(v)) => crate::types::ArrayVal::new(v.clone(), &a.arg_type),
        AggState::Count(n) => Datum::Int8(*n),
        AggState::SumInt(None) | AggState::SumFloat(None) => Datum::Null,
        AggState::SumInt(Some(s)) => {
            Datum::Int8(i64::try_from(*s).map_err(|_| PgError::new(code::NUMERIC_VALUE_OUT_OF_RANGE, "bigint out of range"))?)
        }
        AggState::SumFloat(Some(s)) => Datum::Float8(*s),
        AggState::SumFloat4(s) => s.map(Datum::Float4).unwrap_or(Datum::Null),
        AggState::SumNumeric(s) => s.clone().map(Datum::Numeric).unwrap_or(Datum::Null),
        AggState::SumInterval(s) => s.map(Datum::Interval).unwrap_or(Datum::Null),
        AggState::AvgInterval { n: 0, .. } => Datum::Null,
        AggState::AvgInterval { sum, n } => Datum::Interval(crate::datetime::interval_div(sum, *n as f64)?),
        AggState::AvgNumeric { n: 0, .. } => Datum::Null,
        AggState::AvgNumeric { sum, n } => Datum::Numeric(sum.div(&Numeric::from_i64(*n))?),
        AggState::Avg { n: 0, .. } => Datum::Null,
        AggState::Avg { sum, n } => Datum::Float8(sum / *n as f64),
        AggState::MinMax(v) => v.clone().unwrap_or(Datum::Null),
        AggState::Bool(v) => v.map(Datum::Bool).unwrap_or(Datum::Null),
        AggState::Str(v) => v.clone().map(Datum::Text).unwrap_or(Datum::Null),
    })
}

fn exec_agg(rows: Vec<Row>, keys: &[BExpr], aggs: &[AggSpec], ctx: &ExecCtx, outer: Option<&Outer>) -> PgResult<Vec<Row>> {
    struct Group {
        states: Vec<AggState>,
        seen: Vec<BTreeSet<Key>>,
        /// inputs of ordered aggregates: (sort values, arguments)
        pending: Vec<Vec<(Vec<Datum>, Vec<Datum>)>>,
    }
    let new_group = || Group {
        states: aggs.iter().map(init_state).collect(),
        seen: vec![BTreeSet::new(); aggs.len()],
        pending: vec![Vec::new(); aggs.len()],
    };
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
            if a.distinct && !g.seen[i].insert(Key(args.clone())) {
                continue;
            }
            if !a.order.is_empty() {
                let mut keys = Vec::with_capacity(a.order.len());
                for k in &a.order {
                    keys.push(eval(&k.expr, r, ctx, outer)?);
                }
                g.pending[i].push((keys, args));
                continue;
            }
            advance(a, &mut g.states[i], &args)?;
        }
    }
    // plain aggregation over an empty input still yields one row
    if keys.is_empty() && groups.is_empty() {
        groups.insert(Key(vec![]), new_group());
    }
    let mut out = Vec::with_capacity(groups.len());
    for (k, mut g) in groups {
        for (i, a) in aggs.iter().enumerate() {
            if a.order.is_empty() {
                continue;
            }
            let mut inputs = std::mem::take(&mut g.pending[i]);
            // a stable sort: rows with equal keys stay in input order
            inputs.sort_by(|x, y| {
                for (n, k) in a.order.iter().enumerate() {
                    let c = sort_cmp(&x.0[n], &y.0[n], k.desc, k.nulls_first);
                    if c != Ordering::Equal {
                        return c;
                    }
                }
                Ordering::Equal
            });
            for (_, args) in inputs {
                advance(a, &mut g.states[i], &args)?;
            }
        }
        let mut row = k.0;
        for (a, s) in aggs.iter().zip(&g.states) {
            row.push(finalize(a, s)?);
        }
        out.push(row);
    }
    Ok(out)
}

// ----------------------------------------------------------------------
// Expression evaluation
// ----------------------------------------------------------------------

pub fn eval(e: &BExpr, row: &Row, ctx: &ExecCtx, outer: Option<&Outer>) -> PgResult<Datum> {
    match e {
        BExpr::Const(d) => Ok(d.clone()),
        BExpr::Column(i) => Ok(row[*i].clone()),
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
                (Some(a), Some(b)) => Ok(Datum::Text(a + &b)),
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
            let m = if *case_insensitive { like_match(&v.to_lowercase(), &p.to_lowercase()) } else { like_match(&v, &p) };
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
fn srf_eval(func: crate::syscat::Srf, vals: &[Datum]) -> PgResult<Vec<Datum>> {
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

/// POSIX regex match (textregexeq). PostgreSQL's ARE syntax is close to
/// the regex crate's for the patterns clients use; compiled patterns are
/// cached per thread.
pub fn regex_match(s: &str, pattern: &str, case_insensitive: bool) -> PgResult<bool> {
    thread_local! {
        static CACHE: RefCell<HashMap<(String, bool), regex::Regex>> = RefCell::new(HashMap::new());
    }
    CACHE.with(|c| {
        let mut c = c.borrow_mut();
        let key = (pattern.to_string(), case_insensitive);
        if !c.contains_key(&key) {
            let re = regex::RegexBuilder::new(pattern)
                .case_insensitive(case_insensitive)
                .build()
                .map_err(|e| PgError::new(code::INVALID_REGULAR_EXPRESSION, format!("invalid regular expression: {}", e.to_string().lines().last().unwrap_or("syntax error").trim())))?;
            if c.len() > 256 {
                c.clear();
            }
            c.insert(key.clone(), re);
        }
        Ok(c[&key].is_match(s))
    })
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

/// LIKE matching with % and _ and backslash escape (like_match.c).
pub fn like_match(s: &str, p: &str) -> bool {
    let s: Vec<char> = s.chars().collect();
    let p: Vec<char> = p.chars().collect();
    fn m(s: &[char], p: &[char]) -> bool {
        let mut si = 0;
        let mut pi = 0;
        let mut star: Option<(usize, usize)> = None;
        while si < s.len() {
            if pi < p.len() {
                match p[pi] {
                    '%' => {
                        star = Some((pi, si));
                        pi += 1;
                        continue;
                    }
                    '_' => {
                        si += 1;
                        pi += 1;
                        continue;
                    }
                    '\\' if pi + 1 < p.len() => {
                        if p[pi + 1] == s[si] {
                            si += 1;
                            pi += 2;
                            continue;
                        }
                    }
                    c if c == s[si] => {
                        si += 1;
                        pi += 1;
                        continue;
                    }
                    _ => {}
                }
            }
            match star {
                Some((sp, ss)) => {
                    pi = sp + 1;
                    si = ss + 1;
                    star = Some((sp, ss + 1));
                }
                None => return false,
            }
        }
        while pi < p.len() && p[pi] == '%' {
            pi += 1;
        }
        pi == p.len()
    }
    m(&s, &p)
}

#[cfg(test)]
mod tests {
    use super::like_match;

    #[test]
    fn like() {
        assert!(like_match("hello", "h%o"));
        assert!(like_match("hello", "_ello"));
        assert!(!like_match("hello", "h%x"));
        assert!(like_match("50%", "50\\%"));
        assert!(!like_match("500", "50\\%"));
        assert!(like_match("", "%"));
    }
}
