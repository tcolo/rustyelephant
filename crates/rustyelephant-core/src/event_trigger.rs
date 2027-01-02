//! Event triggers: a port of src/backend/commands/event_trigger.c and of what
//! of src/backend/catalog/dependency.c says which objects go with a dropped
//! one, and in which order (PostgreSQL 19.0).
//!
//! PostgreSQL collects the commands and the dropped objects while it does
//! its work. Here the catalog before a command is compared with the one after
//! it, which costs nothing where there is no event trigger.
//!
//! Portions Copyright (c) 1996-2026, PostgreSQL Global Development Group
//! Portions Copyright (c) 1994, Regents of the University of California

use crate::acl::{self, Kind};
use crate::analyze::SessionInfo;
use crate::ast::{AlterAction, CommentOn, EventTriggerCmd, EventTriggerStmt, Statement};
use crate::catalog::{Catalog, Row};
use crate::engine::{Database, ExecResult, TxnRows};
use crate::error::{PgError, PgResult, code};
use crate::exec::ExecCtx;
use crate::names;
use crate::objectaddress::Shown;
use crate::pg_err;
use crate::pgcat::FIRST_NORMAL_OID;
use crate::pgtype::{pack, unpack};
use crate::ri::RiState;
use crate::storage::{CATALOG_TREE, Storage, Txn, WriteMode};
use crate::types::{ArrayVal, DataType, Datum};
use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

/// pg_event_trigger
pub const CLASS: u32 = 3466;

/// A row of pg_event_trigger
#[derive(Debug, Clone)]
pub struct EventTrigger {
    pub oid: u32,
    pub name: String,
    pub event: String,
    pub func: u32,
    /// evtenabled: O, D, R or A
    pub enabled: char,
    pub tags: Vec<String>,
    pub comment: Option<String>,
}

/// The commands that event triggers are supported for (cmdtaglist.h)
const TAGS: &[&str] = &[
    "ALTER ACCESS METHOD", "ALTER AGGREGATE", "ALTER CAST", "ALTER COLLATION", "ALTER CONSTRAINT", "ALTER CONVERSION", "ALTER DEFAULT PRIVILEGES",
    "ALTER DOMAIN", "ALTER EXTENSION", "ALTER FOREIGN DATA WRAPPER", "ALTER FOREIGN TABLE", "ALTER FUNCTION", "ALTER INDEX", "ALTER LANGUAGE",
    "ALTER LARGE OBJECT", "ALTER MATERIALIZED VIEW", "ALTER OPERATOR", "ALTER OPERATOR CLASS", "ALTER OPERATOR FAMILY", "ALTER POLICY",
    "ALTER PROCEDURE", "ALTER PUBLICATION", "ALTER ROUTINE", "ALTER RULE", "ALTER SCHEMA", "ALTER SEQUENCE", "ALTER SERVER", "ALTER STATISTICS",
    "ALTER SUBSCRIPTION", "ALTER TABLE", "ALTER TEXT SEARCH CONFIGURATION", "ALTER TEXT SEARCH DICTIONARY", "ALTER TEXT SEARCH PARSER",
    "ALTER TEXT SEARCH TEMPLATE", "ALTER TRANSFORM", "ALTER TRIGGER", "ALTER TYPE", "ALTER USER MAPPING", "ALTER VIEW", "COMMENT",
    "CREATE ACCESS METHOD", "CREATE AGGREGATE", "CREATE CAST", "CREATE COLLATION", "CREATE CONSTRAINT", "CREATE CONVERSION", "CREATE DOMAIN",
    "CREATE EXTENSION", "CREATE FOREIGN DATA WRAPPER", "CREATE FOREIGN TABLE", "CREATE FUNCTION", "CREATE INDEX", "CREATE LANGUAGE",
    "CREATE MATERIALIZED VIEW", "CREATE OPERATOR", "CREATE OPERATOR CLASS", "CREATE OPERATOR FAMILY", "CREATE POLICY", "CREATE PROCEDURE",
    "CREATE PUBLICATION", "CREATE ROUTINE", "CREATE RULE", "CREATE SCHEMA", "CREATE SEQUENCE", "CREATE SERVER", "CREATE STATISTICS",
    "CREATE SUBSCRIPTION", "CREATE TABLE", "CREATE TABLE AS", "CREATE TEXT SEARCH CONFIGURATION", "CREATE TEXT SEARCH DICTIONARY",
    "CREATE TEXT SEARCH PARSER", "CREATE TEXT SEARCH TEMPLATE", "CREATE TRANSFORM", "CREATE TRIGGER", "CREATE TYPE", "CREATE USER MAPPING",
    "CREATE VIEW", "DROP ACCESS METHOD", "DROP AGGREGATE", "DROP CAST", "DROP COLLATION", "DROP CONSTRAINT", "DROP CONVERSION", "DROP DOMAIN",
    "DROP EXTENSION", "DROP FOREIGN DATA WRAPPER", "DROP FOREIGN TABLE", "DROP FUNCTION", "DROP INDEX", "DROP LANGUAGE", "DROP MATERIALIZED VIEW",
    "DROP OPERATOR", "DROP OPERATOR CLASS", "DROP OPERATOR FAMILY", "DROP OWNED", "DROP POLICY", "DROP PROCEDURE", "DROP PUBLICATION", "DROP ROUTINE",
    "DROP RULE", "DROP SCHEMA", "DROP SEQUENCE", "DROP SERVER", "DROP STATISTICS", "DROP SUBSCRIPTION", "DROP TABLE",
    "DROP TEXT SEARCH CONFIGURATION", "DROP TEXT SEARCH DICTIONARY", "DROP TEXT SEARCH PARSER", "DROP TEXT SEARCH TEMPLATE", "DROP TRANSFORM",
    "DROP TRIGGER", "DROP TYPE", "DROP USER MAPPING", "DROP VIEW", "GRANT", "IMPORT FOREIGN SCHEMA", "LOGIN", "REFRESH MATERIALIZED VIEW", "REINDEX",
    "REVOKE", "SECURITY LABEL", "SELECT INTO",
];

/// The other ones
const OTHERS: &[&str] = &[
    "ALTER DATABASE", "ALTER EVENT TRIGGER", "ALTER ROLE", "ALTER SYSTEM", "ALTER TABLESPACE", "ANALYZE", "BEGIN", "CALL", "CHECKPOINT", "CLOSE",
    "CLOSE CURSOR", "CLOSE CURSOR ALL", "CLUSTER", "COMMIT", "COMMIT PREPARED", "COPY", "COPY FROM", "CREATE DATABASE", "CREATE EVENT TRIGGER",
    "CREATE ROLE", "CREATE TABLESPACE", "DEALLOCATE", "DEALLOCATE ALL", "DECLARE CURSOR", "DELETE", "DISCARD", "DISCARD ALL", "DISCARD PLANS",
    "DISCARD SEQUENCES", "DISCARD TEMP", "DO", "DROP DATABASE", "DROP EVENT TRIGGER", "DROP ROLE", "DROP TABLESPACE", "EXECUTE", "EXPLAIN", "FETCH",
    "GRANT ROLE", "INSERT", "LISTEN", "LOAD", "LOCK TABLE", "MERGE", "MOVE", "NOTIFY", "PREPARE", "PREPARE TRANSACTION", "REASSIGN OWNED", "RELEASE",
    "REPACK", "RESET", "REVOKE ROLE", "ROLLBACK", "ROLLBACK PREPARED", "SAVEPOINT", "SELECT", "SELECT FOR KEY SHARE", "SELECT FOR NO KEY UPDATE",
    "SELECT FOR SHARE", "SELECT FOR UPDATE", "SET", "SET CONSTRAINTS", "SHOW", "START TRANSACTION", "TRUNCATE TABLE", "UNLISTEN", "UPDATE", "VACUUM",
    "WAIT",
];

