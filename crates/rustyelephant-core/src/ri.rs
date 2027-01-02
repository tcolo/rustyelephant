//! CHECK constraint enforcement (execMain.c ExecConstraints / ExecRelCheck)
//! and referential integrity: a port of utils/adt/ri_triggers.c's
//! behavior.
//!
//! PostgreSQL implements foreign keys with AFTER ROW triggers whose events
//! fire at the end of the statement (or at COMMIT, for deferred NO ACTION
//! checks). Here each DML statement hands its row events to
//! `after_statement`, which
//! - runs the referenced side's actions for keys that were deleted or
//!   changed: RESTRICT errors, CASCADE deletes or updates the referencing
//!   rows, SET NULL / SET DEFAULT updates them, and NO ACTION queues a
//!   check that the old key is no longer referenced (unless another row
//!   now has it, ri_Check_Pk_Match());
//! - queues, for the statement's own foreign keys, a check that each new
//!   key is present in the referenced table (RI_FKey_check);
//! - then runs the queued checks that are not deferred. Deferred ones wait
//!   in the session's `RiState` until COMMIT or SET CONSTRAINTS IMMEDIATE.
//!
//! Portions Copyright (c) 1996-2026, PostgreSQL Global Development Group
//! Portions Copyright (c) 1994, Regents of the University of California

use crate::analyze::Binder;
use crate::ast::FkAction;
use crate::catalog::{Catalog, ForeignKey, Row, Table};
use crate::error::{PgError, PgResult, code};
use crate::exec::{ExecCtx, eval};
use crate::plan::BExpr;
use crate::names;
use crate::storage::{Storage, Txn};
use crate::ast::TriggerTiming;
use crate::trigger::{Changed, Firing, Op};
use crate::types::{DataType, Datum, cast_datum, compare_datums};
use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet, HashMap};

// ----------------------------------------------------------------------
// CHECK constraints
// ----------------------------------------------------------------------

/// The table's enforced CHECK constraints, bound, in name order (the order
/// RelationBuildTupleDesc() sorts them in)
/// ... and its generated columns
pub fn compile_checks(cat: &Catalog, info: &crate::analyze::SessionInfo, t: &Table) -> PgResult<crate::generated::RowRules> {
    let mut out = Vec::new();
    if t.checks.is_empty() {
        return crate::generated::RowRules::new(cat, info, t, out);
    }
    let mut b = Binder::plain(cat, info);
    b.push_table_scope(t, None);
    b.set_expr_kind("check constraints");
    for c in t.checks.iter().filter(|c| c.enforced) {
        let e = b.bind_bool(&c.expr, "CHECK").map_err(|mut e| {
            e.position = None;
            e
        })?;
        out.push((c.name.clone(), e));
    }
    b.check_calls()?;
    out.sort_by(|a, b| a.0.cmp(&b.0));
    crate::generated::RowRules::new(cat, info, t, out)
}

/// ExecConstraints(): a row's CHECK constraints (NULL passes)
pub fn check_row(t: &Table, checks: &[(String, BExpr)], row: &Row, ctx: &ExecCtx) -> PgResult<()> {
    for (name, e) in checks {
        if eval(e, row, ctx, None)? == Datum::Bool(false) {
            return Err(PgError::new(code::CHECK_VIOLATION, format!("new row for relation \"{}\" violates check constraint \"{name}\"", t.name))
                .with_constraint(&t.name, name)
                .with_row(t.oid, &crate::generated::shown(t, row)));
        }
    }
    crate::partition::check_fits(ctx.catalog, ctx.session, t, row, ctx)
}

/// AddRelationNewConstraints()'s cooking of a new CHECK constraint: no
/// subqueries, boolean, only this table's columns
pub fn validate_check(cat: &Catalog, info: &crate::analyze::SessionInfo, t: &Table, e: &crate::ast::Expr) -> PgResult<()> {
    if let Some(loc) = first_sublink(e) {
        return Err(crate::analyze::errpos(PgError::new(code::FEATURE_NOT_SUPPORTED, "cannot use subquery in check constraint"), loc));
    }
    let mut b = Binder::plain(cat, info);
    b.push_table_scope(t, None);
    b.set_expr_kind("check constraints");
    b.bind_bool(e, "CHECK")?;
    Ok(())
}

pub fn first_sublink(e: &crate::ast::Expr) -> Option<Option<usize>> {
    use crate::ast::Expr;
    let mut found = None;
    crate::analyze::walk_expr(e, &mut |x| {
        if found.is_none() {
            match x {
                Expr::Exists { loc, .. } | Expr::ScalarSubquery(_, loc) | Expr::ArraySubquery(_, loc) => found = Some(loc.get()),
                Expr::InSubquery { loc, .. } | Expr::AnyAllSubquery { loc, .. } => found = Some(loc.get()),
                _ => {}
            }
        }
    });
    found
}

/// The column names a CHECK expression references (for its generated name)
pub fn check_columns(t: &Table, e: &crate::ast::Expr) -> Vec<String> {
    use crate::ast::Expr;
    let mut out: Vec<String> = Vec::new();
    crate::analyze::walk_expr(e, &mut |x| {
        if let Expr::ColumnRef(parts, _) = x {
            let name = parts.last().cloned().unwrap_or_default();
            if t.column_index(&name).is_some() && !out.contains(&name) {
                out.push(name);
            }
        }
    });
    out
}

pub fn format_row(row: &[Datum]) -> String {
    row.iter().map(|d| d.to_text().unwrap_or_else(|| "null".into())).collect::<Vec<_>>().join(", ")
}

// ----------------------------------------------------------------------
// Session state: deferred checks and SET CONSTRAINTS
// ----------------------------------------------------------------------

/// A queued RI check
#[derive(Debug, Clone)]
pub enum Pending {
    /// RI_FKey_check: the referencing key `key` (in the referencing
    /// columns' types) of table `table` must be present
    Present { table: String, fk: String, key: Vec<Datum> },
    /// ri_restrict() for NO ACTION: the referenced key `key` (in the
    /// referenced columns' types) must not be referenced from `table`
    /// unless another row has it now
    /// `on`: the table that had it, a partition perhaps
    Unreferenced { table: String, fk: String, key: Vec<Datum>, on: String },
    /// unique_key_recheck(): the key of a deferrable UNIQUE or EXCLUDE
    /// constraint, as its index has it
    Key { table: String, constraint: String, key: Vec<Datum> },
    /// a constraint trigger: its oid and name, its table and what happened
    Trigger { trigger: u32, name: String, rel: u32, event: Event },
}

impl Pending {
    /// the table with the event
    pub fn table<'a>(&'a self, cat: &'a Catalog) -> Option<&'a str> {
        match self {
            Pending::Present { table, .. } | Pending::Key { table, .. } => Some(table),
            Pending::Unreferenced { .. } => find_fk(cat, self).map(|f| f.ref_table.as_str()),
            Pending::Trigger { rel, .. } => crate::trigger::relation(cat, *rel).map(|r| r.0),
        }
    }

    fn fk_name(&self) -> &str {
        match self {
            Pending::Present { fk, .. } | Pending::Unreferenced { fk, .. } => fk,
            Pending::Trigger { name, .. } => name,
            Pending::Key { constraint, .. } => constraint,
        }
    }
}

/// The transaction's deferred-trigger state (trigger.c's
/// AfterTriggersData and SetConstraintState)
#[derive(Debug, Default)]
pub struct RiState {
    pub deferred: Vec<Pending>,
    /// the length of `deferred` at each open savepoint
    pub marks: Vec<usize>,
    /// SET CONSTRAINTS ALL DEFERRED (true) / IMMEDIATE (false)
    pub all: Option<bool>,
    /// SET CONSTRAINTS name DEFERRED / IMMEDIATE
    pub named: BTreeMap<String, bool>,
    /// the events so far, by table, of a statement with several parts:
    /// their triggers fire after all of them
    pub collect: Option<Vec<Batch>>,
}

impl RiState {
    pub fn reset(&mut self) {
        *self = RiState::default();
    }

    /// The state for a statement of a function, with the same modes; what
    /// it defers is added to this one afterwards
    pub fn nested(&self) -> RiState {
        RiState { all: self.all, named: self.named.clone(), ..Default::default() }
    }

    fn is_deferred(&self, fk: &ForeignKey) -> bool {
        self.defers(&fk.name, fk.deferrable, fk.deferred)
    }

