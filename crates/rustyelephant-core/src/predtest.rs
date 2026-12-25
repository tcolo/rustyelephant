//! optimizer/util/predtest.c: does the truth of some conditions imply that
//! a predicate is true? (Strong implication: predicate_implied_by() with
//! weak = false.) Answers "no" when it cannot tell.
//!
//! Portions Copyright (c) 1996-2026, PostgreSQL Global Development Group
//! Portions Copyright (c) 1994, Regents of the University of California

use crate::plan::{BExpr, CmpOp, ScalarFunc};
use crate::types::{DataType, Datum, compare_datums};
use std::cmp::Ordering;

/// MAX_SAOP_ARRAY_SIZE
const MAX_ARRAY: usize = 100;

enum Class<'a> {
    And(Vec<std::borrow::Cow<'a, BExpr>>),
    Or(Vec<std::borrow::Cow<'a, BExpr>>),
    Atom,
}

/// Do the `clauses` together imply every one of the `predicates`?
pub fn implied_by(predicates: &[BExpr], clauses: &[&BExpr]) -> bool {
    predicates.iter().all(|p| list_implies(clauses, p))
}

/// An AND list as the clause
fn list_implies(clauses: &[&BExpr], pred: &BExpr) -> bool {
    match classify(pred) {
        Class::And(items) => items.iter().all(|p| list_implies(clauses, p)),
        Class::Or(items) => items.iter().any(|p| list_implies(clauses, p)) || clauses.iter().any(|c| implies(c, pred)),
        Class::Atom => clauses.iter().any(|c| implies(c, pred)),
    }
}

/// predicate_implied_by_recurse()
fn implies(clause: &BExpr, pred: &BExpr) -> bool {
    match (classify(clause), classify(pred)) {
        (Class::And(_), Class::And(p)) => p.iter().all(|p| implies(clause, p)),
        (Class::And(c), Class::Or(p)) => p.iter().any(|p| implies(clause, p)) || c.iter().any(|c| implies(c, pred)),
        (Class::And(c), Class::Atom) => c.iter().any(|c| implies(c, pred)),
        (Class::Or(c), Class::Or(p)) => c.iter().all(|c| p.iter().any(|p| implies(c, p))),
        (Class::Or(c), _) => c.iter().all(|c| implies(c, pred)),
        (Class::Atom, Class::And(p)) => p.iter().all(|p| implies(clause, p)),
        (Class::Atom, Class::Or(p)) => p.iter().any(|p| implies(clause, p)),
        (Class::Atom, Class::Atom) => simple(clause, pred),
    }
}

/// predicate_classify()
fn classify(e: &BExpr) -> Class<'_> {
    use std::borrow::Cow::{Borrowed, Owned};
    let each = |x: &BExpr, items: Vec<BExpr>, op: CmpOp| items.into_iter().map(|v| Owned(BExpr::Cmp { op, left: Box::new(x.clone()), right: Box::new(v) })).collect::<Vec<_>>();
    match e.bare() {
        BExpr::And(a, b) => Class::And(vec![Borrowed(a), Borrowed(b)]),
        BExpr::Or(a, b) => Class::Or(vec![Borrowed(a), Borrowed(b)]),
        BExpr::InList { expr, list, negated } if list.len() <= MAX_ARRAY => {
            if *negated { Class::And(each(expr, list.clone(), CmpOp::Ne)) } else { Class::Or(each(expr, list.clone(), CmpOp::Eq)) }
        }
        BExpr::ScalarArrayOp { op, left, right, all } => {
            let items: Vec<BExpr> = match &**right {
                BExpr::Const(Datum::Array(a)) if a.items.len() <= MAX_ARRAY => a.items.iter().cloned().map(BExpr::Const).collect(),
                BExpr::ArrayCons { items, elem } if items.len() <= MAX_ARRAY && !matches!(elem, DataType::Array(_)) => items.clone(),
                _ => return Class::Atom,
            };
            if *all { Class::And(each(left, items, *op)) } else { Class::Or(each(left, items, *op)) }
        }
        _ => Class::Atom,
    }
}

/// predicate_implied_by_simple_clause()
fn simple(clause: &BExpr, pred: &BExpr) -> bool {
    let (clause, pred) = (clause.bare(), pred.bare());
    if clause == pred {
        return true;
    }
    if let BExpr::IsNull { expr, negated: true } = pred
        && strict_for(clause, expr, true)
    {
        return true;
    }
    operators(clause, pred)
}

/// Casts that change neither the order of the values nor which are NULL
/// (RelabelType, and the wider integers of cross-type operators)
fn core(e: &BExpr) -> &BExpr {
    match e {
        BExpr::Cast { expr, from, to, .. } if crate::optimizer::keeps_order(from, to) => core(expr),
        e => e,
    }
}

