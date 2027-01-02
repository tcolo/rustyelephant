//! Materialized views: commands/matview.c, the part of createas.c that
//! makes them, and what tablecmds.c lets ALTER do with them.
//!
//! A materialized view is a table that keeps its query (catalog::MatView):
//! storage, scans, indexes, statistics and privileges are those of a table,
//! dependencies and pg_get_viewdef() those of a view (Catalog::rule()).
//!
//! Portions Copyright (c) 1996-2026, PostgreSQL Global Development Group
//! Portions Copyright (c) 1994, Regents of the University of California

use std::cell::Cell;
use std::collections::HashMap;
use std::sync::Arc;

use crate::analyze::{Binder, SessionInfo};
use crate::ast::{AlterAction, AlterTableStmt, CreateMatViewStmt, CreateViewStmt, InsertSource, InsertStmt, Loc, SelectStmt, Statement, TriggerSet};
use crate::catalog::{Catalog, EXPR, Index, MatView, Row, Table};
use crate::engine::{Database, ExecResult};
use crate::error::{PgError, PgResult, code};
use crate::names;
use crate::pg_err;
use crate::storage::{Storage, Txn};
use crate::types::DataType;

thread_local! {
    /// MatViewIncrementalMaintenanceIsEnabled(): the one that is written now
    static FILLED: Cell<u32> = const { Cell::new(0) };
}

/// May the rows of this materialized view be written? Only by what is here
pub fn is_filled(oid: u32) -> bool {
    FILLED.with(Cell::get) == oid
}

struct Filling(u32);

impl Filling {
    fn new(oid: u32) -> Self {
        Filling(FILLED.with(|f| f.replace(oid)))
    }
}

impl Drop for Filling {
    fn drop(&mut self) {
        FILLED.with(|f| f.set(self.0));
    }
}

/// ExecOpenScanRelation()
pub fn check_scannable(t: &Table) -> PgResult<()> {
    match &t.matview {
        Some(m) if !m.populated => {
            Err(PgError::new(code::OBJECT_NOT_IN_PREREQUISITE_STATE, format!("materialized view \"{}\" has not been populated", names::bare(&t.name))).with_hint("Use the REFRESH MATERIALIZED VIEW command."))
        }
        _ => Ok(()),
    }
}

/// ExecCreateTableAs() for a materialized view: it is made without data,
/// then refreshed
pub fn create(db: &Database, txn: &Txn, cat: &Catalog, info: &SessionInfo, c: &CreateMatViewStmt, ri: &mut crate::ri::RiState) -> PgResult<ExecResult> {
    const TAG: &str = "CREATE MATERIALIZED VIEW";
    if cat.relation_exists(&c.name) {
        if c.if_not_exists {
            return Ok(ExecResult::command(TAG).with_notice(format!("relation \"{}\" already exists, skipping", c.name)));
        }
        return pg_err!(code::DUPLICATE_TABLE, "relation \"{}\" already exists", c.name);
    }
    if c.query.into.is_some() {
        return pg_err!(code::FEATURE_NOT_SUPPORTED, "materialized views must not contain SELECT INTO");
    }
    let mut columns = crate::views::query_columns(cat, info, &c.query)?;
    if c.columns.len() > columns.len() {
        return pg_err!(code::SYNTAX_ERROR, "too many column names were specified");
    }
    for (x, n) in columns.iter_mut().zip(&c.columns) {
        x.0 = n.clone();
    }
    for (i, (n, ty)) in columns.iter().enumerate() {
        if columns[..i].iter().any(|x| x.0 == *n) {
            return pg_err!(code::DUPLICATE_COLUMN, "column \"{n}\" specified more than once");
        }
        if matches!(ty, DataType::Void | DataType::Record) {
            return pg_err!(code::INVALID_TABLE_DEFINITION, "column \"{n}\" has pseudo-type {}", ty.name());
        }
        crate::acl::check_type(cat, info, ty)?;
    }
    // (the query is stored as that of a view)
    let view = CreateViewStmt {
        name: c.name.clone(),
        temp_on: None,
        or_replace: false,
        columns: c.columns.clone(),
        col_types: vec![],
        col_collations: vec![],
        query: c.query.clone(),
        query_sql: c.query_sql.clone(),
        check_option: None,
        invoker: None,
        barrier: None,
        defaults: vec![],
        comments: vec![],
    };
    let view = crate::views::expand_stars(cat, info, &view)?;
    crate::engine::create_matview_table(&db.storage, txn, cat, info, &c.name, &columns, &c.options, &c.tablespace, view)?;
    if !c.with_data {
        return Ok(ExecResult::command(TAG));
    }
    let n = refill(db, txn, info, &c.name, info.me.role, true, ri)?;
    Ok(ExecResult::command(format!("SELECT {n}")))
}

