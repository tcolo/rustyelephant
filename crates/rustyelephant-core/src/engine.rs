//! Sessions, transactions, utility commands and DML.
//! Roughly tcop/postgres.c + tcop/utility.c + executor/nodeModifyTable.c +
//! access/transam/xact.c, running on the OrioleDB-style storage engine.
//!
//! Transactions are repeatable read: one snapshot per transaction. A write
//! that hits a row locked by a running transaction rolls the statement back
//! to its start, waits for that transaction, and retries; if the other
//! transaction committed a change we cannot see, the statement fails with
//! a serialization error (40001). Single statements outside a transaction
//! block retry with a fresh snapshot instead, which gives them read
//! committed behavior.

use crate::analyze::{Binder, SessionInfo};
use crate::ast::*;
use crate::catalog::{Catalog, Column, Index, Row, Table, UniqueConstraint};
use crate::error::{PgError, PgResult, code};
use crate::exec::{ExecCtx, NoRows, RowSource, eval, exec_query};
use crate::pg_err;
use crate::plan::{BExpr, OutputColumn, Plan};
use crate::optimizer::{self, Settings};
use crate::storage::{self, CATALOG_TREE, CTID_SEQ, KeyRange, Options, Storage, Txn, WAIT_SQLSTATE, Write, WriteMode};
use crate::types::{DataType, Datum, compare_datums};
use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::Path;
use std::sync::{Arc, Mutex};

/// The database: storage engine plus a cache of parsed table definitions.
pub struct Database {
    pub storage: Storage,
    pub name: String,
    /// default TimeZone for new sessions
    pub default_timezone: Mutex<String>,
    /// oid -> (definition SQL, parsed table)
    table_cache: Mutex<HashMap<u32, (String, Table)>>,
}

impl Database {
    /// In-memory database (nothing is written to disk).
    pub fn new(name: &str) -> Arc<Database> {
        Self::open(name, None, Options::default()).expect("in-memory storage")
    }

    /// Open or initialize a data directory.
    pub fn open(name: &str, dir: Option<&Path>, opts: Options) -> PgResult<Arc<Database>> {
        let storage = Storage::open(dir, opts)?;
        Ok(Arc::new(Database { storage, name: name.to_string(), default_timezone: Mutex::new("UTC".into()), table_cache: Mutex::new(HashMap::new()) }))
    }

    /// The catalog as visible to `txn` (read from the catalog tree).
    /// Rows: [name, oid, definition SQL, kind]; kind is "table", "index" or
    /// "constraint" (an index backing a UNIQUE constraint). Catalogs written
    /// before indexes existed have no kind column: those rows are tables.
    fn catalog(&self, txn: &Txn, info: &SessionInfo) -> PgResult<Catalog> {
        let rows = self.storage.scan(txn, CATALOG_TREE)?;
        let mut cat = Catalog::new();
        let mut cache = self.table_cache.lock().unwrap_or_else(|e| e.into_inner());
        let mut index_rows = Vec::new();
        for (_, r) in rows {
            let (Some(Datum::Text(name)), Some(Datum::Int8(oid)), Some(Datum::Text(sql))) = (r.first(), r.get(1), r.get(2)) else {
                return pg_err!("XX001", "corrupt catalog row");
            };
            let kind = match r.get(3) {
                Some(Datum::Text(k)) => k.clone(),
                _ => "table".to_string(),
            };
            let oid = *oid as u32;
            if kind != "table" {
                index_rows.push((name.clone(), oid, sql.clone(), kind));
                continue;
            }
            let table = match cache.get(&oid) {
                Some((s, t)) if s == sql => t.clone(),
                _ => {
                    let Some(Statement::CreateTable(c)) = crate::parser::parse(sql)?.into_iter().next() else {
                        return pg_err!("XX001", "corrupt catalog definition for \"{name}\"");
                    };
                    let t = build_table(&c, oid, info, false)?;
                    cache.insert(oid, (sql.clone(), t.clone()));
                    t
                }
            };
            cat.tables.insert(name.clone(), table);
        }
        for (name, oid, sql, kind) in index_rows {
            let Some(Statement::CreateIndex(ci)) = crate::parser::parse(&sql)?.into_iter().next() else {
                return pg_err!("XX001", "corrupt catalog definition for index \"{name}\"");
            };
            let Some(t) = cat.tables.get_mut(&ci.table) else { continue };
            let columns = ci
                .columns
                .iter()
                .map(|c| t.column_index(c).ok_or_else(|| PgError::new("XX001", format!("index \"{name}\" refers to a missing column"))))
                .collect::<PgResult<Vec<_>>>()?;
            t.indexes.push(Index { name, oid, columns, unique: ci.unique, constraint: kind == "constraint" });
        }
        Ok(cat)
    }
}

/// Quote an identifier for SQL stored in the catalog.
fn quote_ident(s: &str) -> String {
    format!("\"{}\"", s.replace('"', "\"\""))
}

impl Catalog {
    fn relation_exists(&self, name: &str) -> bool {
        self.tables.contains_key(name) || self.tables.values().any(|t| t.indexes.iter().any(|i| i.name == name))
    }
}

