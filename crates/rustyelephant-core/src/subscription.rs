//! Subscriptions: CREATE, ALTER and DROP SUBSCRIPTION, a port of
//! commands/subscriptioncmds.c.
//!
//! They are objects of the catalog only. This server has no logical
//! replication: what would connect to a publisher is an error, and an
//! enabled subscription receives nothing.
//!
//! Portions Copyright (c) 1996-2026, PostgreSQL Global Development Group
//! Portions Copyright (c) 1994, Regents of the University of California

use crate::acl::{self, CLASS_DATABASE, CLASS_SERVER, CLASS_SUBSCRIPTION, CREATE, Kind, USAGE, not_owner};
use crate::analyze::{SessionInfo, errpos};
use crate::ast::{DefArg, DefElem, Loc, SubSource, SubscriptionCmd, SubscriptionStmt};
use crate::catalog::{Catalog, Row};
use crate::engine::{Database, ExecResult};
use crate::error::{PgError, PgResult, code, notice_text};
use crate::operatorcmds::{def_bool, def_int, def_string};
use crate::pg_err;
use crate::pgtype::{pack, unpack};
use crate::storage::{CATALOG_TREE, Storage, Txn, WriteMode};
use crate::types::Datum;

const NOT_READY: &str = "55000";
const NO_CONNECTION: &str = "08006";
const NO_REPLICATION: &str = "logical replication is not implemented in this server";
/// ROLE_PG_CREATE_SUBSCRIPTION
const MAY_CREATE: u32 = 6304;

/// A row of pg_subscription
#[derive(Debug, Clone, PartialEq)]
pub struct Subscription {
    pub oid: u32,
    pub name: String,
    pub skip: u64,
    pub enabled: bool,
    pub binary: bool,
    /// 'f', 't' or 'p' (parallel)
    pub streaming: char,
    /// 'd' (disabled), 'p' (pending) or 'e' (enabled)
    pub two_phase: char,
    pub disable_on_error: bool,
    pub password_required: bool,
    pub run_as_owner: bool,
    pub failover: bool,
    pub retain_dead_tuples: bool,
    pub max_retention: i32,
    pub retention_active: bool,
    /// 0: there is a connection string
    pub server: u32,
    pub conninfo: Option<String>,
    pub slot: Option<String>,
    pub synchronous_commit: String,
    pub receiver_timeout: String,
    pub publications: Vec<String>,
    pub origin: String,
    pub comment: Option<String>,
}

pub fn by_name<'c>(cat: &'c Catalog, name: &str) -> Option<&'c Subscription> {
    cat.subscriptions.iter().find(|s| s.name == name)
}

// ----------------------------------------------------------------------
// How they are kept
// ----------------------------------------------------------------------

fn key(name: &str) -> Vec<Datum> {
    vec![Datum::Text(format!("\u{1}subscription {name}"))]
}

impl Subscription {
    fn store(&self, storage: &Storage, txn: &Txn) -> PgResult<()> {
        let flags: String = [self.enabled, self.binary, self.disable_on_error, self.password_required, self.run_as_owner, self.failover, self.retain_dead_tuples, self.retention_active].map(|b| if b { 't' } else { 'f' }).iter().chain([&self.streaming, &self.two_phase]).collect();
        let maybe = |s: &Option<String>| s.as_ref().map_or(String::new(), |s| format!("={s}"));
        let text = pack(&[
            self.name.clone(),
            flags,
            self.skip.to_string(),
            self.max_retention.to_string(),
            self.server.to_string(),
            maybe(&self.conninfo),
            maybe(&self.slot),
            self.synchronous_commit.clone(),
            self.receiver_timeout.clone(),
            pack(&self.publications),
            self.origin.clone(),
        ]);
        let mut row = key(&self.name);
        let at = row.clone();
        row.extend([Datum::Int8(self.oid as i64), Datum::Text(text), Datum::Text("subscription".into())]);
        row.extend(self.comment.clone().map(Datum::Text));
        storage.write(txn, CATALOG_TREE, at, WriteMode::Insert, Some(row))?;
        Ok(())
    }

    /// Read a stored one
    pub fn load(row: &Row) -> Option<Subscription> {
        let (Datum::Int8(oid), Datum::Text(text)) = (row.get(1)?, row.get(2)?) else { return None };
        let f = unpack(text)?;
        let [name, flags, skip, max, server, conninfo, slot, commit, timeout, publications, origin] = f.as_slice() else { return None };
        let flags: Vec<char> = flags.chars().collect();
        let on = |i: usize| flags.get(i).map(|c| *c == 't');
        let maybe = |s: &String| s.strip_prefix('=').map(String::from);
        Some(Subscription {
            oid: *oid as u32,
            name: name.clone(),
            skip: skip.parse().ok()?,
            enabled: on(0)?,
            binary: on(1)?,
            disable_on_error: on(2)?,
            password_required: on(3)?,
            run_as_owner: on(4)?,
            failover: on(5)?,
            retain_dead_tuples: on(6)?,
            retention_active: on(7)?,
            streaming: *flags.get(8)?,
            two_phase: *flags.get(9)?,
            max_retention: max.parse().ok()?,
            server: server.parse().ok()?,
            conninfo: maybe(conninfo),
            slot: maybe(slot),
            synchronous_commit: commit.clone(),
            receiver_timeout: timeout.clone(),
            publications: unpack(publications)?,
            origin: origin.clone(),
            comment: match row.get(4) {
                Some(Datum::Text(c)) => Some(c.clone()),
                _ => None,
            },
        })
    }

