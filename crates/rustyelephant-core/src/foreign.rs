//! Foreign data: wrappers, servers, user mappings and foreign tables, a port
//! of commands/foreigncmds.c and foreign/foreign.c.
//!
//! A handler of a wrapper is a function in C, which this server cannot
//! load: there are the definitions, and to read or write a foreign table is
//! the error that a wrapper without a handler gives.
//!
//! Portions Copyright (c) 1996-2026, PostgreSQL Global Development Group
//! Portions Copyright (c) 1994, Regents of the University of California

use crate::acl::{self, CLASS_SERVER, CLASS_WRAPPER, Kind, PUBLIC, USAGE, not_owner};
use crate::analyze::{SessionInfo, errpos};
use crate::ast::{AlterAction, AlterTableStmt, CreateTableStmt, ForeignCmd, ForeignStmt, GenericOption, Loc, OptionAction, RoleRef, RoleSpec, Statement};
use crate::catalog::{Catalog, Row, Table};
use crate::engine::{Database, ExecResult};
use crate::error::{PgError, PgResult, code};
use crate::names;
use crate::operatorcmds::{lookup_function, no_function};
use crate::pg_err;
use crate::pgcat::{self, quote_identifier};
use crate::pgtype::{pack, unpack};
use crate::schema::Object;
use crate::storage::{CATALOG_TREE, Storage, Txn, WriteMode};
use crate::types::{ArrayVal, DataType, Datum};
use std::sync::Arc;

/// name and value
pub type Options = Vec<(String, String)>;

const CLASS_MAPPING: u32 = 1418;
const CLASS_TABLE: u32 = 3118;
const CLASS_ATTRIBUTE: u32 = 1249;
const NOT_READY: &str = "55000";

