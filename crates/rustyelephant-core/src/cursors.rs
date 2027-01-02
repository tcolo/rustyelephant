//! WHERE CURRENT OF, a port of src/backend/executor/execCurrent.c
//! (PostgreSQL 19.0).
//!
//! Portions Copyright (c) 1996-2026, PostgreSQL Global Development Group
//! Portions Copyright (c) 1994, Regents of the University of California
//!
//! A cursor has all its rows when it is opened. With each of them it keeps
//! where the row came from: the table and the key there.

use crate::analyze::{Binder, SessionInfo};
use crate::ast::Expr;
use crate::catalog::{Catalog, KEYED, Row, Table};
use crate::error::{PgError, PgResult, code};
use crate::exec::{ExecCtx, Outer, Sink, run, run_node};
use crate::names;
use crate::plan::{Plan, Query};
use crate::rewrite::Target;
use crate::storage::{Storage, Txn};
use crate::types::{Datum, RecordVal};
use std::collections::HashMap;
use std::sync::Arc;

/// Where the rows of a cursor are from
#[derive(Debug)]
pub struct Places {
    /// of the tables in FOR UPDATE and the like (es_rowmarks), not of scans
    locked: bool,
    /// the tables, as often as they are there
    tables: Vec<u32>,
    /// for each row pairs of a table and a key, as a record
    rows: crate::spill::Store,
    /// keys that have changed since, by the row and the table
    moved: HashMap<(usize, u32), Vec<Datum>>,
}

/// The nodes that always give the row that is current below them
/// (search_plan_tree())
fn inputs(p: &Plan) -> Vec<&Plan> {
    match p {
        Plan::Append(a) if !a.merge && a.joined.is_none() => a.parts.iter().map(|p| &p.plan).collect(),
        Plan::Limit { input, .. } | Plan::Project { input, .. } | Plan::Filter { input, .. } | Plan::OneTimeFilter { input, .. } | Plan::Trim { input, .. } => vec![input],
        Plan::SubqueryScan { query, .. } => vec![&query.plan],
        Plan::SetOp { op: crate::ast::SetOp::Union, all: true, left, right, .. } => vec![left, right],
        _ => vec![],
    }
}

fn scanned(p: &Plan, cat: &Catalog, out: &mut Vec<u32>) {
    match p {
        Plan::SeqScan { table, .. } | Plan::IndexScan { table, .. } => out.extend(cat.scanned(table).map(|t| t.oid)),
        _ => inputs(p).into_iter().for_each(|i| scanned(i, cat, out)),
    }
}

/// The tables of the nearest LockRows
fn locked(p: &Plan, cat: &Catalog) -> Option<Vec<u32>> {
    let Plan::LockRows { marks, .. } = p else { return inputs(p).into_iter().find_map(|i| locked(i, cat)) };
    let mut out = Vec::new();
    for (i, m) in marks.iter().enumerate() {
        // (of a self-join that is none any more)
        if marks[..i].iter().any(|x| (x.oid, &x.key) == (m.oid, &m.key)) {
            continue;
        }
        match (m.oid, cat.scanned(&m.table)) {
            (0, Some(t)) => out.extend(cat.inheritors(t).iter().map(|t| t.oid)),
            (o, _) => out.push(o),
        }
    }
    Some(out)
}

/// The scans give the keys of their rows, too
fn keyed(p: &mut Plan, cat: &Catalog) {
    match p {
        Plan::SeqScan { table, rel } | Plan::IndexScan { table, rel, .. } => {
            let Some(t) = cat.scanned(table) else { return };
            // (a query that reads the ctid has the key already)
            let add = t.pk_columns().is_none() && !table.starts_with(KEYED);
            if add {
                table.insert(0, KEYED);
            }
            *rel = Arc::new(crate::plan::Rel { keep: None, current: add.then(|| "".into()), ..(**rel).clone() });
            if let Plan::IndexScan { only, .. } = p {
                *only = false;
            }
        }
        Plan::Append(a) if !a.merge && a.joined.is_none() => a.parts.iter_mut().for_each(|p| keyed(&mut p.plan, cat)),
        Plan::Limit { input, .. } | Plan::Project { input, .. } | Plan::Filter { input, .. } | Plan::OneTimeFilter { input, .. } | Plan::Trim { input, .. } => keyed(input, cat),
        Plan::SubqueryScan { query, .. } => keyed(&mut query.plan, cat),
        Plan::SetOp { op: crate::ast::SetOp::Union, all: true, left, right, .. } => {
            keyed(left, cat);
            keyed(right, cat);
        }
        _ => {}
    }
}

