//! Ports of commands/user.c (roles and their members), of the commands of
//! catalog/aclchk.c (GRANT, REVOKE, ALTER DEFAULT PRIVILEGES), of
//! catalog/pg_shdepend.c in part (what depends on a role, DROP OWNED,
//! REASSIGN OWNED) and commands/alter.c's changes of owners; and which
//! privileges the commands that define things need.
//!
//! Portions Copyright (c) 1996-2026, PostgreSQL Global Development Group
//! Portions Copyright (c) 1994, Regents of the University of California

use crate::acl::*;
use crate::analyze::{SessionInfo, errpos};
use crate::ast::*;
use crate::catalog::Catalog;
use crate::engine::{Database, ExecResult, catalog_insert};
use crate::error::{PgError, PgResult, code};
use crate::names;
use crate::pg_err;
use crate::pgcat::format_type_be;
use crate::pgtype::{pack, unpack};
use crate::storage::{CATALOG_TREE, Storage, Txn, WriteMode};
use crate::types::{DataType, Datum};
use std::collections::BTreeMap;

// ----------------------------------------------------------------------
// How they are kept
// ----------------------------------------------------------------------

/// Is it a catalog row of this module?
pub fn is_ours(kind: &str) -> bool {
    matches!(kind, "role" | "member" | "rights" | "defacl" | "setting")
}

fn put(storage: &Storage, txn: &Txn, key: &str, oid: u32, kind: &str, fields: Option<Vec<String>>) -> PgResult<()> {
    let key = format!("\u{3}{key}");
    storage.write(txn, CATALOG_TREE, vec![Datum::Text(key.clone())], WriteMode::Delete, None)?;
    match fields {
        Some(f) => catalog_insert(storage, txn, &key, oid, &pack(&f), kind),
        None => Ok(()),
    }
}

fn flag(b: bool) -> String {
    if b { "t" } else { "f" }.into()
}

fn opt(s: &Option<String>) -> String {
    s.as_ref().map_or(String::new(), |s| format!("={s}"))
}

fn unopt(s: &str) -> Option<String> {
    s.strip_prefix('=').map(str::to_string)
}

pub(crate) fn save_acl(a: &Acl) -> String {
    a.iter().map(|i| format!("{}/{}/{}", i.grantee, i.grantor, i.privs)).collect::<Vec<_>>().join(" ")
}

pub(crate) fn load_acl(s: &str) -> Option<Acl> {
    s.split_whitespace()
        .map(|i| {
            let mut p = i.split('/');
            Some(AclItem { grantee: p.next()?.parse().ok()?, grantor: p.next()?.parse().ok()?, privs: p.next()?.parse().ok()? })
        })
        .collect()
}

fn save_config(c: &[(String, String)]) -> String {
    pack(&c.iter().flat_map(|(n, v)| [n.clone(), v.clone()]).collect::<Vec<_>>())
}

fn load_config(s: &str) -> Option<Vec<(String, String)>> {
    Some(unpack(s)?.chunks_exact(2).map(|c| (c[0].clone(), c[1].clone())).collect())
}

fn write_role(storage: &Storage, txn: &Txn, r: &Role) -> PgResult<()> {
    let f = vec![
        r.name.clone(),
        [r.superuser, r.inherit, r.createrole, r.createdb, r.login, r.replication, r.bypassrls].map(flag).concat(),
        r.limit.to_string(),
        opt(&r.password),
        r.valid_until.map_or(String::new(), |v| v.to_string()),
        save_config(&r.config),
        opt(&r.comment),
    ];
    put(storage, txn, &format!("role {}", r.oid), r.oid, "role", Some(f))
}

fn load_role(oid: u32, f: &[String]) -> Option<Role> {
    let [name, flags, limit, password, until, config, comment] = f else { return None };
    let b: Vec<bool> = flags.chars().map(|c| c == 't').collect();
    let [superuser, inherit, createrole, createdb, login, replication, bypassrls] = b.try_into().ok()?;
    Some(Role {
        oid,
        name: name.clone(),
        superuser,
        inherit,
        createrole,
        createdb,
        login,
        replication,
        bypassrls,
        limit: limit.parse().ok()?,
        password: unopt(password),
        valid_until: until.parse().ok(),
        config: load_config(config)?,
        comment: unopt(comment),
    })
}

fn write_member(storage: &Storage, txn: &Txn, m: &Member) -> PgResult<()> {
    let f = vec![m.role.to_string(), m.member.to_string(), m.grantor.to_string(), [m.admin, m.inherit, m.set].map(flag).concat()];
    put(storage, txn, &format!("member {}", m.oid), m.oid, "member", Some(f))
}

fn remove_member(storage: &Storage, txn: &Txn, m: &Member) -> PgResult<()> {
    if m.oid < crate::pgcat::FIRST_NORMAL_OID {
        // one of initdb's: its row says that it is gone
        return put(storage, txn, &format!("member {}", m.oid), m.oid, "member", Some(vec![]));
    }
    put(storage, txn, &format!("member {}", m.oid), m.oid, "member", None)
}

/// The rights of an object: no row where they are the default
fn write_rights(storage: &Storage, txn: &Txn, sec: &Security, class: u32, oid: u32, r: &Rights) -> PgResult<()> {
    if class == crate::large::CLASS {
        return crate::large::store(storage, txn, oid, r);
    }
    let plain = Security::default();
    let same = r.columns.is_empty() && r.owner == plain.owner(class, oid) && r.acl == plain.initial(class, oid);
    if same && !sec.rights.contains_key(&(class, oid)) {
        return Ok(());
    }
    let mut f = vec![class.to_string(), oid.to_string(), r.owner.to_string(), opt(&r.acl.as_ref().map(save_acl))];
    for (c, a) in &r.columns {
        f.push(c.clone());
        f.push(save_acl(a));
    }
    put(storage, txn, &format!("rights {class} {oid}"), oid, "rights", (!same).then_some(f))
}

/// The owner of an object that has no privileges
pub fn own(storage: &Storage, txn: &Txn, cat: &Catalog, class: u32, oid: u32, owner: u32) -> PgResult<()> {
    write_rights(storage, txn, &cat.sec, class, oid, &Rights { owner, acl: None, columns: BTreeMap::new() })
}

pub(crate) fn remove_rights(storage: &Storage, txn: &Txn, class: u32, oid: u32) -> PgResult<()> {
    put(storage, txn, &format!("rights {class} {oid}"), oid, "rights", None)
}

fn write_defaults(storage: &Storage, txn: &Txn, d: &Defaults, gone: bool) -> PgResult<()> {
    let f = vec![d.role.to_string(), d.schema.to_string(), d.kind.to_string(), save_acl(&d.acl)];
    put(storage, txn, &format!("defacl {} {} {}", d.role, d.schema, d.kind), d.oid, "defacl", (!gone).then_some(f))
}

fn write_setting(storage: &Storage, txn: &Txn, s: &Setting) -> PgResult<()> {
    let f = vec![s.database.to_string(), s.role.to_string(), save_config(&s.config)];
    put(storage, txn, &format!("setting {} {}", s.database, s.role), 0, "setting", (!s.config.is_empty()).then_some(f))
}

/// One catalog row. False: it cannot be read
pub fn load(sec: &mut Security, oid: u32, kind: &str, text: &str) -> bool {
    let mut read = || {
        let f = unpack(text)?;
        let n = |i: usize| f.get(i)?.parse::<u32>().ok();
        match kind {
            "role" => {
                sec.roles.insert(oid, load_role(oid, &f)?);
            }
            "member" => {
                sec.members.retain(|m| m.oid != oid);
                if !f.is_empty() {
                    let b: Vec<bool> = f.get(3)?.chars().map(|c| c == 't').collect();
                    let [admin, inherit, set] = b.try_into().ok()?;
                    sec.members.push(Member { oid, role: n(0)?, member: n(1)?, grantor: n(2)?, admin, inherit, set });
                }
            }
            "rights" => {
                let acl = match unopt(f.get(3)?) {
                    Some(a) => Some(load_acl(&a)?),
                    None => None,
                };
                let columns = f[4..].chunks_exact(2).map(|c| Some((c[0].clone(), load_acl(&c[1])?))).collect::<Option<BTreeMap<_, _>>>()?;
                sec.rights.insert((n(0)?, n(1)?), Rights { owner: n(2)?, acl, columns });
            }
            "defacl" => sec.defaults.push(Defaults { oid, role: n(0)?, schema: n(1)?, kind: f.get(2)?.chars().next()?, acl: load_acl(f.get(3)?)? }),
            _ => sec.settings.push(Setting { database: n(0)?, role: n(1)?, config: load_config(f.get(2)?)? }),
        }
        Some(())
    };
    read().is_some()
}

/// The order that what is made of the rows depends on
pub fn finish(sec: &mut Security) {
    sec.members.sort_by_key(|m| m.oid);
    sec.defaults.sort_by_key(|d| d.oid);
    sec.settings.sort_by_key(|s| (s.database, s.role));
    let owners: std::collections::BTreeSet<u32> = sec.rights.values().map(|r| r.owner).collect();
    sec.superusers_only = owners.into_iter().all(|o| sec.is_superuser(o));
}

// ----------------------------------------------------------------------
// Names of roles
// ----------------------------------------------------------------------

pub fn missing_role(name: &str) -> PgError {
    PgError::new(code::UNDEFINED_OBJECT, format!("role \"{name}\" does not exist"))
}

/// get_rolespec_oid()
pub fn role_oid(cat: &Catalog, info: &SessionInfo, r: &RoleSpec) -> PgResult<u32> {
    match &r.role {
        RoleRef::Name(n) => cat.sec.role_named(n).map(|r| r.oid).ok_or_else(|| missing_role(n)),
        RoleRef::Current => Ok(info.me.role),
        RoleRef::Session => Ok(info.me.session),
        RoleRef::Public => Err(missing_role("public")),
    }
}

fn role_of<'c>(cat: &'c Catalog, info: &SessionInfo, r: &RoleSpec) -> PgResult<&'c Role> {
    let oid = role_oid(cat, info, r)?;
    cat.sec.role(oid).ok_or_else(|| missing_role(&oid.to_string()))
}

fn oids(cat: &Catalog, info: &SessionInfo, list: &[RoleSpec]) -> PgResult<Vec<u32>> {
    list.iter().map(|r| role_oid(cat, info, r)).collect()
}

/// get_rolespec_name(): as the messages show it
fn spec_name(cat: &Catalog, info: &SessionInfo, r: &RoleSpec) -> String {
    match &r.role {
        RoleRef::Name(n) => n.clone(),
        _ => role_oid(cat, info, r).map_or_else(|_| "public".into(), |o| cat.sec.role_name(o)),
    }
}

pub(crate) fn grantee_oids(cat: &Catalog, info: &SessionInfo, list: &[RoleSpec]) -> PgResult<Vec<u32>> {
    list.iter().map(|r| if r.role == RoleRef::Public { Ok(PUBLIC) } else { role_oid(cat, info, r) }).collect()
}

fn refused(what: &str, detail: String) -> PgError {
    PgError::new(code::INSUFFICIENT_PRIVILEGE, format!("permission denied to {what}")).with_detail(detail)
}

fn reserved(name: &str) -> PgError {
    PgError::new(code::RESERVED_NAME, format!("role name \"{name}\" is reserved"))
}

/// check_rolespec_name()
fn check_not_reserved(r: &RoleSpec) -> PgResult<()> {
    match &r.role {
        RoleRef::Name(n) if n.starts_with("pg_") => Err(reserved(n).with_detail("Cannot alter reserved roles.")),
        _ => Ok(()),
    }
}

fn check_new_name(sec: &Security, name: &str) -> PgResult<()> {
    if name.starts_with("pg_") {
        return Err(reserved(name).with_detail("Role names starting with \"pg_\" are reserved."));
    }
    if sec.role_named(name).is_some() {
        return pg_err!(code::DUPLICATE_OBJECT, "role \"{name}\" already exists");
    }
    Ok(())
}

fn check_line(name: &str) -> PgResult<()> {
    if name.contains(['\n', '\r']) { pg_err!(code::INVALID_PARAMETER_VALUE, "role name \"{name}\" contains a newline or carriage return character") } else { Ok(()) }
}

// ----------------------------------------------------------------------
// CREATE, ALTER, DROP ROLE
// ----------------------------------------------------------------------

const CIRCULAR: &str = "ADMIN option cannot be granted back to your own grantor";

/// The options of CREATE and ALTER ROLE, each once
#[derive(Default)]
struct Options<'a> {
    flags: Vec<(RoleFlag, bool)>,
    password: Option<Option<&'a String>>,
    limit: Option<i32>,
    until: Option<&'a String>,
    members: Option<&'a [RoleSpec]>,
    admins: Option<&'a [RoleSpec]>,
    in_roles: Option<&'a [RoleSpec]>,
}

impl<'a> Options<'a> {
    fn read(list: &'a [(RoleOption, Loc)], r: &mut ExecResult) -> PgResult<Options<'a>> {
        let mut o = Options::default();
        for (x, loc) in list {
            let twice = match x {
                RoleOption::Flag(f, on) => {
                    let twice = o.flags.iter().any(|g| g.0 == *f);
                    o.flags.push((*f, *on));
                    twice
                }
                RoleOption::Password(p) => o.password.replace(p.as_ref()).is_some(),
                RoleOption::Limit(n) => o.limit.replace(*n as i32).is_some(),
                RoleOption::ValidUntil(s) => o.until.replace(s).is_some(),
                RoleOption::Members(m) => o.members.replace(m).is_some(),
                RoleOption::Admins(m) => o.admins.replace(m).is_some(),
                RoleOption::InRoles(m) => o.in_roles.replace(m).is_some(),
                RoleOption::Sysid => {
                    r.notices.push(("NOTICE", "SYSID can no longer be specified".into()));
                    false
                }
            };
            if twice {
                return Err(errpos(PgError::new(code::SYNTAX_ERROR, "conflicting or redundant options"), loc.get()));
            }
        }
        if let Some(n) = o.limit.filter(|n| *n < -1) {
            return pg_err!(code::INVALID_PARAMETER_VALUE, "invalid connection limit: {n}");
        }
        Ok(o)
    }
    fn flag(&self, f: RoleFlag) -> Option<bool> {
        self.flags.iter().find(|x| x.0 == f).map(|x| x.1)
    }
}

fn valid_until(cat: &Catalog, info: &SessionInfo, s: &str) -> PgResult<Option<i64>> {
    Ok(match crate::syscat::datum_in(cat, info, s, &DataType::TimestampTz(None))? {
        Datum::TimestampTz(t) => Some(t),
        _ => None,
    })
}

/// The stored form of a new password. None: it is empty
fn password(info: &SessionInfo, role: &str, p: &str, r: &mut ExecResult) -> PgResult<Option<String>> {
    if p.is_empty() || crate::scram::is_encrypted(p) && crate::scram::verify(role, p, "") {
        r.notices.push(("NOTICE", "empty string is not a valid password, clearing password".into()));
        return Ok(None);
    }
    let method = info.settings.get("password_encryption").map_or("scram-sha-256", String::as_str);
    let iterations = info.settings.get("scram_iterations").and_then(|s| s.parse().ok()).unwrap_or(4096);
    let (s, warning) = crate::scram::encrypt(role, p, method, iterations)?;
    if let Some(w) = warning
        && info.settings.get("md5_password_warnings").is_none_or(|v| v == "on")
    {
        r.notices.push(("WARNING", format!("{w}\u{1}MD5 password support is deprecated and will be removed in a future release of PostgreSQL.\u{1}Refer to the PostgreSQL documentation for details about migrating to another password type.")));
    }
    Ok(Some(s))
}

fn only(attribute: &str, what: &str) -> String {
    format!("Only roles with the {attribute} attribute may {what}")
}

struct Run<'a> {
    db: &'a Database,
    txn: &'a Txn,
    info: &'a SessionInfo,
}