    /// afterTriggerCheckState()
    fn defers(&self, name: &str, deferrable: bool, deferred: bool) -> bool {
        if !deferrable {
            return false;
        }
        if let Some(v) = self.named.get(name) {
            return *v;
        }
        self.all.unwrap_or(deferred)
    }

    /// SET CONSTRAINTS ... IMMEDIATE: the queued checks that are no longer
    /// deferred
    pub fn take_immediate(&mut self, cat: &Catalog) -> Vec<Pending> {
        let mut now = Vec::new();
        let mut keep = Vec::new();
        for p in std::mem::take(&mut self.deferred) {
            let immediate = match &p {
                Pending::Trigger { trigger, rel, .. } => crate::trigger::of(cat, *rel).iter().find(|t| t.oid == *trigger).is_some_and(|t| !self.defers(&t.def.name, t.def.deferrable, t.def.deferred)),
                Pending::Key { table, constraint, .. } => cat.tables.get(table).and_then(|t| t.unique.iter().find(|u| u.name == *constraint)).is_some_and(|u| !self.defers(&u.name, u.deferrable, u.deferred)),
                _ => find_fk(cat, &p).is_some_and(|fk| !self.is_deferred(fk)),
            };
            if immediate {
                now.push(p);
            } else {
                keep.push(p);
            }
        }
        self.deferred = keep;
        now
    }
}

fn find_fk<'c>(cat: &'c Catalog, p: &Pending) -> Option<&'c ForeignKey> {
    let table = match p {
        Pending::Present { table, .. } | Pending::Unreferenced { table, .. } => table,
        Pending::Trigger { .. } | Pending::Key { .. } => return None,
    };
    cat.tables.get(table)?.fkeys.iter().find(|f| f.name == p.fk_name())
}

// ----------------------------------------------------------------------
// Row events
// ----------------------------------------------------------------------

#[derive(Debug, Clone)]
pub enum Event {
    Insert(Row),
    Update(Row, Row),
    Delete(Row),
    /// the row has gone to another partition: a DELETE for the triggers, but
    /// not for foreign keys that reference it
    Moved(Row),
}

impl Event {
    /// what it is, the old row and the new one
    pub fn parts(&self) -> (Op, Option<&Row>, Option<&Row>) {
        match self {
            Event::Insert(n) => (Op::Insert, None, Some(n)),
            Event::Update(o, n) => (Op::Update, Some(o), Some(n)),
            Event::Delete(o) | Event::Moved(o) => (Op::Delete, Some(o), None),
        }
    }
}

/// What a statement did to a table
#[derive(Debug, Default)]
pub struct Batch {
    pub table: String,
    pub events: Vec<Event>,
    /// the operations whose AFTER STATEMENT triggers fire, in this order
    pub ops: Vec<Op>,
    /// the columns that UPDATE set
    pub updated: Vec<usize>,
    /// only the triggers of the statement: the rows are those of partitions,
    /// which had theirs
    pub statement: bool,
}

pub struct RiCtx<'a> {
    storage: &'a Storage,
    txn: &'a Txn,
    cat: &'a Catalog,
    info: &'a crate::analyze::SessionInfo,
    state: &'a mut RiState,
    immediate: Vec<Pending>,
    /// what foreign key actions did to tables with triggers
    actions: Vec<Batch>,
    /// the table and operations whose triggers fire now, as long as their
    /// transition tables have not been read: actions on it are part of them
    open: Option<(String, Vec<Op>)>,
}

impl<'a> RiCtx<'a> {
    /// afterTriggerMarkEvents(): it waits until the transaction ends
    fn defer(&mut self, p: Pending) -> PgResult<()> {
        if self.info.me.restricted {
            return crate::pg_err!(code::INSUFFICIENT_PRIVILEGE, "cannot fire deferred trigger within security-restricted operation");
        }
        self.state.deferred.push(p);
        Ok(())
    }

    pub fn new(storage: &'a Storage, txn: &'a Txn, cat: &'a Catalog, info: &'a crate::analyze::SessionInfo, state: &'a mut RiState) -> Self {
        RiCtx { storage, txn, cat, info, state, immediate: Vec::new(), actions: Vec::new(), open: None }
    }
}

/// The end of a DML statement on `t`: run its RI actions and checks, then
/// its AFTER triggers
pub fn after_statement(ctx: &mut RiCtx, t: &Table, batch: Batch) -> PgResult<()> {
    let triggers = !crate::trigger::of(ctx.cat, t.oid).is_empty();
    if (batch.events.is_empty() || batch.statement) && !triggers {
        return Ok(());
    }
    if let Some(c) = &mut ctx.state.collect {
        c.push(batch);
        return Ok(());
    }
    let (storage, txn) = (ctx.storage, ctx.txn);
    storage.with_changes(txn, || {
        if triggers {
            fire(ctx, t, batch)?;
        } else {
            process(ctx, t, &batch.events)?;
            checks(ctx)?;
        }
        // these may cascade further
        while !ctx.actions.is_empty() {
            for b in std::mem::take(&mut ctx.actions) {
                fire(ctx, &ctx.cat.tables[&b.table], b)?;
            }
        }
        Ok(())
    })
}

/// Rows that have gone from one partition of `t` to another count as
/// updated for the foreign keys that reference it
pub fn moved_rows(ctx: &mut RiCtx, t: &Table, events: Vec<Event>) -> PgResult<()> {
    let (storage, txn) = (ctx.storage, ctx.txn);
    storage.with_changes(txn, || {
        referenced(ctx, t, &events)?;
        checks(ctx)
    })
}

/// The checks that are not deferred
fn checks(ctx: &mut RiCtx) -> PgResult<()> {
    let pend = std::mem::take(&mut ctx.immediate);
    evaluate(ctx.storage, ctx.txn, ctx.cat, ctx.info, &pend)
}

/// The AFTER triggers of a table: those of each row, then those of the
/// statement. The ones of its foreign keys are among the first, by their
/// names: RI_ConstraintTrigger_...
fn fire(ctx: &mut RiCtx, t: &Table, b: Batch) -> PgResult<()> {
    let f = Firing::new(ctx.storage, ctx.txn, ctx.cat, ctx.info, t, &b.updated).expect("the table has triggers").after();
    if b.statement {
        for op in &b.ops {
            let c = f.changed(*op, &b.events);
            f.statement(TriggerTiming::After, *op, &c)?;
        }
        return Ok(());
    }
    let row_triggers = f.triggers().iter().any(|g| g.def.row && g.def.timing == TriggerTiming::After);
    let acts = |(_, fk): &(&Table, &ForeignKey)| fk.enforced && (fk.on_delete != FkAction::NoAction || fk.on_update != FkAction::NoAction);
    // the actions of a row come between the triggers of the rows
    let by_row = row_triggers && ctx.cat.referencing_rows(t).iter().any(|(c, f, _)| acts(&(*c, *f)));
    ctx.open = Some((t.name.clone(), b.ops.clone()));
    let mut fired = Fired { f, t, queue: vec![], events: vec![], changed: vec![] };
    fired.add(b.events)?;
    if by_row {
        let mut i = 0;
        while i < fired.events.len() {
            fired.run(ctx, i, true)?;
            process(ctx, t, std::slice::from_ref(&fired.events[i]))?;
            fired.absorb(ctx)?;
            fired.run(ctx, i, false)?;
            i += 1;
        }
        checks(ctx)?;
    } else {
        for i in 0..fired.events.len() {
            fired.run(ctx, i, true)?;
        }
        let mut done = 0;
        while done < fired.events.len() {
            let n = fired.events.len();
            process(ctx, t, &fired.events[done..])?;
            done = n;
            fired.absorb(ctx)?;
        }
        checks(ctx)?;
        for i in 0..fired.events.len() {
            fired.run(ctx, i, false)?;
        }
    }
    ctx.open = None;
    for op in &b.ops {
        let c = fired.changed(*op);
        fired.f.statement(TriggerTiming::After, *op, &c)?;
    }
    Ok(())
}

/// The events of a table while its AFTER triggers fire
struct Fired<'a, 't> {
    f: Firing<'a>,
    t: &'t Table,
    events: Vec<Event>,
    /// the row triggers of each event
    queue: Vec<Vec<&'a crate::trigger::Trigger>>,
    /// transition tables, and how many events they have
    changed: Vec<(Op, usize, Changed)>,
}