#[derive(Debug, Clone, PartialEq)]
pub struct Wrapper {
    pub oid: u32,
    pub name: String,
    pub handler: u32,
    pub validator: u32,
    pub connection: u32,
    pub options: Options,
    pub comment: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Server {
    pub oid: u32,
    pub name: String,
    pub wrapper: u32,
    pub ty: Option<String>,
    pub version: Option<String>,
    pub options: Options,
    pub comment: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Mapping {
    pub oid: u32,
    /// 0: PUBLIC
    pub user: u32,
    pub server: u32,
    pub options: Options,
}

/// What a foreign table has beyond a table
#[derive(Debug, Clone, PartialEq, Default)]
pub struct ForeignTable {
    pub server: u32,
    pub options: Options,
    /// attfdwoptions, by the columns' names
    pub columns: Vec<(String, Options)>,
}

/// All of them, by age
#[derive(Debug, Clone, Default)]
pub struct Foreign {
    pub wrappers: Vec<Wrapper>,
    pub servers: Vec<Server>,
    pub mappings: Vec<Mapping>,
}

impl Foreign {
    pub fn sort(&mut self) {
        self.wrappers.sort_by_key(|x| x.oid);
        self.servers.sort_by_key(|x| x.oid);
        self.mappings.sort_by_key(|x| x.oid);
    }
    pub fn wrapper(&self, oid: u32) -> Option<&Wrapper> {
        self.wrappers.iter().find(|w| w.oid == oid)
    }
    pub fn server(&self, oid: u32) -> Option<&Server> {
        self.servers.iter().find(|w| w.oid == oid)
    }
    pub fn wrapper_named(&self, name: &str) -> PgResult<&Wrapper> {
        self.wrappers.iter().find(|w| w.name == name).ok_or_else(|| PgError::new(code::UNDEFINED_OBJECT, format!("foreign-data wrapper \"{name}\" does not exist")))
    }
    pub fn server_named(&self, name: &str) -> PgResult<&Server> {
        self.servers.iter().find(|w| w.name == name).ok_or_else(|| no_server(name))
    }
}

fn no_server(name: &str) -> PgError {
    PgError::new(code::UNDEFINED_OBJECT, format!("server \"{name}\" does not exist"))
}

// ----------------------------------------------------------------------
// How they are kept
// ----------------------------------------------------------------------

fn pack_options(o: &Options) -> String {
    pack(&o.iter().flat_map(|(n, v)| [n.clone(), v.clone()]).collect::<Vec<_>>())
}

fn unpack_options(s: &str) -> Option<Options> {
    Some(unpack(s)?.chunks(2).filter_map(|c| Some((c.first()?.clone(), c.get(1)?.clone()))).collect())
}

fn pack_maybe(s: &Option<String>) -> String {
    s.as_ref().map_or(String::new(), |s| format!("={s}"))
}

/// text[] of name=value; None: NULL
pub fn shown(o: &[(String, String)]) -> Datum {
    if o.is_empty() { Datum::Null } else { array(o) }
}

fn array(o: &[(String, String)]) -> Datum {
    ArrayVal::new(o.iter().map(|(n, v)| Datum::Text(format!("{n}={v}"))).collect(), &DataType::Text)
}

/// A row of a catalog here: its kind, its name, and the rest
trait Kept {
    const KIND: &'static str;
    fn name(&self) -> String;
    fn oid(&self) -> u32;
    fn fields(&self) -> Vec<String>;
    fn comment(&self) -> Option<&String> {
        None
    }

    fn remove(&self, storage: &Storage, txn: &Txn) -> PgResult<()> {
        storage.mark_ddl(txn, self.oid())?;
        storage.write(txn, CATALOG_TREE, vec![Datum::Text(format!("\u{1}{} {}", Self::KIND, self.name()))], WriteMode::Delete, None)?;
        Ok(())
    }
    fn store(&self, storage: &Storage, txn: &Txn) -> PgResult<()> {
        let key = vec![Datum::Text(format!("\u{1}{} {}", Self::KIND, self.name()))];
        let mut row = key.clone();
        row.extend([Datum::Int8(self.oid() as i64), Datum::Text(pack(&self.fields())), Datum::Text(Self::KIND.into())]);
        row.extend(self.comment().cloned().map(Datum::Text));
        storage.write(txn, CATALOG_TREE, key, WriteMode::Insert, Some(row))?;
        Ok(())
    }
    fn replace(&self, storage: &Storage, txn: &Txn, new: &Self) -> PgResult<()> {
        self.remove(storage, txn)?;
        new.store(storage, txn)
    }
}

impl Kept for Wrapper {
    const KIND: &'static str = "fdw";
    fn name(&self) -> String {
        self.name.clone()
    }
    fn oid(&self) -> u32 {
        self.oid
    }
    fn fields(&self) -> Vec<String> {
        vec![self.name.clone(), self.handler.to_string(), self.validator.to_string(), self.connection.to_string(), pack_options(&self.options)]
    }
    fn comment(&self) -> Option<&String> {
        self.comment.as_ref()
    }
}

impl Kept for Server {
    const KIND: &'static str = "server";
    fn name(&self) -> String {
        self.name.clone()
    }
    fn oid(&self) -> u32 {
        self.oid
    }
    fn fields(&self) -> Vec<String> {
        vec![self.name.clone(), self.wrapper.to_string(), pack_maybe(&self.ty), pack_maybe(&self.version), pack_options(&self.options)]
    }
    fn comment(&self) -> Option<&String> {
        self.comment.as_ref()
    }
}

impl Kept for Mapping {
    const KIND: &'static str = "usermap";
    fn name(&self) -> String {
        format!("{} {}", self.server, self.user)
    }
    fn oid(&self) -> u32 {
        self.oid
    }
    fn fields(&self) -> Vec<String> {
        vec![self.user.to_string(), self.server.to_string(), pack_options(&self.options)]
    }
}

/// Is the row of a catalog one of these? Then it is read
pub fn load(all: &mut Foreign, kind: &str, row: &Row) -> bool {
    if !["fdw", "server", "usermap"].contains(&kind) {
        return false;
    }
    let read = |all: &mut Foreign| {
        let (Datum::Int8(oid), Datum::Text(text)) = (row.get(1)?, row.get(2)?) else { return None };
        let (oid, f) = (*oid as u32, unpack(text)?);
        let comment = match row.get(4) {
            Some(Datum::Text(c)) => Some(c.clone()),
            _ => None,
        };
        let maybe = |s: &String| s.strip_prefix('=').map(String::from);
        match (kind, f.as_slice()) {
            ("fdw", [name, h, v, c, o]) => all.wrappers.push(Wrapper { oid, name: name.clone(), handler: h.parse().ok()?, validator: v.parse().ok()?, connection: c.parse().ok()?, options: unpack_options(o)?, comment }),
            ("server", [name, w, t, v, o]) => all.servers.push(Server { oid, name: name.clone(), wrapper: w.parse().ok()?, ty: maybe(t), version: maybe(v), options: unpack_options(o)?, comment }),
            ("usermap", [u, s, o]) => all.mappings.push(Mapping { oid, user: u.parse().ok()?, server: s.parse().ok()?, options: unpack_options(o)? }),
            _ => return None,
        }
        Some(())
    };
    if read(all).is_none() {
        eprintln!("catalog: the definition of a {kind} cannot be read; stored as: {row:?}");
    }
    true
}

impl ForeignTable {
    /// for the stored definition of the table
    pub fn stored(&self) -> String {
        let columns: Vec<String> = self.columns.iter().flat_map(|(n, o)| [n.clone(), pack_options(o)]).collect();
        pack(&[self.server.to_string(), pack_options(&self.options), pack(&columns)])
    }
    pub fn read(s: &str) -> Option<ForeignTable> {
        let f = unpack(s)?;
        let [server, options, columns] = f.as_slice() else { return None };
        let columns = unpack(columns)?.chunks(2).map(|c| Some((c.first()?.clone(), unpack_options(c.get(1)?)?))).collect::<Option<_>>()?;
        Some(ForeignTable { server: server.parse().ok()?, options: unpack_options(options)?, columns })
    }
    pub fn column(&self, name: &str) -> &[(String, String)] {
        self.columns.iter().find(|c| c.0 == name).map_or(&[], |c| c.1.as_slice())
    }
    fn set_column(&mut self, name: &str, o: Options) {
        self.columns.retain(|c| c.0 != name);
        if !o.is_empty() {
            self.columns.push((name.to_string(), o));
        }
    }
}

/// The options of columns follow them
pub fn column_renamed(t: &mut Table, from: &str, to: &str) {
    if let Some(f) = &mut t.foreign {
        Arc::make_mut(f).columns.iter_mut().filter(|c| c.0 == from).for_each(|c| c.0 = to.to_string());
    }
}

pub fn column_dropped(t: &mut Table, name: &str) {
    if let Some(f) = &mut t.foreign {
        Arc::make_mut(f).columns.retain(|c| c.0 != name);
    }
}

// ----------------------------------------------------------------------
// Options
// ----------------------------------------------------------------------

/// What transformGenericOptions() needs to call a validator
#[derive(Clone, Copy)]
pub struct By<'a> {
    pub storage: &'a Storage,
    pub txn: &'a Txn,
    pub cat: &'a Catalog,
    pub info: &'a SessionInfo,
}

/// transformGenericOptions()
fn change(by: By, class: u32, old: &[(String, String)], new: &[GenericOption], validator: u32) -> PgResult<Options> {
    let mut out: Options = old.to_vec();
    for o in new {
        let at = out.iter().position(|x| x.0 == o.name);
        match (o.action, at) {
            (OptionAction::Drop | OptionAction::Set, None) => return pg_err!(code::UNDEFINED_OBJECT, "option \"{}\" not found", o.name),
            (OptionAction::Drop, Some(i)) => {
                out.remove(i);
            }
            (OptionAction::Set, Some(i)) => out[i].1 = o.value.clone(),
            (_, Some(_)) => return pg_err!(code::DUPLICATE_OBJECT, "option \"{}\" provided more than once", o.name),
            (_, None) => out.push((o.name.clone(), o.value.clone())),
        }
    }
    // optionListToArray()
    if let Some((n, _)) = out.iter().find(|x| x.0.contains('=')) {
        return pg_err!(code::INVALID_PARAMETER_VALUE, "invalid option name \"{n}\": must not contain \"=\"");
    }
    validate(by, validator, class, &out)?;
    Ok(out)
}

fn validate(by: By, validator: u32, class: u32, o: &Options) -> PgResult<()> {
    match validator {
        0 => Ok(()),
        2316 => libpq_validator(o, class),
        f => {
            let Some(f) = by.cat.functions.get(&f) else { return Ok(()) };
            let name = format!("{}.{}", quote_identifier(names::schema_of(&f.name)), quote_identifier(names::bare(&f.name)));
            let list = array(o).to_text().unwrap_or_default().replace('\'', "''").replace('\\', "\\\\");
            let sql = format!("SELECT {name}(E'{list}'::pg_catalog.text[], {class}::pg_catalog.oid)");
            for s in crate::parser::parse(&sql)? {
                let s = crate::resolve::ready(by.cat, by.info, &s)?;
                crate::engine::run_checked(by.storage, by.txn, by.cat, by.info, &s, &mut Default::default())?;
            }
            Ok(())
        }
    }
}

/// postgresql_fdw_validator()
fn libpq_validator(o: &Options, class: u32) -> PgResult<()> {
    const SERVER: [&str; 13] = ["authtype", "service", "connect_timeout", "dbname", "host", "hostaddr", "port", "tty", "options", "requiressl", "sslmode", "gsslib", "gssdelegation"];
    let known: &[&str] = match class {
        CLASS_SERVER => &SERVER,
        CLASS_MAPPING => &["user", "password"],
        _ => &[],
    };
    for (n, _) in o.iter().filter(|x| !known.contains(&x.0.as_str())) {
        let e = PgError::new(code::SYNTAX_ERROR, format!("invalid option \"{n}\""));
        // initClosestMatch(4): no further than half of the word
        let close = known.iter().map(|k| (crate::analyze::levenshtein(n, k), k)).filter(|(d, _)| *d <= 4 && *d <= n.len() / 2).min_by_key(|x| x.0);
        return Err(match close {
            _ if known.is_empty() => e.with_hint("There are no valid options in this context."),
            Some((_, k)) => e.with_hint(format!("Perhaps you meant the option \"{k}\".")),
            None => e,
        });
    }
    Ok(())
}

/// The function postgresql_fdw_validator(), called as such
pub fn call_validator(args: &[Datum]) -> PgResult<Datum> {
    let o: Options = match &args[0] {
        Datum::Array(a) => a.items.iter().filter_map(Datum::to_text).map(|s| s.split_once('=').map_or((s.clone(), "true".into()), |(a, b)| (a.into(), b.into()))).collect(),
        _ => vec![],
    };
    libpq_validator(&o, args[1].as_oid().unwrap_or(0)).map(|()| Datum::Bool(true))
}

// ----------------------------------------------------------------------
// Wrappers, servers and user mappings
// ----------------------------------------------------------------------

/// parse_func_options(): handler, validator, connection
fn functions(list: &[(String, Option<String>, Loc)]) -> PgResult<[Option<u32>; 3]> {
    let mut out = [None; 3];
    for (what, name, loc) in list {
        let k = ["handler", "validator", "connection"].iter().position(|w| w == what).unwrap_or(0);
        if out[k].is_some() {
            return Err(errpos(PgError::new(code::SYNTAX_ERROR, "conflicting or redundant options"), loc.get()));
        }
        let Some(name) = name else {
            out[k] = Some(0);
            continue;
        };
        let args: &[u32] = [&[][..], &[1009, 26], &[26, 26, 2281]][k];
        let f = lookup_function(name, args)?.ok_or_else(|| no_function(name, args))?;
        let ret = pgcat::proc_row(f).map_or(0, |p| p.ret);
        let wanted = [(3115, "fdw_handler"), (0, ""), (25, "text")][k];
        if wanted.0 != 0 && ret != wanted.0 {
            return pg_err!(code::WRONG_OBJECT_TYPE, "function {} must return type {}", names::dotted(name), wanted.1);
        }
        out[k] = Some(f);
    }
    Ok(out)
}

/// MappingUserName()
fn user_name(cat: &Catalog, user: u32) -> String {
    if user == PUBLIC { "public".into() } else { cat.sec.role_name(user) }
}

fn mapped_user(cat: &Catalog, info: &SessionInfo, r: &RoleSpec) -> PgResult<u32> {
    if r.role == RoleRef::Public { Ok(PUBLIC) } else { crate::roles::role_oid(cat, info, r) }
}

/// user_mapping_ddl_aclcheck()
fn may_map(cat: &Catalog, info: &SessionInfo, user: u32, s: &Server) -> PgResult<()> {
    let me = info.me.role;
    if cat.sec.owns(me, CLASS_SERVER, s.oid) {
        return Ok(());
    }
    if user != me {
        return Err(not_owner(Kind::ForeignServer, &s.name));
    }
    if cat.sec.allows(Kind::ForeignServer, CLASS_SERVER, s.oid, me, USAGE) { Ok(()) } else { Err(acl::denied(Kind::ForeignServer, &s.name)) }
}

fn may_use_wrapper(cat: &Catalog, w: &Wrapper, role: u32) -> PgResult<()> {
    if cat.sec.allows(Kind::ForeignDataWrapper, CLASS_WRAPPER, w.oid, role, USAGE) { Ok(()) } else { Err(acl::denied(Kind::ForeignDataWrapper, &w.name)) }
}

fn may_use_server(cat: &Catalog, s: &Server, role: u32) -> PgResult<()> {
    if cat.sec.allows(Kind::ForeignServer, CLASS_SERVER, s.oid, role, USAGE) { Ok(()) } else { Err(acl::denied(Kind::ForeignServer, &s.name)) }
}

fn validator_of(cat: &Catalog, s: &Server) -> u32 {
    cat.foreign.wrapper(s.wrapper).map_or(0, |w| w.validator)
}

pub fn run(db: &Database, txn: &Txn, cat: &Catalog, info: &SessionInfo, s: &ForeignStmt, ri: &mut crate::ri::RiState) -> PgResult<ExecResult> {
    names::enter(cat, info);
    let storage = &db.storage;
    let by = By { storage, txn, cat, info };
    let (all, sec, me) = (&cat.foreign, &cat.sec, info.me.role);
    let superuser = sec.is_superuser(me);
    let mut r = ExecResult::command(tag(s));
    let refused = |what: &str, name: &str, hint: String| Err(PgError::new(code::INSUFFICIENT_PRIVILEGE, format!("permission denied to {what} foreign-data wrapper \"{name}\"")).with_hint(hint));
    match &s.cmd {
        ForeignCmd::CreateWrapper { name, functions: f, options } => {
            // CreateForeignDataWrapper()
            if !superuser {
                return refused("create", name, "Must be superuser to create a foreign-data wrapper.".into());
            }
            if all.wrapper_named(name).is_ok() {
                return pg_err!(code::DUPLICATE_OBJECT, "foreign-data wrapper \"{name}\" already exists");
            }
            let [handler, validator, connection] = functions(f)?.map(|f| f.unwrap_or(0));
            let options = change(by, CLASS_WRAPPER, &[], options, validator)?;
            let w = Wrapper { oid: storage.alloc_oid(), name: name.clone(), handler, validator, connection, options, comment: None };
            w.store(storage, txn)?;
            crate::roles::own(storage, txn, cat, CLASS_WRAPPER, w.oid, me)?;
        }
        ForeignCmd::AlterWrapper { name, functions: f, options } => {
            // AlterForeignDataWrapper()
            if !superuser {
                return refused("alter", name, "Must be superuser to alter a foreign-data wrapper.".into());
            }
            let old = all.wrapper_named(name)?;
            let mut new = old.clone();
            let mut warn = |m: &str| r.notices.push(("WARNING", m.into()));
            let [handler, validator, connection] = functions(f)?;
            if let Some(h) = handler {
                new.handler = h;
                warn("changing the foreign-data wrapper handler can change behavior of existing foreign tables");
            }
            if let Some(v) = validator {
                new.validator = v;
                if v != 0 {
                    warn("changing the foreign-data wrapper validator can cause the options for dependent objects to become invalid");
                }
            }
            if let Some(c) = connection {
                new.connection = c;
                if old.connection != 0 {
                    warn(if c != 0 {
                        "changing the foreign-data wrapper connection function can cause the options for dependent objects to become invalid"
                    } else {
                        "removing the foreign-data wrapper connection function will cause dependent subscriptions to fail"
                    });
                }
            }
            if !options.is_empty() {
                new.options = change(by, CLASS_WRAPPER, &old.options, options, new.validator)?;
            }
            old.replace(storage, txn, &new)?;
        }
        ForeignCmd::CreateServer { name, if_not_exists, ty, version, wrapper, options } => {
            // CreateForeignServer()
            if all.server_named(name).is_ok() {
                if *if_not_exists {
                    r.notices.push(("NOTICE", format!("server \"{name}\" already exists, skipping")));
                    return Ok(r);
                }
                return pg_err!(code::DUPLICATE_OBJECT, "server \"{name}\" already exists");
            }
            let w = all.wrapper_named(wrapper)?;
            may_use_wrapper(cat, w, me)?;
            storage.mark_ddl_use(txn, w.oid)?;
            let options = change(by, CLASS_SERVER, &[], options, w.validator)?;
            let s = Server { oid: storage.alloc_oid(), name: name.clone(), wrapper: w.oid, ty: ty.clone(), version: version.clone(), options, comment: None };
            s.store(storage, txn)?;
            crate::roles::own(storage, txn, cat, CLASS_SERVER, s.oid, me)?;
        }
        ForeignCmd::AlterServer { name, version, options } => {
            // AlterForeignServer()
            let old = all.server_named(name)?;
            if !sec.owns(me, CLASS_SERVER, old.oid) {
                return Err(not_owner(Kind::ForeignServer, name));
            }
            let mut new = old.clone();
            if let Some(v) = version {
                new.version = v.clone();
            }
            if !options.is_empty() {
                new.options = change(by, CLASS_SERVER, &old.options, options, validator_of(cat, old))?;
            }
            old.replace(storage, txn, &new)?;
        }
        ForeignCmd::CreateMapping { user, server, if_not_exists, options } => {
            // CreateUserMapping()
            let user = mapped_user(cat, info, user)?;
            let s = all.server_named(server)?;
            may_map(cat, info, user, s)?;
            if all.mappings.iter().any(|m| m.user == user && m.server == s.oid) {
                let m = format!("user mapping for \"{}\" already exists for server \"{server}\"", user_name(cat, user));
                if *if_not_exists {
                    r.notices.push(("NOTICE", format!("{m}, skipping")));
                    return Ok(r);
                }
                return Err(PgError::new(code::DUPLICATE_OBJECT, m));
            }
            storage.mark_ddl_use(txn, s.oid)?;
            let options = change(by, CLASS_MAPPING, &[], options, validator_of(cat, s))?;
            Mapping { oid: storage.alloc_oid(), user, server: s.oid, options }.store(storage, txn)?;
        }
        ForeignCmd::AlterMapping { user, server, options } => {
            // AlterUserMapping()
            let user = mapped_user(cat, info, user)?;
            let s = all.server_named(server)?;
            let Some(old) = all.mappings.iter().find(|m| m.user == user && m.server == s.oid) else {
                return pg_err!(code::UNDEFINED_OBJECT, "user mapping for \"{}\" does not exist for server \"{server}\"", user_name(cat, user));
            };
            may_map(cat, info, user, s)?;
            let options = change(by, CLASS_MAPPING, &old.options, options, validator_of(cat, s))?;
            old.replace(storage, txn, &Mapping { options, ..old.clone() })?;
        }
        ForeignCmd::DropMapping { user, server, if_exists } => {
            // RemoveUserMapping()
            let user = match mapped_user(cat, info, user) {
                Ok(u) => u,
                Err(e) if *if_exists && matches!(&user.role, RoleRef::Name(_)) => {
                    r.notices.push(("NOTICE", format!("{}, skipping", e.message)));
                    return Ok(r);
                }
                Err(e) => return Err(e),
            };
            let Ok(s) = all.server_named(server) else {
                if *if_exists {
                    r.notices.push(("NOTICE", format!("server \"{server}\" does not exist, skipping")));
                    return Ok(r);
                }
                return Err(no_server(server));
            };
            let Some(m) = all.mappings.iter().find(|m| m.user == user && m.server == s.oid) else {
                let m = format!("user mapping for \"{}\" does not exist for server \"{server}\"", user_name(cat, user));
                if *if_exists {
                    r.notices.push(("NOTICE", format!("{m}, skipping")));
                    return Ok(r);
                }
                return Err(PgError::new(code::UNDEFINED_OBJECT, m));
            };
            may_map(cat, info, user, s)?;
            m.remove(storage, txn)?;
        }
        ForeignCmd::Drop { wrapper, names, if_exists, cascade } => {
            let mut roots = Vec::new();
            for n in names {
                let found = if *wrapper { all.wrapper_named(n).map(|w| w.oid) } else { all.server_named(n).map(|s| s.oid) };
                let oid = match found {
                    Ok(o) => o,
                    Err(e) if *if_exists => {
                        r.notices.push(("NOTICE", format!("{}, skipping", e.message)));
                        continue;
                    }
                    Err(e) => return Err(e),
                };
                let (class, kind) = if *wrapper { (CLASS_WRAPPER, Kind::ForeignDataWrapper) } else { (CLASS_SERVER, Kind::ForeignServer) };
                if !sec.owns(me, class, oid) {
                    return Err(not_owner(kind, n));
                }
                roots.push(if *wrapper { Object::Wrapper(oid) } else { Object::Server(oid) });
            }
            roots.dedup();
            if !roots.is_empty() {
                crate::schema::drop_objects(db, txn, cat, info, &roots, *cascade, ri, &mut r.notices)?;
            }
        }
        ForeignCmd::Rename { wrapper: true, name, to } => {
            let old = all.wrapper_named(name)?;
            if !sec.owns(me, CLASS_WRAPPER, old.oid) {
                return Err(not_owner(Kind::ForeignDataWrapper, name));
            }
            if all.wrapper_named(to).is_ok() {
                return pg_err!(code::DUPLICATE_OBJECT, "foreign-data wrapper \"{to}\" already exists");
            }
            old.replace(storage, txn, &Wrapper { name: to.clone(), ..old.clone() })?;
        }
        ForeignCmd::Rename { name, to, .. } => {
            let old = all.server_named(name)?;
            if !sec.owns(me, CLASS_SERVER, old.oid) {
                return Err(not_owner(Kind::ForeignServer, name));
            }
            if all.server_named(to).is_ok() {
                return pg_err!(code::DUPLICATE_OBJECT, "server \"{to}\" already exists");
            }
            old.replace(storage, txn, &Server { name: to.clone(), ..old.clone() })?;
        }
        ForeignCmd::Owner { wrapper: true, name, to } => {
            // AlterForeignDataWrapperOwner_internal()
            let to = crate::roles::role_oid(cat, info, to)?;
            let w = all.wrapper_named(name)?;
            let what = "change owner of";
            if !superuser {
                return refused(what, name, "Must be superuser to change owner of a foreign-data wrapper.".into());
            }
            if !sec.is_superuser(to) {
                return refused(what, name, "The owner of a foreign-data wrapper must be a superuser.".into());
            }
            crate::roles::give(db, txn, cat, info, CLASS_WRAPPER, w.oid, to)?;
        }
        ForeignCmd::Owner { name, to, .. } => {
            // AlterForeignServerOwner_internal()
            let to = crate::roles::role_oid(cat, info, to)?;
            let s = all.server_named(name)?;
            if sec.owner(CLASS_SERVER, s.oid) != to {
                if !superuser {
                    if !sec.owns(me, CLASS_SERVER, s.oid) {
                        return Err(not_owner(Kind::ForeignServer, name));
                    }
                    sec.check_can_set_role(me, to)?;
                    if let Some(w) = all.wrapper(s.wrapper) {
                        may_use_wrapper(cat, w, to)?;
                    }
                }
                crate::roles::give(db, txn, cat, info, CLASS_SERVER, s.oid, to)?;
            }
        }
        ForeignCmd::Comment { wrapper, name, text } => {
            let text = text.clone().filter(|t| !t.is_empty());
            if *wrapper {
                let old = all.wrapper_named(name)?;
                if !sec.owns(me, CLASS_WRAPPER, old.oid) {
                    return Err(not_owner(Kind::ForeignDataWrapper, name));
                }
                old.replace(storage, txn, &Wrapper { comment: text, ..old.clone() })?;
            } else {
                let old = all.server_named(name)?;
                if !sec.owns(me, CLASS_SERVER, old.oid) {
                    return Err(not_owner(Kind::ForeignServer, name));
                }
                old.replace(storage, txn, &Server { comment: text, ..old.clone() })?;
            }
        }
        ForeignCmd::Import { server, schema } => {
            // ImportForeignSchema()
            let s = all.server_named(server)?;
            may_use_server(cat, s, me)?;
            if !cat.schemas.contains_key(schema) {
                return Err(names::no_schema(schema));
            }
            return Err(no_handler(cat, s.oid));
        }
    }
    Ok(r)
}

pub fn tag(s: &ForeignStmt) -> &'static str {
    match &s.cmd {
        ForeignCmd::CreateWrapper { .. } => "CREATE FOREIGN DATA WRAPPER",
        ForeignCmd::AlterWrapper { .. } | ForeignCmd::Rename { wrapper: true, .. } | ForeignCmd::Owner { wrapper: true, .. } => "ALTER FOREIGN DATA WRAPPER",
        ForeignCmd::Drop { wrapper: true, .. } => "DROP FOREIGN DATA WRAPPER",
        ForeignCmd::CreateServer { .. } => "CREATE SERVER",
        ForeignCmd::AlterServer { .. } | ForeignCmd::Rename { .. } | ForeignCmd::Owner { .. } => "ALTER SERVER",
        ForeignCmd::Drop { .. } => "DROP SERVER",
        ForeignCmd::CreateMapping { .. } => "CREATE USER MAPPING",
        ForeignCmd::AlterMapping { .. } => "ALTER USER MAPPING",
        ForeignCmd::DropMapping { .. } => "DROP USER MAPPING",
        ForeignCmd::Comment { .. } => "COMMENT",
        ForeignCmd::Import { .. } => "IMPORT FOREIGN SCHEMA",
    }
}