impl Run<'_> {
    fn storage(&self) -> &Storage {
        &self.db.storage
    }
    /// The role must not be dropped meanwhile (shdepLockAndCheckObject())
    fn uses(&self, role: u32) -> PgResult<()> {
        if role >= crate::pgcat::FIRST_NORMAL_OID {
            self.storage().mark_ddl_use(self.txn, role)?;
        }
        Ok(())
    }
    fn catalog(&self) -> PgResult<std::sync::Arc<Catalog>> {
        self.db.catalog(self.txn, self.info)
    }

    fn create_role(&self, cat: &Catalog, user: bool, name: &str, options: &[(RoleOption, Loc)]) -> PgResult<ExecResult> {
        use RoleFlag as F;
        let (sec, me) = (&cat.sec, self.info.me.role);
        let mut r = ExecResult::command("CREATE ROLE");
        check_line(name)?;
        let o = Options::read(options, &mut r)?;
        let own = sec.role(me);
        let has = |f: fn(&Role) -> bool| sec.is_superuser(me) || own.is_some_and(f);
        let on = |f| o.flag(f) == Some(true);
        if !sec.is_superuser(me) {
            if !has(|r| r.createrole) {
                return Err(refused("create role", only("CREATEROLE", "create roles.")));
            }
            for (f, word, ok) in [
                (F::Superuser, "SUPERUSER", false),
                (F::CreateDb, "CREATEDB", has(|r| r.createdb)),
                (F::Replication, "REPLICATION", has(|r| r.replication)),
                (F::BypassRls, "BYPASSRLS", has(|r| r.bypassrls)),
            ] {
                if on(f) && !ok {
                    return Err(refused("create role", only(word, &format!("create roles with the {word} attribute."))));
                }
            }
        }
        check_new_name(sec, name)?;
        // one at a time, or there could be two of the same name
        self.storage().mark_ddl(self.txn, 1260)?;
        let mut role = Role::new(self.storage().alloc_oid(), name);
        role.login = user;
        self.apply(cat, &o, &mut role, &mut r)?;
        write_role(self.storage(), self.txn, &role)?;
        let plain = Grant { admin: None, inherit: None, set: None };
        let this = [RoleSpec { role: RoleRef::Name(name.to_string()), shown: "", loc: Loc::NONE }];
        for old in o.in_roles.into_iter().flatten() {
            let cat = self.catalog()?;
            let old = role_of(&cat, self.info, old)?;
            self.check_membership(&cat, old, true)?;
            self.add_members(&cat, old, &this, None, &plain, &mut r)?;
        }
        if !sec.is_superuser(me) {
            // the creator can administer it
            let mine = [RoleSpec { role: RoleRef::Current, shown: "CURRENT_ROLE", loc: Loc::NONE }];
            let own = Grant { admin: Some(true), inherit: Some(false), set: Some(false) };
            self.add_members_as(BOOTSTRAP, &*self.catalog()?, &role, &mine, Some(BOOTSTRAP), &own, &mut r)?;
            let extra = self.info.settings.get("createrole_self_grant").map(|s| s.to_lowercase()).unwrap_or_default();
            let words: Vec<&str> = extra.split(',').map(str::trim).filter(|w| !w.is_empty()).collect();
            if !words.is_empty() {
                let g = Grant { admin: Some(false), inherit: Some(words.contains(&"inherit")), set: Some(words.contains(&"set")) };
                self.add_members(&*self.catalog()?, &role, &mine, Some(me), &g, &mut r)?;
            }
        }
        if let Some(m) = o.members {
            self.add_members(&*self.catalog()?, &role, m, None, &plain, &mut r)?;
        }
        if let Some(m) = o.admins {
            self.add_members(&*self.catalog()?, &role, m, None, &Grant { admin: Some(true), ..plain }, &mut r)?;
        }
        Ok(r)
    }

    /// What the options change of a role
    fn apply(&self, cat: &Catalog, o: &Options, role: &mut Role, r: &mut ExecResult) -> PgResult<()> {
        for (f, on) in &o.flags {
            *match f {
                RoleFlag::Superuser => &mut role.superuser,
                RoleFlag::Inherit => &mut role.inherit,
                RoleFlag::CreateRole => &mut role.createrole,
                RoleFlag::CreateDb => &mut role.createdb,
                RoleFlag::Login => &mut role.login,
                RoleFlag::Replication => &mut role.replication,
                RoleFlag::BypassRls => &mut role.bypassrls,
            } = *on;
        }
        if let Some(n) = o.limit {
            role.limit = n;
        }
        if let Some(s) = o.until {
            role.valid_until = valid_until(cat, self.info, s)?;
        }
        if let Some(p) = &o.password {
            role.password = match p {
                Some(p) => password(self.info, &role.name, p, r)?,
                None => None,
            };
        }
        Ok(())
    }

    fn alter_role(&self, cat: &Catalog, spec: &RoleSpec, options: &[(RoleOption, Loc)], add: Option<bool>) -> PgResult<ExecResult> {
        use RoleFlag as F;
        let (sec, me) = (&cat.sec, self.info.me.role);
        let mut r = ExecResult::command("ALTER ROLE");
        check_not_reserved(spec)?;
        let o = Options::read(options, &mut r)?;
        if o.members.is_some() && add.is_none() {
            return pg_err!(code::INTERNAL_ERROR, "option \"rolemembers\" not recognized");
        }
        let role = role_of(cat, self.info, spec)?;
        let what = "alter role";
        let boss = sec.is_superuser(me);
        if !boss && role.superuser {
            return Err(refused(what, only("SUPERUSER", "alter roles with the SUPERUSER attribute.")));
        }
        if !boss && o.flag(F::Superuser).is_some() {
            return Err(refused(what, only("SUPERUSER", "change the SUPERUSER attribute.")));
        }
        let own = sec.role(me);
        let has = |f: fn(&Role) -> bool| boss || own.is_some_and(f);
        if !has(|r| r.createrole) || !sec.is_admin(me, role.oid) {
            if !o.flags.is_empty() || o.limit.is_some() || o.until.is_some() {
                return Err(refused(what, format!("Only roles with the CREATEROLE attribute and the ADMIN option on role \"{}\" may alter this role.", role.name)));
            }
            if o.password.is_some() && role.oid != me {
                return Err(refused(what, "To change another role's password, the current user must have the CREATEROLE attribute and the ADMIN option on the role.".into()));
            }
        } else if !boss {
            for (f, word, ok) in [(F::CreateDb, "CREATEDB", has(|r| r.createdb)), (F::Replication, "REPLICATION", has(|r| r.replication)), (F::BypassRls, "BYPASSRLS", has(|r| r.bypassrls))] {
                if o.flag(f).is_some() && !ok {
                    return Err(refused(what, only(word, &format!("change the {word} attribute."))));
                }
            }
        }
        if o.members.is_some() && !sec.has_admin_privs(me, role.oid) {
            return Err(refused(what, format!("Only roles with the ADMIN option on role \"{}\" may add or drop members.", role.name)));
        }
        if o.flag(F::Superuser) == Some(false) && role.oid == BOOTSTRAP {
            return Err(PgError::new(code::FEATURE_NOT_SUPPORTED, "permission denied to alter role").with_detail("The bootstrap superuser must have the SUPERUSER attribute."));
        }
        let mut new = role.clone();
        self.apply(cat, &o, &mut new, &mut r)?;
        self.storage().mark_ddl(self.txn, role.oid)?;
        write_role(self.storage(), self.txn, &new)?;
        if let (Some(m), Some(add)) = (o.members, add) {
            let cat = self.catalog()?;
            let plain = Grant { admin: None, inherit: None, set: None };
            if add {
                self.add_members(&cat, &new, m, None, &plain, &mut r)?;
            } else {
                self.remove_members(&cat, &new, m, None, &plain, false, &mut r)?;
            }
        }
        Ok(r)
    }

    fn rename_role(&self, cat: &Catalog, from: &str, to: &str) -> PgResult<ExecResult> {
        let (sec, me) = (&cat.sec, self.info.me);
        let mut r = ExecResult::command("ALTER ROLE");
        check_line(to)?;
        let role = sec.role_named(from).ok_or_else(|| missing_role(from))?;
        if role.oid == me.session {
            return pg_err!(code::FEATURE_NOT_SUPPORTED, "session user cannot be renamed");
        }
        if role.oid == me.outer {
            return pg_err!(code::FEATURE_NOT_SUPPORTED, "current user cannot be renamed");
        }
        if from.starts_with("pg_") {
            return Err(reserved(from).with_detail("Role names starting with \"pg_\" are reserved."));
        }
        check_new_name(sec, to)?;
        if role.superuser && !sec.is_superuser(me.role) {
            return Err(refused("rename role", only("SUPERUSER", "rename roles with the SUPERUSER attribute.")));
        }
        if !role.superuser && (!self.createrole(sec) || !sec.is_admin(me.role, role.oid)) {
            return Err(refused("rename role", format!("Only roles with the CREATEROLE attribute and the ADMIN option on role \"{from}\" may rename this role.")));
        }
        let mut new = Role { name: to.to_string(), ..role.clone() };
        if new.password.as_ref().is_some_and(|p| p.starts_with("md5")) {
            new.password = None;
            r.notices.push(("NOTICE", "MD5 password cleared because of role rename".into()));
        }
        self.storage().mark_ddl(self.txn, 1260)?;
        self.storage().mark_ddl(self.txn, role.oid)?;
        write_role(self.storage(), self.txn, &new)?;
        Ok(r)
    }

    /// have_createrole_privilege()
    fn createrole(&self, sec: &Security) -> bool {
        sec.is_superuser(self.info.me.role) || sec.role(self.info.me.role).is_some_and(|r| r.createrole)
    }

    fn drop_role(&self, cat: &Catalog, list: &[RoleSpec], if_exists: bool) -> PgResult<ExecResult> {
        let (sec, me) = (&cat.sec, self.info.me);
        let mut r = ExecResult::command("DROP ROLE");
        if !self.createrole(sec) {
            return Err(refused("drop role", "Only roles with the CREATEROLE attribute and the ADMIN option on the target roles may drop roles.".into()));
        }
        let mut gone: Vec<&Role> = Vec::new();
        for s in list {
            let RoleRef::Name(name) = &s.role else { return pg_err!(code::INVALID_PARAMETER_VALUE, "cannot use special role specifier in DROP ROLE") };
            let Some(role) = sec.role_named(name) else {
                if !if_exists {
                    return Err(missing_role(name));
                }
                r.notices.push(("NOTICE", format!("role \"{name}\" does not exist, skipping")));
                continue;
            };
            if role.oid == me.role || role.oid == me.outer {
                return pg_err!(code::OBJECT_IN_USE, "current user cannot be dropped");
            }
            if role.oid == me.session {
                return pg_err!(code::OBJECT_IN_USE, "session user cannot be dropped");
            }
            if role.superuser && !sec.is_superuser(me.role) {
                return Err(refused("drop role", only("SUPERUSER", "drop roles with the SUPERUSER attribute.")));
            }
            if !sec.is_admin(me.role, role.oid) {
                return Err(refused("drop role", format!("Only roles with the CREATEROLE attribute and the ADMIN option on role \"{name}\" may drop this role.")));
            }
            if !gone.iter().any(|g| g.oid == role.oid) {
                gone.push(role);
            }
        }
        // the grants of and to these roles go first
        let of = |m: &Member| gone.iter().any(|g| g.oid == m.role || g.oid == m.member);
        for g in &gone {
            self.storage().mark_ddl(self.txn, g.oid)?;
        }
        let all: Vec<u32> = gone.iter().map(|g| g.oid).collect();
        let cat = &crate::large::with_rights(cat, crate::large::of_roles(self.storage(), self.txn, &all)?);
        let mut left = (*cat.sec).clone();
        left.members.retain(|m| !of(m));
        for g in gone.iter() {
            if g.oid < crate::pgcat::FIRST_NORMAL_OID {
                return pg_err!(code::DEPENDENT_OBJECTS_STILL_EXIST, "cannot drop role {} because it is required by the database system", &g.name);
            }
            let used = dependents(cat, &left, g.oid);
            if !used.is_empty() {
                return Err(PgError::new(code::DEPENDENT_OBJECTS_STILL_EXIST, format!("role \"{}\" cannot be dropped because some objects depend on it", g.name)).with_detail(crate::engine::first_hundred(used)));
            }
        }
        for m in sec.members.iter().filter(|m| of(m)) {
            remove_member(self.storage(), self.txn, m)?;
        }
        for g in &gone {
            put(self.storage(), self.txn, &format!("role {}", g.oid), g.oid, "role", None)?;
            for s in sec.settings.iter().filter(|s| s.role == g.oid) {
                write_setting(self.storage(), self.txn, &Setting { config: vec![], ..s.clone() })?;
            }
        }
        Ok(r)
    }

    /// AlterRoleSet() and AlterDatabaseSet()
    fn alter_setting(&self, cat: &Catalog, role: Option<&RoleSpec>, database: Option<&String>, set: &RoleSetting) -> PgResult<ExecResult> {
        let (sec, me) = (&cat.sec, self.info.me.role);
        let mut role_oid = 0;
        let mut target = None;
        if let Some(spec) = role {
            check_not_reserved(spec)?;
            let r = role_of(cat, self.info, spec)?;
            if r.superuser {
                if !sec.is_superuser(me) {
                    return Err(refused("alter role", only("SUPERUSER", "alter roles with the SUPERUSER attribute.")));
                }
            } else if (!self.createrole(sec) || !sec.is_admin(me, r.oid)) && r.oid != me {
                return Err(refused("alter role", format!("Only roles with the CREATEROLE attribute and the ADMIN option on role \"{}\" may alter this role.", r.name)));
            }
            role_oid = r.oid;
            target = Some(r);
        }
        if let Some(d) = database {
            self.database(d)?;
            if role.is_none() && !sec.owns(me, CLASS_DATABASE, crate::syscat::DATABASE_OID) {
                return Err(not_owner(Kind::Database, d));
            }
        }
        if role.is_none() && database.is_none() && !sec.is_superuser(me) {
            return Err(PgError::new(code::INSUFFICIENT_PRIVILEGE, "permission denied to alter setting").with_detail("Only roles with the SUPERUSER attribute may alter settings globally."));
        }
        if let RoleSetting::Set(n, _) | RoleSetting::Reset(n) = set {
            crate::guc_names::check_permission(n, sec, me)?;
        }
        let change = |config: &mut Vec<(String, String)>| -> PgResult<()> {
            match set {
                RoleSetting::ResetAll => config.clear(),
                RoleSetting::Reset(n) => config.retain(|c| !c.0.eq_ignore_ascii_case(n)),
                RoleSetting::Set(n, v) => {
                    let n = canonical(n);
                    let v = crate::engine::check_setting(&n.to_lowercase(), v)?;
                    match config.iter_mut().find(|c| c.0 == n) {
                        Some(c) => c.1 = v,
                        None => config.push((n, v)),
                    }
                }
            }
            Ok(())
        };
        let tag = if role.is_none() && database.is_some() { "ALTER DATABASE" } else { "ALTER ROLE" };
        if let (Some(r), None) = (target, database) {
            let mut new = r.clone();
            change(&mut new.config)?;
            write_role(self.storage(), self.txn, &new)?;
        } else {
            let db = if database.is_some() { crate::syscat::DATABASE_OID } else { 0 };
            let mut s = sec.settings.iter().find(|s| s.database == db && s.role == role_oid).cloned().unwrap_or(Setting { database: db, role: role_oid, config: vec![] });
            change(&mut s.config)?;
            write_setting(self.storage(), self.txn, &s)?;
        }
        Ok(ExecResult::command(tag))
    }

    fn database(&self, name: &str) -> PgResult<()> {
        if name == self.info.database { Ok(()) } else { pg_err!("3D000", "database \"{name}\" does not exist") }
    }

    // ------------------------------------------------------------------
    // GRANT role
    // ------------------------------------------------------------------

    fn grant_role(&self, cat: &Catalog, s: &Statement) -> PgResult<ExecResult> {
        let Statement::GrantRole { grant, roles, grantees, options, grantor, cascade } = s else { unreachable!() };
        let mut r = ExecResult::command(if *grant { "GRANT ROLE" } else { "REVOKE ROLE" });
        let mut g = Grant { admin: None, inherit: None, set: None };
        for (name, value, loc) in options {
            let place = match name.as_str() {
                "admin" => &mut g.admin,
                "inherit" => &mut g.inherit,
                "set" => &mut g.set,
                _ => return Err(errpos(PgError::new(code::SYNTAX_ERROR, format!("unrecognized role option \"{name}\"")), loc.get())),
            };
            *place = Some(value == "true");
        }
        let grantor = match grantor {
            Some(g) => Some(role_oid(cat, self.info, g)?),
            None => None,
        };
        let members = oids(cat, self.info, grantees)?;
        let _ = members;
        for p in roles {
            let Some(name) = p.name.as_ref().filter(|_| p.columns.is_empty()) else {
                return pg_err!(code::INVALID_GRANT_OPERATION, "column names cannot be included in GRANT/REVOKE ROLE");
            };
            let cat = self.catalog()?;
            let role = cat.sec.role_named(name).ok_or_else(|| missing_role(name))?;
            self.check_membership(&cat, role, *grant)?;
            if *grant {
                self.add_members(&cat, role, grantees, grantor, &g, &mut r)?;
            } else {
                self.remove_members(&cat, role, grantees, grantor, &g, *cascade, &mut r)?;
            }
        }
        Ok(r)
    }

    /// check_role_membership_authorization()
    fn check_membership(&self, cat: &Catalog, role: &Role, grant: bool) -> PgResult<()> {
        let (sec, me) = (&cat.sec, self.info.me.role);
        if grant && role.oid == DATABASE_OWNER {
            return pg_err!(code::FEATURE_NOT_SUPPORTED, "role \"{}\" cannot have explicit members", role.name);
        }
        let verb = if grant { "grant" } else { "revoke" };
        let what = format!("{verb} role \"{}\"", role.name);
        if role.superuser {
            if !sec.is_superuser(me) {
                return Err(refused(&what, only("SUPERUSER", &format!("{verb} roles with the SUPERUSER attribute."))));
            }
        } else if !sec.has_admin_privs(me, role.oid) {
            return Err(refused(&what, format!("Only roles with the ADMIN option on role \"{}\" may {verb} this role.", role.name)));
        }
        Ok(())
    }

    /// check_role_grantor()
    fn grantor(&self, cat: &Catalog, me: u32, role: &Role, by: Option<u32>, grant: bool) -> PgResult<u32> {
        let sec = &cat.sec;
        let Some(g) = by else {
            if sec.is_superuser(me) {
                return Ok(BOOTSTRAP);
            }
            return sec.best_admin(me, role.oid).ok_or_else(|| PgError::new(code::INTERNAL_ERROR, "no possible grantors"));
        };
        let name = sec.role_name(g);
        if grant {
            if !sec.has_privs_of(me, g) {
                return Err(refused(&format!("grant privileges as role \"{name}\""), format!("Only roles with privileges of role \"{name}\" may grant privileges as this role.")));
            }
            if g != BOOTSTRAP && sec.best_admin(g, role.oid) != Some(g) {
                return Err(refused(&format!("grant privileges as role \"{name}\""), format!("The grantor must have the ADMIN option on role \"{}\".", role.name)));
            }
        } else if !sec.has_privs_of(me, g) {
            return Err(refused(&format!("revoke privileges granted by role \"{name}\""), format!("Only roles with privileges of role \"{name}\" may revoke privileges granted by this role.")));
        }
        Ok(g)
    }

    /// AddRoleMems()
    fn add_members(&self, cat: &Catalog, role: &Role, members: &[RoleSpec], by: Option<u32>, g: &Grant, r: &mut ExecResult) -> PgResult<()> {
        self.add_members_as(self.info.me.role, cat, role, members, by, g, r)
    }

    #[allow(clippy::too_many_arguments)]
    fn add_members_as(&self, me: u32, cat: &Catalog, role: &Role, members: &[RoleSpec], by: Option<u32>, g: &Grant, r: &mut ExecResult) -> PgResult<()> {
        let sec = &cat.sec;
        let ids = oids(cat, self.info, members)?;
        let grantor = self.grantor(cat, me, role, by, true)?;
        self.storage().mark_ddl_shared(self.txn, role.oid)?;
        ids.iter().filter(|i| **i != role.oid).try_for_each(|i| self.uses(*i))?;
        for (id, spec) in ids.iter().zip(members) {
            if *id == DATABASE_OWNER {
                return pg_err!(code::FEATURE_NOT_SUPPORTED, "role \"{}\" cannot be a member of any role", spec_name(cat, self.info, spec));
            }
            if sec.is_member_nosuper(role.oid, *id) {
                return pg_err!(code::INVALID_GRANT_OPERATION, "role \"{}\" is a member of role \"{}\"", role.name, spec_name(cat, self.info, spec));
            }
        }
        let mut list: Vec<Member> = sec.members.iter().filter(|m| m.role == role.oid).cloned().collect();
        if g.admin == Some(true) && grantor != BOOTSTRAP {
            let mut plan = Revoke::new(&list);
            for id in &ids {
                if *id == BOOTSTRAP {
                    return pg_err!(code::INVALID_GRANT_OPERATION, "{CIRCULAR}");
                }
                plan.member(*id)?;
            }
            if !list.iter().zip(&plan.actions).any(|(m, a)| *a == Action::None && m.member == grantor && m.admin) {
                return pg_err!(code::INVALID_GRANT_OPERATION, "{CIRCULAR}");
            }
        }
        for (id, spec) in ids.iter().zip(members) {
            if let Some(m) = list.iter_mut().find(|m| m.member == *id && m.grantor == grantor) {
                let new = Member { admin: g.admin.unwrap_or(m.admin), inherit: g.inherit.unwrap_or(m.inherit), set: g.set.unwrap_or(m.set), ..m.clone() };
                if new == *m {
                    r.notices.push(("NOTICE", format!("role \"{}\" has already been granted membership in role \"{}\" by role \"{}\"", spec_name(cat, self.info, spec), role.name, sec.role_name(grantor))));
                    continue;
                }
                write_member(self.storage(), self.txn, &new)?;
                *m = new;
            } else {
                let inherit = g.inherit.unwrap_or_else(|| sec.role(*id).is_none_or(|r| r.inherit));
                let m = Member { oid: self.storage().alloc_oid(), role: role.oid, member: *id, grantor, admin: g.admin.unwrap_or(false), inherit, set: g.set.unwrap_or(true) };
                write_member(self.storage(), self.txn, &m)?;
                list.push(m);
            }
        }
        Ok(())
    }

    /// DelRoleMems()
    #[allow(clippy::too_many_arguments)]
    fn remove_members(&self, cat: &Catalog, role: &Role, members: &[RoleSpec], by: Option<u32>, g: &Grant, cascade: bool, r: &mut ExecResult) -> PgResult<()> {
        let sec = &cat.sec;
        let ids = oids(cat, self.info, members)?;
        let grantor = self.grantor(cat, self.info.me.role, role, by, false)?;
        self.storage().mark_ddl_shared(self.txn, role.oid)?;
        let list: Vec<Member> = sec.members.iter().filter(|m| m.role == role.oid).cloned().collect();
        let mut plan = Revoke::new(&list);
        for (id, spec) in ids.iter().zip(members) {
            let Some(k) = list.iter().position(|m| m.member == *id && m.grantor == grantor) else {
                r.notices.push(("WARNING", format!("role \"{}\" has not been granted membership in role \"{}\" by role \"{}\"", spec_name(cat, self.info, spec), role.name, sec.role_name(grantor))));
                continue;
            };
            if g.inherit.is_some() {
                plan.actions[k] = Action::NoInherit;
            } else if g.set.is_some() {
                plan.actions[k] = Action::NoSet;
            } else {
                plan.recurse(k, g.admin.is_some(), cascade)?;
            }
        }
        for (m, a) in list.iter().zip(&plan.actions) {
            let mut new = m.clone();
            match a {
                Action::None => continue,
                Action::Delete => {
                    remove_member(self.storage(), self.txn, m)?;
                    continue;
                }
                Action::NoAdmin => new.admin = false,
                Action::NoInherit => new.inherit = false,
                Action::NoSet => new.set = false,
            }
            write_member(self.storage(), self.txn, &new)?;
        }
        Ok(())
    }

    // ------------------------------------------------------------------
    // GRANT on objects
    // ------------------------------------------------------------------

    fn grant(&self, cat: &Catalog, g: &GrantStmt) -> PgResult<ExecResult> {
        let mut r = ExecResult::command(if g.grant { "GRANT" } else { "REVOKE" });
        let with_large;
        let cat = match &g.target {
            GrantTarget::Names(l) if g.kind == Kind::LargeObject => {
                // objectNamesToOids()
                let oids = l.iter().map(|n| crate::adt::basic::oidin(n)).collect::<PgResult<Vec<u32>>>()?;
                with_large = crate::large::with_rights(cat, crate::large::named(self.storage(), self.txn, &oids)?);
                &with_large
            }
            _ => cat,
        };
        let objects = objects(cat, self.info, g)?;
        let grantees = grantee_oids(cat, self.info, &g.grantees)?;
        grantees.iter().try_for_each(|r| self.uses(*r))?;
        let (privs, columns) = privileges(g)?;
        let by = match &g.grantor {
            Some(b) => Some(role_oid(cat, self.info, b)?),
            None => None,
        };
        let mut done = Vec::new();
        for o in objects {
            if done.contains(&(o.class, o.oid)) {
                continue;
            }
            done.push((o.class, o.oid));
            if o.class != crate::large::CLASS {
                self.storage().mark_ddl_use(self.txn, o.oid)?;
            }
            let give = Give { grant: g.grant, option: g.grant_option, cascade: g.cascade, grantees: &grantees, by, all: g.privileges.is_none() };
            let rights = self.change(cat, &o, g.kind, privs, &columns, &give, &mut r)?;
            write_rights(self.storage(), self.txn, &cat.sec, o.class, o.oid, &rights)?;
        }
        Ok(r)
    }

    /// ExecGrant_Relation(), ExecGrant_Attribute() and ExecGrant_common()
    #[allow(clippy::too_many_arguments)]
    fn change(&self, cat: &Catalog, o: &Target, kind: Kind, privs: AclMode, columns: &[&AccessPriv], g: &Give, r: &mut ExecResult) -> PgResult<Rights> {
        let (sec, me) = (&cat.sec, self.info.me.role);
        let owner = sec.owner(o.class, o.oid);
        let mut rights = Rights { owner, acl: sec.stored(o.class, o.oid), columns: sec.rights.get(&(o.class, o.oid)).map(|r| r.columns.clone()).unwrap_or_default() };
        let warn = |r: &mut ExecResult, m: String| r.notices.push(("WARNING", m));
        let mut this = if g.all && privs == 0 { o.kind.all() } else { privs };
        if o.class == CLASS_REL && kind == Kind::Table {
            if o.kind == Kind::Sequence {
                if this & !Kind::Sequence.all() != 0 {
                    warn(r, format!("sequence \"{}\" only supports USAGE, SELECT, and UPDATE privileges", o.name));
                    this &= Kind::Sequence.all();
                }
            } else if this & !Kind::Table.all() != 0 {
                return pg_err!(code::INVALID_GRANT_OPERATION, "invalid privilege type USAGE for table");
            }
        }
        // REVOKE of a privilege on the table takes it from the columns too
        // by attnum
        let number = |name: &str| o.columns.iter().position(|x| x == name).map(|k| k as i32 + 1).or_else(|| if o.system { SYSTEM_COLUMNS.iter().position(|x| *x == name).map(|k| -(k as i32) - 1) } else { None });
        let mut by_column: BTreeMap<i32, AclMode> = BTreeMap::new();
        if o.class == CLASS_REL && !g.grant && this & Kind::Column.all() != 0 {
            let first = if o.system { -(SYSTEM_COLUMNS.len() as i32) } else { 1 };
            for k in (first..=o.columns.len() as i32).filter(|k| *k != 0) {
                by_column.insert(k, this & Kind::Column.all());
            }
        }
        let old = sec.acl(o.kind, o.class, o.oid);
        // restrict_and_check_grant()
        let restrict = |acl: &Acl, available: AclMode, grantor: u32, privs: AclMode, all: bool, kind: Kind, column: Option<&str>, r: &mut ExecResult| -> PgResult<AclMode> {
            if available == 0 {
                let whole = kind.all() | kind.all() << 32;
                let any = match column {
                    Some(c) => sec.object_mask(o.kind, o.class, o.oid, grantor, whole, false) | sec.mask(rights_of(sec, o, c).unwrap_or(&vec![]), grantor, owner, whole, false),
                    None => sec.object_mask(kind, o.class, o.oid, grantor, whole, false),
                };
                let _ = acl;
                if any == 0 {
                    return Err(match column {
                        Some(c) => PgError::new(code::INSUFFICIENT_PRIVILEGE, format!("permission denied for column \"{c}\" of relation \"{}\"", o.name)),
                        None => denied(o.shown, &o.name),
                    });
                }
            }
            let mine = privs & available;
            let (none, some) = if g.grant { ("no privileges were granted", "not all privileges were granted") } else { ("no privileges could be revoked", "not all privileges could be revoked") };
            let of = column.map_or_else(|| format!("\"{}\"", o.name), |c| format!("column \"{c}\" of relation \"{}\"", o.name));
            if mine == 0 {
                r.notices.push(("WARNING", format!("{none} for {of}")));
            } else if !all && mine != privs {
                r.notices.push(("WARNING", format!("{some} for {of}")));
            }
            Ok(mine)
        };
        if this != 0 {
            let (grantor, available) = sec.best_grantor(me, g.by, this, &old, owner)?;
            let p = restrict(&old, available, grantor, this, g.all, o.kind, None, r)?;
            rights.acl = Some(sec.merge(old.clone(), g.grant, g.option, g.cascade, g.grantees, p, grantor, owner)?);
        }
        for c in columns {
            let mut p = match &c.name {
                None => Kind::Column.all(),
                Some(n) => privilege(n).ok_or_else(|| PgError::new(code::SYNTAX_ERROR, format!("unrecognized privilege type \"{n}\"")))?,
            };
            if p & !Kind::Column.all() != 0 {
                return pg_err!(code::INVALID_GRANT_OPERATION, "invalid privilege type {} for column", privilege_name(p));
            }
            if o.kind == Kind::Sequence && p & !SELECT != 0 {
                warn(r, format!("sequence \"{}\" only supports SELECT column privileges", o.name));
                p &= SELECT;
            }
            for name in &c.columns {
                let Some(k) = number(name) else {
                    return pg_err!(code::UNDEFINED_COLUMN, "column \"{name}\" of relation \"{}\" does not exist", o.name);
                };
                *by_column.entry(k).or_default() |= p;
            }
        }
        for (k, p) in by_column.into_iter().filter(|x| x.1 != 0) {
            let name = &if k > 0 { o.columns[k as usize - 1].clone() } else { SYSTEM_COLUMNS[-k as usize - 1].to_string() };
            let before = rights.columns.get(name).cloned().unwrap_or_default();
            let merged: Acl = old.iter().chain(&before).copied().collect();
            let (grantor, available) = sec.best_grantor(me, g.by, p, &merged, owner)?;
            let mine = restrict(&merged, available, grantor, p, p == Kind::Column.all(), Kind::Column, Some(name), r)?;
            let new = sec.merge(before, g.grant, g.option, g.cascade, g.grantees, mine, grantor, owner)?;
            if new.is_empty() {
                rights.columns.remove(name);
            } else {
                rights.columns.insert(name.clone(), new);
            }
        }
        Ok(rights)
    }

    /// ExecAlterDefaultPrivilegesStmt()
    fn default_privileges(&self, cat: &Catalog, roles: &[RoleSpec], schemas: &[String], g: &GrantStmt) -> PgResult<ExecResult> {
        let grantees = grantee_oids(cat, self.info, &g.grantees)?;
        grantees.iter().try_for_each(|r| self.uses(*r))?;
        let me = self.info.me.role;
        let (privs, _) = privileges(g)?;
        if g.privileges.iter().flatten().any(|p| !p.columns.is_empty()) {
            return pg_err!(code::INVALID_GRANT_OPERATION, "default privileges cannot be set for columns");
        }
        let roles = if roles.is_empty() { vec![me] } else { oids(cat, self.info, roles)? };
        for role in roles {
            self.uses(role)?;
            if role != me && !cat.sec.has_privs_of(me, role) {
                return pg_err!(code::INSUFFICIENT_PRIVILEGE, "permission denied to change default privileges");
            }
            let mut where_ = Vec::new();
            for s in schemas {
                where_.push(schema_oid(cat, s)?);
            }
            if where_.is_empty() {
                where_.push(0);
            }
            for s in where_ {
                if s != 0 && matches!(g.kind, Kind::Schema | Kind::LargeObject) {
                    return pg_err!(code::INVALID_GRANT_OPERATION, "cannot use IN SCHEMA clause when using GRANT/REVOKE ON {}", if g.kind == Kind::Schema { "SCHEMAS" } else { "LARGE OBJECTS" });
                }
                let give = Give { grant: g.grant, option: g.grant_option, cascade: g.cascade, grantees: &grantees, by: None, all: g.privileges.is_none() };
                self.set_default(&*self.catalog()?, role, s, g.kind, privs, &give)?;
            }
        }
        Ok(ExecResult::command("ALTER DEFAULT PRIVILEGES"))
    }

    /// SetDefaultACL()
    fn set_default(&self, cat: &Catalog, role: u32, schema: u32, kind: Kind, privs: AclMode, g: &Give) -> PgResult<()> {
        let sec = &cat.sec;
        let letter = match kind {
            Kind::Table => 'r',
            Kind::Sequence => 'S',
            Kind::Type => 'T',
            Kind::Schema => 'n',
            Kind::LargeObject => 'L',
            _ => 'f',
        };
        let default = if schema == 0 { default_acl(kind, role) } else { vec![] };
        let privs = if g.all && privs == 0 { kind.all() } else { privs };
        let old = sec.defaults.iter().find(|d| d.role == role && d.schema == schema && d.kind == letter);
        let acl = old.map_or_else(|| default.clone(), |d| d.acl.clone());
        let new = sorted(sec.merge(acl, g.grant, g.option, g.cascade, g.grantees, privs, role, role)?);
        let gone = same(&new, &default);
        if gone && old.is_none() {
            return Ok(());
        }
        let oid = old.map_or_else(|| self.storage().alloc_oid(), |d| d.oid);
        write_defaults(self.storage(), self.txn, &Defaults { oid, role, schema, kind: letter, acl: new }, gone)
    }

    // ------------------------------------------------------------------
    // Owners
    // ------------------------------------------------------------------

    /// An object gets another owner; the sequences of a table go with it
    fn change_owner(&self, cat: &Catalog, class: u32, oid: u32, to: u32) -> PgResult<()> {
        let sec = &cat.sec;
        let from = sec.owner(class, oid);
        if from != to {
            self.uses(to)?;
            let old = sec.rights.get(&(class, oid));
            let columns = old.map(|r| r.columns.iter().map(|(c, a)| (c.clone(), new_owner(a, from, to))).collect()).unwrap_or_default();
            let r = Rights { owner: to, acl: sec.stored(class, oid).map(|a| new_owner(&a, from, to)), columns };
            write_rights(self.storage(), self.txn, sec, class, oid, &r)?;
        }
        if class == CLASS_REL {
            for s in cat.sequences.values().filter(|s| s.owner.as_ref().is_some_and(|o| o.table_oid == oid)) {
                self.change_owner(cat, class, s.oid, to)?;
            }
        }
        Ok(())
    }

    fn reassign_owned(&self, cat: &Catalog, roles: &[RoleSpec], to: &RoleSpec) -> PgResult<ExecResult> {
        let ids = oids(cat, self.info, roles)?;
        let cat = &crate::large::with_rights(cat, crate::large::of_roles(self.storage(), self.txn, &ids)?);
        let (sec, me) = (&cat.sec, self.info.me.role);
        for r in &ids {
            if !sec.has_privs_of(me, *r) {
                return Err(refused("reassign objects", format!("Only roles with privileges of role \"{}\" may reassign objects owned by it.", sec.role_name(*r))));
            }
        }
        let new = role_oid(cat, self.info, to)?;
        sec.check_can_set_role(me, new)?;
        for r in &ids {
            if *r < crate::pgcat::FIRST_NORMAL_OID {
                return pg_err!(code::DEPENDENT_OBJECTS_STILL_EXIST, "cannot reassign ownership of objects owned by role {} because they are required by the database system", &sec.role_name(*r));
            }
            let mut mine: Vec<(u32, u32)> = sec.rights.iter().filter(|x| x.1.owner == *r).map(|x| *x.0).collect();
            mine.sort_unstable();
            for (class, oid) in mine {
                if class == CLASS_DATABASE && !sec.is_superuser(me) && !sec.role(me).is_some_and(|r| r.createdb) {
                    return pg_err!(code::INSUFFICIENT_PRIVILEGE, "permission denied to change owner of database");
                }
                self.change_owner(cat, class, oid, new)?;
            }
        }
        Ok(ExecResult::command("REASSIGN OWNED"))
    }

    fn drop_owned(&self, cat: &Catalog, roles: &[RoleSpec], cascade: bool, ri: &mut crate::ri::RiState) -> PgResult<ExecResult> {
        let mut r = ExecResult::command("DROP OWNED");
        let me = self.info.me.role;
        let ids = oids(cat, self.info, roles)?;
        for x in &ids {
            if !cat.sec.has_privs_of(me, *x) {
                return Err(refused("drop objects", format!("Only roles with privileges of role \"{}\" may drop objects owned by it.", cat.sec.role_name(*x))));
            }
            if *x < crate::pgcat::FIRST_NORMAL_OID {
                return pg_err!(code::DEPENDENT_OBJECTS_STILL_EXIST, "cannot drop objects owned by role {} because they are required by the database system", &cat.sec.role_name(*x));
            }
        }
        for role in &ids {
            let cat = crate::large::with_rights(&*self.catalog()?, crate::large::of_roles(self.storage(), self.txn, &[*role])?);
            let sec = &cat.sec;
            // RemoveRoleFromObjectACL()
            let has = |a: &Acl| a.iter().any(|i| i.grantee == *role || i.grantor == *role);
            let mut granted: Vec<(u32, u32)> = sec.rights.iter().filter(|(_, r)| r.owner != *role && (r.acl.as_ref().is_some_and(has) || r.columns.values().any(has))).map(|x| *x.0).collect();
            granted.sort_unstable();
            let give = Give { grant: false, option: false, cascade: true, grantees: &[*role], by: None, all: true };
            for (class, oid) in granted {
                let Some(o) = target(&cat, class, oid) else { continue };
                let kind = if class == CLASS_REL { Kind::Table } else { o.kind };
                let rights = self.change(&cat, &o, kind, 0, &[], &give, &mut r)?;
                write_rights(self.storage(), self.txn, sec, class, oid, &rights)?;
            }
            for d in &sec.defaults {
                if d.role == *role {
                    write_defaults(self.storage(), self.txn, d, true)?;
                } else if has(&d.acl) {
                    let kind = defaults_kind(d.kind);
                    self.set_default(&cat, d.role, d.schema, kind, 0, &give)?;
                }
            }
            for m in sec.members.iter().filter(|m| m.grantor == *role) {
                remove_member(self.storage(), self.txn, m)?;
            }
        }
        for role in &ids {
            crate::policy::forget_role(self.storage(), self.txn, &*self.catalog()?, self.info, *role, &mut r.notices)?;
        }
        for (oid, m) in crate::large::of_roles(self.storage(), self.txn, &ids)? {
            if ids.contains(&m.owner) {
                crate::large::remove(self.storage(), self.txn, oid)?;
            }
        }
        let cat = self.catalog()?;
        let mut roots = Vec::new();
        use crate::schema::Object as O;
        let mine = |class: u32, oid: u32| cat.sec.rights.get(&(class, oid)).is_some_and(|r| ids.contains(&r.owner));
        roots.extend(cat.schemas.iter().filter(|s| mine(CLASS_SCHEMA, s.1.oid)).map(|s| (s.1.oid, O::Schema(s.0.clone()))));
        roots.extend(cat.tables.values().filter(|t| mine(CLASS_REL, t.oid)).map(|t| (t.oid, O::Table(t.name.clone()))));
        roots.extend(cat.views.values().filter(|t| mine(CLASS_REL, t.oid)).map(|t| (t.oid, O::View(t.name.clone()))));
        roots.extend(cat.sequences.values().filter(|s| s.owner.is_none() && mine(CLASS_REL, s.oid)).map(|t| (t.oid, O::Sequence(t.name.clone()))));
        roots.extend(cat.functions.values().filter(|f| mine(CLASS_PROC, f.oid)).map(|f| (f.oid, O::Function(f.oid))));
        roots.extend(cat.types.list().iter().filter(|t| t.own() && mine(CLASS_TYPE, t.oid)).map(|t| (t.oid, O::Type(t.oid))));
        roots.extend(cat.statexts.iter().filter(|t| mine(CLASS_STATEXT, t.oid)).map(|t| (t.oid, O::Statistics(t.oid))));
        roots.extend(cat.foreign.wrappers.iter().filter(|t| mine(CLASS_WRAPPER, t.oid)).map(|t| (t.oid, O::Wrapper(t.oid))));
        roots.extend(cat.foreign.servers.iter().filter(|t| mine(CLASS_SERVER, t.oid)).map(|t| (t.oid, O::Server(t.oid))));
        roots.extend(cat.foreign.mappings.iter().filter(|t| ids.contains(&t.user)).map(|t| (t.oid, O::Mapping(t.oid))));
        roots.extend(cat.publications.iter().filter(|t| mine(CLASS_PUBLICATION, t.oid)).map(|t| (t.oid, O::Publication(t.oid))));
        roots.extend(cat.tsearch.iter().filter(|t| t.class().owned() && mine(t.class().oid(), t.oid)).map(|t| (t.oid, O::TextSearch(t.class(), t.oid))));
        roots.extend(cat.opclasses.classes.iter().filter(|t| mine(CLASS_OPCLASS, t.oid)).map(|t| (t.oid, O::OpClass(t.oid))));
        roots.extend(cat.opclasses.families.iter().filter(|t| mine(CLASS_OPFAMILY, t.oid)).map(|t| (t.oid, O::OpFamily(t.oid))));
        roots.extend(cat.event_triggers.iter().filter(|t| mine(crate::event_trigger::CLASS, t.oid)).map(|t| (t.oid, O::EventTrigger(t.oid))));
        roots.extend(cat.operators.iter().filter(|t| mine(CLASS_OPERATOR, t.row.oid)).map(|t| (t.row.oid, O::Operator(t.row.oid))));
        // the newest first
        roots.sort_by_key(|r| std::cmp::Reverse(r.0));
        let roots: Vec<O> = roots.into_iter().map(|r| r.1).collect();
        if !roots.is_empty() {
            crate::schema::drop_objects(self.db, self.txn, &cat, self.info, &roots, cascade, ri, &mut r.notices)?;
            // the schemas themselves, which are empty now
            let schemas: Vec<String> = roots.iter().filter_map(|x| if let O::Schema(n) = x { Some(n.clone()) } else { None }).collect();
            crate::schema::drop(self.db, self.txn, &*self.catalog()?, self.info, &schemas, true, true, ri)?;
        }
        Ok(r)
    }
}