impl Fired<'_, '_> {
    fn add(&mut self, events: Vec<Event>) -> PgResult<()> {
        for ev in events {
            self.queue.push(self.f.after_row(&ev)?);
            self.events.push(ev);
        }
        Ok(())
    }

    /// What foreign key actions did to the same table
    fn absorb(&mut self, ctx: &mut RiCtx) -> PgResult<()> {
        let Some((table, ops)) = &ctx.open else { return Ok(()) };
        while let Some(i) = ctx.actions.iter().position(|a| a.table == *table && a.ops.iter().all(|o| ops.contains(o))) {
            let a = ctx.actions.remove(i);
            self.add(a.events)?;
        }
        Ok(())
    }

    fn changed(&mut self, op: Op) -> Changed {
        if let Some(c) = self.changed.iter().find(|c| c.0 == op && c.1 == self.events.len()) {
            return c.2.clone();
        }
        let c = self.f.changed(op, &self.events);
        self.changed.retain(|x| x.0 != op);
        self.changed.push((op, self.events.len(), c.clone()));
        c
    }

    /// The triggers of an event, before (`early`) or after those of the
    /// foreign keys
    fn run(&mut self, ctx: &mut RiCtx, i: usize, early: bool) -> PgResult<()> {
        for k in 0..self.queue[i].len() {
            let g = self.queue[i][k];
            if (g.def.name.as_str() < "RI_") != early {
                continue;
            }
            if g.def.constraint && ctx.state.defers(&g.def.name, g.def.deferrable, g.def.deferred) {
                ctx.defer(Pending::Trigger { trigger: g.oid, name: g.def.name.clone(), rel: self.t.oid, event: self.events[i].clone() })?;
                continue;
            }
            let op = self.events[i].parts().0;
            let c = if g.def.referencing.is_empty() {
                Changed::default()
            } else {
                // once read they do not change
                ctx.open = None;
                self.changed(op)
            };
            let (op, old, new) = self.events[i].parts();
            self.f.call(g, op, old, new, &c)?;
        }
        Ok(())
    }
}

/// The referenced columns of a foreign key, in the referenced table
pub fn ref_columns<'c>(cat: &'c Catalog, fk: &ForeignKey) -> Option<(&'c Table, Vec<usize>)> {
    let p = cat.tables.get(&fk.ref_table)?;
    let cols = fk.ref_columns.iter().map(|n| p.column_index(n)).collect::<Option<Vec<_>>>()?;
    Some((p, cols))
}

fn key_of(row: &Row, cols: &[usize]) -> Vec<Datum> {
    cols.iter().map(|&c| row[c].clone()).collect()
}

fn same(a: &[Datum], b: &[Datum]) -> bool {
    a.iter().zip(b).all(|(x, y)| match (x.is_null(), y.is_null()) {
        (true, true) => true,
        (false, false) => compare_datums(x, y) == Ordering::Equal,
        _ => false,
    })
}

/// A key value made comparable with the referenced column's values: the
/// integer and float families compare across their types (as the btree
/// opfamilies' cross-type operators do); other types are cast to the
/// referenced type.
fn cmp_value(d: &Datum, from: &DataType, pk: &DataType) -> Option<Datum> {
    match d {
        Datum::Null => Some(Datum::Null),
        Datum::Int2(v) if pk.is_integer() => Some(Datum::Int8(*v as i64)),
        Datum::Int4(v) if pk.is_integer() => Some(Datum::Int8(*v as i64)),
        Datum::Int8(v) if pk.is_integer() => Some(Datum::Int8(*v)),
        Datum::Float4(v) if pk.is_float() => Some(Datum::Float8(*v as f64)),
        Datum::Float8(v) if pk.is_float() => Some(Datum::Float8(*v)),
        _ if from == pk => Some(d.clone()),
        _ => cast_datum(d.clone(), from, pk, false).ok(),
    }
}

fn cmp_key(vals: &[Datum], from: &[&DataType], pk: &[&DataType]) -> Option<Vec<Datum>> {
    vals.iter().zip(from).zip(pk).map(|((d, f), p)| cmp_value(d, f, p)).collect()
}

#[derive(Clone)]
struct KeyVec(Vec<Datum>);
impl PartialEq for KeyVec {
    fn eq(&self, o: &Self) -> bool {
        self.cmp(o) == Ordering::Equal
    }
}
impl Eq for KeyVec {}
impl PartialOrd for KeyVec {
    fn partial_cmp(&self, o: &Self) -> Option<Ordering> {
        Some(self.cmp(o))
    }
}
impl Ord for KeyVec {
    fn cmp(&self, o: &Self) -> Ordering {
        self.0.iter().zip(&o.0).map(|(a, b)| compare_datums(a, b)).find(|c| *c != Ordering::Equal).unwrap_or(Ordering::Equal)
    }
}

fn types<'t>(t: &'t Table, cols: &[usize]) -> Vec<&'t DataType> {
    cols.iter().map(|&c| &t.columns[c].ty).collect()
}

fn process(ctx: &mut RiCtx, t: &Table, events: &[Event]) -> PgResult<()> {
    keys(ctx, t, events)?;
    referenced(ctx, t, events)?;
    let cat = ctx.cat;
    // the referencing side: new keys must be present
    for fk in t.fkeys.iter().filter(|f| f.enforced && !cat.key_off(t.oid, t.oid, &f.name)) {
        for ev in events {
            let new = match ev {
                Event::Insert(new) => new,
                Event::Update(old, new) if !still_valid(fk, &key_of(old, &fk.columns), &key_of(new, &fk.columns))? => new,
                _ => continue,
            };
            let deferred = ctx.state.is_deferred(fk);
            // (an UPDATE to NULL does not need the trigger)
            let _counted = (!deferred).then(|| fired(t, (t, fk), 'c', 1));
            let k = key_of(new, &fk.columns);
            let nulls = k.iter().filter(|d| d.is_null()).count();
            if nulls > 0 {
                if fk.match_full && nulls < k.len() {
                    return Err(PgError::new(code::FOREIGN_KEY_VIOLATION, format!("insert or update on table \"{}\" violates foreign key constraint \"{}\"", t.name, fk.name))
                        .with_constraint(&t.name, &fk.name)
                        .with_detail("MATCH FULL does not allow mixing of null and nonnull key values."));
                }
                continue;
            }
            let p = Pending::Present { table: t.name.clone(), fk: fk.name.clone(), key: k };
            if ctx.state.is_deferred(fk) {
                ctx.defer(p)?;
            } else {
                ctx.immediate.push(p);
            }
        }
    }
    Ok(())
}

/// The trigger of a foreign key, for EXPLAIN ANALYZE
fn fired(t: &Table, (from, fk): (&Table, &ForeignKey), side: char, calls: usize) -> Option<crate::observe::Firing> {
    if !crate::observe::on() {
        return None;
    }
    let oid = crate::syscat::fkey_oid(from, from.fkeys.iter().position(|f| f.name == fk.name)?);
    crate::observe::fire(crate::names::bare(&t.name), &format!("RI_ConstraintTrigger_{side}_{oid}"), Some(&fk.name), calls)
}

/// ri_KeysEqual() of the referencing table: a period may have shrunk
fn still_valid(fk: &ForeignKey, old: &[Datum], new: &[Datum]) -> PgResult<bool> {
    use crate::adt::rangetypes::{RangeOp, call};
    match (old.split_last(), new.split_last()) {
        (Some((op, old)), Some((np, new))) if fk.period && !op.is_null() && !np.is_null() => {
            Ok(!new.iter().any(Datum::is_null) && same(old, new) && call(RangeOp::ContainedBy, &[np.clone(), op.clone()], &DataType::Bool)? == Datum::Bool(true))
        }
        _ => Ok(same(old, new)),
    }
}

/// The new keys of deferrable constraints
fn keys(ctx: &mut RiCtx, t: &Table, events: &[Event]) -> PgResult<()> {
    for u in t.unique.iter().filter(|u| u.deferrable && !u.primary) {
        let Some(i) = t.constraint_index(u) else { continue };
        let values = |r: &Row| crate::indexing::values(ctx.storage, ctx.txn, (ctx.cat, ctx.info), t, i, r);
        let mut found = Vec::new();
        for ev in events {
            let (old, new) = match ev {
                Event::Insert(new) => (None, new),
                Event::Update(old, new) => (Some(old), new),
                _ => continue,
            };
            let Some(key) = values(new)? else { continue };
            if !i.may_repeat(&key) || old.map(values).transpose()?.flatten().is_some_and(|k| same(&k, &key)) {
                continue;
            }
            found.push(Pending::Key { table: t.name.clone(), constraint: u.name.clone(), key });
        }
        if ctx.state.defers(&u.name, u.deferrable, u.deferred) { found.into_iter().try_for_each(|p| ctx.defer(p))? } else { ctx.immediate.extend(found) }
    }
    Ok(())
}