/// clause_is_strict_for(): is the clause NULL (or, `allow_false`, not true)
/// if the expression is NULL?
pub(crate) fn strict_for(clause: &BExpr, sub: &BExpr, allow_false: bool) -> bool {
    let (clause, sub) = (core(clause.bare()), core(sub));
    if clause == sub {
        return true;
    }
    let any = |v: &[&BExpr]| v.iter().any(|e| strict_for(e, sub, false));
    match clause {
        BExpr::Arith { left, right, .. } | BExpr::Cmp { left, right, .. } => any(&[left, right]),
        BExpr::Concat(a, b) => any(&[a, b]),
        BExpr::Like { expr, pattern, .. } | BExpr::Regex { expr, pattern, .. } => any(&[expr, pattern]),
        BExpr::Neg { expr, .. } | BExpr::Cast { expr, .. } => any(&[expr]),
        BExpr::Func { func: ScalarFunc::Lower | ScalarFunc::Upper | ScalarFunc::Length | ScalarFunc::Abs, args, .. } => any(&args.iter().collect::<Vec<_>>()),
        BExpr::UserFn { call, args } => call.func.strict && !call.func.retset && any(&args.iter().collect::<Vec<_>>()),
        // (with an empty list, which only an array can be, it is false)
        BExpr::InList { expr, list, .. } => !list.is_empty() && any(&[expr]),
        BExpr::ScalarArrayOp { left, right, all, .. } => {
            let filled = match &**right {
                BExpr::Const(Datum::Array(a)) => !a.items.is_empty(),
                BExpr::ArrayCons { items, .. } => !items.is_empty(),
                _ => false,
            };
            any(&[left]) && (filled || allow_false && !all) || any(&[right])
        }
        BExpr::Const(d) => d.is_null(),
        _ => false,
    }
}

pub(crate) fn commuted(op: CmpOp) -> CmpOp {
    match op {
        CmpOp::Lt => CmpOp::Gt,
        CmpOp::Le => CmpOp::Ge,
        CmpOp::Gt => CmpOp::Lt,
        CmpOp::Ge => CmpOp::Le,
        o => o,
    }
}

fn holds(op: CmpOp, o: Ordering) -> bool {
    match op {
        CmpOp::Eq => o == Ordering::Equal,
        CmpOp::Ne => o != Ordering::Equal,
        CmpOp::Lt => o == Ordering::Less,
        CmpOp::Le => o != Ordering::Greater,
        CmpOp::Gt => o == Ordering::Greater,
        CmpOp::Ge => o != Ordering::Less,
    }
}

/// RC_implies_table
fn same_operands(clause: CmpOp, pred: CmpOp) -> bool {
    use CmpOp::*;
    matches!((clause, pred), (Lt, Lt | Le | Ne) | (Le, Le) | (Eq, Le | Eq | Ge) | (Ge, Ge) | (Gt, Ge | Gt | Ne) | (Ne, Ne))
}

/// RC_implic_table: the test on "predicate's constant op clause's constant"
fn test_op(clause: CmpOp, pred: CmpOp) -> Option<CmpOp> {
    use CmpOp::*;
    Some(match (clause, pred) {
        (Lt, Lt | Le | Ne) => Ge,
        (Le, Lt | Ne) => Gt,
        (Le, Le) => Ge,
        (Eq, Lt) => Gt,
        (Eq, Le) => Ge,
        (Eq, Eq) => Eq,
        (Eq, Ge) => Le,
        (Eq, Gt) => Lt,
        (Eq, Ne) => Ne,
        (Ge, Ge) => Le,
        (Ge, Gt | Ne) => Lt,
        (Gt, Ge | Gt | Ne) => Le,
        (Ne, Ne) => Eq,
        _ => return None,
    })
}

/// operator_predicate_proof()
fn operators(clause: &BExpr, pred: &BExpr) -> bool {
    let (BExpr::Cmp { op: c, left: cl, right: cr }, BExpr::Cmp { op: p, left: pl, right: pr }) = (clause, pred) else { return false };
    let same = |a: &BExpr, b: &BExpr| core(a) == core(b);
    if same(pl, cl) && same(pr, cr) {
        return same_operands(*c, *p);
    }
    if same(pl, cr) && same(pr, cl) {
        return same_operands(*c, commuted(*p));
    }
    let (c, cconst, p, pconst) = if same(pl, cl) {
        (*c, cr, *p, pr)
    } else if same(pr, cr) {
        (commuted(*c), cl, commuted(*p), pl)
    } else if same(pl, cr) {
        (commuted(*c), cl, *p, pr)
    } else if same(pr, cl) {
        (*c, cr, commuted(*p), pl)
    } else {
        return false;
    };
    let (Some(a), Some(b), Some(test)) = (value(pconst), value(cconst), test_op(c, p)) else { return false };
    // a clause with a NULL constant is never true
    if b.is_null() {
        return true;
    }
    if a.is_null() || !comparable(&a, &b) {
        return false;
    }
    holds(test, compare_datums(&a, &b))
}

fn value(e: &BExpr) -> Option<Datum> {
    match crate::optimizer::constant(e) {
        BExpr::Const(d) => Some(d),
        _ => None,
    }
}

fn comparable(a: &Datum, b: &Datum) -> bool {
    let number = |d: &Datum| matches!(d, Datum::Int2(_) | Datum::Int4(_) | Datum::Int8(_));
    std::mem::discriminant(a) == std::mem::discriminant(b) || number(a) && number(b)
}