/// ExecRefreshMatView()
pub fn refresh(db: &Database, txn: &Txn, cat: &Catalog, info: &SessionInfo, name: &str, concurrently: bool, with_data: bool, ri: &mut crate::ri::RiState) -> PgResult<ExecResult> {
    let unsupported = |m: &str| PgError::new(code::FEATURE_NOT_SUPPORTED, m);
    let Some((t, m)) = cat.tables.get(name).and_then(|t| Some((t, t.matview.as_ref()?))) else {
        // RangeVarCallbackMaintainsTable()
        if cat.tables.contains_key(name) {
            return Err(unsupported(&format!("\"{}\" is not a materialized view", names::bare(name))));
        }
        if cat.relation_exists(name) || crate::syscat::lookup(name).is_some() {
            return pg_err!(code::WRONG_OBJECT_TYPE, "\"{}\" is not a table or materialized view", names::bare(name));
        }
        return Err(cat.missing(name));
    };
    if concurrently && !m.populated {
        return Err(unsupported("CONCURRENTLY cannot be used when the materialized view is not populated"));
    }
    if concurrently && !with_data {
        return pg_err!(code::SYNTAX_ERROR, "REFRESH options CONCURRENTLY and WITH NO DATA cannot be used together");
    }
    if concurrently && !t.indexes.iter().any(usable) {
        return Err(PgError::new(code::OBJECT_NOT_IN_PREREQUISITE_STATE, format!("cannot refresh materialized view \"{}\" concurrently", names::full(name)))
            .with_hint("Create a unique index with no WHERE clause on one or more columns of the materialized view."));
    }
    crate::trigger::check_not_in_use(t.oid, name, "REFRESH MATERIALIZED VIEW", ri, cat)?;
    let owner = cat.sec.owner(crate::acl::CLASS_REL, t.oid);
    if concurrently {
        merge(db, txn, info, t, &m.view.query, owner, ri)?;
    } else {
        refill(db, txn, info, name, owner, with_data, ri)?;
    }
    Ok(ExecResult::command("REFRESH MATERIALIZED VIEW"))
}

/// is_usable_unique_index()
fn usable(i: &Index) -> bool {
    i.unique && i.valid && !i.columns.contains(&EXPR) && i.more.as_ref().is_none_or(|m| m.exprs.is_empty() && m.pred.is_none() && m.method == 0)
}

/// The query runs as the owner of the materialized view, whoever refreshes
/// it, and does not look into others' schemas (SetUserIdAndSecContext(),
/// RestrictSearchPath())
fn as_owner(cat: &Catalog, info: &SessionInfo, owner: u32) -> SessionInfo {
    let mut settings = (*info.settings).clone();
    settings.insert("search_path".into(), "pg_catalog, pg_temp".into());
    SessionInfo { me: info.me.maintains_for(owner), user: cat.sec.role_name(owner), settings: Arc::new(settings), ..info.clone() }
}

fn check_query(cat: &Catalog, info: &SessionInfo, q: &SelectStmt) -> PgResult<()> {
    let mut b = Binder::new(cat, info, &[]);
    b.bind_select(q)?;
    b.check_rights()
}