/// One goes, by CASCADE or with its owner
pub fn delete(storage: &Storage, txn: &Txn, cat: &Catalog, o: &Object) -> PgResult<()> {
    let all = &cat.foreign;
    match o {
        Object::Wrapper(o) => {
            if let Some(w) = all.wrapper(*o) {
                w.remove(storage, txn)?;
                crate::roles::remove_rights(storage, txn, CLASS_WRAPPER, *o)?;
            }
        }
        Object::Server(o) => {
            if let Some(s) = all.server(*o) {
                s.remove(storage, txn)?;
                crate::roles::remove_rights(storage, txn, CLASS_SERVER, *o)?;
            }
        }
        Object::Mapping(o) => {
            if let Some(m) = all.mappings.iter().find(|m| m.oid == *o) {
                m.remove(storage, txn)?;
            }
        }
        _ => {}
    }
    Ok(())
}

/// What depends on one of these, or on a function
pub fn dependents(cat: &Catalog, o: &Object) -> Vec<(u32, Object)> {
    let all = &cat.foreign;
    match o {
        Object::Function(f) => all.wrappers.iter().filter(|w| [w.handler, w.validator, w.connection].contains(f)).map(|w| (w.oid, Object::Wrapper(w.oid))).collect(),
        Object::Wrapper(w) => all.servers.iter().filter(|s| s.wrapper == *w).map(|s| (s.oid, Object::Server(s.oid))).collect(),
        Object::Server(s) => {
            let tables = cat.tables.values().filter(|t| t.foreign.as_ref().is_some_and(|f| f.server == *s)).map(|t| (t.oid, Object::Table(t.name.clone())));
            all.mappings.iter().filter(|m| m.server == *s).map(|m| (m.oid, Object::Mapping(m.oid))).chain(tables).collect()
        }
        _ => vec![],
    }
}