/// The options of a grant of membership; None: not mentioned
#[derive(Clone, Copy)]
struct Grant {
    admin: Option<bool>,
    inherit: Option<bool>,
    set: Option<bool>,
}

struct Give<'a> {
    grant: bool,
    option: bool,
    cascade: bool,
    grantees: &'a [u32],
    by: Option<u32>,
    all: bool,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Action {
    None,
    Delete,
    NoAdmin,
    NoInherit,
    NoSet,
}

/// What a REVOKE does to the grants of a role
struct Revoke<'a> {
    list: &'a [Member],
    actions: Vec<Action>,
}

impl<'a> Revoke<'a> {
    fn new(list: &'a [Member]) -> Self {
        Revoke { list, actions: vec![Action::None; list.len()] }
    }
    /// plan_member_revoke()
    fn member(&mut self, id: u32) -> PgResult<()> {
        for k in 0..self.list.len() {
            if self.list[k].member == id {
                self.recurse(k, false, true)?;
            }
        }
        Ok(())
    }
    /// plan_recursive_revoke()
    fn recurse(&mut self, k: usize, admin_only: bool, cascade: bool) -> PgResult<()> {
        if self.actions[k] == Action::Delete || self.actions[k] == Action::NoAdmin && admin_only {
            return Ok(());
        }
        let m = &self.list[k];
        if !admin_only {
            self.actions[k] = Action::Delete;
        }
        if !m.admin {
            return Ok(());
        }
        if admin_only {
            self.actions[k] = Action::NoAdmin;
        }
        if self.list.iter().zip(&self.actions).any(|(x, a)| x.member == m.member && x.admin && *a == Action::None) {
            return Ok(());
        }
        for j in 0..self.list.len() {
            if self.list[j].grantor == m.member && self.actions[j] != Action::Delete {
                if !cascade {
                    return Err(PgError::new(code::DEPENDENT_OBJECTS_STILL_EXIST, "dependent privileges exist").with_hint("Use CASCADE to revoke them too."));
                }
                self.recurse(j, false, cascade)?;
            }
        }
        Ok(())
    }
}