fn referenced(ctx: &mut RiCtx, t: &Table, events: &[Event]) -> PgResult<()> {
    let cat = ctx.cat;
    // the referenced side: actions for keys that went away or changed.
    // (The partitions of a partitioned table have its rows, and its
    // constraint too)
    let all: Vec<(&Table, &ForeignKey, Vec<usize>)> = cat.referencing_rows(t).into_iter().filter(|(c, fk, _)| !c.partitioned() && fk.enforced && !cat.key_off(t.oid, c.oid, &fk.name)).collect();
    let mut done: Vec<bool> = vec![false; all.len()];
    for at in 0..all.len() {
        if done[at] {
            continue;
        }
        let (c, fk, pcols) = &all[at];
        let (c, fk) = (*c, *fk);
        // SET NULL, SET DEFAULT and CASCADE can move a row to another
        // partition: all of them at once, as the table their constraint is of
        let names_of = |c: &Table, fk: &ForeignKey| fk.columns.iter().map(|&k| c.columns[k].name.clone()).collect::<Vec<_>>();
        let root = cat.table_by_oid(fk.from).filter(|_| fk.from != 0);
        let members: Vec<usize> = match root {
            Some(_) => (at..all.len()).filter(|&k| all[k].1.from == fk.from && all[k].1.ref_table == fk.ref_table && all[k].1.ref_columns == fk.ref_columns && names_of(all[k].0, all[k].1) == names_of(c, fk)).collect(),
            None => vec![at],
        };
        // (old key, new key for an update)
        let mut affected: Vec<(Vec<Datum>, Option<Vec<Datum>>)> = Vec::new();
        for ev in events {
            match ev {
                Event::Delete(old) => {
                    let k = key_of(old, pcols);
                    if !k.iter().any(|d| d.is_null()) {
                        affected.push((k, None));
                    }
                }
                Event::Update(old, new) => {
                    let (ok, nk) = (key_of(old, pcols), key_of(new, pcols));
                    if !same(&ok, &nk) && !ok.iter().any(|d| d.is_null()) {
                        affected.push((ok, Some(nk)));
                    }
                }
                // (a constraint on the partitioned table sees it move)
                Event::Moved(old) if fk.ref_table == t.name => {
                    let k = key_of(old, pcols);
                    if !k.iter().any(|d| d.is_null()) {
                        affected.push((k, None));
                    }
                }
                Event::Insert(_) | Event::Moved(_) => {}
            }
        }
        if affected.is_empty() {
            continue;
        }
        let is_update = affected[0].1.is_some();
        let action = if is_update { fk.on_update } else { fk.on_delete };
        let _counted = if action == FkAction::NoAction && ctx.state.is_deferred(fk) { None } else { fired(t, (c, fk), 'a', affected.len()) };
        if action == FkAction::NoAction {
            for (k, _) in affected {
                let p = Pending::Unreferenced { table: c.name.clone(), fk: fk.name.clone(), key: k, on: t.name.clone() };
                if ctx.state.is_deferred(fk) {
                    ctx.defer(p)?;
                } else {
                    ctx.immediate.push(p);
                }
            }
            continue;
        }
        // the referencing rows, by affected key
        let ptypes = types(t, pcols);
        let ctypes = types(c, &fk.columns);
        let index: BTreeMap<KeyVec, usize> = affected.iter().enumerate().map(|(i, (k, _))| (KeyVec(cmp_key(k, &ptypes, &ptypes).unwrap_or_default()), i)).collect();
        // rows committed since our snapshot count too: writing them below
        // fails with a serialization error, as the crosscheck snapshot does
        let together = root.is_some() && !matches!(action, FkAction::Restrict) && (is_update || action != FkAction::Cascade);
        let mut hits: Vec<(usize, Vec<Datum>, Row)> = Vec::new();
        // of which table each of them is
        let mut of: Vec<usize> = Vec::new();
        let mut doubtful = None;
        let these = if together { members } else { vec![at] };
        for &m in &these {
            done[m] = true;
            let (c, fk, _) = &all[m];
            for (key, row, deleter) in ctx.storage.scan_committed(ctx.txn, c.oid)? {
                let ck = key_of(&row, &fk.columns);
                if ck.iter().any(|d| d.is_null()) {
                    continue;
                }
                let Some(cmp) = cmp_key(&ck, &ctypes, &ptypes) else { continue };
                if let Some(&i) = index.get(&KeyVec(cmp)) {
                    if deleter.is_some() && action == FkAction::Restrict {
                        doubtful = deleter;
                        continue;
                    }
                    hits.push((i, key, row));
                    of.push(m);
                }
            }
        }
        if hits.is_empty() {
            // someone is deleting the last references: wait for the outcome
            if let Some(x) = doubtful {
                return Err(ctx.storage.wait_error(ctx.txn, x));
            }
            // the action's statement runs anyway, for its triggers
            if action == FkAction::Restrict || crate::trigger::of(cat, c.oid).is_empty() {
                continue;
            }
        }
        match action {
            FkAction::NoAction => unreachable!(),
            FkAction::Restrict => {
                let first = hits.iter().map(|(i, _, _)| *i).min().unwrap();
                let k = &affected[first].0;
                let (cn, fkn) = as_declared(cat, c, fk);
                let fkn = cat.tables.get(&fk.ref_table).map_or(fkn.clone(), |pt| at_partition(cat, ctx.info, &fkn, (c, pt), &t.name));
                return Err(PgError::new(
                    "23001",
                    format!("update or delete on table \"{}\" violates RESTRICT setting of foreign key constraint \"{}\" on table \"{}\"", t.name, fkn, cn),
                )
                .with_detail(format!("Key{} is referenced from table \"{}\".", shown_key(cat, ctx.info, t, pcols, k), cn)));
            }
            FkAction::Cascade if !is_update => {
                // RI_FKey_cascade_del
                let targets: Vec<(Vec<Datum>, Row)> = hits.into_iter().map(|(_, k, r)| (k, r)).collect();
                let sql = format!("DELETE FROM ONLY {} WHERE {}", relation(c), where_clause(c, &fk.columns, 1));
                owner_may(cat, ctx.info, c, &fk.columns, crate::acl::DELETE, &[]).map_err(|e| sql_context(e, &sql))?;
                // errors of the statement itself carry its text; the RI
                // triggers it queues fire afterwards
                let f = Firing::new(ctx.storage, ctx.txn, cat, ctx.info, c, &[]).map(Firing::after);
                let deleted = (|| {
                    let _hidden = crate::observe::hide();
                    before_action(ctx, &f, Op::Delete)?;
                    crate::engine::delete_rows(ctx.storage, ctx.txn, (ctx.cat, ctx.info), c, f.as_ref(), targets, false, &mut Vec::new())
                })()
                .map_err(|e| sql_context(e, &sql))?;
                let evs: Vec<Event> = deleted.into_iter().map(Event::Delete).collect();
                after_action(ctx, c, evs, Op::Delete, &[])?;
            }
            _ if together => {
                let root = root.expect("a partitioned table");
                set_in_partitions(ctx, root, &all, fk, action, is_update, &affected, &ptypes, hits, &of)?;
            }
            _ => {
                // RI_FKey_cascade_upd, ri_set()
                let set_cols: Vec<usize> = match (&fk.del_set_cols, is_update) {
                    (Some(cols), false) => cols.clone(),
                    _ => fk.columns.clone(),
                };
                let mut changes = Vec::new();
                for (i, key, old) in hits {
                    let mut new = old.clone();
                    match action {
                        FkAction::Cascade => {
                            let nk = affected[i].1.as_ref().unwrap();
                            for (j, &cc) in fk.columns.iter().enumerate() {
                                new[cc] = cast_datum(nk[j].clone(), ptypes[j], ctypes[j], false)?;
                            }
                        }
                        FkAction::SetNull => {
                            for &cc in &set_cols {
                                new[cc] = Datum::Null;
                            }
                        }
                        _ => {
                            for &cc in &set_cols {
                                new[cc] = crate::engine::eval_default(&crate::engine::TxnRows::new(ctx.storage, ctx.txn, ctx.cat), ctx.cat, c, cc, ctx.info)?;
                            }
                        }
                    }
                    changes.push((key, old, new));
                }
                let (sets, first): (Vec<String>, usize) = match action {
                    FkAction::Cascade => (fk.columns.iter().enumerate().map(|(j, &cc)| format!("{} = ${}", qname(&c.columns[cc].name), j + 1)).collect(), fk.columns.len() + 1),
                    FkAction::SetNull => (set_cols.iter().map(|&cc| format!("{} = NULL", qname(&c.columns[cc].name))).collect(), 1),
                    _ => (set_cols.iter().map(|&cc| format!("{} = DEFAULT", qname(&c.columns[cc].name))).collect(), 1),
                };
                let sql = format!("UPDATE ONLY {} SET {} WHERE {}", relation(c), sets.join(", "), where_clause(c, &fk.columns, first));
                owner_may(cat, ctx.info, c, &fk.columns, crate::acl::UPDATE, &set_cols).map_err(|e| sql_context(e, &sql))?;
                let pairs = apply_update(ctx, c, changes, &set_cols).map_err(|e| sql_context(e, &sql))?;
                let evs: Vec<Event> = pairs.into_iter().map(|(o, n)| Event::Update(o, n)).collect();
                after_action(ctx, c, evs, Op::Update, &set_cols)?;
            }
        }
    }
    Ok(())
}