/// getObjectDescription()
pub fn describe(cat: &Catalog, class: u32, oid: u32) -> Option<String> {
    let all = &cat.foreign;
    match class {
        CLASS_WRAPPER => all.wrapper(oid).map(|w| format!("foreign-data wrapper {}", &w.name)),
        CLASS_SERVER => all.server(oid).map(|w| format!("server {}", w.name)),
        CLASS_MAPPING => all.mappings.iter().find(|m| m.oid == oid).map(|m| format!("user mapping for {} on server {}", user_name(cat, m.user), all.server(m.server).map_or("", |s| &s.name))),
        _ => None,
    }
}

// ----------------------------------------------------------------------
// Foreign tables
// ----------------------------------------------------------------------

/// GetFdwRoutineByServerId()
pub fn no_handler(cat: &Catalog, server: u32) -> PgError {
    let w = cat.foreign.server(server).and_then(|s| cat.foreign.wrapper(s.wrapper));
    match w {
        Some(w) if w.handler != 0 => PgError::new(code::FEATURE_NOT_SUPPORTED, format!("the handler of foreign-data wrapper \"{}\" cannot be called: this server does not load libraries in C", w.name)),
        w => PgError::new(NOT_READY, format!("foreign-data wrapper \"{}\" has no handler", w.map_or("", |w| &w.name))),
    }
}

