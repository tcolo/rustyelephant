//! The vectorized executor: scans, filters, projections and aggregates that
//! work on batches of columns instead of rows. Operators push batches to
//! the one above.
//!
//! It runs the parts of a plan above a file of columns (read_vortex()), and
//! hands rows to the executor of rows above that. Joins with such files run
//! here too (Lookup & Expand, see `lookup_expand`); their other relations
//! can be anything. Results must be the same
//! as those of `exec`, down to the errors:
//!
//! * an expression has a fast form over columns if all of it has one. If
//!   that meets anything out of the ordinary (an overflow, a division by
//!   zero, a decimal of too many digits) the expression is evaluated again,
//!   row by row, by `exec::eval`, which gives the value or the error;
//! * the same goes for expressions without a fast form;
//! * aggregates keep plain numbers for each group, and end up in the states
//!   of `node_agg`, which has their final functions.

use crate::adt::float::Accum;
use crate::catalog::Row;
use crate::error::{PgError, PgResult, code};
use crate::diamond::Spec;
use crate::exec::{ExecCtx, Key, Outer, Sink, eval};
use crate::explain::{Instr, node_key};
use crate::lookup_expand::{Consumer, Id, Joiner, Mix};
use crate::node_agg::{self as na, PerGroup};
use crate::numeric::Numeric;
use crate::optimizer::conjuncts;
use crate::plan::*;
use crate::storage::cold::View;
use crate::types::{DataType, Datum, compare_datums};
use rustyelephant_columnar::{Buffer, Builder, Column, Error, Field, File, Kind, Op as FileOp, Pred, Value, Values};
use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet, HashMap};

/// Rows in a batch: the columns of an expression stay in the CPU's cache
const BATCH: usize = 2048;

// ----------------------------------------------------------------------
// Files

/// The type of a column of a file
pub fn type_of(k: Kind) -> DataType {
    match k {
        Kind::Bool => DataType::Bool,
        Kind::Int2 => DataType::Int2,
        Kind::Int4 => DataType::Int4,
        Kind::Int8 => DataType::Int8,
        Kind::Float4 => DataType::Float4,
        Kind::Float8 => DataType::Float8,
        Kind::Decimal { precision, scale } => DataType::Numeric(Some((precision as u32, scale as i32))),
        Kind::Text => DataType::Text,
        Kind::Date => DataType::Date,
        Kind::Timestamp => DataType::Timestamp(None),
        Kind::TimestampTz => DataType::TimestampTz(None),
    }
}

pub(crate) fn kind_of(t: &DataType) -> Option<Kind> {
    Some(match t {
        DataType::Bool => Kind::Bool,
        DataType::Int2 => Kind::Int2,
        DataType::Int4 => Kind::Int4,
        DataType::Int8 => Kind::Int8,
        DataType::Float4 => Kind::Float4,
        DataType::Float8 => Kind::Float8,
        DataType::Numeric(Some((p, s))) if *p <= 38 && *s >= 0 && *s as u32 <= *p => Kind::Decimal { precision: *p as u8, scale: *s as u8 },
        DataType::Text | DataType::Varchar(_) => Kind::Text,
        DataType::Date => Kind::Date,
        DataType::Timestamp(_) => Kind::Timestamp,
        DataType::TimestampTz(_) => Kind::TimestampTz,
        _ => return None,
    })
}

pub(crate) fn file_error(path: &str, doing: &str, e: Error) -> PgError {
    match e {
        Error::Io(e) => {
            let c = match e.kind() {
                std::io::ErrorKind::NotFound => "58P01",
                std::io::ErrorKind::PermissionDenied => "42501",
                _ => "58030",
            };
            let text = e.to_string();
            let text = text.split(" (os error").next().unwrap_or_default().to_string();
            PgError::new(c, format!("could not open file \"{path}\" for {doing}: {text}"))
        }
        Error::Data(m) => PgError::new("58030", format!("could not {} Vortex file \"{path}\": {m}", if doing == "writing" { "write" } else { "read" })),
        Error::Type { column, what } => PgError::new(code::FEATURE_NOT_SUPPORTED, format!("column \"{column}\" of Vortex file \"{path}\" has unsupported type {what}")),
    }
}

/// read_vortex(): the columns of the file
pub fn describe(path: &str) -> PgResult<Vec<(String, DataType)>> {
    if !path.starts_with('/') {
        return Err(PgError::new("42602", "relative path not allowed for read_vortex"));
    }
    let f = File::open(path.as_ref()).map_err(|e| file_error(path, "reading", e))?;
    if f.fields().is_empty() {
        return Err(PgError::new(code::FEATURE_NOT_SUPPORTED, format!("Vortex file \"{path}\" has no columns")));
    }
    Ok(f.fields().iter().map(|f| (f.name.clone(), type_of(f.kind))).collect())
}

/// For the planner: how many rows there are
pub fn file_rows(path: &str) -> f64 {
    File::open(path.as_ref()).map_or(1000.0, |f| f.rows() as f64)
}

/// COPY TO (FORMAT vortex)
pub fn write_file(path: &str, columns: &[(String, DataType)], rows: &[Row]) -> PgResult<()> {
    if !path.starts_with('/') {
        return Err(PgError::new("42602", "relative path not allowed for COPY to file"));
    }
    let mut fields = Vec::new();
    for (n, (name, ty)) in columns.iter().enumerate() {
        if columns[..n].iter().any(|c| c.0 == *name) {
            return Err(PgError::new(code::DUPLICATE_COLUMN, format!("column name \"{name}\" specified more than once")));
        }
        let base = crate::pgtype::base_type(ty);
        let Some(kind) = kind_of(&base) else {
            let e = PgError::new(code::FEATURE_NOT_SUPPORTED, format!("column \"{name}\" of type {} cannot be written to a Vortex file", ty.name()));
            return Err(match base {
                DataType::Numeric(_) => e.with_hint("Cast it to numeric with a precision of at most 38."),
                _ => e.with_hint("Cast it to text."),
            });
        };
        fields.push(Field { name: name.clone(), kind });
    }
    if fields.is_empty() {
        return Err(PgError::new(code::FEATURE_NOT_SUPPORTED, "a Vortex file needs at least one column"));
    }
    // it gets its name when it is complete and on disk, so nobody reads a
    // part of it, now or after a crash
    let mut failed = None;
    let r = rustyelephant_columnar::create_durable(path.as_ref(), &fields, |w| {
        for chunk in rows.chunks(65_536) {
            let batch = crate::interrupt::check_for_interrupts().and_then(|_| columns_of(chunk, &fields));
            match batch {
                Ok(b) => w.push(b)?,
                Err(e) => {
                    failed = Some(e);
                    return Err(Error::Data(String::new()));
                }
            }
        }
        Ok(())
    });
    match (failed, r) {
        (Some(e), _) => Err(e),
        (None, r) => r.map(|_| ()).map_err(|e| file_error(path, "writing", e)),
    }
}

/// Rows as columns of these kinds
pub(crate) fn columns_of(rows: &[Row], fields: &[Field]) -> PgResult<rustyelephant_columnar::Batch> {
    let columns = fields.iter().enumerate().map(|(c, f)| column_of(rows, c, f)).collect::<PgResult<Vec<_>>>()?;
    Ok(rustyelephant_columnar::Batch { columns, len: rows.len() })
}

fn column_of(rows: &[Row], c: usize, f: &Field) -> PgResult<Column> {
    let bad = |d: &Datum| PgError::new(code::NUMERIC_VALUE_OUT_OF_RANGE, format!("value {} of column \"{}\" cannot be written to a Vortex file", d.to_text().unwrap_or_default(), f.name));
    fn all<T>(rows: &[Row], c: usize, null: T, get: impl Fn(&Datum) -> Option<T>, bad: &dyn Fn(&Datum) -> PgError) -> PgResult<Buffer<T>>
    where
        T: Copy,
        Buffer<T>: From<Vec<T>>,
    {
        Ok(rows.iter().map(|r| if r[c].is_null() { Ok(null) } else { get(&r[c]).ok_or_else(|| bad(&r[c])) }).collect::<PgResult<Vec<T>>>()?.into())
    }
    // microseconds since 1970 must fit too; infinity has no counterpart
    let time = |v: i64| (v != i64::MIN && v.checked_add(946_684_800_000_000).is_some()).then_some(v);
    let values = match f.kind {
        Kind::Bool => Values::Bool(all(rows, c, false, |d| d.as_bool(), &bad)?),
        Kind::Int2 => Values::Int2(all(rows, c, 0, |d| d.as_i64()?.try_into().ok(), &bad)?),
        Kind::Int4 => Values::Int4(all(rows, c, 0, |d| d.as_i64()?.try_into().ok(), &bad)?),
        Kind::Int8 => Values::Int8(all(rows, c, 0, |d| d.as_i64(), &bad)?),
        Kind::Float4 => Values::Float4(all(rows, c, 0.0, |d| if let Datum::Float4(v) = d { Some(*v) } else { None }, &bad)?),
        Kind::Float8 => Values::Float8(all(rows, c, 0.0, |d| if let Datum::Float8(v) = d { Some(*v) } else { None }, &bad)?),
        Kind::Decimal { precision, scale } => {
            let max = 10i128.pow(precision as u32);
            let get = |d: &Datum| match d {
                Datum::Numeric(n) => n.unscaled(scale as u32).filter(|v| v.abs() < max),
                _ => None,
            };
            Values::Decimal(all(rows, c, 0, get, &bad)?, scale)
        }
        Kind::Text => {
            let mut s = Vec::with_capacity(rows.len());
            for r in rows {
                s.push(match &r[c] {
                    Datum::Null => "",
                    Datum::Text(t) => t.as_str(),
                    d => return Err(bad(d)),
                });
            }
            Values::Text(s.into_iter().collect())
        }
        Kind::Date => Values::Date(all(rows, c, 0, |d| if let Datum::Date(v) = d { (*v != i32::MIN && v.checked_add(10_957).is_some()).then_some(*v) } else { None }, &bad)?),
        Kind::Timestamp => Values::Timestamp(all(rows, c, 0, |d| if let Datum::Timestamp(v) = d { time(*v) } else { None }, &bad)?),
        Kind::TimestampTz => Values::TimestampTz(all(rows, c, 0, |d| if let Datum::TimestampTz(v) = d { time(*v) } else { None }, &bad)?),
    };
    let valid: Vec<bool> = rows.iter().map(|r| !r[c].is_null()).collect();
    Ok(Column { values, valid: valid.contains(&false).then(|| valid.into()) })
}

// ----------------------------------------------------------------------
// Batches

/// A column of a batch: numbers and strings, or values of any type
#[derive(Clone)]
enum Col {
    Fast(Column),
    Any(Vec<Datum>),
}

struct Batch {
    cols: Vec<Col>,
    len: usize,
}

pub(crate) fn value(c: &Column, i: usize) -> Datum {
    if !c.is_valid(i) {
        return Datum::Null;
    }
    match &c.values {
        Values::Bool(v) => Datum::Bool(v[i]),
        Values::Int2(v) => Datum::Int2(v[i]),
        Values::Int4(v) => Datum::Int4(v[i]),
        Values::Int8(v) => Datum::Int8(v[i]),
        Values::Float4(v) => Datum::Float4(v[i]),
        Values::Float8(v) => Datum::Float8(v[i]),
        Values::Decimal(v, s) => Datum::Numeric(Numeric::from_unscaled(v[i], *s as u32)),
        Values::Text(v) => Datum::Text(v.get(i).to_string()),
        Values::Date(v) => Datum::Date(v[i]),
        Values::Timestamp(v) => Datum::Timestamp(v[i]),
        Values::TimestampTz(v) => Datum::TimestampTz(v[i]),
    }
}

impl Col {
    fn get(&self, i: usize) -> Datum {
        match self {
            Col::Fast(c) => value(c, i),
            Col::Any(v) => v[i].clone(),
        }
    }
    fn take(&self, rows: &[u32]) -> Col {
        match self {
            Col::Fast(c) => Col::Fast(c.take(rows)),
            Col::Any(v) => Col::Any(rows.iter().map(|&i| v[i as usize].clone()).collect()),
        }
    }
}

// ----------------------------------------------------------------------
// Expressions

