//! Which columns of a table a finished plan reads: scans leave the others
//! NULL, so that their values need not be copied. PostgreSQL's scans hand out
//! pointers to the tuples in a page, and slot_getsomeattrs() takes them apart
//! as far as the plan nodes above need them.

use crate::plan::*;
use crate::rewrite::row_columns;
use crate::types::{DataType, Datum};
use std::collections::BTreeSet;
use std::sync::Arc;

/// The columns of a node's rows that are read above it (None: all)
type Need = Option<BTreeSet<usize>>;

fn and<'e>(need: &Need, exprs: impl IntoIterator<Item = &'e BExpr>) -> Need {
    let mut n = need.clone()?;
    n.extend(exprs.into_iter().flat_map(row_columns));
    Some(n)
}

fn read<'e>(exprs: impl IntoIterator<Item = &'e BExpr>) -> Need {
    and(&Some(BTreeSet::new()), exprs)
}

/// What the left and the right side of a join have to give
fn sides(need: &Need, left_width: usize) -> (Need, Need) {
    let Some(n) = need else { return (None, None) };
    (Some(n.iter().copied().filter(|c| *c < left_width).collect()), Some(n.iter().filter(|c| **c >= left_width).map(|c| c - left_width).collect()))
}

/// All rows of a query, with all their columns, are wanted
pub fn query(q: &mut Query) {
    plan(&mut q.plan, &None);
}

fn scan(rel: &mut Arc<Rel>, need: &Need) {
    let n = rel.cols.len();
    let keep: Option<Arc<[bool]>> = need.as_ref().filter(|c| (0..n).any(|i| !c.contains(&i))).map(|c| (0..n).map(|i| c.contains(&i)).collect());
    if rel.keep != keep {
        Arc::make_mut(rel).keep = keep;
    }
}

/// remove_unused_subquery_outputs(): the expressions of a subquery's select
/// list that nobody reads become NULL, so that they are not computed
fn unused_outputs(p: &mut Plan, mut need: BTreeSet<usize>, types: &[DataType]) {
    match p {
        Plan::Trim { input, .. } | Plan::Limit { input, .. } | Plan::With { input, .. } => unused_outputs(input, need, types),
        Plan::Gather(g) => {
            need.extend(g.merge.iter().flatten().flat_map(|k| row_columns(&k.expr)));
            unused_outputs(&mut g.input, need, types);
        }
        Plan::Sort { input, keys, .. } => {
            need.extend(keys.iter().flat_map(|k| row_columns(&k.expr)));
            unused_outputs(input, need, types);
        }
        Plan::DistinctOn { input, keys, .. } => {
            need.extend(keys.iter().copied());
            unused_outputs(input, need, types);
        }
        Plan::Project { exprs, .. } => {
            for (i, (e, ty)) in exprs.iter_mut().zip(types).enumerate() {
                if !need.contains(&i) && !e.returns_set() && !crate::optimizer::has_volatile(e) {
                    *e = BExpr::Cast { expr: Box::new(BExpr::Const(Datum::Null)), from: ty.clone(), to: ty.clone(), explicit: false };
                }
            }
        }
        _ => {}
    }
}