    fn remove(&self, storage: &Storage, txn: &Txn) -> PgResult<()> {
        storage.mark_ddl(txn, self.oid)?;
        storage.write(txn, CATALOG_TREE, key(&self.name), WriteMode::Delete, None)?;
        Ok(())
    }

    fn replace(&self, storage: &Storage, txn: &Txn, new: &Subscription) -> PgResult<()> {
        self.remove(storage, txn)?;
        new.store(storage, txn)
    }
}

// ----------------------------------------------------------------------
// Options
// ----------------------------------------------------------------------

/// SubOpts: what was given
#[derive(Default)]
struct Options {
    connect: Option<bool>,
    enabled: Option<bool>,
    create_slot: Option<bool>,
    /// Some(None): NONE
    slot: Option<Option<String>>,
    copy_data: Option<bool>,
    synchronous_commit: Option<String>,
    refresh: Option<bool>,
    binary: Option<bool>,
    streaming: Option<char>,
    two_phase: Option<bool>,
    disable_on_error: Option<bool>,
    password_required: Option<bool>,
    run_as_owner: Option<bool>,
    failover: Option<bool>,
    retain_dead_tuples: Option<bool>,
    max_retention: Option<i32>,
    origin: Option<String>,
    lsn: Option<u64>,
    receiver_timeout: Option<String>,
}

const CREATED: &[&str] = &["connect", "enabled", "create_slot", "slot_name", "copy_data", "synchronous_commit", "binary", "streaming", "two_phase", "disable_on_error", "password_required", "run_as_owner", "failover", "retain_dead_tuples", "max_retention_duration", "wal_receiver_timeout", "origin"];
const ALTERED: &[&str] = &["slot_name", "synchronous_commit", "binary", "streaming", "two_phase", "disable_on_error", "password_required", "run_as_owner", "failover", "retain_dead_tuples", "max_retention_duration", "wal_receiver_timeout", "origin"];

/// ReplicationSlotValidateName()
fn check_slot(name: &str) -> PgResult<()> {
    if name.is_empty() {
        return pg_err!("42602", "replication slot name \"{name}\" is too short");
    }
    if name.len() > 63 {
        return pg_err!("42622", "replication slot name \"{name}\" is too long");
    }
    if !name.bytes().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'_') {
        return Err(PgError::new("42602", format!("replication slot name \"{name}\" contains invalid character")).with_hint("Replication slot names may only contain lower case letters, numbers, and the underscore character."));
    }
    if name == "pg_conflict_detection" {
        return Err(PgError::new(code::RESERVED_NAME, format!("replication slot name \"{name}\" is reserved")).with_hint(format!("The name \"{name}\" is reserved for the conflict detection slot.")));
    }
    Ok(())
}

/// defGetStreamingMode()
fn streaming(d: &DefElem) -> PgResult<char> {
    let v = match &d.arg {
        None => return Ok('t'),
        Some(DefArg::Number(n)) if n == "0" => return Ok('f'),
        Some(DefArg::Number(n)) if n == "1" => return Ok('t'),
        Some(DefArg::Number(_)) => String::new(),
        _ => def_string(d)?.to_ascii_lowercase(),
    };
    match v.as_str() {
        "false" | "off" => Ok('f'),
        "true" | "on" => Ok('t'),
        "parallel" => Ok('p'),
        _ => pg_err!(code::SYNTAX_ERROR, "{} requires a Boolean value or \"parallel\"", d.name),
    }
}