/// The fast form of an expression. Constants are columns of one value.
enum Fast {
    Col(usize),
    Const(Column),
    /// to a wider integer type
    Int(Box<Fast>, Kind),
    Float8(Box<Fast>),
    /// an integer as a decimal
    Decimal(Box<Fast>),
    Arith(ArithOp, Kind, Box<Fast>, Box<Fast>),
    Cmp(CmpOp, Box<Fast>, Box<Fast>),
    And(Box<Fast>, Box<Fast>),
    Or(Box<Fast>, Box<Fast>),
    Not(Box<Fast>),
    IsNull(Box<Fast>, bool),
}

/// The fast form cannot tell: evaluate row by row
struct Slow;

/// The result of the fast form: a column, or one value for all rows
struct Out {
    c: Column,
    one: bool,
}

struct Env<'a> {
    ctx: &'a ExecCtx<'a>,
    outer: Option<&'a Outer<'a>>,
}

/// Where the columns of a plan's rows are in its batches, and their kinds
#[derive(Clone)]
struct Layout {
    /// the plan's column each column of the batch is
    cols: Vec<usize>,
    kinds: Vec<Option<Kind>>,
    /// the columns of the plan's rows
    width: usize,
}

struct Expr {
    fast: Option<(Fast, Kind)>,
    whole: BExpr,
    /// the columns it uses: (in the row, in the batch)
    used: Vec<(usize, usize)>,
    width: usize,
}

fn is_int(k: Kind) -> bool {
    matches!(k, Kind::Int2 | Kind::Int4 | Kind::Int8)
}

fn is_decimal(k: Kind) -> bool {
    matches!(k, Kind::Decimal { .. })
}

/// Does its value not depend on the row?
fn fixed(e: &BExpr) -> bool {
    let mut ok = true;
    e.transform(&mut |x| {
        ok &= matches!(x, BExpr::Const(_) | BExpr::Param(_) | BExpr::Cast { .. } | BExpr::Arith { .. } | BExpr::Neg { .. } | BExpr::OuterColumn { .. });
        None
    });
    ok
}

/// A value as a column of one
fn constant(d: &Datum) -> Option<(Column, Kind)> {
    let (values, kind) = match d {
        Datum::Bool(v) => (Values::Bool(vec![*v].into()), Kind::Bool),
        Datum::Int2(v) => (Values::Int2(vec![*v].into()), Kind::Int2),
        Datum::Int4(v) => (Values::Int4(vec![*v].into()), Kind::Int4),
        Datum::Int8(v) => (Values::Int8(vec![*v].into()), Kind::Int8),
        Datum::Float4(v) => (Values::Float4(vec![*v].into()), Kind::Float4),
        Datum::Float8(v) => (Values::Float8(vec![*v].into()), Kind::Float8),
        Datum::Numeric(n) => {
            let scale = u8::try_from(n.scale()).ok().filter(|s| *s <= 38)?;
            (Values::Decimal(vec![n.unscaled(scale as u32)?].into(), scale), Kind::Decimal { precision: 38, scale })
        }
        Datum::Text(s) => (Values::Text(std::iter::once(s.as_str()).collect()), Kind::Text),
        Datum::Date(v) => (Values::Date(vec![*v].into()), Kind::Date),
        Datum::Timestamp(v) => (Values::Timestamp(vec![*v].into()), Kind::Timestamp),
        Datum::TimestampTz(v) => (Values::TimestampTz(vec![*v].into()), Kind::TimestampTz),
        _ => return None,
    };
    Some((Column { values, valid: None }, kind))
}

fn compile(e: &BExpr, l: &Layout, env: &Env) -> Option<(Fast, Kind)> {
    if fixed(e) {
        // (if it fails, it does so for each row there is)
        let (c, k) = constant(&eval(e, &vec![], env.ctx, env.outer).ok()?)?;
        return Some((Fast::Const(c), k));
    }
    let sub = |x: &BExpr| compile(x, l, env).map(|(f, k)| (Box::new(f), k));
    let truth = |x: &BExpr| sub(x).filter(|x| x.1 == Kind::Bool).map(|x| x.0);
    let comparable = |a: Kind, b: Kind| a == b || is_int(a) && is_int(b) || is_decimal(a) && is_decimal(b);
    Some(match e {
        // (conditions are checked one after the other, in the order they have)
        BExpr::Secure { expr, .. } => return compile(expr, l, env),
        BExpr::Column(c) => {
            let at = l.cols.iter().position(|x| x == c)?;
            (Fast::Col(at), l.kinds[at]?)
        }
        BExpr::Cast { expr, from, to, .. } => {
            let (f, k) = sub(expr)?;
            match (k, to) {
                (Kind::Int2, DataType::Int4) => (Fast::Int(f, Kind::Int4), Kind::Int4),
                (Kind::Int2 | Kind::Int4, DataType::Int8) => (Fast::Int(f, Kind::Int8), Kind::Int8),
                (Kind::Int2 | Kind::Int4 | Kind::Int8 | Kind::Float4, DataType::Float8) => (Fast::Float8(f), Kind::Float8),
                (Kind::Int2 | Kind::Int4 | Kind::Int8, DataType::Numeric(None)) => (Fast::Decimal(f), Kind::Decimal { precision: 38, scale: 0 }),
                (Kind::Decimal { .. }, DataType::Numeric(None)) | (Kind::Text, DataType::Text | DataType::Varchar(None)) if !matches!(from, DataType::Char(_)) => (*f, k),
                _ => return None,
            }
        }
        BExpr::Arith { op, ty, left, right } => {
            let ((a, ka), (b, kb)) = (sub(left)?, sub(right)?);
            let kind = match (ty, op) {
                (DataType::Int2 | DataType::Int4 | DataType::Int8, ArithOp::Add | ArithOp::Sub | ArithOp::Mul | ArithOp::Div | ArithOp::Mod) if is_int(ka) && is_int(kb) => kind_of(ty)?,
                (DataType::Float8, ArithOp::Add | ArithOp::Sub | ArithOp::Mul | ArithOp::Div) if (ka, kb) == (Kind::Float8, Kind::Float8) => Kind::Float8,
                (DataType::Numeric(_), _) => {
                    let (Kind::Decimal { scale: x, .. }, Kind::Decimal { scale: y, .. }) = (ka, kb) else { return None };
                    let scale = match op {
                        ArithOp::Add | ArithOp::Sub => x.max(y),
                        ArithOp::Mul => x + y,
                        _ => return None,
                    };
                    Kind::Decimal { precision: 38, scale: (scale <= 38).then_some(scale)? }
                }
                _ => return None,
            };
            (Fast::Arith(*op, kind, a, b), kind)
        }
        BExpr::Cmp { op, left, right } => {
            let ((a, ka), (b, kb)) = (sub(left)?, sub(right)?);
            if !comparable(ka, kb) {
                return None;
            }
            (Fast::Cmp(*op, a, b), Kind::Bool)
        }
        BExpr::InList { expr, list, negated } if !list.is_empty() && list.len() <= 16 => {
            let mut any: Option<Fast> = None;
            for x in list {
                let ((a, ka), (b, kb)) = (sub(expr)?, sub(x)?);
                if !comparable(ka, kb) {
                    return None;
                }
                let eq = Fast::Cmp(CmpOp::Eq, a, b);
                any = Some(match any {
                    None => eq,
                    Some(o) => Fast::Or(Box::new(o), Box::new(eq)),
                });
            }
            let any = any?;
            (if *negated { Fast::Not(Box::new(any)) } else { any }, Kind::Bool)
        }
        BExpr::And(a, b) => (Fast::And(truth(a)?, truth(b)?), Kind::Bool),
        BExpr::Or(a, b) => (Fast::Or(truth(a)?, truth(b)?), Kind::Bool),
        BExpr::Not(a) => (Fast::Not(truth(a)?), Kind::Bool),
        BExpr::IsNull { expr, negated } => (Fast::IsNull(sub(expr)?.0, *negated), Kind::Bool),
        _ => return None,
    })
}

/// `f` of each pair; one of them can be a constant
fn zip<A: Copy, B: Copy, R>(a: &[A], b: &[B], ones: (bool, bool), f: impl Fn(A, B) -> R) -> Vec<R> {
    match ones {
        (false, false) => a.iter().zip(b).map(|(&x, &y)| f(x, y)).collect(),
        (false, true) => {
            let y = b[0];
            a.iter().map(|&x| f(x, y)).collect()
        }
        (true, false) => {
            let x = a[0];
            b.iter().map(|&y| f(x, y)).collect()
        }
        (true, true) => vec![f(a[0], b[0])],
    }
}

/// Which results are not NULL
fn both(a: &Out, b: &Out) -> Option<Buffer<bool>> {
    // (constants are never NULL)
    match (&a.c.valid, &b.c.valid) {
        (None, None) => None,
        (Some(v), None) | (None, Some(v)) => Some(v.clone()),
        (Some(x), Some(y)) => Some(x.iter().zip(y.iter()).map(|(&x, &y)| x && y).collect()),
    }
}

fn ordered<T: Copy + Ord>(op: CmpOp, a: &[T], b: &[T], ones: (bool, bool)) -> Vec<bool> {
    match op {
        CmpOp::Eq => zip(a, b, ones, |x, y| x == y),
        CmpOp::Ne => zip(a, b, ones, |x, y| x != y),
        CmpOp::Lt => zip(a, b, ones, |x, y| x < y),
        CmpOp::Le => zip(a, b, ones, |x, y| x <= y),
        CmpOp::Gt => zip(a, b, ones, |x, y| x > y),
        CmpOp::Ge => zip(a, b, ones, |x, y| x >= y),
    }
}

/// btree's order: NaN is equal to itself and above everything
fn float_cmp(x: f64, y: f64) -> Ordering {
    x.partial_cmp(&y).unwrap_or_else(|| x.is_nan().cmp(&y.is_nan()))
}

fn ints(v: &Values) -> Vec<i64> {
    match v {
        Values::Int2(v) => v.iter().map(|&x| x.into()).collect(),
        Values::Int4(v) => v.iter().map(|&x| x.into()).collect(),
        Values::Int8(v) => v.to_vec(),
        _ => unreachable!("compiled for integers"),
    }
}

/// Decimals with (at least) this scale
fn scaled(v: &Buffer<i128>, from: u8, to: u8, valid: Option<&Buffer<bool>>) -> Result<Buffer<i128>, Slow> {
    if from == to {
        return Ok(v.clone());
    }
    let by = 10i128.pow((to - from) as u32);
    v.iter().enumerate().map(|(i, x)| if valid.is_none_or(|v| v[i]) { x.checked_mul(by).ok_or(Slow) } else { Ok(0) }).collect::<Result<Vec<_>, _>>().map(Into::into)
}

fn truths(c: &Column) -> &[bool] {
    match &c.values {
        Values::Bool(v) => v,
        _ => unreachable!("compiled for conditions"),
    }
}