/// GetFdwRoutineForRelation(): reading or writing a table that is not here
pub fn check_reachable(cat: &Catalog, t: &Table) -> PgResult<()> {
    match &t.foreign {
        None => Ok(()),
        Some(f) => Err(no_handler(cat, f.server)),
    }
}

/// transformColumnDefinition() and transformTableConstraint(): what a
/// foreign table cannot have
fn check_constraint(c: &crate::ast::TableConstraint) -> PgResult<()> {
    let what = if c.primary {
        "primary key"
    } else if c.fk.is_some() {
        "foreign key"
    } else if c.exclude.is_some() {
        "exclusion"
    } else if c.check.is_none() && !c.not_null {
        "unique"
    } else {
        return Ok(());
    };
    Err(errpos(PgError::new(code::FEATURE_NOT_SUPPORTED, format!("{what} constraints are not supported on foreign tables")), c.loc.get()))
}

pub fn check_definition(c: &CreateTableStmt) -> PgResult<()> {
    for col in &c.columns {
        let key = if col.primary_key { Some("primary key") } else if col.unique { Some("unique") } else { None };
        if let Some(what) = key {
            return pg_err!(code::FEATURE_NOT_SUPPORTED, "{what} constraints are not supported on foreign tables");
        }
        col.constraints.iter().try_for_each(check_constraint)?;
    }
    c.constraints.iter().try_for_each(check_constraint)
}