/// An object of a GRANT
struct Target {
    kind: Kind,
    /// in messages
    shown: Kind,
    class: u32,
    oid: u32,
    name: String,
    columns: Vec<String>,
    /// has it the system columns?
    system: bool,
}

fn rights_of<'s>(sec: &'s Security, o: &Target, column: &str) -> Option<&'s Acl> {
    sec.rights.get(&(o.class, o.oid))?.columns.get(column)
}

fn relation_target(cat: &Catalog, key: &str) -> Option<Target> {
    let (kind, oid) = relation(cat, key)?;
    let columns = match cat.tables.get(key) {
        Some(t) => t.columns.iter().map(|c| c.name.clone()).collect(),
        None => match cat.views.get(key) {
            Some(v) => v.columns.iter().map(|c| c.0.clone()).collect(),
            None if kind == Kind::Sequence => ["last_value", "log_cnt", "is_called"].map(String::from).to_vec(),
            None => crate::syscat::lookup(key).map(|d| crate::syscat::columns(d).iter().map(|c| c.0.clone()).collect()).unwrap_or_default(),
        },
    };
    let (kind, system) = if matches!(kind, Kind::View | Kind::MatView | Kind::ForeignTable) { (Kind::Table, false) } else { (kind, true) };
    Some(Target { kind, shown: kind, class: CLASS_REL, oid, name: names::bare(key).to_string(), columns, system })
}