/// The same for the partitions of a table that has the constraint: a row can
/// go to another partition
#[allow(clippy::too_many_arguments)]
fn set_in_partitions(
    ctx: &mut RiCtx,
    root: &Table,
    all: &[(&Table, &ForeignKey, Vec<usize>)],
    fk: &ForeignKey,
    action: FkAction,
    is_update: bool,
    affected: &[(Vec<Datum>, Option<Vec<Datum>>)],
    ptypes: &[&DataType],
    hits: Vec<(usize, Vec<Datum>, Row)>,
    of: &[usize],
) -> PgResult<()> {
    use crate::family::{Done, Family};
    let cat = ctx.cat;
    let first = all[*of.first().unwrap_or(&0)].0;
    let there = |c: &Table, cols: &[usize]| -> Vec<usize> { cols.iter().filter_map(|&k| root.column_index(&c.columns[k].name)).collect() };
    // (all of them have the constraint of the root)
    let (cols, set_cols) = match root.fkeys.iter().find(|f| f.from == 0 && f.ref_table == fk.ref_table && f.ref_columns == fk.ref_columns && of.first().is_none_or(|&m| f.columns == there(first, &all[m].1.columns))) {
        Some(f) => (f.columns.clone(), if is_update { None } else { f.del_set_cols.clone() }.unwrap_or_else(|| f.columns.clone())),
        None => return Ok(()),
    };
    let name = |c: usize| qname(&root.columns[c].name);
    let (sets, from): (Vec<String>, usize) = match action {
        FkAction::Cascade => (cols.iter().enumerate().map(|(j, &c)| format!("{} = ${}", name(c), j + 1)).collect(), cols.len() + 1),
        FkAction::SetNull => (set_cols.iter().map(|&c| format!("{} = NULL", name(c))).collect(), 1),
        _ => (set_cols.iter().map(|&c| format!("{} = DEFAULT", name(c))).collect(), 1),
    };
    let sql = format!("UPDATE {} SET {} WHERE {}", relation(root), sets.join(", "), where_clause(root, &cols, from));
    owner_may(cat, ctx.info, root, &cols, crate::acl::UPDATE, &set_cols).map_err(|e| sql_context(e, &sql))?;
    let f = Firing::new(ctx.storage, ctx.txn, cat, ctx.info, root, &set_cols).map(Firing::after);
    before_action(ctx, &f, Op::Update).map_err(|e| sql_context(e, &sql))?;
    let fam = Family::new(ctx.storage, ctx.txn, cat, ctx.info, root, set_cols.clone());
    let rows = crate::engine::TxnRows::new(ctx.storage, ctx.txn, cat);
    let ectx = ExecCtx::new(cat, &rows, &[], ctx.info);
    let mut done = Done::default();
    let target = crate::rewrite::resolve(cat, ctx.info, crate::rewrite::TargetRel::Table(root), crate::rewrite::Command::Update, &mut vec![])?;
    let run = |done: &mut Done| -> PgResult<()> {
        let mut changes = Vec::new();
        for ((i, key, old), &m) in hits.into_iter().zip(of) {
            let leaf = fam.leaf(all[m].0.oid)?;
            let mut new = leaf.to_root(&old);
            match action {
                FkAction::Cascade => {
                    let nk = affected[i].1.as_ref().expect("an update");
                    for (j, &c) in cols.iter().enumerate() {
                        new[c] = cast_datum(nk[j].clone(), ptypes[j], &root.columns[c].ty, false)?;
                    }
                }
                FkAction::SetNull => set_cols.iter().for_each(|&c| new[c] = Datum::Null),
                _ => {
                    for &c in &set_cols {
                        new[c] = crate::engine::eval_default(&rows, cat, root, c, ctx.info)?;
                    }
                }
            }
            let new = leaf.from_root(&new);
            changes.push(fam.before_update(leaf, key, old, new, &target, &ectx)?);
        }
        fam.write_updates(&changes, done)?;
        Ok(())
    };
    run(&mut done).map_err(|e| sql_context(e, &sql))?;
    for (oid, events) in done.events {
        let l = fam.leaf(oid)?;
        let updated: Vec<usize> = set_cols.iter().map(|&c| l.map.as_ref().map_or(c, |m| m[c])).collect();
        after_action(ctx, l.t, events, Op::Update, &updated)?;
    }
    if !done.moved.is_empty() {
        let moved: Vec<Event> = done.moved.into_iter().map(|(o, n)| Event::Update(o, n)).collect();
        referenced(ctx, root, &moved)?;
    }
    Ok(())
}

fn relation(t: &Table) -> String {
    format!("{}.{}", qname(names::schema_of(&t.name)), qname(names::bare(&t.name)))
}

fn qname(n: &str) -> String {
    format!("\"{}\"", n.replace('"', "\"\""))
}

/// ri_GenerateQual(): $n OPERATOR(pg_catalog.=) "col" AND ...
fn where_clause(t: &Table, cols: &[usize], first: usize) -> String {
    cols.iter().enumerate().map(|(j, &c)| format!("${} OPERATOR(pg_catalog.=) {}", first + j, qname(&t.columns[c].name))).collect::<Vec<_>>().join(" AND ")
}

/// ri_CheckPermissions(), and ExecCheckPermissions() for the RI queries:
/// they run as the table's owner, who may have given privileges up
fn owner_may(cat: &Catalog, info: &crate::analyze::SessionInfo, t: &Table, read: &[usize], mode: crate::acl::AclMode, updated: &[usize]) -> PgResult<()> {
    use crate::acl::{CLASS_REL, Kind, Need, SELECT};
    let owner = cat.sec.owner(CLASS_REL, t.oid);
    if cat.sec.is_superuser(owner) {
        return Ok(());
    }
    let schema = names::schema_of(&t.name);
    if cat.schemas.get(schema).is_some_and(|s| !cat.sec.schema_allows(schema, s.oid, owner, crate::acl::USAGE)) {
        return Err(crate::acl::denied(Kind::Schema, schema));
    }
    let name = |c: &usize| t.columns[*c].name.clone();
    let mut n = Need::new(t.oid, &t.name, Kind::Table, SELECT | mode, t.columns.iter().map(|c| c.name.clone()).collect());
    n.as_role = Some(owner);
    n.selected = read.iter().map(name).collect();
    n.updated = updated.iter().map(name).collect();
    crate::acl::check(cat, info, &[n], &Default::default())
}

/// SPI's error context for an RI query
fn sql_context(mut e: PgError, sql: &str) -> PgError {
    let line = format!("SQL statement \"{sql}\"");
    e.context = Some(match e.context.take() {
        Some(c) => format!("{c}\n{line}"),
        None => line,
    });
    e
}

