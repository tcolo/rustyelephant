//! INSERT, UPDATE and DELETE on a table with partitions or with tables that
//! inherit from it: execPartition.c (ExecSetupPartitionTupleRouting,
//! ExecPrepareTupleRouting, ExecCrossPartitionUpdate) and the parts of
//! nodeModifyTable.c with several result relations.
//!
//! The statement is analyzed for the table it names (the root), and all its
//! expressions read rows of that shape. The rows themselves are written, with
//! their triggers and constraints, as those of the table they are in (a
//! leaf).
//!
//! Portions Copyright (c) 1996-2026, PostgreSQL Global Development Group
//! Portions Copyright (c) 1994, Regents of the University of California

use crate::analyze::SessionInfo;
use crate::catalog::{Catalog, Row, Table};
use crate::engine::{self, KeyVec};
use crate::error::{PgError, PgResult, code};
use crate::exec::ExecCtx;
use crate::names;
use crate::partition::{convert, convert_back};
use crate::plan::BExpr;
use crate::rewrite::Target;
use crate::ri::{Batch, Event, RiCtx, RiState};
use crate::storage::{Storage, Txn, WriteMode};
use crate::trigger::{Firing, Op};
use crate::types::Datum;
use crate::ast::TriggerTiming;
use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

/// A table whose rows the statement changes (ResultRelInfo)
pub(crate) struct Leaf<'c> {
    pub t: &'c Table,
    /// where the root's columns are here
    pub map: Option<Vec<usize>>,
    pub fire: Option<Firing<'c>>,
    pub checks: crate::generated::RowRules,
}

impl Leaf<'_> {
    pub fn from_root(&self, row: &Row) -> Row {
        convert(row, &self.map, self.t.columns.len())
    }
    pub fn to_root(&self, row: &Row) -> Row {
        convert_back(row, &self.map)
    }
    /// Does each row have to be written before the next one is looked at?
    pub fn by_row(&self, op: Op) -> bool {
        self.fire.as_ref().is_some_and(|f| f.by_row(op))
    }
}

pub(crate) struct Family<'c> {
    pub storage: &'c Storage,
    pub txn: &'c Txn,
    pub cat: &'c Catalog,
    pub info: &'c SessionInfo,
    pub root: &'c Table,
    /// the columns of the root that UPDATE sets
    pub updated: Vec<usize>,
    leaves: RefCell<HashMap<u32, Rc<Leaf<'c>>>>,
}

/// What was done, in order, for the triggers and foreign keys afterwards
#[derive(Default)]
pub(crate) struct Done {
    /// by table, in the order they were met
    pub events: Vec<(u32, Vec<Event>)>,
    /// rows that went from one partition to another: before and after, as the
    /// root's
    pub moved: Vec<(Row, Row)>,
}

impl Done {
    pub fn add(&mut self, oid: u32, e: Event) {
        match self.events.iter_mut().find(|x| x.0 == oid) {
            Some(x) => x.1.push(e),
            None => self.events.push((oid, vec![e])),
        }
    }
}

/// A row to change: where it is, and how the root's query sees it
pub(crate) struct Place {
    pub oid: u32,
    pub key: Vec<Datum>,
}

/// The oid and key that an Append with Tag::Key has after its columns
pub(crate) fn place(oid: &Datum, key: &Datum) -> Option<Place> {
    match (oid, key) {
        (Datum::Oid(o), Datum::Record(k)) => Some(Place { oid: *o, key: k.vals.clone() }),
        _ => None,
    }
}

/// tableoid as a column of the scan
pub(crate) fn table_oid_column(e: &BExpr, at: usize) -> BExpr {
    e.transform(&mut |x| match x {
        BExpr::TableOid => Some(BExpr::Column(at)),
        // (the next one is the key)
        BExpr::Ctid => Some(BExpr::Column(at + 1)),
        _ => None,
    })
}

