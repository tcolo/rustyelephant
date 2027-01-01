//! Port of parts of src/backend/commands/repack.c (PostgreSQL 19.0):
//! CLUSTER, REPACK and ALTER TABLE ... CLUSTER ON.
//!
//! Portions Copyright (c) 1996-2026, PostgreSQL Global Development Group
//! Portions Copyright (c) 1994, Regents of the University of California
//!
//! The rows of a table with a primary key are always in the order of that,
//! so only the index is marked. The rows of another one get new keys.

use crate::acl::{self, CLASS_REL, Kind, MAINTAIN};
use crate::analyze::SessionInfo;
use crate::ast::{AlterAction, AlterTableStmt, ClusterStmt};
use crate::catalog::{Catalog, IndexMore, Table};
use crate::engine::{Database, ExecResult};
use crate::error::{PgError, PgResult, code};
use crate::names;
use crate::pg_err;
use crate::storage::Txn;
use std::sync::Arc;

fn marked(m: &Option<Arc<IndexMore>>) -> bool {
    m.as_ref().is_some_and(|m| m.clustered)
}

/// The index that the table was clustered by last (indisclustered)
pub fn clustered_index(t: &Table) -> Option<String> {
    let of_key = t.unique.iter().filter(|u| u.primary && marked(&u.more)).map(|u| u.name.clone());
    of_key.chain(t.indexes.iter().filter(|i| marked(&i.more)).map(|i| i.name.clone())).next()
}

/// mark_index_clustered()
pub fn mark(t: &mut Table, index: Option<&str>) {
    let set = |name: &str, more: &mut Option<Arc<IndexMore>>| {
        let on = index == Some(name);
        if marked(more) != on {
            let mut m = more.as_deref().cloned().unwrap_or_default();
            m.clustered = on;
            *more = m.settled();
        }
    };
    for u in t.unique.iter_mut().filter(|u| u.primary) {
        set(&u.name, &mut u.more);
    }
    for i in &mut t.indexes {
        set(&i.name, &mut i.more);
    }
}

/// determine_clustered_index() and check_index_is_clusterable()
pub fn check_index(cat: &Catalog, t: &Table, name: &str) -> PgResult<()> {
    let bare = names::bare(name);
    if t.unique.iter().any(|u| u.primary && u.name == bare) {
        return if t.pk_invalid { pg_err!(code::FEATURE_NOT_SUPPORTED, "cannot cluster on invalid index \"{bare}\"") } else { Ok(()) };
    }
    let Some(i) = t.indexes.iter().find(|i| i.name == bare) else {
        let _ = cat;
        return pg_err!(code::UNDEFINED_OBJECT, "index \"{bare}\" for table \"{}\" does not exist", names::bare(&t.name));
    };
    if !matches!(i.method(), crate::opclasscmds::BTREE | 783) {
        return pg_err!(code::FEATURE_NOT_SUPPORTED, "cannot cluster on index \"{bare}\" because access method does not support clustering");
    }
    if i.more.as_ref().is_some_and(|m| m.pred.is_some()) {
        return pg_err!(code::FEATURE_NOT_SUPPORTED, "cannot cluster on partial index \"{bare}\"");
    }
    if !i.valid {
        return pg_err!(code::FEATURE_NOT_SUPPORTED, "cannot cluster on invalid index \"{bare}\"");
    }
    Ok(())
}

/// ExecRepack()
pub fn exec(db: &Database, txn: &Txn, cat: &Catalog, info: &SessionInfo, c: &ClusterStmt) -> PgResult<ExecResult> {
    let what = if c.repack { "REPACK" } else { "CLUSTER" };
    let mut r = ExecResult::command(what);
    let allowed = |oid: u32| cat.sec.allows(Kind::Table, CLASS_REL, oid, info.me.role, MAINTAIN);
    let run = |table: &str, index: Option<String>, mark: bool| -> PgResult<()> {
        let a = AlterTableStmt { view: false, foreign: false, matview: false, only: true, table: table.into(), if_exists: false, actions: vec![AlterAction::Cluster { index, mark, rewrite: true }] };
        crate::engine::alter_table(&db.storage, txn, &*db.catalog(txn, info)?, info, &a)?;
        Ok(())
    };
    let mut skipped = |t: &Table| r.notices.push(("WARNING", format!("permission denied to execute {what} on \"{}\", skipping it", names::bare(&t.name))));
    let Some(table) = &c.table else {
        // get_tables_to_repack()
        let mut all: Vec<&Table> = cat.tables.values().filter(|t| !t.partitioned() && t.foreign.is_none() && !names::elsewhere(&t.name) && (!c.using || clustered_index(t).is_some())).collect();
        all.sort_by_key(|t| t.oid);
        for t in all {
            if allowed(t.oid) {
                run(&t.name, clustered_index(t).filter(|_| c.using), true)?;
            } else {
                skipped(t);
            }
        }
        return Ok(r);
    };
    let Some(t) = cat.tables.get(table) else {
        if cat.relation_exists(table) {
            return pg_err!(code::WRONG_OBJECT_TYPE, "\"{}\" is not a table or materialized view", names::bare(table));
        }
        return Err(cat.missing(table));
    };
    if !allowed(t.oid) {
        return Err(acl::denied(Kind::Table, names::bare(&t.name)));
    }
    let bare = names::bare(&t.name);
    if t.partitioned() {
        let Some(name) = c.index.as_ref().filter(|_| c.using) else {
            if c.using && c.repack {
                return pg_err!(code::OBJECT_NOT_IN_PREREQUISITE_STATE, "cannot execute REPACK on partitioned table \"{bare}\" USING INDEX with no index name");
            }
            if c.using {
                return pg_err!(code::OBJECT_NOT_IN_PREREQUISITE_STATE, "there is no previously clustered index for table \"{bare}\"");
            }
            for l in crate::inherit::leaves(cat, t) {
                if allowed(l.oid) { run(&l.name, None, false)? } else { skipped(l) }
            }
            return Ok(r);
        };
        check_index(cat, t, name)?;
        // (by the indexes of the partitions that belong to this one)
        let mut todo: Vec<(&Table, String)> = vec![(t, names::bare(name).to_string())];
        while let Some((p, index)) = todo.pop() {
            let oid = crate::inherit::indexes(p).into_iter().find(|i| i.name == index).map_or(0, |i| i.oid);
            for l in cat.children_of(p.oid) {
                let Some(i) = crate::inherit::indexes(l).into_iter().find(|i| i.parent == oid) else { continue };
                if l.partitioned() {
                    todo.push((l, i.name.clone()));
                } else if allowed(l.oid) {
                    run(&l.name, Some(i.name.clone()), true)?;
                } else {
                    skipped(l);
                }
            }
        }
        return Ok(r);
    }
    let index = match (&c.index, c.using) {
        (_, false) => None,
        (Some(i), _) => Some(i.clone()),
        (None, true) => Some(clustered_index(t).ok_or_else(|| PgError::new(code::OBJECT_NOT_IN_PREREQUISITE_STATE, format!("there is no previously clustered index for table \"{bare}\"")))?),
    };
    if let Some(i) = &index {
        check_index(cat, t, i)?;
    }
    run(&t.name, index.map(|i| names::bare(&i).to_string()), true)?;
    Ok(r)
}