/// Those that can write a table again
const REWRITES: &[&str] = &["ALTER MATERIALIZED VIEW", "ALTER TABLE", "ALTER TYPE"];

impl EventTrigger {
    fn key(name: &str) -> Vec<Datum> {
        vec![Datum::Text(format!("\u{1}evttrigger {name}"))]
    }

    fn store(&self, storage: &Storage, txn: &Txn) -> PgResult<()> {
        let mut v = vec![self.name.clone(), self.event.clone(), self.func.to_string(), self.enabled.to_string(), self.comment.as_ref().map_or(String::new(), |c| format!("={c}"))];
        v.extend(self.tags.iter().cloned());
        let Some(Datum::Text(key)) = Self::key(&self.name).pop() else { unreachable!() };
        crate::engine::catalog_insert(storage, txn, &key, self.oid, &pack(&v), "evttrigger")
    }

    fn remove(&self, storage: &Storage, txn: &Txn) -> PgResult<()> {
        storage.mark_ddl(txn, self.oid)?;
        storage.write(txn, CATALOG_TREE, Self::key(&self.name), WriteMode::Delete, None).map(|_| ())
    }

    fn replace(&self, storage: &Storage, txn: &Txn, new: EventTrigger) -> PgResult<()> {
        self.remove(storage, txn)?;
        new.store(storage, txn)
    }

    pub fn load(oid: u32, text: &str) -> Option<EventTrigger> {
        let v = unpack(text)?;
        let [name, event, func, enabled, comment, tags @ ..] = v.as_slice() else { return None };
        Some(EventTrigger { oid, name: name.clone(), event: event.clone(), func: func.parse().ok()?, enabled: enabled.chars().next()?, tags: tags.to_vec(), comment: comment.strip_prefix('=').map(String::from) })
    }
}

// ----------------------------------------------------------------------
// The commands
// ----------------------------------------------------------------------

fn missing(name: &str) -> PgError {
    PgError::new(code::UNDEFINED_OBJECT, format!("event trigger \"{name}\" does not exist"))
}

fn find<'c>(cat: &'c Catalog, name: &str) -> PgResult<&'c EventTrigger> {
    cat.event_triggers.iter().find(|t| t.name == name).ok_or_else(|| missing(name))
}

/// CreateEventTrigger()
#[allow(clippy::too_many_arguments)]
fn create(storage: &Storage, txn: &Txn, cat: &Catalog, info: &SessionInfo, name: &str, event: &str, when: &[(String, Vec<String>)], func: &str) -> PgResult<()> {
    if !cat.sec.is_superuser(info.me.role) {
        return Err(PgError::new(code::INSUFFICIENT_PRIVILEGE, format!("permission denied to create event trigger \"{name}\"")).with_hint("Must be superuser to create an event trigger."));
    }
    if !matches!(event, "ddl_command_start" | "ddl_command_end" | "sql_drop" | "login" | "table_rewrite") {
        return pg_err!(code::SYNTAX_ERROR, "unrecognized event name \"{event}\"");
    }
    let mut tags: Option<&Vec<String>> = None;
    for (var, list) in when {
        if var != "tag" {
            return pg_err!(code::SYNTAX_ERROR, "unrecognized filter variable \"{var}\"");
        }
        if tags.replace(list).is_some() {
            return pg_err!(code::SYNTAX_ERROR, "filter variable \"{var}\" specified more than once");
        }
    }
    let upper: Vec<String> = tags.into_iter().flatten().map(|t| t.to_ascii_uppercase()).collect();
    for (tag, given) in upper.iter().zip(tags.into_iter().flatten()) {
        let refused = || PgError::new(code::FEATURE_NOT_SUPPORTED, format!("event triggers are not supported for {given}"));
        match event {
            "login" => return pg_err!(code::FEATURE_NOT_SUPPORTED, "tag filtering is not supported for login event triggers"),
            "table_rewrite" if !REWRITES.contains(&tag.as_str()) => return Err(refused()),
            "table_rewrite" => {}
            _ if TAGS.contains(&tag.as_str()) => {}
            _ if OTHERS.contains(&tag.as_str()) => return Err(refused()),
            _ => return pg_err!(code::SYNTAX_ERROR, "filter value \"{given}\" not recognized for filter variable \"tag\""),
        }
    }
    if cat.event_triggers.iter().any(|t| t.name == name) {
        return pg_err!(code::DUPLICATE_OBJECT, "event trigger \"{name}\" already exists");
    }
    let f = cat.functions.values().find(|f| f.name == func && f.inputs().next().is_none());
    let Some(f) = f.filter(|f| f.ret.oid == crate::pgcat::EVENT_TRIGGEROID) else {
        let builtin = matches!(names::explicit(func), None | Some("pg_catalog" | names::NOWHERE)) && crate::pgcat::builtins_named(names::bare(func)).iter().any(|p| p.args.is_empty());
        if f.is_none() && !builtin {
            return pg_err!(code::UNDEFINED_FUNCTION, "function {}() does not exist", names::dotted(func));
        }
        return pg_err!("42P17", "function {} must return type event_trigger", names::dotted(func));
    };
    let oid = storage.alloc_oid();
    storage.mark_ddl_use(txn, f.oid)?;
    EventTrigger { oid, name: name.into(), event: event.into(), func: f.oid, enabled: 'O', tags: upper, comment: None }.store(storage, txn)?;
    crate::roles::own(storage, txn, cat, CLASS, oid, info.me.role)
}