/// CreateForeignTable()
pub fn define(by: By, c: &CreateTableStmt) -> PgResult<Option<Arc<ForeignTable>>> {
    let Some(f) = &c.foreign else { return Ok(None) };
    let s = by.cat.foreign.server_named(&f.server)?;
    may_use_server(by.cat, s, by.info.me.role)?;
    by.storage.mark_ddl_use(by.txn, s.oid)?;
    let v = validator_of(by.cat, s);
    let mut out = ForeignTable { server: s.oid, options: change(by, CLASS_TABLE, &[], &f.options, v)?, columns: vec![] };
    for (n, o) in &f.columns {
        out.set_column(n, change(by, CLASS_ATTRIBUTE, &[], o, v)?);
    }
    Ok(Some(Arc::new(out)))
}

/// ATExecGenericOptions() (`column` is None) and
/// ATExecAlterColumnGenericOptions()
pub fn alter_options(by: By, t: &mut Table, column: Option<&str>, o: &[GenericOption]) -> PgResult<()> {
    let bare = names::bare(&t.name).to_string();
    let known = column.is_none_or(|c| t.column_index(c).is_some());
    let Some(f) = &mut t.foreign else { return pg_err!(code::UNDEFINED_OBJECT, "foreign table \"{bare}\" does not exist") };
    let f = Arc::make_mut(f);
    let v = by.cat.foreign.server(f.server).map_or(0, |s| validator_of(by.cat, s));
    let Some(c) = column else {
        f.options = change(by, CLASS_TABLE, &f.options, o, v)?;
        return Ok(());
    };
    if !known {
        if matches!(c, "ctid" | "xmin" | "xmax" | "cmin" | "cmax" | "tableoid") {
            return pg_err!(code::FEATURE_NOT_SUPPORTED, "cannot alter system column \"{c}\"");
        }
        return pg_err!(code::UNDEFINED_COLUMN, "column \"{c}\" of relation \"{bare}\" does not exist");
    }
    let new = change(by, CLASS_ATTRIBUTE, f.column(c), o, v)?;
    f.set_column(c, new);
    Ok(())
}

