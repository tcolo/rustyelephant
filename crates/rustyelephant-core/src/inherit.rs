//! Inheritance and partitions in CREATE, ALTER and DROP: the parts of
//! commands/tablecmds.c about tables with parents and children
//! (MergeAttributes, CreateInheritance, RemoveInheritance, the recursion of
//! ALTER TABLE, ATTACH and DETACH PARTITION), and those of indexcmds.c about
//! the indexes of partitioned tables.
//!
//! Portions Copyright (c) 1996-2026, PostgreSQL Global Development Group
//! Portions Copyright (c) 1994, Regents of the University of California

use crate::analyze::{SessionInfo, errpos};
use crate::ast::*;
use crate::catalog::{Catalog, CheckConstraint, Column, ForeignKey, Row, Table, EXPR};
use crate::engine::{Database, ExecResult, TxnRows};
use crate::error::{PgError, PgResult, code};
use crate::exec::ExecCtx;
use crate::names;
use crate::pg_err;
use crate::storage::{Storage, Txn};
use crate::syscat::{not_null_name, pk_index_oid};
use std::sync::Arc;

const NOT_READY: &str = "55000";

/// What a new table has from its parents
#[derive(Default)]
pub struct Base {
    pub columns: Vec<Column>,
    pub checks: Vec<CheckConstraint>,
    pub parents: Vec<u32>,
    /// columns with several defaults
    pub conflicts: Vec<String>,
    pub partition: bool,
}

/// AddRelationNotNullConstraints()
pub fn has_inherited_not_null(column: &str) -> PgError {
    PgError::new(code::DATATYPE_MISMATCH, format!("cannot define not-null constraint with NO INHERIT on column \"{column}\"")).with_detail("The column has an inherited not-null constraint.")
}

fn constraint_there(n: &str, t: &Table) -> PgError {
    PgError::new("42710", format!("constraint \"{n}\" for relation \"{}\" already exists", names::bare(&t.name)))
}