pub fn run(db: &Database, txn: &Txn, cat: &Catalog, info: &SessionInfo, s: &EventTriggerStmt) -> PgResult<ExecResult> {
    let storage = &db.storage;
    let mut r = ExecResult::command(tag(s));
    let name = &s.name;
    let mine = || -> PgResult<&EventTrigger> {
        let t = find(cat, name)?;
        if cat.sec.owns(info.me.role, CLASS, t.oid) { Ok(t) } else { Err(acl::not_owner(Kind::EventTrigger, name)) }
    };
    match &s.cmd {
        EventTriggerCmd::Create { event, when, func } => create(storage, txn, cat, info, name, event, when, func)?,
        // AlterEventTrigger()
        EventTriggerCmd::Enable(state) => {
            let t = mine()?;
            t.replace(storage, txn, EventTrigger { enabled: *state, ..t.clone() })?;
        }
        EventTriggerCmd::Rename(to) => {
            let t = mine()?;
            if cat.event_triggers.iter().any(|t| t.name == *to) {
                return pg_err!(code::DUPLICATE_OBJECT, "event trigger \"{to}\" already exists");
            }
            t.replace(storage, txn, EventTrigger { name: to.clone(), ..t.clone() })?;
        }
        // AlterEventTriggerOwner_internal()
        EventTriggerCmd::Owner(to) => {
            let new = crate::roles::role_oid(cat, info, to)?;
            let t = find(cat, name)?;
            if cat.sec.owner(CLASS, t.oid) != new {
                mine()?;
                if !cat.sec.is_superuser(new) {
                    return Err(PgError::new(code::INSUFFICIENT_PRIVILEGE, format!("permission denied to change owner of event trigger \"{name}\"")).with_hint("The owner of an event trigger must be a superuser."));
                }
                storage.mark_ddl_shared(txn, new)?;
                crate::roles::own(storage, txn, cat, CLASS, t.oid, new)?;
            }
        }
        EventTriggerCmd::Drop { more, if_exists } => {
            for n in std::iter::once(name).chain(more) {
                match find(cat, n) {
                    Ok(t) => {
                        if !cat.sec.owns(info.me.role, CLASS, t.oid) {
                            return Err(acl::not_owner(Kind::EventTrigger, n));
                        }
                        drop(storage, txn, t)?;
                    }
                    Err(_) if *if_exists => r.notices.push(("NOTICE", format!("event trigger \"{n}\" does not exist, skipping"))),
                    Err(e) => return Err(e),
                }
            }
        }
        EventTriggerCmd::Comment(text) => {
            let t = mine()?;
            t.replace(storage, txn, EventTrigger { comment: text.clone().filter(|t| !t.is_empty()), ..t.clone() })?;
        }
    }
    Ok(r)
}

pub fn drop(storage: &Storage, txn: &Txn, t: &EventTrigger) -> PgResult<()> {
    t.remove(storage, txn)?;
    crate::roles::remove_rights(storage, txn, CLASS, t.oid)
}

pub fn tag(s: &EventTriggerStmt) -> &'static str {
    match s.cmd {
        EventTriggerCmd::Create { .. } => "CREATE EVENT TRIGGER",
        EventTriggerCmd::Drop { .. } => "DROP EVENT TRIGGER",
        EventTriggerCmd::Comment(_) => "COMMENT",
        _ => "ALTER EVENT TRIGGER",
    }
}

// ----------------------------------------------------------------------
// What a command has done
// ----------------------------------------------------------------------

/// ObjectAddress
type Address = (u32, u32, i32);

/// CollectedCommand
#[derive(Debug, Clone)]
struct Collected {
    tag: &'static str,
    what: What,
}

#[derive(Debug, Clone)]
enum What {
    Object(Address),
    /// GRANT and ALTER DEFAULT PRIVILEGES: the type of the objects
    Objects(String),
}

/// SQLDropObject
struct Dropped {
    address: Address,
    shown: Shown,
    original: bool,
    normal: bool,
}

/// EventTriggerQueryState
#[derive(Default)]
struct State {
    tag: &'static str,
    commands: Vec<Collected>,
    dropped: Vec<Dropped>,
    in_sql_drop: bool,
    /// the table and the reasons (AT_REWRITE_*)
    rewrite: Option<(u32, i32)>,
}

thread_local! {
    static STATES: RefCell<Vec<State>> = const { RefCell::new(vec![]) };
}

/// EventTriggerEndCompleteQuery()
struct Tracked;

impl Drop for Tracked {
    fn drop(&mut self) {
        STATES.with(|s| s.borrow_mut().pop());
    }
}

fn with_state<T>(f: impl FnOnce(&mut State) -> T) -> Option<T> {
    STATES.with(|s| s.borrow_mut().last_mut().map(f))
}

/// EventTriggerCollectSimpleCommand()
pub fn collected(tag: &'static str, class: u32, oid: u32) {
    with_state(|s| s.commands.push(Collected { tag, what: What::Object((class, oid, 0)) }));
}

/// The rows of users' objects, by class and oid; and the columns of tables
struct Snapshot {
    rows: BTreeMap<Address, Row>,
}

impl Snapshot {
    fn new(cat: &Catalog, info: &SessionInfo) -> Snapshot {
        let mut rows = BTreeMap::new();
        for (class, table) in crate::objectaddress::catalogs() {
            for r in crate::objectaddress::rows_of(cat, info, table) {
                if let Some(oid) = r.first().and_then(Datum::as_oid).filter(|o| *o >= FIRST_NORMAL_OID) {
                    rows.insert((class, oid, 0), r);
                }
            }
        }
        for t in cat.tables.values() {
            for (k, c) in t.columns.iter().enumerate() {
                rows.insert((acl::CLASS_REL, t.oid, k as i32 + 1), vec![Datum::Text(c.name.clone())]);
            }
        }
        Snapshot { rows }
    }

    /// Without the types that relations and other types have of their own
    fn of_class(&self, class: u32) -> impl Iterator<Item = (&Address, &Row)> {
        self.rows.range((class, 0, 0)..=(class, u32::MAX, i32::MAX)).filter(|(a, _)| a.2 == 0)
    }
}

/// A database may have thousands of tables, and the usual commands change one
/// or two: only these are compared, with those that they refer to
fn narrow(stmt: &Statement, old: &Catalog, new: &Catalog) -> Option<(Catalog, Catalog)> {
    use Statement as S;
    let usual = matches!(
        stmt,
        S::CreateTable(_) | S::CreateIndex(_) | S::AlterTable(_) | S::DropTable { .. } | S::CreateView(_) | S::DropView { .. } | S::CreateTableAs { .. } | S::CreateSequence { .. } | S::CreateFunction(_) | S::DropFunction { .. } | S::CreateSchema { .. }
    );
    if !usual || old.tables.len() < 50 {
        return None;
    }
    let same = |a: &Catalog, b: &Catalog, n: &str| matches!((a.tables.arc(n), b.tables.arc(n)), (Some(x), Some(y)) if Arc::ptr_eq(x, y));
    let mut names = std::collections::BTreeSet::new();
    let mut next: Vec<String> = old.tables.keys().chain(new.tables.keys()).filter(|n| !same(old, new, n)).cloned().collect();
    while let Some(n) = next.pop() {
        for cat in [old, new] {
            let Some(t) = cat.tables.arc(&n).filter(|_| !names.contains(&n)) else { continue };
            next.extend(t.fkeys.iter().map(|k| k.ref_table.clone()));
            let kin = t.parents.iter().chain(cat.children.get(&t.oid).into_iter().flatten());
            next.extend(kin.filter_map(|o| cat.oids.get(o).cloned()));
        }
        names.insert(n);
    }
    let changed: std::collections::HashSet<u32> = [old, new].into_iter().flat_map(|c| names.iter().filter_map(|n| c.tables.get(n))).map(|t| t.oid).collect();
    let of = |cat: &Catalog, other: &Catalog| {
        let differs = |(n, s): &(&String, &crate::catalog::Sequence)| s.owner.as_ref().is_some_and(|o| changed.contains(&o.table_oid)) || other.sequences.get(*n) != Some(*s);
        let sequences = cat.sequences.iter().filter(differs).map(|(n, s)| (n.clone(), s.clone())).collect();
        Catalog { tables: cat.tables.only(&names), sequences, ..cat.clone() }
    };
    Some((of(old, new), of(new, old)))
}