/// The object with this oid
fn target(cat: &Catalog, class: u32, oid: u32) -> Option<Target> {
    let of = |kind: Kind, name: &str| Some(Target { kind, shown: kind, class, oid, name: name.to_string(), columns: vec![], system: false });
    match class {
        CLASS_REL => {
            let key = relation_key(cat, oid)?;
            relation_target(cat, &key)
        }
        CLASS_PROC => {
            let f = cat.functions.get(&oid)?;
            of(Kind::Function, names::bare(&f.name))
        }
        CLASS_TYPE => of(Kind::Type, names::bare(&cat.types.get(oid)?.key)),
        CLASS_OPERATOR => of(Kind::Operator, cat.operators.iter().find(|o| o.row.oid == oid)?.row.name),
        CLASS_STATEXT => of(Kind::Statistics, names::bare(&crate::statext::by_oid(cat, oid)?.key)),
        CLASS_OPCLASS => of(Kind::OpClass, names::bare(&cat.opclasses.classes.iter().find(|o| o.oid == oid)?.key)),
        CLASS_OPFAMILY => of(Kind::OpFamily, names::bare(&cat.opclasses.families.iter().find(|o| o.oid == oid)?.key)),
        CLASS_TSDICT | CLASS_TSCONFIG | crate::acl::CLASS_COLLATION | crate::acl::CLASS_CONVERSION => {
            let c = crate::tsearch::objects::Class::of(class)?;
            of(c.kind(), names::bare(&cat.ts_object(c, oid)?.key))
        }
        CLASS_WRAPPER => of(Kind::ForeignDataWrapper, &cat.foreign.wrapper(oid)?.name),
        CLASS_SERVER => of(Kind::ForeignServer, &cat.foreign.server(oid)?.name),
        CLASS_SUBSCRIPTION => of(Kind::Subscription, &cat.subscriptions.iter().find(|p| p.oid == oid)?.name),
        CLASS_PUBLICATION => of(Kind::Publication, &cat.publications.iter().find(|p| p.oid == oid)?.name),
        CLASS_SCHEMA => of(Kind::Schema, cat.schemas.iter().find(|s| s.1.oid == oid)?.0),
        CLASS_DATABASE => of(Kind::Database, &cat.sec.database),
        CLASS_LANGUAGE => of(Kind::Language, crate::syscat::language(oid)?),
        crate::event_trigger::CLASS => of(Kind::EventTrigger, &cat.event_triggers.iter().find(|t| t.oid == oid)?.name),
        crate::large::CLASS => of(Kind::LargeObject, &oid.to_string()),
        CLASS_TABLESPACE => of(Kind::Tablespace, &crate::tablespace::name(cat, oid)?),
        _ => None,
    }
}

fn relation_key(cat: &Catalog, oid: u32) -> Option<String> {
    cat.tables
        .values()
        .find(|t| t.oid == oid)
        .map(|t| t.name.clone())
        .or_else(|| cat.views.values().find(|v| v.oid == oid).map(|v| v.name.clone()))
        .or_else(|| cat.sequences.values().find(|s| s.oid == oid).map(|s| s.name.clone()))
        .or_else(|| crate::syscat::by_oid(oid).map(|d| d.name.to_string()))
}

fn schema_oid(cat: &Catalog, name: &str) -> PgResult<u32> {
    match name {
        "pg_catalog" => Ok(crate::syscat::NS_PG_CATALOG),
        "information_schema" => Ok(crate::syscat::NS_INFORMATION_SCHEMA),
        _ => cat.schemas.get(name).map(|s| s.oid).ok_or_else(|| names::no_schema(name)),
    }
}

/// objectNamesToOids() and objectsInSchemaToOids()
fn objects(cat: &Catalog, info: &SessionInfo, g: &GrantStmt) -> PgResult<Vec<Target>> {
    let mut out = Vec::new();
    match &g.target {
        GrantTarget::Relations(l) => {
            for (n, _) in l {
                let Some(t) = relation_target(cat, n) else {
                    if cat.index_owner(n).is_some() {
                        return pg_err!(code::WRONG_OBJECT_TYPE, "\"{}\" is an index", names::bare(n));
                    }
                    if cat.types.named(n).and_then(|o| cat.types.get(o)).is_some_and(|t| t.composite().is_some()) {
                        return pg_err!(code::WRONG_OBJECT_TYPE, "\"{}\" is a composite type", names::bare(n));
                    }
                    return Err(cat.missing(n));
                };
                if g.kind == Kind::Sequence && t.kind != Kind::Sequence {
                    return pg_err!(code::WRONG_OBJECT_TYPE, "\"{}\" is not a sequence", t.name);
                }
                out.push(t);
            }
        }
        GrantTarget::Functions(l) => {
            let kind = match g.kind {
                Kind::Procedure => RoutineKind::Procedure,
                Kind::Routine => RoutineKind::Routine,
                _ => RoutineKind::Function,
            };
            for f in l {
                let own = crate::functions::lookup(cat, kind, f, true);
                let (oid, name) = match if own.is_err() && builtin_function(f).is_some() { None } else { own? } {
                    Some(f) => (f.oid, names::bare(&f.name).to_string()),
                    None => {
                        // a built-in one
                        let oid = builtin_function(f);
                        match oid {
                            Some(o) => (o, names::bare(&f.name).to_string()),
                            None => {
                                crate::functions::lookup(cat, kind, f, false)?;
                                continue;
                            }
                        }
                    }
                };
                out.push(Target { kind: Kind::Function, shown: if cat.functions.get(&oid).is_some_and(|f| f.procedure) { Kind::Procedure } else { Kind::Function }, class: CLASS_PROC, oid, name, columns: vec![], system: false });
            }
        }
        GrantTarget::Types(l) => {
            for t in l {
                let ty = t.resolve().map_err(|e| errpos(e, None))?;
                let oid = ty.oid();
                let name = format_type_be(oid);
                if g.kind == Kind::Domain && !matches!(ty, DataType::Domain(_)) {
                    return pg_err!(code::WRONG_OBJECT_TYPE, "\"{name}\" is not a domain");
                }
                if crate::pgcat::get_element_type(oid) != 0 && matches!(ty, DataType::Array(_)) {
                    return Err(PgError::new(code::INVALID_GRANT_OPERATION, "cannot set privileges of array types").with_hint("Set the privileges of the element type instead."));
                }
                if matches!(ty, DataType::Multirange(_)) {
                    return Err(PgError::new(code::INVALID_GRANT_OPERATION, "cannot set privileges of multirange types").with_hint("Set the privileges of the range type instead."));
                }
                out.push(Target { kind: Kind::Type, shown: Kind::Type, class: CLASS_TYPE, oid, name, columns: vec![], system: false });
            }
        }
        GrantTarget::Names(l) => {
            for n in l {
                let (class, oid) = match g.kind {
                    Kind::Schema => (CLASS_SCHEMA, schema_oid(cat, n)?),
                    Kind::Database => {
                        if *n != info.database {
                            return pg_err!("3D000", "database \"{n}\" does not exist");
                        }
                        (CLASS_DATABASE, crate::syscat::DATABASE_OID)
                    }
                    Kind::Language => {
                        let Some(oid) = crate::syscat::language_oid(n) else { return pg_err!(code::UNDEFINED_OBJECT, "language \"{n}\" does not exist") };
                        if matches!(n.as_str(), "c" | "internal") {
                            return Err(PgError::new(code::WRONG_OBJECT_TYPE, format!("language \"{n}\" is not trusted")).with_detail("GRANT and REVOKE are not allowed on untrusted languages, because only superusers can use untrusted languages."));
                        }
                        (CLASS_LANGUAGE, oid)
                    }
                    Kind::ForeignDataWrapper => (CLASS_WRAPPER, cat.foreign.wrapper_named(n)?.oid),
                    Kind::ForeignServer => (CLASS_SERVER, cat.foreign.server_named(n)?.oid),
                    Kind::Tablespace => (CLASS_TABLESPACE, crate::tablespace::named(cat, n)?),
                    Kind::LargeObject => {
                        // ExecGrant_Largeobject()
                        let oid = crate::adt::basic::oidin(n)?;
                        out.push(Target { kind: g.kind, shown: g.kind, class: crate::large::CLASS, oid, name: format!("large object {oid}"), columns: vec![], system: false });
                        continue;
                    }
                    k => return pg_err!(code::FEATURE_NOT_SUPPORTED, "privileges on {}s are not implemented yet", k.word()),
                };
                out.push(Target { kind: g.kind, shown: g.kind, class, oid, name: n.clone(), columns: vec![], system: false });
            }
        }
        GrantTarget::AllIn(l) => {
            for s in l {
                schema_oid(cat, s)?;
                let here = |k: &str| names::schema_of(k) == s;
                match g.kind {
                    Kind::Table => {
                        let keys = cat.tables.keys().chain(cat.views.keys()).filter(|k| here(k));
                        out.extend(keys.filter_map(|k| relation_target(cat, k)));
                    }
                    Kind::Sequence => out.extend(cat.sequences.keys().filter(|k| here(k)).filter_map(|k| relation_target(cat, k))),
                    k => out.extend(
                        cat.functions.values().filter(|f| here(&f.name) && (k == Kind::Routine || f.procedure == (k == Kind::Procedure))).filter_map(|f| target(cat, CLASS_PROC, f.oid)),
                    ),
                }
            }
        }
    }
    Ok(out)
}

/// A built-in function by name and arguments
fn builtin_function(f: &FunctionRef) -> Option<u32> {
    let all = crate::pgcat::builtins_named(names::bare(&f.name));
    match &f.args {
        None if all.len() == 1 => Some(all[0].oid),
        None => None,
        Some(a) => {
            let mut a = a.clone();
            a.iter_mut().for_each(|x| x.1.name = x.1.name.trim_start_matches("pg_catalog.").to_string());
            let types: Vec<u32> = a.iter().filter(|x| x.0 != 'o').map(|x| x.1.resolve().map(|t| t.oid())).collect::<PgResult<_>>().ok()?;
            all.iter().find(|p| p.args == types).map(|p| p.oid)
        }
    }
}

/// The privileges named, and those with columns
fn privileges(g: &GrantStmt) -> PgResult<(AclMode, Vec<&AccessPriv>)> {
    let mut all = g.kind.all();
    if g.kind == Kind::Table && !matches!(g.target, GrantTarget::Names(_)) {
        all |= Kind::Sequence.all();
    }
    let (mut mode, mut columns) = (0, Vec::new());
    for p in g.privileges.iter().flatten() {
        if !p.columns.is_empty() {
            if g.kind != Kind::Table {
                return pg_err!(code::INVALID_GRANT_OPERATION, "column privileges are only valid for relations");
            }
            columns.push(p);
            continue;
        }
        let name = p.name.as_deref().unwrap_or("");
        let m = privilege(name).ok_or_else(|| PgError::new(code::SYNTAX_ERROR, format!("unrecognized privilege type \"{name}\"")))?;
        if m & !all != 0 {
            let of = if g.kind == Kind::Table { "relation" } else { g.kind.word() };
            return pg_err!(code::INVALID_GRANT_OPERATION, "invalid privilege type {} for {of}", privilege_name(m));
        }
        mode |= m;
    }
    Ok((mode, columns))
}

fn defaults_kind(c: char) -> Kind {
    match c {
        'r' => Kind::Table,
        'S' => Kind::Sequence,
        'T' => Kind::Type,
        'n' => Kind::Schema,
        'L' => Kind::LargeObject,
        _ => Kind::Function,
    }
}

/// The spelling that pg_settings has
fn canonical(n: &str) -> String {
    crate::guc::find(n).map_or_else(|| n.to_lowercase(), |g| g.name.to_string())
}

// ----------------------------------------------------------------------
// What depends on a role
// ----------------------------------------------------------------------

/// getObjectDescription()
fn describe(cat: &Catalog, class: u32, oid: u32) -> String {
    match class {
        CLASS_REL => {
            let key = relation_key(cat, oid).unwrap_or_default();
            let kind = relation(cat, &key).map_or("table", |k| k.0.word());
            format!("{kind} {}", names::shown(&key))
        }
        CLASS_PROC => cat.functions.get(&oid).map_or(String::new(), |f| format!("function {}", f.signature())),
        CLASS_TYPE => format!("type {}", format_type_be(oid)),
        CLASS_STATEXT => crate::statext::by_oid(cat, oid).map_or(String::new(), |s| s.describe()),
        CLASS_OPCLASS | CLASS_OPFAMILY => crate::opclasscmds::describe(cat, class == CLASS_OPCLASS, oid).unwrap_or_default(),
        CLASS_TSDICT | CLASS_TSCONFIG | crate::acl::CLASS_COLLATION | crate::acl::CLASS_CONVERSION => crate::tsearch::objects::Class::of(class).and_then(|c| crate::tsearch::objects::describe(cat, c, oid)).unwrap_or_default(),
        CLASS_OPERATOR => format!("operator {}", crate::operatorcmds::format(oid).unwrap_or_default()),
        CLASS_SCHEMA => format!("schema {}", cat.schemas.iter().find(|s| s.1.oid == oid).map_or(String::new(), |s| s.0.clone())),
        CLASS_WRAPPER | CLASS_SERVER => crate::foreign::describe(cat, class, oid).unwrap_or_default(),
        CLASS_DATABASE => format!("database {}", &cat.sec.database),
        _ => target(cat, class, oid).map_or(String::new(), |t| format!("{} {}", t.kind.word(), &t.name)),
    }
}

/// pg_shdepend: class, oid, column, role, kind of the dependency
pub fn shared_dependencies(cat: &Catalog) -> Vec<(u32, u32, usize, u32, char)> {
    let mut out = Vec::new();
    let sec = &cat.sec;
    let mut list = |class: u32, oid: u32, sub: usize, a: &Acl, owner: u32| {
        let mut roles: Vec<u32> = a.iter().flat_map(|i| [i.grantee, i.grantor]).filter(|r| *r != PUBLIC && *r != owner && *r >= crate::pgcat::FIRST_NORMAL_OID).collect();
        roles.sort_unstable();
        roles.dedup();
        out.extend(roles.into_iter().map(|r| (class, oid, sub, r, 'a')));
    };
    for ((class, oid), r) in &sec.rights {
        if let Some(a) = &r.acl {
            list(*class, *oid, 0, a, r.owner);
        }
        let columns = if r.columns.is_empty() { vec![] } else { relation_key(cat, *oid).and_then(|k| relation_target(cat, &k)).map(|t| t.columns).unwrap_or_default() };
        for (c, a) in &r.columns {
            list(*class, *oid, 1 + columns.iter().position(|x| x == c).unwrap_or(0), a, r.owner);
        }
    }
    for d in &sec.defaults {
        list(826, d.oid, 0, &d.acl, d.role);
    }
    let owned = sec.rights.iter().map(|((c, o), r)| (*c, *o, r.owner)).chain(sec.defaults.iter().map(|d| (826, d.oid, d.role)));
    out.extend(owned.filter(|x| x.2 >= crate::pgcat::FIRST_NORMAL_OID).map(|(c, o, r)| (c, o, 0, r, 'o')));
    for p in crate::policy::all(cat) {
        out.extend(p.roles.iter().filter(|r| **r != PUBLIC).map(|r| (3256, p.oid, 0, *r, 'r')));
    }
    for m in sec.members.iter().filter(|m| m.oid >= crate::pgcat::FIRST_NORMAL_OID) {
        if m.grantor >= crate::pgcat::FIRST_NORMAL_OID {
            out.push((1261, m.oid, 0, m.grantor, 'a'));
        }
    }
    out.sort_unstable();
    out
}

