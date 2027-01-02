//! Tablespaces: a port of src/backend/commands/tablespace.c and of
//! AlterTableMoveAll() of tablecmds.c (PostgreSQL 19.0). The directories and
//! files are the work of storage/space.rs.
//!
//! Portions Copyright (c) 1996-2026, PostgreSQL Global Development Group
//! Portions Copyright (c) 1994, Regents of the University of California

use crate::acl::{self, CLASS_REL, CLASS_TABLESPACE, CREATE, Kind};
use crate::analyze::SessionInfo;
use crate::ast::{AlterAction, RoleSpec, Statement, TableConstraint, TablespaceCmd, TablespaceStmt};
use crate::catalog::{Catalog, Index, IndexMore, Table};
use crate::engine::{Database, ExecResult, write_index_def, write_table_def};
use crate::error::{PgError, PgResult, code};
use crate::names;
use crate::pg_err;
use crate::pgtype::{self, pack, unpack};
use crate::reloptions::RelOption;
use crate::storage::{CATALOG_TREE, Storage, Txn, WriteMode};
use crate::types::Datum;
use std::borrow::Cow;
use std::sync::Arc;

/// MyDatabaseTableSpace
pub const DEFAULT: u32 = 1663;
pub const GLOBAL: u32 = 1664;

/// A row of pg_tablespace
#[derive(Debug, Clone)]
pub struct Tablespace {
    pub oid: u32,
    pub name: String,
    /// empty: it is in the data directory
    pub location: String,
    pub options: Vec<RelOption>,
    pub comment: Option<String>,
}

impl Tablespace {
    fn key(name: &str) -> String {
        format!("\u{1}tablespace {name}")
    }

    fn store(&self, storage: &Storage, txn: &Txn) -> PgResult<()> {
        let mut v = vec![self.name.clone(), self.location.clone(), self.comment.as_ref().map_or(String::new(), |c| format!("={c}"))];
        v.extend(self.options.iter().flat_map(|o| [o.name.clone(), o.value.as_ref().map_or(String::new(), |v| format!("={v}"))]));
        crate::engine::catalog_insert(storage, txn, &Self::key(&self.name), self.oid, &pack(&v), "tablespace")
    }

    fn remove(&self, storage: &Storage, txn: &Txn) -> PgResult<()> {
        storage.mark_ddl(txn, self.oid)?;
        storage.write(txn, CATALOG_TREE, vec![Datum::Text(Self::key(&self.name))], WriteMode::Delete, None).map(|_| ())
    }

    fn replace(&self, storage: &Storage, txn: &Txn, new: Tablespace) -> PgResult<()> {
        self.remove(storage, txn)?;
        new.store(storage, txn)
    }

    pub fn load(oid: u32, text: &str) -> Option<Tablespace> {
        let v = unpack(text)?;
        let [name, location, comment, options @ ..] = v.as_slice() else { return None };
        let some = |s: &String| s.strip_prefix('=').map(String::from);
        Some(Tablespace { oid, name: name.clone(), location: location.clone(), comment: some(comment), options: options.chunks(2).map(|o| RelOption { namespace: None, name: o[0].clone(), value: o.get(1).and_then(some) }).collect() })
    }
}

// ----------------------------------------------------------------------
// Names
// ----------------------------------------------------------------------

/// Its name in a statement once it is known, and in stored definitions
pub fn token(oid: u32) -> Option<String> {
    (oid != 0).then(|| pgtype::token(oid))
}

pub fn of_token(name: &Option<String>) -> u32 {
    name.as_deref().and_then(pgtype::token_oid).unwrap_or(0)
}

/// Of a stored definition
pub fn clause(oid: u32) -> String {
    token(oid).map_or(String::new(), |t| format!(" TABLESPACE {}", names::stored(&t)))
}