/// An RI action's UPDATE of referencing rows: their NOT NULL and CHECK
/// constraints, then the write
fn apply_update(ctx: &mut RiCtx, t: &Table, changes: Vec<(Vec<Datum>, Row, Row)>, updated: &[usize]) -> PgResult<Vec<(Row, Row)>> {
    let checks = compile_checks(ctx.cat, ctx.info, t)?;
    let _hidden = crate::observe::hide();
    let f = Firing::new(ctx.storage, ctx.txn, ctx.cat, ctx.info, t, updated).map(Firing::after);
    before_action(ctx, &f, Op::Update)?;
    let rows = crate::engine::TxnRows::new(ctx.storage, ctx.txn, ctx.cat);
    let ectx = ExecCtx::new(ctx.cat, &rows, &[], ctx.info);
    let check = |new: &mut Row| checks.complete(t, new, &ectx);
    crate::engine::update_rows(ctx.storage, ctx.txn, (ctx.cat, ctx.info), t, f.as_ref(), changes, &check, false, &mut Vec::new())
}

/// The BEFORE STATEMENT triggers of a foreign key action's statement: once
/// for all actions on the table
fn before_action(ctx: &mut RiCtx, f: &Option<Firing>, op: Op) -> PgResult<()> {
    let Some(f) = f else { return Ok(()) };
    if ctx.open.as_ref().is_some_and(|(n, ops)| ops.contains(&op) && ctx.cat.tables.get(n).is_some_and(|t| t.oid == f.rel)) {
        return Ok(());
    }
    if ctx.actions.iter().any(|b| b.ops.contains(&op) && ctx.cat.tables.get(&b.table).is_some_and(|t| t.oid == f.rel)) {
        return Ok(());
    }
    f.statement(TriggerTiming::Before, op, &Changed::default())
}

/// What the change causes in turn: at once, or if the table has triggers
/// after the triggers of the statement so far
fn after_action(ctx: &mut RiCtx, t: &Table, events: Vec<Event>, op: Op, updated: &[usize]) -> PgResult<()> {
    if crate::trigger::of(ctx.cat, t.oid).is_empty() {
        return process(ctx, t, &events);
    }
    match ctx.actions.iter_mut().find(|b| b.table == t.name && b.ops == [op]) {
        Some(b) => {
            b.events.extend(events);
            b.updated.extend(updated);
        }
        None => ctx.actions.push(Batch { table: t.name.clone(), events, ops: vec![op], updated: updated.to_vec(), statement: false }),
    }
    Ok(())
}

/// Key sets of tables, built once per evaluation
struct KeySets<'s> {
    storage: &'s Storage,
    /// key values -> the row's storage key, under the snapshot
    /// with the table that has it, a partition perhaps
    sets: HashMap<(u32, Vec<usize>, String), BTreeMap<KeyVec, (u32, Vec<Datum>)>>,
    /// key values as of the latest commit -> the running transaction that
    /// has deleted every row with them, if any
    latest: HashMap<(u32, Vec<usize>, String), BTreeMap<KeyVec, Option<u64>>>,
}

impl KeySets<'_> {
    fn new(storage: &Storage) -> KeySets<'_> {
        KeySets { storage, sets: HashMap::new(), latest: HashMap::new() }
    }

    fn get(&mut self, txn: &Txn, cat: &Catalog, t: &Table, cols: &[usize], pk: &[&DataType]) -> PgResult<&BTreeMap<KeyVec, (u32, Vec<Datum>)>> {
        let id = (t.oid, cols.to_vec(), format!("{pk:?}"));
        if !self.sets.contains_key(&id) {
            let from = types(t, cols);
            let mut set = BTreeMap::new();
            for leaf in crate::inherit::leaves(cat, t) {
                let Some(cols) = cols.iter().map(|&c| leaf.column_index(&t.columns[c].name)).collect::<Option<Vec<_>>>() else { continue };
                for (key, row) in self.storage.scan(txn, leaf.oid)? {
                    let k = key_of(&row, &cols);
                    if k.iter().any(|d| d.is_null()) {
                        continue;
                    }
                    if let Some(c) = cmp_key(&k, &from, pk) {
                        set.insert(KeyVec(c), (leaf.oid, key));
                    }
                }
            }
            self.sets.insert(id.clone(), set);
        }
        Ok(&self.sets[&id])
    }

    fn get_latest(&mut self, txn: &Txn, t: &Table, cols: &[usize], pk: &[&DataType]) -> PgResult<&BTreeMap<KeyVec, Option<u64>>> {
        let id = (t.oid, cols.to_vec(), format!("{pk:?}"));
        if !self.latest.contains_key(&id) {
            let from = types(t, cols);
            let mut set = BTreeMap::new();
            for (_, row, deleter) in self.storage.scan_committed(txn, t.oid)? {
                let k = key_of(&row, cols);
                if k.iter().any(|d| d.is_null()) {
                    continue;
                }
                if let Some(c) = cmp_key(&k, &from, pk) {
                    let e = set.entry(KeyVec(c)).or_insert(deleter);
                    if deleter.is_none() {
                        *e = None;
                    }
                }
            }
            self.latest.insert(id.clone(), set);
        }
        Ok(&self.latest[&id])
    }
}

/// Run queued checks; the first violation is the error. A referenced key
/// that is found is locked until the transaction ends. The error can ask
/// the caller to wait (WAIT_SQLSTATE) and run the checks again.
/// ri_ReportViolation(): the key only for those who may read it
fn shown_key(cat: &Catalog, info: &crate::analyze::SessionInfo, t: &Table, cols: &[usize], key: &[Datum]) -> String {
    let names: Vec<String> = cols.iter().map(|&i| t.columns[i].name.clone()).collect();
    if !crate::policy::active(cat, info, t) && crate::aclcat::may_see(cat, info, t.oid, &names) { format!(" ({})=({})", names.join(", "), format_row(key)) } else { String::new() }
}

pub fn evaluate(storage: &Storage, txn: &Txn, cat: &Catalog, info: &crate::analyze::SessionInfo, pend: &[Pending]) -> PgResult<()> {
    if pend.is_empty() {
        return Ok(());
    }
    let shown = |t: &Table, cols: &[usize], key: &[Datum]| shown_key(cat, info, t, cols, key);
    let mut ks = KeySets::new(storage);
    let mut periods = Periods::default();
    let mut locked: BTreeSet<(u32, Vec<usize>, KeyVec)> = BTreeSet::new();
    for (n, p) in pend.iter().enumerate() {
        if let Pending::Trigger { trigger, rel, event, .. } = p {
            let Some(g) = crate::trigger::of(cat, *rel).iter().find(|t| t.oid == *trigger) else { continue };
            let Some(f) = cat.tables.values().find(|t| t.oid == *rel).and_then(|t| Firing::new(storage, txn, cat, info, t, &[])) else { continue };
            let (op, old, new) = event.parts();
            f.after().call(g, op, old, new, &Changed::default())?;
            // it may have changed any table
            ks = KeySets::new(storage);
            periods = Periods::default();
            continue;
        }
        if let Pending::Key { table, constraint, key } = p {
            let Some(t) = cat.tables.get(table) else { continue };
            if let Some(u) = t.unique.iter().find(|u| u.name == *constraint) {
                let later = |other: &[Datum]| pend[n + 1..].iter().any(|x| matches!(x, Pending::Key { table: a, constraint: b, key } if a == table && b == constraint && same(key, other)));
                crate::exclusion::recheck(storage, txn, t, u, key, &later)?;
            }
            continue;
        }
        let Some(fk) = find_fk(cat, p) else { continue };
        let Some((pt, pcols)) = ref_columns(cat, fk) else { continue };
        let ptypes = types(pt, &pcols);
        if fk.period {
            period(storage, txn, cat, info, p, fk, pt, &pcols, &mut periods)?;
            continue;
        }
        match p {
            Pending::Present { table, key, .. } => {
                let c = &cat.tables[table];
                let ctypes = types(c, &fk.columns);
                // the referencing row is still there (RI_FKey_check skips
                // rows deleted since)
                let own = cmp_key(key, &ctypes, &ctypes).unwrap_or_default();
                if !ks.get(txn, cat, c, &fk.columns, &ctypes)?.contains_key(&KeyVec(own)) {
                    continue;
                }
                owner_may(cat, info, pt, &pcols, crate::acl::UPDATE, &[])?;
                let present = match cmp_key(key, &ctypes, &ptypes) {
                    Some(k) => ks.get(txn, cat, pt, &pcols, &ptypes)?.get(&KeyVec(k)).cloned(),
                    None => None,
                };
                let Some(row_key) = present else {
                    return Err(PgError::new(code::FOREIGN_KEY_VIOLATION, format!("insert or update on table \"{}\" violates foreign key constraint \"{}\"", c.name, fk.name))
                        .with_constraint(&c.name, &fk.name)
                        .with_detail(format!("Key{} is not present in table \"{}\".", shown(c, &fk.columns, key), pt.name)));
                };
                let (home, row_key) = row_key;
                if locked.insert((home, pcols.clone(), KeyVec(row_key.clone()))) {
                    let cols: Vec<usize> = match cat.table_by_oid(home) {
                        Some(h) if h.oid != pt.oid => pcols.iter().filter_map(|&c| h.column_index(&pt.columns[c].name)).collect(),
                        _ => pcols.clone(),
                    };
                    storage.lock_key_share(txn, home, &row_key, &cols)?;
                }
            }
            Pending::Trigger { .. } | Pending::Key { .. } => {}
            Pending::Unreferenced { table, key, on, .. } => {
                let c = &cat.tables[table];
                let (cn, fkn) = as_declared(cat, c, fk);
                let fkn = at_partition(cat, info, &fkn, (c, pt), on);
                let k = KeyVec(cmp_key(key, &ptypes, &ptypes).unwrap_or_default());
                // ri_Check_Pk_Match(): another row has the key now
                if ks.get(txn, cat, pt, &pcols, &ptypes)?.contains_key(&k) {
                    continue;
                }
                let sql = format!("SELECT 1 FROM ONLY {} x WHERE {} FOR KEY SHARE OF x", relation(c), where_clause(c, &fk.columns, 1));
                owner_may(cat, info, c, &fk.columns, crate::acl::UPDATE, &[]).map_err(|e| sql_context(e, &sql))?;
                let referenced = ks.get_latest(txn, c, &fk.columns, &ptypes)?.get(&k).copied();
                if let Some(Some(deleter)) = referenced {
                    return Err(storage.wait_error(txn, deleter));
                }
                if referenced.is_some() {
                    return Err(PgError::new(
                        code::FOREIGN_KEY_VIOLATION,
                        format!("update or delete on table \"{}\" violates foreign key constraint \"{}\" on table \"{}\"", on, fkn, cn),
                    )
                    .with_constraint(&cn, &fkn)
                    .with_detail(format!("Key{} is still referenced from table \"{}\".", shown(pt, &pcols, key), cn)));
                }
            }
        }
    }
    Ok(())
}