impl Fast {
    fn eval(&self, b: &Batch) -> Result<Out, Slow> {
        Ok(match self {
            Fast::Col(i) => match &b.cols[*i] {
                Col::Fast(c) => Out { c: c.clone(), one: false },
                Col::Any(_) => return Err(Slow),
            },
            Fast::Const(c) => Out { c: c.clone(), one: true },
            Fast::Int(x, to) => {
                let x = x.eval(b)?;
                let values = match (&x.c.values, to) {
                    (Values::Int2(v), Kind::Int4) => Values::Int4(v.iter().map(|&v| v.into()).collect()),
                    (v, _) => Values::Int8(ints(v).into()),
                };
                Out { c: Column { values, valid: x.c.valid }, one: x.one }
            }
            Fast::Float8(x) => {
                let x = x.eval(b)?;
                let v: Buffer<f64> = match &x.c.values {
                    Values::Float4(v) => v.iter().map(|&v| v.into()).collect(),
                    v => ints(v).into_iter().map(|v| v as f64).collect(),
                };
                Out { c: Column { values: Values::Float8(v), valid: x.c.valid }, one: x.one }
            }
            Fast::Decimal(x) => {
                let x = x.eval(b)?;
                let v = ints(&x.c.values).into_iter().map(i128::from).collect();
                Out { c: Column { values: Values::Decimal(v, 0), valid: x.c.valid }, one: x.one }
            }
            Fast::Arith(op, kind, l, r) => {
                let (l, r) = (l.eval(b)?, r.eval(b)?);
                let (valid, ones) = (both(&l, &r), (l.one, r.one));
                let values = arith(*op, *kind, &l, &r, valid.as_ref(), ones)?;
                Out { c: Column { values, valid }, one: l.one && r.one }
            }
            Fast::Cmp(op, l, r) => {
                let (l, r) = (l.eval(b)?, r.eval(b)?);
                let ones = (l.one, r.one);
                let v = match (&l.c.values, &r.c.values) {
                    (Values::Bool(x), Values::Bool(y)) => ordered(*op, x, y, ones),
                    (Values::Int2(x), Values::Int2(y)) => ordered(*op, x, y, ones),
                    (Values::Int4(x), Values::Int4(y)) | (Values::Date(x), Values::Date(y)) => ordered(*op, x, y, ones),
                    (Values::Int8(x), Values::Int8(y)) | (Values::Timestamp(x), Values::Timestamp(y)) | (Values::TimestampTz(x), Values::TimestampTz(y)) => ordered(*op, x, y, ones),
                    (Values::Decimal(x, a), Values::Decimal(y, b)) => {
                        let s = *a.max(b);
                        ordered(*op, &scaled(x, *a, s, l.c.valid.as_ref())?, &scaled(y, *b, s, r.c.valid.as_ref())?, ones)
                    }
                    (Values::Float8(x), Values::Float8(y)) => zip(x, y, ones, |x, y| op.holds(float_cmp(x, y))),
                    (Values::Float4(x), Values::Float4(y)) => zip(x, y, ones, |x, y| op.holds(float_cmp(x.into(), y.into()))),
                    (Values::Text(x), Values::Text(y)) => {
                        let n = if l.one { y.len() } else { x.len() };
                        (0..n).map(|i| op.holds(x.get(if l.one { 0 } else { i }).cmp(y.get(if r.one { 0 } else { i })))).collect()
                    }
                    (x, y) => ordered(*op, &ints(x), &ints(y), ones),
                };
                Out { c: Column { values: Values::Bool(v.into()), valid: both(&l, &r) }, one: l.one && r.one }
            }
            Fast::And(l, r) | Fast::Or(l, r) => {
                let (l, r) = (l.eval(b)?, r.eval(b)?);
                let and = matches!(self, Fast::And(..));
                let n = if l.one && r.one { 1 } else { b.len };
                let (x, y) = (truths(&l.c), truths(&r.c));
                let at = |o: &Out, v: &[bool], i: usize| {
                    let i = if o.one { 0 } else { i };
                    (v[i], o.c.is_valid(i))
                };
                let (mut v, mut valid) = (Vec::with_capacity(n), Vec::with_capacity(n));
                for i in 0..n {
                    let ((x, xk), (y, yk)) = (at(&l, x, i), at(&r, y, i));
                    // the value that decides, whatever the other one is
                    let decided = xk && x != and || yk && y != and;
                    v.push(decided != and);
                    valid.push(decided || xk && yk);
                }
                let valid = valid.contains(&false).then(|| valid.into());
                Out { c: Column { values: Values::Bool(v.into()), valid }, one: l.one && r.one }
            }
            Fast::Not(x) => {
                let x = x.eval(b)?;
                Out { c: Column { values: Values::Bool(truths(&x.c).iter().map(|v| !v).collect()), valid: x.c.valid }, one: x.one }
            }
            Fast::IsNull(x, negated) => {
                let x = x.eval(b)?;
                let n = if x.one { 1 } else { b.len };
                let v = (0..n).map(|i| x.c.is_valid(i) == *negated).collect();
                Out { c: Column { values: Values::Bool(v), valid: None }, one: x.one }
            }
        })
    }
}

fn arith(op: ArithOp, kind: Kind, l: &Out, r: &Out, valid: Option<&Buffer<bool>>, ones: (bool, bool)) -> Result<Values, Slow> {
    // a row whose result is NULL is not computed: its numbers can be any
    let done = |bad: Vec<bool>| if bad.iter().enumerate().any(|(i, &b)| b && valid.is_none_or(|v| v[i])) { Err(Slow) } else { Ok(()) };
    match (&l.c.values, &r.c.values) {
        (Values::Float8(x), Values::Float8(y)) => {
            // float8_pl() and so on: what is left to the slow form are the
            // cases that they check for
            let f = |x: f64, y: f64| match op {
                ArithOp::Add => x + y,
                ArithOp::Sub => x - y,
                ArithOp::Mul => x * y,
                _ => x / y,
            };
            let v = zip(x, y, ones, f);
            let odd = |v: f64| !v.is_finite() || v == 0.0;
            if v.iter().any(|&v| odd(v)) || matches!(op, ArithOp::Div) && y.contains(&0.0) {
                let zero = |x: f64, y: f64| matches!(op, ArithOp::Add | ArithOp::Sub) || matches!(op, ArithOp::Mul) && (x == 0.0 || y == 0.0) || x == 0.0 && y != 0.0;
                done(zip(x, y, ones, |x, y| {
                    let v = f(x, y);
                    odd(v) && !(v == 0.0 && zero(x, y))
                }))?;
            }
            Ok(Values::Float8(v.into()))
        }
        (Values::Decimal(x, a), Values::Decimal(y, b)) => {
            let Kind::Decimal { scale, .. } = kind else { unreachable!("compiled for decimals") };
            let v = if op == ArithOp::Mul {
                zip(x, y, ones, |x, y| x.overflowing_mul(y))
            } else {
                let (x, y) = (scaled(x, *a, scale, l.c.valid.as_ref())?, scaled(y, *b, scale, r.c.valid.as_ref())?);
                if op == ArithOp::Add { zip(&x, &y, ones, |x, y| x.overflowing_add(y)) } else { zip(&x, &y, ones, |x, y| x.overflowing_sub(y)) }
            };
            if v.iter().any(|v| v.1) {
                done(v.iter().map(|v| v.1).collect())?;
            }
            Ok(Values::Decimal(v.into_iter().map(|v| v.0).collect(), scale))
        }
        (x, y) => {
            let (x, y) = (ints(x), ints(y));
            let v = match op {
                ArithOp::Add => zip(&x, &y, ones, |x, y| x.overflowing_add(y)),
                ArithOp::Sub => zip(&x, &y, ones, |x, y| x.overflowing_sub(y)),
                ArithOp::Mul => zip(&x, &y, ones, |x, y| x.overflowing_mul(y)),
                ArithOp::Div => zip(&x, &y, ones, |x, y| if y == 0 { (0, true) } else { x.overflowing_div(y) }),
                _ => zip(&x, &y, ones, |x, y| if y == 0 { (0, true) } else { (x.wrapping_rem(y), false) }),
            };
            let range = match kind {
                Kind::Int2 => i16::MIN as i64..=i16::MAX as i64,
                Kind::Int4 => i32::MIN as i64..=i32::MAX as i64,
                _ => i64::MIN..=i64::MAX,
            };
            let bad = |v: &(i64, bool)| v.1 || !range.contains(&v.0);
            if v.iter().any(bad) {
                done(v.iter().map(bad).collect())?;
            }
            Ok(match kind {
                Kind::Int2 => Values::Int2(v.into_iter().map(|v| v.0 as i16).collect()),
                Kind::Int4 => Values::Int4(v.into_iter().map(|v| v.0 as i32).collect()),
                _ => Values::Int8(v.into_iter().map(|v| v.0).collect()),
            })
        }
    }
}

impl Expr {
    fn new(e: &BExpr, l: &Layout, env: &Env) -> Expr {
        let used = match e.columns_used() {
            Some(v) => v.into_iter().collect::<BTreeSet<_>>().into_iter().map(|c| (c, l.cols.iter().position(|x| *x == c).expect("a column that is there"))).collect(),
            None => l.cols.iter().copied().enumerate().map(|(at, c)| (c, at)).collect(),
        };
        Expr { fast: compile(e, l, env), whole: e.clone(), used, width: l.width }
    }

    fn eval(&self, b: &Batch, env: &Env) -> PgResult<Col> {
        if let Some((f, _)) = &self.fast
            && let Ok(o) = f.eval(b)
        {
            return Ok(Col::Fast(if o.one { o.c.take(&vec![0; b.len]) } else { o.c }));
        }
        let mut row = vec![Datum::Null; self.width];
        let mut out = Vec::with_capacity(b.len);
        for i in 0..b.len {
            for &(to, at) in &self.used {
                row[to] = b.cols[at].get(i);
            }
            out.push(eval(&self.whole, &row, env.ctx, env.outer)?);
        }
        Ok(Col::Any(out))
    }

    /// The rows for which a condition is true (None: all)
    fn select(&self, b: &Batch, env: &Env) -> PgResult<Option<Vec<u32>>> {
        let rows: Vec<u32> = match self.eval(b, env)? {
            Col::Fast(c) => {
                let v = truths(&c);
                (0..b.len as u32).filter(|&i| v[i as usize] && c.is_valid(i as usize)).collect()
            }
            Col::Any(v) => (0..b.len as u32).filter(|&i| v[i as usize] == Datum::Bool(true)).collect(),
        };
        Ok((rows.len() < b.len).then_some(rows))
    }
}

// ----------------------------------------------------------------------
// Operators

/// The path and columns of a scan of a file
fn source(p: &Plan) -> Option<(&str, &Rel)> {
    match p {
        Plan::FunctionScan { func: crate::syscat::Srf::ReadVortex, args, ordinality: false, rel } => match args.as_slice() {
            [BExpr::Const(Datum::Text(path))] => Some((path, rel)),
            _ => None,
        },
        _ => None,
    }
}

/// Is it a plan that this executor can run?
/// (`ctx`: at run time. Then a table with columnar files counts, too.)
pub(crate) fn chain(p: &Plan, ctx: Option<&ExecCtx>) -> bool {
    match p {
        Plan::Filter { input, .. } => chain(input, ctx),
        Plan::SeqScan { table, .. } => ctx.is_some_and(|c| c.rows.has_files(table)),
        // one file is enough: rows are cheap to turn into columns once
        Plan::DiamondJoin { tree, .. } => crate::diamond::relations(tree).into_iter().any(|p| chain(p, ctx)),
        Plan::Project { input, exprs } => !exprs.iter().any(|e| matches!(e, BExpr::SrfCall { .. })) && chain(input, ctx),
        p => source(p).is_some(),
    }
}

pub fn covers(p: &Plan, ctx: &ExecCtx) -> bool {
    let on = || ctx.session.settings.get("rustyelephant.vectorize").is_none_or(|v| v != "off");
    match p {
        // (grouping sets are left to exec_agg(), which gets rows)
        Plan::Agg { input, sets, aggs, .. } => sets.is_empty() && aggs.iter().all(|a| !a.distinct && a.order.is_empty()) && on() && chain(input, Some(ctx)),
        // a scan has no other way
        p if source(p).is_some() => true,
        p => on() && chain(p, Some(ctx)),
    }
}

struct Op<'p> {
    what: What<'p>,
    layout: Layout,
    key: usize,
}