/// MergeWithExistingConstraint() for a CHECK constraint that the statement
/// itself has: is it one that the parents have too?
pub fn merge_check(t: &mut Table, tc: &TableConstraint, notices: &mut Vec<(&'static str, String)>) -> PgResult<bool> {
    let (Some(n), Some(e)) = (&tc.name, &tc.check) else { return Ok(false) };
    let (rel, part) = (names::bare(&t.name).to_string(), t.bound.is_some());
    let Some(k) = t.checks.iter().position(|c| c.name == *n && !c.inherited.local) else { return Ok(false) };
    if t.checks[k].expr.to_sql() != e.to_sql() {
        return Err(constraint_there(n, t));
    }
    let old = &mut t.checks[k];
    let why = if tc.no_inherit {
        "inherited"
    } else if !tc.not_valid && old.enforced && old.not_valid {
        "NOT VALID"
    } else if !tc.enforced && old.enforced {
        "NOT ENFORCED"
    } else {
        ""
    };
    if !why.is_empty() {
        return pg_err!("42P17", "constraint \"{n}\" conflicts with {why} constraint on relation \"{rel}\"");
    }
    notices.push(("NOTICE", format!("merging constraint \"{n}\" with inherited definition")));
    if part {
        old.inherited = Inherited { count: 1, local: false };
    } else {
        old.inherited.local = true;
    }
    if tc.enforced && !old.enforced {
        old.enforced = true;
        old.not_valid = false;
    }
    Ok(true)
}

fn wrong_type(m: String) -> PgError {
    PgError::new(code::WRONG_OBJECT_TYPE, m)
}

/// The default of a parent's column, as an expression of its own
fn default_of(c: &Column) -> Option<Expr> {
    if c.serial {
        return c.seq.as_ref().map(|s| crate::sequence::nextval_expr(&s.name));
    }
    c.default.clone()
}

/// The parent's column as an inherited one
fn inherited_column(p: &Table, c: &Column) -> Column {
    let nn = c.not_null && !c.inh.no_inherit;
    Column {
        name: c.name.clone(),
        ty: c.ty.clone(),
        collation: c.collation,
        not_null: nn,
        default: default_of(c),
        generated: c.generated,
        serial: false,
        identity: None,
        seq: None,
        not_null_name: nn.then(|| not_null_name(p, c)),
        inh: crate::catalog::ColInherit { column: Inherited { count: 1, local: false }, not_null: if nn { Inherited { count: 1, local: false } } else { Inherited::default() }, no_inherit: false, not_valid: false, identity: false },
        large: c.large,
        tuning: Default::default(),
    }
}

/// MergeAttributes(), for what comes from the parents
pub fn base(cat: &Catalog, info: &SessionInfo, c: &CreateTableStmt, notices: &mut Vec<(&'static str, String)>) -> PgResult<Base> {
    let mut b = Base { partition: c.of.is_some(), ..Default::default() };
    let part = b.partition;
    let own_temp = names::in_temp(&c.name);
    for (name, _) in c.inherits.iter().chain(&c.of) {
        let bare = names::bare(name);
        let Some(p) = cat.tables.get(name) else {
            if cat.views.contains_key(name) || cat.sequences.contains_key(name) {
                return Err(wrong_type(format!("inherited relation \"{bare}\" is not a table or foreign table")));
            }
            return Err(cat.missing(name));
        };
        if p.matview.is_some() {
            return Err(wrong_type(format!("inherited relation \"{bare}\" is not a table or foreign table")));
        }
        if b.parents.contains(&p.oid) {
            return pg_err!(code::DUPLICATE_TABLE, "relation \"{bare}\" would be inherited from more than once");
        }
        if part && !p.partitioned() {
            return Err(wrong_type(format!("\"{bare}\" is not partitioned")));
        }
        if p.partitioned() && !part {
            return Err(wrong_type(format!("cannot inherit from partitioned table \"{bare}\"")));
        }
        if p.bound.is_some() && !part {
            return Err(wrong_type(format!("cannot inherit from partition \"{bare}\"")));
        }
        match (names::in_temp(name), own_temp, part) {
            (false, true, true) => return Err(wrong_type(format!("cannot create a temporary relation as partition of permanent relation \"{bare}\""))),
            (true, false, true) => return Err(wrong_type(format!("cannot create a permanent relation as partition of temporary relation \"{bare}\""))),
            (true, false, false) => return Err(wrong_type(format!("cannot inherit from temporary relation \"{bare}\""))),
            _ => {}
        }
        if !cat.sec.owns(info.me.role, crate::acl::CLASS_REL, p.oid) {
            return pg_err!("42501", "must be owner of table {bare}");
        }
        b.parents.push(p.oid);
        for col in &p.columns {
            let new = inherited_column(p, col);
            let Some(old) = b.columns.iter_mut().find(|x| x.name == new.name) else {
                b.columns.push(new);
                continue;
            };
            // MergeInheritedAttribute()
            notices.push(("NOTICE", format!("merging multiple inherited definitions of column \"{}\"", new.name)));
            if old.ty != new.ty {
                return Err(PgError::new(code::DATATYPE_MISMATCH, format!("inherited column \"{}\" has a type conflict", new.name)).with_detail(format!("{} versus {}", type_text(&old.ty), type_text(&new.ty))));
            }
            if old.collation() != new.collation() {
                return Err(PgError::new("42P21", format!("inherited column \"{}\" has a collation conflict", new.name)).with_detail(format!("\"{}\" versus \"{}\"", crate::collate::name(old.collation()), crate::collate::name(new.collation()))));
            }
            if old.storage() != new.storage() {
                return Err(PgError::new(code::DATATYPE_MISMATCH, format!("inherited column \"{}\" has a storage parameter conflict", new.name)).with_detail(format!("{} versus {}", crate::catalog::storage_name(old.storage()), crate::catalog::storage_name(new.storage()))));
            }
            // (there is one method only, so no two that differ)
            old.large.compression = old.large.compression.or(new.large.compression);
            if old.generated != new.generated {
                return Err(PgError::new(code::DATATYPE_MISMATCH, format!("inherited column \"{}\" has a generation conflict", new.name)));
            }
            old.inh.column.count += 1;
            if new.not_null {
                if old.not_null {
                    old.inh.not_null.count += 1;
                } else {
                    old.not_null = true;
                    old.not_null_name = new.not_null_name;
                    old.inh.not_null = new.inh.not_null;
                }
            }
            match (&old.default, new.default) {
                (_, None) => {}
                (None, d) => old.default = d,
                (Some(o), Some(d)) if o.to_sql() == d.to_sql() => {}
                _ => b.conflicts.push(old.name.clone()),
            }
        }
        for k in p.checks.iter().filter(|k| !k.no_inherit) {
            // MergeCheckConstraint()
            match b.checks.iter_mut().find(|x| x.name == k.name) {
                Some(old) if old.expr.to_sql() == k.expr.to_sql() => {
                    old.inherited.count += 1;
                    if k.enforced {
                        old.enforced = true;
                        old.not_valid = false;
                    }
                }
                Some(_) => return pg_err!("42710", "check constraint name \"{}\" appears multiple times but with different expressions", k.name),
                None => b.checks.push(CheckConstraint { not_valid: !k.enforced, inherited: Inherited { count: 1, local: false }, ..k.clone() }),
            }
        }
    }
    Ok(b)
}

pub fn type_text(t: &crate::types::DataType) -> String {
    crate::syscat::format_type(t.oid(), Some(crate::syscat::typmod_of(t)))
}

impl Base {
    /// MergeChildAttribute(): the statement's own definition of an
    /// inherited column. `k`: its place there
    pub fn merge_own(&mut self, k: usize, new: Column, notices: &mut Vec<(&'static str, String)>) -> PgResult<Option<Column>> {
        let Some(i) = self.columns.iter().position(|x| x.name == new.name) else { return Ok(Some(new)) };
        let old = &mut self.columns[i];
        if i == k {
            notices.push(("NOTICE", format!("merging column \"{}\" with inherited definition", new.name)));
        } else {
            notices.push(("NOTICE", format!("moving and merging column \"{}\" with inherited definition\u{1}User-specified column moved to the position of the inherited column.", new.name)));
        }
        if old.ty != new.ty {
            return Err(PgError::new(code::DATATYPE_MISMATCH, format!("column \"{}\" has a type conflict", new.name)).with_detail(format!("{} versus {}", type_text(&old.ty), type_text(&new.ty))));
        }
        if old.collation() != new.collation() {
            return Err(PgError::new("42P21", format!("column \"{}\" has a collation conflict", new.name)).with_detail(format!("\"{}\" versus \"{}\"", crate::collate::name(old.collation()), crate::collate::name(new.collation()))));
        }
        old.inh.column.local = true;
        Self::own_constraints(old, new, &mut self.conflicts)?;
        Ok(None)
    }

    /// What the statement says about a column besides its type
    fn own_constraints(old: &mut Column, new: Column, conflicts: &mut Vec<String>) -> PgResult<()> {
        if new.not_null {
            if old.not_null {
                if new.inh.no_inherit {
                    return Err(has_inherited_not_null(&old.name));
                }
                old.inh.not_null.local = true;
                // (without a name: one of its own)
                old.not_null_name = new.not_null_name;
            } else {
                old.not_null = true;
                old.not_null_name = new.not_null_name;
                old.inh.not_null = new.inh.not_null;
                old.inh.no_inherit = new.inh.no_inherit;
            }
        }
        // (the storage stays that of the parent)
        old.large.compression = new.large.compression.or(old.large.compression);
        crate::generated::check_child(old.generated, new.generated, new.default.is_some() || new.serial, new.identity.is_some(), &new.name)?;
        if new.default.is_some() || new.serial || new.identity.is_some() {
            conflicts.retain(|c| *c != old.name);
            old.default = new.default;
            old.serial = new.serial;
            old.identity = new.identity;
            old.seq = new.seq;
        }
        Ok(())
    }

    /// A column of PARTITION OF ... (column constraints)
    pub fn own_options(&mut self, new: Column) -> PgResult<()> {
        let Some(old) = self.columns.iter_mut().find(|x| x.name == new.name) else {
            return pg_err!(code::UNDEFINED_COLUMN, "column \"{}\" does not exist", new.name);
        };
        if new.identity.is_some() {
            return pg_err!(code::FEATURE_NOT_SUPPORTED, "identity columns are not supported on partitions");
        }
        Self::own_constraints(old, new, &mut self.conflicts)
    }

    pub fn finish(&self) -> PgResult<()> {
        match self.conflicts.first() {
            Some(c) if self.columns.iter().any(|x| x.name == *c && x.generated.is_some()) => Err(PgError::new("42611", format!("column \"{c}\" inherits conflicting generation expressions")).with_hint("To resolve the conflict, specify a generation expression explicitly.")),
            Some(c) => Err(PgError::new("42611", format!("column \"{c}\" inherits conflicting default values")).with_hint("To resolve the conflict, specify a default explicitly.")),
            None => Ok(()),
        }
    }
}

// ----------------------------------------------------------------------
// Partitions
// ----------------------------------------------------------------------

/// DefineIndex()'s check of a unique index on a partitioned table
pub fn check_unique_covers_key(cat: &Catalog, info: &SessionInfo, t: &Table, columns: &[usize], what: &str) -> PgResult<()> {
    if !t.partitioned() {
        return Ok(());
    }
    for k in crate::partition::key_parts(cat, info, t)? {
        let Some(c) = k.column else {
            return Err(PgError::new(code::FEATURE_NOT_SUPPORTED, format!("unsupported {what} constraint with partition key definition")).with_detail(format!("{what} constraints cannot be used when partition keys include expressions.")));
        };
        if !columns.contains(&c) {
            return Err(PgError::new(code::FEATURE_NOT_SUPPORTED, format!("{what} constraint on partitioned table must include all partitioning columns"))
                .with_detail(format!("{what} constraint on table \"{}\" lacks column \"{}\" which is part of the partition key.", names::bare(&t.name), t.columns[c].name)));
        }
    }
    Ok(())
}

/// The same for a constraint: one that excludes has to test the partition key
/// for equality
pub fn check_constraint_covers_key(cat: &Catalog, info: &SessionInfo, t: &Table, u: &crate::catalog::UniqueConstraint) -> PgResult<()> {
    let what = if u.exclude { "EXCLUDE" } else if u.primary { "PRIMARY KEY" } else { "UNIQUE" };
    let index = t.constraint_index(u);
    let (columns, more) = index.map_or((&u.columns, u.more.as_ref()), |i| (&i.columns, i.more.as_ref()));
    if let Some(m) = more.filter(|m| t.partitioned() && m.excludes()) {
        for c in crate::partition::key_parts(cat, info, t)?.iter().filter_map(|k| k.column) {
            let ops: Vec<&str> = columns.iter().zip(&m.options).filter(|x| *x.0 == c).filter_map(|x| crate::pgcat::oper_row(x.1.excl?)).map(|o| o.name).collect();
            if let Some(op) = ops.iter().find(|o| **o != "=").filter(|_| ops.first() != Some(&"=")) {
                return pg_err!(code::FEATURE_NOT_SUPPORTED, "cannot match partition key to index on column \"{}\" using non-equal operator \"{op}\"", t.columns[c].name);
            }
        }
    }
    check_unique_covers_key(cat, info, t, columns, what)
}

/// The bound of a new partition, checked against those that are there, as it
/// is stored
pub fn new_bound(storage: &Storage, txn: &Txn, cat: &Catalog, info: &SessionInfo, parent: &Table, name: &str, spec: &BoundSpec) -> PgResult<BoundSpec> {
    let src = TxnRows::new(storage, txn, cat);
    let ctx = ExecCtx::new(cat, &src, &[], info);
    let (bound, stored) = crate::partition::transform_bound(&ctx, info, parent, spec)?;
    crate::partition::desc(cat, info, parent)?.check_new(cat, name, &bound, spec)?;
    Ok(stored)
}

/// The tables below a partitioned one that have rows, or the table itself
pub fn leaves<'c>(cat: &'c Catalog, t: &'c Table) -> Vec<&'c Table> {
    if !t.partitioned() {
        return vec![t];
    }
    cat.inheritors(t).into_iter().filter(|c| !c.partitioned()).collect()
}

/// Do the rows of a table still belong to it, by the catalog as it is now?
/// (QueuePartitionConstraintValidation)
pub fn validate_rows(storage: &Storage, txn: &Txn, cat: &Catalog, info: &SessionInfo, t: &Table, default: bool) -> PgResult<()> {
    let src = TxnRows::new(storage, txn, cat);
    let ctx = ExecCtx::new(cat, &src, &[], info);
    for leaf in leaves(cat, t) {
        for (_, row) in storage.scan(txn, leaf.oid)? {
            if !crate::partition::fits(cat, info, leaf, &row, &ctx)? {
                let n = names::bare(&leaf.name);
                return if default {
                    pg_err!(code::CHECK_VIOLATION, "updated partition constraint for default partition \"{n}\" would be violated by some row")
                } else {
                    pg_err!(code::CHECK_VIOLATION, "partition constraint of relation \"{n}\" is violated by some row")
                };
            }
        }
    }
    Ok(())
}

/// The default partition of a partitioned table
fn default_partition<'c>(cat: &'c Catalog, info: &SessionInfo, t: &Table) -> PgResult<Option<&'c Table>> {
    let d = crate::partition::desc(cat, info, t)?;
    Ok(d.default.and_then(|i| cat.table_by_oid(d.parts[i].0)))
}

/// An index of a table: its oid, columns, is it unique, the constraint it is
/// for (is that the primary key?), its name and its parent
pub struct AnIndex {
    pub oid: u32,
    pub columns: Vec<usize>,
    pub unique: bool,
    pub constraint: Option<bool>,
    pub name: String,
    pub parent: u32,
    pub valid: bool,
    pub more: Option<std::sync::Arc<crate::catalog::IndexMore>>,
}

impl AnIndex {
    pub fn method(&self) -> u32 {
        self.more.as_ref().map_or(0, |m| m.method).max(crate::opclasscmds::BTREE)
    }
}

pub fn indexes(t: &Table) -> Vec<AnIndex> {
    let mut v: Vec<AnIndex> = t
        .unique
        .iter()
        .filter(|u| u.primary)
        .map(|u| AnIndex { oid: pk_index_oid(t), columns: u.columns.clone(), unique: true, constraint: Some(true), name: u.name.clone(), parent: u.parent, valid: !t.partitioned() || t.pk_valid(), more: u.more.clone() })
        .collect();
    v.extend(t.indexes.iter().map(|i| AnIndex { oid: i.oid, columns: i.columns.clone(), unique: i.unique, constraint: i.constraint.then_some(false), name: i.name.clone(), parent: i.parent, valid: i.valid, more: i.more.clone() }));
    let keys = v.iter().take_while(|i| i.constraint == Some(true)).count();
    v[keys..].sort_by_key(|i| i.oid);
    v
}

/// Say which index of the partitioned table an index belongs to
fn set_parent(storage: &Storage, txn: &Txn, t: &mut Table, index: u32, parent: u32) -> PgResult<()> {
    if index == pk_index_oid(t) {
        t.unique.iter_mut().filter(|u| u.primary).for_each(|u| u.parent = parent);
        return crate::engine::write_table_def(storage, txn, t);
    }
    let Some(k) = t.indexes.iter().position(|i| i.oid == index) else { return Ok(()) };
    t.indexes[k].parent = parent;
    let i = t.indexes[k].clone();
    if i.constraint {
        t.unique.iter_mut().filter(|u| u.name == i.name).for_each(|u| u.parent = parent);
        crate::engine::write_table_def(storage, txn, t)?;
    }
    crate::engine::write_index_def(storage, txn, t, &i)
}

/// AttachPartitionEnsureIndexes(), and what DefineRelation() does for the
/// indexes of a new partition: each one of the parent has one here
fn ensure_indexes(db: &Database, txn: &Txn, info: &SessionInfo, parent: u32, child: u32) -> PgResult<()> {
    let storage = &db.storage;
    let of_parent = {
        let cat = db.catalog(txn, info)?;
        let Some(p) = cat.table_by_oid(parent) else { return Ok(()) };
        indexes(p).into_iter().map(|i| i.oid).collect::<Vec<_>>()
    };
    for oid in of_parent {
        let cat = db.catalog(txn, info)?;
        let (Some(p), Some(c)) = (cat.table_by_oid(parent), cat.table_by_oid(child)) else { return Ok(()) };
        let Some(i) = indexes(p).into_iter().find(|i| i.oid == oid) else { continue };
        index_for_partition(db, txn, &cat, info, p, &i, c, None)?;
        let _ = storage;
    }
    Ok(())
}

/// The expressions and the predicate, by CompareIndexInfo() (the order of the
/// entries does not matter)
fn same_more(a: &Option<std::sync::Arc<crate::catalog::IndexMore>>, b: &Option<std::sync::Arc<crate::catalog::IndexMore>>) -> bool {
    let parts = |m: &Option<std::sync::Arc<crate::catalog::IndexMore>>| m.as_ref().map_or((vec![], None, 0, vec![], vec![], false), |m| (m.exprs.clone(), m.pred.clone(), m.method, m.options.iter().filter_map(|o| o.excl).collect::<Vec<u32>>(), m.include.clone(), m.nulls_not_distinct));
    parts(a) == parts(b)
}

/// The index of a partition for one of the partitioned table: one that is
/// there already, or a new one; and so for the partitions below
#[allow(clippy::too_many_arguments)]
fn index_for_partition(db: &Database, txn: &Txn, cat: &Catalog, info: &SessionInfo, p: &Table, i: &AnIndex, c: &Table, _name: Option<&str>) -> PgResult<()> {
    if c.foreign.is_some() {
        // (a foreign table has no indexes)
        if !i.unique {
            return Ok(());
        }
        let pn = names::bare(&p.name);
        return Err(wrong_type(format!("cannot create unique index on partitioned table \"{pn}\"")).with_detail(format!("Table \"{pn}\" contains partitions that are foreign tables.")));
    }
    let storage = &db.storage;
    let columns: Vec<usize> = i.columns.iter().map(|&k| if k == EXPR { EXPR } else { c.column_index(&p.columns[k].name).expect("a partition has the columns") }).collect();
    let mine = indexes(c);
    let more = crate::indexing::for_child(&i.more, p, c);
    if mine.iter().any(|x| x.parent == i.oid) {
        return Ok(());
    }
    // CompareIndexInfo()
    let fits = |x: &&AnIndex| x.parent == 0 && x.unique == i.unique && x.columns == columns && same_more(&x.more, &more) && (i.constraint.is_none() || x.constraint == i.constraint) && (i.constraint.is_some() || x.constraint.is_none() || i.unique);
    if let Some(x) = mine.iter().find(fits) {
        storage.mark_ddl(txn, c.oid)?;
        let oid = x.oid;
        set_parent(storage, txn, &mut c.clone(), oid, i.oid)?;
        return Ok(());
    }
    match i.constraint {
        Some(primary) => {
            if primary && c.unique.iter().any(|u| u.primary) {
                return pg_err!("42P16", "multiple primary keys for table \"{}\" are not allowed", names::bare(&c.name));
            }
            // (it goes on to the partitions below by itself)
            let tc = TableConstraint { parent: i.oid, ..crate::like::constraint_of(p, i, primary) };
            add_unique(db, txn, info, c.oid, &tc, false, &mut vec![])
        }
        None => {
            let names = crate::indexing::column_names(c, &crate::indexing::all_columns(&columns, more.as_deref()), more.as_deref());
            let name = crate::engine::choose_index_name(cat, &c.name, &names);
            create_index_on(db, txn, info, c.oid, &name, columns, more, i.unique, i.oid, false).map(|_| ())
        }
    }
}

/// ALTER TABLE ... ADD PRIMARY KEY / UNIQUE on a table, and its partitions
fn add_unique(db: &Database, txn: &Txn, info: &SessionInfo, oid: u32, tc: &TableConstraint, only: bool, notices: &mut Vec<(&'static str, String)>) -> PgResult<()> {
    let cat = db.catalog(txn, info)?;
    let t = cat.table_by_oid(oid).expect("the table is there");
    if t.partitioned() && !tc.period && tc.exclude.is_none() && tc.using_index.is_none() {
        let cols = tc.columns.iter().filter_map(|n| t.column_index(n)).collect::<Vec<_>>();
        check_unique_covers_key(&cat, info, t, &cols, if tc.primary { "PRIMARY KEY" } else { "UNIQUE" })?;
    }
    // (the columns that it is for)
    let mut named = tc.columns.clone();
    if tc.using_index.is_some() {
        let k = crate::engine::existing_index(&cat, t, tc)?;
        named = t.indexes[k].columns.iter().map(|&c| t.columns[c].name.clone()).collect();
    }
    let before: Vec<u32> = indexes(t).iter().map(|i| i.oid).collect();
    // ATPrepAddPrimaryKey()
    if tc.primary {
        for c in named.iter().filter_map(|n| t.columns.iter().find(|c| c.name == *n)).filter(|c| c.not_null) {
            check_primary_key_column(t, c)?;
        }
    }
    // a primary key makes the columns NOT NULL, in the children too
    if tc.primary && cat.children.contains_key(&oid) {
        for n in &named {
            if let Some(c) = t.columns.iter().find(|c| c.name == *n)
                && !c.not_null
            {
                if only && t.partitioned() {
                    for ch in cat.children_of(oid) {
                        let Some(x) = ch.columns.iter().find(|x| x.name == *n) else { continue };
                        if !x.not_null {
                            return Err(PgError::new("42P16", format!("column \"{n}\" of table \"{}\" is not marked NOT NULL", names::bare(&ch.name))));
                        }
                        check_primary_key_column(ch, x)?;
                    }
                }
                let nn = TableConstraint { not_null: true, columns: vec![n.clone()], ..Default::default() };
                apply(db, txn, info, oid, &AlterAction::AddConstraint(nn), false, None, notices)?;
            }
        }
    }
    let cat = db.catalog(txn, info)?;
    run_one(db, txn, &cat, info, oid, &AlterAction::AddConstraint(tc.clone()), notices)?;
    let cat = db.catalog(txn, info)?;
    let t = cat.table_by_oid(oid).expect("the table is there");
    let Some(new) = indexes(t).into_iter().find(|i| !before.contains(&i.oid) || (tc.primary && i.constraint == Some(true))) else { return Ok(()) };
    if let Some(u) = t.unique.iter().find(|u| u.name == new.name && (tc.period || u.exclude)) {
        check_constraint_covers_key(&cat, info, t, u)?;
    }
    if tc.parent != 0 {
        set_parent(&db.storage, txn, &mut t.clone(), new.oid, tc.parent)?;
    }
    if t.partitioned() {
        if only {
            if cat.children.contains_key(&oid) {
                set_valid(&db.storage, txn, &mut t.clone(), new.oid, false)?;
            }
            return Ok(());
        }
        for c in cat.children.get(&oid).cloned().unwrap_or_default() {
            let cat = db.catalog(txn, info)?;
            let (Some(p), Some(c)) = (cat.table_by_oid(oid), cat.table_by_oid(c)) else { continue };
            if let Some(i) = indexes(p).into_iter().find(|i| i.oid == new.oid) {
                index_for_partition(db, txn, &cat, info, p, &i, c, None)?;
            }
        }
    }
    Ok(())
}

fn set_valid(storage: &Storage, txn: &Txn, t: &mut Table, index: u32, valid: bool) -> PgResult<()> {
    if index == pk_index_oid(t) {
        t.pk_invalid = !valid;
        return crate::engine::write_table_def(storage, txn, t);
    }
    let Some(k) = t.indexes.iter().position(|i| i.oid == index) else { return Ok(()) };
    t.indexes[k].valid = valid;
    let i = t.indexes[k].clone();
    crate::engine::write_index_def(storage, txn, t, &i)
}

/// DefineIndex() for a table and its partitions
#[allow(clippy::too_many_arguments)]
pub fn create_index_on(db: &Database, txn: &Txn, info: &SessionInfo, oid: u32, name: &str, columns: Vec<usize>, more: Option<std::sync::Arc<crate::catalog::IndexMore>>, unique: bool, parent: u32, only: bool) -> PgResult<u32> {
    let cat = db.catalog(txn, info)?;
    let t = cat.table_by_oid(oid).expect("the table is there");
    if unique && !only && t.partitioned() && cat.inheritors(t).iter().any(|c| c.foreign.is_some()) {
        let n = names::bare(&t.name);
        return Err(wrong_type(format!("cannot create unique index on partitioned table \"{n}\"")).with_detail(format!("Table \"{n}\" contains partitions that are foreign tables.")));
    }
    if unique {
        check_unique_covers_key(&cat, info, t, &columns, "UNIQUE")?;
    }
    let invalid = only && t.partitioned() && cat.children.contains_key(&oid);
    let new = crate::engine::build_index(&db.storage, txn, (&cat, info), t, crate::catalog::Index { name: name.to_string(), oid: 0, columns, unique, constraint: false, parent, valid: !invalid, more })?;
    if t.partitioned() && !only {
        for c in cat.children.get(&oid).cloned().unwrap_or_default() {
            let cat = db.catalog(txn, info)?;
            let (Some(p), Some(c)) = (cat.table_by_oid(oid), cat.table_by_oid(c)) else { continue };
            if let Some(i) = indexes(p).into_iter().find(|i| i.oid == new) {
                index_for_partition(db, txn, &cat, info, p, &i, c, None)?;
            }
        }
    }
    Ok(new)
}

/// ALTER INDEX ... ATTACH PARTITION
pub fn attach_index(db: &Database, txn: &Txn, cat: &Catalog, index: &str, partition: &str) -> PgResult<ExecResult> {
    let storage = &db.storage;
    let done = ExecResult::command("ALTER INDEX");
    let find = |n: &str| -> PgResult<(&Table, AnIndex)> {
        let hit = cat.index_owner(n).and_then(|t| indexes(t).into_iter().find(|i| i.name == names::bare(n)).map(|i| (t, i)));
        hit.ok_or_else(|| {
            if cat.relation_exists(n) {
                return wrong_type(format!("\"{}\" is not an index", names::bare(n)));
            }
            PgError::new(code::UNDEFINED_TABLE, format!("relation \"{}\" does not exist", names::dotted(n)))
        })
    };
    let (pt, pi) = find(index)?;
    if !pt.partitioned() {
        return Err(wrong_type(format!("\"{}\" is not a partitioned index", names::bare(index))));
    }
    let (ct, ci) = find(partition)?;
    let refuse = |detail: String| Err(PgError::new(NOT_READY, format!("cannot attach index \"{}\" as a partition of index \"{}\"", ci.name, pi.name)).with_detail(detail));
    if ci.parent == pi.oid {
        return Ok(done);
    }
    if let Some(x) = indexes(ct).iter().find(|x| x.parent == pi.oid) {
        let _ = x;
        return refuse(format!("Another index \"{}\" is already attached for partition \"{}\".", x.name, names::bare(&ct.name)));
    }
    if ci.parent != 0 {
        return refuse(format!("Index \"{}\" is already attached to another index.", ci.name));
    }
    if ct.bound.is_none() || ct.parents.first() != Some(&pt.oid) {
        return refuse(format!("Index \"{}\" is not an index on any partition of table \"{}\".", ci.name, names::bare(&pt.name)));
    }
    let columns: Vec<Option<usize>> = pi.columns.iter().map(|&k| if k == EXPR { Some(EXPR) } else { ct.column_index(&pt.columns[k].name) }).collect();
    if ci.unique != pi.unique || !same_more(&ci.more, &crate::indexing::for_child(&pi.more, pt, ct)) || columns != ci.columns.iter().map(|c| Some(*c)).collect::<Vec<_>>() {
        return Err(PgError::new("42P17", format!("cannot attach index \"{}\" as a partition of index \"{}\"", ci.name, pi.name)).with_detail("The index definitions do not match."));
    }
    if pi.constraint.is_some() && ci.constraint.is_none() {
        return Err(PgError::new("42P17", format!("cannot attach index \"{}\" as a partition of index \"{}\"", ci.name, pi.name))
            .with_detail(format!("The index \"{}\" belongs to a constraint in table \"{}\" but no constraint exists for index \"{}\".", pi.name, names::bare(&pt.name), ci.name)));
    }
    storage.mark_ddl(txn, pt.oid)?;
    storage.mark_ddl(txn, ct.oid)?;
    set_parent(storage, txn, &mut ct.clone(), ci.oid, pi.oid)?;
    Ok(done)
}

/// validatePartitionedIndex(): when every partition has one, it is valid
pub fn validate_index(db: &Database, txn: &Txn, info: &SessionInfo, index: &str) -> PgResult<()> {
    let mut at = {
        let cat = db.catalog(txn, info)?;
        cat.index_owner(index).and_then(|t| indexes(t).into_iter().find(|i| i.name == names::bare(index)).map(|i| (t.oid, i.oid)))
    };
    while let Some((table, oid)) = at {
        let cat = db.catalog(txn, info)?;
        let Some(t) = cat.table_by_oid(table) else { return Ok(()) };
        let Some(i) = indexes(t).into_iter().find(|i| i.oid == oid) else { return Ok(()) };
        if i.valid || !cat.children_of(table).all(|c| indexes(c).iter().any(|x| x.parent == oid && x.valid)) {
            return Ok(());
        }
        set_valid(&db.storage, txn, &mut t.clone(), oid, true)?;
        at = t.parents.first().filter(|_| i.parent != 0).map(|p| (*p, i.parent));
    }
    Ok(())
}

/// After CREATE TABLE ... PARTITION OF: what the partition needs besides
/// its definition
pub fn partition_created(db: &Database, txn: &Txn, info: &SessionInfo, name: &str) -> PgResult<()> {
    {
        let cat = db.catalog(txn, info)?;
        if let Some(t) = cat.tables.get(name).filter(|t| t.foreign.is_some())
            && let Some(p) = t.parents.first().and_then(|o| cat.table_by_oid(*o))
            && indexes(p).iter().any(|i| i.unique)
        {
            let pn = names::bare(&p.name);
            return Err(wrong_type(format!("cannot create foreign partition of partitioned table \"{pn}\"")).with_detail(format!("Table \"{pn}\" contains indexes that are unique.")));
        }
    }
    let cat = db.catalog(txn, info)?;
    let Some(t) = cat.tables.get(name) else { return Ok(()) };
    let Some(p) = t.parents.first().filter(|_| t.bound.is_some()).copied() else { return Ok(()) };
    if let Some(d) = cat.table_by_oid(p).map(|p| default_partition(&cat, info, p)).transpose()?.flatten()
        && d.oid != t.oid
    {
        db.storage.mark_ddl(txn, d.oid)?;
        validate_rows(&db.storage, txn, &cat, info, d, true)?;
    }
    ensure_indexes(db, txn, info, p, t.oid)
}

// ----------------------------------------------------------------------
// ALTER TABLE
// ----------------------------------------------------------------------

/// Does ALTER TABLE have to look further than at the table itself?
pub fn concerns(cat: &Catalog, a: &AlterTableStmt) -> bool {
    let Some(t) = cat.tables.get(&a.table) else {
        return a.actions.iter().any(|x| matches!(x, AlterAction::Inherit { .. } | AlterAction::AttachPartition { .. } | AlterAction::DetachPartition { .. }));
    };
    t.partitioned() || !t.parents.is_empty() || cat.children.contains_key(&t.oid) || a.actions.iter().any(|x| matches!(x, AlterAction::Inherit { .. } | AlterAction::AttachPartition { .. } | AlterAction::DetachPartition { .. } | AlterAction::AlterConstraint { .. }))
}

pub fn alter(db: &Database, txn: &Txn, cat: &Catalog, info: &SessionInfo, a: &AlterTableStmt) -> PgResult<ExecResult> {
    let mut r = ExecResult::command("ALTER TABLE");
    let Some(t) = cat.tables.get(&a.table) else {
        if cat.views.contains_key(&a.table) || cat.relation_exists(&a.table) {
            let what = match a.actions.first() {
                Some(AlterAction::AttachPartition { .. }) => "ATTACH PARTITION",
                Some(AlterAction::DetachPartition { .. }) => "DETACH PARTITION",
                Some(AlterAction::Inherit { on: true, .. }) => "INHERIT",
                _ => "NO INHERIT",
            };
            let kind = if cat.views.contains_key(&a.table) { "views" } else if cat.sequences.contains_key(&a.table) { "sequences" } else { "indexes" };
            return Err(wrong_type(format!("ALTER action {what} cannot be performed on relation \"{}\"", names::bare(&a.table))).with_detail(format!("This operation is not supported for {kind}.")));
        }
        if a.if_exists {
            return Ok(r.with_notice(format!("relation \"{}\" does not exist, skipping", a.table)));
        }
        return Err(cat.missing(&a.table));
    };
    let oid = t.oid;
    for act in &a.actions {
        apply(db, txn, info, oid, act, a.only, None, &mut r.notices)?;
    }
    Ok(r)
}

/// One action for the table alone
fn run_one(db: &Database, txn: &Txn, cat: &Catalog, info: &SessionInfo, oid: u32, act: &AlterAction, notices: &mut Vec<(&'static str, String)>) -> PgResult<()> {
    let t = cat.table_by_oid(oid).expect("the table is there");
    let a = AlterTableStmt { view: false, foreign: false, matview: false, only: true, table: t.name.clone(), if_exists: false, actions: vec![act.clone()] };
    notices.extend(crate::engine::alter_table(&db.storage, txn, cat, info, &a)?.notices);
    Ok(())
}

/// Change the definition of a table without a look at its rows
fn edit(db: &Database, txn: &Txn, info: &SessionInfo, oid: u32, f: impl FnOnce(&mut Table)) -> PgResult<()> {
    let cat = db.catalog(txn, info)?;
    let mut t = cat.table_by_oid(oid).expect("the table is there").clone();
    db.storage.mark_ddl(txn, oid)?;
    f(&mut t);
    crate::engine::write_table_def(&db.storage, txn, &t)
}

fn column_mut<'t>(t: &'t mut Table, name: &str) -> &'t mut Column {
    let i = t.column_index(name).expect("the column is there");
    &mut t.columns[i]
}

/// Is the column part of the partition key? (has_partition_attrs) Some(true):
/// of an expression in it
pub fn in_key(t: &Table, column: &str) -> Option<bool> {
    let p = t.partition_by.as_ref()?;
    for k in &p.keys {
        if k.name.as_deref() == Some(column) {
            return Some(false);
        }
        let mut hit = false;
        if let Some(e) = &k.expr {
            crate::analyze::walk_expr(e, &mut |x| hit |= matches!(x, Expr::ColumnRef(p, _) if p.last().is_some_and(|c| c == column)));
            if hit {
                return Some(!matches!(e, Expr::ColumnRef(..)));
            }
        }
    }
    None
}

/// What the table above did to a constraint: how it is called, there
#[derive(Clone, Debug)]
pub struct From {
    /// the name of the constraint on the parent
    name: Option<String>,
}

/// ATExecCmd() and ATPrepCmd() for one table, and those below it. `from`: the
/// table above it had the same done to it
#[allow(clippy::too_many_arguments)]
pub fn apply(db: &Database, txn: &Txn, info: &SessionInfo, oid: u32, act: &AlterAction, only: bool, from: Option<&From>, notices: &mut Vec<(&'static str, String)>) -> PgResult<()> {
    let cat = db.catalog(txn, info)?;
    let t = cat.table_by_oid(oid).expect("the table is there");
    let name = names::bare(&t.name).to_string();
    let children: Vec<u32> = cat.children.get(&oid).cloned().unwrap_or_default();
    let below = from.is_some();
    let bad = |m: String| PgError::new("42P16", m);
    let once = Inherited { count: 1, local: false };
    if below {
        must_own(&cat, info, t)?;
    }
    // the same for the children
    let recurse = |act: &AlterAction, from: From, notices: &mut Vec<(&'static str, String)>| -> PgResult<()> {
        for c in &children {
            apply(db, txn, info, *c, act, false, Some(&from), notices)?;
        }
        Ok(())
    };
    let plain = From { name: None };
    match act {
        AlterAction::AddColumn { col, if_not_exists } => {
            if t.bound.is_some() && !below {
                return Err(wrong_type("cannot add column to a partition".into()));
            }
            if below && let Some(i) = t.column_index(&col.name) {
                let have = &t.columns[i];
                if have.ty != col.type_name.resolve()? {
                    return pg_err!(code::DATATYPE_MISMATCH, "child table \"{name}\" has different type for column \"{}\"", col.name);
                }
                let given = crate::collate::effective(&have.ty, crate::collate::of_column(&have.ty, col.collate.as_ref())?);
                if have.collation() != given {
                    return Err(PgError::new("42P21", format!("child table \"{name}\" has different collation for column \"{}\"", col.name)).with_detail(format!("\"{}\" versus \"{}\"", crate::collate::name(have.collation()), crate::collate::name(given))));
                }
                edit(db, txn, info, oid, |t| column_mut(t, &col.name).inh.column.count += 1)?;
                notices.push(("NOTICE", format!("merging definition of column \"{}\" for child \"{name}\"", col.name)));
                for k in &col.constraints {
                    apply(db, txn, info, oid, &AlterAction::AddConstraint(k.clone()), false, Some(&From { name: k.name.clone() }), notices)?;
                }
                return Ok(());
            }
            if t.column_index(&col.name).is_some() && *if_not_exists {
                return run_one(db, txn, &cat, info, oid, act, notices);
            }
            if only && !children.is_empty() {
                return Err(bad("column must be added to child tables too".into()));
            }
            if !children.is_empty() && !below && col.identity.is_some() && !t.partitioned() {
                return pg_err!("42P16", "cannot recursively add identity column to table that has child tables");
            }
            run_one(db, txn, &cat, info, oid, act, notices)?;
            if children.is_empty() {
                return Ok(());
            }
            let cat = db.catalog(txn, info)?;
            let t = cat.table_by_oid(oid).expect("the table is there");
            let new = &t.columns[t.column_index(&col.name).expect("just added")];
            let mut c = col.clone();
            c.default = default_of(new);
            c.generated = new.generated;
            c.serial = false;
            // (the rows that are there get values of the sequence)
            let identity = new.identity.is_some() && t.partitioned();
            if let Some(s) = new.seq.as_ref().filter(|_| identity) {
                c.default = Some(crate::sequence::nextval_expr(&s.name));
            }
            c.identity = None;
            c.owned_seq = None;
            c.unique = false;
            c.primary_key = false;
            c.inherited = once;
            c.not_null = new.not_null && !new.inh.no_inherit;
            c.not_null_name = c.not_null.then(|| not_null_name(t, new));
            c.not_null_inherited = if c.not_null { once } else { Inherited::default() };
            c.constraints = t.checks.iter().filter(|k| !k.no_inherit && col.constraints.iter().any(|x| x.check.as_ref().is_some_and(|e| *e == k.expr))).map(|k| TableConstraint { name: Some(k.name.clone()), check: Some(k.expr.clone()), enforced: k.enforced, not_valid: k.not_valid, inherited: once, ..Default::default() }).collect();
            recurse(&AlterAction::AddColumn { col: c, if_not_exists: false }, plain, notices)?;
            if identity && !below {
                for x in cat.inheritors(t) {
                    edit(db, txn, info, x.oid, |t| column_mut(t, &col.name).default = None)?;
                }
            }
            if t.partitioned() {
                for u in t.unique.iter().filter(|u| u.columns == [t.columns.len() - 1]) {
                    let _ = u;
                }
                for c in &children {
                    ensure_indexes(db, txn, info, oid, *c)?;
                }
            }
            Ok(())
        }
        AlterAction::DropColumn { name: col, if_exists, cascade } => {
            let Some(i) = t.column_index(col) else { return run_one(db, txn, &cat, info, oid, act, notices) };
            if t.columns[i].inh.column.count > 0 && !below {
                return Err(bad(format!("cannot drop inherited column \"{col}\"")));
            }
            match in_key(t, col) {
                Some(false) => return Err(bad(format!("cannot drop column \"{col}\" because it is part of the partition key of relation \"{name}\""))),
                Some(true) => return Err(bad(format!("cannot drop column \"{col}\" because it is part of the partition key of relation \"{name}\""))),
                None => {}
            }
            if only && t.partitioned() && !children.is_empty() {
                return Err(bad("cannot drop column from only the partitioned table when partitions exist".into()).with_hint("Do not specify the ONLY keyword."));
            }
            for c in &children {
                let cat = db.catalog(txn, info)?;
                let ct = cat.table_by_oid(*c).expect("a child");
                let Some(k) = ct.column_index(col) else { continue };
                let inh = ct.columns[k].inh.column;
                if !only && inh.count == 1 && !inh.local {
                    apply(db, txn, info, *c, &AlterAction::DropColumn { name: col.clone(), if_exists: *if_exists, cascade: *cascade }, false, Some(&plain), notices)?;
                } else {
                    edit(db, txn, info, *c, |t| {
                        let x = &mut column_mut(t, col).inh.column;
                        x.count -= 1;
                        x.local |= only;
                    })?;
                }
            }
            let cat = db.catalog(txn, info)?;
            run_one(db, txn, &cat, info, oid, act, notices)
        }
        AlterAction::AlterType { column, loc, .. } => {
            let Some(i) = t.column_index(column) else { return run_one(db, txn, &cat, info, oid, act, notices) };
            if t.columns[i].inh.column.count > 0 && !below {
                return Err(errpos(bad(format!("cannot alter inherited column \"{column}\"")), loc.get()));
            }
            if in_key(t, column).is_some() {
                return Err(errpos(bad(format!("cannot alter column \"{column}\" because it is part of the partition key of relation \"{name}\"")), loc.get()));
            }
            if only && !children.is_empty() {
                return Err(bad(format!("type of inherited column \"{column}\" must be changed in child tables too")));
            }
            // all tables below at once: one can have several of them as parents
            let below: Vec<(u32, u16)> = below_with_parents(&cat, t);
            for (c, parents) in &below {
                let ct = cat.table_by_oid(*c).expect("a child");
                must_own(&cat, info, ct)?;
                let Some(k) = ct.column_index(column) else { continue };
                if ct.columns[k].inh.column.count > *parents {
                    return Err(bad(format!("cannot alter inherited column \"{column}\" of relation \"{}\"", names::bare(&ct.name))));
                }
                if in_key(ct, column).is_some() {
                    return Err(errpos(bad(format!("cannot alter column \"{column}\" because it is part of the partition key of relation \"{}\"", names::bare(&ct.name))), loc.get()));
                }
            }
            run_one(db, txn, &cat, info, oid, act, notices)?;
            for (c, _) in below {
                let cat = db.catalog(txn, info)?;
                run_one(db, txn, &cat, info, c, act, notices)?;
            }
            Ok(())
        }
        AlterAction::RenameColumn { from: old, .. } => {
            let Some(i) = t.column_index(old) else { return run_one(db, txn, &cat, info, oid, act, notices) };
            if only && !below && children.iter().any(|_| true) {
                return Err(bad(format!("inherited column \"{old}\" must be renamed in child tables too")));
            }
            if t.columns[i].inh.column.count > 0 {
                return Err(bad(format!("cannot rename inherited column \"{old}\"")));
            }
            for (c, parents) in below_with_parents(&cat, t) {
                let cat = db.catalog(txn, info)?;
                let ct = cat.table_by_oid(c).expect("a child");
                must_own(&cat, info, ct)?;
                let Some(k) = ct.column_index(old) else { continue };
                if ct.columns[k].inh.column.count > parents {
                    return Err(bad(format!("cannot rename inherited column \"{old}\"")));
                }
                run_one(db, txn, &cat, info, c, act, notices)?;
            }
            let cat = db.catalog(txn, info)?;
            run_one(db, txn, &cat, info, oid, act, notices)
        }
        AlterAction::AddConstraint(tc) if tc.check.is_some() => {
            let mut tc = tc.clone();
            if let Some(f) = from {
                // MergeWithExistingConstraint()
                tc.name = f.name.clone();
                let n = tc.name.clone().unwrap_or_default();
                if let Some(old) = t.checks.iter().find(|c| c.name == n) {
                    if old.expr.to_sql() != tc.check.as_ref().expect("a check").to_sql() {
                        return pg_err!("42710", "constraint \"{n}\" for relation \"{name}\" already exists");
                    }
                    if old.no_inherit {
                        return pg_err!("42P17", "constraint \"{n}\" conflicts with non-inherited constraint on relation \"{name}\"");
                    }
                    if !tc.not_valid && old.not_valid && old.enforced {
                        return pg_err!("42P17", "constraint \"{n}\" conflicts with NOT VALID constraint on relation \"{name}\"");
                    }
                    if tc.enforced && !old.enforced {
                        return pg_err!("42P17", "constraint \"{n}\" conflicts with NOT ENFORCED constraint on relation \"{name}\"");
                    }
                    notices.push(("NOTICE", format!("merging constraint \"{n}\" with inherited definition")));
                    let one = t.bound.is_some();
                    return edit(db, txn, info, oid, |t| {
                        let c = t.checks.iter_mut().find(|c| c.name == n).expect("just seen");
                        c.inherited.count += 1;
                        c.inherited.local &= !one;
                    });
                }
                tc.inherited = once;
            } else {
                if tc.no_inherit && t.partitioned() {
                    return Err(bad(format!("cannot add NO INHERIT constraint to partitioned table \"{name}\"")));
                }
                // an inherited one is the table's own too now
                let mut merged = t.clone();
                if t.bound.is_none() && merge_check(&mut merged, &tc, notices)? {
                    return edit(db, txn, info, oid, |t| t.checks = merged.checks);
                }
                if only && !children.is_empty() && !tc.no_inherit {
                    return Err(bad("constraint must be added to child tables too".into()));
                }
            }
            let known: Vec<String> = t.checks.iter().map(|c| c.name.clone()).collect();
            run_one(db, txn, &cat, info, oid, &AlterAction::AddConstraint(tc.clone()), notices)?;
            if children.is_empty() || tc.no_inherit {
                return Ok(());
            }
            let cat = db.catalog(txn, info)?;
            let new = cat.table_by_oid(oid).and_then(|t| t.checks.iter().find(|c| !known.contains(&c.name))).map(|c| c.name.clone());
            recurse(&AlterAction::AddConstraint(tc), From { name: new }, notices)
        }
        AlterAction::AddConstraint(TableConstraint { not_null: true, .. }) | AlterAction::SetNotNull { not_null: true, .. } => {
            let set = matches!(act, AlterAction::SetNotNull { .. });
            let (col, given, mut no_inherit, unchecked) = match act {
                AlterAction::AddConstraint(tc) => (&tc.columns[0], tc.name.clone(), tc.no_inherit, tc.not_valid),
                AlterAction::SetNotNull { column, .. } => (column, None, false, false),
                _ => unreachable!("matched above"),
            };
            let Some(i) = t.column_index(col) else { return run_one(db, txn, &cat, info, oid, act, notices) };
            let c = &t.columns[i];
            if no_inherit && t.partitioned() {
                return Err(wrong_type("not-null constraints on partitioned tables cannot be NO INHERIT".into()));
            }
            if c.not_null {
                if below {
                    if c.inh.no_inherit {
                        return Err(changes_inheritance(t, c, set));
                    }
                    if !set && !unchecked && c.inh.not_valid {
                        return Err(not_valid(t, c));
                    }
                    let one = t.bound.is_some();
                    return edit(db, txn, info, oid, |t| {
                        let x = &mut column_mut(t, col).inh.not_null;
                        x.count += 1;
                        x.local &= !one;
                    });
                }
                if c.inh.no_inherit != no_inherit && !(set && only) {
                    return Err(changes_inheritance(t, c, set));
                }
                if !set {
                    run_one(db, txn, &cat, info, oid, act, notices)?;
                }
                if !c.inh.not_null.local && t.bound.is_none() {
                    edit(db, txn, info, oid, |t| column_mut(t, col).inh.not_null.local = true)?;
                } else if set && c.inh.not_valid {
                    // SET NOT NULL validates it
                    return apply(db, txn, info, oid, &AlterAction::ValidateConstraint { name: not_null_name(t, c) }, only, from, notices);
                }
                return Ok(());
            }
            if only && !children.is_empty() && !no_inherit {
                if !set {
                    return Err(bad("constraint must be added to child tables too".into()));
                }
                if t.partitioned() {
                    return Err(bad("constraint must be added to child tables too".into()).with_hint("Do not specify the ONLY keyword."));
                }
                no_inherit = true;
            }
            let given = from.map_or(given, |f| f.name.clone());
            let tc = TableConstraint { not_null: true, columns: vec![col.clone()], name: given, not_valid: unchecked, ..Default::default() };
            run_one(db, txn, &cat, info, oid, &if set && !below { act.clone() } else { AlterAction::AddConstraint(tc) }, notices)?;
            if below || no_inherit {
                edit(db, txn, info, oid, |t| {
                    let c = column_mut(t, col);
                    c.inh.no_inherit = no_inherit;
                    if below {
                        c.inh.not_null = once;
                    }
                })?;
            }
            if no_inherit {
                return Ok(());
            }
            let cat = db.catalog(txn, info)?;
            let t = cat.table_by_oid(oid).expect("the table is there");
            recurse(act, From { name: Some(not_null_name(t, &t.columns[i])) }, notices)
        }
        AlterAction::AddConstraint(tc) if tc.fk.is_some() => {
            if t.partitioned() && only {
                let to = tc.fk.as_ref().map(|f| names::bare(&f.ref_table).to_string()).unwrap_or_default();
                return Err(wrong_type(format!("cannot use ONLY for foreign key on partitioned table \"{name}\" referencing relation \"{to}\"")));
            }
            let known: Vec<String> = t.fkeys.iter().map(|c| c.name.clone()).collect();
            run_one(db, txn, &cat, info, oid, act, notices)?;
            // the partitions have it too: their rows are checked
            if t.partitioned() {
                let cat = db.catalog(txn, info)?;
                let t = cat.table_by_oid(oid).expect("the table is there");
                for leaf in leaves(&cat, t) {
                    db.storage.mark_ddl(txn, leaf.oid)?;
                }
                if let Some(fk) = t.fkeys.iter().find(|f| !known.contains(&f.name)).filter(|f| f.enforced && !f.not_valid) {
                    check_leaves(db, txn, &cat, info, t, fk)?;
                }
            }
            Ok(())
        }
        AlterAction::AddConstraint(tc) => add_unique(db, txn, info, oid, tc, only, notices),
        AlterAction::ValidateConstraint { name: con } => {
            // QueueNNConstraintValidation()
            if let Some(c) = t.columns.iter().find(|c| c.not_null && not_null_name(t, c) == *con)
                && c.inh.not_valid
                && !c.inh.no_inherit
                && !below
            {
                for (ch, _) in below_with_parents(&cat, t) {
                    if only {
                        return Err(bad("constraint must be validated on child tables too".into()));
                    }
                    let ct = cat.table_by_oid(ch).expect("a child of the table");
                    let Some(x) = ct.columns.iter().find(|x| x.name == c.name && x.inh.not_valid) else { continue };
                    let now = db.catalog(txn, info)?;
                    run_one(db, txn, &now, info, ch, &AlterAction::ValidateConstraint { name: not_null_name(ct, x) }, notices)?;
                }
            }
            if let Some(c) = t.checks.iter().find(|c| c.name == *con)
                && !c.no_inherit
                && c.not_valid
            {
                if only && !children.is_empty() {
                    return Err(bad("constraint must be validated on child tables too".into()));
                }
                recurse(act, plain, notices)?;
            }
            let cat = db.catalog(txn, info)?;
            run_one(db, txn, &cat, info, oid, act, notices)?;
            let cat = db.catalog(txn, info)?;
            let t = cat.table_by_oid(oid).expect("the table is there");
            if t.partitioned() && let Some(fk) = t.fkeys.iter().find(|f| f.name == *con) {
                check_leaves(db, txn, &cat, info, t, fk)?;
            }
            Ok(())
        }
        AlterAction::DropConstraint { name: con, if_exists, cascade } => {
            let nn = t.columns.iter().position(|c| c.not_null && not_null_name(t, c) == *con);
            if let Some(i) = nn {
                return drop_not_null(db, txn, info, oid, &t.columns[i].name.clone(), Some(con), only, below, notices);
            }
            if let Some(c) = t.checks.iter().find(|c| c.name == *con) {
                if c.inherited.count > 0 && !below {
                    return Err(bad(format!("cannot drop inherited constraint \"{con}\" of relation \"{name}\"")));
                }
                if !c.no_inherit {
                    for ch in &children {
                        let cat = db.catalog(txn, info)?;
                        let Some(k) = cat.table_by_oid(*ch).and_then(|t| t.checks.iter().find(|k| k.name == *con)) else { continue };
                        if !only && k.inherited.count == 1 && !k.inherited.local {
                            apply(db, txn, info, *ch, act, false, Some(&plain), notices)?;
                        } else {
                            edit(db, txn, info, *ch, |t| {
                                let k = t.checks.iter_mut().find(|k| k.name == *con).expect("just seen");
                                k.inherited.count = k.inherited.count.saturating_sub(1);
                                k.inherited.local |= only;
                            })?;
                        }
                    }
                }
                let cat = db.catalog(txn, info)?;
                return run_one(db, txn, &cat, info, oid, act, notices);
            }
            if t.fkeys.iter().any(|f| f.name == *con && f.from != 0) {
                return Err(bad(format!("cannot drop inherited constraint \"{con}\" of relation \"{name}\"")));
            }
            if let Some(u) = t.unique.iter().find(|u| u.name == *con) {
                if u.parent != 0 && !below {
                    return Err(bad(format!("cannot drop inherited constraint \"{con}\" of relation \"{name}\"")));
                }
                if t.partitioned() {
                    if only && !children.is_empty() {
                        return Err(bad("cannot remove constraint from only the partitioned table when partitions exist".into()).with_hint("Do not specify the ONLY keyword."));
                    }
                    let mine = if u.primary { pk_index_oid(t) } else { t.indexes.iter().find(|i| i.name == u.name).map_or(0, |i| i.oid) };
                    for ch in &children {
                        let cat = db.catalog(txn, info)?;
                        let Some(k) = cat.table_by_oid(*ch).and_then(|t| indexes(t).into_iter().find(|k| k.parent == mine)) else { continue };
                        let gone = if k.constraint.is_some() {
                            AlterAction::DropConstraint { name: k.name, if_exists: *if_exists, cascade: *cascade }
                        } else {
                            drop_index_row(db, txn, &cat, *ch, k.oid)?;
                            continue;
                        };
                        apply(db, txn, info, *ch, &gone, false, Some(&plain), notices)?;
                    }
                }
            }
            let cat = db.catalog(txn, info)?;
            run_one(db, txn, &cat, info, oid, act, notices)
        }
        AlterAction::SetNotNull { column, not_null: false } => {
            let Some(i) = t.column_index(column) else { return run_one(db, txn, &cat, info, oid, act, notices) };
            if !t.columns[i].not_null {
                return Ok(());
            }
            if t.columns[i].identity.is_some() || t.unique.iter().any(|u| u.primary && u.columns.contains(&i)) {
                return run_one(db, txn, &cat, info, oid, act, notices);
            }
            if t.columns[i].inh.not_null.count > 0 && t.bound.is_some() {
                return Err(bad(format!("column \"{column}\" is marked NOT NULL in parent table")));
            }
            drop_not_null(db, txn, info, oid, column, None, only, below, notices)
        }
        AlterAction::DropExpression { column, .. } => {
            // ATPrepDropExpression()
            if only && !children.is_empty() && !below {
                return pg_err!(code::FEATURE_NOT_SUPPORTED, "ALTER TABLE / DROP EXPRESSION must be applied to child tables too");
            }
            if !below && t.column_index(column).is_some_and(|k| t.columns[k].inh.column.count > 0) {
                return Err(bad("cannot drop generation expression from inherited column".into()));
            }
            run_one(db, txn, &cat, info, oid, act, notices)?;
            recurse(act, plain, notices)
        }
        AlterAction::SetDefault { column, .. } | AlterAction::SetExpression { column, .. } | AlterAction::SetStorage { column, .. } | AlterAction::SetStatistics { column, .. } | AlterAction::SetColumnOptions { column, .. } => {
            run_one(db, txn, &cat, info, oid, act, notices)?;
            if !only {
                let _ = column;
                recurse(act, plain, notices)?;
            }
            Ok(())
        }
        AlterAction::AddIdentity { .. } | AlterAction::SetIdentity { .. } | AlterAction::DropIdentity { .. } => {
            if t.bound.is_some() {
                return Err(bad(match act {
                    AlterAction::AddIdentity { .. } => "cannot add identity to a column of a partition",
                    AlterAction::SetIdentity { .. } => "cannot change identity column of a partition",
                    _ => "cannot drop identity from a column of a partition",
                }
                .into()));
            }
            if t.partitioned() && only {
                return Err(bad(match act {
                    AlterAction::AddIdentity { .. } => "cannot add identity to a column of only the partitioned table",
                    AlterAction::SetIdentity { .. } => "cannot change identity column of only the partitioned table",
                    _ => "cannot drop identity from a column of only the partitioned table",
                }
                .into())
                .with_hint("Do not specify the ONLY keyword."));
            }
            run_one(db, txn, &cat, info, oid, act, notices)
        }
        AlterAction::RenameConstraint { from: old, .. } => {
            let checked = t.checks.iter().find(|c| c.name == *old).filter(|c| !c.no_inherit).map(|c| c.inherited);
            let nn = t.columns.iter().find(|c| c.not_null && not_null_name(t, c) == *old).filter(|c| !c.inh.no_inherit).map(|c| c.inh.not_null);
            if let Some(i) = checked.or(nn) {
                if only && !children.is_empty() {
                    return Err(bad(format!("inherited constraint \"{old}\" must be renamed in child tables too")));
                }
                if i.count > 0 {
                    return Err(bad(format!("cannot rename inherited constraint \"{old}\"")));
                }
                for (c, parents) in below_with_parents(&cat, t) {
                    let cat = db.catalog(txn, info)?;
                    let ct = cat.table_by_oid(c).expect("a child");
                    let mine = ct.checks.iter().find(|c| c.name == *old).map(|c| c.inherited).or_else(|| ct.columns.iter().find(|c| c.not_null && not_null_name(ct, c) == *old).map(|c| c.inh.not_null));
                    let Some(mine) = mine else { continue };
                    if mine.count > parents {
                        return Err(bad(format!("cannot rename inherited constraint \"{old}\"")));
                    }
                    run_one(db, txn, &cat, info, c, act, notices)?;
                }
            } else if t.fkeys.iter().any(|f| f.name == *old && f.from != 0) {
                return Err(bad(format!("cannot rename inherited constraint \"{old}\"")));
            }
            let cat = db.catalog(txn, info)?;
            run_one(db, txn, &cat, info, oid, act, notices)
        }
        AlterAction::AlterConstraint { name: con, enforced, deferrable, no_inherit } => alter_constraint(db, txn, info, oid, con, *enforced, *deferrable, *no_inherit, only, notices),
        AlterAction::EnableTrigger { which, state } => {
            crate::trigger::enable(&db.storage, txn, &cat, oid, &t.name, which, *state, only && t.partitioned())?;
            if t.partitioned() && !only {
                for c in &children {
                    let cat = db.catalog(txn, info)?;
                    let ct = cat.table_by_oid(*c).expect("a child");
                    if matches!(which, TriggerSet::Named(n) if !crate::trigger::of(&cat, *c).iter().any(|t| t.def.name == *n)) {
                        continue;
                    }
                    let _ = ct;
                    apply(db, txn, info, *c, act, false, Some(&plain), notices)?;
                }
            }
            Ok(())
        }
        AlterAction::Inherit { parent, on, .. } => {
            if t.bound.is_some() {
                return Err(wrong_type("cannot change inheritance of a partition".into()));
            }
            if t.of_type != 0 {
                return Err(wrong_type("cannot change inheritance of typed table".into()));
            }
            if t.partitioned() {
                return Err(wrong_type(format!("ALTER action {}INHERIT cannot be performed on relation \"{name}\"", if *on { "" } else { "NO " })).with_detail("This operation is not supported for partitioned tables."));
            }
            let Some(p) = cat.tables.get(parent) else { return Err(cat.missing(parent)) };
            if *on { add_inherit(db, txn, &cat, info, t, p) } else { drop_inherit(db, txn, info, t, p) }
        }
        AlterAction::AttachPartition { table, bound, .. } => {
            if !t.partitioned() {
                return Err(wrong_type(format!("ALTER action ATTACH PARTITION cannot be performed on relation \"{name}\"")).with_detail("This operation is not supported for tables."));
            }
            let Some(c) = cat.tables.get(table) else {
                if cat.views.contains_key(table) {
                    return Err(wrong_type(format!("ALTER action ATTACH PARTITION cannot be performed on relation \"{}\"", names::bare(table))).with_detail("This operation is not supported for views."));
                }
                return Err(cat.missing(table));
            };
            attach(db, txn, &cat, info, t, c, bound)
        }
        AlterAction::DetachPartition { table, concurrently, finalize, .. } => {
            if !t.partitioned() {
                return Err(wrong_type(format!("ALTER action DETACH PARTITION{} cannot be performed on relation \"{name}\"", if *finalize { " ... FINALIZE" } else { "" })).with_detail("This operation is not supported for tables."));
            }
            if *concurrently && default_partition(&cat, info, t)?.is_some() {
                return Err(PgError::new(NOT_READY, "cannot detach partitions concurrently when a default partition exists"));
            }
            let Some(c) = cat.tables.get(table) else { return Err(cat.missing(table)) };
            if *finalize {
                return Err(PgError::new(NOT_READY, format!("cannot complete detaching partition \"{}\"", names::bare(&c.name))).with_detail("There's no pending concurrent detach."));
            }
            detach(db, txn, &cat, info, t, c)
        }
        _ => run_one(db, txn, &cat, info, oid, act, notices),
    }
}

/// The rows of all partitions satisfy a foreign key
fn check_leaves(db: &Database, txn: &Txn, cat: &Catalog, info: &SessionInfo, t: &Table, fk: &ForeignKey) -> PgResult<()> {
    for leaf in leaves(cat, t) {
        let place = |c: &usize| leaf.column_index(&t.columns[*c].name).expect("a partition has the columns");
        crate::ri::initial_check(&db.storage, txn, cat, info, leaf, &ForeignKey { columns: fk.columns.iter().map(place).collect(), ..fk.clone() })?;
    }
    Ok(())
}

/// DROP INDEX of one that belonged to an index of the partitioned table
fn drop_index_row(db: &Database, txn: &Txn, cat: &Catalog, table: u32, index: u32) -> PgResult<()> {
    let Some(t) = cat.table_by_oid(table) else { return Ok(()) };
    let Some(i) = t.indexes.iter().find(|i| i.oid == index) else { return Ok(()) };
    crate::engine::remove_index(&db.storage, txn, t, i)
}

/// DROP INDEX on a partitioned table: those of its partitions too
pub fn drop_index(db: &Database, txn: &Txn, info: &SessionInfo, table: u32, index: u32) -> PgResult<()> {
    let cat = db.catalog(txn, info)?;
    for c in cat.children_of(table) {
        if let Some(i) = c.indexes.iter().find(|i| i.parent == index) {
            drop_index(db, txn, info, c.oid, i.oid)?;
        }
    }
    drop_index_row(db, txn, &cat, table, index)
}

/// ATExecDropNotNull() and dropconstraint_internal() for NOT NULL
#[allow(clippy::too_many_arguments)]
fn drop_not_null(db: &Database, txn: &Txn, info: &SessionInfo, oid: u32, col: &str, con: Option<&str>, only: bool, below: bool, notices: &mut Vec<(&'static str, String)>) -> PgResult<()> {
    let cat = db.catalog(txn, info)?;
    let t = cat.table_by_oid(oid).expect("the table is there");
    let name = names::bare(&t.name);
    let i = t.column_index(col).expect("the column is there");
    let c = &t.columns[i];
    let own = not_null_name(t, c);
    if c.inh.not_null.count > 0 && !below {
        return pg_err!("42P16", "cannot drop inherited constraint \"{own}\" of relation \"{name}\"");
    }
    let children: Vec<u32> = cat.children.get(&oid).cloned().unwrap_or_default();
    // (the primary key and identity columns: the usual errors)
    let act = match con {
        Some(n) => AlterAction::DropConstraint { name: n.to_string(), if_exists: false, cascade: false },
        None => AlterAction::DropConstraint { name: own, if_exists: false, cascade: false },
    };
    let was_no_inherit = c.inh.no_inherit;
    run_one(db, txn, &cat, info, oid, &act, notices)?;
    edit(db, txn, info, oid, |t| {
        let c = column_mut(t, col);
        c.inh.not_null = Inherited::default();
        c.inh.no_inherit = false;
    })?;
    if was_no_inherit {
        return Ok(());
    }
    for ch in children {
        let cat = db.catalog(txn, info)?;
        let ct = cat.table_by_oid(ch).expect("a child");
        must_own(&cat, info, ct)?;
        let Some(k) = ct.column_index(col) else { continue };
        let x = ct.columns[k].inh.not_null;
        if !ct.columns[k].not_null || x.count == 0 {
            continue;
        }
        if !only && x.count == 1 && !x.local {
            drop_not_null(db, txn, info, ch, col, None, false, true, notices)?;
        } else {
            edit(db, txn, info, ch, |t| {
                let x = &mut column_mut(t, col).inh.not_null;
                x.count -= 1;
                x.local |= only;
            })?;
        }
    }
    Ok(())
}

/// AdjustNotNullInheritance(): a constraint that is not valid is no good
pub fn not_valid(t: &Table, c: &Column) -> PgError {
    PgError::new(NOT_READY, format!("incompatible NOT VALID constraint \"{}\" on relation \"{}\"", not_null_name(t, c), names::bare(&t.name)))
        .with_hint("You might need to validate it using ALTER TABLE ... VALIDATE CONSTRAINT.")
}

/// verifyNotNullPKCompatible()
pub fn check_primary_key_column(t: &Table, c: &Column) -> PgResult<()> {
    let (what, hint) = if c.inh.no_inherit {
        ("NO INHERIT", "You might need to make the existing constraint inheritable using ALTER TABLE ... ALTER CONSTRAINT ... INHERIT.")
    } else if c.inh.not_valid {
        ("NOT VALID", "You might need to validate it using ALTER TABLE ... VALIDATE CONSTRAINT.")
    } else {
        return Ok(());
    };
    Err(PgError::new(NOT_READY, format!("cannot create primary key on column \"{}\"", c.name))
        .with_detail(format!("The constraint \"{}\" on column \"{}\" of table \"{}\", marked {what}, is incompatible with a primary key.", not_null_name(t, c), c.name, names::bare(&t.name)))
        .with_hint(hint))
}

/// AdjustNotNullInheritance(), and what ATExecSetNotNull() says
fn changes_inheritance(t: &Table, c: &Column, set: bool) -> PgError {
    let m = format!("cannot change NO INHERIT status of NOT NULL constraint \"{}\" on relation \"{}\"", not_null_name(t, c), names::bare(&t.name));
    if set {
        return PgError::new(code::FEATURE_NOT_SUPPORTED, m);
    }
    PgError::new(NOT_READY, m).with_hint("You might need to make the existing constraint inheritable using ALTER TABLE ... ALTER CONSTRAINT ... INHERIT.")
}

/// find_all_inheritors(): the tables below, and how many of their parents
/// are among them (or are the table itself)
fn below_with_parents(cat: &Catalog, t: &Table) -> Vec<(u32, u16)> {
    let all: Vec<u32> = cat.inheritors(t).iter().map(|c| c.oid).collect();
    all.iter().filter(|o| **o != t.oid).map(|&o| (o, cat.table_by_oid(o).map_or(0, |c| c.parents.iter().filter(|p| **p == t.oid || all.contains(p)).count() as u16))).collect()
}

/// ATExecAlterConstraint()
#[allow(clippy::too_many_arguments)]
fn alter_constraint(db: &Database, txn: &Txn, info: &SessionInfo, oid: u32, con: &str, enforced: Option<bool>, deferrable: Option<(bool, bool)>, no_inherit: Option<bool>, only: bool, notices: &mut Vec<(&'static str, String)>) -> PgResult<()> {
    let cat = db.catalog(txn, info)?;
    let t = cat.table_by_oid(oid).expect("the table is there");
    let name = names::bare(&t.name);
    if t.partitioned() && only {
        return Err(PgError::new("42P16", "constraint must be altered in child tables too").with_hint("Do not specify the ONLY keyword."));
    }
    let fk = t.fkeys.iter().find(|f| f.name == con);
    let check = t.checks.iter().find(|c| c.name == con);
    let nn = t.columns.iter().any(|c| c.not_null && not_null_name(t, c) == con);
    if fk.is_none() && check.is_none() && !nn && !t.unique.iter().any(|u| u.name == con) {
        return pg_err!(code::UNDEFINED_OBJECT, "constraint \"{con}\" of relation \"{name}\" does not exist");
    }
    if deferrable.is_some() && fk.is_none() {
        return Err(wrong_type(format!("constraint \"{con}\" of relation \"{name}\" is not a foreign key constraint")));
    }
    if enforced.is_some() && fk.is_none() && check.is_none() {
        return Err(wrong_type(format!("cannot alter enforceability of constraint \"{con}\" of relation \"{name}\"")).with_hint("Only foreign key and check constraints can change enforceability."));
    }
    if let Some(n) = no_inherit {
        constraint_inherit(db, txn, info, oid, con, n, notices)?;
    }
    if let (Some(_), Some(e)) = (check, enforced) {
        return enforce_check(db, txn, info, oid, con, e, only, None, notices);
    }
    let Some(fk) = fk.filter(|_| enforced.is_some() || deferrable.is_some()) else { return Ok(()) };
    if fk.from != 0 {
        let (table, own) = crate::ri::as_declared(&cat, t, fk);
        return Err(PgError::new(NOT_READY, format!("cannot alter constraint \"{con}\" on relation \"{name}\""))
            .with_detail(format!("Constraint \"{con}\" is derived from constraint \"{own}\" of relation \"{}\".", names::bare(&table)))
            .with_hint("You may alter the constraint it derives from instead."));
    }
    // it, and those of partitions that were there before they were attached
    let columns: Vec<String> = fk.columns.iter().map(|&k| t.columns[k].name.clone()).collect();
    let mine = |c: &Table, f: &ForeignKey| f.own && f.from == oid && f.ref_table == fk.ref_table && f.columns.iter().map(|&k| &c.columns[k].name).eq(&columns);
    let change = |f: &mut ForeignKey| {
        if let Some(e) = enforced {
            f.enforced = e;
            f.not_valid = !e;
        }
        if let Some((d, i)) = deferrable {
            (f.deferrable, f.deferred) = (d, i);
        }
    };
    let check_rows = enforced == Some(true) && !fk.enforced;
    if check_rows {
        crate::engine::lock_referenced(&db.storage, txn, &cat, &t.name, &[ForeignKey { enforced: true, ..fk.clone() }])?;
    }
    edit(db, txn, info, oid, |t| t.fkeys.iter_mut().filter(|f| f.name == con).for_each(change))?;
    for c in cat.inheritors(t).into_iter().filter(|c| c.oid != oid && t.partitioned()) {
        db.storage.mark_ddl(txn, c.oid)?;
        if c.fkeys.iter().any(|f| mine(c, f)) {
            let names: Vec<String> = c.fkeys.iter().filter(|f| mine(c, f)).map(|f| f.name.clone()).collect();
            edit(db, txn, info, c.oid, |t| t.fkeys.iter_mut().filter(|f| names.contains(&f.name)).for_each(change))?;
        }
    }
    if check_rows {
        let cat = db.catalog(txn, info)?;
        let t = cat.table_by_oid(oid).expect("the table is there");
        if let Some(fk) = t.fkeys.iter().find(|f| f.name == con) {
            check_leaves(db, txn, &cat, info, t, fk)?;
        }
    }
    Ok(())
}

/// ATCheckCheckConstrHasEnforcedParent(): a parent whose constraint stays
/// enforced, also because of its own parents
fn enforced_parent<'c>(cat: &'c Catalog, t: &Table, con: &str, changing: &[u32]) -> Option<&'c Table> {
    t.parents.iter().filter_map(|p| cat.table_by_oid(*p)).find(|p| {
        let Some(k) = p.checks.iter().find(|k| k.name == con && !k.no_inherit) else { return false };
        k.enforced && (!changing.contains(&p.oid) || enforced_parent(cat, p, con, changing).is_some())
    })
}

/// ATExecAlterCheckConstrEnforceability(). `changing`, below the table that
/// the statement names: the tables whose constraints change
#[allow(clippy::too_many_arguments)]
fn enforce_check(db: &Database, txn: &Txn, info: &SessionInfo, oid: u32, con: &str, enforced: bool, only: bool, changing: Option<&[u32]>, notices: &mut Vec<(&'static str, String)>) -> PgResult<()> {
    let cat = db.catalog(txn, info)?;
    let t = cat.table_by_oid(oid).expect("the table is there");
    let name = names::bare(&t.name);
    let Some(c) = t.checks.iter().find(|c| c.name == con) else {
        return pg_err!(code::UNDEFINED_OBJECT, "constraint \"{con}\" of relation \"{name}\" does not exist");
    };
    let mut target = enforced;
    if !enforced && (changing.is_none() || t.bound.is_none()) {
        let by = enforced_parent(&cat, t, con, changing.unwrap_or(&[]));
        if let Some(p) = by {
            if changing.is_none() {
                return Err(PgError::new("42P17", format!("cannot mark inherited constraint \"{con}\" as NOT ENFORCED")).with_detail(format!("The matching constraint on parent table \"{}\" is ENFORCED.", names::bare(&p.name))));
            }
            target = true;
        }
    }
    if changing.is_some() && enforced && c.enforced && c.not_valid {
        return Err(PgError::new("42P17", format!("constraint \"{con}\" conflicts with NOT VALID constraint on child table \"{name}\""))
            .with_hint(format!("You may need to use ALTER TABLE ... VALIDATE CONSTRAINT on table \"{name}\" first.")));
    }
    let changed = c.enforced != target;
    let no_inherit = c.no_inherit;
    if changed {
        // (what is enforced now is not known to hold yet)
        edit(db, txn, info, oid, |t| t.checks.iter_mut().filter(|c| c.name == con).for_each(|c| (c.enforced, c.not_valid) = (target, true)))?;
    }
    if (!enforced || changed) && changing.is_none() && !no_inherit {
        let below: Vec<u32> = cat.inheritors(t).iter().map(|c| c.oid).filter(|o| *o != oid).collect();
        if only && !below.is_empty() {
            return Err(PgError::new("42P16", "constraint must be altered on child tables too").with_hint("Do not specify the ONLY keyword."));
        }
        let all: Vec<u32> = std::iter::once(oid).chain(below.iter().copied()).collect();
        for c in below {
            enforce_check(db, txn, info, c, con, enforced, false, Some(&all), notices)?;
        }
    }
    if changed && target {
        let cat = db.catalog(txn, info)?;
        run_one(db, txn, &cat, info, oid, &AlterAction::ValidateConstraint { name: con.to_string() }, notices)?;
    }
    Ok(())
}

/// ATExecAlterConstrInheritability()
fn constraint_inherit(db: &Database, txn: &Txn, info: &SessionInfo, oid: u32, con: &str, no_inherit: bool, notices: &mut Vec<(&'static str, String)>) -> PgResult<()> {
    let cat = db.catalog(txn, info)?;
    let t = cat.table_by_oid(oid).expect("the table is there");
    let name = names::bare(&t.name);
    let Some(i) = t.columns.iter().position(|c| c.not_null && not_null_name(t, c) == con) else {
        if t.checks.iter().any(|c| c.name == con) || t.fkeys.iter().any(|c| c.name == con) || t.unique.iter().any(|c| c.name == con) {
            return Err(wrong_type(format!("constraint \"{con}\" of relation \"{name}\" is not a not-null constraint")));
        }
        return pg_err!(code::UNDEFINED_OBJECT, "constraint \"{con}\" of relation \"{name}\" does not exist");
    };
    if t.partitioned() && no_inherit {
        return pg_err!(code::FEATURE_NOT_SUPPORTED, "not-null constraint \"{con}\" on partitioned table \"{name}\" cannot be NO INHERIT");
    }
    let c = &t.columns[i];
    if no_inherit && c.inh.not_null.count > 0 {
        return pg_err!("55000", "cannot alter inherited constraint \"{con}\" on relation \"{name}\"");
    }
    if c.inh.no_inherit == no_inherit {
        return Ok(());
    }
    let col = c.name.clone();
    edit(db, txn, info, oid, |t| column_mut(t, &col).inh.no_inherit = no_inherit)?;
    let own = con.to_string();
    for ch in cat.children.get(&oid).cloned().unwrap_or_default() {
        if no_inherit {
            edit(db, txn, info, ch, |t| {
                let x = &mut column_mut(t, &col).inh.not_null;
                x.count = x.count.saturating_sub(1);
                x.local = true;
            })?;
        } else {
            let act = AlterAction::SetNotNull { column: col.clone(), not_null: true };
            apply(db, txn, info, ch, &act, false, Some(&From { name: Some(own.clone()) }), notices)?;
        }
    }
    Ok(())
}

/// A trigger that a child table cannot have
fn row_trigger_with_transitions(cat: &Catalog, oid: u32) -> Option<String> {
    crate::trigger::of(cat, oid).iter().find(|t| t.def.row && !t.def.referencing.is_empty()).map(|t| t.def.name.clone())
}

/// MergeAttributesIntoExisting() and MergeConstraintsIntoExisting(): the
/// child as it is with one more parent
fn merge_existing(p: &Table, c: &Table) -> PgResult<Table> {
    let name = names::bare(&c.name);
    let mismatch = |m: String| PgError::new(code::DATATYPE_MISMATCH, m);
    let part = p.partitioned();
    let mut t = c.clone();
    let add = |i: &mut Inherited| {
        i.count += 1;
        i.local &= !part;
    };
    for pc in &p.columns {
        let Some(k) = t.column_index(&pc.name) else { return Err(mismatch(format!("child table is missing column \"{}\"", pc.name))) };
        let x = &mut t.columns[k];
        if x.ty != pc.ty {
            return Err(mismatch(format!("child table \"{name}\" has different type for column \"{}\"", pc.name)));
        }
        if x.collation() != pc.collation() {
            return Err(PgError { sqlstate: "42P21", ..mismatch(format!("child table \"{name}\" has different collation for column \"{}\"", pc.name)) });
        }
        if pc.not_null && !pc.inh.no_inherit {
            if !x.not_null {
                return Err(mismatch(format!("column \"{}\" in child table \"{name}\" must be marked NOT NULL", pc.name)));
            }
            if x.inh.no_inherit {
                let n = not_null_name(c, &c.columns[k]);
                return pg_err!("42P17", "constraint \"{n}\" conflicts with non-inherited constraint on child table \"{name}\"");
            }
            if !pc.inh.not_valid && x.inh.not_valid {
                let n = not_null_name(c, &c.columns[k]);
                return pg_err!("42P17", "constraint \"{n}\" conflicts with NOT VALID constraint on child table \"{name}\"");
            }
            add(&mut x.inh.not_null);
        }
        crate::generated::check_existing(pc.generated, x.generated, &pc.name)?;
        add(&mut x.inh.column);
    }
    for k in p.checks.iter().filter(|k| !k.no_inherit) {
        let Some(x) = t.checks.iter_mut().find(|x| x.name == k.name) else { return Err(mismatch(format!("child table is missing constraint \"{}\"", k.name))) };
        if x.expr.to_sql() != k.expr.to_sql() {
            return Err(mismatch(format!("child table \"{name}\" has different definition for check constraint \"{}\"", k.name)));
        }
        let why = if x.no_inherit {
            "non-inherited"
        } else if !k.not_valid && x.enforced && x.not_valid {
            "NOT VALID"
        } else if k.enforced && !x.enforced {
            "NOT ENFORCED"
        } else {
            add(&mut x.inherited);
            continue;
        };
        return pg_err!("42P17", "constraint \"{}\" conflicts with {why} constraint on child table \"{name}\"", k.name);
    }
    t.parents.push(p.oid);
    Ok(t)
}

fn must_own(cat: &Catalog, info: &SessionInfo, t: &Table) -> PgResult<()> {
    if cat.sec.owns(info.me.role, crate::acl::CLASS_REL, t.oid) { Ok(()) } else { pg_err!("42501", "must be owner of table {}", names::bare(&t.name)) }
}

/// ATExecAddInherit()
fn add_inherit(db: &Database, txn: &Txn, cat: &Catalog, info: &SessionInfo, c: &Table, p: &Table) -> PgResult<()> {
    let (pn, cn) = (names::bare(&p.name), names::bare(&c.name));
    must_own(cat, info, p)?;
    if names::in_temp(&p.name) && !names::in_temp(&c.name) {
        return Err(wrong_type(format!("cannot inherit from temporary relation \"{pn}\"")));
    }
    if p.partitioned() {
        return Err(wrong_type(format!("cannot inherit from partitioned table \"{pn}\"")));
    }
    if p.bound.is_some() {
        return Err(wrong_type("cannot inherit from a partition".into()));
    }
    if cat.inheritors(c).iter().any(|x| x.oid == p.oid) {
        return Err(PgError::new(code::DUPLICATE_TABLE, "circular inheritance not allowed").with_detail(format!("\"{pn}\" is already a child of \"{cn}\".")));
    }
    if let Some(n) = row_trigger_with_transitions(cat, c.oid) {
        return Err(PgError::new(code::FEATURE_NOT_SUPPORTED, format!("trigger \"{n}\" prevents table \"{cn}\" from becoming an inheritance child")).with_detail("ROW triggers with transition tables are not supported in inheritance hierarchies."));
    }
    if c.parents.contains(&p.oid) {
        return pg_err!(code::DUPLICATE_TABLE, "relation \"{pn}\" would be inherited from more than once");
    }
    let t = merge_existing(p, c)?;
    db.storage.mark_ddl(txn, c.oid)?;
    db.storage.mark_ddl_shared(txn, p.oid)?;
    crate::engine::write_table_def(&db.storage, txn, &t)
}

/// RemoveInheritance()
fn without_parent(p: &Table, c: &Table) -> Table {
    let mut t = c.clone();
    t.parents.retain(|o| *o != p.oid);
    let less = |i: &mut Inherited| {
        i.count = i.count.saturating_sub(1);
        if i.count == 0 {
            i.local = true;
        }
    };
    for x in t.columns.iter_mut().filter(|x| x.inh.column.count > 0) {
        if let Some(pc) = p.columns.iter().find(|pc| pc.name == x.name) {
            less(&mut x.inh.column);
            if pc.not_null && !pc.inh.no_inherit && x.not_null {
                less(&mut x.inh.not_null);
            }
        }
    }
    for x in t.checks.iter_mut().filter(|x| x.inherited.count > 0) {
        if p.checks.iter().any(|k| k.name == x.name && !k.no_inherit) {
            less(&mut x.inherited);
        }
    }
    t
}

fn drop_inherit(db: &Database, txn: &Txn, info: &SessionInfo, c: &Table, p: &Table) -> PgResult<()> {
    let _ = info;
    if !c.parents.contains(&p.oid) {
        return pg_err!(code::UNDEFINED_TABLE, "relation \"{}\" is not a parent of relation \"{}\"", names::bare(&p.name), names::bare(&c.name));
    }
    db.storage.mark_ddl(txn, c.oid)?;
    db.storage.mark_ddl_shared(txn, p.oid)?;
    crate::engine::write_table_def(&db.storage, txn, &without_parent(p, c))
}

/// ATExecAttachPartition()
fn attach(db: &Database, txn: &Txn, cat: &Catalog, info: &SessionInfo, p: &Table, c: &Table, spec: &BoundSpec) -> PgResult<()> {
    let storage = &db.storage;
    let (pn, cn) = (names::bare(&p.name), names::bare(&c.name));
    must_own(cat, info, c)?;
    if c.bound.is_some() {
        return Err(wrong_type(format!("\"{cn}\" is already a partition")));
    }
    crate::publication::check_attach(cat, c)?;
    if !c.parents.is_empty() {
        return Err(wrong_type("cannot attach inheritance child as partition".into()));
    }
    if !c.partitioned() && cat.children.contains_key(&c.oid) {
        return Err(wrong_type("cannot attach inheritance parent as partition".into()));
    }
    if cat.inheritors(c).iter().any(|x| x.oid == p.oid) {
        return Err(PgError::new(code::DUPLICATE_TABLE, "circular inheritance not allowed").with_detail(format!("\"{pn}\" is already a child of \"{cn}\".")));
    }
    match (names::in_temp(&p.name), names::in_temp(&c.name)) {
        (false, true) => return Err(wrong_type(format!("cannot attach a temporary relation as partition of permanent relation \"{pn}\""))),
        (true, false) => return Err(wrong_type(format!("cannot attach a permanent relation as partition of temporary relation \"{pn}\""))),
        _ => {}
    }
    for x in &c.columns {
        if x.identity.is_some() {
            return Err(PgError::new(NOT_READY, format!("table \"{cn}\" being attached contains an identity column \"{}\"", x.name)).with_detail("The new partition may not contain an identity column."));
        }
        if p.column_index(&x.name).is_none() {
            return Err(PgError::new(code::DATATYPE_MISMATCH, format!("table \"{cn}\" contains column \"{}\" not found in parent \"{pn}\"", x.name)).with_detail("The new partition may contain only the columns present in parent."));
        }
    }
    if let Some(n) = row_trigger_with_transitions(cat, c.oid) {
        return Err(PgError::new(code::FEATURE_NOT_SUPPORTED, format!("trigger \"{n}\" prevents table \"{cn}\" from becoming a partition")).with_detail("ROW triggers with transition tables are not supported on partitions."));
    }
    // CloneFkReferencing()
    for a in std::iter::once(p).chain(cat.ancestors(p)) {
        for fk in a.fkeys.iter().filter(|f| f.from == 0) {
            if fk.ref_table == c.name {
                return Err(PgError::new(code::FEATURE_NOT_SUPPORTED, format!("cannot attach table \"{cn}\" as a partition because it is referenced by foreign key \"{}\"", fk.name)));
            }
            let same = |f: &&ForeignKey| f.ref_table == fk.ref_table && f.ref_columns == fk.ref_columns && f.columns.iter().map(|&k| &c.columns[k].name).eq(fk.columns.iter().map(|&k| &a.columns[k].name));
            if let Some(f) = c.fkeys.iter().find(same).filter(|f| f.enforced != fk.enforced) {
                return pg_err!("42P17", "constraint \"{}\" enforceability conflicts with constraint \"{}\" on relation \"{cn}\"", fk.name, f.name);
            }
        }
    }
    // CloneRowTriggersToPartition()
    for g in crate::trigger::of(cat, p.oid).iter().filter(|g| g.def.row) {
        for x in cat.inheritors(c) {
            if crate::trigger::of(cat, x.oid).iter().any(|o| o.def.name == g.def.name) {
                return pg_err!("42710", "trigger \"{}\" for relation \"{}\" already exists", g.def.name, names::bare(&x.name));
            }
        }
    }
    let bound = new_bound(storage, txn, cat, info, p, &c.name, spec)?;
    let mut t = merge_existing(p, c)?;
    t.bound = Some(Arc::new(bound));
    storage.mark_ddl(txn, p.oid)?;
    for x in cat.inheritors(c) {
        storage.mark_ddl(txn, x.oid)?;
    }
    // the rows that those of the new partition refer to must stay
    for a in std::iter::once(p).chain(cat.ancestors(p)) {
        crate::engine::lock_referenced(storage, txn, cat, &c.name, &a.fkeys)?;
    }
    crate::engine::write_table_def(storage, txn, &t)?;
    if c.foreign.is_some() && indexes(p).iter().any(|i| i.unique) {
        return Err(wrong_type(format!("cannot attach foreign table \"{cn}\" as partition of partitioned table \"{pn}\"")).with_detail(format!("Partitioned table \"{pn}\" contains unique indexes.")));
    }
    ensure_indexes(db, txn, info, p.oid, c.oid)?;
    let cat = db.catalog(txn, info)?;
    let t = cat.table_by_oid(c.oid).expect("the partition is there");
    validate_rows(storage, txn, &cat, info, t, false)?;
    // the foreign keys it has now
    let root = cat.table_by_oid(p.oid).expect("the parent is there");
    for a in std::iter::once(root).chain(cat.ancestors(root)) {
        for fk in a.fkeys.iter().filter(|f| f.from == 0 && f.enforced && !f.not_valid) {
            let known = c.fkeys.iter().any(|f| f.ref_table == fk.ref_table && !f.not_valid && f.columns.iter().map(|&k| &c.columns[k].name).eq(fk.columns.iter().map(|&k| &a.columns[k].name)));
            if known {
                continue;
            }
            // its own one is valid then
            if let Some(f) = t.fkeys.iter().find(|f| f.own && f.from == a.oid && f.not_valid && f.enforced && f.ref_table == fk.ref_table && f.columns.iter().map(|&k| &t.columns[k].name).eq(fk.columns.iter().map(|&k| &a.columns[k].name))) {
                let n = f.name.clone();
                edit(db, txn, info, t.oid, |t| t.fkeys.iter_mut().filter(|f| f.name == n).for_each(|f| f.not_valid = false))?;
            }
            for leaf in leaves(&cat, t) {
                let place = |k: &usize| leaf.column_index(&a.columns[*k].name).expect("a partition has the columns");
                let fk = leaf.fkeys.iter().find(|f| f.from == a.oid && f.ref_table == fk.ref_table && f.columns == fk.columns.iter().map(place).collect::<Vec<_>>()).map_or_else(|| fk.clone(), |f| ForeignKey { name: f.name.clone(), ..fk.clone() });
                crate::ri::initial_check(storage, txn, &cat, info, leaf, &ForeignKey { columns: fk.columns.iter().map(place).collect(), ..fk.clone() })?;
            }
        }
    }
    if let Some(d) = default_partition(&cat, info, root)?.filter(|d| d.oid != c.oid) {
        storage.mark_ddl(txn, d.oid)?;
        validate_rows(storage, txn, &cat, info, d, true)?;
    }
    Ok(())
}

/// ATExecDetachPartition()
fn detach(db: &Database, txn: &Txn, cat: &Catalog, info: &SessionInfo, p: &Table, c: &Table) -> PgResult<()> {
    let storage = &db.storage;
    if c.bound.is_none() || c.parents.first() != Some(&p.oid) {
        return pg_err!(code::UNDEFINED_TABLE, "relation \"{}\" is not a partition of relation \"{}\"", names::bare(&c.name), names::bare(&p.name));
    }
    // ATDetachCheckNoForeignKeyRefs()
    for a in std::iter::once(p).chain(cat.ancestors(p)) {
        for (r, fk) in cat.referencing(&a.name).into_iter().filter(|(_, f)| f.from == 0) {
            crate::ri::check_detach(storage, txn, cat, info, a, c, r, fk)?;
        }
    }
    storage.mark_ddl(txn, p.oid)?;
    storage.mark_ddl(txn, c.oid)?;
    let mut t = without_parent(p, c);
    t.bound = None;
    // the foreign keys are its own now, and so are the indexes and triggers
    t.fkeys.iter_mut().for_each(|f| (f.from, f.own) = (0, true));
    t.unique.iter_mut().for_each(|u| u.parent = 0);
    for (x, pc) in t.columns.iter_mut().filter(|x| x.inh.identity).map(|x| (x, ())) {
        let _ = pc;
        x.inh.identity = false;
        x.identity = None;
        x.seq = None;
    }
    for i in t.indexes.iter_mut().filter(|i| i.parent != 0) {
        i.parent = 0;
    }
    crate::engine::write_table_def(storage, txn, &t)?;
    for i in t.indexes.clone().iter().filter(|i| c.indexes.iter().any(|o| o.oid == i.oid && o.parent != 0)) {
        crate::engine::write_index_def(storage, txn, &t, i)?;
    }
    // DropClonedTriggersFromPartition(): what was written about the triggers
    // of the partitioned table
    for x in cat.inheritors(c) {
        crate::trigger::forget_inherited(storage, txn, cat, x.oid, &|above| above != c.oid && !cat.inheritors(c).iter().any(|y| y.oid == above))?;
    }
    Ok(())
}

/// Rows of the partitioned table `t`, as rows of the table that has them
pub fn moved(cat: &Catalog, t: &Table, leaf: &Table, row: &Row) -> Row {
    let _ = cat;
    crate::partition::convert(row, &t.map_to(leaf), leaf.columns.len())
}
