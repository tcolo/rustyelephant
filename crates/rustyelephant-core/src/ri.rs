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

use crate::analyze::Binder;
use crate::ast::FkAction;
use crate::catalog::{Catalog, ForeignKey, Row, Table};
use crate::error::{PgError, PgResult, code};
use crate::exec::{ExecCtx, eval};
use crate::plan::BExpr;
use crate::storage::{Storage, Txn};
use crate::types::{DataType, Datum, cast_datum, compare_datums};
use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet, HashMap};

// ----------------------------------------------------------------------
// CHECK constraints
// ----------------------------------------------------------------------

/// The table's enforced CHECK constraints, bound, in name order (the order
/// RelationBuildTupleDesc() sorts them in)
pub fn compile_checks(cat: &Catalog, info: &crate::analyze::SessionInfo, t: &Table) -> PgResult<Vec<(String, BExpr)>> {
    let mut out = Vec::new();
    if t.checks.is_empty() {
        return Ok(out);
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
    out.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(out)
}

/// ExecConstraints(): a row's CHECK constraints (NULL passes)
pub fn check_row(t: &Table, checks: &[(String, BExpr)], row: &Row, ctx: &ExecCtx) -> PgResult<()> {
    for (name, e) in checks {
        if eval(e, row, ctx, None)? == Datum::Bool(false) {
            return Err(PgError::new(code::CHECK_VIOLATION, format!("new row for relation \"{}\" violates check constraint \"{name}\"", t.name))
                .with_constraint(&t.name, name)
                .with_detail(format!("Failing row contains ({}).", format_row(row))));
        }
    }
    Ok(())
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
                Expr::InSubquery { .. } | Expr::AnyAllSubquery { .. } => found = Some(x.location()),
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
    Unreferenced { table: String, fk: String, key: Vec<Datum> },
}

impl Pending {
    fn fk_name(&self) -> &str {
        match self {
            Pending::Present { fk, .. } | Pending::Unreferenced { fk, .. } => fk,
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
    pub collect: Option<Vec<(String, Vec<Event>)>>,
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
        if !fk.deferrable {
            return false;
        }
        if let Some(v) = self.named.get(&fk.name) {
            return *v;
        }
        self.all.unwrap_or(fk.deferred)
    }

    /// SET CONSTRAINTS ... IMMEDIATE: the queued checks that are no longer
    /// deferred
    pub fn take_immediate(&mut self, cat: &Catalog) -> Vec<Pending> {
        let mut now = Vec::new();
        let mut keep = Vec::new();
        for p in std::mem::take(&mut self.deferred) {
            let fk = find_fk(cat, &p);
            if fk.is_some_and(|fk| !self.is_deferred(fk)) {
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
    };
    cat.tables.get(table)?.fkeys.iter().find(|f| f.name == p.fk_name())
}

// ----------------------------------------------------------------------
// Row events
// ----------------------------------------------------------------------

#[derive(Debug)]
pub enum Event {
    Insert(Row),
    Update(Row, Row),
    Delete(Row),
}

pub struct RiCtx<'a> {
    storage: &'a Storage,
    txn: &'a Txn,
    cat: &'a Catalog,
    info: &'a crate::analyze::SessionInfo,
    state: &'a mut RiState,
    immediate: Vec<Pending>,
}

impl<'a> RiCtx<'a> {
    pub fn new(storage: &'a Storage, txn: &'a Txn, cat: &'a Catalog, info: &'a crate::analyze::SessionInfo, state: &'a mut RiState) -> Self {
        RiCtx { storage, txn, cat, info, state, immediate: Vec::new() }
    }
}

/// The end of a DML statement on `t`: run its RI actions and checks
pub fn after_statement(ctx: &mut RiCtx, t: &Table, events: Vec<Event>) -> PgResult<()> {
    if events.is_empty() {
        return Ok(());
    }
    if let Some(c) = &mut ctx.state.collect {
        c.push((t.name.clone(), events));
        return Ok(());
    }
    let (storage, txn) = (ctx.storage, ctx.txn);
    storage.with_changes(txn, || {
        process(ctx, t, &events)?;
        let pend = std::mem::take(&mut ctx.immediate);
        evaluate(storage, txn, ctx.cat, &pend)
    })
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

fn names(t: &Table, cols: &[usize]) -> String {
    cols.iter().map(|&c| t.columns[c].name.as_str()).collect::<Vec<_>>().join(", ")
}

fn process(ctx: &mut RiCtx, t: &Table, events: &[Event]) -> PgResult<()> {
    let cat = ctx.cat;
    // the referenced side: actions for keys that went away or changed
    for (c, fk) in cat.referencing(&t.name) {
        if !fk.enforced {
            continue;
        }
        let Some((_, pcols)) = ref_columns(cat, fk) else { continue };
        // (old key, new key for an update)
        let mut affected: Vec<(Vec<Datum>, Option<Vec<Datum>>)> = Vec::new();
        for ev in events {
            match ev {
                Event::Delete(old) => {
                    let k = key_of(old, &pcols);
                    if !k.iter().any(|d| d.is_null()) {
                        affected.push((k, None));
                    }
                }
                Event::Update(old, new) => {
                    let (ok, nk) = (key_of(old, &pcols), key_of(new, &pcols));
                    if !same(&ok, &nk) && !ok.iter().any(|d| d.is_null()) {
                        affected.push((ok, Some(nk)));
                    }
                }
                Event::Insert(_) => {}
            }
        }
        if affected.is_empty() {
            continue;
        }
        let is_update = affected[0].1.is_some();
        let action = if is_update { fk.on_update } else { fk.on_delete };
        if action == FkAction::NoAction {
            for (k, _) in affected {
                let p = Pending::Unreferenced { table: c.name.clone(), fk: fk.name.clone(), key: k };
                if ctx.state.is_deferred(fk) {
                    ctx.state.deferred.push(p);
                } else {
                    ctx.immediate.push(p);
                }
            }
            continue;
        }
        // the referencing rows, by affected key
        let ptypes = types(t, &pcols);
        let ctypes = types(c, &fk.columns);
        let index: BTreeMap<KeyVec, usize> = affected.iter().enumerate().map(|(i, (k, _))| (KeyVec(cmp_key(k, &ptypes, &ptypes).unwrap_or_default()), i)).collect();
        // rows committed since our snapshot count too: writing them below
        // fails with a serialization error, as the crosscheck snapshot does
        let mut hits: Vec<(usize, Vec<Datum>, Row)> = Vec::new();
        let mut doubtful = None;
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
            }
        }
        if hits.is_empty() {
            // someone is deleting the last references: wait for the outcome
            if let Some(x) = doubtful {
                return Err(Storage::wait_error(ctx.txn, x));
            }
            continue;
        }
        match action {
            FkAction::NoAction => unreachable!(),
            FkAction::Restrict => {
                let first = hits.iter().map(|(i, _, _)| *i).min().unwrap();
                let k = &affected[first].0;
                return Err(PgError::new(
                    "23001",
                    format!("update or delete on table \"{}\" violates RESTRICT setting of foreign key constraint \"{}\" on table \"{}\"", t.name, fk.name, c.name),
                )
                .with_detail(format!("Key ({})=({}) is referenced from table \"{}\".", names(t, &pcols), format_row(k), c.name)));
            }
            FkAction::Cascade if !is_update => {
                // RI_FKey_cascade_del
                let targets: Vec<(Vec<Datum>, Row)> = hits.into_iter().map(|(_, k, r)| (k, r)).collect();
                let sql = format!("DELETE FROM ONLY \"public\".{} WHERE {}", qname(&c.name), where_clause(c, &fk.columns, 1));
                // errors of the statement itself carry its text; the RI
                // triggers it queues fire afterwards
                let deleted = crate::engine::write_delete(ctx.storage, ctx.txn, c, targets, &mut Vec::new()).map_err(|e| sql_context(e, &sql))?;
                let evs: Vec<Event> = deleted.into_iter().map(Event::Delete).collect();
                process(ctx, c, &evs)?;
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
                let sql = format!("UPDATE ONLY \"public\".{} SET {} WHERE {}", qname(&c.name), sets.join(", "), where_clause(c, &fk.columns, first));
                let pairs = apply_update(ctx, c, changes).map_err(|e| sql_context(e, &sql))?;
                let evs: Vec<Event> = pairs.into_iter().map(|(o, n)| Event::Update(o, n)).collect();
                process(ctx, c, &evs)?;
            }
        }
    }
    // the referencing side: new keys must be present
    for fk in t.fkeys.iter().filter(|f| f.enforced) {
        for ev in events {
            let new = match ev {
                Event::Insert(new) => new,
                Event::Update(old, new) if !same(&key_of(old, &fk.columns), &key_of(new, &fk.columns)) => new,
                _ => continue,
            };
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
                ctx.state.deferred.push(p);
            } else {
                ctx.immediate.push(p);
            }
        }
    }
    Ok(())
}

fn qname(n: &str) -> String {
    format!("\"{}\"", n.replace('"', "\"\""))
}

/// ri_GenerateQual(): $n OPERATOR(pg_catalog.=) "col" AND ...
fn where_clause(t: &Table, cols: &[usize], first: usize) -> String {
    cols.iter().enumerate().map(|(j, &c)| format!("${} OPERATOR(pg_catalog.=) {}", first + j, qname(&t.columns[c].name))).collect::<Vec<_>>().join(" AND ")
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
fn apply_update(ctx: &mut RiCtx, t: &Table, changes: Vec<(Vec<Datum>, Row, Row)>) -> PgResult<Vec<(Row, Row)>> {
    let checks = compile_checks(ctx.cat, ctx.info, t)?;
    {
        let rows = crate::engine::TxnRows::new(ctx.storage, ctx.txn, ctx.cat);
        let ectx = ExecCtx::new(ctx.cat, &rows, &[], ctx.info);
        for (_, _, new) in &changes {
            crate::engine::check_not_null(t, new)?;
            check_row(t, &checks, new, &ectx)?;
        }
    }
    crate::engine::write_update(ctx.storage, ctx.txn, t, &changes, &mut Vec::new())
}

/// Key sets of tables, built once per evaluation
struct KeySets<'s> {
    storage: &'s Storage,
    /// key values -> the row's storage key, under the snapshot
    sets: HashMap<(u32, Vec<usize>, String), BTreeMap<KeyVec, Vec<Datum>>>,
    /// key values as of the latest commit -> the running transaction that
    /// has deleted every row with them, if any
    latest: HashMap<(u32, Vec<usize>, String), BTreeMap<KeyVec, Option<u64>>>,
}

impl KeySets<'_> {
    fn new(storage: &Storage) -> KeySets<'_> {
        KeySets { storage, sets: HashMap::new(), latest: HashMap::new() }
    }

    fn get(&mut self, txn: &Txn, t: &Table, cols: &[usize], pk: &[&DataType]) -> PgResult<&BTreeMap<KeyVec, Vec<Datum>>> {
        let id = (t.oid, cols.to_vec(), format!("{pk:?}"));
        if !self.sets.contains_key(&id) {
            let from = types(t, cols);
            let mut set = BTreeMap::new();
            for (key, row) in self.storage.scan(txn, t.oid)? {
                let k = key_of(&row, cols);
                if k.iter().any(|d| d.is_null()) {
                    continue;
                }
                if let Some(c) = cmp_key(&k, &from, pk) {
                    set.insert(KeyVec(c), key);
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
pub fn evaluate(storage: &Storage, txn: &Txn, cat: &Catalog, pend: &[Pending]) -> PgResult<()> {
    if pend.is_empty() {
        return Ok(());
    }
    let mut ks = KeySets::new(storage);
    let mut locked: BTreeSet<(u32, Vec<usize>, KeyVec)> = BTreeSet::new();
    for p in pend {
        let Some(fk) = find_fk(cat, p) else { continue };
        let Some((pt, pcols)) = ref_columns(cat, fk) else { continue };
        let ptypes = types(pt, &pcols);
        match p {
            Pending::Present { table, key, .. } => {
                let c = &cat.tables[table];
                let ctypes = types(c, &fk.columns);
                // the referencing row is still there (RI_FKey_check skips
                // rows deleted since)
                let own = cmp_key(key, &ctypes, &ctypes).unwrap_or_default();
                if !ks.get(txn, c, &fk.columns, &ctypes)?.contains_key(&KeyVec(own)) {
                    continue;
                }
                let present = match cmp_key(key, &ctypes, &ptypes) {
                    Some(k) => ks.get(txn, pt, &pcols, &ptypes)?.get(&KeyVec(k)).cloned(),
                    None => None,
                };
                let Some(row_key) = present else {
                    return Err(PgError::new(code::FOREIGN_KEY_VIOLATION, format!("insert or update on table \"{}\" violates foreign key constraint \"{}\"", c.name, fk.name))
                        .with_constraint(&c.name, &fk.name)
                        .with_detail(format!("Key ({})=({}) is not present in table \"{}\".", names(c, &fk.columns), format_row(key), pt.name)));
                };
                if locked.insert((pt.oid, pcols.clone(), KeyVec(row_key.clone()))) {
                    storage.lock_key_share(txn, pt.oid, &row_key, &pcols)?;
                }
            }
            Pending::Unreferenced { table, key, .. } => {
                let c = &cat.tables[table];
                let k = KeyVec(cmp_key(key, &ptypes, &ptypes).unwrap_or_default());
                // ri_Check_Pk_Match(): another row has the key now
                if ks.get(txn, pt, &pcols, &ptypes)?.contains_key(&k) {
                    continue;
                }
                let referenced = ks.get_latest(txn, c, &fk.columns, &ptypes)?.get(&k).copied();
                if let Some(Some(deleter)) = referenced {
                    return Err(Storage::wait_error(txn, deleter));
                }
                if referenced.is_some() {
                    return Err(PgError::new(
                        code::FOREIGN_KEY_VIOLATION,
                        format!("update or delete on table \"{}\" violates foreign key constraint \"{}\" on table \"{}\"", pt.name, fk.name, c.name),
                    )
                    .with_constraint(&c.name, &fk.name)
                    .with_detail(format!("Key ({})=({}) is still referenced from table \"{}\".", names(pt, &pcols), format_row(key), c.name)));
                }
            }
        }
    }
    Ok(())
}

/// RI_Initial_Check(): ALTER TABLE ... ADD FOREIGN KEY / VALIDATE
/// CONSTRAINT over the existing rows
pub fn initial_check(storage: &Storage, txn: &Txn, cat: &Catalog, c: &Table, fk: &ForeignKey) -> PgResult<()> {
    let Some((pt, pcols)) = ref_columns(cat, fk) else { return Ok(()) };
    let ptypes = types(pt, &pcols);
    let ctypes = types(c, &fk.columns);
    let mut ks = KeySets::new(storage);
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
        let present = match cmp_key(&k, &ctypes, &ptypes) {
            Some(x) => ks.get(txn, pt, &pcols, &ptypes)?.contains_key(&KeyVec(x)),
            None => false,
        };
        if !present {
            return Err(PgError::new(code::FOREIGN_KEY_VIOLATION, format!("insert or update on table \"{}\" violates foreign key constraint \"{}\"", c.name, fk.name))
                        .with_constraint(&c.name, &fk.name)
                .with_detail(format!("Key ({})=({}) is not present in table \"{}\".", names(c, &fk.columns), format_row(&k), pt.name)));
        }
    }
    Ok(())
}