/// The two that are always there are in the catalog once they are changed
pub fn all(cat: &Catalog) -> Vec<Cow<'_, Tablespace>> {
    let builtin = [(DEFAULT, "pg_default"), (GLOBAL, "pg_global")].into_iter().filter(|b| !cat.tablespaces.iter().any(|t| t.oid == b.0));
    builtin.map(|(oid, n)| Cow::Owned(Tablespace { oid, name: n.into(), location: String::new(), options: vec![], comment: None })).chain(cat.tablespaces.iter().map(Cow::Borrowed)).collect()
}

/// get_tablespace_oid()
pub fn find(cat: &Catalog, name: &str) -> Option<u32> {
    cat.tablespaces.iter().find(|t| t.name == name).map(|t| t.oid).or_else(|| all(cat).iter().find(|t| t.name == name).map(|t| t.oid))
}

pub fn named(cat: &Catalog, name: &str) -> PgResult<u32> {
    find(cat, name).ok_or_else(|| PgError::new(code::UNDEFINED_OBJECT, format!("tablespace \"{name}\" does not exist")))
}

/// get_tablespace_name()
pub fn name(cat: &Catalog, oid: u32) -> Option<String> {
    all(cat).iter().find(|t| t.oid == oid).map(|t| t.name.clone())
}

/// Of the columns "tablespace" of the system views
pub fn shown(cat: &Catalog, oid: u32) -> Datum {
    name(cat, oid).map_or(Datum::Null, Datum::Text)
}

/// Everybody may use that of the database
fn may_create(cat: &Catalog, info: &SessionInfo, oid: u32) -> PgResult<()> {
    if oid != 0 && oid != DEFAULT && !cat.sec.allows(Kind::Tablespace, CLASS_TABLESPACE, oid, info.me.role, CREATE) {
        return Err(acl::denied(Kind::Tablespace, &name(cat, oid).unwrap_or_default()));
    }
    Ok(())
}

fn only_shared() -> PgError {
    PgError::new(code::INVALID_PARAMETER_VALUE, "only shared relations can be placed in pg_global tablespace")
}

/// SplitIdentifierString(), for temp_tablespaces
fn list(value: &str) -> Option<Vec<String>> {
    if value.trim().is_empty() {
        return Some(vec![]);
    }
    names::split_identifiers(value)
}

/// GetDefaultTablespace()
fn default(cat: &Catalog, info: &SessionInfo, temp: bool, partitioned: bool) -> PgResult<u32> {
    let setting = |n: &str| info.settings.get(n).map(String::as_str).filter(|v| !v.is_empty());
    if temp {
        // (PostgreSQL takes one after the other, from a random one on)
        let all = setting("temp_tablespaces").and_then(list).unwrap_or_default();
        let first = all.iter().find_map(|n| if n.is_empty() { Some(0) } else { find(cat, n).filter(|o| may_create(cat, info, *o).is_ok()) });
        return Ok(first.filter(|o| *o != DEFAULT).unwrap_or(0));
    }
    match setting("default_tablespace").and_then(|n| find(cat, n)) {
        Some(DEFAULT) if partitioned => Err(no_default()),
        Some(DEFAULT) | None => Ok(0),
        Some(o) => Ok(o),
    }
}

fn no_default() -> PgError {
    PgError::new(code::FEATURE_NOT_SUPPORTED, "cannot specify default tablespace for partitioned relations")
}

/// Where a new relation goes (DefineRelation(), DefineIndex()). `parent`: a
/// partition goes where the partitioned table says
fn choose(cat: &Catalog, info: &SessionInfo, given: &Option<String>, temp: bool, partitioned: bool, parent: u32) -> PgResult<Option<String>> {
    let oid = match given {
        Some(n) if pgtype::token_oid(n).is_some() => return Ok(given.clone()),
        Some(n) => match named(cat, n)? {
            DEFAULT if partitioned => return Err(no_default()),
            o => o,
        },
        None if parent != 0 => parent,
        None => default(cat, info, temp, partitioned)?,
    };
    may_create(cat, info, oid)?;
    if oid == GLOBAL {
        return Err(only_shared());
    }
    Ok(token(if oid == DEFAULT { 0 } else { oid }))
}