/// The class of the objects that a command is about
fn class_of(tag: &str) -> u32 {
    let what = tag.split_once(' ').map_or("", |t| t.1);
    match what {
        "FUNCTION" | "PROCEDURE" | "ROUTINE" | "AGGREGATE" => acl::CLASS_PROC,
        "TYPE" | "DOMAIN" => acl::CLASS_TYPE,
        "OPERATOR" => acl::CLASS_OPERATOR,
        "OPERATOR CLASS" => acl::CLASS_OPCLASS,
        "OPERATOR FAMILY" => acl::CLASS_OPFAMILY,
        "TRIGGER" => 2620,
        "RULE" => 2618,
        "POLICY" => 3256,
        "CAST" => 2605,
        "STATISTICS" => acl::CLASS_STATEXT,
        "PUBLICATION" => acl::CLASS_PUBLICATION,
        "SUBSCRIPTION" => acl::CLASS_SUBSCRIPTION,
        "SERVER" => acl::CLASS_SERVER,
        "FOREIGN DATA WRAPPER" => acl::CLASS_WRAPPER,
        "USER MAPPING" => 1418,
        "COLLATION" => acl::CLASS_COLLATION,
        "CONVERSION" => acl::CLASS_CONVERSION,
        "TEXT SEARCH CONFIGURATION" => acl::CLASS_TSCONFIG,
        "TEXT SEARCH DICTIONARY" => acl::CLASS_TSDICT,
        "TEXT SEARCH PARSER" => acl::CLASS_TSPARSER,
        "TEXT SEARCH TEMPLATE" => acl::CLASS_TSTEMPLATE,
        "SCHEMA" => acl::CLASS_SCHEMA,
        _ => acl::CLASS_REL,
    }
}

/// stringify_grant_objtype() and stringify_adefprivs_objtype()
fn grant_type(k: Kind, many: bool) -> String {
    let s = match k {
        Kind::ForeignDataWrapper => "FOREIGN DATA WRAPPER".into(),
        k => k.word().to_uppercase(),
    };
    if many { s + "S" } else { s }
}