fn place(oid: u32, key: Vec<Datum>) -> [Datum; 2] {
    [Datum::Oid(oid), RecordVal::of_type(key, 0)]
}

/// A node that notes where the row is from that it gives. None: it is not
/// one, or nobody asks
pub fn noting(p: &Plan, ctx: &ExecCtx, outer: Option<&Outer>, sink: &mut Sink) -> Option<PgResult<bool>> {
    let note = |r: Vec<Datum>| *ctx.place.borrow_mut() = r;
    // (what runs for each row, such as the subqueries of a condition, does
    // not note anything)
    let quiet = |f: &mut dyn FnMut() -> PgResult<bool>| {
        ctx.noting.set(false);
        let r = f();
        ctx.noting.set(true);
        Some(r)
    };
    match p {
        Plan::LockRows { marks, .. } => quiet(&mut || {
            run_node(p, ctx, outer, &mut |r| {
                let mut at = Vec::new();
                for m in marks {
                    let key: Vec<Datum> = m.key.iter().map(|&k| r[k].clone()).collect();
                    match key.as_slice() {
                        k if k.iter().any(Datum::is_null) => {}
                        [Datum::Oid(o), Datum::Record(k)] if m.oid == 0 => at.extend(place(*o, k.vals.clone())),
                        _ => at.extend(place(m.oid, key)),
                    }
                }
                note(at);
                sink(r)
            })
        }),
        Plan::SeqScan { table, rel } | Plan::IndexScan { table, rel, .. } => {
            let t = ctx.catalog.scanned(table)?;
            let added = rel.current.is_some();
            let own = t.pk_columns();
            if own.is_none() && !table.starts_with(KEYED) {
                return None;
            }
            quiet(&mut || {
                run_node(p, ctx, outer, &mut |mut r| {
                    let key = match &own {
                        Some(c) => c.iter().map(|&i| r[i].clone()).collect(),
                        None if added => r.pop().into_iter().collect(),
                        None => r.last().cloned().into_iter().collect(),
                    };
                    note(place(t.oid, key).into());
                    sink(r)
                })
            })
        }
        _ => None,
    }
}

/// Run the query of a cursor
pub fn open(q: &Query, ctx: &ExecCtx, f: &mut dyn FnMut(Row) -> PgResult<()>) -> PgResult<Places> {
    let marks = locked(&q.plan, ctx.catalog);
    let mut out = Places { locked: marks.is_some(), tables: marks.unwrap_or_default(), rows: crate::spill::Store::new(ctx.memory().0), moved: HashMap::new() };
    if !out.locked {
        scanned(&q.plan, ctx.catalog, &mut out.tables);
    }
    if out.tables.is_empty() {
        crate::exec::for_each_row(q, ctx, f)?;
        return Ok(out);
    }
    let changed;
    let plan = if out.locked {
        &q.plan
    } else {
        let mut p = q.plan.clone();
        keyed(&mut p, ctx.catalog);
        changed = p;
        &changed
    };
    ctx.noting.set(true);
    let r = run(plan, ctx, None, &mut |r| {
        out.rows.push(std::mem::take(&mut *ctx.place.borrow_mut()))?;
        f(r).map(|()| true)
    });
    ctx.noting.set(false);
    r.map(|_| out)
}

/// The rows that a scan (with a filter) gives, and their keys
pub fn each_with_key(mut p: Plan, ctx: &ExecCtx, f: &mut dyn FnMut(Vec<Datum>, Row) -> PgResult<()>) -> PgResult<()> {
    keyed(&mut p, ctx.catalog);
    ctx.noting.set(true);
    let r = run(&p, ctx, None, &mut |r| {
        let key = match std::mem::take(&mut *ctx.place.borrow_mut()).get(1) {
            Some(Datum::Record(k)) => k.vals.clone(),
            _ => vec![],
        };
        f(key, r).map(|()| true)
    });
    ctx.noting.set(false);
    crate::observe::ran(&p);
    r.map(|_| ())
}