fn has_index(tc: &TableConstraint) -> bool {
    (tc.primary || tc.exclude.is_some() || (tc.check.is_none() && tc.fk.is_none() && !tc.not_null && !tc.excluded)) && tc.using_index.is_none()
}

/// The statement with the tablespaces that the relations it makes go to, if
/// that is not simply that of the database
pub fn chosen(cat: &Catalog, info: &SessionInfo, stmt: &Statement) -> PgResult<Option<Statement>> {
    let some = |n: &str| info.settings.get(n).is_some_and(|v| !v.is_empty());
    let set = some("default_tablespace") || some("temp_tablespaces");
    let constraint = |tc: &mut TableConstraint, temp: bool, partitioned: bool| -> PgResult<()> {
        if has_index(tc) {
            tc.tail.tablespace = choose(cat, info, &tc.tail.tablespace, temp, partitioned, 0)?;
            if let Some(e) = &mut tc.exclude {
                e.tail.tablespace = tc.tail.tablespace.clone();
            }
        }
        Ok(())
    };
    match stmt {
        Statement::CreateTable(c) => {
            let parent = c.of.as_ref().and_then(|o| cat.tables.get(&o.0)).map_or(0, |t| t.tablespace);
            let named = c.tablespace.is_some() || c.constraints.iter().any(|t| t.tail.tablespace.is_some()) || c.columns.iter().any(|c| c.key_tail.iter().any(|t| t.tablespace.is_some()));
            if !(set || named || parent != 0) || c.foreign.is_some() || cat.relation_exists(&c.name) {
                return Ok(None);
            }
            let mut c = c.clone();
            let (temp, partitioned) = (names::in_temp(&c.name), c.partition_by.is_some());
            c.tablespace = choose(cat, info, &c.tablespace, temp, partitioned, parent)?;
            for col in &mut c.columns {
                let keys = [col.primary_key, col.unique];
                for (tail, _) in col.key_tail.iter_mut().zip(keys).filter(|x| x.1) {
                    tail.tablespace = choose(cat, info, &tail.tablespace, temp, partitioned, 0)?;
                }
                col.constraints.iter_mut().try_for_each(|tc| if tc.primary || tc.exclude.is_some() { constraint(tc, temp, partitioned) } else { Ok(()) })?;
            }
            c.constraints.iter_mut().try_for_each(|tc| constraint(tc, temp, partitioned))?;
            // (the text does not say where)
            c.source.clear();
            Ok(Some(Statement::CreateTable(c)))
        }
        Statement::CreateTableAs { name, tablespace, .. } if (set || tablespace.is_some()) && !cat.relation_exists(name) => {
            let to = choose(cat, info, tablespace, names::in_temp(name), false, 0)?;
            let mut s = stmt.clone();
            if let Statement::CreateTableAs { tablespace, .. } = &mut s {
                *tablespace = to;
            }
            Ok(Some(s))
        }
        Statement::CreateMatView(c) if (set || c.tablespace.is_some()) && !cat.relation_exists(&c.name) => {
            let mut c = c.clone();
            c.tablespace = choose(cat, info, &c.tablespace, false, false, 0)?;
            Ok(Some(Statement::CreateMatView(c)))
        }
        Statement::CreateIndex(c) if set || c.tail.tablespace.is_some() => {
            let Some(t) = cat.tables.get(&c.table) else { return Ok(None) };
            let mut c = c.clone();
            c.tail.tablespace = choose(cat, info, &c.tail.tablespace, names::in_temp(&t.name), t.partitioned(), 0)?;
            Ok(Some(Statement::CreateIndex(c)))
        }
        Statement::AlterTable(a) => {
            let Some(t) = cat.tables.get(&a.table) else { return Ok(None) };
            let keys = |x: &AlterAction| match x {
                AlterAction::AddConstraint(tc) => has_index(tc) && (set || tc.tail.tablespace.is_some()),
                AlterAction::AddColumn { col, .. } => (col.primary_key || col.unique) && (set || col.key_tail.iter().any(|t| t.tablespace.is_some())),
                _ => false,
            };
            if !a.actions.iter().any(keys) {
                return Ok(None);
            }
            let (temp, partitioned) = (names::in_temp(&t.name), t.partitioned());
            let mut a = a.clone();
            for x in &mut a.actions {
                match x {
                    AlterAction::AddConstraint(tc) => constraint(tc, temp, partitioned)?,
                    AlterAction::AddColumn { col, .. } => {
                        let keys = [col.primary_key, col.unique];
                        for (tail, _) in col.key_tail.iter_mut().zip(keys).filter(|x| x.1) {
                            tail.tablespace = choose(cat, info, &tail.tablespace, temp, partitioned, 0)?;
                        }
                    }
                    _ => {}
                }
            }
            Ok(Some(Statement::AlterTable(a)))
        }
        _ => Ok(None),
    }
}