/// checkSharedDependencies()
fn dependents(cat: &Catalog, sec: &Security, role: u32) -> Vec<String> {
    // by oid, class, column, and what it is
    let mut out: Vec<(u32, u32, usize, String)> = Vec::new();
    let has = |a: &Acl, owner: u32| a.iter().any(|i| (i.grantee == role || i.grantor == role) && owner != role);
    for ((class, oid), r) in &sec.rights {
        let d = describe(cat, *class, *oid);
        if r.owner == role {
            out.push((*oid, *class, 0, format!("owner of {d}")));
        }
        if r.acl.as_ref().is_some_and(|a| has(a, r.owner)) {
            out.push((*oid, *class, 0, format!("privileges for {d}")));
        }
        let columns = relation_key(cat, *oid).and_then(|k| relation_target(cat, &k)).map(|t| t.columns).unwrap_or_default();
        for (c, a) in &r.columns {
            if has(a, r.owner) {
                out.push((*oid, *class, 1 + columns.iter().position(|x| x == c).unwrap_or(0), format!("privileges for column {} of {d}", c)));
            }
        }
    }
    for m in cat.foreign.mappings.iter().filter(|m| m.user == role) {
        out.push((m.oid, 1418, 0, format!("owner of {}", crate::foreign::describe(cat, 1418, m.oid).unwrap_or_default())));
    }
    for d in &sec.defaults {
        let new = match d.kind {
            'r' => "relations",
            'S' => "sequences",
            'T' => "types",
            'n' => "schemas",
            'L' => "large objects",
            _ => "functions",
        };
        let place = if d.schema == 0 { String::new() } else { cat.schemas.iter().find(|s| s.1.oid == d.schema).map_or(String::new(), |s| format!(" in schema {}", s.0)) };
        let what = format!("default privileges on new {new} belonging to role {}{place}", &sec.role_name(d.role));
        if d.role == role {
            out.push((d.oid, 826, 0, format!("owner of {what}")));
        }
        if has(&d.acl, d.role) {
            out.push((d.oid, 826, 0, format!("privileges for {what}")));
        }
    }
    for p in crate::policy::all(cat).filter(|p| p.roles.contains(&role)) {
        out.push((p.oid, 3256, 0, format!("target of {}", p.describe(cat))));
    }
    for m in sec.members.iter().filter(|m| m.grantor == role) {
        out.push((m.oid, 1261, 0, format!("privileges for membership of role {} in role {}", &sec.role_name(m.member), &sec.role_name(m.role))));
    }
    // a column's sequence is made before its table
    let before: std::collections::HashMap<u32, u32> = cat.sequences.values().filter_map(|s| Some((s.oid, s.owner.as_ref()?.table_oid))).collect();
    out.sort_by_key(|x| (before.get(&x.0).copied().unwrap_or(x.0), !before.contains_key(&x.0), x.1, x.2, x.3.clone()));
    out.into_iter().map(|x| x.3).collect()
}

// ----------------------------------------------------------------------
// The commands
// ----------------------------------------------------------------------

/// Is it a command of run()?
pub fn is_command(s: &Statement) -> bool {
    matches!(
        s,
        Statement::CreateRole { .. }
            | Statement::AlterRole { .. }
            | Statement::AlterRoleSet { .. }
            | Statement::RenameRole { .. }
            | Statement::DropRole { .. }
            | Statement::GrantRole { .. }
            | Statement::Grant(_)
            | Statement::DefaultPrivileges { .. }
            | Statement::ReassignOwned { .. }
            | Statement::DropOwned { .. }
            | Statement::AlterDatabaseOwner { .. }
            | Statement::AlterLargeObject { .. }
            | Statement::Comment { on: CommentOn::Role(_) | CommentOn::LargeObject(_), .. }
    )
}

pub fn run(db: &Database, txn: &Txn, cat: &Catalog, info: &SessionInfo, s: &Statement, ri: &mut crate::ri::RiState) -> PgResult<ExecResult> {
    let x = Run { db, txn, info };
    match s {
        Statement::CreateRole { user, name, options } => x.create_role(cat, *user, name, options),
        Statement::AlterRole { role, options, add } => x.alter_role(cat, role, options, *add),
        Statement::AlterRoleSet { role, database, setting } => x.alter_setting(cat, role.as_ref(), database.as_ref(), setting),
        Statement::RenameRole { from, to } => x.rename_role(cat, from, to),
        Statement::DropRole { roles, if_exists } => x.drop_role(cat, roles, *if_exists),
        Statement::GrantRole { .. } => x.grant_role(cat, s),
        Statement::Grant(g) => x.grant(cat, g),
        Statement::DefaultPrivileges { roles, schemas, action } => x.default_privileges(cat, roles, schemas, action),
        Statement::ReassignOwned { roles, to } => x.reassign_owned(cat, roles, to),
        Statement::DropOwned { roles, cascade } => x.drop_owned(cat, roles, *cascade, ri),
        Statement::AlterDatabaseOwner { database, owner } => {
            x.database(database)?;
            let to = role_oid(cat, info, owner)?;
            let (sec, me, oid) = (&cat.sec, info.me.role, crate::syscat::DATABASE_OID);
            if sec.owner(CLASS_DATABASE, oid) != to {
                if !sec.owns(me, CLASS_DATABASE, oid) {
                    return Err(not_owner(Kind::Database, database));
                }
                sec.check_can_set_role(me, to)?;
                if !sec.is_superuser(me) && !sec.role(me).is_some_and(|r| r.createdb) {
                    return pg_err!(code::INSUFFICIENT_PRIVILEGE, "permission denied to change owner of database");
                }
                x.change_owner(cat, CLASS_DATABASE, oid, to)?;
            }
            Ok(ExecResult::command("ALTER DATABASE"))
        }
        Statement::AlterLargeObject { oid, owner } => crate::large::alter_owner(&db.storage, txn, cat, info, *oid, owner),
        Statement::Comment { on: CommentOn::LargeObject(oid), text } => crate::large::comment(&db.storage, txn, cat, info, *oid, text.as_deref()),
        Statement::Comment { on: CommentOn::Role(n), text } => {
            let r = cat.sec.role_named(n).ok_or_else(|| missing_role(n))?;
            if !x.createrole(&cat.sec) {
                return Err(PgError::new(code::INSUFFICIENT_PRIVILEGE, "permission denied").with_detail("The current user must have the CREATEROLE attribute."));
            }
            if !cat.sec.is_admin(info.me.role, r.oid) {
                return Err(PgError::new(code::INSUFFICIENT_PRIVILEGE, "permission denied").with_detail(format!("The current user must have the ADMIN option on role \"{n}\".")));
            }
            write_role(&db.storage, txn, &Role { comment: text.clone().filter(|t| !t.is_empty()), ..r.clone() })?;
            Ok(ExecResult::command("COMMENT"))
        }
        _ => unreachable!("not a command about roles"),
    }
}

// ----------------------------------------------------------------------
// The commands that define things: what they need, and what follows
// ----------------------------------------------------------------------

/// Checks for the new owner of something (AlterObjectOwner_internal(),
/// ATExecChangeOwner())
fn check_new_owner(cat: &Catalog, info: &SessionInfo, class: u32, oid: u32, key: &str, to: &RoleSpec) -> PgResult<()> {
    let sec = &cat.sec;
    let new = role_oid(cat, info, to)?;
    if sec.is_superuser(info.me.role) || sec.owner(class, oid) == new {
        return Ok(());
    }
    sec.check_can_set_role(info.me.role, new)?;
    if class == CLASS_SCHEMA {
        // (the owner needs CREATE on the database)
        if !sec.allows(Kind::Database, CLASS_DATABASE, crate::syscat::DATABASE_OID, info.me.role, CREATE) {
            return Err(denied(Kind::Database, &info.database));
        }
        return Ok(());
    }
    let s = names::schema_of(key);
    if cat.schemas.get(s).is_some_and(|x| !sec.schema_allows(s, x.oid, new, CREATE)) {
        return Err(denied(Kind::Schema, s));
    }
    Ok(())
}

/// CheckUsageOnTypesInExpr(): the types that the expressions of a
/// definition name have to be usable
fn check_types_in(cat: &Catalog, info: &SessionInfo, walk: impl FnOnce(&mut crate::resolve::Walk)) -> PgResult<()> {
    #[derive(Default)]
    struct Types(Vec<u32>);
    impl crate::resolve::Names for Types {
        fn relation(&mut self, _: &mut String, _: bool) {}
        fn function(&mut self, _: &mut String) {}
        fn type_name(&mut self, t: &mut TypeName) {
            self.0.extend(crate::pgtype::token_oid(t.name.trim_end_matches("[]")));
        }
    }
    let mut t = Types::default();
    walk(&mut crate::resolve::Walk::new(&mut t));
    t.0.into_iter().filter_map(crate::pgtype::data_type).try_for_each(|t| check_type(cat, info, &t))
}

/// LockTableAclCheck()
pub fn check_lock(cat: &Catalog, role: Option<u32>, info: &SessionInfo, key: &str, mode: crate::storage::locks::LockMode) -> PgResult<()> {
    use crate::storage::locks::LockMode as L;
    let mut p = MAINTAIN | UPDATE | DELETE | TRUNCATE;
    if mode as u8 <= L::AccessShare as u8 {
        p |= SELECT;
    }
    if mode as u8 <= L::RowExclusive as u8 {
        p |= INSERT;
    }
    let mut info = info.clone();
    info.me.role = role.unwrap_or(info.me.role);
    check_relation(cat, &info, key, p)
}