enum What<'p> {
    /// `narrow`: what a join found out about the rows it needs
    Scan { path: String, file: File, preds: Vec<Pred>, narrow: std::cell::RefCell<Narrow> },
    /// a table with columnar files: rows of the row store, and the files
    /// with the conditions that they check. Rows must meet `conds`, which
    /// are the same conditions.
    Table { view: View, conds: Vec<BExpr>, preds: Vec<Pred> },
    Filter { input: Box<Op<'p>>, conds: Vec<Expr> },
    Project { input: Box<Op<'p>>, exprs: Vec<Expr> },
    Join(Box<Join<'p>>),
}

#[derive(Default)]
struct Narrow {
    preds: Vec<Pred>,
    /// the numbers of the rows, for which all conditions of the scan are true
    rows: Option<Vec<u64>>,
}

/// The columns that expressions use; all if it is not known
fn uses<'e>(exprs: impl IntoIterator<Item = &'e BExpr>) -> Option<BTreeSet<usize>> {
    exprs.into_iter().map(|e| e.columns_used()).try_fold(BTreeSet::new(), |mut all, v| {
        all.extend(v?);
        Some(all)
    })
}

/// A condition as one that the file can check. It does so before all others,
/// those of row-level security too: that tells nothing about hidden rows, as
/// comparing a column with a constant neither fails nor calls a function.
fn pushable(c: &BExpr, f: &File, env: &Env) -> Option<Pred> {
    let c = c.bare();
    let column = |e: &BExpr| match e {
        BExpr::Column(i) => Some(*i),
        BExpr::Cast { expr, from, to, .. } if crate::optimizer::keeps_order(from, to) => match &**expr {
            BExpr::Column(i) => Some(*i),
            _ => None,
        },
        _ => None,
    };
    let p = match c {
        BExpr::IsNull { expr, negated } => match &**expr {
            BExpr::Column(i) => Pred::IsNull { column: *i, negated: *negated },
            _ => return None,
        },
        BExpr::Cmp { op, left, right } => {
            let (i, v, flip) = match (column(left), column(right)) {
                (Some(i), None) if fixed(right) => (i, right, false),
                (None, Some(i)) if fixed(left) => (i, left, true),
                _ => return None,
            };
            let d = eval(v, &vec![], env.ctx, env.outer).ok()?;
            let int = |lo: i64, hi: i64| d.as_i64().filter(|v| (lo..=hi).contains(v)).map(Value::Int);
            let near = |v: i64| (v.abs() < 1 << 62).then_some(Value::Int(v));
            let value = match (f.fields()[i].kind, &d) {
                (Kind::Int2, Datum::Int2(_) | Datum::Int4(_) | Datum::Int8(_)) => int(i16::MIN.into(), i16::MAX.into())?,
                (Kind::Int4, Datum::Int2(_) | Datum::Int4(_) | Datum::Int8(_)) => int(i32::MIN.into(), i32::MAX.into())?,
                (Kind::Int8, Datum::Int2(_) | Datum::Int4(_) | Datum::Int8(_)) => int(i64::MIN, i64::MAX)?,
                (Kind::Date, Datum::Date(v)) if v.abs() < 1 << 30 => Value::Int((*v).into()),
                (Kind::Timestamp, Datum::Timestamp(v)) | (Kind::TimestampTz, Datum::TimestampTz(v)) if *v != i64::MIN => near(*v)?,
                (Kind::Decimal { precision, scale }, Datum::Numeric(n)) => Value::Decimal(n.unscaled(scale as u32).filter(|v| v.unsigned_abs() < 10u128.pow(precision as u32))?),
                (Kind::Text, Datum::Text(s)) => Value::Text(s.clone()),
                _ => return None,
            };
            let op = match (op, flip) {
                (CmpOp::Eq, _) => FileOp::Eq,
                (CmpOp::Ne, _) => FileOp::Ne,
                (CmpOp::Lt, false) | (CmpOp::Gt, true) => FileOp::Lt,
                (CmpOp::Le, false) | (CmpOp::Ge, true) => FileOp::Le,
                (CmpOp::Gt, false) | (CmpOp::Lt, true) => FileOp::Gt,
                (CmpOp::Ge, false) | (CmpOp::Le, true) => FileOp::Ge,
            };
            Pred::Cmp { column: i, op, value }
        }
        _ => return None,
    };
    f.can_check(&p).then_some(p)
}

/// How many of `n` rows meet some conditions
fn guess(n: u64, preds: &[Pred]) -> u64 {
    preds.iter().fold(n, |n, p| if matches!(p, Pred::Cmp { op: FileOp::Eq, .. }) { n / 200 } else { n / 3 })
}

/// Prepare a plan of which only some columns are needed (None: all)
fn build<'p>(p: &'p Plan, need: Option<BTreeSet<usize>>, env: &Env) -> PgResult<Op<'p>> {
    let key = node_key(p);
    Ok(match p {
        Plan::Filter { input, qual } => {
            let conds = conjuncts(qual);
            if let Some((path, rel)) = source(input) {
                let file = open(path, rel)?;
                let (mut preds, mut rest) = (Vec::new(), Vec::new());
                for c in conds {
                    match pushable(c, &file, env) {
                        Some(p) => preds.push(p),
                        None => rest.push(c),
                    }
                }
                let need = need.zip(uses(rest.iter().copied())).map(|(a, b)| a.union(&b).copied().collect());
                let scan = scan(path, file, preds, need, node_key(input));
                let conds = rest.into_iter().map(|c| Expr::new(c, &scan.layout, env)).collect();
                return Ok(Op { layout: scan.layout.clone(), what: What::Filter { input: Box::new(scan), conds }, key });
            }
            if let Plan::SeqScan { table, rel } = &**input
                && env.ctx.rows.has_files(table)
            {
                let view = env.ctx.rows.view(table)?;
                // the kinds of the columns are the same in all files
                let split = |c: &&BExpr| view.files.first().and_then(|f| pushable(c, &f.file.file, env));
                let (mut preds, mut own, mut rest) = (Vec::new(), Vec::new(), Vec::new());
                for c in conds {
                    match split(&c) {
                        Some(p) => {
                            preds.push(p);
                            own.push(c.clone());
                        }
                        None => rest.push(c),
                    }
                }
                let need = need.zip(uses(rest.iter().copied())).map(|(a, b)| a.union(&b).copied().collect());
                let table = table_scan(view, rel, own, preds, need, node_key(input));
                let conds = rest.into_iter().map(|c| Expr::new(c, &table.layout, env)).collect();
                return Ok(Op { layout: table.layout.clone(), what: What::Filter { input: Box::new(table), conds }, key });
            }
            let need = need.zip(uses([qual])).map(|(a, b)| a.union(&b).copied().collect());
            let input = build(input, need, env)?;
            let conds = conds.into_iter().map(|c| Expr::new(c, &input.layout, env)).collect();
            Op { layout: input.layout.clone(), what: What::Filter { input: Box::new(input), conds }, key }
        }
        Plan::Project { input, exprs } => {
            let cols: Vec<usize> = match need {
                Some(n) => n.into_iter().collect(),
                None => (0..exprs.len()).collect(),
            };
            let input = build(input, uses(cols.iter().map(|&c| &exprs[c])), env)?;
            let width = exprs.len();
            let exprs: Vec<Expr> = cols.iter().map(|&c| Expr::new(&exprs[c], &input.layout, env)).collect();
            let kinds = exprs.iter().map(|e| e.fast.as_ref().map(|f| f.1)).collect();
            Op { layout: Layout { cols, kinds, width }, what: What::Project { input: Box::new(input), exprs }, key }
        }
        Plan::DiamondJoin { tree, spec } => {
            let (join, layout) = Join::build(tree, spec, need, env)?;
            Op { layout, what: What::Join(Box::new(join)), key }
        }
        Plan::SeqScan { table, rel } => table_scan(env.ctx.rows.view(table)?, rel, vec![], vec![], need, key),
        p => {
            let (path, rel) = source(p).expect("a plan that is covered");
            scan(path, open(path, rel)?, vec![], need, key)
        }
    })
}

/// Open the file of a scan; it must have the columns it had when the query
/// was planned
fn open(path: &str, rel: &Rel) -> PgResult<File> {
    let f = File::open(path.as_ref()).map_err(|e| file_error(path, "reading", e))?;
    let same = f.fields().len() == rel.cols.len() && f.fields().iter().zip(&rel.cols).all(|(f, c)| type_of(f.kind) == c.1);
    if !same {
        return Err(PgError::new(code::FEATURE_NOT_SUPPORTED, format!("the columns of Vortex file \"{path}\" have changed since the query was planned")));
    }
    Ok(f)
}

fn scan(path: &str, file: File, preds: Vec<Pred>, need: Option<BTreeSet<usize>>, key: usize) -> Op<'static> {
    let width = file.fields().len();
    let cols: Vec<usize> = need.map_or((0..width).collect(), |n| n.into_iter().collect());
    let kinds = cols.iter().map(|&c| Some(file.fields()[c].kind)).collect();
    Op { layout: Layout { cols, kinds, width }, what: What::Scan { path: path.to_string(), file, preds, narrow: Default::default() }, key }
}

fn table_scan(view: View, rel: &Rel, conds: Vec<BExpr>, preds: Vec<Pred>, need: Option<BTreeSet<usize>>, key: usize) -> Op<'static> {
    let width = rel.cols.len();
    let cols: Vec<usize> = need.map_or((0..width).collect(), |n| n.into_iter().collect());
    let kinds = cols.iter().map(|&c| kind_of(&crate::pgtype::base_type(&rel.cols[c].1))).collect();
    Op { layout: Layout { cols, kinds, width }, what: What::Table { view, conds, preds }, key }
}

type Push<'s> = dyn FnMut(Batch) -> PgResult<bool> + 's;

/// A batch of a file, as batches that stay in the CPU's cache
fn in_pieces(b: rustyelephant_columnar::Batch, push: &mut Push) -> PgResult<bool> {
    let mut at = 0;
    while at < b.len {
        crate::interrupt::check_for_interrupts()?;
        let end = (at + BATCH).min(b.len);
        let part = b.slice(at..end);
        if !push(Batch { len: part.len, cols: part.columns.into_iter().map(Col::Fast).collect() })? {
            return Ok(false);
        }
        at = end;
    }
    Ok(true)
}

impl Op<'_> {
    /// False: no more batches are wanted. `top`: the executor of rows
    /// counts what this node does
    fn run(&self, env: &Env, top: bool, push: &mut Push) -> PgResult<bool> {
        let Some(instr) = env.ctx.instr.filter(|_| !top) else { return self.go(env, push) };
        let mut seen = Instr { loops: 1, ..Default::default() };
        let mut elsewhere = std::time::Duration::ZERO;
        let start = instr.now();
        let r = self.go(env, &mut |b| {
            let at = instr.now();
            if let (Some(s), Some(a), 0) = (start, at, seen.rows) {
                seen.startup = a - s;
            }
            seen.rows += b.len as u64;
            let r = push(b);
            elsewhere += at.map(|a| a.elapsed()).unwrap_or_default();
            r
        });
        seen.total = start.map(|s| s.elapsed().saturating_sub(elsewhere)).unwrap_or_default();
        instr.add(self.key, seen);
        r
    }

    fn go(&self, env: &Env, push: &mut Push) -> PgResult<bool> {
        match &self.what {
            What::Scan { path, file, preds, narrow } => {
                let err = |e| file_error(path, "reading", e);
                let Narrow { preds: more, rows } = narrow.take();
                let batches = match rows {
                    Some(rows) if rows.is_empty() => return Ok(true),
                    Some(rows) => file.take(&self.layout.cols, rows),
                    None => file.scan(&self.layout.cols, &[preds.as_slice(), &more].concat()),
                };
                for b in batches.map_err(err)? {
                    if !in_pieces(b.map_err(err)?, push)? {
                        return Ok(false);
                    }
                }
                Ok(true)
            }
            What::Table { view, conds, preds } => {
                for e in &view.files {
                    let f = &e.file;
                    let err = |x| f.error(x);
                    let mut pass = |b: rustyelephant_columnar::Batch| in_pieces(b, push);
                    let more = if e.live == f.rows {
                        f.file.scan(&self.layout.cols, preds).map_err(err)?.try_fold(true, |more, b| if more { pass(b.map_err(err)?) } else { Ok(false) })?
                    } else {
                        // without those that are dead
                        f.file.scan_numbered(&self.layout.cols, preds, 0..f.rows).map_err(err)?.try_fold(true, |more, b| {
                            if !more {
                                return Ok(false);
                            }
                            let (b, numbers) = b.map_err(err)?;
                            let rows: Vec<u32> = (0..b.len as u32).filter(|&i| !e.dead.has(numbers[i as usize])).collect();
                            if rows.len() == b.len { pass(b) } else { pass(b.take(&rows)) }
                        })?
                    };
                    if !more {
                        return Ok(false);
                    }
                }
                for rows in view.rows.chunks(BATCH) {
                    crate::interrupt::check_for_interrupts()?;
                    let mut kept = Vec::with_capacity(rows.len());
                    'rows: for r in rows {
                        for c in conds {
                            if eval(c, r, env.ctx, env.outer)? != Datum::Bool(true) {
                                continue 'rows;
                            }
                        }
                        kept.push(r);
                    }
                    let cols = self.layout.cols.iter().zip(&self.layout.kinds).map(|(&c, k)| column(kept.iter().map(|r| r[c].clone()).collect(), *k)).collect();
                    if !kept.is_empty() && !push(Batch { len: kept.len(), cols })? {
                        return Ok(false);
                    }
                }
                Ok(true)
            }
            What::Filter { input, conds } => input.run(env, false, &mut |mut b| {
                for c in conds {
                    if let Some(rows) = c.select(&b, env)? {
                        b = Batch { len: rows.len(), cols: b.cols.iter().map(|c| c.take(&rows)).collect() };
                    }
                    if b.len == 0 {
                        return Ok(true);
                    }
                }
                push(b)
            }),
            What::Project { input, exprs } => input.run(env, false, &mut |b| {
                let cols = exprs.iter().map(|e| e.eval(&b, env)).collect::<PgResult<Vec<_>>>()?;
                push(Batch { cols, len: b.len })
            }),
            What::Join(j) => j.run(env, push),
        }
    }

    /// About how many rows it gives, if that is known: which relation of a
    /// join to read and which ones to keep
    fn rows(&self) -> Option<u64> {
        match &self.what {
            // (a guess, as PostgreSQL's selfuncs.h has them without statistics)
            What::Scan { file, preds, .. } => Some(guess(file.rows(), preds)),
            What::Table { view, preds, .. } => Some(guess(view.rows.len() as u64 + view.files.iter().map(|e| e.live).sum::<u64>(), preds)),
            What::Filter { input, .. } | What::Project { input, .. } => input.rows(),
            What::Join(_) => None,
        }
    }

    /// The scan whose columns it has, if it is one, perhaps with a filter
    fn scan(&self) -> Option<&Op<'_>> {
        match &self.what {
            What::Scan { .. } => Some(self),
            What::Filter { input, .. } => input.scan(),
            _ => None,
        }
    }
}