/// refresh_by_heap_swap(): other rows take the place of all there are. The
/// number of them
fn refill(db: &Database, txn: &Txn, info: &SessionInfo, name: &str, owner: u32, with_data: bool, ri: &mut crate::ri::RiState) -> PgResult<u64> {
    let storage = &db.storage;
    let mut cat = (*db.catalog(txn, info)?).clone();
    let own = as_owner(&cat, info, owner);
    let _path = names::keep();
    names::enter(&cat, &own);
    let t = cat.tables.get(name).ok_or_else(|| cat.missing(name))?.clone();
    let m = t.matview.clone().expect("a materialized view");
    storage.mark_ddl(txn, t.oid)?;
    if m.populated {
        crate::engine::delete_all(storage, txn, (&cat, &own), &t)?;
        crate::statistics::truncated(storage, txn, t.oid)?;
        crate::stats::count(t.oid, |c| c.truncated = true);
    }
    let mut n = 0;
    if with_data {
        check_query(&cat, &own, &m.view.query)?;
        // the indexes are built once all rows are there
        if let Some(t) = cat.tables.get_mut(name) {
            t.indexes.clear();
        }
        let mut query = m.view.query.clone();
        let with = query.with.take();
        let ins = InsertStmt { table: t.name.clone(), with, table_loc: Loc::NONE, alias: None, on_conflict: None, columns: vec![], column_locs: vec![], indirection: vec![], source: InsertSource::Select(Box::new(query)), returning: Default::default(), overriding: None, fills: true };
        let filling = Filling::new(t.oid);
        let r = crate::engine::run_checked(storage, txn, &cat, &own, &Statement::Insert(ins), ri)?;
        drop(filling);
        // (functions of the query may have changed something)
        storage.next_statement(txn);
        n = r.tag.rsplit(' ').next().and_then(|n| n.parse().ok()).unwrap_or(0);
    }
    if !t.indexes.is_empty() && with_data {
        let rows = storage.scan(txn, t.oid)?;
        for i in &t.indexes {
            crate::engine::fill_index(storage, txn, (&cat, &own), &t, i, &rows)?;
        }
    }
    // SetMatViewPopulatedState()
    if m.populated != with_data {
        let mut new = t.clone();
        new.matview = Some(Arc::new(MatView { populated: with_data, ..(*m).clone() }));
        crate::schema::rewrite_table(storage, txn, &t, &new)?;
    }
    Ok(n)
}

/// What is the same in two rows is the same in every byte
/// (record_image_eq())
fn image(row: &Row) -> Vec<u8> {
    let mut v = Vec::new();
    crate::storage::codec::encode_row(&mut v, row);
    v
}

/// refresh_by_match_merge(): only the rows that differ are deleted and
/// inserted, while others read
fn merge(db: &Database, txn: &Txn, info: &SessionInfo, t: &Table, query: &SelectStmt, owner: u32, ri: &mut crate::ri::RiState) -> PgResult<()> {
    let storage: &Storage = &db.storage;
    let cat = db.catalog(txn, info)?;
    let own = as_owner(&cat, info, owner);
    let _path = names::keep();
    names::enter(&cat, &own);
    check_query(&cat, &own, query)?;
    let rows = crate::engine::run_checked(storage, txn, &cat, &own, &Statement::Select(Box::new(query.clone())), ri)?.rows;
    // the query may have called what changes the table
    storage.next_statement(txn);
    let cat = db.catalog(txn, info)?;
    names::enter(&cat, &own);
    let t = cat.table_by_oid(t.oid).ok_or_else(|| cat.missing(&t.name))?;
    let mut new: HashMap<Vec<u8>, usize> = HashMap::with_capacity(rows.len());
    for r in &rows {
        let n = new.entry(image(r)).or_default();
        *n += 1;
        if *n > 1 && !r.iter().any(|d| d.is_null()) {
            return Err(PgError::new("21000", format!("new data for materialized view \"{}\" contains duplicate rows without any null columns", names::bare(&t.name))).with_detail(format!("Row: {}", crate::types::record_out(r))));
        }
    }
    if !t.indexes.iter().any(usable) {
        return pg_err!(code::FEATURE_NOT_SUPPORTED, "could not find suitable unique index on materialized view \"{}\"", names::bare(&t.name));
    }
    let _filling = Filling::new(t.oid);
    let by = (&*cat, &own);
    for (key, row) in storage.scan(txn, t.oid)? {
        match new.get_mut(&image(&row)) {
            Some(n) if *n > 0 => *n -= 1,
            _ => crate::engine::delete_one(storage, txn, by, t, &key, &row)?,
        }
    }
    // (of rows that are the same, the last ones are new)
    let mut left = Vec::new();
    for r in rows.into_iter().rev() {
        if let Some(n) = new.get_mut(&image(&r)).filter(|n| **n > 0) {
            *n -= 1;
            left.push(r);
        }
    }
    left.reverse();
    crate::engine::write_insert(storage, txn, by, t, &left)
}