/// check_default_tablespace(), check_temp_tablespaces()
pub fn check_setting(setting: &str, value: &str, cat: &Catalog, info: Option<&SessionInfo>) -> PgResult<()> {
    let bad = |d: String| Err(PgError::new(code::INVALID_PARAMETER_VALUE, format!("invalid value for parameter \"{setting}\": \"{value}\"")).with_detail(d));
    if setting == "default_tablespace" {
        return if value.is_empty() || find(cat, value).is_some() { Ok(()) } else { bad(format!("Tablespace \"{value}\" does not exist.")) };
    }
    let Some(all) = list(value) else { return bad("List syntax is invalid.".into()) };
    for n in all.iter().filter(|n| !n.is_empty()) {
        let oid = named(cat, n)?;
        if let Some(info) = info {
            may_create(cat, info, oid)?;
        }
    }
    Ok(())
}

// ----------------------------------------------------------------------
// The commands
// ----------------------------------------------------------------------

/// canonicalize_path()
fn canonical(path: &str) -> String {
    let mut out: Vec<&str> = Vec::new();
    let root = path.starts_with('/');
    for p in path.split('/') {
        match p {
            "" | "." => {}
            ".." if out.last().is_some_and(|l| *l != "..") => {
                out.pop();
            }
            ".." if root => {}
            p => out.push(p),
        }
    }
    let rest = out.join("/");
    match (root, rest.is_empty()) {
        (true, _) => format!("/{rest}"),
        (false, true) if !path.is_empty() => ".".into(),
        _ => rest,
    }
}

fn check_name(new: &str) -> PgResult<()> {
    if new.starts_with("pg_") {
        return Err(PgError::new("42939", format!("unacceptable tablespace name \"{new}\"")).with_detail("The prefix \"pg_\" is reserved for system tablespaces."));
    }
    Ok(())
}

fn check_lines(new: &str) -> PgResult<()> {
    if new.contains(['\n', '\r']) {
        return pg_err!(code::INVALID_PARAMETER_VALUE, "tablespace name \"{new}\" contains a newline or carriage return character");
    }
    Ok(())
}

fn exists(name: &str) -> PgError {
    PgError::new(code::DUPLICATE_OBJECT, format!("tablespace \"{name}\" already exists"))
}