/// The rows of tables by their keys without the period: the period, the
/// partition and the key of the row there, and the transaction that deletes it
#[derive(Default)]
struct Periods {
    snapshot: HashMap<(u32, Vec<usize>), PeriodRows>,
    latest: HashMap<(u32, Vec<usize>), PeriodRows>,
}

type PeriodRows = BTreeMap<KeyVec, Vec<(Datum, u32, Vec<Datum>, Option<u64>)>>;

impl Periods {
    /// `latest`: as of the latest commit, not of the snapshot
    fn of(&mut self, storage: &Storage, txn: &Txn, cat: &Catalog, t: &Table, cols: &[usize], latest: bool) -> PgResult<&PeriodRows> {
        let id = (t.oid, cols.to_vec());
        let all = if latest { &mut self.latest } else { &mut self.snapshot };
        if !all.contains_key(&id) {
            let mut set = PeriodRows::new();
            for leaf in crate::inherit::leaves(cat, t) {
                let Some(cols) = cols.iter().map(|&c| leaf.column_index(&t.columns[c].name)).collect::<Option<Vec<_>>>() else { continue };
                let rows: Vec<(Vec<Datum>, Row, Option<u64>)> = match latest {
                    true => storage.scan_committed(txn, leaf.oid)?,
                    false => storage.scan(txn, leaf.oid)?.into_iter().map(|(k, r)| (k, r, None)).collect(),
                };
                for (key, row, deleter) in rows {
                    let mut k = key_of(&row, &cols);
                    if !k.iter().any(Datum::is_null)
                        && let Some(p) = k.pop()
                    {
                        set.entry(KeyVec(k)).or_default().push((p, leaf.oid, key, deleter));
                    }
                }
            }
            all.insert(id.clone(), set);
        }
        Ok(&all[&id])
    }
}

/// $n <@ range_agg(the periods that overlap `what`); with the rows that
/// have them
fn covered<'r>(rows: Option<&'r Vec<(Datum, u32, Vec<Datum>, Option<u64>)>>, period: &Datum, what: &Datum) -> PgResult<Option<Vec<&'r (Datum, u32, Vec<Datum>, Option<u64>)>>> {
    use crate::adt::rangetypes::{RangeOp, call, range_agg};
    let test = |op, a: &Datum, b: &Datum| call(op, &[a.clone(), b.clone()], &DataType::Bool).map(|d| d == Datum::Bool(true));
    let mut found = Vec::new();
    for r in rows.into_iter().flatten() {
        if test(RangeOp::Overlaps, &r.0, period)? {
            found.push(r);
        }
    }
    let oid = match what {
        Datum::Range(r) => crate::pgcat::get_range_multirange(r.oid),
        Datum::Multirange(m) => m.oid,
        _ => return Ok(None),
    };
    let all = range_agg(&found.iter().map(|r| r.0.clone()).collect::<Vec<_>>(), oid)?;
    Ok((!all.is_null() && test(RangeOp::ContainedBy, what, &all)?).then_some(found))
}

/// The checks of a foreign key with PERIOD: the rows with the same key
/// together have to cover the period
#[allow(clippy::too_many_arguments)]
fn period(storage: &Storage, txn: &Txn, cat: &Catalog, info: &crate::analyze::SessionInfo, p: &Pending, fk: &ForeignKey, pt: &Table, pcols: &[usize], periods: &mut Periods) -> PgResult<()> {
    let ptypes = types(pt, pcols);
    let n = pcols.len() - 1;
    match p {
        Pending::Present { table, key, .. } => {
            let c = &cat.tables[table];
            let ctypes = types(c, &fk.columns);
            let there = periods.of(storage, txn, cat, c, &fk.columns, false)?.get(&KeyVec(key[..n].to_vec())).is_some_and(|v| v.iter().any(|r| compare_datums(&r.0, &key[n]).is_eq()));
            if !there {
                return Ok(());
            }
            owner_may(cat, info, pt, pcols, crate::acl::UPDATE, &[])?;
            let Some(rows) = present(storage, txn, cat, pt, pcols, &ctypes, &ptypes, key, periods)? else {
                return Err(PgError::new(code::FOREIGN_KEY_VIOLATION, format!("insert or update on table \"{}\" violates foreign key constraint \"{}\"", c.name, fk.name))
                    .with_constraint(&c.name, &fk.name)
                    .with_detail(format!("Key{} is not present in table \"{}\".", shown_key(cat, info, c, &fk.columns, key), pt.name)));
            };
            for (home, row_key) in rows {
                let cols: Vec<usize> = match cat.table_by_oid(home) {
                    Some(h) if h.oid != pt.oid => pcols.iter().filter_map(|&c| h.column_index(&pt.columns[c].name)).collect(),
                    _ => pcols.to_vec(),
                };
                storage.lock_key_share(txn, home, &row_key, &cols)?;
            }
        }
        Pending::Unreferenced { table, key, on, .. } => {
            use crate::adt::rangetypes::{RangeOp, call};
            let c = &cat.tables[table];
            let (cn, fkn) = as_declared(cat, c, fk);
            let fkn = at_partition(cat, info, &fkn, (c, pt), on);
            let prefix = KeyVec(key[..n].to_vec());
            let theirs: Vec<(Datum, Option<u64>)> = periods.of(storage, txn, cat, c, &fk.columns, true)?.get(&prefix).map_or(vec![], |v| v.iter().map(|r| (r.0.clone(), r.3)).collect());
            for (period, deleter) in theirs {
                // what the old row had of it
                let part = call(RangeOp::Intersect, &[period.clone(), key[n].clone()], ptypes[n])?;
                if crate::adt::rangetypes::whole(&part).is_none() {
                    continue;
                }
                let rows = periods.of(storage, txn, cat, pt, pcols, false)?.get(&prefix);
                if covered(rows, &part, &part)?.is_some() {
                    continue;
                }
                if let Some(d) = deleter {
                    return Err(storage.wait_error(txn, d));
                }
                return Err(PgError::new(code::FOREIGN_KEY_VIOLATION, format!("update or delete on table \"{on}\" violates foreign key constraint \"{fkn}\" on table \"{cn}\""))
                    .with_constraint(&cn, &fkn)
                    .with_detail(format!("Key{} is still referenced from table \"{cn}\".", shown_key(cat, info, pt, pcols, key))));
            }
        }
        _ => {}
    }
    Ok(())
}