/// RangeVarCallbackForAlterRelation() and ATSimplePermissions(), as far as
/// materialized views go
pub fn check_alter(cat: &Catalog, a: &AlterTableStmt) -> PgResult<()> {
    let bare = names::bare(&a.table);
    let wrong = |m: String| PgError::new(code::WRONG_OBJECT_TYPE, m);
    if !cat.relation_exists(&a.table) {
        return Ok(());
    }
    if a.view && !cat.views.contains_key(&a.table) {
        return Err(wrong(format!("\"{bare}\" is not a view")));
    }
    let own = cat.is_matview(&a.table);
    if a.matview && !own {
        return Err(wrong(format!("\"{bare}\" is not a materialized view")));
    }
    // (or it is what another table is to have as its partition)
    let other = a.actions.iter().find_map(|x| match x {
        AlterAction::AttachPartition { table, .. } if !own && cat.is_matview(table) => Some(("ATTACH PARTITION".to_string(), names::bare(table))),
        AlterAction::Inherit { parent, on: true, .. } if !own && cat.is_matview(parent) => Some(("INHERIT".to_string(), names::bare(parent))),
        _ => None,
    });
    let refused = if own { a.actions.iter().find_map(|x| Some((refused(x)?, bare))) } else { other };
    match refused {
        Some((what, name)) => Err(wrong(format!("ALTER action {what} cannot be performed on relation \"{name}\"")).with_detail("This operation is not supported for materialized views.")),
        None => Ok(()),
    }
}

/// alter_table_type_to_string() of an action that is not for materialized
/// views
fn refused(a: &AlterAction) -> Option<String> {
    use AlterAction as A;
    Some(
        match a {
            A::RenameColumn { .. } | A::RenameTable { .. } | A::RenameConstraint { .. } | A::SetSchema { .. } | A::OwnerTo { .. } | A::SetRelOptions { .. } | A::ReplicaIdentity { .. } | A::SetLogged(_) | A::SetStatistics { .. } | A::SetColumnOptions { .. } | A::SetTablespace(_) | A::SetViewOptions { .. } | A::SetStorage { .. } | A::SetCompression { .. } => return None,
            A::ForeignOptions { column: None, .. } => "OPTIONS",
            A::ForeignOptions { .. } => "ALTER COLUMN ... OPTIONS",
            A::AddColumn { .. } => "ADD COLUMN",
            A::AddConstraint(_) => "ADD CONSTRAINT",
            A::Cluster { index: Some(_), .. } => return None,
            A::Cluster { .. } => return None,
            A::OfType(_) => "OF",
            A::Typed(_) => "NOT OF",
            A::DropColumn { .. } => "DROP COLUMN",
            A::DropConstraint { .. } => "DROP CONSTRAINT",
            A::ValidateConstraint { .. } => "VALIDATE CONSTRAINT",
            A::AlterConstraint { .. } => "ALTER CONSTRAINT",
            A::AlterType { .. } => "ALTER COLUMN ... SET DATA TYPE",
            A::SetDefault { .. } => "ALTER COLUMN ... SET DEFAULT",
            A::SetNotNull { not_null, .. } => if *not_null { "ALTER COLUMN ... SET NOT NULL" } else { "ALTER COLUMN ... DROP NOT NULL" },
            A::SetExpression { .. } => "ALTER COLUMN ... SET EXPRESSION",
            A::DropExpression { .. } => "ALTER COLUMN ... DROP EXPRESSION",
            A::AddIdentity { .. } => "ALTER COLUMN ... ADD IDENTITY",
            A::SetIdentity { .. } => "ALTER COLUMN ... SET",
            A::DropIdentity { .. } => "ALTER COLUMN ... DROP IDENTITY",
            A::EnableRule { state, .. } => match state {
                'D' => "DISABLE RULE",
                'R' => "ENABLE REPLICA RULE",
                'A' => "ENABLE ALWAYS RULE",
                _ => "ENABLE RULE",
            },
            A::EnableTrigger { which, state } => {
                let state = match state {
                    'D' => "DISABLE",
                    'R' => "ENABLE REPLICA",
                    'A' => "ENABLE ALWAYS",
                    _ => "ENABLE",
                };
                let which = match which {
                    TriggerSet::All => " ALL",
                    TriggerSet::User => " USER",
                    TriggerSet::Named(_) => "",
                };
                return Some(format!("{state} TRIGGER{which}"));
            }
            A::RowSecurity { what, .. } => return Some(format!("{what} ROW SECURITY")),
            A::Inherit { on, .. } => if *on { "INHERIT" } else { "NO INHERIT" },
            A::AttachPartition { .. } => "ATTACH PARTITION",
            A::DetachPartition { finalize, .. } => if *finalize { "DETACH PARTITION ... FINALIZE" } else { "DETACH PARTITION" },
        }
        .to_string(),
    )
}