/// CreateTableSpace()
fn create(storage: &Storage, txn: &Txn, cat: &Catalog, info: &SessionInfo, name: &str, owner: Option<&RoleSpec>, location: &str, options: &[RelOption]) -> PgResult<Vec<(&'static str, String)>> {
    if !cat.sec.is_superuser(info.me.role) {
        return Err(PgError::new(code::INSUFFICIENT_PRIVILEGE, format!("permission denied to create tablespace \"{name}\"")).with_hint("Must be superuser to create a tablespace."));
    }
    let mut notices = vec![];
    let owner = owner.map_or(Ok(info.me.role), |o| crate::roles::role_oid(cat, info, o))?;
    let location = canonical(location);
    if location.contains('\'') {
        return pg_err!("42602", "tablespace location cannot contain single quotes");
    }
    check_lines(name)?;
    let in_place = location.is_empty() && info.settings.get("allow_in_place_tablespaces").is_some_and(|v| v == "on");
    if !in_place && !location.starts_with('/') {
        return pg_err!("42P17", "tablespace location must be an absolute path");
    }
    if location.len() + 80 > 1024 {
        return pg_err!("42P17", "tablespace location \"{location}\" is too long");
    }
    let data = storage.directory().and_then(|d| std::fs::canonicalize(d).ok());
    if !in_place && data.is_some_and(|d| std::path::Path::new(&location).starts_with(d)) {
        notices.push(("WARNING", "tablespace location should not be inside the data directory".into()));
    }
    check_name(name)?;
    if find(cat, name).is_some() {
        return Err(exists(name));
    }
    crate::reloptions::check_space_options(options)?;
    let oid = storage.alloc_oid();
    Tablespace { oid, name: name.into(), location: location.clone(), options: options.to_vec(), comment: None }.store(storage, txn)?;
    crate::roles::own(storage, txn, cat, CLASS_TABLESPACE, oid, owner)?;
    storage.create_space(oid, &location)?;
    Ok(notices)
}

fn indexes(t: &Table) -> impl Iterator<Item = (&str, u32, &Option<Arc<IndexMore>>)> {
    let keys = t.unique.iter().filter(|u| u.primary).map(|u| (u.name.as_str(), 0, &u.more));
    keys.chain(t.indexes.iter().map(|i| (i.name.as_str(), i.oid, &i.more)))
}

fn space(more: &Option<Arc<IndexMore>>) -> u32 {
    more.as_ref().map_or(0, |m| m.tablespace)
}

/// Partitioned tables and indexes in a tablespace, which have no files but
/// depend on it: (oid, the key of the relation, is it an index?)
pub fn dependents(cat: &Catalog, oid: u32) -> Vec<(u32, String, bool)> {
    let mut v = Vec::new();
    for t in cat.tables.values().filter(|t| t.partitioned()) {
        if t.tablespace == oid {
            v.push((t.oid, t.name.clone(), false));
        }
        v.extend(crate::inherit::indexes(t).into_iter().filter(|i| space(&i.more) == oid).map(|i| (i.oid, names::beside(&t.name, &i.name), true)));
    }
    v.sort();
    v
}

/// DropTableSpace()
fn drop(storage: &Storage, txn: &Txn, cat: &Catalog, t: &Tablespace) -> PgResult<()> {
    let name = &t.name;
    let deps = dependents(cat, t.oid);
    if !deps.is_empty() {
        let lines: Vec<String> = deps.iter().map(|(_, k, index)| format!("tablespace for {} {}", if *index { "index" } else { "table" }, names::shown(k))).collect();
        return Err(PgError::new(code::DEPENDENT_OBJECTS_STILL_EXIST, format!("tablespace \"{name}\" cannot be dropped because some objects depend on it")).with_detail(crate::engine::first_hundred(lines)));
    }
    let not_empty = || PgError::new("55000", format!("tablespace \"{name}\" is not empty"));
    if cat.tables.values().any(|x| x.tablespace == t.oid || indexes(x).any(|i| space(i.2) == t.oid)) {
        return Err(not_empty());
    }
    t.remove(storage, txn)?;
    if !storage.drop_space(t.oid)? {
        // (the files of dropped tables go at a checkpoint)
        storage.checkpoint()?;
        if !storage.drop_space(t.oid)? {
            return Err(not_empty());
        }
    }
    Ok(())
}