/// parse_subscription_options()
fn parse(list: &[(DefElem, Loc)], known: &[&str]) -> PgResult<Options> {
    let mut o = Options::default();
    let mut seen: Vec<&str> = Vec::new();
    for (d, loc) in list {
        let n = d.name.as_str();
        if !known.contains(&n) {
            return pg_err!(code::SYNTAX_ERROR, "unrecognized subscription parameter: \"{n}\"");
        }
        if seen.contains(&n) {
            return Err(errpos(PgError::new(code::SYNTAX_ERROR, "conflicting or redundant options"), loc.get()));
        }
        seen.push(n);
        let setting = |name: &str, v: &str| crate::guc::find(name).map_or(Ok(()), |g| g.check(v).map(|_| ()));
        match n {
            "connect" => o.connect = Some(def_bool(d)?),
            "enabled" => o.enabled = Some(def_bool(d)?),
            "create_slot" => o.create_slot = Some(def_bool(d)?),
            "slot_name" => {
                let s = def_string(d)?;
                o.slot = Some(if s == "none" {
                    None
                } else {
                    check_slot(&s)?;
                    Some(s)
                });
            }
            "copy_data" => o.copy_data = Some(def_bool(d)?),
            "synchronous_commit" => {
                let s = def_string(d)?;
                setting(n, &s)?;
                o.synchronous_commit = Some(s);
            }
            "refresh" => o.refresh = Some(def_bool(d)?),
            "binary" => o.binary = Some(def_bool(d)?),
            "streaming" => o.streaming = Some(streaming(d)?),
            "two_phase" => o.two_phase = Some(def_bool(d)?),
            "disable_on_error" => o.disable_on_error = Some(def_bool(d)?),
            "password_required" => o.password_required = Some(def_bool(d)?),
            "run_as_owner" => o.run_as_owner = Some(def_bool(d)?),
            "failover" => o.failover = Some(def_bool(d)?),
            "retain_dead_tuples" => o.retain_dead_tuples = Some(def_bool(d)?),
            "max_retention_duration" => {
                let v = def_int(d)?;
                if v < 0 {
                    return pg_err!(code::INVALID_PARAMETER_VALUE, "option \"{n}\" cannot be negative");
                }
                o.max_retention = Some(v);
            }
            "origin" => {
                let s = def_string(d)?;
                if !["none", "any"].iter().any(|x| s.eq_ignore_ascii_case(x)) {
                    return pg_err!(code::INVALID_PARAMETER_VALUE, "unrecognized origin value: \"{s}\"");
                }
                o.origin = Some(s);
            }
            "lsn" => {
                let s = def_string(d)?;
                let v = if s == "none" { 0 } else { crate::adt::basic::lsn_in(&s)? };
                if v == 0 && s != "none" {
                    return pg_err!(code::INVALID_PARAMETER_VALUE, "invalid WAL location (LSN): {s}");
                }
                o.lsn = Some(v);
            }
            _ => {
                let s = def_string(d)?;
                if s.trim() != "-1" {
                    setting(n, &s)?;
                }
                o.receiver_timeout = Some(s);
            }
        }
    }
    // the defaults that CREATE has
    let creating = known.contains(&"connect");
    let clash = |a: &str, b: &str| Err(PgError::new(code::SYNTAX_ERROR, format!("{a} and {b} are mutually exclusive options")));
    if creating && o.connect == Some(false) {
        for (v, n) in [(o.enabled, "enabled = true"), (o.create_slot, "create_slot = true"), (o.copy_data, "copy_data = true")] {
            if v == Some(true) {
                return clash("connect = false", n);
            }
        }
        (o.enabled, o.create_slot, o.copy_data) = (Some(false), Some(false), Some(false));
    }
    if creating && o.slot == Some(None) {
        for (v, n) in [(o.enabled, "enabled"), (o.create_slot, "create_slot")] {
            match v {
                Some(true) => return clash("slot_name = NONE", &format!("{n} = true")),
                None => return pg_err!(code::SYNTAX_ERROR, "subscription with slot_name = NONE must also set {n} = false"),
                _ => {}
            }
        }
    }
    Ok(o)
}

// ----------------------------------------------------------------------
// The connection to the publisher
// ----------------------------------------------------------------------

/// conninfo_parse(); the error is that of libpq
fn read_conninfo(s: &str) -> Result<Vec<(String, String)>, String> {
    const KNOWN: &str = " service user password passfile channel_binding connect_timeout dbname host hostaddr port client_encoding options application_name fallback_application_name keepalives keepalives_idle keepalives_interval keepalives_count tcp_user_timeout sslmode sslnegotiation sslcompression sslcert sslkey sslcertmode sslpassword sslrootcert sslcrl sslcrldir sslsni requirepeer require_auth min_protocol_version max_protocol_version ssl_min_protocol_version ssl_max_protocol_version gssencmode krbsrvname gsslib gssdelegation replication target_session_attrs load_balance_hosts scram_client_key scram_server_key oauth_issuer oauth_client_id oauth_client_secret oauth_scope oauth_ca_file sslkeylogfile ";
    if s.starts_with("postgresql://") || s.starts_with("postgres://") {
        let password = s.split_once("://").and_then(|x| x.1.split_once('@')).and_then(|x| x.0.split_once(':')).map(|x| x.1.to_string());
        return Ok(password.map(|p| ("password".to_string(), p)).into_iter().collect());
    }
    let mut out: Vec<(String, String)> = Vec::new();
    let mut it = s.chars().peekable();
    let space = |c: &char| c.is_ascii_whitespace() || *c == '\u{b}';
    loop {
        while it.next_if(space).is_some() {}
        if it.peek().is_none() {
            return Ok(out);
        }
        let mut name = String::new();
        while let Some(c) = it.next_if(|c| *c != '=' && !space(c)) {
            name.push(c);
        }
        while it.next_if(space).is_some() {}
        if it.next_if_eq(&'=').is_none() {
            return Err(format!("missing \"=\" after \"{name}\" in connection info string"));
        }
        while it.next_if(space).is_some() {}
        let mut value = String::new();
        let quoted = it.next_if_eq(&'\'').is_some();
        loop {
            match it.next() {
                None if quoted => return Err("unterminated quoted string in connection info string".into()),
                None => break,
                Some('\\') => value.extend(it.next()),
                Some('\'') if quoted => break,
                Some(c) if !quoted && space(&c) => break,
                Some(c) => value.push(c),
            }
        }
        if !KNOWN.contains(&format!(" {name} ")) {
            return Err(format!("invalid connection option \"{name}\""));
        }
        out.push((name, value));
    }
}