/// The commands that a statement turned out to be
fn collect(stmt: &Statement, tag: &'static str, info: &SessionInfo, old: &Catalog, new: &Catalog, before: &Snapshot, after: &Snapshot) -> Vec<Collected> {
    let mut out: Vec<Collected> = vec![];
    let relation = |cat: &Catalog, n: &str| -> Option<u32> {
        let index = || cat.tables.values().filter(|t| names::schema_of(&t.name) == names::schema_of(n)).find_map(|t| crate::inherit::indexes(t).into_iter().find(|i| i.name == names::bare(n)).map(|i| i.oid));
        acl::relation(cat, n).map(|r| r.1).or_else(index)
    };
    let made = |class: u32| after.of_class(class).filter(|(a, _)| !before.rows.contains_key(a)).map(|(a, _)| *a);
    let changed = |class: u32| after.of_class(class).filter(|(a, r)| before.rows.get(a).is_some_and(|b| b != *r)).map(|(a, _)| *a);
    let object = |out: &mut Vec<Collected>, tag: &'static str, a: Address| out.push(Collected { tag, what: What::Object(a) });
    let rel = |oid: u32| (acl::CLASS_REL, oid, 0);
    // the sequences of a table's columns that are new: made before the
    // table, and then given to the column
    let sequences = |t: u32| -> Vec<Address> {
        let mut v: Vec<u32> = new.sequences.values().filter(|s| s.owner.as_ref().is_some_and(|o| o.table_oid == t) && !before.rows.contains_key(&rel(s.oid))).map(|s| s.oid).collect();
        v.sort_unstable();
        v.into_iter().map(rel).collect()
    };
    match stmt {
        Statement::CreateSchema { .. } | Statement::Reindex(_) => {}
        Statement::Grant(g) => out.push(Collected { tag: if g.grant { "GRANT" } else { "REVOKE" }, what: What::Objects(grant_type(g.kind, false)) }),
        Statement::DefaultPrivileges { action, .. } => out.push(Collected { tag, what: What::Objects(grant_type(action.kind, true)) }),
        Statement::AlterLargeObject { oid, .. } | Statement::Comment { on: CommentOn::LargeObject(oid), .. } => object(&mut out, tag, (crate::large::CLASS, *oid, 0)),
        Statement::Comment { .. } => {
            // (the description is that of the object)
            let list = |c: &Catalog| -> HashMap<Address, Option<String>> {
                let rows = crate::objectaddress::rows_of(c, info, "pg_description");
                rows.iter().map(|r| ((r[1].as_oid().unwrap_or(0), r[0].as_oid().unwrap_or(0), r[2].as_i64().unwrap_or(0) as i32), r[3].to_text())).collect()
            };
            let (a, b) = (list(old), list(new));
            let hit = b.iter().find(|(k, v)| a.get(k) != Some(v)).map(|x| x.0).or_else(|| a.keys().find(|k| !b.contains_key(k)));
            out.extend(hit.map(|a| Collected { tag, what: What::Object(*a) }));
        }
        Statement::CreateTable(c) => {
            let Some(oid) = relation(new, &c.name).filter(|o| !before.rows.contains_key(&rel(*o))) else { return out };
            let seqs = sequences(oid);
            seqs.iter().for_each(|s| object(&mut out, "CREATE SEQUENCE", *s));
            object(&mut out, tag, rel(oid));
            if let Some(t) = new.table_by_oid(oid) {
                // expandTableLikeClause(): defaults and CHECK constraints
                if !c.likes.is_empty() && (t.columns.iter().any(|c| c.default.is_some()) || !t.checks.is_empty()) {
                    object(&mut out, "ALTER TABLE", rel(oid));
                }
                // the primary key comes first
                let primary = t.unique.iter().find(|u| u.primary).map_or("", |u| u.name.as_str());
                let mut idx: Vec<(bool, u32)> = crate::inherit::indexes(t).iter().filter(|i| i.parent == 0).map(|i| (i.name != primary, i.oid)).collect();
                idx.sort_unstable();
                idx.into_iter().for_each(|i| object(&mut out, "CREATE INDEX", rel(i.1)));
                if t.bound.is_none() && !t.fkeys.is_empty() {
                    object(&mut out, "ALTER TABLE", rel(oid));
                }
                seqs.iter().for_each(|s| object(&mut out, "ALTER SEQUENCE", *s));
            }
        }
        Statement::CreateIndex(c) => {
            let t = new.tables.get(&c.table);
            let i = t.into_iter().flat_map(crate::inherit::indexes).map(|i| rel(i.oid)).find(|a| !before.rows.contains_key(a));
            out.extend(i.map(|a| Collected { tag, what: What::Object(a) }));
        }
        Statement::CreateView(c) => {
            let Some(oid) = relation(new, &c.name) else { return out };
            object(&mut out, tag, rel(oid));
            // one that was there gets its new options by ALTER TABLE, which
            // stands for this one
            if old.views.contains_key(&c.name) {
                object(&mut out, tag, rel(oid));
            }
        }
        Statement::CreateTableAs { name, .. } => out.extend(relation(new, name).filter(|o| !before.rows.contains_key(&rel(*o))).map(|o| Collected { tag, what: What::Object(rel(o)) })),
        Statement::CreateMatView(c) => out.extend(relation(new, &c.name).filter(|o| !before.rows.contains_key(&rel(*o))).map(|o| Collected { tag, what: What::Object(rel(o)) })),
        Statement::CreateSequence { name, .. } => out.extend(relation(new, name).filter(|o| !before.rows.contains_key(&rel(*o))).map(|o| Collected { tag, what: What::Object(rel(o)) })),
        Statement::RefreshMatView { name, .. } | Statement::AlterSequence { name, .. } | Statement::AlterIndexRename { name, .. } | Statement::AlterIndexOptions { name, .. } | Statement::AttachIndex { index: name, .. } => {
            out.extend(relation(old, name).map(|o| Collected { tag, what: What::Object(rel(o)) }));
        }
        Statement::AlterTable(a) => {
            let Some(oid) = relation(old, &a.table) else { return out };
            let sub = match a.actions.as_slice() {
                [AlterAction::RenameColumn { from, .. }] => old.tables.get(&a.table).and_then(|t| t.column_index(from)).map_or(0, |i| i as i32 + 1),
                _ => 0,
            };
            if let [AlterAction::RenameConstraint { to, .. }] = a.actions.as_slice() {
                let hit = after.of_class(2606).find(|(_, r)| r[1].to_text().as_deref() == Some(to) && r[8].as_oid() == Some(oid));
                out.extend(hit.map(|(a, _)| Collected { tag, what: What::Object(*a) }));
                return out;
            }
            let seqs = sequences(oid);
            seqs.iter().for_each(|s| object(&mut out, "CREATE SEQUENCE", *s));
            // an identity column's sequence gets the type of its column
            for s in old.sequences.values().filter(|s| s.owner.as_ref().is_some_and(|o| o.table_oid == oid)) {
                if new.sequences.values().any(|n| n.oid == s.oid && n.params != s.params) {
                    object(&mut out, "ALTER SEQUENCE", rel(s.oid));
                }
            }
            object(&mut out, tag, (acl::CLASS_REL, oid, sub));
            seqs.iter().for_each(|s| object(&mut out, "ALTER SEQUENCE", *s));
        }
        Statement::CreateType { name, .. } => out.extend(new.types.named(name).map(|o| Collected { tag, what: What::Object((acl::CLASS_TYPE, o, 0)) })),
        // (a composite type's attributes are those of its relation)
        Statement::AlterType { name, action: crate::ast::AlterTypeAction::Attributes(_), .. } => {
            let t = crate::pgtype::token_oid(&name.name).and_then(|o| after.rows.get(&(acl::CLASS_TYPE, o, 0)));
            let typrelid = crate::objectaddress::column_of("pg_type", "typrelid");
            out.extend(t.and_then(|r| r[typrelid].as_oid()).map(|o| Collected { tag, what: What::Object(rel(o)) }));
        }
        Statement::Policy(p) if !tag.starts_with("DROP ") => {
            let rel = relation(new, &p.table);
            let name = if let crate::ast::PolicyCmd::Rename { to } = &p.cmd { to } else { &p.name };
            let hit = after.of_class(3256).find(|(_, r)| r[1].to_text().as_ref() == Some(name) && r[2].as_oid() == rel);
            out.extend(hit.map(|(a, _)| Collected { tag, what: What::Object(*a) }));
        }
        Statement::AlterType { name, .. } => out.extend(crate::pgtype::token_oid(&name.name).map(|o| Collected { tag, what: What::Object((acl::CLASS_TYPE, o, 0)) })),
        _ if tag.starts_with("DROP ") => {}
        _ => {
            let class = class_of(tag);
            if class == acl::CLASS_OPCLASS && tag.starts_with("CREATE") {
                made(acl::CLASS_OPFAMILY).for_each(|a| object(&mut out, "CREATE OPERATOR FAMILY", a));
            }
            let first = out.len();
            if tag == "ALTER PUBLICATION" {
                [6106, 6237].into_iter().flat_map(made).for_each(|a| object(&mut out, tag, a));
            }
            if out.len() == first {
                let a = made(class).next().or_else(|| changed(class).next());
                out.extend(a.map(|a| Collected { tag, what: What::Object(a) }));
            }
        }
    }
    out
}

// ----------------------------------------------------------------------
// dependency.c
// ----------------------------------------------------------------------

/// DEPFLAG_*
const ORIGINAL: u8 = 1;
const NORMAL: u8 = 2;
const OTHER: u8 = 4;
const REVERSE: u8 = 8;

struct Dependencies {
    /// (the dependent object, what it depends on, deptype)
    all: Vec<(Address, Address, char)>,
    of: HashMap<(u32, u32), Vec<usize>>,
    on: HashMap<(u32, u32), Vec<usize>>,
    /// what is made with a relation: the relation, and the how manieth it is.
    /// The oids of these do not say that here
    made_with: HashMap<(u32, u32), (u32, u8)>,
}

impl Dependencies {
    fn new(cat: &Catalog, info: &SessionInfo) -> Dependencies {
        let mut d = Dependencies { all: vec![], of: HashMap::new(), on: HashMap::new(), made_with: HashMap::new() };
        for r in crate::objectaddress::rows_of(cat, info, "pg_depend") {
            let n = |i: usize| r[i].as_i64().or(r[i].as_oid().map(i64::from)).unwrap_or(0);
            let (a, b) = ((n(0) as u32, n(1) as u32, n(2) as i32), (n(3) as u32, n(4) as u32, n(5) as i32));
            let kind = r[6].to_text().and_then(|t| t.chars().next()).unwrap_or('n');
            d.of.entry((a.0, a.1)).or_default().push(d.all.len());
            d.on.entry((b.0, b.1)).or_default().push(d.all.len());
            if b.0 == acl::CLASS_REL {
                let rank = match a.0 {
                    acl::CLASS_REL if b.2 != 0 && cat.sequences.values().any(|s| s.oid == a.1) => 1,
                    acl::CLASS_TYPE if kind == 'i' => 2,
                    2604 => 3,
                    2606 if (crate::syscat::NOT_NULLS..crate::syscat::NOT_NULLS + 0x0C00_0000).contains(&a.1) => 5,
                    2606 if a.1 < crate::syscat::NOT_NULLS => 4,
                    2606 => 6,
                    _ => 0,
                };
                if rank > 0 && (a.0 != 2606 || kind == 'a') {
                    d.made_with.entry((a.0, a.1)).or_insert((b.1, rank));
                }
            }
            // (a domain's come after its array type)
            if (a.0, b.0) == (2606, acl::CLASS_TYPE) && kind == 'a' {
                d.made_with.entry((a.0, a.1)).or_insert((b.1 + 1, 4));
            }
            d.all.push((a, b, kind));
        }
        d
    }