pub fn run(db: &Database, txn: &Txn, cat: &Catalog, info: &SessionInfo, s: &TablespaceStmt) -> PgResult<ExecResult> {
    let storage = &db.storage;
    let (name, me) = (&s.name, info.me.role);
    let mut r = ExecResult::command(tag(s));
    if let TablespaceCmd::Create { owner, location, options } = &s.cmd {
        r.notices = create(storage, txn, cat, info, name, owner.as_ref(), location, options)?;
        return Ok(r);
    }
    let oid = match (named(cat, name), &s.cmd) {
        (Err(_), TablespaceCmd::Drop { if_exists: true }) => return Ok(r.with_notice(format!("tablespace \"{name}\" does not exist, skipping"))),
        (x, _) => x?,
    };
    if let TablespaceCmd::Owner(to) = &s.cmd {
        let new = crate::roles::role_oid(cat, info, to)?;
        if cat.sec.owner(CLASS_TABLESPACE, oid) != new {
            if !cat.sec.owns(me, CLASS_TABLESPACE, oid) {
                return Err(acl::not_owner(Kind::Tablespace, name));
            }
            cat.sec.check_can_set_role(me, new)?;
            storage.mark_ddl_shared(txn, new)?;
            crate::roles::own(storage, txn, cat, CLASS_TABLESPACE, oid, new)?;
        }
        return Ok(r);
    }
    if !cat.sec.owns(me, CLASS_TABLESPACE, oid) {
        return Err(if matches!(s.cmd, TablespaceCmd::Rename(_)) { acl::denied(Kind::Tablespace, name) } else { acl::not_owner(Kind::Tablespace, name) });
    }
    let all = all(cat);
    let t: &Tablespace = all.iter().find(|t| t.oid == oid).expect("it has a name");
    match &s.cmd {
        TablespaceCmd::Drop { .. } if matches!(oid, DEFAULT | GLOBAL) => return Err(acl::denied(Kind::Tablespace, name)),
        TablespaceCmd::Drop { .. } => drop(storage, txn, cat, t)?,
        TablespaceCmd::Rename(new) => {
            check_name(new)?;
            check_lines(new)?;
            if find(cat, new).is_some() {
                return Err(exists(new));
            }
            t.replace(storage, txn, Tablespace { name: new.clone(), ..t.clone() })?;
        }
        TablespaceCmd::Options { options, reset } => {
            let options = crate::reloptions::changed(&t.options, options, *reset)?;
            crate::reloptions::check_space_options(&options)?;
            t.replace(storage, txn, Tablespace { options, ..t.clone() })?;
        }
        TablespaceCmd::Comment(c) => t.replace(storage, txn, Tablespace { comment: c.clone().filter(|c| !c.is_empty()), ..t.clone() })?,
        TablespaceCmd::Create { .. } | TablespaceCmd::Owner(_) => unreachable!("done above"),
    }
    Ok(r)
}

pub fn tag(s: &TablespaceStmt) -> &'static str {
    match s.cmd {
        TablespaceCmd::Create { .. } => "CREATE TABLESPACE",
        TablespaceCmd::Drop { .. } => "DROP TABLESPACE",
        TablespaceCmd::Comment(_) => "COMMENT",
        _ => "ALTER TABLESPACE",
    }
}

pub fn move_tag(kind: char) -> &'static str {
    match kind {
        'i' => "ALTER INDEX",
        'm' => "ALTER MATERIALIZED VIEW",
        _ => "ALTER TABLE",
    }
}

// ----------------------------------------------------------------------
// Moving
// ----------------------------------------------------------------------

/// The file of a new index goes to its tablespace. (Those of a partitioned
/// table have none that counts)
pub fn place_index(storage: &Storage, txn: &Txn, t: &Table, i: &Index) {
    if space(&i.more) != 0 && !t.partitioned() {
        storage.place(txn, i.oid, space(&i.more));
    }
}

/// ATPrepSetTableSpace(): the tablespace with the name, if the session may
/// use it
pub fn destination(cat: &Catalog, info: &SessionInfo, to: &str) -> PgResult<u32> {
    let oid = named(cat, to)?;
    may_create(cat, info, oid)?;
    Ok(oid)
}

/// CheckRelationTableSpaceMove(): what its reltablespace becomes, if it moves
pub fn moves(old: u32, to: u32) -> PgResult<Option<u32>> {
    match to {
        t if t == old || (t == DEFAULT && old == 0) => Ok(None),
        GLOBAL => Err(only_shared()),
        DEFAULT => Ok(Some(0)),
        t => Ok(Some(t)),
    }
}

