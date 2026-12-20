//! Sessions, transactions, utility commands and DML.
//! Roughly tcop/postgres.c + tcop/utility.c + executor/nodeModifyTable.c +
//! access/transam/xact.c, minus MVCC (see Transactions below).
//!
//! Transactions: until MVCC and the heap AM are ported, BEGIN takes a
//! private copy of the catalog. COMMIT installs it if nobody else committed
//! a write in the meantime; otherwise it fails with a serialization error
//! (first committer wins). Single statements outside a block are atomic.

use crate::analyze::{Binder, SessionInfo};
use crate::ast::*;
use crate::catalog::{Catalog, Column, Row, Table, UniqueConstraint};
use crate::error::{PgError, PgResult, code};
use crate::exec::{ExecCtx, eval, exec_query};
use crate::pg_err;
use crate::plan::{BExpr, OutputColumn};
use crate::types::{DataType, Datum, compare_datums};
use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};

/// The shared database ("the cluster" for now: a single database).
pub struct Database {
    committed: Mutex<Catalog>,
    pub name: String,
}

impl Database {
    pub fn new(name: &str) -> Arc<Database> {
        Arc::new(Database { committed: Mutex::new(Catalog::new()), name: name.to_string() })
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

struct Txn {
    catalog: Catalog,
    base_version: u64,
    dirty: bool,
    failed: bool,
    implicit: bool,
}

pub struct Session {
    db: Arc<Database>,
    txn: Option<Txn>,
    pub info: SessionInfo,
    settings: BTreeMap<String, String>,
}

fn default_settings() -> BTreeMap<String, String> {
    let mut m = BTreeMap::new();
    for (k, v) in [
        ("server_version", "17.0"),
        ("server_version_num", "170000"),
        ("server_encoding", "UTF8"),
        ("client_encoding", "UTF8"),
        ("datestyle", "ISO, MDY"),
        ("timezone", "UTC"),
        ("standard_conforming_strings", "on"),
        ("integer_datetimes", "on"),
        ("search_path", "\"$user\", public"),
        ("transaction_isolation", "serializable"),
        ("default_transaction_isolation", "serializable"),
        ("application_name", ""),
        ("extra_float_digits", "1"),
        ("max_identifier_length", "63"),
        ("is_superuser", "on"),
    ] {
        m.insert(k.to_string(), v.to_string());
    }
    m
}

/// Read-only or writable access to the catalog a statement runs against.
enum CatalogRef<'a> {
    Shared(std::sync::MutexGuard<'a, Catalog>),
    Txn(&'a mut Catalog),
}

impl std::ops::Deref for CatalogRef<'_> {
    type Target = Catalog;
    fn deref(&self) -> &Catalog {
        match self {
            CatalogRef::Shared(g) => g,
            CatalogRef::Txn(c) => c,
        }
    }
}
impl std::ops::DerefMut for CatalogRef<'_> {
    fn deref_mut(&mut self) -> &mut Catalog {
        match self {
            CatalogRef::Shared(g) => &mut *g,
            CatalogRef::Txn(c) => c,
        }
    }
}

impl Session {
    pub fn new(db: Arc<Database>, user: &str) -> Session {
        let info = SessionInfo { user: user.to_string(), database: db.name.clone() };
        Session { db, txn: None, info, settings: default_settings() }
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
        let stmts = match crate::parser::parse(sql) {
            Ok(s) => s,
            Err(e) => {
                self.mark_failed();
                return vec![Err(e)];
            }
        };
        let implicit = stmts.len() > 1 && self.txn.is_none();
        if implicit {
            self.begin(true);
        }
        let mut out = Vec::new();
        for s in &stmts {
            let r = self.execute_stmt(s, &[], &[]);
            let failed = r.is_err();
            out.push(r);
            if failed {
                break;
            }
        }
        if implicit
            && let Some(t) = &self.txn
                && t.implicit {
                    if t.failed {
                        self.txn = None;
                    } else if let Err(e) = self.commit() {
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

    fn begin(&mut self, implicit: bool) {
        let g = self.db.committed.lock().unwrap();
        self.txn = Some(Txn { catalog: g.clone(), base_version: g.version, dirty: false, failed: false, implicit });
    }

    fn commit(&mut self) -> PgResult<()> {
        let Some(t) = self.txn.take() else { return Ok(()) };
        if !t.dirty {
            return Ok(());
        }
        let mut g = self.db.committed.lock().unwrap();
        if g.version != t.base_version {
            return Err(PgError::new(code::SERIALIZATION_FAILURE, "could not serialize access due to concurrent update")
                .with_detail("Another transaction committed changes after this transaction started.")
                .with_hint("The transaction might succeed if retried."));
        }
        let mut c = t.catalog;
        c.version = g.version + 1;
        *g = c;
        Ok(())
    }

    fn catalog(&mut self) -> CatalogRef<'_> {
        match &mut self.txn {
            Some(t) => CatalogRef::Txn(&mut t.catalog),
            None => CatalogRef::Shared(self.db.committed.lock().unwrap()),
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

    /// Describe a statement: parameter types and result columns.
    pub fn describe(&mut self, stmt: &Statement, hints: &[Option<DataType>]) -> PgResult<(Vec<DataType>, Option<Vec<OutputColumn>>)> {
        let info = self.info.clone();
        let cat = self.catalog();
        let mut b = Binder::new(&cat, &info, hints);
        let cols = match stmt {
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
                                b.coerce_assign(x, &ty, &t.columns[ci].name, &t.columns[ci].ty)?;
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
                    b.coerce_assign(x, &ty, c, &t.columns[ci].ty)?;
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
    }

    /// Execute one parsed statement with bound parameter values.
    pub fn execute_stmt(&mut self, stmt: &Statement, params: &[Datum], param_types: &[Option<DataType>]) -> PgResult<ExecResult> {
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
                self.begin(false);
                let mut r = ExecResult::command("BEGIN");
                r.txn_event = Some(TxnEvent::Begin);
                return Ok(r);
            }
            Statement::Commit => {
                let Some(t) = &self.txn else {
                    return Ok(ExecResult::command("COMMIT").with_warning("there is no transaction in progress"));
                };
                let mut r = if t.failed {
                    self.txn = None;
                    ExecResult::command("ROLLBACK")
                } else {
                    self.commit()?;
                    ExecResult::command("COMMIT")
                };
                r.txn_event = Some(TxnEvent::End);
                return Ok(r);
            }
            Statement::Rollback => {
                if self.txn.take().is_none() {
                    return Ok(ExecResult::command("ROLLBACK").with_warning("there is no transaction in progress"));
                }
                let mut r = ExecResult::command("ROLLBACK");
                r.txn_event = Some(TxnEvent::End);
                return Ok(r);
            }
            _ => {}
        }
        if self.txn.as_ref().is_some_and(|t| t.failed) {
            return pg_err!(code::IN_FAILED_SQL_TRANSACTION, "current transaction is aborted, commands ignored until end of transaction block");
        }
        let r = self.execute_inner(stmt, params, param_types);
        match &r {
            Err(_) => self.mark_failed(),
            Ok(_) => {
                if is_write(stmt) {
                    match &mut self.txn {
                        Some(t) => t.dirty = true,
                        None => self.db.committed.lock().unwrap().version += 1,
                    }
                }
            }
        }
        r
    }

    fn execute_inner(&mut self, stmt: &Statement, params: &[Datum], param_types: &[Option<DataType>]) -> PgResult<ExecResult> {
        let info = self.info.clone();
        match stmt {
            Statement::Select(s) => {
                let cat = self.catalog();
                let mut b = Binder::new(&cat, &info, param_types);
                let q = b.bind_select(s)?;
                let ctx = ExecCtx::new(&cat, params, &info);
                let rows = exec_query(&q, &ctx, None)?;
                let tag = format!("SELECT {}", rows.len());
                Ok(ExecResult { columns: Some(q.columns), rows, tag, notices: vec![], txn_event: None })
            }
            Statement::Insert(i) => {
                let mut cat = self.catalog();
                insert(&mut cat, &info, i, params, param_types)
            }
            Statement::Update(u) => {
                let mut cat = self.catalog();
                update(&mut cat, &info, u, params, param_types)
            }
            Statement::Delete(d) => {
                let mut cat = self.catalog();
                delete(&mut cat, &info, d, params, param_types)
            }
            Statement::CreateTable(c) => {
                let mut cat = self.catalog();
                create_table(&mut cat, &info, c)
            }
            Statement::DropTable { names, if_exists } => {
                let mut cat = self.catalog();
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
                    cat.tables.remove(n);
                }
                let mut r = ExecResult::command("DROP TABLE");
                r.notices = notices;
                Ok(r)
            }
            Statement::Truncate { names } => {
                let mut cat = self.catalog();
                for n in names {
                    if !cat.tables.contains_key(n) {
                        return pg_err!(code::UNDEFINED_TABLE, "relation \"{n}\" does not exist");
                    }
                }
                for n in names {
                    cat.tables.get_mut(n).unwrap().rows.clear();
                }
                Ok(ExecResult::command("TRUNCATE TABLE"))
            }
            Statement::Set { name, value } => {
                let name = name.to_lowercase();
                let value = match (name.as_str(), value.to_lowercase().as_str()) {
                    ("transaction_isolation" | "default_transaction_isolation", _) => "serializable".to_string(),
                    _ => value.clone(),
                };
                self.settings.insert(name, value);
                Ok(ExecResult::command("SET"))
            }
            Statement::Show { name } => {
                let key = name.to_lowercase();
                let Some(v) = self.settings.get(&key) else {
                    return pg_err!(code::UNDEFINED_OBJECT, "unrecognized configuration parameter \"{name}\"");
                };
                Ok(ExecResult {
                    columns: Some(vec![OutputColumn { name: key.clone(), ty: DataType::Text, table_oid: None, attnum: None }]),
                    rows: vec![vec![Datum::Text(v.clone())]],
                    tag: "SHOW".into(),
                    notices: vec![],
                    txn_event: None,
                })
            }
            Statement::Begin | Statement::Commit | Statement::Rollback => unreachable!(),
        }
    }
}

fn is_write(s: &Statement) -> bool {
    matches!(
        s,
        Statement::Insert(_) | Statement::Update(_) | Statement::Delete(_) | Statement::CreateTable(_) | Statement::DropTable { .. } | Statement::Truncate { .. }
    )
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

fn create_table(cat: &mut Catalog, info: &SessionInfo, c: &CreateTableStmt) -> PgResult<ExecResult> {
    if cat.tables.contains_key(&c.name) {
        if c.if_not_exists {
            return Ok(ExecResult::command("CREATE TABLE").with_notice(format!("relation \"{}\" already exists, skipping", c.name)));
        }
        return pg_err!(code::DUPLICATE_TABLE, "relation \"{}\" already exists", c.name);
    }
    if c.name.len() > 63 {
        return pg_err!(code::SYNTAX_ERROR, "identifier too long");
    }
    let mut columns: Vec<Column> = Vec::new();
    for cd in &c.columns {
        if columns.iter().any(|x| x.name == cd.name) {
            return pg_err!(code::DUPLICATE_COLUMN, "column \"{}\" specified more than once", cd.name);
        }
        let ty = cd.type_name.resolve()?;
        if let Some(d) = &cd.default {
            // validate the default now, like transformColumnDefinition/cookDefault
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
            b.coerce_assign(e, &t, &cd.name, &ty)?;
        }
        columns.push(Column { name: cd.name.clone(), ty, not_null: cd.not_null, default: cd.default.clone(), serial: cd.serial });
    }
    let mut unique: Vec<UniqueConstraint> = Vec::new();
    let mut add = |cols: Vec<usize>, primary: bool, columns: &mut Vec<Column>| -> PgResult<()> {
        if primary && unique.iter().any(|u| u.primary) {
            return pg_err!("42P16", "multiple primary keys for table \"{}\" are not allowed", c.name);
        }
        let name = if primary {
            format!("{}_pkey", c.name)
        } else {
            let names: Vec<&str> = cols.iter().map(|&i| columns[i].name.as_str()).collect();
            format!("{}_{}_key", c.name, names.join("_"))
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
            add(vec![i], true, &mut columns)?;
        }
        if cd.unique {
            add(vec![i], false, &mut columns)?;
        }
    }
    for tc in &c.constraints {
        let (names, primary) = match tc {
            TableConstraint::PrimaryKey(n) => (n, true),
            TableConstraint::Unique(n) => (n, false),
        };
        let mut idx = Vec::new();
        for n in names {
            let i = columns
                .iter()
                .position(|x| &x.name == n)
                .ok_or_else(|| PgError::new(code::UNDEFINED_COLUMN, format!("column \"{n}\" named in key does not exist")))?;
            idx.push(i);
        }
        add(idx, primary, &mut columns)?;
    }
    let oid = cat.alloc_oid();
    let table = Table { name: c.name.clone(), oid, columns, rows: vec![], unique, sequences: BTreeMap::new() };
    cat.tables.insert(c.name.clone(), table);
    Ok(ExecResult::command("CREATE TABLE"))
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
fn eval_default(t: &Table, ci: usize, seqs: &mut BTreeMap<usize, i64>, info: &SessionInfo, cat: &Catalog) -> PgResult<Datum> {
    let col = &t.columns[ci];
    if col.serial {
        let v = seqs.entry(ci).or_insert(0);
        *v += 1;
        return crate::exec::make_int(*v, &col.ty).map_err(|_| {
            PgError::new("2200H", format!("nextval: reached maximum value of sequence \"{}_{}_seq\"", t.name, col.name))
        });
    }
    let Some(d) = &col.default else { return Ok(Datum::Null) };
    let mut b = Binder::new(cat, info, &[]);
    b.push_empty_scope("DEFAULT expressions");
    let (e, ty) = b.bind_scalar(d)?;
    let e = b.coerce_assign(e, &ty, &col.name, &col.ty)?;
    let ctx = ExecCtx::new(cat, &[], info);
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

fn format_row(row: &Row) -> String {
    row.iter().map(|d| d.to_text().unwrap_or_else(|| "null".into())).collect::<Vec<_>>().join(", ")
}

/// Unique / primary key check over the complete resulting set of rows
/// (btree unique index check, done in bulk).
fn check_unique(t: &Table, existing: &[&Row], new: &[Row]) -> PgResult<()> {
    for u in &t.unique {
        let mut seen: BTreeSet<KeyVec> = BTreeSet::new();
        let key = |r: &Row| -> Option<KeyVec> {
            let k: Vec<Datum> = u.columns.iter().map(|&i| r[i].clone()).collect();
            if k.iter().any(|d| d.is_null()) { None } else { Some(KeyVec(k)) }
        };
        for r in existing {
            if let Some(k) = key(r) {
                seen.insert(k);
            }
        }
        for r in new {
            if let Some(k) = key(r)
                && !seen.insert(k.clone()) {
                    let cols: Vec<&str> = u.columns.iter().map(|&i| t.columns[i].name.as_str()).collect();
                    return Err(PgError::new(
                        code::UNIQUE_VIOLATION,
                        format!("duplicate key value violates unique constraint \"{}\"", u.name),
                    )
                    .with_detail(format!("Key ({})=({}) already exists.", cols.join(", "), format_row(&k.0))));
                }
        }
    }
    Ok(())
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

fn returning_result(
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
    let (exprs, cols) = b.bind_target_list(items)?;
    let ctx = ExecCtx::new(cat, params, info);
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

fn insert(cat: &mut Catalog, info: &SessionInfo, i: &InsertStmt, params: &[Datum], param_types: &[Option<DataType>]) -> PgResult<ExecResult> {
    let t = cat.tables.get(&i.table).ok_or_else(|| PgError::new(code::UNDEFINED_TABLE, format!("relation \"{}\" does not exist", i.table)))?;
    let targets = insert_targets(t, &i.columns)?;
    let mut seqs = t.sequences.clone();
    let mut new_rows: Vec<Row> = Vec::new();

    // Build the source rows as (target index -> value or DEFAULT)
    let source: Vec<Vec<Option<Datum>>> = match &i.source {
        InsertSource::DefaultValues => vec![vec![]],
        InsertSource::Values(rows) => {
            let mut b = Binder::new(cat, info, param_types);
            b.push_empty_scope("VALUES");
            let ctx = ExecCtx::new(cat, params, info);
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
                    let x = b.coerce_assign(x, &ty, &col.name, &col.ty)?;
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
            // assignment casts for each output column
            let mut casts: Vec<BExpr> = Vec::new();
            for (k, oc) in q.columns.iter().enumerate() {
                let col = &t.columns[targets[k]];
                casts.push(b.coerce_assign(BExpr::Column(k), &oc.ty, &col.name, &col.ty)?);
            }
            let ctx = ExecCtx::new(cat, params, info);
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

    for vals in source {
        let mut row: Row = vec![Datum::Null; t.columns.len()];
        let mut provided = vec![false; t.columns.len()];
        for (k, v) in vals.into_iter().enumerate() {
            if let Some(d) = v {
                row[targets[k]] = d;
                provided[targets[k]] = true;
            }
        }
        for ci in 0..t.columns.len() {
            if !provided[ci] {
                row[ci] = eval_default(t, ci, &mut seqs, info, cat)?;
            }
        }
        check_not_null(t, &row)?;
        new_rows.push(row);
    }
    let existing: Vec<&Row> = t.rows.iter().collect();
    check_unique(t, &existing, &new_rows)?;
    let n = new_rows.len();
    let res = returning_result(cat, info, t, None, &i.returning, &new_rows, params, param_types, format!("INSERT 0 {n}"))?;
    let t = cat.tables.get_mut(&i.table).unwrap();
    t.sequences = seqs;
    t.rows.extend(new_rows);
    Ok(res)
}

fn matching_rows(cat: &Catalog, info: &SessionInfo, t: &Table, alias: Option<&str>, w: &Option<Expr>, params: &[Datum], param_types: &[Option<DataType>]) -> PgResult<Vec<usize>> {
    let Some(w) = w else { return Ok((0..t.rows.len()).collect()) };
    let mut b = Binder::new(cat, info, param_types);
    b.push_table_scope(t, alias);
    let q = b.bind_bool(w, "WHERE")?;
    let ctx = ExecCtx::new(cat, params, info);
    let mut out = Vec::new();
    for (i, r) in t.rows.iter().enumerate() {
        if eval(&q, r, &ctx, None)? == Datum::Bool(true) {
            out.push(i);
        }
    }
    Ok(out)
}

fn update(cat: &mut Catalog, info: &SessionInfo, u: &UpdateStmt, params: &[Datum], param_types: &[Option<DataType>]) -> PgResult<ExecResult> {
    let t = cat.tables.get(&u.table).ok_or_else(|| PgError::new(code::UNDEFINED_TABLE, format!("relation \"{}\" does not exist", u.table)))?;
    let targets = matching_rows(cat, info, t, u.alias.as_deref(), &u.where_clause, params, param_types)?;
    let mut seqs = t.sequences.clone();
    let mut b = Binder::new(cat, info, param_types);
    b.push_table_scope(t, u.alias.as_deref());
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
        assigns.push((ci, Some(b.coerce_assign(x, &ty, c, &t.columns[ci].ty)?)));
    }
    let ctx = ExecCtx::new(cat, params, info);
    let mut new_rows = Vec::new();
    for &ri in &targets {
        let old = &t.rows[ri];
        let mut row = old.clone();
        for (ci, e) in &assigns {
            row[*ci] = match e {
                Some(e) => eval(e, old, &ctx, None)?,
                None => eval_default(t, *ci, &mut seqs, info, cat)?,
            };
        }
        check_not_null(t, &row)?;
        new_rows.push(row);
    }
    let set: BTreeSet<usize> = targets.iter().copied().collect();
    let untouched: Vec<&Row> = t.rows.iter().enumerate().filter(|(i, _)| !set.contains(i)).map(|(_, r)| r).collect();
    check_unique(t, &untouched, &new_rows)?;
    let n = new_rows.len();
    let res = returning_result(cat, info, t, u.alias.as_deref(), &u.returning, &new_rows, params, param_types, format!("UPDATE {n}"))?;
    let t = cat.tables.get_mut(&u.table).unwrap();
    t.sequences = seqs;
    for (ri, row) in targets.into_iter().zip(new_rows) {
        t.rows[ri] = row;
    }
    Ok(res)
}

fn delete(cat: &mut Catalog, info: &SessionInfo, d: &DeleteStmt, params: &[Datum], param_types: &[Option<DataType>]) -> PgResult<ExecResult> {
    let t = cat.tables.get(&d.table).ok_or_else(|| PgError::new(code::UNDEFINED_TABLE, format!("relation \"{}\" does not exist", d.table)))?;
    let targets = matching_rows(cat, info, t, d.alias.as_deref(), &d.where_clause, params, param_types)?;
    let old: Vec<Row> = targets.iter().map(|&i| t.rows[i].clone()).collect();
    let n = old.len();
    let res = returning_result(cat, info, t, d.alias.as_deref(), &d.returning, &old, params, param_types, format!("DELETE {n}"))?;
    let set: BTreeSet<usize> = targets.into_iter().collect();
    let t = cat.tables.get_mut(&d.table).unwrap();
    let mut i = 0;
    t.rows.retain(|_| {
        let keep = !set.contains(&i);
        i += 1;
        keep
    });
    Ok(res)
}