    /// object_address_comparator(): the newest first
    fn age(&self, a: &Address) -> (std::cmp::Reverse<(u32, u8)>, std::cmp::Reverse<u32>, u32, u32) {
        let made = match *a {
            // (an index, and then its constraint: the number of a primary
            // key's index is from that of the table)
            (acl::CLASS_REL, o, _) if o >> 29 == 2 => (o & 0x1fff_ffff, 6),
            (2606, o, _) if o >> 29 == 3 => match self.made_with.get(&(a.0, a.1)) {
                Some((t, _)) if *t == o & 0x1fff_ffff => (*t, 7),
                _ => (o & 0x1fff_ffff, 1),
            },
            _ => self.made_with.get(&(a.0, a.1)).copied().unwrap_or((a.1, 0)),
        };
        (std::cmp::Reverse(made), std::cmp::Reverse(a.1), a.0, a.2 as u32)
    }

    /// findDependentObjects(): the dependent objects come before those that
    /// they depend on
    fn find(&self, object: Address, flags: u8, stack: &mut Vec<(Address, u8)>, out: &mut Vec<(Address, u8)>, pending: &[Address]) {
        let covers = |a: &Address, b: &Address| a.0 == b.0 && a.1 == b.1 && (a.2 == b.2 || a.2 == 0);
        // stack_address_present_add_flags(), object_address_present_add_flags()
        for list in [&mut *stack, &mut *out] {
            if let Some(x) = list.iter_mut().rev().find(|x| covers(&x.0, &object)) {
                if x.0 == object {
                    x.1 |= flags;
                }
                return;
            }
        }
        for &i in self.of.get(&(object.0, object.1)).into_iter().flatten() {
            let (me, other, kind) = self.all[i];
            if kind != 'i' || object.2 != 0 && me.2 != object.2 {
                continue;
            }
            if stack.iter().any(|x| covers(&x.0, &other)) {
                continue;
            }
            if stack.is_empty() && (flags & ORIGINAL == 0 || pending.iter().any(|p| covers(p, &other))) {
                return;
            }
            // it goes with the object that owns it
            self.find(other, REVERSE, stack, out, pending);
            if let Some(x) = out.iter_mut().rev().find(|x| x.0 == object) {
                x.1 |= flags;
            }
            return;
        }
        let mut next: Vec<(Address, u8)> = Vec::new();
        for &i in self.on.get(&(object.0, object.1)).into_iter().flatten() {
            let (me, other, kind) = self.all[i];
            if object.2 != 0 && other.2 != object.2 || (me.0, me.1) == (object.0, object.1) && object.2 == 0 {
                continue;
            }
            next.push((me, if kind == 'n' { NORMAL } else { OTHER }));
        }
        next.sort_by_key(|x| self.age(&x.0));
        stack.push((object, flags));
        for (o, f) in next {
            self.find(o, f, stack, out, pending);
        }
        let (object, flags) = stack.pop().expect("just pushed");
        out.push((object, flags));
    }
}

/// The objects that a statement drops by their names
fn named(stmt: &Statement, cat: &Catalog) -> Vec<Address> {
    let relations = |l: &[String]| l.iter().filter_map(|n| acl::relation(cat, n)).map(|r| (acl::CLASS_REL, r.1, 0)).collect();
    match stmt {
        Statement::DropTable { names, .. } | Statement::DropView { names, .. } | Statement::DropMatView { names, .. } | Statement::DropSequence { names, .. } => relations(names),
        Statement::DropSchema { names, .. } => names.iter().filter_map(|n| cat.schemas.get(n)).map(|s| (acl::CLASS_SCHEMA, s.oid, 0)).collect(),
        Statement::DropType { names, .. } => names.iter().filter_map(|n| crate::pgtype::token_oid(&n.name)).map(|o| (acl::CLASS_TYPE, o, 0)).collect(),
        Statement::DropFunction { kind, names, .. } => names.iter().filter_map(|f| crate::functions::lookup(cat, *kind, f, true).ok()?).map(|f| (acl::CLASS_PROC, f.oid, 0)).collect(),
        _ => vec![],
    }
}

/// EventTriggerSQLDropAddObject() for all that is not there any more, the
/// last one first
fn dropped(stmt: &Statement, old: &Catalog, new: &Catalog, info: &SessionInfo, before: &Snapshot, after: &Snapshot) -> PgResult<Vec<Dropped>> {
    // (an index that is written again gets another oid, and its constraint)
    let name = |class: u32, r: &Row| format!("{class} {:?} {:?}", r[1], r[if class == 2606 { 8 } else { 2 }]);
    let kept: std::collections::HashSet<String> = [acl::CLASS_REL, 2606].into_iter().flat_map(|c| after.of_class(c)).map(|(a, r)| name(a.0, r)).collect();
    // (what is in neither was not compared)
    let there = |a: &Address| after.rows.contains_key(a) || a.0 == acl::CLASS_REL && a.2 == 0 && !before.rows.contains_key(a) && new.oids.contains_key(&a.1) || matches!(a.0, acl::CLASS_REL | 2606) && a.2 == 0 && before.rows.get(a).is_some_and(|r| kept.contains(&name(a.0, r)));
    let gone: Vec<Address> = before.rows.keys().filter(|a| !there(a) && (a.2 == 0 || there(&(a.0, a.1, 0)))).copied().collect();
    // (a column after the dropped one has its number now)
    let columns: Vec<Address> = match stmt {
        Statement::AlterTable(a) => {
            let t = old.tables.get(&a.table);
            let named = a.actions.iter().filter_map(|x| if let AlterAction::DropColumn { name, .. } = x { Some(name) } else { None });
            named.filter_map(|n| Some((acl::CLASS_REL, t?.oid, t?.column_index(n)? as i32 + 1))).collect()
        }
        _ => vec![],
    };
    if gone.is_empty() && columns.is_empty() {
        return Ok(vec![]);
    }
    let d = Dependencies::new(old, info);
    let mut roots = named(stmt, old);
    roots.retain(|a| gone.contains(a));
    roots.extend(columns);
    if roots.is_empty() {
        let goes = |a: &Address| gone.contains(&(a.0, a.1, 0));
        roots = gone.iter().filter(|a| a.2 == 0 && !d.of.get(&(a.0, a.1)).into_iter().flatten().any(|i| goes(&d.all[*i].1))).copied().collect();
    }
    let identity = matches!(stmt, Statement::AlterTable(a) if a.actions.iter().any(|x| matches!(x, AlterAction::DropIdentity { .. })));
    let mut out = vec![];
    for (i, r) in roots.iter().enumerate() {
        d.find(*r, ORIGINAL, &mut vec![], &mut out, &roots[i + 1..]);
    }
    // the types and names as they were
    let _path = names::keep();
    crate::engine::enter_catalog(old, info);
    let mut list = vec![];
    // (DEPFLAG_SUBOBJECT: a column goes with its table)
    let whole: std::collections::HashSet<Address> = out.iter().map(|x| x.0).filter(|a| a.2 == 0).collect();
    for (a, flags) in out.into_iter().rev().filter(|(a, _)| a.0 != CLASS && (a.2 == 0 || !whole.contains(&(a.0, a.1, 0)))) {
        let is_root = roots.contains(&a);
        if !is_root && there(&(a.0, a.1, 0)) {
            continue;
        }
        if let Some(shown) = crate::objectaddress::shown(old, info, a.0, a.1, a.2)? {
            // (ATExecDropIdentity() says nothing of its sequence)
            if is_root && shown.kind == "sequence" && identity {
                continue;
            }
            list.push(Dropped { address: a, shown, original: flags & ORIGINAL != 0, normal: flags & (NORMAL | REVERSE) != 0 });
        }
    }
    Ok(list)
}