/// Before a command of engine::utility() runs. What it names may not be
/// there: that is its own error
pub fn before(cat: &Catalog, info: &SessionInfo, stmt: &Statement) -> PgResult<()> {
    let (sec, me) = (&cat.sec, info.me.role);
    // a role that does not exist is an error for a superuser too
    let owner = match stmt {
        Statement::AlterTable(a) => a.actions.iter().find_map(|x| if let AlterAction::OwnerTo { role } = x { Some(role) } else { None }),
        Statement::AlterSequence { action: AlterSeqAction::OwnerTo(r), .. } => Some(r),
        Statement::AlterSchema { owner: Some(r), .. } | Statement::CreateSchema { owner: Some(r), .. } => Some(r),
        Statement::AlterFunction { action: AlterFunctionAction::Owner(r), .. } => Some(r),
        Statement::AlterType { action: AlterTypeAction::Owner(r), .. } => Some(r),
        _ => None,
    };
    if sec.is_superuser(me) {
        if let Some(r) = owner {
            role_oid(cat, info, r)?;
        }
        return Ok(());
    }
    let owns_rel = |key: &str, shown: Option<Kind>| match relation(cat, key) {
        Some((kind, oid)) if !sec.owns(me, CLASS_REL, oid) => Err(not_owner(shown.unwrap_or(kind), names::bare(key))),
        _ => Ok(()),
    };
    let owns_schema = |key: &str| cat.schemas.get(names::schema_of(key)).is_some_and(|s| sec.owns(me, CLASS_SCHEMA, s.oid));
    let function = |kind, f: &FunctionRef| crate::functions::lookup(cat, kind, f, true).ok().flatten();
    let owns_function = |kind, f: &FunctionRef, or_schema: bool| match function(kind, f) {
        Some(x) if !sec.owns(me, CLASS_PROC, x.oid) && !(or_schema && owns_schema(&x.name)) => Err(not_owner(
            match kind {
                RoutineKind::Procedure => Kind::Procedure,
                RoutineKind::Aggregate => Kind::Aggregate,
                RoutineKind::Routine => Kind::Routine,
                _ => Kind::Function,
            },
            names::bare(&x.name),
        )),
        _ => Ok(()),
    };
    let type_of = |t: &TypeName| crate::pgtype::token_oid(&t.name).and_then(|o| cat.types.get(o));
    let owns_type = |t: &TypeName, or_schema: bool| match type_of(t) {
        Some(x) if !sec.owns(me, CLASS_TYPE, x.oid) && !(or_schema && owns_schema(&x.key)) => Err(not_owner(Kind::Type, &x.shown())),
        _ => Ok(()),
    };
    let uses_type = |t: &TypeName| t.resolve().map_or(Ok(()), |t| check_type(cat, info, &t));
    let references = |list: &mut dyn Iterator<Item = &TableConstraint>| -> PgResult<()> {
        for fk in list.filter_map(|c| c.fk.as_ref()) {
            // checkFkeyPermissions()
            if let Some(t) = cat.tables.get(&fk.ref_table)
                && !sec.allows(Kind::Table, CLASS_REL, t.oid, me, REFERENCES)
            {
                let cols: Vec<&String> = if fk.ref_columns.is_empty() { t.pk_columns().into_iter().flatten().map(|i| &t.columns[*i].name).collect() } else { fk.ref_columns.iter().collect() };
                if cols.iter().any(|c| !sec.column_allows(t.oid, c, me, REFERENCES)) {
                    return Err(denied(Kind::Table, names::bare(&t.name)));
                }
            }
        }
        Ok(())
    };
    match stmt {
        Statement::CreateTable(c) => {
            if c.if_not_exists && cat.relation_exists(&c.name) {
                return Ok(());
            }
            check_create(cat, info, &c.name).map_err(|e| errpos(e, c.loc.get()))?;
            for col in &c.columns {
                uses_type(&col.type_name)?;
            }
            check_types_in(cat, info, |w| {
                let mut c = c.clone();
                c.columns.iter_mut().for_each(|c| c.default.iter_mut().for_each(|e| w.expr(e)));
                c.columns.iter_mut().flat_map(|c| &mut c.constraints).chain(&mut c.constraints).for_each(|c| c.check.iter_mut().for_each(|e| w.expr(e)));
            })?;
            references(&mut c.columns.iter().flat_map(|c| &c.constraints).chain(&c.constraints))
        }
        Statement::CreateTableAs { name, if_not_exists, .. } | Statement::CreateSequence { name, if_not_exists, .. } => {
            if *if_not_exists && cat.relation_exists(name) { Ok(()) } else { check_create(cat, info, name) }
        }
        Statement::CreateMatView(c) => {
            if c.if_not_exists && cat.relation_exists(&c.name) {
                return Ok(());
            }
            check_create(cat, info, &c.name)?;
            check_types_in(cat, info, |w| w.select(&mut c.query.clone()))
        }
        // RangeVarCallbackMaintainsTable()
        Statement::RefreshMatView { name, .. } => check_relation(cat, info, name, MAINTAIN),
        Statement::CreateView(c) => {
            check_create(cat, info, &c.name)?;
            check_types_in(cat, info, |w| w.select(&mut c.query.clone()))?;
            if c.or_replace { owns_rel(&c.name, None) } else { Ok(()) }
        }
        Statement::CreateType { name, def } => {
            check_create(cat, info, name)?;
            match def {
                TypeDef::Composite(a) => a.iter().try_for_each(|a| uses_type(&a.ty)),
                TypeDef::Domain { ty, constraints, .. } => {
                    uses_type(ty)?;
                    check_types_in(cat, info, |w| {
                        for c in constraints {
                            if let DomainConstraintKind::Check { expr: e, .. } | DomainConstraintKind::Default(e) = &c.kind {
                                w.expr(&mut e.clone());
                            }
                        }
                    })
                }
                _ => Ok(()),
            }
        }
        Statement::CreateFunction(c) => {
            check_create(cat, info, &c.name)?;
            let language = c.options.iter().find_map(|o| if let FnOption::Language(l) = &o.0 { Some(l.to_lowercase()) } else { None }).unwrap_or_else(|| "sql".into());
            if let Some(l) = crate::syscat::language_oid(&language) {
                if matches!(language.as_str(), "c" | "internal") || !sec.allows(Kind::Language, CLASS_LANGUAGE, l, me, USAGE) {
                    return Err(denied(Kind::Language, &language));
                }
            }
            for t in c.params.iter().map(|p| &p.ty).chain(c.returns.iter().map(|r| &r.0)) {
                uses_type(t)?;
            }
            check_types_in(cat, info, |w| c.params.clone().iter_mut().for_each(|p| p.default.iter_mut().for_each(|e| w.expr(e))))?;
            if c.or_replace {
                let args = c.params.iter().filter(|p| !matches!(p.mode, 'o' | 't')).map(|p| (p.mode, p.ty.clone())).collect();
                owns_function(if c.procedure { RoutineKind::Procedure } else { RoutineKind::Function }, &FunctionRef { name: c.name.clone(), args: Some(args) }, false)?;
            }
            Ok(())
        }
        Statement::CreateIndex(c) => {
            owns_rel(&c.table, None)?;
            match cat.tables.get(&c.table) {
                Some(t) => check_create(cat, info, &t.name),
                None => Ok(()),
            }
        }
        Statement::CreateTrigger(c) => {
            check_relation(cat, info, &c.table, TRIGGER)?;
            match cat.functions.values().find(|f| f.name == c.func && f.params.is_empty()) {
                Some(f) => check_function(cat, info, f),
                None => Ok(()),
            }
        }
        Statement::CreateRule(r) => owns_rel(&r.table, None),
        Statement::DropTrigger { table, .. } | Statement::DropRule { table, .. } => owns_rel(table, Some(Kind::Relation)),
        Statement::RenameTrigger { table, .. } | Statement::RenameRule { table, .. } => owns_rel(table, None),
        Statement::Policy(p) => {
            owns_rel(&p.table, matches!(p.cmd, PolicyCmd::Drop { .. }).then_some(Kind::Relation))?;
            if let PolicyCmd::Create { using, check, .. } | PolicyCmd::Alter { using, check, .. } = &p.cmd {
                check_types_in(cat, info, |w| using.iter().chain(check).for_each(|c| w.expr(&mut c.expr.clone())))?;
            }
            Ok(())
        }
        Statement::AlterTable(a) => {
            owns_rel(&a.table, None)?;
            for x in &a.actions {
                match x {
                    AlterAction::RenameTable { .. } => check_create(cat, info, &a.table)?,
                    AlterAction::SetSchema { schema } => check_create(cat, info, &names::key(schema, names::bare(&a.table)))?,
                    AlterAction::AddColumn { col, .. } => {
                        uses_type(&col.type_name)?;
                        references(&mut col.constraints.iter())?;
                    }
                    AlterAction::AddConstraint(c) => {
                        check_types_in(cat, info, |w| c.check.clone().iter_mut().for_each(|e| w.expr(e)))?;
                        references(&mut std::iter::once(c))?;
                    }
                    AlterAction::SetDefault { default: Some(d), .. } => check_types_in(cat, info, |w| w.expr(&mut d.clone()))?,
                    AlterAction::AlterType { type_name, .. } => uses_type(type_name)?,
                    // those of foreign keys are the system's
                    AlterAction::EnableTrigger { which: TriggerSet::All, .. } => {
                        let own = cat.tables.get(&a.table).and_then(|t| t.fkeys.first()).map(|f| ('c', f));
                        if let Some((side, f)) = own.or_else(|| cat.referencing(&a.table).first().map(|x| ('a', x.1))) {
                            return pg_err!(code::INSUFFICIENT_PRIVILEGE, "permission denied: \"RI_ConstraintTrigger_{side}_{}\" is a system trigger", f.name);
                        }
                    }
                    // (an index has the owner of its table)
                    AlterAction::OwnerTo { role } if cat.index_owner(&a.table).is_none() => {
                        if let Some((_, oid)) = relation(cat, &a.table) {
                            check_new_owner(cat, info, CLASS_REL, oid, &a.table, role)?;
                        }
                    }
                    _ => {}
                }
            }
            Ok(())
        }
        Statement::AlterSequence { name, action, .. } => {
            owns_rel(name, None)?;
            match action {
                AlterSeqAction::Rename(_) => check_create(cat, info, name),
                AlterSeqAction::Schema(s) => check_create(cat, info, &names::key(s, names::bare(name))),
                AlterSeqAction::OwnerTo(r) => match relation(cat, name) {
                    Some((_, oid)) => check_new_owner(cat, info, CLASS_REL, oid, name, r),
                    None => Ok(()),
                },
                _ => Ok(()),
            }
        }
        Statement::DropTable { names, .. } | Statement::DropView { names, .. } | Statement::DropMatView { names, .. } | Statement::DropSequence { names, .. } => {
            for n in names {
                if !owns_schema(n) {
                    owns_rel(n, None)?;
                }
            }
            Ok(())
        }
        Statement::DropIndex { names, .. } => names.iter().try_for_each(|n| match cat.index_owner(n) {
            Some(t) if !sec.owns(me, CLASS_REL, t.oid) && !owns_schema(n) => Err(not_owner(Kind::Index, names::bare(n))),
            _ => Ok(()),
        }),
        Statement::AlterIndexRename { name, .. } | Statement::AlterIndexOptions { name, .. } => match cat.index_owner(name) {
            Some(t) if !sec.owns(me, CLASS_REL, t.oid) => Err(not_owner(Kind::Index, names::bare(name))),
            _ => Ok(()),
        },
        Statement::Truncate { names, .. } => names.iter().try_for_each(|n| check_relation(cat, info, n, TRUNCATE)),
        Statement::DropFunction { kind, names, .. } => names.iter().try_for_each(|f| owns_function(*kind, f, true)),
        Statement::AlterFunction { kind, name, action } => {
            // (AlterObjectOwner_internal() and the like know no aggregates)
            owns_function(if *kind == RoutineKind::Aggregate { RoutineKind::Function } else { *kind }, name, false)?;
            let Some(f) = function(*kind, name) else { return Ok(()) };
            match action {
                AlterFunctionAction::Rename(_) => check_create(cat, info, &f.name),
                AlterFunctionAction::Schema(s) => check_create(cat, info, &names::key(s, names::bare(&f.name))),
                AlterFunctionAction::Owner(r) => check_new_owner(cat, info, CLASS_PROC, f.oid, &f.name, r),
                _ => Ok(()),
            }
        }
        Statement::AlterType { name, action, .. } => {
            owns_type(name, false)?;
            let Some(t) = type_of(name) else { return Ok(()) };
            match action {
                AlterTypeAction::Schema(s) => check_create(cat, info, &names::key(s, names::bare(&t.key))),
                AlterTypeAction::Owner(_) if t.range_of().is_some() => {
                    let range = format_type_be(t.range_of().unwrap_or(0));
                    Err(PgError::new(code::WRONG_OBJECT_TYPE, format!("cannot alter multirange type {}", t.shown())).with_hint(format!("You can alter type {range}, which will alter the multirange type as well.")))
                }
                AlterTypeAction::Owner(r) => check_new_owner(cat, info, CLASS_TYPE, t.oid, &t.key, r),
                AlterTypeAction::Attributes(l) => l.iter().try_for_each(|a| match a {
                    AttrCmd::Add { attr, .. } | AttrCmd::Alter { attr, .. } => uses_type(&attr.ty),
                    _ => Ok(()),
                }),
                _ => Ok(()),
            }
        }
        Statement::DropType { names, .. } => names.iter().try_for_each(|t| owns_type(t, true)),
        Statement::CreateSchema { owner, .. } => {
            let to = match owner {
                Some(o) => role_oid(cat, info, o)?,
                None => me,
            };
            if !sec.allows(Kind::Database, CLASS_DATABASE, crate::syscat::DATABASE_OID, me, CREATE) {
                return Err(denied(Kind::Database, &info.database));
            }
            sec.check_can_set_role(me, to)
        }
        Statement::DropSchema { names, .. } => names.iter().try_for_each(|n| match cat.schemas.get(n) {
            Some(s) if !sec.owns(me, CLASS_SCHEMA, s.oid) => Err(not_owner(Kind::Schema, n)),
            _ => Ok(()),
        }),
        Statement::AlterSchema { name, rename, owner } => {
            let Some(s) = cat.schemas.get(name) else { return Ok(()) };
            if !sec.owns(me, CLASS_SCHEMA, s.oid) {
                return Err(not_owner(Kind::Schema, name));
            }
            if rename.is_some() && !sec.allows(Kind::Database, CLASS_DATABASE, crate::syscat::DATABASE_OID, me, CREATE) {
                return Err(denied(Kind::Database, &info.database));
            }
            match owner {
                Some(o) => check_new_owner(cat, info, CLASS_SCHEMA, s.oid, name, o),
                None => Ok(()),
            }
        }
        Statement::Comment { on, .. } => match on {
            CommentOn::Table(n) | CommentOn::Sequence(n) | CommentOn::View(n) | CommentOn::MatView(n) | CommentOn::ForeignTable(n) => owns_rel(n, None),
            CommentOn::Column(n, _) | CommentOn::Constraint(_, n) | CommentOn::Trigger(_, n) | CommentOn::Rule(_, n) | CommentOn::Policy(_, n) => owns_rel(n, Some(Kind::Relation)),
            CommentOn::Index(n) => match cat.index_owner(n) {
                Some(t) if !sec.owns(me, CLASS_REL, t.oid) => Err(not_owner(Kind::Index, names::bare(n))),
                _ => Ok(()),
            },
            CommentOn::Function(kind, f) => owns_function(*kind, f, false),
            // operatorcmds::comment() checks
            CommentOn::Operator(_) | CommentOn::Cast(..) | CommentOn::OpObject { .. } | CommentOn::Statistics(_) | CommentOn::Publication(_) | CommentOn::Subscription(_) | CommentOn::TextSearch(..) => Ok(()),
            CommentOn::Type(t) | CommentOn::Domain(t) | CommentOn::DomainConstraint(_, t) => owns_type(t, false),
            CommentOn::Schema(n) => match cat.schemas.get(n) {
                Some(s) if !sec.owns(me, CLASS_SCHEMA, s.oid) => Err(not_owner(Kind::Schema, n)),
                _ => Ok(()),
            },
            CommentOn::Role(_) | CommentOn::LargeObject(_) => Ok(()),
        },
        _ => Ok(()),
    }
}

/// AlterObjectOwner_internal(): the object gets another owner
pub fn give(db: &Database, txn: &Txn, cat: &Catalog, info: &SessionInfo, class: u32, oid: u32, to: u32) -> PgResult<()> {
    Run { db, txn, info }.change_owner(cat, class, oid, to)
}

/// A new schema gets its owner, and the default privileges
pub fn own_schema(db: &Database, txn: &Txn, info: &SessionInfo, oid: u32, owner: u32) -> PgResult<()> {
    let cat = db.catalog(txn, info)?;
    let acl = cat.sec.new_object(Kind::Schema, owner, 0)?;
    write_rights(&db.storage, txn, &cat.sec, CLASS_SCHEMA, oid, &Rights { owner, acl, columns: BTreeMap::new() })
}

/// After it: what is new gets its owner and the default privileges, what
/// is gone has none any more
pub fn after(db: &Database, txn: &Txn, cat: &Catalog, info: &SessionInfo, stmt: &Statement) -> PgResult<()> {
    let sec = &cat.sec;
    let x = Run { db, txn, info };
    let creates = matches!(
        stmt,
        Statement::CreateTable(_)
            | Statement::CreateTableAs { .. }
            | Statement::CreateView(_)
            | Statement::CreateMatView(_)
            | Statement::CreateSequence { .. }
            | Statement::CreateFunction(_)
            | Statement::CreateAggregate(_)
            | Statement::CreateType { .. }
            | Statement::AlterTable(_)
    );
    let owner = info.me.role;
    // (a new catalog takes time to read: only where there is something to do)
    let has = |class: u32, oid: u32| sec.rights.contains_key(&(class, oid));
    let has_table = |key: &str| {
        let owned = |oid: u32| cat.sequences.values().any(|s| s.owner.as_ref().is_some_and(|o| o.table_oid == oid) && has(CLASS_REL, s.oid));
        relation(cat, key).is_some_and(|(_, o)| has(CLASS_REL, o) || owned(o))
    };
    let superusers = sec.defaults.iter().any(|d| d.role == BOOTSTRAP);
    let creates = creates
        && match stmt {
            // (it may make a sequence)
            Statement::AlterTable(a) => {
                a.actions.iter().any(|x| match x {
                    AlterAction::AddColumn { col, .. } => col.identity.is_some() || col.serial,
                    AlterAction::AddIdentity { .. } => true,
                    _ => false,
                }) && (superusers || relation(cat, &a.table).is_some_and(|r| sec.owner(CLASS_REL, r.1) != BOOTSTRAP))
            }
            _ => owner != BOOTSTRAP || superusers,
        };
    if creates {
        x.uses(owner)?;
        let new = db.catalog(txn, info)?;
        let schema = |k: &str| new.schemas.get(names::schema_of(k)).map_or(0, |s| s.oid);
        let write = |kind: Kind, class: u32, oid: u32, owner: u32, schema: u32| -> PgResult<()> {
            // (an element of CREATE SCHEMA has them)
            if new.sec.rights.contains_key(&(class, oid)) {
                return Ok(());
            }
            let acl = new.sec.new_object(kind, owner, schema)?;
            if owner != BOOTSTRAP || acl.is_some() {
                write_rights(&db.storage, txn, &new.sec, class, oid, &Rights { owner, acl, columns: BTreeMap::new() })?;
            }
            Ok(())
        };
        let old: std::collections::HashSet<u32> = cat.tables.values().map(|t| t.oid).chain(cat.views.values().map(|v| v.oid)).chain(cat.sequences.values().map(|s| s.oid)).collect();
        for t in new.tables.values().filter(|t| !old.contains(&t.oid)) {
            write(Kind::Table, CLASS_REL, t.oid, owner, schema(&t.name))?;
        }
        for v in new.views.values().filter(|v| !old.contains(&v.oid)) {
            write(Kind::View, CLASS_REL, v.oid, owner, schema(&v.name))?;
        }
        for s in new.sequences.values().filter(|s| !old.contains(&s.oid)) {
            // a column's sequence belongs to the table's owner
            let owner = match &s.owner {
                Some(o) if old.contains(&o.table_oid) => sec.owner(CLASS_REL, o.table_oid),
                _ => owner,
            };
            write(Kind::Sequence, CLASS_REL, s.oid, owner, schema(&s.name))?;
        }
        for f in new.functions.values().filter(|f| !cat.functions.contains_key(&f.oid)) {
            write(Kind::Function, CLASS_PROC, f.oid, owner, schema(&f.name))?;
        }
        for t in new.types.list().into_iter().filter(|t| t.own() && cat.types.get(t.oid).is_none()) {
            write(Kind::Type, CLASS_TYPE, t.oid, owner, schema(&t.key))?;
        }
    }
    // new owners
    let to = |r: &RoleSpec| role_oid(cat, info, r);
    match stmt {
        Statement::AlterTable(a) => {
            for act in &a.actions {
                if let (AlterAction::OwnerTo { role }, Some((_, oid))) = (act, relation(cat, &a.table).filter(|_| cat.index_owner(&a.table).is_none())) {
                    if let Some(s) = cat.sequences.get(&a.table).and_then(|s| s.owner.as_ref()) {
                        let t = cat.tables.values().find(|t| t.oid == s.table_oid).map_or(String::new(), |t| names::bare(&t.name).to_string());
                        return Err(PgError::new(code::FEATURE_NOT_SUPPORTED, format!("cannot change owner of sequence \"{}\"", names::bare(&a.table))).with_detail(format!("Sequence \"{}\" is linked to table \"{t}\".", names::bare(&a.table))));
                    }
                    x.change_owner(&*db.catalog(txn, info)?, CLASS_REL, oid, to(role)?)?;
                }
                // the columns' lists go by name
                if let (AlterAction::RenameColumn { from, to }, Some((_, oid))) = (act, relation(cat, &a.table))
                    && let Some(r) = sec.rights.get(&(CLASS_REL, oid))
                    && let Some(l) = r.columns.get(from)
                {
                    let mut r = r.clone();
                    r.columns.insert(to.clone(), l.clone());
                    r.columns.remove(from);
                    write_rights(&db.storage, txn, sec, CLASS_REL, oid, &r)?;
                }
            }
        }
        Statement::AlterSequence { name, action: AlterSeqAction::OwnerTo(r), .. } => {
            if let Some(s) = cat.sequences.get(name) {
                if let Some(o) = &s.owner {
                    let t = cat.tables.values().find(|t| t.oid == o.table_oid).map_or(String::new(), |t| names::bare(&t.name).to_string());
                    return Err(PgError::new(code::FEATURE_NOT_SUPPORTED, format!("cannot change owner of sequence \"{}\"", names::bare(name))).with_detail(format!("Sequence \"{}\" is linked to table \"{t}\".", names::bare(name))));
                }
                x.change_owner(cat, CLASS_REL, s.oid, to(r)?)?;
            }
        }
        Statement::AlterSchema { name, owner: Some(r), .. } => {
            if let Some(s) = cat.schemas.get(name) {
                x.change_owner(cat, CLASS_SCHEMA, s.oid, to(r)?)?;
            }
        }
        Statement::AlterFunction { kind, name, action: AlterFunctionAction::Owner(r) } => {
            if let Some(f) = crate::functions::lookup(cat, *kind, name, true)? {
                x.change_owner(cat, CLASS_PROC, f.oid, to(r)?)?;
            }
        }
        Statement::AlterType { name, action: AlterTypeAction::Owner(r), .. } => {
            if let Some(t) = crate::pgtype::token_oid(&name.name).and_then(|o| cat.types.get(o)) {
                x.change_owner(cat, CLASS_TYPE, t.oid, to(r)?)?;
            }
        }
        _ => {}
    }
    // what is gone
    let drops = match stmt {
        Statement::DropTable { names, cascade, .. } => *cascade || names.iter().any(|n| has_table(n)),
        Statement::DropView { names, cascade, .. } | Statement::DropMatView { names, cascade, .. } | Statement::DropSequence { names, cascade, .. } => *cascade || names.iter().any(|n| has_table(n)),
        Statement::DropFunction { kind, names, cascade, .. } => *cascade || names.iter().any(|f| !matches!(crate::functions::lookup(cat, *kind, f, true), Ok(Some(f)) if !has(CLASS_PROC, f.oid))),
        Statement::DropType { names, cascade, .. } => *cascade || names.iter().any(|t| crate::pgtype::token_oid(&t.name).is_none_or(|o| has(CLASS_TYPE, o))),
        Statement::DropSchema { .. } | Statement::DropOwned { .. } | Statement::DropOperator { .. } | Statement::DropCast { .. } | Statement::DropOpObject { .. } | Statement::DropTsObject { .. } => true,
        Statement::AlterTable(a) => a.actions.iter().any(|x| match x {
            AlterAction::DropColumn { cascade, .. } => *cascade || has_table(&a.table),
            AlterAction::DropIdentity { .. } => has_table(&a.table),
            _ => false,
        }),
        _ => false,
    };
    if drops && (!sec.rights.is_empty() || !sec.defaults.is_empty()) {
        clean(db, txn, info)?;
    }
    Ok(())
}