/// Write a catalog row for a new relation.
fn catalog_insert(storage: &Storage, txn: &mut Txn, name: &str, oid: u32, sql: &str, kind: &str) -> PgResult<()> {
    let row = vec![Datum::Text(name.into()), Datum::Int8(oid as i64), Datum::Text(sql.into()), Datum::Text(kind.into())];
    match storage.write(txn, CATALOG_TREE, vec![Datum::Text(name.into())], WriteMode::Insert, Some(row))? {
        Write::Done => Ok(()),
        _ => pg_err!(code::DUPLICATE_TABLE, "relation \"{name}\" already exists"),
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct ExecResult {
    /// RowDescription; None for commands that return no rows
    pub columns: Option<Vec<OutputColumn>>,
    pub rows: Vec<Row>,
    /// CommandComplete tag, e.g. "SELECT 3", "INSERT 0 1"
    pub tag: String,
    /// (severity, message): NOTICE / WARNING
    pub notices: Vec<(&'static str, String)>,
    pub txn_event: Option<TxnEvent>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum TxnEvent {
    Begin,
    End,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum TxnStatus {
    Idle,
    InBlock,
    Failed,
}

impl ExecResult {
    fn command(tag: impl Into<String>) -> Self {
        ExecResult { columns: None, rows: vec![], tag: tag.into(), notices: vec![], txn_event: None }
    }
    fn with_notice(mut self, n: impl Into<String>) -> Self {
        self.notices.push(("NOTICE", n.into()));
        self
    }
    fn with_warning(mut self, n: impl Into<String>) -> Self {
        self.notices.push(("WARNING", n.into()));
        self
    }
}

struct TxnState {
    txn: Txn,
    /// SAVEPOINT stack: name and the storage mark it rolls back to
    savepoints: Vec<(String, crate::storage::Mark)>,
    failed: bool,
    implicit: bool,
    /// transaction_timestamp()
    start: i64,
}

impl TxnState {
    fn new(txn: Txn, implicit: bool) -> Self {
        TxnState { txn, savepoints: Vec::new(), failed: false, implicit, start: crate::datetime::now_usecs() }
    }
}

pub struct Session {
    db: Arc<Database>,
    txn: Option<TxnState>,
    pub info: SessionInfo,
    settings: BTreeMap<String, String>,
    /// session_timezone
    tz: crate::datetime::Tz,
}

impl Drop for Session {
    fn drop(&mut self) {
        // a connection that goes away aborts its transaction
        if let Some(t) = self.txn.take() {
            let _ = self.db.storage.abort(t.txn);
        }
    }
}

fn default_settings() -> BTreeMap<String, String> {
    let mut m = BTreeMap::new();
    for (k, v) in [
        ("server_version", "19.0"),
        ("server_version_num", "190000"),
        ("server_encoding", "UTF8"),
        ("client_encoding", "UTF8"),
        ("datestyle", "ISO, MDY"),
        ("timezone", "UTC"),
        ("intervalstyle", "postgres"),
        ("standard_conforming_strings", "on"),
        ("integer_datetimes", "on"),
        ("search_path", "\"$user\", public"),
        ("transaction_isolation", "repeatable read"),
        ("default_transaction_isolation", "repeatable read"),
        ("application_name", ""),
        ("extra_float_digits", "1"),
        ("max_identifier_length", "63"),
        ("is_superuser", "on"),
        ("default_table_access_method", "orioledb"),
        ("enable_indexscan", "on"),
    ] {
        m.insert(k.to_string(), v.to_string());
    }
    m
}

/// Rows for the executor: scans go to storage under the transaction's snapshot.
struct TxnRows<'a> {
    storage: &'a Storage,
    txn: &'a Txn,
    catalog: &'a Catalog,
}

impl RowSource for TxnRows<'_> {
    fn scan(&self, table: &str) -> PgResult<Vec<Row>> {
        let t = self
            .catalog
            .tables
            .get(table)
            .ok_or_else(|| PgError::new(code::UNDEFINED_TABLE, format!("relation \"{table}\" does not exist")))?;
        Ok(self.storage.scan(self.txn, t.oid)?.into_iter().map(|(_, r)| r).collect())
    }

    fn index_scan(&self, table: &str, index: &str, range: &KeyRange) -> PgResult<Vec<Row>> {
        let t = lookup(self.catalog, table)?;
        Ok(rows_by_index(self.storage, self.txn, t, index, range)?.into_iter().map(|(_, r)| r).collect())
    }
}

/// Rows (with primary keys) found through an index: the primary key tree
/// directly, or a secondary tree whose entries end with the primary key.
fn rows_by_index(storage: &Storage, txn: &Txn, t: &Table, index: &str, range: &KeyRange) -> PgResult<Vec<(Vec<Datum>, Row)>> {
    let Some(idx) = t.indexes.iter().find(|i| i.name == index) else {
        return storage.scan_range(txn, t.oid, range);
    };
    let mut out = Vec::new();
    for (entry, _) in storage.scan_range(txn, idx.oid, range)? {
        let pk = entry[idx.columns.len()..].to_vec();
        if let Some(row) = storage.get(txn, t.oid, &pk)? {
            out.push((pk, row));
        }
    }
    Ok(out)
}

impl Session {
    fn planner_settings(&self) -> Settings {
        let on = |k: &str| !matches!(self.settings.get(k).map(|v| v.to_lowercase()).as_deref(), Some("off" | "false" | "0" | "no"));
        Settings { index_scans: on("enable_indexscan") }
    }

    pub fn new(db: Arc<Database>, user: &str) -> Session {
        let zone = db.default_timezone.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let tz = crate::datetime::zone_from_setting(&zone).unwrap_or_else(|_| crate::datetime::Tz::utc());
        let mut settings = default_settings();
        settings.insert("timezone".into(), tz.name().to_string());
        let info = SessionInfo { user: user.to_string(), database: db.name.clone(), settings: Arc::new(settings.clone()), prng: Default::default() };
        Session { db, txn: None, info, settings, tz }
    }

    /// Date/time context for this session (time zone, transaction start).
    pub fn datetime_ctx(&self) -> crate::datetime::Ctx {
        let now = crate::datetime::now_usecs();
        crate::datetime::Ctx { tz: self.tz.clone(), txn_start: self.txn.as_ref().map(|t| t.start).unwrap_or(now), stmt_start: now }
    }

    /// The value RESET and SET ... TO DEFAULT restore (the server default)
    fn default_setting(&self, name: &str) -> String {
        if name == "timezone" {
            return self.db.default_timezone.lock().unwrap_or_else(|e| e.into_inner()).clone();
        }
        default_settings().get(name).cloned().unwrap_or_default()
    }

    /// Apply a startup parameter sent by the client (e.g. TimeZone).
    pub fn set_startup_param(&mut self, name: &str, value: &str) {
        let _ = self.execute_stmt(&Statement::Set { name: name.to_string(), value: value.to_string() }, &[], &[]);
    }

    pub fn transaction_status(&self) -> TxnStatus {
        match &self.txn {
            Some(t) if !t.implicit => {
                if t.failed { TxnStatus::Failed } else { TxnStatus::InBlock }
            }
            _ => TxnStatus::Idle,
        }
    }

    /// Simple Query protocol: run every statement of a query string.
    /// Multiple statements run in an implicit transaction block, like
    /// PostgreSQL; execution stops at the first error.
    pub fn execute_sql(&mut self, sql: &str) -> Vec<PgResult<ExecResult>> {
        crate::scan::take_notices();
        let stmts = match crate::parser::parse(sql) {
            Ok(s) => s,
            Err(e) => {
                self.mark_failed();
                return vec![Err(e)];
            }
        };
        // notices from the scanner (identifier truncation) come first
        let mut scan_notices: Vec<(&'static str, String)> = crate::scan::take_notices().into_iter().map(|n| ("NOTICE", n)).collect();
        let implicit = stmts.len() > 1 && self.txn.is_none();
        if implicit {
            self.txn = Some(TxnState::new(self.db.storage.begin(), true));
        }
        let mut out = Vec::new();
        for s in &stmts {
            let mut r = self.execute_stmt(s, &[], &[]);
            if let Ok(res) = &mut r
                && !scan_notices.is_empty()
            {
                scan_notices.append(&mut res.notices);
                res.notices = std::mem::take(&mut scan_notices);
            }
            let failed = r.is_err();
            out.push(r);
            if failed {
                break;
            }
        }
        if implicit && self.txn.as_ref().is_some_and(|t| t.implicit) {
            let t = self.txn.take().unwrap();
            if t.failed {
                let _ = self.db.storage.abort(t.txn);
            } else if let Err(e) = self.db.storage.commit(t.txn) {
                out.push(Err(e));
            }
        }
        out
    }

    fn mark_failed(&mut self) {
        if let Some(t) = &mut self.txn {
            t.failed = true;
        }
    }

    /// Parse a single statement for the extended protocol.
    pub fn parse_one(sql: &str) -> PgResult<Option<Statement>> {
        let mut v = crate::parser::parse(sql)?;
        match v.len() {
            0 => Ok(None),
            1 => Ok(Some(v.remove(0))),
            _ => pg_err!(code::SYNTAX_ERROR, "cannot insert multiple commands into a prepared statement"),
        }
    }

    /// Run `f` with the session's transaction, or a short read-only one.
    fn with_read_txn<T>(&mut self, f: impl FnOnce(&Database, &Txn, &SessionInfo) -> PgResult<T>) -> PgResult<T> {
        let info = self.info.clone();
        match &self.txn {
            Some(t) => f(&self.db, &t.txn, &info),
            None => {
                let txn = self.db.storage.begin();
                let r = f(&self.db, &txn, &info);
                self.db.storage.commit(txn)?;
                r
            }
        }
    }

    /// Describe a statement: parameter types and result columns.
    pub fn describe(&mut self, stmt: &Statement, hints: &[Option<DataType>]) -> PgResult<(Vec<DataType>, Option<Vec<OutputColumn>>)> {
        crate::datetime::set_ctx(self.datetime_ctx());
        let stmt = stmt.clone();
        let hints = hints.to_vec();
        self.with_read_txn(move |db, txn, info| {
            let cat = db.catalog(txn, info)?;
            let mut b = Binder::new(&cat, info, &hints);
            let cols = match &stmt {
                Statement::Select(s) => Some(b.bind_select(s)?.columns),
                Statement::Insert(i) => describe_dml(&mut b, &i.table, None, &i.returning, |b| {
                    if let InsertSource::Values(rows) = &i.source {
                        let t = b.lookup_table(&i.table)?;
                        b.push_empty_scope("VALUES");
                        let targets = insert_targets(t, &i.columns)?;
                        for row in rows {
                            for (e, &ci) in row.iter().zip(&targets) {
                                if !matches!(e, Expr::Default) {
                                    let (x, ty) = b.bind_scalar(e)?;
                                    b.coerce_assign(x, &ty, &t.columns[ci].name, &t.columns[ci].ty).map_err(|er| crate::analyze::assign_errpos(er, e))?;
                                }
                            }
                        }
                        b.pop_scope();
                    } else if let InsertSource::Select(s) = &i.source {
                        b.bind_select(s)?;
                    }
                    Ok(())
                })?,
                Statement::Update(u) => describe_dml(&mut b, &u.table, u.alias.as_deref(), &u.returning, |b| {
                    let t = b.lookup_table(&u.table)?;
                    for (c, e) in &u.assignments {
                        if matches!(e, Expr::Default) {
                            continue;
                        }
                        let ci = t.column_index(c).ok_or_else(|| no_column(c, &t.name))?;
                        let (x, ty) = b.bind_scalar(e)?;
                        b.coerce_assign(x, &ty, c, &t.columns[ci].ty).map_err(|er| crate::analyze::assign_errpos(er, e))?;
                    }
                    if let Some(w) = &u.where_clause {
                        b.bind_bool(w, "WHERE")?;
                    }
                    Ok(())
                })?,
                Statement::Delete(d) => describe_dml(&mut b, &d.table, d.alias.as_deref(), &d.returning, |b| {
                    if let Some(w) = &d.where_clause {
                        b.bind_bool(w, "WHERE")?;
                    }
                    Ok(())
                })?,
                Statement::Show { name } => Some(vec![OutputColumn { name: name.clone(), ty: DataType::Text, table_oid: None, attnum: None }]),
                _ => None,
            };
            Ok((b.param_types(), cols))
        })
    }

    /// Execute one parsed statement with bound parameter values.
    pub fn execute_stmt(&mut self, stmt: &Statement, params: &[Datum], param_types: &[Option<DataType>]) -> PgResult<ExecResult> {
        crate::datetime::set_ctx(self.datetime_ctx());
        let db = self.db.clone();
        let storage = &db.storage;
        // Transaction control works in any state.
        match stmt {
            Statement::Begin => {
                if let Some(t) = &mut self.txn {
                    if t.implicit {
                        t.implicit = false;
                        let mut r = ExecResult::command("BEGIN");
                        r.txn_event = Some(TxnEvent::Begin);
                        return Ok(r);
                    }
                    return Ok(ExecResult::command("BEGIN").with_warning("there is already a transaction in progress"));
                }
                self.txn = Some(TxnState::new(storage.begin(), false));
                let mut r = ExecResult::command("BEGIN");
                r.txn_event = Some(TxnEvent::Begin);
                return Ok(r);
            }
            Statement::Commit { chain } | Statement::Rollback { chain } => {
                let commit = matches!(stmt, Statement::Commit { .. });
                let word = if commit { "COMMIT" } else { "ROLLBACK" };
                // AND CHAIN needs an explicit transaction block
                if *chain && self.txn.as_ref().is_none_or(|t| t.implicit) {
                    return pg_err!(code::NO_ACTIVE_SQL_TRANSACTION, "{word} AND CHAIN can only be used in transaction blocks");
                }
                let Some(t) = self.txn.take() else {
                    return Ok(ExecResult::command(word).with_warning("there is no transaction in progress"));
                };
                let mut r = if t.failed || !commit {
                    storage.abort(t.txn)?;
                    ExecResult::command("ROLLBACK")
                } else {
                    storage.commit(t.txn)?;
                    ExecResult::command("COMMIT")
                };
                if *chain {
                    // a new transaction starts at once, still in a block
                    self.txn = Some(TxnState::new(storage.begin(), false));
                    return Ok(r);
                }
                r.txn_event = Some(TxnEvent::End);
                return Ok(r);
            }
            Statement::Savepoint { name } => {
                let Some(t) = self.txn.as_mut().filter(|t| !t.implicit) else {
                    return pg_err!(code::NO_ACTIVE_SQL_TRANSACTION, "SAVEPOINT can only be used in transaction blocks");
                };
                if t.failed {
                    return pg_err!(code::IN_FAILED_SQL_TRANSACTION, "current transaction is aborted, commands ignored until end of transaction block");
                }
                let m = storage.mark(&t.txn);
                t.savepoints.push((name.clone(), m));
                return Ok(ExecResult::command("SAVEPOINT"));
            }
            Statement::Release { name } => {
                let Some(t) = self.txn.as_mut().filter(|t| !t.implicit) else {
                    return pg_err!(code::NO_ACTIVE_SQL_TRANSACTION, "RELEASE SAVEPOINT can only be used in transaction blocks");
                };
                if t.failed {
                    return pg_err!(code::IN_FAILED_SQL_TRANSACTION, "current transaction is aborted, commands ignored until end of transaction block");
                }
                let Some(i) = t.savepoints.iter().rposition(|(n, _)| n == name) else {
                    t.failed = true;
                    return pg_err!(code::INVALID_SAVEPOINT_SPECIFICATION, "savepoint \"{name}\" does not exist");
                };
                // releasing a savepoint also releases every one defined after it
                t.savepoints.truncate(i);
                return Ok(ExecResult::command("RELEASE"));
            }
            Statement::RollbackTo { name } => {
                let Some(t) = self.txn.as_mut().filter(|t| !t.implicit) else {
                    return pg_err!(code::NO_ACTIVE_SQL_TRANSACTION, "ROLLBACK TO SAVEPOINT can only be used in transaction blocks");
                };
                let Some(i) = t.savepoints.iter().rposition(|(n, _)| n == name) else {
                    t.failed = true;
                    return pg_err!(code::INVALID_SAVEPOINT_SPECIFICATION, "savepoint \"{name}\" does not exist");
                };
                let m = t.savepoints[i].1;
                // the savepoint itself stays; later ones are gone
                t.savepoints.truncate(i + 1);
                storage.rollback_to(&mut t.txn, m)?;
                t.failed = false;
                return Ok(ExecResult::command("ROLLBACK"));
            }
            Statement::Utility { tag } => {
                if tag == "DISCARD ALL" && self.txn.as_ref().is_some_and(|t| !t.implicit) {
                    return pg_err!(code::ACTIVE_SQL_TRANSACTION, "DISCARD ALL cannot run inside a transaction block");
                }
                return Ok(ExecResult::command(tag.clone()));
            }
            Statement::Checkpoint => {
                if self.txn.as_ref().is_some_and(|t| t.failed) {
                    return pg_err!(code::IN_FAILED_SQL_TRANSACTION, "current transaction is aborted, commands ignored until end of transaction block");
                }
                storage.checkpoint()?;
                return Ok(ExecResult::command("CHECKPOINT"));
            }
            _ => {}
        }
        if self.txn.as_ref().is_some_and(|t| t.failed) {
            return pg_err!(code::IN_FAILED_SQL_TRANSACTION, "current transaction is aborted, commands ignored until end of transaction block");
        }

        let autocommit = self.txn.is_none();
        let mut state = match self.txn.take() {
            Some(t) => t,
            None => TxnState::new(storage.begin(), false),
        };
        crate::datetime::set_ctx(crate::datetime::Ctx { tz: self.tz.clone(), txn_start: state.start, stmt_start: crate::datetime::now_usecs() });
        let mut attempts = 0;
        loop {
            let result = loop {
                let mark = storage.mark(&state.txn);
                let r = self.execute_inner(stmt, &mut state.txn, params, param_types);
                match r {
                    Err(e) if e.sqlstate == WAIT_SQLSTATE => {
                        storage.rollback_to(&mut state.txn, mark)?;
                        if let Err(e) = storage.wait(&mut state.txn) {
                            break Err(e);
                        }
                    }
                    Err(e) if autocommit && e.sqlstate == code::SERIALIZATION_FAILURE && attempts < 100 => {
                        // single statement: retry with a new snapshot (read committed behavior)
                        attempts += 1;
                        storage.abort(std::mem::replace(&mut state.txn, storage.begin()))?;
                    }
                    Err(e) => {
                        storage.rollback_to(&mut state.txn, mark)?;
                        break Err(e);
                    }
                    Ok(v) => break Ok(v),
                }
            };
            if !autocommit {
                if result.is_err() {
                    state.failed = true;
                }
                self.txn = Some(state);
                return result;
            }
            match result {
                Ok(v) => match storage.commit(state.txn) {
                    Ok(()) => return Ok(v),
                    // commit-time conflict (e.g. a concurrent CREATE INDEX): run it again
                    Err(e) if e.sqlstate == code::SERIALIZATION_FAILURE && attempts < 100 => {
                        attempts += 1;
                        state = TxnState::new(storage.begin(), false);
                    }
                    Err(e) => return Err(e),
                },
                Err(e) => {
                    storage.abort(state.txn)?;
                    return Err(e);
                }
            }
        }
    }

    fn execute_inner(&mut self, stmt: &Statement, txn: &mut Txn, params: &[Datum], param_types: &[Option<DataType>]) -> PgResult<ExecResult> {
        let info = self.info.clone();
        let db = self.db.clone();
        let storage = &db.storage;
        let cat = db.catalog(txn, &info)?;
        let ps = self.planner_settings();
        match stmt {
            Statement::Explain(inner) => {
                let Statement::Select(s) = &**inner else {
                    return pg_err!(code::FEATURE_NOT_SUPPORTED, "EXPLAIN is only implemented for SELECT");
                };
                let mut b = Binder::new(&cat, &info, param_types);
                let q = optimizer::optimize_query(b.bind_select(s)?, &cat, &ps);
                let rows: Vec<Row> = optimizer::explain(&q.plan).into_iter().map(|l| vec![Datum::Text(l)]).collect();
                let n = rows.len();
                Ok(ExecResult {
                    columns: Some(vec![OutputColumn { name: "QUERY PLAN".into(), ty: DataType::Text, table_oid: None, attnum: None }]),
                    rows,
                    tag: format!("EXPLAIN {n}"),
                    notices: vec![],
                    txn_event: None,
                })
            }
            Statement::Select(s) => {
                let mut b = Binder::new(&cat, &info, param_types);
                let q = optimizer::optimize_query(b.bind_select(s)?, &cat, &ps);
                let src = TxnRows { storage, txn, catalog: &cat };
                let ctx = ExecCtx::new(&cat, &src, params, &info);
                let rows = exec_query(&q, &ctx, None)?;
                let tag = format!("SELECT {}", rows.len());
                Ok(ExecResult { columns: Some(q.columns), rows, tag, notices: vec![], txn_event: None })
            }
            Statement::Insert(i) => insert(storage, txn, &cat, &info, i, params, param_types),
            Statement::Update(u) => update(storage, txn, &cat, &info, u, params, param_types, &ps),
            Statement::Delete(d) => delete(storage, txn, &cat, &info, d, params, param_types, &ps),
            Statement::CreateTable(c) => create_table(storage, txn, &cat, &info, c),
            Statement::CreateTableAs { name, if_not_exists, columns, query, with_data, select_into } => {
                // ExecCreateTableAs(): the table takes the query's output
                // columns, then INSERT INTO name query fills it
                let tag = if *select_into { "SELECT" } else { "CREATE TABLE AS" };
                if cat.relation_exists(name) {
                    if *if_not_exists {
                        return Ok(ExecResult::command(tag).with_notice(format!("relation \"{name}\" already exists, skipping")));
                    }
                    return pg_err!(code::DUPLICATE_TABLE, "relation \"{name}\" already exists");
                }
                let mut b = Binder::new(&cat, &info, param_types);
                let q = b.bind_select(query)?;
                if columns.len() > q.columns.len() {
                    return pg_err!(code::SYNTAX_ERROR, "too many column names were specified");
                }
                let mut defs = Vec::new();
                for (i, c) in q.columns.iter().enumerate() {
                    let cname = columns.get(i).cloned().unwrap_or_else(|| c.name.clone());
                    if defs.iter().any(|(n, _): &(String, String)| *n == cname) {
                        return pg_err!(code::DUPLICATE_COLUMN, "column \"{cname}\" specified more than once");
                    }
                    let ty = match &c.ty {
                        DataType::Unknown => "text".to_string(),
                        DataType::Void => return pg_err!("42P16", "column \"{cname}\" has pseudo-type void"),
                        DataType::Char(0) => "bpchar".to_string(),
                        t => t.name(),
                    };
                    defs.push((cname, ty));
                }
                let cols: Vec<String> = defs.iter().map(|(n, t)| format!("{} {t}", quote_ident(n))).collect();
                let sql = format!("CREATE TABLE {} ({})", quote_ident(name), cols.join(", "));
                let Some(Statement::CreateTable(c)) = crate::parser::parse(&sql)?.into_iter().next() else {
                    return pg_err!(code::INTERNAL_ERROR, "could not build the table for CREATE TABLE AS");
                };
                create_table(storage, txn, &cat, &info, &c)?;
                if !*with_data {
                    return Ok(ExecResult::command("CREATE TABLE AS"));
                }
                let cat2 = db.catalog(txn, &info)?;
                let ins = InsertStmt { table: name.clone(), table_loc: crate::ast::Loc::NONE, columns: vec![], source: InsertSource::Select(query.clone()), returning: vec![] };
                let r = insert(storage, txn, &cat2, &info, &ins, params, param_types)?;
                let n = r.tag.rsplit(' ').next().unwrap_or("0").to_string();
                Ok(ExecResult::command(&format!("SELECT {n}")))
            }
            Statement::CreateIndex(ci) => create_index(storage, txn, &cat, ci),
            Statement::AlterTable(a) => alter_table(storage, txn, &cat, &info, a),
            Statement::AlterIndexRename { name, to, if_exists } => alter_index_rename(storage, txn, &cat, &info, name, to, *if_exists),
            Statement::DropIndex { names, if_exists } => {
                let mut notices = vec![];
                let mut found = Vec::new();
                for n in names {
                    let hit = cat.tables.values().find_map(|t| t.indexes.iter().find(|i| &i.name == n).map(|i| (t, i)));
                    match hit {
                        Some((t, i)) if i.constraint => {
                            return Err(PgError::new("2BP01", format!("cannot drop index {n} because constraint {n} on table {} requires it", t.name))
                                .with_hint(format!("You can drop constraint {n} on table {} instead.", t.name)));
                        }
                        Some(x) => found.push(x),
                        None if *if_exists => notices.push(("NOTICE", format!("index \"{n}\" does not exist, skipping"))),
                        None => return pg_err!(code::UNDEFINED_OBJECT, "index \"{n}\" does not exist"),
                    }
                }
                for (t, i) in found {
                    storage.write(txn, CATALOG_TREE, vec![Datum::Text(i.name.clone())], WriteMode::Delete, None)?;
                    storage.drop_tree(txn, i.oid);
                    storage.mark_ddl(txn, t.oid)?;
                }
                let mut r = ExecResult::command("DROP INDEX");
                r.notices = notices;
                Ok(r)
            }
            Statement::DropTable { names, if_exists } => {
                let mut notices = vec![];
                for n in names {
                    if !cat.tables.contains_key(n) {
                        if *if_exists {
                            notices.push(("NOTICE", format!("table \"{n}\" does not exist, skipping")));
                            continue;
                        }
                        return pg_err!(code::UNDEFINED_TABLE, "table \"{n}\" does not exist");
                    }
                }
                for n in names {
                    let Some(t) = cat.tables.get(n) else { continue };
                    if storage.write(txn, CATALOG_TREE, vec![Datum::Text(n.clone())], WriteMode::Delete, None)? == Write::Done {
                        storage.drop_tree(txn, t.oid);
                        for i in &t.indexes {
                            storage.write(txn, CATALOG_TREE, vec![Datum::Text(i.name.clone())], WriteMode::Delete, None)?;
                            storage.drop_tree(txn, i.oid);
                        }
                        storage.mark_ddl(txn, t.oid)?;
                    }
                }
                let mut r = ExecResult::command("DROP TABLE");
                r.notices = notices;
                Ok(r)
            }
            Statement::Truncate { names } => {
                for n in names {
                    if !cat.tables.contains_key(n) {
                        return pg_err!(code::UNDEFINED_TABLE, "relation \"{n}\" does not exist");
                    }
                }
                for n in names {
                    let t = &cat.tables[n];
                    for (key, row) in storage.scan(txn, t.oid)? {
                        storage.write(txn, t.oid, key.clone(), WriteMode::Delete, None)?;
                        remove_index_entries(storage, txn, t, &key, &row, None)?;
                    }
                }
                Ok(ExecResult::command("TRUNCATE TABLE"))
            }
            Statement::Reset { name } => {
                let names: Vec<String> = match name {
                    Some(n) => vec![n.to_lowercase()],
                    None => default_settings().keys().cloned().chain(["timezone".to_string()]).collect(),
                };
                for n in names {
                    if !self.settings.contains_key(&n) {
                        return pg_err!(code::UNDEFINED_OBJECT, "unrecognized configuration parameter \"{n}\"");
                    }
                    let v = self.default_setting(&n);
                    self.execute_stmt(&Statement::Set { name: n, value: v }, &[], &[])?;
                }
                Ok(ExecResult::command("RESET"))
            }
            Statement::Set { name, value } if value.eq_ignore_ascii_case("default") => {
                let v = self.default_setting(&name.to_lowercase());
                self.execute_stmt(&Statement::Set { name: name.clone(), value: v }, &[], &[])
            }
            Statement::Set { name, value } => {
                let name = name.to_lowercase();
                let value = match name.as_str() {
                    "transaction_isolation" | "default_transaction_isolation" => "repeatable read".to_string(),
                    "timezone" => {
                        let tz = crate::datetime::zone_from_setting(value)?;
                        let shown = tz.name().to_string();
                        self.tz = tz;
                        shown
                    }
                    "datestyle" => {
                        let v = value.to_lowercase();
                        if v.contains("sql") || v.contains("german") || v.contains("postgres") || v.contains("dmy") || v.contains("ymd") {
                            return pg_err!(code::FEATURE_NOT_SUPPORTED, "only DateStyle ISO, MDY is implemented yet");
                        }
                        "ISO, MDY".to_string()
                    }
                    "intervalstyle" if !value.eq_ignore_ascii_case("postgres") => {
                        return pg_err!(code::FEATURE_NOT_SUPPORTED, "only IntervalStyle postgres is implemented yet");
                    }
                    _ => value.clone(),
                };
                self.settings.insert(name, value);
                self.info.settings = Arc::new(self.settings.clone());
                Ok(ExecResult::command("SET"))
            }
            Statement::Show { name } => {
                let key = name.to_lowercase();
                let Some(v) = self.settings.get(&key) else {
                    return pg_err!(code::UNDEFINED_OBJECT, "unrecognized configuration parameter \"{name}\"");
                };
                // SHOW labels the column with the parameter's canonical name
                let label = match key.as_str() {
                    "timezone" => "TimeZone",
                    "datestyle" => "DateStyle",
                    "intervalstyle" => "IntervalStyle",
                    other => other,
                };
                Ok(ExecResult {
                    columns: Some(vec![OutputColumn { name: label.to_string(), ty: DataType::Text, table_oid: None, attnum: None }]),
                    rows: vec![vec![Datum::Text(v.clone())]],
                    tag: "SHOW".into(),
                    notices: vec![],
                    txn_event: None,
                })
            }
            Statement::Begin
            | Statement::Commit { .. }
            | Statement::Rollback { .. }
            | Statement::Savepoint { .. }
            | Statement::Release { .. }
            | Statement::RollbackTo { .. }
            | Statement::Checkpoint
            | Statement::Utility { .. } => unreachable!(),
        }
    }
}

fn no_column(c: &str, t: &str) -> PgError {
    PgError::new(code::UNDEFINED_COLUMN, format!("column \"{c}\" of relation \"{t}\" does not exist"))
}

fn describe_dml(
    b: &mut Binder,
    table: &str,
    alias: Option<&str>,
    returning: &[SelectItem],
    check: impl FnOnce(&mut Binder) -> PgResult<()>,
) -> PgResult<Option<Vec<OutputColumn>>> {
    let t = b.lookup_table(table)?;
    b.push_table_scope(t, alias);
    let r = check(b);
    b.set_expr_kind("RETURNING");
    let cols = if r.is_ok() && !returning.is_empty() { Some(b.bind_target_list(returning).map(|(_, c)| c)) } else { None };
    b.pop_scope();
    r?;
    match cols {
        Some(c) => Ok(Some(c?)),
        None => Ok(None),
    }
}

// ----------------------------------------------------------------------
// CREATE TABLE
// ----------------------------------------------------------------------

/// Build table metadata from its definition; `validate` checks defaults
/// and names (done once at CREATE time, not when reloading the catalog).
/// cookDefault(): no column references or subqueries, and the value must
/// coerce to the column type.
fn check_default(info: &SessionInfo, d: &Expr, col: &str, ty: &DataType) -> PgResult<()> {
    if crate::analyze::contains_sublink(d) {
        return pg_err!(code::FEATURE_NOT_SUPPORTED, "cannot use subquery in DEFAULT expression");
    }
    let tmp = Catalog::new();
    let mut b = Binder::new(&tmp, info, &[]);
    b.push_empty_scope("DEFAULT expressions");
    let (e, t) = b.bind_scalar(d).map_err(|e| {
        if e.sqlstate == code::UNDEFINED_COLUMN {
            PgError::new("0A000", "cannot use column reference in DEFAULT expression")
        } else {
            e
        }
    })?;
    // length and precision are checked when a row is inserted, not here
    let base = match ty {
        DataType::Varchar(_) => DataType::Varchar(None),
        DataType::Char(_) => DataType::Text,
        DataType::Numeric(_) => DataType::Numeric(None),
        DataType::Time(_) => DataType::Time(None),
        DataType::Timestamp(_) => DataType::Timestamp(None),
        DataType::TimestampTz(_) => DataType::TimestampTz(None),
        other => other.clone(),
    };
    b.coerce_assign(e, &t, col, &base)?;
    Ok(())
}

fn build_table(c: &CreateTableStmt, oid: u32, info: &SessionInfo, validate: bool) -> PgResult<Table> {
    if validate && c.name.len() > 63 {
        return pg_err!(code::SYNTAX_ERROR, "identifier too long");
    }
    let mut columns: Vec<Column> = Vec::new();
    for cd in &c.columns {
        if columns.iter().any(|x| x.name == cd.name) {
            return pg_err!(code::DUPLICATE_COLUMN, "column \"{}\" specified more than once", cd.name);
        }
        let ty = cd.type_name.resolve()?;
        if validate {
            if let Some(d) = &cd.default {
                check_default(info, d, &cd.name, &ty)?;
            }
        }
        columns.push(Column { name: cd.name.clone(), ty, not_null: cd.not_null, default: cd.default.clone(), serial: cd.serial, seq_name: cd.seq_name.clone(), not_null_name: cd.not_null_name.clone() });
    }
    let mut unique: Vec<UniqueConstraint> = Vec::new();
    let mut add = |cols: Vec<usize>, primary: bool, given: Option<&String>, columns: &mut Vec<Column>| -> PgResult<()> {
        if primary && unique.iter().any(|u| u.primary) {
            return pg_err!("42P16", "multiple primary keys for table \"{}\" are not allowed", c.name);
        }
        let name = match given {
            Some(n) => n.clone(),
            None if primary => format!("{}_pkey", c.name),
            None => {
                let names: Vec<&str> = cols.iter().map(|&i| columns[i].name.as_str()).collect();
                format!("{}_{}_key", c.name, names.join("_"))
            }
        };
        let name = if unique.iter().any(|u| u.name == name) {
            if given.is_some() {
                return pg_err!(code::DUPLICATE_TABLE, "relation \"{name}\" already exists");
            }
            // ChooseConstraintName(): t_a_key, t_a_key1, ...
            (1..).map(|n| format!("{name}{n}")).find(|n| !unique.iter().any(|u| &u.name == n)).unwrap()
        } else {
            name
        };
        if primary {
            for &i in &cols {
                columns[i].not_null = true;
            }
        }
        unique.push(UniqueConstraint { name, columns: cols, primary });
        Ok(())
    };
    for (i, cd) in c.columns.iter().enumerate() {
        if cd.primary_key {
            add(vec![i], true, cd.pk_name.as_ref(), &mut columns)?;
        }
        if cd.unique {
            add(vec![i], false, cd.unique_name.as_ref(), &mut columns)?;
        }
    }
    for tc in &c.constraints {
        if tc.not_null {
            let n = &tc.columns[0];
            let i = columns.iter().position(|x| &x.name == n).ok_or_else(|| PgError::new(code::UNDEFINED_COLUMN, format!("column \"{n}\" of relation \"{}\" does not exist", c.name)))?;
            columns[i].not_null = true;
            if tc.name.is_some() {
                columns[i].not_null_name = tc.name.clone();
            }
            continue;
        }
        let (names, primary) = (&tc.columns, tc.primary);
        let mut idx = Vec::new();
        for n in names {
            let i = columns
                .iter()
                .position(|x| &x.name == n)
                .ok_or_else(|| PgError::new(code::UNDEFINED_COLUMN, format!("column \"{n}\" named in key does not exist")))?;
            idx.push(i);
        }
        add(idx, primary, tc.name.as_ref(), &mut columns)?;
    }
    Ok(Table { name: c.name.clone(), oid, columns, unique, indexes: vec![] })
}

// ----------------------------------------------------------------------
// INSERT / UPDATE / DELETE (nodeModifyTable.c)
// ----------------------------------------------------------------------

fn insert_targets(t: &Table, cols: &[String]) -> PgResult<Vec<usize>> {
    if cols.is_empty() {
        return Ok((0..t.columns.len()).collect());
    }
    let mut out: Vec<usize> = Vec::new();
    for c in cols {
        let i = t.column_index(c).ok_or_else(|| no_column(c, &t.name))?;
        if out.contains(&i) {
            return pg_err!(code::DUPLICATE_COLUMN, "column \"{c}\" specified more than once");
        }
        out.push(i);
    }
    Ok(out)
}

/// Evaluate a column's default; serial columns draw from the table sequence.
fn eval_default(storage: &Storage, t: &Table, ci: usize, info: &SessionInfo) -> PgResult<Datum> {
    let col = &t.columns[ci];
    if col.serial {
        let v = storage.nextval(t.oid, ci as u16);
        return crate::exec::make_int(v, &col.ty).map_err(|_| {
            PgError::new("2200H", format!("nextval: reached maximum value of sequence \"{}\"", crate::syscat::seq_name(t, col)))
        });
    }
    let Some(d) = &col.default else { return Ok(Datum::Null) };
    let cat = Catalog::new();
    let mut b = Binder::new(&cat, info, &[]);
    b.push_empty_scope("DEFAULT expressions");
    // the default's locations refer to the CREATE TABLE text
    let nopos = |mut e: PgError| {
        e.position = None;
        e
    };
    let (e, ty) = b.bind_scalar(d).map_err(nopos)?;
    let e = b.coerce_assign(e, &ty, &col.name, &col.ty).map_err(nopos)?;
    let ctx = ExecCtx::new(&cat, &NoRows, &[], info);
    eval(&e, &vec![], &ctx, None)
}

fn check_not_null(t: &Table, row: &Row) -> PgResult<()> {
    for (c, d) in t.columns.iter().zip(row) {
        if c.not_null && d.is_null() {
            return Err(PgError::new(
                code::NOT_NULL_VIOLATION,
                format!("null value in column \"{}\" of relation \"{}\" violates not-null constraint", c.name, t.name),
            )
            .with_detail(format!("Failing row contains ({}).", format_row(row))));
        }
    }
    Ok(())
}

fn format_row(row: &[Datum]) -> String {
    row.iter().map(|d| d.to_text().unwrap_or_else(|| "null".into())).collect::<Vec<_>>().join(", ")
}

fn unique_violation(t: &Table, u: &UniqueConstraint, row: &Row) -> PgError {
    let cols: Vec<&str> = u.columns.iter().map(|&i| t.columns[i].name.as_str()).collect();
    let vals: Vec<Datum> = u.columns.iter().map(|&i| row[i].clone()).collect();
    PgError::new(code::UNIQUE_VIOLATION, format!("duplicate key value violates unique constraint \"{}\"", u.name))
        .with_detail(format!("Key ({})=({}) already exists.", cols.join(", "), format_row(&vals)))
}

/// Key of a row in the table's index-organized tree.
fn tree_key(storage: &Storage, t: &Table, row: &Row) -> Vec<Datum> {
    match t.pk_columns() {
        Some(cols) => cols.iter().map(|&i| row[i].clone()).collect(),
        None => vec![Datum::Int8(storage.nextval(t.oid, CTID_SEQ))],
    }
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

/// UNIQUE constraints other than the primary key (the tree enforces that
/// one). Checked against the latest row versions, including those of
/// running transactions: a conflict with one of them means "wait".
fn check_secondary_unique(storage: &Storage, txn: &mut Txn, t: &Table, removed: &BTreeSet<KeyVec>, new_rows: &[Row]) -> PgResult<()> {
    // constraints backed by an index are checked through it (add_index_entries)
    let secondary: Vec<&UniqueConstraint> = t.unique.iter().filter(|u| !u.primary && t.constraint_index(u).is_none()).collect();
    if secondary.is_empty() {
        return Ok(());
    }
    let latest = storage.scan_latest(txn, t.oid)?;
    let pk = t.pk_columns();
    for u in secondary {
        let key = |r: &Row| -> Option<KeyVec> {
            let k: Vec<Datum> = u.columns.iter().map(|&i| r[i].clone()).collect();
            if k.iter().any(|d| d.is_null()) { None } else { Some(KeyVec(k)) }
        };
        let mut seen: BTreeMap<KeyVec, Option<u64>> = BTreeMap::new();
        for (r, holder) in &latest {
            // rows this statement replaces or deletes don't count
            if let Some(pk) = pk {
                let rk = KeyVec(pk.iter().map(|&i| r[i].clone()).collect());
                if removed.contains(&rk) && holder.is_none() {
                    continue;
                }
            }
            if let Some(k) = key(r) {
                seen.entry(k).or_insert(*holder);
            }
        }
        for r in new_rows {
            if let Some(k) = key(r) {
                match seen.get(&k) {
                    Some(Some(holder)) => {
                        txn.wait_on = Some(*holder);
                        return Err(PgError::new(WAIT_SQLSTATE, "unique key held by another transaction"));
                    }
                    Some(None) => return Err(unique_violation(t, u, r)),
                    None => {
                        seen.insert(k, None);
                    }
                }
            }
        }
    }
    Ok(())
}

// ----------------------------------------------------------------------
// Secondary indexes
// ----------------------------------------------------------------------

fn index_values(i: &Index, row: &Row) -> Vec<Datum> {
    i.columns.iter().map(|&c| row[c].clone()).collect()
}

fn index_values_differ(i: &Index, a: &Row, b: &Row) -> bool {
    i.columns.iter().any(|&c| a[c].is_null() != b[c].is_null() || compare_datums(&a[c], &b[c]) != Ordering::Equal)
}

/// Entry key in a secondary tree: indexed values, then the primary key.
fn index_entry(i: &Index, key: &[Datum], row: &Row) -> Vec<Datum> {
    let mut e = index_values(i, row);
    e.extend(key.iter().cloned());
    e
}

fn index_unique_violation(t: &Table, i: &Index, row: &Row) -> PgError {
    let cols: Vec<&str> = i.columns.iter().map(|&c| t.columns[c].name.as_str()).collect();
    PgError::new(code::UNIQUE_VIOLATION, format!("duplicate key value violates unique constraint \"{}\"", i.name))
        .with_detail(format!("Key ({})=({}) already exists.", cols.join(", "), format_row(&index_values(i, row))))
}

/// Add the row's entries to (some of) the table's indexes, enforcing
/// uniqueness against the latest entries: a live one is a violation; one
/// written by a running transaction means "wait for it".
fn add_index_entries(storage: &Storage, txn: &mut Txn, t: &Table, key: &[Datum], row: &Row, only: Option<&[&Index]>) -> PgResult<()> {
    for i in &t.indexes {
        if only.is_some_and(|o| !o.iter().any(|x| x.name == i.name)) {
            continue;
        }
        let vals = index_values(i, row);
        if i.unique && !vals.iter().any(|d| d.is_null()) {
            let range = KeyRange { lo: Some((vals.clone(), true)), hi: Some((vals.clone(), true)) };
            if let Some((_, holder)) = storage.scan_latest_range(txn, i.oid, &range)?.into_iter().next() {
                if let Some(h) = holder {
                    txn.wait_on = Some(h);
                    return Err(PgError::new(WAIT_SQLSTATE, "unique key held by another transaction"));
                }
                return Err(index_unique_violation(t, i, row));
            }
        }
        storage.write(txn, i.oid, index_entry(i, key, row), WriteMode::Insert, Some(vec![]))?;
    }
    Ok(())
}

fn remove_index_entries(storage: &Storage, txn: &mut Txn, t: &Table, key: &[Datum], row: &Row, only: Option<&[&Index]>) -> PgResult<()> {
    for i in &t.indexes {
        if only.is_some_and(|o| !o.iter().any(|x| x.name == i.name)) {
            continue;
        }
        storage.write(txn, i.oid, index_entry(i, key, row), WriteMode::Delete, None)?;
    }
    Ok(())
}

/// ChooseRelationName(): "<table>_<col>_..._idx", numbered if taken.
fn choose_index_name(cat: &Catalog, table: &str, cols: &[String]) -> String {
    let base = format!("{}_{}_idx", table, cols.join("_"));
    let base: String = base.chars().take(63).collect();
    if !cat.relation_exists(&base) {
        return base;
    }
    (1..).map(|n| format!("{base}{n}")).find(|n| !cat.relation_exists(n)).unwrap()
}

fn create_index(storage: &Storage, txn: &mut Txn, cat: &Catalog, ci: &CreateIndexStmt) -> PgResult<ExecResult> {
    let t = lookup(cat, &ci.table)?;
    let mut columns = Vec::new();
    for (k, c) in ci.columns.iter().enumerate() {
        // ComputeIndexAttrs(): at the IndexElem
        let at = ci.column_locs.get(k).and_then(|l| l.get());
        columns.push(t.column_index(c).ok_or_else(|| crate::analyze::errpos(PgError::new(code::UNDEFINED_COLUMN, format!("column \"{c}\" does not exist")), at))?);
    }
    let name = match &ci.name {
        Some(n) => {
            if cat.relation_exists(n) {
                if ci.if_not_exists {
                    return Ok(ExecResult::command("CREATE INDEX").with_notice(format!("relation \"{n}\" already exists, skipping")));
                }
                return pg_err!(code::DUPLICATE_TABLE, "relation \"{n}\" already exists");
            }
            n.clone()
        }
        None => choose_index_name(cat, &t.name, &ci.columns),
    };
    // like CREATE INDEX's ShareLock: block writers, wait for running ones
    storage.mark_ddl(txn, t.oid)?;
    let oid = storage.alloc_oid();
    storage.create_tree(txn, oid)?;
    let cols: Vec<String> = ci.columns.iter().map(|c| quote_ident(c)).collect();
    let sql = format!(
        "CREATE {}INDEX {} ON {} ({})",
        if ci.unique { "UNIQUE " } else { "" },
        quote_ident(&name),
        quote_ident(&t.name),
        cols.join(", ")
    );
    catalog_insert(storage, txn, &name, oid, &sql, "index")?;
    // build from the rows this transaction sees; concurrent writers are
    // caught at commit (see Storage::commit)
    let idx = Index { name: name.clone(), oid, columns, unique: ci.unique, constraint: false };
    let mut seen: BTreeSet<KeyVec> = BTreeSet::new();
    for (key, row) in storage.scan(txn, t.oid)? {
        let vals = index_values(&idx, &row);
        if idx.unique && !vals.iter().any(|d| d.is_null()) && !seen.insert(KeyVec(vals.clone())) {
            let names: Vec<&str> = idx.columns.iter().map(|&c| t.columns[c].name.as_str()).collect();
            return Err(PgError::new(code::UNIQUE_VIOLATION, format!("could not create unique index \"{name}\""))
                .with_detail(format!("Key ({})=({}) is duplicated.", names.join(", "), format_row(&vals))));
        }
        storage.write(txn, oid, index_entry(&idx, &key, &row), WriteMode::Insert, Some(vec![]))?;
    }
    Ok(ExecResult::command("CREATE INDEX"))
}

#[allow(clippy::too_many_arguments)]
fn returning_result(
    storage: &Storage,
    txn: &Txn,
    cat: &Catalog,
    info: &SessionInfo,
    t: &Table,
    alias: Option<&str>,
    items: &[SelectItem],
    rows: &[Row],
    params: &[Datum],
    param_types: &[Option<DataType>],
    tag: String,
) -> PgResult<ExecResult> {
    if items.is_empty() {
        return Ok(ExecResult::command(tag));
    }
    let mut b = Binder::new(cat, info, param_types);
    b.push_table_scope(t, alias);
    b.set_expr_kind("RETURNING");
    let (exprs, cols) = b.bind_target_list(items)?;
    let src = TxnRows { storage, txn, catalog: cat };
    let ctx = ExecCtx::new(cat, &src, params, info);
    let mut out = Vec::new();
    for r in rows {
        let mut o = Vec::new();
        for e in &exprs {
            o.push(eval(e, r, &ctx, None)?);
        }
        out.push(o);
    }
    Ok(ExecResult { columns: Some(cols), rows: out, tag, notices: vec![], txn_event: None })
}

fn lookup<'c>(cat: &'c Catalog, name: &str) -> PgResult<&'c Table> {
    cat.tables.get(name).ok_or_else(|| PgError::new(code::UNDEFINED_TABLE, format!("relation \"{name}\" does not exist")))
}

fn insert(storage: &Storage, txn: &mut Txn, cat: &Catalog, info: &SessionInfo, i: &InsertStmt, params: &[Datum], param_types: &[Option<DataType>]) -> PgResult<ExecResult> {
    // setTargetTable(): at the relation
    let t = lookup(cat, &i.table).map_err(|e| crate::analyze::errpos(e, i.table_loc.get()))?;
    let targets = insert_targets(t, &i.columns)?;

    // Build the source rows as (target index -> value or DEFAULT)
    let source: Vec<Vec<Option<Datum>>> = match &i.source {
        InsertSource::DefaultValues => vec![vec![]],
        InsertSource::Values(rows) => {
            let mut b = Binder::new(cat, info, param_types);
            b.push_empty_scope("VALUES");
            let src = TxnRows { storage, txn, catalog: cat };
            let ctx = ExecCtx::new(cat, &src, params, info);
            let mut out = Vec::new();
            for row in rows {
                if row.len() > targets.len() {
                    return pg_err!(code::SYNTAX_ERROR, "INSERT has more expressions than target columns");
                }
                if !i.columns.is_empty() && row.len() < targets.len() {
                    return pg_err!(code::SYNTAX_ERROR, "INSERT has more target columns than expressions");
                }
                let mut vals = Vec::new();
                for (e, &ci) in row.iter().zip(&targets) {
                    if matches!(e, Expr::Default) {
                        vals.push(None);
                        continue;
                    }
                    let (x, ty) = b.bind_scalar(e)?;
                    let col = &t.columns[ci];
                    let x = b.coerce_assign(x, &ty, &col.name, &col.ty).map_err(|er| crate::analyze::assign_errpos(er, e))?;
                    vals.push(Some(eval(&x, &vec![], &ctx, None)?));
                }
                out.push(vals);
            }
            out
        }
        InsertSource::Select(s) => {
            let mut b = Binder::new(cat, info, param_types);
            let q = b.bind_select(s)?;
            if q.columns.len() > targets.len() {
                return pg_err!(code::SYNTAX_ERROR, "INSERT has more expressions than target columns");
            }
            let mut casts: Vec<BExpr> = Vec::new();
            for (k, oc) in q.columns.iter().enumerate() {
                let col = &t.columns[targets[k]];
                casts.push(b.coerce_assign(BExpr::Column(k), &oc.ty, &col.name, &col.ty)?);
            }
            let src = TxnRows { storage, txn, catalog: cat };
            let ctx = ExecCtx::new(cat, &src, params, info);
            let rows = exec_query(&q, &ctx, None)?;
            let mut out = Vec::new();
            for r in rows {
                let mut vals = Vec::new();
                for c in &casts {
                    vals.push(Some(eval(c, &r, &ctx, None)?));
                }
                out.push(vals);
            }
            out
        }
    };

    let mut new_rows: Vec<Row> = Vec::new();
    for vals in source {
        let mut row: Row = vec![Datum::Null; t.columns.len()];
        let mut provided = vec![false; t.columns.len()];
        for (k, v) in vals.into_iter().enumerate() {
            if let Some(d) = v {
                row[targets[k]] = d;
                provided[targets[k]] = true;
            }
        }
        // plain defaults first: PostgreSQL folds constant defaults while
        // planning, so an error there happens before any nextval()
        for serial_pass in [false, true] {
            for ci in 0..t.columns.len() {
                if !provided[ci] && t.columns[ci].serial == serial_pass {
                    row[ci] = eval_default(storage, t, ci, info)?;
                }
            }
        }
        check_not_null(t, &row)?;
        new_rows.push(row);
    }
    check_secondary_unique(storage, txn, t, &BTreeSet::new(), &new_rows)?;
    for row in &new_rows {
        let key = tree_key(storage, t, row);
        if storage.write(txn, t.oid, key.clone(), WriteMode::Insert, Some(row.clone()))? == Write::Duplicate {
            let pk = t.unique.iter().find(|u| u.primary).unwrap();
            return Err(unique_violation(t, pk, row));
        }
        add_index_entries(storage, txn, t, &key, row, None)?;
    }
    let n = new_rows.len();
    returning_result(storage, txn, cat, info, t, None, &i.returning, &new_rows, params, param_types, format!("INSERT 0 {n}"))
}

/// Rows of the table matching WHERE, with their tree keys.
#[allow(clippy::too_many_arguments)]
fn matching_rows(
    storage: &Storage,
    txn: &Txn,
    cat: &Catalog,
    info: &SessionInfo,
    t: &Table,
    alias: Option<&str>,
    w: &Option<Expr>,
    params: &[Datum],
    param_types: &[Option<DataType>],
    ps: &Settings,
) -> PgResult<Vec<(Vec<Datum>, Row)>> {
    let Some(w) = w else { return storage.scan(txn, t.oid) };
    let mut b = Binder::new(cat, info, param_types);
    b.push_table_scope(t, alias);
    b.set_expr_kind("WHERE");
    let q = b.bind_bool(w, "WHERE")?;
    let q = match optimizer::optimize(Plan::Filter { input: Box::new(Plan::Result), qual: q }, cat, ps) {
        Plan::Filter { qual, .. } => qual,
        _ => unreachable!(),
    };
    let src = TxnRows { storage, txn, catalog: cat };
    let ctx = ExecCtx::new(cat, &src, params, info);
    // UPDATE/DELETE ... WHERE <indexed columns>: visit only the matching key ranges
    let choice = if ps.index_scans { optimizer::best_index(t, &q, 0) } else { None };
    let rows = match choice {
        None => storage.scan(txn, t.oid)?,
        Some(ch) => {
            let mut seen = BTreeSet::new();
            let mut out = Vec::new();
            for r in &ch.ranges {
                if let Some(kr) = crate::exec::eval_range(r, &ctx, None)? {
                    for (k, row) in rows_by_index(storage, txn, t, &ch.index, &kr)? {
                        if seen.insert(KeyVec(k.clone())) {
                            out.push((k, row));
                        }
                    }
                }
            }
            out
        }
    };
    let mut out = Vec::new();
    for (k, r) in rows {
        if eval(&q, &r, &ctx, None)? == Datum::Bool(true) {
            out.push((k, r));
        }
    }
    Ok(out)
}

#[allow(clippy::too_many_arguments)]
fn update(storage: &Storage, txn: &mut Txn, cat: &Catalog, info: &SessionInfo, u: &UpdateStmt, params: &[Datum], param_types: &[Option<DataType>], ps: &Settings) -> PgResult<ExecResult> {
    // setTargetTable(): at the relation
    let t = lookup(cat, &u.table).map_err(|e| crate::analyze::errpos(e, u.table_loc.get()))?;
    let targets = matching_rows(storage, txn, cat, info, t, u.alias.as_deref(), &u.where_clause, params, param_types, ps)?;
    let mut b = Binder::new(cat, info, param_types);
    b.push_table_scope(t, u.alias.as_deref());
    b.set_expr_kind("UPDATE");
    let mut assigns: Vec<(usize, Option<BExpr>)> = Vec::new();
    for (c, e) in &u.assignments {
        let ci = t.column_index(c).ok_or_else(|| no_column(c, &t.name))?;
        if assigns.iter().any(|(x, _)| *x == ci) {
            return pg_err!(code::SYNTAX_ERROR, "multiple assignments to same column \"{c}\"");
        }
        if matches!(e, Expr::Default) {
            assigns.push((ci, None));
            continue;
        }
        let (x, ty) = b.bind_scalar(e)?;
        assigns.push((ci, Some(b.coerce_assign(x, &ty, c, &t.columns[ci].ty).map_err(|er| crate::analyze::assign_errpos(er, e))?)));
    }
    let src = TxnRows { storage, txn, catalog: cat };
    let ctx = ExecCtx::new(cat, &src, params, info);
    let mut changes: Vec<(Vec<Datum>, Row)> = Vec::new();
    for (key, old) in &targets {
        let mut row = old.clone();
        for (ci, e) in &assigns {
            row[*ci] = match e {
                Some(e) => eval(e, old, &ctx, None)?,
                None => eval_default(storage, t, *ci, info)?,
            };
        }
        check_not_null(t, &row)?;
        changes.push((key.clone(), row));
    }
    let new_rows: Vec<Row> = changes.iter().map(|(_, r)| r.clone()).collect();
    let removed: BTreeSet<KeyVec> = changes.iter().map(|(k, _)| KeyVec(k.clone())).collect();
    check_secondary_unique(storage, txn, t, &removed, &new_rows)?;

    // Rows whose primary key changes are deleted first and re-inserted
    // afterwards, so the result only has to be unique as a whole.
    // Index entries follow the same two phases: all old entries go first,
    // then the new ones are added (with uniqueness checks).
    let mut moved = Vec::new();
    let mut in_place = Vec::new();
    let mut n = 0;
    for ((key, row), (_, old)) in changes.iter().zip(&targets) {
        let new_key = match t.pk_columns() {
            Some(cols) => cols.iter().map(|&i| row[i].clone()).collect::<Vec<_>>(),
            None => key.clone(),
        };
        if KeyVec(new_key.clone()) == KeyVec(key.clone()) {
            if storage.write(txn, t.oid, key.clone(), WriteMode::Update, Some(row.clone()))? == Write::Done {
                n += 1;
                let changed: Vec<&Index> = t.indexes.iter().filter(|i| index_values_differ(i, old, row)).collect();
                remove_index_entries(storage, txn, t, key, old, Some(&changed))?;
                in_place.push((key.clone(), row.clone(), changed));
            }
        } else if storage.write(txn, t.oid, key.clone(), WriteMode::Delete, None)? == Write::Done {
            remove_index_entries(storage, txn, t, key, old, None)?;
            moved.push((new_key, row.clone()));
        }
    }
    for (key, row, changed) in &in_place {
        add_index_entries(storage, txn, t, key, row, Some(changed))?;
    }
    for (key, row) in moved {
        if storage.write(txn, t.oid, key.clone(), WriteMode::Insert, Some(row.clone()))? == Write::Duplicate {
            let pk = t.unique.iter().find(|u| u.primary).unwrap();
            return Err(unique_violation(t, pk, &row));
        }
        add_index_entries(storage, txn, t, &key, &row, None)?;
        n += 1;
    }
    returning_result(storage, txn, cat, info, t, u.alias.as_deref(), &u.returning, &new_rows, params, param_types, format!("UPDATE {n}"))
}

#[allow(clippy::too_many_arguments)]
fn delete(storage: &Storage, txn: &mut Txn, cat: &Catalog, info: &SessionInfo, d: &DeleteStmt, params: &[Datum], param_types: &[Option<DataType>], ps: &Settings) -> PgResult<ExecResult> {
    // setTargetTable(): at the relation
    let t = lookup(cat, &d.table).map_err(|e| crate::analyze::errpos(e, d.table_loc.get()))?;
    let targets = matching_rows(storage, txn, cat, info, t, d.alias.as_deref(), &d.where_clause, params, param_types, ps)?;
    let mut deleted = Vec::new();
    for (key, row) in targets {
        if storage.write(txn, t.oid, key.clone(), WriteMode::Delete, None)? == Write::Done {
            remove_index_entries(storage, txn, t, &key, &row, None)?;
            deleted.push(row);
        }
    }
    let n = deleted.len();
    returning_result(storage, txn, cat, info, t, d.alias.as_deref(), &d.returning, &deleted, params, param_types, format!("DELETE {n}"))
}

// keep the storage module reachable for callers that only import engine
pub use storage::Stats as StorageStats;


// ----------------------------------------------------------------------
// ALTER TABLE (commands/tablecmds.c)
// ----------------------------------------------------------------------

/// Where a column of the altered table takes its value from.
#[derive(Clone)]
enum ColSrc {
    /// column i of the old row
    Old(usize),
    /// a new column: its default, or NULL
    Default,
    /// computed from the old row (ALTER COLUMN TYPE)
    Expr(BExpr),
}

/// The CREATE TABLE statement stored for a table definition changed by
/// ALTER TABLE. Constraint names are always written out, so they survive
/// later renames.
fn table_sql(t: &Table) -> String {
    let mut parts = Vec::new();
    for c in &t.columns {
        let ty = if c.serial {
            match c.ty {
                DataType::Int8 => "bigserial".to_string(),
                DataType::Int2 => "smallserial".to_string(),
                _ => "serial".to_string(),
            }
        } else {
            c.ty.name()
        };
        let mut s = format!("{} {}", quote_ident(&c.name), ty);
        if let Some(sn) = c.seq_name.as_ref().filter(|_| c.serial) {
            s.push_str(&format!(" SEQUENCE NAME {}", quote_ident(sn)));
        }
        if let Some(nn) = c.not_null_name.as_ref().filter(|_| c.not_null) {
            s.push_str(&format!(" CONSTRAINT {} NOT NULL", quote_ident(nn)));
        } else if c.not_null && !c.serial {
            s.push_str(" NOT NULL");
        } else if !c.not_null && c.serial {
            s.push_str(" NULL");
        }
        if let Some(d) = &c.default {
            s.push_str(&format!(" DEFAULT {}", d.to_sql()));
        }
        parts.push(s);
    }
    for u in &t.unique {
        let cols: Vec<String> = u.columns.iter().map(|&i| quote_ident(&t.columns[i].name)).collect();
        parts.push(format!("CONSTRAINT {} {} ({})", quote_ident(&u.name), if u.primary { "PRIMARY KEY" } else { "UNIQUE" }, cols.join(", ")));
    }
    format!("CREATE TABLE {} ({})", quote_ident(&t.name), parts.join(", "))
}

fn index_sql(t: &Table, i: &Index) -> String {
    let cols: Vec<String> = i.columns.iter().map(|&c| quote_ident(&t.columns[c].name)).collect();
    format!("CREATE {}INDEX {} ON {} ({})", if i.unique { "UNIQUE " } else { "" }, quote_ident(&i.name), quote_ident(&t.name), cols.join(", "))
}

/// Is a relation or constraint name taken (in the catalog or in the table
/// being altered)?
fn name_taken(cat: &Catalog, t: &Table, name: &str) -> bool {
    cat.relation_exists(name)
        || cat.tables.values().any(|x| x.oid != t.oid && x.unique.iter().any(|u| u.name == name))
        || t.unique.iter().any(|u| u.name == name)
        || t.indexes.iter().any(|i| i.name == name)
}

fn add_unique(cat: &Catalog, t: &mut Table, cols: Vec<usize>, primary: bool, given: Option<&String>) -> PgResult<()> {
    if primary && t.unique.iter().any(|u| u.primary) {
        return pg_err!("42P16", "multiple primary keys for table \"{}\" are not allowed", t.name);
    }
    let base = if primary {
        format!("{}_pkey", t.name)
    } else {
        let names: Vec<&str> = cols.iter().map(|&i| t.columns[i].name.as_str()).collect();
        format!("{}_{}_key", t.name, names.join("_"))
    };
    let name = match given {
        Some(n) => {
            if name_taken(cat, t, n) {
                return pg_err!(code::DUPLICATE_TABLE, "relation \"{n}\" already exists");
            }
            n.clone()
        }
        None if !name_taken(cat, t, &base) => base,
        None => (1..).map(|n| format!("{base}{n}")).find(|n| !name_taken(cat, t, n)).unwrap(),
    };
    if primary {
        for &c in &cols {
            t.columns[c].not_null = true;
        }
    } else {
        t.indexes.push(Index { name: name.clone(), oid: 0, columns: cols.clone(), unique: true, constraint: true });
    }
    t.unique.push(UniqueConstraint { name, columns: cols, primary });
    Ok(())
}

fn constraint_cols(t: &Table, names: &[String]) -> PgResult<Vec<usize>> {
    names
        .iter()
        .map(|n| t.column_index(n).ok_or_else(|| PgError::new(code::UNDEFINED_COLUMN, format!("column \"{n}\" named in key does not exist"))))
        .collect()
}

fn alter_table(storage: &Storage, txn: &mut Txn, cat: &Catalog, info: &SessionInfo, a: &AlterTableStmt) -> PgResult<ExecResult> {
    let Some(old) = cat.tables.get(&a.table) else {
        if a.if_exists {
            return Ok(ExecResult::command("ALTER TABLE").with_notice(format!("relation \"{}\" does not exist, skipping", a.table)));
        }
        return pg_err!(code::UNDEFINED_TABLE, "relation \"{}\" does not exist", a.table);
    };
    // ALTER TABLE takes an exclusive lock: wait for running writers, block new ones
    storage.mark_ddl(txn, old.oid)?;
    let mut t = old.clone();
    let mut src: Vec<ColSrc> = (0..t.columns.len()).map(ColSrc::Old).collect();
    let mut rewrite = false;
    let mut check_nulls = false;
    let mut notices = Vec::new();
    let col_of = |t: &Table, name: &str| t.column_index(name).ok_or_else(|| no_column(name, &t.name));

    for act in &a.actions {
        match act {
            AlterAction::AddColumn { col, if_not_exists } => {
                if t.column_index(&col.name).is_some() {
                    if *if_not_exists {
                        notices.push(("NOTICE", format!("column \"{}\" of relation \"{}\" already exists, skipping", col.name, t.name)));
                        continue;
                    }
                    return pg_err!(code::DUPLICATE_COLUMN, "column \"{}\" of relation \"{}\" already exists", col.name, t.name);
                }
                let ty = col.type_name.resolve()?;
                if let Some(d) = &col.default {
                    check_default(info, d, &col.name, &ty)?;
                }
                t.columns.push(Column { name: col.name.clone(), ty, not_null: col.not_null, default: col.default.clone(), serial: col.serial, seq_name: None, not_null_name: col.not_null_name.clone() });
                src.push(ColSrc::Default);
                let i = t.columns.len() - 1;
                if col.primary_key {
                    add_unique(cat, &mut t, vec![i], true, col.pk_name.as_ref())?;
                }
                if col.unique {
                    add_unique(cat, &mut t, vec![i], false, col.unique_name.as_ref())?;
                }
                check_nulls |= t.columns[i].not_null;
                rewrite = true;
            }
            AlterAction::AddConstraint(tc) if tc.not_null => {
                let i = col_of(&t, &tc.columns[0])?;
                if t.columns[i].not_null {
                    let existing = crate::syscat::not_null_name(&t, &t.columns[i]);
                    if let Some(n) = tc.name.as_ref().filter(|n| **n != existing) {
                        return Err(PgError::new(
                            "42710",
                            format!("cannot create not-null constraint \"{n}\" on column \"{}\" of table \"{}\"", t.columns[i].name, t.name),
                        )
                        .with_detail(format!("A not-null constraint named \"{existing}\" already exists for this column.")));
                    }
                } else {
                    if let Some(n) = &tc.name {
                        if name_taken(cat, &t, n) || t.columns.iter().any(|c| c.not_null && crate::syscat::not_null_name(&t, c) == *n) {
                            return pg_err!("42710", "constraint \"{n}\" for relation \"{}\" already exists", t.name);
                        }
                    }
                    t.columns[i].not_null = true;
                    t.columns[i].not_null_name = tc.name.clone();
                    check_nulls = true;
                }
            }
            AlterAction::AddConstraint(tc) => {
                let cols = constraint_cols(&t, &tc.columns)?;
                add_unique(cat, &mut t, cols, tc.primary, tc.name.as_ref())?;
                if tc.primary {
                    // the table tree is keyed by the primary key: re-key every row
                    check_nulls = true;
                    rewrite = true;
                }
            }
            AlterAction::DropColumn { name, if_exists } => {
                let Some(i) = t.column_index(name) else {
                    if *if_exists {
                        notices.push(("NOTICE", format!("column \"{name}\" of relation \"{}\" does not exist, skipping", t.name)));
                        continue;
                    }
                    return Err(no_column(name, &t.name));
                };
                // constraints and indexes on the column go with it
                t.unique.retain(|u| !u.columns.contains(&i));
                t.indexes.retain(|x| !x.columns.contains(&i));
                t.columns.remove(i);
                src.remove(i);
                let shift = |c: &mut usize| {
                    if *c > i {
                        *c -= 1;
                    }
                };
                t.unique.iter_mut().for_each(|u| u.columns.iter_mut().for_each(shift));
                t.indexes.iter_mut().for_each(|x| x.columns.iter_mut().for_each(shift));
                rewrite = true;
            }
            AlterAction::DropConstraint { name, .. }
                if t.columns.iter().any(|c| c.not_null && crate::syscat::not_null_name(&t, c) == *name) =>
            {
                let i = t.columns.iter().position(|c| c.not_null && crate::syscat::not_null_name(&t, c) == *name).unwrap();
                if t.unique.iter().any(|u| u.primary && u.columns.contains(&i)) {
                    return pg_err!("42P16", "column \"{}\" is in a primary key", t.columns[i].name);
                }
                t.columns[i].not_null = false;
                t.columns[i].not_null_name = None;
            }
            AlterAction::DropConstraint { name, if_exists } => {
                let Some(k) = t.unique.iter().position(|u| &u.name == name) else {
                    if *if_exists {
                        notices.push(("NOTICE", format!("constraint \"{name}\" of relation \"{}\" does not exist, skipping", t.name)));
                        continue;
                    }
                    return pg_err!(code::UNDEFINED_OBJECT, "constraint \"{name}\" of relation \"{}\" does not exist", t.name);
                };
                let u = t.unique.remove(k);
                if u.primary {
                    // rows move to a hidden row-id key
                    rewrite = true;
                } else {
                    t.indexes.retain(|x| !(x.constraint && x.name == u.name));
                }
            }
            AlterAction::AlterType { column, type_name, using } => {
                let i = col_of(&t, column)?;
                let to = type_name.resolve()?;
                let from = t.columns[i].ty.clone();
                let e = match (&src[i], using) {
                    (ColSrc::Old(j), Some(u)) => {
                        if crate::analyze::contains_sublink(u) {
                            return pg_err!(code::FEATURE_NOT_SUPPORTED, "cannot use subquery in transform expression");
                        }
                        let mut b = Binder::new(cat, info, &[]);
                        b.push_table_scope(old, None);
                        let (e, et) = b.bind_scalar(u)?;
                        if !(et == to || et == DataType::Unknown || crate::types::can_coerce(&et, &to, true)) {
                            return Err(PgError::new(
                                code::DATATYPE_MISMATCH,
                                format!("result of USING clause for column \"{column}\" cannot be cast automatically to type {}", to.name()),
                            )
                            .with_hint("You might need to add an explicit cast."));
                        }
                        let _ = j;
                        b.coerce_assign(e, &et, column, &to)?
                    }
                    (ColSrc::Old(j), None) => {
                        if from != to && !crate::types::can_coerce(&from, &to, true) {
                            return Err(PgError::new(
                                code::DATATYPE_MISMATCH,
                                format!("column \"{column}\" cannot be cast automatically to type {}", to.name()),
                            )
                            .with_hint(format!("You might need to specify \"USING {}::{}\".", quote_ident_min(column), to.name())));
                        }
                        BExpr::Cast { expr: Box::new(BExpr::Column(*j)), from: old.columns[*j].ty.clone(), to: to.clone(), explicit: false }
                    }
                    _ => return pg_err!(code::FEATURE_NOT_SUPPORTED, "changing the type of column \"{column}\" twice in one ALTER TABLE is not implemented yet"),
                };
                if t.columns[i].serial && !to.is_integer() {
                    return pg_err!(code::FEATURE_NOT_SUPPORTED, "changing a serial column to a non-integer type is not implemented yet");
                }
                if let Some(d) = &t.columns[i].default {
                    check_default(info, d, column, &to).map_err(|_| {
                        PgError::new(code::DATATYPE_MISMATCH, format!("default for column \"{column}\" cannot be cast automatically to type {}", to.name()))
                    })?;
                }
                t.columns[i].ty = to;
                src[i] = ColSrc::Expr(e);
                rewrite = true;
            }
            AlterAction::SetDefault { column, default } => {
                let i = col_of(&t, column)?;
                if let Some(d) = default {
                    check_default(info, d, column, &t.columns[i].ty)?;
                }
                // a serial column's default is its sequence; replacing or
                // dropping it detaches the column from the sequence
                t.columns[i].serial = false;
                t.columns[i].default = default.clone();
            }
            AlterAction::SetNotNull { column, not_null } => {
                let i = col_of(&t, column)?;
                if !*not_null && t.unique.iter().any(|u| u.primary && u.columns.contains(&i)) {
                    return pg_err!("42P16", "column \"{column}\" is in a primary key");
                }
                if t.columns[i].not_null != *not_null {
                    // a new NOT NULL constraint is named after the current table and column
                    t.columns[i].not_null_name = None;
                }
                t.columns[i].not_null = *not_null;
                check_nulls |= *not_null;
            }
            AlterAction::RenameColumn { from, to } => {
                let Some(i) = t.column_index(from) else {
                    return pg_err!(code::UNDEFINED_COLUMN, "column \"{from}\" does not exist");
                };
                if t.column_index(to).is_some() {
                    return pg_err!(code::DUPLICATE_COLUMN, "column \"{to}\" of relation \"{}\" already exists", t.name);
                }
                freeze_seq_names(&mut t);
                t.columns[i].name = to.clone();
            }
            AlterAction::RenameTable { to } => {
                if to != &t.name && cat.relation_exists(to) {
                    return pg_err!(code::DUPLICATE_TABLE, "relation \"{to}\" already exists");
                }
                freeze_seq_names(&mut t);
                t.name = to.clone();
            }
            AlterAction::RenameConstraint { from, to } => {
                let Some(k) = t.unique.iter().position(|u| &u.name == from) else {
                    return pg_err!(code::UNDEFINED_OBJECT, "constraint \"{from}\" for table \"{}\" does not exist", t.name);
                };
                if name_taken(cat, &t, to) {
                    return pg_err!(code::DUPLICATE_TABLE, "relation \"{to}\" already exists");
                }
                t.unique[k].name = to.clone();
                for x in t.indexes.iter_mut().filter(|x| x.constraint && &x.name == from) {
                    x.name = to.clone();
                }
            }
        }
    }

    // serial columns that moved keep their sequence position
    for (j, sc) in src.iter().enumerate() {
        if let ColSrc::Old(i) = sc {
            if t.columns[j].serial && *i != j {
                storage.seq_advance(old.oid, j as u16, storage.seq_value(old.oid, *i as u16));
            }
        }
    }

    let new_indexes: Vec<bool> = t.indexes.iter().map(|x| rewrite || x.oid == 0).collect();
    let need_rows = rewrite || check_nulls || new_indexes.iter().any(|b| *b);
    let mut rows: Vec<(Vec<Datum>, Row)> = Vec::new();
    if need_rows {
        let old_rows = storage.scan(txn, old.oid)?;
        let ectx = ExecCtx::new(cat, &NoRows, &[], info);
        for (key, row) in &old_rows {
            let new_row = if rewrite {
                let mut r = Vec::with_capacity(src.len());
                for (j, sc) in src.iter().enumerate() {
                    r.push(match sc {
                        ColSrc::Old(i) => row[*i].clone(),
                        ColSrc::Default => eval_default(storage, &t, j, info)?,
                        ColSrc::Expr(e) => eval(e, row, &ectx, None)?,
                    });
                }
                r
            } else {
                row.clone()
            };
            if check_nulls {
                for (c, d) in t.columns.iter().zip(&new_row) {
                    if c.not_null && d.is_null() {
                        return pg_err!(code::NOT_NULL_VIOLATION, "column \"{}\" of relation \"{}\" contains null values", c.name, t.name);
                    }
                }
            }
            rows.push((key.clone(), new_row));
        }
        if rewrite {
            for (key, _) in &old_rows {
                storage.write(txn, old.oid, key.clone(), WriteMode::Delete, None)?;
            }
            let pk = t.unique.iter().find(|u| u.primary).cloned();
            for (key, row) in rows.iter_mut() {
                *key = tree_key(storage, &t, row);
                if storage.write(txn, old.oid, key.clone(), WriteMode::Insert, Some(row.clone()))? == Write::Duplicate {
                    let pk = pk.as_ref().unwrap();
                    let names: Vec<&str> = pk.columns.iter().map(|&c| t.columns[c].name.as_str()).collect();
                    let vals: Vec<Datum> = pk.columns.iter().map(|&c| row[c].clone()).collect();
                    return Err(PgError::new(code::UNIQUE_VIOLATION, format!("could not create unique index \"{}\"", pk.name))
                        .with_detail(format!("Key ({})=({}) is duplicated.", names.join(", "), format_row(&vals))));
                }
            }
        }
    }

    // indexes: drop the trees that go away or get rebuilt, build the new ones
    for oi in &old.indexes {
        let kept = t.indexes.iter().zip(&new_indexes).any(|(x, rebuild)| !rebuild && x.oid == oi.oid);
        if !kept {
            storage.drop_tree(txn, oi.oid);
        }
    }
    for (k, rebuild) in new_indexes.iter().enumerate() {
        if !rebuild {
            continue;
        }
        let oid = storage.alloc_oid();
        storage.create_tree(txn, oid)?;
        t.indexes[k].oid = oid;
        let idx = t.indexes[k].clone();
        let mut seen: BTreeSet<KeyVec> = BTreeSet::new();
        for (key, row) in &rows {
            let vals = index_values(&idx, row);
            if idx.unique && !vals.iter().any(|d| d.is_null()) && !seen.insert(KeyVec(vals.clone())) {
                let names: Vec<&str> = idx.columns.iter().map(|&c| t.columns[c].name.as_str()).collect();
                return Err(PgError::new(code::UNIQUE_VIOLATION, format!("could not create unique index \"{}\"", idx.name))
                    .with_detail(format!("Key ({})=({}) is duplicated.", names.join(", "), format_row(&vals))));
            }
            storage.write(txn, oid, index_entry(&idx, key, row), WriteMode::Insert, Some(vec![]))?;
        }
    }

    // catalog: replace the table's and its indexes' definitions
    storage.write(txn, CATALOG_TREE, vec![Datum::Text(old.name.clone())], WriteMode::Delete, None)?;
    for oi in &old.indexes {
        storage.write(txn, CATALOG_TREE, vec![Datum::Text(oi.name.clone())], WriteMode::Delete, None)?;
    }
    catalog_insert(storage, txn, &t.name, t.oid, &table_sql(&t), "table")?;
    for x in &t.indexes {
        catalog_insert(storage, txn, &x.name, x.oid, &index_sql(&t, x), if x.constraint { "constraint" } else { "index" })?;
    }
    let mut r = ExecResult::command("ALTER TABLE");
    r.notices = notices;
    Ok(r)
}

/// A serial column keeps its sequence's name when the table or column is
/// renamed.
fn freeze_seq_names(t: &mut Table) {
    let names: Vec<Option<String>> = t.columns.iter().map(|c| c.serial.then(|| crate::syscat::seq_name(t, c))).collect();
    let nn: Vec<String> = t.columns.iter().map(|c| crate::syscat::not_null_name(t, c)).collect();
    for ((c, n), nn) in t.columns.iter_mut().zip(names).zip(nn) {
        if c.serial && c.seq_name.is_none() {
            c.seq_name = n;
        }
        // NOT NULL constraints keep their names too
        if c.not_null && c.not_null_name.is_none() {
            c.not_null_name = Some(nn);
        }
    }
}

/// quote_ident() as PostgreSQL prints identifiers in messages and SQL
fn quote_ident_min(s: &str) -> String {
    crate::syscat::quote_ident(s)
}

fn alter_index_rename(storage: &Storage, txn: &mut Txn, cat: &Catalog, info: &SessionInfo, name: &str, to: &str, if_exists: bool) -> PgResult<ExecResult> {
    let owner = cat.tables.values().find(|t| t.indexes.iter().any(|i| i.name == name) || t.unique.iter().any(|u| u.primary && u.name == name));
    let Some(t) = owner else {
        if if_exists {
            return Ok(ExecResult::command("ALTER INDEX").with_notice(format!("relation \"{name}\" does not exist, skipping")));
        }
        return pg_err!(code::UNDEFINED_TABLE, "relation \"{name}\" does not exist");
    };
    let constraint = t.unique.iter().any(|u| u.name == name);
    if constraint {
        // renaming a constraint's index renames the constraint too
        let a = AlterTableStmt { table: t.name.clone(), if_exists: false, actions: vec![AlterAction::RenameConstraint { from: name.into(), to: to.into() }] };
        alter_table(storage, txn, cat, info, &a)?;
        return Ok(ExecResult::command("ALTER INDEX"));
    }
    if cat.relation_exists(to) || cat.tables.values().any(|x| x.unique.iter().any(|u| u.name == to)) {
        return pg_err!(code::DUPLICATE_TABLE, "relation \"{to}\" already exists");
    }
    storage.mark_ddl(txn, t.oid)?;
    let mut idx = t.indexes.iter().find(|i| i.name == name).unwrap().clone();
    storage.write(txn, CATALOG_TREE, vec![Datum::Text(idx.name.clone())], WriteMode::Delete, None)?;
    idx.name = to.to_string();
    catalog_insert(storage, txn, &idx.name, idx.oid, &index_sql(t, &idx), "index")?;
    Ok(ExecResult::command("ALTER INDEX"))
}

fn create_table(storage: &Storage, txn: &mut Txn, cat: &Catalog, info: &SessionInfo, c: &CreateTableStmt) -> PgResult<ExecResult> {
        if cat.tables.contains_key(&c.name) {
            if c.if_not_exists {
                return Ok(ExecResult::command("CREATE TABLE").with_notice(format!("relation \"{}\" already exists, skipping", c.name)));
            }
            return pg_err!(code::DUPLICATE_TABLE, "relation \"{}\" already exists", c.name);
        }
        if cat.relation_exists(&c.name) {
            return pg_err!(code::DUPLICATE_TABLE, "relation \"{}\" already exists", c.name);
        }
        // validate before allocating anything
        let t = build_table(c, 0, info, true)?;
        let oid = storage.alloc_oid();
        storage.create_tree(txn, oid)?;
        catalog_insert(storage, txn, &c.name, oid, &c.source, "table")?;
        // every UNIQUE constraint other than the primary key gets an index tree
        for u in t.unique.iter().filter(|u| !u.primary) {
            if cat.relation_exists(&u.name) {
                return pg_err!(code::DUPLICATE_TABLE, "relation \"{}\" already exists", u.name);
            }
            let cols: Vec<String> = u.columns.iter().map(|&i| quote_ident(&t.columns[i].name)).collect();
            let sql = format!("CREATE UNIQUE INDEX {} ON {} ({})", quote_ident(&u.name), quote_ident(&c.name), cols.join(", "));
            let ioid = storage.alloc_oid();
            storage.create_tree(txn, ioid)?;
            catalog_insert(storage, txn, &u.name, ioid, &sql, "constraint")?;
        }
        Ok(ExecResult::command("CREATE TABLE"))
}