// ----------------------------------------------------------------------
// The calls
// ----------------------------------------------------------------------

fn lock<T>(m: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn is_on(info: &SessionInfo) -> bool {
    info.setting("event_triggers").is_none_or(|v| v != "off")
}

/// EventTriggerCommonSetup(): the triggers to call
fn runlist<'c>(cat: &'c Catalog, info: &SessionInfo, event: &str, tag: &str) -> Vec<&'c EventTrigger> {
    // filter_event_trigger()
    let replica = info.settings.get("session_replication_role").is_some_and(|r| r == "replica");
    let fires = |t: &&EventTrigger| t.event == event && !matches!((t.enabled, replica), ('D', _) | ('O', true) | ('R', false)) && (t.tags.is_empty() || t.tags.iter().any(|x| x == tag));
    cat.event_triggers.iter().filter(fires).collect()
}

/// EventTriggerInvoke(). False: there was none to call
fn fire(db: &Database, txn: &Txn, cat: &Arc<Catalog>, info: &SessionInfo, event: &str, tag: &str) -> PgResult<bool> {
    let list: Vec<u32> = runlist(cat, info, event, tag).into_iter().map(|t| t.func).collect();
    crate::stack::check_stack_depth()?;
    let mut cat = cat.clone();
    for (i, f) in list.iter().enumerate() {
        if i > 0 {
            cat = db.catalog(txn, info)?;
        }
        let Some(func) = cat.functions.get(f) else { return pg_err!(code::UNDEFINED_FUNCTION, "function with OID {f} does not exist") };
        crate::interrupt::check_for_interrupts()?;
        info.calls.defined(&cat);
        let rows = TxnRows::new(&db.storage, txn, &cat);
        let ctx = ExecCtx::new(&cat, &rows, &[], info);
        let caller = db.storage.enter_statement(txn);
        let r = crate::plpgsql::exec::call_event_trigger(func, event, tag, &ctx);
        db.storage.leave_statement(txn, caller);
        // (CommandCounterIncrement())
        db.storage.show_changes(txn);
        r?;
    }
    if !list.is_empty() {
        info.calls.defined(&db.catalog(txn, info)?);
    }
    Ok(!list.is_empty())
}

/// CreateCommandTag()
fn tag_of(stmt: &Statement) -> Option<&'static str> {
    if matches!(stmt, Statement::Reindex(_)) { Some("REINDEX") } else { crate::engine::writes(stmt) }
}

/// Do event triggers have something to do with this command?
pub fn concern(cat: &Catalog, info: &SessionInfo, stmt: &Statement) -> bool {
    !cat.event_triggers.is_empty() && is_on(info) && !matches!(stmt, Statement::EventTrigger(_)) && tag_of(stmt).is_some_and(|t| TAGS.contains(&t)) && !matches!(stmt, Statement::Comment { on: CommentOn::Role(_), .. })
}

type Work<'w> = &'w mut dyn FnMut(&Catalog, &mut RiState) -> PgResult<ExecResult>;

/// The event triggers around a command of a client or a function
/// (ProcessUtilitySlow())
pub fn around(db: &Database, txn: &Txn, info: &SessionInfo, ri: &mut RiState, stmt: &Statement, work: Work) -> PgResult<ExecResult> {
    let tag = tag_of(stmt).unwrap_or("");
    let mut cat = db.catalog(txn, info)?;
    // EventTriggerBeginCompleteQuery()
    let track = cat.event_triggers.iter().any(|t| t.enabled != 'D' && matches!(t.event.as_str(), "sql_drop" | "table_rewrite" | "ddl_command_end"));
    let _tracked = track.then(|| {
        STATES.with(|s| s.borrow_mut().push(State { tag, ..State::default() }));
        Tracked
    });
    if fire(db, txn, &cat, info, "ddl_command_start", tag)? {
        cat = db.catalog(txn, info)?;
    }
    let mut r = if track { observed(db, txn, &cat, info, ri, stmt, work)? } else { work(&cat, ri)? };
    if !track {
        return Ok(r);
    }
    let now = db.catalog(txn, info)?;
    // (what the command says comes before what they say)
    let ends = [("sql_drop", with_state(|s| !s.dropped.is_empty()) == Some(true)), ("ddl_command_end", true)];
    if ends.iter().any(|(e, yes)| *yes && !runlist(&now, info, e, tag).is_empty()) {
        lock(&info.calls.notices).append(&mut r.notices);
    }
    let mut now = now;
    for (event, yes) in ends {
        if yes {
            with_state(|s| s.in_sql_drop = event == "sql_drop");
            let fired = fire(db, txn, &now, info, event, tag);
            with_state(|s| s.in_sql_drop = false);
            if fired? {
                now = db.catalog(txn, info)?;
            }
        }
    }
    Ok(r)
}