/// libpqrcv_check_conninfo()
fn check_conninfo(s: &str, password: bool) -> PgResult<()> {
    let o = read_conninfo(s).map_err(|e| PgError::new(code::SYNTAX_ERROR, format!("invalid connection string syntax: {e}\n")))?;
    if password && !o.iter().any(|(n, v)| n == "password" && !v.is_empty()) {
        return Err(PgError::new("2F003", "password is required").with_detail("Non-superusers must provide a password in the connection string."));
    }
    Ok(())
}

/// libpqrcv_connect(): why there is no connection
fn connect(s: &str) -> PgResult<String> {
    let o = read_conninfo(s).unwrap_or_default();
    if let Some((n, _)) = o.iter().find(|(n, _)| matches!(n.as_str(), "sslkeylogfile" | "oauth_ca_file") || n.starts_with("oauth_")) {
        return pg_err!(code::INSUFFICIENT_PRIVILEGE, "permission denied to set connection option \"{n}\"");
    }
    let port = o.iter().find(|x| x.0 == "port").map(|x| x.1.as_str()).filter(|p| !p.is_empty());
    Ok(match port {
        Some(p) if p.trim().parse::<i64>().is_err() => format!("invalid integer value \"{p}\" for connection option \"port\""),
        Some(p) if !(1..=65535).contains(&p.trim().parse::<i64>().unwrap_or(0)) => format!("invalid port number: \"{p}\""),
        _ => NO_REPLICATION.to_string(),
    })
}

fn could_not_connect(name: &str, conninfo: &str) -> PgError {
    match connect(conninfo) {
        Ok(why) => {
            let e = PgError::new(NO_CONNECTION, format!("subscription \"{name}\" could not connect to the publisher: {why}"));
            if why == NO_REPLICATION { e.with_hint("A subscription can be created with connect = false, but it receives nothing.") } else { e }
        }
        Err(e) => e,
    }
}

/// GetUserMappingExtended()
fn user_mapping(cat: &Catalog, user: u32, server: &crate::foreign::Server) -> Option<PgError> {
    let there = cat.foreign.mappings.iter().any(|m| m.server == server.oid && (m.user == user || m.user == acl::PUBLIC));
    (!there).then(|| PgError::new(code::UNDEFINED_OBJECT, format!("user mapping not found for user \"{}\", server \"{}\"", cat.sec.role_name(user), server.name)))
}

/// ForeignServerConnectionString()
fn server_conninfo(by: crate::foreign::By, user: u32, server: &crate::foreign::Server) -> PgResult<String> {
    let cat = by.cat;
    let (name, f) = cat.foreign.wrapper(server.wrapper).map_or(("", 0), |w| (w.name.as_str(), w.connection));
    if f == 0 {
        return Err(PgError::new(code::FEATURE_NOT_SUPPORTED, format!("foreign-data wrapper \"{name}\" does not support subscription connections")).with_detail("Foreign-data wrapper must be defined with CONNECTION specified."));
    }
    if let Some(e) = user_mapping(cat, user, server) {
        return Err(e);
    }
    // (it takes an argument of type internal, so it is a function in C)
    pg_err!(code::FEATURE_NOT_SUPPORTED, "the connection function of foreign-data wrapper \"{name}\" cannot be called: this server does not load libraries in C")
}

/// SubscriptionConninfo()
fn conninfo_of(by: crate::foreign::By, s: &Subscription) -> PgResult<String> {
    let cat = by.cat;
    if let Some(c) = &s.conninfo {
        return Ok(c.clone());
    }
    let owner = cat.sec.owner(CLASS_SUBSCRIPTION, s.oid);
    let server = cat.foreign.server(s.server).ok_or_else(|| PgError::new(code::UNDEFINED_OBJECT, format!("server with OID {} does not exist", s.server)))?;
    if !cat.sec.allows(Kind::ForeignServer, CLASS_SERVER, server.oid, owner, USAGE) {
        return Err(no_permission(cat, owner, server));
    }
    server_conninfo(by, owner, server)
}

fn no_permission(cat: &Catalog, owner: u32, server: &crate::foreign::Server) -> PgError {
    PgError::new(code::INSUFFICIENT_PRIVILEGE, format!("subscription owner \"{}\" does not have permission on foreign server \"{}\"", cat.sec.role_name(owner), server.name))
}

// ----------------------------------------------------------------------
// The commands
// ----------------------------------------------------------------------

/// Where a command runs, for PreventInTransactionBlock()
#[derive(Clone, Copy, PartialEq)]
pub enum Place {
    Alone,
    Block,
    Function,
}

