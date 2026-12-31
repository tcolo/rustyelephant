//! eval_const_expressions(), as far as it depends on what can be NULL:
//! ported from PostgreSQL's optimizer/util/clauses.c.
//!
//! Portions Copyright (c) 1996-2026, PostgreSQL Global Development Group
//! Portions Copyright (c) 1994, Regents of the University of California

use crate::catalog::Catalog;
use crate::optimizer::{constant, has_volatile, key_core};
use crate::plan::*;
use crate::types::{DataType, Datum};

/// Which columns of the row cannot be NULL
pub(crate) type Known<'a> = &'a dyn Fn(usize) -> bool;

fn boolean(v: bool) -> BExpr {
    BExpr::Const(Datum::Bool(v))
}

fn is(e: &BExpr, v: bool) -> bool {
    *e == BExpr::Const(Datum::Bool(v))
}

fn is_null(e: &BExpr) -> bool {
    match e {
        BExpr::Const(d) => d.is_null(),
        BExpr::Cast { expr, .. } => is_null(expr),
        _ => false,
    }
}

/// Is a cast only another name for the type (RelabelType)?
fn relabels(from: &DataType, to: &DataType) -> bool {
    let bare = |t: &DataType| match t {
        DataType::Varchar(_) => DataType::Varchar(None),
        t => t.clone(),
    };
    match to {
        DataType::Varchar(Some(_)) | DataType::Char(_) | DataType::Numeric(Some(_)) => from == to,
        _ => bare(from) == bare(to) || (from.is_integer() && *to == DataType::Oid && from.oid() == 23) || crate::pgcat::parse_coerce::is_binary_coercible(from.oid(), to.oid()),
    }
}

/// expr_is_nonnullable()
pub(crate) fn nonnull(e: &BExpr, known: Known) -> bool {
    match e {
        BExpr::Column(c) => known(*c),
        BExpr::Const(d) => !d.is_null(),
        BExpr::Func { func: ScalarFunc::Coalesce | ScalarFunc::Greatest | ScalarFunc::Least, args, .. } => args.iter().any(|a| nonnull(a, known)),
        BExpr::Case { whens, else_expr: Some(x) } => nonnull(x, known) && whens.iter().all(|w| nonnull(&w.1, known)),
        BExpr::ArrayCons { .. } | BExpr::IsNull { .. } | BExpr::RowIsNull { .. } | BExpr::IsBool { .. } => true,
        BExpr::Cast { expr, from, to, .. } => relabels(from, to) && nonnull(expr, known),
        BExpr::Secure { expr, .. } => nonnull(expr, known),
        _ => false,
    }
}

fn both(a: BExpr, b: BExpr) -> BExpr {
    if is(&a, false) || is(&b, false) {
        boolean(false)
    } else if is(&a, true) {
        b
    } else if is(&b, true) {
        a
    } else {
        BExpr::And(Box::new(a), Box::new(b))
    }
}