// ----------------------------------------------------------------------
// Joins

/// A relation of a join: batches, or the rows of any other plan
enum Leaf<'p> {
    Batches(Op<'p>),
    Rows { plan: &'p Plan, layout: Layout },
}

struct Join<'p> {
    spec: Spec,
    leaves: Vec<Leaf<'p>>,
    /// for each relation, for each of its classes: expressions over it that
    /// must have the same value
    keys: Vec<Vec<Vec<Expr>>>,
    /// where each column of the result comes from: the relation, and the
    /// column of its batches
    out: Vec<(usize, usize)>,
    /// the conditions that are not lookups, over the result
    rest: Vec<Expr>,
}

/// The kinds of the columns of a plan's rows, as far as it is easily seen.
/// (Batches whose values turn out to be of other kinds are Col::Any.)
fn kinds_of(p: &Plan) -> Vec<Option<Kind>> {
    match p {
        Plan::SeqScan { rel, .. } | Plan::IndexScan { rel, .. } | Plan::Values { rel, .. } => rel.cols.iter().map(|c| kind_of(&c.1)).collect(),
        Plan::Append(a) => a.rel.cols.iter().map(|c| kind_of(&c.1)).collect(),
        Plan::SubqueryScan { query, .. } => query.columns.iter().map(|c| kind_of(&c.ty)).collect(),
        Plan::Filter { input, .. } | Plan::OneTimeFilter { input, .. } => kinds_of(input),
        _ => vec![],
    }
}

/// Values as a column of a kind, if they all are of it
fn column(v: Vec<Datum>, kind: Option<Kind>) -> Col {
    fn all<T: Copy + Default>(v: &[Datum], get: impl Fn(&Datum) -> Option<T>) -> Option<Buffer<T>>
    where
        Buffer<T>: From<Vec<T>>,
    {
        v.iter().map(|d| if d.is_null() { Some(T::default()) } else { get(d) }).collect::<Option<Vec<T>>>().map(Into::into)
    }
    macro_rules! of {
        ($kind:ident) => {
            all(&v, |d| if let Datum::$kind(x) = d { Some(*x) } else { None }).map(Values::$kind)
        };
    }
    let values = kind.and_then(|k| match k {
        Kind::Bool => of!(Bool),
        Kind::Int2 => of!(Int2),
        Kind::Int4 => of!(Int4),
        Kind::Int8 => of!(Int8),
        Kind::Float4 => of!(Float4),
        Kind::Float8 => of!(Float8),
        Kind::Date => of!(Date),
        Kind::Timestamp => of!(Timestamp),
        Kind::TimestampTz => of!(TimestampTz),
        // (the scale is part of a numeric's value)
        Kind::Decimal { scale, .. } => all(&v, |d| if let Datum::Numeric(n) = d { n.unscaled(scale as u32).filter(|_| n.scale() == scale as u32) } else { None }).map(|v| Values::Decimal(v, scale)),
        Kind::Text => v.iter().map(|d| match d {
            Datum::Null => Some(""),
            Datum::Text(s) => Some(s.as_str()),
            _ => None,
        }).collect::<Option<Vec<&str>>>().map(|v| Values::Text(v.into_iter().collect())),
    });
    match values {
        None => Col::Any(v),
        Some(values) => {
            let valid: Vec<bool> = v.iter().map(|d| !d.is_null()).collect();
            Col::Fast(Column { values, valid: valid.contains(&false).then(|| valid.into()) })
        }
    }
}

impl Leaf<'_> {
    fn layout(&self) -> &Layout {
        match self {
            Leaf::Batches(op) => &op.layout,
            Leaf::Rows { layout, .. } => layout,
        }
    }

    fn run(&self, env: &Env, push: &mut Push) -> PgResult<bool> {
        match self {
            Leaf::Batches(op) => op.run(env, false, push),
            Leaf::Rows { plan, layout } => {
                let mut rows: Vec<Row> = Vec::with_capacity(BATCH);
                let batch = |rows: &mut Vec<Row>| {
                    let len = rows.len();
                    let mut cols: Vec<Vec<Datum>> = layout.cols.iter().map(|_| Vec::with_capacity(len)).collect();
                    for mut r in rows.drain(..) {
                        cols.iter_mut().zip(&layout.cols).for_each(|(c, &at)| c.push(std::mem::replace(&mut r[at], Datum::Null)));
                    }
                    Batch { len, cols: cols.into_iter().zip(&layout.kinds).map(|(c, k)| column(c, *k)).collect() }
                };
                let more = crate::exec::run(plan, env.ctx, env.outer, &mut |r| {
                    rows.push(r);
                    if rows.len() < BATCH { Ok(true) } else { push(batch(&mut rows)) }
                })?;
                if !more {
                    return Ok(false);
                }
                if rows.is_empty() { Ok(true) } else { push(batch(&mut rows)) }
            }
        }
    }
}

/// A column of the rows of a relation that is kept
enum Kept {
    New,
    Fast(Builder),
    Any(Vec<Datum>),
}

impl Kept {
    fn append(&mut self, c: &Col, rows: &[u32]) {
        if let (Kept::New, Col::Fast(c)) = (&*self, c) {
            *self = Kept::Fast(Builder::like(c));
        }
        if let (Kept::Fast(b), Col::Fast(c)) = (&mut *self, c)
            && b.append(c, rows)
        {
            return;
        }
        if !matches!(self, Kept::Any(_)) {
            let old = std::mem::replace(self, Kept::New).finish(0);
            let n = match &old {
                Col::Fast(c) => size(c),
                Col::Any(v) => v.len(),
            };
            *self = Kept::Any((0..n).map(|i| old.get(i)).collect());
        }
        if let Kept::Any(v) = self {
            v.extend(rows.iter().map(|&i| c.get(i as usize)));
        }
    }

    fn finish(self, len: usize) -> Col {
        match self {
            Kept::New => Col::Any(vec![Datum::Null; len]),
            Kept::Fast(b) => Col::Fast(b.finish()),
            Kept::Any(v) => Col::Any(v),
        }
    }
}

fn size(c: &Column) -> usize {
    match &c.values {
        Values::Bool(v) => v.len(),
        Values::Int2(v) => v.len(),
        Values::Int4(v) | Values::Date(v) => v.len(),
        Values::Int8(v) | Values::Timestamp(v) | Values::TimestampTz(v) => v.len(),
        Values::Float4(v) => v.len(),
        Values::Float8(v) => v.len(),
        Values::Decimal(v, _) => v.len(),
        Values::Text(v) => v.len(),
    }
}

/// The tables of a running join
struct Tables<'a> {
    joiner: Joiner<'a>,
    /// the numbers of the values of each class
    codes: Vec<Codes>,
    /// the columns of each relation's rows that the result has (the driver
    /// keeps none)
    kept: Vec<Vec<Option<Col>>>,
}

impl<'p> Join<'p> {
    fn build(tree: &'p Plan, spec: &Spec, need: Option<BTreeSet<usize>>, env: &Env) -> PgResult<(Join<'p>, Layout)> {
        let need = need.zip(uses(&spec.rest)).map(|(a, b)| a.union(&b).copied().collect::<BTreeSet<_>>());
        let cols: Vec<usize> = need.as_ref().map_or((0..spec.width).collect(), |n| n.iter().copied().collect());
        let mut leaves = Vec::new();
        let range = |r: usize| spec.offsets[r]..spec.offsets.get(r + 1).copied().unwrap_or(spec.width);
        for (r, p) in crate::diamond::relations(tree).into_iter().enumerate() {
            let own = |n: &BTreeSet<usize>| n.range(range(r)).map(|i| i - spec.offsets[r]).collect::<BTreeSet<_>>();
            let need = need.as_ref().map(own).zip(uses(spec.keys[r].iter().flatten())).map(|(a, b)| a.union(&b).copied().collect());
            leaves.push(if chain(p, Some(env.ctx)) {
                Leaf::Batches(build(p, need, env)?)
            } else {
                let width = range(r).len();
                let kinds = kinds_of(p);
                let cols: Vec<usize> = need.map_or((0..width).collect(), |n: BTreeSet<usize>| n.into_iter().collect());
                Leaf::Rows { plan: p, layout: Layout { kinds: cols.iter().map(|&c| kinds.get(c).copied().flatten()).collect(), cols, width } }
            });
        }
        // the largest file is read, and the other relations are kept in
        // memory (the rows of a table are there anyway)
        let sizes = leaves.iter().map(|l| if let Leaf::Batches(op) = l { op.rows() } else { None });
        let root = sizes.enumerate().filter_map(|(r, n)| Some((n?, std::cmp::Reverse(r)))).max().map_or(0, |x| x.1.0);
        let spec = if root == spec.shape.root() { spec.clone() } else { spec.driven_by(root) };
        let of = |&c: &usize| {
            let r = (0..leaves.len()).find(|&r| range(r).contains(&c)).expect("a column of a relation");
            (r, leaves[r].layout().cols.iter().position(|&x| x == c - spec.offsets[r]).expect("a column that is needed"))
        };
        let out: Vec<(usize, usize)> = cols.iter().map(of).collect();
        let kinds = out.iter().map(|&(r, at)| leaves[r].layout().kinds[at]).collect();
        let layout = Layout { cols, kinds, width: spec.width };
        let keys = spec.keys.iter().zip(&leaves).map(|(k, l)| k.iter().map(|k| k.iter().map(|e| Expr::new(e, l.layout(), env)).collect()).collect()).collect();
        let rest = spec.rest.iter().map(|e| Expr::new(e, &layout, env)).collect();
        Ok((Join { leaves, keys, out, rest, spec }, layout))
    }

    /// The ids of a batch's keys, and its rows that can be part of the
    /// result
    fn lookup(&self, rel: usize, b: &Batch, t: &mut Tables, env: &Env) -> PgResult<(Vec<Vec<Id>>, Vec<u32>)> {
        let shape = &self.spec.shape;
        let mut rows: Vec<u32> = (0..b.len as u32).collect();
        let mut cols = Vec::with_capacity(self.keys[rel].len());
        for (&class, exprs) in shape.classes[rel].iter().zip(&self.keys[rel]) {
            let known = rel == shape.root() || shape.known_below(rel, class);
            let mut first: Option<Vec<Id>> = None;
            for e in exprs {
                let ids = t.codes[class].numbers(&e.eval(b, env)?, b.len, known || first.is_some());
                rows.retain(|&r| !matches!(ids[r as usize], NULL | MISSING) && first.as_ref().is_none_or(|f| f[r as usize] == ids[r as usize]));
                first = first.or(Some(ids));
            }
            cols.push(first.expect("an expression"));
        }
        t.joiner.survivors(rel, &cols, &mut rows);
        Ok((cols, rows))
    }