impl Place {
    fn alone(self, what: &str) -> PgResult<()> {
        match self {
            Place::Alone => Ok(()),
            Place::Block => pg_err!(code::ACTIVE_SQL_TRANSACTION, "{what} cannot run inside a transaction block"),
            Place::Function => pg_err!(code::ACTIVE_SQL_TRANSACTION, "{what} cannot be executed from a function or procedure"),
        }
    }
}

/// check_duplicates_in_publist()
fn no_duplicates(list: &[String]) -> PgResult<()> {
    match list.iter().enumerate().find(|(i, n)| list[..*i].contains(n)) {
        Some((_, n)) => pg_err!(code::DUPLICATE_OBJECT, "publication name \"{n}\" used more than once"),
        None => Ok(()),
    }
}

/// CheckSubDeadTupleRetention()
fn check_retention(info: &SessionInfo, r: &mut ExecResult, guc: bool, disabled: bool, level: &'static str, retain: bool, active: bool, max: bool) {
    if retain {
        if guc && !info.settings.get("track_commit_timestamp").is_some_and(|v| v == "on") {
            r.notices.push(("WARNING", notice_text("commit timestamp and origin data required for detecting conflicts won't be retained", None, Some("Consider setting \"track_commit_timestamp\" to true."), code::INVALID_PARAMETER_VALUE, None)));
        }
        if disabled && active {
            let hint = (level == "WARNING").then_some("Consider setting retain_dead_tuples to false.");
            r.notices.push((level, notice_text("deleted rows to detect conflicts would not be removed until the subscription is enabled", None, hint, code::INVALID_PARAMETER_VALUE, None)));
        }
    } else if max {
        r.notices.push(("NOTICE", notice_text("max_retention_duration is ineffective when retain_dead_tuples is disabled", None, None, code::INVALID_PARAMETER_VALUE, None)));
    }
}

fn superuser_only() -> PgError {
    PgError::new(code::INSUFFICIENT_PRIVILEGE, "password_required=false is superuser-only").with_hint("Subscriptions with the password_required option set to false may only be created or modified by the superuser.")
}

fn may_create(cat: &Catalog, info: &SessionInfo) -> PgResult<()> {
    if cat.sec.allows(Kind::Database, CLASS_DATABASE, crate::syscat::DATABASE_OID, info.me.role, CREATE) { Ok(()) } else { Err(acl::denied(Kind::Database, &info.database)) }
}

fn missing(name: &str) -> PgError {
    PgError::new(code::UNDEFINED_OBJECT, format!("subscription \"{name}\" does not exist"))
}

fn exists(name: &str) -> PgError {
    PgError::new(code::DUPLICATE_OBJECT, format!("subscription \"{name}\" already exists"))
}

/// CreateSubscription()
fn create(by: crate::foreign::By, place: Place, name: &str, source: &SubSource, publications: &[String], options: &[(DefElem, Loc)]) -> PgResult<ExecResult> {
    let crate::foreign::By { storage, txn, cat, info } = by;
    let mut r = ExecResult::command("CREATE SUBSCRIPTION");
    let me = info.me.role;
    let superuser = cat.sec.is_superuser(me);
    let o = parse(options, CREATED)?;
    let connects = o.connect.unwrap_or(true);
    if o.create_slot.unwrap_or(true) {
        place.alone("CREATE SUBSCRIPTION ... WITH (create_slot = true)")?;
    }
    if !cat.sec.has_privs_of(me, MAY_CREATE) {
        return Err(PgError::new(code::INSUFFICIENT_PRIVILEGE, "permission denied to create subscription").with_detail("Only roles with privileges of the \"pg_create_subscription\" role may create subscriptions."));
    }
    may_create(cat, info)?;
    let password_required = o.password_required.unwrap_or(true);
    if !password_required && !superuser {
        return Err(superuser_only());
    }
    if by_name(cat, name).is_some() {
        return Err(exists(name));
    }
    let retain = o.retain_dead_tuples.unwrap_or(false);
    check_retention(info, &mut r, true, !o.enabled.unwrap_or(true), "WARNING", retain, retain, o.max_retention.unwrap_or(0) > 0);
    let must = password_required && !superuser;
    let (server, conninfo) = match source {
        SubSource::Server(n) => {
            let s = cat.foreign.server_named(n)?;
            if !cat.sec.allows(Kind::ForeignServer, CLASS_SERVER, s.oid, me, USAGE) {
                return Err(acl::denied(Kind::ForeignServer, n));
            }
            r.notices.extend(user_mapping(cat, me, s).map(|e| ("WARNING", notice_text(&e.message, None, None, e.sqlstate, None))));
            let fail = |e: PgError, r: &mut ExecResult| {
                let mut e = e;
                e.extra().notices.splice(0..0, std::mem::take(&mut r.notices));
                e
            };
            if connects {
                let c = server_conninfo(by, me, s).map_err(|e| fail(e, &mut r))?;
                check_conninfo(&c, must)?;
            } else if let Some(w) = cat.foreign.wrapper(s.wrapper).filter(|w| w.connection == 0) {
                let e = PgError::new(code::FEATURE_NOT_SUPPORTED, format!("foreign-data wrapper \"{}\" does not support subscription connections", w.name)).with_detail("Foreign-data wrapper must be defined with CONNECTION specified.");
                return Err(fail(e, &mut r));
            }
            storage.mark_ddl_use(txn, s.oid)?;
            (s.oid, None)
        }
        SubSource::Connection(c) => {
            check_conninfo(c, must)?;
            (0, Some(c.clone()))
        }
    };
    no_duplicates(publications)?;
    if connects {
        return Err(could_not_connect(name, conninfo.as_deref().unwrap_or("")));
    }
    let s = Subscription {
        oid: storage.alloc_oid(),
        name: name.to_string(),
        skip: 0,
        enabled: o.enabled.unwrap_or(true),
        binary: o.binary.unwrap_or(false),
        streaming: o.streaming.unwrap_or('p'),
        two_phase: if o.two_phase == Some(true) { 'p' } else { 'd' },
        disable_on_error: o.disable_on_error.unwrap_or(false),
        password_required,
        run_as_owner: o.run_as_owner.unwrap_or(false),
        failover: o.failover.unwrap_or(false),
        retain_dead_tuples: retain,
        max_retention: o.max_retention.unwrap_or(0),
        retention_active: retain,
        server,
        conninfo,
        slot: o.slot.unwrap_or_else(|| Some(name.to_string())),
        synchronous_commit: o.synchronous_commit.unwrap_or_else(|| "off".into()),
        receiver_timeout: o.receiver_timeout.unwrap_or_else(|| "-1".into()),
        publications: publications.to_vec(),
        origin: o.origin.unwrap_or_else(|| "any".into()),
        comment: None,
    };
    s.store(storage, txn)?;
    crate::roles::own(storage, txn, cat, CLASS_SUBSCRIPTION, s.oid, me)?;
    r.notices.push((
        "WARNING",
        notice_text(
            "subscription was created, but is not connected",
            None,
            Some("To initiate replication, you must manually create the replication slot, enable the subscription, and alter the subscription to refresh publications."),
            "01000",
            None,
        ),
    ));
    Ok(r)
}

