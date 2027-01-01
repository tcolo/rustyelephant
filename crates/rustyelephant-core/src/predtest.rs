//! optimizer/util/predtest.c: does the truth of some conditions imply that
//! a predicate is true, or refute it? Answers "no" when it cannot tell.
//!
//! Strong implication: if the clause is true, the predicate is. Weak: if the
//! clause is not false, the predicate is not, either. Strong refutation: if
//! the clause is true, the predicate is false. Weak: it is not true.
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

/// predicate_refuted_by(): do the `clauses` together refute the `predicates`,
/// taken together?
pub fn refuted_by(predicates: &[BExpr], clauses: &[BExpr], weak: bool) -> bool {
    let all = |v: &[BExpr]| crate::optimizer::and_all(v.to_vec());
    let (Some(p), Some(c)) = (all(predicates), all(clauses)) else { return false };
    refutes(&c, &p, weak)
}

/// extract_not_arg(): what is not true if this is
fn not_arg(e: &BExpr) -> Option<&BExpr> {
    match e.bare() {
        BExpr::Not(x) => Some(x),
        BExpr::IsBool { expr, value: Some(true), negated: true } | BExpr::IsBool { expr, value: Some(false) | None, negated: false } => Some(expr),
        _ => None,
    }
}

/// extract_strong_not_arg(): what is false if this is true
fn strong_not_arg(e: &BExpr) -> Option<&BExpr> {
    match e.bare() {
        BExpr::Not(x) | BExpr::IsBool { expr: x, value: Some(false), negated: false } => Some(x),
        _ => None,
    }
}

/// predicate_refuted_by_recurse()
fn refutes(clause: &BExpr, pred: &BExpr, weak: bool) -> bool {
    match (classify(clause), classify(pred)) {
        (Class::And(c), Class::And(p)) => p.iter().any(|p| refutes(clause, p, weak)) || c.iter().any(|c| refutes(c, pred, weak)),
        (Class::And(_) | Class::Or(_), Class::Or(p)) => p.iter().all(|p| refutes(clause, p, weak)),
        (Class::And(c), Class::Atom) => not_arg(pred).is_some_and(|n| implies(clause, n, false)) || c.iter().any(|c| refutes(c, pred, weak)),
        (Class::Or(c), Class::And(p)) => c.iter().all(|c| p.iter().any(|p| refutes(c, p, weak))),
        (Class::Or(c), Class::Atom) => not_arg(pred).is_some_and(|n| implies(clause, n, false)) || c.iter().all(|c| refutes(c, pred, weak)),
        (Class::Atom, p) => {
            // (if the predicate implies A, and this is NOT A)
            strong_not_arg(clause).is_some_and(|n| implies(pred, n, !weak))
                || match p {
                    Class::And(p) => p.iter().any(|p| refutes(clause, p, weak)),
                    Class::Or(p) => p.iter().all(|p| refutes(clause, p, weak)),
                    Class::Atom => not_arg(pred).is_some_and(|n| implies(clause, n, false)) || refutes_simply(clause, pred, weak),
                }
        }
    }
}

/// predicate_refuted_by_simple_clause()
fn refutes_simply(clause: &BExpr, pred: &BExpr, weak: bool) -> bool {
    let (clause, pred) = (clause.bare(), pred.bare());
    if clause == pred {
        return false;
    }
    match (clause, pred) {
        (BExpr::IsNull { expr: a, negated: x }, BExpr::IsNull { expr: b, negated: y }) if a == b && x != y => true,
        (BExpr::IsNull { expr, negated: false }, p) => weak && strict_for(p, expr, true),
        (c, BExpr::IsNull { expr, negated: false }) => strict_for(c, expr, true),
        (_, BExpr::IsNull { .. }) => false,
        _ => operators(clause, pred, true, weak),
    }
}

/// An AND list as the clause
fn list_implies(clauses: &[&BExpr], pred: &BExpr) -> bool {
    match classify(pred) {
        Class::And(items) => items.iter().all(|p| list_implies(clauses, p)),
        Class::Or(items) => items.iter().any(|p| list_implies(clauses, p)) || clauses.iter().any(|c| implies(c, pred, false)),
        Class::Atom => clauses.iter().any(|c| implies(c, pred, false)),
    }
}

/// predicate_implied_by_recurse()
fn implies(clause: &BExpr, pred: &BExpr, weak: bool) -> bool {
    match (classify(clause), classify(pred)) {
        (Class::And(_), Class::And(p)) => p.iter().all(|p| implies(clause, p, weak)),
        (Class::And(c), Class::Or(p)) => p.iter().any(|p| implies(clause, p, weak)) || c.iter().any(|c| implies(c, pred, weak)),
        (Class::And(c), Class::Atom) => c.iter().any(|c| implies(c, pred, weak)),
        (Class::Or(c), Class::Or(p)) => c.iter().all(|c| p.iter().any(|p| implies(c, p, weak))),
        (Class::Or(c), _) => c.iter().all(|c| implies(c, pred, weak)),
        (Class::Atom, Class::And(p)) => p.iter().all(|p| implies(clause, p, weak)),
        (Class::Atom, Class::Or(p)) => p.iter().any(|p| implies(clause, p, weak)),
        (Class::Atom, Class::Atom) => simple(clause, pred, weak),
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
fn simple(clause: &BExpr, pred: &BExpr, weak: bool) -> bool {
    let (clause, pred) = (clause.bare(), pred.bare());
    if clause == pred {
        return true;
    }
    if !weak
        && let BExpr::IsNull { expr, negated: true } = pred
        && strict_for(clause, expr, true)
    {
        return true;
    }
    operators(clause, pred, false, weak)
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
        // (find_nonnullable_rels(): these are false then)
        BExpr::IsNull { expr, negated: true } => allow_false && strict_for(expr, sub, false),
        BExpr::IsBool { expr, value: Some(_), negated: false } => allow_false && strict_for(expr, sub, false),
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

/// RC_refutes_table
fn same_operands_refute(clause: CmpOp, pred: CmpOp) -> bool {
    use CmpOp::*;
    matches!((clause, pred), (Lt, Eq | Ge | Gt) | (Le, Gt) | (Eq, Lt | Gt | Ne) | (Ge, Lt) | (Gt, Lt | Le | Eq) | (Ne, Eq))
}

/// RC_refute_table
fn refuting_op(clause: CmpOp, pred: CmpOp) -> Option<CmpOp> {
    use CmpOp::*;
    Some(match (clause, pred) {
        (Lt, Eq | Ge | Gt) | (Le, Gt) | (Eq, Gt) => Ge,
        (Le, Eq | Ge) | (Eq, Ge) => Gt,
        (Eq, Lt) | (Ge, Lt) | (Gt, Lt | Le | Eq) => Le,
        (Eq, Le) | (Ge, Le | Eq) => Lt,
        (Eq, Eq) => Ne,
        (Eq, Ne) | (Ne, Eq) => Eq,
        _ => return None,
    })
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
fn operators(clause: &BExpr, pred: &BExpr, refute: bool, weak: bool) -> bool {
    let same_operands = if refute { same_operands_refute } else { same_operands };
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
    if let (Some(a), Some(b)) = (value(pconst), value(cconst))
        && (a.is_null() || b.is_null())
    {
        // a clause with a NULL constant is never true, nor is it false
        return if b.is_null() { !weak || refute || a.is_null() } else { weak };
    }
    let (Some(a), Some(b), Some(test)) = (value(pconst), value(cconst), if refute { refuting_op(c, p) } else { test_op(c, p) }) else { return false };
    if !comparable(&a, &b) {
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