/// execCurrentOf(): the key of the row of this table, if it is there
fn current(info: &SessionInfo, name: &str, t: &Table) -> PgResult<Option<Vec<Datum>>> {
    let bad = |m: String| Err(PgError::new("24000", format!("cursor \"{name}\" {m}")));
    let table = names::bare(&t.name);
    let mut open = info.cursors.lock().unwrap_or_else(|e| e.into_inner());
    let Some(c) = open.get_mut(name) else { return crate::pg_err!("34000", "cursor \"{name}\" does not exist") };
    let Some(p) = &mut c.places else { return bad("is not a SELECT query".into()) };
    if c.hold && !c.in_txn {
        return bad("is held from a previous transaction".into());
    }
    let times = p.tables.iter().filter(|o| **o == t.oid).count();
    match (p.locked, times) {
        (_, 1) => {}
        (true, 0) => return bad(format!("does not have a FOR UPDATE/SHARE reference to table \"{table}\"")),
        (true, _) => return bad(format!("has multiple FOR UPDATE/SHARE references to table \"{table}\"")),
        (false, _) => return bad(format!("is not a simply updatable scan of table \"{table}\"")),
    }
    if c.pos == 0 || c.pos > c.rows.len() {
        return bad("is not positioned on a row".into());
    }
    if let Some(k) = p.moved.get(&(c.pos - 1, t.oid)) {
        return Ok(Some(k.clone()));
    }
    let row = p.rows.get(c.pos - 1)?;
    Ok(row.chunks(2).find_map(|x| match x {
        [Datum::Oid(o), Datum::Record(k)] if *o == t.oid => Some(k.vals.clone()),
        _ => None,
    }))
}

/// The cursor that a condition names
pub fn named(w: &Option<Expr>) -> Option<&str> {
    if let Some(Expr::CurrentOf(n)) = w { Some(n) } else { None }
}

/// The only rows that UPDATE or DELETE ... WHERE CURRENT OF is about become
/// the rows of its target. With it, the name of the cursor
#[allow(clippy::too_many_arguments)]
pub fn find(storage: &Storage, txn: &Txn, cat: &Catalog, info: &SessionInfo, target: &mut Target, view: bool, name: &str, params: &[Datum]) -> PgResult<String> {
    if view || target.instead {
        return crate::pg_err!(code::FEATURE_NOT_SUPPORTED, "WHERE CURRENT OF on a view is not implemented");
    }
    // (a variable of a function whose value is the name)
    let value = Binder::new(cat, info, &[]).variable_index(name).and_then(|i| params.get(i)?.to_text());
    let there = |n: &String| info.cursors.lock().unwrap_or_else(|e| e.into_inner()).contains_key(n);
    let name = value.filter(|v| there(v) || !there(&name.to_string())).unwrap_or(name.to_string());
    let t = target.table;
    let Some(family) = &mut target.family else {
        let mut rows = Vec::new();
        if let Some(key) = current(info, &name, t)? {
            rows.extend(storage.get(txn, t.oid, &key)?.map(|r| (key, r)));
        }
        target.rows = Some(rows);
        return Ok(name);
    };
    for p in &mut family.parts {
        let Plan::SeqScan { table, rel } = &p.plan else { return crate::pg_err!(code::FEATURE_NOT_SUPPORTED, "WHERE CURRENT OF is not possible for such a table") };
        let Some(t) = cat.scanned(table) else { continue };
        let mut rows = Vec::new();
        if let Some(key) = current(info, &name, t)?
            && let Some(mut r) = storage.get(txn, t.oid, &key)?
        {
            if t.pk_columns().is_none() {
                r.extend(key);
            }
            rows.push(r);
        }
        p.plan = Plan::Values { rows, rel: rel.clone() };
    }
    Ok(name)
}

/// Its row has another key now: the cursor follows it
/// (table_tuple_get_latest_tid())
pub fn moved(info: &SessionInfo, name: &str, t: &Table, key: &[Datum], new: &Row) -> PgResult<()> {
    let Some(pk) = t.pk_columns() else { return Ok(()) };
    let new: Vec<Datum> = pk.iter().map(|&i| new[i].clone()).collect();
    if new.iter().zip(key).all(|(a, b)| crate::types::compare_datums(a, b).is_eq()) {
        return Ok(());
    }
    let mut open = info.cursors.lock().unwrap_or_else(|e| e.into_inner());
    let Some(c) = open.get_mut(name) else { return Ok(()) };
    let pos = c.pos;
    if let Some(p) = &mut c.places
        && pos > 0
    {
        p.moved.insert((pos - 1, t.oid), new);
    }
    Ok(())
}