/// CheckAlterSubOption()
fn check_option(s: &Subscription, option: &str, slot: bool, place: Place) -> PgResult<()> {
    if s.enabled {
        return pg_err!(NOT_READY, "cannot set option \"{option}\" for enabled subscription");
    }
    if slot {
        if s.slot.is_none() {
            return pg_err!(NOT_READY, "cannot set option \"{option}\" for a subscription that does not have a slot name");
        }
        place.alone(&format!("ALTER SUBSCRIPTION ... SET ({option})"))?;
    }
    Ok(())
}

/// AlterSubscription(): SET (...)
fn set_options(by: crate::foreign::By, place: Place, s: &Subscription, new: &mut Subscription, options: Options, r: &mut ExecResult) -> PgResult<()> {
    let superuser = by.cat.sec.is_superuser(by.info.me.role);
    let slot_given = options.slot.is_some();
    // (it connects: SubscriptionConninfo() comes before the changes)
    let any = options.origin.as_ref().is_some_and(|o| o.eq_ignore_ascii_case("any")) && options.retain_dead_tuples.unwrap_or(s.retain_dead_tuples);
    let connects = s.slot.is_some() && (options.failover.is_some() || options.two_phase == Some(false)) || options.retain_dead_tuples == Some(true) || any;
    let conninfo = if connects { Some(conninfo_of(by, s)?) } else { None };
    if !s.password_required && !superuser {
        return Err(superuser_only());
    }
    if let Some(slot) = options.slot {
        if s.enabled && slot.is_none() {
            return pg_err!(NOT_READY, "cannot set slot_name = NONE for enabled subscription");
        }
        new.slot = slot;
    }
    new.synchronous_commit = options.synchronous_commit.unwrap_or_else(|| s.synchronous_commit.clone());
    new.binary = options.binary.unwrap_or(s.binary);
    new.streaming = options.streaming.unwrap_or(s.streaming);
    new.disable_on_error = options.disable_on_error.unwrap_or(s.disable_on_error);
    if let Some(p) = options.password_required {
        if !p && !superuser {
            return Err(superuser_only());
        }
        new.password_required = p;
    }
    new.run_as_owner = options.run_as_owner.unwrap_or(s.run_as_owner);
    let mut asks = false;
    if let Some(on) = options.two_phase {
        check_option(s, "two_phase", !on, place)?;
        if !on && slot_given {
            return pg_err!(code::SYNTAX_ERROR, "\"slot_name\" and \"two_phase\" cannot be altered at the same time");
        }
        asks |= !on;
        if !(on && s.two_phase == 'e') {
            new.two_phase = if on { 'p' } else { 'd' };
        }
    }
    if let Some(f) = options.failover {
        check_option(s, "failover", true, place)?;
        asks = true;
        new.failover = f;
    }
    if let Some(on) = options.retain_dead_tuples {
        check_option(s, "retain_dead_tuples", false, place)?;
        new.retain_dead_tuples = on;
        if on != s.retain_dead_tuples {
            new.retention_active = on;
        }
        asks |= on;
    }
    new.max_retention = options.max_retention.unwrap_or(s.max_retention);
    if options.retain_dead_tuples.is_some() || options.max_retention.is_some() {
        check_retention(by.info, r, true, !s.enabled, "NOTICE", new.retain_dead_tuples, new.retention_active, new.max_retention > 0);
    }
    if let Some(origin) = options.origin {
        asks |= new.retain_dead_tuples && origin.eq_ignore_ascii_case("any");
        new.origin = origin;
    }
    new.receiver_timeout = options.receiver_timeout.unwrap_or_else(|| s.receiver_timeout.clone());
    if asks {
        return Err(could_not_connect(&s.name, conninfo.as_deref().unwrap_or("")));
    }
    Ok(())
}

