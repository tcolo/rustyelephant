//! Tables that cannot have rows for a query, because of its conditions
//! alone or with their CHECK, NOT NULL and partition constraints
//! (constraint_exclusion): optimizer/util/plancat.c.
//!
//! Portions Copyright (c) 1996-2026, PostgreSQL Global Development Group
//! Portions Copyright (c) 1994, Regents of the University of California

use crate::analyze::SessionInfo;
use crate::catalog::{Catalog, Table};
use crate::optimizer::{self, Settings, conjuncts};
use crate::plan::{BExpr, Plan, ScalarFunc};
use crate::predtest::refuted_by;
use crate::types::{DataType, Datum};

/// constraint_exclusion
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub enum Exclusion {
    Off,
    /// only tables that inherit, and partitions, below their parents
    #[default]
    Partition,
    On,
}

/// contain_mutable_functions(), for what the proofs look at: is the value of
/// the expression the same whenever it is computed?
fn is_lasting(e: &BExpr) -> bool {
    fn plain(t: &DataType) -> bool {
        match t {
            DataType::Array(e) => plain(e),
            DataType::Text | DataType::Varchar(_) | DataType::Char(_) | DataType::Numeric(_) | DataType::Bool | DataType::Float4 | DataType::Float8 => true,
            t => t.is_integer(),
        }
    }
    let mut lasting = true;
    e.transform(&mut |x| {
        lasting &= match x {
            BExpr::Column(_) | BExpr::Const(_) | BExpr::Param(_) | BExpr::OuterColumn { .. } | BExpr::TableOid | BExpr::Ctid => true,
            BExpr::And(..) | BExpr::Or(..) | BExpr::Not(_) | BExpr::IsNull { .. } | BExpr::IsBool { .. } | BExpr::IsDistinct { .. } | BExpr::Cmp { .. } => true,
            BExpr::InList { .. } | BExpr::ScalarArrayOp { .. } | BExpr::ArrayCons { .. } | BExpr::Secure { .. } | BExpr::Like { .. } | BExpr::Regex { .. } => true,
            BExpr::Arith { ty, .. } | BExpr::Neg { ty, .. } => plain(ty),
            BExpr::Cast { from, to, .. } => from == to || plain(from) && plain(to) || optimizer::keeps_order(from, to),
            BExpr::Func { func: ScalarFunc::Lower | ScalarFunc::Upper | ScalarFunc::Length | ScalarFunc::Abs | ScalarFunc::Coalesce, .. } => true,
            BExpr::UserFn { call, .. } => call.func.volatile == 'i',
            _ => false,
        };
        None
    });
    lasting
}

/// get_relation_constraints()
fn constraints(cat: &Catalog, t: &Table, scan: &Plan, s: &Settings, partition: bool) -> Vec<BExpr> {
    let info = SessionInfo::default();
    let mut all: Vec<BExpr> = Vec::new();
    if t.checks.iter().any(|c| c.enforced && !c.not_valid)
        && let Ok(rules) = crate::ri::compile_checks(cat, &info, t)
    {
        let valid = |name: &str| t.checks.iter().any(|c| c.name == name && !c.not_valid);
        all.extend(rules.checks.into_iter().filter(|c| valid(&c.0)).map(|c| c.1));
    }
    if partition {
        all.extend(crate::partition::constraint(cat, &info, t));
    }
    let tidy = |e: BExpr| optimizer::expr(optimizer::null_tests(optimizer::simplify_check(e), scan, cat), cat, s);
    let mut all: Vec<BExpr> = all.into_iter().map(tidy).flat_map(|e| conjuncts(&e).into_iter().cloned().collect::<Vec<_>>()).collect();
    all.extend((0..t.columns.len()).filter(|c| t.columns[*c].not_null && !t.columns[*c].inh.not_valid).map(|c| BExpr::IsNull { expr: Box::new(BExpr::Column(c)), negated: true }));
    all
}

/// relation_excluded_by_constraints(): the table is scanned with these
/// conditions, on its own or (`member`) for a table that it inherits from
pub fn is_excluded(cat: &Catalog, s: &Settings, scan: &Plan, quals: &[BExpr], member: bool) -> bool {
    let Plan::SeqScan { table, .. } = scan else { return false };
    if quals.is_empty() || s.exclusion == Exclusion::Off || s.exclusion == Exclusion::Partition && !member {
        return false;
    }
    let Some(t) = cat.scanned(table) else { return false };
    let quals: Vec<BExpr> = quals.iter().flat_map(conjuncts).cloned().collect();
    if quals.iter().any(|q| matches!(q.bare(), BExpr::Const(Datum::Null | Datum::Bool(false)))) {
        return true;
    }
    let lasting: Vec<BExpr> = quals.iter().filter(|q| is_lasting(q)).cloned().collect();
    if lasting.is_empty() {
        return false;
    }
    if refuted_by(&lasting, &lasting, true) {
        return true;
    }
    let constraints: Vec<BExpr> = constraints(cat, t, scan, s, s.exclusion == Exclusion::On && !member).into_iter().filter(is_lasting).collect();
    // (the other conditions do not help)
    refuted_by(&constraints, &lasting, false)
}