    /// The scan of a relation that the relations below it can narrow
    fn filtered(&self, rel: usize, env: &Env) -> Option<&Op<'_>> {
        let on = env.ctx.session.settings.get("rustyelephant.join_filters").is_none_or(|v| v != "off");
        match &self.leaves[rel] {
            Leaf::Batches(op) if on => op.scan(),
            _ => None,
        }
    }

    /// Predicate transfer (after Yang and others, "Predicate Transfer", CIDR
    /// 2024, and its robust variants): the relations below one say which of
    /// its rows can have a match, before it is read.
    ///
    /// * The values of a join column go to the file, as a list if there are
    ///   few and else as a range. It skips blocks without them.
    /// * If a sample shows that few rows have a match in one relation, the
    ///   column that tells is read first, and all others only for its rows.
    fn narrow(&self, rel: usize, t: &mut Tables, env: &Env) -> PgResult<()> {
        const LIST: usize = 16;
        const SAMPLE: u64 = 65_536;
        // reading rows here and there costs more for each of them
        const FEW: usize = 10;
        let Some(op) = self.filtered(rel, env) else { return Ok(()) };
        let What::Scan { path, file, preds, narrow } = &op.what else { unreachable!("a scan") };
        let shape = &self.spec.shape;
        // the column of the file that has a class
        let column = |class: usize| -> Option<usize> {
            let k = shape.classes[rel].iter().position(|&c| c == class)?;
            self.keys[rel][k].iter().find_map(|e| if let BExpr::Column(c) = e.whole { Some(c) } else { None })
        };
        let mut more = Vec::new();
        for &class in &shape.classes[rel] {
            let below: Vec<usize> = shape.children(rel).filter(|&c| shape.up[c].contains(&class)).collect();
            let (Some(column), false) = (column(class), below.is_empty()) else { continue };
            let mut ids: Vec<Id> = t.codes[class].all();
            for c in below.into_iter().filter(|&c| shape.up[c].len() == 1) {
                let mut some: Vec<u32> = (0..ids.len() as u32).collect();
                t.joiner.matching(c, std::slice::from_ref(&ids), &mut some);
                ids = some.into_iter().map(|i| ids[i as usize]).collect();
            }
            let preds = t.codes[class].as_preds(&ids, column, file.fields()[column].kind, LIST);
            // a range that has nearly all values of the column costs more than
            // it saves
            if let ([Pred::Cmp { value: Value::Int(lo), .. }, Pred::Cmp { value: Value::Int(hi), .. }], Some((least, most))) = (preds.as_slice(), file.bounds(column)) {
                let span = |lo: i64, hi: i64| hi as i128 - lo as i128 + 1;
                if span((*lo).max(least), (*hi).min(most)) * 10 > span(least, most) * 9 {
                    continue;
                }
            }
            more.extend(preds.into_iter().filter(|p| file.can_check(p)));
        }
        let all = [preds.as_slice(), &more].concat();
        let err = |e| file_error(path, "reading", e);
        // Text is worth it, and so are several columns. A number or two are read
        // as fast as the column that would say which of them to read.
        let worth = |keys: &[usize]| {
            let others = || op.layout.cols.iter().filter(|c| !keys.contains(c));
            others().any(|&c| file.fields()[c].kind == Kind::Text) || others().count() >= 3
        };
        // which relation leaves the fewest rows?
        let children: Vec<(usize, Vec<usize>)> =
            shape.children(rel).filter_map(|c| Some((c, shape.up[c].iter().map(|&k| column(k)).collect::<Option<Vec<_>>>()?))).filter(|c| worth(&c.1)).collect();
        let mut rows = None;
        if file.rows() >= 4 * SAMPLE && !children.is_empty() {
            let mut best: Option<(usize, usize)> = None;
            for (n, (c, cols)) in children.iter().enumerate() {
                let (mut read, mut left) = (0, 0);
                for b in file.scan_numbered(cols, &all, 0..SAMPLE).map_err(err)? {
                    let (b, _) = b.map_err(err)?;
                    read += b.len;
                    left += self.matches(*c, b, t).len();
                }
                if read > 1024 && left * FEW <= read && best.is_none_or(|(l, _)| left < l) {
                    best = Some((left, n));
                }
            }
            if let Some((_, n)) = best {
                let (c, cols) = &children[n];
                let mut found: Vec<u64> = Vec::new();
                for b in file.scan_numbered(cols, &all, 0..file.rows()).map_err(err)? {
                    crate::interrupt::check_for_interrupts()?;
                    let (b, numbers) = b.map_err(err)?;
                    found.extend(self.matches(*c, b, t).into_iter().map(|r| numbers[r as usize]));
                }
                rows = Some(found);
            }
        }
        narrow.replace(Narrow { preds: more, rows });
        Ok(())
    }

    /// The rows of a batch of the keys of relation `child` that it has
    fn matches(&self, child: usize, b: rustyelephant_columnar::Batch, t: &mut Tables) -> Vec<u32> {
        let mut rows: Vec<u32> = (0..b.len as u32).collect();
        let mut ids = Vec::with_capacity(b.columns.len());
        for (&class, c) in self.spec.shape.up[child].iter().zip(b.columns) {
            let v = t.codes[class].numbers(&Col::Fast(c), b.len, true);
            rows.retain(|&r| !matches!(v[r as usize], NULL | MISSING));
            ids.push(v);
        }
        t.joiner.matching(child, &ids, &mut rows);
        rows
    }

    /// Read all relations but the driver. None: one has no rows left, and so
    /// has the result.
    fn tables(&self, env: &Env) -> PgResult<Option<Tables<'_>>> {
        let shape = &self.spec.shape;
        let classes = shape.classes.iter().flatten().max().map_or(0, |m| m + 1);
        let mut t = Tables { joiner: Joiner::new(shape), codes: (0..classes).map(|_| Codes::New).collect(), kept: self.leaves.iter().map(|_| vec![]).collect() };
        for &rel in shape.order[1..].iter().rev() {
            self.narrow(rel, &mut t, env)?;
            let mut kept: Vec<Option<Kept>> = (0..self.leaves[rel].layout().cols.len()).map(|c| self.out.contains(&(rel, c)).then_some(Kept::New)).collect();
            let mut n = 0;
            self.leaves[rel].run(env, &mut |b| {
                crate::interrupt::check_for_interrupts()?;
                let (cols, rows) = self.lookup(rel, &b, &mut t, env)?;
                if !t.joiner.push_rows(rel, &cols, &rows) {
                    return Err(PgError::new(code::PROGRAM_LIMIT_EXCEEDED, "too many rows in a join"));
                }
                n += rows.len();
                kept.iter_mut().zip(&b.cols).for_each(|(k, c)| if let Some(k) = k { k.append(c, &rows) });
                Ok(true)
            })?;
            if n == 0 {
                return Ok(None);
            }
            t.kept[rel] = kept.into_iter().map(|k| k.map(|k| k.finish(n))).collect();
        }
        t.codes.iter_mut().for_each(Codes::seal);
        Ok(Some(t))
    }

    /// `each` for the batches of the driver, with the rows that have a match
    fn drive(&self, env: &Env, each: &mut dyn FnMut(&mut Tables, &Batch, Vec<Vec<Id>>, Vec<u32>) -> PgResult<bool>) -> PgResult<bool> {
        let root = self.spec.shape.root();
        let (mut tables, mut empty) = (None, false);
        // what the other relations have tells which rows of a file to read.
        // (They are not read if it has no rows.)
        if let Some(Op { what: What::Scan { path, file, preds, .. }, .. }) = self.filtered(root, env) {
            if !file.any(preds).map_err(|e| file_error(path, "reading", e))? {
                return Ok(true);
            }
            tables = self.tables(env)?;
            let Some(t) = &mut tables else { return Ok(true) };
            self.narrow(root, t, env)?;
        }
        let more = self.leaves[root].run(env, &mut |b| {
            crate::interrupt::check_for_interrupts()?;
            // the others are read when the driver has a row, as in a hash join
            if tables.is_none() {
                tables = self.tables(env)?;
                empty = tables.is_none();
            }
            let Some(t) = &mut tables else { return Ok(false) };
            let (cols, rows) = self.lookup(root, &b, t, env)?;
            if rows.is_empty() { Ok(true) } else { each(t, &b, cols, rows) }
        })?;
        Ok(more || empty)
    }

    fn run(&self, env: &Env, push: &mut Push) -> PgResult<bool> {
        let shape = &self.spec.shape;
        let last = *shape.order.last().expect("a relation");
        let all: Vec<usize> = (0..self.rest.len()).collect();
        let mut unique = None;
        self.drive(env, &mut |t, b, cols, rows| {
            let Tables { joiner, kept, .. } = t;
            // one match each: no row becomes several
            if *unique.get_or_insert_with(|| joiner.is_unique()) {
                let found = joiner.gather(&cols, &rows);
                return self.emit(b, kept, &found, &all, env, push);
            }
            let mut w = Walk {
                join: self,
                driver: b,
                kept,
                at: vec![0; self.leaves.len()],
                found: vec![vec![]; self.leaves.len()],
                row: vec![Datum::Null; self.spec.width],
                env,
                push: &mut *push,
            };
            for &r in &rows {
                w.at[shape.root()] = r;
                if !w.check(shape.root())? {
                    continue;
                }
                joiner.start(&cols, r);
                if !joiner.expand(&mut w)? {
                    return Ok(false);
                }
            }
            if w.found[0].is_empty() { Ok(true) } else { self.emit(b, kept, &w.found, &self.spec.checks[last], env, w.push) }
        })
    }

    /// Hand on rows of the result, given by their numbers in each relation,
    /// for which some conditions are left to check
    fn emit(&self, driver: &Batch, kept: &[Vec<Option<Col>>], found: &[Vec<u32>], conds: &[usize], env: &Env, push: &mut Push) -> PgResult<bool> {
        let root = self.spec.shape.root();
        let part = |&(r, at): &(usize, usize)| if r == root { driver.cols[at].take(&found[r]) } else { kept[r][at].as_ref().expect("it is kept").take(&found[r]) };
        let mut b = Batch { len: found[root].len(), cols: self.out.iter().map(part).collect() };
        for &c in conds {
            if let Some(rows) = self.rest[c].select(&b, env)? {
                b = Batch { len: rows.len(), cols: b.cols.iter().map(|c| c.take(&rows)).collect() };
            }
            if b.len == 0 {
                return Ok(true);
            }
        }
        push(b)
    }

    /// The number of rows of the result (see `diamond::only_counts`)
    fn count(&self, env: &Env) -> PgResult<i64> {
        let mut total = 0i64;
        let mut unique = None;
        self.drive(env, &mut |t, _, cols, rows| {
            let over = || crate::exec::int_range(&DataType::Int8);
            if *unique.get_or_insert_with(|| t.joiner.is_unique()) {
                total = total.checked_add(rows.len() as i64).ok_or_else(over)?;
                return Ok(true);
            }
            for r in rows {
                t.joiner.start(&cols, r);
                let n = t.joiner.count().and_then(|n| i64::try_from(n).ok());
                total = n.and_then(|n| total.checked_add(n)).ok_or_else(over)?;
            }
            Ok(true)
        })?;
        Ok(total)
    }
}

/// Goes through the matches of a row of the driver
struct Walk<'a, 's> {
    join: &'a Join<'a>,
    driver: &'a Batch,
    kept: &'a [Vec<Option<Col>>],
    /// the row of each relation that is bound
    at: Vec<u32>,
    /// the rows of the result so far
    found: Vec<Vec<u32>>,
    /// for conditions that are checked before all relations are bound
    row: Row,
    env: &'a Env<'a>,
    push: &'a mut Push<'s>,
}

impl Consumer for Walk<'_, '_> {
    type Error = PgError;
    fn bind(&mut self, rel: usize, row: usize) {
        self.at[rel] = row as u32;
    }

    /// The conditions of the last relation are checked in batches (`emit`)
    fn check(&mut self, rel: usize) -> PgResult<bool> {
        let j = self.join;
        let shape = &j.spec.shape;
        if j.spec.checks[rel].is_empty() || shape.order.last() == Some(&rel) {
            return Ok(true);
        }
        for &c in &j.spec.checks[rel] {
            let e = &j.rest[c];
            for &(to, at) in &e.used {
                let (r, col) = j.out[at];
                let i = self.at[r] as usize;
                self.row[to] = if r == shape.root() { self.driver.cols[col].get(i) } else { self.kept[r][col].as_ref().expect("it is kept").get(i) };
            }
            if eval(&e.whole, &self.row, self.env.ctx, self.env.outer)? != Datum::Bool(true) {
                return Ok(false);
            }
        }
        Ok(true)
    }