pub fn run(db: &Database, txn: &Txn, cat: &Catalog, info: &SessionInfo, stmt: &SubscriptionStmt) -> PgResult<ExecResult> {
    let place = if info.fn_args.is_some() { Place::Function } else if info.in_block { Place::Block } else { Place::Alone };
    let storage = &db.storage;
    let by = crate::foreign::By { storage, txn, cat, info };
    let name = &stmt.name;
    let (sec, me) = (&cat.sec, info.me.role);
    let mut r = ExecResult::command(tag(stmt));
    if let SubscriptionCmd::Create { source, publications, options } = &stmt.cmd {
        return create(by, place, name, source, publications, options);
    }
    let Some(s) = by_name(cat, name) else {
        if let SubscriptionCmd::Drop { if_exists: true } = &stmt.cmd {
            return Ok(r.with_notice(format!("subscription \"{name}\" does not exist, skipping")));
        }
        return Err(missing(name));
    };
    let superuser = sec.is_superuser(me);
    let to = if let SubscriptionCmd::Owner(to) = &stmt.cmd { Some(crate::roles::role_oid(cat, info, to)?) } else { None };
    if to == Some(sec.owner(CLASS_SUBSCRIPTION, s.oid)) {
        return Ok(r);
    }
    if !sec.owns(me, CLASS_SUBSCRIPTION, s.oid) {
        return Err(not_owner(Kind::Subscription, name));
    }
    // the password of a subscription that a superuser owns does not matter
    let must = s.password_required && !sec.is_superuser(sec.owner(CLASS_SUBSCRIPTION, s.oid));
    let guarded = || if s.password_required || superuser { Ok(()) } else { Err(superuser_only()) };
    let mut new = s.clone();
    match &stmt.cmd {
        SubscriptionCmd::Create { .. } => unreachable!(),
        SubscriptionCmd::Drop { .. } => {
            // DropSubscription()
            if let Some(slot) = &s.slot {
                place.alone("DROP SUBSCRIPTION")?;
                let bad = |why: String| PgError::new(NO_CONNECTION, format!("could not connect to publisher when attempting to drop replication slot \"{slot}\": {why}"))
                    .with_hint("Use ALTER SUBSCRIPTION ... DISABLE to disable the subscription, and then use ALTER SUBSCRIPTION ... SET (slot_name = NONE) to disassociate it from the slot.");
                let owner = sec.owner(CLASS_SUBSCRIPTION, s.oid);
                if let Some(f) = cat.foreign.server(s.server).filter(|f| !sec.allows(Kind::ForeignServer, CLASS_SERVER, f.oid, owner, USAGE)) {
                    return Err(bad(no_permission(cat, owner, f).message));
                }
                let c = conninfo_of(by, s)?;
                return Err(bad(connect(&c)?));
            }
            s.remove(storage, txn)?;
            crate::roles::remove_rights(storage, txn, CLASS_SUBSCRIPTION, s.oid)?;
            return Ok(r);
        }
        SubscriptionCmd::Rename(to) => {
            // AlterObjectRename_internal()
            if !superuser {
                may_create(cat, info)?;
                guarded()?;
            }
            if by_name(cat, to).is_some() {
                return Err(exists(to));
            }
            new.name = to.clone();
        }
        SubscriptionCmd::Owner(_) => {
            // AlterSubscriptionOwner_internal()
            let to = to.unwrap_or(me);
            guarded()?;
            sec.check_can_set_role(me, to)?;
            may_create(cat, info)?;
            if let Some(f) = cat.foreign.server(s.server) {
                r.notices.extend(user_mapping(cat, to, f).map(|e| ("WARNING", notice_text(&e.message, None, None, e.sqlstate, None))));
            }
            crate::roles::give(db, txn, cat, info, CLASS_SUBSCRIPTION, s.oid, to)?;
            return Ok(r);
        }
        SubscriptionCmd::Options(o) => set_options(by, place, s, &mut new, parse(o, ALTERED)?, &mut r)?,
        SubscriptionCmd::Enable(on) => {
            guarded()?;
            if *on && s.slot.is_none() {
                return pg_err!(NOT_READY, "cannot enable subscription that does not have a slot name");
            }
            check_retention(info, &mut r, *on, !on, "WARNING", s.retain_dead_tuples, s.retention_active, false);
            new.enabled = *on;
        }
        SubscriptionCmd::Source(SubSource::Connection(c)) => {
            guarded()?;
            check_conninfo(c, must)?;
            (new.server, new.conninfo) = (0, Some(c.clone()));
        }
        SubscriptionCmd::Source(SubSource::Server(n)) => {
            guarded()?;
            let owner = sec.owner(CLASS_SUBSCRIPTION, s.oid);
            let f = cat.foreign.server_named(n)?;
            if !sec.allows(Kind::ForeignServer, CLASS_SERVER, f.oid, owner, USAGE) {
                return Err(no_permission(cat, owner, f));
            }
            let c = server_conninfo(by, owner, f)?;
            check_conninfo(&c, must)?;
            storage.mark_ddl_use(txn, f.oid)?;
            (new.server, new.conninfo) = (f.oid, None);
        }
        SubscriptionCmd::Publications { add, publications, options } => {
            let o = parse(options, &["copy_data", "refresh"])?;
            let refresh = o.refresh.unwrap_or(true);
            let conninfo = if refresh { Some(conninfo_of(by, s)?) } else { None };
            guarded()?;
            no_duplicates(publications)?;
            new.publications = match add {
                None => publications.clone(),
                Some(add) => {
                    // merge_publications()
                    let mut all = s.publications.clone();
                    for p in publications {
                        match all.iter().position(|x| x == p) {
                            Some(_) if *add => return pg_err!(code::DUPLICATE_OBJECT, "publication \"{p}\" is already in subscription \"{name}\""),
                            Some(i) => {
                                all.remove(i);
                            }
                            None if *add => all.push(p.clone()),
                            None => return pg_err!("42P17", "publication \"{p}\" is not in subscription \"{name}\""),
                        }
                    }
                    if all.is_empty() {
                        return pg_err!("42P17", "cannot drop all the publications from a subscription");
                    }
                    all
                }
            };
            if refresh {
                if !s.enabled {
                    let hint = match add {
                        None => "Use ALTER SUBSCRIPTION ... SET PUBLICATION ... WITH (refresh = false).",
                        Some(true) => "Use ALTER SUBSCRIPTION ... ADD PUBLICATION ... WITH (refresh = false) instead.",
                        Some(false) => "Use ALTER SUBSCRIPTION ... DROP PUBLICATION ... WITH (refresh = false) instead.",
                    };
                    return Err(PgError::new(NOT_READY, "ALTER SUBSCRIPTION with refresh is not allowed for disabled subscriptions").with_hint(hint));
                }
                place.alone("ALTER SUBSCRIPTION with refresh")?;
                return Err(could_not_connect(name, conninfo.as_deref().unwrap_or("")));
            }
        }
        SubscriptionCmd::Refresh(options) => {
            parse(options, &["copy_data"])?;
            let c = conninfo_of(by, s)?;
            guarded()?;
            if !s.enabled {
                return pg_err!(NOT_READY, "ALTER SUBSCRIPTION ... REFRESH PUBLICATION is not allowed for disabled subscriptions");
            }
            place.alone("ALTER SUBSCRIPTION ... REFRESH PUBLICATION")?;
            return Err(could_not_connect(name, &c));
        }
        SubscriptionCmd::RefreshSequences => {
            let c = conninfo_of(by, s)?;
            guarded()?;
            if !s.enabled {
                return pg_err!(NOT_READY, "ALTER SUBSCRIPTION ... REFRESH SEQUENCES is not allowed for disabled subscriptions");
            }
            return Err(could_not_connect(name, &c));
        }
        SubscriptionCmd::Skip(o) => {
            let o = parse(o, &["lsn"])?;
            guarded()?;
            new.skip = o.lsn.unwrap_or(0);
        }
    }
    s.replace(storage, txn, &new)?;
    Ok(r)
}

pub fn tag(s: &SubscriptionStmt) -> &'static str {
    match s.cmd {
        SubscriptionCmd::Create { .. } => "CREATE SUBSCRIPTION",
        SubscriptionCmd::Drop { .. } => "DROP SUBSCRIPTION",
        _ => "ALTER SUBSCRIPTION",
    }
}

/// COMMENT ON SUBSCRIPTION
pub fn comment(storage: &Storage, txn: &Txn, cat: &Catalog, info: &SessionInfo, name: &str, text: Option<String>) -> PgResult<ExecResult> {
    let s = by_name(cat, name).ok_or_else(|| missing(name))?;
    if !cat.sec.owns(info.me.role, CLASS_SUBSCRIPTION, s.oid) {
        return Err(not_owner(Kind::Subscription, name));
    }
    s.replace(storage, txn, &Subscription { comment: text, ..s.clone() })?;
    Ok(ExecResult::command("COMMENT"))
}

/// The one that connects through a server keeps the server
pub fn uses_server(cat: &Catalog, server: u32) -> Option<&Subscription> {
    cat.subscriptions.iter().find(|s| s.server == server)
}