/// The command, and what it has done for the state of the current one: also
/// for a part of another command (PROCESS_UTILITY_SUBCOMMAND)
pub fn observed(db: &Database, txn: &Txn, cat: &Arc<Catalog>, info: &SessionInfo, ri: &mut RiState, stmt: &Statement, work: Work) -> PgResult<ExecResult> {
    if STATES.with(|s| s.borrow().is_empty()) {
        return work(cat, ri);
    }
    let tag = tag_of(stmt).unwrap_or("");
    let r = work(cat, ri)?;
    let new = db.catalog(txn, info)?;
    let narrow = narrow(stmt, cat, &new);
    let (a, b) = narrow.as_ref().map_or((&**cat, &*new), |(a, b)| (a, b));
    crate::engine::enter_catalog(cat, info);
    let before = Snapshot::new(a, info);
    crate::engine::enter_catalog(&new, info);
    let after = Snapshot::new(b, info);
    let gone = dropped(stmt, cat, &new, info, &before, &after)?;
    crate::engine::enter_catalog(&new, info);
    let done = collect(stmt, tag, info, cat, &new, &before, &after);
    with_state(|s| {
        s.dropped.extend(gone);
        s.commands.extend(done);
    });
    Ok(r)
}

/// REINDEX says which indexes it has written
pub fn reindexed(index: u32) {
    collected("REINDEX", acl::CLASS_REL, index);
}

/// EventTriggerTableRewrite(): before a table is written again. `reason`:
/// AT_REWRITE_ALTER_PERSISTENCE (1), _DEFAULT_VAL (2), _COLUMN_REWRITE (4)
pub fn table_rewrite(txn: &Txn, cat: &Catalog, info: &SessionInfo, table: u32, reason: i32) -> PgResult<()> {
    let Some(db) = info.seq.as_ref().map(|s| &s.db) else { return Ok(()) };
    let Some(tag) = with_state(|s| s.tag) else { return Ok(()) };
    if reason == 0 || !is_on(info) || runlist(cat, info, "table_rewrite", tag).is_empty() {
        return Ok(());
    }
    with_state(|s| s.rewrite = Some((table, reason)));
    let r = fire(db, txn, &db.catalog(txn, info)?, info, "table_rewrite", tag);
    with_state(|s| s.rewrite = None);
    r.map(|_| ())
}

/// ATColumnChangeRequiresRewrite(): does a column with another type need
/// other bytes? (Some lengths and time zones need none)
pub fn needs_rewrite(from: &DataType, to: &DataType, info: &SessionInfo) -> bool {
    use DataType as T;
    let wider = |a: &Option<u32>, b: &Option<u32>| match (a, b) {
        (_, None) => true,
        (Some(a), Some(b)) => a <= b,
        _ => false,
    };
    // TimestampTimestampTzRequiresRewrite()
    let utc = || {
        let z = info.settings.get("timezone").map(|z| z.trim_matches('\'').to_ascii_lowercase()).unwrap_or_default();
        matches!(z.as_str(), "utc" | "gmt" | "etc/utc" | "etc/gmt" | "zulu" | "uct" | "universal" | "greenwich" | "gmt0" | "<+00>+00" | "<-00>-00" | "<+00>-00") || z.parse::<f64>() == Ok(0.0)
    };
    !match (from, to) {
        (a, b) if a == b => true,
        (T::Varchar(_) | T::Text, T::Text) => true,
        (T::Text, T::Varchar(None)) => true,
        (T::Varchar(a), T::Varchar(b)) => wider(a, b),
        (T::Numeric(_), T::Numeric(None)) => true,
        (T::Numeric(Some((p, s))), T::Numeric(Some((q, t)))) => s == t && p <= q,
        (T::Time(a), T::Time(b)) | (T::TimeTz(a), T::TimeTz(b)) | (T::Timestamp(a), T::Timestamp(b)) | (T::TimestampTz(a), T::TimestampTz(b)) => wider(a, b) || *b == Some(6),
        (T::Timestamp(a), T::TimestampTz(b)) | (T::TimestampTz(a), T::Timestamp(b)) => wider(a, b) && utc(),
        (T::Oid, T::Int4) | (T::Int4, T::Oid) => true,
        _ => false,
    }
}

/// EventTriggerOnLogin()
pub fn on_login(db: &Database, txn: &Txn, info: &SessionInfo) -> PgResult<()> {
    let cat = db.catalog(txn, info)?;
    if is_on(info) {
        fire(db, txn, &cat, info, "login", "LOGIN")?;
    }
    Ok(())
}

// ----------------------------------------------------------------------
// The functions for them
// ----------------------------------------------------------------------

fn out_of_place<T>(f: &str, place: &str) -> PgResult<T> {
    pg_err!("39P03", "{f}() can only be called in {place} event trigger function")
}

fn text(s: &str) -> Datum {
    Datum::Text(s.to_string())
}

/// pg_event_trigger_table_rewrite_oid() and _reason()
pub fn rewritten(f: &str) -> PgResult<Datum> {
    match with_state(|s| s.rewrite).flatten() {
        None => out_of_place(f, "a table_rewrite"),
        Some((oid, _)) if f.ends_with("_oid") => Ok(Datum::Oid(oid)),
        Some((_, reason)) => Ok(Datum::Int4(reason)),
    }
}

/// pg_event_trigger_dropped_objects()
pub fn dropped_objects() -> PgResult<Vec<Row>> {
    let texts = |v: &[String]| ArrayVal::new(v.iter().map(|s| text(s)).collect(), &DataType::Text);
    let opt = |s: &Option<String>| s.as_deref().map_or(Datum::Null, text);
    let rows = with_state(|s| {
        s.in_sql_drop.then(|| {
            let row = |d: &Dropped| {
                let (a, x) = (d.address, &d.shown);
                let bools = [d.original, d.normal, x.temp].map(Datum::Bool);
                let mut r = vec![Datum::Oid(a.0), Datum::Oid(a.1), Datum::Int4(a.2)];
                r.extend(bools);
                r.extend([text(&x.kind), opt(if x.schema.is_some() { &x.schema } else { &x.table_schema }), opt(&x.name), text(&x.identity), texts(&x.names), texts(&x.args)]);
                r
            };
            s.dropped.iter().map(row).collect()
        })
    });
    match rows.flatten() {
        Some(r) => Ok(r),
        None => out_of_place("pg_event_trigger_dropped_objects", "a sql_drop"),
    }
}

/// pg_event_trigger_ddl_commands()
pub fn ddl_commands(cat: &Catalog, info: &SessionInfo) -> PgResult<Vec<Row>> {
    let Some(list) = with_state(|s| s.commands.clone()) else { return out_of_place("pg_event_trigger_ddl_commands", "an") };
    let mut out = vec![];
    for c in list {
        let (at, rest) = match &c.what {
            What::Object(a) => {
                // (it may be gone again)
                let Some(x) = crate::objectaddress::shown(cat, info, a.0, a.1, a.2)? else { continue };
                ([Datum::Oid(a.0), Datum::Oid(a.1), Datum::Int4(a.2)], [text(&x.kind), x.schema.as_deref().map_or(Datum::Null, text), text(&x.identity)])
            }
            What::Objects(k) => ([Datum::Null, Datum::Null, Datum::Null], [text(k), Datum::Null, Datum::Null]),
        };
        let mut r: Row = at.into();
        r.push(text(c.tag));
        r.extend(rest);
        r.extend([Datum::Bool(false), Datum::Null]);
        out.push(r);
    }
    Ok(out)
}