    fn emit(&mut self) -> PgResult<bool> {
        self.found.iter_mut().zip(&self.at).for_each(|(f, &at)| f.push(at));
        if self.found[0].len() < BATCH {
            return Ok(true);
        }
        crate::interrupt::check_for_interrupts()?;
        let conds = &self.join.spec.checks[*self.join.spec.shape.order.last().expect("a relation")];
        let more = self.join.emit(self.driver, self.kept, &self.found, conds, self.env, self.push)?;
        self.found.iter_mut().for_each(Vec::clear);
        Ok(more)
    }
}

/// Run a plan that is covered
pub fn exec(p: &Plan, ctx: &ExecCtx, outer: Option<&Outer>, sink: &mut Sink) -> PgResult<bool> {
    let env = Env { ctx, outer };
    if let Plan::Agg { input, group_keys, aggs, .. } = p {
        for r in aggregate(input, group_keys, aggs, &env)? {
            if !sink(r)? {
                return Ok(false);
            }
        }
        return Ok(true);
    }
    build(p, None, &env)?.run(&env, true, &mut |b| {
        for i in 0..b.len {
            if !sink(b.cols.iter().map(|c| c.get(i)).collect())? {
                return Ok(false);
            }
        }
        Ok(true)
    })
}

// ----------------------------------------------------------------------
// Aggregates

/// The numbers of the values of a group key or a join key, from 1
enum Codes {
    New,
    /// `like`: a value that the integers stand for. `dense`: the numbers by
    /// value, from the least one, when no more are added
    Int { map: HashMap<i64, u32, Mix>, like: Datum, dense: Option<(i64, Vec<u32>)> },
    Text(HashMap<String, u32>),
    Any(BTreeMap<Key, u32>),
}

/// The number of NULL
const NULL: u32 = 0;
/// Of a value that is not known
const MISSING: u32 = u32::MAX;

fn as_ints(c: &Column) -> Option<Vec<i64>> {
    Some(match &c.values {
        Values::Bool(v) => v.iter().map(|&v| v.into()).collect(),
        Values::Int2(v) => v.iter().map(|&v| v.into()).collect(),
        Values::Int4(v) | Values::Date(v) => v.iter().map(|&v| v.into()).collect(),
        Values::Int8(v) | Values::Timestamp(v) | Values::TimestampTz(v) => v.to_vec(),
        _ => return None,
    })
}

impl Codes {
    /// The numbers of a batch of values; new values get one, or MISSING if
    /// only `known` ones count
    fn numbers(&mut self, c: &Col, len: usize, known: bool) -> Vec<u32> {
        fn number<K: std::hash::Hash + Eq, S: std::hash::BuildHasher>(m: &mut HashMap<K, u32, S>, k: K, known: bool) -> u32 {
            if known {
                return m.get(&k).copied().unwrap_or(MISSING);
            }
            let next = m.len() as u32 + 1;
            *m.entry(k).or_insert(next)
        }
        if let (Codes::New, Col::Fast(c)) = (&*self, c) {
            // (a column of NULLs does not tell what they are)
            let Some(first) = (0..len).find(|&i| c.is_valid(i)) else { return vec![NULL; len] };
            *self = match &c.values {
                Values::Text(_) => Codes::Text(HashMap::new()),
                Values::Float4(_) | Values::Float8(_) | Values::Decimal(..) => Codes::Any(BTreeMap::new()),
                _ => Codes::Int { map: HashMap::default(), like: value(c, first), dense: None },
            };
        }
        if let Codes::New = self {
            *self = Codes::Any(BTreeMap::new());
        }
        match (&mut *self, c) {
            (Codes::Int { map, dense, .. }, Col::Fast(c)) if as_ints(c).is_some() => {
                let v = as_ints(c).expect("just checked");
                if let (true, Some((least, dense))) = (known, dense) {
                    let at = |v: i64| dense.get(v.wrapping_sub(*least) as u64 as usize).copied().filter(|&n| n != NULL).unwrap_or(MISSING);
                    return match &c.valid {
                        None => v.into_iter().map(at).collect(),
                        Some(k) => v.into_iter().zip(k.iter()).map(|(v, &k)| if k { at(v) } else { NULL }).collect(),
                    };
                }
                // neighbors are often equal
                let mut last: Option<(i64, u32)> = None;
                (0..len)
                    .map(|i| {
                        if !c.is_valid(i) {
                            return NULL;
                        }
                        match last {
                            Some((l, n)) if l == v[i] => n,
                            _ => {
                                let n = number(map, v[i], known);
                                last = Some((v[i], n));
                                n
                            }
                        }
                    })
                    .collect()
            }
            (Codes::Text(m), Col::Fast(Column { values: Values::Text(v), valid })) => (0..len)
                .map(|i| {
                    if valid.as_ref().is_some_and(|k| !k[i]) {
                        return NULL;
                    }
                    let s = v.get(i);
                    match m.get(s) {
                        Some(&n) => n,
                        None => number(m, s.to_string(), known),
                    }
                })
                .collect(),
            (Codes::Any(m), c) => (0..len)
                .map(|i| {
                    let d = c.get(i);
                    if d.is_null() {
                        return NULL;
                    }
                    let k = Key(vec![d]);
                    if known {
                        return m.get(&k).copied().unwrap_or(MISSING);
                    }
                    let next = m.len() as u32 + 1;
                    *m.entry(k).or_insert(next)
                })
                .collect(),
            // values that did not come from the fast form
            (_, c) => {
                let old: Vec<(Datum, u32)> = match std::mem::replace(self, Codes::New) {
                    Codes::Int { map, like, .. } => map.into_iter().map(|(k, n)| (int_like(k, Some(&like)), n)).collect(),
                    Codes::Text(m) => m.into_iter().map(|(k, n)| (Datum::Text(k), n)).collect(),
                    Codes::New | Codes::Any(_) => unreachable!("done above"),
                };
                *self = Codes::Any(old.into_iter().map(|(d, n)| (Key(vec![d]), n)).collect());
                self.numbers(c, len, known)
            }
        }
    }

    /// The numbers that are given out
    fn all(&self) -> Vec<Id> {
        let n = match self {
            Codes::New => 0,
            Codes::Int { map, .. } => map.len(),
            Codes::Text(m) => m.len(),
            Codes::Any(m) => m.len(),
        };
        (1..=n as Id).collect()
    }

    /// Conditions that are true for the values with these numbers, on a
    /// column of a file: a list, or the least and the greatest one
    fn as_preds(&self, ids: &[Id], column: usize, kind: Kind, list: usize) -> Vec<Pred> {
        let mut has = vec![false; self.all().len() + 1];
        ids.iter().for_each(|&i| has[i as usize] = true);
        match self {
            Codes::Int { map, like, .. } => {
                let (lo, hi) = match (kind, like) {
                    (Kind::Int2, Datum::Int2(_) | Datum::Int4(_) | Datum::Int8(_)) => (i16::MIN as i64, i16::MAX as i64),
                    (Kind::Int4, Datum::Int2(_) | Datum::Int4(_) | Datum::Int8(_)) => (i32::MIN as i64, i32::MAX as i64),
                    (Kind::Int8, Datum::Int2(_) | Datum::Int4(_) | Datum::Int8(_)) => (i64::MIN, i64::MAX),
                    (Kind::Date, Datum::Date(_)) => (-(1 << 30), 1 << 30),
                    (Kind::Timestamp, Datum::Timestamp(_)) | (Kind::TimestampTz, Datum::TimestampTz(_)) => (-(1 << 62), 1 << 62),
                    _ => return vec![],
                };
                // (the column cannot have what is outside)
                let mut v: Vec<i64> = map.iter().filter(|x| has[*x.1 as usize]).map(|x| *x.0).collect();
                if !matches!(kind, Kind::Int2 | Kind::Int4) && v.iter().any(|v| !(lo..=hi).contains(v)) {
                    return vec![];
                }
                v.retain(|v| (lo..=hi).contains(v));
                if v.len() <= list {
                    v.sort_unstable();
                    return vec![Pred::In { column, values: v.into_iter().map(Value::Int).collect() }];
                }
                let end = |op, v: Option<&i64>| Pred::Cmp { column, op, value: Value::Int(*v.expect("not empty")) };
                vec![end(FileOp::Ge, v.iter().min()), end(FileOp::Le, v.iter().max())]
            }
            Codes::Text(m) if kind == Kind::Text && ids.len() <= list => {
                let mut v: Vec<&String> = m.iter().filter(|x| has[*x.1 as usize]).map(|x| x.0).collect();
                v.sort_unstable();
                vec![Pred::In { column, values: v.into_iter().cloned().map(Value::Text).collect() }]
            }
            _ => vec![],
        }
    }

    /// No more values are added: if the integers are close to each other,
    /// an array finds them faster than a hash table
    fn seal(&mut self) {
        let Codes::Int { map, dense, .. } = self else { return };
        let (Some(&least), Some(&most)) = (map.keys().min(), map.keys().max()) else { return };
        let span = most as i128 - least as i128 + 1;
        if span <= map.len() as i128 * 8 + 1024 {
            let mut v = vec![NULL; span as usize];
            map.iter().for_each(|(&k, &n)| v[(k as i128 - least as i128) as usize] = n);
            *dense = Some((least, v));
        }
    }
}

/// Numbers for the groups: each key's value gets a number, and so does each
/// pair of them
struct Groups {
    keys: Vec<Codes>,
    pairs: Vec<HashMap<u64, u32, Mix>>,
    /// the values of each group's keys
    first: Vec<Vec<Datum>>,
}

impl Groups {
    fn new(n: usize) -> Groups {
        Groups { keys: (0..n).map(|_| Codes::New).collect(), pairs: vec![HashMap::default(); n.saturating_sub(1)], first: vec![] }
    }

    /// The group of each row
    fn assign(&mut self, keys: &[Col], len: usize) -> Vec<u32> {
        let mut group = vec![0; len];
        for (k, c) in keys.iter().enumerate() {
            let code = self.keys[k].numbers(c, len, false);
            if k == 0 {
                group = code;
                continue;
            }
            let m = &mut self.pairs[k - 1];
            for (g, c) in group.iter_mut().zip(code) {
                let next = m.len() as u32;
                *g = *m.entry((*g as u64) << 32 | c as u64).or_insert(next);
            }
        }
        group
    }
}

/// The value that a key's integer stands for
fn int_like(v: i64, like: Option<&Datum>) -> Datum {
    match like {
        Some(Datum::Bool(_)) => Datum::Bool(v != 0),
        Some(Datum::Date(_)) => Datum::Date(v as i32),
        Some(Datum::Timestamp(_)) => Datum::Timestamp(v),
        Some(Datum::TimestampTz(_)) => Datum::TimestampTz(v),
        _ => Datum::Int8(v),
    }
}

/// What an aggregate keeps for each group
enum Acc {
    Count(Vec<i64>),
    /// sums of integers, and of how many
    Int(Vec<(i64, i128)>),
    /// of decimals; what did not fit is in the map
    Decimal(Vec<(i64, i128)>, u8, HashMap<u32, Numeric>),
    Float8(Vec<Option<f64>>),
    /// avg, variance and their relatives
    Floats(Vec<Accum>),
    /// min or max: the column that has the best values so far
    Best { larger: bool, vals: Vec<Option<Datum>>, ints: Vec<Option<i64>>, like: Option<Datum> },
    Any(Vec<PerGroup>),
}

struct Agg<'p> {
    spec: &'p AggSpec,
    args: Vec<Expr>,
    filter: Option<Expr>,
    acc: Acc,
}

fn float_overflow() -> PgError {
    crate::adt::float::float8_arith(crate::adt::float::ArithKind::Add, f64::MAX, f64::MAX).expect_err("an overflow")
}