/// The referenced rows that cover a key with a period: their tables and keys
#[allow(clippy::too_many_arguments, clippy::type_complexity)]
fn present(storage: &Storage, txn: &Txn, cat: &Catalog, pt: &Table, pcols: &[usize], ctypes: &[&DataType], ptypes: &[&DataType], key: &[Datum], periods: &mut Periods) -> PgResult<Option<Vec<(u32, Vec<Datum>)>>> {
    let n = pcols.len() - 1;
    let prefix: Option<Vec<Datum>> = key[..n].iter().zip(ctypes.iter().zip(ptypes)).map(|(d, (from, to))| if from == to { Some(d.clone()) } else { cast_datum(d.clone(), from, to, false).ok() }).collect();
    let Some(prefix) = prefix else { return Ok(None) };
    let rows = periods.of(storage, txn, cat, pt, pcols, false)?.get(&KeyVec(prefix));
    Ok(covered(rows, &key[n], &key[n])?.map(|v| v.into_iter().map(|r| (r.1, r.2.clone())).collect()))
}

/// RI_Initial_Check(): ALTER TABLE ... ADD FOREIGN KEY / VALIDATE
/// CONSTRAINT over the existing rows
pub fn initial_check(storage: &Storage, txn: &Txn, cat: &Catalog, info: &crate::analyze::SessionInfo, c: &Table, fk: &ForeignKey) -> PgResult<()> {
    let Some((pt, pcols)) = ref_columns(cat, fk) else { return Ok(()) };
    // one query as the current role, or else a check of each row
    let of = |t: &Table, cols: &[usize]| cols.iter().map(|&i| t.columns[i].name.clone()).collect::<Vec<_>>();
    let one = crate::aclcat::may_see(cat, info, pt.oid, &of(pt, &pcols)) && crate::aclcat::may_see(cat, info, c.oid, &of(c, &fk.columns));
    let ptypes = types(pt, &pcols);
    let ctypes = types(c, &fk.columns);
    let mut ks = KeySets::new(storage);
    let mut periods = Periods::default();
    for (_, row) in storage.scan(txn, c.oid)? {
        let k = key_of(&row, &fk.columns);
        let nulls = k.iter().filter(|d| d.is_null()).count();
        if nulls > 0 {
            if fk.match_full && nulls < k.len() {
                return Err(PgError::new(code::FOREIGN_KEY_VIOLATION, format!("insert or update on table \"{}\" violates foreign key constraint \"{}\"", c.name, fk.name))
                        .with_constraint(&c.name, &fk.name)
                    .with_detail("MATCH FULL does not allow mixing of null and nonnull key values."));
            }
            continue;
        }
        if !one {
            owner_may(cat, info, pt, &pcols, crate::acl::UPDATE, &[])?;
        }
        let present = match cmp_key(&k, &ctypes, &ptypes) {
            _ if fk.period => present(storage, txn, cat, pt, &pcols, &ctypes, &ptypes, &k, &mut periods)?.is_some(),
            Some(x) => ks.get(txn, cat, pt, &pcols, &ptypes)?.contains_key(&KeyVec(x)),
            None => false,
        };
        if !present {
            return Err(PgError::new(code::FOREIGN_KEY_VIOLATION, format!("insert or update on table \"{}\" violates foreign key constraint \"{}\"", c.name, fk.name))
                        .with_constraint(&c.name, &fk.name)
                .with_detail(format!("Key{} is not present in table \"{}\".", shown_key(cat, info, c, &fk.columns, &k), pt.name)));
        }
    }
    Ok(())
}

/// A partition's foreign key that is that of the partitioned table: the
/// names there, as ri_ReportViolation() has them for the referenced side
pub fn as_declared(cat: &Catalog, c: &Table, fk: &ForeignKey) -> (String, String) {
    let bare = |t: &Table| t.name.clone();
    let Some(up) = cat.table_by_oid(fk.from) else { return (bare(c), fk.name.clone()) };
    let cols: Vec<&String> = fk.columns.iter().map(|&k| &c.columns[k].name).collect();
    let own = up.fkeys.iter().find(|f| f.from == 0 && f.ref_table == fk.ref_table && f.columns.iter().map(|&k| &up.columns[k].name).eq(cols.iter().copied()));
    (bare(up), own.map_or_else(|| fk.name.clone(), |f| f.name.clone()))
}

/// The name that a foreign key of `c` has for a partition of the referenced
/// table. PostgreSQL has a constraint for each, numbered by the bounds of the
/// partitions that were there first, then as others come
/// (addFkRecurseReferenced, CloneFkReferenced)
fn at_partition(cat: &Catalog, info: &crate::analyze::SessionInfo, name: &str, (c, pt): (&Table, &Table), part: &str) -> String {
    if !pt.partitioned() || pt.name == part {
        return name.to_string();
    }
    fn walk<'c>(cat: &'c Catalog, info: &crate::analyze::SessionInfo, t: &'c Table, out: &mut Vec<(&'c Table, u32)>) {
        for (oid, _) in crate::partition::desc(cat, info, t).iter().flat_map(|d| &d.parts) {
            let Some(p) = cat.table_by_oid(*oid) else { continue };
            out.push((p, t.oid));
            if p.partitioned() {
                walk(cat, info, p, out);
            }
        }
    }
    let mut all = Vec::new();
    walk(cat, info, pt, &mut all);
    all.sort_by_key(|(p, _)| if p.oid < c.oid { 0 } else { p.oid });
    let mut named = HashMap::from([(pt.oid, name.to_string())]);
    let mut taken = BTreeSet::new();
    for (p, above) in all {
        let base = if p.oid < c.oid { name } else { named.get(&above).map_or(name, String::as_str) };
        let n = (1..).map(|n| format!("{base}_{n}")).find(|n| !taken.contains(n)).expect("there are enough numbers");
        if p.name == part || names::bare(&p.name) == part {
            return n;
        }
        taken.insert(n.clone());
        named.insert(p.oid, n);
    }
    name.to_string()
}

/// RI_PartitionRemove_Check(): no row refers to one of the partition `part`
/// of `t`, which `fk` of `r` references
#[allow(clippy::too_many_arguments)]
pub fn check_detach(storage: &Storage, txn: &Txn, cat: &Catalog, info: &crate::analyze::SessionInfo, t: &Table, part: &Table, r: &Table, fk: &ForeignKey) -> PgResult<()> {
    let Some((_, pcols)) = ref_columns(cat, fk) else { return Ok(()) };
    let ptypes = types(t, &pcols);
    let Some(cols) = pcols.iter().map(|&c| part.column_index(&t.columns[c].name)).collect::<Option<Vec<_>>>() else { return Ok(()) };
    let gone = |k: &[Datum]| {
        let names: Vec<String> = fk.columns.iter().map(|&c| r.columns[c].name.clone()).collect();
        let name = at_partition(cat, info, &fk.name, (r, t), &part.name);
        Err(PgError::new(code::FOREIGN_KEY_VIOLATION, format!("removing partition \"{}\" violates foreign key constraint \"{name}\"", names::bare(&part.name)))
            .with_constraint(&r.name, &name)
            .with_detail(format!("Key ({})=({}) is still referenced from table \"{}\".", names.join(", "), format_row(k), names::bare(&r.name))))
    };
    if fk.period {
        use crate::adt::rangetypes::{RangeOp, call};
        let mut there = Periods::default();
        let there = there.of(storage, txn, cat, part, &cols, false)?;
        let mut mine = Periods::default();
        for (k, rows) in mine.of(storage, txn, cat, r, &fk.columns, false)? {
            for (period, ..) in rows {
                for p in there.get(k).into_iter().flatten() {
                    if call(RangeOp::Overlaps, &[p.0.clone(), period.clone()], &DataType::Bool)? == Datum::Bool(true) {
                        let mut k = k.0.clone();
                        k.push(period.clone());
                        return gone(&k);
                    }
                }
            }
        }
        return Ok(());
    }
    let mut ks = KeySets::new(storage);
    let there = ks.get(txn, cat, part, &cols, &ptypes)?.clone();
    let mut mine = KeySets::new(storage);
    for k in mine.get(txn, cat, r, &fk.columns, &ptypes)?.keys() {
        if there.contains_key(k) {
            return gone(&k.0);
        }
    }
    Ok(())
}