/// One changed row of UPDATE
pub(crate) enum Change<'c> {
    /// left alone by a trigger
    None,
    Here { leaf: Rc<Leaf<'c>>, key: Vec<Datum>, old: Row, new: Row },
    /// to another partition
    Moved { leaf: Rc<Leaf<'c>>, key: Vec<Datum>, old: Row, to: Rc<Leaf<'c>>, new: Row },
}

impl Change<'_> {
    /// the oid of its table, and the rows before and after as the root's
    pub fn as_root(&self) -> Option<(u32, Row, Row)> {
        match self {
            Change::None => None,
            Change::Here { leaf, old, new, .. } => Some((leaf.t.oid, leaf.to_root(old), leaf.to_root(new))),
            Change::Moved { leaf, old, to, new, .. } => Some((to.t.oid, leaf.to_root(old), to.to_root(new))),
        }
    }
}

impl<'c> Family<'c> {
    pub fn new(storage: &'c Storage, txn: &'c Txn, cat: &'c Catalog, info: &'c SessionInfo, root: &'c Table, updated: Vec<usize>) -> Self {
        Family { storage, txn, cat, info, root, updated, leaves: Default::default() }
    }

    /// ExecInitResultRelation()
    pub fn leaf(&self, oid: u32) -> PgResult<Rc<Leaf<'c>>> {
        if let Some(l) = self.leaves.borrow().get(&oid) {
            return Ok(l.clone());
        }
        let t = self.cat.table_by_oid(oid).ok_or_else(|| PgError::new("XX000", "a table of the statement is missing"))?;
        crate::foreign::check_reachable(self.cat, t)?;
        let map = self.root.map_to(t);
        let updated: Vec<usize> = self.updated.iter().map(|&c| map.as_ref().map_or(c, |m| m[c])).collect();
        let l = Rc::new(Leaf { t, fire: Firing::new(self.storage, self.txn, self.cat, self.info, t, &updated), checks: crate::ri::compile_checks(self.cat, self.info, t)?, map });
        self.leaves.borrow_mut().insert(oid, l.clone());
        Ok(l)
    }

    /// ExecPrepareTupleRouting(): the partition for a row, and the row there
    pub fn route(&self, row: &Row, ctx: &ExecCtx) -> PgResult<(Rc<Leaf<'c>>, Row)> {
        // the table can itself be a partition
        crate::partition::check_fits(self.cat, self.info, self.root, row, ctx)?;
        let to = crate::partition::route(self.cat, self.info, self.root, row, ctx)?;
        let l = self.leaf(to.oid)?;
        let r = l.from_root(row);
        Ok((l, r))
    }

    /// ExecConstraints() and ExecPartitionCheck(): an error shows the row as
    /// one of the table that the statement names
    fn check(&self, leaf: &Leaf, row: &mut Row, target: &Target, ctx: &ExecCtx) -> PgResult<()> {
        target.complete(&target.policies, &leaf.checks, leaf.t, row, &|r| leaf.to_root(r), ctx).map_err(|e| {
            if leaf.map.is_some() && e.extra.as_ref().is_some_and(|x| x.row.as_ref().is_some_and(|r| r.0 == leaf.t.oid)) { e.with_row(self.root.oid, &crate::generated::shown(self.root, &leaf.to_root(row))) } else { e }
        })
    }

    /// The BEFORE ROW INSERT triggers, and the constraints. `last`: nothing
    /// else is decided about the row, so that the views check it
    pub fn before_insert(&self, leaf: &Leaf, row: Row, target: &Target, last: bool, ctx: &ExecCtx) -> PgResult<Option<Row>> {
        let mut row = row;
        if let Some(f) = leaf.fire.as_ref().filter(|f| f.by_row(Op::Insert)) {
            match f.row(TriggerTiming::Before, Op::Insert, None, Some(&row))? {
                Some(r) => row = r,
                None => return Ok(None),
            }
            // (a trigger of the partition itself: the constraint says it)
            let above = f.triggers().iter().filter(|t| t.inherited != 0 && t.def.row && t.def.timing == TriggerTiming::Before && t.on(Op::Insert)).map(|t| t.def.name.as_str()).next_back();
            if let Some(name) = above
                && leaf.t.bound.is_some()
                && !crate::partition::fits(self.cat, self.info, leaf.t, &row, ctx)?
            {
                return Err(PgError::new(code::FEATURE_NOT_SUPPORTED, "moving row to another partition during a BEFORE FOR EACH ROW trigger is not supported")
                    .with_detail(format!("Before executing trigger \"{name}\", the row was to be in partition \"{}.{}\".", names::schema_of(&leaf.t.name), names::bare(&leaf.t.name))));
            }
        }
        self.check(leaf, &mut row, target, ctx)?;
        if last {
            target.check_new_row(&leaf.to_root(&row), ctx)?;
        }
        Ok(Some(row))
    }

    /// The stored row at a place
    pub fn stored(&self, leaf: &Leaf, key: &[Datum], seen: &Row) -> PgResult<Row> {
        if leaf.map.is_none() {
            return Ok(seen.clone());
        }
        // (it has columns that the root does not know)
        self.storage.get(self.txn, leaf.t.oid, key)?.ok_or_else(crate::storage::serialization_failure)
    }

    /// ExecUpdatePrologue() and ExecUpdateAct(), up to the writes: `new` has
    /// the columns that the statement sets
    pub fn before_update(&self, leaf: Rc<Leaf<'c>>, key: Vec<Datum>, old: Row, new: Row, target: &Target, ctx: &ExecCtx) -> PgResult<Change<'c>> {
        let mut new = new;
        if let Some(f) = leaf.fire.as_ref().filter(|f| f.by_row(Op::Update)) {
            engine::not_modified_by_call(self.storage, self.txn, leaf.t, &key, "updated")?;
            match f.row(TriggerTiming::Before, Op::Update, Some(&old), Some(&new))? {
                Some(r) => new = r,
                None => return Ok(Change::None),
            }
        }
        if self.root.partitioned() && !crate::partition::fits(self.cat, self.info, leaf.t, &new, ctx)? {
            // ExecCrossPartitionUpdateForeignKey()
            for a in self.cat.ancestors(leaf.t).into_iter().take_while(|a| a.oid != self.root.oid) {
                if self.cat.referencing(&a.name).iter().any(|(_, f)| f.from == 0) {
                    let (a, root) = (names::bare(&a.name), names::bare(&self.root.name));
                    return Err(PgError::new(code::FEATURE_NOT_SUPPORTED, "cannot move tuple across partitions when a non-root ancestor of the source partition is directly referenced in a foreign key")
                        .with_detail(format!("A foreign key points to ancestor \"{a}\" but not the root ancestor \"{root}\"."))
                        .with_hint(format!("Consider defining the foreign key on table \"{root}\".")));
                }
            }
            // ExecCrossPartitionUpdate()
            if let Some(f) = leaf.fire.as_ref().filter(|f| f.by_row(Op::Delete))
                && f.row(TriggerTiming::Before, Op::Delete, Some(&old), None)?.is_none()
            {
                return Ok(Change::None);
            }
            let (to, row) = self.route(&leaf.to_root(&new), ctx)?;
            return Ok(match self.before_insert(&to, row, target, true, ctx)? {
                Some(new) => Change::Moved { leaf, key, old, to, new },
                None => Change::None,
            });
        }
        self.check(&leaf, &mut new, target, ctx)?;
        target.check_new_row(&leaf.to_root(&new), ctx)?;
        Ok(Change::Here { leaf, key, old, new })
    }

    /// Write updates: all of a table at once, so that only the result has to
    /// be unique. Which of them were done
    pub fn write_updates(&self, changes: &[Change<'c>], done: &mut Done) -> PgResult<Vec<bool>> {
        let mut written = vec![false; changes.len()];
        // rows leave their old places first
        for (i, c) in changes.iter().enumerate() {
            if let Change::Moved { leaf, key, old, .. } = c {
                let gone = engine::write_removal(self.storage, self.txn, (self.cat, self.info), leaf.t, vec![(key.clone(), old.clone())], WriteMode::Move, &mut vec![])?;
                written[i] = !gone.is_empty();
            }
        }
        let mut tables: Vec<(Rc<Leaf<'c>>, Vec<usize>)> = Vec::new();
        for (i, c) in changes.iter().enumerate() {
            if let Change::Here { leaf, .. } = c {
                match tables.iter_mut().find(|t| t.0.t.oid == leaf.t.oid) {
                    Some(t) => t.1.push(i),
                    None => tables.push((leaf.clone(), vec![i])),
                }
            }
        }
        for (leaf, list) in &tables {
            let triples: Vec<(Vec<Datum>, Row, Row)> = list
                .iter()
                .filter_map(|&i| match &changes[i] {
                    Change::Here { key, old, new, .. } => Some((key.clone(), old.clone(), new.clone())),
                    _ => None,
                })
                .collect();
            let mut w = Vec::new();
            engine::write_update(self.storage, self.txn, (self.cat, self.info), leaf.t, &triples, &mut w)?;
            for (&i, w) in list.iter().zip(w) {
                written[i] = w;
            }
        }
        for (i, c) in changes.iter().enumerate().filter(|(i, _)| written[*i]) {
            match c {
                Change::None => {}
                Change::Here { leaf, old, new, .. } => done.add(leaf.t.oid, Event::Update(old.clone(), new.clone())),
                Change::Moved { leaf, old, to, new, .. } => {
                    engine::write_insert(self.storage, self.txn, (self.cat, self.info), to.t, std::slice::from_ref(new))?;
                    done.add(leaf.t.oid, Event::Moved(old.clone()));
                    done.add(to.t.oid, Event::Insert(new.clone()));
                    done.moved.push((leaf.to_root(old), to.to_root(new)));
                }
            }
            let _ = i;
        }
        Ok(written)
    }

    /// The end of the statement: foreign keys and AFTER triggers, those of
    /// the statement for the root alone
    pub fn after(&self, ri: &mut RiState, done: Done, ops: Vec<Op>) -> PgResult<()> {
        let mut captured = Vec::new();
        for (oid, events) in &done.events {
            let l = self.leaf(*oid)?;
            for e in events {
                captured.push(match e {
                    Event::Insert(n) => Event::Insert(l.to_root(n)),
                    Event::Update(o, n) => Event::Update(l.to_root(o), l.to_root(n)),
                    Event::Delete(o) | Event::Moved(o) => Event::Delete(l.to_root(o)),
                });
            }
        }
        // a row that moved is an UPDATE to the transition tables too
        if !done.moved.is_empty() && ops.contains(&Op::Update) {
            let key = |r: &Row| KeyVec(r.clone());
            for (o, n) in &done.moved {
                captured.retain(|e| match e {
                    Event::Delete(x) => key(x) != key(o),
                    Event::Insert(x) => key(x) != key(n),
                    _ => true,
                });
                captured.push(Event::Update(o.clone(), n.clone()));
            }
        }
        let mut ctx = RiCtx::new(self.storage, self.txn, self.cat, self.info, ri);
        for (oid, events) in done.events {
            let l = self.leaf(oid)?;
            let updated: Vec<usize> = self.updated.iter().map(|&c| l.map.as_ref().map_or(c, |m| m[c])).collect();
            crate::ri::after_statement(&mut ctx, l.t, Batch { table: l.t.name.clone(), events, ops: vec![], updated, ..Default::default() })?;
        }
        if !done.moved.is_empty() {
            crate::ri::moved_rows(&mut ctx, self.root, done.moved.into_iter().map(|(o, n)| Event::Update(o, n)).collect())?;
        }
        crate::ri::after_statement(&mut ctx, self.root, Batch { table: self.root.name.clone(), events: captured, ops, updated: self.updated.clone(), statement: true })
    }
}

