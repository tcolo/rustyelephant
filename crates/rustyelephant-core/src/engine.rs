//! Sessions, transactions, utility commands and DML.
//! Roughly tcop/postgres.c + tcop/utility.c + executor/nodeModifyTable.c +
//! access/transam/xact.c, running on the OrioleDB-style storage engine.
//!
//! At READ COMMITTED every statement has a snapshot of its own; from
//! REPEATABLE READ on, the transaction's first query takes the only one. A
//! write that hits a row locked by a running transaction rolls the
//! statement back to its start, waits for that transaction, and runs it
//! again. If a committed change is newer than the snapshot, a READ
//! COMMITTED statement (or a single statement outside a block) runs again
//! with a new one, and others fail with a serialization error (40001).
//!
//! Portions Copyright (c) 1996-2026, PostgreSQL Global Development Group
//! Portions Copyright (c) 1994, Regents of the University of California

use crate::tsearch::objects::Class as TsClass;
use crate::names;
use crate::analyze::{Binder, SessionInfo};
use crate::ast::*;
use crate::indexing::{self, By};
use crate::catalog::{Catalog, Column, Index, Row, Table, UniqueConstraint, EXPR};
use crate::error::{PgError, PgResult, code};
use crate::conflict::SetTo;
use crate::rewrite::{Access, Command, Given, InsertItem, Target, TargetRel};
use crate::exec::{ExecCtx, RowSource, eval, exec_query};
use crate::pg_err;
use crate::plan::{BExpr, OutputColumn, Query};
use crate::plancache::{Ready, Kept};
use crate::optimizer::{self, Settings};
use crate::ast::TriggerTiming;
use crate::ri::{Batch, Event, RiCtx, after_statement};
use crate::trigger::{Changed, Firing, Op};
use crate::storage::{self, Op as WriteOp, Outcome, LockMode, LockStrength, CATALOG_TREE, CTID_SEQ, KeyRange, Options, Storage, Txn, WAIT_SQLSTATE, Write, WriteMode};
use crate::types::{DataType, Datum, compare_datums};
use std::cell::{Cell, RefCell};
use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::Path;
use std::sync::{Arc, Mutex};

/// The database: storage engine plus a cache of parsed table definitions.
pub struct Database {
    pub storage: Arc<Storage>,
    pub name: String,
    /// default TimeZone for new sessions
    pub default_timezone: Mutex<String>,
    /// oid -> (definition SQL, parsed table)
    table_cache: Mutex<HashMap<u32, (String, Arc<Table>)>>,
    /// the tables with their indexes, and what was stored about these
    full_cache: Mutex<HashMap<u32, (Arc<Table>, Vec<StoredIndex>, Arc<Table>)>>,
    /// the row types of tables and views, and what they were made of
    row_types: Mutex<HashMap<u32, (RowTypeOf, Arc<crate::pgtype::UserType>)>>,
    view_cache: Mutex<HashMap<u32, (String, Arc<crate::catalog::View>)>>,
    /// the definitions of indexes and sequences
    parsed: Mutex<HashMap<u32, (String, Arc<Statement>)>>,
    function_cache: Mutex<HashMap<u32, (String, Arc<crate::functions::Function>)>>,
    /// the committed catalog that was read last, with its version
    /// (Storage::version) and the functions the resolver looks up
    #[allow(clippy::type_complexity)]
    shared_catalog: Mutex<Option<(u64, Arc<Catalog>, Arc<Vec<crate::pgcat::UserProc>>)>>,
    /// what was read and changed (pg_stat_*)
    pub stats: crate::stats::Stats,
    /// the numbers of the sessions' temporary schemas
    slots: Mutex<BTreeSet<u32>>,
    /// unreadable catalog entries already logged
    reported_broken: Mutex<std::collections::HashSet<u32>>,
}

impl Database {
    /// In-memory database (nothing is written to disk).
    pub fn new(name: &str) -> Arc<Database> {
        Self::open(name, None, Options::default()).expect("in-memory storage")
    }

    /// Open or initialize a data directory.
    pub fn open(name: &str, dir: Option<&Path>, opts: Options) -> PgResult<Arc<Database>> {
        if let Some(d) = dir {
            crate::tsearch::files::set_directory(d);
        }
        let storage = Arc::new(Storage::open(dir, opts)?);
        let db = Arc::new(Database { stats: Default::default(), slots: Default::default(), storage, name: name.to_string(), default_timezone: Mutex::new("UTC".into()), table_cache: Mutex::new(HashMap::new()), full_cache: Default::default(), row_types: Default::default(), view_cache: Default::default(), parsed: Default::default(), function_cache: Mutex::new(HashMap::new()), shared_catalog: Mutex::new(None), reported_broken: Mutex::new(Default::default()) });
        let kept = db.kept_counters();
        // RemoveTempRelations(): what sessions left that did not end well
        let mut s = Session::new(db.clone(), "postgres");
        let left: Vec<String> = s.with_read_txn(|db, txn, info| Ok(db.catalog(txn, info)?.schemas.keys().filter(|n| names::is_temp(n)).cloned().collect()))?;
        if !left.is_empty() {
            s.drop_schemas(left)?;
        }
        s.with_read_txn(|db, txn, info| {
            crate::tablespace::settle(&db.storage, &*db.catalog(txn, info)?);
            Ok(())
        })?;
        drop(s);
        db.stats.begin(kept, db.storage.stats().counters());
        Ok(db)
    }

    /// The server ends in good order, after its sessions
    /// (ShutdownXLOG(), pgstat_before_server_shutdown())
    pub fn close(self: &Arc<Database>) -> PgResult<()> {
        let mut s = Session::new(self.clone(), "postgres");
        // (nothing of what is gone is kept)
        let r = s.with_read_txn(|db, txn, info| {
            let cat = db.catalog(txn, info)?;
            db.stats.forget(|o| crate::stats::exists(&cat, o));
            Ok(())
        });
        drop(s);
        if let Err(e) = r {
            eprintln!("LOG:  the statistics of dropped objects are kept: {}", e.message);
        }
        self.storage.checkpoint()?;
        self.keep_counters();
        Ok(())
    }

    /// The number of a new session's temporary schema
    fn free_slot(&self) -> u32 {
        let mut s = self.slots.lock().unwrap_or_else(|e| e.into_inner());
        let n = (0..).find(|n| !s.contains(n)).expect("a free number");
        s.insert(n);
        n
    }

    /// The catalog as visible to `txn` (read from the catalog tree).
    /// Rows: [name, oid, definition SQL, kind]; kind is "table", "index" or
    /// "constraint" (an index backing a UNIQUE constraint). Catalogs written
    /// before indexes existed have no kind column: those rows are tables.
    pub(crate) fn catalog(&self, txn: &Txn, info: &SessionInfo) -> PgResult<Arc<Catalog>> {
        self.catalog_and_version(txn, info).map(|c| c.0)
    }

    /// The same, and the number of its state, unless it has changes of the
    /// transaction
    fn catalog_and_version(&self, txn: &Txn, info: &SessionInfo) -> PgResult<(Arc<Catalog>, Option<u64>)> {
        // most statements see the same catalog as the one before
        let version = self.storage.version(txn, CATALOG_TREE);
        let shared = self.shared_catalog.lock().unwrap_or_else(|e| e.into_inner()).clone();
        if let Some((v, cat, procs)) = shared {
            if version == Some(v) {
                names::enter(&cat, info);
                crate::syscat::enter(&cat);
                crate::pgtype::enter(cat.types.clone());
                crate::pgcat::set_user_procs(procs);
                crate::pgcat::set_user_opers(cat.operators.clone());
                crate::pgcat::set_user_casts(cat.casts.clone());
                crate::opclasscmds::set_user_classes(cat.opclasses.clone());
                crate::tsearch::objects::set_user_objects(cat.tsearch.clone());
                return Ok((cat, version));
            }
        }
        let (mut cat, procs) = self.read_catalog(txn, info)?;
        cat.twins = Arc::new(names::find_twins(&cat));
        names::enter(&cat, info);
        let cat = Arc::new(cat);
        crate::syscat::enter(&cat);
        if let Some(v) = version {
            *self.shared_catalog.lock().unwrap_or_else(|e| e.into_inner()) = Some((v, cat.clone(), procs));
        }
        Ok((cat, version))
    }

    /// The catalog, if others have changed it since `now` was read
    pub(crate) fn newer_catalog(&self, txn: &Txn, info: &SessionInfo, now: &Catalog) -> PgResult<Option<Arc<Catalog>>> {
        let Some(version) = self.storage.version(txn, CATALOG_TREE) else { return Ok(None) };
        if matches!(&*self.shared_catalog.lock().unwrap_or_else(|e| e.into_inner()), Some((v, cat, _)) if *v == version && std::ptr::eq(&**cat, now)) {
            return Ok(None);
        }
        self.catalog(txn, info).map(Some)
    }

    /// The labels that this transaction gave to enums that were there before
    /// it: they cannot be used until it commits (EnumUncommitted())
    fn mark_new_labels(&self, txn: &Txn, own: &[(u32, &str)], types: &mut crate::pgtype::Types) -> PgResult<()> {
        if self.storage.version(txn, CATALOG_TREE).is_some() || !types.has_enums() {
            return Ok(());
        }
        for r in self.storage.scan_others(CATALOG_TREE)? {
            if let [_, Datum::Int8(oid), Datum::Text(text), Datum::Text(kind), ..] = r.as_slice()
                && kind == "type"
                && !own.iter().any(|o| o.0 == *oid as u32 && o.1 == text)
            {
                types.mark_new(*oid as u32, text);
            }
        }
        Ok(())
    }

    fn read_catalog(&self, txn: &Txn, info: &SessionInfo) -> PgResult<(Catalog, Arc<Vec<crate::pgcat::UserProc>>)> {
        let rows = self.storage.scan(txn, CATALOG_TREE)?;
        let mut cat = Catalog::new();
        cat.storage = crate::catalog::StorageRef(Some(self.storage.clone()));
        let mut cache = self.table_cache.lock().unwrap_or_else(|e| e.into_inner());
        let mut views = self.view_cache.lock().unwrap_or_else(|e| e.into_inner());
        let mut parsed = self.parsed.lock().unwrap_or_else(|e| e.into_inner());
        let mut parse = |oid: u32, sql: &str| -> PgResult<Option<Arc<Statement>>> {
            if let Some((s, p)) = parsed.get(&oid)
                && s == sql
            {
                return Ok(Some(p.clone()));
            }
            let p = crate::parser::parse(sql)?.into_iter().next().map(Arc::new);
            if let Some(p) = &p {
                parsed.insert(oid, (sql.to_string(), p.clone()));
            }
            Ok(p)
        };
        let mut index_rows = Vec::new();
        let mut triggers: Vec<crate::trigger::Trigger> = Vec::new();
        let mut rules: Vec<crate::rules::Rule> = Vec::new();
        let mut security: BTreeMap<u32, crate::policy::RowSecurity> = BTreeMap::new();
        let mut stats: BTreeMap<u32, Vec<Row>> = BTreeMap::new();
        // types before what is defined with them. (An older version's
        // functions name the row types of relations by the relations' names)
        let of_kind = |r: &Row, what: &[&str]| match r.as_slice() {
            [Datum::Text(name), Datum::Int8(oid), Datum::Text(text), Datum::Text(kind), ..] if what.contains(&kind.as_str()) => Some((name.clone(), *oid as u32, text.clone())),
            _ => None,
        };
        let own: Vec<_> = rows.iter().filter_map(|(_, r)| of_kind(r, &["type"])).collect();
        let relations: Vec<_> = rows.iter().filter_map(|(_, r)| of_kind(r, &["table", "view"])).collect();
        let own: Vec<(u32, &str)> = own.iter().map(|(_, oid, text)| (*oid, text.as_str())).collect();
        let mut report = |oid: u32, e: &PgError| {
            if self.reported_broken.lock().unwrap_or_else(|e| e.into_inner()).insert(oid) {
                eprintln!("catalog: the definition of a type (oid {oid}) cannot be read: {}", e.message);
            }
        };
        let mut sec = crate::acl::Security::default();
        for (_, r) in &rows {
            if let [_, Datum::Int8(oid), Datum::Text(text), Datum::Text(kind), ..] = r.as_slice()
                && crate::roles::is_ours(kind)
                && !crate::roles::load(&mut sec, *oid as u32, kind, text)
            {
                eprintln!("catalog: a row about roles and privileges (kind {kind}, oid {oid}) cannot be read");
            }
        }
        crate::roles::finish(&mut sec);
        sec.database = self.name.clone();
        cat.sec = Arc::new(sec);
        let mut types = crate::pgtype::load(&own, &mut report);
        self.mark_new_labels(txn, &own, &mut types)?;
        for (name, oid, _) in &relations {
            types.add(crate::pgtype::of_relation(*oid, name, vec![], vec![]));
        }
        crate::pgtype::enter(Arc::new(types.clone()));
        // functions first: other definitions call them
        for (_, r) in &rows {
            let (Some(Datum::Int8(oid)), Some(Datum::Text(sql)), Some(Datum::Text(kind))) = (r.get(1), r.get(2), r.get(3)) else { continue };
            if kind != "function" {
                continue;
            }
            let oid = *oid as u32;
            let mut cache = self.function_cache.lock().unwrap_or_else(|e| e.into_inner());
            let f = match cache.get(&oid) {
                Some((s, f)) if s == sql => f.clone(),
                _ => match crate::functions::load(oid, sql) {
                    Ok(f) => {
                        let f = Arc::new(f);
                        cache.insert(oid, (sql.clone(), f.clone()));
                        f
                    }
                    Err(e) => {
                        if self.reported_broken.lock().unwrap_or_else(|e| e.into_inner()).insert(oid) {
                            eprintln!("catalog: the definition of a function (oid {oid}) cannot be read: {}; stored as: {sql}", e.message);
                        }
                        continue;
                    }
                },
            };
            cat.functions.insert(oid, f);
        }
        let procs = Arc::new(crate::functions::visible_procs(&cat));
        crate::pgcat::set_user_procs(procs.clone());
        let opers = rows.iter().filter_map(|(_, r)| of_kind(r, &["operator"])).filter_map(|(_, oid, text)| {
            let o = crate::operatorcmds::load(oid, &text);
            if o.is_none() {
                eprintln!("catalog: the definition of an operator (oid {oid}) cannot be read; stored as: {text}");
            }
            o
        });
        let mut opers: Vec<_> = opers.collect();
        opers.sort_by_key(|o| o.row.oid);
        cat.operators = Arc::new(opers);
        let casts = rows.iter().filter_map(|(_, r)| of_kind(r, &["cast"])).filter_map(|(_, oid, text)| {
            let c = crate::castcmds::load(oid, &text);
            if c.is_none() {
                eprintln!("catalog: the definition of a cast (oid {oid}) cannot be read; stored as: {text}");
            }
            c
        });
        let mut casts: Vec<_> = casts.collect();
        casts.sort_by_key(|c| c.oid);
        cat.casts = Arc::new(casts);
        crate::pgcat::set_user_casts(cat.casts.clone());
        crate::pgcat::set_user_opers(cat.operators.clone());
        let mut classes = crate::opclasscmds::Classes::default();
        for (_, r) in &rows {
            if let Some(Datum::Text(kind)) = r.get(3)
                && matches!(kind.as_str(), "opclass" | "opfamily" | "opmember")
                && let Some((_, oid, text)) = of_kind(r, &[kind.as_str()])
                && !crate::opclasscmds::load(&mut classes, oid, kind, &text)
            {
                eprintln!("catalog: the definition of an operator class or family (oid {oid}) cannot be read; stored as: {text}");
            }
        }
        cat.opclasses = Arc::new(classes);
        crate::opclasscmds::set_user_classes(cat.opclasses.clone());
        let mut tsearch = vec![];
        for (_, r) in &rows {
            if let Some(Datum::Text(kind)) = r.get(3)
                && crate::tsearch::objects::is_ours(kind)
                && let Some((_, oid, text)) = of_kind(r, &[kind.as_str()])
            {
                match crate::tsearch::objects::load(oid, kind, &text) {
                    Some(o) => tsearch.push(o),
                    None => eprintln!("catalog: the definition of a text search object (oid {oid}) cannot be read; stored as: {text}"),
                }
            }
        }
        tsearch.sort_by_key(|o| o.oid);
        cat.tsearch = Arc::new(tsearch);
        crate::tsearch::objects::set_user_objects(cat.tsearch.clone());
        let schemas: Vec<(String, u32, String)> = rows
            .iter()
            .filter_map(|(_, r)| match r.as_slice() {
                [Datum::Text(name), Datum::Int8(oid), Datum::Text(text), Datum::Text(kind), ..] if kind == "schema" => Some((name.clone(), *oid as u32, text.clone())),
                _ => None,
            })
            .collect();
        if !schemas.is_empty() {
            cat.schemas = crate::schema::load(&schemas);
        }
        for (_, r) in rows {
            let (Some(Datum::Text(name)), Some(Datum::Int8(oid)), Some(Datum::Text(sql))) = (r.first(), r.get(1), r.get(2)) else {
                return pg_err!("XX001", "corrupt catalog row");
            };
            let kind = match r.get(3) {
                Some(Datum::Text(k)) => k.clone(),
                _ => "table".to_string(),
            };
            let oid = *oid as u32;
            if matches!(kind.as_str(), "function" | "type" | "operator" | "cast" | "opclass" | "opfamily" | "opmember") || crate::roles::is_ours(&kind) || crate::tsearch::objects::is_ours(&kind) {
                continue;
            }
            if kind == "view" {
                let known = views.get(&oid).filter(|v| v.0 == *sql && v.1.name == *name).map(|v| v.1.clone());
                match known.map_or_else(|| crate::views::load(name, oid, sql).map(Arc::new), Ok) {
                    Ok(v) => {
                        if views.get(&oid).is_none_or(|x| x.0 != *sql || x.1.name != *name) {
                            views.insert(oid, (sql.clone(), v.clone()));
                        }
                        cat.views.share(name.clone(), v);
                    }
                    Err(e) => {
                        if self.reported_broken.lock().unwrap_or_else(|e| e.into_inner()).insert(oid) {
                            eprintln!("catalog: the definition of view \"{name}\" (oid {oid}) cannot be read: {}; stored as: {sql}", e.message);
                        }
                        cat.broken.insert(name.clone(), crate::catalog::BrokenRel { view: true, oid, why: e.message, indexes: vec![] });
                    }
                }
                continue;
            }
            if kind == "trigger" {
                match crate::trigger::Trigger::load(&r) {
                    Some(t) => triggers.push(t),
                    None => eprintln!("catalog: the definition of a trigger (oid {oid}) cannot be read; stored as: {sql}"),
                }
                continue;
            }
            if kind == "rule" {
                match crate::rules::Rule::load(&r) {
                    Some(r) => rules.push(r),
                    None => eprintln!("catalog: the definition of a rule (oid {oid}) cannot be read; stored as: {sql}"),
                }
                continue;
            }
            if kind == "policy" {
                match crate::policy::Policy::load(&r) {
                    Some(p) => security.entry(p.rel).or_default().list.push(p),
                    None => eprintln!("catalog: the definition of a policy (oid {oid}) cannot be read; stored as: {sql}"),
                }
                continue;
            }
            if crate::foreign::load(&mut cat.foreign, &kind, &r) {
                continue;
            }
            if kind == "tablespace" {
                match crate::tablespace::Tablespace::load(oid, sql) {
                    Some(t) => cat.tablespaces.push(t),
                    None => eprintln!("catalog: the definition of a tablespace (oid {oid}) cannot be read; stored as: {sql}"),
                }
                continue;
            }
            if kind == "evttrigger" {
                match crate::event_trigger::EventTrigger::load(oid, sql) {
                    Some(t) => cat.event_triggers.push(t),
                    None => eprintln!("catalog: the definition of an event trigger (oid {oid}) cannot be read; stored as: {sql}"),
                }
                continue;
            }
            if kind == "lo_comment" {
                cat.large_comments.insert(oid, sql.clone());
                continue;
            }
            if kind == "publication" {
                match crate::publication::Publication::load(&r) {
                    Some(p) => cat.publications.push(p),
                    None => eprintln!("catalog: the definition of a publication (oid {oid}) cannot be read; stored as: {sql}"),
                }
                continue;
            }
            if kind == "subscription" {
                match crate::subscription::Subscription::load(&r) {
                    Some(p) => cat.subscriptions.push(p),
                    None => eprintln!("catalog: the definition of a subscription (oid {oid}) cannot be read; stored as: {sql}"),
                }
                continue;
            }
            if kind == "statext" {
                match crate::statext::load(oid, sql) {
                    Some(s) => cat.statexts.push(s),
                    None => eprintln!("catalog: the definition of a statistics object (oid {oid}) cannot be read; stored as: {sql}"),
                }
                continue;
            }
            if kind == "stats" {
                stats.entry(oid).or_default().push(r);
                continue;
            }
            if kind == "rowsec" {
                let e = security.entry(oid).or_default();
                (e.enabled, e.forced) = crate::policy::load_flags(&r).unwrap_or((true, true));
                continue;
            }
            if kind == "keys" {
                cat.keys_off.insert(oid, crate::trigger::load_keys(sql));
                continue;
            }
            if kind == "schema" {
                continue;
            }
            if kind == "sequence" {
                let parsed = match parse(oid, sql) {
                    Ok(stmt) => match stmt.as_deref() {
                        Some(Statement::CreateSequence { options, comment, .. }) => crate::sequence::params_from(options).map(|p| (p, comment.clone())),
                        _ => Err(PgError::new("XX001", "not a CREATE SEQUENCE statement")),
                    },
                    Err(e) => Err(e),
                };
                match parsed {
                    Ok((params, comment)) => {
                        cat.sequences.insert(name.clone(), crate::catalog::Sequence { name: name.clone(), oid, params, key: (oid, 0), legacy: false, owner: None, comment });
                    }
                    Err(e) => {
                        if self.reported_broken.lock().unwrap_or_else(|e| e.into_inner()).insert(oid) {
                            eprintln!("catalog: the definition of sequence \"{name}\" (oid {oid}) cannot be read: {}; stored as: {sql}", e.message);
                        }
                    }
                }
                continue;
            }
            if kind != "table" {
                index_rows.push((name.clone(), oid, sql.clone(), kind));
                continue;
            }
            let table = match cache.get(&oid) {
                Some((s, t)) if s == sql => t.clone(),
                _ => {
                    // an unreadable definition leaves the rest of the
                    // catalog usable: the relation is reported, and can be
                    // dropped
                    let built = match crate::parser::parse(sql) {
                        Ok(stmts) => match stmts.into_iter().next() {
                            Some(Statement::CreateTable(c)) => build_table(&c, oid, info, false, &|_| false, &Catalog::new(), None, &mut vec![]),
                            _ => Err(PgError::new("XX001", "not a CREATE TABLE statement")),
                        },
                        Err(e) => Err(e),
                    };
                    match built {
                        Ok(t) => {
                            let t = Arc::new(t);
                            cache.insert(oid, (sql.clone(), t.clone()));
                            t
                        }
                        Err(e) => {
                            if self.reported_broken.lock().unwrap_or_else(|e| e.into_inner()).insert(oid) {
                                eprintln!("catalog: the definition of relation \"{name}\" (oid {oid}) cannot be read: {}; stored as: {sql}", e.message);
                            }
                            cat.broken.insert(name.clone(), crate::catalog::BrokenRel { view: false, oid, why: e.message, indexes: vec![] });
                            continue;
                        }
                    }
                }
            };
            cat.tables.share(name.clone(), table);
        }
        // the indexes of each table
        let mut of_table: BTreeMap<String, Vec<StoredIndex>> = BTreeMap::new();
        for (name, oid, sql, kind) in index_rows {
            let stmt = parse(oid, &sql).ok().flatten();
            let Some(Statement::CreateIndex(ci)) = stmt.as_deref() else {
                eprintln!("catalog: the definition of index \"{name}\" (oid {oid}) cannot be read; stored as: {sql}");
                continue;
            };
            of_table.entry(ci.table.clone()).or_default().push(StoredIndex { name, oid, constraint: kind == "constraint", stmt: stmt.clone().expect("matched above") });
        }
        let mut full = self.full_cache.lock().unwrap_or_else(|e| e.into_inner());
        for (table, list) in of_table {
            let Some(bare) = cat.tables.arc(&table).cloned() else {
                if let Some(b) = cat.broken.get_mut(&table) {
                    b.indexes.extend(list.into_iter().map(|i| (i.name, i.oid)));
                }
                continue;
            };
            if let Some((b, l, t)) = full.get(&bare.oid)
                && Arc::ptr_eq(b, &bare)
                && *l == list
            {
                cat.tables.share(table, t.clone());
                continue;
            }
            let mut t = (*bare).clone();
            for i in &list {
                let Statement::CreateIndex(ci) = &*i.stmt else { continue };
                let Some((columns, more)) = crate::indexing::stored(&t, ci) else {
                    eprintln!("catalog: index \"{}\" (oid {}) refers to a missing column of \"{table}\"", i.name, i.oid);
                    continue;
                };
                t.indexes.push(Index { name: names::bare(&i.name).to_string(), oid: i.oid, columns, unique: ci.unique, constraint: i.constraint, parent: ci.parent, valid: !ci.invalid, more });
            }
            // (RelationGetIndexList(): by their oids)
            t.indexes.sort_by_key(|i| i.oid);
            let t = Arc::new(t);
            full.insert(bare.oid, (bare, list, t.clone()));
            cat.tables.share(table, t);
        }
        drop(full);
        cat.statexts.sort_by_key(|s| s.oid);
        cat.publications.sort_by_key(|s| s.oid);
        cat.subscriptions.sort_by_key(|s| s.oid);
        cat.foreign.sort();
        cat.link_tables();
        cat.add_owned_sequences();
        let mut known = self.row_types.lock().unwrap_or_else(|e| e.into_inner());
        for t in cat.tables.arcs() {
            let y = match known.get(&t.oid) {
                Some((RowTypeOf::Table(x), y)) if Arc::ptr_eq(x, t) => y.clone(),
                _ => {
                    let y = Arc::new(crate::pgtype::of_table(t));
                    known.insert(t.oid, (RowTypeOf::Table(t.clone()), y.clone()));
                    y
                }
            };
            types.share(y);
        }
        for v in cat.views.arcs() {
            let y = match known.get(&v.oid) {
                Some((RowTypeOf::View(x), y)) if Arc::ptr_eq(x, v) => y.clone(),
                _ => {
                    let y = Arc::new(crate::pgtype::of_relation(v.oid, &v.name, v.columns.clone(), v.collations.clone()));
                    known.insert(v.oid, (RowTypeOf::View(v.clone()), y.clone()));
                    y
                }
            };
            types.share(y);
        }
        drop(known);
        cat.types = Arc::new(types);
        crate::pgtype::enter(cat.types.clone());
        let procs = if cat.types.has_ranges() {
            // with the constructors of range types
            let procs = Arc::new(crate::functions::visible_procs(&cat));
            crate::pgcat::set_user_procs(procs.clone());
            procs
        } else {
            procs
        };
        if !cat.children.is_empty() && !triggers.is_empty() {
            let mut by_table: HashMap<u32, Vec<crate::trigger::Trigger>> = HashMap::new();
            for t in &triggers {
                by_table.entry(t.rel).or_default().push(t.clone());
            }
            cat.trigger_rows = triggers.iter().filter(|t| t.inherited != 0).map(|t| (t.rel, t.def.name.clone())).collect();
            triggers.retain(|t| t.inherited == 0);
            for t in cat.tables.values().filter(|t| t.bound.is_some()) {
                let own = by_table.get(&t.oid).map_or(&[][..], |v| v.as_slice());
                triggers.extend(crate::trigger::from_ancestors(&cat, t, own, &by_table));
            }
        }
        cat.stats = stats.into_iter().filter_map(|(rel, r)| Some((rel, Arc::new(crate::statistics::TableStats::load(&r)?)))).collect();
        for (rel, mut s) in security {
            s.list.sort_by(|a, b| a.name.cmp(&b.name));
            cat.policies.insert(rel, Arc::new(s));
        }
        rules.sort_by(|a, b| (a.rel, &a.def.name).cmp(&(b.rel, &b.def.name)));
        cat.rewrites = rules.chunk_by(|a, b| a.rel == b.rel).map(|l| (l[0].rel, Arc::new(l.to_vec()))).collect();
        triggers.sort_by(|a, b| (a.rel, &a.def.name).cmp(&(b.rel, &b.def.name)));
        for list in triggers.chunk_by(|a, b| a.rel == b.rel) {
            if list.iter().any(|t| t.def.timing == crate::ast::TriggerTiming::InsteadOf) {
                let name = cat.views.values().find(|v| v.oid == list[0].rel).map(|v| v.name.clone());
                if let Some(v) = name.and_then(|n| cat.views.get_mut(&n)) {
                    v.target = Some(Arc::new(crate::trigger::view_table(v)));
                }
            }
            cat.triggers.insert(list[0].rel, Arc::new(list.to_vec()));
        }
        Ok((cat, procs))
    }
}

/// An index as it is stored
struct StoredIndex {
    name: String,
    oid: u32,
    constraint: bool,
    /// the cache of parsed definitions has the same one while it is unchanged
    stmt: Arc<Statement>,
}

impl PartialEq for StoredIndex {
    fn eq(&self, o: &Self) -> bool {
        self.oid == o.oid && self.constraint == o.constraint && self.name == o.name && Arc::ptr_eq(&self.stmt, &o.stmt)
    }
}

enum RowTypeOf {
    Table(Arc<Table>),
    View(Arc<crate::catalog::View>),
}

/// Quote an identifier for SQL stored in the catalog.
fn quote_ident(s: &str) -> String {
    names::stored(s)
}

impl Catalog {
    pub(crate) fn relation_exists(&self, name: &str) -> bool {
        self.tables.contains_key(name)
            || self.sequences.contains_key(name)
            || self.views.contains_key(name)
            || self.tables.values().any(|t| names::schema_of(&t.name) == names::schema_of(name) && t.indexes.iter().any(|i| i.name == names::bare(name)))
    }
}

/// Write a catalog row for a new relation.
pub(crate) fn catalog_insert(storage: &Storage, txn: &Txn, name: &str, oid: u32, sql: &str, kind: &str) -> PgResult<()> {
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
    /// COPY FROM STDIN / TO STDOUT
    pub copy: Option<CopyIo>,
    /// more rows, or lines of a COPY, than there was memory for
    pub stored: Option<crate::spill::Stored>,
    /// the DestReceiver has the rows already
    pub streamed: bool,
}

/// The client side of a COPY
#[derive(Debug, Clone, PartialEq)]
pub enum CopyIo {
    /// the client sends the data next (copy_in_data, copy_in_done)
    In { columns: usize },
    /// the data, one line per message
    Out { columns: usize, data: Vec<Vec<u8>> },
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
    /// The rows of a query that may be too many for the memory
    pub(crate) fn of_store(columns: Vec<OutputColumn>, rows: crate::spill::Store, tag: String) -> Self {
        let (rows, stored) = match rows.into_rows() {
            Ok(rows) => (rows, None),
            Err(s) => (vec![], Some(crate::spill::Stored(Arc::new(Mutex::new(s))))),
        };
        ExecResult { columns: Some(columns), rows, stored, ..Self::command(tag) }
    }
    pub(crate) fn command(tag: impl Into<String>) -> Self {
        ExecResult { columns: None, rows: vec![], tag: tag.into(), notices: vec![], txn_event: None, copy: None, stored: None, streamed: false }
    }
    pub(crate) fn with_notice(mut self, n: impl Into<String>) -> Self {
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
    savepoints: Vec<Savepoint>,
    failed: bool,
    implicit: bool,
    /// XactIsoLevel, XactReadOnly, XactDeferrable
    modes: Modes,
    /// FirstSnapshotSet: a query has run
    snapshot_set: bool,
    /// transaction_timestamp()
    start: i64,
    /// of the extended protocol, and nothing has run in it so far: the first
    /// statement is no part of a block yet (XACT_FLAGS_PIPELINING)
    first: bool,
    /// transaction_timeout
    timer: Option<crate::interrupt::TransactionTimer>,
}

/// The settings when a transaction block began, and those to have when it
/// commits: without what SET LOCAL did
#[derive(Clone)]
struct Guc {
    before: BTreeMap<String, String>,
    after: BTreeMap<String, String>,
}

struct Savepoint {
    /// the cursors that were open, and when they were opened
    cursors: Vec<(String, i64)>,
    counted: crate::stats::Kept,
    settings: BTreeMap<String, String>,
    guc: Option<Guc>,
    name: String,
    /// what the storage rolls back to
    mark: crate::storage::Mark,
    /// prevXactReadOnly: restored when the subtransaction ends
    read_only: bool,
}

#[derive(Clone, Copy, PartialEq)]
struct Modes {
    isolation: IsoLevel,
    read_only: bool,
    deferrable: bool,
}

impl TxnState {
    fn new(txn: Txn, implicit: bool, modes: Modes) -> Self {
        TxnState { txn, savepoints: Vec::new(), failed: false, implicit, modes, snapshot_set: false, start: crate::datetime::now_usecs(), first: false, timer: None }
    }

    /// The check hooks of transaction_isolation, _read_only and _deferrable
    /// (variable.c)
    fn set_mode(&mut self, m: TxnMode) -> PgResult<()> {
        let sub = !self.savepoints.is_empty();
        let active = |m: &str| Err(PgError::new(code::ACTIVE_SQL_TRANSACTION, m));
        match m {
            TxnMode::Isolation(l) => {
                if l != self.modes.isolation {
                    if self.snapshot_set {
                        return active("SET TRANSACTION ISOLATION LEVEL must be called before any query");
                    }
                    if sub {
                        return active("SET TRANSACTION ISOLATION LEVEL must not be called in a subtransaction");
                    }
                }
                self.modes.isolation = l;
            }
            TxnMode::ReadOnly(on) => {
                if !on && self.modes.read_only {
                    if sub {
                        return active("cannot set transaction read-write mode inside a read-only transaction");
                    }
                    if self.snapshot_set {
                        return active("transaction read-write mode must be set before any query");
                    }
                }
                self.modes.read_only = on;
            }
            TxnMode::Deferrable(on) => {
                if sub {
                    return active("SET TRANSACTION [NOT] DEFERRABLE cannot be called within a subtransaction");
                }
                if self.snapshot_set {
                    return active("SET TRANSACTION [NOT] DEFERRABLE must be called before any query");
                }
                self.modes.deferrable = on;
            }
        }
        Ok(())
    }
}

/// parse_bool() for a setting
fn bool_setting(name: &str, v: &str) -> PgResult<bool> {
    let l = v.to_lowercase();
    let is = |w: &str, min: usize| l.len() >= min && w.starts_with(l.as_str());
    if is("true", 1) || is("yes", 1) || l == "on" || l == "1" {
        Ok(true)
    } else if is("false", 1) || is("no", 1) || is("off", 2) || l == "0" {
        Ok(false)
    } else {
        pg_err!(code::INVALID_PARAMETER_VALUE, "parameter \"{name}\" requires a Boolean value")
    }
}

/// A transaction mode set as a parameter: SET [default_]transaction_... = value
pub(crate) fn mode_setting(name: &str, v: &str) -> PgResult<TxnMode> {
    match name.strip_prefix("default_").unwrap_or(name) {
        "transaction_isolation" => match IsoLevel::ALL.iter().find(|l| l.name().eq_ignore_ascii_case(v)) {
            Some(l) => Ok(TxnMode::Isolation(*l)),
            None => Err(PgError::new(code::INVALID_PARAMETER_VALUE, format!("invalid value for parameter \"{name}\": \"{v}\""))
                .with_hint("Available values: serializable, repeatable read, read committed, read uncommitted.")),
        },
        "transaction_read_only" => Ok(TxnMode::ReadOnly(bool_setting(name, v)?)),
        _ => Ok(TxnMode::Deferrable(bool_setting(name, v)?)),
    }
}

pub(crate) const TXN_SETTINGS: [&str; 3] = ["transaction_isolation", "transaction_read_only", "transaction_deferrable"];

pub(crate) fn planner_settings(settings: &Arc<BTreeMap<String, String>>) -> Settings {
    thread_local! {
        /// those of the last statement, which are mostly the same
        static LAST: RefCell<Option<(Arc<BTreeMap<String, String>>, Settings)>> = const { RefCell::new(None) };
    }
    LAST.with(|l| {
        let mut l = l.borrow_mut();
        if let Some((of, s)) = &*l
            && Arc::ptr_eq(of, settings)
        {
            return s.clone();
        }
        let s = read_settings(settings);
        *l = Some((settings.clone(), s.clone()));
        s
    })
}

fn read_settings(settings: &BTreeMap<String, String>) -> Settings {
    let on = |k: &str| !matches!(settings.get(k).map(|v| v.to_lowercase()).as_deref(), Some("off" | "false" | "0" | "no"));
    let set = |k: &str| settings.get(k).is_some() && on(k);
    Settings {
        secured: false,
        exact: false,
        generic: settings.get("plan_cache_mode").is_some_and(|v| v == "force_generic_plan"),
        exclusion: match settings.get("constraint_exclusion").map(|v| v.to_lowercase()).as_deref() {
            Some("on" | "true" | "yes" | "1") => crate::constraint_exclusion::Exclusion::On,
            Some("off" | "false" | "no" | "0") => crate::constraint_exclusion::Exclusion::Off,
            _ => crate::constraint_exclusion::Exclusion::Partition,
        },
        config: crate::costsize::Config::new(&|k| settings.get(k).cloned()),
        enable: optimizer::Enable {
            seqscan: on("enable_seqscan"),
            indexscan: on("enable_indexscan"),
            bitmapscan: on("enable_bitmapscan"),
            nestloop: on("enable_nestloop"),
            hashjoin: on("enable_hashjoin"),
            mergejoin: on("enable_mergejoin"),
            material: on("enable_material"),
            sort: on("enable_sort"),
            indexonlyscan: on("enable_indexonlyscan"),
            hashagg: on("enable_hashagg"),
            incsort: on("enable_incremental_sort"),
            memoize: on("enable_memoize"),
            selfjoin: on("enable_self_join_elimination"),
            groupkeys: on("enable_group_by_reordering"),
            distinctkeys: on("enable_distinct_reordering"),
            partwise_join: set("enable_partitionwise_join"),
            partwise_agg: set("enable_partitionwise_aggregate"),
            eager: set("enable_eager_aggregate"),
            pruning: on("enable_partition_pruning"),
            parallel_append: on("enable_parallel_append"),
            parallel_hash: on("enable_parallel_hash"),
            gathermerge: on("enable_gathermerge"),
        },
        parallel: false,
        force_gather: settings.get("debug_parallel_query").is_some() && on("debug_parallel_query"),
        choices: None,
    }
}

/// What a procedure can do that runs outside a transaction block, and a DO
/// block: end the transaction, and go on with another one
pub(crate) trait Transactions {
    /// COMMIT or ROLLBACK. There is a new transaction in the handle then,
    /// also after an error
    fn end(&self, txn: &Txn, calls: &crate::functions::Calls, commit: bool, chain: bool) -> PgResult<()>;
    /// How often that was
    fn ended(&self) -> u64;
    /// The session as it is after that
    fn show(&self, txn: &Txn, info: &mut SessionInfo);
    /// GetTransactionSnapshot(), for a statement (`lasting`), or only to see
    /// what is in the catalog
    fn take_snapshot(&self, txn: &Txn, lasting: bool) -> PgResult<()>;
    /// SET TRANSACTION
    fn set_modes(&self, txn: &Txn, calls: &crate::functions::Calls, info: &mut SessionInfo, modes: &[TxnMode]) -> PgResult<()>;
}

struct Procedure<'s> {
    /// the state is that of the transaction, whose handle the callers have
    inner: RefCell<(&'s mut Session, TxnState)>,
    ended: Cell<u64>,
    cat: RefCell<Arc<Catalog>>,
}

impl Transactions for Procedure<'_> {
    fn end(&self, txn: &Txn, calls: &crate::functions::Calls, commit: bool, chain: bool) -> PgResult<()> {
        let mut g = self.inner.borrow_mut();
        let (s, state) = &mut *g;
        let (modes, implicit) = (state.modes, state.implicit);
        txn.swap(&state.txn);
        let none = TxnState::new(Txn::none(s.info.pid), implicit, modes);
        let r = s.end_in_procedure(std::mem::replace(state, none), calls, commit);
        // SPI starts the next one at once
        *state = s.new_txn(implicit);
        if chain {
            state.modes = modes;
        }
        txn.swap(&state.txn);
        self.ended.set(self.ended.get() + 1);
        s.show_modes(state.modes);
        s.set_up(txn);
        calls.read_only.store(state.modes.read_only, std::sync::atomic::Ordering::Relaxed);
        crate::datetime::set_ctx(crate::datetime::Ctx { txn_start: state.start, tz: s.tz.clone(), ..crate::datetime::ctx() });
        s.info.activity.change(|a| (a.xact_start, a.xid) = (state.start, None));
        s.db.storage.begin_statement(txn);
        let cat = s.db.catalog(txn, &s.info)?;
        s.identify(&cat);
        let known = calls.catalog.lock().unwrap_or_else(|e| e.into_inner()).clone().unwrap_or_else(|| self.cat.borrow().clone());
        if !Arc::ptr_eq(&known, &cat) {
            calls.defined(&cat);
        }
        *self.cat.borrow_mut() = cat;
        r
    }

    fn ended(&self) -> u64 {
        self.ended.get()
    }

    fn show(&self, txn: &Txn, info: &mut SessionInfo) {
        let g = self.inner.borrow();
        (info.settings, info.me, info.user) = (g.0.info.settings.clone(), g.0.info.me, g.0.info.user.clone());
        info.txn_snapshot = Some((txn.oxid(), txn.snapshot()));
    }

    fn take_snapshot(&self, txn: &Txn, lasting: bool) -> PgResult<()> {
        let mut g = self.inner.borrow_mut();
        let (s, state) = &mut *g;
        if !state.snapshot_set || !state.modes.isolation.one_snapshot() {
            s.db.storage.refresh(txn);
        }
        state.snapshot_set |= lasting;
        if lasting && state.modes.isolation == IsoLevel::Serializable {
            s.db.storage.begin_serializable(txn, state.modes.read_only, state.modes.deferrable, None)?;
        }
        Ok(())
    }

    fn set_modes(&self, txn: &Txn, calls: &crate::functions::Calls, info: &mut SessionInfo, modes: &[TxnMode]) -> PgResult<()> {
        let mut g = self.inner.borrow_mut();
        let (s, state) = &mut *g;
        modes.iter().try_for_each(|m| state.set_mode(*m))?;
        s.show_modes(state.modes);
        s.set_up(txn);
        calls.read_only.store(state.modes.read_only, std::sync::atomic::Ordering::Relaxed);
        let mut now = (*info.settings).clone();
        now.extend(TXN_SETTINGS.iter().filter_map(|n| s.settings.get(*n).map(|v| (n.to_string(), v.clone()))));
        info.settings = Arc::new(now);
        Ok(())
    }
}

/// NOTIFY, LISTEN and UNLISTEN: they do their work when the transaction
/// commits
fn notes(storage: &Storage, txn: &Txn, info: &SessionInfo, stmt: &Statement) -> Option<PgResult<ExecResult>> {
    // CheckRestrictedOperation()
    let restricted = |what: &str| if info.me.restricted { pg_err!(code::INSUFFICIENT_PRIVILEGE, "cannot execute {what} within security-restricted operation") } else { Ok(()) };
    let r = match stmt {
        Statement::Notify { channel, payload } => storage.notes(txn, |p| p.notify(channel, payload.as_deref().unwrap_or_default())),
        Statement::Listen { channel } => restricted("LISTEN").and_then(|()| {
            storage.notes(txn, |p| {
                p.listen(channel);
                Ok(())
            })
        }),
        Statement::Unlisten { channel } => restricted("UNLISTEN").and_then(|()| {
            storage.notes(txn, |p| {
                p.unlisten(channel.as_deref());
                Ok(())
            })
        }),
        _ => return None,
    };
    Some(r.map(|()| ExecResult::command(command_name(stmt))))
}

/// CreateCommandName(), for the statements a function may have
pub(crate) fn command_name(s: &Statement) -> &'static str {
    match s {
        Statement::Select(_) => writes(s).unwrap_or("SELECT"),
        Statement::Begin { start: true, .. } => "START TRANSACTION",
        Statement::Begin { .. } => "BEGIN",
        Statement::Commit { .. } => "COMMIT",
        Statement::Rollback { .. } => "ROLLBACK",
        Statement::RollbackTo { .. } => "ROLLBACK TO SAVEPOINT",
        Statement::Savepoint { .. } => "SAVEPOINT",
        Statement::Release { .. } => "RELEASE",
        Statement::Copy(_) => "COPY",
        Statement::Call(_) => "CALL",
        Statement::Do { .. } => "DO",
        Statement::Set { .. } | Statement::SetLocal { .. } => "SET",
        Statement::Explain { .. } => "EXPLAIN",
        Statement::Notify { .. } => "NOTIFY",
        Statement::Listen { .. } => "LISTEN",
        Statement::Unlisten { .. } => "UNLISTEN",
        s => writes(s).unwrap_or("a utility command"),
    }
}

/// The locks a statement takes on the tables it names, before it runs: on
/// those it reads and those it changes
fn statement_locks(cat: &Catalog, stmt: &Statement) -> Vec<(u32, LockMode)> {
    fn relation(cat: &Catalog, name: &str, mode: LockMode, depth: usize, out: &mut Vec<(u32, LockMode)>) {
        if let Some(t) = cat.tables.get(name) {
            out.push((t.oid, mode));
            if cat.children.contains_key(&t.oid) {
                out.extend(cat.inheritors(t).into_iter().skip(1).map(|c| (c.oid, mode)));
            }
        } else if let Some(v) = cat.views.get(name)
            && depth < 32
        {
            out.push((v.oid, mode));
            let q = Statement::Select(Box::new(v.query.clone()));
            for n in crate::parse_cte::statement_references(&q) {
                relation(cat, &n, LockMode::AccessShare, depth + 1, out);
            }
        }
    }
    fn name_of(s: &Statement) -> Option<&String> {
        match s {
            Statement::Insert(i) => Some(&i.table),
            Statement::Update(u) => Some(&u.table),
            Statement::Delete(d) => Some(&d.table),
            Statement::Merge(m) => Some(&m.table),
            _ => None,
        }
    }
    fn targets(cat: &Catalog, s: &Statement, out: &mut Vec<(u32, LockMode)>) {
        if let Some(n) = name_of(s) {
            relation(cat, n, LockMode::RowExclusive, 0, out);
        }
        // what the rules do. (Those that go round in circles are an error)
        for a in crate::rules::actions(cat, s) {
            let of = name_of(a).and_then(|n| cat.tables.get(n)).map(|t| t.oid);
            if !of.is_some_and(|o| out.contains(&(o, LockMode::RowExclusive))) && out.len() < 1000 {
                targets(cat, a, out);
            }
            crate::parse_cte::statement_references(a).iter().for_each(|n| relation(cat, n, LockMode::AccessShare, 0, out));
        }
        for c in s.with().into_iter().flat_map(|w| &w.ctes) {
            c.dml.iter().for_each(|d| targets(cat, d, out));
        }
    }
    let mut out = Vec::new();
    let of_query = |q: &SelectStmt, out: &mut Vec<(u32, LockMode)>| {
        // isLockedRefname(): those of FOR UPDATE and so on
        for l in &q.locking {
            for f in &q.from {
                if let FromItem::Table { name, alias, .. } = f
                    && (l.rels.is_empty() || l.rels.iter().any(|r| r.0 == alias.as_deref().unwrap_or(names::bare(name))))
                    && !q.with.iter().flat_map(|w| &w.ctes).any(|c| c.name == *name)
                {
                    relation(cat, names::settle(name), LockMode::RowShare, 0, out);
                }
            }
        }
        let s = Statement::Select(Box::new(q.clone()));
        targets(cat, &s, out);
        let locked = out.clone();
        crate::parse_cte::statement_references(&s).iter().for_each(|n| relation(cat, n, LockMode::AccessShare, 0, out));
        // (one that is read elsewhere too gets the weaker lock with it)
        out.retain(|l| l.1 != LockMode::AccessShare || !locked.iter().any(|o| o.0 == l.0));
    };
    match stmt {
        Statement::Select(q) | Statement::DeclareCursor { query: q, .. } | Statement::CreateTableAs { query: q, .. } => of_query(q, &mut out),
        Statement::Insert(_) | Statement::Update(_) | Statement::Delete(_) | Statement::Merge(_) => {
            targets(cat, stmt, &mut out);
            crate::parse_cte::statement_references(stmt).iter().for_each(|n| relation(cat, n, LockMode::AccessShare, 0, &mut out));
        }
        Statement::Explain { stmt, .. } => return statement_locks(cat, stmt),
        Statement::CreateMatView(c) => of_query(&c.query, &mut out),
        Statement::RefreshMatView { name, concurrently, .. } => {
            relation(cat, name, if *concurrently { LockMode::Exclusive } else { LockMode::AccessExclusive }, 0, &mut out);
            if let Some(m) = cat.tables.get(name).and_then(|t| t.matview.as_ref()) {
                of_query(&m.view.query, &mut out);
            }
        }
        Statement::Copy(c) => {
            if let Some(t) = &c.table {
                relation(cat, t, if c.is_from { LockMode::RowExclusive } else { LockMode::AccessShare }, 0, &mut out);
            }
            if let Some(q) = &c.query {
                of_query(q, &mut out);
            }
            if let Some(s) = &c.dml {
                out.extend(statement_locks(cat, s));
            }
        }
        Statement::CopyFromData { stmt: c, .. } => c.table.iter().for_each(|t| relation(cat, t, LockMode::RowExclusive, 0, &mut out)),
        Statement::Truncate { names, .. } => names.iter().for_each(|t| relation(cat, t, LockMode::AccessExclusive, 0, &mut out)),
        Statement::CreateStats(c) => out.extend(c.table.as_ref().and_then(|t| cat.tables.get(t)).map(|t| (t.oid, LockMode::ShareUpdateExclusive))),
        // SKIP_LOCKED: vacuum_stmt() tries the locks. ANALYZE waits all the
        // same to read what is below a table (acquire_inherited_sample_rows())
        Statement::Vacuum { analyze, skip_locked: true, rels, only, .. } => {
            for t in rels.iter().filter_map(|r| cat.tables.get(&r.0)).filter(|t| *analyze && !only.contains(&t.name)) {
                out.extend(cat.inheritors(t).into_iter().skip(1).map(|c| (c.oid, LockMode::AccessShare)));
            }
        }
        Statement::Vacuum { analyze, rels, only, .. } => {
            for t in rels.iter().filter_map(|r| cat.tables.get(&r.0)) {
                out.push((t.oid, LockMode::ShareUpdateExclusive));
                if (t.partitioned() || *analyze) && !only.contains(&t.name) {
                    out.extend(cat.inheritors(t).into_iter().skip(1).map(|c| (c.oid, LockMode::ShareUpdateExclusive)));
                }
            }
        }
        _ => {}
    }
    out
}

/// LockTableCommand()
fn lock_tables(db: &Database, txn: &Txn, info: &SessionInfo, names: &[(String, crate::ast::Loc)], only: &[String], mode: LockMode, nowait: bool) -> PgResult<ExecResult> {
    let storage = &db.storage;
    let mut cat = db.catalog(txn, info)?;
    for (name, _) in names {
        // the relation, then those that a view reads
        let mut todo: Vec<(String, Option<u32>)> = vec![(name.clone(), None)];
        let mut done = Vec::new();
        // with the role whose privileges count
        while let Some((n, role)) = todo.pop() {
            loop {
                let oid = match (cat.tables.get(&n), cat.views.get(&n)) {
                    (Some(t), _) if t.matview.is_some() => {
                        // (LockViewRecurse_walker() passes over those that a
                        // view reads)
                        if !done.is_empty() {
                            break;
                        }
                        return Err(PgError::new(code::WRONG_OBJECT_TYPE, format!("cannot lock relation \"{n}\"")).with_detail("This operation is not supported for materialized views."));
                    }
                    (Some(t), _) => t.oid,
                    (_, Some(v)) => {
                        let q = Statement::Select(Box::new(v.query.clone()));
                        let below: Vec<String> = crate::parse_cte::statement_references(&q).into_iter().filter(|r| !done.contains(r) && !todo.iter().any(|t| t.0 == *r)).collect();
                        let owner = v.reads_as(&cat.sec);
                        todo.extend(below.into_iter().rev().map(|n| (n, owner)));
                        v.oid
                    }
                    _ if crate::syscat::lookup(&n).is_some() => crate::syscat::lookup(&n).expect("just seen").oid,
                    // something else that a view reads
                    _ if !done.is_empty() => break,
                    _ => {
                        let kind = if cat.sequences.contains_key(&n) {
                            "sequences"
                        } else if cat.relation_exists(&n) {
                            "indexes"
                        } else {
                            return Err(cat.missing(&n));
                        };
                        return Err(PgError::new(code::WRONG_OBJECT_TYPE, format!("cannot lock relation \"{n}\"")).with_detail(format!("This operation is not supported for {kind}.")));
                    }
                };
                crate::roles::check_lock(&cat, role, info, &n, mode)?;
                let mut waited = false;
                match storage.lock_table_now(txn, oid, mode, nowait)? {
                    None => return pg_err!("55P03", "could not obtain lock on relation \"{n}\""),
                    Some(false) => {}
                    // it may be another one by now, or none
                    Some(true) => {
                        waited = true;
                        if txn.read_committed() {
                            storage.refresh(txn);
                        }
                        cat = db.catalog(txn, info)?;
                    }
                }
                if !waited || [cat.tables.get(&n).map(|t| t.oid), cat.views.get(&n).map(|v| v.oid)].contains(&Some(oid)) {
                    if !only.contains(&n) {
                        let below: Vec<String> = cat.children_of(oid).map(|c| c.name.clone()).filter(|c| !done.contains(c)).collect();
                        todo.extend(below.into_iter().rev().map(|c| (c, role)));
                    }
                    break;
                }
            }
            done.push(n);
        }
    }
    // what comes next sees all that was done before the lock, in a function too
    if txn.read_committed() {
        storage.refresh(txn);
    }
    Ok(ExecResult::command("LOCK TABLE"))
}

/// What formats the names and types of a catalog finds them in this one
pub(crate) fn enter_catalog(cat: &Catalog, info: &SessionInfo) {
    names::enter(cat, info);
    crate::pgtype::enter(cat.types.clone());
    crate::pgcat::set_user_procs(Arc::new(crate::functions::visible_procs(cat)));
    crate::pgcat::set_user_opers(cat.operators.clone());
    crate::pgcat::set_user_casts(cat.casts.clone());
    crate::opclasscmds::set_user_classes(cat.opclasses.clone());
    crate::tsearch::objects::set_user_objects(cat.tsearch.clone());
}

/// The commands that define things, and TRUNCATE, with the event triggers
/// around them. None: another statement
#[allow(clippy::too_many_arguments)]
pub(crate) fn utility(db: &Database, txn: &Txn, cat: &Catalog, info: &SessionInfo, stmt: &Statement, params: &[Datum], param_types: &[Option<DataType>], ri: &mut crate::ri::RiState) -> Option<PgResult<ExecResult>> {
    if defines(stmt) && crate::event_trigger::concern(cat, info, stmt) {
        return Some(crate::event_trigger::around(db, txn, info, ri, stmt, &mut |cat, ri| command(db, txn, cat, info, stmt, params, param_types, ri).expect("a command that defines something")));
    }
    command(db, txn, cat, info, stmt, params, param_types, ri)
}

/// The same without them
#[allow(clippy::too_many_arguments)]
pub(crate) fn command(db: &Database, txn: &Txn, cat: &Catalog, info: &SessionInfo, stmt: &Statement, params: &[Datum], param_types: &[Option<DataType>], ri: &mut crate::ri::RiState) -> Option<PgResult<ExecResult>> {
    if let Err(e) = crate::foreign::check_kinds(cat, stmt) {
        return Some(Err(e));
    }
    if defines(stmt)
        && let Err(e) = crate::roles::before(cat, info, stmt)
    {
        return Some(Err(e));
    }
    let r = utility_inside(db, txn, cat, info, stmt, params, param_types, ri)?;
    Some(r.and_then(|r| crate::roles::after(db, txn, cat, info, stmt).map(|()| r)))
}

/// The same as a part of another command, which has checked the privileges
#[allow(clippy::too_many_arguments)]
pub(crate) fn utility_inside(db: &Database, txn: &Txn, cat: &Catalog, info: &SessionInfo, stmt: &Statement, params: &[Datum], param_types: &[Option<DataType>], ri: &mut crate::ri::RiState) -> Option<PgResult<ExecResult>> {
    let storage = &db.storage;
    if let Statement::Lock { names, only, mode, nowait } = stmt {
        return Some(lock_tables(db, txn, info, names, only, *mode, *nowait));
    }
    if !defines(stmt) {
        return None;
    }
    let placed = match crate::tablespace::chosen(cat, info, stmt) {
        Ok(s) => s,
        Err(e) => return Some(Err(e)),
    };
    let stmt = placed.as_ref().unwrap_or(stmt);
    let ps = planner_settings(&info.settings);
    let part = Part { storage, cat, info, params, param_types, ps: &ps, checked: false, client: None, rewritten: false, keep: None };
    Some((|| {
        let (what, names): (&str, &[String]) = match stmt {
            Statement::AlterTable(a) => ("ALTER TABLE", std::slice::from_ref(&a.table)),
            Statement::CreateIndex(c) => ("CREATE INDEX", std::slice::from_ref(&c.table)),
            Statement::DropTable { names, .. } => ("DROP TABLE", names),
            Statement::DropMatView { names, .. } => ("DROP MATERIALIZED VIEW", names),
            Statement::Truncate { names, .. } => ("TRUNCATE", names),
            _ => ("", &[]),
        };
        for t in names.iter().filter_map(|n| cat.tables.get(n)) {
            crate::trigger::check_not_in_use(t.oid, &t.name, what, ri, cat)?;
        }
        // LockDatabaseObject(): the schema must not go meanwhile
        let new = match stmt {
            Statement::CreateTable(CreateTableStmt { name, .. }) | Statement::CreateTableAs { name, .. } | Statement::CreateSequence { name, .. } => Some(name),
            Statement::CreateView(c) => Some(&c.name),
            Statement::CreateMatView(c) => Some(&c.name),
            Statement::CreateFunction(c) => Some(&c.name),
            Statement::CreateType { name, .. } => Some(name),
            Statement::CreateStats(c) => c.name.as_ref(),
            _ => None,
        };
        if info.me.restricted && new.is_some_and(|n| names::in_temp(n)) {
            match stmt {
                Statement::CreateTable(_) | Statement::CreateTableAs { .. } | Statement::CreateView(_) | Statement::CreateSequence { .. } => return pg_err!(code::INSUFFICIENT_PRIVILEGE, "cannot create temporary table within security-restricted operation"),
                Statement::CreateType { .. } => return pg_err!(code::INSUFFICIENT_PRIVILEGE, "cannot create a type in a temporary schema within security-restricted operation"),
                _ => {}
            }
        }
        if new.is_some_and(|n| names::in_temp(n) && !cat.schemas.contains_key(names::schema_of(n))) {
            crate::schema::create_temp(storage, txn, info)?;
        }
        if let Some(s) = new.and_then(|n| cat.schemas.get(names::explicit(n)?)) {
            storage.mark_ddl_use(txn, s.oid)?;
        }
        // the row type of a relation has its name
        if let Statement::CreateTable(CreateTableStmt { name, .. }) | Statement::CreateTableAs { name, .. } = stmt
            && !cat.relation_exists(name)
        {
            crate::typecmds::check_relation(storage, txn, cat, name)?;
        }
        if let Statement::CreateView(v) = stmt
            && !cat.relation_exists(&v.name)
        {
            crate::typecmds::check_relation(storage, txn, cat, &v.name)?;
        }
        if let Statement::CreateMatView(v) = stmt
            && !cat.relation_exists(&v.name)
        {
            crate::typecmds::check_relation(storage, txn, cat, &v.name)?;
        }
        // so has anything that uses the row type to go with it
        if let Statement::DropMatView { names, cascade, .. } = stmt
            && names.iter().all(|n| cat.is_matview(n))
            && crate::schema::row_types_used(cat, info, names)
        {
            let mut r = ExecResult::command("DROP MATERIALIZED VIEW");
            let roots = names.iter().map(|n| crate::schema::Object::Table(n.clone())).collect::<Vec<_>>();
            crate::schema::drop_objects(db, txn, cat, info, &roots, *cascade, ri, &mut r.notices)?;
            return Ok(r);
        }
        // (those that are not there are skipped, with IF EXISTS)
        if let Statement::DropTable { names, if_exists: true, cascade, foreign } = stmt
            && names.iter().any(|n| !cat.relation_exists(n) && !cat.broken.contains_key(n))
            && names.iter().all(|n| cat.tables.contains_key(n) && !cat.is_matview(n) || !cat.relation_exists(n) && !cat.broken.contains_key(n) && !cat.composite_named(n))
        {
            let (a, b): (Vec<String>, Vec<String>) = names.iter().cloned().partition(|n| cat.relation_exists(n));
            let skipped: Vec<_> = b.iter().map(|n| ("NOTICE", skipping(cat, if *foreign { "foreign table" } else { "table" }, n))).collect();
            if a.is_empty() {
                let mut r = ExecResult::command(if *foreign { "DROP FOREIGN TABLE" } else { "DROP TABLE" });
                r.notices = skipped;
                return Ok(r);
            }
            let rest = Statement::DropTable { names: a, if_exists: true, cascade: *cascade, foreign: *foreign };
            let mut r = utility_inside(db, txn, cat, info, &rest, params, param_types, ri).expect("it is a command")?;
            r.notices.splice(0..0, skipped);
            return Ok(r);
        }
        if let Statement::DropTable { names, cascade, .. } | Statement::DropView { names, cascade, .. } = stmt
            && !names.iter().any(|n| cat.is_matview(n))
            && (crate::schema::row_types_used(cat, info, names) || matches!(stmt, Statement::DropTable { .. }) && names.iter().filter_map(|n| cat.tables.get(n)).any(|t| cat.children_of(t.oid).any(|c| !names.contains(&c.name))) && names.iter().all(|n| cat.tables.contains_key(n)))
        {
            let view = matches!(stmt, Statement::DropView { .. });
            let mut r = ExecResult::command(match stmt {
                _ if view => "DROP VIEW",
                Statement::DropTable { foreign: true, .. } => "DROP FOREIGN TABLE",
                _ => "DROP TABLE",
            });
            let roots = names.iter().map(|n| if view { crate::schema::Object::View(n.clone()) } else { crate::schema::Object::Table(n.clone()) }).collect::<Vec<_>>();
            crate::schema::drop_objects(db, txn, cat, info, &roots, *cascade, ri, &mut r.notices)?;
            return Ok(r);
        }
        match stmt {
            s if crate::roles::is_command(s) => crate::roles::run(db, txn, cat, info, s, ri),
            Statement::CreateType { name, def } => crate::typecmds::create(db, txn, cat, info, name, def),
            Statement::AlterType { domain, name, action } => crate::typecmds::alter(db, txn, cat, info, *domain, name, action, ri),
            Statement::DropType { domain, names, if_exists, cascade } => crate::typecmds::drop(db, txn, cat, info, *domain, names, *if_exists, *cascade, ri),
            Statement::CreateAggregate(c) => crate::aggregatecmds::create(storage, txn, cat, info, c),
            Statement::CreateOpFamily { name, method } => crate::opclasscmds::create_family(storage, txn, cat, info, name, method),
            Statement::CreateOpClass(c) => {
                let c = crate::opclasscmds::NewClass { name: &c.name, default: c.default, ty: &c.ty, method: &c.method, family: c.family.as_deref(), items: &c.items };
                crate::opclasscmds::create_class(storage, txn, cat, info, &c)
            }
            Statement::AlterOpFamily { name, method, drop, items } => crate::opclasscmds::alter_family(db, txn, cat, info, name, method, *drop, items),
            Statement::AlterOpObject { class, name, method, action } => crate::opclasscmds::alter(storage, txn, cat, info, *class, name, method, action),
            Statement::DropOpObject { class, name, method, if_exists, cascade } => crate::opclasscmds::drop(db, txn, cat, info, *class, name, method, *if_exists, *cascade, ri),
            Statement::Comment { on: crate::ast::CommentOn::OpObject { class, name, method }, text } => crate::opclasscmds::comment(storage, txn, cat, info, *class, name, method, text.clone().filter(|t| !t.is_empty())),
            Statement::Cluster(c) => crate::cluster::exec(db, txn, cat, info, c),
            Statement::CreateCast(c) => crate::castcmds::create(storage, txn, cat, info, c),
            Statement::DropCast { source, target, if_exists, cascade } => crate::castcmds::drop(db, txn, cat, info, source, target, *if_exists, *cascade, ri),
            Statement::Comment { on: crate::ast::CommentOn::Cast(s, t), text } => crate::castcmds::comment(storage, txn, cat, info, s, t, text.clone().filter(|t| !t.is_empty())),
            Statement::CreateOperator { name, defs } => crate::operatorcmds::create(storage, txn, cat, info, name, defs),
            Statement::CreateTsObject { class, name, defs } => crate::tsearch::commands::create(storage, txn, cat, info, *class, name, defs),
            Statement::CreateConversion { name, default, from, to, func } => crate::tsearch::commands::create_conversion(storage, txn, cat, info, name, *default, from, to, func),
            Statement::CreateCollation { name, defs, locs, if_not_exists } => crate::tsearch::commands::create_collation(storage, txn, cat, info, name, defs, locs, *if_not_exists),
            Statement::RefreshCollation { name } => crate::tsearch::commands::refresh_collation(storage, txn, cat, info, name),
            Statement::AlterTsDictionary { name, defs } => crate::tsearch::commands::alter_dictionary(storage, txn, cat, info, name, defs),
            Statement::AlterTsConfig(c) => crate::tsearch::commands::alter_config(storage, txn, cat, info, c),
            Statement::AlterTsObject { class, name, action } => crate::tsearch::commands::alter(storage, txn, cat, info, *class, name, action),
            Statement::DropTsObject { class, names, if_exists, cascade } => crate::tsearch::commands::drop(db, txn, cat, info, *class, names, *if_exists, *cascade, ri),
            Statement::Comment { on: crate::ast::CommentOn::TextSearch(class, name), text } => crate::tsearch::commands::comment(storage, txn, cat, info, *class, name, text.clone().filter(|t| !t.is_empty())),
            Statement::AlterOperator { op, action } => crate::operatorcmds::alter(storage, txn, cat, info, op, action),
            Statement::DropOperator { list, if_exists, cascade } => crate::operatorcmds::drop(db, txn, cat, info, list, *if_exists, *cascade, ri),
            Statement::Comment { on: crate::ast::CommentOn::Operator(o), text } => crate::operatorcmds::comment(storage, txn, cat, info, o, text.clone().filter(|t| !t.is_empty())),
            Statement::Comment { on: crate::ast::CommentOn::Type(t), text } => crate::typecmds::comment(storage, txn, cat, t, None, false, text.clone().filter(|t| !t.is_empty())),
            Statement::Comment { on: crate::ast::CommentOn::Domain(t), text } => crate::typecmds::comment(storage, txn, cat, t, None, true, text.clone().filter(|t| !t.is_empty())),
            Statement::Comment { on: crate::ast::CommentOn::DomainConstraint(n, t), text } => crate::typecmds::comment(storage, txn, cat, t, Some(n), true, text.clone().filter(|t| !t.is_empty())),
            Statement::CreateSchema { .. } => crate::schema::create(db, txn, cat, info, stmt, ri),
            Statement::DropSchema { names, if_exists, cascade } => crate::schema::drop(db, txn, cat, info, names, *if_exists, *cascade, ri),
            Statement::AlterSchema { name, rename, .. } => crate::schema::alter(storage, txn, cat, info, name, rename.as_deref()),
            Statement::CreateTable(c) => {
                if c.matview.is_some() {
                    return pg_err!(code::SYNTAX_ERROR, "syntax error at or near \"MATERIALIZED\"");
                }
                let there = cat.relation_exists(&c.name);
                let (expanded, (indexes, statistics)) = if c.likes.is_empty() || (there && c.if_not_exists) { (None, (vec![], vec![])) } else { crate::like::expand(cat, info, c).map(|(c, i, s)| (Some(c), (i, s)))? };
                // (the keys that came from there have a tablespace, too)
                let expanded = match expanded.map(Statement::CreateTable) {
                    Some(s) => crate::tablespace::chosen(cat, info, &s)?.or(Some(s)),
                    None => None,
                };
                let c = if let Some(Statement::CreateTable(x)) = &expanded { x } else { c };
                let r = create_table(storage, txn, cat, info, c)?;
                for i in &indexes {
                    let cat = db.catalog(txn, info)?;
                    let i = crate::tablespace::chosen(&cat, info, &Statement::CreateIndex(i.clone()))?.unwrap_or_else(|| Statement::CreateIndex(i.clone()));
                    let Statement::CreateIndex(i) = &i else { unreachable!("it was one") };
                    create_index(db, txn, &cat, info, i)?;
                }
                for s in &statistics {
                    crate::statext::create(storage, txn, &*db.catalog(txn, info)?, info, s, false)?;
                }
                if c.of.is_some() {
                    crate::inherit::partition_created(db, txn, info, &c.name)?;
                }
                Ok(r)
            }
            Statement::CreateTableAs { name, if_not_exists, columns, query, with_data, select_into, on_commit, options, tablespace } => {
                // ExecCreateTableAs(): the table takes the query's output
                // columns, then INSERT INTO name query fills it
                let tag = if *select_into { "SELECT" } else { "CREATE TABLE AS" };
                if cat.relation_exists(name) {
                    if *if_not_exists {
                        return Ok(ExecResult::command(tag).with_notice(format!("relation \"{name}\" already exists, skipping")));
                    }
                    return pg_err!(code::DUPLICATE_TABLE, "relation \"{name}\" already exists");
                }
                let mut b = Binder::new(cat, info, param_types);
                let modifying = crate::ast::modifying(&query.with).is_some();
                b.modifying_with = modifying;
                let q = b.bind_select(query)?;
                b.check_rights()?;
                if columns.len() > q.columns.len() {
                    return pg_err!(code::SYNTAX_ERROR, "too many column names were specified");
                }
                let mut defs: Vec<(String, DataType)> = Vec::new();
                for (i, c) in q.columns.iter().enumerate() {
                    let cname = columns.get(i).cloned().unwrap_or_else(|| c.name.clone());
                    if defs.iter().any(|(n, _)| *n == cname) {
                        return pg_err!(code::DUPLICATE_COLUMN, "column \"{cname}\" specified more than once");
                    }
                    crate::acl::check_type(cat, info, &c.ty)?;
                    let ty = match &c.ty {
                        DataType::Unknown => DataType::Text,
                        t @ (DataType::Void | DataType::Record) => return pg_err!("42P16", "column \"{cname}\" has pseudo-type {}", t.name()),
                        t => t.clone(),
                    };
                    defs.push((cname, ty));
                }
                let mut c = table_of_columns(name, &defs)?;
                for (x, own) in c.columns.iter_mut().zip(crate::collate::of_query(&q.columns, columns)?) {
                    x.collate = own;
                }
                // (its text does not have the collations)
                if c.columns.iter().any(|x| x.collate.is_some()) {
                    c.source.clear();
                }
                c.on_commit = *on_commit;
                c.options = options.clone();
                c.tablespace = tablespace.clone();
                if c.tablespace.is_some() {
                    c.source.clear();
                }
                create_table(storage, txn, cat, info, &c)?;
                if !*with_data {
                    return Ok(ExecResult::command("CREATE TABLE AS"));
                }
                let cat2 = db.catalog(txn, info)?;
                let mut query = query.clone();
                let with = if modifying { query.with.take() } else { None };
                let ins = InsertStmt { table: name.clone(), with, table_loc: crate::ast::Loc::NONE, alias: None, on_conflict: None, columns: vec![], column_locs: vec![], indirection: vec![], source: InsertSource::Select(query), returning: Default::default(), overriding: None, fills: true };
                let r = Part { cat: &cat2, checked: true, ..part }.run_statement(txn, &Statement::Insert(ins), ri)?;
                let n = r.tag.rsplit(' ').next().unwrap_or("0").to_string();
                Ok(ExecResult::command(&format!("SELECT {n}")))
            }
            Statement::CreateIndex(ci) => create_index(db, txn, cat, info, ci),
            Statement::AttachIndex { index, partition, .. } => {
                let r = crate::inherit::attach_index(db, txn, cat, index, partition)?;
                crate::inherit::validate_index(db, txn, info, index)?;
                Ok(r)
            }
            Statement::CreateFunction(c) => match crate::functions::shell_needed(cat, c)? {
                // compute_return_type(): this looks like an input function
                Some(key) => {
                    crate::acl::check_create(cat, info, &key)?;
                    crate::typecmds::create(db, txn, cat, info, &key, &crate::ast::TypeDef::Shell)?;
                    let cat = db.catalog(txn, info)?;
                    let mut c = c.clone();
                    if let Some((t, _)) = &mut c.returns {
                        t.name = crate::pgtype::token(cat.types.named(&key).unwrap_or(0));
                    }
                    let mut r = crate::functions::create(storage, txn, &cat, info, &c)?;
                    r.notices.retain(|n| !n.1.starts_with("return type "));
                    r.notices.insert(0, ("NOTICE", format!("type \"{}\" is not yet defined\u{1}Creating a shell type definition.", names::bare(&key))));
                    Ok(r)
                }
                None => crate::functions::create(storage, txn, cat, info, c),
            },
            Statement::AlterFunction { kind, name, action } => crate::functions::alter(storage, txn, cat, info, *kind, name, action),
            Statement::DropFunction { kind, names, if_exists, cascade } => crate::functions::drop(db, txn, cat, info, *kind, names, *if_exists, *cascade, ri),
            Statement::CreateTrigger(s) => crate::trigger::create(storage, txn, cat, info, s),
            Statement::DropTrigger { name, table, if_exists } => crate::trigger::drop(storage, txn, cat, name, table, *if_exists),
            Statement::RenameTrigger { name, table, to } => crate::trigger::rename(storage, txn, cat, name, table, to),
            Statement::CreateRule(s) => crate::rules::create(storage, txn, cat, info, s),
            Statement::DropRule { name, table, if_exists } => crate::rules::drop(storage, txn, cat, name, table, *if_exists),
            Statement::RenameRule { name, table, to } => crate::rules::rename(storage, txn, cat, name, table, to),
            Statement::Comment { on: crate::ast::CommentOn::Rule(name, table), text } => crate::rules::comment(storage, txn, cat, name, table, text.as_deref().filter(|t| !t.is_empty())),
            Statement::CreateStats(c) => crate::statext::create(storage, txn, cat, info, c, true),
            Statement::AlterStats { name, if_exists, action } => crate::statext::alter(storage, txn, cat, info, name, *if_exists, action),
            Statement::DropStats { names, if_exists, cascade } => crate::statext::drop(db, txn, cat, info, names, *if_exists, *cascade, ri),
            Statement::Comment { on: crate::ast::CommentOn::Statistics(name), text } => crate::statext::comment(storage, txn, cat, info, name, text.clone().filter(|t| !t.is_empty())),
            Statement::Policy(s) => crate::policy::run(storage, txn, cat, info, s),
            Statement::Tablespace(s) => crate::tablespace::run(db, txn, cat, info, s),
            Statement::MoveAll { kind, from, roles, to, nowait } => crate::tablespace::move_all(db, txn, cat, info, *kind, from, roles, to, *nowait),
            Statement::EventTrigger(s) => crate::event_trigger::run(db, txn, cat, info, s),
            Statement::Foreign(s) => crate::foreign::run(db, txn, cat, info, s, ri),
            Statement::Publication(s) => crate::publication::run(storage, txn, cat, info, s),
            Statement::Subscription(s) => crate::subscription::run(db, txn, cat, info, s),
            Statement::Comment { on: crate::ast::CommentOn::Subscription(name), text } => crate::subscription::comment(storage, txn, cat, info, name, text.clone().filter(|t| !t.is_empty())),
            Statement::DropPublication { names, if_exists } => crate::publication::drop(storage, txn, cat, info, names, *if_exists),
            Statement::Comment { on: crate::ast::CommentOn::Publication(name), text } => crate::publication::comment(storage, txn, cat, info, name, text.clone().filter(|t| !t.is_empty())),
            Statement::Comment { on: crate::ast::CommentOn::Policy(name, table), text } => crate::policy::comment(storage, txn, cat, name, table, text.as_deref().filter(|t| !t.is_empty())),
            Statement::Comment { on: crate::ast::CommentOn::Trigger(name, table), text } => crate::trigger::comment(storage, txn, cat, name, table, text.as_deref().filter(|t| !t.is_empty())),
            Statement::Comment { on: crate::ast::CommentOn::Function(kind, name), text } => crate::functions::comment(storage, txn, cat, *kind, name, text.clone().filter(|t| !t.is_empty())),
            Statement::CreateView(c) => {
                let queries = crate::colrefs::before(cat, info, stmt);
                let r = crate::views::create_view(storage, txn, cat, info, c)?;
                if let Some(b) = queries {
                    crate::colrefs::after(storage, txn, &*db.catalog(txn, info)?, info, b)?;
                }
                Ok(r)
            }
            Statement::CreateMatView(c) => crate::matview::create(db, txn, cat, info, c, ri),
            Statement::RefreshMatView { name, concurrently, with_data } => crate::matview::refresh(db, txn, cat, info, name, *concurrently, *with_data, ri),
            Statement::DropView { names, if_exists, cascade } | Statement::DropMatView { names, if_exists, cascade } => {
                let materialized = matches!(stmt, Statement::DropMatView { .. });
                let mut notices = vec![];
                let known: Vec<String> = names.iter().filter(|n| if materialized { cat.is_matview(n) } else { cat.views.contains_key(*n) }).cloned().collect();
                crate::functions::drop_dependents(storage, txn, cat, info, &known, *cascade, &mut notices)?;
                let mut r = crate::views::drop_views(storage, txn, cat, names, materialized, *if_exists, *cascade)?;
                r.notices.splice(0..0, notices);
                Ok(r)
            }
            Statement::Comment { on, text } => comment_on(storage, txn, cat, on, text.as_deref()),
            Statement::CreateSequence { name, if_not_exists, options, .. } => crate::sequence::create_sequence(storage, txn, cat, name, *if_not_exists, options),
            Statement::AlterSequence { name, if_exists, action } => crate::sequence::alter_sequence(storage, txn, cat, info, name, *if_exists, action),
            Statement::DropSequence { names, if_exists, cascade } => crate::sequence::drop_sequences(storage, txn, cat, names, *if_exists, *cascade),
            Statement::AlterTable(a) if !cat.tables.contains_key(&a.table) && cat.index_owner(&a.table).is_some() => alter_index_as_table(storage, txn, cat, info, a),
            Statement::AlterTable(a) => {
                crate::matview::check_alter(cat, a)?;
                let queries = crate::colrefs::before(cat, info, stmt);
                let mut r = if crate::inherit::concerns(cat, a) { crate::inherit::alter(db, txn, cat, info, a)? } else { alter_table(storage, txn, cat, info, a)? };
                if a.matview {
                    r.tag = "ALTER MATERIALIZED VIEW".into();
                }
                if a.foreign {
                    r.tag = "ALTER FOREIGN TABLE".into();
                }
                if let Some(b) = queries {
                    crate::colrefs::after(storage, txn, &*db.catalog(txn, info)?, info, b)?;
                }
                Ok(r)
            }
            Statement::AlterIndexOptions { name, if_exists, actions } => alter_index_options(storage, txn, cat, info, name, *if_exists, actions),
            Statement::AlterIndexRename { name, to, if_exists } => alter_index_rename(storage, txn, cat, info, name, to, *if_exists),
            Statement::DropIndex { names, if_exists } => {
                let mut notices = vec![];
                let mut found = Vec::new();
                for n in names {
                    let (schema, bare) = (names::schema_of(n), names::bare(n));
                    let hit = cat.tables.values().filter(|t| names::schema_of(&t.name) == schema).find_map(|t| t.indexes.iter().find(|i| i.name == bare).map(|i| (t, i)));
                    let key = cat.index_owner(n).filter(|_| hit.is_none());
                    match hit.filter(|(_, i)| i.constraint).map(|x| x.0).or(key) {
                        Some(t) => {
                            return Err(PgError::new("2BP01", format!("cannot drop index {} because constraint {} on table {} requires it", names::shown(n), quote_ident_min(bare), names::shown(&t.name)))
                                .with_hint(format!("You can drop constraint {} on table {} instead.", quote_ident_min(bare), names::shown(&t.name))));
                        }
                        None => {}
                    }
                    match hit {
                        Some(x) => found.push(x),
                        None if *if_exists => notices.push(("NOTICE", skipping(cat, "index", n))),
                        None => return pg_err!(code::UNDEFINED_OBJECT, "index \"{n}\" does not exist"),
                    }
                }
                for (t, i) in &found {
                    if i.parent != 0 {
                        let above = cat.tables.values().flat_map(|t| t.indexes.iter().map(move |x| (t, x))).find(|(_, x)| x.oid == i.parent).map(|(t, x)| names::shown(&names::beside(&t.name, &x.name))).unwrap_or_default();
                        return Err(PgError::new("2BP01", format!("cannot drop index {} because index {above} requires it", names::shown(&names::beside(&t.name, &i.name)))).with_hint(format!("You can drop index {above} instead.")));
                    }
                }
                for (t, i) in found {
                    crate::inherit::drop_index(db, txn, info, t.oid, i.oid)?;
                }
                let mut r = ExecResult::command("DROP INDEX");
                r.notices = notices;
                Ok(r)
            }
            Statement::DropTable { names, if_exists, cascade, foreign } => {
                let mut notices = vec![];
                for n in names {
                    if cat.sequences.contains_key(n) || cat.views.contains_key(n) || cat.is_matview(n) || cat.broken.get(n).is_some_and(|b| b.view) {
                        return Err(PgError::new(code::WRONG_OBJECT_TYPE, format!("\"{n}\" is not a table")).with_hint(drop_hint(cat, n)));
                    }
                    if !cat.tables.contains_key(n) && !cat.broken.contains_key(n) {
                        if *if_exists {
                            notices.push(("NOTICE", skipping(cat, if *foreign { "foreign table" } else { "table" }, n)));
                            continue;
                        }
                        if cat.composite_named(n) {
                            return Err(PgError::new(code::WRONG_OBJECT_TYPE, format!("\"{}\" is not a table", names::bare(n))).with_hint("Use DROP TYPE to remove a type."));
                        }
                        return pg_err!(code::UNDEFINED_TABLE, "{}table \"{n}\" does not exist", if *foreign { "foreign " } else { "" });
                    }
                }
                // a relation with an unreadable definition: its catalog row
                // and tree go (its indexes cannot be identified any more)
                for n in names {
                    if let Some(b) = cat.broken.get(n) {
                        storage.write(txn, CATALOG_TREE, vec![Datum::Text(n.clone())], WriteMode::Delete, None)?;
                        storage.drop_tree(txn, b.oid);
                        for (iname, ioid) in &b.indexes {
                            storage.write(txn, CATALOG_TREE, vec![Datum::Text(iname.clone())], WriteMode::Delete, None)?;
                            storage.drop_tree(txn, *ioid);
                        }
                        storage.mark_ddl(txn, b.oid)?;
                    }
                }
                // views read the dropped tables
                crate::functions::drop_dependents(storage, txn, cat, info, names, *cascade, &mut notices)?;
                crate::views::drop_dependents(storage, txn, cat, names, *cascade, &mut notices)?;
                drop_policies(storage, txn, cat, "table", names, *cascade, &mut notices)?;
                // foreign keys of other tables depend on the dropped tables,
                // and on the partitions of those they reference
                let mut deps: Vec<(String, String, String)> = Vec::new();
                for n in names {
                    let Some(t) = cat.tables.get(n) else { continue };
                    for r in std::iter::once(t).chain(cat.ancestors(t)) {
                        for (c, fk) in cat.referencing(&r.name) {
                            if !names.contains(&c.name) && fk.from == 0 && !deps.iter().any(|d| d.0 == c.name && d.1 == fk.name) {
                                deps.push((c.name.clone(), fk.name.clone(), n.clone()));
                            }
                        }
                    }
                }
                if !deps.is_empty() {
                    let lines: Vec<String> = deps.iter().map(|(c, f, n)| format!("constraint {f} on table {} depends on table {}", names::shown(c), names::shown(n))).collect();
                    if !*cascade {
                        let tables: BTreeSet<&String> = deps.iter().map(|d| &d.2).collect();
                        let msg = if tables.len() == 1 {
                            format!("cannot drop table {} because other objects depend on it", names::shown(&deps[0].2))
                        } else {
                            "cannot drop desired object(s) because other objects depend on them".to_string()
                        };
                        return Err(PgError::new("2BP01", msg).with_detail(lines.join("\n")).with_hint("Use DROP ... CASCADE to drop the dependent objects too."));
                    }
                    notices.push(("NOTICE", cascade_notice(&deps.iter().map(|(c, f, _)| format!("constraint {f} on table {}", names::shown(c))).collect::<Vec<_>>())));
                    drop_fkeys(storage, txn, cat, &deps.iter().map(|(c, f, _)| (c.clone(), f.clone())).collect::<Vec<_>>())?;
                }
                for n in names {
                    let Some(t) = cat.tables.get(n) else { continue };
                    for p in &t.parents {
                        storage.mark_ddl(txn, *p)?;
                    }
                    remove_table(storage, txn, cat, t)?;
                }
                let mut r = ExecResult::command(if *foreign { "DROP FOREIGN TABLE" } else { "DROP TABLE" });
                r.notices = notices;
                Ok(r)
            }
            Statement::Truncate { names, only, cascade, restart_identity } => {
                for n in names {
                    if !cat.tables.contains_key(n) {
                        return Err(cat.missing(n));
                    }
                    if cat.is_matview(n) {
                        return pg_err!(code::WRONG_OBJECT_TYPE, "\"{}\" is not a table", names::bare(n));
                    }
                }
                // heap_truncate_check_FKs(): tables referencing these must be
                // truncated too
                for n in names {
                    if only.contains(n) && cat.tables[n].partitioned() {
                        return Err(PgError::new(code::WRONG_OBJECT_TYPE, "cannot truncate only a partitioned table").with_hint("Do not specify the ONLY keyword, or use TRUNCATE ONLY on the partitions directly."));
                    }
                }
                let mut all: Vec<String> = Vec::new();
                for n in names {
                    let t = &cat.tables[n];
                    let list = if only.contains(n) { vec![t] } else { cat.inheritors(t) };
                    for t in list {
                        if !all.contains(&t.name) {
                            all.push(t.name.clone());
                        }
                    }
                }
                let mut names = all;
                let mut notices = Vec::new();
                let mut k = 0;
                while k < names.len() {
                    let refs: Vec<String> = cat.referencing(&names[k]).into_iter().map(|(c, _)| c.name.clone()).collect();
                    for c in refs {
                        if names.contains(&c) {
                            continue;
                        }
                        if !*cascade {
                            return Err(PgError::new(code::FEATURE_NOT_SUPPORTED, "cannot truncate a table referenced in a foreign key constraint")
                                .with_detail(format!("Table \"{c}\" references \"{}\".", names[k]))
                                .with_hint(format!("Truncate table \"{c}\" at the same time, or use TRUNCATE ... CASCADE.")));
                        }
                        notices.push(("NOTICE", format!("truncate cascades to table \"{c}\"")));
                        names.push(c);
                    }
                    k += 1;
                }
                let firing: Vec<Firing> = names.iter().filter_map(|n| Firing::new(storage, txn, cat, info, &cat.tables[n], &[])).map(Firing::after).collect();
                names.iter().try_for_each(|n| crate::foreign::check_reachable(cat, &cat.tables[n]))?;
                for f in &firing {
                    f.statement(TriggerTiming::Before, Op::Truncate, &Changed::default())?;
                }
                for n in &names {
                    let t = &cat.tables[n];
                    if *restart_identity {
                        crate::sequence::restart_owned(storage, t);
                    }
                    delete_all(storage, txn, (cat, info), t)?;
                    crate::statistics::truncated(storage, txn, t.oid)?;
                    crate::stats::count(t.oid, |c| c.truncated = true);
                }
                for f in &firing {
                    f.statement(TriggerTiming::After, Op::Truncate, &Changed::default())?;
                }
                let mut r = ExecResult::command("TRUNCATE TABLE");
                r.notices = notices;
                Ok(r)
            }
            _ => unreachable!(),
        }
    })())
}

/// create_ctas_internal(): a table with these columns
fn table_of_columns(name: &str, columns: &[(String, DataType)]) -> PgResult<CreateTableStmt> {
    let ty = |t: &DataType| if *t == DataType::Char(0) { "bpchar".to_string() } else { t.stored() };
    let cols: Vec<String> = columns.iter().map(|(n, t)| format!("{} {}", quote_ident(n), ty(t))).collect();
    let sql = format!("CREATE TABLE {} ({})", quote_ident(name), cols.join(", "));
    match crate::parser::parse(&sql)?.into_iter().next() {
        Some(Statement::CreateTable(c)) => Ok(c),
        _ => pg_err!(code::INTERNAL_ERROR, "could not build the table for CREATE TABLE AS"),
    }
}

/// The table of a materialized view, without rows
#[allow(clippy::too_many_arguments)]
pub(crate) fn create_matview_table(storage: &Storage, txn: &Txn, cat: &Catalog, info: &SessionInfo, name: &str, columns: &[(String, DataType)], options: &[crate::reloptions::RelOption], tablespace: &Option<String>, query: crate::ast::CreateViewStmt) -> PgResult<()> {
    let mut c = table_of_columns(name, columns)?;
    let names: Vec<String> = columns.iter().map(|x| x.0.clone()).collect();
    let q = Binder::plain(cat, info).bind_select(&query.query)?;
    for (x, own) in c.columns.iter_mut().zip(crate::collate::of_query(&q.columns, &names)?) {
        x.collate = own;
    }
    c.options = options.to_vec();
    c.tablespace = tablespace.clone();
    c.matview = Some(Box::new((query.query, query.query_sql, false)));
    // (the text of the statement does not have the query)
    c.source.clear();
    create_table(storage, txn, cat, info, &c).map(|_| ())
}

/// A statement that nobody has to be allowed to run
pub(crate) fn run_checked(storage: &Storage, txn: &Txn, cat: &Catalog, info: &SessionInfo, stmt: &Statement, ri: &mut crate::ri::RiState) -> PgResult<ExecResult> {
    let ps = planner_settings(&info.settings);
    Part { storage, cat, info, params: &[], param_types: &[], ps: &ps, checked: true, client: None, rewritten: false, keep: None }.run_statement(txn, stmt, ri)
}

/// DropErrorMsgWrongType()'s hint: how to drop what there is
pub(crate) fn drop_hint(cat: &Catalog, key: &str) -> &'static str {
    if cat.views.contains_key(key) || cat.broken.get(key).is_some_and(|b| b.view) {
        "Use DROP VIEW to remove a view."
    } else if cat.sequences.contains_key(key) {
        "Use DROP SEQUENCE to remove a sequence."
    } else if cat.is_matview(key) {
        "Use DROP MATERIALIZED VIEW to remove a materialized view."
    } else if cat.tables.get(key).is_some_and(|t| t.foreign.is_some()) {
        "Use DROP FOREIGN TABLE to remove a foreign table."
    } else {
        "Use DROP TABLE to remove a table."
    }
}

/// heap_drop_with_catalog()
pub(crate) fn remove_table(storage: &Storage, txn: &Txn, cat: &Catalog, t: &Table) -> PgResult<()> {
    if storage.write(txn, CATALOG_TREE, vec![Datum::Text(t.name.clone())], WriteMode::Delete, None)? == Write::Done {
        std::iter::once(t.oid).chain(t.indexes.iter().map(|i| i.oid)).try_for_each(|o| storage.conflict_with_readers(txn, o))?;
        storage.drop_tree(txn, t.oid);
        crate::trigger::relation_dropped(storage, txn, cat, t.oid)?;
        crate::rules::relation_dropped(storage, txn, cat, t.oid)?;
        crate::policy::relation_dropped(storage, txn, cat, t.oid)?;
        crate::statext::relation_dropped(storage, txn, cat, t.oid)?;
        crate::publication::relation_dropped(storage, txn, cat, t.oid)?;
        crate::statistics::remove(storage, txn, t.oid)?;
        crate::statistics::remove(storage, txn, crate::syscat::pk_index_oid(t))?;
        for i in &t.indexes {
            storage.write(txn, CATALOG_TREE, vec![Datum::Text(names::beside(&t.name, &i.name))], WriteMode::Delete, None)?;
            crate::statistics::remove(storage, txn, i.oid)?;
            storage.drop_tree(txn, i.oid);
        }
        storage.mark_ddl(txn, t.oid)?;
    }
    Ok(())
}

/// One row goes, from the indexes too
pub(crate) fn delete_one(storage: &Storage, txn: &Txn, by: By, t: &Table, key: &[Datum], row: &Row) -> PgResult<()> {
    storage.write(txn, t.oid, key.to_vec(), WriteMode::Delete, None)?;
    remove_index_entries(storage, txn, by, t, key, row)?;
    crate::stats::count(t.oid, |c| c.deleted += 1);
    Ok(())
}

/// Every row of a table goes
pub(crate) fn delete_all(storage: &Storage, txn: &Txn, by: By, t: &Table) -> PgResult<()> {
    std::iter::once(t.oid).chain(t.indexes.iter().map(|i| i.oid)).try_for_each(|o| storage.conflict_with_readers(txn, o))?;
    storage.untracked(txn, || {
        for (key, row) in storage.scan(txn, t.oid)? {
            storage.write(txn, t.oid, key.clone(), WriteMode::Delete, None)?;
            remove_index_entries(storage, txn, by, t, &key, &row)?;
        }
        Ok(())
    })
}

/// Does the statement change temporary tables of the session only? A
/// read-only transaction may (ExecCheckXactReadOnly())
pub(crate) fn only_temporary(cat: &Catalog, info: &SessionInfo, stmt: &Statement) -> bool {
    fn targets(s: &Statement, out: &mut Vec<String>) {
        out.extend(match s {
            Statement::Insert(i) => Some(i.table.clone()),
            Statement::Update(u) => Some(u.table.clone()),
            Statement::Delete(d) => Some(d.table.clone()),
            Statement::Merge(m) => Some(m.table.clone()),
            Statement::Copy(c) if c.is_from => c.table.clone(),
            Statement::CopyFromData { stmt, .. } => stmt.table.clone(),
            _ => None,
        });
        s.with().into_iter().flat_map(|w| &w.ctes).filter_map(|c| c.dml.as_deref()).for_each(|d| targets(d, out));
    }
    if !info.temp.used.load(std::sync::atomic::Ordering::Relaxed) || defines(stmt) {
        return false;
    }
    let mut v = Vec::new();
    match crate::resolve::ready(cat, info, stmt) {
        Ok(s) => targets(&s, &mut v),
        Err(_) => return false,
    }
    !v.is_empty() && v.iter().all(|k| names::in_temp(k))
}

/// does_not_exist_skipping()
pub(crate) fn skipping(cat: &Catalog, kind: &str, n: &str) -> String {
    match names::missing_schema(cat, n) {
        Some(s) => format!("schema \"{s}\" does not exist, skipping"),
        None => format!("{kind} \"{n}\" does not exist, skipping"),
    }
}

/// Is it a command of utility()?
pub(crate) fn defines(stmt: &Statement) -> bool {
    crate::roles::is_command(stmt) || matches!(
        stmt,
        Statement::CreateTable(_)
            | Statement::CreateSchema { .. }
            | Statement::DropSchema { .. }
            | Statement::AlterSchema { .. }
            | Statement::CreateTableAs { .. }
            | Statement::CreateIndex(_)
            | Statement::CreateFunction(_)
            | Statement::AlterFunction { .. }
            | Statement::DropFunction { .. }
            | Statement::CreateTrigger(_)
            | Statement::DropTrigger { .. }
            | Statement::RenameTrigger { .. }
            | Statement::CreateRule(_)
            | Statement::DropRule { .. }
            | Statement::RenameRule { .. }
            | Statement::Policy(_)
            | Statement::EventTrigger(_)
            | Statement::Tablespace(_)
            | Statement::MoveAll { .. }
            | Statement::Foreign(_)
            | Statement::Publication(_)
            | Statement::Subscription(_)
            | Statement::DropPublication { .. }
            | Statement::CreateStats(_)
            | Statement::AlterStats { .. }
            | Statement::DropStats { .. }
            | Statement::Comment { .. }
            | Statement::CreateView(_)
            | Statement::DropView { .. }
            | Statement::CreateMatView(_)
            | Statement::RefreshMatView { .. }
            | Statement::DropMatView { .. }
            | Statement::CreateSequence { .. }
            | Statement::AlterSequence { .. }
            | Statement::DropSequence { .. }
            | Statement::CreateType { .. }
            | Statement::AlterType { .. }
            | Statement::DropType { .. }
            | Statement::CreateAggregate(_)
            | Statement::CreateOpFamily { .. }
            | Statement::CreateOpClass(_)
            | Statement::AlterOpFamily { .. }
            | Statement::AlterOpObject { .. }
            | Statement::DropOpObject { .. }
            | Statement::CreateOperator { .. }
            | Statement::CreateCast(_)
            | Statement::Cluster(_)
            | Statement::DropCast { .. }
            | Statement::CreateTsObject { .. }
            | Statement::CreateCollation { .. }
            | Statement::CreateConversion { .. }
            | Statement::RefreshCollation { .. }
            | Statement::AlterTsDictionary { .. }
            | Statement::AlterTsConfig(_)
            | Statement::AlterTsObject { .. }
            | Statement::DropTsObject { .. }
            | Statement::AlterOperator { .. }
            | Statement::DropOperator { .. }
            | Statement::AlterTable(_)
            | Statement::AlterIndexRename { .. }
            | Statement::AlterIndexOptions { .. }
            | Statement::AttachIndex { .. }
            | Statement::DropIndex { .. }
            | Statement::DropTable { .. }
            | Statement::Truncate { .. }
    )
}

/// should_output_to_client()
pub(crate) fn client_wants(settings: &std::collections::BTreeMap<String, String>, severity: &str) -> bool {
    let rank = |s: &str| match s {
        s if s.starts_with("debug") => 0,
        "log" => 1,
        "info" => 2,
        "notice" => 3,
        "warning" => 4,
        _ => 5,
    };
    let min = settings.get("client_min_messages").map_or("notice", String::as_str);
    severity == "INFO" || rank(&severity.to_lowercase()) >= rank(min)
}

/// The check and assign hooks of a setting: the value it gets
pub(crate) fn check_setting(name: &str, value: &str) -> PgResult<String> {
    Ok(match name {
        "default_transaction_isolation" | "default_transaction_read_only" | "default_transaction_deferrable" => match mode_setting(name, value)? {
            TxnMode::Isolation(l) => l.name().to_string(),
            TxnMode::ReadOnly(b) | TxnMode::Deferrable(b) => if b { "on" } else { "off" }.to_string(),
        },
        "password_encryption" => match value.to_lowercase().as_str() {
            v @ ("md5" | "scram-sha-256") => v.to_string(),
            _ => return Err(PgError::new(code::INVALID_PARAMETER_VALUE, format!("invalid value for parameter \"{name}\": \"{value}\"")).with_hint("Available values: md5, scram-sha-256.")),
        },
        "createrole_self_grant" => match value.split(',').map(str::trim).find(|w| !w.is_empty() && !w.eq_ignore_ascii_case("set") && !w.eq_ignore_ascii_case("inherit")) {
            Some(w) => return Err(PgError::new(code::INVALID_PARAMETER_VALUE, format!("invalid value for parameter \"{name}\": \"{value}\"")).with_detail(format!("Unrecognized key word: \"{w}\"."))),
            None => value.to_string(),
        },
        "scram_iterations" => match value.parse::<i64>() {
            Ok(n) if (1..=2147483647).contains(&n) => n.to_string(),
            Ok(n) => return pg_err!(code::INVALID_PARAMETER_VALUE, "{n} is outside the valid range for parameter \"{name}\" (1 .. 2147483647)"),
            Err(_) => return pg_err!(code::INVALID_PARAMETER_VALUE, "invalid value for parameter \"{name}\": \"{value}\""),
        },
        // the planner's (guc_parameters.dat)
        "seq_page_cost" | "random_page_cost" | "cpu_tuple_cost" | "cpu_index_tuple_cost" | "cpu_operator_cost" | "hash_mem_multiplier" => {
            let (least, most, range) = if name == "hash_mem_multiplier" { (1.0, 1000.0, "1 .. 1000") } else { (0.0, f64::MAX, "0 .. 1.79769e+308") };
            match value.trim().parse::<f64>() {
                Ok(n) if n >= least && n <= most => crate::types::float_out(n),
                Ok(n) => return pg_err!(code::INVALID_PARAMETER_VALUE, "{} is outside the valid range for parameter \"{name}\" ({range})", crate::types::float_out(n)),
                Err(_) => return pg_err!(code::INVALID_PARAMETER_VALUE, "invalid value for parameter \"{name}\": \"{value}\""),
            }
        }
        "temp_file_limit" if value.trim() == "-1" => "-1".to_string(),
        "work_mem" | "effective_cache_size" | "temp_file_limit" => {
            let (unit, least, label) = match name {
                "work_mem" => (1024.0, 64.0, " kB"),
                "temp_file_limit" => (1024.0, -1.0, " kB"),
                _ => (8192.0, 1.0, ""),
            };
            let Some(bytes) = crate::costsize::memory_setting(value, unit) else {
                let e = PgError::new(code::INVALID_PARAMETER_VALUE, format!("invalid value for parameter \"{name}\": \"{value}\""));
                return Err(if value.trim_start().starts_with(|c: char| c.is_ascii_digit()) { e.with_hint("Valid units for this parameter are \"B\", \"kB\", \"MB\", \"GB\", and \"TB\".") } else { e });
            };
            let n = (bytes / unit).round_ties_even();
            if n < least || n > 2147483647.0 {
                return pg_err!(code::INVALID_PARAMETER_VALUE, "{n}{label} is outside the valid range for parameter \"{name}\" ({least}{label} .. 2147483647{label})");
            }
            let kb = n * unit / 1024.0;
            let units = [("TB", 1073741824.0), ("GB", 1048576.0), ("MB", 1024.0), ("kB", 1.0)];
            units.iter().find(|u| kb % u.1 == 0.0).map_or_else(String::new, |(u, n)| format!("{}{u}", kb / n))
        }
        n if n.starts_with("enable_") && crate::guc_names::known(n) => match crate::roles::parse_bool(value) {
            Some(b) => if b { "on" } else { "off" }.to_string(),
            None => return pg_err!(code::INVALID_PARAMETER_VALUE, "parameter \"{name}\" requires a Boolean value"),
        },
        "md5_password_warnings" | "row_security" => match crate::roles::parse_bool(value) {
            Some(b) => if b { "on" } else { "off" }.to_string(),
            None => return pg_err!(code::INVALID_PARAMETER_VALUE, "parameter \"{name}\" requires a Boolean value"),
        },
        // an empty path shows as ""
        "default_tablespace" | "temp_tablespaces" => {
            if let Some(cat) = crate::syscat::current_catalog() {
                crate::tablespace::check_setting(name, value, &cat, None)?;
            }
            value.to_string()
        }
        // check_default_text_search_config()
        "default_text_search_config" => match crate::syscat::current_catalog() {
            Some(cat) if !value.is_empty() => {
                use crate::tsearch::objects::{named, Class};
                let found = names::from_text(value).and_then(|n| named(&cat, Class::Config, &n));
                match found {
                    Ok(Some(c)) => names::full(&c.key),
                    _ => return pg_err!(code::INVALID_PARAMETER_VALUE, "invalid value for parameter \"{name}\": \"{value}\""),
                }
            }
            _ => value.to_string(),
        },
        "search_path" if value.trim().is_empty() => "\"\"".to_string(),
        "timezone" => {
            crate::datetime::zone_from_setting(value)?.name().to_string()
        }
        // check_client_encoding()
        "client_encoding" => match crate::encoding::number(value) {
            -1 => return pg_err!(code::INVALID_PARAMETER_VALUE, "invalid value for parameter \"{name}\": \"{value}\""),
            // (for old drivers)
            _ if value == "UNICODE" => value.to_string(),
            e => crate::encoding::name(e).to_string(),
        },
        "datestyle" => {
            let now = crate::datetime::ctx();
            let (style, order) = crate::adt::datetime::parse_datestyle(value, (now.date_style, now.date_order))
                .map_err(|d| PgError::new(code::INVALID_PARAMETER_VALUE, format!("invalid value for parameter \"DateStyle\": \"{value}\"")).with_detail(d))?;
            crate::adt::datetime::show_datestyle(style, order)
        }
        "client_min_messages" => match value.to_lowercase().as_str() {
            "debug" => "debug2".to_string(),
            v @ ("debug5" | "debug4" | "debug3" | "debug2" | "debug1" | "log" | "info" | "notice" | "warning" | "error") => v.to_string(),
            _ => {
                return Err(PgError::new(code::INVALID_PARAMETER_VALUE, format!("invalid value for parameter \"client_min_messages\": \"{value}\"")).with_hint("Available values: debug5, debug4, debug3, debug2, debug1, log, notice, warning, error."));
            }
        },
        "plpgsql.print_strict_params" => match value.to_lowercase().as_str() {
            "on" | "true" | "yes" | "1" | "t" | "y" => "on".to_string(),
            "off" | "false" | "no" | "0" | "f" | "n" | "" => "off".to_string(),
            _ => return pg_err!(code::INVALID_PARAMETER_VALUE, "parameter \"plpgsql.print_strict_params\" requires a Boolean value"),
        },
        "statement_timeout" | "lock_timeout" | "deadlock_timeout" | "transaction_timeout" | "idle_in_transaction_session_timeout" | "idle_session_timeout" => {
            let ms = parse_millis(name, value)?;
            // convert_int_from_base_unit(): the largest unit that fits
            let units = [("d", 86_400_000), ("h", 3_600_000), ("min", 60_000), ("s", 1000), ("ms", 1)];
            match units.iter().find(|u| ms > 0 && ms % u.1 == 0) {
                Some((u, n)) => format!("{}{u}", ms / n),
                None => "0".into(),
            }
        }
        "extra_float_digits" => match value.trim().parse::<i32>() {
            Ok(n) if (-15..=3).contains(&n) => n.to_string(),
            Ok(n) => return pg_err!(code::INVALID_PARAMETER_VALUE, "{n} is outside the valid range for parameter \"extra_float_digits\" (-15 .. 3)"),
            Err(_) => return pg_err!(code::INVALID_PARAMETER_VALUE, "invalid value for parameter \"extra_float_digits\": \"{value}\""),
        },
        "bytea_output" => crate::adt::bytea::parse_output_setting(value)?.to_string(),
        "intervalstyle" => match crate::adt::datetime::parse_intervalstyle(value) {
            Some((_, v)) => v.to_string(),
            None => {
                return Err(PgError::new(code::INVALID_PARAMETER_VALUE, format!("invalid value for parameter \"IntervalStyle\": \"{value}\""))
                    .with_hint("Available values: postgres, postgres_verbose, sql_standard, iso_8601."));
            }
        },
        n if n.contains('.') && !valid_custom_name(n) => {
            return Err(PgError::new("42602", format!("invalid configuration parameter name \"{name}\"")).with_detail("Custom parameter names must be two or more simple identifiers separated by dots."));
        }
        n if !crate::guc_names::known(n) => return pg_err!(code::UNDEFINED_OBJECT, "unrecognized configuration parameter \"{name}\""),
        n => match crate::guc::find(n) {
            Some(g) => g.check(value)?,
            None => value.to_string(),
        },
    })
}

/// valid_custom_variable_name()
fn valid_custom_name(n: &str) -> bool {
    let start = |c: char| c.is_ascii_alphabetic() || c == '_' || !c.is_ascii();
    n.split('.').all(|w| w.starts_with(start) && w.chars().all(|c| start(c) || c.is_ascii_digit() || c == '$'))
}

/// parse_int() of a setting in milliseconds
fn parse_millis(name: &str, value: &str) -> PgResult<i64> {
    let v = value.trim();
    let digits = v.find(|c: char| !c.is_ascii_digit() && !matches!(c, '.' | '-' | '+')).unwrap_or(v.len());
    let bad = || PgError::new(code::INVALID_PARAMETER_VALUE, format!("invalid value for parameter \"{name}\": \"{value}\""));
    let n: f64 = v[..digits].parse().map_err(|_| bad())?;
    let factor = match v[digits..].trim() {
        "" | "ms" => 1.0,
        "us" => 0.001,
        "s" => 1000.0,
        "min" => 60_000.0,
        "h" => 3_600_000.0,
        "d" => 86_400_000.0,
        _ => return Err(bad().with_hint("Valid units for this parameter are \"us\", \"ms\", \"s\", \"min\", \"h\", and \"d\".")),
    };
    let ms = (n * factor).round();
    let min = if name == "deadlock_timeout" { 1 } else { 0 };
    if ms < min as f64 || ms > i32::MAX as f64 {
        return pg_err!(code::INVALID_PARAMETER_VALUE, "{ms} ms is outside the valid range for parameter \"{name}\" ({min} ms .. 2147483647 ms)");
    }
    Ok(ms as i64)
}

/// ClassifyUtilityCommandAsReadOnly() and ExecCheckXactReadOnly(): the
/// command's name, if a read-only transaction cannot run it
pub(crate) fn writes(s: &Statement) -> Option<&'static str> {
    Some(match s {
        Statement::Insert(_) => "INSERT",
        Statement::Update(_) => "UPDATE",
        Statement::Delete(_) => "DELETE",
        Statement::Merge(_) => "MERGE",
        // (one that runs its statement)
        Statement::Explain { options, stmt } if crate::explain::options(options).is_ok_and(|o| o.analyze) => return writes(stmt),
        Statement::Select(s) if crate::ast::modifying(&s.with).is_some() => "SELECT",
        Statement::Select(s) if s.set_op.is_none() && !s.locking.is_empty() => match s.locking[0].strength {
            LockStrength::Update => "SELECT FOR UPDATE",
            LockStrength::NoKeyUpdate => "SELECT FOR NO KEY UPDATE",
            LockStrength::Share => "SELECT FOR SHARE",
            LockStrength::KeyShare => "SELECT FOR KEY SHARE",
        },
        Statement::Copy(c) if c.query.as_ref().is_some_and(|q| crate::ast::modifying(&q.with).is_some()) => "SELECT",
        Statement::Copy(c) if c.is_from => "COPY FROM",
        Statement::CopyFromData { .. } => "COPY FROM",
        Statement::CreateTable(c) if c.foreign.is_some() => "CREATE FOREIGN TABLE",
        Statement::CreateTable(_) => "CREATE TABLE",
        Statement::CreateSchema { .. } => "CREATE SCHEMA",
        Statement::DropSchema { .. } => "DROP SCHEMA",
        Statement::AlterSchema { .. } => "ALTER SCHEMA",
        Statement::CreateTableAs { select_into: true, .. } => "SELECT INTO",
        Statement::CreateTableAs { .. } => "CREATE TABLE AS",
        Statement::DropTable { foreign: true, .. } => "DROP FOREIGN TABLE",
        Statement::DropTable { .. } => "DROP TABLE",
        Statement::AlterTable(a) if a.foreign => "ALTER FOREIGN TABLE",
        Statement::CreateIndex(_) => "CREATE INDEX",
        Statement::DropIndex { .. } => "DROP INDEX",
        Statement::AttachIndex { .. } => "ALTER INDEX",
        Statement::AlterTable(a) if a.view => "ALTER VIEW",
        Statement::AlterTable(a) if a.matview => "ALTER MATERIALIZED VIEW",
        Statement::AlterTable(_) => "ALTER TABLE",
        Statement::AlterIndexRename { .. } | Statement::AlterIndexOptions { .. } => "ALTER INDEX",
        Statement::Truncate { .. } => "TRUNCATE TABLE",
        Statement::CreateSequence { .. } => "CREATE SEQUENCE",
        Statement::AlterSequence { .. } => "ALTER SEQUENCE",
        Statement::DropSequence { .. } => "DROP SEQUENCE",
        Statement::CreateType { def: crate::ast::TypeDef::Domain { .. }, .. } => "CREATE DOMAIN",
        Statement::CreateType { .. } => "CREATE TYPE",
        Statement::AlterType { domain, .. } => if *domain { "ALTER DOMAIN" } else { "ALTER TYPE" },
        Statement::DropType { domain, .. } => if *domain { "DROP DOMAIN" } else { "DROP TYPE" },
        Statement::CreateAggregate(_) => "CREATE AGGREGATE",
        Statement::CreateOpFamily { .. } => "CREATE OPERATOR FAMILY",
        Statement::CreateOpClass(_) => "CREATE OPERATOR CLASS",
        Statement::AlterOpFamily { .. } => "ALTER OPERATOR FAMILY",
        Statement::AlterOpObject { class, .. } => if *class { "ALTER OPERATOR CLASS" } else { "ALTER OPERATOR FAMILY" },
        Statement::DropOpObject { class, .. } => if *class { "DROP OPERATOR CLASS" } else { "DROP OPERATOR FAMILY" },
        Statement::CreateOperator { .. } => "CREATE OPERATOR",
        Statement::CreateCast(_) => "CREATE CAST",
        Statement::Cluster(c) => if c.repack { "REPACK" } else { "CLUSTER" },
        Statement::DropCast { .. } => "DROP CAST",
        Statement::CreateTsObject { class, .. } => match class {
            TsClass::Parser => "CREATE TEXT SEARCH PARSER",
            TsClass::Dictionary => "CREATE TEXT SEARCH DICTIONARY",
            TsClass::Template => "CREATE TEXT SEARCH TEMPLATE",
            TsClass::Config => "CREATE TEXT SEARCH CONFIGURATION",
            TsClass::Collation => "CREATE COLLATION",
            TsClass::Conversion => "CREATE CONVERSION",
        },
        Statement::CreateCollation { .. } => "CREATE COLLATION",
        Statement::CreateConversion { .. } => "CREATE CONVERSION",
        Statement::RefreshCollation { .. } => "ALTER COLLATION",
        Statement::AlterTsDictionary { .. } => "ALTER TEXT SEARCH DICTIONARY",
        Statement::AlterTsConfig(_) => "ALTER TEXT SEARCH CONFIGURATION",
        Statement::AlterTsObject { class, .. } => match class {
            TsClass::Parser => "ALTER TEXT SEARCH PARSER",
            TsClass::Dictionary => "ALTER TEXT SEARCH DICTIONARY",
            TsClass::Template => "ALTER TEXT SEARCH TEMPLATE",
            TsClass::Config => "ALTER TEXT SEARCH CONFIGURATION",
            TsClass::Collation => "ALTER COLLATION",
            TsClass::Conversion => "ALTER CONVERSION",
        },
        Statement::DropTsObject { class, .. } => match class {
            TsClass::Parser => "DROP TEXT SEARCH PARSER",
            TsClass::Dictionary => "DROP TEXT SEARCH DICTIONARY",
            TsClass::Template => "DROP TEXT SEARCH TEMPLATE",
            TsClass::Config => "DROP TEXT SEARCH CONFIGURATION",
            TsClass::Collation => "DROP COLLATION",
            TsClass::Conversion => "DROP CONVERSION",
        },
        Statement::AlterOperator { .. } => "ALTER OPERATOR",
        Statement::DropOperator { .. } => "DROP OPERATOR",
        Statement::Comment { .. } => "COMMENT",
        Statement::CreateView(_) => "CREATE VIEW",
        Statement::DropView { .. } => "DROP VIEW",
        Statement::CreateMatView(_) => "CREATE MATERIALIZED VIEW",
        Statement::RefreshMatView { .. } => "REFRESH MATERIALIZED VIEW",
        Statement::DropMatView { .. } => "DROP MATERIALIZED VIEW",
        Statement::CreateTrigger(_) => "CREATE TRIGGER",
        Statement::DropTrigger { .. } => "DROP TRIGGER",
        Statement::RenameTrigger { .. } => "ALTER TRIGGER",
        Statement::CreateRule(_) => "CREATE RULE",
        Statement::DropRule { .. } => "DROP RULE",
        Statement::RenameRule { .. } => "ALTER RULE",
        Statement::CreateStats(_) => "CREATE STATISTICS",
        Statement::AlterStats { .. } => "ALTER STATISTICS",
        Statement::DropStats { .. } => "DROP STATISTICS",
        Statement::Foreign(f) => crate::foreign::tag(f),
        Statement::Publication(p) if matches!(p.cmd, crate::ast::PublicationCmd::Create { .. }) => "CREATE PUBLICATION",
        Statement::Publication(_) => "ALTER PUBLICATION",
        Statement::DropPublication { .. } => "DROP PUBLICATION",
        Statement::EventTrigger(s) => crate::event_trigger::tag(s),
        Statement::Tablespace(s) => crate::tablespace::tag(s),
        Statement::CreateAsExecute { .. } => "CREATE TABLE AS",
        Statement::MoveAll { kind, .. } => crate::tablespace::move_tag(*kind),
        Statement::Grant(g) => if g.grant { "GRANT" } else { "REVOKE" },
        Statement::DefaultPrivileges { .. } => "ALTER DEFAULT PRIVILEGES",
        Statement::DropOwned { .. } => "DROP OWNED",
        Statement::ReassignOwned { .. } => "REASSIGN OWNED",
        Statement::AlterLargeObject { .. } => "ALTER LARGE OBJECT",
        Statement::GrantRole { grant, .. } => if *grant { "GRANT ROLE" } else { "REVOKE ROLE" },
        Statement::CreateRole { .. } => "CREATE ROLE",
        Statement::AlterRole { .. } | Statement::AlterRoleSet { .. } | Statement::RenameRole { .. } => "ALTER ROLE",
        Statement::DropRole { .. } => "DROP ROLE",
        Statement::AlterDatabaseOwner { .. } => "ALTER DATABASE",
        Statement::Subscription(s) => crate::subscription::tag(s),
        Statement::Policy(p) => match p.cmd {
            crate::ast::PolicyCmd::Create { .. } => "CREATE POLICY",
            crate::ast::PolicyCmd::Drop { .. } => "DROP POLICY",
            _ => "ALTER POLICY",
        },
        Statement::CreateFunction(c) if c.procedure => "CREATE PROCEDURE",
        Statement::CreateFunction(_) => "CREATE FUNCTION",
        Statement::AlterFunction { kind, .. } => match kind {
            crate::ast::RoutineKind::Function => "ALTER FUNCTION",
            crate::ast::RoutineKind::Procedure => "ALTER PROCEDURE",
            crate::ast::RoutineKind::Routine => "ALTER ROUTINE",
            crate::ast::RoutineKind::Aggregate => "ALTER AGGREGATE",
        },
        Statement::DropFunction { kind, .. } => match kind {
            crate::ast::RoutineKind::Function => "DROP FUNCTION",
            crate::ast::RoutineKind::Procedure => "DROP PROCEDURE",
            crate::ast::RoutineKind::Routine => "DROP ROUTINE",
            crate::ast::RoutineKind::Aggregate => "DROP AGGREGATE",
        },
        _ => return None,
    })
}

pub struct Session {
    db: Arc<Database>,
    /// cancels the running statement, from any thread
    pub interrupt: crate::interrupt::Interrupt,
    txn: Option<TxnState>,
    pub info: SessionInfo,
    settings: BTreeMap<String, String>,
    /// those that the client was told of
    reported: Option<Arc<BTreeMap<String, String>>>,
    /// session_timezone
    tz: crate::datetime::Tz,
    /// the transaction's deferred RI checks and SET CONSTRAINTS state
    ri: crate::ri::RiState,
    /// the statement runs in its own transaction
    autocommit_stmt: bool,
    /// transaction_timeout has been set
    new_limit: bool,
    /// for the CALL or DO about to run: the transaction that it may end
    /// (without its handle)
    procedure: Option<TxnState>,
    /// it has ended that, and this is the one after
    renewed: Option<TxnState>,
    /// a COPY FROM STDIN waiting for its data
    pending_copy: Option<Box<CopyStmt>>,
    /// what comes after it in the query string
    after_copy: Vec<Statement>,
    copy_buf: Vec<u8>,
    /// it sent more than a statement may use
    copy_too_large: bool,
    /// PREPARE'd statements: the statement and its parameter types
    prepared: Arc<Mutex<PreparedStatements>>,
    /// open cursors (DECLARE), with their rows materialized
    cursors: Arc<Mutex<Cursors>>,
    /// what deferred triggers had to say at the end of the transaction
    late_notices: Vec<(&'static str, String)>,
    /// what the transaction block has set
    guc: Option<Guc>,
    /// the values of session_authorization and role that info.me is from
    identity: [String; 2],
    /// execute_stmt() calls itself
    depth: usize,
    superuser: bool,
    /// the client, if it wants rows as they come
    pub dest: Option<std::cell::RefCell<Box<dyn crate::dest::DestReceiver>>>,
    /// the statement that runs, if it is one that is kept
    source: Option<Arc<Kept>>,
}

pub type PreparedStatements = HashMap<String, Prepared>;

/// PreparedStatement and its CachedPlanSource
#[derive(Debug, Clone)]
pub struct Prepared {
    pub stmt: Arc<Kept>,
    pub types: Vec<DataType>,
    /// the types of the columns of its result
    pub result: Option<Vec<u32>>,
    pub text: Arc<str>,
    pub time: i64,
    /// PREPARE, not a message of the client's protocol
    pub from_sql: bool,
    /// how often it ran. PostgreSQL makes plans for the values of the
    /// parameters at first: "generic" counts the statements without any
    pub custom: i64,
    pub generic: i64,
}

/// ExecSupportsBackwardScan(): whether PostgreSQL would run the plan
/// backward without SCROLL
fn runs_backward(p: &crate::plan::Plan) -> bool {
    use crate::plan::Plan;
    match p {
        Plan::Project { input, exprs } => !exprs.iter().any(BExpr::returns_set) && runs_backward(input),
        Plan::Filter { input, .. } | Plan::OneTimeFilter { input, .. } | Plan::Trim { input, .. } | Plan::Limit { input, .. } | Plan::LockRows { input, .. } => runs_backward(input),
        Plan::Append(a) => a.parts.iter().all(|p| runs_backward(&p.plan)),
        Plan::SubqueryScan { query, .. } => runs_backward(&query.plan),
        Plan::Sort { presorted, .. } => *presorted == 0,
        Plan::With { input, .. } => runs_backward(input),
        Plan::CteScan { .. } => true,
        Plan::SeqScan { .. } | Plan::IndexScan { .. } | Plan::FunctionScan { .. } | Plan::ValuesScan { .. } | Plan::Values { .. } => true,
        _ => false,
    }
}

/// A cursor: its query's result, read with FETCH / MOVE
pub(crate) type Cursors = HashMap<String, Cursor>;

#[derive(Debug)]
pub(crate) struct Cursor {
    pub columns: Vec<OutputColumn>,
    pub rows: crate::spill::Store,
    /// 0: before the first row; rows.len() + 1: after the last
    pub pos: usize,
    pub hold: bool,
    /// declared in the running transaction
    pub in_txn: bool,
    pub binary: bool,
    pub scroll: bool,
    /// NO SCROLL
    pub forward: bool,
    pub text: Arc<str>,
    pub created: i64,
    /// a loop goes over it: it stays when the transaction ends
    pub pinned: bool,
    /// None: it is not of a SELECT
    pub places: Option<crate::cursors::Places>,
}

impl Cursor {
    /// PortalRunFetch(): the rows a FETCH returns (or MOVE passes)
    pub fn fetch(&mut self, dir: &crate::ast::FetchDir, out: &mut dyn FnMut(&Row) -> PgResult<()>) -> PgResult<()> {
        use crate::ast::FetchDir as D;
        let n = self.rows.len() as i64;
        let back = match dir {
            D::Absolute(a) => *a < 0 || (self.pos > 0 && (*a <= self.pos as i64 || *a - 1 <= self.pos as i64 / 2)),
            D::Relative(r) => *r < 0,
            D::Forward(c) => c.is_some_and(|c| c < 0),
            D::Backward(c) => c.is_none_or(|c| c > 0),
        };
        if back && self.forward {
            return Err(PgError::new("55000", "cursor can only scan forward").with_hint("Declare it with SCROLL option to enable backward scan."));
        }
        let mut pos = self.pos as i64;
        match dir {
            D::Forward(k) => {
                let k = k.unwrap_or(i64::MAX);
                let mut taken = 0;
                while taken < k {
                    if pos >= n {
                        pos = n + 1;
                        break;
                    }
                    pos += 1;
                    out(self.rows.get(pos as usize - 1)?)?;
                    taken += 1;
                }
            }
            D::Backward(k) => {
                let k = k.unwrap_or(i64::MAX);
                let mut taken = 0;
                while taken < k {
                    if pos <= 1 {
                        pos = 0;
                        break;
                    }
                    pos -= 1;
                    out(self.rows.get(pos as usize - 1)?)?;
                    taken += 1;
                }
            }
            D::Absolute(a) => {
                pos = if *a >= 0 { *a } else { n + 1 + a };
                pos = pos.clamp(0, n + 1);
                if pos >= 1 && pos <= n {
                    out(self.rows.get(pos as usize - 1)?)?;
                }
            }
            D::Relative(r) => {
                pos = (pos + r).clamp(0, n + 1);
                if pos >= 1 && pos <= n {
                    out(self.rows.get(pos as usize - 1)?)?;
                }
            }
        }
        self.pos = pos as usize;
        Ok(())
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        if self.interrupt.is_terminated() {
            self.db.stats.db(|d| d.killed += 1);
        }
        // a connection that goes away aborts its transaction
        if let Some(t) = self.txn.take() {
            let _ = self.db.storage.abort(t.txn);
        }
        // its temporary relations go with it. If something keeps them,
        // nobody else gets their schema
        self.settings = default_settings();
        self.info.settings = Arc::new(self.settings.clone());
        let gone = match self.drop_temp() {
            Ok(()) => true,
            Err(e) => {
                eprintln!("the temporary relations of a session cannot be removed: {}", e.message);
                false
            }
        };
        if gone && let Some(n) = self.info.temp.schema.strip_prefix("pg_temp_").and_then(|n| n.parse().ok()) {
            self.db.slots.lock().unwrap_or_else(|e| e.into_inner()).remove(&n);
        }
        self.db.storage.unlock_session(self.info.pid);
        self.db.storage.notifications.leave(self.info.pid);
    }
}

pub(crate) fn default_settings() -> BTreeMap<String, String> {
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
        ("row_security", "on"),
        ("default_statistics_target", "100"),
        ("seq_page_cost", "1"),
        ("random_page_cost", "4"),
        ("cpu_tuple_cost", "0.01"),
        ("cpu_index_tuple_cost", "0.005"),
        ("cpu_operator_cost", "0.0025"),
        ("effective_cache_size", "4GB"),
        ("work_mem", "4MB"),
        ("temp_file_limit", "-1"),
        ("hash_mem_multiplier", "2"),
        ("transaction_isolation", "read committed"),
        ("transaction_read_only", "off"),
        ("transaction_deferrable", "off"),
        ("default_transaction_isolation", "read committed"),
        ("default_transaction_read_only", "off"),
        ("default_transaction_deferrable", "off"),
        ("client_min_messages", "notice"),
        ("application_name", ""),
        ("extra_float_digits", "1"),
        ("max_identifier_length", "63"),
        ("is_superuser", "on"),
        ("default_table_access_method", "orioledb"),
        // (what initdb writes into postgresql.conf)
        ("default_text_search_config", "pg_catalog.english"),
        ("enable_indexscan", "on"),
        ("enable_bitmapscan", "on"),
        ("enable_async_append", "on"),
        ("enable_distinct_reordering", "on"),
        ("enable_eager_aggregate", "on"),
        ("enable_gathermerge", "on"),
        ("enable_group_by_reordering", "on"),
        ("enable_incremental_sort", "on"),
        ("enable_memoize", "on"),
        ("enable_parallel_append", "on"),
        ("enable_parallel_hash", "on"),
        ("enable_partition_pruning", "on"),
        ("enable_partitionwise_aggregate", "off"),
        ("enable_partitionwise_join", "off"),
        ("enable_presorted_aggregate", "on"),
        ("enable_self_join_elimination", "on"),
        ("enable_tidscan", "on"),
        ("enable_hashagg", "on"),
        ("enable_hashjoin", "on"),
        ("enable_indexonlyscan", "on"),
        ("enable_material", "on"),
        ("enable_mergejoin", "on"),
        ("enable_nestloop", "on"),
        ("enable_seqscan", "on"),
        ("enable_sort", "on"),
        ("bytea_output", "hex"),
        ("statement_timeout", "0"),
        ("lock_timeout", "0"),
        ("deadlock_timeout", "1s"),
        ("transaction_timeout", "0"),
        ("idle_in_transaction_session_timeout", "0"),
        ("idle_session_timeout", "0"),
        ("password_encryption", "scram-sha-256"),
        ("scram_iterations", "4096"),
        ("createrole_self_grant", ""),
        ("md5_password_warnings", "on"),
    ] {
        m.insert(k.to_string(), v.to_string());
    }
    m
}

/// Rows for the executor: scans go to storage under the transaction's snapshot.
pub(crate) struct TxnRows<'a> {
    storage: &'a Storage,
    txn: &'a Txn,
    catalog: &'a Catalog,
}

impl<'a> TxnRows<'a> {
    pub(crate) fn new(storage: &'a Storage, txn: &'a Txn, catalog: &'a Catalog) -> Self {
        TxnRows { storage, txn, catalog }
    }
}

/// A row with its key, if the table was asked for that way
fn keyed(table: &str, (mut key, mut row): (Vec<Datum>, Row)) -> Row {
    if table.starts_with(crate::catalog::KEYED) {
        row.append(&mut key);
    }
    row
}

impl TxnRows<'_> {
    /// Those who read a table wait only for who has it for himself alone
    /// Can the rows of a query go to the client as they come? If so, its
    /// tables are locked now: see dest.rs
    pub(crate) fn ready_to_stream(&self, q: &crate::plan::Query) -> PgResult<bool> {
        let Some(tables) = crate::dest::only_reads(q) else { return Ok(false) };
        for t in tables {
            let t = self.catalog.scanned(&t).ok_or_else(|| self.catalog.missing(&t))?;
            self.read_lock(t)?;
        }
        Ok(true)
    }

    fn read_lock(&self, t: &Table) -> PgResult<()> {
        crate::foreign::check_reachable(self.catalog, t)?;
        crate::matview::check_scannable(t)?;
        if crate::names::in_temp(&t.name) {
            self.storage.exempt(self.txn, std::iter::once(t.oid).chain(t.indexes.iter().map(|i| i.oid)));
        }
        self.storage.lock_for_read(self.txn, t.oid)
    }
}

/// The oid of a table's index by its name
fn index_oid(t: &Table, index: &str) -> u32 {
    match t.indexes.iter().find(|i| i.name == index) {
        Some(i) => i.oid,
        None => crate::inherit::indexes(t).into_iter().find(|i| i.name == index).map_or(0, |i| i.oid),
    }
}

impl RowSource for TxnRows<'_> {
    fn scan(&self, table: &str) -> PgResult<Vec<Row>> {
        let t = self
            .catalog
            .scanned(table)
            .ok_or_else(|| PgError::new(code::UNDEFINED_TABLE, format!("relation \"{table}\" does not exist")))?;
        self.read_lock(t)?;
        let rows = self.storage.scan(self.txn, t.oid)?;
        crate::stats::scanned(t.oid, rows.len());
        Ok(rows.into_iter().map(|r| keyed(table, r)).collect())
    }

    fn scan_first(&self, table: &str, n: usize, keep: Option<&[bool]>) -> PgResult<(Vec<Row>, Option<Vec<Datum>>)> {
        if table.starts_with(crate::catalog::KEYED) {
            return Ok((self.scan(table)?, None));
        }
        let t = self.catalog.scanned(table).ok_or_else(|| self.catalog.missing(table))?;
        self.read_lock(t)?;
        let (rows, next) = self.storage.scan_first(self.txn, t.oid, None, n, keep)?;
        crate::stats::scanned(t.oid, rows.len());
        Ok((rows, next))
    }

    fn scan_after(&self, table: &str, key: Vec<Datum>) -> PgResult<Vec<Row>> {
        let t = self.catalog.scanned(table).ok_or_else(|| self.catalog.missing(table))?;
        let rows = self.storage.scan_after(self.txn, t.oid, key)?;
        crate::stats::count(t.oid, |c| c.returned += rows.len() as i64);
        Ok(rows)
    }

    fn scan_next(&self, table: &str, key: Vec<Datum>, n: usize, keep: Option<&[bool]>) -> PgResult<(Vec<Row>, Option<Vec<Datum>>)> {
        let t = self.catalog.scanned(table).ok_or_else(|| self.catalog.missing(table))?;
        let (rows, next) = self.storage.scan_first(self.txn, t.oid, Some(key), n, keep)?;
        crate::stats::count(t.oid, |c| c.returned += rows.len() as i64);
        Ok((rows, next))
    }

    fn index_scan(&self, table: &str, index: &str, range: &KeyRange, keep: Option<&[bool]>) -> PgResult<Vec<Row>> {
        let t = self.catalog.scanned(table).ok_or_else(|| self.catalog.missing(table))?;
        self.read_lock(t)?;
        let rows = rows_by_index(self.storage, self.txn, self.catalog, t, index, range, keep)?;
        crate::stats::by_index(index_oid(t, index), rows.len());
        Ok(rows.into_iter().map(|r| keyed(table, r)).collect())
    }

    fn index_scan_all(&self, table: &str, index: &str, ranges: &[KeyRange], keep: Option<&[bool]>) -> PgResult<Vec<Row>> {
        let t = self.catalog.scanned(table).ok_or_else(|| self.catalog.missing(table))?;
        self.read_lock(t)?;
        let rows = rows_by_index_ranges(self.storage, self.txn, self.catalog, t, index, ranges, keep)?;
        crate::stats::by_index(index_oid(t, index), rows.len());
        Ok(rows.into_iter().map(|r| keyed(table, r)).collect())
    }

    fn bitmap(&self, table: &str, b: &crate::exec::Found, keep: Option<&[bool]>) -> PgResult<(Vec<Row>, Vec<u64>)> {
        let t = self.catalog.scanned(table).ok_or_else(|| self.catalog.missing(table))?;
        self.read_lock(t)?;
        let (rows, counts) = rows_by_bitmap(self.storage, self.txn, self.catalog, t, b, keep)?;
        Ok((rows.into_iter().map(|r| keyed(table, r)).collect(), counts))
    }

    fn index_some(&self, table: &str, index: &str, range: &KeyRange, back: bool, n: usize, keep: Option<&[bool]>) -> PgResult<(Vec<Row>, Option<KeyRange>)> {
        let t = self.catalog.scanned(table).ok_or_else(|| self.catalog.missing(table))?;
        self.read_lock(t)?;
        let secondary = t.indexes.iter().find(|i| i.name == index);
        let (found, last) = self.storage.scan_some(self.txn, secondary.map_or(t.oid, |i| i.oid), range, back, n, if secondary.is_none() { keep } else { None })?;
        crate::stats::by_index(index_oid(t, index), found.len());
        let mut rows = Vec::with_capacity(found.len());
        for (mut key, row) in found {
            match secondary {
                None => rows.push(keyed(table, (key, row))),
                Some(i) => {
                    let pk = key.split_off(i.columns.len());
                    rows.extend(self.storage.get_some(self.txn, t.oid, &pk, keep)?.map(|r| keyed(table, (pk, r))));
                }
            }
        }
        Ok((rows, last.map(|k| after(range, k, back))))
    }

    fn index_only(&self, table: &str, index: &str, range: &KeyRange, back: bool, n: usize) -> PgResult<(Vec<Row>, Option<KeyRange>, bool)> {
        let t = self.catalog.scanned(table).ok_or_else(|| self.catalog.missing(table))?;
        let Some(i) = t.indexes.iter().find(|i| i.name == index) else {
            // (the primary key's tree has the rows)
            return self.index_some(table, index, range, back, n, None).map(|(r, k)| (r, k, false));
        };
        if !i.columns.iter().all(|&c| c == crate::catalog::EXPR || same_if_equal(&t.columns[c].ty)) {
            return self.index_some(table, index, range, back, n, None).map(|(r, k)| (r, k, true));
        }
        self.read_lock(t)?;
        // (entries have versions as rows do: those that are seen here are
        // of rows that are seen)
        let (found, last) = self.storage.scan_some(self.txn, i.oid, range, back, n, None)?;
        let make = |(key, included): (Vec<Datum>, Row)| {
            let mut row = vec![Datum::Null; t.columns.len()];
            for (&c, d) in i.include().iter().zip(included) {
                row[c] = d;
            }
            for (&c, d) in i.columns.iter().zip(key) {
                if c != crate::catalog::EXPR {
                    row[c] = d;
                }
            }
            row
        };
        let rows = found.into_iter().map(make).collect();
        Ok((rows, last.map(|k| after(range, k, back)), false))
    }

    fn piece(&self, table: &str, index: Option<&str>, range: &KeyRange, back: bool, leaves: usize) -> PgResult<Option<Vec<Datum>>> {
        let t = self.catalog.scanned(table).ok_or_else(|| self.catalog.missing(table))?;
        self.read_lock(t)?;
        self.storage.piece(index.and_then(|n| t.indexes.iter().find(|i| i.name == n)).map_or(t.oid, |i| i.oid), range, back, leaves)
    }

    fn scan_piece(&self, table: &str, range: &KeyRange, n: usize, keep: Option<&[bool]>) -> PgResult<(Vec<Row>, Option<Vec<Datum>>)> {
        let t = self.catalog.scanned(table).ok_or_else(|| self.catalog.missing(table))?;
        if table.starts_with(crate::catalog::KEYED) {
            let (rows, next) = self.storage.scan_some(self.txn, t.oid, range, false, n, keep)?;
            crate::stats::count(t.oid, |c| c.returned += rows.len() as i64);
            return Ok((rows.into_iter().map(|r| keyed(table, r)).collect(), next));
        }
        let (rows, next) = self.storage.scan_piece(self.txn, t.oid, range, n, keep)?;
        crate::stats::count(t.oid, |c| c.returned += rows.len() as i64);
        Ok((rows, next))
    }

    fn bitmap_keys(&self, table: &str, b: &crate::exec::Found) -> PgResult<(Vec<Vec<Datum>>, Vec<u64>)> {
        let t = self.catalog.scanned(table).ok_or_else(|| self.catalog.missing(table))?;
        self.read_lock(t)?;
        let mut counts = Vec::new();
        let keys = keys_of_bitmap(self.storage, self.txn, self.catalog, t, b, &mut counts)?;
        Ok((keys.into_iter().map(|k| k.0).collect(), counts))
    }

    fn rows_by_keys(&self, table: &str, keys: &[Vec<Datum>], keep: Option<&[bool]>) -> PgResult<Vec<Row>> {
        let t = self.catalog.scanned(table).ok_or_else(|| self.catalog.missing(table))?;
        let mut rows = Vec::with_capacity(keys.len());
        for k in keys {
            rows.extend(self.storage.get_some(self.txn, t.oid, k, keep)?.map(|r| keyed(table, (k.clone(), r))));
        }
        Ok(rows)
    }

    fn reader(&self) -> Option<crate::parallel::Reader<'_>> {
        Some(crate::parallel::Reader { storage: self.storage, txn: self.txn.reader()?, catalog: self.catalog })
    }

    fn started(&self, table: &str) {
        if let Some(t) = self.catalog.scanned(table) {
            crate::stats::scanned(t.oid, 0);
        }
    }

    fn lock_to_read(&self, table: &str) -> PgResult<()> {
        self.catalog.scanned(table).map_or(Ok(()), |t| self.read_lock(t))
    }

    fn transaction(&self) -> Option<(&Storage, &Txn)> {
        Some((self.storage, self.txn))
    }

    fn enter(&self) -> Option<crate::storage::Caller> {
        Some(self.storage.enter_statement(self.txn))
    }

    fn leave(&self, c: crate::storage::Caller) {
        self.storage.leave_statement(self.txn, c)
    }

    fn execute(&self, stmt: &Statement, params: &[Datum], types: &[Option<DataType>], info: &SessionInfo) -> PgResult<ExecResult> {
        let ps = planner_settings(&info.settings);
        let shared = || info.calls.ri.lock().unwrap_or_else(|e| e.into_inner());
        let mut ri = shared().nested();
        let r = Part { storage: self.storage, cat: self.catalog, info, params, param_types: types, ps: &ps, checked: false, client: None, rewritten: false, keep: None }.run_statement(self.txn, stmt, &mut ri)?;
        shared().deferred.append(&mut ri.deferred);
        Ok(r)
    }

    fn safe_snapshot_blockers(&self, pid: i32) -> Vec<i32> {
        self.storage.safe_snapshot_blockers(pid)
    }

    fn blocking_pids(&self, pid: i32) -> Vec<i32> {
        self.storage.blocking_pids(pid)
    }
}

/// What is left of a range after a key
fn after(range: &KeyRange, key: Vec<Datum>, back: bool) -> KeyRange {
    if crate::gist::by_distance(&range.search) {
        return KeyRange { after: Some((crate::gist::ranks(&key, &range.search), key)), ..range.clone() };
    }
    let mut r = range.clone();
    *(if back { &mut r.hi } else { &mut r.lo }) = Some((key, false));
    r
}

/// btequalimage: are equal values the same to the last bit? (1.0 and 1.00
/// are equal, and so are 0 and -0: an index may have the one while its
/// table has the other)
fn same_if_equal(t: &DataType) -> bool {
    t.is_integer() || matches!(t, DataType::Bool | DataType::Text | DataType::Varchar(_) | DataType::Name | DataType::Oid | DataType::Date | DataType::Timestamp(_) | DataType::TimestampTz(_) | DataType::Bytea | DataType::Enum(_)) || matches!(t, DataType::Basic(b) if !matches!(b, crate::adt::basic::BasicType::Inet | crate::adt::basic::BasicType::Cidr))
}

/// Rows (with primary keys) found through an index: the primary key tree
/// directly, or a secondary tree whose entries end with the primary key.
fn rows_by_index(storage: &Storage, txn: &Txn, cat: &Catalog, t: &Table, index: &str, range: &KeyRange, keep: Option<&[bool]>) -> PgResult<Vec<(Vec<Datum>, Row)>> {
    rows_by_index_ranges(storage, txn, cat, t, index, std::slice::from_ref(range), keep)
}

/// The same, one row after the other, without all of them in memory
#[allow(clippy::too_many_arguments)]
fn each_by_index(storage: &Storage, txn: &Txn, cat: &Catalog, t: &Table, index: &str, mut range: KeyRange, f: &mut dyn FnMut(Vec<Datum>, Row) -> PgResult<()>) -> PgResult<()> {
    let idx = t.indexes.iter().find(|i| i.name == index);
    if idx.is_some_and(|i| i.method() != crate::opclasscmds::BTREE) {
        let rows = rows_by_index(storage, txn, cat, t, index, &range, None)?;
        crate::stats::by_index(index_oid(t, index), rows.len());
        return rows.into_iter().try_for_each(|(k, r)| f(k, r));
    }
    let mut n = 0;
    loop {
        let (found, last) = storage.scan_some(txn, idx.map_or(t.oid, |i| i.oid), &range, false, 5000, None)?;
        match idx {
            None => {
                n += found.len();
                found.into_iter().try_for_each(|(k, r)| f(k, r))?;
            }
            Some(i) => {
                // (those of a piece in the table's order)
                let mut keys: Vec<KeyVec> = found.into_iter().map(|(mut e, _)| KeyVec(e.split_off(i.columns.len()))).collect();
                keys.sort();
                for KeyVec(k) in keys {
                    if let Some(r) = storage.get_some(txn, t.oid, &k, None)? {
                        n += 1;
                        f(k, r)?;
                    }
                }
            }
        }
        match last {
            Some(k) => range = after(&range, k, false),
            None => break,
        }
    }
    crate::stats::by_index(index_oid(t, index), n);
    Ok(())
}

/// All rows of a table in the order of a btree index
fn rows_in_order(storage: &Storage, txn: &Txn, t: &Table, index: &str) -> PgResult<Vec<(Vec<Datum>, Row)>> {
    let Some(idx) = t.indexes.iter().find(|i| i.name == index) else { return storage.scan(txn, t.oid) };
    let options = idx.more.as_ref().map_or(&[][..], |m| &m.options);
    let width = idx.columns.len();
    let mut entries: Vec<(Vec<Datum>, Vec<Datum>)> = storage.scan_range(txn, idx.oid, &KeyRange::default())?.into_iter().map(|(mut e, _)| {
        let key = e.split_off(width);
        (e, key)
    }).collect();
    entries.sort_by(|a, b| {
        (0..width).map(|k| {
            let (desc, nulls_first) = options.get(k).map_or((false, false), |o| (o.desc, o.nulls_first));
            match (a.0[k].is_null(), b.0[k].is_null()) {
                (true, true) => Ordering::Equal,
                (true, false) => if nulls_first { Ordering::Less } else { Ordering::Greater },
                (false, true) => if nulls_first { Ordering::Greater } else { Ordering::Less },
                _ => if desc { compare_datums(&b.0[k], &a.0[k]) } else { compare_datums(&a.0[k], &b.0[k]) },
            }
        }).find(|o| o.is_ne()).unwrap_or(Ordering::Equal)
    });
    let mut out = Vec::with_capacity(entries.len());
    for (_, key) in entries {
        if let Some(row) = storage.get_some(txn, t.oid, &key, None)? {
            out.push((key, row));
        }
    }
    Ok(out)
}

fn rows_by_index_ranges(storage: &Storage, txn: &Txn, cat: &Catalog, t: &Table, index: &str, ranges: &[KeyRange], keep: Option<&[bool]>) -> PgResult<Vec<(Vec<Datum>, Row)>> {
    let Some(idx) = t.indexes.iter().find(|i| i.name == index) else {
        let mut out = Vec::new();
        for r in ranges {
            out.extend(storage.scan_range_some(txn, t.oid, r, keep)?);
        }
        return Ok(out);
    };
    let mut out = Vec::new();
    if idx.method() == crate::brin::BRIN {
        let types = cat.index_rules.get(cat, t, idx)?.types.clone();
        for part in crate::brin::search(storage, txn, idx, &types, ranges)? {
            out.extend(storage.scan_range_some(txn, t.oid, &part, keep)?);
        }
        return Ok(out);
    }
    // fetched in table order, as a bitmap heap scan does
    let mut keys: Vec<KeyVec> = Vec::new();
    let classes = if idx.method() == crate::opclasscmds::GIN { cat.index_rules.get(cat, t, idx)?.classes(idx) } else { vec![] };
    for r in ranges {
        if !classes.is_empty() {
            keys.extend(crate::gin::search(storage, txn, idx.oid, &classes, &r.search)?.into_iter().map(KeyVec));
            continue;
        }
        keys.extend(storage.scan_range(txn, idx.oid, r)?.into_iter().map(|(mut e, _)| KeyVec(e.split_off(idx.columns.len()))));
    }
    keys.sort();
    keys.dedup();
    for KeyVec(pk) in keys {
        if let Some(row) = storage.get_some(txn, t.oid, &pk, keep)? {
            out.push((pk, row));
        }
    }
    Ok(out)
}

/// The keys of the rows that a bitmap has, in their order; and how many each
/// index has found
fn keys_of_bitmap(storage: &Storage, txn: &Txn, cat: &Catalog, t: &Table, b: &crate::exec::Found, counts: &mut Vec<u64>) -> PgResult<Vec<KeyVec>> {
    use crate::exec::Found;
    match b {
        Found::Index(index, ranges) => {
            let mut keys: Vec<KeyVec> = Vec::new();
            // (only the keys are of interest)
            let none = vec![false; t.columns.len()];
            match t.indexes.iter().find(|i| i.name == *index) {
                None => {
                    for r in ranges {
                        keys.extend(storage.scan_range_some(txn, t.oid, r, Some(&none))?.into_iter().map(|r| KeyVec(r.0)));
                    }
                }
                Some(i) if i.method() == crate::brin::BRIN => {
                    let types = cat.index_rules.get(cat, t, i)?.types.clone();
                    for part in crate::brin::search(storage, txn, i, &types, ranges)? {
                        keys.extend(storage.scan_range_some(txn, t.oid, &part, Some(&none))?.into_iter().map(|r| KeyVec(r.0)));
                    }
                }
                Some(i) => {
                    let classes = if i.method() == crate::opclasscmds::GIN { cat.index_rules.get(cat, t, i)?.classes(i) } else { vec![] };
                    for r in ranges {
                        if classes.is_empty() {
                            keys.extend(storage.scan_range(txn, i.oid, r)?.into_iter().map(|(mut e, _)| KeyVec(e.split_off(i.columns.len()))));
                        } else {
                            keys.extend(crate::gin::search(storage, txn, i.oid, &classes, &r.search)?.into_iter().map(KeyVec));
                        }
                    }
                }
            }
            keys.sort();
            keys.dedup();
            counts.push(keys.len() as u64);
            crate::stats::by_index(index_oid(t, index), keys.len());
            Ok(keys)
        }
        Found::Or(parts) => {
            let mut keys = Vec::new();
            for p in parts {
                keys.extend(keys_of_bitmap(storage, txn, cat, t, p, counts)?);
            }
            keys.sort();
            keys.dedup();
            Ok(keys)
        }
        Found::And(parts) => {
            let mut keys: Option<Vec<KeyVec>> = None;
            for p in parts {
                let next = keys_of_bitmap(storage, txn, cat, t, p, counts)?;
                keys = Some(match keys {
                    None => next,
                    Some(mut had) => {
                        let mut other = next.into_iter().peekable();
                        had.retain(|k| {
                            while other.next_if(|o| o < k).is_some() {}
                            other.peek() == Some(k)
                        });
                        had
                    }
                });
                // (MultiExecBitmapAnd(): the others are not read then)
                if keys.as_ref().is_some_and(|k| k.is_empty()) {
                    break;
                }
            }
            Ok(keys.unwrap_or_default())
        }
    }
}

#[allow(clippy::type_complexity)]
fn rows_by_bitmap(storage: &Storage, txn: &Txn, cat: &Catalog, t: &Table, b: &crate::exec::Found, keep: Option<&[bool]>) -> PgResult<(Vec<(Vec<Datum>, Row)>, Vec<u64>)> {
    let mut counts = Vec::new();
    let keys = keys_of_bitmap(storage, txn, cat, t, b, &mut counts)?;
    let mut out = Vec::with_capacity(keys.len());
    for KeyVec(pk) in keys {
        if let Some(row) = storage.get_some(txn, t.oid, &pk, keep)? {
            out.push((pk, row));
        }
    }
    Ok((out, counts))
}

impl Session {
    /// PreventInTransactionBlock(): the error ends the transaction
    fn not_in_block(&mut self, what: &str) -> PgError {
        if let Some(mut t) = self.txn.take() {
            let failed = t.failed;
            if !failed {
                self.fail_txn(&mut t);
            }
            self.txn = Some(t);
            if failed {
                return PgError::new(code::IN_FAILED_SQL_TRANSACTION, "current transaction is aborted, commands ignored until end of transaction block");
            }
        }
        PgError::new(code::ACTIVE_SQL_TRANSACTION, format!("{what} cannot run inside a transaction block"))
    }

    /// ProcNumber: pg_temp_N is its schema
    pub fn number(&self) -> i32 {
        self.info.temp.schema.strip_prefix("pg_temp_").and_then(|n| n.parse().ok()).unwrap_or(-1)
    }

    fn open_cursors(&self) -> std::sync::MutexGuard<'_, Cursors> {
        self.cursors.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn planner_settings(&self) -> Settings {
        planner_settings(&self.info.settings)
    }

    pub fn new(db: Arc<Database>, user: &str) -> Session {
        let zone = db.default_timezone.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let tz = crate::datetime::zone_from_setting(&zone).unwrap_or_else(|_| crate::datetime::Tz::utc());
        let mut settings = default_settings();
        for k in settings.keys().cloned().collect::<Vec<_>>() {
            settings.insert(k.clone(), crate::guc::default(&k).unwrap_or_else(|| settings[&k].clone()));
        }
        settings.insert("timezone".into(), tz.name().to_string());
        settings.insert("role".into(), "none".into());
        settings.insert("session_authorization".into(), user.to_string());
        let cursors: Arc<Mutex<Cursors>> = Default::default();
        let prepared: Arc<Mutex<PreparedStatements>> = Default::default();
        let info = SessionInfo { prepared: prepared.clone(), query: "".into(), portal: None, reset_to: Default::default(), counted: Default::default(), activity: Default::default(), user: user.to_string(), me: Default::default(), database: db.name.clone(), settings: Arc::new(settings.clone()), prng: Default::default(), seq: Some(Arc::new(crate::sequence::SeqSession::new(db.clone()))), pid: 0, set_config: Default::default(), txn_snapshot: None, fn_args: None, in_block: false, calls: Default::default(), cursors: cursors.clone(), temp_files: Default::default(), portals: Default::default(), transitions: Default::default(), temp: Arc::new(names::Temporary { schema: format!("pg_temp_{}", db.free_slot()), ..Default::default() }) };
        Session { db, late_notices: vec![], interrupt: Default::default(), txn: None, info, settings, reported: None, tz, ri: Default::default(), autocommit_stmt: false, new_limit: false, procedure: None, renewed: None, pending_copy: None, after_copy: vec![], copy_buf: Vec::new(), copy_too_large: false, prepared, cursors, guc: None, identity: Default::default(), depth: 0, superuser: false, dest: None, source: None }
    }

    /// Is the role that logged in a superuser?
    pub fn is_superuser(&self) -> bool {
        self.superuser
    }

    /// The role that has logged in, and its settings
    pub fn logged_in(&mut self, l: &crate::roles::Login) {
        self.info.user = l.name.clone();
        self.superuser = l.superuser;
        self.given("role", "none".into(), "default");
        self.given("session_authorization", l.name.clone(), "override");
        self.db.stats.db(|d| d.sessions += 1);
        self.info.me = crate::acl::Me { role: l.oid, outer: l.oid, session: l.oid, auth: l.oid, definer: false, restricted: false };
        self.identity = [l.name.clone(), "none".into()];
        self.settings.insert("session_authorization".into(), l.name.clone());
        self.info.settings = Arc::new(self.settings.clone());
        for (n, v, of) in &l.settings {
            let n = n.to_lowercase();
            if crate::roles::is_identity(&n) {
                let _ = self.execute_stmt(&Statement::Set { name: n, value: v.clone() }, &[], &[]);
            } else if self.apply_setting(&n, v, false).is_ok() {
                self.given_as_set(&n, of);
            }
        }
        self.guc = None;
    }

    /// CREATE TABLE ... AS EXECUTE: the same with the query of the prepared
    /// statement, and its parameters
    fn create_as_execute(&mut self, into: &Statement, stmt: &Statement) -> PgResult<(Statement, Vec<Datum>, Vec<Option<DataType>>)> {
        let Statement::Execute { name, args } = stmt else { unreachable!("what the parser makes") };
        let (inner, vals, types) = self.evaluate_params(name, args)?;
        self.planned(name);
        let Statement::Select(q) = &inner.stmt else {
            return pg_err!(code::WRONG_OBJECT_TYPE, "prepared statement is not a SELECT");
        };
        let mut made = into.clone();
        if let Statement::CreateTableAs { query, .. } = &mut made {
            *query = q.clone();
        }
        Ok((made, vals, types))
    }

    /// EventTriggerOnLogin(): what the event triggers for it say
    pub fn on_login(&mut self) -> PgResult<Vec<(&'static str, String)>> {
        if !self.with_read_txn(|db, txn, info| Ok(db.catalog(txn, info)?.event_triggers.iter().any(|t| t.event == "login")))? {
            return Ok(vec![]);
        }
        self.execute_stmt(&Statement::Login, &[], &[]).map(|r| r.notices)
    }

    /// RESET goes back to this value
    fn given(&mut self, name: &str, value: String, of: &'static str) {
        Arc::make_mut(&mut self.info.reset_to).insert(name.to_string(), (value, of));
    }

    fn given_as_set(&mut self, name: &str, of: &'static str) {
        if let Some(v) = self.settings.get(name).cloned() {
            self.given(name, v, of);
        }
    }

    /// The query string that runs now, and the client's portal it is for
    pub fn begin_query(&mut self, text: &Arc<str>, portal: Option<&str>) {
        self.info.query = text.clone();
        self.info.portal = portal.map(str::to_string);
        let was = self.info.activity.report("active", Some(text));
        self.lasted(was);
        if self.txn.is_none() {
            self.info.activity.change(|a| a.xact_start = a.query_start);
        }
    }

    /// The client is to say what comes next
    pub fn end_query(&mut self) {
        let state = match self.transaction_status() {
            TxnStatus::Idle => "idle",
            TxnStatus::InBlock => "idle in transaction",
            TxnStatus::Failed => "idle in transaction (aborted)",
        };
        self.info.portal = None;
        let was = self.info.activity.report(state, None);
        self.lasted(was);
        self.show_transaction();
    }

    fn lasted(&self, (state, us): (&str, i64)) {
        let d = std::time::Duration::from_micros(us.max(0) as u64);
        self.db.stats.db(|s| {
            s.session_time += d;
            match state {
                "active" => s.active_time += d,
                "idle" => {}
                _ => s.idle_in_transaction += d,
            }
        });
    }

    /// What others see of the transaction
    fn show_transaction(&self) {
        let (start, xid) = match &self.txn {
            Some(t) => (t.start, (!self.db.storage.untouched(&t.txn)).then(|| t.txn.oxid())),
            None => (0, None),
        };
        self.info.activity.change(|a| (a.xact_start, a.xid) = (start, xid));
    }

    fn counted(&self) -> std::sync::MutexGuard<'_, crate::stats::Pending> {
        self.info.counted.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// AtEOXact_PgStat()
    fn count_end(&self, committed: bool) {
        let mut p = self.counted();
        p.take_statement();
        self.db.stats.flush(&mut p, Some(committed));
        drop(p);
        if self.db.stats.crowded() {
            let txn = self.db.storage.begin();
            if let Ok(cat) = self.db.catalog(&txn, &self.info) {
                self.db.stats.forget(|o| crate::stats::exists(&cat, o));
            }
            let _ = self.db.storage.commit(txn);
        }
    }

    /// The client has prepared a statement by its protocol
    pub fn client_prepared(&mut self, name: &str, stmt: &Arc<Kept>, hints: &[Option<DataType>], text: &Arc<str>) -> PgResult<()> {
        let (types, columns) = self.describe_source(stmt, hints)?;
        self.store_prepared(name, stmt.clone(), types, columns, text.clone(), false);
        Ok(())
    }

    pub fn is_prepared(&self, name: &str) -> bool {
        self.all_prepared().contains_key(name)
    }

    pub fn client_closed(&mut self, name: &str) {
        self.all_prepared().remove(name);
    }

    /// The columns of a cursor that DECLARE made: it is a portal, too
    pub fn cursor_columns(&self, name: &str) -> Option<Vec<OutputColumn>> {
        self.open_cursors().get(name).map(|c| c.columns.clone())
    }

    /// It runs one that it has prepared
    pub fn client_runs(&mut self, name: &str) {
        self.planned(name);
    }

    fn planned(&self, name: &str) {
        if let Some(p) = self.all_prepared().get_mut(name) {
            *(if p.types.is_empty() { &mut p.generic } else { &mut p.custom }) += 1;
        }
    }

    fn all_prepared(&self) -> std::sync::MutexGuard<'_, PreparedStatements> {
        self.prepared.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn store_prepared(&self, name: &str, stmt: Arc<Kept>, types: Vec<DataType>, columns: Option<Vec<OutputColumn>>, text: Arc<str>, from_sql: bool) {
        let result = columns.map(|c| c.iter().map(|c| c.ty.oid()).collect());
        self.all_prepared().insert(name.to_string(), Prepared { stmt, types, result, text, time: crate::datetime::now_usecs(), from_sql, custom: 0, generic: 0 });
    }

    fn drop_schemas(&mut self, names: Vec<String>) -> PgResult<()> {
        self.execute_stmt(&Statement::DropSchema { names, if_exists: true, cascade: true }, &[], &[]).map(|_| ())
    }

    /// ResetTempTableNamespace(): DISCARD TEMP, and the session's end
    fn drop_temp(&mut self) -> PgResult<()> {
        if self.info.temp.used.load(std::sync::atomic::Ordering::Relaxed) {
            self.drop_schemas(vec![self.info.temp.schema.clone()])?;
        }
        Ok(())
    }

    /// PreCommit_on_commit_actions()
    fn on_commit_actions(&mut self, t: &mut TxnState) -> PgResult<()> {
        let listed = self.info.temp.on_commit.lock().unwrap_or_else(|e| e.into_inner()).clone();
        if listed.is_empty() {
            return Ok(());
        }
        let db = self.db.clone();
        let storage = &db.storage;
        loop {
            let mark = storage.mark(&t.txn);
            let r = (|| {
                let cat = db.catalog(&t.txn, &self.info)?;
                let there: Vec<(&Table, OnCommit)> = listed.iter().filter_map(|(oid, o)| Some((cat.tables.values().find(|t| t.oid == *oid)?, *o))).collect();
                self.info.temp.on_commit.lock().unwrap_or_else(|e| e.into_inner()).retain(|l| there.iter().any(|t| t.0.oid == l.0));
                let emptied: Vec<&Table> = there.iter().filter(|t| t.1 == OnCommit::Delete).map(|t| t.0).collect();
                for t in &emptied {
                    if let Some((c, _)) = cat.referencing(&t.name).into_iter().find(|(c, _)| !emptied.iter().any(|e| e.oid == c.oid)) {
                        return Err(PgError::new(code::FEATURE_NOT_SUPPORTED, "unsupported ON COMMIT and foreign key combination")
                            .with_detail(format!("Table \"{}\" references \"{}\", but they do not have the same ON COMMIT setting.", c.name, t.name)));
                    }
                }
                for x in emptied {
                    delete_all(storage, &t.txn, (&cat, &self.info), x)?;
                }
                let names: Vec<String> = there.iter().filter(|t| t.1 == OnCommit::Drop).map(|t| t.0.name.clone()).collect();
                if !names.is_empty() {
                    let s = Statement::DropTable { names, if_exists: true, cascade: true, foreign: false };
                    utility_inside(&db, &t.txn, &cat, &self.info, &s, &[], &[], &mut self.ri).expect("a command that defines something")?;
                }
                Ok(())
            })();
            match r {
                Err(e) if e.sqlstate == WAIT_SQLSTATE => {
                    storage.rollback_to(&t.txn, mark)?;
                    storage.wait(&t.txn)?;
                    storage.refresh(&t.txn);
                }
                r => return r,
            }
        }
    }

    /// What this thread is to know of the session: its time zone and
    /// styles, and the client's encoding
    pub fn enter_context(&self) {
        crate::datetime::set_ctx(self.datetime_ctx());
        self.enter_encoding();
    }

    pub fn enter_encoding(&self) {
        crate::encoding::set_client(match self.settings.get("client_encoding").map_or("UTF8", String::as_str) {
            "UTF8" => crate::encoding::UTF8,
            e => crate::encoding::number(e),
        });
    }

    /// ReportChangedGUCOptions(): the settings a client is told of
    /// (GUC_REPORT) that are not what it knows
    pub fn settings_to_report(&mut self) -> Vec<(&'static str, String)> {
        const REPORTED: [(&str, &str); 15] = [
            ("application_name", "application_name"), ("client_encoding", "client_encoding"), ("DateStyle", "datestyle"), ("default_transaction_read_only", "default_transaction_read_only"),
            ("in_hot_standby", "in_hot_standby"), ("integer_datetimes", "integer_datetimes"), ("IntervalStyle", "intervalstyle"), ("is_superuser", "is_superuser"), ("scram_iterations", "scram_iterations"),
            ("search_path", "search_path"), ("server_encoding", "server_encoding"), ("server_version", "server_version"), ("session_authorization", "session_authorization"),
            ("standard_conforming_strings", "standard_conforming_strings"), ("TimeZone", "timezone"),
        ];
        let now = self.info.settings.clone();
        let before = self.reported.replace(now.clone());
        if before.as_ref().is_some_and(|b| Arc::ptr_eq(b, &now)) {
            return vec![];
        }
        let value = |s: &BTreeMap<String, String>, k: &str| s.get(k).cloned().unwrap_or_else(|| self.default_setting(k));
        REPORTED.iter().map(|(n, k)| (*n, *k, value(&now, k))).filter(|(_, k, v)| before.as_ref().is_none_or(|b| value(b, k) != *v)).map(|(n, _, v)| (n, v)).collect()
    }

    /// Date/time context for this session (time zone, transaction start).
    pub fn datetime_ctx(&self) -> crate::datetime::Ctx {
        let now = crate::datetime::now_usecs();
        let get = |n: &str| self.settings.get(n).map(String::as_str).unwrap_or_default();
        let (date_style, date_order) = crate::adt::datetime::parse_datestyle(get("datestyle"), Default::default()).unwrap_or_default();
        let interval_style = crate::adt::datetime::parse_intervalstyle(get("intervalstyle")).map(|s| s.0).unwrap_or_default();
        let float_digits = get("extra_float_digits").parse().unwrap_or(1);
        crate::datetime::Ctx { tz: self.tz.clone(), txn_start: self.txn.as_ref().map(|t| t.start).unwrap_or(now), stmt_start: now, date_style, date_order, interval_style, float_digits }
    }

    /// The value RESET and SET ... TO DEFAULT restore (the server default)
    fn default_setting(&self, name: &str) -> String {
        if let Some((v, _)) = self.info.reset_to.get(name) {
            return v.clone();
        }
        if name == "timezone" {
            return self.db.default_timezone.lock().unwrap_or_else(|e| e.into_inner()).clone();
        }
        crate::guc::default(name).or_else(|| default_settings().get(name).cloned()).unwrap_or_default()
    }

    /// Apply a startup parameter sent by the client (e.g. TimeZone).
    /// RESET goes back to it.
    pub fn set_startup_param(&mut self, name: &str, value: &str) -> PgResult<()> {
        let name = name.to_lowercase();
        // (some can be set only now)
        if crate::guc::find(&name).is_some_and(|g| g.context == "backend" || (g.context == "superuser-backend" && self.superuser)) {
            self.apply_setting(&name, value, false)?;
        } else {
            self.execute_stmt(&Statement::Set { name: name.clone(), value: value.to_string() }, &[], &[])?;
        }
        if !crate::roles::is_identity(&name) {
            self.given_as_set(&name, "client");
        }
        self.show_application();
        Ok(())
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
        self.begin_query(&sql.into(), None);
        let out = self.execute_string(sql);
        self.end_query();
        out
    }

    fn execute_string(&mut self, sql: &str) -> Vec<PgResult<ExecResult>> {
        crate::stack::set_stack_base();
        self.interrupt.enter();
        let _memory = crate::memory::begin_statement();
        crate::scan::take_notices();
        self.enter_context();
        let stmts = match crate::parser::parse_written(sql) {
            Ok(s) => s,
            Err(e) => {
                self.mark_failed();
                let mut out = vec![];
                self.done(&mut out, Err(e));
                return out;
            }
        };
        // notices from the scanner (identifier truncation) come first
        let scan_notices: Vec<(&'static str, String)> = crate::scan::take_notices().into_iter().map(|n| ("NOTICE", n)).collect();
        let implicit = stmts.len() > 1 && self.txn.is_none();
        if implicit {
            self.txn = Some(self.new_txn(true));
        }
        let mut out = Vec::new();
        self.execute_list(stmts, scan_notices, &mut out);
        out
    }

    /// The statements of a query string, up to one that waits for data
    fn execute_list(&mut self, stmts: Vec<Statement>, mut scan_notices: Vec<(&'static str, String)>, out: &mut Vec<PgResult<ExecResult>>) {
        let mut stmts = stmts.into_iter();
        while let Some(s) = stmts.next() {
            let mut r = self.execute_stmt(&s, &[], &[]);
            if let Ok(res) = &mut r
                && !scan_notices.is_empty()
            {
                scan_notices.append(&mut res.notices);
                res.notices = std::mem::take(&mut scan_notices);
            }
            let failed = r.is_err();
            // (notices that came before the rows went out are gone)
            // the client sends a COPY's data before anything else runs
            let copy_in = matches!(&r, Ok(res) if matches!(res.copy, Some(CopyIo::In { .. })));
            self.done(out, r);
            if copy_in {
                self.after_copy = stmts.collect();
                return;
            }
            if failed {
                break;
            }
        }
        if let Err(e) = self.finish_implicit() {
            self.done(out, Err(e));
        }
    }

    /// The client's CopyDone after a COPY of the Simple Query protocol: the
    /// rest of the query string runs, in the same transaction
    pub fn copy_in_go_on(&mut self) {
        let _memory = crate::memory::begin_statement();
        let r = self.copy_in_done();
        let rest = std::mem::take(&mut self.after_copy);
        let mut out = vec![];
        let failed = r.is_err();
        self.done(&mut out, r);
        self.execute_list(if failed { vec![] } else { rest }, vec![], &mut out);
        self.end_query();
    }

    /// A statement of a query string is over
    fn done(&self, out: &mut Vec<PgResult<ExecResult>>, r: PgResult<ExecResult>) {
        match &self.dest {
            Some(d) => d.borrow_mut().complete(r),
            None => out.push(r),
        }
    }

    /// End an implicit transaction block: commit it, or roll it back if a
    /// statement in it failed (deferred constraints are checked first).
    fn finish_implicit(&mut self) -> PgResult<()> {
        if !self.txn.as_ref().is_some_and(|t| t.implicit) {
            return Ok(());
        }
        let mut t = self.txn.take().unwrap();
        let r = if t.failed {
            self.ri.reset();
            let _ = self.db.storage.abort(t.txn);
            self.end_settings(false);
            self.count_end(false);
            return Ok(());
        } else if let Err(e) = self.run_deferred(&mut t) {
            self.ri.reset();
            let _ = self.db.storage.abort(t.txn);
            Err(e)
        } else {
            self.commit(t.txn)
        };
        self.end_settings(r.is_ok());
        self.count_end(r.is_ok());
        r
    }

    /// The extended protocol: an Execute outside a transaction block runs
    /// in an implicit block that lasts until the next Sync, so the
    /// statements of a pipeline commit or roll back together, as in
    /// PostgreSQL (exec_execute_message / finish_xact_command at Sync).
    pub fn begin_pipeline(&mut self) {
        if self.txn.is_none() {
            self.txn = Some(TxnState { first: true, ..self.new_txn(true) });
        }
    }

    /// ProcessNotifyInterrupt(): the next messages of NOTIFY for the client.
    /// It gets them when it is in no transaction block, and has to ask
    /// until there are none
    pub fn notifications(&self) -> Vec<crate::notify::Notification> {
        if self.txn.is_some() { vec![] } else { self.db.storage.notifications.read(self.info.pid) }
    }

    /// The messages of deferred triggers, for the client
    pub fn take_notices(&mut self) -> Vec<(&'static str, String)> {
        std::mem::take(&mut self.late_notices)
    }

    /// The client's Sync: end the pipeline's implicit block.
    pub fn sync(&mut self) -> PgResult<()> {
        crate::stack::set_stack_base();
        self.interrupt.enter();
        let _memory = crate::memory::begin_statement();
        self.finish_implicit()
    }

    /// The client got an error for something else than a statement that ran
    /// (what it wants to bind is wrong ...): that fails the transaction, too
    pub fn fail(&mut self) {
        if self.txn.as_ref().is_some_and(|t| !t.failed) {
            crate::stack::set_stack_base();
            self.mark_failed();
        }
    }

    fn mark_failed(&mut self) {
        if let Some(mut t) = self.txn.take() {
            self.fail_txn(&mut t);
            self.txn = Some(t);
        }
    }

    /// AbortCurrentTransaction(): an error ends the transaction's work at
    /// once, so that sessions waiting for its locks go on; the block itself
    /// stays until ROLLBACK. With savepoints it may still be resumed by
    /// ROLLBACK TO, and keeps its locks.
    fn fail_txn(&self, t: &mut TxnState) {
        t.failed = true;
        if t.savepoints.is_empty() {
            let done = std::mem::replace(&mut t.txn, self.db.storage.begin_for(self.info.pid));
            let _ = self.db.storage.abort(done);
            // (only what runs has to end: AbortTransaction())
            t.timer = None;
        }
    }

    /// StartTransaction(), with the session's default modes
    fn new_txn(&self, implicit: bool) -> TxnState {
        let set = |n: &str| self.settings.get(n).map_or("", String::as_str);
        let modes = Modes {
            isolation: IsoLevel::ALL.into_iter().find(|l| l.name() == set("default_transaction_isolation")).unwrap_or(IsoLevel::ReadCommitted),
            read_only: set("default_transaction_read_only") == "on",
            deferrable: set("default_transaction_deferrable") == "on",
        };
        let timer = self.interrupt.transaction_ends_after(self.millis("transaction_timeout"));
        TxnState { timer, ..TxnState::new(self.db.storage.begin_for(self.info.pid), implicit, modes) }
    }

    /// synchronous_commit = off: the commit does not wait for the disk
    fn commit(&self, t: crate::storage::Txn) -> PgResult<()> {
        // (what is about to be committed is not ended by a timeout any more)
        self.interrupt.transaction_ends();
        t.relaxed.set(self.settings.get("synchronous_commit").is_some_and(|s| s == "off"));
        self.db.storage.commit(t)
    }

    /// How long the session may wait for its client, which has got a
    /// ReadyForQuery, and how it ends after that
    pub fn patience(&self) -> Option<(std::time::Duration, crate::interrupt::Reason)> {
        use crate::interrupt::{IDLE_IN_TRANSACTION, IDLE_SESSION};
        let (name, reason) = if self.txn.is_some() { ("idle_in_transaction_session_timeout", IDLE_IN_TRANSACTION) } else { ("idle_session_timeout", IDLE_SESSION) };
        let ms = self.millis(name);
        (ms > 0).then(|| (std::time::Duration::from_millis(ms), reason))
    }

    /// Show a transaction's modes in transaction_isolation and so on
    fn show_modes(&mut self, m: Modes) {
        let on = |b: bool| if b { "on" } else { "off" };
        let vals = [m.isolation.name(), on(m.read_only), on(m.deferrable)];
        if TXN_SETTINGS.iter().zip(vals).all(|(n, v)| self.settings.get(*n).is_some_and(|x| x == v)) {
            return;
        }
        for (n, v) in TXN_SETTINGS.iter().zip(vals) {
            self.settings.insert(n.to_string(), v.to_string());
        }
        self.info.settings = Arc::new(self.settings.clone());
    }

    /// Set modes of the running transaction; an error fails it
    fn set_modes(&mut self, modes: &[TxnMode]) -> PgResult<()> {
        let Some(mut t) = self.txn.take() else { return Ok(()) };
        let r = modes.iter().try_for_each(|m| t.set_mode(*m));
        if r.is_err() {
            self.fail_txn(&mut t);
        }
        self.txn = Some(t);
        r
    }

    /// A snapshot for what comes next, unless the transaction keeps its own
    fn fresh_snapshot(storage: &Storage, t: &mut TxnState) {
        if !t.failed && (!t.snapshot_set || !t.modes.isolation.one_snapshot()) {
            storage.refresh(&t.txn);
        }
    }

    /// Parse a single statement for the extended protocol.
    pub fn parse_one(sql: &str) -> PgResult<Option<Statement>> {
        crate::stack::set_stack_base();
        let mut v = crate::parser::parse_written(sql)?;
        match v.len() {
            0 => Ok(None),
            1 => Ok(Some(v.remove(0))),
            _ => pg_err!(code::SYNTAX_ERROR, "cannot insert multiple commands into a prepared statement"),
        }
    }

    /// Run `f` with the session's transaction, or a short read-only one.
    /// HandleFunctionRequest(): call a function by its oid. `args` makes the
    /// arguments, once their types are known
    pub fn call_function(&mut self, oid: u32, args: impl FnOnce(&[DataType]) -> PgResult<Vec<Datum>>) -> PgResult<ExecResult> {
        if self.txn.as_ref().is_some_and(|t| t.failed && !t.implicit) {
            return pg_err!(code::IN_FAILED_SQL_TRANSACTION, "current transaction is aborted, commands ignored until end of transaction block");
        }
        // fetch_fp_info()
        let (name, types) = self.with_read_txn(|db, txn, info| {
            let cat = db.catalog(txn, info)?;
            let p = crate::pgcat::proc_row(oid).ok_or_else(|| PgError::new(code::UNDEFINED_FUNCTION, format!("function with OID {oid} does not exist")))?;
            let (schema, name) = match cat.functions.get(&oid) {
                Some(f) => (names::schema_of(&f.name).to_string(), names::bare(&f.name).to_string()),
                None => ("pg_catalog".to_string(), p.name.to_string()),
            };
            if p.kind != 'f' || p.retset {
                return pg_err!(code::FEATURE_NOT_SUPPORTED, "cannot call function \"{name}\" via fastpath interface");
            }
            let types = p.args.iter().map(|a| DataType::from_oid(*a).unwrap_or(DataType::Unknown)).collect::<Vec<_>>();
            Ok((format!("\"{}\".\"{}\"", schema.replace('"', "\"\""), name.replace('"', "\"\"")), types))
        })?;
        let args = args(&types)?;
        let list: Vec<String> = (1..=args.len()).map(|i| format!("${i}")).collect();
        let stmt = Session::parse_one(&format!("SELECT {name}({})", list.join(", ")))?.expect("one statement");
        self.begin_query(&Arc::from("<FASTPATH> function call"), None);
        let hints: Vec<Option<DataType>> = types.into_iter().map(Some).collect();
        let r = self.execute_stmt(&stmt, &args, &hints);
        self.end_query();
        if r.is_err() {
            self.fail();
        }
        r
    }

    fn with_read_txn<T>(&mut self, f: impl FnOnce(&Database, &Txn, &SessionInfo) -> PgResult<T>) -> PgResult<T> {
        if let Some(t) = &mut self.txn {
            Self::fresh_snapshot(&self.db.storage, t);
        }
        let own = if self.txn.is_none() { Some(self.db.storage.begin_for(self.info.pid)) } else { None };
        let db = self.db.clone();
        let r = (|| {
            // (the settings may have been put back)
            let cat = match (&self.txn, &own) {
                (Some(t), _) => db.catalog(&t.txn, &self.info)?,
                (_, own) => db.catalog(own.as_ref().expect("begun"), &self.info)?,
            };
            self.identify(&cat);
            let mut info = self.info.clone();
            info.calls = Default::default();
            f(&db, self.txn.as_ref().map(|t| &t.txn).or(own.as_ref()).expect("one of them"), &info)
        })();
        if let Some(t) = own {
            self.db.storage.commit(t)?;
        }
        r
    }

    pub(crate) fn database(&self) -> &Arc<Database> {
        &self.db
    }

    /// Run `f` in a transaction of its own, without a client
    pub(crate) fn in_background<T>(&mut self, f: impl FnOnce(&Database, &Txn, &SessionInfo) -> PgResult<T>) -> PgResult<T> {
        crate::stack::set_stack_base();
        self.interrupt.enter();
        let _memory = crate::memory::begin_statement();
        self.enter_context();
        let db = self.db.clone();
        let txn = db.storage.begin_for(self.info.pid);
        txn.set_read_committed(true);
        let r = db.catalog(&txn, &self.info).and_then(|cat| {
            self.identify(&cat);
            let mut info = self.info.clone();
            info.calls = Default::default();
            f(&db, &txn, &info)
        });
        crate::syscat::leave();
        match r {
            Ok(v) => db.storage.commit(txn).map(|()| v),
            Err(e) => {
                db.storage.abort(txn)?;
                Err(e)
            }
        }
    }

    /// The same as describe(), for a statement that is kept: nothing is
    /// analyzed again while the answer cannot be another one
    pub fn describe_source(&mut self, s: &Arc<Kept>, hints: &[Option<DataType>]) -> PgResult<crate::plancache::Answer> {
        if !s.is_planned() || self.txn.as_ref().is_some_and(|t| t.failed) {
            return self.describe(&s.stmt, hints);
        }
        if let Some(t) = &mut self.txn {
            Self::fresh_snapshot(&self.db.storage, t);
        }
        let version = match &self.txn {
            Some(t) => self.db.storage.version(&t.txn, CATALOG_TREE),
            None => Some(self.db.storage.last_written(CATALOG_TREE)),
        };
        let now = version.map(|v| self.state(v));
        if let Some(a) = now.as_ref().and_then(|now| s.described(now, hints)) {
            return Ok(a);
        }
        let a = self.describe(&s.stmt, hints)?;
        s.check_result(&a)?;
        // (the role is known now, and the catalog is not newer than that if
        // it is still the same one)
        if let Some(v) = version
            && self.txn.as_ref().map_or_else(|| self.db.storage.last_written(CATALOG_TREE) == v, |t| self.db.storage.version(&t.txn, CATALOG_TREE) == Some(v))
        {
            s.describe(self.state(v), hints, &a);
        }
        Ok(a)
    }

    fn state(&self, version: u64) -> crate::plancache::State {
        crate::plancache::State { version, me: self.info.me, settings: self.info.settings.clone() }
    }

    /// Execute a statement that is kept, and maybe with its plan
    pub fn execute_source(&mut self, s: &Arc<Kept>, params: &[Datum], param_types: &[Option<DataType>]) -> PgResult<ExecResult> {
        let outer = std::mem::replace(&mut self.source, s.is_planned().then(|| s.clone()));
        let r = self.execute_stmt(&s.stmt, params, param_types);
        self.source = outer;
        r
    }

    /// Describe a statement: parameter types and result columns.
    pub fn describe(&mut self, stmt: &Statement, hints: &[Option<DataType>]) -> PgResult<(Vec<DataType>, Option<Vec<OutputColumn>>)> {
        // (in a failed transaction, only what may end it is looked at)
        if self.txn.as_ref().is_some_and(|t| t.failed && !t.implicit) && !matches!(stmt, Statement::Commit { .. } | Statement::Rollback { .. } | Statement::RollbackTo { .. }) {
            return pg_err!(code::IN_FAILED_SQL_TRANSACTION, "current transaction is aborted, commands ignored until end of transaction block");
        }
        // (these have neither parameters nor columns)
        if matches!(stmt, Statement::Begin { .. } | Statement::Commit { .. } | Statement::Rollback { .. } | Statement::Savepoint { .. } | Statement::Release { .. } | Statement::RollbackTo { .. }) {
            return Ok((vec![], None));
        }
        // the client gave the oid alone
        let hints: Vec<Option<DataType>> = hints.iter().map(|h| if let Some(DataType::Enum(o)) = h { self.parameter_type(*o) } else { h.clone() }).collect();
        let hints = &hints[..];
        crate::stack::set_stack_base();
        self.interrupt.enter();
        let _memory = crate::memory::begin_statement();
        self.enter_context();
        // FETCH returns its cursor's columns; EXECUTE its statement's
        match stmt {
            Statement::Fetch { name, move_only: false, .. } => {
                return match self.open_cursors().get(name) {
                    Some(c) => Ok((vec![], Some(c.columns.clone()))),
                    None => pg_err!("34000", "cursor \"{name}\" does not exist"),
                };
            }
            Statement::Execute { name, .. } => {
                let found = self.all_prepared().get(name).map(|p| (p.stmt.clone(), p.types.clone()));
                if let Some((inner, types)) = found {
                    let hints: Vec<Option<DataType>> = types.into_iter().map(Some).collect();
                    let (_, cols) = self.describe_source(&inner, &hints)?;
                    return Ok((vec![], cols));
                }
            }
            _ => {}
        }
        let stmt = stmt.clone();
        let hints = hints.to_vec();
        self.with_read_txn(move |db, txn, info| {
            let cat = db.catalog(txn, info)?;
            // a command finds its names when it runs
            let stmt = if defines(&stmt) { stmt } else { crate::resolve::ready(&cat, info, &stmt)? };
            let mut b = Binder::new(&cat, info, &hints);
            b.modifying_with = stmt.with().is_some_and(|w| w.modifying().is_some());
            let cols = match &stmt {
                Statement::Select(_) | Statement::Insert(_) | Statement::Update(_) | Statement::Delete(_) | Statement::Merge(_) => describe_statement(&mut b, &stmt)?,
                Statement::Call(e) => {
                    let (call, _) = b.bind_call(e)?;
                    call.columns.as_ref().map(|c| c.iter().map(|(n, t)| OutputColumn { name: n.clone(), ty: t.clone(), table_oid: None, attnum: None, collation: Default::default() }).collect())
                }
                Statement::Explain { options, .. } => Some(explain_columns(crate::explain::options(options)?.format)),
                Statement::Show { name } if name.eq_ignore_ascii_case("all") => Some(["name", "setting", "description"].map(|n| OutputColumn { name: n.into(), ty: DataType::Text, table_oid: None, attnum: None, collation: Default::default() }).to_vec()),
                Statement::Show { name } => Some(vec![OutputColumn { name: crate::guc::find(name).map_or_else(|| name.clone(), |g| g.name.to_string()), ty: DataType::Text, table_oid: None, attnum: None, collation: Default::default() }]),
                _ => None,
            };
            // SendRowDescriptionMessage(): a domain is its base type
            let cols = cols.map(|mut c| {
                c.iter_mut().filter(|c| matches!(c.ty, DataType::Domain(_))).for_each(|c| c.ty = crate::pgtype::base_type(&c.ty));
                c
            });
            Ok((b.param_types(), cols))
        })
    }

    /// A prepared statement and the values of its parameters
    fn evaluate_params(&mut self, name: &str, args: &[Expr]) -> PgResult<(Arc<Kept>, Vec<Datum>, Vec<Option<DataType>>)> {
        let found = self.all_prepared().get(name).map(|p| (p.stmt.clone(), p.types.clone()));
        let Some((inner, ptypes)) = found else {
            return pg_err!("26000", "prepared statement \"{name}\" does not exist");
        };
        if args.len() != ptypes.len() {
            return Err(PgError::new(code::SYNTAX_ERROR, format!("wrong number of parameters for prepared statement \"{name}\""))
                .with_detail(format!("Expected {} parameters but got {}.", ptypes.len(), args.len())));
        }
        // EvaluateParams(): each argument coerced to its parameter's type
        let args = args.to_vec();
        let want = ptypes.clone();
        let vals = self.with_read_txn(move |db, txn, info| {
            let cat = db.catalog(txn, info)?;
            let mut b = Binder::new(&cat, info, &[]);
            b.push_empty_scope("EXECUTE parameters");
            let src = TxnRows { storage: &db.storage, txn, catalog: &cat };
            let ctx = ExecCtx::new(&cat, &src, &[], info);
            let mut vals = Vec::new();
            let mut args = args;
            crate::resolve::written(&cat, info, |w| args.iter_mut().for_each(|a| w.expr(a)));
            for (k, (a, ty)) in args.iter().zip(&want).enumerate() {
                let (x, t) = b.bind_scalar(a)?;
                let x = b.coerce_assign(x, &t, &format!("${}", k + 1), ty).map_err(|e| {
                    if crate::analyze::is_input_error(&e) {
                        return crate::analyze::errpos(e, a.location());
                    }
                    PgError::new(code::DATATYPE_MISMATCH, format!("parameter ${} of type {} cannot be coerced to the expected type {}", k + 1, t.name(), ty.name()))
                        .with_hint("You will need to rewrite or cast the expression.")
                })?;
                b.check_calls()?;
                vals.push(eval(&x, &vec![], &ctx, None)?);
            }
            Ok(vals)
        })?;
        let types: Vec<Option<DataType>> = ptypes.into_iter().map(Some).collect();
        Ok((inner, vals, types))
    }

    /// Execute one parsed statement with bound parameter values.
    pub fn execute_stmt(&mut self, stmt: &Statement, params: &[Datum], param_types: &[Option<DataType>]) -> PgResult<ExecResult> {
        let block = self.txn.as_ref().map(|t| t.implicit);
        self.depth += 1;
        let r = self.execute_caught(block, stmt, params, param_types);
        self.depth -= 1;
        if self.depth == 0 {
            if let Some(t) = &mut self.txn {
                t.first = false;
            }
            if self.txn.is_none() || (block == Some(false) && matches!(stmt, Statement::Commit { chain: true } | Statement::Rollback { chain: true })) {
                self.count_end(matches!(&r, Ok(r) if r.tag != "ROLLBACK"));
            } else {
                self.counted().take_statement();
            }
            if let Err(e) = &r
                && e.sqlstate == "40P01"
            {
                self.db.stats.db(|d| d.deadlocks += 1);
            }
            self.show_transaction();
        }
        r
    }

    fn execute_caught(&mut self, block: Option<bool>, stmt: &Statement, params: &[Datum], param_types: &[Option<DataType>]) -> PgResult<ExecResult> {
        let done = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| self.execute(stmt, params, param_types)));
        done.unwrap_or_else(|p| {
            // a bug: its transaction is undone, as after any other error
            self.db.storage.abort_lost();
            self.ri.reset();
            if let (Some(implicit), None) = (block, &self.txn) {
                self.txn = Some(self.new_txn(implicit));
            }
            self.mark_failed();
            let what = p.downcast_ref::<String>().map(String::as_str).or_else(|| p.downcast_ref::<&str>().copied()).unwrap_or("unknown");
            pg_err!(code::INTERNAL_ERROR, "internal error: {what}")
        })
    }

    fn execute(&mut self, stmt: &Statement, params: &[Datum], param_types: &[Option<DataType>]) -> PgResult<ExecResult> {
        crate::stack::set_stack_base();
        self.interrupt.enter();
        let _memory = crate::memory::begin_statement();
        let _timer = self.interrupt.time_out_after(self.millis("statement_timeout"));
        // values of users' types come as text: only the catalog knows them
        let of_user = |(p, t): (&Datum, &Option<DataType>)| matches!((p, t), (Datum::Text(_), Some(t)) if crate::pgtype::is_users(t));
        let mut r = if params.iter().zip(param_types).any(of_user) {
            let (given, types) = (params.to_vec(), param_types.to_vec());
            self.with_read_txn(move |db, txn, info| {
                let cat = db.catalog(txn, info)?;
                given.into_iter().zip(&types).map(|(p, t)| if of_user((&p, t)) { crate::typecmds::input(&cat, info, &p.to_text().unwrap_or_default(), t.as_ref().expect("just seen")) } else { Ok(p) }).collect::<PgResult<Vec<_>>>()
            })
            .and_then(|given| self.execute_stmt_guts(stmt, &given, param_types))
        } else {
            self.execute_stmt_guts(stmt, params, param_types)
        };
        if let Ok(res) = &mut r
            && !res.streamed
            && let Err(e) = self.deliver(res)
        {
            r = Err(e);
        }
        crate::syscat::leave();
        let set = std::mem::take(&mut *self.info.set_config.lock().unwrap_or_else(|e| e.into_inner()));
        if r.is_ok() {
            let outside = self.txn.is_none();
            for (name, value, local) in set {
                self.autocommit_stmt = outside;
                if TXN_SETTINGS.contains(&name.to_lowercase().as_str()) {
                    self.execute_stmt_guts(&Statement::Set { name, value }, &[], &[])?;
                } else if outside && local {
                    // a new parameter stays, without a value
                    let name = name.to_lowercase();
                    if name.contains('.') && !self.settings.contains_key(&name) {
                        self.apply_setting(&name, "", false)?;
                    }
                } else {
                    let name = name.to_lowercase();
                    if crate::roles::is_identity(&name) {
                        // (it has been checked)
                        self.set_identity(&name, &value, local)?;
                        continue;
                    }
                    let value = if value.eq_ignore_ascii_case("default") { self.default_setting(&name) } else { value };
                    self.apply_setting(&name, &value, local)?;
                }
            }
        }
        // assign_transaction_timeout(): one that runs already stays
        if std::mem::take(&mut self.new_limit) {
            let ms = self.millis("transaction_timeout");
            if let Some(t) = self.txn.as_mut().filter(|t| !t.failed && (ms == 0 || t.timer.is_none())) {
                t.timer = self.interrupt.transaction_ends_after(ms);
            }
        }
        r
    }

    /// The rows of a statement that is done, as the client is to have them:
    /// for its DestReceiver, if there is one
    fn deliver(&self, res: &mut ExecResult) -> PgResult<()> {
        let stored = |res: &mut ExecResult| res.stored.take().map(|s| Arc::try_unwrap(s.0).map(|s| s.into_inner().unwrap_or_else(|e| e.into_inner())));
        if let (Some(CopyIo::Out { columns, data }), Some(d)) = (&mut res.copy, &self.dest) {
            let mut d = d.borrow_mut();
            d.over();
            d.copy_startup(*columns, std::mem::take(&mut res.notices));
            std::mem::take(data).into_iter().try_for_each(|l| d.copy_line(l))?;
            if let Some(Ok(s)) = stored(res) {
                let mut rows = s.into_reader()?;
                while let Some(r) = rows.next()? {
                    if let Some(Datum::Bytea(l)) = r.into_iter().next() {
                        d.copy_line(Arc::unwrap_or_clone(l))?;
                    }
                }
            }
            res.streamed = true;
            return Ok(());
        }
        let Some(columns) = &mut res.columns else { return Ok(()) };
        let unsettled;
        (*columns, unsettled) = crate::dest::described(columns);
        let settle = |r: &mut Row| unsettled.iter().filter(|&&i| i < r.len()).copied().collect::<Vec<_>>().into_iter().for_each(|i| crate::pgtype::settle(&mut r[i]));
        let Some(d) = &self.dest else {
            res.rows.iter_mut().for_each(settle);
            return Ok(());
        };
        let mut d = d.borrow_mut();
        d.over();
        d.startup(columns, std::mem::take(&mut res.notices));
        for mut r in std::mem::take(&mut res.rows) {
            settle(&mut r);
            d.receive(r)?;
        }
        if let Some(Ok(s)) = stored(res) {
            let mut rows = s.into_reader()?;
            while let Some(mut r) = rows.next()? {
                settle(&mut r);
                d.receive(r)?;
            }
        }
        res.streamed = true;
        Ok(())
    }

    /// The type of an oid that a client gives a parameter
    pub fn parameter_type(&mut self, oid: u32) -> Option<DataType> {
        self.with_read_txn(|db, txn, info| {
            db.catalog(txn, info)?;
            Ok(crate::pgtype::data_type(oid))
        })
        .ok()
        .flatten()
    }

    /// A setting in milliseconds
    fn millis(&self, name: &str) -> u64 {
        self.settings.get(name).and_then(|v| parse_millis(name, v).ok()).unwrap_or(0) as u64
    }

    /// SET and SET LOCAL. What a transaction block sets is undone if it
    /// fails, and SET LOCAL when it ends
    /// The role or the session user. Another session user is no other role
    fn set_identity(&mut self, name: &str, value: &str, local: bool) -> PgResult<()> {
        if name == "session_authorization" {
            self.apply_setting("role", "none", local)?;
        }
        self.apply_setting(name, value, local)
    }

    /// The roles that the settings name, in this catalog
    fn identify(&mut self, cat: &Catalog) {
        let now = ["session_authorization", "role"].map(|n| self.settings.get(n).cloned().unwrap_or_default());
        if now != self.identity {
            self.info.me = crate::roles::identity(cat, self.info.me, &now[0], &now[1]);
            self.identity = now;
        }
        if cat.sec.role(self.info.me.role).is_none_or(|r| r.name != self.info.user) {
            self.info.user = cat.sec.role_name(self.info.me.role);
        }
        let boss = if cat.sec.is_superuser(self.info.me.role) { "on" } else { "off" };
        if self.settings.get("is_superuser").is_none_or(|v| v != boss) {
            self.settings.insert("is_superuser".into(), boss.into());
            self.info.settings = Arc::new(self.settings.clone());
        }
    }

    fn apply_setting(&mut self, name: &str, value: &str, local: bool) -> PgResult<()> {
        if name == "datestyle" {
            // a new style keeps the old order, and the other way round
            self.enter_context();
        }
        let value = check_setting(name, value)?;
        if name == "timezone" {
            self.tz = crate::datetime::zone_from_setting(&value)?;
        }
        if !self.autocommit_stmt {
            let g = self.guc.get_or_insert_with(|| Guc { before: self.settings.clone(), after: self.settings.clone() });
            if !local {
                g.after.insert(name.to_string(), value.clone());
            }
        }
        self.settings.insert(name.to_string(), value);
        self.info.settings = Arc::new(self.settings.clone());
        self.new_limit |= name == "transaction_timeout";
        if name == "application_name" {
            self.show_application();
        }
        Ok(())
    }

    fn show_application(&self) {
        let name = self.settings.get("application_name").cloned().unwrap_or_default();
        self.info.activity.change(|a| a.application = name);
    }

    fn restore_settings(&mut self, mut s: BTreeMap<String, String>) {
        // (custom parameters stay, without a value)
        for n in self.settings.keys().filter(|n| n.contains('.')) {
            s.entry(n.clone()).or_default();
        }
        for n in TXN_SETTINGS {
            if let Some(v) = self.settings.get(n) {
                s.insert(n.to_string(), v.clone());
            }
        }
        if let Some(Ok(tz)) = s.get("timezone").map(|z| crate::datetime::zone_from_setting(z)) {
            self.tz = tz;
        }
        self.settings = s;
        self.info.settings = Arc::new(self.settings.clone());
        self.show_application();
    }

    /// AtEOXact_GUC()
    fn end_settings(&mut self, committed: bool) {
        if let Some(g) = self.guc.take() {
            self.restore_settings(if committed { g.after } else { g.before });
        }
    }

    /// bytea_output = escape?
    pub fn bytea_escape(&self) -> bool {
        self.settings.get("bytea_output").is_some_and(|v| v == "escape")
    }

    fn execute_stmt_guts(&mut self, stmt: &Statement, params: &[Datum], param_types: &[Option<DataType>]) -> PgResult<ExecResult> {
        self.enter_context();
        crate::adt::bytea::set_output_escape(self.bytea_escape());
        let _noting = crate::literals::Noting::begin(writes(stmt).is_some_and(|w| w.starts_with("CREATE") || w.starts_with("ALTER")));
        let db = self.db.clone();
        let storage = &db.storage;
        // IsTransactionExitStmt(): all that a failed transaction allows
        let exits = matches!(stmt, Statement::Commit { .. } | Statement::Rollback { .. } | Statement::RollbackTo { .. } | Statement::Execute { .. });
        if !exits && self.txn.as_ref().is_some_and(|t| t.failed && !t.implicit) {
            return pg_err!(code::IN_FAILED_SQL_TRANSACTION, "current transaction is aborted, commands ignored until end of transaction block");
        }
        match stmt {
            Statement::Prepare { name, types, stmt: inner } => {
                if self.txn.as_ref().is_some_and(|t| t.failed) {
                    return pg_err!(code::IN_FAILED_SQL_TRANSACTION, "current transaction is aborted, commands ignored until end of transaction block");
                }
                if self.all_prepared().contains_key(name) {
                    return pg_err!("42P05", "prepared statement \"{name}\" already exists");
                }
                let mut hints = Vec::new();
                for t in types {
                    let mut t = t.clone();
                    self.with_read_txn(|db, txn, info| {
                        let cat = db.catalog(txn, info)?;
                        crate::resolve::type_name(&cat, &names::enter(&cat, info), &mut t);
                        hints.push(Some(t.resolve()?));
                        Ok(())
                    })?;
                }
                let (ptypes, columns) = self.describe(inner, &hints)?;
                let kept = Kept::new((**inner).clone());
                kept.check_result(&(vec![], columns.clone()))?;
                self.store_prepared(name, kept, ptypes, columns, self.info.query.clone(), true);
                return Ok(ExecResult::command("PREPARE"));
            }
            Statement::Deallocate { name } => {
                match name {
                    None => self.all_prepared().clear(),
                    Some(n) => {
                        if self.all_prepared().remove(n).is_none() {
                            return pg_err!("26000", "prepared statement \"{n}\" does not exist");
                        }
                    }
                }
                return Ok(ExecResult::command(if name.is_none() { "DEALLOCATE ALL" } else { "DEALLOCATE" }));
            }
            Statement::Execute { name, args } => {
                let (inner, vals, types) = self.evaluate_params(name, args)?;
                self.describe_source(&inner, &types)?;
                self.planned(name);
                return self.execute_source(&inner, &vals, &types);
            }
            Statement::CreateAsExecute { into, stmt } => {
                let (made, vals, types) = self.create_as_execute(into, stmt)?;
                return self.execute_stmt(&made, &vals, &types);
            }
            Statement::Explain { options, stmt } if matches!(**stmt, Statement::CreateAsExecute { .. }) => {
                let Statement::CreateAsExecute { into, stmt } = &**stmt else { unreachable!() };
                let (made, vals, types) = self.create_as_execute(into, stmt)?;
                return self.execute_stmt(&Statement::Explain { options: options.clone(), stmt: Box::new(made) }, &vals, &types);
            }
            Statement::Explain { options, stmt } if matches!(**stmt, Statement::Execute { .. }) => {
                // ExplainExecuteQuery(): the plan for these parameter values
                let Statement::Execute { name, args } = &**stmt else { unreachable!() };
                let (inner, vals, types) = self.evaluate_params(name, args)?;
                self.planned(name);
                return self.execute_stmt(&Statement::Explain { options: options.clone(), stmt: Box::new(inner.stmt.clone()) }, &vals, &types);
            }
            Statement::Begin { modes, .. } => {
                if let Some(t) = &mut self.txn {
                    if t.implicit {
                        t.implicit = false;
                        self.set_modes(modes)?;
                        let mut r = ExecResult::command(command_name(stmt));
                        r.txn_event = Some(TxnEvent::Begin);
                        return Ok(r);
                    }
                    self.set_modes(modes)?;
                    return Ok(ExecResult::command(command_name(stmt)).with_warning("there is already a transaction in progress"));
                }
                self.txn = Some(self.new_txn(false));
                self.set_modes(modes)?;
                let mut r = ExecResult::command(command_name(stmt));
                r.txn_event = Some(TxnEvent::Begin);
                return Ok(r);
            }
            Statement::SetTransaction { session: false, modes } => {
                if self.txn.as_ref().is_some_and(|t| t.failed) {
                    return pg_err!(code::IN_FAILED_SQL_TRANSACTION, "current transaction is aborted, commands ignored until end of transaction block");
                }
                let r = ExecResult::command("SET");
                if self.txn.is_none() {
                    // the modes are of the statement's own transaction
                    return Ok(r.with_warning("SET TRANSACTION can only be used in transaction blocks"));
                }
                self.set_modes(modes)?;
                return Ok(r);
            }
            Statement::Set { name, value } | Statement::SetLocal { name, value } if TXN_SETTINGS.contains(&name.to_lowercase().as_str()) => {
                let name = name.to_lowercase();
                let mode = if value.eq_ignore_ascii_case("default") { Err(cannot_reset(&name)) } else { mode_setting(&name, value) };
                let r = match mode {
                    Ok(m) => self.execute_stmt(&Statement::SetTransaction { session: false, modes: vec![m] }, &[], &[]),
                    Err(e) => {
                        self.mark_failed();
                        Err(e)
                    }
                };
                // the parameter alone needs no block
                return r.map(|r| ExecResult { notices: vec![], ..r });
            }
            Statement::Reset { name: Some(name) } if TXN_SETTINGS.contains(&name.to_lowercase().as_str()) => {
                self.mark_failed();
                return Err(cannot_reset(&name.to_lowercase()));
            }
            Statement::Commit { chain } | Statement::Rollback { chain } => {
                let commit = matches!(stmt, Statement::Commit { .. });
                let word = if commit { "COMMIT" } else { "ROLLBACK" };
                // AND CHAIN needs an explicit transaction block
                if *chain && self.txn.as_ref().is_none_or(|t| t.implicit) {
                    return pg_err!(code::NO_ACTIVE_SQL_TRANSACTION, "{word} AND CHAIN can only be used in transaction blocks");
                }
                let Some(mut t) = self.txn.take() else {
                    return Ok(ExecResult::command(word).with_warning("there is no transaction in progress"));
                };
                let implicit = t.implicit;
                // what an open subtransaction set ends with it
                let modes = Modes { read_only: t.savepoints.first().map_or(t.modes.read_only, |s| s.read_only), ..t.modes };
                let committed = !(t.failed || !commit);
                // portals end with the transaction, except held ones it committed
                self.open_cursors().retain(|_, c| c.hold && (committed || !c.in_txn));
                self.open_cursors().values_mut().for_each(|c| c.in_txn = false);
                let settings_stay = !t.failed && commit;
                if !settings_stay {
                    self.end_settings(false);
                }
                let mut r = if t.failed || !commit {
                    self.ri.reset();
                    storage.abort(t.txn)?;
                    ExecResult::command("ROLLBACK")
                } else {
                    // deferred RI checks fire at COMMIT
                    if let Err(e) = self.run_deferred(&mut t) {
                        self.ri.reset();
                        storage.abort(t.txn)?;
                        self.end_settings(false);
                        return Err(e);
                    }
                    let done = self.commit(t.txn);
                    self.end_settings(done.is_ok());
                    done?;
                    let mut r = ExecResult { notices: self.take_notices(), ..ExecResult::command("COMMIT") };
                    r.notices.extend(storage.notifications.take_warning(self.info.pid).map(|w| ("WARNING", w)));
                    r
                };
                if implicit {
                    // (there was only that of the query string or pipeline)
                    r = r.with_warning("there is no transaction in progress");
                }
                if *chain {
                    // a new transaction starts at once, still in a block
                    // with the same modes (RestoreTransactionCharacteristics)
                    self.txn = Some(TxnState { modes, ..self.new_txn(false) });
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
                let cursors = self.cursors.lock().unwrap_or_else(|e| e.into_inner()).iter().map(|(n, c)| (n.clone(), c.created)).collect();
                t.savepoints.push(Savepoint { cursors, name: name.clone(), mark: m, read_only: t.modes.read_only, settings: self.settings.clone(), guc: self.guc.clone(), counted: self.info.counted.lock().unwrap_or_else(|e| e.into_inner()).keep() });
                self.ri.marks.push(self.ri.deferred.len());
                return Ok(ExecResult::command("SAVEPOINT"));
            }
            Statement::Release { name } => {
                let Some(t) = self.txn.as_mut().filter(|t| !t.implicit) else {
                    return pg_err!(code::NO_ACTIVE_SQL_TRANSACTION, "RELEASE SAVEPOINT can only be used in transaction blocks");
                };
                if t.failed {
                    return pg_err!(code::IN_FAILED_SQL_TRANSACTION, "current transaction is aborted, commands ignored until end of transaction block");
                }
                let Some(i) = t.savepoints.iter().rposition(|s| &s.name == name) else {
                    t.failed = true;
                    return pg_err!(code::INVALID_SAVEPOINT_SPECIFICATION, "savepoint \"{name}\" does not exist");
                };
                // releasing a savepoint also releases every one defined after it
                t.modes.read_only = t.savepoints[i].read_only;
                t.savepoints.truncate(i);
                self.ri.marks.truncate(i);
                return Ok(ExecResult::command("RELEASE"));
            }
            Statement::RollbackTo { name } => {
                let Some(t) = self.txn.as_mut().filter(|t| !t.implicit) else {
                    return pg_err!(code::NO_ACTIVE_SQL_TRANSACTION, "ROLLBACK TO SAVEPOINT can only be used in transaction blocks");
                };
                let Some(i) = t.savepoints.iter().rposition(|s| &s.name == name) else {
                    t.failed = true;
                    return pg_err!(code::INVALID_SAVEPOINT_SPECIFICATION, "savepoint \"{name}\" does not exist");
                };
                let m = t.savepoints[i].mark;
                t.modes.read_only = t.savepoints[i].read_only;
                // the savepoint itself stays; later ones are gone
                t.savepoints.truncate(i + 1);
                if let Some(&len) = self.ri.marks.get(i) {
                    self.ri.deferred.truncate(len);
                }
                self.ri.marks.truncate(i + 1);
                storage.rollback_subxact(&t.txn, m)?;
                self.info.counted.lock().unwrap_or_else(|e| e.into_inner()).undo_to(&t.savepoints[i].counted);
                t.failed = false;
                // AtSubAbort_Portals()
                let open = &t.savepoints[i].cursors;
                self.cursors.lock().unwrap_or_else(|e| e.into_inner()).retain(|n, c| c.pinned || open.iter().any(|o| (&o.0, o.1) == (n, c.created)));
                let (settings, guc) = (t.savepoints[i].settings.clone(), t.savepoints[i].guc.clone());
                if self.guc.is_some() {
                    self.restore_settings(settings);
                    self.guc = guc;
                }
                return Ok(ExecResult::command("ROLLBACK"));
            }
            Statement::AlterTable(a) if self.txn.as_ref().is_some_and(|t| !t.implicit) && a.actions.iter().any(|x| matches!(x, AlterAction::DetachPartition { concurrently: true, .. })) => {
                return Err(self.not_in_block("ALTER TABLE ... DETACH CONCURRENTLY"));
            }
            Statement::Tablespace(s) if self.txn.as_ref().is_some_and(|t| !t.implicit) && matches!(s.cmd, crate::ast::TablespaceCmd::Create { .. } | crate::ast::TablespaceCmd::Drop { .. }) => {
                return Err(self.not_in_block(crate::tablespace::tag(s)));
            }
            Statement::Cluster(c) if c.table.is_none() && self.txn.as_ref().is_some_and(|t| !t.implicit) => {
                return Err(self.not_in_block(if c.repack { "REPACK" } else { "CLUSTER" }));
            }
            Statement::Vacuum { vacuum: true, .. } if self.txn.as_ref().is_some_and(|t| !t.implicit) => {
                return Err(self.not_in_block("VACUUM"));
            }
            Statement::Utility { tag } => {
                if tag == "DISCARD ALL" && self.txn.as_ref().is_some_and(|t| !t.implicit) {
                    return Err(self.not_in_block("DISCARD ALL"));
                }
                if tag == "DISCARD ALL" {
                    // DiscardAll()
                    self.open_cursors().clear();
                    for n in self.settings.keys().filter(|k| !TXN_SETTINGS.contains(&k.as_str())).cloned().collect::<Vec<_>>() {
                        self.apply_setting(&n, &self.default_setting(&n), false)?;
                    }
                    self.all_prepared().clear();
                    storage.unlock_session(self.info.pid);
                    storage.notifications.unlisten_all(self.info.pid);
                }
                if matches!(tag.as_str(), "DISCARD ALL" | "DISCARD TEMP" | "DISCARD TEMPORARY") {
                    self.drop_temp()?;
                }
                return Ok(ExecResult::command(tag.clone()));
            }
            Statement::Checkpoint => {
                self.with_read_txn(|db, txn, info| crate::aclcat::may_checkpoint(&*db.catalog(txn, info)?, info))?;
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
        self.autocommit_stmt = autocommit;
        let mut state = match self.txn.take() {
            Some(t) => t,
            None => self.new_txn(false),
        };
        crate::datetime::set_ctx(crate::datetime::Ctx { txn_start: state.start, ..self.datetime_ctx() });
        self.enter_encoding();
        self.show_modes(state.modes);
        self.info.activity.change(|a| a.xact_start = state.start);
        if state.modes.read_only
            && let Some(what) = writes(stmt)
            && !(self.info.temp.used.load(std::sync::atomic::Ordering::Relaxed) && db.catalog(&state.txn, &self.info).is_ok_and(|c| only_temporary(&c, &self.info, stmt)))
        {
            let e = PgError::new("25006", format!("cannot execute {what} in a read-only transaction"));
            if autocommit {
                storage.abort(state.txn)?;
            } else {
                self.fail_txn(&mut state);
                self.txn = Some(state);
            }
            return Err(e);
        }
        if matches!(stmt, Statement::SetTransactionSnapshot { .. }) {
            // ImportSnapshot()
            let e = if !autocommit && state.snapshot_set {
                Some(PgError::new(code::ACTIVE_SQL_TRANSACTION, "SET TRANSACTION SNAPSHOT must be called before any query"))
            } else if !autocommit && !state.modes.isolation.one_snapshot() {
                Some(PgError::new(code::FEATURE_NOT_SUPPORTED, "a snapshot-importing transaction must have isolation level SERIALIZABLE or REPEATABLE READ"))
            } else {
                None
            };
            if let Some(e) = e {
                self.fail_txn(&mut state);
                self.txn = Some(state);
                return Err(e);
            }
        }
        if !autocommit {
            Self::fresh_snapshot(storage, &mut state);
        }
        state.snapshot_set |= takes_snapshot(stmt);
        // READ COMMITTED: a statement that meets a row changed since its
        // snapshot goes on with the latest version of the row (EvalPlanQual)
        // if it changes one table, and else runs again with a new snapshot
        let each_statement = !state.modes.isolation.one_snapshot();
        // An implicit block (a pipeline up to its Sync, which is how drivers
        // send even single statements) that has done nothing yet can start
        // over like a single statement
        let restartable = autocommit || (state.implicit && state.savepoints.is_empty() && storage.untouched(&state.txn));
        // CALL and DO may end the transaction (SPI's non-atomic contexts)
        let non_atomic = (autocommit || (state.implicit && state.first)) && matches!(stmt, Statement::Call(_) | Statement::Do { .. });
        // they have done so: they cannot start over
        let mut ended = false;
        let mut attempts = 0;
        loop {
            let result = loop {
                let mark = storage.mark(&state.txn);
                let queued = self.ri.deferred.len();
                if let Err(e) = self.start_serializable(stmt, &state) {
                    break Err(e);
                }
                self.procedure = non_atomic.then(|| TxnState { txn: Txn::none(self.info.pid), savepoints: vec![], timer: None, ..state });
                let mut r = self.execute_inner(stmt, &state.txn, params, param_types);
                self.procedure = None;
                if let Some(now) = self.renewed.take() {
                    (state.modes, state.start, state.snapshot_set, state.timer) = (now.modes, now.start, true, now.timer);
                    ended = true;
                    break r;
                }
                // a client that has a part of the result cannot get another
                // one: that part would have to be right (see dest.rs)
                let sent = self.dest.as_ref().is_some_and(|d| d.borrow().sent());
                // the client gets the result before the commit at Sync, so
                // what would fail there has to show now
                if r.is_ok() && (restartable || each_statement) && !autocommit && storage.commit_conflicts(&state.txn, &mark) {
                    r = Err(PgError::new(code::SERIALIZATION_FAILURE, "could not serialize access due to concurrent update"));
                }
                if r.is_err() {
                    // the checks of the undone statement go with it
                    self.ri.deferred.truncate(queued);
                }
                // (one that cannot go on with the latest versions does not ask)
                let recheck = each_statement && !sent && matches!(&r, Err(e) if e.sqlstate == WAIT_SQLSTATE || (e.sqlstate == code::SERIALIZATION_FAILURE && !crate::storage::predicate::is_failure(e))) && state.txn.start_recheck();
                if !recheck {
                    state.txn.end_recheck();
                }
                // (before an error that stays one, the client gets the rows)
                let again = matches!(&r, Err(e) if e.sqlstate == WAIT_SQLSTATE || e.sqlstate == code::SERIALIZATION_FAILURE);
                if let (true, Some(d), false) = (again, &self.dest, sent) {
                    d.borrow_mut().discard();
                }
                match r {
                    Err(_) if recheck => {
                        storage.rollback_to(&state.txn, mark)?;
                        storage.undo_session_locks(&state.txn);
                    }
                    Err(e) if sent => {
                        storage.rollback_to(&state.txn, mark)?;
                        let waits = e.sqlstate == WAIT_SQLSTATE;
                        break Err(if waits { PgError::new(code::SERIALIZATION_FAILURE, "could not serialize access due to concurrent update") } else { e });
                    }
                    Err(e) if e.sqlstate == WAIT_SQLSTATE => {
                        storage.rollback_to(&state.txn, mark)?;
                        storage.undo_session_locks(&state.txn);
                        if let Err(e) = storage.wait(&state.txn) {
                            break Err(e);
                        }
                        if autocommit || each_statement {
                            storage.refresh(&state.txn);
                        }
                    }
                    Err(e) if each_statement && !autocommit && e.sqlstate == code::SERIALIZATION_FAILURE && attempts < 1000 => {
                        attempts += 1;
                        storage.rollback_to(&state.txn, mark)?;
                        storage.undo_session_locks(&state.txn);
                        storage.refresh(&state.txn);
                    }
                    Err(e) if restartable && e.sqlstate == code::SERIALIZATION_FAILURE && !crate::storage::predicate::is_failure(&e) && attempts < 1000 => {
                        // single statement: retry with a new snapshot (read committed behavior)
                        attempts += 1;
                        storage.undo_session_locks(&state.txn);
                        storage.abort(std::mem::replace(&mut state.txn, storage.begin_for(self.info.pid)))?;
                    }
                    Err(e) => {
                        storage.rollback_to(&state.txn, mark)?;
                        break Err(e);
                    }
                    Ok(v) => break Ok(v),
                }
            };
            storage.end_statement(&state.txn);
            if !autocommit {
                if result.is_err() {
                    self.fail_txn(&mut state);
                }
                self.txn = Some(state);
                return result;
            }
            let result = match result {
                Ok(mut v) => match self.run_deferred(&mut state) {
                    Ok(()) => {
                        v.notices.append(&mut self.take_notices());
                        Ok(v)
                    }
                    Err(mut e) => {
                        if !v.notices.is_empty() {
                            e.extra().notices.splice(0..0, v.notices);
                        }
                        Err(e)
                    }
                },
                e => e,
            };
            self.ri.reset();
            match result {
                Ok(mut v) => match self.commit(state.txn) {
                    Ok(()) => {
                        v.notices.extend(storage.notifications.take_warning(self.info.pid).map(|w| ("WARNING", w)));
                        return Ok(v);
                    }
                    // commit-time conflict (e.g. a concurrent CREATE INDEX): run it again
                    Err(e) if e.sqlstate == code::SERIALIZATION_FAILURE && !crate::storage::predicate::is_failure(&e) && attempts < 1000 && !ended && !self.dest.as_ref().is_some_and(|d| d.borrow().sent()) => {
                        attempts += 1;
                        if let Some(d) = &self.dest {
                            d.borrow_mut().discard();
                        }
                        state = self.new_txn(false);
                    }
                    Err(e) => return Err(e),
                },
                // a deferred check met a key changed since the snapshot
                Err(e) if e.sqlstate == code::SERIALIZATION_FAILURE && !crate::storage::predicate::is_failure(&e) && attempts < 1000 && !ended && !self.dest.as_ref().is_some_and(|d| d.borrow().sent()) => {
                    attempts += 1;
                    if let Some(d) = &self.dest {
                        d.borrow_mut().discard();
                    }
                    storage.abort(state.txn)?;
                    state = self.new_txn(false);
                }
                Err(e) => {
                    storage.abort(state.txn)?;
                    return Err(e);
                }
            }
        }
    }

    /// CopyGetData(): data of the COPY FROM STDIN in progress
    pub fn copy_in_data(&mut self, bytes: &[u8]) {
        if self.pending_copy.is_none() || self.copy_too_large {
            return;
        }
        if self.copy_buf.len() + bytes.len() > crate::memory::statement_limit() {
            // skip the rest; copy_in_done() reports it
            self.copy_buf = Vec::new();
            self.copy_too_large = true;
            return;
        }
        self.copy_buf.extend_from_slice(bytes);
    }

    /// The client's CopyDone: load the data, as the COPY statement
    pub fn copy_in_done(&mut self) -> PgResult<ExecResult> {
        let Some(stmt) = self.pending_copy.take() else {
            return pg_err!("08P01", "unexpected message type 0x63 during COPY from stdin");
        };
        let data = std::mem::take(&mut self.copy_buf);
        if std::mem::take(&mut self.copy_too_large) {
            self.mark_failed();
            return Err(crate::memory::statement_too_large());
        }
        self.execute_stmt(&Statement::CopyFromData { stmt, data }, &[], &[])
    }

    /// The client's CopyFail
    pub fn copy_in_fail(&mut self, msg: &str) -> PgError {
        self.pending_copy = None;
        self.copy_buf = Vec::new();
        self.copy_too_large = false;
        self.after_copy = vec![];
        self.mark_failed();
        PgError::new("57014", format!("COPY from stdin failed: {msg}"))
    }

    /// The deferred RI checks, at the end of the transaction
    /// What comes before a commit
    fn run_deferred(&mut self, t: &mut TxnState) -> PgResult<()> {
        self.fire_deferred(t)?;
        self.on_commit_actions(t)
    }

    fn fire_deferred(&mut self, t: &mut TxnState) -> PgResult<()> {
        if self.ri.deferred.is_empty() {
            return Ok(());
        }
        let storage = &self.db.storage;
        let each_statement = !t.modes.isolation.one_snapshot();
        let mut attempts = 0;
        let mark = storage.mark(&t.txn);
        let queue = self.ri.deferred.clone();
        loop {
            // the triggers' queries see the latest state
            Self::fresh_snapshot(storage, t);
            let mut pend = queue.clone();
            let mut notices = vec![];
            let mut run = || -> PgResult<()> {
                // triggers may defer more
                while !pend.is_empty() {
                    let calls = Arc::new(crate::functions::Calls { read_only: t.modes.read_only.into(), ri: Mutex::new(self.ri.nested()), ..Default::default() });
                    let info = SessionInfo { calls: calls.clone(), ..self.info.clone() };
                    let cat = self.db.catalog(&t.txn, &info)?;
                    storage.begin_statement(&t.txn);
                    let r = crate::ri::evaluate(storage, &t.txn, &cat, &info, &pend);
                    storage.show_changes(&t.txn);
                    notices.append(&mut calls.notices.lock().unwrap_or_else(|e| e.into_inner()));
                    r?;
                    pend = std::mem::take(&mut calls.ri.lock().unwrap_or_else(|e| e.into_inner()).deferred);
                }
                Ok(())
            };
            match run() {
                Err(e) if e.sqlstate == WAIT_SQLSTATE => {
                    storage.rollback_to(&t.txn, mark)?;
                    storage.wait(&t.txn)?;
                }
                Err(e) if each_statement && e.sqlstate == code::SERIALIZATION_FAILURE && !e.is_raised() && attempts < 1000 => {
                    storage.rollback_to(&t.txn, mark)?;
                    attempts += 1;
                }
                r => {
                    notices.retain(|n| client_wants(&self.info.settings, n.0));
                    self.ri.deferred.clear();
                    return match r {
                        Err(mut e) => {
                            if !notices.is_empty() {
                                e.extra().notices = notices;
                            }
                            Err(e)
                        }
                        Ok(()) => {
                            self.late_notices.append(&mut notices);
                            Ok(())
                        }
                    };
                }
            }
        }
    }

    /// Run a procedure that may end the transaction
    fn with_procedure<T>(&mut self, t: TxnState, cat: &Arc<Catalog>, f: impl FnOnce(&dyn Transactions) -> PgResult<T>) -> PgResult<T> {
        let p = Procedure { ended: Cell::new(0), cat: RefCell::new(cat.clone()), inner: RefCell::new((self, t)) };
        let r = f(&p);
        let ended = p.ended.get() > 0;
        let (s, t) = p.inner.into_inner();
        s.renewed = ended.then_some(t);
        r
    }

    /// The end of a transaction inside a procedure: _SPI_commit() and
    /// _SPI_rollback()
    fn end_in_procedure(&mut self, mut t: TxnState, calls: &crate::functions::Calls, commit: bool) -> PgResult<()> {
        let db = self.db.clone();
        // what was set so far stays with a commit, but not SET LOCAL
        let set = std::mem::take(&mut *self.info.set_config.lock().unwrap_or_else(|e| e.into_inner()));
        let mut r = Ok(());
        if commit {
            let outside = std::mem::replace(&mut self.autocommit_stmt, false);
            r = set.into_iter().filter(|s| !TXN_SETTINGS.contains(&s.0.to_lowercase().as_str())).try_for_each(|(name, value, local)| {
                let name = name.to_lowercase();
                if crate::roles::is_identity(&name) {
                    return self.set_identity(&name, &value, local);
                }
                let value = if value.eq_ignore_ascii_case("default") { self.default_setting(&name) } else { value };
                self.apply_setting(&name, &value, local)
            });
            self.autocommit_stmt = outside;
        }
        // PreCommit_Portals(), AtAbort_Portals()
        self.open_cursors().retain(|_, c| c.pinned || (c.hold && (commit || !c.in_txn)));
        self.open_cursors().values_mut().for_each(|c| c.in_txn = false);
        let left = std::mem::take(&mut *calls.ri.lock().unwrap_or_else(|e| e.into_inner()));
        self.ri.deferred.extend(left.deferred);
        if commit && r.is_ok() {
            r = self.run_deferred(&mut t);
        }
        let r = match r {
            Ok(()) if commit => self.commit(t.txn),
            Ok(()) => db.storage.abort(t.txn),
            Err(e) => db.storage.abort(t.txn).and(Err(e)),
        };
        self.ri.reset();
        *calls.ri.lock().unwrap_or_else(|e| e.into_inner()) = self.ri.nested();
        let done = commit && r.is_ok();
        self.end_settings(done);
        self.count_end(done);
        let mut notices = calls.notices.lock().unwrap_or_else(|e| e.into_inner());
        notices.append(&mut self.late_notices);
        notices.extend(db.storage.notifications.take_warning(self.info.pid).map(|w| ("WARNING", w)));
        r.map_err(|mut e| {
            if e.extra.is_some() {
                notices.append(&mut e.extra().notices);
            }
            e
        })
    }

    /// GetTransactionSnapshot(), for SERIALIZABLE
    fn start_serializable(&self, stmt: &Statement, t: &TxnState) -> PgResult<()> {
        if t.modes.isolation != IsoLevel::Serializable || !takes_snapshot(stmt) || matches!(stmt, Statement::SetTransactionSnapshot { .. }) {
            return Ok(());
        }
        self.db.storage.begin_serializable(&t.txn, t.modes.read_only, t.modes.deferrable, None)
    }

    /// What a transaction has to know of the settings
    fn set_up(&self, txn: &Txn) {
        self.db.storage.set_lock_timeout(txn, self.millis("lock_timeout"), self.millis("deadlock_timeout"));
        txn.set_read_committed(self.info.settings.get("transaction_isolation").is_none_or(|v| v.starts_with("read")));
    }

    fn execute_inner(&mut self, stmt: &Statement, txn: &Txn, params: &[Datum], param_types: &[Option<DataType>]) -> PgResult<ExecResult> {
        // what the functions it calls share
        let calls = Arc::new(crate::functions::Calls { read_only: self.info.settings.get("transaction_read_only").is_some_and(|v| v == "on").into(), ri: Mutex::new(self.ri.nested()), ..Default::default() });
        let db = self.db.clone();
        db.storage.begin_statement(txn);
        self.set_up(txn);
        let open: Vec<String> = self.open_cursors().keys().cloned().collect();
        let mut r = self.execute_with(stmt, txn, params, param_types, calls.clone());
        db.storage.show_changes(txn);
        // what functions had to say comes first
        let cleaned = |mut v: Vec<(&'static str, String)>| {
            v.iter_mut().for_each(|n| n.1 = names::clean(std::mem::take(&mut n.1)));
            v
        };
        let mut notices = std::mem::take(&mut *calls.notices.lock().unwrap_or_else(|e| e.into_inner()));
        notices.extend(crate::tsearch::take_notices().into_iter().map(|n| ("NOTICE", n)));
        match &mut r {
            Ok(r) => {
                notices.append(&mut r.notices);
                notices.retain(|n| client_wants(&self.info.settings, n.0));
                r.notices = cleaned(notices);
            }
            Err(e) => {
                self.info.set_config.lock().unwrap_or_else(|e| e.into_inner()).clear();
                self.open_cursors().retain(|n, _| open.contains(n));
                if !notices.is_empty() {
                    e.extra().notices = cleaned(notices);
                }
            }
        }
        let r = r?;
        self.ri.deferred.append(&mut calls.ri.lock().unwrap_or_else(|e| e.into_inner()).deferred);
        Ok(r)
    }

    fn execute_with(&mut self, stmt: &Statement, txn: &Txn, params: &[Datum], param_types: &[Option<DataType>], calls: Arc<crate::functions::Calls>) -> PgResult<ExecResult> {
        let mut info = self.info.clone();
        info.calls = calls;
        info.txn_snapshot = Some((txn.oxid(), txn.snapshot()));
        info.in_block = !self.autocommit_stmt;
        let db = self.db.clone();
        let storage = &db.storage;
        let (cat, version) = db.catalog_and_version(txn, &info)?;
        self.identify(&cat);
        (info.me, info.user, info.settings) = (self.info.me, self.info.user.clone(), self.info.settings.clone());
        // one that is kept: it may have a plan
        let source = self.source.clone().filter(|s| std::ptr::eq(&s.stmt, stmt)).zip(version.map(|v| self.state(v)));
        let kept = source.as_ref().and_then(|(s, now)| s.ready(storage, now, param_types));
        if let Some(r) = &kept {
            for (table, mode) in &r.locks {
                storage.lock_table(txn, *table, *mode)?;
            }
            if let Some(q) = &r.plan {
                let ps = &self.planner_settings();
                return Part { storage, cat: &cat, info: &info, params, param_types, ps, checked: true, client: Some(self.dest.as_ref()), rewritten: true, keep: None }.query(txn, q);
            }
        }
        let mut ps = self.planner_settings();
        ps.choices = kept.as_ref().map(|r| r.choices.clone());
        // (the data of a COPY comes with a statement that was made ready)
        let resolved = if kept.is_some() || matches!(stmt, Statement::CopyFromData { .. }) { None } else { Some(crate::resolve::ready(&cat, &info, stmt)?) };
        let stmt = kept.as_ref().map(|r| &r.stmt).or(resolved.as_ref()).unwrap_or(stmt);
        if kept.is_none() {
            let locks = statement_locks(&cat, stmt);
            for (table, mode) in &locks {
                storage.lock_table(txn, *table, *mode)?;
            }
            if let Some((s, now)) = &source
                && !matches!(stmt, Statement::Select(_))
            {
                s.keep(now.clone(), param_types, Ready::new(storage, stmt.clone(), locks, None));
            }
        }
        if matches!(stmt, Statement::Lock { .. }) && self.autocommit_stmt {
            return pg_err!(code::NO_ACTIVE_SQL_TRANSACTION, "LOCK TABLE can only be used in transaction blocks");
        }
        if source.is_none() {
            if let Some(r) = utility(&db, txn, &cat, &info, stmt, params, param_types, &mut self.ri) {
                return r;
            }
            if let Some(r) = notes(storage, txn, &info, stmt) {
                return r;
            }
        }
        // (what a query with data-modifying WITH queries gives has to wait)
        let client = stmt.with().is_none_or(|w| w.modifying().is_none()).then_some(self.dest.as_ref());
        let part = Part { storage, cat: &cat, info: &info, params, param_types, ps: &ps, checked: false, client, rewritten: false, keep: source.as_ref().filter(|_| stmt.with().is_none_or(|w| w.modifying().is_none())).map(|(s, now)| (&**s, now)) };
        match stmt {
            Statement::Reindex(s) => {
                let in_block = !self.autocommit_stmt;
                if crate::event_trigger::concern(&cat, &info, stmt) {
                    return crate::event_trigger::around(&db, txn, &info, &mut self.ri, stmt, &mut |cat, _| crate::reindex::exec(storage, txn, cat, &info, s, in_block));
                }
                crate::reindex::exec(storage, txn, &cat, &info, s, in_block)
            }
            Statement::Login => crate::event_trigger::on_login(&db, txn, &info).map(|()| ExecResult::command("login")),
            Statement::Vacuum { vacuum, full, analyze, skip_locked, rels, only } => vacuum_stmt(storage, txn, &cat, &info, *vacuum, *full, *analyze, *skip_locked, rels, only),
            Statement::Explain { options, stmt } => explain_stmt(&db, txn, &cat, &info, options, stmt, params, param_types, &ps, &mut self.ri),
            Statement::Select(_) | Statement::Insert(_) | Statement::Update(_) | Statement::Delete(_) | Statement::Merge(_) => part.run_statement(txn, stmt, &mut self.ri),
            Statement::Copy(st) => {
                let o = crate::copy::process_options(&st.options, st.is_from)?;
                crate::roles::check_copy(&cat, &info, st)?;
                if !st.is_from {
                    let (names, rows, cols) = match &st.query {
                        None if let Some(s) = &st.dml => {
                            // BeginCopyTo()
                            crate::rules::single(&cat, &info, s, param_types, "COPY")?;
                            let returns = match &**s {
                                Statement::Merge(m) => !m.returning.is_empty(),
                                s => crate::rules::returning(s).is_some_and(|r| !r.is_empty()),
                            };
                            if !returns {
                                return pg_err!(code::FEATURE_NOT_SUPPORTED, "COPY query must have a RETURNING clause");
                            }
                            let r = Part { client: None, ..part }.run_statement(txn, s, &mut self.ri)?;
                            (r.columns.unwrap_or_default().into_iter().map(|c| (c.name, c.ty)).collect(), crate::copy::CopySource::Rows(r.rows), None)
                        }
                        Some(q) if crate::ast::modifying(&q.with).is_some() => {
                            let r = Part { client: None, ..part }.run_statement(txn, &Statement::Select(q.clone()), &mut self.ri)?;
                            (r.columns.unwrap_or_default().into_iter().map(|c| (c.name, c.ty)).collect(), crate::copy::CopySource::Rows(r.rows), None)
                        }
                        _ => crate::copy::copy_to_source(storage, txn, &cat, &info, st, &ps)?,
                    };
                    let (names, types): (Vec<String>, Vec<DataType>) = names.into_iter().unzip();
                    let t = st.table.as_ref().and_then(|n| cat.tables.get(n));
                    let cols = cols.unwrap_or_else(|| (0..names.len()).collect());
                    let fq = crate::copy::force_quote_flags(&o, t, &names, &cols)?;
                    let lines = crate::copy::CopyOut::new(o, names, types, fq)?;
                    let columns = lines.width();
                    let header = lines.header()?;
                    let mut n = 0u64;
                    // COPY TO a file writes it as the rows come
                    let streams = match (&self.dest, &st.filename) {
                        (Some(_), None) => rows.only_reads(storage, txn, &cat)?,
                        _ => false,
                    };
                    let each = |f: &mut dyn FnMut(Vec<u8>) -> PgResult<()>| -> PgResult<()> {
                        header.into_iter().try_for_each(&mut *f)?;
                        rows.each(storage, txn, &cat, &info, params, &mut |r| {
                            n += 1;
                            f(lines.line(&r)?)
                        })?;
                        lines.footer().into_iter().try_for_each(&mut *f)
                    };
                    let Some(f) = &st.filename else {
                        let mut r = ExecResult::command("COPY");
                        let mut data = vec![];
                        match &self.dest {
                            Some(d) if streams => {
                                d.borrow_mut().copy_startup(columns, vec![]);
                                each(&mut |l| d.borrow_mut().copy_line(l))?;
                                r.streamed = true;
                            }
                            Some(_) => {
                                let mut s = crate::spill::Store::new(ExecCtx::new(&cat, &crate::exec::NoRows, &[], &info).memory().0);
                                each(&mut |l| s.push(vec![Datum::Bytea(Arc::new(l))]))?;
                                r.stored = Some(crate::spill::Stored(Arc::new(Mutex::new(s))));
                            }
                            None => each(&mut |l| {
                                data.push(l);
                                Ok(())
                            })?,
                        }
                        r.tag = format!("COPY {n}");
                        r.copy = Some(CopyIo::Out { columns, data });
                        return Ok(r);
                    };
                    if st.is_program {
                        let mut bytes = vec![];
                        each(&mut |l| {
                            bytes.extend(crate::copy::platform_line(l, cfg!(windows)));
                            Ok(())
                        })?;
                        program_write(f, &bytes)?;
                    } else {
                        use std::io::Write;
                        if !f.starts_with('/') {
                            return pg_err!("42602", "relative path not allowed for COPY to file");
                        }
                        let failed = |e: &std::io::Error| file_error(e, format!("could not open file \"{f}\" for writing"), "COPY TO instructs the PostgreSQL server process to write a file. You may want a client-side facility such as psql's \\copy.");
                        let mut out = std::io::BufWriter::with_capacity(1 << 16, std::fs::File::create(f).map_err(|e| failed(&e))?);
                        each(&mut |l| out.write_all(&crate::copy::platform_line(l, cfg!(windows))).map_err(|e| PgError::new("58030", format!("could not write to COPY file: {}", io_message(&e)))))?;
                        out.flush().map_err(|e| PgError::new("58030", format!("could not write to COPY file: {}", io_message(&e))))?;
                    }
                    return Ok(ExecResult::command(format!("COPY {n}")));
                }
                // COPY FROM: the table, columns and WHERE first
                let name = st.table.as_ref().unwrap();
                if let Some(v) = cat.views.get(name) {
                    // CopyFrom() refuses a view once the client is sending
                    if let Some(c) = st.columns.iter().find(|c| !v.columns.iter().any(|x| &x.0 == *c)) {
                        return Err(no_column(c, name));
                    }
                    if st.filename.is_some() {
                        return Err(copy_to_view(name));
                    }
                    let ncols = if st.columns.is_empty() { v.columns.len() } else { st.columns.len() };
                    self.pending_copy = Some(st.clone());
                    self.copy_buf.clear();
                    let mut r = ExecResult::command("COPY");
                    r.copy = Some(CopyIo::In { columns: ncols });
                    return Ok(r);
                }
                let t = cat.tables.get(name).ok_or_else(|| cat.missing(name))?;
                if crate::policy::enabled(&cat, &info, None, t, false)? {
                    return Err(PgError::new(code::FEATURE_NOT_SUPPORTED, "COPY FROM not supported with row-level security").with_hint("Use INSERT statements instead."));
                }
                crate::copy::attnums(t, &st.columns)?;
                if let Some(w) = &st.where_clause {
                    crate::copy::bind_where(&cat, &info, t, w)?;
                }
                if o.format == crate::copy::Format::Binary {
                    return pg_err!(code::FEATURE_NOT_SUPPORTED, "COPY BINARY is not implemented yet");
                }
                match &st.filename {
                    None => {
                        let ncols = crate::copy::attnums(t, &st.columns)?.len();
                        self.pending_copy = Some(st.clone());
                        self.copy_buf.clear();
                        let mut r = ExecResult::command("COPY");
                        r.copy = Some(CopyIo::In { columns: ncols });
                        Ok(r)
                    }
                    Some(f) if st.is_program => {
                        let data = program_read(f)?;
                        copy_from(storage, txn, &cat, &info, st, &data, &mut self.ri).map_err(|e| crate::aclcat::censor(&cat, &info, e, &st.columns))
                    }
                    Some(f) => {
                        let data = std::fs::read(f).map_err(|e| file_error(&e, format!("could not open file \"{f}\" for reading"), "COPY FROM instructs the PostgreSQL server process to read a file. You may want a client-side facility such as psql's \\copy."))?;
                        copy_from(storage, txn, &cat, &info, st, &data, &mut self.ri).map_err(|e| crate::aclcat::censor(&cat, &info, e, &st.columns))
                    }
                }
            }
            Statement::CopyFromData { stmt, data } => copy_from(storage, txn, &cat, &info, stmt, data, &mut self.ri).map_err(|e| crate::aclcat::censor(&cat, &info, e, &stmt.columns)),
            Statement::Do { language, body, at } => {
                crate::roles::check_language(&cat, &info, language)?;
                let src = TxnRows { storage, txn, catalog: &cat };
                let ctx = ExecCtx::new(&cat, &src, &[], &info);
                match self.procedure.take() {
                    Some(t) => self.with_procedure(t, &cat, |c| crate::functions::execute_do(language, body, *at, &ctx, Some(c))),
                    None => crate::functions::execute_do(language, body, *at, &ctx, None),
                }
            }
            Statement::Call(e) => {
                let mut b = Binder::new(&cat, &info, param_types);
                let (call, args) = b.bind_call(e)?;
                b.check_rights()?;
                let src = TxnRows { storage, txn, catalog: &cat };
                let ctx = ExecCtx::new(&cat, &src, params, &info);
                let vals = args.iter().map(|a| eval(a, &vec![], &ctx, None)).collect::<PgResult<Vec<_>>>()?;
                match self.procedure.take() {
                    Some(t) if crate::functions::may_end_transactions(&call.func) => self.with_procedure(t, &cat, |c| crate::functions::call_procedure(&call, &vals, &ctx, Some(c))),
                    _ => crate::functions::call_procedure(&call, &vals, &ctx, None),
                }
            }
            Statement::DeclareCursor { name, hold, scroll, binary, insensitive, query } => {
                if *hold && info.me.restricted {
                    return pg_err!(code::INSUFFICIENT_PRIVILEGE, "cannot create a cursor WITH HOLD within security-restricted operation");
                }
                if let Some(l) = query.locking.first() {
                    let bad = if *hold {
                        Some((code::FEATURE_NOT_SUPPORTED, "WITH HOLD ...", "is not supported", "Holdable"))
                    } else if *scroll == Some(true) {
                        Some((code::FEATURE_NOT_SUPPORTED, "SCROLL CURSOR ...", "is not supported", "Scrollable"))
                    } else if *insensitive {
                        Some(("42P11", "INSENSITIVE CURSOR ...", "is not valid", "Insensitive"))
                    } else {
                        None
                    };
                    if let Some((state, what, why, kind)) = bad {
                        let what = if *hold { "CURSOR WITH HOLD ..." } else { what };
                        Binder::new(&cat, &info, param_types).bind_select(query)?;
                        return Err(PgError::new(state, format!("DECLARE {what} {} {why}", l.strength.name())).with_detail(format!("{kind} cursors must be READ ONLY.")));
                    }
                }
                if crate::ast::modifying(&query.with).is_some() {
                    let mut b = Binder::new(&cat, &info, param_types);
                    b.modifying_with = true;
                    b.bind_select(query)?;
                    return pg_err!(code::FEATURE_NOT_SUPPORTED, "DECLARE CURSOR must not contain data-modifying statements in WITH");
                }
                if self.autocommit_stmt && !*hold {
                    return pg_err!(code::NO_ACTIVE_SQL_TRANSACTION, "DECLARE CURSOR can only be used in transaction blocks");
                }
                if self.open_cursors().contains_key(name) {
                    return pg_err!("42P03", "cursor \"{name}\" already exists");
                }
                let mut b = Binder::new(&cat, &info, param_types);
                let q = b.bind_select(query)?;
                b.check_rights()?;
                let q = optimizer::optimize_query(q, &cat, &ps);
                let src = TxnRows { storage, txn, catalog: &cat };
                let ctx = ExecCtx::new(&cat, &src, params, &info);
                let scrolls = scroll.unwrap_or_else(|| query.locking.is_empty() && runs_backward(&q.plan));
                let mut rows = crate::spill::Store::new(ctx.memory().0);
                let places = crate::cursors::open(&q, &ctx, &mut |r| rows.push(r))?;
                self.open_cursors().insert(name.clone(), Cursor { columns: q.columns, rows, pos: 0, hold: *hold, in_txn: !self.autocommit_stmt, binary: *binary, scroll: scrolls, forward: *scroll == Some(false), text: info.query.clone(), created: crate::datetime::ctx().stmt_start, pinned: false, places: Some(places) });
                Ok(ExecResult::command("DECLARE CURSOR"))
            }
            Statement::Fetch { name, dir, move_only } => {
                let mut open = self.open_cursors();
                let Some(c) = open.get_mut(name) else {
                    return pg_err!("34000", "cursor \"{name}\" does not exist");
                };
                let mut rows = crate::spill::Store::new(ExecCtx::new(&cat, &crate::exec::NoRows, &[], &info).memory().0);
                let mut n = 0;
                c.fetch(dir, &mut |r| {
                    n += 1;
                    if *move_only { Ok(()) } else { rows.push(r.clone()) }
                })?;
                if *move_only {
                    return Ok(ExecResult::command(format!("MOVE {n}")));
                }
                Ok(ExecResult::of_store(c.columns.clone(), rows, format!("FETCH {n}")))
            }
            Statement::CloseCursor { name } => {
                match name {
                    None => self.open_cursors().clear(),
                    Some(n) => {
                        if self.open_cursors().remove(n).is_none() {
                            return pg_err!("34000", "cursor \"{n}\" does not exist");
                        }
                    }
                }
                Ok(ExecResult::command("CLOSE CURSOR"))
            }
            Statement::SetTransactionSnapshot { id } => {
                if self.autocommit_stmt {
                    return pg_err!(code::NO_ACTIVE_SQL_TRANSACTION, "SET TRANSACTION can only be used in transaction blocks");
                }
                // ImportSnapshot()
                if !id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'A'..=b'F' | b'-')) {
                    return pg_err!(code::INVALID_PARAMETER_VALUE, "invalid snapshot identifier: \"{id}\"");
                }
                let hex = |s: &str| u64::from_str_radix(s, 16).ok();
                let known = id.split_once('-').and_then(|(c, o)| Some((hex(c)?, hex(o)?)));
                let Some((_, oxid)) = known.filter(|(csn, oxid)| storage.import_snapshot(txn, *oxid, *csn)) else {
                    return pg_err!(code::UNDEFINED_OBJECT, "snapshot \"{id}\" does not exist");
                };
                let on = |n: &str| info.settings.get(n).is_some_and(|v| v == "on");
                if info.settings.get("transaction_isolation").is_some_and(|v| v == "serializable") {
                    storage.begin_serializable(txn, on("transaction_read_only"), on("transaction_deferrable"), Some(oxid))?;
                }
                Ok(ExecResult::command("SET"))
            }
            Statement::Lock { .. } => unreachable!(),
            Statement::Prepare { .. } | Statement::Execute { .. } | Statement::Deallocate { .. } => unreachable!(),
            Statement::SetConstraints { names, deferred } => {
                // WarnNoTransactionBlock()
                let warn = self.autocommit_stmt;
                // AfterTriggerSetState()
                let done = (|| {
                    match names {
                        None => {
                            self.ri.all = Some(*deferred);
                            self.ri.named.clear();
                        }
                        Some(ns) => {
                            for n in ns {
                                let (schema, bare) = (names::schema_of(n), names::bare(n));
                                let mut found: Vec<bool> = cat.tables.values().filter(|t| names::schema_of(&t.name) == schema).flat_map(|t| t.fkeys.iter().filter(|f| f.name == bare).map(|f| f.deferrable).chain(t.unique.iter().filter(|u| u.name == bare).map(|u| u.deferrable && !u.primary))).collect();
                                if crate::trigger::constraint_there(&cat, schema, bare) {
                                    found.extend(cat.triggers.values().flat_map(|l| l.iter()).filter(|t| t.def.constraint && t.def.name == bare).map(|t| t.def.deferrable));
                                }
                                let there = !found.is_empty() || schema_constraint_names(&cat, schema).contains(bare);
                                if !there {
                                    return pg_err!(code::UNDEFINED_OBJECT, "constraint \"{bare}\" does not exist");
                                }
                                if found.is_empty() || *deferred && found.contains(&false) {
                                    return pg_err!(code::WRONG_OBJECT_TYPE, "constraint \"{bare}\" is not deferrable");
                                }
                                self.ri.named.insert(bare.to_string(), *deferred);
                                // and those of the partitions
                                for t in cat.tables.values().filter(|t| t.partitioned() && names::schema_of(&t.name) == schema && t.unique.iter().any(|u| u.name == bare)) {
                                    let mut above: Vec<u32> = t.indexes.iter().filter(|i| i.name == bare).map(|i| i.oid).collect();
                                    for (p, i) in cat.inheritors(t).into_iter().flat_map(|p| p.indexes.iter().map(move |i| (p, i))).filter(|(p, _)| p.oid != t.oid) {
                                        if above.contains(&i.parent) && p.unique.iter().any(|u| u.name == i.name) {
                                            above.push(i.oid);
                                            self.ri.named.insert(i.name.clone(), *deferred);
                                        }
                                    }
                                }
                            }
                        }
                    }
                    if !*deferred {
                        let queue = self.ri.deferred.clone();
                        let now = self.ri.take_immediate(&cat);
                        if let Err(e) = crate::ri::evaluate(storage, txn, &cat, &info, &now) {
                            // still queued if this has to wait and run again
                            self.ri.deferred = queue;
                            return Err(e);
                        }
                    }
                    Ok(())
                })();
                if let Err(mut e) = done {
                    if warn && client_wants(&self.info.settings, "WARNING") && e.sqlstate != WAIT_SQLSTATE {
                        e.extra().notices.insert(0, ("WARNING", "SET CONSTRAINTS can only be used in transaction blocks".into()));
                    }
                    return Err(e);
                }
                let r = ExecResult::command("SET CONSTRAINTS");
                Ok(if warn { r.with_warning("SET CONSTRAINTS can only be used in transaction blocks") } else { r })
            }
            Statement::Reset { name: Some(name) } if crate::roles::is_identity(name) => {
                let v = crate::roles::check_identity(&cat, &info, name, "default")?;
                self.set_identity(&name.to_lowercase(), &v, false)?;
                Ok(ExecResult::command("RESET"))
            }
            Statement::Reset { name } => {
                if let Some(n) = name {
                    crate::guc_names::check_permission(n, &cat.sec, info.me.role)?;
                }
                let names: Vec<String> = match name {
                    Some(n) => vec![n.to_lowercase()],
                    None => self.settings.keys().filter(|k| !TXN_SETTINGS.contains(&k.as_str()) && !crate::roles::is_identity(k) && crate::guc::find(k).is_none_or(|g| !g.is("NO_RESET_ALL") && crate::guc::check_context(k).is_ok())).cloned().collect(),
                };
                for n in names {
                    if !self.settings.contains_key(&n) && !crate::guc_names::known(&n) {
                        return pg_err!(code::UNDEFINED_OBJECT, "unrecognized configuration parameter \"{n}\"");
                    }
                    let v = self.default_setting(&n);
                    self.apply_setting(&n, &v, false)?;
                }
                Ok(ExecResult::command("RESET"))
            }
            Statement::SetTransaction { modes, .. } => {
                // SET SESSION CHARACTERISTICS
                for m in modes {
                    let (name, value) = match m {
                        TxnMode::Isolation(l) => ("default_transaction_isolation", l.name()),
                        TxnMode::ReadOnly(b) => ("default_transaction_read_only", if *b { "on" } else { "off" }),
                        TxnMode::Deferrable(b) => ("default_transaction_deferrable", if *b { "on" } else { "off" }),
                    };
                    self.settings.insert(name.into(), value.into());
                }
                self.info.settings = Arc::new(self.settings.clone());
                Ok(ExecResult::command("SET"))
            }
            Statement::Set { name, value } | Statement::SetLocal { name, value } if crate::roles::is_identity(name) => {
                let local = matches!(stmt, Statement::SetLocal { .. });
                let v = crate::roles::check_identity(&cat, &info, name, value)?;
                if local && self.autocommit_stmt {
                    return Ok(ExecResult::command("SET").with_warning("SET LOCAL can only be used in transaction blocks"));
                }
                self.set_identity(&name.to_lowercase(), &v, local)?;
                self.identify(&cat);
                Ok(ExecResult::command("SET"))
            }
            Statement::Set { name, value } => {
                let name = name.to_lowercase();
                crate::guc_names::check_permission(&name, &cat.sec, info.me.role)?;
                let value = if value.eq_ignore_ascii_case("default") { self.default_setting(&name) } else { value.clone() };
                self.apply_setting(&name, &value, false)?;
                Ok(ExecResult::command("SET"))
            }
            Statement::SetLocal { name, value } => {
                let name = name.to_lowercase();
                crate::guc_names::check_permission(&name, &cat.sec, info.me.role)?;
                let value = if value.eq_ignore_ascii_case("default") { self.default_setting(&name) } else { value.clone() };
                if self.autocommit_stmt {
                    check_setting(&name, &value)?;
                    return Ok(ExecResult::command("SET").with_warning("SET LOCAL can only be used in transaction blocks"));
                }
                self.apply_setting(&name, &value, true)?;
                Ok(ExecResult::command("SET"))
            }
            Statement::Show { name } => {
                let key = name.to_lowercase();
                if key == "all" {
                    let columns = ["name", "setting", "description"].map(|n| OutputColumn { name: n.into(), ty: DataType::Text, table_oid: None, attnum: None, collation: Default::default() });
                    return Ok(ExecResult { columns: Some(columns.to_vec()), rows: crate::guc::show_all(&cat.sec, &info), ..ExecResult::command("SHOW") });
                }
                let guc = crate::guc::find(&key);
                if let Some(g) = guc {
                    crate::guc::examine(g, &cat.sec, info.me.role)?;
                }
                let Some(v) = self.settings.get(&key).cloned().or_else(|| crate::guc::default(&key)) else {
                    return pg_err!(code::UNDEFINED_OBJECT, "unrecognized configuration parameter \"{name}\"");
                };
                // SHOW labels the column with the parameter's canonical name
                let label = guc.map_or(key.as_str(), |g| g.name);
                Ok(ExecResult {
                    columns: Some(vec![OutputColumn { name: label.to_string(), ty: DataType::Text, table_oid: None, attnum: None, collation: Default::default() }]),
                    rows: vec![vec![Datum::Text(v)]],
                    tag: "SHOW".into(),
                    notices: vec![],
                    txn_event: None,
                    copy: None,
                    stored: None,
                    streamed: false,
                })
            }
            // handled before, or by utility()
            _ => unreachable!(),
        }
    }
}

pub(crate) fn cannot_reset(name: &str) -> PgError {
    PgError::new(code::FEATURE_NOT_SUPPORTED, format!("parameter \"{name}\" cannot be reset"))
}

/// PlannedStmtRequiresSnapshot(): after such a statement, the isolation
/// level cannot change any more
pub(crate) fn takes_snapshot(s: &Statement) -> bool {
    !matches!(
        s,
        Statement::Set { .. } | Statement::SetLocal { .. } | Statement::Reset { .. } | Statement::Show { .. } | Statement::SetTransaction { .. } | Statement::SetConstraints { .. } | Statement::Lock { .. } | Statement::Listen { .. } | Statement::Notify { .. } | Statement::Unlisten { .. } | Statement::Fetch { .. } | Statement::CloseCursor { .. } | Statement::Prepare { .. } | Statement::Deallocate { .. }
    )
}

pub(crate) fn no_column(c: &str, t: &str) -> PgError {
    PgError::new(code::UNDEFINED_COLUMN, format!("column \"{c}\" of relation \"{t}\" does not exist"))
}

fn describe_dml(
    b: &mut Binder,
    table: &str,
    loc: crate::ast::Loc,
    alias: Option<&str>,
    returning: &crate::ast::Returning,
    mode: crate::acl::AclMode,
    check: impl FnOnce(&mut Binder, &TargetRel) -> PgResult<()>,
) -> PgResult<Option<Vec<OutputColumn>>> {
    if let Some(d) = crate::syscat::lookup(table)
        && !b.catalog.sec.is_superuser(b.session.me.role)
    {
        // (superusers cannot change them here either)
        return Err(crate::acl::denied(crate::acl::Kind::Table, d.name));
    }
    let rel = TargetRel::open(b.catalog, table).map_err(|e| crate::analyze::errpos(e, loc.get()))?;
    rel.push_scope(b, alias);
    b.need_target(&rel, mode);
    let r = check(b, &rel);
    let cols = if r.is_ok() && !returning.is_empty() { Some(b.bind_returning(returning, false).map(|(_, c)| c)) } else { None };
    b.pop_scope();
    r?;
    // (a view that rules write for is not looked into)
    if !crate::rules::replaced(b.catalog, b.session, table, mode) {
        b.need_below(&rel)?;
    }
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
pub(crate) fn check_default(cat: &Catalog, info: &SessionInfo, d: &Expr, col: &str, ty: &DataType) -> PgResult<()> {
    if crate::analyze::contains_sublink(d) {
        return pg_err!(code::FEATURE_NOT_SUPPORTED, "cannot use subquery in DEFAULT expression");
    }
    let mut b = Binder::new(cat, info, &[]);
    b.push_empty_scope("DEFAULT expressions");
    let (e, t) = b.bind_scalar(d).map_err(|e| {
        if e.sqlstate == code::UNDEFINED_COLUMN {
            PgError::new("0A000", "cannot use column reference in DEFAULT expression")
        } else {
            e
        }
    })?;
    // length and precision are checked when a row is inserted, not here
    b.coerce_assign(e, &t, col, &without_typmod(ty))?;
    Ok(())
}

pub(crate) fn without_typmod(ty: &DataType) -> DataType {
    match ty {
        DataType::Varchar(_) => DataType::Varchar(None),
        DataType::Char(_) => DataType::Text,
        DataType::Numeric(_) => DataType::Numeric(None),
        DataType::Time(_) => DataType::Time(None),
        DataType::TimeTz(_) => DataType::TimeTz(None),
        DataType::Timestamp(_) => DataType::Timestamp(None),
        DataType::TimestampTz(_) => DataType::TimestampTz(None),
        other => other.clone(),
    }
}

fn build_table(c: &CreateTableStmt, oid: u32, info: &SessionInfo, validate: bool, taken: &dyn Fn(&str) -> bool, cat: &Catalog, base: Option<crate::inherit::Base>, notices: &mut Vec<(&'static str, String)>) -> PgResult<Table> {
    if validate && names::bare(&c.name).len() > 63 {
        return pg_err!(code::SYNTAX_ERROR, "identifier too long");
    }
    let mut columns: Vec<Column> = Vec::new();
    // names of the sequences made for this table's columns
    let mut seq_names: Vec<String> = Vec::new();
    let mut base = base;
    for (k, cd) in c.columns.iter().enumerate() {
        if columns.iter().any(|x| x.name == cd.name) || c.columns[..k].iter().any(|x| x.name == cd.name) {
            return pg_err!(code::DUPLICATE_COLUMN, "column \"{}\" specified more than once", cd.name);
        }
        let ty = match &base {
            // the parent's
            Some(b) if cd.typeless => match b.columns.iter().find(|x| x.name == cd.name) {
                Some(x) => x.ty.clone(),
                None => return pg_err!(code::UNDEFINED_COLUMN, "column \"{}\" does not exist", cd.name),
            },
            _ => cd.type_name.resolve()?,
        };
        if validate {
            if let Some(d) = cd.default.as_ref().filter(|_| cd.generated.is_none()) {
                check_default(cat, info, d, &cd.name, &ty)?;
            }
        }
        if validate {
            check_attribute_name(&cd.name)?;
        }
        let col = column_from_def(cd, ty, &c.name, validate, cat, &mut seq_names)?;
        match &mut base {
            Some(b) if cd.typeless => b.own_options(col)?,
            Some(b) => columns.extend(b.merge_own(k, col, notices)?),
            None => columns.push(col),
        }
    }
    let mut inherited_checks = vec![];
    if let Some(b) = base {
        b.finish()?;
        columns.splice(0..0, b.columns);
        inherited_checks = b.checks;
    }
    let mut unique: Vec<UniqueConstraint> = Vec::new();
    let mut add = |cols: Vec<usize>, tc: &TableConstraint, columns: &mut Vec<Column>| -> PgResult<()> {
        let (primary, given, parent) = (tc.primary, tc.name.as_ref(), tc.parent);
        let more = key_index(columns, &cols, tc, validate)?;
        let all = indexing::all_columns(&cols, more.as_deref());
        if primary && unique.iter().any(|u| u.primary) {
            return pg_err!("42P16", "multiple primary keys for table \"{}\" are not allowed", c.name);
        }
        let name = match given {
            Some(n) => n.clone(),
            None if primary => format!("{}_pkey", names::bare(&c.name)),
            None => {
                let names = key_column_names(columns, &all);
                format!("{}_{}_{}", names::bare(&c.name), names.join("_"), key_suffix(tc))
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
                let x = &mut columns[i];
                if x.not_null && x.inh.no_inherit && validate {
                    return pg_err!(code::SYNTAX_ERROR, "conflicting NO INHERIT declaration for not-null constraint on column \"{}\"", x.name);
                }
                if x.not_null && !x.inh.not_null.local && validate {
                    x.inh.not_null.local = true;
                    x.not_null_name = None;
                }
                x.not_null = true;
            }
        }
        unique.push(UniqueConstraint { name, columns: cols, primary, parent, exclude: tc.excluded, more, deferrable: tc.deferrable, deferred: tc.initially_deferred });
        Ok(())
    };
    for cd in &c.columns {
        if !cd.primary_key && !cd.unique {
            continue;
        }
        let i = columns.iter().position(|x| x.name == cd.name).expect("one of the columns");
        if cd.primary_key {
            add(vec![i], &column_key(cd, true), &mut columns)?;
        }
        if cd.unique {
            add(vec![i], &column_key(cd, false), &mut columns)?;
        }
    }
    for tc in &c.constraints {
        if tc.check.is_some() || tc.fk.is_some() || tc.exclude.is_some() {
            continue;
        }
        if tc.not_null {
            let n = &tc.columns[0];
            let i = columns.iter().position(|x| &x.name == n).ok_or_else(|| PgError::new(code::UNDEFINED_COLUMN, format!("column \"{n}\" of relation \"{}\" does not exist", c.name)))?;
            if tc.no_inherit && c.partition_by.is_some() && validate {
                return pg_err!(code::WRONG_OBJECT_TYPE, "not-null constraints on partitioned tables cannot be NO INHERIT");
            }
            let x = &mut columns[i];
            if x.not_null && !x.inh.not_null.local {
                // AddRelationNotNullConstraints(): the parents have it too
                if tc.no_inherit {
                    return Err(crate::inherit::has_inherited_not_null(n));
                }
                x.inh.not_null.local = true;
                x.not_null_name = tc.name.clone();
            } else if x.not_null && validate {
                if x.inh.no_inherit != tc.no_inherit {
                    return pg_err!(code::SYNTAX_ERROR, "conflicting NO INHERIT declaration for not-null constraint on column \"{n}\"");
                }
                match (&x.not_null_name, &tc.name) {
                    (Some(a), Some(b)) if a != b => return pg_err!(code::SYNTAX_ERROR, "conflicting not-null constraint names \"{a}\" and \"{b}\""),
                    (None, Some(b)) => x.not_null_name = Some(b.clone()),
                    _ => {}
                }
            } else if tc.name.is_some() {
                x.not_null_name = tc.name.clone();
            }
            x.not_null = true;
            x.inh.no_inherit |= tc.no_inherit;
            continue;
        }
        let names = &tc.columns;
        let mut idx = Vec::new();
        for n in names {
            let i = columns
                .iter()
                .position(|x| &x.name == n)
                .ok_or_else(|| crate::analyze::errpos(PgError::new(code::UNDEFINED_COLUMN, format!("column \"{n}\" named in key does not exist")), tc.loc.get()))?;
            idx.push(i);
        }
        add(idx, tc, &mut columns)?;
    }
    if validate {
        if c.partition_by.is_some() && columns.iter().any(|x| x.not_null && x.inh.no_inherit) {
            return pg_err!(code::WRONG_OBJECT_TYPE, "not-null constraints on partitioned tables cannot be NO INHERIT");
        }
        // names given to several of them; an inherited one gives way
        for i in 0..columns.len() {
            let Some(n) = columns[i].not_null_name.clone().filter(|_| columns[i].not_null) else { continue };
            if columns.iter().enumerate().any(|(k, x)| k != i && x.not_null && x.not_null_name.as_ref() == Some(&n) && (k < i || x.inh.not_null.local)) {
                if columns[i].inh.not_null.local {
                    return pg_err!("42710", "constraint \"{n}\" for relation \"{}\" already exists", names::bare(&c.name));
                }
                columns[i].not_null_name = None;
            }
        }
    }
    let mut t = Table { name: c.name.clone(), oid, columns, unique, indexes: vec![], checks: inherited_checks, fkeys: vec![], comments: c.comments.iter().cloned().collect(), parents: c.parents.clone(), of_type: c.typed, partition_by: c.partition_by.clone().map(Arc::new), bound: c.bound.clone().map(Arc::new), pk_invalid: c.constraints.iter().any(|t| t.invalid), options: c.options.clone(), replident: c.replident.unwrap_or('d'), unlogged: c.unlogged, tablespace: crate::tablespace::of_token(&c.tablespace), foreign: c.foreign.as_ref().and_then(|f| f.stored.clone()).map(Arc::new), matview: None };
    if let Some(m) = &c.matview {
        let view = crate::catalog::View {
            name: t.name.clone(),
            oid,
            columns: t.columns.iter().map(|c| (c.name.clone(), c.ty.clone())).collect(),
            collations: t.columns.iter().map(|c| c.collation).collect(),
            query: m.0.clone(),
            query_sql: m.1.clone(),
            check_option: None,
            invoker: None,
            barrier: None,
            defaults: Default::default(),
            target: None,
            comments: Default::default(),
        };
        t.matview = Some(Arc::new(crate::catalog::MatView { view, populated: m.2 }));
    }
    if validate {
        for i in 0..t.columns.len() {
            crate::generated::check(cat, info, &t, i)?;
        }
        for u in &t.unique {
            crate::generated::check_index(&t, &u.columns, if u.primary { "primary keys" } else { "unique constraints" })?;
        }
    }
    // CHECK and FOREIGN KEY constraints in the order they appear
    let mut cons: Vec<&TableConstraint> = c.columns.iter().flat_map(|cd| cd.constraints.iter()).chain(c.constraints.iter().filter(|tc| tc.check.is_some() || tc.fk.is_some())).collect();
    cons.sort_by_key(|tc| tc.loc.get().unwrap_or(usize::MAX));
    for tc in cons.iter().filter(|tc| tc.check.is_some()) {
        if tc.no_inherit && t.partitioned() && validate {
            return pg_err!("42P16", "cannot add NO INHERIT constraint to partitioned table \"{}\"", names::bare(&t.name));
        }
        if validate && crate::inherit::merge_check(&mut t, tc, notices)? {
            continue;
        }
        add_check(&mut t, tc, taken)?;
    }
    for tc in cons.iter().filter(|tc| tc.fk.is_some()) {
        add_fkey(&mut t, tc, taken)?;
    }
    if validate {
        name_not_nulls(&mut t, None, taken);
    }
    Ok(t)
}

/// PRIMARY KEY or UNIQUE of a column definition as one of the table
fn column_key(cd: &crate::ast::ColumnDef, primary: bool) -> TableConstraint {
    let (deferrable, initially_deferred) = cd.key_defer[!primary as usize];
    TableConstraint { primary, name: if primary { cd.pk_name.clone() } else { cd.unique_name.clone() }, deferrable, initially_deferred, tail: cd.key_tail[!primary as usize].clone(), ..Default::default() }
}

/// ChooseIndexColumnNames() for plain columns
fn key_column_names(columns: &[Column], cols: &[usize]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for &c in cols {
        let base = &columns[c].name;
        let name = if out.contains(base) { (1..).map(|k| format!("{base}{k}")).find(|n| !out.contains(n)).expect("there is one") } else { base.clone() };
        out.push(name);
    }
    out
}

/// ChooseIndexName(): the copy of a key WITHOUT OVERLAPS is named as an
/// exclusion constraint
fn key_suffix(tc: &TableConstraint) -> &'static str {
    if tc.cloned && tc.period { "excl" } else { "key" }
}

/// What the index of a PRIMARY KEY or UNIQUE constraint has beyond its
/// columns. `check`: it is new
fn key_index(columns: &[Column], cols: &[usize], tc: &TableConstraint, check: bool) -> PgResult<Option<Arc<crate::catalog::IndexMore>>> {
    if check && tc.primary && tc.initially_deferred {
        return pg_err!(code::FEATURE_NOT_SUPPORTED, "primary keys that are INITIALLY DEFERRED are not implemented yet");
    }
    let mut more = crate::catalog::IndexMore::default();
    if tc.period {
        if check {
            crate::exclusion::check_period(columns, cols, tc)?;
        }
        let types: Vec<DataType> = cols.iter().map(|&c| columns[c].ty.clone()).collect();
        more = (*crate::exclusion::period_key(&types, check)?).clone();
    } else if check {
        for &c in cols {
            crate::opclasscmds::resolve(crate::opclasscmds::BTREE, None, columns[c].ty.oid())?;
        }
    }
    for n in tc.tail.include.iter().filter_map(|e| e.name.as_ref()) {
        let c = columns.iter().position(|c| c.name == *n).ok_or_else(|| crate::analyze::errpos(PgError::new(code::UNDEFINED_COLUMN, format!("column \"{n}\" named in key does not exist")), tc.loc.get()))?;
        more.include.push(c);
    }
    if check {
        crate::reloptions::check_index_options(if more.method == 0 { crate::opclasscmds::BTREE } else { more.method }, &tc.tail.with)?;
    }
    (more.nulls_not_distinct, more.with, more.replident, more.clustered) = (tc.tail.nulls_not_distinct, tc.tail.with.clone(), tc.tail.replident, tc.tail.clustered);
    more.tablespace = crate::tablespace::of_token(&tc.tail.tablespace);
    Ok(more.settled())
}

/// AddRelationNotNullConstraints(): a NOT NULL constraint without a name is
/// <table>_<column>_not_null, unless something else in the schema is
/// called that; then its name has to be stored. `old`: the table before,
/// whose constraints have theirs.
fn name_not_nulls(t: &mut Table, old: Option<&Table>, taken: &dyn Fn(&str) -> bool) {
    for i in 0..t.columns.len() {
        let c = &t.columns[i];
        if !c.not_null || c.not_null_name.is_some() || old.is_some_and(|o| o.columns.iter().any(|x| x.name == c.name && x.not_null && x.not_null_name.is_none())) {
            continue;
        }
        let default = crate::syscat::not_null_name(t, c);
        let mine: Vec<String> = constraint_names_without(t, Some(i));
        let name = choose_constraint_name(names::bare(&t.name), Some(&c.name), "not_null", taken, &mine);
        if name != default {
            t.columns[i].not_null_name = Some(name);
        }
    }
}

/// CheckAttributeNamesTypes(): not the name of a system column
pub(crate) fn check_attribute_name(n: &str) -> PgResult<()> {
    if ["tableoid", "cmax", "xmax", "cmin", "xmin", "ctid"].contains(&n) {
        return pg_err!(code::DUPLICATE_COLUMN, "column name \"{n}\" conflicts with a system column name");
    }
    Ok(())
}

/// The catalog column of a column definition. A new serial or identity
/// column (`validate`) gets its sequence, without an oid yet; a stored
/// one has its sequence written out.
fn column_from_def(cd: &crate::ast::ColumnDef, ty: DataType, table: &str, validate: bool, cat: &Catalog, seq_names: &mut Vec<String>) -> PgResult<Column> {
    let identity = cd.identity.as_ref().map(|i| if i.always { 'a' } else { 'd' });
    let seq = if let Some((name, oid, opts)) = &cd.owned_seq {
        Some(crate::catalog::OwnedSeq { name: name.clone(), oid: *oid, params: crate::sequence::params_from(opts)?, comment: cd.owned_seq_comment.clone() })
    } else if validate && (cd.serial || cd.identity.is_some()) {
        let opts = cd.identity.as_ref().map(|i| i.options.as_slice()).unwrap_or(&[]);
        let s = crate::sequence::column_sequence(cat, table, &cd.name, &ty, cd.identity.is_some(), opts, seq_names)?;
        seq_names.push(s.name.clone());
        Some(s)
    } else if cd.serial || cd.identity.is_some() {
        // written by an older version: the sequence follows the column
        let name = cd.seq_name.clone().unwrap_or_else(|| format!("{table}_{}_seq", cd.name));
        Some(crate::catalog::OwnedSeq { name, oid: None, params: crate::catalog::SeqParams::ascending(ty.clone()), comment: None })
    } else {
        None
    };
    let default = cd.default.as_ref().map(canonical_default);
    let large = crate::catalog::LargeValues {
        storage: cd.storage.as_ref().map(|s| crate::catalog::storage_of(&ty, s)).transpose()?,
        compression: cd.compression.as_ref().map(|c| crate::catalog::compression_of(&ty, c)).transpose()?.flatten(),
    };
    let collation = crate::collate::of_column(&ty, cd.collate.as_ref())?;
    Ok(Column { collation, large, tuning: cd.tuning.clone(), name: cd.name.clone(), ty, not_null: cd.not_null, default, generated: cd.generated, serial: cd.serial, identity, seq, not_null_name: cd.not_null_name.clone(), inh: crate::catalog::ColInherit { column: cd.inherited, not_null: cd.not_null_inherited, no_inherit: cd.not_null_no_inherit, not_valid: cd.not_null_not_valid, identity: false } })
}

/// A default as stored: nextval() names its sequence without a schema,
/// as regclass output would
fn canonical_default(e: &Expr) -> Expr {
    let mut e = e.clone();
    fn walk(e: &mut Expr) {
        if let Some(n) = crate::sequence::nextval_target(e) {
            *e = crate::sequence::nextval_expr(&n);
            return;
        }
        e.for_each_child_mut(&mut walk);
    }
    walk(&mut e);
    e
}

/// ALTER TABLE ... ADD CHECK / FOREIGN KEY (and those of ADD COLUMN)
fn add_table_constraint(
    cat: &Catalog,
    info: &SessionInfo,
    t: &mut Table,
    tc: &TableConstraint,
    taken: &dyn Fn(&str) -> bool,
    verify_checks: &mut Vec<String>,
    verify_fkeys: &mut Vec<String>,
) -> PgResult<()> {
    if tc.check.is_some() {
        add_check(t, tc, taken)?;
        let c = t.checks.last().unwrap().clone();
        crate::ri::validate_check(cat, info, t, &c.expr)?;
        if !c.not_valid && c.enforced {
            verify_checks.push(c.name);
        }
    } else {
        add_fkey(t, tc, taken)?;
        let k = t.fkeys.len() - 1;
        let cols = resolve_fkey(cat, t, k)?;
        t.fkeys[k].ref_columns = cols;
        if !t.fkeys[k].not_valid && t.fkeys[k].enforced {
            verify_fkeys.push(t.fkeys[k].name.clone());
        }
    }
    Ok(())
}

/// A column rename inside a stored CHECK expression
pub(crate) fn rename_column_refs(e: &mut Expr, from: &str, to: &str) {
    fn walk(e: &mut Expr, from: &str, to: &str) {
        if let Expr::ColumnRef(parts, _) = e {
            if let Some(last) = parts.last_mut()
                && last == from {
                    *last = to.to_string();
                }
            return;
        }
        e.for_each_child_mut(&mut |c| walk(c, from, to));
    }
    walk(e, from, to);
}

/// The policies and rules of other tables that read relations which are
/// dropped
pub(crate) fn drop_policies(storage: &Storage, txn: &Txn, cat: &Catalog, kind: &str, rels: &[String], cascade: bool, notices: &mut Vec<(&'static str, String)>) -> PgResult<()> {
    let policies = crate::policy::reading(cat, rels);
    let mut rules: Vec<(&crate::rules::Rule, &String)> = Vec::new();
    // (those of views that go too are not told)
    let views: Vec<String> = if cascade { rels.iter().flat_map(|r| crate::views::dependent_views_deep(cat, r)).collect() } else { vec![] };
    for r in rels {
        for (on, rule) in crate::rules::reading(cat, r) {
            if !rels.iter().chain(&views).any(|x| x == on) && !rules.iter().any(|x| x.0.oid == rule.oid) {
                rules.push((rule, r));
            }
        }
    }
    let mut found: Vec<(u32, String, &str)> = policies.iter().map(|(p, r)| (p.oid, p.describe(cat), *r)).collect();
    found.extend(rules.iter().map(|(p, r)| (p.oid, p.describe(cat), r.as_str())));
    found.sort_by_key(|f| f.0);
    if found.is_empty() {
        return Ok(());
    }
    if !cascade {
        let msg = match rels {
            [one] => format!("cannot drop {kind} {} because other objects depend on it", names::shown(one)),
            _ => "cannot drop desired object(s) because other objects depend on them".to_string(),
        };
        let lines = found.iter().map(|(_, p, r)| format!("{p} depends on {kind} {}", names::shown(r))).collect();
        return Err(PgError::new("2BP01", msg).with_detail(first_hundred(lines)).with_hint("Use DROP ... CASCADE to drop the dependent objects too."));
    }
    notices.push(("NOTICE", cascade_notice(&found.into_iter().map(|f| f.1).collect::<Vec<_>>())));
    rules.iter().try_for_each(|r| r.0.remove(storage, txn))?;
    crate::policy::drop_all(storage, txn, &policies.iter().map(|x| x.0).collect::<Vec<_>>())
}

/// reportDependentObjects()'s NOTICE: one object, or a count and a DETAIL
/// line for each ("message\u{1}detail")
pub(crate) fn cascade_notice(objs: &[String]) -> String {
    if objs.len() == 1 {
        format!("drop cascades to {}", objs[0])
    } else {
        let lines: Vec<String> = objs.iter().map(|o| format!("drop cascades to {o}")).collect();
        format!("drop cascades to {} other objects\u{1}{}", objs.len(), first_hundred(lines))
    }
}

/// MAX_REPORTED_DEPS: the client gets no more lines than that
pub(crate) fn first_hundred(mut lines: Vec<String>) -> String {
    let more = lines.len().saturating_sub(100);
    lines.truncate(100);
    if more > 0 {
        lines.push(format!("and {more} other object{} (see server log for list)", if more == 1 { "" } else { "s" }));
    }
    lines.join("\n")
}

/// Drop foreign keys (table, constraint name) of other tables and store
/// their new definitions
fn drop_fkeys(storage: &Storage, txn: &Txn, cat: &Catalog, which: &[(String, String)]) -> PgResult<()> {
    let tables: BTreeSet<&String> = which.iter().map(|(t, _)| t).collect();
    for tn in tables {
        let mut t = cat.tables[tn].clone();
        t.fkeys.retain(|f| !which.iter().any(|(x, n)| x == tn && *n == f.name));
        storage.mark_ddl(txn, t.oid)?;
        write_table_def(storage, txn, &t)?;
    }
    Ok(())
}

/// Replace a table's stored definition (its indexes keep theirs)
pub(crate) fn write_table_def(storage: &Storage, txn: &Txn, t: &Table) -> PgResult<()> {
    storage.write(txn, CATALOG_TREE, vec![Datum::Text(t.name.clone())], WriteMode::Delete, None)?;
    catalog_insert(storage, txn, &t.name, t.oid, &table_sql(t), "table")
}

/// makeObjectName(): name1_name2_label, shortened to NAMEDATALEN - 1
/// bytes by trimming the longer of name1 and name2
pub(crate) fn make_object_name(name1: &str, name2: Option<&str>, label: &str) -> String {
    let overhead = label.len() + 1 + if name2.is_some() { 1 } else { 0 };
    let avail = 63usize.saturating_sub(overhead);
    let mut n1 = name1.len();
    let mut n2 = name2.map_or(0, |s| s.len());
    while n1 + n2 > avail {
        if n1 > n2 {
            n1 -= 1;
        } else {
            n2 -= 1;
        }
    }
    let cut = |s: &str, n: usize| {
        let mut n = n;
        while !s.is_char_boundary(n) {
            n -= 1;
        }
        s[..n].to_string()
    };
    let mut out = cut(name1, n1);
    if let Some(s) = name2 {
        out.push('_');
        out.push_str(&cut(s, n2));
    }
    out.push('_');
    out.push_str(label);
    out
}

/// ChooseConstraintName(): name1_name2_label, then label1, label2, ...
/// until no constraint in the schema has the name
pub(crate) fn choose_constraint_name(name1: &str, name2: Option<&str>, label: &str, taken: &dyn Fn(&str) -> bool, more: &[String]) -> String {
    let mut pass = 0;
    let mut name = make_object_name(name1, name2, label);
    while taken(&name) || more.contains(&name) {
        pass += 1;
        name = make_object_name(name1, name2, &format!("{label}{pass}"));
    }
    name
}

/// Every constraint name of the schema (ConstraintNameExists())
pub(crate) fn schema_constraint_names(cat: &Catalog, schema: &str) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    for t in cat.tables.values().filter(|t| names::schema_of(&t.name) == schema) {
        out.extend(own_constraint_names(t));
    }
    out
}

fn own_constraint_names(t: &Table) -> Vec<String> {
    constraint_names_without(t, None)
}

/// ... but that of the NOT NULL constraint of a column
fn constraint_names_without(t: &Table, column: Option<usize>) -> Vec<String> {
    let mut out: Vec<String> = t.unique.iter().map(|u| u.name.clone()).collect();
    out.extend(t.columns.iter().enumerate().filter(|(i, c)| c.not_null && Some(*i) != column).map(|(_, c)| crate::syscat::not_null_name(t, c)));
    out.extend(t.checks.iter().map(|c| c.name.clone()));
    out.extend(t.fkeys.iter().map(|f| f.name.clone()));
    out
}

/// AddRelationNewConstraints() for a CHECK constraint: its name
fn add_check(t: &mut Table, tc: &TableConstraint, taken: &dyn Fn(&str) -> bool) -> PgResult<()> {
    let e = tc.check.clone().unwrap();
    let name = match &tc.name {
        Some(n) => {
            // (within one statement)
            if t.oid == 0 && t.checks.iter().any(|c| &c.name == n) {
                return pg_err!("42710", "check constraint \"{n}\" already exists");
            }
            // (NOT NULL constraints of a new table get their names later)
            let later = |t: &Table| t.oid == 0 && t.columns.iter().any(|c| c.not_null && c.not_null_name.is_none() && &crate::syscat::not_null_name(t, c) == n);
            if own_constraint_names(t).contains(n) && !later(t) {
                return pg_err!("42710", "constraint \"{n}\" for relation \"{}\" already exists", t.name);
            }
            n.clone()
        }
        None => {
            // "tab_col_check" when the expression uses one column
            let cols = crate::ri::check_columns(t, &e);
            let col = if cols.len() == 1 { Some(cols[0].as_str()) } else { None };
            let mine: Vec<String> = own_constraint_names(t);
            choose_constraint_name(names::bare(&t.name), col, "check", taken, &mine)
        }
    };
    t.checks.push(crate::catalog::CheckConstraint { name, expr: e, no_inherit: tc.no_inherit, not_valid: tc.not_valid, enforced: tc.enforced, inherited: tc.inherited });
    Ok(())
}

/// ATAddForeignKeyConstraint()'s naming; the referenced side is resolved
/// by resolve_fkey()
fn add_fkey(t: &mut Table, tc: &TableConstraint, taken: &dyn Fn(&str) -> bool) -> PgResult<()> {
    let d = tc.fk.clone().unwrap();
    let mut cols = Vec::new();
    for n in &tc.columns {
        match t.column_index(n) {
            Some(i) => cols.push(i),
            None => return pg_err!(code::UNDEFINED_COLUMN, "column \"{n}\" referenced in foreign key constraint does not exist"),
        }
    }
    let name = match &tc.name {
        Some(n) => {
            if own_constraint_names(t).contains(n) {
                return pg_err!("42710", "constraint \"{n}\" for relation \"{}\" already exists", t.name);
            }
            n.clone()
        }
        None => {
            let addition = tc.columns.join("_");
            let mine: Vec<String> = own_constraint_names(t);
            choose_constraint_name(names::bare(&t.name), Some(&addition), "fkey", taken, &mine)
        }
    };
    let del_set_cols = match &d.del_set_cols {
        None => None,
        Some(names) => {
            let mut v = Vec::new();
            for n in names {
                let Some(i) = t.column_index(n) else {
                    return pg_err!(code::UNDEFINED_COLUMN, "column \"{n}\" referenced in foreign key constraint does not exist");
                };
                if !cols.contains(&i) {
                    return pg_err!(code::INVALID_COLUMN_REFERENCE, "column \"{n}\" referenced in ON DELETE SET action must be part of foreign key");
                }
                if !v.contains(&i) {
                    v.push(i);
                }
            }
            Some(v)
        }
    };
    t.fkeys.push(crate::catalog::ForeignKey {
        name,
        columns: cols,
        ref_table: d.ref_table.clone(),
        ref_columns: d.ref_columns.clone(),
        period: tc.period,
        ref_period: d.period,
        match_full: d.match_full,
        on_delete: d.on_delete,
        on_update: d.on_update,
        del_set_cols,
        deferrable: tc.deferrable,
        deferred: tc.initially_deferred,
        not_valid: tc.not_valid,
        enforced: tc.enforced,
        from: 0,
        own: true,
    });
    Ok(())
}

/// ATAddForeignKeyConstraint(): the referenced table and columns (its
/// primary key when none are named), which must match a unique
/// constraint, and comparable column types. `fk` is in `t`; the
/// referenced table is `t` itself for a self-reference.
pub(crate) fn resolve_fkey(cat: &Catalog, t: &Table, k: usize) -> PgResult<Vec<String>> {
    let fk = &t.fkeys[k];
    crate::generated::check_fkey(t, fk)?;
    let p: &Table = if fk.ref_table == t.name {
        t
    } else {
        match cat.tables.get(&fk.ref_table) {
            Some(p) if p.matview.is_none() => p,
            None if !cat.relation_exists(&fk.ref_table) => return pg_err!(code::UNDEFINED_TABLE, "relation \"{}\" does not exist", names::dotted(&fk.ref_table)),
            _ => return pg_err!(code::WRONG_OBJECT_TYPE, "referenced relation \"{}\" is not a table", names::bare(&fk.ref_table)),
        }
    };
    match (names::in_temp(&t.name), names::in_temp(&p.name)) {
        (false, true) => return pg_err!(code::INVALID_TABLE_DEFINITION, "constraints on permanent tables may reference only permanent tables"),
        (true, false) => return pg_err!(code::INVALID_TABLE_DEFINITION, "constraints on temporary tables may reference only temporary tables"),
        (false, false) if !t.unlogged && p.unlogged => return pg_err!(code::INVALID_TABLE_DEFINITION, "constraints on permanent tables may reference only permanent tables"),
        _ => {}
    }
    let period = |m: &str| Err(PgError::new(code::INVALID_FOREIGN_KEY, m));
    let without = || period("foreign key uses PERIOD on the referenced table but not the referencing table");
    let with_period = fk.period || fk.ref_period;
    if with_period && !fk.period {
        return without();
    }
    let pcols: Vec<usize> = if fk.ref_columns.is_empty() {
        match p.unique.iter().find(|u| u.primary) {
            Some(pk) if pk.deferrable => return pg_err!("55000", "cannot use a deferrable primary key for referenced table \"{}\"", names::bare(&p.name)),
            Some(pk) if pk.period() && !fk.period => return without(),
            Some(pk) => pk.columns.clone(),
            None => return pg_err!(code::INVALID_FOREIGN_KEY, "there is no primary key for referenced table \"{}\"", p.name),
        }
    } else {
        let mut v = Vec::new();
        for n in &fk.ref_columns {
            match p.column_index(n) {
                Some(i) => v.push(i),
                None => return pg_err!(code::UNDEFINED_COLUMN, "column \"{n}\" referenced in foreign key constraint does not exist"),
            }
        }
        if with_period && !fk.ref_period {
            return period("foreign key uses PERIOD on the referencing table but not the referenced table");
        }
        // transformFkeyCheckAttrs()
        let set: BTreeSet<usize> = v.iter().copied().collect();
        if set.len() != v.len() {
            return pg_err!(code::INVALID_FOREIGN_KEY, "foreign key referenced-columns list must not contain duplicates");
        }
        let fits = |u: &&UniqueConstraint| {
            let plain = !u.exclude || t.constraint_index(u).is_some_and(|i| i.columns == u.columns && i.more.as_ref().is_none_or(|m| m.pred.is_none()));
            let known = if with_period { (u.exclude || u.period()) && u.columns.last() == v.last() } else { !u.exclude };
            plain && known && u.columns.len() == v.len() && u.columns.iter().copied().collect::<BTreeSet<_>>() == set
        };
        let found: Vec<&UniqueConstraint> = p.unique.iter().filter(fits).collect();
        if !found.is_empty() && found.iter().all(|u| u.deferrable) {
            return pg_err!("55000", "cannot use a deferrable unique constraint for referenced table \"{}\"", names::bare(&p.name));
        }
        let found = found.into_iter().find(|u| !u.deferrable);
        if found.is_some_and(|u| u.period()) && !with_period {
            return period("foreign key must use PERIOD when referencing a primary key using WITHOUT OVERLAPS");
        }
        if found.is_none() {
            return pg_err!(code::INVALID_FOREIGN_KEY, "there is no unique constraint matching given keys for referenced table \"{}\"", p.name);
        }
        v
    };
    if pcols.len() != fk.columns.len() {
        return pg_err!(code::INVALID_FOREIGN_KEY, "number of referencing and referenced columns for foreign key disagree");
    }
    if fk.period {
        for (action, on) in [(fk.on_update, "ON UPDATE"), (fk.on_delete, "ON DELETE")] {
            if action != crate::ast::FkAction::NoAction {
                return pg_err!(code::FEATURE_NOT_SUPPORTED, "unsupported {on} action for foreign key constraint using PERIOD");
            }
        }
    }
    for (j, (&fc, &pc)) in fk.columns.iter().zip(&pcols).enumerate() {
        let (ft, pt) = (&t.columns[fc].ty, &p.columns[pc].ty);
        let family = |d: &DataType| -> u8 {
            if d.is_integer() {
                1
            } else if d.is_float() {
                2
            } else if matches!(d, DataType::Text | DataType::Varchar(_)) {
                3
            } else if matches!(d, DataType::Date | DataType::Timestamp(_) | DataType::TimestampTz(_)) {
                4
            } else {
                0
            }
        };
        if crate::pgcat::user_cast(ft.oid(), pt.oid()).is_some_and(|c| c.context == 'i' && c.method != 'b') {
            return pg_err!(code::FEATURE_NOT_SUPPORTED, "foreign keys whose columns need a cast of CREATE CAST are not implemented yet");
        }
        let ok = ft.oid() == pt.oid() || (family(ft) != 0 && family(ft) == family(pt)) || crate::types::can_coerce(ft, pt, false);
        if !ok {
            let fname = &t.columns[fc].name;
            let pname = &p.columns[pc].name;
            let _ = j;
            return Err(PgError::new(code::DATATYPE_MISMATCH, format!("foreign key constraint \"{}\" cannot be implemented", fk.name)).with_detail(format!(
                "Key columns \"{fname}\" of the referencing table and \"{pname}\" of the referenced table are of incompatible types: {} and {}.",
                crate::pgcat::format_type_be(ft.oid()),
                crate::pgcat::format_type_be(pt.oid())
            )));
        }
    }
    Ok(pcols.iter().map(|&i| p.columns[i].name.clone()).collect())
}

// ----------------------------------------------------------------------
// INSERT / UPDATE / DELETE (nodeModifyTable.c)
// ----------------------------------------------------------------------

/// VACUUM and ANALYZE. Old row versions live in the undo log, which cleans
/// up after itself: VACUUM only counts the rows, and VACUUM FULL fills the
/// pages and cuts off the free end of the files. The names are checked as
/// PostgreSQL does.
#[allow(clippy::too_many_arguments)]
fn vacuum_stmt(storage: &Storage, txn: &Txn, cat: &Catalog, info: &SessionInfo, vacuum: bool, full: bool, analyze: bool, skip_locked: bool, rels: &[(String, Vec<String>, crate::ast::Loc)], only: &[String]) -> PgResult<ExecResult> {
    // (with: was it named?)
    let mut todo: Vec<(&Table, &[String], bool)> = Vec::new();
    let allowed = |oid: u32| cat.sec.owns(info.me.role, crate::acl::CLASS_DATABASE, crate::syscat::DATABASE_OID) || cat.sec.allows(crate::acl::Kind::Table, crate::acl::CLASS_REL, oid, info.me.role, crate::acl::MAINTAIN);
    if rels.is_empty() {
        // get_all_vacuum_rels()
        todo.extend(cat.tables.values().filter(|t| allowed(t.oid) && !names::elsewhere(&t.name)).map(|t| (t, &[][..], false)));
    }
    let mut r = ExecResult::command(if vacuum { "VACUUM" } else { "ANALYZE" });
    for (name, cols, _) in rels {
        // vacuum_is_permitted_for_relation()
        if let Some((_, oid)) = crate::acl::relation(cat, name)
            && !cat.sec.owns(info.me.role, crate::acl::CLASS_DATABASE, crate::syscat::DATABASE_OID)
            && !cat.sec.allows(crate::acl::Kind::Table, crate::acl::CLASS_REL, oid, info.me.role, crate::acl::MAINTAIN)
        {
            r.notices.push(("WARNING", format!("permission denied to {} \"{}\", skipping it", if vacuum { "vacuum" } else { "analyze" }, names::bare(name))));
            continue;
        }
        if let Some(t) = cat.tables.get(name) {
            for (i, c) in cols.iter().enumerate() {
                if t.column_index(c).is_none() {
                    return Err(no_column(c, name));
                }
                if cols[..i].contains(c) {
                    return pg_err!(code::DUPLICATE_COLUMN, "column \"{c}\" of relation \"{name}\" appears more than once");
                }
            }
            todo.push((t, cols, true));
            // expand_vacuum_rel(): the tables below it, too
            if (t.partitioned() || analyze) && !only.contains(name) {
                todo.extend(cat.inheritors(t).into_iter().skip(1).map(|c| (c, cols.as_slice(), false)));
            }
        } else if cat.relation_exists(name) {
            let what = if vacuum { "vacuum" } else { "analyze" };
            r.notices.push(("WARNING", format!("skipping \"{name}\" --- cannot {what} non-tables or special system tables")));
        } else if crate::syscat::lookup(name).is_none() {
            return Err(cat.missing(name));
        }
    }
    let stats = info.seq.as_ref().map(|s| &s.db.stats);
    for (t, cols, named) in todo {
        // vacuum_open_relation()
        if skip_locked && storage.lock_table_now(txn, t.oid, LockMode::ShareUpdateExclusive, true)?.is_none() {
            if named {
                r.notices.push(("WARNING", format!("skipping {} of \"{}\" --- lock not available", if vacuum { "vacuum" } else { "analyze" }, names::bare(&t.name))));
            }
            continue;
        }
        if t.foreign.is_some() {
            // analyze_rel(): GetFdwRoutineForRelation()
            if vacuum {
                if named {
                    r.notices.push(("WARNING", format!("skipping \"{}\" --- cannot vacuum non-tables or special system tables", names::bare(&t.name))));
                }
            } else if named || !rels.is_empty() {
                crate::foreign::check_reachable(cat, t)?;
            }
            continue;
        }
        let start = std::time::Instant::now();
        if vacuum {
            let rows = storage.scan(txn, t.oid)?;
            crate::statistics::counted(storage, txn, t, &rows, true)?;
            summarize_new(storage, txn, (cat, info), t)?;
            if full {
                let trees: Vec<u32> = std::iter::once(t.oid).chain(t.indexes.iter().map(|i| i.oid)).flat_map(|t| [t, t | crate::storage::toast::TOAST]).collect();
                storage.compact(&trees)?;
            }
            if let Some(s) = stats {
                s.ran(t.oid, crate::stats::Run::Vacuum, start.elapsed(), Some(rows.len() as i64), true);
            }
        }
        let start = std::time::Instant::now();
        if analyze {
            let rows = crate::statistics::analyze(storage, txn, cat, info, t, cols, crate::autovacuum::Pace::by_hand(info))?;
            if let Some(s) = stats {
                s.ran(t.oid, crate::stats::Run::Analyze, start.elapsed(), rows, cols.is_empty());
            }
        }
    }
    Ok(r)
}

/// EXPLAIN: the statement is analyzed and planned as it would be to run
#[allow(clippy::too_many_arguments)]
/// ExplainQuery(): one plan for each of the statements that rules make
#[allow(clippy::too_many_arguments)]
pub(crate) fn explain_stmt(db: &Database, txn: &Txn, cat: &Catalog, info: &SessionInfo, options: &[ExplainOption], stmt: &Statement, params: &[Datum], param_types: &[Option<DataType>], ps: &Settings, ri: &mut crate::ri::RiState) -> PgResult<ExecResult> {
    let with = crate::rules::rewrite_with(cat, info, stmt, param_types)?;
    let stmt = with.as_ref().unwrap_or(stmt);
    let Some(products) = crate::rules::rewrite(cat, info, stmt, param_types)? else {
        return explain_one(db, txn, cat, info, options, stmt, params, param_types, ps, ri);
    };
    let format = crate::explain::options(options)?.format;
    let mut out: Option<ExecResult> = None;
    for p in products {
        let mut r = match p.stmt {
            // ExplainOneUtility()
            Statement::Notify { .. } => {
                let s = match format {
                    crate::explain::Format::Text => "NOTIFY",
                    crate::explain::Format::Json => "[\n  \"Notify\"\n]",
                    crate::explain::Format::Xml => "<explain xmlns=\"http://www.postgresql.org/2009/explain\">\n  <Notify />\n</explain>",
                    crate::explain::Format::Yaml => "- \"Notify\"",
                };
                explain_result(vec![s.into()], format)
            }
            _ => explain_one(db, txn, cat, info, options, &p.stmt, params, param_types, ps, ri)?,
        };
        match &mut out {
            None => out = Some(r),
            // (they are one list, or one element)
            Some(o) if format != crate::explain::Format::Text => {
                if let ([Datum::Text(a)], Some([Datum::Text(b)])) = (o.rows[0].as_mut_slice(), r.rows.first().map(Vec::as_slice)) {
                    let (open, close, between) = match format {
                        crate::explain::Format::Json => ("[\n", "\n]", ",\n"),
                        crate::explain::Format::Xml => (b.split_inclusive('\n').next().unwrap_or(""), "\n</explain>", "\n"),
                        _ => ("", "", "\n"),
                    };
                    let head = a.strip_suffix(close).unwrap_or(a).to_string();
                    *a = head + between + b.strip_prefix(open).unwrap_or(b);
                }
            }
            Some(o) => {
                o.rows.push(vec![Datum::Text(String::new())]);
                o.rows.append(&mut r.rows);
            }
        }
        db.storage.next_statement(txn);
    }
    Ok(out.unwrap_or_else(|| explain_result(vec!["Query rewrites to nothing".into()], format)))
}

#[allow(clippy::too_many_arguments)]
fn explain_one(db: &Database, txn: &Txn, cat: &Catalog, info: &SessionInfo, options: &[ExplainOption], stmt: &Statement, params: &[Datum], param_types: &[Option<DataType>], ps: &Settings, ri: &mut crate::ri::RiState) -> PgResult<ExecResult> {
    let storage = &db.storage;
    use crate::explain::{Instrumentation, Registry};
    // (the estimates are shown: tables are measured as they are now)
    let ps = &Settings { exact: true, ..ps.clone() };
    let o = crate::explain::options(options)?;
    let start = std::time::Instant::now();
    let mut b = Binder::new(cat, info, param_types);
    b.explain = Some(Registry::default());
    // the query of the statement, without the data-modifying WITH queries,
    // which are planned on their own
    let made = match stmt {
        Statement::CreateTableAs { query, name, if_not_exists, .. } => Some((&**query, name, *if_not_exists)),
        Statement::CreateMatView(c) => Some((&c.query, &c.name, c.if_not_exists)),
        _ => None,
    };
    let mut main = match stmt {
        Statement::DeclareCursor { query, .. } => Statement::Select(query.clone()),
        _ if let Some((query, name, if_not_exists)) = made => {
            if cat.relation_exists(name) {
                if !if_not_exists {
                    return pg_err!(code::DUPLICATE_TABLE, "relation \"{name}\" already exists");
                }
                return Ok(explain_result(vec![], o.format).with_notice(format!("relation \"{name}\" already exists, skipping")));
            }
            Statement::Select(Box::new(query.clone()))
        }
        s => s.clone(),
    };
    check_rights(cat, info, &main, param_types)?;
    let with = main.with().filter(|w| !matches!(main, Statement::Select(_)) || w.modifying().is_some()).cloned();
    let mut ctes = Vec::new();
    let estimates = crate::observe::estimates();
    if let Some(w) = with {
        b.modifying_with = true;
        b.push_with(&w)?;
        if matches!(stmt, Statement::DeclareCursor { .. }) {
            return pg_err!(code::FEATURE_NOT_SUPPORTED, "DECLARE CURSOR must not contain data-modifying statements in WITH");
        }
        for (k, c) in w.ctes.iter().enumerate().filter(|(_, c)| c.dml.is_some()) {
            let (q, m) = b.within_cte(k, &[], |b, s| {
                if let Some(w) = s.with() {
                    b.push_with(w)?;
                }
                let src = TxnRows { storage, txn, catalog: cat };
                let ctx = ExecCtx::new(cat, &src, params, info);
                plan_statement(b, cat, info, s, ps, &|e| eval(e, &vec![], &ctx, None))
            })?;
            estimates.add(&c.name, crate::explain::estimate(cat, ps, &q.plan, 0).0.rows);
            ctes.push((c.name.clone(), q, m.expect("INSERT, UPDATE or DELETE")));
        }
        if let Some(w) = main.with_mut() {
            *w = None;
        }
    }
    let (mut q, modify) = {
        let src = TxnRows { storage, txn, catalog: cat };
        let ctx = ExecCtx::new(cat, &src, params, info);
        plan_statement(&mut b, cat, info, &main, ps, &|e| eval(e, &vec![], &ctx, None))?
    };
    {
        let src = TxnRows { storage, txn, catalog: cat };
        let ctx = ExecCtx::new(cat, &src, params, info);
        optimizer::prune_at_start(&mut q.plan, ps.generic, &|e| eval(e, &vec![], &ctx, None).ok());
    }
    if let Some(t) = crate::dest::tables(&q).iter().filter_map(|n| cat.scanned(n)).find(|t| t.foreign.is_some()) {
        crate::foreign::check_reachable(cat, t)?;
    }
    let planning = start.elapsed();
    let reg = b.explain.take().expect("set above");
    let instr = Instrumentation::new(o.timing);
    let mut run = None;
    let (mut seen, mut triggers, mut notices) = (vec![], vec![], vec![]);
    if o.analyze && (modify.is_some() || !ctes.is_empty() || made.is_some()) {
        // (the statement runs as ever, and makes its own plans: see
        // observe.rs)
        let start = std::time::Instant::now();
        let (r, s, t) = crate::observe::watch(o.timing, || match made {
            Some(_) => command(db, txn, cat, info, stmt, params, param_types, ri).expect("a command that defines something"),
            None => Part { storage, cat, info, params, param_types, ps, checked: true, client: None, rewritten: true, keep: None }.run_statement(txn, stmt, ri),
        });
        notices = r?.notices;
        (seen, triggers) = (s, t);
        for s in &seen {
            let query = match &s.name {
                None => Some(&q),
                Some(n) => ctes.iter().find(|c| c.0 == *n).map(|c| &c.1),
            };
            query.into_iter().for_each(|q| crate::observe::fill(&instr, &q.plan, s));
        }
        run = Some((&instr, start.elapsed()));
    } else if o.analyze {
        let src = TxnRows { storage, txn, catalog: cat };
        let mut ctx = ExecCtx::new(cat, &src, params, info);
        ctx.instr = Some(&instr);
        let start = std::time::Instant::now();
        crate::exec::run_discard(&q, &ctx)?;
        run = Some((&instr, start.elapsed()));
    }
    let lines = crate::explain::explain(cat, &reg, o, &crate::explain::Statement { query: &q, modify, ctes: &ctes, params: if ps.generic { &[] } else { params }, param_types, planning, run, settings: ps, seen: &seen, triggers: &triggers });
    Ok(ExecResult { notices, ..explain_result(lines, o.format) })
}

/// The plan of a query, or the one that finds the rows of INSERT, UPDATE
/// or DELETE, for EXPLAIN; the binder has its WITH queries
fn plan_statement(b: &mut Binder, cat: &Catalog, info: &SessionInfo, stmt: &Statement, ps: &Settings, fold: &dyn Fn(&BExpr) -> PgResult<Datum>) -> PgResult<(crate::plan::Query, Option<crate::explain::Modify>)> {
    use crate::explain::Modify;
    use crate::plan::{Plan, Query};
    // UPDATE and DELETE: the scan that finds the rows (matching_rows)
    let target_scan = |b: &mut Binder, rel: &TargetRel, target: &mut Target, alias: Option<&str>, w: &Option<Expr>| -> PgResult<Query> {
        let t = target.table;
        let current: Option<Arc<str>> = crate::cursors::named(w).map(|c| c.into());
        let w = if current.is_some() { &None } else { w };
        let name = match rel {
            TargetRel::Table(_) => alias.unwrap_or(names::bare(&t.name)).to_string(),
            TargetRel::View(_) => target.alias.clone(),
        };
        let r = std::sync::Arc::new(crate::plan::Rel {
            alias: name.clone(),
            name: t.name.clone(),
            system: false,
            cte: false,
            cols: t.columns.iter().map(|c| (c.name.clone(), c.ty.clone())).collect(),
            barrier: false, pulled: 0, virt: None, keep: None, tlist: None, rule: false, parallel: 0, current: current.clone(),
        });
        let scan = Plan::SeqScan { table: t.name.clone(), rel: r.clone() };
        if let Some(a) = &mut target.family {
            for p in a.parts.iter_mut().filter(|_| current.is_some()) {
                if let Plan::SeqScan { rel, .. } = &mut p.plan {
                    *rel = Arc::new(crate::plan::Rel { current: current.clone(), ..(**rel).clone() });
                }
            }
            return family_plan(b, cat, rel, target, alias, name.clone(), &[], w, ps).map(|p| p.0);
        }
        let Some(qual) = target_qual(b, rel, target, alias, w)? else { return Ok(Query { plan: scan, columns: vec![] }) };
        let qual = optimizer::scan_qual(qual, cat, ps);
        let choice = optimizer::best_index(cat, t, &qual, ps).filter(|_| current.is_none());
        let input = match choice {
            Some(ch) => Plan::IndexScan { table: t.name.clone(), index: ch.index, ranges: ch.ranges, rel: r, order: ch.order, only: false, tree: ch.tree },
            None => scan,
        };
        Ok(Query { plan: Plan::Filter { input: Box::new(input), qual }, columns: vec![] })
    };
    let open = |name: &str, loc: crate::ast::Loc| TargetRel::open(cat, name).map_err(|e| crate::analyze::errpos(e, loc.get()));
    let shown = |rel: &TargetRel, target: &Target, alias: Option<&str>| match rel {
        TargetRel::Table(t) => alias.unwrap_or(names::bare(&t.name)).to_string(),
        TargetRel::View(_) => target.alias.clone(),
    };
    let plan_select = |b: &mut Binder, s: &SelectStmt| -> PgResult<Query> {
        let mut q = b.bind_select(s)?;
        optimizer::constant_functions(&mut q, fold)?;
        Ok(optimizer::optimize_select(q, cat, ps))
    };
    let mut modify = None;
    let mut planned_conflict = None;
    let mut conflict_columns = Vec::new();
    let q = match stmt {
        Statement::Select(s) => plan_select(b, s)?,
        Statement::Insert(i) => {
            let rel = open(&i.table, i.table_loc)?;
            let i = &*expand_values(b, i)?;
            let i = &*assemble_targets(&rel, i)?;
            let targets = insert_targets(&rel, i)?;
            let mut items = insert_items(&targets, &i.source, targets.len());
            let given = items.len();
            let update_set = conflict_items(&rel, i, &mut items)?;
            b.record_views(&rel)?;
            let mut target = crate::rewrite::resolve(cat, info, rel, Command::Insert, &mut items)?;
            if target.secured(cat, info)? {
                let mode = needed_mode(cat, info, &target, &b.params, stmt)?;
                target.secure(b, mode, Access::Insert(i.on_conflict.as_ref().map(|c| c.action)))?;
            }
            b.record_virtual(target.table)?;
            if let Some(c) = &i.on_conflict {
                rel.push_scope(b, i.alias.as_deref());
                let a = crate::conflict::analyze(b, &rel, c, !i.returning.is_empty())?;
                b.pop_scope();
                planned_conflict = Some(crate::conflict::plan(cat, &rel, &target, c, a, |ci| items[given + update_set.iter().position(|&x| x == ci).expect("listed above")].column)?);
            }
            // (those of a view are columns of its table by now)
            let into: Vec<usize> = if matches!(rel, TargetRel::View(_)) { items[..given].iter().map(|x| x.column).collect() } else { targets.clone() };
            let missing = target.table.columns.iter().enumerate().filter(|(k, _)| !into.contains(k)).map(|(_, c)| c.ty.clone()).collect();
            modify = Some(Modify { extra: missing, sets: vec![], into: into.iter().map(|k| target.table.columns[*k].ty.clone()).collect(), returning: !i.returning.is_empty(), operation: "Insert", table: target.table.name.clone(), alias: shown(&rel, &target, i.alias.as_deref()), family: false, computed: false, conflict: None });
            conflict_columns = crate::conflict::columns(target.table);
            match &i.source {
                InsertSource::Select(s) => optimizer::optimize_query(b.bind_insert_select(s)?, cat, ps),
                InsertSource::DefaultValues => Query { plan: Plan::Result, columns: vec![] },
                InsertSource::Values(rows) => {
                    b.push_empty_scope("VALUES");
                    let mut out = Vec::new();
                    for r in rows {
                        if r.len() > targets.len() {
                            return Err(too_many_expressions(&r[targets.len()]));
                        }
                        let mut vals = Vec::new();
                        for (e, &ci) in r.iter().zip(&targets) {
                            if matches!(e, Expr::Default) {
                                continue;
                            }
                            let (x, ty) = b.bind_scalar(e)?;
                            let x = b.coerce_assign(x, &ty, rel.column(ci).0, rel.column(ci).1).map_err(|er| crate::analyze::assign_errpos(er, e))?;
                            vals.push(optimizer::expr(x, cat, ps));
                        }
                        out.push(vals);
                    }
                    Query { plan: Plan::ValuesScan { rows: out }, columns: vec![] }
                }
            }
        }
        Statement::Update(u) => {
            let rel = open(&u.table, u.table_loc)?;
            b.record_views(&rel)?;
            let mut items = update_items(&rel, u)?;
            let extra: Vec<DataType> = items.iter().map(|i| rel.column(i.column).1.clone()).collect();
            // (only for the costs, so that an error in it is not shown here)
            let mut sets = Vec::new();
            if u.from.is_empty() && matches!(rel, TargetRel::Table(_)) {
                rel.push_scope(b, u.alias.as_deref());
                let bound = crate::conflict::bind_set(b, &rel, u).unwrap_or_default();
                b.pop_scope();
                sets = bound.into_iter().filter_map(|(_, s)| if let crate::conflict::SetTo::Expr(e) = s { Some(optimizer::expr(e, cat, ps)) } else { None }).collect();
            }
            let mut target = crate::rewrite::resolve(cat, info, rel, Command::Update, &mut items)?;
            if target.secured(cat, info)? {
                let mode = needed_mode(cat, info, &target, &b.params, stmt)?;
                target.secure(b, mode, Access::Update)?;
            }
            target.with_family(cat, info, u.only)?;
            b.record_virtual(target.table)?;
            modify = Some(Modify { into: extra.clone(), returning: !u.returning.is_empty(), extra, sets, operation: "Update", table: target.table.name.clone(), alias: shown(&rel, &target, u.alias.as_deref()), family: target.family.is_some(), computed: u.computes(), conflict: None });
            if u.from.is_empty() {
                target_scan(b, &rel, &mut target, u.alias.as_deref(), &u.where_clause)?
            } else {
                rel.push_scope(b, u.alias.as_deref());
                let (q, _) = join_plan(b, cat, &target, shown(&rel, &target, u.alias.as_deref()), &u.from, &u.where_clause, ps)?;
                q
            }
        }
        Statement::Delete(d) => {
            let rel = open(&d.table, d.table_loc)?;
            b.record_views(&rel)?;
            let mut target = crate::rewrite::resolve(cat, info, rel, Command::Delete, &mut vec![])?;
            if target.secured(cat, info)? {
                let mode = needed_mode(cat, info, &target, &b.params, stmt)?;
                target.secure(b, mode, Access::Delete)?;
            }
            target.with_family(cat, info, d.only)?;
            b.record_virtual(target.table)?;
            modify = Some(Modify { extra: vec![], sets: vec![], into: vec![], returning: !d.returning.is_empty(), operation: "Delete", table: target.table.name.clone(), alias: shown(&rel, &target, d.alias.as_deref()), family: target.family.is_some(), computed: false, conflict: None });
            if d.using.is_empty() {
                target_scan(b, &rel, &mut target, d.alias.as_deref(), &d.where_clause)?
            } else {
                rel.push_scope(b, d.alias.as_deref());
                let (q, _) = join_plan(b, cat, &target, shown(&rel, &target, d.alias.as_deref()), &d.using, &d.where_clause, ps)?;
                q
            }
        }
        Statement::Merge(m) => {
            b.record_views(&open(&m.table, m.table_loc)?)?;
            let a = crate::merge::analyze(b, cat, m)?;
            let p = crate::merge::plan(b, cat, info, m, a, ps)?;
            b.record_virtual(p.target.table)?;
            let rel = open(&m.table, m.table_loc)?;
            modify = Some(Modify { extra: vec![], sets: vec![], into: vec![], returning: !m.returning.is_empty(), operation: "Merge", table: p.target.table.name.clone(), alias: shown(&rel, &p.target, m.alias.as_deref()), family: p.target.family.is_some(), computed: false, conflict: None });
            p.query
        }
        _ => return pg_err!(code::FEATURE_NOT_SUPPORTED, "EXPLAIN of this statement is not implemented yet"),
    };
    if modify.as_ref().is_some_and(|m| cat.views.contains_key(&m.table)) {
        return pg_err!(code::FEATURE_NOT_SUPPORTED, "EXPLAIN of a statement that INSTEAD OF triggers run is not implemented yet");
    }
    if let (Some(m), Some(c)) = (&mut modify, &planned_conflict) {
        m.conflict = Some(crate::explain::Conflict {
            resolution: c.resolution(),
            arbiters: c.names(),
            columns: (c.action != crate::ast::ConflictAction::Nothing).then_some(conflict_columns),
            filter: c.qual.clone(),
        });
    }
    Ok((q, modify))
}

/// ExplainResultDesc()
fn explain_columns(f: crate::explain::Format) -> Vec<OutputColumn> {
    let ty = if f == crate::explain::Format::Json { DataType::Json } else { DataType::Text };
    vec![OutputColumn { name: "QUERY PLAN".into(), ty, table_oid: None, attnum: None, collation: Default::default() }]
}

fn explain_result(lines: Vec<String>, f: crate::explain::Format) -> ExecResult {
    ExecResult {
        columns: Some(explain_columns(f)),
        rows: lines.into_iter().map(|l| vec![Datum::Text(l)]).collect(),
        tag: "EXPLAIN".into(),
        notices: vec![],
        txn_event: None,
        copy: None,
                    stored: None,
                    streamed: false,
    }
}

fn copy_to_view(name: &str) -> PgError {
    PgError::new(code::WRONG_OBJECT_TYPE, format!("cannot copy to view \"{name}\""))
        .with_hint("To enable copying to a view, provide an INSTEAD OF INSERT trigger.")
}

/// The columns INSERT names: those of its list, or the first ones, as many
/// as its source has (`width`, if that is a query)
pub(crate) fn insert_items(targets: &[usize], source: &InsertSource, width: usize) -> Vec<InsertItem> {
    let width = match source {
        InsertSource::Values(rows) => rows.iter().map(Vec::len).max().unwrap_or(0),
        InsertSource::DefaultValues => 0,
        InsertSource::Select(_) => width,
    };
    let given = |k: usize| match source {
        InsertSource::Values(rows) if rows.iter().all(|r| matches!(r.get(k), None | Some(Expr::Default))) => {
            if rows.len() == 1 { Given::Name } else { Given::Defaults }
        }
        _ => Given::Value,
    };
    targets.iter().take(width).enumerate().map(|(k, &column)| InsertItem { given: given(k), source: Some(k), default: None, column }).collect()
}

pub(crate) fn too_many_expressions(first: &Expr) -> PgError {
    crate::analyze::errpos(PgError::new(code::SYNTAX_ERROR, "INSERT has more expressions than target columns"), first.location())
}

/// INSERT ... VALUES (row.*)
pub(crate) fn expand_values<'s>(b: &mut Binder, i: &'s InsertStmt) -> PgResult<std::borrow::Cow<'s, InsertStmt>> {
    use std::borrow::Cow;
    let InsertSource::Values(rows) = &i.source else { return Ok(Cow::Borrowed(i)) };
    // EXPR_KIND_VALUES_SINGLE: one row with sets in it is a SELECT
    if let [row] = &rows[..] && row.iter().any(crate::analyze::calls_set) {
        let mut row = row.clone();
        let mut new = i.clone();
        if !i.columns.is_empty() {
            for k in (0..row.len().min(i.columns.len())).rev().filter(|&k| row[k] == Expr::Default).collect::<Vec<_>>() {
                row.remove(k);
                new.columns.remove(k);
                new.column_locs.remove(k);
                new.indirection.remove(k);
            }
        }
        let targets = row.into_iter().map(|expr| crate::ast::SelectItem::Expr { expr, alias: None }).collect();
        new.source = InsertSource::Select(Box::new(SelectStmt { targets, ..Default::default() }));
        return Ok(Cow::Owned(new));
    }
    if !rows.iter().flatten().any(crate::analyze::is_star) {
        return Ok(Cow::Borrowed(i));
    }
    b.push_empty_scope("VALUES");
    let rows = rows.iter().map(|r| b.expand_stars(r)).collect::<PgResult<Vec<_>>>();
    b.pop_scope();
    if let Ok([first, rest @ ..]) = rows.as_deref()
        && let Some(other) = rest.iter().find(|r| r.len() != first.len())
    {
        let e = PgError::new(code::SYNTAX_ERROR, "VALUES lists must all be the same length");
        return Err(crate::analyze::errpos(e, other.first().and_then(Expr::location)));
    }
    Ok(Cow::Owned(InsertStmt { source: InsertSource::Values(rows?), ..i.clone() }))
}

/// An INSERT whose columns have fields or subscripts behind their names,
/// with one value for each column (rewriteTargetListIU())
pub(crate) fn assemble_targets<'s>(t: &TargetRel, i: &'s InsertStmt) -> PgResult<std::borrow::Cow<'s, InsertStmt>> {
    use std::borrow::Cow;
    if i.indirection.iter().all(Vec::is_empty) {
        return Ok(Cow::Borrowed(i));
    }
    let mut new = i.clone();
    (new.columns, new.column_locs, new.indirection) = (vec![], vec![], vec![]);
    // of each column: which values it takes
    let mut parts: Vec<Vec<usize>> = Vec::new();
    for (k, c) in i.columns.iter().enumerate() {
        match new.columns.iter().position(|x| x == c) {
            Some(at) if !i.indirection[k].is_empty() && !i.indirection[parts[at][0]].is_empty() => parts[at].push(k),
            _ => {
                new.columns.push(c.clone());
                new.column_locs.push(i.column_locs[k]);
                parts.push(vec![k]);
            }
        }
    }
    let assemble = |vals: Vec<Expr>| -> PgResult<Vec<Expr>> {
        let mut out = Vec::new();
        for (c, ks) in new.columns.iter().zip(&parts) {
            if i.indirection[ks[0]].is_empty() {
                out.extend(vals.get(ks[0]).cloned());
                continue;
            }
            let Some(ci) = t.column_index(c) else { continue };
            let ty = crate::parser::parse_type_name(&t.column(ci).1.stored())?;
            let mut list = Vec::new();
            for k in ks {
                let Some(v) = vals.get(*k) else { continue };
                if *v == Expr::Default {
                    return pg_err!(code::FEATURE_NOT_SUPPORTED, "cannot set {} to DEFAULT", if matches!(i.indirection[*k][0], Expr::Field { .. }) { "a subfield" } else { "an array element" });
                }
                list.push((i.indirection[*k].clone(), v.clone()));
            }
            out.push(Expr::Assembled { ty, column: c.clone(), parts: list });
        }
        Ok(out)
    };
    let count = |n: usize, first: Option<&Expr>| {
        if n > i.columns.len() {
            return Err(crate::analyze::errpos(PgError::new(code::SYNTAX_ERROR, "INSERT has more expressions than target columns"), first.and_then(Expr::location)));
        }
        if n < i.columns.len() {
            return Err(crate::analyze::errpos(PgError::new(code::SYNTAX_ERROR, "INSERT has more target columns than expressions"), i.column_locs[n].get()));
        }
        Ok(())
    };
    new.source = match &i.source {
        InsertSource::DefaultValues => InsertSource::DefaultValues,
        InsertSource::Values(rows) => {
            let mut out = Vec::new();
            for r in rows {
                count(r.len(), r.get(i.columns.len()))?;
                out.push(assemble(r.clone())?);
            }
            InsertSource::Values(out)
        }
        InsertSource::Select(q) => {
            let names: Vec<String> = (1..=i.columns.len()).map(|n| format!("column{n}")).collect();
            let vals = names.iter().map(|n| Expr::ColumnRef(vec![n.clone()], crate::ast::Loc::NONE)).collect();
            InsertSource::Select(Box::new(SelectStmt {
                targets: assemble(vals)?.into_iter().map(|expr| crate::ast::SelectItem::Expr { expr, alias: None }).collect(),
                from: vec![FromItem::Subquery { query: q.clone(), alias: "source".into(), col_aliases: names, lateral: false }],
                ..Default::default()
            }))
        }
    };
    Ok(Cow::Owned(new))
}

pub(crate) fn insert_targets(t: &TargetRel, stmt: &InsertStmt) -> PgResult<Vec<usize>> {
    let cols = &stmt.columns;
    if cols.is_empty() {
        return Ok((0..t.width()).collect());
    }
    let mut out: Vec<usize> = Vec::new();
    for (c, loc) in cols.iter().zip(&stmt.column_locs) {
        let i = t.column_index(c).ok_or_else(|| crate::analyze::errpos(no_column(c, t.name()), loc.get()))?;
        if out.contains(&i) {
            return Err(crate::analyze::errpos(PgError::new(code::DUPLICATE_COLUMN, format!("column \"{c}\" specified more than once")), loc.get()));
        }
        out.push(i);
    }
    Ok(out)
}

/// Evaluate a column's default; serial and identity columns draw from
/// their sequence.
pub(crate) fn eval_default(src: &dyn RowSource, cat: &Catalog, t: &Table, ci: usize, info: &SessionInfo) -> PgResult<Datum> {
    let col = &t.columns[ci];
    if col.serial || col.identity.is_some() {
        // (an identity column needs no privileges on its sequence)
        if col.identity.is_none()
            && let Some(s) = crate::catalog::Sequence::owned(t, ci)
        {
            crate::sequence::allowed(cat, info, &s, crate::acl::USAGE | crate::acl::UPDATE)?;
        }
        return crate::sequence::column_nextval(info, t, ci);
    }
    if col.generated.is_some() {
        // computed when the rest of the row is there
        return Ok(Datum::Null);
    }
    let of_type = if col.default.is_none() { crate::domains::type_default(&col.ty) } else { None };
    let null = Expr::Literal(crate::ast::Literal::Null, crate::ast::Loc::NONE);
    let d = match (&col.default, &of_type) {
        (Some(d), _) | (None, Some(d)) => d,
        // NULL has to pass the constraints of a domain
        _ if matches!(col.ty, DataType::Domain(_)) => &null,
        _ => return Ok(Datum::Null),
    };
    let mut b = Binder::plain(cat, info);
    b.push_empty_scope("DEFAULT expressions");
    // the default's locations refer to the CREATE TABLE text
    let nopos = |mut e: PgError| {
        e.position = None;
        e
    };
    let (e, ty) = b.bind_scalar(d).map_err(nopos)?;
    let e = b.coerce_assign(e, &ty, &col.name, &col.ty).map_err(nopos)?;
    b.check_calls()?;
    let ctx = ExecCtx::new(cat, src, &[], info);
    eval(&e, &vec![], &ctx, None)
}

pub(crate) fn check_not_null(t: &Table, row: &Row) -> PgResult<()> {
    for (c, d) in t.columns.iter().zip(row) {
        if c.not_null && d.is_null() && c.generated != Some(crate::generated::VIRTUAL) {
            return Err(null_value(t, t.column_index(&c.name).expect("its column"), row));
        }
    }
    Ok(())
}

pub(crate) fn null_value(t: &Table, i: usize, row: &Row) -> PgError {
    let c = &t.columns[i];
    let mut e = PgError::new(code::NOT_NULL_VIOLATION, format!("null value in column \"{}\" of relation \"{}\" violates not-null constraint", c.name, t.name)).with_row(t.oid, &crate::generated::shown(t, row));
    e.extra().names = [Some(names::schema_of(&t.name).into()), Some(names::bare(&t.name).into()), Some(c.name.clone()), None, None];
    e
}

pub(crate) fn format_row(row: &[Datum]) -> String {
    row.iter().map(|d| d.to_text().unwrap_or_else(|| "null".into())).collect::<Vec<_>>().join(", ")
}

/// ExecBuildSlotValueDescription(): the same with at most 64 bytes of each
/// value
pub(crate) fn format_failing(row: &[Datum]) -> String {
    let short = |d: &Datum| match d.to_text() {
        None => "null".into(),
        Some(s) if s.len() <= 64 => s,
        Some(s) => format!("{}...", &s[..s.floor_char_boundary(64)]),
    };
    row.iter().map(short).collect::<Vec<String>>().join(", ")
}

fn unique_violation(t: &Table, u: &UniqueConstraint, row: &Row) -> PgError {
    let cols: Vec<&str> = u.columns.iter().map(|&i| t.columns[i].name.as_str()).collect();
    let vals: Vec<Datum> = u.columns.iter().map(|&i| row[i].clone()).collect();
    PgError::new(code::UNIQUE_VIOLATION, format!("duplicate key value violates unique constraint \"{}\"", u.name))
        .with_constraint(&t.name, &u.name)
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
pub(crate) struct KeyVec(pub Vec<Datum>);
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
fn check_secondary_unique(storage: &Storage, txn: &Txn, t: &Table, removed: &BTreeSet<KeyVec>, new_rows: &[Row]) -> PgResult<()> {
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
                        storage.wait_error(txn, *holder);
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

/// The entries of the rows before and after an update
type Entries = (Option<Vec<Datum>>, Option<Vec<Datum>>);

/// The indexes whose entries of a row are not the same after an update
fn changed_indexes(storage: &Storage, txn: &Txn, by: By, t: &Table, a: &Row, b: &Row) -> PgResult<Vec<(usize, Entries)>> {
    let mut out = Vec::new();
    for (k, i) in t.indexes.iter().enumerate() {
        let same = |x: &Datum, y: &Datum| x.is_null() == y.is_null() && compare_datums(x, y) == Ordering::Equal;
        // (a value that is equal can still look different)
        let kept = i.include().iter().all(|&c| same(&a[c], &b[c]) && same_if_equal(&t.columns[c].ty));
        if i.more.is_none() && i.columns.iter().all(|&c| a[c].is_null() == b[c].is_null() && compare_datums(&a[c], &b[c]) == Ordering::Equal) {
            continue;
        }
        let e = (indexing::values(storage, txn, by, t, i, a)?, indexing::values(storage, txn, by, t, i, b)?);
        let same = match &e {
            (Some(x), Some(y)) => x.iter().zip(y).all(|(x, y)| x.is_null() == y.is_null() && compare_datums(x, y) == Ordering::Equal),
            (None, None) => true,
            _ => false,
        };
        if !same || !kept {
            out.push((k, e));
        }
    }
    Ok(out)
}

/// Entry key in a secondary tree: indexed values, then the primary key.
fn index_entry(i: &Index, mut values: Vec<Datum>, key: &[Datum]) -> Vec<Datum> {
    if i.method() == crate::opclasscmds::GIST {
        values = values.into_iter().map(crate::gist::compress).collect();
    }
    values.extend(key.iter().cloned());
    values
}

fn index_unique_violation(t: &Table, i: &Index, vals: &[Datum]) -> PgError {
    PgError::new(code::UNIQUE_VIOLATION, format!("duplicate key value violates unique constraint \"{}\"", i.name))
        .with_constraint(&t.name, &i.name)
        .with_detail(format!("Key ({})=({}) already exists.", indexing::key_names(t, i), format_row(vals)))
}

/// The entries of a row in a GIN index
fn gin_entries(by: By, t: &Table, i: &Index, vals: &[Datum], key: &[Datum]) -> PgResult<Vec<Vec<Datum>>> {
    let all = crate::gin::entries(&by.0.index_rules.get(by.0, t, i)?.classes(i), vals, key);
    all.iter().try_for_each(|e| entry_fits(i, e, &vec![]))?;
    Ok(all)
}

/// _bt_check_third_page(), with the limit that this storage has
fn entry_fits(i: &Index, key: &[Datum], included: &Row) -> PgResult<()> {
    let size = crate::storage::codec::encoded_len(key) + crate::storage::codec::encoded_len(included);
    if size + 16 > crate::storage::btree::MAX_TUPLE {
        let e = PgError::new("54000", format!("index row size {size} exceeds maximum {} for index \"{}\"", crate::storage::btree::MAX_TUPLE - 16, i.name));
        if i.method() == crate::opclasscmds::GIN {
            return Err(e);
        }
        return Err(e.with_hint("Values larger than half a page cannot be indexed.\nConsider a function index of an MD5 hash of the value, or use full text indexing."));
    }
    Ok(())
}

/// Add an entry to an index, enforcing uniqueness against the latest
/// entries: a live one is a violation; one written by a running transaction
/// means "wait for it".
fn add_entry(storage: &Storage, txn: &Txn, by: By, t: &Table, i: &Index, key: &[Datum], vals: Vec<Datum>, row: &Row) -> PgResult<()> {
    if i.method() == crate::brin::BRIN {
        return crate::brin::add(storage, txn, i, &by.0.index_rules.get(by.0, t, i)?.types, key, &vals);
    }
    if i.method() == crate::opclasscmds::GIN {
        return gin_entries(by, t, i, &vals, key)?.into_iter().try_for_each(|e| storage.write_entry(txn, i.oid, e, vec![]).map(|_| ()));
    }
    let (entry, included, range) = new_entry(t, i, key, &vals, row)?;
    if let Some(range) = range {
        return match storage.insert_unless(txn, i.oid, entry, included, &range, None)? {
            Ok(_) => Ok(()),
            Err((k, holder)) => Err(taken(storage, txn, t, i, &vals, &k, holder)),
        };
    }
    storage.write_entry(txn, i.oid, entry, included)?;
    Ok(())
}

/// The entry of a row in a btree, hash, GiST or SP-GiST index, its included
/// columns, and the range in which there must be no other one
fn new_entry(t: &Table, i: &Index, key: &[Datum], vals: &[Datum], row: &Row) -> PgResult<(Vec<Datum>, Row, Option<KeyRange>)> {
    let more = i.more.as_deref();
    crate::exclusion::not_empty(t, &i.columns, more, vals)?;
    // (a deferrable constraint is checked after the statement)
    let later = i.constraint && t.unique.iter().any(|u| u.deferrable && u.name == i.name);
    let range = match more {
        _ if later => None,
        Some(m) if m.excludes() => crate::exclusion::conflicts(m, vals),
        _ if i.unique && i.may_repeat(vals) => Some(KeyRange { lo: Some((vals.to_vec(), true)), hi: Some((vals.to_vec(), true)), ..Default::default() }),
        _ => None,
    };
    let (entry, included) = (index_entry(i, vals.to_vec(), key), indexing::included(i, row));
    entry_fits(i, &entry, &included)?;
    Ok((entry, included, range))
}

/// There is another entry in that range: an error, or to wait for who holds it
fn taken(storage: &Storage, txn: &Txn, t: &Table, i: &Index, vals: &[Datum], other: &[Datum], holder: Option<u64>) -> PgError {
    if let Some(h) = holder {
        storage.wait_error(txn, h);
        return PgError::new(WAIT_SQLSTATE, "unique key held by another transaction");
    }
    if i.more.as_deref().is_some_and(|m| m.excludes()) {
        return crate::exclusion::violation(t, &i.name, &indexing::key_names(t, i), vals, other, false);
    }
    index_unique_violation(t, i, vals)
}

/// Writes of rows and their index entries, in order, that go to the storage
/// several at a time
struct Pen<'a> {
    storage: &'a Storage,
    txn: &'a Txn,
    by: By<'a>,
    t: &'a Table,
    ops: Vec<WriteOp>,
    /// which of them can fail, and what is wrong then
    fails: Vec<(usize, Fails<'a>)>,
    /// was each row written?
    done: Vec<bool>,
    /// and the last one, whose entries may still come?
    live: bool,
}

enum Fails<'a> {
    Row(&'a Row),
    Entry(&'a Index, Vec<Datum>),
}

/// So many writes for one lock of the storage
const TOGETHER: usize = 64;

impl<'a> Pen<'a> {
    fn new(storage: &'a Storage, txn: &'a Txn, by: By<'a>, t: &'a Table) -> Pen<'a> {
        Pen { storage, txn, by, t, ops: Vec::new(), fails: Vec::new(), done: Vec::new(), live: true }
    }

    /// Nothing is written out of order: whatever fails while writes are
    /// prepared comes after the errors of those before it
    fn first<T>(&mut self, r: PgResult<T>) -> PgResult<T> {
        if r.is_err() {
            self.flush()?;
        }
        r
    }

    fn put(&mut self, op: WriteOp) -> PgResult<()> {
        self.ops.push(op);
        if self.ops.len() >= TOGETHER { self.flush() } else { Ok(()) }
    }

    fn flush(&mut self) -> PgResult<()> {
        if self.ops.is_empty() {
            return Ok(());
        }
        let rows: Vec<bool> = self.ops.iter().map(|o| !o.entry).collect();
        let fails = std::mem::take(&mut self.fails);
        let out = self.storage.write_all(self.txn, &mut self.live, self.ops.drain(..))?;
        for (i, o) in out.into_iter().enumerate() {
            let why = || fails.iter().find(|f| f.0 == i).map(|f| &f.1);
            match o {
                Outcome::Is(w) => {
                    if rows[i] {
                        self.done.push(w == Write::Done);
                    }
                    if w == Write::Duplicate
                        && let Some(Fails::Row(row)) = why()
                        && let Some(u) = self.t.unique.iter().find(|u| u.primary)
                    {
                        return Err(unique_violation(self.t, u, row));
                    }
                }
                Outcome::Other(k, holder) => {
                    let Some(Fails::Entry(i, vals)) = why() else { unreachable!("only they have a range") };
                    return Err(taken(self.storage, self.txn, self.t, i, vals, &k, holder));
                }
                Outcome::Skipped => {}
            }
        }
        Ok(())
    }

    /// insert_row()
    fn insert(&mut self, key: &[Datum], row: &'a Row) -> PgResult<()> {
        let u = self.t.unique.iter().find(|u| u.primary);
        if u.is_some_and(|u| u.more.is_some()) {
            self.flush()?;
            insert_row(self.storage, self.txn, self.t, key, row)?;
            self.done.push(true);
            self.live = true;
            return Ok(());
        }
        if u.is_some() {
            self.fails.push((self.ops.len(), Fails::Row(row)));
        }
        self.put(WriteOp { tree: self.t.oid, key: key.to_vec(), mode: WriteMode::Insert, row: Some(row.clone()), large: Some(self.t.rules()), unless: None, entry: false, stops: u.is_some() })
    }

    /// An UPDATE or a DELETE of a row
    fn change(&mut self, key: &[Datum], mode: WriteMode, row: Option<&Row>) -> PgResult<()> {
        let large = Some(row.and_then(|_| self.t.rules()));
        self.put(WriteOp { tree: self.t.oid, key: key.to_vec(), mode, row: row.cloned(), large, unless: None, entry: false, stops: false })
    }

    /// Of the last row: an entry without a check, or one that goes
    fn entry(&mut self, i: &Index, entry: Vec<Datum>, included: Option<Row>) -> PgResult<()> {
        let (mode, large) = if included.is_some() { (WriteMode::Insert, None) } else { (WriteMode::Delete, Some(None)) };
        self.put(WriteOp { tree: i.oid, key: entry, mode, row: included, large, unless: None, entry: true, stops: false })
    }

    /// add_entry()
    fn add_entry(&mut self, i: &'a Index, key: &[Datum], vals: Vec<Datum>, row: &Row) -> PgResult<()> {
        let (t, by) = (self.t, self.by);
        if i.method() == crate::brin::BRIN {
            // (looks at the table)
            self.flush()?;
            return add_entry(self.storage, self.txn, by, t, i, key, vals, row);
        }
        if i.method() == crate::opclasscmds::GIN {
            let all = gin_entries(by, t, i, &vals, key);
            return self.first(all)?.into_iter().try_for_each(|e| self.entry(i, e, Some(vec![])));
        }
        let e = new_entry(t, i, key, &vals, row);
        let (entry, included, unless) = self.first(e)?;
        if unless.is_none() {
            return self.entry(i, entry, Some(included));
        }
        self.fails.push((self.ops.len(), Fails::Entry(i, vals)));
        self.put(WriteOp { tree: i.oid, key: entry, mode: WriteMode::Insert, row: Some(included), large: None, unless, entry: true, stops: true })
    }

    /// add_index_entries()
    fn add_entries(&mut self, key: &[Datum], row: &'a Row) -> PgResult<()> {
        let t = self.t;
        for i in &t.indexes {
            let vals = indexing::values(self.storage, self.txn, self.by, t, i, row);
            if let Some(vals) = self.first(vals)? {
                self.add_entry(i, key, vals, row)?;
            }
        }
        Ok(())
    }

    /// remove_index_entries()
    fn remove_entries(&mut self, key: &[Datum], row: &Row) -> PgResult<()> {
        let t = self.t;
        for i in t.indexes.iter().filter(|i| i.method() != crate::brin::BRIN) {
            let vals = indexing::values(self.storage, self.txn, self.by, t, i, row);
            let Some(vals) = self.first(vals)? else { continue };
            if i.method() == crate::opclasscmds::GIN {
                let all = gin_entries(self.by, t, i, &vals, key);
                self.first(all)?.into_iter().try_for_each(|e| self.entry(i, e, None))?;
            } else {
                self.entry(i, index_entry(i, vals, key), None)?;
            }
        }
        Ok(())
    }

    /// Everything is written. Which rows were there?
    fn end(&mut self) -> PgResult<Vec<bool>> {
        self.flush()?;
        // (entries that come now belong to rows that are there)
        self.live = true;
        Ok(std::mem::take(&mut self.done))
    }
}

/// Write a new row into the table's tree, which is the index of its primary
/// key
fn insert_row(storage: &Storage, txn: &Txn, t: &Table, key: &[Datum], row: &Row) -> PgResult<()> {
    let u = t.unique.iter().find(|u| u.primary);
    if let Some((u, m)) = u.and_then(|u| Some((u, u.more.as_deref()?))) {
        crate::exclusion::not_empty(t, &u.columns, Some(m), key)?;
        if let Some(range) = crate::exclusion::conflicts(m, key) {
            return match storage.insert_unless(txn, t.oid, key.to_vec(), row.clone(), &range, Some(t.rules()))? {
                Ok(_) => Ok(()),
                Err((_, Some(h))) => {
                    storage.wait_error(txn, h);
                    Err(PgError::new(WAIT_SQLSTATE, "key held by another transaction"))
                }
                Err((k, None)) => {
                    let keys: Vec<String> = u.columns.iter().map(|&c| crate::pgcat::quote_identifier(&t.columns[c].name)).collect();
                    Err(crate::exclusion::violation(t, &u.name, &keys.join(", "), key, &k, false))
                }
            };
        }
    }
    match (storage.write_row(txn, t.oid, key.to_vec(), WriteMode::Insert, row.clone(), t.rules())?, u) {
        (Write::Duplicate, Some(u)) => Err(unique_violation(t, u, row)),
        _ => Ok(()),
    }
}

/// Add the row's entries to the table's indexes
fn add_index_entries(storage: &Storage, txn: &Txn, by: By, t: &Table, key: &[Datum], row: &Row) -> PgResult<()> {
    for i in &t.indexes {
        if let Some(vals) = indexing::values(storage, txn, by, t, i, row)? {
            add_entry(storage, txn, by, t, i, key, vals, row)?;
        }
    }
    Ok(())
}

fn remove_index_entries(storage: &Storage, txn: &Txn, by: By, t: &Table, key: &[Datum], row: &Row) -> PgResult<()> {
    // (a BRIN index does not know single rows)
    for i in t.indexes.iter().filter(|i| i.method() != crate::brin::BRIN) {
        if let Some(vals) = indexing::values(storage, txn, by, t, i, row)? {
            let entries = if i.method() == crate::opclasscmds::GIN { gin_entries(by, t, i, &vals, key)? } else { vec![index_entry(i, vals, key)] };
            for e in entries {
                storage.write(txn, i.oid, e, WriteMode::Delete, None)?;
            }
        }
    }
    Ok(())
}

/// Every row of a table, changed; its keys and indexes follow
pub(crate) fn change_rows(storage: &Storage, txn: &Txn, cat: &Catalog, info: &SessionInfo, t: &Table, f: &dyn Fn(&mut Row)) -> PgResult<()> {
    let rows = storage.scan(txn, t.oid)?;
    for (key, row) in &rows {
        remove_index_entries(storage, txn, (cat, info), t, key, row)?;
        storage.write(txn, t.oid, key.clone(), WriteMode::Move, None)?;
    }
    for (_, mut row) in rows {
        f(&mut row);
        let key = tree_key(storage, t, &row);
        storage.write_row(txn, t.oid, key.clone(), WriteMode::Insert, row.clone(), t.rules())?;
        add_index_entries(storage, txn, (cat, info), t, &key, &row)?;
    }
    Ok(())
}

/// ChooseRelationName(): "<table>_<col>_..._idx", numbered if taken.
pub(crate) fn choose_index_name(cat: &Catalog, table: &str, cols: &[String]) -> String {
    let base = format!("{}_{}_idx", names::bare(table), cols.join("_"));
    let base: String = base.chars().take(63).collect();
    let taken = |n: &str| cat.relation_exists(&names::beside(table, n));
    if !taken(&base) {
        return base;
    }
    (1..).map(|n| format!("{base}{n}")).find(|n| !taken(n)).unwrap()
}

fn create_index(db: &Database, txn: &Txn, cat: &Catalog, info: &SessionInfo, ci: &CreateIndexStmt) -> PgResult<ExecResult> {
    if cat.views.contains_key(&ci.table) {
        return Err(PgError::new(code::WRONG_OBJECT_TYPE, format!("cannot create index on relation \"{}\"", ci.table)).with_detail("This operation is not supported for views."));
    }
    let t = lookup(cat, &ci.table)?;
    if t.foreign.is_some() {
        return Err(PgError::new(code::WRONG_OBJECT_TYPE, format!("cannot create index on relation \"{}\"", names::bare(&ci.table))).with_detail("This operation is not supported for foreign tables."));
    }
    let (columns, more) = indexing::define(cat, info, t, ci)?;
    let name = match &ci.name {
        Some(n) => {
            if cat.relation_exists(&names::beside(&t.name, n)) {
                if ci.if_not_exists {
                    return Ok(ExecResult::command("CREATE INDEX").with_notice(format!("relation \"{n}\" already exists, skipping")));
                }
                return pg_err!(code::DUPLICATE_TABLE, "relation \"{n}\" already exists");
            }
            n.clone()
        }
        None => choose_index_name(cat, &t.name, &indexing::column_names(t, &indexing::all_columns(&columns, more.as_deref()), more.as_deref())),
    };
    crate::inherit::create_index_on(db, txn, info, t.oid, &name, columns, more, ci.unique, 0, ci.only)?;
    Ok(ExecResult::command("CREATE INDEX"))
}

/// index_create() and index_build()
pub(crate) fn build_index(storage: &Storage, txn: &Txn, by: By, t: &Table, mut idx: Index) -> PgResult<u32> {
    // like CREATE INDEX's ShareLock: block writers, wait for running ones
    storage.mark_ddl_index(txn, t.oid)?;
    idx.oid = storage.alloc_oid();
    storage.create_tree(txn, idx.oid)?;
    crate::tablespace::place_index(storage, txn, t, &idx);
    catalog_insert(storage, txn, &names::beside(&t.name, &idx.name), idx.oid, &index_sql(t, &idx), "index")?;
    // build from the rows this transaction sees; concurrent writers are
    // caught at commit (see Storage::commit)
    fill_index(storage, txn, by, t, &idx, &storage.scan(txn, t.oid)?)?;
    Ok(idx.oid)
}

/// brinvacuumcleanup(): summarize the ranges that are full, unless somebody
/// writes to the table now
pub(crate) fn summarize_new(storage: &Storage, txn: &Txn, by: By, t: &Table) -> PgResult<()> {
    if !t.indexes.iter().any(|i| i.method() == crate::brin::BRIN) || storage.lock_table_now(txn, t.oid, LockMode::Share, true)?.is_none() {
        return Ok(());
    }
    for i in t.indexes.iter().filter(|i| i.method() == crate::brin::BRIN) {
        summarize_index(storage, txn, by, t, i, None, false)?;
    }
    Ok(())
}

pub(crate) fn summarize_index(storage: &Storage, txn: &Txn, by: By, t: &Table, i: &Index, only: Option<usize>, partial: bool) -> PgResult<i32> {
    let types = by.0.index_rules.get(by.0, t, i)?.types.clone();
    crate::brin::summarize(storage, txn, t, i, &types, only, partial, &|row| indexing::values(storage, txn, by, t, i, row))
}

/// The entries of a new index
pub(crate) fn fill_index(storage: &Storage, txn: &Txn, by: By, t: &Table, idx: &Index, rows: &[(Vec<Datum>, Row)]) -> PgResult<()> {
    crate::statistics::counted(storage, txn, t, rows, false)?;
    if idx.method() == crate::brin::BRIN {
        let types = by.0.index_rules.get(by.0, t, idx)?.types.clone();
        return crate::brin::build(storage, txn, t, idx, &types, rows, &|row| indexing::values(storage, txn, by, t, idx, row));
    }
    if idx.method() == crate::opclasscmds::GIN {
        // ginBuildCallback(): the rows of each key, which come in the order
        // of the tree
        let classes = by.0.index_rules.get(by.0, t, idx)?.classes(idx);
        let mut found: HashMap<Vec<u8>, (Vec<Datum>, Vec<u32>)> = HashMap::new();
        for (n, (_, row)) in rows.iter().enumerate() {
            let Some(vals) = indexing::values(storage, txn, by, t, idx, row)? else { continue };
            for e in crate::gin::entries(&classes, &vals, &[]) {
                found.entry(crate::storage::codec::row_bytes(&e)).or_insert((e, vec![])).1.push(n as u32);
            }
        }
        let mut found: Vec<_> = found.into_values().collect();
        found.sort_by(|a, b| crate::storage::codec::cmp_keys(&a.0, &b.0));
        for (e, list) in found {
            for n in list {
                let entry: Vec<Datum> = e.iter().chain(&rows[n as usize].0).cloned().collect();
                entry_fits(idx, &entry, &vec![])?;
                storage.write_entry(txn, idx.oid, entry, vec![])?;
            }
        }
        return Ok(());
    }
    let mut all = Vec::with_capacity(rows.len());
    for (key, row) in rows {
        let Some(vals) = indexing::values(storage, txn, by, t, idx, row)? else { continue };
        crate::exclusion::not_empty(t, &idx.columns, idx.more.as_deref(), &vals)?;
        let (entry, included) = (index_entry(idx, vals, key), indexing::included(idx, row));
        entry_fits(idx, &entry, &included)?;
        all.push((entry, included));
    }
    let unique = idx.unique && idx.more.as_ref().is_none_or(|m| !m.period);
    let key = |e: &(Vec<Datum>, Row)| e.0[..idx.columns.len()].to_vec();
    let repeats = |e: &(Vec<Datum>, Row)| idx.may_repeat(&e.0[..idx.columns.len()]);
    // (the first one in the order of the table, if there are several)
    let order: Vec<Vec<Datum>> = if unique { all.iter().filter(|e| repeats(e)).map(key).collect() } else { vec![] };
    all.sort_by(|a, b| crate::storage::codec::cmp_keys(&a.0, &b.0));
    if unique && all.windows(2).any(|w| repeats(&w[0]) && crate::storage::codec::cmp_prefix(&w[1].0, &w[0].0[..idx.columns.len()]).is_eq()) {
        let mut seen: BTreeSet<KeyVec> = BTreeSet::new();
        for vals in order {
            if !seen.insert(KeyVec(vals.clone())) {
                return Err(PgError::new(code::UNIQUE_VIOLATION, format!("could not create unique index \"{}\"", idx.name))
                    .with_detail(format!("Key ({})=({}) is duplicated.", indexing::key_names(t, idx), format_row(&vals))));
            }
        }
    }
    for (entry, included) in all {
        storage.write_entry(txn, idx.oid, entry, included)?;
    }
    // IndexCheckExclusion(): each row against the whole index
    if let Some(m) = idx.more.as_deref().filter(|m| m.excludes()) {
        for (key, row) in rows {
            let Some(vals) = indexing::values(storage, txn, by, t, idx, row)? else { continue };
            exclusive(storage, txn, t, (idx.oid, &idx.name, &indexing::key_names(t, idx)), m, &vals, &index_entry(idx, vals.clone(), key))?;
        }
    }
    Ok(())
}

/// No other entry of a tree conflicts with this one, when the constraint is made
fn exclusive(storage: &Storage, txn: &Txn, t: &Table, of: (u32, &str, &str), more: &crate::catalog::IndexMore, vals: &[Datum], own: &[Datum]) -> PgResult<()> {
    let Some(range) = crate::exclusion::conflicts(more, vals) else { return Ok(()) };
    match storage.scan_latest_range(txn, of.0, &range)?.into_iter().find(|(k, _)| !crate::storage::codec::cmp_keys(k, own).is_eq()) {
        Some((k, _)) => Err(crate::exclusion::violation(t, of.1, of.2, vals, &k, true)),
        None => Ok(()),
    }
}

/// Replace an index's stored definition
pub(crate) fn write_index_def(storage: &Storage, txn: &Txn, t: &Table, i: &Index) -> PgResult<()> {
    let key = names::beside(&t.name, &i.name);
    storage.mark_ddl(txn, t.oid)?;
    storage.write(txn, CATALOG_TREE, vec![Datum::Text(key.clone())], WriteMode::Delete, None)?;
    catalog_insert(storage, txn, &key, i.oid, &index_sql(t, i), if i.constraint { "constraint" } else { "index" })
}

pub(crate) fn remove_index(storage: &Storage, txn: &Txn, t: &Table, i: &Index) -> PgResult<()> {
    storage.write(txn, CATALOG_TREE, vec![Datum::Text(names::beside(&t.name, &i.name))], WriteMode::Delete, None)?;
    storage.transfer_predicate_locks(i.oid, t.oid);
    crate::statistics::remove(storage, txn, i.oid)?;
    storage.drop_tree(txn, i.oid);
    storage.mark_ddl(txn, t.oid)
}

/// The RETURNING list of a statement, and what it has returned so far
struct Returning {
    exprs: Vec<BExpr>,
    cols: Option<Vec<crate::plan::OutputColumn>>,
    /// it shows the old or the new row
    both: bool,
    /// columns of the table
    width: usize,
    /// it calls functions, which can look at what the statement has written
    /// (or change it): it is evaluated for each row once that is written, and
    /// before the next one is. Else all rows can be written at once
    each: bool,
    rows: PgResult<Vec<Row>>,
}

impl Returning {
    #[allow(clippy::too_many_arguments)]
    fn new(cat: &Catalog, info: &SessionInfo, rel: &TargetRel, target: &Target, alias: Option<&str>, items: &crate::ast::Returning, param_types: &[Option<DataType>], excluded: bool, with: &Option<WithClause>, from: &[FromItem]) -> PgResult<Returning> {
        let width = target.table.columns.len();
        if items.is_empty() {
            return Ok(Returning { exprs: vec![], cols: None, both: false, width, each: false, rows: Ok(vec![]) });
        }
        let mut b = dml_binder(cat, info, param_types, with)?;
        rel.push_scope(&mut b, alias);
        let list_width = if from.is_empty() { 0 } else { b.bind_dml_from(from)?.1 };
        if excluded {
            b.mention_excluded();
        }
        let (exprs, cols) = b.bind_returning(items, false)?;
        let exprs: Vec<BExpr> = exprs.into_iter().map(|e| target.on_returning(e, list_width)).collect();
        Ok(Returning { each: calls_functions(&exprs), exprs, cols: Some(cols), both: uses_old_new(items), width, rows: Ok(vec![]) })
    }

    /// for a row of the table `oid`
    fn row(&mut self, ctx: &ExecCtx, oid: u32, row: &Row, old_new: OldNew) -> PgResult<()> {
        if self.cols.is_none() {
            return Ok(());
        }
        ctx.tableoid.set(oid);
        let extended;
        let row = if self.both {
            extended = with_old_new(row.clone(), old_new, self.width);
            &extended
        } else {
            row
        };
        let o = self.exprs.iter().map(|e| eval(e, row, ctx, None)).collect::<PgResult<Row>>()?;
        if let Ok(rows) = &mut self.rows {
            rows.push(o);
        }
        Ok(())
    }

    /// for all rows, before they are written. (An error is for afterwards)
    fn all<'r>(&mut self, ctx: &ExecCtx, rows: &[Row], old_new: &dyn Fn(usize) -> OldNew<'r>, oid: &dyn Fn(usize) -> u32) {
        for (i, r) in rows.iter().enumerate() {
            if let Err(e) = self.row(ctx, oid(i), r, old_new(i)) {
                self.rows = Err(e);
                return;
            }
        }
    }

    /// `written`: without the rows that another transaction had deleted by
    /// the time they were written
    fn result(self, written: &[bool], tag: String) -> PgResult<ExecResult> {
        let mut rows = self.rows?;
        if !self.each {
            let mut w = written.iter();
            rows.retain(|_| w.next().copied().unwrap_or(true));
        }
        Ok(ExecResult { columns: self.cols, rows, ..ExecResult::command(tag) })
    }
}

/// Is there a function that is not built in?
pub(crate) fn calls_functions(exprs: &[BExpr]) -> bool {
    // (also in the plans of subqueries)
    exprs.iter().any(|e| format!("{e:?}").contains("UserFn {"))
}

/// The row before and after the change, if there is one
pub(crate) type OldNew<'a> = (Option<&'a Row>, Option<&'a Row>);

/// Can the list refer to the old or the new row? It then has the name
pub(crate) fn uses_old_new(r: &crate::ast::Returning) -> bool {
    let list = format!("{:?}", r.items);
    !r.options.is_empty() || ["\"old\"", "\"new\""].iter().any(|n| list.contains(n))
}

/// The row that RETURNING is evaluated on (see Target::on_returning)
pub(crate) fn with_old_new(mut row: Row, (old, new): OldNew, width: usize) -> Row {
    for side in [old, new] {
        match side {
            Some(r) => row.extend(r.iter().cloned().chain([Datum::Bool(true)])),
            None => row.extend(std::iter::repeat_n(Datum::Null, width + 1)),
        }
    }
    row
}

fn lookup<'c>(cat: &'c Catalog, name: &str) -> PgResult<&'c Table> {
    cat.tables.get(name).ok_or_else(|| cat.missing(name))
}

#[allow(clippy::too_many_arguments)]
fn insert(storage: &Storage, txn: &Txn, cat: &Catalog, info: &SessionInfo, i: &InsertStmt, params: &[Datum], param_types: &[Option<DataType>], ri: &mut crate::ri::RiState) -> PgResult<ExecResult> {
    // setTargetTable(): at the relation
    let rel = TargetRel::open(cat, &i.table).map_err(|e| crate::analyze::errpos(e, i.table_loc.get()))?;
    let stars = matches!(&i.source, InsertSource::Values(rows) if rows.iter().flatten().any(|e| crate::analyze::is_star(e) || crate::analyze::calls_set(e)));
    let i = &*if stars { expand_values(&mut dml_binder(cat, info, param_types, &i.with)?, i)? } else { std::borrow::Cow::Borrowed(i) };
    let i = &*assemble_targets(&rel, i)?;
    let targets = insert_targets(&rel, i)?;
    let query = match &i.source {
        InsertSource::Select(s) => {
            let mut b = dml_binder(cat, info, param_types, &i.with)?;
            let q = b.bind_insert_select(s)?;
            if q.columns.len() > targets.len() {
                let at = crate::analyze::arm_target_expr(s, targets.len()).and_then(|e| e.location());
                return Err(crate::analyze::errpos(PgError::new(code::SYNTAX_ERROR, "INSERT has more expressions than target columns"), at));
            }
            if !i.columns.is_empty() && q.columns.len() < targets.len() {
                return Err(crate::analyze::errpos(PgError::new(code::SYNTAX_ERROR, "INSERT has more target columns than expressions"), i.column_locs[q.columns.len()].get()));
            }
            Some((b, q))
        }
        _ => None,
    };
    let mut items = insert_items(&targets, &i.source, query.as_ref().map_or(0, |(_, q)| q.columns.len()));
    let given = items.len();
    let update_set = conflict_items(&rel, i, &mut items)?;
    let mut target = crate::rewrite::resolve(cat, info, rel, Command::Insert, &mut items)?;
    secure(cat, info, &mut target, Access::Insert(i.on_conflict.as_ref().map(|c| c.action)), param_types, || Statement::Insert(i.clone()))?;
    let t = target.table;
    if target.instead && i.on_conflict.as_ref().is_some_and(|c| c.action != crate::ast::ConflictAction::Nothing || c.infer.is_some()) {
        return pg_err!(code::FEATURE_NOT_SUPPORTED, "this form of ON CONFLICT is not implemented yet for a view with INSTEAD OF triggers");
    }
    let set_column: Vec<usize> = update_set.iter().enumerate().map(|(k, _)| items[given + k].column).collect();
    check_overriding(t, &mut items, i.overriding)?;
    let fire = Firing::new(storage, txn, cat, info, t, &set_column);
    let updates = i.on_conflict.as_ref().is_some_and(|c| c.action == crate::ast::ConflictAction::Update);
    if !target.instead {
        crate::foreign::check_reachable(cat, t)?;
    }
    let hidden = before_statement(storage, txn, cat, info, &fire, if updates { &[Op::Insert, Op::Update] } else { &[Op::Insert] }, param_types, &i.with, || Statement::Insert(i.clone()))?;
    let by_row = fire.as_ref().filter(|f| f.by_row(Op::Insert));

    // Build the source rows as (target index -> value or DEFAULT)
    let source = match &i.source {
        InsertSource::DefaultValues => {
            crate::observe::note(|s| s.one_node(1));
            Source::Given(vec![vec![]].into_iter())
        }
        InsertSource::Values(rows) => {
            let mut b = dml_binder(cat, info, param_types, &i.with)?;
            b.push_empty_scope("VALUES");
            let src = TxnRows { storage, txn, catalog: cat };
            let instr = crate::observe::instr();
            let mut ctx = ExecCtx::new(cat, &src, params, info);
            ctx.instr = instr.as_deref();
            let mut out = Vec::new();
            // (the plan that EXPLAIN shows)
            let mut lists: Vec<Vec<BExpr>> = Vec::new();
            for row in rows {
                if instr.is_some() {
                    lists.push(vec![]);
                }
                if row.len() > targets.len() {
                    return Err(too_many_expressions(&row[targets.len()]));
                }
                if !i.columns.is_empty() && row.len() < targets.len() {
                    return Err(crate::analyze::errpos(PgError::new(code::SYNTAX_ERROR, "INSERT has more target columns than expressions"), i.column_locs[row.len()].get()));
                }
                let mut vals = Vec::new();
                for (e, &ci) in row.iter().zip(&targets) {
                    if matches!(e, Expr::Default) {
                        vals.push(None);
                        continue;
                    }
                    let (x, ty) = b.bind_scalar(e)?;
                    let (name, want) = rel.column(ci);
                    let x = b.coerce_assign(x, &ty, name, want).map_err(|er| crate::analyze::assign_errpos(er, e))?;
                    vals.push(Some(eval(&x, &vec![], &ctx, None)?));
                    lists.last_mut().into_iter().for_each(|l| l.push(x.clone()));
                }
                out.push(vals);
            }
            if let Some(i) = &instr {
                let p = crate::plan::Plan::ValuesScan { rows: lists };
                i.add(crate::explain::node_key(&p), crate::explain::Instr { loops: 1, rows: out.len() as u64, ..Default::default() });
                crate::observe::ran(&p);
            }
            Source::Given(out.into_iter())
        }
        InsertSource::Select(s) => {
            let (mut b, q) = query.expect("bound above");
            let mut casts: Vec<BExpr> = Vec::new();
            for (k, oc) in q.columns.iter().enumerate() {
                let (name, want) = rel.column(targets[k]);
                let cast = b.coerce_assign(BExpr::Column(k), &oc.ty, name, want);
                casts.push(cast.map_err(|er| match crate::analyze::arm_target_expr(s, k) {
                    Some(e) => crate::analyze::assign_errpos(er, e),
                    None => er,
                })?);
            }
            let ps = Settings { exact: crate::observe::on(), ..planner_settings(&info.settings) };
            let q = if i.fills { optimizer::optimize_select(q, cat, &ps) } else { optimizer::optimize_query(q, cat, &ps) };
            let src = TxnRows { storage, txn, catalog: cat };
            let instr = crate::observe::instr();
            let mut ctx = ExecCtx::new(cat, &src, params, info);
            ctx.instr = instr.as_deref();
            let q = crate::observe::plan(&q, &ctx);
            // (all rows, before the first one is written)
            let mut out = crate::spill::Store::new(ctx.memory().0);
            crate::exec::for_each_row(&q, &ctx, &mut |r| {
                let mut vals = Vec::with_capacity(casts.len());
                for c in &casts {
                    vals.push(eval(c, &r, &ctx, None)?);
                }
                out.push(vals)
            })?;
            crate::observe::ran(&q.plan);
            Source::Query(out.into_reader()?)
        }
    };

    let conflict = match &i.on_conflict {
        Some(c) => {
            let mut b = dml_binder(cat, info, param_types, &i.with)?;
            rel.push_scope(&mut b, i.alias.as_deref());
            let a = crate::conflict::analyze(&mut b, &rel, c, !i.returning.is_empty())?;
            if c.action == crate::ast::ConflictAction::Update && !target.instead {
                crate::publication::check_identity(cat, target.table, true)?;
            }
            Some(crate::conflict::plan(cat, &rel, &target, c, a, |ci| set_column[update_set.iter().position(|&x| x == ci).expect("listed above")])?)
        }
        None => None,
    };
    let select_or_update = i.on_conflict.as_ref().is_some_and(|c| c.action != crate::ast::ConflictAction::Nothing);
    let mut returning = Returning::new(cat, info, &rel, &target, i.alias.as_deref(), &i.returning, param_types, select_or_update, &i.with, &[])?;
    if returning.each {
        storage.hide_from_here(txn);
    }
    let checks = crate::ri::compile_checks(cat, info, t)?;
    let mut decider = conflict.as_ref().map(|c| crate::conflict::Decider::new(storage, cat, info, params, &target, c, &checks, fire.as_ref()));
    if let (Some(d), Some(w)) = (&mut decider, &i.with) {
        let source = Statement::Insert(InsertStmt { on_conflict: None, returning: Default::default(), ..i.clone() });
        let read = crate::parse_cte::body_references(&source);
        d.with_later = !w.ctes.iter().any(|c| read.contains(&c.name));
    }
    // no trigger, foreign key, deferrable constraint or RETURNING looks at the
    // rows again
    let forgets = fire.is_none() && conflict.is_none() && !t.checks_later() && i.returning.is_empty() && !target.instead;
    if t.partitioned() {
        use crate::family::{Done, Family};
        let fam = Family::new(storage, txn, cat, info, t, if updates { set_column.clone() } else { vec![] });
        let src = TxnRows { storage, txn, catalog: cat };
        let ctx = ExecCtx::new(cat, &src, params, info);
        let mut done = Done::default();
        // (the partition, its row), and the row as RETURNING sees it
        let mut pending: Vec<(std::rc::Rc<crate::family::Leaf>, Row)> = Vec::new();
        let mut shown: Vec<(u32, Row)> = Vec::new();
        let mut n = 0;
        let quiet = |l: &crate::family::Leaf| l.fire.is_none() && !l.t.checks_later();
        if let Some(c) = &conflict {
            return insert_or(&fam, i, returning, &target, c, source, &items, params, ri, hidden, if updates { vec![Op::Update, Op::Insert] } else { vec![Op::Insert] });
        }
        for vals in source {
            let row = fill_row(cat, info, t, &items, vals?, &ctx)?;
            let (leaf, row) = fam.route(&row, &ctx)?;
            let Some(row) = fam.before_insert(&leaf, row, &target, true, &ctx)? else { continue };
            n += 1;
            if !i.returning.is_empty() {
                shown.push((leaf.t.oid, leaf.to_root(&row)));
            }
            if leaf.by_row(Op::Insert) || returning.each {
                write_insert(storage, txn, (cat, info), leaf.t, std::slice::from_ref(&row))?;
                if returning.each {
                    let (oid, r) = shown.pop().expect("just now");
                    returning.row(&ctx, oid, &r, (None, Some(&r)))?;
                }
                done.add(leaf.t.oid, Event::Insert(row));
            } else {
                pending.push((leaf, row));
            }
            if forgets && pending.len() >= BUFFERED && pending.iter().all(|(l, _)| quiet(l)) {
                for (leaf, row) in pending.drain(..) {
                    write_insert(storage, txn, (cat, info), leaf.t, std::slice::from_ref(&row))?;
                }
            }
        }
        let new_rows: Vec<Row> = shown.iter().map(|s| s.1.clone()).collect();
        returning.all(&ctx, &new_rows, &|k| (None, Some(&new_rows[k])), &|k| shown[k].0);
        for (leaf, row) in pending {
            write_insert(storage, txn, (cat, info), leaf.t, std::slice::from_ref(&row))?;
            if !(forgets && quiet(&leaf)) {
                done.add(leaf.t.oid, Event::Insert(row));
            }
        }
        fam.after(ri, done, vec![Op::Insert])?;
        storage.hide_as_before(txn, hidden);
        return returning.result(&[], format!("INSERT 0 {n}"));
    }
    let mut new_rows: Vec<Row> = Vec::new();
    let mut written = 0;
    for vals in source {
        let check_src = TxnRows { storage, txn, catalog: cat };
        let check_ctx = ExecCtx::new(cat, &check_src, params, info);
        let mut row = fill_row(cat, info, t, &items, vals?, &check_ctx)?;
        if let Some(f) = fire.as_ref().filter(|_| target.instead) {
            if let Some(row) = f.row(TriggerTiming::InsteadOf, Op::Insert, None, Some(&row))? {
                if returning.each {
                    returning.row(&check_ctx, t.oid, &row, (None, Some(&row)))?;
                }
                new_rows.push(row);
            }
            continue;
        }
        if let Some(f) = by_row {
            match f.row(TriggerTiming::Before, Op::Insert, None, Some(&row))? {
                Some(r) => row = r,
                None => continue,
            }
        }
        target.complete(&target.policies, &checks, t, &mut row, &|r| r.clone(), &check_ctx)?;
        if let Some(d) = &mut decider {
            d.row(txn, row)?;
            continue;
        }
        target.check_new_row(&row, &check_ctx)?;
        if by_row.is_some() || returning.each {
            write_insert(storage, txn, (cat, info), t, std::slice::from_ref(&row))?;
        }
        if returning.each {
            returning.row(&check_ctx, t.oid, &row, (None, Some(&row)))?;
        }
        new_rows.push(row);
        if new_rows.len() >= BUFFERED && forgets {
            write_insert(storage, txn, (cat, info), t, &new_rows)?;
            written += new_rows.len();
            new_rows.clear();
        }
    }
    let actions = decider.map(|d| d.actions).unwrap_or_default();
    let src = TxnRows { storage, txn, catalog: cat };
    let ctx = ExecCtx::new(cat, &src, params, info);
    if let Some(c) = &conflict {
        let n = actions.len();
        let events = if returning.each {
            let mut events = vec![];
            for a in actions {
                let shown = a.clone();
                events.extend(write_actions(storage, txn, (cat, info), t, c, vec![a])?);
                returning.row(&ctx, t.oid, shown.row(), shown.old_new())?;
            }
            events
        } else {
            if !i.returning.is_empty() {
                new_rows = actions.iter().map(|a| a.row().clone()).collect();
                returning.all(&ctx, &new_rows, &|k| actions[k].old_new(), &|_| t.oid);
            }
            write_actions(storage, txn, (cat, info), t, c, actions)?
        };
        let ops = if updates { vec![Op::Update, Op::Insert] } else { vec![Op::Insert] };
        after_statement(&mut RiCtx::new(storage, txn, cat, info, ri), t, Batch { table: t.name.clone(), events, ops, updated: set_column, statement: false })?;
        storage.hide_as_before(txn, hidden);
        return returning.result(&[], format!("INSERT 0 {n}"));
    }
    if !returning.each {
        returning.all(&ctx, &new_rows, &|k| (None, Some(&new_rows[k])), &|_| t.oid);
    }
    if by_row.is_none() && !target.instead && !returning.each {
        write_insert(storage, txn, (cat, info), t, &new_rows)?;
    }
    let n = written + new_rows.len();
    let events = if target.instead || forgets { vec![] } else { new_rows.into_iter().map(Event::Insert).collect() };
    after_statement(&mut RiCtx::new(storage, txn, cat, info, ri), t, Batch { table: t.name.clone(), events, ops: vec![Op::Insert], updated: vec![], statement: false })?;
    storage.hide_as_before(txn, hidden);
    returning.result(&[], format!("INSERT 0 {n}"))
}

/// INSERT ... ON CONFLICT into a partitioned table: each partition decides
/// with its own indexes
#[allow(clippy::too_many_arguments)]
fn insert_or<'c>(fam: &crate::family::Family<'c>, i: &InsertStmt, mut returning: Returning, target: &Target<'c>, c: &crate::conflict::Conflict, source: Source, items: &[InsertItem], params: &[Datum], ri: &mut crate::ri::RiState, hidden: u64, ops: Vec<Op>) -> PgResult<ExecResult> {
    let (storage, txn, cat, info, t) = (fam.storage, fam.txn, fam.cat, fam.info, fam.root);
    let src = TxnRows { storage, txn, catalog: cat };
    let ctx = ExecCtx::new(cat, &src, params, info);
    let mut rows = Vec::new();
    let mut leaves: Vec<std::rc::Rc<crate::family::Leaf>> = Vec::new();
    for vals in source {
        let row = fill_row(cat, info, t, items, vals?, &ctx)?;
        let (leaf, row) = fam.route(&row, &ctx)?;
        if c.action == crate::ast::ConflictAction::Update && !leaves.iter().any(|l| l.t.oid == leaf.t.oid) {
            crate::publication::check_identity(cat, leaf.t, true)?;
        }
        let Some(row) = fam.before_insert(&leaf, row, target, false, &ctx)? else { continue };
        let k = leaves.iter().position(|l| l.t.oid == leaf.t.oid).unwrap_or_else(|| {
            leaves.push(leaf);
            leaves.len() - 1
        });
        rows.push((k, row));
    }
    let clauses = leaves.iter().map(|l| c.for_partition(cat, t, l.t)).collect::<PgResult<Vec<_>>>()?;
    let mut deciders: Vec<crate::conflict::Decider> = leaves.iter().zip(&clauses).map(|(l, c)| crate::conflict::Decider::new(storage, cat, info, params, target, c, &l.checks, l.fire.as_ref()).on(l.t, l.map.as_ref())).collect();
    if let Some(w) = &i.with {
        let source = Statement::Insert(InsertStmt { on_conflict: None, returning: Default::default(), ..i.clone() });
        let read = crate::parse_cte::body_references(&source);
        let later = !w.ctes.iter().any(|c| read.contains(&c.name));
        deciders.iter_mut().for_each(|d| d.with_later = later);
    }
    let mut order = Vec::new();
    for (k, row) in rows {
        let n = deciders[k].actions.len();
        ctx.tableoid.set(leaves[k].t.oid);
        deciders[k].row(txn, row)?;
        if deciders[k].actions.len() > n {
            order.push((k, n));
        }
    }
    let mut actions: Vec<Vec<crate::conflict::Action>> = deciders.into_iter().map(|d| d.actions).collect();
    let shown: Vec<(u32, Row, Option<Row>, Option<Row>)> = order
        .iter()
        .map(|&(k, n)| {
            let (a, l) = (&actions[k][n], &leaves[k]);
            let (old, new) = a.old_new();
            (l.t.oid, l.to_root(a.row()), old.map(|r| l.to_root(r)), new.map(|r| l.to_root(r)))
        })
        .collect();
    let mut done = crate::family::Done::default();
    if returning.each {
        for (&(k, n), (oid, row, old, new)) in order.iter().zip(&shown) {
            // (one that does nothing takes its place)
            let a = std::mem::replace(&mut actions[k][n], crate::conflict::Action::Select(vec![]));
            for e in write_actions(storage, txn, (cat, info), leaves[k].t, &clauses[k], vec![a])? {
                done.add(leaves[k].t.oid, e);
            }
            returning.row(&ctx, *oid, row, (old.as_ref(), new.as_ref()))?;
        }
    } else {
        let new_rows: Vec<Row> = shown.iter().map(|s| s.1.clone()).collect();
        returning.all(&ctx, &new_rows, &|k| (shown[k].2.as_ref(), shown[k].3.as_ref()), &|k| shown[k].0);
    }
    for ((l, c), a) in leaves.iter().zip(&clauses).zip(actions) {
        for e in write_actions(storage, txn, (cat, info), l.t, c, a)? {
            done.add(l.t.oid, e);
        }
    }
    fam.after(ri, done, ops)?;
    storage.hide_as_before(txn, hidden);
    returning.result(&[], format!("INSERT 0 {}", shown.len()))
}

/// The rows of an INSERT as they are given (None: DEFAULT)
enum Source {
    Given(std::vec::IntoIter<Vec<Option<Datum>>>),
    Query(crate::spill::StoreReader),
}

impl Iterator for Source {
    type Item = PgResult<Vec<Option<Datum>>>;
    fn next(&mut self) -> Option<Self::Item> {
        match self {
            Source::Given(rows) => rows.next().map(Ok),
            Source::Query(rows) => rows.next().transpose().map(|r| r.map(|r| r.into_iter().map(Some).collect())),
        }
    }
}

/// How many rows of an INSERT wait before they are written, if nothing else
/// needs them (MAX_BUFFERED_TUPLES)
const BUFFERED: usize = 1000;

/// fireBSTriggers(), if the table has triggers: before anything of the
/// statement runs, so its errors in analysis come first. What it writes from
/// here on it does not see; the result is for Storage::hide_as_before()
#[allow(clippy::too_many_arguments)]
pub(crate) fn before_statement(storage: &Storage, txn: &Txn, cat: &Catalog, info: &SessionInfo, fire: &Option<Firing>, ops: &[Op], param_types: &[Option<DataType>], with: &Option<WithClause>, stmt: impl FnOnce() -> Statement) -> PgResult<u64> {
    let Some(f) = fire else { return Ok(storage.hidden(txn)) };
    if with.is_none() {
        describe_statement(&mut Binder::new(cat, info, param_types), &stmt())?;
    }
    let hidden = storage.hide_from_here(txn);
    for op in ops {
        f.statement(TriggerTiming::Before, *op, &Changed::default())?;
    }
    Ok(hidden)
}

/// Write updates (tree key, old row, new row) that pass `check`, after
/// their BEFORE ROW triggers
pub(crate) fn update_rows(storage: &Storage, txn: &Txn, by: By, t: &Table, fire: Option<&Firing>, mut changes: Vec<(Vec<Datum>, Row, Row)>, check: &dyn Fn(&mut Row) -> PgResult<()>, latest: bool, written: &mut Vec<bool>) -> PgResult<Vec<(Row, Row)>> {
    let Some(f) = fire.filter(|f| f.by_row(Op::Update)) else {
        changes.iter_mut().try_for_each(|c| check(&mut c.2))?;
        return txn.writing(latest, || write_update(storage, txn, by, t, &changes, written));
    };
    let mut done = vec![];
    for (key, old, new) in changes {
        // GetTupleForTrigger()
        not_modified_by_call(storage, txn, t, &key, "updated")?;
        match f.row(TriggerTiming::Before, Op::Update, Some(&old), Some(&new))? {
            Some(new) => {
                let mut new = new;
                check(&mut new)?;
                done.extend(txn.writing(latest, || write_update(storage, txn, by, t, &[(key, old, new)], written))?);
            }
            None => written.push(false),
        }
    }
    Ok(done)
}

/// Delete rows, after their BEFORE ROW triggers
pub(crate) fn delete_rows(storage: &Storage, txn: &Txn, by: By, t: &Table, fire: Option<&Firing>, targets: Vec<(Vec<Datum>, Row)>, latest: bool, written: &mut Vec<bool>) -> PgResult<Vec<Row>> {
    let Some(f) = fire.filter(|f| f.by_row(Op::Delete)) else { return txn.writing(latest, || write_delete(storage, txn, by, t, targets, written)) };
    let mut done = vec![];
    for (key, old) in targets {
        not_modified_by_call(storage, txn, t, &key, "updated")?;
        match f.row(TriggerTiming::Before, Op::Delete, Some(&old), None)? {
            Some(_) => done.extend(txn.writing(latest, || write_delete(storage, txn, by, t, vec![(key, old)], written))?),
            None => written.push(false),
        }
    }
    Ok(done)
}

/// The rows of a view, for its INSTEAD OF triggers
fn view_rows(storage: &Storage, txn: &Txn, cat: &Catalog, info: &SessionInfo, target: &mut Target) -> PgResult<()> {
    if !target.instead {
        return Ok(());
    }
    let from = FromItem::Table { name: target.table.name.clone(), alias: None, col_aliases: vec![], loc: crate::ast::Loc::NONE, only: false };
    let s = SelectStmt { targets: vec![SelectItem::Star(None, (crate::ast::Loc::NONE, crate::ast::Loc::NONE))], from: vec![from], ..Default::default() };
    let mut b = Binder::plain(cat, info);
    let q = optimizer::optimize_query(b.bind_select(&s)?, cat, &planner_settings(&info.settings));
    let src = TxnRows { storage, txn, catalog: cat };
    let rows = exec_query(&q, &ExecCtx::new(cat, &src, &[], info), None)?;
    target.rows = Some(rows.into_iter().enumerate().map(|(i, r)| (vec![Datum::Int8(i as i64)], r)).collect());
    Ok(())
}

/// rewriteTargetListIU(): GENERATED ALWAYS columns
pub(crate) fn check_overriding(t: &Table, items: &mut Vec<InsertItem>, overriding: Option<bool>) -> PgResult<()> {
    // rewriteTargetListIU(): GENERATED ALWAYS columns take only DEFAULT
    // unless OVERRIDING SYSTEM VALUE; OVERRIDING USER VALUE ignores what
    // is given for identity columns
    items.retain(|x| x.overrides_default() && (t.columns[x.column].identity.is_none() || overriding != Some(false)));
    // (in the order of the columns)
    let wrong = |x: &&InsertItem| t.columns[x.column].generated.is_some() || overriding != Some(true) && t.columns[x.column].identity == Some('a');
    if let Some(x) = items.iter().filter(wrong).min_by_key(|x| x.column).filter(|x| t.columns[x.column].generated.is_some()) {
        let n = &t.columns[x.column].name;
        return Err(PgError::new(code::GENERATED_ALWAYS, format!("cannot insert a non-DEFAULT value into column \"{n}\"")).with_detail(crate::generated::detail(n)));
    }
    if overriding != Some(true)
        && let Some(x) = items.iter().find(|x| t.columns[x.column].identity == Some('a'))
    {
        let col = &t.columns[x.column];
        return Err(PgError::new(code::GENERATED_ALWAYS, format!("cannot insert a non-DEFAULT value into column \"{}\"", col.name))
            .with_detail(format!("Column \"{}\" is an identity column defined as GENERATED ALWAYS.", col.name))
            .with_hint("Use OVERRIDING SYSTEM VALUE to override."));
    }
    Ok(())
}

/// A row to insert: what is given for its columns, and the defaults of the
/// others
pub(crate) fn fill_row(cat: &Catalog, info: &SessionInfo, t: &Table, items: &[InsertItem], mut vals: Vec<Option<Datum>>, ctx: &ExecCtx) -> PgResult<Row> {
    let mut row: Row = vec![Datum::Null; t.columns.len()];
    let mut provided = vec![false; t.columns.len()];
    for x in items {
        let value = match x.source.and_then(|k| vals.get_mut(k)).and_then(Option::take) {
            Some(d) => Some(d),
            None => x.default.as_ref().map(|d| eval(d, &vec![], ctx, None)).transpose()?,
        };
        if let Some(d) = value {
            row[x.column] = d;
            provided[x.column] = true;
        }
    }
    // plain defaults first: PostgreSQL folds constant defaults while
    // planning, so an error there happens before any nextval()
    for serial_pass in [false, true] {
        for ci in 0..t.columns.len() {
            if !provided[ci] && seq_default(&t.columns[ci]) == serial_pass {
                row[ci] = eval_default(ctx.rows, cat, t, ci, info)?;
            }
        }
    }
    Ok(row)
}

/// ExecInsert()'s writes
pub(crate) fn write_insert(storage: &Storage, txn: &Txn, by: By, t: &Table, new_rows: &[Row]) -> PgResult<()> {
    check_secondary_unique(storage, txn, t, &BTreeSet::new(), new_rows)?;
    let mut pen = Pen::new(storage, txn, by, t);
    for row in new_rows {
        let key = tree_key(storage, t, row);
        pen.insert(&key, row)?;
        pen.add_entries(&key, row)?;
    }
    let n = pen.end()?.len();
    crate::stats::count(t.oid, |c| c.inserted += n as i64);
    Ok(())
}

/// The columns that DO UPDATE sets, added to those of the INSERT: a view
/// has to have them as updatable columns
fn conflict_items(rel: &TargetRel, i: &InsertStmt, items: &mut Vec<InsertItem>) -> PgResult<Vec<usize>> {
    let Some(c) = &i.on_conflict else { return Ok(vec![]) };
    let set = update_items(rel, &c.update)?;
    let columns = set.iter().map(|x| x.column).collect();
    items.extend(set.into_iter().map(|x| InsertItem { given: Given::Name, ..x }));
    Ok(columns)
}

/// What ON CONFLICT decided, in order
pub(crate) fn write_actions(storage: &Storage, txn: &Txn, by: By, t: &Table, c: &crate::conflict::Conflict, actions: Vec<crate::conflict::Action>) -> PgResult<Vec<Event>> {
    use crate::conflict::Action;
    let mut events = Vec::new();
    for a in actions {
        match a {
            Action::Select(_) => {}
            Action::Update { key, old, new } => {
                let done = write_update(storage, txn, by, t, &[(key, old, new)], &mut Vec::new())?;
                events.extend(done.into_iter().map(|(o, n)| Event::Update(o, n)));
            }
            Action::Insert(row) => {
                check_secondary_unique(storage, txn, t, &BTreeSet::new(), std::slice::from_ref(&row))?;
                let key = tree_key(storage, t, &row);
                insert_row(storage, txn, t, &key, &row).map_err(|e| c.late(e, t.unique.iter().find(|u| u.primary).map_or("", |u| &u.name)))?;
                crate::stats::count(t.oid, |c| c.inserted += 1);
                for i in &t.indexes {
                    if let Some(vals) = indexing::values(storage, txn, by, t, i, &row)? {
                        add_entry(storage, txn, by, t, i, &key, vals, &row).map_err(|e| c.late(e, &i.name))?;
                    }
                }
                events.push(Event::Insert(row));
            }
        }
    }
    Ok(events)
}

/// The columns UPDATE sets, each once
pub(crate) fn update_items(rel: &TargetRel, u: &UpdateStmt) -> PgResult<Vec<InsertItem>> {
    let mut items: Vec<InsertItem> = Vec::new();
    for ((c, _), loc) in u.assignments.iter().zip(&u.target_locs) {
        let column = rel.column_index(c).ok_or_else(|| crate::analyze::errpos(no_column(c, rel.name()), loc.get()))?;
        if !items.iter().any(|x| x.column == column) {
            items.push(InsertItem { given: Given::Value, source: None, default: None, column });
        }
    }
    Ok(items)
}

/// Row-level security for the target of a statement
fn secure(cat: &Catalog, info: &SessionInfo, target: &mut Target, access: Access, param_types: &[Option<DataType>], stmt: impl FnOnce() -> Statement) -> PgResult<()> {
    if !target.secured(cat, info)? {
        return Ok(());
    }
    let mode = needed_mode(cat, info, target, param_types, &stmt())?;
    let mut b = Binder::plain(cat, info);
    b.secure = true;
    target.secure(&mut b, mode, access)?;
    // (what the policies read)
    b.check_rights()
}

/// The privileges that a statement needs on its target
fn needed_mode(cat: &Catalog, info: &SessionInfo, target: &Target, param_types: &[Option<DataType>], stmt: &Statement) -> PgResult<crate::acl::AclMode> {
    let mut b = Binder::new(cat, info, param_types);
    b.secure = false;
    b.modifying_with = stmt.with().is_some_and(|w| w.modifying().is_some());
    describe_statement(&mut b, stmt)?;
    Ok(b.target_mode(target.table.oid))
}

/// A binder for a part of a statement that may have WITH queries
pub(crate) fn dml_binder<'a>(cat: &'a Catalog, info: &'a SessionInfo, param_types: &[Option<DataType>], with: &Option<WithClause>) -> PgResult<Binder<'a>> {
    let mut b = Binder::new(cat, info, param_types);
    if let Some(w) = with {
        b.push_with(w)?;
    }
    Ok(b)
}

/// The join that finds the rows of UPDATE ... FROM and DELETE ... USING:
/// the target's row, its key if that is not in the row, and the rows of the
/// list. With it, the list's width. The scope of `b` has the target
#[allow(clippy::too_many_arguments)]
fn join_plan(b: &mut Binder, cat: &Catalog, target: &Target, name: String, from: &[FromItem], w: &Option<Expr>, ps: &Settings) -> PgResult<(crate::plan::Query, usize)> {
    use crate::plan::{Plan, Query};
    let t = target.table;
    let (from_plan, width) = b.bind_dml_from(from)?;
    let (scan, key) = keyed_scan(target, name);
    let mut quals = target.quals.clone();
    if let Some(w) = w {
        b.set_expr_kind("WHERE");
        let q = target.on_join(b.bind_bool(w, "WHERE")?, key, width);
        quals.push(if target.family.is_some() { crate::family::table_oid_column(&q, t.columns.len()) } else { key_column(&q, t.columns.len()) });
    }
    let mut plan = Plan::NestLoop {
        join: crate::plan::JoinType::Inner,
        left: Box::new(scan),
        right: Box::new(from_plan),
        qual: None,
        left_width: t.columns.len() + key,
        right_width: width,
        method: Default::default(),
    };
    if let Some(qual) = quals.into_iter().reduce(|a, b| BExpr::And(Box::new(a), Box::new(b))) {
        plan = Plan::Filter { input: Box::new(plan), qual };
    }
    let q = optimizer::optimize_query(Query { plan, columns: vec![] }, cat, &optimizer::no_self_joins(ps));
    Ok((q, width))
}

/// The key of the target's row, which comes after its columns
pub(crate) fn key_column(e: &BExpr, at: usize) -> BExpr {
    e.transform(&mut |x| matches!(x, BExpr::Ctid).then_some(BExpr::Column(at)))
}

/// A scan of the target, for a join: its rows with their key, if that is
/// not among the columns. With it, the number of such columns
pub(crate) fn keyed_scan(target: &Target, name: String) -> (crate::plan::Plan, usize) {
    let t = target.table;
    if let Some(scan) = &target.family {
        // the oid and key of each row
        let mut a = scan.clone();
        let mut cols = crate::conflict::columns(t);
        a.rel = std::sync::Arc::new(crate::plan::Rel { alias: name, name: t.name.clone(), system: false, cte: false, cols: std::mem::take(&mut cols), barrier: false, pulled: 0, virt: None, keep: None, tlist: None, rule: false, parallel: 0, current: None });
        for p in &mut a.parts {
            if let crate::plan::Plan::SeqScan { rel, .. } = &mut p.plan {
                *rel = std::sync::Arc::new(crate::plan::Rel { alias: a.rel.alias.clone(), ..(**rel).clone() });
            }
        }
        return (crate::plan::Plan::Append(Box::new(a)), 2);
    }
    let key = t.pk_columns().is_none() as usize;
    let mut cols: Vec<(String, DataType)> = crate::conflict::columns(t);
    let mut table = t.name.clone();
    if let Some(rows) = &target.rows {
        cols.push(("ctid".into(), DataType::Int8));
        let rel = crate::plan::Rel { alias: name, name: t.name.clone(), system: false, cte: false, cols, barrier: false, pulled: 0, virt: None, keep: None, tlist: None, rule: false, parallel: 0, current: None };
        let rows = rows.iter().map(|(k, r)| r.iter().chain(k).cloned().collect()).collect();
        return (crate::plan::Plan::Values { rows, rel: rel.into() }, 1);
    }
    if key > 0 {
        table.insert(0, crate::catalog::KEYED);
        cols.push(("ctid".into(), DataType::Int8));
    }
    let rel = std::sync::Arc::new(crate::plan::Rel { alias: name, name: t.name.clone(), system: false, cte: false, cols, barrier: false, pulled: 0, virt: None, keep: None, tlist: None, rule: false, parallel: 0, current: None });
    (crate::plan::Plan::SeqScan { table, rel }, key)
}

/// The rows UPDATE or DELETE is about: their keys and what they are, and
/// the columns of the FROM or USING list that go with each
struct Found {
    rows: Vec<(Vec<Datum>, Row)>,
    list: Vec<Row>,
    list_width: usize,
}

impl Found {
    /// a row of the table, followed by what it was joined with
    fn joined(&self, i: usize, mut row: Row) -> Row {
        if let Some(l) = self.list.get(i) {
            row.extend(l.iter().cloned());
        }
        row
    }
}

/// Has another part of the statement changed this row?
fn changed_before(storage: &Storage, txn: &Txn, t: &Table, key: &[Datum]) -> PgResult<bool> {
    Ok(storage.hidden_change(txn, t.oid, key)?.is_some() && !storage.called_change(txn, t.oid, key)?)
}

#[allow(clippy::too_many_arguments)]
fn find_rows(storage: &Storage, txn: &Txn, cat: &Catalog, info: &SessionInfo, rel: &TargetRel, target: &Target, alias: Option<&str>, with: &Option<WithClause>, from: &[FromItem], w: &Option<Expr>, params: &[Datum], param_types: &[Option<DataType>], ps: &Settings, lock: Option<LockStrength>) -> PgResult<Found> {
    let mut b = dml_binder(cat, info, param_types, with)?;
    // (see each_match())
    let changed = |key: &[Datum]| Ok::<_, PgError>(!target.instead && changed_before(storage, txn, target.table, key)?);
    if from.is_empty() {
        let mut rows = Vec::new();
        each_match(storage, txn, cat, info, rel, target, alias, w, params, &mut b, ps, lock, &mut |k, r| {
            rows.push((k, r));
            Ok(())
        })?;
        return Ok(Found { rows, list: vec![], list_width: 0 });
    }
    rel.push_scope(&mut b, alias);
    let t = target.table;
    let (q, list_width) = join_plan(&mut b, cat, target, t.name.clone(), from, w, ps)?;
    let src = TxnRows { storage, txn, catalog: cat };
    let instr = crate::observe::instr();
    let mut ctx = ExecCtx::new(cat, &src, params, info);
    ctx.instr = instr.as_deref();
    let q = crate::observe::plan(&q, &ctx);
    let mut found = Found { rows: vec![], list: vec![], list_width };
    // a row that joins several times is changed once, with the first match
    let mut seen = BTreeSet::new();
    let rows = exec_query(&q, &ctx, None)?;
    crate::observe::ran(&q.plan);
    for mut row in rows {
        let list = row.split_off(row.len() - list_width);
        let key = match t.pk_columns() {
            Some(cols) => cols.iter().map(|&i| row[i].clone()).collect(),
            None => vec![row.pop().expect("the key")],
        };
        row.truncate(t.columns.len());
        if !changed(&key)? && seen.insert(KeyVec(key.clone())) {
            found.rows.push((key, row));
            found.list.push(list);
        }
    }
    Ok(found)
}

/// The same for a table with others below it: where each row is, the row as
/// one of the table named, and what it is joined with
#[allow(clippy::too_many_arguments, clippy::type_complexity)]
fn family_rows(update: bool, storage: &Storage, txn: &Txn, cat: &Catalog, info: &SessionInfo, rel: &TargetRel, target: &Target, alias: Option<&str>, with: &Option<WithClause>, from: &[FromItem], w: &Option<Expr>, params: &[Datum], param_types: &[Option<DataType>], ps: &Settings) -> PgResult<(Vec<(crate::family::Place, Row, Row)>, usize)> {
    let mut b = dml_binder(cat, info, param_types, with)?;
    let n = target.table.columns.len();
    let (q, list_width) = family_plan(&mut b, cat, rel, target, alias, target.table.name.clone(), from, w, ps)?;
    let src = TxnRows { storage, txn, catalog: cat };
    let instr = crate::observe::instr();
    let mut ctx = ExecCtx::new(cat, &src, params, info);
    ctx.instr = instr.as_deref();
    let q = crate::observe::plan(&q, &ctx);
    if !cat.publications.is_empty() && !target.instead {
        crate::explain::target_tables(&q.plan, &target.table.name, &|e| eval(e, &vec![], &ctx, None).ok()).into_iter().filter_map(|o| cat.table_by_oid(o)).try_for_each(|t| crate::publication::check_identity(cat, t, update))?;
    }
    let mut out = Vec::new();
    let mut seen: BTreeSet<(u32, KeyVec)> = BTreeSet::new();
    let rows = exec_query(&q, &ctx, None)?;
    crate::observe::ran(&q.plan);
    for mut row in rows {
        let list = row.split_off(n + 2);
        let Some(p) = crate::family::place(&row[n], &row[n + 1]) else { continue };
        row.truncate(n);
        let changed = storage.hidden_change(txn, p.oid, &p.key)?.is_some() && !storage.called_change(txn, p.oid, &p.key)?;
        if !changed && (from.is_empty() || seen.insert((p.oid, KeyVec(p.key.clone())))) {
            out.push((p, row, list));
        }
    }
    Ok((out, list_width))
}

/// The query for them
#[allow(clippy::too_many_arguments)]
fn family_plan(b: &mut Binder, cat: &Catalog, rel: &TargetRel, target: &Target, alias: Option<&str>, name: String, from: &[FromItem], w: &Option<Expr>, ps: &Settings) -> PgResult<(crate::plan::Query, usize)> {
    use crate::plan::{Plan, Query};
    if !from.is_empty() {
        rel.push_scope(b, alias);
        return join_plan(b, cat, target, name, from, w, ps);
    }
    let qual = target_qual(b, rel, target, alias, w)?;
    let (scan, _) = keyed_scan(target, name);
    let plan = match qual {
        Some(q) => Plan::Filter { input: Box::new(scan), qual: crate::family::table_oid_column(&q, target.table.columns.len()) },
        None => scan,
    };
    Ok((optimizer::optimize_query(Query { plan, columns: vec![] }, cat, &optimizer::no_self_joins(ps)), 0))
}

/// The condition on a target's rows: that of its views and the
/// statement's, over the table's row
fn target_qual(b: &mut Binder, rel: &TargetRel, target: &Target, alias: Option<&str>, w: &Option<Expr>) -> PgResult<Option<BExpr>> {
    let mut quals = target.quals.clone();
    rel.push_scope(b, alias);
    if let Some(w) = w {
        b.set_expr_kind("WHERE");
        quals.push(target.on_table(b.bind_bool(w, "WHERE")?));
    }
    Ok(quals.into_iter().reduce(|a, b| BExpr::And(Box::new(a), Box::new(b))))
}

/// Can an UPDATE or DELETE write its rows in batches, and forget them? Not if
/// a trigger, a foreign key, a deferrable constraint or RETURNING looks at
/// them again. (All are found before the first one is written, in any case)
fn forgets_rows(cat: &Catalog, target: &Target, fire: &Option<Firing>, with: &Option<WithClause>, from: &[FromItem], returning: bool) -> bool {
    let t = target.table;
    fire.is_none() && !t.checks_later() && !returning && with.is_none() && from.is_empty() && !target.instead && target.rows.is_none() && target.family.is_none() && cat.referencing_rows(t).is_empty()
}

/// Does an UPDATE of these columns leave alone what has to be unique? If
/// not, the result has to be unique as a whole, and not after each batch
fn keys_stay(t: &Table, updated: &[usize]) -> bool {
    let stays = |c: &usize| *c != crate::catalog::EXPR && !updated.contains(c) && t.columns[*c].generated.is_none();
    t.unique.iter().all(|u| !u.exclude && u.more.as_ref().is_none_or(|m| !m.period) && u.columns.iter().all(stays))
        && t.indexes.iter().filter(|i| i.unique).all(|i| i.columns.iter().all(stays) && i.more.as_ref().is_none_or(|m| m.pred.is_none()))
}

/// So many leaf pages of a table are read at once for UPDATE and DELETE;
/// larger ones in pieces
const AT_ONCE: usize = 100;

/// What each_match() does, as a plan
fn scan_plan(cat: &Catalog, t: &Table, qual: Option<&BExpr>, ps: &Settings) -> crate::plan::Plan {
    use crate::plan::{Plan, Rel};
    let cols = crate::conflict::columns(t);
    let rel = Arc::new(Rel { alias: t.name.clone(), name: t.name.clone(), system: false, cte: false, cols, barrier: false, pulled: 0, virt: None, keep: None, tlist: None, rule: false, parallel: 0, current: None });
    let scan = match qual.and_then(|q| optimizer::best_index(cat, t, q, ps)) {
        Some(ch) => Plan::IndexScan { table: t.name.clone(), index: ch.index, ranges: ch.ranges, rel, order: ch.order, only: false, tree: ch.tree },
        None => Plan::SeqScan { table: t.name.clone(), rel },
    };
    match qual {
        Some(q) => Plan::Filter { input: Box::new(scan), qual: q.clone() },
        None => scan,
    }
}

/// Rows of the table matching WHERE, with their tree keys, one after the
/// other. With `lock`, each is locked before it is handed on, in its latest
/// version if that still matches
#[allow(clippy::too_many_arguments)]
fn each_match(
    storage: &Storage,
    txn: &Txn,
    cat: &Catalog,
    info: &SessionInfo,
    rel: &TargetRel,
    target: &Target,
    alias: Option<&str>,
    w: &Option<Expr>,
    params: &[Datum],
    b: &mut Binder,
    ps: &Settings,
    lock: Option<LockStrength>,
    each: &mut dyn FnMut(Vec<Datum>, Row) -> PgResult<()>,
) -> PgResult<()> {
    let t = target.table;
    let instr = crate::observe::instr();
    let all = |f: &mut dyn FnMut(Vec<Datum>, Row) -> PgResult<()>| -> PgResult<()> {
        if let Some(r) = &target.rows {
            crate::observe::note(|s| s.one_node(r.len() as u64));
            return r.iter().cloned().try_for_each(|(k, r)| f(k, r));
        }
        if storage.leaves(t.oid).1 <= AT_ONCE {
            let rows = storage.scan(txn, t.oid)?;
            crate::stats::scanned(t.oid, rows.len());
            return rows.into_iter().try_for_each(|(k, r)| f(k, r));
        }
        let (mut range, mut n) = (crate::storage::KeyRange::default(), 0);
        loop {
            let (rows, last) = storage.scan_some(txn, t.oid, &range, false, 5000, None)?;
            n += rows.len();
            rows.into_iter().try_for_each(|(k, r)| f(k, r))?;
            match last {
                Some(k) => range.lo = Some((k, false)),
                None => break,
            }
        }
        crate::stats::scanned(t.oid, n);
        Ok(())
    };
    let cols = lock.map(|_| t.key_columns()).unwrap_or_default();
    let mut found = |k: Vec<Datum>, r: Row, still: &dyn Fn(&Row) -> PgResult<bool>| {
        // a row that another part of the statement (a WITH query) has changed
        // stays as that left it (TM_SelfModified)
        // (one that a function has changed is an error when it is written)
        if !target.instead && changed_before(storage, txn, t, &k)? {
            return Ok(());
        }
        let r = match lock {
            Some(s) => storage.latest_row(txn, t.oid, &k, s, &cols, r, still)?,
            None => Some(r),
        };
        r.map_or(Ok(()), |r| each(k, r))
    };
    let src = TxnRows { storage, txn, catalog: cat };
    let mut ctx = ExecCtx::new(cat, &src, params, info);
    ctx.instr = instr.as_deref();
    let Some(q) = target_qual(b, rel, target, alias, w)? else {
        if instr.is_some() && target.rows.is_none() {
            return crate::cursors::each_with_key(scan_plan(cat, t, None, ps), &ctx, &mut |k, r| found(k, r, &|_| Ok(true)));
        }
        return all(&mut |k, r| found(k, r, &|_| Ok(true)));
    };
    let q = optimizer::scan_qual(q, cat, ps);
    if instr.is_some() && target.rows.is_none() {
        // EXPLAIN ANALYZE: as a plan, which counts
        let mut plan = scan_plan(cat, t, Some(&q), ps);
        let n = t.columns.len();
        let mut reads = false;
        q.visit(&mut |x| reads |= matches!(x, BExpr::Ctid));
        if reads && let crate::plan::Plan::Filter { input, qual } = &mut plan {
            let at = match t.pk_columns().as_deref() {
                Some([k, ..]) => *k,
                _ => {
                    if let crate::plan::Plan::SeqScan { table, .. } | crate::plan::Plan::IndexScan { table, .. } = &mut **input {
                        table.insert(0, crate::catalog::KEYED);
                    }
                    n
                }
            };
            *qual = key_column(qual, at);
        }
        return crate::cursors::each_with_key(plan, &ctx, &mut |k, mut r| {
            r.truncate(n);
            found(k, r, &|r| crate::exec::holds(&q, r, &ctx, None))
        });
    }
    // UPDATE/DELETE ... WHERE <indexed columns>: visit only the matching key ranges
    let choice = optimizer::best_index(cat, t, &q, ps);
    let mut fits = |k: Vec<Datum>, r: Row| -> PgResult<()> {
        if let [k] = k.as_slice() {
            ctx.ctid.replace(k.clone());
        }
        if crate::exec::holds(&q, &r, &ctx, None)? { found(k, r, &|r| crate::exec::holds(&q, r, &ctx, None)) } else { Ok(()) }
    };
    let rows = match choice {
        None => return all(&mut fits),
        Some(ch) => {
            if let ([r], None) = (&ch.ranges[..], &ch.tree)
                && storage.leaves(t.oid).1 > AT_ONCE
            {
                // (the same, in pieces)
                let Some(kr) = crate::exec::eval_range(r, &ctx, None)? else { return Ok(()) };
                return each_by_index(storage, txn, cat, t, &ch.index, kr, &mut fits);
            }
            let mut seen = BTreeSet::new();
            let mut out = Vec::new();
            if let Some(tree) = &ch.tree {
                let found = crate::exec::eval_bitmap(&tree.root, &ctx, None)?;
                out = rows_by_bitmap(storage, txn, cat, t, &found, None)?.0;
            }
            for r in &ch.ranges {
                if let Some(kr) = crate::exec::eval_range(r, &ctx, None)? {
                    let found = rows_by_index(storage, txn, cat, t, &ch.index, &kr, None)?;
                    crate::stats::by_index(index_oid(t, &ch.index), found.len());
                    for (k, row) in found {
                        if seen.insert(KeyVec(k.clone())) {
                            out.push((k, row));
                        }
                    }
                }
            }
            out
        }
    };
    rows.into_iter().try_for_each(|(k, r)| fits(k, r))
}

#[allow(clippy::too_many_arguments)]
fn update(storage: &Storage, txn: &Txn, cat: &Catalog, info: &SessionInfo, u: &UpdateStmt, params: &[Datum], param_types: &[Option<DataType>], ps: &Settings, ri: &mut crate::ri::RiState) -> PgResult<ExecResult> {
    // setTargetTable(): at the relation
    let rel = TargetRel::open(cat, &u.table).map_err(|e| crate::analyze::errpos(e, u.table_loc.get()))?;
    let mut items = update_items(&rel, u)?;
    let set: Vec<usize> = items.iter().map(|x| x.column).collect();
    let mut target = crate::rewrite::resolve(cat, info, rel, Command::Update, &mut items)?;
    secure(cat, info, &mut target, Access::Update, param_types, || Statement::Update(u.clone()))?;
    let table_column = |ci: usize| items[set.iter().position(|&x| x == ci).expect("listed above")].column;
    let t = target.table;
    let updated: Vec<usize> = items.iter().map(|x| x.column).collect();
    let fire = Firing::new(storage, txn, cat, info, t, &updated);
    let hidden = before_statement(storage, txn, cat, info, &fire, &[Op::Update], param_types, &u.with, || Statement::Update(u.clone()))?;
    view_rows(storage, txn, cat, info, &mut target)?;
    target.with_family(cat, info, u.only)?;
    let cursor = match crate::cursors::named(&u.where_clause) {
        Some(c) => Some(crate::cursors::find(storage, txn, cat, info, &mut target, matches!(rel, TargetRel::View(_)), c, params)?),
        None => None,
    };
    let by_row = fire.as_ref().filter(|f| target.instead || f.by_row(Op::Update));
    let family = target.family.is_some();
    if !family && !target.instead {
        crate::publication::check_identity(cat, t, true)?;
    }
    let where_clause = if cursor.is_some() { &None } else { &u.where_clause };
    let (places, family_width) = if family { family_rows(true, storage, txn, cat, info, &rel, &target, u.alias.as_deref(), &u.with, &u.from, where_clause, params, param_types, ps)? } else { (vec![], 0) };
    // rows of one table: with BEFORE ROW triggers, each goes all the way
    // before the next one is looked at, and is locked first
    // (GetTupleForTrigger())
    let plain = !family && !target.instead && u.from.is_empty();
    let latest = plain && txn.rechecks(by_row.is_some());
    if !plain {
        txn.cannot_recheck();
    }
    // ExecUpdateLockMode()
    let lock = latest.then(|| if t.key_columns().iter().any(|c| updated.contains(c)) { LockStrength::Update } else { LockStrength::NoKeyUpdate });
    let forgets = plain && cursor.is_none() && forgets_rows(cat, &target, &fire, &u.with, &u.from, !u.returning.is_empty()) && keys_stay(t, &updated);
    if forgets {
        // (errors in WHERE come first)
        target_qual(&mut dml_binder(cat, info, param_types, &u.with)?, &rel, &target, u.alias.as_deref(), &u.where_clause)?;
    }
    let found = if family || forgets || (plain && by_row.is_some()) { Found { rows: vec![], list: vec![], list_width: family_width } } else { find_rows(storage, txn, cat, info, &rel, &target, u.alias.as_deref(), &u.with, &u.from, where_clause, params, param_types, ps, lock)? };
    let targets = &found.rows;
    let mut b = dml_binder(cat, info, param_types, &u.with)?;
    rel.push_scope(&mut b, u.alias.as_deref());
    if !u.from.is_empty() {
        b.bind_dml_from(&u.from)?;
    }
    let assigns: Vec<(usize, SetTo)> = crate::conflict::bind_set(&mut b, &rel, u)?
        .into_iter()
        .map(|(ci, to)| {
            (table_column(ci), match to {
                SetTo::Expr(e) if u.from.is_empty() => SetTo::Expr(target.on_table(e)),
                SetTo::Expr(e) => SetTo::Expr(target.on_join(e, 0, found.list_width)),
                d => d,
            })
        })
        .collect();
    crate::conflict::check_identity(t, &assigns)?;
    let mut returning = Returning::new(cat, info, &rel, &target, u.alias.as_deref(), &u.returning, param_types, false, &u.with, &u.from)?;
    if returning.each {
        storage.hide_from_here(txn);
    }
    let src = TxnRows { storage, txn, catalog: cat };
    let ctx = ExecCtx::new(cat, &src, params, info);
    if family {
        use crate::family::{Change, Done, Family};
        let fam = Family::new(storage, txn, cat, info, t, updated);
        // what each row becomes, before anything is written
        let mut wanted = Vec::with_capacity(places.len());
        for (p, old, list) in places {
            ctx.tableoid.set(p.oid);
            let mut from = old.clone();
            from.extend(list.iter().cloned());
            let mut set = Vec::with_capacity(assigns.len());
            for (ci, e) in &assigns {
                set.push((*ci, match e {
                    SetTo::Expr(e) => eval(e, &from, &ctx, None)?,
                    SetTo::Default => eval_default(&src, cat, t, *ci, info)?,
                }));
            }
            wanted.push((p, old, list, set));
        }
        let mut done = Done::default();
        let (mut changes, mut lists, mut written): (Vec<Change>, Vec<Row>, Vec<bool>) = Default::default();
        // rows of a table with BEFORE ROW triggers are written one by one
        let mut at_once = false;
        for (p, old, list, set) in wanted {
            let leaf = fam.leaf(p.oid)?;
            let old = fam.stored(&leaf, &p.key, &old)?;
            let mut new = old.clone();
            for (ci, d) in set {
                new[leaf.map.as_ref().map_or(ci, |m| m[ci])] = d;
            }
            at_once |= leaf.by_row(Op::Update);
            let c = fam.before_update(leaf, p.key, old, new, &target, &ctx)?;
            if matches!(c, Change::None) {
                continue;
            }
            at_once |= matches!(&c, Change::Moved { leaf, to, .. } if leaf.by_row(Op::Delete) || to.by_row(Op::Insert));
            changes.push(c);
            lists.push(list);
            if at_once || returning.each {
                let k = written.len();
                written.extend(fam.write_updates(&changes[k..], &mut done)?);
            }
            if returning.each && written.last() == Some(&true)
                && let (Some((oid, old, new)), Some(l)) = (changes.last().and_then(Change::as_root), lists.last())
            {
                let row = new.iter().chain(l).cloned().collect();
                returning.row(&ctx, oid, &row, (Some(&old), Some(&new)))?;
            }
        }
        let rows: Vec<(u32, Row, Row)> = if u.returning.is_empty() || returning.each { vec![] } else { changes.iter().filter_map(Change::as_root).collect() };
        let new_rows: Vec<Row> = rows.iter().zip(&lists).map(|(r, l)| r.2.iter().chain(l).cloned().collect()).collect();
        returning.all(&ctx, &new_rows, &|k| (Some(&rows[k].1), Some(&rows[k].2)), &|k| rows[k].0);
        let k = written.len();
        written.extend(fam.write_updates(&changes[k..], &mut done)?);
        let n = written.iter().filter(|w| **w).count();
        fam.after(ri, done, vec![Op::Update])?;
        storage.hide_as_before(txn, hidden);
        return returning.result(&written, format!("UPDATE {n}"));
    }
    let checks = crate::ri::compile_checks(cat, info, t)?;
    if forgets {
        // all rows, before the first one is written: what they were, what
        // they become, and their keys
        let mut out = crate::spill::Store::new(ctx.memory().0);
        let width = t.columns.len();
        let mut b = dml_binder(cat, info, param_types, &u.with)?;
        each_match(storage, txn, cat, info, &rel, &target, u.alias.as_deref(), &u.where_clause, params, &mut b, ps, lock, &mut |key, mut old| {
            let mut row = old.clone();
            for (ci, e) in &assigns {
                row[*ci] = match e {
                    SetTo::Expr(e) => eval(e, &old, &ctx, None)?,
                    SetTo::Default => eval_default(&src, cat, t, *ci, info)?,
                };
            }
            checks.compute(&mut row, &ctx)?;
            crate::policy::run_checks(&target.policies, t, &row, &ctx)?;
            check_not_null(t, &row)?;
            checks.complete(t, &mut row, &ctx)?;
            target.check_new_row(&row, &ctx)?;
            old.append(&mut row);
            old.extend(key);
            out.push(old)
        })?;
        let (mut rows, mut n) = (out.into_reader()?, 0);
        loop {
            let mut batch = Vec::new();
            while batch.len() < BUFFERED
                && let Some(mut old) = rows.next()?
            {
                let key = old.split_off(2 * width);
                let new = old.split_off(width);
                batch.push((key, old, new));
            }
            if batch.is_empty() {
                break;
            }
            n += txn.writing(latest, || write_update(storage, txn, (cat, info), t, &batch, &mut Vec::new()))?.len();
        }
        after_statement(&mut RiCtx::new(storage, txn, cat, info, ri), t, Batch { table: t.name.clone(), events: vec![], ops: vec![Op::Update], updated, statement: false })?;
        storage.hide_as_before(txn, hidden);
        return Ok(ExecResult::command(format!("UPDATE {n}")));
    }
    let changed = |old: &Row, from: &Row| -> PgResult<Row> {
        let mut row = old.clone();
        for (ci, e) in &assigns {
            row[*ci] = match e {
                SetTo::Expr(e) => eval(e, from, &ctx, None)?,
                SetTo::Default => eval_default(&src, cat, t, *ci, info)?,
            };
        }
        Ok(row)
    };
    if let Some(f) = by_row {
        // each row is written before the triggers of the next one
        let check = |row: &mut Row| {
            target.complete(&target.policies, &checks, t, row, &|r| r.clone(), &ctx)?;
            target.check_new_row(row, &ctx)
        };
        let mut done: Vec<(usize, Row, Row)> = vec![];
        if plain {
            let mut b = dml_binder(cat, info, param_types, &u.with)?;
            each_match(storage, txn, cat, info, &rel, &target, u.alias.as_deref(), where_clause, params, &mut b, ps, lock, &mut |key, old| {
                let new = changed(&old, &old)?;
                let at = cursor.as_ref().map(|c| (c, key.clone()));
                for (o, r) in update_rows(storage, txn, (cat, info), t, Some(f), vec![(key, old, new)], &check, latest, &mut vec![])? {
                    if let Some((c, k)) = &at {
                        crate::cursors::moved(info, c, t, k, &r)?;
                    }
                    returning.row(&ctx, t.oid, &r, (Some(&o), Some(&r)))?;
                    done.push((0, o, r));
                }
                Ok(())
            })?;
        }
        let changes = targets.iter().enumerate().map(|(n, (_, old))| changed(old, &found.joined(n, old.clone()))).collect::<PgResult<Vec<Row>>>()?;
        for (n, ((key, old), new)) in targets.iter().zip(changes).enumerate() {
            let now = if target.instead {
                f.row(TriggerTiming::InsteadOf, Op::Update, Some(old), Some(&new))?.map(|r| (old.clone(), r)).into_iter().collect()
            } else {
                update_rows(storage, txn, (cat, info), t, Some(f), vec![(key.clone(), old.clone(), new)], &check, false, &mut vec![])?
            };
            for (o, r) in now {
                returning.row(&ctx, t.oid, &found.joined(n, r.clone()), (Some(&o), Some(&r)))?;
                done.push((n, o, r));
            }
        }
        let n = done.len();
        let events = if target.instead { vec![] } else { done.into_iter().map(|(_, o, r)| Event::Update(o, r)).collect() };
        after_statement(&mut RiCtx::new(storage, txn, cat, info, ri), t, Batch { table: t.name.clone(), events, ops: vec![Op::Update], updated, statement: false })?;
        storage.hide_as_before(txn, hidden);
        return returning.result(&[], format!("UPDATE {n}"));
    }
    let mut changes: Vec<(Vec<Datum>, Row)> = Vec::with_capacity(targets.len());
    for (n, (key, old)) in targets.iter().enumerate() {
        let mut row = if u.from.is_empty() { changed(old, old)? } else { changed(old, &found.joined(n, old.clone()))? };
        checks.compute(&mut row, &ctx)?;
        crate::policy::run_checks(&target.policies, t, &row, &ctx)?;
        check_not_null(t, &row)?;
        changes.push((key.clone(), row));
    }
    for (_, row) in &mut changes {
        checks.complete(t, row, &ctx)?;
        target.check_new_row(row, &ctx)?;
    }
    let new_rows: Vec<Row> = if u.returning.is_empty() || returning.each { vec![] } else { changes.iter().enumerate().map(|(i, (_, r))| found.joined(i, r.clone())).collect() };
    returning.all(&ctx, &new_rows, &|k| (Some(&targets[k].1), Some(&changes[k].1)), &|_| t.oid);
    let triples: Vec<(Vec<Datum>, Row, Row)> = changes.into_iter().zip(targets).map(|((k, new), (_, old))| (k, old.clone(), new)).collect();
    let mut written = Vec::new();
    let pairs = if returning.each {
        let mut pairs = vec![];
        for (k, c) in triples.iter().enumerate() {
            let now = txn.writing(latest, || write_update(storage, txn, (cat, info), t, std::slice::from_ref(c), &mut written))?;
            for (o, r) in &now {
                returning.row(&ctx, t.oid, &found.joined(k, r.clone()), (Some(o), Some(r)))?;
            }
            pairs.extend(now);
        }
        pairs
    } else {
        txn.writing(latest, || write_update(storage, txn, (cat, info), t, &triples, &mut written))?
    };
    let n = pairs.len();
    if let Some(c) = &cursor {
        triples.iter().try_for_each(|(k, _, new)| crate::cursors::moved(info, c, t, k, new))?;
    }
    after_statement(&mut RiCtx::new(storage, txn, cat, info, ri), t, Batch { table: t.name.clone(), events: pairs.into_iter().map(|(o, n)| Event::Update(o, n)).collect(), ops: vec![Op::Update], updated, statement: false })?;
    storage.hide_as_before(txn, hidden);
    returning.result(&written, format!("UPDATE {n}"))
}

/// ExecUpdate()'s writes for rows that passed their constraints: (tree
/// key, old row, new row); the rows actually updated
/// TM_SelfModified, by a function that the statement called
pub(crate) fn not_modified_by_call(storage: &Storage, txn: &Txn, t: &Table, key: &[Datum], what: &str) -> PgResult<()> {
    if storage.called_change(txn, t.oid, key)? {
        return Err(PgError::new("27000", format!("tuple to be {what} was already modified by an operation triggered by the current command"))
            .with_hint("Consider using an AFTER trigger instead of a BEFORE trigger to propagate changes to other rows."));
    }
    Ok(())
}

pub(crate) fn write_update(storage: &Storage, txn: &Txn, by: By, t: &Table, changes: &[(Vec<Datum>, Row, Row)], written: &mut Vec<bool>) -> PgResult<Vec<(Row, Row)>> {
    for (k, ..) in changes {
        not_modified_by_call(storage, txn, t, k, "updated")?;
    }
    let new_rows: Vec<Row> = changes.iter().map(|(_, _, r)| r.clone()).collect();
    let removed: BTreeSet<KeyVec> = changes.iter().map(|(k, _, _)| KeyVec(k.clone())).collect();
    check_secondary_unique(storage, txn, t, &removed, &new_rows)?;

    // Rows whose primary key changes are deleted first and re-inserted
    // afterwards, so the result only has to be unique as a whole.
    // Index entries follow the same two phases: all old entries go first,
    // then the new ones are added (with uniqueness checks).
    let mut pen = Pen::new(storage, txn, by, t);
    let mut moved = Vec::new();
    let mut in_place = Vec::new();
    for (n, (key, old, row)) in changes.iter().enumerate() {
        let new_key = match t.pk_columns() {
            Some(cols) => cols.iter().map(|&i| row[i].clone()).collect::<Vec<_>>(),
            None => key.clone(),
        };
        if KeyVec(new_key.clone()) == KeyVec(key.clone()) {
            pen.change(key, WriteMode::Update, Some(row))?;
            let changed = changed_indexes(storage, txn, by, t, old, row);
            for (k, (before, after)) in pen.first(changed)? {
                let i = &t.indexes[k];
                if i.method() == crate::opclasscmds::GIN {
                    // (only the keys that go, and those that come)
                    let all = |v: Option<Vec<Datum>>| v.map_or(Ok(vec![]), |v| gin_entries(by, t, i, &v, key));
                    let both = all(before).and_then(|b| Ok((b, all(after)?)));
                    let (before, after) = pen.first(both)?;
                    for e in crate::gin::without(&before, &after) {
                        pen.entry(i, e.clone(), None)?;
                    }
                    for e in crate::gin::without(&after, &before) {
                        pen.entry(i, e.clone(), Some(vec![]))?;
                    }
                    continue;
                }
                if let Some(vals) = before.filter(|_| i.method() != crate::brin::BRIN) {
                    pen.entry(i, index_entry(i, vals, key), None)?;
                }
                in_place.extend(after.map(|vals| (n, k, vals)));
            }
        } else {
            pen.change(key, WriteMode::Move, None)?;
            pen.remove_entries(key, old)?;
            moved.push((n, new_key));
        }
    }
    let there = pen.end()?;
    // (row by row, or index by index within one)
    for (n, k, vals) in in_place.into_iter().filter(|x| there[x.0]) {
        pen.add_entry(&t.indexes[k], &changes[n].0, vals, &changes[n].2)?;
    }
    for (n, key) in moved.iter().filter(|x| there[x.0]) {
        pen.insert(key, &changes[*n].2)?;
        pen.add_entries(key, &changes[*n].2)?;
    }
    pen.end()?;
    let done: Vec<(Row, Row)> = changes.iter().zip(&there).filter(|x| *x.1).map(|((_, old, new), _)| (old.clone(), new.clone())).collect();
    written.extend(there);
    crate::stats::count(t.oid, |c| c.updated += done.len() as i64);
    Ok(done)
}

/// The column's default is its own sequence's nextval() (serial, identity)
fn seq_default(c: &crate::catalog::Column) -> bool {
    c.serial || c.identity.is_some()
}

/// contain_volatile_functions() of a column's default: serial's nextval(),
/// or a volatile function
fn default_is_volatile(c: &crate::catalog::Column) -> bool {
    if seq_default(c) {
        return true;
    }
    let Some(d) = c.default.as_ref().filter(|_| c.generated.is_none()) else { return false };
    let mut v = false;
    crate::analyze::walk_expr(d, &mut |x| {
        if let Expr::Func { name, .. } = x {
            let n = name.strip_prefix("pg_catalog.").unwrap_or(name);
            if crate::pgcat::procs_named(n).iter().any(|p| p.volatile == 'v') {
                v = true;
            }
        }
    });
    v
}

/// errcode_for_file_access() and %m, with the hint for missing or
/// unreadable files
fn file_error(e: &std::io::Error, what: String, hint: &str) -> PgError {
    let (code, hinted) = match e.kind() {
        std::io::ErrorKind::NotFound => ("58P01", true),
        std::io::ErrorKind::PermissionDenied => ("42501", true),
        _ => ("58030", false),
    };
    let err = PgError::new(code, format!("{what}: {}", io_message(e)));
    if hinted { err.with_hint(hint) } else { err }
}

/// wait_result_to_str()
#[cfg(unix)]
fn wait_result(status: std::process::ExitStatus) -> String {
    use std::os::unix::process::ExitStatusExt;
    match (status.code(), status.signal()) {
        (Some(c), _) => format!("child process exited with exit code {c}"),
        (None, Some(sig)) => format!("child process was terminated by signal {sig}"),
        _ => "child process exited with unrecognized status".into(),
    }
}

#[cfg(not(unix))]
fn wait_result(status: std::process::ExitStatus) -> String {
    match status.code() {
        Some(c) => format!("child process exited with exit code {c}"),
        None => "child process exited with unrecognized status".into(),
    }
}

/// COPY ... TO PROGRAM: the data goes to the command's standard input
fn program_write(cmd: &str, data: &[u8]) -> PgResult<()> {
    use std::io::Write;
    let mut child = crate::platform::shell(cmd)
        .stdin(std::process::Stdio::piped())
        .spawn()
        .map_err(|e| PgError::new("58030", format!("could not execute command \"{cmd}\": {}", io_message(&e))))?;
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(data);
    }
    let status = child.wait().map_err(|e| PgError::new("58030", format!("could not close pipe to external command: {}", io_message(&e))))?;
    if !status.success() {
        return Err(PgError::new("38000", format!("program \"{cmd}\" failed")).with_detail(wait_result(status)));
    }
    Ok(())
}

/// COPY ... FROM PROGRAM: the command's standard output
fn program_read(cmd: &str) -> PgResult<Vec<u8>> {
    let out = crate::platform::shell(cmd)
        .stdin(std::process::Stdio::null())
        .output()
        .map_err(|e| PgError::new("58030", format!("could not execute command \"{cmd}\": {}", io_message(&e))))?;
    if !out.status.success() {
        return Err(PgError::new("38000", format!("program \"{cmd}\" failed")).with_detail(wait_result(out.status)));
    }
    Ok(out.stdout)
}

/// strerror() for file errors
pub(crate) fn io_message(e: &std::io::Error) -> String {
    match e.kind() {
        std::io::ErrorKind::NotFound => "No such file or directory".into(),
        std::io::ErrorKind::PermissionDenied => "Permission denied".into(),
        _ => {
            let s = e.to_string();
            s.split(" (os error").next().unwrap_or(&s).to_string()
        }
    }
}

/// CopyFrom(): parse the data, then build, check and insert each row;
/// errors name the line (CopyFromErrorCallback)
fn copy_from(storage: &Storage, txn: &Txn, cat: &Catalog, info: &SessionInfo, st: &CopyStmt, data: &[u8], ri: &mut crate::ri::RiState) -> PgResult<ExecResult> {
    let name = st.table.as_ref().unwrap();
    let view = cat.views.get(name).map(|v| v.target.clone().filter(|_| crate::trigger::of(cat, v.oid).iter().any(|t| t.def.timing == TriggerTiming::InsteadOf && t.def.insert)).ok_or_else(|| copy_to_view(name))).transpose()?;
    let t = match &view {
        Some(t) => t,
        None => cat.tables.get(name).ok_or_else(|| cat.missing(name))?,
    };
    crate::foreign::check_reachable(cat, t)?;
    if t.matview.is_some() {
        return pg_err!(code::WRONG_OBJECT_TYPE, "cannot copy to materialized view \"{}\"", names::bare(name));
    }
    if view.is_none() && crate::policy::enabled(cat, info, None, t, false)? {
        return Err(PgError::new(code::FEATURE_NOT_SUPPORTED, "COPY FROM not supported with row-level security").with_hint("Use INSERT statements instead."));
    }
    let target = crate::rewrite::resolve(cat, info, TargetRel::Table(t), Command::Insert, &mut vec![])?;
    let o = crate::copy::process_options(&st.options, true)?;
    let cols = crate::copy::attnums(t, &st.columns)?;
    let mut notices = Vec::new();
    let (rows, _) = crate::copy::parse_rows(data, &o, t, &cols, cat, info, &mut notices)?;
    let where_e = match &st.where_clause {
        Some(w) => Some(crate::copy::bind_where(cat, info, t, w)?),
        None => None,
    };
    let checks = crate::ri::compile_checks(cat, info, t)?;
    // CopyFrom() buffers rows for table_multi_insert() unless a default it
    // fills in is volatile; index (unique) errors of buffered rows come
    // when the buffer is flushed, and name only the line number
    let volatile_defaults = (0..t.columns.len()).any(|c| !cols.contains(&c) && default_is_volatile(&t.columns[c]));
    let fire = Firing::new(storage, txn, cat, info, t, &[]);
    let by_row = fire.as_ref().filter(|f| view.is_some() || f.by_row(Op::Insert));
    let multi = !volatile_defaults && by_row.is_none();
    let hidden = storage.hide_from_here(txn);
    if let Some(f) = &fire {
        f.statement(TriggerTiming::Before, Op::Insert, &Changed::default())?;
    }
    // the rows of a partitioned table go to its partitions
    let fam = (view.is_none() && t.partitioned()).then(|| crate::family::Family::new(storage, txn, cat, info, t, vec![]));
    let mut done = crate::family::Done::default();
    let mut moved = 0;
    let mut inserted: Vec<Row> = Vec::new();
    let mut buffer: Vec<(u64, Row)> = Vec::new();
    let mut buffered_bytes = 0usize;
    let flush = |storage: &Storage, txn: &Txn, buffer: &mut Vec<(u64, Row)>, inserted: &mut Vec<Row>| -> PgResult<()> {
        for (lineno, row) in buffer.drain(..) {
            let r = (|| -> PgResult<()> {
                check_secondary_unique(storage, txn, t, &BTreeSet::new(), std::slice::from_ref(&row))?;
                let key = tree_key(storage, t, &row);
                insert_row(storage, txn, t, &key, &row)?;
                crate::stats::count(t.oid, |c| c.inserted += 1);
                add_index_entries(storage, txn, (cat, info), t, &key, &row)
            })();
            match r {
                Ok(()) => inserted.push(row),
                Err(e) if e.sqlstate == WAIT_SQLSTATE => return Err(e),
                Err(e) => return Err(crate::copy::add_context(e, format!("COPY {}, line {lineno}", names::bare(&t.name)))),
            }
        }
        Ok(())
    };
    for pr in &rows {
        let r = (|| -> PgResult<Option<Row>> {
            let mut row: Row = vec![Datum::Null; t.columns.len()];
            let mut provided = vec![false; t.columns.len()];
            for (k, &c) in cols.iter().enumerate() {
                if pr.defaults[k] {
                    continue;
                }
                row[c] = pr.values[k].clone().unwrap_or(Datum::Null);
                provided[c] = true;
            }
            for serial_pass in [false, true] {
                for ci in 0..t.columns.len() {
                    if !provided[ci] && seq_default(&t.columns[ci]) == serial_pass {
                        row[ci] = eval_default(&TxnRows { storage, txn, catalog: cat }, cat, t, ci, info)?;
                    }
                }
            }
            {
                let src = TxnRows { storage, txn, catalog: cat };
                let ctx = ExecCtx::new(cat, &src, &[], info);
                if let Some(w) = &where_e
                    && !crate::copy::where_passes(w, &row, &ctx)? {
                        return Ok(None);
                    }
                if let Some(f) = by_row {
                    let timing = if view.is_some() { TriggerTiming::InsteadOf } else { TriggerTiming::Before };
                    match f.row(timing, Op::Insert, None, Some(&row))? {
                        Some(r) => row = r,
                        None => return Ok(None),
                    }
                    if view.is_some() {
                        return Ok(Some(row));
                    }
                }
                if let Some(fam) = &fam {
                    let (leaf, row) = fam.route(&row, &ctx)?;
                    let Some(row) = fam.before_insert(&leaf, row, &target, false, &ctx)? else { return Ok(None) };
                    write_insert(storage, txn, (cat, info), leaf.t, std::slice::from_ref(&row)).map_err(|e| {
                        // (the line only, for a row that would be buffered)
                        if leaf.by_row(Op::Insert) || volatile_defaults || e.sqlstate == WAIT_SQLSTATE { e } else { crate::copy::add_context(e, format!("COPY {}, line {}", names::bare(&t.name), pr.lineno)) }
                    })?;
                    done.add(leaf.t.oid, Event::Insert(row));
                    moved += 1;
                    return Ok(None);
                }
                checks.complete(t, &mut row, &ctx)?;
            }
            if multi {
                return Ok(Some(row));
            }
            check_secondary_unique(storage, txn, t, &BTreeSet::new(), std::slice::from_ref(&row))?;
            let key = tree_key(storage, t, &row);
            insert_row(storage, txn, t, &key, &row)?;
            crate::stats::count(t.oid, |c| c.inserted += 1);
            add_index_entries(storage, txn, (cat, info), t, &key, &row)?;
            Ok(Some(row))
        })();
        match r {
            Ok(Some(row)) if multi => {
                buffered_bytes += pr.line.len() + 24;
                buffer.push((pr.lineno, row));
                // MAX_BUFFERED_TUPLES / MAX_BUFFERED_BYTES
                if buffer.len() >= 1000 || buffered_bytes >= 65535 {
                    flush(storage, txn, &mut buffer, &mut inserted)?;
                    buffered_bytes = 0;
                }
            }
            Ok(Some(row)) => inserted.push(row),
            Ok(None) => {}
            Err(e) if e.sqlstate == WAIT_SQLSTATE || fam.is_some() && e.context.as_ref().is_some_and(|c| c.starts_with("COPY ")) => return Err(e),
            Err(e) => return Err(crate::copy::add_context(e, crate::copy::row_context(t, pr))),
        }
    }
    flush(storage, txn, &mut buffer, &mut inserted)?;
    if let Some(fam) = &fam {
        fam.after(ri, done, vec![Op::Insert])?;
        storage.hide_as_before(txn, hidden);
        let mut r = ExecResult::command(format!("COPY {moved}"));
        r.notices = notices;
        return Ok(r);
    }
    let n = inserted.len();
    let events = if view.is_some() { vec![] } else { inserted.into_iter().map(Event::Insert).collect() };
    after_statement(&mut RiCtx::new(storage, txn, cat, info, ri), t, Batch { table: t.name.clone(), events, ops: vec![Op::Insert], updated: vec![], statement: false })?;
    storage.hide_as_before(txn, hidden);
    let mut r = ExecResult::command(format!("COPY {n}"));
    r.notices = notices;
    Ok(r)
}

/// ExecDelete()'s writes: the rows actually deleted; `written` says which
pub(crate) fn write_delete(storage: &Storage, txn: &Txn, by: By, t: &Table, targets: Vec<(Vec<Datum>, Row)>, written: &mut Vec<bool>) -> PgResult<Vec<Row>> {
    write_removal(storage, txn, by, t, targets, WriteMode::Delete, written)
}

/// The same; WriteMode::Move for rows that go on in another partition: a
/// statement that was waiting for one of them runs again and finds it there
pub(crate) fn write_removal(storage: &Storage, txn: &Txn, by: By, t: &Table, targets: Vec<(Vec<Datum>, Row)>, mode: WriteMode, written: &mut Vec<bool>) -> PgResult<Vec<Row>> {
    let mut deleted = Vec::new();
    for (k, _) in &targets {
        not_modified_by_call(storage, txn, t, k, "deleted")?;
    }
    let mut pen = Pen::new(storage, txn, by, t);
    for (key, row) in &targets {
        pen.change(key, mode, None)?;
        pen.remove_entries(key, row)?;
    }
    for ((_, row), there) in targets.into_iter().zip(pen.end()?) {
        written.push(there);
        if there {
            deleted.push(row);
        }
    }
    crate::stats::count(t.oid, |c| c.deleted += deleted.len() as i64);
    Ok(deleted)
}

#[allow(clippy::too_many_arguments)]
fn delete(storage: &Storage, txn: &Txn, cat: &Catalog, info: &SessionInfo, d: &DeleteStmt, params: &[Datum], param_types: &[Option<DataType>], ps: &Settings, ri: &mut crate::ri::RiState) -> PgResult<ExecResult> {
    // setTargetTable(): at the relation
    let rel = TargetRel::open(cat, &d.table).map_err(|e| crate::analyze::errpos(e, d.table_loc.get()))?;
    let mut target = crate::rewrite::resolve(cat, info, rel, Command::Delete, &mut vec![])?;
    secure(cat, info, &mut target, Access::Delete, param_types, || Statement::Delete(d.clone()))?;
    let t = target.table;
    let fire = Firing::new(storage, txn, cat, info, t, &[]);
    let hidden = before_statement(storage, txn, cat, info, &fire, &[Op::Delete], param_types, &d.with, || Statement::Delete(d.clone()))?;
    view_rows(storage, txn, cat, info, &mut target)?;
    target.with_family(cat, info, d.only)?;
    let mut where_clause = &d.where_clause;
    if let Some(c) = crate::cursors::named(where_clause) {
        crate::cursors::find(storage, txn, cat, info, &mut target, matches!(rel, TargetRel::View(_)), c, params)?;
        where_clause = &None;
    }
    let mut returning = Returning::new(cat, info, &rel, &target, d.alias.as_deref(), &d.returning, param_types, false, &d.with, &d.using)?;
    if returning.each {
        storage.hide_from_here(txn);
    }
    let src = TxnRows { storage, txn, catalog: cat };
    let ctx = ExecCtx::new(cat, &src, params, info);
    let plain = target.family.is_none() && !target.instead && d.using.is_empty();
    if !plain {
        txn.cannot_recheck();
    }
    if target.family.is_some() {
        use crate::family::{Done, Family};
        let fam = Family::new(storage, txn, cat, info, t, vec![]);
        let (places, _) = family_rows(false, storage, txn, cat, info, &rel, &target, d.alias.as_deref(), &d.with, &d.using, where_clause, params, param_types, ps)?;
        let old_rows: Vec<Row> = if d.returning.is_empty() || returning.each { vec![] } else { places.iter().map(|(_, r, l)| r.iter().chain(l).cloned().collect()).collect() };
        returning.all(&ctx, &old_rows, &|k| (Some(&places[k].1), None), &|k| places[k].0.oid);
        let (mut done, mut written) = (Done::default(), Vec::new());
        for (p, shown, list) in places {
            let leaf = fam.leaf(p.oid)?;
            let old = fam.stored(&leaf, &p.key, &shown)?;
            for gone in delete_rows(storage, txn, (cat, info), leaf.t, leaf.fire.as_ref(), vec![(p.key, old)], false, &mut written)? {
                done.add(leaf.t.oid, Event::Delete(gone));
                if returning.each {
                    let row = shown.iter().chain(&list).cloned().collect();
                    returning.row(&ctx, leaf.t.oid, &row, (Some(&shown), None))?;
                }
            }
        }
        let n = written.iter().filter(|w| **w).count();
        fam.after(ri, done, vec![Op::Delete])?;
        storage.hide_as_before(txn, hidden);
        return returning.result(&written, format!("DELETE {n}"));
    }
    if !target.instead {
        crate::publication::check_identity(cat, t, false)?;
    }
    let by_row = fire.as_ref().filter(|f| plain && f.by_row(Op::Delete));
    let latest = plain && txn.rechecks(by_row.is_some());
    let lock = latest.then_some(LockStrength::Update);
    // (not with a cursor: then the target has its row)
    if plain && forgets_rows(cat, &target, &fire, &d.with, &d.using, !d.returning.is_empty()) {
        let mut out = crate::spill::Store::new(ctx.memory().0);
        let width = t.columns.len();
        let mut b = dml_binder(cat, info, param_types, &d.with)?;
        each_match(storage, txn, cat, info, &rel, &target, d.alias.as_deref(), where_clause, params, &mut b, ps, lock, &mut |key, mut row| {
            row.extend(key);
            out.push(row)
        })?;
        let (mut rows, mut n) = (out.into_reader()?, 0);
        loop {
            let mut batch = Vec::new();
            while batch.len() < BUFFERED
                && let Some(mut row) = rows.next()?
            {
                let key = row.split_off(width);
                batch.push((key, row));
            }
            if batch.is_empty() {
                break;
            }
            n += txn.writing(latest, || write_delete(storage, txn, (cat, info), t, batch, &mut Vec::new()))?.len();
        }
        after_statement(&mut RiCtx::new(storage, txn, cat, info, ri), t, Batch { table: t.name.clone(), events: vec![], ops: vec![Op::Delete], updated: vec![], statement: false })?;
        storage.hide_as_before(txn, hidden);
        return Ok(ExecResult::command(format!("DELETE {n}")));
    }
    let mut written = Vec::new();
    let mut deleted = vec![];
    let mut found = Found { rows: vec![], list: vec![], list_width: 0 };
    if by_row.is_some() {
        // (as in update())
        let mut b = dml_binder(cat, info, param_types, &d.with)?;
        each_match(storage, txn, cat, info, &rel, &target, d.alias.as_deref(), where_clause, params, &mut b, ps, lock, &mut |key, old| {
            for gone in delete_rows(storage, txn, (cat, info), t, by_row, vec![(key, old)], latest, &mut written)? {
                returning.row(&ctx, t.oid, &gone, (Some(&gone), None))?;
                deleted.push(gone);
            }
            Ok(())
        })?;
    } else {
        found = find_rows(storage, txn, cat, info, &rel, &target, d.alias.as_deref(), &d.with, &d.using, where_clause, params, param_types, ps, lock)?;
    }
    let old_rows: Vec<Row> = if d.returning.is_empty() || returning.each { vec![] } else { found.rows.iter().enumerate().map(|(i, (_, r))| found.joined(i, r.clone())).collect() };
    returning.all(&ctx, &old_rows, &|k| (Some(&found.rows[k].1), None), &|_| t.oid);
    match &fire {
        // (they are gone, and returned)
        _ if by_row.is_some() => written.clear(),
        f if returning.each => {
            for (k, (key, old)) in found.rows.iter().enumerate() {
                let gone = match f {
                    Some(f) if target.instead => f.row(TriggerTiming::InsteadOf, Op::Delete, Some(old), None)?.into_iter().collect(),
                    f => delete_rows(storage, txn, (cat, info), t, f.as_ref(), vec![(key.clone(), old.clone())], latest, &mut written)?,
                };
                for gone in gone {
                    returning.row(&ctx, t.oid, &found.joined(k, gone.clone()), (Some(&gone), None))?;
                    deleted.push(gone);
                }
            }
        }
        Some(f) if target.instead => {
            for (_, old) in found.rows {
                let kept = f.row(TriggerTiming::InsteadOf, Op::Delete, Some(&old), None)?;
                written.push(kept.is_some());
                deleted.extend(kept);
            }
        }
        f => deleted = delete_rows(storage, txn, (cat, info), t, f.as_ref(), found.rows, latest, &mut written)?,
    }
    let n = deleted.len();
    let events = if target.instead { vec![] } else { deleted.into_iter().map(Event::Delete).collect() };
    after_statement(&mut RiCtx::new(storage, txn, cat, info, ri), t, Batch { table: t.name.clone(), events, ops: vec![Op::Delete], updated: vec![], statement: false })?;
    storage.hide_as_before(txn, hidden);
    returning.result(&written, format!("DELETE {n}"))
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
pub(crate) fn table_sql(t: &Table) -> String {
    let mut parts = Vec::new();
    for c in &t.columns {
        // what is the partitioned table's is not stored here
        let own;
        let c = if c.inh.identity {
            own = Column { identity: None, seq: None, ..c.clone() };
            &own
        } else {
            c
        };
        let ty = if c.serial {
            match c.ty {
                DataType::Int8 => "bigserial".to_string(),
                DataType::Int2 => "smallserial".to_string(),
                _ => "serial".to_string(),
            }
        } else {
            c.ty.stored()
        };
        let mut s = format!("{} {}", quote_ident(&c.name), ty);
        if let Some(k) = c.large.storage {
            s.push_str(&format!(" STORAGE {}", crate::catalog::storage_name(k)));
        }
        if c.large.compression.is_some() {
            s.push_str(" COMPRESSION pglz");
        }
        if c.tuning != Default::default() {
            let mut f = vec![c.tuning.target.map_or(String::new(), |t| t.to_string())];
            f.extend(c.tuning.options.iter().flat_map(|o| [o.name.clone(), o.value.clone().unwrap_or_default()]));
            s.push_str(&format!(" TUNED {}", crate::sequence::quote_literal(&crate::pgtype::pack(&f))));
        }
        s.push_str(&inherited_sql(&c.inh.column));
        // (the grammar has it with the constraints)
        s.push_str(&crate::collate::clause(c.collation));
        if let Some(sq) = &c.seq {
            s.push_str(&format!(" OWNED SEQUENCE {}", quote_ident(&sq.name)));
            if let Some(o) = sq.oid {
                s.push_str(&format!(" OID {o}"));
            }
            s.push_str(&format!(" ({})", crate::sequence::params_sql(&sq.params)));
            if let Some(cm) = &sq.comment {
                s.push_str(&format!(" COMMENT {}", crate::sequence::quote_literal(cm)));
            }
        }
        if let Some(nn) = c.not_null_name.as_ref().filter(|_| c.not_null) {
            s.push_str(&format!(" CONSTRAINT {} NOT NULL", quote_ident(nn)));
        } else if c.not_null && !c.serial && c.identity.is_none() {
            s.push_str(" NOT NULL");
        } else if !c.not_null && c.serial {
            s.push_str(" NULL");
        }
        if c.not_null && (c.inh.no_inherit || c.inh.not_valid || c.inh.not_null != Default::default()) {
            if !s.ends_with(" NOT NULL") {
                s.push_str(" NOT NULL");
            }
            if c.inh.no_inherit {
                s.push_str(" NO INHERIT");
            }
            s.push_str(&inherited_sql(&c.inh.not_null));
            if c.inh.not_valid {
                s.push_str(" UNVALIDATED");
            }
        }
        match c.identity {
            Some('a') => s.push_str(" GENERATED ALWAYS AS IDENTITY"),
            Some(_) => s.push_str(" GENERATED BY DEFAULT AS IDENTITY"),
            None => {}
        }
        if let Some(d) = &c.default {
            match c.generated {
                Some(k) => s.push_str(&format!(" GENERATED ALWAYS AS ({}) {}", d.to_sql(), if k == crate::generated::STORED { "STORED" } else { "VIRTUAL" })),
                None => s.push_str(&format!(" DEFAULT {}", d.to_sql())),
            }
        }
        parts.push(s);
    }
    for u in &t.unique {
        let cols: Vec<String> = u.columns.iter().map(|&i| quote_ident(&t.columns[i].name)).collect();
        let what = if u.exclude { "EXCLUDE COLUMNS" } else if u.primary { "PRIMARY KEY" } else { "UNIQUE" };
        let mut s = format!("CONSTRAINT {} {what} ({}{})", quote_ident(&u.name), cols.join(", "), if u.period() { " WITHOUT OVERLAPS" } else { "" });
        if u.primary {
            s.push_str(&indexing::tail_sql(t, u.more.as_deref(), true));
        }
        s.push_str(&parent_sql(u.parent));
        if u.primary && t.pk_invalid {
            s.push_str(" INVALID");
        }
        if u.primary && u.more.as_ref().is_some_and(|m| m.replident) {
            s.push_str(" REPLICA IDENTITY");
        }
        if u.primary && u.more.as_ref().is_some_and(|m| m.clustered) {
            s.push_str(" CLUSTERED");
        }
        if u.deferrable {
            s.push_str(" DEFERRABLE");
        }
        if u.deferred {
            s.push_str(" INITIALLY DEFERRED");
        }
        parts.push(s);
    }
    for c in &t.checks {
        let mut s = format!("CONSTRAINT {} CHECK ({})", quote_ident(&c.name), c.expr.to_sql());
        if c.no_inherit {
            s.push_str(" NO INHERIT");
        }
        if !c.enforced {
            s.push_str(" NOT ENFORCED");
        } else if c.not_valid {
            s.push_str(" NOT VALID");
        }
        s.push_str(&inherited_sql(&c.inherited));
        parts.push(s);
    }
    // (those of a partitioned table above it are not its own)
    for f in t.fkeys.iter().filter(|f| f.own) {
        parts.push(fkey_sql(t, f));
    }
    let mut sql = format!("CREATE {}TABLE {} ({})", if t.unlogged { "UNLOGGED " } else { "" }, quote_ident(&t.name), parts.join(", "));
    if !t.parents.is_empty() {
        sql.push_str(&format!(" PARENTS ({})", t.parents.iter().map(u32::to_string).collect::<Vec<_>>().join(", ")));
    }
    if t.of_type != 0 {
        sql.push_str(&format!(" TYPED {}", t.of_type));
    }
    if let Some(b) = &t.bound {
        sql.push_str(&format!(" {}", crate::partition::bound_sql(b)));
    }
    if let Some(p) = &t.partition_by {
        sql.push_str(&format!(" PARTITION BY {}", crate::partition::spec_sql(p)));
    }
    let options = crate::reloptions::stored(&t.options)
        + match t.replident {
            'f' => " REPLICA IDENTITY FULL",
            'n' => " REPLICA IDENTITY NOTHING",
            'i' => " REPLICA IDENTITY INDEX",
            _ => "",
        };
    let mut tc = t.clone();
    tc.prune_comments();
    if !tc.comments.is_empty() {
        use crate::catalog::CommentTarget as T;
        let items: Vec<String> = tc
            .comments
            .iter()
            .map(|(k, v)| {
                let v = crate::sequence::quote_literal(v);
                match k {
                    T::Table => format!("TABLE {v}"),
                    T::Column(c) => format!("COLUMN {} {v}", quote_ident(c)),
                    T::Constraint(c) => format!("CONSTRAINT {} {v}", quote_ident(c)),
                    T::Index(i) => format!("INDEX {} {v}", quote_ident(i)),
                }
            })
            .collect();
        sql.push_str(&format!(" COMMENTS ({})", items.join(", ")));
    }
    let query = t.matview.as_ref().map_or(String::new(), |m| format!(" MATERIALIZED {}AS {}", if m.populated { "" } else { "EMPTY " }, m.view.query_sql));
    let foreign = t.foreign.as_ref().map_or(String::new(), |f| format!(" FOREIGN {}", crate::sequence::quote_literal(&f.stored())));
    sql + &options + &foreign + &crate::tablespace::clause(t.tablespace) + &query
}

fn inherited_sql(i: &crate::ast::Inherited) -> String {
    if *i == Default::default() {
        return String::new();
    }
    format!(" INHERITED {}{}", i.count, if i.local { "" } else { " NOT LOCAL" })
}

fn parent_sql(oid: u32) -> String {
    if oid == 0 { String::new() } else { format!(" PARENT {oid}") }
}

fn fkey_sql(t: &Table, f: &crate::catalog::ForeignKey) -> String {
    let mut cols: Vec<String> = f.columns.iter().map(|&i| quote_ident(&t.columns[i].name)).collect();
    let mut rcols: Vec<String> = f.ref_columns.iter().map(|c| quote_ident(c)).collect();
    if f.period {
        for c in [cols.last_mut(), rcols.last_mut()].into_iter().flatten() {
            c.insert_str(0, "PERIOD ");
        }
    }
    let mut s = format!("CONSTRAINT {} FOREIGN KEY ({}) REFERENCES {} ({})", quote_ident(&f.name), cols.join(", "), quote_ident(&f.ref_table), rcols.join(", "));
    if f.match_full {
        s.push_str(" MATCH FULL");
    }
    s.push_str(&format!(" ON UPDATE {} ON DELETE {}", f.on_update.sql(), f.on_delete.sql()));
    if let Some(dc) = &f.del_set_cols {
        let v: Vec<String> = dc.iter().map(|&i| quote_ident(&t.columns[i].name)).collect();
        s.push_str(&format!(" ({})", v.join(", ")));
    }
    if f.deferrable {
        s.push_str(" DEFERRABLE");
    }
    if f.deferred {
        s.push_str(" INITIALLY DEFERRED");
    }
    if !f.enforced {
        s.push_str(" NOT ENFORCED");
    } else if f.not_valid {
        s.push_str(" NOT VALID");
    }
    s
}

pub(crate) fn index_sql(t: &Table, i: &Index) -> String {
    let mut exprs = i.more.iter().flat_map(|m| &m.exprs);
    let option = |k: usize| i.more.as_ref().and_then(|m| m.options.get(k)).map_or(String::new(), |o| indexing::option_sql(o, true));
    let cols: Vec<String> = i
        .columns
        .iter()
        .enumerate()
        .map(|(k, &c)| if c == EXPR { format!("({})", exprs.next().expect("an expression for each").to_sql()) } else { quote_ident(&t.columns[c].name) } + &option(k))
        .collect();
    let pred = i.more.as_ref().and_then(|m| m.pred.as_ref()).map_or(String::new(), |p| format!(" WHERE ({})", p.to_sql()));
    let using = if i.method() == crate::opclasscmds::BTREE { String::new() } else { format!(" USING {}", crate::opclasscmds::method_name(i.method())) };
    format!("CREATE {}INDEX {} ON {}{using} ({}){}{pred}", if i.unique { "UNIQUE " } else { "" }, quote_ident(&i.name), quote_ident(&t.name), cols.join(", "), indexing::tail_sql(t, i.more.as_deref(), true)) + &parent_sql(i.parent) + if i.valid { "" } else { " INVALID" } + if i.more.as_ref().is_some_and(|m| m.period) { " WITHOUT OVERLAPS" } else { "" } + if i.more.as_ref().is_some_and(|m| m.replident) { " REPLICA IDENTITY" } else { "" } + if i.more.as_ref().is_some_and(|m| m.clustered) { " CLUSTERED" } else { "" }
}

/// Is a relation or constraint name taken (in the catalog or in the table
/// being altered)?
fn name_taken(cat: &Catalog, t: &Table, name: &str) -> bool {
    cat.relation_exists(&names::beside(&t.name, name))
        || cat.tables.values().any(|x| x.oid != t.oid && names::schema_of(&x.name) == names::schema_of(&t.name) && x.unique.iter().any(|u| u.name == name))
        || t.unique.iter().any(|u| u.name == name)
        || t.indexes.iter().any(|i| i.name == name)
}

fn add_unique(cat: &Catalog, t: &mut Table, cols: Vec<usize>, tc: &TableConstraint) -> PgResult<()> {
    let (primary, given) = (tc.primary, tc.name.as_ref());
    if primary && t.unique.iter().any(|u| u.primary) {
        return pg_err!("42P16", "multiple primary keys for table \"{}\" are not allowed", t.name);
    }
    let more = key_index(&t.columns, &cols, tc, true).map_err(|e| PgError { position: None, ..e })?;
    let all = indexing::all_columns(&cols, more.as_deref());
    crate::generated::check_index(t, &all, if primary { "primary keys" } else { "unique constraints" })?;
    let base = if primary {
        format!("{}_pkey", names::bare(&t.name))
    } else {
        format!("{}_{}_{}", names::bare(&t.name), key_column_names(&t.columns, &all).join("_"), key_suffix(tc))
    };
    let name = match given {
        Some(n) => {
            if name_taken(cat, t, n) {
                return pg_err!(code::DUPLICATE_TABLE, "relation \"{n}\" already exists");
            }
            if own_constraint_names(t).contains(n) {
                return pg_err!("42710", "constraint \"{n}\" for relation \"{}\" already exists", names::bare(&t.name));
            }
            n.clone()
        }
        None => {
            // ChooseRelationName(), of a constraint
            let others = schema_constraint_names(cat, names::schema_of(&t.name));
            let mine = own_constraint_names(t);
            let free = |n: &String| !name_taken(cat, t, n) && !others.contains(n) && !mine.contains(n);
            if free(&base) { base } else { (1..).map(|n| format!("{base}{n}")).find(free).unwrap() }
        }
    };
    if primary {
        for &c in &cols {
            if t.columns[c].not_null {
                crate::inherit::check_primary_key_column(t, &t.columns[c])?;
            }
            t.columns[c].not_null = true;
        }
    } else {
        t.indexes.push(Index { name: name.clone(), oid: 0, columns: cols.clone(), unique: true, constraint: true, parent: 0, valid: true, more: more.clone() });
    }
    t.unique.push(UniqueConstraint { name, columns: cols, primary, more, deferrable: tc.deferrable, deferred: tc.initially_deferred, ..Default::default() });
    Ok(())
}

/// An error after something was said
fn late_notice(mut e: PgError, m: String) -> PgError {
    e.extra().notices.push(("NOTICE", m));
    e
}

fn in_replica_identity(t: &Table, column: usize) -> PgResult<()> {
    if t.indexes.iter().any(|i| i.more.as_ref().is_some_and(|m| m.replident) && i.columns.contains(&column)) {
        return pg_err!("42P16", "column \"{}\" is in index used as replica identity", t.columns[column].name);
    }
    Ok(())
}

/// relation_mark_replica_identity()
fn mark_replica_identity(t: &mut Table, kind: char, index: Option<&str>) {
    t.replident = kind;
    let mark = |name: &str, more: &mut Option<Arc<crate::catalog::IndexMore>>| {
        let on = index == Some(name);
        if more.as_ref().is_some_and(|m| m.replident) != on {
            let mut m = more.as_deref().cloned().unwrap_or_default();
            m.replident = on;
            *more = m.settled();
        }
    };
    for u in t.unique.iter_mut().filter(|u| u.primary) {
        mark(&u.name, &mut u.more);
    }
    for i in &mut t.indexes {
        mark(&i.name, &mut i.more);
    }
}

/// ATExecReplicaIdentity() with an index
fn check_replica_identity(cat: &Catalog, t: &Table, name: &str) -> PgResult<()> {
    let bare = names::bare(&t.name);
    let Some(i) = crate::inherit::indexes(t).into_iter().find(|i| i.name == name) else {
        let other = names::beside(&t.name, name);
        if cat.index_owner(&other).is_some() {
            return pg_err!(code::WRONG_OBJECT_TYPE, "\"{name}\" is not an index for table \"{bare}\"");
        }
        if cat.relation_exists(&other) {
            return pg_err!(code::WRONG_OBJECT_TYPE, "\"{name}\" is not an index");
        }
        return pg_err!(code::UNDEFINED_OBJECT, "index \"{name}\" for table \"{bare}\" does not exist");
    };
    let more = i.more.as_deref().cloned().unwrap_or_default();
    if !i.unique {
        return pg_err!(code::WRONG_OBJECT_TYPE, "cannot use non-unique index \"{name}\" as replica identity");
    }
    if t.unique.iter().any(|u| u.deferrable && u.name == name) {
        return pg_err!(code::FEATURE_NOT_SUPPORTED, "cannot use non-immediate index \"{name}\" as replica identity");
    }
    if !more.exprs.is_empty() {
        return pg_err!(code::FEATURE_NOT_SUPPORTED, "cannot use expression index \"{name}\" as replica identity");
    }
    if more.pred.is_some() {
        return pg_err!(code::FEATURE_NOT_SUPPORTED, "cannot use partial index \"{name}\" as replica identity");
    }
    for c in i.columns.iter().map(|&c| &t.columns[c]) {
        if !c.not_null {
            return pg_err!(code::WRONG_OBJECT_TYPE, "index \"{name}\" cannot be used as replica identity because column \"{}\" is nullable", c.name);
        }
        if c.inh.not_valid {
            return Err(PgError::new("55000", format!("cannot use index \"{name}\" as replica identity"))
                .with_detail(format!("The constraint \"{}\" on column \"{}\" is marked NOT VALID.", crate::syscat::not_null_name(t, c), c.name))
                .with_hint("You might need to validate it using ALTER TABLE ... VALIDATE CONSTRAINT."));
        }
    }
    Ok(())
}

/// transformIndexConstraint() with an existing index: its place in the table
pub(crate) fn existing_index(cat: &Catalog, t: &Table, tc: &TableConstraint) -> PgResult<usize> {
    let name = tc.using_index.as_deref().expect("USING INDEX");
    let at = |e: PgError| Err(crate::analyze::errpos(e, tc.loc.get()));
    let detail = |e: PgError| at(e.with_detail("Cannot create a primary key or unique constraint using such an index."));
    let other = names::beside(&t.name, name);
    let owner = if crate::inherit::indexes(t).iter().any(|i| i.name == name) { Some(t) } else { cat.index_owner(&other).filter(|o| o.oid != t.oid) };
    let Some(owner) = owner else {
        if cat.relation_exists(&other) && cat.index_owner(&other).is_none() {
            return pg_err!(code::WRONG_OBJECT_TYPE, "\"{name}\" is not an index");
        }
        return at(PgError::new(code::UNDEFINED_OBJECT, format!("index \"{name}\" does not exist")));
    };
    let i = crate::inherit::indexes(owner).into_iter().find(|i| i.name == name).expect("it has the index");
    if i.constraint.is_some() {
        return at(PgError::new("55000", format!("index \"{name}\" is already associated with a constraint")));
    }
    if owner.oid != t.oid {
        return at(PgError::new("55000", format!("index \"{name}\" does not belong to table \"{}\"", names::bare(&t.name))));
    }
    if !i.valid {
        return at(PgError::new("55000", format!("index \"{name}\" is not valid")));
    }
    if !i.unique {
        return detail(PgError::new(code::WRONG_OBJECT_TYPE, format!("\"{name}\" is not a unique index")));
    }
    let more = i.more.as_deref().cloned().unwrap_or_default();
    if !more.exprs.is_empty() {
        return detail(PgError::new(code::WRONG_OBJECT_TYPE, format!("index \"{name}\" contains expressions")));
    }
    if more.pred.is_some() {
        return detail(PgError::new(code::WRONG_OBJECT_TYPE, format!("\"{name}\" is a partial index")));
    }
    if let Some(k) = more.options.iter().position(|o| *o != Default::default()) {
        return detail(PgError::new(code::WRONG_OBJECT_TYPE, format!("index \"{name}\" column number {} does not have default sorting behavior", k + 1)));
    }
    if t.partitioned() {
        return pg_err!(code::FEATURE_NOT_SUPPORTED, "ALTER TABLE / ADD CONSTRAINT USING INDEX is not supported on partitioned tables");
    }
    Ok(t.indexes.iter().position(|x| x.name == name).expect("one of its own"))
}

/// ALTER INDEX ... SET and RESET
/// ATExecSetStatistics(): the number given
fn statistics_target(target: Option<i64>, notices: &mut Vec<(&'static str, String)>) -> PgResult<Option<i16>> {
    Ok(match target.filter(|n| *n != -1) {
        Some(n) if n < 0 => return pg_err!(code::INVALID_PARAMETER_VALUE, "statistics target {n} is too low"),
        Some(n) if n > 10000 => {
            notices.push(("WARNING", "lowering statistics target to 10000".into()));
            Some(10000)
        }
        n => n.map(|n| n as i16),
    })
}

/// alter_table_type_to_string()
pub(crate) fn alter_action_name(a: &AlterAction) -> Option<&'static str> {
    Some(match a {
        AlterAction::AddColumn { .. } => "ADD COLUMN",
        AlterAction::DropColumn { .. } => "DROP COLUMN",
        AlterAction::AlterType { .. } => "ALTER COLUMN ... SET DATA TYPE",
        AlterAction::AddConstraint(_) => "ADD CONSTRAINT",
        AlterAction::DropConstraint { .. } => "DROP CONSTRAINT",
        AlterAction::SetDefault { .. } => "ALTER COLUMN ... SET DEFAULT",
        AlterAction::SetNotNull { not_null: true, .. } => "ALTER COLUMN ... SET NOT NULL",
        AlterAction::SetNotNull { .. } => "ALTER COLUMN ... DROP NOT NULL",
        AlterAction::AttachPartition { .. } => "ATTACH PARTITION",
        AlterAction::DetachPartition { .. } => "DETACH PARTITION",
        AlterAction::Inherit { on, .. } => if *on { "INHERIT" } else { "NO INHERIT" },
        _ => return None,
    })
}

/// ALTER TABLE with the name of an index
fn alter_index_as_table(storage: &Storage, txn: &Txn, cat: &Catalog, info: &SessionInfo, a: &AlterTableStmt) -> PgResult<ExecResult> {
    use crate::ast::AlterIndexAction as A;
    if a.view || a.matview || a.foreign {
        let what = if a.view { "view" } else if a.matview { "materialized view" } else { "foreign table" };
        return pg_err!(code::WRONG_OBJECT_TYPE, "\"{}\" is not a {what}", names::bare(&a.table));
    }
    let mut actions = Vec::new();
    let mut notices = Vec::new();
    for x in &a.actions {
        let what = match x {
            AlterAction::RenameTable { to } => return alter_index_rename(storage, txn, cat, info, &a.table, to, a.if_exists).map(|mut r| {
                r.tag = "ALTER TABLE".into();
                r
            }),
            AlterAction::SetRelOptions { options, reset } => {
                actions.push(A::Options { options: options.clone(), reset: *reset });
                continue;
            }
            AlterAction::SetTablespace(n) => {
                actions.push(A::Tablespace(n.clone()));
                continue;
            }
            AlterAction::SetStatistics { column, target } => {
                let column = column.strip_prefix('\u{1}').map_or(Err(column.clone()), |n| Ok(n.parse().unwrap_or(0)));
                actions.push(A::Statistics { column, target: *target });
                continue;
            }
            AlterAction::OwnerTo { role } => {
                if crate::roles::role_oid(cat, info, role)? == cat.sec.owner(crate::acl::CLASS_REL, cat.index_owner(&a.table).map_or(0, |t| t.oid)) {
                    continue;
                }
                let hint = "Change the ownership of the index's table instead.";
                notices.push(("WARNING", format!("cannot change owner of index \"{}\"\u{1}\u{1}{hint}", names::bare(&a.table))));
                continue;
            }
            AlterAction::SetSchema { .. } => return Err(PgError::new(code::WRONG_OBJECT_TYPE, format!("cannot change schema of index \"{}\"", names::bare(&a.table))).with_hint("Change the schema of the table instead.")),
            x => match alter_action_name(x) {
                Some(w) => w,
                None => return pg_err!(code::WRONG_OBJECT_TYPE, "\"{}\" is not a table", names::bare(&a.table)),
            },
        };
        return Err(PgError::new(code::WRONG_OBJECT_TYPE, format!("ALTER action {what} cannot be performed on relation \"{}\"", names::bare(&a.table))).with_detail("This operation is not supported for indexes."));
    }
    let mut r = alter_index_options(storage, txn, cat, info, &a.table, a.if_exists, &actions)?;
    r.tag = "ALTER TABLE".into();
    r.notices.splice(0..0, notices);
    Ok(r)
}

fn alter_index_options(storage: &Storage, txn: &Txn, cat: &Catalog, info: &SessionInfo, name: &str, if_exists: bool, actions: &[crate::ast::AlterIndexAction]) -> PgResult<ExecResult> {
    use crate::ast::AlterIndexAction as A;
    let Some(t) = cat.index_owner(name) else {
        if cat.relation_exists(name) {
            return pg_err!(code::WRONG_OBJECT_TYPE, "\"{}\" is not an index", names::bare(name));
        }
        if if_exists {
            return Ok(ExecResult::command("ALTER INDEX").with_notice(format!("relation \"{}\" does not exist, skipping", names::bare(name))));
        }
        return pg_err!(code::UNDEFINED_TABLE, "relation \"{}\" does not exist", names::dotted(name));
    };
    let bare = names::bare(name);
    storage.mark_ddl(txn, t.oid)?;
    let mut t = t.clone();
    let partitioned = t.partitioned();
    let mut result = ExecResult::command("ALTER INDEX");
    let index = crate::syscat::table_indexes(&t).into_iter().find(|i| i.name == bare).expect("the table has it");
    let keys = index.columns.len();
    let titles = indexing::column_names(&t, &index.all(), index.more.as_deref());
    let mut change = |more: &mut Option<Arc<crate::catalog::IndexMore>>, method: u32| -> PgResult<()> {
        let mut m = more.as_deref().cloned().unwrap_or_default();
        for action in actions {
        match action {
            A::Options { options, reset } => {
                m.with = crate::reloptions::changed(&m.with, options, *reset)?;
                if partitioned {
                    return Err(PgError::new(code::WRONG_OBJECT_TYPE, format!("ALTER action {} cannot be performed on relation \"{bare}\"", if *reset { "RESET" } else { "SET" })).with_detail("This operation is not supported for partitioned indexes."));
                }
                crate::reloptions::check_index_options(method, &m.with)?;
            }
            A::Statistics { column, target } => {
                let target = statistics_target(*target, &mut result.notices)?;
                let (k, shown) = match column {
                    Ok(n) => (*n as usize - 1, format!("number {n}")),
                    Err(n) => (titles.iter().position(|t| t == n).unwrap_or(usize::MAX), format!("\"{n}\"")),
                };
                let Some(title) = titles.get(k) else { return pg_err!(code::UNDEFINED_COLUMN, "column {shown} of relation \"{bare}\" does not exist") };
                if k >= keys {
                    return pg_err!(code::FEATURE_NOT_SUPPORTED, "cannot alter statistics on included column \"{title}\" of index \"{bare}\"");
                }
                if index.columns[k] != EXPR {
                    return Err(PgError::new(code::FEATURE_NOT_SUPPORTED, format!("cannot alter statistics on non-expression column \"{title}\" of index \"{bare}\"")).with_hint("Alter statistics on table column instead."));
                }
                m.options.resize(m.options.len().max(keys), Default::default());
                m.options[k].target = target;
            }
            A::Tablespace(n) => {
                let to = crate::tablespace::destination(cat, info, n)?;
                if let Some(space) = crate::tablespace::moves(m.tablespace, to)? {
                    m.tablespace = space;
                    if !partitioned && index.oid & 0xF000_0000 == 0 {
                        storage.place(txn, index.oid, space);
                    }
                }
            }
        }
        }
        *more = m.settled();
        Ok(())
    };
    let method = t.index_method(bare);
    if let Some(u) = t.unique.iter_mut().find(|u| u.primary && u.name == bare) {
        change(&mut u.more, method)?;
        write_table_def(storage, txn, &t)?;
    } else if let Some(k) = t.indexes.iter().position(|i| i.name == bare) {
        change(&mut t.indexes[k].more, method)?;
        write_index_def(storage, txn, &t, &t.indexes[k])?;
    }
    Ok(result)
}

fn constraint_cols(t: &Table, names: &[String]) -> PgResult<Vec<usize>> {
    names
        .iter()
        .map(|n| t.column_index(n).ok_or_else(|| PgError::new(code::UNDEFINED_COLUMN, format!("column \"{n}\" named in key does not exist"))))
        .collect()
}

/// Who can go on with the table while it is altered
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum AlterLock {
    /// ShareUpdateExclusiveLock: all but other changes of the definition
    Writers,
    /// ShareRowExclusiveLock: those who read or lock rows
    Readers,
    /// AccessExclusiveLock
    Nobody,
}

/// AlterTableGetLockLevel(). Who writes while a constraint is validated
/// checks the new rows: it was there, NOT VALID, before
fn alter_lock_level(a: &AlterAction) -> AlterLock {
    match a {
        AlterAction::ValidateConstraint { .. } | AlterAction::SetStatistics { .. } | AlterAction::SetColumnOptions { .. } => AlterLock::Writers,
        AlterAction::EnableTrigger { .. } | AlterAction::AddConstraint(TableConstraint { fk: Some(_), .. }) => AlterLock::Readers,
        _ => AlterLock::Nobody,
    }
}

pub(crate) fn alter_table(storage: &Storage, txn: &Txn, cat: &Catalog, info: &SessionInfo, a: &AlterTableStmt) -> PgResult<ExecResult> {
    let Some(old) = cat.tables.get(&a.table) else {
        if let Some(s) = cat.sequences.get(&a.table) {
            return crate::sequence::alter_table_on_sequence(storage, txn, cat, s, &a.actions);
        }
        if let Some(v) = cat.views.get(&a.table) {
            if let Some(AlterAction::EnableRule { state, .. }) = a.actions.first() {
                let state = match state {
                    'D' => "DISABLE",
                    'R' => "ENABLE REPLICA",
                    'A' => "ENABLE ALWAYS",
                    _ => "ENABLE",
                };
                return Err(PgError::new(code::WRONG_OBJECT_TYPE, format!("ALTER action {state} RULE cannot be performed on relation \"{}\"", names::bare(&a.table))).with_detail("This operation is not supported for views."));
            }
            if let Some(AlterAction::EnableTrigger { which, state }) = a.actions.first() {
                let state = match state {
                    'D' => "DISABLE",
                    'R' => "ENABLE REPLICA",
                    'A' => "ENABLE ALWAYS",
                    _ => "ENABLE",
                };
                let which = match which {
                    crate::ast::TriggerSet::All => " ALL",
                    crate::ast::TriggerSet::User => " USER",
                    crate::ast::TriggerSet::Named(_) => "",
                };
                return Err(PgError::new(code::WRONG_OBJECT_TYPE, format!("ALTER action {state} TRIGGER{which} cannot be performed on relation \"{}\"", a.table)).with_detail("This operation is not supported for views."));
            }
            if let Some(AlterAction::RowSecurity { what, .. }) = a.actions.first() {
                return Err(PgError::new(code::WRONG_OBJECT_TYPE, format!("ALTER action {what} ROW SECURITY cannot be performed on relation \"{}\"", a.table)).with_detail("This operation is not supported for views."));
            }
            return crate::views::alter_view(storage, txn, cat, info, v, &a.actions, a.view);
        }
        if a.if_exists {
            return Ok(ExecResult::command("ALTER TABLE").with_notice(format!("relation \"{}\" does not exist, skipping", a.table)));
        }
        if crate::syscat::lookup(&a.table).is_some_and(|d| d.schema == "pg_catalog") {
            return pg_err!(code::INSUFFICIENT_PRIVILEGE, "permission denied: \"{}\" is a system catalog", names::bare(&a.table));
        }
        return Err(cat.missing(&a.table));
    };
    match a.actions.iter().map(alter_lock_level).max() {
        Some(AlterLock::Writers) => storage.mark_ddl_beside_writers(txn, old.oid)?,
        Some(AlterLock::Readers) => storage.mark_ddl_shared(txn, old.oid)?,
        _ => storage.mark_ddl(txn, old.oid)?,
    }
    match a.actions.as_slice() {
        [AlterAction::RenameTable { to }] => {
            crate::schema::rename_relation(storage, txn, cat, &old.name, to)?;
            return Ok(ExecResult::command("ALTER TABLE"));
        }
        [AlterAction::SetSchema { schema }] => {
            crate::schema::move_relation(storage, txn, cat, &old.name, schema)?;
            return Ok(ExecResult::command("ALTER TABLE"));
        }
        _ => {}
    }
    let mut t = old.clone();
    // sequences of older versions get oids before columns can move
    crate::sequence::migrate_legacy(storage, &mut t);
    let mut src: Vec<ColSrc> = (0..t.columns.len()).map(ColSrc::Old).collect();
    let mut rewrite = false;
    // why PostgreSQL would write the table again, if it would (AT_REWRITE_*)
    let mut reason = 0;
    let mut check_nulls = false;
    // (CLUSTER)
    let mut by_index: Option<String> = None;
    let mut notices = Vec::new();
    let col_of = |t: &Table, name: &str| t.column_index(name).ok_or_else(|| no_column(name, &t.name));
    let col_or_system = |t: &Table, name: &str| match t.column_index(name) {
        None if matches!(name, "ctid" | "xmin" | "xmax" | "cmin" | "cmax" | "tableoid") => pg_err!(code::FEATURE_NOT_SUPPORTED, "cannot alter system column \"{name}\""),
        i => i.ok_or_else(|| no_column(name, &t.name)),
    };
    let schema_names = schema_constraint_names(cat, names::schema_of(&t.name));
    let taken = |n: &str| schema_names.contains(n);
    // CHECK constraints to verify against every row, foreign keys to check
    // after the rows are written (RI_Initial_Check)
    let mut verify_checks: Vec<String> = Vec::new();
    let mut verify_fkeys: Vec<String> = Vec::new();
    let mut retype = false;
    // other tables whose foreign keys follow a rename
    let mut renamed_cols: Vec<(String, String)> = Vec::new();
    // other tables' foreign keys dropped by CASCADE
    let mut cascade_drops: Vec<(String, String)> = Vec::new();

    // stored generated columns to compute again, and virtual ones whose
    // values change
    let mut computed: BTreeSet<String> = BTreeSet::new();
    let mut queue: std::collections::VecDeque<AlterAction> = a.actions.iter().cloned().collect();
    while let Some(act) = queue.pop_front() {
        match &act {
            AlterAction::SetViewOptions { .. } => return pg_err!(code::WRONG_OBJECT_TYPE, "\"{}\" is not a view", a.table),
            AlterAction::OfType(n) => t.of_type = crate::typecmds::attach_type(cat, info, &t, n)?,
            AlterAction::Typed(0) if t.of_type == 0 && a.actions.len() == 1 => return pg_err!(code::WRONG_OBJECT_TYPE, "\"{}\" is not a typed table", names::bare(&t.name)),
            AlterAction::Typed(oid) => t.of_type = *oid,
            AlterAction::AddColumn { .. } if t.of_type != 0 => return pg_err!(code::WRONG_OBJECT_TYPE, "cannot add column to typed table"),
            AlterAction::DropColumn { .. } if t.of_type != 0 => return pg_err!(code::WRONG_OBJECT_TYPE, "cannot drop column from typed table"),
            AlterAction::RenameColumn { .. } if t.of_type != 0 => return pg_err!(code::WRONG_OBJECT_TYPE, "cannot rename column of typed table"),
            AlterAction::AlterType { loc, .. } if t.of_type != 0 => {
                return Err(crate::analyze::errpos(PgError::new(code::WRONG_OBJECT_TYPE, "cannot alter column type of typed table"), loc.get()));
            }
            AlterAction::AddColumn { col, if_not_exists } => {
                check_attribute_name(&col.name)?;
                if t.column_index(&col.name).is_some() {
                    if *if_not_exists {
                        notices.push(("NOTICE", format!("column \"{}\" of relation \"{}\" already exists, skipping", col.name, t.name)));
                        continue;
                    }
                    return pg_err!(code::DUPLICATE_COLUMN, "column \"{}\" of relation \"{}\" already exists", col.name, t.name);
                }
                let ty = col.type_name.resolve()?;
                crate::typecmds::check_member(&ty, crate::pgtype::row_type(old.oid))?;
                if let Some(d) = col.default.as_ref().filter(|_| col.generated.is_none()) {
                    check_default(cat, info, d, &col.name, &ty)?;
                }
                let taken_seqs: Vec<String> = t.columns.iter().filter_map(|c| c.seq.as_ref().map(|s| s.name.clone())).collect();
                let mut new_seqs = taken_seqs.clone();
                let newcol = column_from_def(col, ty, &t.name, true, cat, &mut new_seqs)?;
                t.columns.push(newcol);
                src.push(ColSrc::Default);
                let i = t.columns.len() - 1;
                if col.generated.is_some() {
                    crate::generated::check(cat, info, &t, i).map_err(|e| if e.message.starts_with("cannot use generated column") { PgError { position: None, ..e } } else { e })?;
                    computed.insert(col.name.clone());
                }
                if col.primary_key {
                    add_unique(cat, &mut t, vec![i], &column_key(col, true))?;
                }
                if col.unique {
                    add_unique(cat, &mut t, vec![i], &column_key(col, false))?;
                }
                check_nulls |= t.columns[i].not_null;
                rewrite = true;
                if t.columns[i].generated == Some(crate::generated::STORED) || t.columns[i].generated.is_none() && default_is_volatile(&t.columns[i]) {
                    reason |= 2;
                }
                for tc in &col.constraints {
                    add_table_constraint(cat, info, &mut t, tc, &taken, &mut verify_checks, &mut verify_fkeys)?;
                }
            }
            AlterAction::AddConstraint(tc) if tc.not_null => {
                let i = col_of(&t, &tc.columns[0])?;
                if t.columns[i].not_null {
                    let existing = crate::syscat::not_null_name(&t, &t.columns[i]);
                    if !tc.not_valid && t.columns[i].inh.not_valid {
                        return Err(crate::inherit::not_valid(&t, &t.columns[i]));
                    }
                    if let Some(n) = tc.name.as_ref().filter(|n| **n != existing) {
                        return Err(PgError::new(
                            "55000",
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
                    t.columns[i].inh.not_valid = tc.not_valid;
                    t.columns[i].inh.no_inherit = tc.no_inherit;
                    check_nulls |= !tc.not_valid;
                }
            }
            AlterAction::AddConstraint(tc) if tc.check.is_some() || tc.fk.is_some() => {
                add_table_constraint(cat, info, &mut t, tc, &taken, &mut verify_checks, &mut verify_fkeys)?;
            }
            AlterAction::ValidateConstraint { name } => {
                if t.checks.iter().any(|c| &c.name == name && !c.enforced) || t.fkeys.iter().any(|f| &f.name == name && !f.enforced) {
                    return pg_err!(code::WRONG_OBJECT_TYPE, "cannot validate NOT ENFORCED constraint");
                }
                if let Some(c) = t.checks.iter_mut().find(|c| &c.name == name) {
                    if c.not_valid && c.enforced {
                        c.not_valid = false;
                        verify_checks.push(name.clone());
                    }
                } else if let Some(f) = t.fkeys.iter_mut().find(|f| &f.name == name) {
                    if f.not_valid && f.enforced {
                        f.not_valid = false;
                        verify_fkeys.push(name.clone());
                    }
                } else if let Some(i) = t.columns.iter().position(|c| c.not_null && crate::syscat::not_null_name(&t, c) == *name) {
                    check_nulls |= t.columns[i].inh.not_valid;
                    t.columns[i].inh.not_valid = false;
                } else if own_constraint_names(&t).contains(name) {
                    return pg_err!(code::WRONG_OBJECT_TYPE, "constraint \"{name}\" of relation \"{}\" is not a foreign key, check, or not-null constraint", t.name);
                } else {
                    return pg_err!(code::UNDEFINED_OBJECT, "constraint \"{name}\" of relation \"{}\" does not exist", t.name);
                }
            }
            AlterAction::AddConstraint(tc) if tc.exclude.is_some() => {
                let others = schema_constraint_names(cat, names::schema_of(&t.name));
                // (ALTER TABLE knows no place in the text for its operator)
                let strip = |e: PgError| if e.sqlstate == code::WRONG_OBJECT_TYPE { PgError { position: None, ..e } } else { e };
                crate::exclusion::add(cat, info, &mut t, tc, &|t, n| name_taken(cat, t, n) || others.contains(n) || own_constraint_names(t).iter().any(|x| x == n)).map_err(strip)?;
            }
            AlterAction::AddConstraint(tc) if tc.using_index.is_some() => {
                // ATExecAddIndexConstraint()
                let k = existing_index(cat, &t, tc)?;
                let from = t.indexes[k].name.clone();
                let to = tc.name.clone().unwrap_or_else(|| from.clone());
                let said = |e: PgError| if to == from { e } else { late_notice(e, format!("ALTER TABLE / ADD CONSTRAINT USING INDEX will rename index \"{from}\" to \"{to}\"")) };
                if to != from {
                    notices.push(("NOTICE", format!("ALTER TABLE / ADD CONSTRAINT USING INDEX will rename index \"{from}\" to \"{to}\"")));
                    if name_taken(cat, &t, &to) {
                        return Err(said(PgError::new(code::DUPLICATE_TABLE, format!("relation \"{to}\" already exists"))));
                    }
                    t.indexes[k].name = to.clone();
                    t.rename_comment(crate::catalog::CommentTarget::Index(from.clone()), crate::catalog::CommentTarget::Index(to.clone()));
                }
                if tc.primary {
                    if t.unique.iter().any(|u| u.primary) {
                        return pg_err!("42P16", "multiple primary keys for table \"{}\" are not allowed", names::bare(&t.name));
                    }
                    if t.indexes[k].equal_nulls() {
                        return pg_err!(code::FEATURE_NOT_SUPPORTED, "primary keys cannot use NULLS NOT DISTINCT indexes");
                    }
                    if tc.initially_deferred {
                        return pg_err!(code::FEATURE_NOT_SUPPORTED, "primary keys that are INITIALLY DEFERRED are not implemented yet");
                    }
                }
                if own_constraint_names(&t).contains(&to) {
                    return Err(said(PgError::new("42710", format!("constraint \"{to}\" for relation \"{}\" already exists", names::bare(&t.name)))));
                }
                let mut u = UniqueConstraint { name: to.clone(), columns: t.indexes[k].columns.clone(), primary: tc.primary, deferrable: tc.deferrable, deferred: tc.initially_deferred, ..Default::default() };
                if tc.primary {
                    // the table's own tree is the index of the primary key
                    let mut more = t.indexes.remove(k).more.as_deref().cloned().unwrap_or_default();
                    more.options.clear();
                    u.more = more.settled();
                    u.columns.iter().for_each(|&c| t.columns[c].not_null = true);
                    (check_nulls, rewrite) = (true, true);
                } else {
                    t.indexes[k].constraint = true;
                }
                t.unique.push(u);
            }
            AlterAction::SetRelOptions { options, reset } => {
                let new = crate::reloptions::changed(&t.options, options, *reset)?;
                if t.partitioned() {
                    if !new.is_empty() {
                        return Err(PgError::new(code::WRONG_OBJECT_TYPE, "cannot specify storage parameters for a partitioned table").with_hint("Specify storage parameters for its leaf partitions instead."));
                    }
                } else if !*reset {
                    crate::reloptions::check_table_options(&new)?;
                }
                t.options = new;
            }
            AlterAction::ForeignOptions { column, options } => {
                crate::foreign::alter_options(crate::foreign::By { storage, txn, cat, info }, &mut t, column.as_deref(), options)?;
            }
            AlterAction::SetLogged(on) => {
                // ATPrepChangePersistence()
                let bare = names::bare(&t.name);
                if t.partitioned() {
                    return Err(PgError::new(code::WRONG_OBJECT_TYPE, format!("ALTER action SET {} cannot be performed on relation \"{bare}\"", if *on { "LOGGED" } else { "UNLOGGED" })).with_detail("This operation is not supported for partitioned tables."));
                }
                if names::in_temp(&t.name) {
                    return pg_err!(code::INVALID_TABLE_DEFINITION, "cannot change logged status of table \"{bare}\" because it is temporary");
                }
                if t.unlogged != *on {
                    continue;
                }
                if !on && cat.publications.iter().any(|p| p.tables.iter().any(|m| m.rel == t.oid)) {
                    return Err(PgError::new("55000", format!("cannot change table \"{bare}\" to unlogged because it is referenced by a publication"))
                        .with_detail("Unlogged relations cannot be published or excluded via an EXCEPT clause.")
                        .with_hint("Drop the table from the publication, or remove it from the publication's EXCEPT clause, first."));
                }
                let others: Vec<&Table> = if *on { t.fkeys.iter().filter_map(|f| cat.tables.get(&f.ref_table)).filter(|r| r.unlogged).collect() } else { cat.referencing(&t.name).into_iter().map(|x| x.0).filter(|r| !r.unlogged).collect() };
                if let Some(o) = others.into_iter().find(|o| o.oid != t.oid) {
                    let (to, of) = if *on { ("logged", "unlogged") } else { ("unlogged", "logged") };
                    return pg_err!(code::INVALID_TABLE_DEFINITION, "could not change table \"{bare}\" to {to} because it references {of} table \"{}\"", names::bare(&o.name));
                }
                if t.unlogged == *on {
                    reason |= 1;
                }
                t.unlogged = !on;
            }
            AlterAction::Cluster { index, .. } if t.partitioned() => {
                let what = if index.is_some() { "CLUSTER ON" } else { "SET WITHOUT CLUSTER" };
                return Err(PgError::new(code::WRONG_OBJECT_TYPE, format!("ALTER action {what} cannot be performed on relation \"{}\"", names::bare(&t.name))).with_detail("This operation is not supported for partitioned tables."));
            }
            AlterAction::Cluster { index, mark, rewrite: again } => {
                if let Some(n) = index {
                    crate::cluster::check_index(cat, &t, n)?;
                }
                if *mark && (index.is_some() || !again) {
                    crate::cluster::mark(&mut t, index.as_deref());
                }
                if *again && t.pk_columns().is_none() {
                    rewrite = true;
                    // (there is no order in a GiST index)
                    by_index = index.clone().filter(|i| t.indexes.iter().any(|x| x.name == *i && x.method() == crate::opclasscmds::BTREE));
                }
            }
            AlterAction::ReplicaIdentity { kind, index } => {
                if let Some(n) = index {
                    check_replica_identity(cat, &t, n)?;
                }
                mark_replica_identity(&mut t, *kind, index.as_deref());
            }
            AlterAction::AddConstraint(tc) => {
                // (a primary key makes its columns NOT NULL first)
                if let Some(n) = tc.columns.iter().find(|n| tc.primary && t.column_index(n).is_none()) {
                    return pg_err!(code::UNDEFINED_COLUMN, "column \"{n}\" of relation \"{}\" does not exist", names::bare(&t.name));
                }
                let cols = constraint_cols(&t, &tc.columns)?;
                add_unique(cat, &mut t, cols, tc)?;
                if tc.primary {
                    // the table tree is keyed by the primary key: re-key every row
                    check_nulls = true;
                    rewrite = true;
                }
            }
            AlterAction::DropColumn { name, if_exists, cascade } => {
                let Some(i) = t.column_index(name) else {
                    if *if_exists {
                        notices.push(("NOTICE", format!("column \"{name}\" of relation \"{}\" does not exist, skipping", t.name)));
                        continue;
                    }
                    return Err(no_column(name, &t.name));
                };
                // (what goes too, by age)
                let mut casc: Vec<(u32, String)> = Vec::new();
                // views that read the column
                let vdeps = crate::views::views_using_column(cat, info, &old.name, name);
                let fdeps = crate::colrefs::functions_using(cat, info, &old.name, name);
                let below: Vec<String> = vdeps.iter().flat_map(|v| std::iter::once(v.clone()).chain(crate::views::dependent_views_deep(cat, v))).collect();
                let mut rules = crate::colrefs::rules_using(cat, info, &old.name, name);
                rules.retain(|r| !below.iter().any(|v| v == r.0));
                if !vdeps.is_empty() || !fdeps.is_empty() || !rules.is_empty() {
                    if !*cascade {
                        // by age
                        let on = format!("column {name} of table {}", names::shown(&t.name));
                        let mut found: Vec<(u32, Vec<String>)> = fdeps.iter().map(|f| (f.oid, vec![format!("function {} depends on {on}", f.signature())])).collect();
                        found.extend(rules.iter().map(|(_, r)| (r.oid, vec![format!("{} depends on {on}", r.describe(cat))])));
                        for v in &vdeps {
                            let mut lines = vec![format!("{} depends on {on}", crate::views::described(cat, v))];
                            lines.extend(crate::views::dependency_tree(cat, v).into_iter().map(|(d, on)| format!("{} depends on {on}", crate::views::described(cat, &d))));
                            found.push((cat.rule(v).map_or(0, |v| v.oid), lines));
                        }
                        found.sort_by_key(|x| x.0);
                        let lines: Vec<String> = found.into_iter().flat_map(|x| x.1).collect();
                        return Err(PgError::new("2BP01", format!("cannot drop column {name} of table {} because other objects depend on it", names::shown(&t.name)))
                            .with_detail(lines.join("\n"))
                            .with_hint("Use DROP ... CASCADE to drop the dependent objects too."));
                    }
                    let mut all: Vec<String> = Vec::new();
                    for v in &vdeps {
                        for d in std::iter::once(v.clone()).chain(crate::views::dependent_views_deep(cat, v)) {
                            if !all.contains(&d) {
                                all.push(d);
                            }
                        }
                    }
                    let mut age = 0;
                    for v in &all {
                        // (one that reads another comes after it)
                        age = cat.rule(v).map_or(0, |v| v.oid).max(age);
                        casc.push((age, crate::views::described(cat, v)));
                    }
                    casc.extend(fdeps.iter().map(|f| (f.oid, format!("function {}", f.signature()))));
                    crate::functions::drop_oids(storage, txn, cat, info, &fdeps.iter().map(|f| f.oid).collect::<Vec<_>>())?;
                    for v in &all {
                        crate::views::drop_row(storage, txn, cat, v)?;
                    }
                }
                let triggers = crate::trigger::using_column(cat, old.oid, name);
                if !triggers.is_empty() {
                    let names: Vec<String> = triggers.iter().map(|t| crate::trigger::describe(cat, t)).collect();
                    if !*cascade {
                        return Err(PgError::new("2BP01", format!("cannot drop column {name} of table {} because other objects depend on it", names::shown(&t.name)))
                            .with_detail(names.iter().map(|n| format!("{n} depends on column {name} of table {}", names::shown(&t.name))).collect::<Vec<_>>().join("\n"))
                            .with_hint("Use DROP ... CASCADE to drop the dependent objects too."));
                    }
                    casc.extend(triggers.iter().map(|t| t.oid).zip(names));
                    crate::trigger::drop_all(storage, txn, &triggers)?;
                }
                let policies = crate::policy::using_column(cat, old, name);
                if !policies.is_empty() {
                    let names: Vec<String> = policies.iter().map(|p| p.describe(cat)).collect();
                    if !*cascade {
                        return Err(PgError::new("2BP01", format!("cannot drop column {name} of table {} because other objects depend on it", names::shown(&t.name)))
                            .with_detail(names.iter().map(|n| format!("{n} depends on column {name} of table {}", names::shown(&t.name))).collect::<Vec<_>>().join("\n"))
                            .with_hint("Use DROP ... CASCADE to drop the dependent objects too."));
                    }
                    casc.extend(policies.iter().map(|p| p.oid).zip(names));
                    crate::policy::drop_all(storage, txn, &policies)?;
                }
                let published = crate::publication::using_column(cat, old, name);
                if !published.is_empty() {
                    let names: Vec<String> = published.iter().map(|(p, m)| m.describe(cat, p)).collect();
                    if !*cascade {
                        return Err(PgError::new("2BP01", format!("cannot drop column {name} of table {} because other objects depend on it", names::shown(&t.name)))
                            .with_detail(names.iter().map(|n| format!("{n} depends on column {name} of table {}", names::shown(&t.name))).collect::<Vec<_>>().join("\n"))
                            .with_hint("Use DROP ... CASCADE to drop the dependent objects too."));
                    }
                    let oids: Vec<u32> = published.iter().map(|x| x.1.oid).collect();
                    casc.extend(oids.iter().copied().zip(names));
                    crate::publication::drop_members(storage, txn, cat, &oids)?;
                }
                if !rules.is_empty() {
                    let names: Vec<String> = rules.iter().map(|r| r.1.describe(cat)).collect();
                    if !*cascade {
                        return Err(PgError::new("2BP01", format!("cannot drop column {name} of table {} because other objects depend on it", names::shown(&t.name)))
                            .with_detail(names.iter().map(|n| format!("{n} depends on column {name} of table {}", names::shown(&t.name))).collect::<Vec<_>>().join("\n"))
                            .with_hint("Use DROP ... CASCADE to drop the dependent objects too."));
                    }
                    casc.extend(rules.iter().map(|r| r.1.oid).zip(names));
                    rules.iter().try_for_each(|r| r.1.remove(storage, txn))?;
                }
                if !casc.is_empty() {
                    casc.sort_by_key(|c| c.0);
                    notices.push(("NOTICE", cascade_notice(&casc.into_iter().map(|c| c.1).collect::<Vec<_>>())));
                }
                crate::statext::column_dropped(storage, txn, cat, old, name)?;
                crate::foreign::column_dropped(&mut t, name);
                // generated columns that are computed from it
                let made: Vec<String> = (0..t.columns.len()).filter(|&k| k != i && crate::generated::uses_any(&t, k, &[name])).map(|k| t.columns[k].name.clone()).collect();
                if !made.is_empty() {
                    let table = names::shown(&t.name);
                    if !*cascade {
                        return Err(PgError::new("2BP01", format!("cannot drop column {name} of table {table} because other objects depend on it"))
                            .with_detail(made.iter().map(|n| format!("column {n} of table {table} depends on column {name} of table {table}")).collect::<Vec<_>>().join("\n"))
                            .with_hint("Use DROP ... CASCADE to drop the dependent objects too."));
                    }
                    notices.push(("NOTICE", cascade_notice(&made.iter().map(|n| format!("column {n} of table {table}")).collect::<Vec<_>>())));
                    for n in made.into_iter().rev() {
                        queue.push_front(AlterAction::DropColumn { name: n, if_exists: true, cascade: true });
                    }
                }
                // foreign keys that reference the column depend on it
                let deps: Vec<(String, String)> = cat
                    .referencing(&old.name)
                    .into_iter()
                    .filter(|(c, f)| f.ref_columns.contains(name) && !(c.oid == t.oid && f.columns.contains(&i)))
                    .map(|(c, f)| (if c.oid == t.oid { t.name.clone() } else { c.name.clone() }, f.name.clone()))
                    .collect();
                if !deps.is_empty() {
                    if !*cascade {
                        let lines: Vec<String> = deps.iter().map(|(c, f)| format!("constraint {f} on table {} depends on column {name} of table {}", names::shown(c), names::shown(&t.name))).collect();
                        return Err(PgError::new("2BP01", format!("cannot drop column {name} of table {} because other objects depend on it", names::shown(&t.name)))
                            .with_detail(lines.join("\n"))
                            .with_hint("Use DROP ... CASCADE to drop the dependent objects too."));
                    }
                    notices.push(("NOTICE", cascade_notice(&deps.iter().map(|(c, f)| format!("constraint {f} on table {}", names::shown(c))).collect::<Vec<_>>())));
                    cascade_drops.extend(deps);
                }
                // the table's own CHECK and FOREIGN KEY constraints on it go too
                let tc = t.clone();
                t.checks.retain(|c| !crate::ri::check_columns(&tc, &c.expr).contains(name));
                t.fkeys.retain(|f| !f.columns.contains(&i) && !(f.ref_table == tc.name && f.ref_columns.contains(name)));
                // constraints and indexes on the column go with it
                t.indexes.retain(|x| !x.uses(&tc, i));
                t.unique.retain(|u| {
                    let left = u.primary || tc.constraint_index(u).is_none_or(|x| t.indexes.iter().any(|y| y.name == x.name));
                    left && !u.columns.contains(&i) && !u.more.as_ref().is_some_and(|m| m.include.contains(&i))
                });
                t.columns.remove(i);
                src.remove(i);
                let shift = |c: &mut usize| {
                    if *c > i && *c != EXPR {
                        *c -= 1;
                    }
                };
                t.unique.iter_mut().for_each(|u| u.columns.iter_mut().for_each(shift));
                t.indexes.iter_mut().for_each(|x| x.columns.iter_mut().for_each(shift));
                for m in t.unique.iter_mut().filter_map(|u| u.more.as_mut()).chain(t.indexes.iter_mut().filter_map(|x| x.more.as_mut())) {
                    if !m.include.is_empty() {
                        Arc::make_mut(m).include.iter_mut().for_each(shift);
                    }
                }
                for f in t.fkeys.iter_mut() {
                    f.columns.iter_mut().for_each(shift);
                    if let Some(d) = f.del_set_cols.as_mut() {
                        d.iter_mut().for_each(shift);
                    }
                }
                rewrite = true;
            }
            AlterAction::DropConstraint { name, .. }
                if t.columns.iter().any(|c| c.not_null && crate::syscat::not_null_name(&t, c) == *name) =>
            {
                let i = t.columns.iter().position(|c| c.not_null && crate::syscat::not_null_name(&t, c) == *name).unwrap();
                if t.unique.iter().any(|u| u.primary && u.columns.contains(&i)) {
                    return pg_err!("42P16", "column \"{}\" is in a primary key", t.columns[i].name);
                }
                in_replica_identity(&t, i)?;
                t.columns[i].not_null = false;
                t.columns[i].inh.not_valid = false;
                t.columns[i].not_null_name = None;
            }
            AlterAction::DropConstraint { name, .. } if t.checks.iter().any(|c| &c.name == name) => {
                t.checks.retain(|c| &c.name != name);
            }
            AlterAction::DropConstraint { name, .. } if t.fkeys.iter().any(|f| &f.name == name) => {
                t.fkeys.retain(|f| &f.name != name);
            }
            AlterAction::DropConstraint { name, if_exists, cascade } => {
                let Some(k) = t.unique.iter().position(|u| &u.name == name) else {
                    if *if_exists {
                        notices.push(("NOTICE", format!("constraint \"{name}\" of relation \"{}\" does not exist, skipping", t.name)));
                        continue;
                    }
                    return pg_err!(code::UNDEFINED_OBJECT, "constraint \"{name}\" of relation \"{}\" does not exist", t.name);
                };
                // foreign keys of other tables use the constraint's index
                let ucols: BTreeSet<String> = t.unique[k].columns.iter().map(|&c| t.columns[c].name.clone()).collect();
                let deps: Vec<(String, String)> = cat
                    .referencing(&old.name)
                    .into_iter()
                    .filter(|(c, f)| c.oid != t.oid && f.ref_columns.iter().cloned().collect::<BTreeSet<_>>() == ucols)
                    .map(|(c, f)| (c.name.clone(), f.name.clone()))
                    .collect();
                if !deps.is_empty() {
                    if !*cascade {
                        let lines: Vec<String> = deps.iter().map(|(c, f)| format!("constraint {f} on table {} depends on index {}", names::shown(c), names::shown(&names::beside(&t.name, name)))).collect();
                        return Err(PgError::new("2BP01", format!("cannot drop constraint {name} on table {} because other objects depend on it", names::shown(&t.name)))
                            .with_detail(lines.join("\n"))
                            .with_hint("Use DROP ... CASCADE to drop the dependent objects too."));
                    }
                    notices.push(("NOTICE", cascade_notice(&deps.iter().map(|(c, f)| format!("constraint {f} on table {}", names::shown(c))).collect::<Vec<_>>())));
                    cascade_drops.extend(deps);
                }
                if t.unique[k].primary {
                    let what = format!("constraint {name} on table {}", names::shown(&t.name));
                    let views = crate::views::keyed_views(cat, info, old.oid, &what);
                    if !views.is_empty() {
                        if !*cascade {
                            return Err(crate::views::dependency_error(cat, &what, "drop", &views));
                        }
                        notices.push(("NOTICE", cascade_notice(&views.iter().map(|v| crate::views::described(cat, &v.0)).collect::<Vec<_>>())));
                        for v in &views {
                            crate::views::drop_row(storage, txn, cat, &v.0)?;
                        }
                    }
                }
                let u = t.unique.remove(k);
                if u.primary {
                    // rows move to a hidden row-id key
                    rewrite = true;
                } else {
                    t.indexes.retain(|x| !(x.constraint && x.name == u.name));
                }
            }
            AlterAction::AlterType { column, type_name, collate, using, loc } => {
                let i = col_of(&t, column)?;
                if let Some(v) = crate::views::views_using_column(cat, info, &old.name, column).first() {
                    return Err(PgError::new(code::FEATURE_NOT_SUPPORTED, "cannot alter type of a column used by a view or rule")
                        .with_detail(format!("rule _RETURN on {} depends on column \"{column}\".", crate::views::described(cat, v))));
                }
                if let Some((_, r)) = crate::colrefs::rules_using(cat, info, &old.name, column).first() {
                    return Err(PgError::new(code::FEATURE_NOT_SUPPORTED, "cannot alter type of a column used by a view or rule")
                        .with_detail(format!("{} depends on column \"{column}\".", r.describe(cat))));
                }
                if let Some(g) = crate::trigger::using_column(cat, old.oid, column).first() {
                    return Err(PgError::new(code::FEATURE_NOT_SUPPORTED, "cannot alter type of a column used in a trigger definition")
                        .with_detail(format!("{} depends on column \"{column}\".", crate::trigger::describe(cat, g))));
                }
                if let Some(p) = crate::policy::using_column(cat, old, column).first() {
                    return Err(PgError::new(code::FEATURE_NOT_SUPPORTED, "cannot alter type of a column used in a policy definition")
                        .with_detail(format!("{} depends on column \"{column}\".", p.describe(cat))));
                }
                if let Some((p, m)) = crate::publication::filtering_by(cat, old, column) {
                    return Err(PgError::new(code::FEATURE_NOT_SUPPORTED, "cannot alter type of a column used by a publication WHERE clause")
                        .with_detail(format!("{} depends on column \"{column}\".", m.describe(cat, p))));
                }
                if let Some(k) = (0..t.columns.len()).find(|&k| crate::generated::uses_any(&t, k, &[column])) {
                    return Err(PgError::new(code::FEATURE_NOT_SUPPORTED, "cannot alter type of a column used by a generated column")
                        .with_detail(format!("Column \"{column}\" is used by generated column \"{}\".", t.columns[k].name)));
                }
                crate::statext::column_retyped(storage, txn, cat, old, column)?;
                let generated = t.columns[i].generated;
                if generated.is_some() && using.is_some() {
                    return Err(crate::analyze::errpos(PgError::new("42611", "cannot specify USING when altering type of generated column").with_detail(crate::generated::detail(column)), loc.get()));
                }
                let to = type_name.resolve()?;
                crate::typecmds::check_member(&to, crate::pgtype::row_type(old.oid))?;
                let from = t.columns[i].ty.clone();
                if t.foreign.is_some() {
                    // (without rows there is nothing to cast)
                    if using.is_some() {
                        return pg_err!(code::WRONG_OBJECT_TYPE, "\"{}\" is not a table", names::bare(&t.name));
                    }
                    crate::typecmds::used_by_column(cat, crate::pgtype::row_type(old.oid), &format!("cannot alter foreign table \"{}\" because ", names::bare(&old.name)), "uses its row type")?;
                }
                let e = match (&src[i], using) {
                    (ColSrc::Old(_), None) if t.foreign.is_some() => BExpr::Const(Datum::Null),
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
                        if crate::pgcat::user_cast(from.oid(), to.oid()).is_some() {
                            let mut b = Binder::new(cat, info, &[]);
                            b.push_table_scope(old, None);
                            b.coerce_assign(BExpr::Column(*j), &old.columns[*j].ty, column, &to)?
                        } else {
                            BExpr::Cast { expr: Box::new(BExpr::Column(*j)), from: old.columns[*j].ty.clone(), to: to.clone(), explicit: false }
                        }
                    }
                    _ => return pg_err!(code::FEATURE_NOT_SUPPORTED, "changing the type of column \"{column}\" twice in one ALTER TABLE is not implemented yet"),
                };
                if t.columns[i].serial && !to.is_integer() {
                    return pg_err!(code::FEATURE_NOT_SUPPORTED, "changing a serial column to a non-integer type is not implemented yet");
                }
                if generated.is_some() {
                    let mut x = t.clone();
                    x.columns[i].ty = to.clone();
                    crate::generated::check(cat, info, &x, i).map_err(|e| {
                        if e.sqlstate == code::DATATYPE_MISMATCH { PgError::new(code::DATATYPE_MISMATCH, format!("generation expression for column \"{column}\" cannot be cast automatically to type {}", to.name())) } else { e }
                    })?;
                } else if let Some(d) = &t.columns[i].default {
                    check_default(cat, info, d, column, &to).map_err(|_| {
                        PgError::new(code::DATATYPE_MISMATCH, format!("default for column \"{column}\" cannot be cast automatically to type {}", to.name()))
                    })?;
                }
                if using.as_ref().is_some_and(|u| !matches!(u, Expr::ColumnRef(..))) || crate::event_trigger::needs_rewrite(&t.columns[i].ty, &to, info) {
                    reason |= 4;
                }
                t.columns[i].collation = crate::collate::of_column(&to, collate.as_ref())?;
                t.columns[i].ty = to;
                t.columns[i].large = Default::default();
                src[i] = ColSrc::Expr(e);
                // (ATPrepAlterColumnType(): so does the sequence of an
                // identity column)
                if t.columns[i].identity.is_some() && !t.columns[i].inh.identity {
                    let ty = t.columns[i].ty.clone();
                    if let Some(s) = &mut t.columns[i].seq {
                        let (mut last, mut called) = (s.params.start, false);
                        crate::sequence::init_params(&[], true, false, Some(&ty), &mut s.params, &mut last, &mut called)?;
                    }
                }
                // (the indexes on it are made again, without their targets)
                for k in 0..t.indexes.len() {
                    if t.indexes[k].uses(&t, i)
                        && let Some(m) = &mut t.indexes[k].more
                        && m.options.iter().any(|o| o.target.is_some())
                    {
                        Arc::make_mut(m).options.iter_mut().for_each(|o| o.target = None);
                    }
                }
                rewrite = true;
                retype = true;
            }
            AlterAction::SetExpression { column, expr } => {
                // ATExecSetExpression()
                let i = col_of(&t, column)?;
                let Some(kind) = t.columns[i].generated else {
                    return pg_err!("55000", "column \"{column}\" of relation \"{}\" is not a generated column", t.name);
                };
                if kind == 'v' && crate::publication::included(cat, old.oid) {
                    return Err(PgError::new(code::FEATURE_NOT_SUPPORTED, "ALTER TABLE / SET EXPRESSION is not supported for virtual generated columns in tables that are part of a publication")
                        .with_detail(format!("Column \"{column}\" of relation \"{}\" is a virtual generated column.", names::bare(&t.name))));
                }
                t.columns[i].default = Some(expr.clone());
                crate::generated::check(cat, info, &t, i)?;
                if kind == crate::generated::STORED {
                    crate::typecmds::used_by_column(cat, crate::pgtype::row_type(old.oid), &format!("cannot alter table \"{}\" because ", names::bare(&old.name)), "uses its row type")?;
                }
                computed.insert(column.clone());
                rewrite |= kind == crate::generated::STORED;
                reason |= if kind == crate::generated::STORED { 2 } else { 0 };
                check_nulls |= t.columns[i].not_null;
                for c in t.checks.iter().filter(|c| c.enforced && !c.not_valid) {
                    let whole = crate::generated::reference(&t, &c.expr, "", true).is_some();
                    if (whole || crate::ri::check_columns(&t, &c.expr).contains(column)) && !verify_checks.contains(&c.name) {
                        verify_checks.push(c.name.clone());
                    }
                }
                for f in t.fkeys.iter().filter(|f| f.enforced && !f.not_valid && f.columns.contains(&i)) {
                    verify_fkeys.push(f.name.clone());
                }
            }
            AlterAction::SetStorage { column, storage } => {
                let i = col_of(&t, column)?;
                let ty = &t.columns[i].ty;
                t.columns[i].large.storage = Some(crate::catalog::storage_of(ty, storage)?).filter(|c| crate::syscat::type_storage(ty) != c.to_string());
            }
            AlterAction::SetStatistics { column, target } => {
                if column.starts_with('\u{1}') {
                    return pg_err!(code::FEATURE_NOT_SUPPORTED, "cannot refer to non-index column by number");
                }
                let target = statistics_target(*target, &mut notices)?;
                let i = col_or_system(&t, column)?;
                if t.columns[i].generated == Some(crate::generated::VIRTUAL) {
                    return pg_err!(code::FEATURE_NOT_SUPPORTED, "cannot alter statistics on virtual generated column \"{column}\"");
                }
                t.columns[i].tuning.target = target;
            }
            AlterAction::SetColumnOptions { column, options, reset } => {
                // ATExecSetOptions()
                let i = col_or_system(&t, column)?;
                let given: Vec<crate::reloptions::RelOption> = options.iter().filter(|o| o.namespace.is_some() || o.name != "pg_attver").cloned().collect();
                let new = crate::reloptions::changed(&t.columns[i].tuning.options, &given, *reset)?;
                crate::reloptions::check_column_options(&new)?;
                t.columns[i].tuning.options = new;
            }
            AlterAction::SetTablespace(n) => {
                let to = crate::tablespace::destination(cat, info, n)?;
                if a.actions.iter().filter(|x| matches!(x, AlterAction::SetTablespace(_))).count() > 1 {
                    return pg_err!(code::SYNTAX_ERROR, "cannot have multiple SET TABLESPACE subcommands");
                }
                if let Some(space) = crate::tablespace::moves(t.tablespace, to)? {
                    t.tablespace = space;
                    if !t.partitioned() {
                        storage.place(txn, t.oid, space);
                    }
                }
            }
            AlterAction::SetCompression { column, method } => {
                let i = col_of(&t, column)?;
                t.columns[i].large.compression = crate::catalog::compression_of(&t.columns[i].ty, method)?;
            }
            AlterAction::DropExpression { column, if_exists } => {
                // ATExecDropExpression()
                let i = col_of(&t, column)?;
                match t.columns[i].generated {
                    Some(crate::generated::VIRTUAL) => {
                        return Err(PgError::new(code::FEATURE_NOT_SUPPORTED, "ALTER TABLE / DROP EXPRESSION is not supported for virtual generated columns")
                            .with_detail(format!("Column \"{column}\" of relation \"{}\" is a virtual generated column.", t.name)));
                    }
                    Some(_) => (t.columns[i].generated, t.columns[i].default) = (None, None),
                    None if *if_exists => notices.push(("NOTICE", format!("column \"{column}\" of relation \"{}\" is not a generated column, skipping", t.name))),
                    None => return pg_err!("55000", "column \"{column}\" of relation \"{}\" is not a generated column", t.name),
                }
            }
            AlterAction::SetDefault { column, default } => {
                let i = col_of(&t, column)?;
                if let Some(k) = t.columns[i].generated {
                    let e = PgError::new(code::SYNTAX_ERROR, format!("column \"{column}\" of relation \"{}\" is a generated column", t.name));
                    return Err(match (default, k) {
                        (Some(_), _) => e.with_hint("Use ALTER TABLE ... ALTER COLUMN ... SET EXPRESSION instead."),
                        (None, crate::generated::STORED) => e.with_hint("Use ALTER TABLE ... ALTER COLUMN ... DROP EXPRESSION instead."),
                        _ => e,
                    });
                }
                if let Some(d) = default {
                    check_default(cat, info, d, column, &t.columns[i].ty)?;
                }
                if default.is_some() && t.columns[i].identity.is_some() {
                    return pg_err!(code::SYNTAX_ERROR, "column \"{column}\" of relation \"{}\" is an identity column", t.name);
                }
                // a serial column's default is its sequence's nextval();
                // replacing or dropping it leaves the sequence owned by the
                // column, as PostgreSQL's dependency does
                let c = &mut t.columns[i];
                c.serial = false;
                c.default = default.as_ref().map(canonical_default);
                if let (Some(d), Some(s)) = (&c.default, &c.seq)
                    && crate::sequence::default_is_nextval_of(d, &s.name)
                {
                    c.serial = true;
                    c.default = None;
                }
            }
            AlterAction::SetNotNull { column, not_null } => {
                let i = col_of(&t, column)?;
                if !*not_null && t.columns[i].identity.is_some() {
                    return pg_err!(code::SYNTAX_ERROR, "column \"{column}\" of relation \"{}\" is an identity column", t.name);
                }
                if !*not_null && t.unique.iter().any(|u| u.primary && u.columns.contains(&i)) {
                    return pg_err!("42P16", "column \"{column}\" is in a primary key");
                }
                if !*not_null {
                    in_replica_identity(&t, i)?;
                }
                if t.columns[i].not_null != *not_null {
                    // a new NOT NULL constraint is named after the current table and column
                    t.columns[i].not_null_name = None;
                }
                t.columns[i].not_null = *not_null;
                t.columns[i].inh.not_valid = false;
                check_nulls |= *not_null;
            }
            AlterAction::RenameColumn { from, to } => {
                check_attribute_name(to)?;
                let Some(i) = t.column_index(from) else {
                    return pg_err!(code::UNDEFINED_COLUMN, "column \"{from}\" does not exist");
                };
                if t.column_index(to).is_some() {
                    return pg_err!(code::DUPLICATE_COLUMN, "column \"{to}\" of relation \"{}\" already exists", t.name);
                }
                freeze_seq_names(&mut t);
                crate::trigger::rename_column(storage, txn, cat, old.oid, from, to)?;
                crate::statext::column_renamed(storage, txn, cat, old, from, to)?;
                crate::publication::column_renamed(storage, txn, cat, old, from, to)?;
                crate::foreign::column_renamed(&mut t, from, to);
                crate::statistics::rename_column(storage, txn, old.oid, from, to)?;
                t.columns[i].name = to.clone();
                t.rename_comment(crate::catalog::CommentTarget::Column(from.clone()), crate::catalog::CommentTarget::Column(to.clone()));
                if let Some(p) = &mut t.partition_by {
                    for k in &mut Arc::make_mut(p).keys {
                        if k.name.as_ref() == Some(from) {
                            k.name = Some(to.clone());
                        }
                        k.expr.iter_mut().for_each(|e| rename_column_refs(e, from, to));
                    }
                }
                for c in t.columns.iter_mut().filter(|c| c.generated.is_some()) {
                    c.default.iter_mut().for_each(|e| rename_column_refs(e, from, to));
                }
                for x in t.indexes.iter_mut().filter_map(|x| x.more.as_mut()) {
                    Arc::make_mut(x).each_expr_mut().for_each(|e| rename_column_refs(e, from, to));
                }
                // CHECK expressions and foreign keys name the column
                for c in t.checks.iter_mut() {
                    rename_column_refs(&mut c.expr, from, to);
                }
                let tname = t.name.clone();
                for f in t.fkeys.iter_mut().filter(|f| f.ref_table == tname) {
                    f.ref_columns.iter_mut().filter(|c| *c == from).for_each(|c| *c = to.clone());
                }
                renamed_cols.push((from.clone(), to.clone()));
            }
            AlterAction::RenameTable { .. } => return pg_err!(code::INTERNAL_ERROR, "RENAME stands alone"),
            AlterAction::SetSchema { .. } => return pg_err!(code::FEATURE_NOT_SUPPORTED, "ALTER TABLE ... SET SCHEMA with other actions is not implemented"),
            AlterAction::RenameConstraint { from, to } if t.checks.iter().any(|c| &c.name == from) || t.fkeys.iter().any(|f| &f.name == from) => {
                if own_constraint_names(&t).contains(to) {
                    return pg_err!("42710", "constraint \"{to}\" for relation \"{}\" already exists", t.name);
                }
                for c in t.checks.iter_mut().filter(|c| &c.name == from) {
                    c.name = to.clone();
                }
                t.rename_comment(crate::catalog::CommentTarget::Constraint(from.clone()), crate::catalog::CommentTarget::Constraint(to.clone()));
                for f in t.fkeys.iter_mut().filter(|f| &f.name == from) {
                    f.name = to.clone();
                }
            }
            AlterAction::OwnerTo { .. } => {}
            AlterAction::Inherit { .. } | AlterAction::AttachPartition { .. } | AlterAction::DetachPartition { .. } | AlterAction::AlterConstraint { .. } => return pg_err!(code::INTERNAL_ERROR, "not for one table"),
            AlterAction::RowSecurity { enabled, forced, .. } => crate::policy::set_flags(storage, txn, cat, old.oid, *enabled, *forced)?,
            AlterAction::EnableRule { name, state } => crate::rules::enable(storage, txn, cat, &t.name, name, *state)?,
            AlterAction::EnableTrigger { which, state } => crate::trigger::enable(storage, txn, cat, old.oid, &t.name, which, *state, false)?,
            AlterAction::AddIdentity { column, always, options } => {
                let i = col_of(&t, column)?;
                crate::sequence::add_identity(cat, &mut t, i, *always, options)?;
            }
            AlterAction::SetIdentity { column, always, options } => {
                let i = col_of(&t, column)?;
                crate::sequence::set_identity(storage, &mut t, i, *always, options)?;
            }
            AlterAction::DropIdentity { column, if_exists } => {
                let i = col_of(&t, column)?;
                if !crate::sequence::drop_identity(&mut t, i, *if_exists)? {
                    notices.push(("NOTICE", format!("column \"{column}\" of relation \"{}\" is not an identity column, skipping", t.name)));
                }
            }
            AlterAction::RenameConstraint { from, to } => {
                let Some(k) = t.unique.iter().position(|u| &u.name == from) else {
                    return pg_err!(code::UNDEFINED_OBJECT, "constraint \"{from}\" for table \"{}\" does not exist", t.name);
                };
                if name_taken(cat, &t, to) {
                    return pg_err!(code::DUPLICATE_TABLE, "relation \"{to}\" already exists");
                }
                t.unique[k].name = to.clone();
                t.rename_comment(crate::catalog::CommentTarget::Constraint(from.clone()), crate::catalog::CommentTarget::Constraint(to.clone()));
                t.rename_comment(crate::catalog::CommentTarget::Index(from.clone()), crate::catalog::CommentTarget::Index(to.clone()));
                for x in t.indexes.iter_mut().filter(|x| x.constraint && &x.name == from) {
                    x.name = to.clone();
                }
            }
        }
    }
    let new_fkeys: Vec<_> = t.fkeys.iter().filter(|f| !old.fkeys.iter().any(|o| o.name == f.name)).cloned().collect();
    lock_referenced(storage, txn, cat, &old.name, &new_fkeys)?;
    for f in &new_fkeys {
        crate::trigger::key_added(storage, txn, cat, old.oid, &f.name)?;
    }

    if retype {
        // the constraints as pg_get_constraintdef() has them, with the
        // types that they had (ATPostAlterTypeParse())
        names::enter(cat, info);
        for c in t.checks.iter_mut() {
            if old.checks.iter().any(|o| o.name == c.name)
                && let Ok(mut e) = crate::parser::parse_expr(&crate::syscat::check_expr_sql(old, &c.expr, false))
            {
                crate::resolve::kept(cat, info, |w| w.expr(&mut e));
                c.expr = e;
            }
        }
        for c in &t.checks {
            crate::ri::validate_check(cat, info, &t, &c.expr).map_err(|e| PgError { position: None, ..e })?;
            if c.enforced && !verify_checks.contains(&c.name) {
                verify_checks.push(c.name.clone());
            }
        }
        for x in &mut t.indexes {
            indexing::retype(cat, info, old, x);
        }
        for k in 0..t.fkeys.len() {
            resolve_fkey(cat, &t, k)?;
        }
    }

    // rows of this table that are values elsewhere
    let row_type = crate::pgtype::row_type(old.oid);
    let filled = |c: &Column| c.default.as_ref().is_some_and(|d| !matches!(d, Expr::Literal(crate::ast::Literal::Null, _))) || c.serial || c.identity.is_some() || crate::domains::type_default(&c.ty).is_some();
    if src.iter().zip(&t.columns).any(|(s, c)| matches!(s, ColSrc::Expr(_)) || (matches!(s, ColSrc::Default) && filled(c))) {
        crate::typecmds::used_by_column(cat, row_type, &format!("cannot alter table \"{}\" because ", names::bare(&old.name)), "uses its row type")?;
    }
    let shape: Vec<Option<usize>> = src.iter().map(|s| if let ColSrc::Old(i) = s { Some(*i) } else { None }).collect();
    let same = shape.len() == old.columns.len() && shape.iter().enumerate().all(|(i, f)| *f == Some(i));
    if !same && !src.iter().any(|s| matches!(s, ColSrc::Expr(_))) {
        crate::typecmds::reshape(storage, txn, cat, info, row_type, &shape)?;
    }

    let mut elsewhere = BTreeSet::new();
    if t.columns.iter().any(|c| c.not_null && c.not_null_name.is_none() && !old.columns.iter().any(|x| x.name == c.name && x.not_null && x.not_null_name.is_none())) {
        for x in cat.tables.values().filter(|x| x.oid != t.oid && names::schema_of(&x.name) == names::schema_of(&t.name)) {
            elsewhere.extend(own_constraint_names(x));
        }
    }
    name_not_nulls(&mut t, Some(old), &|n| elsewhere.contains(n));

    // new serial and identity columns' sequences
    crate::sequence::create_column_sequences(storage, &mut t);

    let new_indexes: Vec<bool> = t.indexes.iter().map(|x| x.oid == 0 || (rewrite && !t.partitioned())).collect();
    let need_rows = rewrite || check_nulls || new_indexes.iter().any(|b| *b) || !verify_checks.is_empty();
    let mut rows: Vec<(Vec<Datum>, Row)> = Vec::new();
    if !t.partitioned() {
        crate::event_trigger::table_rewrite(txn, cat, info, t.oid, reason)?;
    }
    if need_rows {
        let old_rows = match &by_index {
            Some(i) => rows_in_order(storage, txn, old, i)?,
            None => storage.scan(txn, old.oid)?,
        };
        let source = TxnRows { storage, txn, catalog: cat };
        let ectx = ExecCtx::new(cat, &source, &[], info);
        let rules = crate::ri::compile_checks(cat, info, &t)?;
        for (key, row) in &old_rows {
            let new_row = if rewrite {
                let mut r = Vec::with_capacity(src.len());
                for (j, sc) in src.iter().enumerate() {
                    r.push(match sc {
                        ColSrc::Old(i) => row[*i].clone(),
                        ColSrc::Default => eval_default(&source, cat, &t, j, info)?,
                        ColSrc::Expr(e) => eval(e, row, &ectx, None)?,
                    });
                }
                let values = rules.stored.iter().filter(|(i, _)| computed.contains(&t.columns[*i].name)).map(|(i, e)| Ok((*i, eval(e, &r, &ectx, None)?))).collect::<PgResult<Vec<_>>>()?;
                for (i, d) in values {
                    r[i] = d;
                }
                r
            } else {
                row.clone()
            };
            if check_nulls {
                for (c, d) in t.columns.iter().zip(&new_row) {
                    if c.never_null() && d.is_null() && c.generated != Some(crate::generated::VIRTUAL) {
                        return pg_err!(code::NOT_NULL_VIOLATION, "column \"{}\" of relation \"{}\" contains null values", c.name, t.name);
                    }
                }
                if let Some(i) = rules.null_virtual(&t, &new_row, &ectx)? {
                    return pg_err!(code::NOT_NULL_VIOLATION, "column \"{}\" of relation \"{}\" contains null values", t.columns[i].name, t.name);
                }
            }
            rows.push((key.clone(), new_row));
        }
        // ATRewriteTable(): new CHECK constraints hold for every row
        if !verify_checks.is_empty() {
            let checks: Vec<(String, BExpr)> = rules.checks.into_iter().filter(|(n, _)| verify_checks.contains(n)).collect();
            for (_, row) in &rows {
                for (n, e) in &checks {
                    if eval(e, row, &ectx, None)? == Datum::Bool(false) {
                        return pg_err!(code::CHECK_VIOLATION, "check constraint \"{n}\" of relation \"{}\" is violated by some row", t.name);
                    }
                }
            }
        }
        if rewrite {
            for (key, _) in &old_rows {
                storage.write(txn, old.oid, key.clone(), WriteMode::Move, None)?;
            }
            let pk = t.unique.iter().find(|u| u.primary).cloned();
            for (key, row) in rows.iter_mut() {
                *key = tree_key(storage, &t, row);
                if let Some(u) = &pk {
                    crate::exclusion::not_empty(&t, &u.columns, u.more.as_deref(), key)?;
                }
                if storage.write_row(txn, old.oid, key.clone(), WriteMode::Insert, row.clone(), t.rules())? == Write::Duplicate {
                    let pk = pk.as_ref().unwrap();
                    let names: Vec<&str> = pk.columns.iter().map(|&c| t.columns[c].name.as_str()).collect();
                    let vals: Vec<Datum> = pk.columns.iter().map(|&c| row[c].clone()).collect();
                    return Err(PgError::new(code::UNIQUE_VIOLATION, format!("could not create unique index \"{}\"", pk.name))
                        .with_detail(format!("Key ({})=({}) is duplicated.", names.join(", "), format_row(&vals))));
                }
            }
            if let Some((u, m)) = pk.as_ref().and_then(|u| Some((u, u.more.as_deref()?))) {
                let keys: Vec<String> = u.columns.iter().map(|&c| crate::pgcat::quote_identifier(&t.columns[c].name)).collect();
                for (key, _) in &rows {
                    exclusive(storage, txn, &t, (old.oid, &u.name, &keys.join(", ")), m, key, key)?;
                }
            }
            if pk.is_some() && !old.unique.iter().any(|u| u.primary) {
                crate::statistics::counted(storage, txn, &t, &rows, false)?;
            }
        }
    }

    // indexes: drop the trees that go away or get rebuilt, build the new ones
    for oi in &old.indexes {
        let kept = t.indexes.iter().zip(&new_indexes).any(|(x, rebuild)| !rebuild && x.oid == oi.oid);
        if !kept {
            storage.transfer_predicate_locks(oi.oid, old.oid);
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
        crate::tablespace::place_index(storage, txn, &t, &idx);
        fill_index(storage, txn, (cat, info), &t, &idx, &rows).map_err(|e| if retype { PgError { position: None, ..e } } else { e })?;
    }

    // catalog: replace the table's and its indexes' definitions
    storage.write(txn, CATALOG_TREE, vec![Datum::Text(old.name.clone())], WriteMode::Delete, None)?;
    for oi in &old.indexes {
        storage.write(txn, CATALOG_TREE, vec![Datum::Text(names::beside(&old.name, &oi.name))], WriteMode::Delete, None)?;
    }
    catalog_insert(storage, txn, &t.name, t.oid, &table_sql(&t), "table")?;
    for x in &t.indexes {
        catalog_insert(storage, txn, &names::beside(&t.name, &x.name), x.oid, &index_sql(&t, x), if x.constraint { "constraint" } else { "index" })?;
    }
    // other tables: their foreign keys follow renames, or go with CASCADE
    let mut cat2 = cat.clone();
    cat2.tables.remove(&old.name);
    cat2.tables.insert(t.name.clone(), t.clone());
    for (c, fk) in cat.referencing(&old.name) {
        if c.oid == t.oid || (renamed_cols.is_empty() && !cascade_drops.iter().any(|(x, _)| *x == c.name)) {
            continue;
        }
        let _ = fk;
        let mut ct = cat2.tables[&c.name].clone();
        ct.fkeys.retain(|f| !cascade_drops.iter().any(|(x, n)| *x == c.name && *n == f.name));
        for f in ct.fkeys.iter_mut().filter(|f| f.ref_table == old.name) {
            for (from, to) in &renamed_cols {
                f.ref_columns.iter_mut().filter(|x| *x == from).for_each(|x| *x = to.clone());
            }
        }
        storage.mark_ddl(txn, ct.oid)?;
        write_table_def(storage, txn, &ct)?;
        cat2.tables.insert(ct.name.clone(), ct);
    }
    // RI_Initial_Check() for new or validated foreign keys
    for n in &verify_fkeys {
        let t2 = &cat2.tables[&t.name];
        if let Some(fk) = t2.fkeys.iter().find(|f| &f.name == n) {
            crate::ri::initial_check(storage, txn, &cat2, info, t2, fk)?;
        }
    }
    if retype {
        for (c, _) in cat2.referencing(&t.name) {
            for k in 0..c.fkeys.len() {
                if c.fkeys[k].ref_table == t.name {
                    resolve_fkey(&cat2, c, k)?;
                }
            }
        }
    }
    let mut r = ExecResult::command("ALTER TABLE");
    r.notices = notices;
    Ok(r)
}

/// CommentObject(): COMMENT ON ... IS 'text' (NULL or '' removes it)
fn comment_on(storage: &Storage, txn: &Txn, cat: &Catalog, on: &crate::ast::CommentOn, text: Option<&str>) -> PgResult<ExecResult> {
    use crate::ast::CommentOn as O;
    use crate::catalog::CommentTarget as T;
    let text = text.filter(|s| !s.is_empty()).map(str::to_string);
    let table = |n: &str| -> PgResult<&Table> {
        match cat.tables.get(n) {
            Some(t) => Ok(t),
            None if matches!(on, O::MatView(_)) && cat.relation_exists(n) => pg_err!(code::WRONG_OBJECT_TYPE, "\"{n}\" is not a materialized view"),
            None if cat.sequences.contains_key(n) || cat.relation_exists(n) => pg_err!(code::WRONG_OBJECT_TYPE, "\"{n}\" is not a table"),
            None => Err(cat.missing(n)),
        }
    };
    if let O::Column(n, c) = on
        && !cat.relation_exists(n)
        && let Some(ty) = cat.types.named(n).or_else(|| crate::pgtype::find(&cat.types, &names::path(), n)).and_then(|o| cat.types.get(o)).filter(|t| t.own())
    {
        return crate::typecmds::comment_attribute(storage, txn, ty, c, text);
    }
    // a view's comments
    let view_target = match on {
        O::View(n) => match cat.views.get(n) {
            Some(v) => Some((v, T::Table)),
            None if cat.relation_exists(n) => return pg_err!(code::WRONG_OBJECT_TYPE, "\"{n}\" is not a view"),
            None => return Err(cat.missing(n)),
        },
        O::Column(n, c) if let Some(v) = cat.views.get(n) => {
            if !v.columns.iter().any(|x| &x.0 == c) {
                return pg_err!(code::UNDEFINED_COLUMN, "column \"{c}\" of relation \"{}\" does not exist", names::dotted(n));
            }
            Some((v, T::Column(c.clone())))
        }
        _ => None,
    };
    if let Some((v, target)) = view_target {
        let mut v = v.clone();
        match text {
            Some(s) => {
                v.comments.insert(target, s);
            }
            None => {
                v.comments.remove(&target);
            }
        }
        storage.mark_ddl_shared(txn, v.oid)?;
        crate::views::write_view(storage, txn, &v)?;
        return Ok(ExecResult::command("COMMENT"));
    }
    let (t, target) = match on {
        O::Role(_) | crate::ast::CommentOn::LargeObject(_) => unreachable!("roles.rs does it"),
        O::Type(_) | O::Domain(_) | O::DomainConstraint(..) => unreachable!("typecmds.rs does these"),
        O::View(_) | O::Function(..) | O::Trigger(..) | O::Rule(..) | O::Policy(..) | O::Statistics(_) | O::Publication(_) | O::Subscription(_) => unreachable!(),
        O::ForeignTable(n) => {
            let t = table(n)?;
            if t.foreign.is_none() {
                return pg_err!(code::WRONG_OBJECT_TYPE, "\"{}\" is not a foreign table", names::bare(n));
            }
            (t, T::Table)
        }
        O::Table(n) if cat.tables.get(n).is_some_and(|t| t.foreign.is_some()) => return pg_err!(code::WRONG_OBJECT_TYPE, "\"{}\" is not a table", names::bare(n)),
        O::Table(n) | O::MatView(n) => {
            let t = table(n)?;
            if t.matview.is_some() != matches!(on, O::MatView(_)) {
                return pg_err!(code::WRONG_OBJECT_TYPE, "\"{n}\" is not a {}", if t.matview.is_some() { "table" } else { "materialized view" });
            }
            (t, T::Table)
        }
        O::Column(n, c) => {
            let t = table(n)?;
            if t.column_index(c).is_none() {
                return pg_err!(code::UNDEFINED_COLUMN, "column \"{c}\" of relation \"{}\" does not exist", names::dotted(n));
            }
            (t, T::Column(c.clone()))
        }
        O::Constraint(c, n) => {
            let t = table(n)?;
            let mut names = own_constraint_names(t);
            names.extend(t.columns.iter().filter(|x| x.not_null).map(|x| crate::syscat::not_null_name(t, x)));
            if !names.contains(c) {
                return pg_err!(code::UNDEFINED_OBJECT, "constraint \"{c}\" for table \"{n}\" does not exist");
            }
            (t, T::Constraint(c.clone()))
        }
        O::Index(n) => {
            match cat.index_owner(n) {
                Some(t) => (t, T::Index(names::bare(n).to_string())),
                None if cat.relation_exists(n) => return pg_err!(code::WRONG_OBJECT_TYPE, "\"{n}\" is not an index"),
                None => return Err(cat.missing(n)),
            }
        }
        O::Sequence(n) => {
            let Some(s) = cat.sequences.get(n) else {
                if cat.relation_exists(n) {
                    return pg_err!(code::WRONG_OBJECT_TYPE, "\"{n}\" is not a sequence");
                }
                return Err(cat.missing(n));
            };
            crate::sequence::set_comment(storage, txn, cat, s, text)?;
            return Ok(ExecResult::command("COMMENT"));
        }
        O::Operator(_) | O::Cast(..) | O::OpObject { .. } | O::TextSearch(..) => return pg_err!(code::INTERNAL_ERROR, "not a comment of a table"),
        O::Schema(s) => {
            return crate::schema::comment(storage, txn, cat, s, text.as_deref());
        }
    };
    let mut t = t.clone();
    match text {
        Some(s) => {
            t.comments.insert(target, s);
        }
        None => {
            t.comments.remove(&target);
        }
    }
    storage.mark_ddl_shared(txn, t.oid)?;
    write_table_def(storage, txn, &t)?;
    Ok(ExecResult::command("COMMENT"))
}

/// NOT NULL constraints keep their names when the table or column is
/// renamed (sequence names are always stored).
pub(crate) fn freeze_seq_names(t: &mut Table) {
    let nn: Vec<String> = t.columns.iter().map(|c| crate::syscat::not_null_name(t, c)).collect();
    for (c, nn) in t.columns.iter_mut().zip(nn) {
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

fn alter_index_rename(storage: &Storage, txn: &Txn, cat: &Catalog, info: &SessionInfo, name: &str, to: &str, if_exists: bool) -> PgResult<ExecResult> {
    let Some(t) = cat.index_owner(name) else {
        // (RenameRelation(): another relation may have the name, too)
        if cat.relation_exists(name) {
            let a = AlterTableStmt { view: false, foreign: false, matview: false, only: false, table: name.into(), if_exists, actions: vec![AlterAction::RenameTable { to: to.into() }] };
            let mut r = alter_table(storage, txn, cat, info, &a)?;
            r.tag = "ALTER INDEX".into();
            return Ok(r);
        }
        if if_exists {
            return Ok(ExecResult::command("ALTER INDEX").with_notice(format!("relation \"{name}\" does not exist, skipping")));
        }
        return Err(cat.missing(name));
    };
    let taken = cat.relation_exists(to);
    let (name, to) = (names::bare(name), names::bare(to));
    let constraint = t.unique.iter().any(|u| u.name == name);
    if constraint {
        // renaming a constraint's index renames the constraint too
        let a = AlterTableStmt { view: false, foreign: false, matview: false, only: false, table: t.name.clone(), if_exists: false, actions: vec![AlterAction::RenameConstraint { from: name.into(), to: to.into() }] };
        alter_table(storage, txn, cat, info, &a)?;
        return Ok(ExecResult::command("ALTER INDEX"));
    }
    if taken || cat.tables.values().any(|x| names::schema_of(&x.name) == names::schema_of(&t.name) && x.unique.iter().any(|u| u.name == to)) {
        return pg_err!(code::DUPLICATE_TABLE, "relation \"{to}\" already exists");
    }
    storage.mark_ddl(txn, t.oid)?;
    let mut idx = t.indexes.iter().find(|i| i.name == name).unwrap().clone();
    storage.write(txn, CATALOG_TREE, vec![Datum::Text(names::beside(&t.name, &idx.name))], WriteMode::Delete, None)?;
    idx.name = to.to_string();
    catalog_insert(storage, txn, &names::beside(&t.name, &idx.name), idx.oid, &index_sql(t, &idx), "index")?;
    if t.comments.contains_key(&crate::catalog::CommentTarget::Index(name.to_string())) {
        let mut t2 = t.clone();
        t2.rename_comment(crate::catalog::CommentTarget::Index(name.to_string()), crate::catalog::CommentTarget::Index(to.to_string()));
        t2.indexes.iter_mut().filter(|i| i.name == name).for_each(|i| i.name = to.to_string());
        write_table_def(storage, txn, &t2)?;
    }
    Ok(ExecResult::command("ALTER INDEX"))
}

/// Adding a foreign key locks the referenced table too (the
/// ShareRowExclusiveLock of ATAddForeignKeyConstraint): a transaction that
/// doesn't know the constraint yet must not delete the rows it relies on.
/// The rows of a partitioned table are in its partitions.
pub(crate) fn lock_referenced(storage: &Storage, txn: &Txn, cat: &Catalog, table: &str, fkeys: &[crate::catalog::ForeignKey]) -> PgResult<()> {
    for fk in fkeys.iter().filter(|f| f.enforced && f.ref_table != table) {
        if let Some(p) = cat.tables.get(&fk.ref_table) {
            for x in if p.partitioned() { cat.inheritors(p) } else { vec![p] } {
                storage.mark_ddl_shared(txn, x.oid)?;
            }
        }
    }
    Ok(())
}

/// transformIndexConstraints(): a UNIQUE or EXCLUDE constraint with the same
/// definition as another one is left out, and gives its name to one without
fn without_repeated_keys(c: &CreateTableStmt) -> Option<CreateTableStmt> {
    // a key of a column by its place, or one of the table
    type At = (Option<usize>, usize);
    let mut all: Vec<(At, TableConstraint)> = Vec::new();
    for (i, cd) in c.columns.iter().enumerate() {
        for primary in [true, false] {
            if if primary { cd.primary_key } else { cd.unique } {
                all.push(((Some(i), !primary as usize), TableConstraint { columns: vec![cd.name.clone()], ..column_key(cd, primary) }));
            }
        }
    }
    for (k, tc) in c.constraints.iter().enumerate().filter(|(_, x)| x.check.is_none() && x.fk.is_none() && !x.not_null && !x.excluded) {
        all.push(((None, k), tc.clone()));
    }
    all.sort_by_key(|x| !x.1.primary);
    let method = |x: &TableConstraint| x.exclude.as_ref().map(|e| if e.method.is_empty() { "btree".to_string() } else { e.method.clone() });
    let same = |a: &TableConstraint, b: &TableConstraint| {
        let of = |x: &TableConstraint| (x.columns.clone(), (x.tail.include.clone(), x.tail.nulls_not_distinct), x.period, x.deferrable, x.initially_deferred, method(x), x.exclude.as_ref().map(|e| (e.elems.clone(), e.pred.clone(), e.tail.include.clone())));
        of(a) == of(b)
    };
    let mut kept: Vec<(At, TableConstraint)> = Vec::new();
    let (mut gone, mut named) = (Vec::new(), Vec::new());
    for (at, tc) in all {
        match kept.iter_mut().find(|(_, x)| !tc.primary && same(x, &tc)) {
            Some((to, x)) => {
                if x.name.is_none() && tc.name.is_some() {
                    x.name = tc.name.clone();
                    named.push((*to, tc.name));
                }
                gone.push(at);
            }
            None => kept.push((at, tc)),
        }
    }
    if gone.is_empty() {
        return None;
    }
    let mut c = CreateTableStmt { source: String::new(), ..c.clone() };
    for ((column, k), name) in named {
        match (column, k) {
            (Some(i), 0) => c.columns[i].pk_name = name,
            (Some(i), _) => c.columns[i].unique_name = name,
            (None, k) => c.constraints[k].name = name,
        }
    }
    gone.sort();
    for (column, k) in gone.into_iter().rev() {
        match column {
            Some(i) => c.columns[i].unique = false,
            None => {
                c.constraints.remove(k);
            }
        }
    }
    Some(c)
}

fn create_table(storage: &Storage, txn: &Txn, cat: &Catalog, info: &SessionInfo, c: &CreateTableStmt) -> PgResult<ExecResult> {
        let typed = match &c.of_type {
            Some(t) if !cat.relation_exists(&c.name) => Some(crate::typecmds::typed_table(cat, info, c, t)?),
            _ => None,
        };
        let c = typed.as_ref().unwrap_or(c);
        let less = without_repeated_keys(c);
        let c = less.as_ref().unwrap_or(c);
        if cat.tables.contains_key(&c.name) {
            if c.if_not_exists {
                return Ok(ExecResult::command("CREATE TABLE").with_notice(format!("relation \"{}\" already exists, skipping", c.name)));
            }
            return pg_err!(code::DUPLICATE_TABLE, "relation \"{}\" already exists", c.name);
        }
        if cat.relation_exists(&c.name) {
            return pg_err!(code::DUPLICATE_TABLE, "relation \"{}\" already exists", c.name);
        }
        if c.on_commit != OnCommit::None && !names::in_temp(&c.name) {
            return pg_err!(code::INVALID_TABLE_DEFINITION, "ON COMMIT can only be used on temporary tables");
        }
        if c.foreign.is_some() {
            crate::foreign::check_definition(c)?;
        }
        // validate before allocating anything
        let names = schema_constraint_names(cat, names::schema_of(&c.name));
        let mut notices = Vec::new();
        let family = !c.inherits.is_empty() || c.of.is_some();
        let made = (|| {
            let base = if family { Some(crate::inherit::base(cat, info, c, &mut notices)?) } else { None };
            let parents = base.as_ref().map_or(vec![], |b| b.parents.clone());
            build_table(c, 0, info, true, &|n| names.contains(n), cat, base, &mut notices).map(|t| (parents, t))
        })();
        let (parents, mut t) = made.map_err(|mut e| {
            // what was said until then
            e.extra().notices.splice(0..0, std::mem::take(&mut notices));
            e
        })?;
        t.parents = parents;
        crate::partition::check_key(cat, info, &mut t)?;
        if let Some(tc) = c.constraints.iter().find(|x| x.using_index.is_some()) {
            return Err(crate::analyze::errpos(PgError::new(code::FEATURE_NOT_SUPPORTED, "cannot use an existing index in CREATE TABLE"), tc.loc.get()));
        }
        for tc in c.constraints.iter().filter(|x| x.exclude.is_some()) {
            for e in tc.exclude.iter().flat_map(|x| &x.elems) {
                if let Some(n) = e.name.as_ref().filter(|n| t.column_index(n).is_none() && !indexing::SYSTEM.contains(&n.as_str())) {
                    return Err(crate::analyze::errpos(PgError::new(code::UNDEFINED_COLUMN, format!("column \"{n}\" named in key does not exist")), e.loc.get()));
                }
            }
            if let Some(n) = tc.exclude.iter().flat_map(|x| &x.tail.include).filter_map(|e| e.name.as_ref()).find(|n| t.column_index(n).is_none()) {
                return Err(crate::analyze::errpos(PgError::new(code::UNDEFINED_COLUMN, format!("column \"{n}\" named in key does not exist")), tc.loc.get()));
            }
            crate::exclusion::add(cat, info, &mut t, tc, &|t, n| name_taken(cat, t, n) || names.contains(n) || own_constraint_names(t).iter().any(|x| x == n))?;
        }
        // the indexes are made in the order of the constraints
        if t.unique.iter().any(|u| u.exclude) {
            let (exclude, mut keys): (Vec<_>, Vec<_>) = std::mem::take(&mut t.unique).into_iter().partition(|u| u.exclude);
            let listed: Vec<bool> = c.constraints.iter().filter(|x| !x.not_null && x.check.is_none() && x.fk.is_none()).map(|x| x.exclude.is_some()).collect();
            let table_keys = keys.split_off(keys.len().saturating_sub(listed.iter().filter(|x| !**x).count()));
            let (mut exclude, mut table_keys) = (exclude.into_iter(), table_keys.into_iter());
            t.unique = keys;
            for x in listed {
                t.unique.extend(if x { exclude.next() } else { table_keys.next() });
            }
        }
        if t.partitioned() {
            for u in &t.unique {
                crate::inherit::check_constraint_covers_key(cat, info, &t, u)?;
            }
        }
        if let (Some(spec), Some(p)) = (&c.bound, t.parents.first().filter(|_| c.of.is_some()).and_then(|o| cat.table_by_oid(*o))) {
            t.bound = Some(Arc::new(crate::inherit::new_bound(storage, txn, cat, info, p, &c.name, spec)?));
        }
        for p in &t.parents {
            // PARTITION OF locks out everyone, INHERITS who changes it
            if t.bound.is_some() { storage.mark_ddl(txn, *p)? } else { storage.mark_ddl_shared(txn, *p)? }
        }
        // NOT VALID means nothing in CREATE TABLE (transformCheckConstraints,
        // transformFKConstraints): only NOT ENFORCED leaves them unvalidated
        t.checks.iter_mut().for_each(|c| c.not_valid = !c.enforced);
        t.fkeys.iter_mut().for_each(|f| f.not_valid = !f.enforced);
        for k in 0..t.checks.len() {
            let e = t.checks[k].expr.clone();
            crate::ri::validate_check(cat, info, &t, &e)?;
        }
        for k in 0..t.fkeys.len() {
            let cols = resolve_fkey(cat, &t, k)?;
            t.fkeys[k].ref_columns = cols;
        }
        lock_referenced(storage, txn, cat, &t.name, &t.fkeys)?;
        t.foreign = crate::foreign::define(crate::foreign::By { storage, txn, cat, info }, c)?;
        let oid = storage.alloc_oid();
        storage.create_tree(txn, oid)?;
        t.oid = oid;
        if t.tablespace != 0 && !t.partitioned() {
            storage.place(txn, oid, t.tablespace);
        }
        // serial and identity columns' sequences (generateSerialSequence)
        crate::sequence::create_column_sequences(storage, &mut t);
        // constraint names and sequences chosen here are stored with the definition
        let has_seq = t.columns.iter().any(|c| c.seq.is_some());
        let sql = if t.foreign.is_none() && !t.unlogged && t.checks.is_empty() && t.fkeys.is_empty() && !has_seq && !family && !t.partitioned() && !t.unique.iter().any(|u| u.exclude) && t.options.is_empty() && !c.source.is_empty() { c.source.clone() } else { table_sql(&t) };
        catalog_insert(storage, txn, &c.name, oid, &sql, "table")?;
        // every UNIQUE constraint other than the primary key gets an index tree
        for u in t.unique.iter().filter(|u| !u.primary) {
            if cat.relation_exists(&names::beside(&t.name, &u.name)) {
                return pg_err!(code::DUPLICATE_TABLE, "relation \"{}\" already exists", u.name);
            }
            let made = t.constraint_index(u).cloned();
            let index = made.unwrap_or_else(|| Index { name: u.name.clone(), oid: 0, columns: u.columns.clone(), unique: true, constraint: true, parent: 0, valid: true, more: u.more.clone() });
            let sql = index_sql(&t, &index);
            let ioid = storage.alloc_oid();
            storage.create_tree(txn, ioid)?;
            crate::tablespace::place_index(storage, txn, &t, &Index { oid: ioid, ..index.clone() });
            catalog_insert(storage, txn, &names::beside(&t.name, &u.name), ioid, &sql, "constraint")?;
        }
        if matches!(c.on_commit, OnCommit::Delete | OnCommit::Drop) {
            info.temp.on_commit.lock().unwrap_or_else(|e| e.into_inner()).push((oid, c.on_commit));
        }
        Ok(ExecResult { notices, ..ExecResult::command(if c.foreign.is_some() { "CREATE FOREIGN TABLE" } else { "CREATE TABLE" }) })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(s: &mut Session, sql: &str) -> PgResult<ExecResult> {
        s.execute_sql(sql).pop().unwrap()
    }

    /// INCLUDE, NULLS NOT DISTINCT, USING INDEX and REPLICA IDENTITY, and
    /// that they are there again after a start
    #[test]
    fn index_tails() {
        let dir = std::env::temp_dir().join(format!("rustyelephant-tails-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let state = |r: PgResult<ExecResult>| r.map_or_else(|e| e.sqlstate.to_string(), |_| "ok".into());
        let shown = |s: &mut Session| -> Vec<String> {
            let mut v: Vec<String> = run(s, "select pg_get_indexdef(indexrelid) || indisreplident || indisprimary from pg_index where indrelid = 't'::regclass").unwrap().rows.iter().map(|r| r[0].to_text().unwrap()).collect();
            v.sort();
            v
        };
        let before = {
            let mut s = Session::new(Database::open("postgres", Some(&dir), Options::default()).unwrap(), "postgres");
            for sql in [
                "create table t(a int, b int, c numeric, d text) with (fillfactor=70)",
                "insert into t select g, g, g, 'x' from generate_series(1, 200) g",
                "create unique index i1 on t(a) include (c, d) with (fillfactor=50)",
                "create unique index i2 on t(b) nulls not distinct",
                "alter table t add constraint pk primary key using index i1",
                "alter table t replica identity using index pk",
                "create index i3 on t(b) include (c)",
                "update t set c = 5.00 where b = 5",
            ] {
                run(&mut s, sql).unwrap_or_else(|e| panic!("{sql}: {}", e.message));
            }
            assert_eq!(state(run(&mut s, "insert into t values (201, null)")), "ok");
            assert_eq!(state(run(&mut s, "insert into t values (202, null)")), "23505");
            assert_eq!(state(run(&mut s, "insert into t values (5, 300)")), "23505");
            shown(&mut s)
        };
        assert_eq!(before.len(), 3);
        assert_eq!(before[0], "CREATE INDEX i3 ON public.t USING btree (b) INCLUDE (c)falsefalse");
        assert_eq!(before[2], "CREATE UNIQUE INDEX pk ON public.t USING btree (a) INCLUDE (c, d) WITH (fillfactor='50')truetrue");
        let mut s = Session::new(Database::open("postgres", Some(&dir), Options::default()).unwrap(), "postgres");
        assert_eq!(shown(&mut s), before);
        run(&mut s, "set enable_seqscan = off").unwrap();
        assert_eq!(run(&mut s, "select b, c from t where b = 5").unwrap().rows[0][1].to_text().unwrap(), "5.00");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// EXCLUDE, WITHOUT OVERLAPS and PERIOD, also across two sessions
    #[test]
    fn exclusion_constraints() {
        let db = Database::open("postgres", None, Options::default()).unwrap();
        let (mut a, mut b) = (Session::new(db.clone(), "postgres"), Session::new(db, "postgres"));
        for sql in [
            "create table p(id int4range, v int4range, primary key (id, v without overlaps))",
            "create table c(id int4range, v int4range, foreign key (id, period v) references p)",
            "create table x(r int4range, exclude using gist (r with &&) deferrable)",
            "insert into p values ('[1,2)', '[1,5)'), ('[1,2)', '[5,9)')",
            "insert into c values ('[1,2)', '[3,7)')",
            "insert into x values ('[1,5)')",
        ] {
            run(&mut a, sql).unwrap();
        }
        let state = |r: PgResult<ExecResult>| r.map_or_else(|e| e.sqlstate.to_string(), |_| "ok".into());
        assert_eq!(state(run(&mut b, "insert into p values ('[1,2)', '[8,10)')")), "23P01");
        assert_eq!(state(run(&mut b, "insert into p values ('[1,2)', 'empty')")), "23514");
        assert_eq!(state(run(&mut b, "insert into c values ('[1,2)', '[3,10)')")), "23503");
        assert_eq!(state(run(&mut b, "delete from p where v @> 6")), "23503");
        assert_eq!(state(run(&mut b, "update p set v = '[5,7)' where v @> 6")), "ok");
        run(&mut a, "begin").unwrap();
        run(&mut a, "set constraints all deferred").unwrap();
        assert_eq!(state(run(&mut a, "insert into x values ('[2,3)')")), "ok");
        assert_eq!(state(run(&mut a, "commit")), "23P01");
        assert_eq!(state(run(&mut b, "insert into x values ('[2,3)')")), "23P01");
        assert_eq!(state(run(&mut b, "insert into x values ('[5,6)')")), "ok");
    }

    /// An unreadable stored definition affects only its own relation
    #[test]
    fn unreadable_catalog_entry() {
        let db = Database::new("test");
        let mut s = Session::new(db.clone(), "postgres");
        run(&mut s, "create table good (a int primary key)").unwrap();
        run(&mut s, "insert into good values (1)").unwrap();
        {
            let mut txn = db.storage.begin();
            let oid = db.storage.alloc_oid();
            db.storage.create_tree(&mut txn, oid).unwrap();
            catalog_insert(&db.storage, &mut txn, "bad", oid, "CREATE TABLE \"bad\" (\"a\" integer, CONSTRAINT \"x\" UNIQUE ())", "table").unwrap();
            catalog_insert(&db.storage, &mut txn, "bad_idx", db.storage.alloc_oid(), "CREATE INDEX \"bad_idx\" ON \"bad\" (\"a\")", "index").unwrap();
            db.storage.commit(txn).unwrap();
        }
        let r = run(&mut s, "select a from good").unwrap();
        assert_eq!(r.rows.len(), 1);
        let e = run(&mut s, "select * from bad").unwrap_err();
        assert_eq!(e.sqlstate, "XX001");
        assert!(e.message.contains("cannot be read"), "{}", e.message);
        run(&mut s, "drop table bad").unwrap();
        let e = run(&mut s, "select * from bad").unwrap_err();
        assert_eq!(e.sqlstate, code::UNDEFINED_TABLE);
        run(&mut s, "create table bad (b text)").unwrap();
        run(&mut s, "create index bad_idx on bad (b)").unwrap();
    }
}

// ----------------------------------------------------------------------
// WITH queries that change data
// ----------------------------------------------------------------------

/// The columns of the result of a query, or of INSERT, UPDATE or DELETE
/// with RETURNING
pub(crate) fn describe_statement(b: &mut Binder, stmt: &Statement) -> PgResult<Option<Vec<OutputColumn>>> {
    if !matches!(stmt, Statement::Select(_))
        && let Some(w) = stmt.with()
    {
        b.push_with(w)?;
    }
    Ok(match stmt {
        Statement::Select(s) => Some(b.bind_select(s)?.columns),
        Statement::Insert(i) => describe_dml(b, &i.table, i.table_loc, i.alias.as_deref(), &i.returning, crate::acl::INSERT, |b, rel| {
            // (the target is not visible there)
            b.with_visible(false, true, |b| {
                let i = &*expand_values(b, i)?;
                if let InsertSource::Values(_) = &i.source {
                    let t = TargetRel::open(b.catalog, &i.table)?;
                    b.push_empty_scope("VALUES");
                    let i = &*assemble_targets(&t, i)?;
                    let targets = insert_targets(&t, i)?;
                    let InsertSource::Values(rows) = &i.source else { unreachable!() };
                    let n = rows.first().map_or(0, Vec::len);
                    b.modifies(crate::acl::INSERT, targets.iter().take(n).map(|&c| rel.column(c).0));
                    for row in rows {
                        for (e, &ci) in row.iter().zip(&targets) {
                            if !matches!(e, Expr::Default) {
                                let (x, ty) = b.bind_scalar(e)?;
                                b.coerce_assign(x, &ty, t.column(ci).0, t.column(ci).1).map_err(|er| crate::analyze::assign_errpos(er, e))?;
                            }
                        }
                    }
                    b.pop_scope();
                } else if let InsertSource::Select(s) = &i.source {
                    let n = b.bind_select(s)?.columns.len();
                    let i = &InsertStmt { source: InsertSource::DefaultValues, columns: i.columns.iter().enumerate().filter(|(k, c)| !i.columns[..*k].contains(c) || i.indirection.get(*k).is_none_or(Vec::is_empty)).map(|c| c.1.clone()).collect(), ..i.clone() };
                    let targets = insert_targets(rel, i)?;
                    b.modifies(crate::acl::INSERT, targets.iter().take(n).map(|&c| rel.column(c).0));
                }
                Ok(())
            })?;
            if let Some(c) = &i.on_conflict {
                let t = TargetRel::open(b.catalog, &i.table)?;
                crate::conflict::analyze(b, &t, c, !i.returning.is_empty())?;
            }
            Ok(())
        })?,
        Statement::Update(u) => describe_dml(b, &u.table, u.table_loc, u.alias.as_deref(), &u.returning, crate::acl::UPDATE, |b, _| {
            let t = TargetRel::open(b.catalog, &u.table)?;
            if !u.from.is_empty() {
                b.bind_dml_from(&u.from)?;
            }
            crate::conflict::bind_set(b, &t, u)?;
            b.set_expr_kind("WHERE");
            if let Some(w) = &u.where_clause {
                b.bind_bool(w, "WHERE")?;
            }
            Ok(())
        })?,
        Statement::Delete(d) => describe_dml(b, &d.table, d.table_loc, d.alias.as_deref(), &d.returning, crate::acl::DELETE, |b, _| {
            if !d.using.is_empty() {
                b.bind_dml_from(&d.using)?;
            }
            if let Some(w) = &d.where_clause {
                b.bind_bool(w, "WHERE")?;
            }
            Ok(())
        })?,
        Statement::Merge(m) => {
            let cat = b.catalog;
            crate::merge::analyze(b, cat, m)?.columns()
        }
        _ => None,
    })
}

/// May the current role run the statement, with the relations and
/// functions that it uses?
pub(crate) fn check_rights(cat: &Catalog, info: &SessionInfo, stmt: &Statement, param_types: &[Option<DataType>]) -> PgResult<()> {
    if cat.sec.allows_all(info.me.role) {
        return Ok(());
    }
    let mut b = Binder::new(cat, info, param_types);
    b.modifying_with = stmt.with().is_some_and(|w| w.modifying().is_some());
    describe_statement(&mut b, stmt)?;
    b.check_rights()
}

/// What a statement reads and writes with
struct Part<'a> {
    storage: &'a Storage,
    cat: &'a Catalog,
    info: &'a SessionInfo,
    params: &'a [Datum],
    param_types: &'a [Option<DataType>],
    ps: &'a Settings,
    /// the privileges have been checked
    checked: bool,
    /// the result is for the client, and maybe there is a way to it: rows
    /// can go there at once, or wait on disk
    client: Option<Option<&'a Dest>>,
    /// the rules have been applied
    rewritten: bool,
    /// where the plan of the query can stay
    keep: Option<(&'a Kept, &'a crate::plancache::State)>,
}

type Dest = std::cell::RefCell<Box<dyn crate::dest::DestReceiver>>;

impl Part<'_> {
    /// UPDATE pg_class SET reltuples = ..., relpages = ...: a catalog is no
    /// table here, but what the planner takes for the size of a table can be
    /// set as in PostgreSQL
    fn update_sizes(&self, txn: &Txn, u: &crate::ast::UpdateStmt, assigned: &[crate::statistics::Size], ri: &mut crate::ri::RiState) -> PgResult<ExecResult> {
        if !self.cat.sec.is_superuser(self.info.me.role) {
            return pg_err!(code::INSUFFICIENT_PRIVILEGE, "permission denied for table pg_class");
        }
        let Part { storage, .. } = *self;
        let found = Part { client: None, keep: None, ..*self }.run(txn, &crate::statistics::sizes_query(u)?, ri)?;
        for r in &found.rows {
            crate::statistics::set_sizes(storage, txn, self.cat, assigned, r)?;
        }
        Ok(ExecResult::command(&format!("UPDATE {}", found.rows.len())))
    }

    fn run(&self, txn: &Txn, stmt: &Statement, ri: &mut crate::ri::RiState) -> PgResult<ExecResult> {
        let _watched = crate::observe::begin();
        let r = self.perform(txn, stmt, ri);
        if let Ok(r) = &r {
            crate::observe::note(|s| s.returned = if r.columns.is_some() { r.rows.len() as u64 } else { 0 });
        }
        r
    }

    fn perform(&self, txn: &Txn, stmt: &Statement, ri: &mut crate::ri::RiState) -> PgResult<ExecResult> {
        let Part { storage, cat, info, params, param_types, ps, checked, .. } = *self;
        match stmt {
            Statement::Insert(i) => insert(storage, txn, cat, info, i, params, param_types, ri).map_err(|e| crate::aclcat::censor(cat, info, e, &i.columns)),
            Statement::Update(u) => {
                let r = update(storage, txn, cat, info, u, params, param_types, ps, ri);
                r.map_err(|e| crate::aclcat::censor(cat, info, e, &u.assignments.iter().map(|a| a.0.clone()).collect::<Vec<_>>()))
            }
            Statement::Delete(d) => delete(storage, txn, cat, info, d, params, param_types, ps, ri),
            Statement::Merge(m) => crate::merge::merge(storage, txn, cat, info, m, params, param_types, ps, ri).map_err(|e| crate::aclcat::censor(cat, info, e, &[])),
            Statement::Select(s) => {
                let mut b = Binder::new(cat, info, param_types);
                let q = b.bind_select(s)?;
                // (with data-modifying WITH queries, that has been done)
                if !checked && s.with.as_ref().is_none_or(|w| w.outer.is_none() && w.modifying().is_none()) {
                    b.check_rights()?;
                }
                let mut q = q;
                {
                    let src = TxnRows { storage, txn, catalog: cat };
                    let ctx = ExecCtx::new(cat, &src, params, info);
                    optimizer::constant_functions(&mut q, &|e| eval(e, &vec![], &ctx, None))?;
                }
                let q = Arc::new(if txn.is_reader() { optimizer::optimize_query(q, cat, ps) } else { optimizer::optimize_select(q, cat, ps) });
                if let Some((source, now)) = self.keep {
                    source.keep(now.clone(), param_types, Ready::new(storage, stmt.clone(), statement_locks(cat, stmt), Some(q.clone())));
                }
                self.query(txn, &q)
            }
            _ => pg_err!(code::INTERNAL_ERROR, "unexpected statement with a WITH clause"),
        }
    }

    /// Run a query that has a plan
    fn query(&self, txn: &Txn, q: &Query) -> PgResult<ExecResult> {
        let Part { storage, cat, info, params, client, .. } = *self;
        let src = TxnRows { storage, txn, catalog: cat };
        let instr = crate::observe::instr();
        let mut ctx = ExecCtx::new(cat, &src, params, info);
        ctx.instr = instr.as_deref();
        let Some(client) = client else {
            let q = crate::observe::plan(q, &ctx);
            let rows = exec_query(&q, &ctx, None)?;
            crate::observe::ran(&q.plan);
            let tag = format!("SELECT {}", rows.len());
            return Ok(ExecResult { columns: Some(q.columns.clone()), rows, ..ExecResult::command(tag) });
        };
        let Some(dest) = client.filter(|_| src.ready_to_stream(q).is_ok_and(|r| r)) else {
            let rows = crate::exec::stored(&q.plan, &ctx, None)?;
            let tag = format!("SELECT {}", rows.len());
            return Ok(ExecResult::of_store(q.columns.clone(), rows, tag));
        };
        let mut n = 0u64;
        let (columns, unsettled) = crate::dest::described(&q.columns);
        dest.borrow_mut().startup(&columns, vec![]);
        crate::exec::for_each_row(q, &ctx, &mut |mut r| {
            n += 1;
            unsettled.iter().for_each(|&i| crate::pgtype::settle(&mut r[i]));
            dest.borrow_mut().receive(r)
        })?;
        Ok(ExecResult { columns: Some(columns), streamed: true, ..ExecResult::command(format!("SELECT {n}")) })
    }

    /// A query, INSERT, UPDATE or DELETE. If its WITH clause has queries
    /// that change data, all parts see the state before the statement, and
    /// each runs once: when something reads what it returns, or at the end
    /// (ExecPostprocessPlan). The triggers fire after everything.
    fn run_statement(&self, txn: &Txn, stmt: &Statement, ri: &mut crate::ri::RiState) -> PgResult<ExecResult> {
        if let Some(r) = notes(self.storage, txn, self.info, stmt) {
            return r;
        }
        if let Statement::Update(u) = stmt
            && let Some(assigned) = crate::statistics::sizes_assigned(self.cat, u)
        {
            return self.update_sizes(txn, u, &assigned, ri);
        }
        if !self.rewritten {
            let with = crate::rules::rewrite_with(self.cat, self.info, stmt, self.param_types)?;
            let stmt = with.as_ref().unwrap_or(stmt);
            let part = Part { rewritten: true, ..*self };
            return match crate::rules::rewrite(self.cat, self.info, stmt, self.param_types)? {
                Some(products) => part.run_products(txn, stmt, products, ri),
                None => part.run_statement(txn, stmt, ri),
            };
        }
        // (so does a query with volatile functions)
        let mut first = Vec::new();
        if let Some(w) = stmt.with()
            && (w.modifying().is_some() || !matches!(stmt, Statement::Select(_)))
        {
            let mut b = Binder::new(self.cat, self.info, self.param_types);
            b.modifying_with = true;
            b.push_with(w)?;
            first = b.run_first(w)?;
        }
        let Some(with) = stmt.with().filter(|w| w.modifying().is_some() || first.iter().any(Option::is_some)) else {
            if !self.checked && !matches!(stmt, Statement::Select(_)) {
                check_rights(self.cat, self.info, stmt, self.param_types)?;
            }
            return self.run(txn, stmt, ri);
        };
        let binder = || {
            let mut b = Binder::new(self.cat, self.info, self.param_types);
            b.modifying_with = true;
            b
        };
        let watched = crate::observe::is_next();
        // errors of any part come before the first change
        let mut all = binder();
        describe_statement(&mut all, stmt)?;
        if !self.checked {
            all.check_rights()?;
        }
        let mut b = binder();
        b.push_with(with)?;
        let mut parts = Parts { with: with.clone(), refs: with.ctes.iter().map(crate::parse_cte::cte_references).collect(), done: vec![false; with.ctes.len()], first, watched };
        for (c, r) in parts.with.ctes.iter_mut().zip(b.cte_results()) {
            c.result = r;
        }
        self.storage.hide_changes(txn);
        ri.collect = Some(vec![]);
        let r = self.run_parts(txn, stmt, &mut parts, ri);
        let events = ri.collect.take().unwrap_or_default();
        self.storage.show_changes(txn);
        let r = r?;
        for b in events {
            let view = self.cat.views.get(&b.table).and_then(|v| v.target.clone());
            let t = match &view {
                Some(t) => t,
                None => lookup(self.cat, &b.table)?,
            };
            after_statement(&mut RiCtx::new(self.storage, txn, self.cat, self.info, ri), t, b)?;
        }
        Ok(r)
    }

    /// The statements that rules made of one. Each sees what those before it
    /// have changed (PortalRunMulti())
    fn run_products(&self, txn: &Txn, stmt: &Statement, products: Vec<crate::rules::Product>, ri: &mut crate::ri::RiState) -> PgResult<ExecResult> {
        use crate::rules::Source;
        if !self.checked && !products.is_empty() && !self.cat.sec.allows_all(self.info.me.role) {
            let mut b = Binder::new(self.cat, self.info, self.param_types);
            b.modifying_with = true;
            b.no_below = crate::rules::has_own(self.cat, self.info, stmt) && !products.iter().any(|p| p.source == Source::Original);
            describe_statement(&mut b, stmt)?;
            b.check_rights()?;
        }
        for (role, s) in products.iter().flat_map(|p| &p.check).filter(|c| !self.cat.sec.allows_all(c.0)) {
            let mut info = self.info.clone();
            info.me.role = *role;
            let mut b = Binder::new(self.cat, &info, self.param_types);
            b.modifying_with = true;
            b.no_below = crate::rules::has_own(self.cat, &info, s);
            describe_statement(&mut b, s)?;
            b.check_rights()?;
        }
        // the one whose tag is that of the statement
        let same = |p: &crate::rules::Product| std::mem::discriminant(&p.stmt) == std::mem::discriminant(stmt);
        let main = products.iter().position(|p| p.source == Source::Original).or_else(|| products.iter().rposition(|p| same(p) && p.source != Source::Also));
        let tag = match stmt {
            Statement::Insert(_) => "INSERT 0 0",
            Statement::Update(_) => "UPDATE 0",
            _ => "DELETE 0",
        };
        let mut result = ExecResult::command(tag);
        let part = Part { checked: true, client: None, keep: None, ..*self };
        let returns = main.and_then(|k| crate::rules::returning(&products[k].stmt)).is_some_and(|r| !r.is_empty());
        for (k, p) in products.into_iter().enumerate() {
            if k > 0 {
                self.storage.next_statement(txn);
            }
            let mut r = part.run_statement(txn, &p.stmt, ri)?;
            // the client gets the rows of all of them, if it can. With
            // RETURNING it gets no others (PORTAL_ONE_RETURNING)
            if let (Some(Some(dest)), Some(columns), false) = (self.client, &r.columns, returns) {
                let (columns, unsettled) = crate::dest::described(columns);
                let mut dest = dest.borrow_mut();
                if dest.another(&columns)? {
                    for mut row in std::mem::take(&mut r.rows) {
                        unsettled.iter().for_each(|&i| crate::pgtype::settle(&mut row[i]));
                        dest.receive(row)?;
                    }
                    r.columns = None;
                    result.streamed = true;
                }
            }
            result.notices.append(&mut r.notices);
            if main == Some(k) {
                let notices = std::mem::take(&mut result.notices);
                result = ExecResult { notices, streamed: result.streamed, ..r };
            }
        }
        Ok(result)
    }

    fn run_parts(&self, txn: &Txn, stmt: &Statement, parts: &mut Parts, ri: &mut crate::ri::RiState) -> PgResult<ExecResult> {
        let n = parts.with.ctes.len();
        for k in parts.needed(&crate::parse_cte::body_references(stmt), n) {
            self.run_part(txn, k, parts, ri)?;
        }
        let mut main = stmt.clone();
        if let Some(w) = main.with_mut() {
            *w = Some(parts.with.clone());
        }
        if parts.watched {
            crate::observe::next(None);
        }
        let r = self.run(txn, &main, ri)?;
        for k in (0..n).rev().filter(|&k| parts.with.ctes[k].dml.is_some()).collect::<Vec<_>>() {
            self.run_part(txn, k, parts, ri)?;
        }
        Ok(r)
    }

    /// Run a data-modifying WITH query, after those it reads
    fn run_part(&self, txn: &Txn, k: usize, parts: &mut Parts, ri: &mut crate::ri::RiState) -> PgResult<()> {
        if std::mem::replace(&mut parts.done[k], true) {
            return Ok(());
        }
        let visible = parts.visible(k);
        for d in parts.needed(&parts.refs[k], visible) {
            self.run_part(txn, d, parts, ri)?;
        }
        let mut stmt = match &parts.with.ctes[k].dml {
            Some(d) => (**d).clone(),
            None => Statement::Select(parts.with.ctes[k].query.clone()),
        };
        let mut outer = parts.with.clone();
        outer.ctes.truncate(visible);
        if let Some(w) = stmt.with_mut() {
            let own = w.take().unwrap_or(WithClause { recursive: false, ctes: vec![], outer: None });
            *w = Some(WithClause { outer: Some(Box::new(outer)), ..own });
        }
        if let Some(columns) = parts.first[k].clone() {
            let r = Part { client: None, checked: true, keep: None, ..*self }.run(txn, &stmt, ri)?;
            parts.with.ctes[k].result = Some(crate::ast::CteResult { columns: Some(columns), rows: Some(Arc::new(r.rows)) });
            return Ok(());
        }
        if parts.watched {
            crate::observe::next(Some(&parts.with.ctes[k].name));
        }
        let r = self.run(txn, &stmt, ri)?;
        if let Some(c) = &mut parts.with.ctes[k].result {
            c.rows = Some(Arc::new(r.rows));
        }
        Ok(())
    }
}

/// The WITH queries of a statement that is running
struct Parts {
    with: WithClause,
    /// the names each query reads
    refs: Vec<Vec<String>>,
    done: Vec<bool>,
    /// the columns of the queries that change nothing, but run once, too
    first: Vec<Option<Vec<OutputColumn>>>,
    /// by EXPLAIN ANALYZE
    watched: bool,
}

impl Parts {
    /// How many of the queries query `k` sees
    fn visible(&self, k: usize) -> usize {
        if self.with.recursive { self.with.ctes.len() } else { k }
    }

    /// The data-modifying queries that something reads which reads `names`,
    /// itself or through other queries, among the first `visible` ones
    fn needed(&self, names: &[String], visible: usize) -> Vec<usize> {
        let mut found = BTreeSet::new();
        let mut todo: Vec<(&[String], usize)> = vec![(names, visible)];
        while let Some((names, visible)) = todo.pop() {
            for (i, c) in self.with.ctes[..visible].iter().enumerate() {
                if names.contains(&c.name) && found.insert(i) && !self.once(i) {
                    todo.push((&self.refs[i], self.visible(i)));
                }
            }
        }
        found.into_iter().filter(|&i| self.once(i)).collect()
    }

    fn once(&self, k: usize) -> bool {
        self.with.ctes[k].dml.is_some() || self.first[k].is_some()
    }
}