/// Another one for an index; it is written with its table. Did it move?
pub fn move_index(storage: &Storage, txn: &Txn, t: &mut Table, name: &str, to: u32) -> PgResult<bool> {
    let change = |more: &mut Option<Arc<IndexMore>>| -> PgResult<Option<u32>> {
        let new = moves(space(more), to)?;
        if let Some(n) = new {
            let mut m = more.as_deref().cloned().unwrap_or_default();
            m.tablespace = n;
            *more = m.settled();
        }
        Ok(new)
    };
    let mut moved = false;
    for u in t.unique.iter_mut().filter(|u| u.name == name) {
        moved |= change(&mut u.more)?.is_some();
    }
    let partitioned = t.partitioned();
    for i in t.indexes.iter_mut().filter(|i| i.name == name) {
        if let Some(n) = change(&mut i.more)? {
            moved = true;
            if !partitioned {
                storage.place(txn, i.oid, n);
            }
        }
    }
    Ok(moved)
}

/// The same for REINDEX (TABLESPACE ...), and for all in a tablespace
pub fn set_index(storage: &Storage, txn: &Txn, t: &Table, name: &str, to: u32) -> PgResult<()> {
    let mut t = t.clone();
    if !move_index(storage, txn, &mut t, name, to)? {
        return Ok(());
    }
    storage.mark_ddl(txn, t.oid)?;
    if t.unique.iter().any(|u| u.name == name) {
        write_table_def(storage, txn, &t)?;
    }
    match t.indexes.iter().find(|i| i.name == name) {
        Some(i) => write_index_def(storage, txn, &t, i),
        None => Ok(()),
    }
}

/// AlterTableMoveAll()
#[allow(clippy::too_many_arguments)]
pub fn move_all(db: &Database, txn: &Txn, cat: &Catalog, info: &SessionInfo, kind: char, from: &str, roles: &[RoleSpec], to: &str, nowait: bool) -> PgResult<ExecResult> {
    let storage = &db.storage;
    let r = ExecResult::command(move_tag(kind));
    let roles = roles.iter().map(|r| crate::roles::role_oid(cat, info, r)).collect::<PgResult<Vec<u32>>>()?;
    let (from, to) = (named(cat, from)?, named(cat, to)?);
    if from == GLOBAL || to == GLOBAL {
        return pg_err!(code::INVALID_PARAMETER_VALUE, "cannot move relations in to or out of pg_global tablespace");
    }
    may_create(cat, info, to)?;
    if from == to {
        return Ok(r);
    }
    let old = if from == DEFAULT { 0 } else { from };
    let mut todo: Vec<(u32, &Table, Option<String>)> = Vec::new();
    for t in cat.tables.values().filter(|t| !names::is_temp(names::schema_of(&t.name)) && t.foreign.is_none()) {
        let owner = cat.sec.owner(CLASS_REL, t.oid);
        if !roles.is_empty() && !roles.contains(&owner) {
            continue;
        }
        if kind == 'i' {
            todo.extend(crate::inherit::indexes(t).into_iter().filter(|i| space(&i.more) == old).map(|i| (i.oid, t, Some(i.name))));
        } else if t.tablespace == old && t.matview.is_some() == (kind == 'm') {
            todo.push((t.oid, t, None));
        }
    }
    todo.sort_by_key(|x| x.0);
    for (_, t, index) in &todo {
        if !cat.sec.owns(info.me.role, CLASS_REL, t.oid) {
            let (k, n) = match index {
                Some(i) => (Kind::Index, i.as_str()),
                None => (if kind == 'm' { Kind::MatView } else { Kind::Table }, names::bare(&t.name)),
            };
            return Err(acl::not_owner(k, n));
        }
        if nowait && storage.lock_table_now(txn, t.oid, crate::storage::locks::LockMode::AccessExclusive, true)?.is_none() {
            let n = index.as_deref().unwrap_or(names::bare(&t.name));
            return pg_err!("55006", "aborting because lock on relation \"{}.{n}\" is not available", names::schema_of(&t.name));
        }
        storage.mark_ddl(txn, t.oid)?;
    }
    if todo.is_empty() {
        return Ok(r.with_notice(format!("no matching relations in tablespace \"{}\" found", if old == 0 { "(database default)".into() } else { name(cat, old).unwrap_or_default() })));
    }
    for (_, t, index) in todo {
        // (two indexes of a table: with what the first has changed)
        let cat = db.catalog(txn, info)?;
        let t = &cat.tables[&t.name];
        match index {
            Some(i) => set_index(storage, txn, t, &i, to)?,
            None => {
                let mut t = t.clone();
                t.tablespace = moves(t.tablespace, to)?.unwrap_or(t.tablespace);
                if !t.partitioned() {
                    storage.place(txn, t.oid, t.tablespace);
                }
                write_table_def(storage, txn, &t)?;
            }
        }
    }
    Ok(r)
}