/// eval_const_expressions() of tests for NULL, and of AND, OR and NOT
pub(crate) fn fold(e: &BExpr, known: Known) -> BExpr {
    e.transform(&mut |e| {
        let f = |e: &BExpr| fold(e, known);
        Some(match e {
            BExpr::And(a, b) => both(f(a), f(b)),
            BExpr::Or(a, b) => match (f(a), f(b)) {
                (a, b) if is(&a, true) || is(&b, true) => boolean(true),
                (a, b) if is(&a, false) => b,
                (a, b) if is(&b, false) => a,
                (a, b) => BExpr::Or(Box::new(a), Box::new(b)),
            },
            BExpr::Not(x) => match f(x) {
                BExpr::Const(Datum::Bool(b)) => boolean(!b),
                x => BExpr::Not(Box::new(x)),
            },
            BExpr::IsNull { expr, negated } => match f(expr) {
                BExpr::Const(d) => boolean(d.is_null() != *negated),
                x if nonnull(&x, known) => boolean(*negated),
                x => BExpr::IsNull { expr: Box::new(x), negated: *negated },
            },
            BExpr::IsBool { expr, value, negated } => match f(expr) {
                BExpr::Const(d) => boolean((d == value.map_or(Datum::Null, Datum::Bool)) != *negated),
                x if nonnull(&x, known) => match value {
                    None => boolean(*negated),
                    Some(v) if v != negated => x,
                    Some(_) => BExpr::Not(Box::new(x)),
                },
                x => BExpr::IsBool { expr: Box::new(x), value: *value, negated: *negated },
            },
            BExpr::IsDistinct { left, right, negated } => {
                let (l, r) = (f(left), f(right));
                let new = BExpr::IsDistinct { left: Box::new(l.clone()), right: Box::new(r.clone()), negated: *negated };
                if let c @ BExpr::Const(_) = constant(&new) {
                    return Some(c);
                }
                let consts = matches!(l, BExpr::Const(_)) && matches!(r, BExpr::Const(_));
                let ok = |x: &BExpr| is_null(x) || nonnull(x, known);
                match (is_null(&l), is_null(&r)) {
                    _ if consts => new,
                    (false, false) if ok(&l) && ok(&r) => BExpr::Cmp { op: if *negated { CmpOp::Eq } else { CmpOp::Ne }, left: Box::new(l), right: Box::new(r) },
                    (true, true) => boolean(*negated),
                    (true, _) | (_, true) => {
                        let x = if is_null(&l) { r } else { l };
                        // (also of a row: it is the value that is tested)
                        if nonnull(&x, known) { boolean(!*negated) } else { BExpr::IsNull { expr: Box::new(x), negated: !*negated } }
                    }
                    _ => new,
                }
            }
            BExpr::Func { func: ScalarFunc::Coalesce, args, ty } => {
                let mut new = Vec::new();
                for a in args {
                    let a = f(a);
                    if is_null(&a) {
                        continue;
                    }
                    let last = nonnull(&a, known);
                    new.push(a);
                    if last {
                        break;
                    }
                }
                match new.len() {
                    0 => BExpr::Cast { expr: Box::new(BExpr::Const(Datum::Null)), from: ty.clone(), to: ty.clone(), explicit: false },
                    1 => new.remove(0),
                    _ => BExpr::Func { func: ScalarFunc::Coalesce, args: new, ty: ty.clone() },
                }
            }
            BExpr::Case { whens, else_expr } => {
                let mut new = Vec::new();
                let mut last = else_expr.as_ref().map(|x| f(x));
                for (c, x) in whens {
                    match f(c) {
                        BExpr::Const(Datum::Bool(false) | Datum::Null) => {}
                        // (those after it are never looked at)
                        BExpr::Const(Datum::Bool(true)) => {
                            last = Some(f(x));
                            break;
                        }
                        c => new.push((c, f(x))),
                    }
                }
                if new.len() == whens.len() {
                    return None;
                }
                match (new.is_empty(), last) {
                    (true, last) => last.unwrap_or(BExpr::Const(Datum::Null)),
                    (false, last) => BExpr::Case { whens: new, else_expr: last.map(Box::new) },
                }
            }
            _ => return None,
        })
    })
}

/// What fold() gives for a condition: NULL and false are the same there
pub(crate) fn qual(e: &BExpr, known: Known) -> BExpr {
    match fold(e, known) {
        BExpr::Const(Datum::Null) => boolean(false),
        BExpr::And(a, b) => both(qual(&a, known), qual(&b, known)),
        // process_equivalence(): what equals itself is not NULL
        BExpr::Cmp { op: CmpOp::Eq, left, right } if key_core(&left) == key_core(&right) && !has_volatile(&left) && !matches!(key_core(&left), BExpr::Row(..) | BExpr::Const(_)) => {
            let x = key_core(&left).clone();
            if nonnull(&x, known) { boolean(true) } else { BExpr::IsNull { expr: Box::new(x), negated: true } }
        }
        e => e,
    }
}

/// The NOT NULL columns of a relation in FROM
pub(crate) fn not_null_columns(input: &Plan, cat: &Catalog) -> Vec<bool> {
    let rel = match input {
        Plan::SeqScan { rel, .. } | Plan::IndexScan { rel, .. } => rel,
        Plan::Append(a) => &a.rel,
        Plan::Filter { input, .. } | Plan::OneTimeFilter { input, .. } => return not_null_columns(input, cat),
        Plan::NestLoop { join, left, right, left_width, right_width, .. } => {
            let side = |p: &Plan, width: usize, nulled: bool| {
                let mut c = if nulled { vec![] } else { not_null_columns(p, cat) };
                c.resize(width, false);
                c
            };
            let mut c = side(left, *left_width, matches!(join, JoinType::Right | JoinType::Full | JoinType::RightSemi | JoinType::RightAnti));
            c.extend(side(right, *right_width, !matches!(join, JoinType::Inner | JoinType::Right)));
            return c;
        }
        _ => return vec![],
    };
    let Some(t) = (if rel.system || rel.cte { None } else { cat.tables.get(&rel.name) }) else { return vec![] };
    // (the tables below have it only if they inherit it)
    let below = matches!(input, Plan::Append(_));
    t.columns.iter().map(|c| c.never_null() && !(below && c.inh.no_inherit)).collect()
}
