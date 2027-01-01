//! Port of the transition machinery of src/backend/executor/nodeAgg.c
//! (PostgreSQL 19.0) and of the aggregate support functions it calls:
//! every plain aggregate runs as pg_aggregate describes it — an initial
//! value parsed from agginitval with the transition type's input function,
//! the transition function (aggtransfn) applied per input row with
//! nodeAgg.c's strictness rules, and the final function (aggfinalfn).
//!
//! The support functions come from int8.c (int8inc*), int.c/int8.c/float.c
//! /numeric.c/varlena.c/date.c/timestamp.c/oid.c/arrayfuncs.c (the
//! *larger/*smaller and bitwise transition functions), bool.c
//! (booland/boolor_statefunc), float.c (float8_accum, float8_regr_accum and
//! their finals), numeric.c (NumericAggState and Int128AggState
//! aggregates, int2/int4_sum, int2/int4_avg_accum, int8_avg), timestamp.c
//! (interval_avg_accum, interval_avg, interval_sum), array_userfuncs.c
//! (array_agg_transfn/finalfn), varlena.c (string_agg_transfn/finalfn) and
//! any_value_transfn. Internal-typed states are Rust structs.
//!
//! For partial aggregation the combine functions are here, too
//! (float8_combine, float8_regr_combine, int4_avg_combine, numeric_combine,
//! numeric_poly_combine, interval_avg_combine, array_agg_combine,
//! string_agg_combine). What the serialization functions do is one function
//! for all internal states, into a record.
//!
//! Not ported: the aggregates over types rustyelephant lacks. The ordered-set and hypothetical-set
//! aggregates are in orderedset.rs.
//!
//! Portions Copyright (c) 1996-2026, PostgreSQL Global Development Group
//! Portions Copyright (c) 1994, Regents of the University of California

use crate::adt::float::{Accum, AccumFinal, RegrAccum, RegrFinal};
use crate::datetime::Interval;
use crate::error::{PgError, PgResult, code};
use crate::exec::{ExecCtx, eval};
use crate::numeric::Numeric;
use crate::pg_err;
use crate::plan::BExpr;
use crate::types::{ArrayVal, DataType, Datum, compare_datums};
use std::cmp::Ordering;

/// numeric.c NumericAggState (sums kept exactly; maxScale is only needed
/// by the inverse transition functions)
#[derive(Debug, Clone)]
pub struct NumericAggState {
    calc_sum_x2: bool,
    n: i64,
    sum_x: Numeric,
    sum_x2: Numeric,
    nan: i64,
    pinf: i64,
    ninf: i64,
}

/// numeric.c Int128AggState
#[derive(Debug, Clone)]
pub struct Int128AggState {
    calc_sum_x2: bool,
    n: i64,
    sum_x: i128,
    sum_x2: i128,
}

/// timestamp.c IntervalAggState
#[derive(Debug, Clone, Default)]
pub struct IntervalAggState {
    n: i64,
    sum_x: Interval,
    pinf: i64,
    ninf: i64,
}

/// An internal-typed transition value
#[derive(Debug, Clone)]
pub enum Internal {
    Numeric(NumericAggState),
    Int128(Int128AggState),
    Interval(IntervalAggState),
    /// array_userfuncs.c ArrayBuildState
    ArrayBuild(Vec<Datum>),
    /// varlena.c string_agg's StringInfo, with the length of the leading
    /// delimiter to skip
    StringAgg { buf: String, cursor: usize },
    /// bytea.c bytea_string_agg's StringInfo of bytes
    ByteaAgg { buf: Vec<u8>, cursor: usize },
    /// JsonAggState and JsonbAggState
    Json(crate::adt::json::JsonAgg),
}

/// A transition value: a datum (possibly NULL) or an internal state
#[derive(Debug, Clone)]
pub enum TransValue {
    Datum(Datum),
    Internal(Box<Internal>),
}

impl TransValue {
    fn is_null(&self) -> bool {
        matches!(self, TransValue::Datum(Datum::Null))
    }
    fn datum(&self) -> &Datum {
        match self {
            TransValue::Datum(d) => d,
            TransValue::Internal(_) => &Datum::Null,
        }
    }
}

/// AggStatePerGroupData: the transition value of one group
#[derive(Debug, Clone)]
pub struct PerGroup {
    value: TransValue,
    /// noTransValue: a strict transition function with a NULL initial
    /// value takes the first non-NULL input as its state
    no_trans_value: bool,
}