fn plan(p: &mut Plan, need: &Need) {
    match p {
        Plan::SeqScan { rel, .. } | Plan::IndexScan { rel, .. } => scan(rel, need),
        Plan::Project { input, exprs } => {
            // (of a subquery that is a part of this query)
            if let Some(n) = need {
                for (_, e) in exprs.iter_mut().enumerate().filter(|(i, e)| !n.contains(i) && !matches!(e, BExpr::Column(_) | BExpr::Const(_)) && !e.returns_set() && !crate::optimizer::has_volatile(e)) {
                    *e = BExpr::Const(Datum::Null);
                }
            }
            plan(input, &read(&*exprs));
        }
        Plan::Filter { input, qual } => plan(input, &and(need, [&*qual])),
        Plan::OneTimeFilter { input, .. } | Plan::Limit { input, .. } => plan(input, need),
        Plan::Sort { input, keys, .. } => plan(input, &and(need, keys.iter().map(|k| &k.expr))),
        Plan::Trim { input, width } => plan(input, &need.clone().or_else(|| Some((0..*width).collect()))),
        Plan::Unique { input, width } => plan(input, &need.clone().map(|mut n| {
            n.extend(0..*width);
            n
        })),
        Plan::DistinctOn { input, keys, .. } => plan(input, &need.clone().map(|mut n| {
            n.extend(keys.iter().copied());
            n
        })),
        Plan::Agg { input, group_keys, aggs, .. } => {
            let of = aggs.iter().flat_map(|a| a.args.iter().chain(&a.filter).chain(a.order.iter().map(|k| &k.expr)));
            plan(input, &read(group_keys.iter().chain(of)));
        }
        Plan::NestLoop { left, right, qual, left_width, method, .. } => {
            let (mut l, mut r) = sides(&and(need, &*qual), *left_width);
            if let Method::Merge(m) = method {
                l = and(&l, m.keys.iter().map(|k| &k.left));
                r = and(&r, m.keys.iter().map(|k| &k.right));
            }
            plan(left, &l);
            plan(right, &r);
        }
        Plan::IndexNestLoop { left, keys, lower, upper, search, own, memo, qual, left_width, rel, .. } => {
            let (l, r) = sides(&and(need, own.iter().chain(&*qual)), *left_width);
            scan(rel, &r);
            let l = and(&l, keys.iter().flatten().chain(lower.iter().chain(&*upper).map(|b| &b.0)).chain(search.iter().map(|s| &s.value)).chain(memo.iter().flat_map(|m| &m.keys)));
            plan(left, &l);
        }
        Plan::Gather(g) => plan(&mut g.input, &and(need, g.merge.iter().flatten().map(|k| &k.expr))),
        Plan::PartNestLoop(j) => {
            let need = and(need, &j.qual);
            let (_, r) = sides(&need, j.left_width);
            let (l, _) = sides(&and(&need, &j.given), j.left_width);
            let mut l = and(&l, j.memo.iter().flat_map(|m| &m.keys));
            // (what a LATERAL item reads)
            if let (Some(l), None) = (&mut l, &j.given) {
                l.extend(crate::rewrite::outer_refs(&j.right.plan));
            }
            plan(&mut j.left, &l);
            plan(&mut j.right.plan, &r);
        }
        Plan::Append(a) => {
            let width = a.rel.cols.len();
            let need = &and(need, a.order.iter().map(|k| &k.expr));
            for p in &mut a.parts {
                let below = need.as_ref().map(|n| {
                    let c = n.iter().filter(|c| **c < width).map(|c| p.map.as_ref().map_or(*c, |m| m[*c]));
                    c.chain(p.key.iter().copied()).collect()
                });
                plan(&mut p.plan, &below);
            }
        }
        Plan::SubqueryScan { query, .. } => {
            if let Some(n) = need {
                let types: Vec<DataType> = query.columns.iter().map(|c| c.ty.clone()).collect();
                unused_outputs(&mut query.plan, n.clone(), &types);
            }
            plan(&mut query.plan, &None);
        }
        // (its queries have been narrowed when they were planned)
        Plan::With { input, .. } => plan(input, need),
        Plan::WindowAgg { input, .. } | Plan::LockRows { input, .. } => plan(input, &None),
        Plan::SetOp { left, right, .. } | Plan::Lateral { left, right, .. } => {
            plan(left, &None);
            plan(right, &None);
        }
        Plan::RecursiveUnion { nonrec, rec, .. } => {
            plan(nonrec, &None);
            plan(rec, &None);
        }
        Plan::LateralFunction { left, .. } => plan(left, &None),
        Plan::Result | Plan::Values { .. } | Plan::ValuesScan { .. } | Plan::FunctionScan { .. } | Plan::WorkTableScan { .. } | Plan::CteScan { .. } => {}
    }
}