/// Is it a statement for tables here and the table is foreign, or the other
/// way round? (RemoveRelations(), RangeVarCallbackForAlterRelation(),
/// ATSimplePermissions())
pub fn check_kinds(cat: &Catalog, stmt: &Statement) -> PgResult<()> {
    let is = |n: &str| cat.tables.get(n).is_some_and(|t| t.foreign.is_some());
    let wrong = |m: String| PgError::new(code::WRONG_OBJECT_TYPE, m);
    match stmt {
        Statement::DropTable { names, foreign, .. } => {
            for n in names.iter().filter(|n| cat.relation_exists(n) && is(n) != *foreign && (*foreign || is(n))) {
                let hint = if *foreign { crate::engine::drop_hint(cat, n) } else { "Use DROP FOREIGN TABLE to remove a foreign table." };
                return Err(wrong(format!("\"{}\" is not a {}table", names::bare(n), if *foreign { "foreign " } else { "" })).with_hint(hint));
            }
        }
        Statement::AlterTable(a) => {
            let own = is(&a.table);
            if a.foreign && !own && cat.relation_exists(&a.table) {
                return Err(wrong(format!("\"{}\" is not a foreign table", names::bare(&a.table))));
            }
            if own {
                check_actions(a)?;
            } else if let Some(x) = a.actions.iter().find(|x| matches!(x, AlterAction::ForeignOptions { .. }))
                && cat.tables.contains_key(&a.table)
            {
                let what = if matches!(x, AlterAction::ForeignOptions { column: Some(_), .. }) { "ALTER COLUMN ... OPTIONS" } else { "OPTIONS" };
                let kind = if cat.tables[&a.table].partitioned() { "partitioned tables" } else { "tables" };
                return Err(wrong(format!("ALTER action {what} cannot be performed on relation \"{}\"", names::bare(&a.table))).with_detail(format!("This operation is not supported for {kind}.")));
            }
        }
        _ => {}
    }
    Ok(())
}