/// The parts of an aggregate the executor needs (AggStatePerTransData and
/// AggStatePerAggData), from pg_aggregate and pg_proc
#[derive(Debug, Clone, PartialEq)]
pub struct AggDef {
    pub aggfnoid: u32,
    pub transfn: &'static str,
    pub transfn_strict: bool,
    pub finalfn: Option<&'static str>,
    pub finalfn_strict: bool,
    pub trans_type: u32,
    pub init: Option<Datum>,
    /// the json aggregates: which one, and its argument types
    pub json: Option<(crate::adt::json::AggKind, Vec<DataType>)>,
    /// the combine function, if there is one that can be called, and is it
    /// strict?
    pub combine: Option<(&'static str, bool)>,
    /// of a user's aggregate: calls of its functions
    pub calls: Option<Box<Calls>>,
    pub simple: Option<Simple>,
    /// the final function of an ordered-set aggregate that keeps its rows
    /// in an [`crate::orderedset::Rows`]
    pub set: Option<crate::orderedset::Final>,
}

/// Transition functions that change the value in its place
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Simple {
    /// int8inc, int8inc_any
    Count,
    /// int2_sum, int4_sum
    Sum,
    /// the *larger and *smaller ones
    Extreme(Ordering),
}

/// What a user's aggregate calls, as expressions: their columns are the
/// state and then the arguments
#[derive(Debug, Clone, PartialEq)]
pub struct Calls {
    pub trans: BExpr,
    pub finish: Option<BExpr>,
    /// the combine function, of two states
    pub combine: Option<BExpr>,
    /// its state may be changed by the final function
    pub writes: bool,
    /// the moving-aggregate implementation, and the inverse transition
    pub moving: Option<(Box<AggDef>, BExpr)>,
}

const INTERNALOID: u32 = 2281;

/// Build the definition of aggregate `aggfnoid`; None when one of its
/// support functions is not ported
pub fn agg_def(aggfnoid: u32, input: &[DataType]) -> PgResult<Option<AggDef>> {
    let Some(agg) = crate::pgcat::aggregate(aggfnoid) else { return Ok(None) };
    let Some(tf) = crate::pgcat::proc_row(agg.transfn) else { return Ok(None) };
    let ff = if agg.finalfn != 0 { crate::pgcat::proc_row(agg.finalfn) } else { None };
    let set = if crate::orderedset::is_transition(tf.src) { ff.and_then(|f| crate::orderedset::Final::from_src(f.src)) } else { None };
    if set.is_none() && (!has_transfn(tf.src, input) || ff.is_some_and(|f| !has_finalfn(f.src))) {
        return Ok(None);
    }
    // the transition type of a polymorphic aggregate follows the input
    let trans_type = match agg.transtype {
        t if crate::pgcat::parse_coerce::is_polymorphic_type(t) => input.first().map(|t| t.oid()).unwrap_or(t),
        t => t,
    };
    let init = match agg.initval {
        None => None,
        Some(s) => {
            let Some(ty) = DataType::from_oid(trans_type) else { return Ok(None) };
            Some(crate::types::datum_from_text(s, &ty)?)
        }
    };
    // nodeAgg.c: a strict transition function with no initial value takes
    // the first input as its state, so the types must agree
    if tf.strict && init.is_none() && trans_type != INTERNALOID {
        let first = input.first().map(|t| t.oid()).unwrap_or(0);
        if !crate::pgcat::parse_coerce::is_binary_coercible(first, trans_type) && first != trans_type {
            return pg_err!("42P13", "aggregate {aggfnoid} needs to have compatible input type and transition type");
        }
    }
    Ok(Some(AggDef {
        aggfnoid,
        transfn: tf.src,
        transfn_strict: tf.strict,
        finalfn: ff.map(|f| f.src),
        finalfn_strict: ff.is_some_and(|f| f.strict),
        trans_type,
        init,
        json: crate::adt::json::AggKind::from_src(tf.src).map(|k| (k, input.to_vec())),
        combine: combine_function(aggfnoid, trans_type),
        calls: None,
        set,
        simple: match tf.src {
            "int8inc" | "int8inc_any" => Some(Simple::Count),
            "int2_sum" | "int4_sum" => Some(Simple::Sum),
            src => larger_smaller(src).map(|l| Simple::Extreme(if l { Ordering::Greater } else { Ordering::Less })),
        },
    }))
}

/// initialize_aggregate()
pub fn initialize(def: &AggDef) -> PerGroup {
    PerGroup { value: TransValue::Datum(def.init.clone().unwrap_or(Datum::Null)), no_trans_value: def.init.is_none() }
}

/// advance_transition_function()
pub fn advance(def: &AggDef, g: &mut PerGroup, args: &[Datum], arg_type: &DataType, ctx: &ExecCtx) -> PgResult<()> {
    if def.transfn_strict {
        // skip any NULL input; a strict function never sees them
        if args.iter().any(|a| a.is_null()) {
            return Ok(());
        }
        if g.no_trans_value {
            // the first non-NULL input becomes the transition value
            g.value = TransValue::Datum(args[0].clone());
            g.no_trans_value = false;
            return Ok(());
        }
        if g.value.is_null() {
            // a strict transition function returned NULL: it stays NULL
            return Ok(());
        }
    }
    match (def.simple, &mut g.value) {
        (Some(Simple::Count), TransValue::Datum(Datum::Int8(n))) => {
            *n = n.checked_add(1).ok_or_else(bigint_range)?;
            return Ok(());
        }
        (Some(Simple::Sum), TransValue::Datum(Datum::Int8(n))) => {
            *n = n.wrapping_add(int_arg(&args[0]));
            return Ok(());
        }
        // (state > input) ? state : input, and the mirror image
        (Some(Simple::Extreme(keep)), TransValue::Datum(d)) => {
            if compare_datums(d, &args[0]) != keep {
                d.clone_from(&args[0]);
            }
            return Ok(());
        }
        _ => {}
    }
    let old = std::mem::replace(&mut g.value, TransValue::Datum(Datum::Null));
    g.value = match &def.calls {
        Some(c) => {
            let mut row = Vec::with_capacity(args.len() + 1);
            row.push(old.datum().clone());
            row.extend_from_slice(args);
            TransValue::Datum(eval(&c.trans, &row, ctx, None)?)
        }
        None => transfn(def, old, args, arg_type)?,
    };
    Ok(())
}

/// advance_windowaggregate_base(): take a row out again. False: the
/// aggregate has to be computed anew
pub fn retreat(def: &AggDef, inverse: &BExpr, g: &mut PerGroup, count: &mut i64, args: &[Datum], ctx: &ExecCtx) -> PgResult<bool> {
    if def.transfn_strict && args.iter().any(|a| a.is_null()) {
        return Ok(true);
    }
    // the last one: back to the initial state
    if *count == 1 {
        *g = initialize(def);
        *count = 0;
        return Ok(true);
    }
    let mut row = Vec::with_capacity(args.len() + 1);
    row.push(g.value.datum().clone());
    row.extend_from_slice(args);
    let v = eval(inverse, &row, ctx, None)?;
    if v.is_null() {
        return Ok(false);
    }
    g.value = TransValue::Datum(v);
    *count -= 1;
    Ok(true)
}

/// advance_windowaggregate(), with an inverse transition function
pub fn advance_moving(def: &AggDef, g: &mut PerGroup, count: &mut i64, args: &[Datum], arg_type: &DataType, ctx: &ExecCtx) -> PgResult<()> {
    if def.transfn_strict && args.iter().any(|a| a.is_null()) {
        return Ok(());
    }
    advance(def, g, args, arg_type, ctx)?;
    if g.value.is_null() {
        return pg_err!("22004", "moving-aggregate transition function must not return null");
    }
    *count += 1;
    Ok(())
}

// ----------------------------------------------------------------------
// partial aggregation

/// The combine function, if partial aggregates can be made and their states
/// given to another node (hasNonPartialAggs, hasNonSerialAggs)
fn combine_function(aggfnoid: u32, trans_type: u32) -> Option<(&'static str, bool)> {
    let p = crate::pgcat::partial_aggregate(aggfnoid)?;
    let f = crate::pgcat::proc_row(p.combinefn)?;
    if trans_type == INTERNALOID && (p.serialfn == 0 || p.deserialfn == 0) {
        return None;
    }
    let known = match f.src {
        "float8_combine" | "float8_regr_combine" | "int4_avg_combine" | "int8pl" => true,
        "numeric_combine" | "numeric_avg_combine" | "numeric_poly_combine" | "int8_avg_combine" | "interval_avg_combine" | "array_agg_combine" | "array_agg_array_combine" | "string_agg_combine" => trans_type == INTERNALOID,
        src => trans_type != INTERNALOID && has_transfn(src, &[]),
    };
    known.then_some((f.src, f.strict))
}

/// finalize_partialaggregate(): the state of a group, for `combine`
pub fn partial(g: &PerGroup) -> Datum {
    match &g.value {
        TransValue::Datum(d) => d.clone(),
        TransValue::Internal(i) => serialize(i),
    }
}

/// numeric_serialize() and the like
fn serialize(i: &Internal) -> Datum {
    let n = |v: i64| Datum::Int8(v);
    let wide = |v: i128| [n((v >> 64) as i64), n(v as i64)];
    let vals = match i {
        Internal::Numeric(s) => vec![n(0), Datum::Bool(s.calc_sum_x2), n(s.n), Datum::Numeric(s.sum_x.clone()), Datum::Numeric(s.sum_x2.clone()), n(s.nan), n(s.pinf), n(s.ninf)],
        Internal::Int128(s) => [n(1), Datum::Bool(s.calc_sum_x2), n(s.n)].into_iter().chain(wide(s.sum_x)).chain(wide(s.sum_x2)).collect(),
        Internal::Interval(s) => vec![n(2), n(s.n), Datum::Interval(s.sum_x), n(s.pinf), n(s.ninf)],
        Internal::ArrayBuild(items) => std::iter::once(n(3)).chain(items.iter().cloned()).collect(),
        Internal::StringAgg { buf, cursor } => vec![n(4), Datum::Text(buf.clone()), n(*cursor as i64)],
        Internal::ByteaAgg { buf, cursor } => vec![n(5), Datum::Bytea(std::sync::Arc::new(buf.clone())), n(*cursor as i64)],
        // (they have no combine functions)
        Internal::Json(_) => return Datum::Null,
    };
    crate::types::RecordVal::of_type(vals, 0)
}

/// numeric_deserialize() and the like
fn deserialize(d: &Datum) -> Option<Internal> {
    let Datum::Record(r) = d else { return None };
    let v = &r.vals;
    let n = |i: usize| v.get(i).map_or(0, int_arg);
    let wide = |i: usize| ((n(i) as i128) << 64) | (n(i + 1) as u64 as i128);
    let numeric = |i: usize| if let Some(Datum::Numeric(x)) = v.get(i) { x.clone() } else { Numeric::zero() };
    let squares = || matches!(v.get(1), Some(Datum::Bool(true)));
    Some(match (n(0), v.get(1)) {
        (0, _) => Internal::Numeric(NumericAggState { calc_sum_x2: squares(), n: n(2), sum_x: numeric(3), sum_x2: numeric(4), nan: n(5), pinf: n(6), ninf: n(7) }),
        (1, _) => Internal::Int128(Int128AggState { calc_sum_x2: squares(), n: n(2), sum_x: wide(3), sum_x2: wide(5) }),
        (2, _) => Internal::Interval(IntervalAggState { n: n(1), sum_x: if let Some(Datum::Interval(x)) = v.get(2) { *x } else { Interval::default() }, pinf: n(3), ninf: n(4) }),
        (3, _) => Internal::ArrayBuild(v[1..].to_vec()),
        (4, Some(Datum::Text(s))) => Internal::StringAgg { buf: s.clone(), cursor: n(2) as usize },
        (5, Some(Datum::Bytea(b))) => Internal::ByteaAgg { buf: b.to_vec(), cursor: n(2) as usize },
        _ => return None,
    })
}

/// advance_combine_function(): take in the state of another node
pub fn combine(def: &AggDef, g: &mut PerGroup, other: &Datum, arg_type: &DataType, ctx: &ExecCtx) -> PgResult<()> {
    let Some((src, strict)) = def.combine else { return pg_err!(code::INTERNAL_ERROR, "aggregate {} has no combine function", def.aggfnoid) };
    if def.trans_type == INTERNALOID {
        let Some(other) = deserialize(other) else { return Ok(()) };
        match internal_mut(&mut g.value) {
            None => g.value = TransValue::Internal(Box::new(other)),
            Some(mine) => merge(mine, other)?,
        }
        return Ok(());
    }
    if strict {
        if other.is_null() {
            return Ok(());
        }
        if g.no_trans_value {
            g.value = TransValue::Datum(other.clone());
            g.no_trans_value = false;
            return Ok(());
        }
        if g.value.is_null() {
            return Ok(());
        }
    }
    let old = std::mem::replace(&mut g.value, TransValue::Datum(Datum::Null)).datum().clone();
    if let Some(c) = &def.calls {
        let Some(e) = &c.combine else { return pg_err!(code::INTERNAL_ERROR, "aggregate {} has no combine function", def.aggfnoid) };
        g.value = TransValue::Datum(eval(e, &vec![old, other.clone()], ctx, None)?);
        return Ok(());
    }
    g.value = match src {
        "int8pl" => TransValue::Datum(Datum::Int8(int_arg(&old).checked_add(int_arg(other)).ok_or_else(bigint_range)?)),
        "int4_avg_combine" => {
            let ((n1, s1), (n2, s2)) = (int8_array(&old)?, int8_array(other)?);
            TransValue::Datum(ArrayVal::new(vec![Datum::Int8(n1.wrapping_add(n2)), Datum::Int8(s1.wrapping_add(s2))], &DataType::Int8))
        }
        "float8_combine" => {
            let mut acc = Accum::from_array(&float_array(&old));
            acc.combine(&Accum::from_array(&float_array(other)))?;
            to_float_array(&acc.to_array())
        }
        "float8_regr_combine" => {
            let mut acc = RegrAccum::from_array(&float_array(&old));
            acc.combine(&RegrAccum::from_array(&float_array(other)))?;
            to_float_array(&acc.to_array())
        }
        src => {
            // (a function that is a transition function, too)
            let with = AggDef { transfn: src, transfn_strict: strict, json: None, simple: None, ..def.clone() };
            transfn(&with, TransValue::Datum(old), std::slice::from_ref(other), arg_type)?
        }
    };
    Ok(())
}

/// numeric_combine(), numeric_poly_combine(), interval_avg_combine(),
/// array_agg_combine(), string_agg_combine()
fn merge(mine: &mut Internal, other: Internal) -> PgResult<()> {
    match (mine, other) {
        (Internal::Numeric(a), Internal::Numeric(b)) => {
            a.nan += b.nan;
            a.pinf += b.pinf;
            a.ninf += b.ninf;
            if b.n > 0 {
                a.n += b.n;
                a.sum_x = a.sum_x.add(&b.sum_x)?;
                a.sum_x2 = a.sum_x2.add(&b.sum_x2)?;
            }
        }
        (Internal::Int128(a), Internal::Int128(b)) => {
            a.n += b.n;
            a.sum_x += b.sum_x;
            a.sum_x2 += b.sum_x2;
        }
        (Internal::Interval(a), Internal::Interval(b)) => {
            a.pinf += b.pinf;
            a.ninf += b.ninf;
            if b.n > 0 {
                a.n += b.n;
                a.sum_x = crate::datetime::interval_add(&a.sum_x, &b.sum_x)?;
            }
        }
        (Internal::ArrayBuild(a), Internal::ArrayBuild(b)) => {
            if let (Some(Datum::Array(_)), Some(_)) = (a.first(), b.first()) {
                crate::adt::arrays::check_accumulated(a, &b[0])?;
            }
            a.extend(b);
        }
        (Internal::StringAgg { buf, .. }, Internal::StringAgg { buf: more, .. }) => crate::memory::append(buf, &more)?,
        (Internal::ByteaAgg { buf, .. }, Internal::ByteaAgg { buf: more, .. }) => {
            crate::memory::check_enlarge_len(buf.len(), more.len())?;
            buf.extend_from_slice(&more);
        }
        _ => return pg_err!(code::INTERNAL_ERROR, "partial aggregates of different kinds"),
    }
    Ok(())
}

/// The type of the state that `partial` gives (mark_partial_aggref())
pub fn state_type(def: &AggDef) -> DataType {
    if def.trans_type == INTERNALOID { DataType::Bytea } else { DataType::from_oid(def.trans_type).unwrap_or(DataType::Bytea) }
}

/// finalize_aggregate(). `direct`: the direct arguments of an ordered-set
/// aggregate
pub fn finalize(def: &AggDef, g: &PerGroup, direct: Vec<Datum>, arg_type: &DataType, ctx: &ExecCtx) -> PgResult<Datum> {
    if let Some(c) = &def.calls {
        return match &c.finish {
            None => Ok(g.value.datum().clone()),
            Some(_) if def.finalfn_strict && (g.value.is_null() || direct.iter().any(Datum::is_null)) => Ok(Datum::Null),
            Some(f) => {
                let mut row = vec![g.value.datum().clone()];
                row.extend(direct);
                eval(f, &row, ctx, None)
            }
        };
    }
    match def.finalfn {
        None => Ok(g.value.datum().clone()),
        Some(_) if def.finalfn_strict && g.value.is_null() => Ok(Datum::Null),
        Some(f) => finalfn(f, &g.value, arg_type),
    }
}

// ----------------------------------------------------------------------
// transition functions

fn has_transfn(src: &str, input: &[DataType]) -> bool {
    match src {
        "int8dec" | "int8dec_any" | "int2_avg_accum_inv" | "int4_avg_accum_inv" | "int8inc" | "int8inc_any" | "int8inc_float8_float8" | "int2_sum" | "int4_sum" | "float4pl" | "float8pl" | "booland_statefunc"
        | "boolor_statefunc" | "float4_accum" | "float8_accum" | "float8_regr_accum" | "int2_avg_accum" | "int4_avg_accum"
        | "numeric_avg_accum" | "numeric_accum" | "int8_accum" | "int2_accum" | "int4_accum" | "int8_avg_accum" | "interval_avg_accum"
        | "string_agg_transfn" | "bytea_string_agg_transfn" | "any_value_transfn" | "range_agg_transfn" | "multirange_agg_transfn"
        | "range_intersect_agg_transfn" | "multirange_intersect_agg_transfn" => true,
        "array_agg_array_transfn" | "cash_pl" => true,
        // array_agg over a type rustyelephant has arrays of
        "array_agg_transfn" => input.first().is_some_and(|t| !t.is_array() && DataType::from_oid(t.array_oid()).is_some()),
        "int2and" | "int4and" | "int8and" | "int2or" | "int4or" | "int8or" | "int2xor" | "int4xor" | "int8xor" => true,
        // bit_and/bit_or/bit_xor over bit: bitand, bitor, bitxor
        "bit_and" | "bit_or" | "bitxor" => true,
        _ => larger_smaller(src).is_some() || crate::adt::json::AggKind::from_src(src).is_some(),
    }
}

/// the *larger / *smaller transition functions: Some(larger)
fn larger_smaller(src: &str) -> Option<bool> {
    let (base, larger) = if let Some(b) = src.strip_suffix("larger") {
        (b, true)
    } else if let Some(b) = src.strip_suffix("smaller") {
        (b, false)
    } else {
        return None;
    };
    let base = base.strip_suffix('_').unwrap_or(base);
    matches!(base, "int2" | "int4" | "int8" | "float4" | "float8" | "numeric" | "text" | "bpchar" | "date" | "time" | "timestamp" | "timestamptz" | "interval" | "oid" | "array" | "bytea" | "enum" | "record" | "network" | "cash" | "tid" | "xid8" | "pg_lsn" | "oid8")
        .then_some(larger)
}

fn int_arg(d: &Datum) -> i64 {
    d.as_i64().unwrap_or(0)
}

fn bigint_range() -> PgError {
    PgError::new(code::NUMERIC_VALUE_OUT_OF_RANGE, "bigint out of range")
}

fn float_array(d: &Datum) -> Vec<f64> {
    match d {
        Datum::Array(a) => a.items.iter().map(|x| x.as_f64().unwrap_or(0.0)).collect(),
        _ => vec![],
    }
}

/// float8_combine(), float8_regr_combine(), called by their names
pub fn float_combine(a: &Datum, b: &Datum, n: usize) -> PgResult<Datum> {
    let name = if n == 3 { "float8_combine" } else { "float8_regr_combine" };
    let state = |d: &Datum| match d {
        Datum::Array(a) if a.items.len() == n && !a.items.iter().any(Datum::is_null) => Ok(float_array(d)),
        _ => pg_err!(code::INTERNAL_ERROR, "{name}: expected {n}-element float8 array"),
    };
    let (a, b) = (state(a)?, state(b)?);
    let sum = if n == 3 {
        let mut acc = Accum::from_array(&a);
        acc.combine(&Accum::from_array(&b))?;
        to_float_array(&acc.to_array())
    } else {
        let mut acc = RegrAccum::from_array(&a);
        acc.combine(&RegrAccum::from_array(&b))?;
        to_float_array(&acc.to_array())
    };
    Ok(sum.datum().clone())
}

fn to_float_array(v: &[f64]) -> TransValue {
    TransValue::Datum(ArrayVal::new(v.iter().map(|x| Datum::Float8(*x)).collect(), &DataType::Float8))
}

fn int8_array(d: &Datum) -> PgResult<(i64, i64)> {
    match d {
        Datum::Array(a) if a.items.len() == 2 && !a.items.iter().any(|x| x.is_null()) => Ok((int_arg(&a.items[0]), int_arg(&a.items[1]))),
        _ => pg_err!(code::INTERNAL_ERROR, "expected 2-element int8 array"),
    }
}

fn internal_mut(v: &mut TransValue) -> Option<&mut Internal> {
    match v {
        TransValue::Internal(b) => Some(b),
        _ => None,
    }
}

fn transfn(def: &AggDef, state: TransValue, args: &[Datum], arg_type: &DataType) -> PgResult<TransValue> {
    let src = def.transfn;
    let d = |v: Datum| Ok(TransValue::Datum(v));
    if let Some(larger) = larger_smaller(src) {
        // (state > input) ? state : input, and the mirror image
        let s = state.datum().clone();
        let o = compare_datums(&s, &args[0]);
        let keep = if larger { o == Ordering::Greater } else { o == Ordering::Less };
        return d(if keep { s } else { args[0].clone() });
    }
    if let Some((kind, types)) = &def.json {
        // the arguments become json as the transition functions read them
        let mut conv = Vec::with_capacity(args.len());
        for (i, (a, t)) in args.iter().zip(types).enumerate() {
            conv.push(crate::adt::json::convert(kind.conv(i), std::slice::from_ref(a), t)?);
        }
        let mut state = state;
        if state.is_null() {
            state = TransValue::Internal(Box::new(Internal::Json(crate::adt::json::JsonAgg::new(*kind))));
        }
        if let Some(Internal::Json(s)) = internal_mut(&mut state) {
            s.add(*kind, &conv, types.last().unwrap_or(arg_type))?;
        }
        return Ok(state);
    }
    match src {
        // int8.c: count(*) and count(x)
        "int8inc" | "int8inc_any" | "int8inc_float8_float8" => d(Datum::Int8(int_arg(state.datum()).checked_add(1).ok_or_else(bigint_range)?)),
        // numeric.c int2_sum / int4_sum: not strict, int8 state, no
        // overflow check
        "int2_sum" | "int4_sum" => {
            let s = state.datum();
            match (s.is_null(), args[0].is_null()) {
                (true, true) => d(Datum::Null),
                (true, false) => d(Datum::Int8(int_arg(&args[0]))),
                (false, true) => d(s.clone()),
                (false, false) => d(Datum::Int8(int_arg(s).wrapping_add(int_arg(&args[0])))),
            }
        }
        "float4pl" => {
            let (a, b) = (state.datum().as_f64().unwrap_or(0.0) as f32, args[0].as_f64().unwrap_or(0.0) as f32);
            d(Datum::Float4(crate::adt::float::float4_arith(crate::adt::float::ArithKind::Add, a, b)?))
        }
        "cash_pl" => {
            let op = crate::adt::basic::find(src).expect("a function of money");
            d(crate::adt::basic::call(op, &[state.datum().clone(), args[0].clone()])?)
        }
        "float8pl" => {
            let (a, b) = (state.datum().as_f64().unwrap_or(0.0), args[0].as_f64().unwrap_or(0.0));
            d(Datum::Float8(crate::adt::float::float8_arith(crate::adt::float::ArithKind::Add, a, b)?))
        }
        "bit_and" | "bit_or" | "bitxor" => {
            use crate::adt::varbit::BitOp;
            let op = match src {
                "bit_and" => BitOp::And,
                "bit_or" => BitOp::Or,
                _ => BitOp::Xor,
            };
            d(crate::adt::varbit::call(op, &[state.datum().clone(), args[0].clone()])?)
        }
        "int2and" | "int4and" | "int8and" | "int2or" | "int4or" | "int8or" | "int2xor" | "int4xor" | "int8xor" => {
            use crate::adt::int::IntOp;
            let op = if src.ends_with("and") {
                IntOp::And
            } else if src.ends_with("xor") {
                IntOp::Xor
            } else {
                IntOp::Or
            };
            let ty = DataType::from_oid(def.trans_type).unwrap_or(DataType::Int8);
            d(crate::adt::int::call(op, &[state.datum().clone(), args[0].clone()], &ty)?)
        }
        // bool.c
        "booland_statefunc" => d(Datum::Bool(state.datum().as_bool().unwrap_or(false) && args[0].as_bool().unwrap_or(false))),
        "boolor_statefunc" => d(Datum::Bool(state.datum().as_bool().unwrap_or(false) || args[0].as_bool().unwrap_or(false))),
        // float.c: float8[] transition values
        "float4_accum" | "float8_accum" => {
            let mut acc = Accum::from_array(&float_array(state.datum()));
            acc.add(args[0].as_f64().unwrap_or(0.0))?;
            Ok(to_float_array(&acc.to_array()))
        }
        "float8_regr_accum" => {
            let mut acc = RegrAccum::from_array(&float_array(state.datum()));
            acc.add(args[0].as_f64().unwrap_or(0.0), args[1].as_f64().unwrap_or(0.0))?;
            Ok(to_float_array(&acc.to_array()))
        }
        // numeric.c: int8[] {count, sum}
        "int2_avg_accum_inv" | "int4_avg_accum_inv" => {
            let (count, sum) = int8_array(state.datum())?;
            let items = vec![Datum::Int8(count - 1), Datum::Int8(sum.wrapping_sub(int_arg(&args[0])))];
            d(ArrayVal::new(items, &DataType::Int8))
        }
        "int8dec" | "int8dec_any" => d(Datum::Int8(int_arg(state.datum()).checked_sub(1).ok_or_else(bigint_range)?)),
        "int2_avg_accum" | "int4_avg_accum" => {
            let (count, sum) = int8_array(state.datum())?;
            let items = vec![Datum::Int8(count + 1), Datum::Int8(sum.wrapping_add(int_arg(&args[0])))];
            d(ArrayVal::new(items, &DataType::Int8))
        }
        // numeric.c: NumericAggState / Int128AggState (not strict)
        "numeric_avg_accum" | "numeric_accum" | "int8_accum" => {
            let mut state = state;
            if state.is_null() {
                state = TransValue::Internal(Box::new(Internal::Numeric(NumericAggState {
                    calc_sum_x2: src != "numeric_avg_accum",
                    n: 0,
                    sum_x: Numeric::zero(),
                    sum_x2: Numeric::zero(),
                    nan: 0,
                    pinf: 0,
                    ninf: 0,
                })));
            }
            if !args[0].is_null() {
                let x = match &args[0] {
                    Datum::Numeric(n) => n.clone(),
                    other => Numeric::from_i64(int_arg(other)),
                };
                if let Some(Internal::Numeric(st)) = internal_mut(&mut state) {
                    do_numeric_accum(st, &x)?;
                }
            }
            Ok(state)
        }
        "int2_accum" | "int4_accum" | "int8_avg_accum" => {
            let mut state = state;
            if state.is_null() {
                state = TransValue::Internal(Box::new(Internal::Int128(Int128AggState { calc_sum_x2: src != "int8_avg_accum", n: 0, sum_x: 0, sum_x2: 0 })));
            }
            if !args[0].is_null() {
                let v = int_arg(&args[0]) as i128;
                if let Some(Internal::Int128(st)) = internal_mut(&mut state) {
                    // do_int128_accum()
                    if st.calc_sum_x2 {
                        st.sum_x2 += v * v;
                    }
                    st.sum_x += v;
                    st.n += 1;
                }
            }
            Ok(state)
        }
        // timestamp.c
        "interval_avg_accum" => {
            let mut state = state;
            if state.is_null() {
                state = TransValue::Internal(Box::new(Internal::Interval(IntervalAggState::default())));
            }
            if let (Datum::Interval(v), Some(Internal::Interval(st))) = (&args[0], internal_mut(&mut state)) {
                // do_interval_accum(): infinite intervals are only counted
                if v.months == i32::MIN && v.days == i32::MIN && v.micros == i64::MIN {
                    st.ninf += 1;
                } else if v.months == i32::MAX && v.days == i32::MAX && v.micros == i64::MAX {
                    st.pinf += 1;
                } else {
                    st.sum_x = crate::datetime::interval_add(&st.sum_x, v)?;
                    st.n += 1;
                }
            }
            Ok(state)
        }
        // array_userfuncs.c: NULL inputs are kept
        "range_intersect_agg_transfn" | "multirange_intersect_agg_transfn" => {
            d(crate::adt::rangetypes::call(crate::adt::rangetypes::RangeOp::Intersect, &[state.datum().clone(), args[0].clone()], arg_type)?)
        }
        // (range_agg() keeps the values, too)
        "array_agg_transfn" | "array_agg_array_transfn" | "range_agg_transfn" | "multirange_agg_transfn" => {
            let mut state = state;
            if state.is_null() {
                state = TransValue::Internal(Box::new(Internal::ArrayBuild(Vec::new())));
            }
            if let Some(Internal::ArrayBuild(items)) = internal_mut(&mut state) {
                if src == "array_agg_array_transfn" {
                    crate::adt::arrays::check_accumulated(items, &args[0])?;
                }
                items.push(args[0].clone());
            }
            let _ = arg_type;
            Ok(state)
        }
        // varlena.c string_agg_transfn(state, value, delimiter)
        "string_agg_transfn" => {
            let mut state = state;
            if let Some(v) = args[0].to_text() {
                let first = state.is_null();
                if first {
                    state = TransValue::Internal(Box::new(Internal::StringAgg { buf: String::new(), cursor: 0 }));
                }
                if let Some(Internal::StringAgg { buf, cursor }) = internal_mut(&mut state) {
                    if let Some(delim) = args.get(1).and_then(|x| x.to_text()) {
                        crate::memory::append(buf, &delim)?;
                        if first {
                            *cursor = delim.len();
                        }
                    }
                    crate::memory::append(buf, &v)?;
                }
            }
            Ok(state)
        }
        // bytea.c bytea_string_agg_transfn(state, value, delimiter)
        "bytea_string_agg_transfn" => {
            let mut state = state;
            if let Datum::Bytea(v) = &args[0] {
                let first = state.is_null();
                if first {
                    state = TransValue::Internal(Box::new(Internal::ByteaAgg { buf: Vec::new(), cursor: 0 }));
                }
                if let Some(Internal::ByteaAgg { buf, cursor }) = internal_mut(&mut state) {
                    if let Some(Datum::Bytea(delim)) = args.get(1) {
                        crate::memory::check_enlarge_len(buf.len(), delim.len())?;
                        buf.extend_from_slice(delim);
                        if first {
                            *cursor = delim.len();
                        }
                    }
                    crate::memory::check_enlarge_len(buf.len(), v.len())?;
                    buf.extend_from_slice(v);
                }
            }
            Ok(state)
        }
        // any_value_transfn(state, value): keep the first value
        "any_value_transfn" => Ok(state),
        other => pg_err!(code::FEATURE_NOT_SUPPORTED, "transition function {other} is not implemented yet"),
    }
}

/// do_numeric_accum()
fn do_numeric_accum(st: &mut NumericAggState, x: &Numeric) -> PgResult<()> {
    if !x.is_finite() {
        if x.is_nan() {
            st.nan += 1;
        } else if x.is_negative() {
            st.ninf += 1;
        } else {
            st.pinf += 1;
        }
        return Ok(());
    }
    if st.calc_sum_x2 {
        st.sum_x2 = st.sum_x2.add(&x.mul(x)?)?;
    }
    st.n += 1;
    st.sum_x = st.sum_x.add(x)?;
    Ok(())
}

// ----------------------------------------------------------------------
// final functions

/// Can the function be called without an aggregate?
pub fn callable(p: &crate::pgcat::PgProc) -> bool {
    p.lang == 'i' && p.args.first().is_some_and(|t| *t != INTERNALOID) && p.ret != INTERNALOID && (has_transfn(p.src, &[]) || has_finalfn(p.src))
}

pub fn call(oid: u32, args: &[Datum], ty: &DataType) -> PgResult<Datum> {
    let Some(p) = crate::pgcat::proc_row(oid) else { return Ok(Datum::Null) };
    if p.strict && args.iter().any(|a| a.is_null()) {
        return Ok(Datum::Null);
    }
    let state = TransValue::Datum(args[0].clone());
    if has_finalfn(p.src) {
        return finalfn(p.src, &state, ty);
    }
    let def = AggDef { aggfnoid: oid, transfn: p.src, transfn_strict: p.strict, finalfn: None, finalfn_strict: false, trans_type: ty.oid(), init: None, json: None, simple: None, combine: None, calls: None, set: None };
    // (int8inc() has no other argument)
    Ok(transfn(&def, state, if args.len() > 1 { &args[1..] } else { args }, ty)?.datum().clone())
}

fn has_finalfn(src: &str) -> bool {
    matches!(
        src,
        "float8_avg"
            | "int2int4_sum"
            | "float8_var_pop"
            | "float8_var_samp"
            | "float8_stddev_pop"
            | "float8_stddev_samp"
            | "float8_regr_sxx"
            | "float8_regr_syy"
            | "float8_regr_sxy"
            | "float8_regr_avgx"
            | "float8_regr_avgy"
            | "float8_regr_r2"
            | "float8_regr_slope"
            | "float8_regr_intercept"
            | "float8_covar_pop"
            | "float8_covar_samp"
            | "float8_corr"
            | "int8_avg"
            | "numeric_avg"
            | "numeric_sum"
            | "numeric_var_pop"
            | "numeric_var_samp"
            | "numeric_stddev_pop"
            | "numeric_stddev_samp"
            | "numeric_poly_sum"
            | "numeric_poly_avg"
            | "numeric_poly_var_pop"
            | "numeric_poly_var_samp"
            | "numeric_poly_stddev_pop"
            | "numeric_poly_stddev_samp"
            | "interval_avg"
            | "interval_sum"
            | "array_agg_finalfn"
            | "array_agg_array_finalfn"
            | "range_agg_finalfn"
            | "string_agg_finalfn"
            | "bytea_string_agg_finalfn"
            | "json_agg_finalfn"
            | "jsonb_agg_finalfn"
            | "json_object_agg_finalfn"
            | "jsonb_object_agg_finalfn"
    )
}

fn numeric_nan_inf(nan: i64, pinf: i64, ninf: i64) -> Option<Numeric> {
    if nan > 0 || (pinf > 0 && ninf > 0) {
        Some(Numeric::nan())
    } else if pinf > 0 {
        Some(Numeric::inf(false))
    } else if ninf > 0 {
        Some(Numeric::inf(true))
    } else {
        None
    }
}

/// numeric_stddev_internal() over a NumericAggState
fn numeric_stddev(st: Option<&NumericAggState>, variance: bool, sample: bool) -> PgResult<Datum> {
    let Some(st) = st else { return Ok(Datum::Null) };
    let total = st.n + st.nan + st.pinf + st.ninf;
    if total == 0 || (sample && total <= 1) {
        return Ok(Datum::Null);
    }
    if st.nan + st.pinf + st.ninf > 0 {
        return Ok(Datum::Numeric(Numeric::nan()));
    }
    Ok(crate::numeric::stddev_internal(st.n, &st.sum_x, &st.sum_x2, variance, sample)?.map(Datum::Numeric).unwrap_or(Datum::Null))
}

fn finalfn(src: &str, state: &TransValue, arg_type: &DataType) -> PgResult<Datum> {
    let internal = match state {
        TransValue::Internal(b) => Some(&**b),
        _ => None,
    };
    let num_state = match internal {
        Some(Internal::Numeric(s)) => Some(s),
        _ => None,
    };
    // numeric_poly_*: an Int128AggState as a NumericAggState
    let poly_state = match internal {
        Some(Internal::Int128(s)) => Some(NumericAggState {
            calc_sum_x2: s.calc_sum_x2,
            n: s.n,
            sum_x: Numeric::from_i128(s.sum_x),
            sum_x2: Numeric::from_i128(s.sum_x2),
            nan: 0,
            pinf: 0,
            ninf: 0,
        }),
        _ => None,
    };
    let float_final = |f: AccumFinal| Accum::from_array(&float_array(state.datum())).finish(f).map(Datum::Float8).unwrap_or(Datum::Null);
    let regr_final = |f: RegrFinal| RegrAccum::from_array(&float_array(state.datum())).finish(f).map(Datum::Float8).unwrap_or(Datum::Null);
    Ok(match src {
        "float8_avg" => float_final(AccumFinal::Avg),
        "float8_var_pop" => float_final(AccumFinal::VarPop),
        "float8_var_samp" => float_final(AccumFinal::VarSamp),
        "float8_stddev_pop" => float_final(AccumFinal::StddevPop),
        "float8_stddev_samp" => float_final(AccumFinal::StddevSamp),
        "float8_regr_sxx" => regr_final(RegrFinal::Sxx),
        "float8_regr_syy" => regr_final(RegrFinal::Syy),
        "float8_regr_sxy" => regr_final(RegrFinal::Sxy),
        "float8_regr_avgx" => regr_final(RegrFinal::AvgX),
        "float8_regr_avgy" => regr_final(RegrFinal::AvgY),
        "float8_regr_r2" => regr_final(RegrFinal::R2),
        "float8_regr_slope" => regr_final(RegrFinal::Slope),
        "float8_regr_intercept" => regr_final(RegrFinal::Intercept),
        "float8_covar_pop" => regr_final(RegrFinal::CovarPop),
        "float8_covar_samp" => regr_final(RegrFinal::CovarSamp),
        "float8_corr" => regr_final(RegrFinal::Corr),
        "int2int4_sum" => {
            let (count, sum) = int8_array(state.datum())?;
            // no rows: NULL, as sum() has it
            if count == 0 { Datum::Null } else { Datum::Int8(sum) }
        }
        "int8_avg" => {
            let (count, sum) = int8_array(state.datum())?;
            if count == 0 {
                Datum::Null
            } else {
                Datum::Numeric(Numeric::from_i64(sum).div(&Numeric::from_i64(count))?)
            }
        }
        "numeric_avg" | "numeric_sum" => {
            let Some(st) = num_state else { return Ok(Datum::Null) };
            if st.n + st.nan + st.pinf + st.ninf == 0 {
                return Ok(Datum::Null);
            }
            if let Some(v) = numeric_nan_inf(st.nan, st.pinf, st.ninf) {
                return Ok(Datum::Numeric(v));
            }
            Datum::Numeric(if src == "numeric_avg" { st.sum_x.div(&Numeric::from_i64(st.n))? } else { st.sum_x.clone() })
        }
        "numeric_var_pop" => numeric_stddev(num_state, true, false)?,
        "numeric_var_samp" => numeric_stddev(num_state, true, true)?,
        "numeric_stddev_pop" => numeric_stddev(num_state, false, false)?,
        "numeric_stddev_samp" => numeric_stddev(num_state, false, true)?,
        "numeric_poly_sum" | "numeric_poly_avg" => {
            let Some(st) = &poly_state else { return Ok(Datum::Null) };
            if st.n == 0 {
                return Ok(Datum::Null);
            }
            Datum::Numeric(if src == "numeric_poly_avg" { st.sum_x.div(&Numeric::from_i64(st.n))? } else { st.sum_x.clone() })
        }
        "numeric_poly_var_pop" => numeric_stddev(poly_state.as_ref(), true, false)?,
        "numeric_poly_var_samp" => numeric_stddev(poly_state.as_ref(), true, true)?,
        "numeric_poly_stddev_pop" => numeric_stddev(poly_state.as_ref(), false, false)?,
        "numeric_poly_stddev_samp" => numeric_stddev(poly_state.as_ref(), false, true)?,
        "interval_avg" | "interval_sum" => {
            let Some(Internal::Interval(st)) = internal else { return Ok(Datum::Null) };
            if st.n + st.pinf + st.ninf == 0 {
                return Ok(Datum::Null);
            }
            if st.pinf > 0 && st.ninf > 0 {
                return pg_err!("22008", "interval out of range");
            }
            if st.pinf > 0 {
                Datum::Interval(Interval { months: i32::MAX, days: i32::MAX, micros: i64::MAX })
            } else if st.ninf > 0 {
                Datum::Interval(Interval { months: i32::MIN, days: i32::MIN, micros: i64::MIN })
            } else if src == "interval_avg" {
                Datum::Interval(crate::datetime::interval_div(&st.sum_x, st.n as f64)?)
            } else {
                Datum::Interval(st.sum_x)
            }
        }
        "range_agg_finalfn" => match internal {
            Some(Internal::ArrayBuild(items)) => {
                let oid = match arg_type {
                    DataType::Range(o) => crate::pgcat::get_range_multirange(*o),
                    t => t.oid(),
                };
                crate::adt::rangetypes::range_agg(items, oid)?
            }
            _ => Datum::Null,
        },
        "array_agg_finalfn" => match internal {
            Some(Internal::ArrayBuild(items)) => ArrayVal::new(items.clone(), arg_type),
            _ => Datum::Null,
        },
        "array_agg_array_finalfn" => match internal {
            Some(Internal::ArrayBuild(items)) => crate::adt::arrays::accumulated(items, arg_type.elem_type().map_or(0, |e| e.oid()))?,
            _ => Datum::Null,
        },
        "string_agg_finalfn" => match internal {
            Some(Internal::StringAgg { buf, cursor }) => Datum::Text(buf[*cursor..].to_string()),
            _ => Datum::Null,
        },
        "json_agg_finalfn" | "jsonb_agg_finalfn" | "json_object_agg_finalfn" | "jsonb_object_agg_finalfn" => match internal {
            Some(Internal::Json(s)) => s.finish(src),
            _ => Datum::Null,
        },
        "bytea_string_agg_finalfn" => match internal {
            Some(Internal::ByteaAgg { buf, cursor }) => crate::adt::bytea::datum(buf[*cursor..].to_vec()),
            _ => Datum::Null,
        },
        other => return pg_err!(code::FEATURE_NOT_SUPPORTED, "final function {other} is not implemented yet"),
    })
}