impl Agg<'_> {
    fn new<'p>(spec: &'p AggSpec, l: &Layout, env: &Env) -> Agg<'p> {
        let args: Vec<Expr> = spec.args.iter().map(|e| Expr::new(e, l, env)).collect();
        let kind = args.first().and_then(|a| a.fast.as_ref()).map(|f| f.1);
        let acc = match (spec.def.transfn, kind) {
            ("int8inc" | "int8inc_any", _) => Acc::Count(vec![]),
            ("int2_sum" | "int4_sum" | "int2_avg_accum" | "int4_avg_accum" | "int8_avg_accum", Some(k)) if is_int(k) => Acc::Int(vec![]),
            ("numeric_avg_accum", Some(Kind::Decimal { scale, .. })) => Acc::Decimal(vec![], scale, HashMap::new()),
            ("float8pl", Some(Kind::Float8)) => Acc::Float8(vec![]),
            ("float8_accum", Some(Kind::Float8)) | ("float4_accum", Some(Kind::Float4)) => Acc::Floats(vec![]),
            (f, Some(_)) if f.ends_with("larger") || f.ends_with("smaller") => Acc::Best { larger: f.ends_with("larger"), vals: vec![], ints: vec![], like: None },
            _ => Acc::Any(vec![]),
        };
        Agg { filter: spec.filter.as_ref().map(|f| Expr::new(f, l, env)), spec, args, acc }
    }

    fn grow(&mut self, n: usize) {
        match &mut self.acc {
            Acc::Count(v) => v.resize(n, 0),
            Acc::Int(v) | Acc::Decimal(v, ..) => v.resize(n, (0, 0)),
            Acc::Float8(v) => v.resize(n, None),
            Acc::Floats(v) => v.resize_with(n, || Accum::from_array(&[0.0; 3])),
            Acc::Best { vals, ints, .. } => {
                vals.resize(n, None);
                ints.resize(n, None);
            }
            Acc::Any(v) => v.resize_with(n, || na::initialize(&self.spec.def)),
        }
    }

    fn add(&mut self, b: &Batch, groups: &[u32], env: &Env) -> PgResult<()> {
        // FILTER: the rows, and the groups they are in
        let picked = match &self.filter {
            Some(f) => f.select(b, env)?,
            None => None,
        };
        let own;
        let own_groups: Vec<u32>;
        let (b, groups) = match picked {
            None => (b, groups),
            Some(rows) => {
                own = Batch { len: rows.len(), cols: b.cols.iter().map(|c| c.take(&rows)).collect() };
                own_groups = rows.iter().map(|&i| groups[i as usize]).collect();
                (&own, own_groups.as_slice())
            }
        };
        let args = self.args.iter().map(|a| a.eval(b, env)).collect::<PgResult<Vec<Col>>>()?;
        if self.fast(&args, groups)? {
            return Ok(());
        }
        // as node_agg does it, from here on
        if !matches!(self.acc, Acc::Any(_)) {
            let acc = std::mem::replace(&mut self.acc, Acc::Any(vec![]));
            self.acc = Acc::Any(states(acc, self.spec));
        }
        let Acc::Any(states) = &mut self.acc else { unreachable!("just made") };
        for (i, &g) in groups.iter().enumerate() {
            let vals: Vec<Datum> = args.iter().map(|a| a.get(i)).collect();
            na::advance(&self.spec.def, &mut states[g as usize], &vals, &self.spec.arg_type)?;
        }
        Ok(())
    }

    /// False: nothing was done, the values are not of the expected kind
    fn fast(&mut self, args: &[Col], groups: &[u32]) -> PgResult<bool> {
        let col = match args.first() {
            Some(Col::Fast(c)) => Some(c),
            None => None,
            Some(Col::Any(v)) => {
                if let Acc::Count(n) = &mut self.acc {
                    groups.iter().zip(v).filter(|x| !x.1.is_null()).for_each(|(&g, _)| n[g as usize] += 1);
                    return Ok(true);
                }
                return Ok(false);
            }
        };
        fn each<T: Copy>(c: &Column, v: &[T], groups: &[u32], mut f: impl FnMut(usize, T)) {
            match &c.valid {
                None => groups.iter().zip(v).for_each(|(&g, &v)| f(g as usize, v)),
                Some(k) => groups.iter().zip(v).zip(k.iter()).filter(|x| *x.1).for_each(|((&g, &v), _)| f(g as usize, v)),
            }
        }
        match (&mut self.acc, col) {
            (Acc::Count(n), None) => groups.iter().for_each(|&g| n[g as usize] += 1),
            (Acc::Count(n), Some(c)) => match &c.valid {
                None => groups.iter().for_each(|&g| n[g as usize] += 1),
                Some(k) => groups.iter().zip(k.iter()).for_each(|(&g, &k)| n[g as usize] += k as i64),
            },
            (Acc::Int(s), Some(c)) => {
                let mut add = |g: usize, v: i64| {
                    s[g].0 += 1;
                    s[g].1 += v as i128;
                };
                match &c.values {
                    Values::Int2(v) => each(c, v, groups, |g, v| add(g, v.into())),
                    Values::Int4(v) => each(c, v, groups, |g, v| add(g, v.into())),
                    Values::Int8(v) => each(c, v, groups, add),
                    _ => return Ok(false),
                }
            }
            (Acc::Decimal(s, scale, over), Some(c)) => {
                let Values::Decimal(v, own) = &c.values else { return Ok(false) };
                if own != scale {
                    return Ok(false);
                }
                let mut failed = None;
                each(c, v, groups, |g, v| {
                    s[g].0 += 1;
                    match s[g].1.checked_add(v) {
                        Some(x) => s[g].1 = x,
                        None => {
                            let sum = over.entry(g as u32).or_insert_with(Numeric::zero);
                            match sum.add(&Numeric::from_unscaled(s[g].1, *scale as u32)) {
                                Ok(x) => *sum = x,
                                Err(e) => failed = Some(e),
                            }
                            s[g].1 = v;
                        }
                    }
                });
                if let Some(e) = failed {
                    return Err(e);
                }
            }
            (Acc::Float8(s), Some(c)) => {
                let Values::Float8(v) = &c.values else { return Ok(false) };
                let mut over = false;
                each(c, v, groups, |g, v| {
                    s[g] = Some(match s[g] {
                        None => v,
                        Some(x) => {
                            let r = x + v;
                            over |= r.is_infinite() && x.is_finite() && v.is_finite();
                            r
                        }
                    });
                });
                if over {
                    return Err(float_overflow());
                }
            }
            (Acc::Floats(s), Some(c)) => {
                let mut failed = Ok(());
                let mut add = |g: usize, v: f64| {
                    if failed.is_ok() {
                        failed = s[g].add(v);
                    }
                };
                match &c.values {
                    Values::Float4(v) => each(c, v, groups, |g, v| add(g, v.into())),
                    Values::Float8(v) => each(c, v, groups, add),
                    _ => return Ok(false),
                }
                failed?;
            }
            (Acc::Best { larger, vals, ints, like }, Some(c)) => {
                let larger = *larger;
                let mut int = |g: usize, v: i64| {
                    let s = &mut ints[g];
                    if s.is_none_or(|s| if larger { v > s } else { v < s }) {
                        *s = Some(v);
                    }
                };
                match &c.values {
                    Values::Int2(v) => each(c, v, groups, |g, v| int(g, v.into())),
                    Values::Int4(v) | Values::Date(v) => each(c, v, groups, |g, v| int(g, v.into())),
                    Values::Int8(v) | Values::Timestamp(v) | Values::TimestampTz(v) => each(c, v, groups, int),
                    // int4larger() and so on keep the input if both are equal
                    Values::Text(t) => {
                        for (i, &g) in groups.iter().enumerate().filter(|x| c.is_valid(x.0)) {
                            let s = &mut vals[g as usize];
                            let keep = matches!(s, Some(Datum::Text(s)) if if larger { s.as_str() >= t.get(i) } else { s.as_str() <= t.get(i) });
                            if !keep {
                                *s = Some(Datum::Text(t.get(i).to_string()));
                            }
                        }
                        return Ok(true);
                    }
                    _ => {
                        for (i, &g) in groups.iter().enumerate().filter(|x| c.is_valid(x.0)) {
                            let (s, d) = (&mut vals[g as usize], value(c, i));
                            let keep = s.as_ref().is_some_and(|s| compare_datums(s, &d) == if larger { Ordering::Greater } else { Ordering::Less });
                            if !keep {
                                *s = Some(d);
                            }
                        }
                        return Ok(true);
                    }
                }
                if like.is_none() {
                    *like = (0..groups.len()).find(|&i| c.is_valid(i)).map(|i| value(c, i));
                }
            }
            _ => return Ok(false),
        }
        Ok(true)
    }
}

/// The states of node_agg that the numbers stand for
fn states(acc: Acc, spec: &AggSpec) -> Vec<PerGroup> {
    let def = &spec.def;
    match acc {
        Acc::Count(v) => v.into_iter().map(|n| na::state_of(Some(Datum::Int8(n)))).collect(),
        Acc::Int(v) => v.into_iter().map(|(n, s)| na::int_sum_state(def, n, s)).collect(),
        Acc::Decimal(v, scale, over) => v
            .into_iter()
            .enumerate()
            .map(|(g, (n, s))| {
                let s = Numeric::from_unscaled(s, scale as u32);
                // (a sum of finite numbers has no other way to fail than size)
                let s = over.get(&(g as u32)).map_or(s.clone(), |o| o.add(&s).unwrap_or(s));
                na::numeric_sum_state(def, n, s)
            })
            .collect(),
        Acc::Float8(v) => v.into_iter().map(|v| na::state_of(v.map(Datum::Float8))).collect(),
        Acc::Floats(v) => v.into_iter().map(|a| na::float_state(&a)).collect(),
        Acc::Best { vals, ints, like, .. } => vals
            .into_iter()
            .zip(ints)
            .map(|(v, i)| {
                na::state_of(v.or(i.map(|i| match &like {
                    Some(Datum::Int2(_)) => Datum::Int2(i as i16),
                    Some(Datum::Int4(_)) => Datum::Int4(i as i32),
                    like => int_like(i, like.as_ref()),
                })))
            })
            .collect(),
        Acc::Any(v) => v,
    }
}

fn aggregate(input: &Plan, keys: &[BExpr], aggs: &[AggSpec], env: &Env) -> PgResult<Vec<Row>> {
    if keys.is_empty() && let Plan::DiamondJoin { tree, spec } = input && crate::diamond::only_counts(spec, aggs, env.ctx) {
        let n = Join::build(tree, spec, Some(BTreeSet::new()), env)?.0.count(env)?;
        return Ok(vec![vec![Datum::Int8(n); aggs.len()]]);
    }
    let need = uses(keys.iter().chain(aggs.iter().flat_map(|a| a.args.iter().chain(&a.filter))));
    let input = build(input, need, env)?;
    let keys: Vec<Expr> = keys.iter().map(|k| Expr::new(k, &input.layout, env)).collect();
    let mut aggs: Vec<Agg> = aggs.iter().map(|a| Agg::new(a, &input.layout, env)).collect();
    let mut groups = Groups::new(keys.len());
    // for one key, the numbers of its values are not dense from 0: NULL is 0
    let mut seen: Vec<bool> = vec![];
    if keys.is_empty() {
        // plain aggregation has its one group even without a row
        groups.first.push(vec![]);
        seen.push(true);
        aggs.iter_mut().for_each(|a| a.grow(1));
    }
    input.run(env, false, &mut |b| {
        let vals = keys.iter().map(|k| k.eval(&b, env)).collect::<PgResult<Vec<Col>>>()?;
        let group = groups.assign(&vals, b.len);
        if !keys.is_empty() {
            let n = group.iter().max().map_or(0, |&m| m as usize + 1);
            if n > seen.len() {
                seen.resize(n, false);
                groups.first.resize(n, vec![]);
                aggs.iter_mut().for_each(|a| a.grow(n));
            }
            for (i, &g) in group.iter().enumerate() {
                if !seen[g as usize] {
                    seen[g as usize] = true;
                    groups.first[g as usize] = vals.iter().map(|v| v.get(i)).collect();
                }
            }
        }
        for a in &mut aggs {
            a.add(&b, &group, env)?;
        }
        Ok(true)
    })?;
    let mut order: Vec<(Key, usize)> = groups.first.into_iter().enumerate().filter(|(g, _)| seen[*g]).map(|(g, k)| (Key(k), g)).collect();
    // the order in which exec_agg() gives its groups
    order.sort_by(|a, b| a.0.cmp(&b.0));
    let states: Vec<(Vec<PerGroup>, &AggSpec)> = aggs.into_iter().map(|a| (states(a.acc, a.spec), a.spec)).collect();
    let mut out = Vec::with_capacity(order.len());
    for (Key(mut row), g) in order {
        for (s, spec) in &states {
            row.push(na::finalize(&spec.def, &s[g], &spec.arg_type)?);
        }
        out.push(row);
    }
    Ok(out)
}