// ----------------------------------------------------------------------
// The start, and functions
// ----------------------------------------------------------------------

/// The directories and files are as the catalog says, once the server starts,
/// even if it ended in between
pub fn settle(storage: &Storage, cat: &Catalog) {
    if !storage.is_persistent() {
        return;
    }
    let there = storage.spaces();
    let own = || cat.tablespaces.iter().filter(|t| !matches!(t.oid, DEFAULT | GLOBAL));
    if own().next().is_none() && there.is_empty() {
        return;
    }
    for t in own().filter(|t| !there.contains(&t.oid)) {
        if let Err(e) = storage.create_space(t.oid, &t.location) {
            eprintln!("LOG:  the tablespace \"{}\" cannot be used: {}", t.name, e.message);
        }
    }
    let mut list = Vec::new();
    for t in cat.tables.values().filter(|t| !t.partitioned()) {
        list.push((t.oid, t.tablespace));
        list.extend(t.indexes.iter().map(|i| (i.oid, space(&i.more))));
    }
    list.retain(|(tree, s)| storage.space_of(*tree) != *s);
    storage.settle(&list);
    storage.tidy_spaces();
    for s in there {
        if !own().any(|t| t.oid == s) {
            let _ = storage.drop_space(s);
        }
    }
}

/// pg_tablespace_location()
pub fn location(cat: &Catalog, oid: u32) -> PgResult<String> {
    if matches!(oid, 0 | DEFAULT | GLOBAL) {
        return Ok(String::new());
    }
    match cat.tablespaces.iter().find(|t| t.oid == oid) {
        Some(t) if t.location.is_empty() => Ok(format!("pg_tblspc/{oid}")),
        Some(t) => Ok(t.location.clone()),
        None => pg_err!("58P01", "could not stat file \"pg_tblspc/{oid}\": No such file or directory"),
    }
}

/// pg_tablespace_size()
pub fn size(cat: &Catalog, info: &SessionInfo, storage: Option<&Storage>, oid: u32) -> PgResult<Datum> {
    let Some(n) = name(cat, oid) else { return pg_err!(code::UNDEFINED_OBJECT, "tablespace with OID {oid} does not exist") };
    // (pg_read_all_stats)
    if oid != DEFAULT && !cat.sec.has_privs_of(info.me.role, 3375) && !cat.sec.allows(Kind::Tablespace, CLASS_TABLESPACE, oid, info.me.role, CREATE) {
        return Err(acl::denied(Kind::Tablespace, &n));
    }
    Ok(Datum::Int8(match oid {
        GLOBAL => 0,
        _ => storage.map_or(0, |s| s.space_size(if oid == DEFAULT { 0 } else { oid })),
    }))
}

/// spcoptions
pub fn options(t: &Tablespace) -> Vec<Cow<'_, str>> {
    t.options.iter().map(|o| Cow::Owned(format!("{}={}", o.name, o.value.as_deref().unwrap_or("true")))).collect()
}