fn check_actions(a: &AlterTableStmt) -> PgResult<()> {
    use AlterAction as A;
    for x in &a.actions {
        if let A::AddColumn { col, .. } = x
            && (col.primary_key || col.unique)
        {
            return pg_err!(code::FEATURE_NOT_SUPPORTED, "{} constraints are not supported on foreign tables", if col.primary_key { "primary key" } else { "unique" });
        }
        if let A::AddConstraint(c) = x {
            check_constraint(c)?;
        }
        let what = match x {
            A::AlterConstraint { .. } => "ALTER CONSTRAINT",
            A::SetRelOptions { reset, .. } => if *reset { "RESET" } else { "SET" },
            A::SetTablespace(_) => "SET TABLESPACE",
            A::SetLogged(on) => if *on { "SET LOGGED" } else { "SET UNLOGGED" },
            A::ReplicaIdentity { .. } => "REPLICA IDENTITY",
            A::Cluster { index, .. } => if index.is_some() { "CLUSTER ON" } else { "SET WITHOUT CLUSTER" },
            A::SetCompression { .. } => "ALTER COLUMN ... SET COMPRESSION",
            A::EnableRule { state, .. } => match state {
                'D' => "DISABLE RULE",
                'R' => "ENABLE REPLICA RULE",
                'A' => "ENABLE ALWAYS RULE",
                _ => "ENABLE RULE",
            },
            A::RowSecurity { what, .. } => {
                return Err(not_for(&format!("{what} ROW SECURITY"), &a.table));
            }
            A::AttachPartition { .. } => "ATTACH PARTITION",
            A::DetachPartition { .. } => "DETACH PARTITION",
            _ => continue,
        };
        return Err(not_for(what, &a.table));
    }
    Ok(())
}

fn not_for(what: &str, table: &str) -> PgError {
    PgError::new(code::WRONG_OBJECT_TYPE, format!("ALTER action {what} cannot be performed on relation \"{}\"", names::bare(table))).with_detail("This operation is not supported for foreign tables.")
}

/// Does a partitioned table have a partition that is foreign?
pub fn has_foreign_partition(cat: &Catalog, t: &Table) -> bool {
    cat.children_of(t.oid).any(|c| c.foreign.is_some())
}