/// Remove the rows about objects and columns that are not there
pub fn clean(db: &Database, txn: &Txn, info: &SessionInfo) -> PgResult<()> {
    let new = db.catalog(txn, info)?;
    let first = crate::pgcat::FIRST_NORMAL_OID;
    let relations: std::collections::HashSet<u32> = new.tables.values().map(|t| t.oid).chain(new.views.values().map(|v| v.oid)).chain(new.sequences.values().map(|s| s.oid)).collect();
    let schemas: std::collections::HashSet<u32> = new.schemas.values().map(|s| s.oid).collect();
    for ((class, oid), r) in &new.sec.rights {
        if *oid < first {
            continue;
        }
        let there = match *class {
            CLASS_REL => relations.contains(oid),
            CLASS_PROC => new.functions.contains_key(oid),
            CLASS_TYPE => new.types.get(*oid).is_some(),
            CLASS_OPERATOR => new.operators.iter().any(|o| o.row.oid == *oid),
            CLASS_OPCLASS => new.opclasses.classes.iter().any(|o| o.oid == *oid),
            CLASS_WRAPPER => new.foreign.wrapper(*oid).is_some(),
            CLASS_SERVER => new.foreign.server(*oid).is_some(),
            CLASS_SUBSCRIPTION => new.subscriptions.iter().any(|p| p.oid == *oid),
            CLASS_PUBLICATION => new.publications.iter().any(|p| p.oid == *oid),
            CLASS_STATEXT => new.statexts.iter().any(|o| o.oid == *oid),
            CLASS_TSDICT | CLASS_TSCONFIG | crate::acl::CLASS_COLLATION | crate::acl::CLASS_CONVERSION => new.tsearch.iter().any(|o| o.oid == *oid),
            CLASS_OPFAMILY => new.opclasses.families.iter().any(|o| o.oid == *oid),
            CLASS_SCHEMA => schemas.contains(oid),
            crate::event_trigger::CLASS => new.event_triggers.iter().any(|t| t.oid == *oid),
            CLASS_TABLESPACE => new.tablespaces.iter().any(|t| t.oid == *oid),
            _ => continue,
        };
        if there && r.columns.is_empty() {
            continue;
        }
        match if there { target(&new, *class, *oid) } else { None } {
            None => remove_rights(&db.storage, txn, *class, *oid)?,
            Some(t) if r.columns.keys().any(|c| !t.columns.contains(c) && !SYSTEM_COLUMNS.contains(&c.as_str())) => {
                let mut r = r.clone();
                r.columns.retain(|c, _| t.columns.contains(c) || SYSTEM_COLUMNS.contains(&c.as_str()));
                write_rights(&db.storage, txn, &new.sec, *class, *oid, &r)?;
            }
            _ => {}
        }
    }
    for d in new.sec.defaults.iter().filter(|d| d.schema >= first && !new.schemas.values().any(|s| s.oid == d.schema)) {
        write_defaults(&db.storage, txn, d, true)?;
    }
    Ok(())
}

/// parse_bool()
pub fn parse_bool(s: &str) -> Option<bool> {
    let s = s.trim().to_lowercase();
    let is = |w: &str, min: usize| s.len() >= min && w.starts_with(&s);
    match s.as_str() {
        "" => None,
        "1" => Some(true),
        "0" => Some(false),
        _ if is("true", 1) || is("yes", 1) || is("on", 2) => Some(true),
        _ if is("false", 1) || is("no", 1) || is("off", 2) => Some(false),
        _ => None,
    }
}

// ----------------------------------------------------------------------
// SET ROLE and SET SESSION AUTHORIZATION (commands/variable.c)
// ----------------------------------------------------------------------

/// Is it one of the settings that say who runs statements?
pub fn is_identity(name: &str) -> bool {
    name.eq_ignore_ascii_case("role") || name.eq_ignore_ascii_case("session_authorization")
}

/// check_role() and check_session_authorization(): the value of the
/// setting, if the session may have it
pub fn check_identity(cat: &Catalog, info: &SessionInfo, name: &str, value: &str) -> PgResult<String> {
    let (sec, me) = (&cat.sec, info.me);
    let role = name.eq_ignore_ascii_case("role");
    if me.definer {
        return pg_err!(code::INSUFFICIENT_PRIVILEGE, "cannot set parameter \"{}\" within security-definer function", name.to_lowercase());
    }
    if me.restricted {
        return pg_err!(code::INSUFFICIENT_PRIVILEGE, "cannot set parameter \"{}\" within security-restricted operation", name.to_lowercase());
    }
    if role && matches!(value, "none" | "default") {
        return Ok("none".into());
    }
    if value == "default" {
        return Ok(sec.role_name(me.auth));
    }
    let Some(r) = sec.role_named(value) else {
        return pg_err!(code::INVALID_PARAMETER_VALUE, "role \"{value}\" does not exist");
    };
    if role {
        if !sec.can_set_role(me.session, r.oid) {
            return pg_err!(code::INSUFFICIENT_PRIVILEGE, "permission denied to set role \"{value}\"");
        }
    } else if r.oid != me.auth && !sec.is_superuser(me.auth) {
        return pg_err!(code::INSUFFICIENT_PRIVILEGE, "permission denied to set session authorization \"{value}\"");
    }
    Ok(value.to_string())
}

/// Who the two settings say it is
pub fn identity(cat: &Catalog, old: Me, session: &str, role: &str) -> Me {
    let session = cat.sec.role_named(session).map_or(old.session, |r| r.oid);
    let role = if role == "none" { session } else { cat.sec.role_named(role).map_or(old.role, |r| r.oid) };
    Me { role, outer: role, session, ..old }
}

// ----------------------------------------------------------------------
// Connecting (utils/init/postinit.c, libpq/hba.c in part)
// ----------------------------------------------------------------------

/// What InitializeSessionUserId() needs to know of a role
pub struct Login {
    pub oid: u32,
    pub name: String,
    pub superuser: bool,
    /// None: there is none, or it has expired
    pub password: Option<String>,
    pub limit: i32,
    /// the settings of the role and the database, the more specific last
    /// and what they are of (GucSource)
    pub settings: Vec<(String, String, &'static str)>,
    /// the roles it is a member of, for the +role entries of pg_hba.conf
    pub member_of: Vec<String>,
}

/// The role with this name, as far as logging in goes. Ok(None): there is
/// no such role, which the client learns only after it has authenticated
pub fn login(db: &Database, name: &str) -> PgResult<Option<Login>> {
    let info = SessionInfo { database: db.name.clone(), ..Default::default() };
    let txn = db.storage.begin();
    let r = (|| {
        let cat = db.catalog(&txn, &info)?;
        let sec = &cat.sec;
        let Some(r) = sec.role_named(name) else { return Ok(None) };
        let mut settings = Vec::new();
        let mut add = |list: Vec<(String, String)>, of: &'static str| settings.extend(list.into_iter().map(|(n, v)| (n, v, of)));
        let of = |d: u32, o: u32| sec.settings.iter().filter(|s| (s.database, s.role) == (d, o)).flat_map(|s| s.config.clone()).collect::<Vec<_>>();
        add(of(0, 0), "global");
        add(of(crate::syscat::DATABASE_OID, 0), "database");
        add(r.config.clone(), "user");
        add(of(crate::syscat::DATABASE_OID, r.oid), "database user");
        let expired = r.valid_until.is_some_and(|v| v < crate::datetime::now_usecs());
        Ok(Some(Login {
            oid: r.oid,
            name: r.name.clone(),
            superuser: r.superuser,
            password: r.password.clone().filter(|_| !expired),
            limit: r.limit,
            settings,
            member_of: sec.roles.values().filter(|x| sec.is_member_nosuper(r.oid, x.oid)).map(|x| x.name.clone()).collect(),
        }))
    })();
    db.storage.commit(txn)?;
    r
}

/// The rest of InitPostgres()'s checks, once the client is who it says.
/// `sessions`: how many the role has with this one
pub fn admit(db: &Database, name: &str, sessions: usize) -> PgResult<Login> {
    const FAILED: &str = "28000";
    let Some(l) = login(db, name)? else { return pg_err!(FAILED, "role \"{name}\" does not exist") };
    let info = SessionInfo { database: db.name.clone(), ..Default::default() };
    let txn = db.storage.begin();
    let cat = db.catalog(&txn, &info);
    db.storage.commit(txn)?;
    let cat = cat?;
    if !cat.sec.role(l.oid).is_some_and(|r| r.login) {
        return pg_err!(FAILED, "role \"{name}\" is not permitted to log in");
    }
    if l.limit >= 0 && !l.superuser && sessions > l.limit as usize {
        return pg_err!("53300", "too many connections for role \"{name}\"");
    }
    if !cat.sec.allows(Kind::Database, CLASS_DATABASE, crate::syscat::DATABASE_OID, l.oid, CONNECT) {
        return Err(PgError::new(code::INSUFFICIENT_PRIVILEGE, format!("permission denied for database \"{}\"", db.name)).with_detail("User does not have CONNECT privilege."));
    }
    Ok(l)
}

/// ExecuteDoStmt()'s check
pub fn check_language(cat: &Catalog, info: &SessionInfo, language: &str) -> PgResult<()> {
    let l = language.to_lowercase();
    match crate::syscat::language_oid(&l) {
        Some(o) if !cat.sec.allows(Kind::Language, CLASS_LANGUAGE, o, info.me.role, USAGE) => Err(denied(Kind::Language, &l)),
        _ => Ok(()),
    }
}

/// COPY with a file or a program (DoCopy())
pub fn check_copy(cat: &Catalog, info: &SessionInfo, st: &CopyStmt) -> PgResult<()> {
    let (sec, me) = (&cat.sec, info.me.role);
    if st.filename.is_some() {
        let (role, what) = match (st.is_program, st.is_from) {
            (true, _) => (EXECUTE_SERVER_PROGRAM, "to or from an external program"),
            (_, true) => (READ_SERVER_FILES, "from a file"),
            _ => (WRITE_SERVER_FILES, "to a file"),
        };
        if !sec.has_privs_of(me, role) {
            return Err(refused(&format!("COPY {what}"), format!("Only roles with privileges of the \"{}\" role may COPY {what}.", sec.role_name(role)))
                .with_hint("Anyone can COPY to stdout or from stdin. psql's \\copy command also works for anyone."));
        }
    }
    let Some(name) = &st.table else { return Ok(()) };
    let Some(t) = relation_target(cat, name) else { return Ok(()) };
    let mut n = Need::new(t.oid, name, t.kind, if st.is_from { INSERT } else { SELECT }, t.columns.clone());
    let columns: std::collections::BTreeSet<String> = if st.columns.is_empty() { t.columns } else { st.columns.clone() }.into_iter().collect();
    *(if st.is_from { &mut n.inserted } else { &mut n.selected }) = columns;
    check(cat, info, &[n], &Default::default())
}

/// The name of the bootstrap superuser (initdb --username)
pub fn name_superuser(db: &Database, name: &str) -> PgResult<()> {
    check_line(name)?;
    if name.starts_with("pg_") {
        return Err(reserved(name).with_detail("Role names starting with \"pg_\" are reserved."));
    }
    let info = SessionInfo { database: db.name.clone(), ..Default::default() };
    let txn = db.storage.begin();
    let cat = db.catalog(&txn, &info)?;
    let old = cat.sec.role(BOOTSTRAP).expect("always there");
    if old.name == name {
        return db.storage.commit(txn).map(|_| ());
    }
    if cat.sec.role_named(name).is_some() {
        return pg_err!(code::DUPLICATE_OBJECT, "role \"{name}\" already exists");
    }
    write_role(&db.storage, &txn, &Role { name: name.to_string(), ..old.clone() })?;
    db.storage.commit(txn).map(|_| ())
}
