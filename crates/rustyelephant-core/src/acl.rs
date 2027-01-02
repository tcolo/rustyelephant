//! Roles and what they may do: ports of the parts of utils/adt/acl.c
//! (lists of privileges, membership in roles), catalog/aclchk.c (the checks
//! and their errors) and utils/misc/superuser.c. The commands are in
//! roles.rs.
//!
//! Owners and privileges are not kept with the objects but in rows of their
//! own, by class and oid, and only where they differ from the default: an
//! object without one belongs to the bootstrap superuser.
//!
//! Portions Copyright (c) 1996-2026, PostgreSQL Global Development Group
//! Portions Copyright (c) 1994, Regents of the University of California

use crate::analyze::SessionInfo;
use crate::catalog::Catalog;
use crate::error::{PgError, PgResult, code};
use crate::names;
use crate::pg_err;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;

pub type AclMode = u64;
pub const INSERT: AclMode = 1;
pub const SELECT: AclMode = 1 << 1;
pub const UPDATE: AclMode = 1 << 2;
pub const DELETE: AclMode = 1 << 3;
pub const TRUNCATE: AclMode = 1 << 4;
pub const REFERENCES: AclMode = 1 << 5;
pub const TRIGGER: AclMode = 1 << 6;
pub const EXECUTE: AclMode = 1 << 7;
pub const USAGE: AclMode = 1 << 8;
pub const CREATE: AclMode = 1 << 9;
pub const TEMP: AclMode = 1 << 10;
pub const CONNECT: AclMode = 1 << 11;
pub const SET: AclMode = 1 << 12;
pub const ALTER_SYSTEM: AclMode = 1 << 13;
pub const MAINTAIN: AclMode = 1 << 14;

/// ACL_ALL_RIGHTS_STR: the letter of each privilege, from the lowest bit
const LETTERS: &str = "arwdDxtXUCTcsAm";
const NAMES: [(&str, AclMode); 16] = [
    ("INSERT", INSERT),
    ("SELECT", SELECT),
    ("UPDATE", UPDATE),
    ("DELETE", DELETE),
    ("TRUNCATE", TRUNCATE),
    ("REFERENCES", REFERENCES),
    ("TRIGGER", TRIGGER),
    ("EXECUTE", EXECUTE),
    ("USAGE", USAGE),
    ("CREATE", CREATE),
    ("TEMPORARY", TEMP),
    ("TEMP", TEMP),
    ("CONNECT", CONNECT),
    ("SET", SET),
    ("ALTER SYSTEM", ALTER_SYSTEM),
    ("MAINTAIN", MAINTAIN),
];

/// string_to_privilege() and convert_any_priv_string()
pub fn privilege(name: &str) -> Option<AclMode> {
    NAMES.iter().find(|n| n.0.eq_ignore_ascii_case(name)).map(|n| n.1)
}

/// privilege_to_string()
pub fn privilege_name(p: AclMode) -> &'static str {
    if p == TEMP { "TEMP" } else { NAMES.iter().find(|n| n.1 == p).map_or("?", |n| n.0) }
}

/// convert_aclright_to_string(), for aclexplode()
pub fn long_name(p: AclMode) -> &'static str {
    NAMES.iter().find(|n| n.1 == p).map_or("?", |n| n.0)
}

pub const PUBLIC: u32 = 0;
pub const BOOTSTRAP: u32 = 10;
pub const DATABASE_OWNER: u32 = 6171;
pub const READ_ALL_SETTINGS: u32 = 3374;
pub const READ_ALL_STATS: u32 = 3375;
pub const SIGNAL_BACKEND: u32 = 4200;
pub const CHECKPOINT: u32 = 4544;
pub const READ_SERVER_FILES: u32 = 4569;
pub const WRITE_SERVER_FILES: u32 = 4570;
pub const EXECUTE_SERVER_PROGRAM: u32 = 4571;
pub const READ_ALL_DATA: u32 = 6181;
pub const WRITE_ALL_DATA: u32 = 6182;
pub const PG_MAINTAIN: u32 = 6337;
const PG_MONITOR: u32 = 3373;

/// pg_authid.dat, without the bootstrap superuser
const PREDEFINED: [(u32, &str); 16] = [
    (3373, "pg_monitor"),
    (3374, "pg_read_all_settings"),
    (3375, "pg_read_all_stats"),
    (3377, "pg_stat_scan_tables"),
    (4200, "pg_signal_backend"),
    (4544, "pg_checkpoint"),
    (4550, "pg_use_reserved_connections"),
    (4569, "pg_read_server_files"),
    (4570, "pg_write_server_files"),
    (4571, "pg_execute_server_program"),
    (6171, "pg_database_owner"),
    (6181, "pg_read_all_data"),
    (6182, "pg_write_all_data"),
    (6304, "pg_create_subscription"),
    (6337, "pg_maintain"),
    (6392, "pg_signal_autovacuum_worker"),
];

/// The classes of the objects that have an owner and privileges
pub const CLASS_REL: u32 = 1259;
pub const CLASS_PROC: u32 = 1255;
pub const CLASS_TYPE: u32 = 1247;
pub const CLASS_OPERATOR: u32 = 2617;
pub const CLASS_OPCLASS: u32 = 2616;
pub const CLASS_OPFAMILY: u32 = 2753;
pub const CLASS_STATEXT: u32 = 3381;
pub const CLASS_PUBLICATION: u32 = 6104;
pub const CLASS_SUBSCRIPTION: u32 = 6100;
pub const CLASS_WRAPPER: u32 = 2328;
pub const CLASS_SERVER: u32 = 1417;
pub const CLASS_SCHEMA: u32 = 2615;
pub const CLASS_DATABASE: u32 = 1262;
pub const CLASS_LANGUAGE: u32 = 2612;
pub const CLASS_TABLESPACE: u32 = 1213;
pub const CLASS_TSDICT: u32 = 3600;
pub const CLASS_TSPARSER: u32 = 3601;
pub const CLASS_TSCONFIG: u32 = 3602;
pub const CLASS_TSTEMPLATE: u32 = 3764;
pub const CLASS_COLLATION: u32 = 3456;
pub const CLASS_CONVERSION: u32 = 2607;

/// ObjectType, as far as privileges go
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Column,
    Table,
    View,
    MatView,
    ForeignTable,
    Sequence,
    Index,
    Database,
    Function,
    Procedure,
    Routine,
    Language,
    Schema,
    Tablespace,
    Type,
    Domain,
    LargeObject,
    ForeignServer,
    Operator,
    Aggregate,
    OpClass,
    OpFamily,
    Statistics,
    Publication,
    Subscription,
    TsParser,
    TsDictionary,
    TsTemplate,
    TsConfig,
    ForeignDataWrapper,
    Parameter,
    EventTrigger,
    Collation,
    Conversion,
    /// constraints, triggers: "relation"
    Relation,
}

impl Kind {
    pub fn word(self) -> &'static str {
        match self {
            Kind::Column => "column",
            Kind::Table => "table",
            Kind::View => "view",
            Kind::MatView => "materialized view",
            Kind::ForeignTable => "foreign table",
            Kind::Sequence => "sequence",
            Kind::Index => "index",
            Kind::Database => "database",
            Kind::Function => "function",
            Kind::Procedure => "procedure",
            Kind::Routine => "routine",
            Kind::Language => "language",
            Kind::Schema => "schema",
            Kind::Tablespace => "tablespace",
            Kind::Type => "type",
            Kind::Domain => "domain",
            Kind::LargeObject => "large object",
            Kind::ForeignServer => "foreign server",
            Kind::Operator => "operator",
            Kind::Aggregate => "aggregate",
            Kind::OpClass => "operator class",
            Kind::Statistics => "statistics object",
            Kind::Publication => "publication",
            Kind::Subscription => "subscription",
            Kind::TsParser => "text search parser",
            Kind::TsDictionary => "text search dictionary",
            Kind::TsTemplate => "text search template",
            Kind::TsConfig => "text search configuration",
            Kind::OpFamily => "operator family",
            Kind::ForeignDataWrapper => "foreign-data wrapper",
            Kind::Parameter => "parameter",
            Kind::EventTrigger => "event trigger",
            Kind::Collation => "collation",
            Kind::Conversion => "conversion",
            Kind::Relation => "relation",
        }
    }
    /// ACL_ALL_RIGHTS_*
    pub fn all(self) -> AclMode {
        match self {
            Kind::Column => INSERT | SELECT | UPDATE | REFERENCES,
            Kind::Table | Kind::View | Kind::MatView | Kind::ForeignTable | Kind::Index | Kind::Relation => INSERT | SELECT | UPDATE | DELETE | TRUNCATE | REFERENCES | TRIGGER | MAINTAIN,
            Kind::Sequence => USAGE | SELECT | UPDATE,
            Kind::Database => CREATE | TEMP | CONNECT,
            Kind::Function | Kind::Procedure | Kind::Routine => EXECUTE,
            Kind::Schema => USAGE | CREATE,
            Kind::Tablespace => CREATE,
            Kind::LargeObject => SELECT | UPDATE,
            Kind::Parameter => SET | ALTER_SYSTEM,
            Kind::Operator | Kind::OpClass | Kind::OpFamily | Kind::Statistics | Kind::Publication | Kind::Subscription | Kind::TsParser | Kind::TsDictionary | Kind::TsTemplate | Kind::TsConfig | Kind::EventTrigger | Kind::Collation | Kind::Conversion => 0,
            Kind::Aggregate => EXECUTE,
            Kind::Language | Kind::Type | Kind::Domain | Kind::ForeignServer | Kind::ForeignDataWrapper => USAGE,
        }
    }
    /// what acldefault() gives PUBLIC
    fn world(self) -> AclMode {
        match self {
            Kind::Database => TEMP | CONNECT,
            Kind::Function | Kind::Procedure | Kind::Routine => EXECUTE,
            Kind::Language | Kind::Type | Kind::Domain => USAGE,
            _ => 0,
        }
    }
}

/// One entry of a list. The grant options are in the upper 32 bits
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AclItem {
    pub grantee: u32,
    pub grantor: u32,
    pub privs: u64,
}

impl AclItem {
    pub fn new(grantee: u32, grantor: u32, rights: AclMode, goptions: AclMode) -> AclItem {
        AclItem { grantee, grantor, privs: rights | goptions << 32 }
    }
    pub fn rights(&self) -> AclMode {
        self.privs & 0xffff_ffff
    }
    pub fn goptions(&self) -> AclMode {
        self.privs >> 32
    }
    fn matches(&self, o: &AclItem) -> bool {
        self.grantee == o.grantee && self.grantor == o.grantor
    }
}

pub type Acl = Vec<AclItem>;

/// ACL_GRANT_OPTION_FOR
fn option_for(p: AclMode) -> AclMode {
    (p & 0xffff_ffff) << 32
}

/// acldefault()
pub fn default_acl(kind: Kind, owner: u32) -> Acl {
    let mut v = Vec::new();
    if kind.world() != 0 {
        v.push(AclItem::new(PUBLIC, owner, kind.world(), 0));
    }
    if kind != Kind::Column {
        v.push(AclItem::new(owner, owner, kind.all(), 0));
    }
    v
}

fn dependent() -> PgError {
    PgError::new(code::DEPENDENT_OBJECTS_STILL_EXIST, "dependent privileges exist").with_hint("Use CASCADE to revoke them too.")
}

/// aclnewowner()
pub fn new_owner(old: &Acl, from: u32, to: u32) -> Acl {
    let mut v = old.clone();
    let mut present = false;
    for i in &mut v {
        for r in [&mut i.grantor, &mut i.grantee] {
            if *r == from {
                *r = to;
            } else if *r == to {
                present = true;
            }
        }
    }
    if present {
        let mut out: Acl = Vec::new();
        for i in v {
            match out.iter_mut().find(|o| o.matches(&i)) {
                Some(o) => o.privs |= i.privs,
                None => out.push(i),
            }
        }
        return out;
    }
    v
}

#[derive(Debug, Clone, PartialEq)]
pub struct Role {
    pub oid: u32,
    pub name: String,
    pub superuser: bool,
    pub inherit: bool,
    pub createrole: bool,
    pub createdb: bool,
    pub login: bool,
    pub replication: bool,
    pub bypassrls: bool,
    pub limit: i32,
    /// SCRAM-SHA-256$... or md5...
    pub password: Option<String>,
    /// microseconds, as in a timestamptz
    pub valid_until: Option<i64>,
    /// ALTER ROLE ... SET
    pub config: Vec<(String, String)>,
    pub comment: Option<String>,
}

impl Role {
    pub fn new(oid: u32, name: &str) -> Role {
        Role {
            oid,
            name: name.to_string(),
            superuser: false,
            inherit: true,
            createrole: false,
            createdb: false,
            login: false,
            replication: false,
            bypassrls: false,
            limit: -1,
            password: None,
            valid_until: None,
            config: vec![],
            comment: None,
        }
    }
    pub fn bootstrap(name: &str) -> Role {
        Role { superuser: true, createrole: true, createdb: true, login: true, replication: true, bypassrls: true, ..Role::new(BOOTSTRAP, name) }
    }
}

/// A pg_auth_members row
#[derive(Debug, Clone, PartialEq)]
pub struct Member {
    pub oid: u32,
    pub role: u32,
    pub member: u32,
    pub grantor: u32,
    pub admin: bool,
    pub inherit: bool,
    pub set: bool,
}

/// The owner and the privileges of an object
#[derive(Debug, Clone, PartialEq)]
pub struct Rights {
    pub owner: u32,
    /// None: the default
    pub acl: Option<Acl>,
    pub columns: BTreeMap<String, Acl>,
}

/// A pg_default_acl row
#[derive(Debug, Clone, PartialEq)]
pub struct Defaults {
    pub oid: u32,
    pub role: u32,
    /// 0: in all schemas
    pub schema: u32,
    /// r, S, f, T, n
    pub kind: char,
    pub acl: Acl,
}

/// A pg_db_role_setting row; 0: all roles, or all databases
#[derive(Debug, Clone, PartialEq)]
pub struct Setting {
    pub database: u32,
    pub role: u32,
    pub config: Vec<(String, String)>,
}

/// How roles_is_member_of() recurses
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Follow {
    /// any membership
    Members,
    /// those that inherit privileges
    Privileges,
    /// those with the SET option
    SetRole,
}

/// Everything about roles, owners and privileges
#[derive(Debug, Clone)]
pub struct Security {
    pub roles: BTreeMap<u32, Role>,
    pub members: Vec<Member>,
    pub rights: HashMap<(u32, u32), Rights>,
    pub defaults: Vec<Defaults>,
    /// ALTER DATABASE ... SET, and ALTER ROLE ... IN DATABASE ... SET
    pub settings: Vec<Setting>,
    /// everything belongs to superusers
    pub superusers_only: bool,
    /// the name of the database
    pub database: String,
}

impl Default for Security {
    fn default() -> Self {
        let mut s = Security { roles: BTreeMap::new(), members: vec![], rights: HashMap::new(), defaults: vec![], settings: vec![], superusers_only: true, database: "postgres".into() };
        s.roles.insert(BOOTSTRAP, Role::bootstrap("postgres"));
        for (oid, name) in PREDEFINED {
            s.roles.insert(oid, Role::new(oid, name));
        }
        for (oid, role) in [(10000, 3374), (10001, 3375), (10002, 3377)] {
            s.members.push(Member { oid, role, member: PG_MONITOR, grantor: BOOTSTRAP, admin: false, inherit: true, set: true });
        }
        s
    }
}

/// The columns that every table has, by -attnum - 1 (heap.c)
pub const SYSTEM_COLUMNS: [&str; 6] = ["ctid", "xmin", "cmin", "xmax", "cmax", "tableoid"];

/// Who runs the statement
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Me {
    /// GetUserId(): whose privileges count
    pub role: u32,
    /// GetOuterUserId(): that of SET ROLE, when a SECURITY DEFINER function
    /// runs
    pub outer: u32,
    pub session: u32,
    /// GetAuthenticatedUserId(): who connected
    pub auth: u32,
    /// in a SECURITY DEFINER function
    pub definer: bool,
    /// InSecurityRestrictedOperation(): what the owner of a table or
    /// materialized view made runs because somebody else maintains it. It
    /// must leave nothing behind that runs later, as that role
    pub restricted: bool,
}

impl Me {
    /// SetUserIdAndSecContext() for such an operation
    pub fn maintains_for(self, owner: u32) -> Me {
        Me { role: owner, restricted: true, ..self }
    }
}

impl Default for Me {
    fn default() -> Self {
        Me { role: BOOTSTRAP, outer: BOOTSTRAP, session: BOOTSTRAP, auth: BOOTSTRAP, definer: false, restricted: false }
    }
}

/// What a built-in relation that PUBLIC cannot read lets others do
fn builtin_relation(oid: u32) -> Option<Acl> {
    let def = crate::syscat::by_oid(oid)?;
    let all = AclItem::new(BOOTSTRAP, BOOTSTRAP, Kind::Table.all(), 0);
    Some(match def.name {
        "pg_statistic" | "pg_authid" | "pg_shadow" | "pg_statistic_ext_data" | "pg_ident_file_mappings" | "pg_file_settings" | "pg_hba_file_rules" | "pg_config" | "pg_user_mapping" | "pg_replication_origin_status"
        | "pg_subscription" | "pg_largeobject" => vec![all],
        "pg_dsm_registry_allocations" | "pg_shmem_allocations" | "pg_backend_memory_contexts" | "pg_shmem_allocations_numa" | "pg_aios" => vec![all, AclItem::new(READ_ALL_STATS, BOOTSTRAP, SELECT, 0)],
        "pg_settings" => vec![all, AclItem::new(PUBLIC, BOOTSTRAP, SELECT | UPDATE, 0)],
        _ => vec![all, AclItem::new(PUBLIC, BOOTSTRAP, SELECT, 0)],
    })
}

/// The built-in functions that PUBLIC cannot run (system_functions.sql)
fn builtin_function(oid: u32) -> Option<Acl> {
    const NOBODY: &[u32] = &[
        764, 767, 765, 6230, 2274, 3775, 3776, 3777, 6387, 2307, 6170, 6232, 3329, 3401, 6250, 2172, 2739, 3436, 2848, 6305, 3098, 3071, 3072, 2621, 2622, 2623, 3307, 2624, 3293, 3826, 6208, 3827, 3295, 3828, 6209, 2625, 3297,
        4543, 6003, 6004, 6005, 6006, 6007, 6008, 6009, 6010, 6011, 6012, 6013, 6014, 3400,
    ];
    const MONITOR: [u32; 11] = [3800, 3801, 3353, 3354, 6400, 5031, 5029, 5030, 6270, 6271, 6272];
    const STATS: [u32; 5] = [5052, 4100, 6508, 2282, 6399];
    let all = AclItem::new(BOOTSTRAP, BOOTSTRAP, EXECUTE, 0);
    if oid == 0 {
        None
    } else if NOBODY.contains(&oid) {
        Some(vec![all])
    } else if MONITOR.contains(&oid) {
        Some(vec![all, AclItem::new(PG_MONITOR, BOOTSTRAP, EXECUTE, 0)])
    } else if STATS.contains(&oid) {
        Some(vec![all, AclItem::new(READ_ALL_STATS, BOOTSTRAP, EXECUTE, 0)])
    } else {
        None
    }
}

impl Security {
    pub fn role(&self, oid: u32) -> Option<&Role> {
        self.roles.get(&oid)
    }
    pub fn role_named(&self, name: &str) -> Option<&Role> {
        self.roles.values().find(|r| r.name == name)
    }
    /// GetUserNameFromId()
    pub fn role_name(&self, oid: u32) -> String {
        self.role(oid).map_or_else(|| format!("unknown (OID={oid})"), |r| r.name.clone())
    }
    /// Is nothing refused to this role, whatever view it reads?
    pub fn allows_all(&self, role: u32) -> bool {
        self.superusers_only && self.is_superuser(role)
    }
    /// superuser_arg()
    pub fn is_superuser(&self, oid: u32) -> bool {
        oid == BOOTSTRAP || self.role(oid).is_some_and(|r| r.superuser)
    }
    pub fn database_owner(&self) -> u32 {
        self.owner(CLASS_DATABASE, crate::syscat::DATABASE_OID)
    }

    /// roles_is_member_of(): the role itself, then those it belongs to, the
    /// nearest first
    pub fn memberships(&self, role: u32, follow: Follow) -> Vec<u32> {
        self.memberships_with(role, follow, None).0
    }

    /// ... and the nearest of them that has the ADMIN option on `admin_of`
    fn memberships_with(&self, role: u32, follow: Follow, admin_of: Option<u32>) -> (Vec<u32>, Option<u32>) {
        let mut list = vec![role];
        let mut admin = None;
        let dba = self.database_owner();
        let mut k = 0;
        while k < list.len() {
            let me = list[k];
            k += 1;
            for m in self.members.iter().filter(|m| m.member == me) {
                if Some(m.role) == admin_of && m.admin && admin.is_none() {
                    admin = Some(me);
                }
                if follow == Follow::Privileges && !m.inherit || follow == Follow::SetRole && !m.set {
                    continue;
                }
                if !list.contains(&m.role) {
                    list.push(m.role);
                }
            }
            if me == dba && !list.contains(&DATABASE_OWNER) {
                list.push(DATABASE_OWNER);
            }
        }
        (list, admin)
    }

    pub fn has_privs_of(&self, member: u32, role: u32) -> bool {
        member == role || self.is_superuser(member) || self.memberships(member, Follow::Privileges).contains(&role)
    }
    pub fn can_set_role(&self, member: u32, role: u32) -> bool {
        member == role || self.is_superuser(member) || self.memberships(member, Follow::SetRole).contains(&role)
    }
    /// check_can_set_role()
    pub fn check_can_set_role(&self, member: u32, role: u32) -> PgResult<()> {
        if self.can_set_role(member, role) { Ok(()) } else { pg_err!(code::INSUFFICIENT_PRIVILEGE, "must be able to SET ROLE \"{}\"", self.role_name(role)) }
    }
    pub fn is_member(&self, member: u32, role: u32) -> bool {
        member == role || self.is_superuser(member) || self.is_member_nosuper(member, role)
    }
    pub fn is_member_nosuper(&self, member: u32, role: u32) -> bool {
        member == role || self.memberships(member, Follow::Members).contains(&role)
    }
    /// is_admin_of_role()
    pub fn is_admin(&self, member: u32, role: u32) -> bool {
        self.is_superuser(member) || member != role && self.memberships_with(member, Follow::Members, Some(role)).1.is_some()
    }
    /// select_best_admin()
    pub fn best_admin(&self, member: u32, role: u32) -> Option<u32> {
        if member == role { None } else { self.memberships_with(member, Follow::Privileges, Some(role)).1 }
    }
    /// has_admin_privs_of_role() of user.c
    pub fn has_admin_privs(&self, member: u32, role: u32) -> bool {
        self.is_superuser(member) || self.best_admin(member, role).is_some()
    }

    // ------------------------------------------------------------------
    // Objects
    // ------------------------------------------------------------------

    pub fn owner(&self, class: u32, oid: u32) -> u32 {
        if class == CLASS_TYPE && oid >= crate::pgcat::FIRST_NORMAL_OID {
            let range = crate::pgcat::get_multirange_range(oid);
            if range != 0 {
                return self.owner(class, range);
            }
        }
        match self.rights.get(&(class, oid)) {
            Some(r) => r.owner,
            None if class == CLASS_SCHEMA && oid == crate::syscat::NS_PUBLIC => DATABASE_OWNER,
            None => BOOTSTRAP,
        }
    }

    pub fn owns(&self, role: u32, class: u32, oid: u32) -> bool {
        self.is_superuser(role) || self.has_privs_of(role, self.owner(class, oid))
    }

    /// The list that the catalog shows. None: the default holds
    pub fn stored(&self, class: u32, oid: u32) -> Option<Acl> {
        if let Some(r) = self.rights.get(&(class, oid)) {
            return r.acl.clone();
        }
        self.initial(class, oid)
    }

    /// The privileges that initdb gave
    pub fn initial(&self, class: u32, oid: u32) -> Option<Acl> {
        let both = |o: u32| Some(vec![AclItem::new(o, o, USAGE | CREATE, 0), AclItem::new(PUBLIC, o, USAGE, 0)]);
        match class {
            CLASS_SCHEMA if oid == crate::syscat::NS_PUBLIC => both(DATABASE_OWNER),
            CLASS_SCHEMA if oid == crate::syscat::NS_PG_CATALOG || oid == crate::syscat::NS_INFORMATION_SCHEMA => both(BOOTSTRAP),
            CLASS_REL if oid < crate::pgcat::FIRST_NORMAL_OID => builtin_relation(oid),
            CLASS_PROC if oid < crate::pgcat::FIRST_NORMAL_OID => builtin_function(oid),
            _ => None,
        }
    }

    pub fn acl(&self, kind: Kind, class: u32, oid: u32) -> Acl {
        self.stored(class, oid).unwrap_or_else(|| default_acl(kind, self.owner(class, oid)))
    }

    /// aclmask()
    pub fn mask(&self, acl: &Acl, role: u32, owner: u32, mask: AclMode, all: bool) -> AclMode {
        let options = mask & 0xffff_ffff_0000_0000;
        let done = |r: AclMode| if all { r == mask } else { r != 0 };
        let mut result = 0;
        if mask == 0 {
            return 0;
        }
        if options != 0 && self.has_privs_of(role, owner) {
            result = options;
            if done(result) {
                return result;
            }
        }
        for i in acl.iter().filter(|i| i.grantee == PUBLIC || i.grantee == role) {
            result |= i.privs & mask;
            if done(result) {
                return result;
            }
        }
        for i in acl.iter().filter(|i| i.grantee != PUBLIC && i.grantee != role) {
            if i.privs & mask & !result != 0 && self.has_privs_of(role, i.grantee) {
                result |= i.privs & mask;
                if done(result) {
                    return result;
                }
            }
        }
        result
    }

    /// aclmask_direct()
    fn mask_direct(&self, acl: &Acl, role: u32, owner: u32, mask: AclMode) -> AclMode {
        let mut result = if role == owner { mask & 0xffff_ffff_0000_0000 } else { 0 };
        for i in acl.iter().filter(|i| i.grantee == role) {
            result |= i.privs & mask;
        }
        result
    }

    /// pg_class_aclmask(), pg_namespace_aclmask(), object_aclmask()
    pub fn object_mask(&self, kind: Kind, class: u32, oid: u32, role: u32, mask: AclMode, all: bool) -> AclMode {
        let mut mask = mask;
        if class == CLASS_REL && oid < crate::pgcat::FIRST_NORMAL_OID && oid != 0 && !self.is_superuser(role) && crate::syscat::by_oid(oid).is_some_and(|d| d.kind != 'v') {
            mask &= !(INSERT | UPDATE | DELETE | TRUNCATE | USAGE);
        }
        if self.is_superuser(role) {
            return mask;
        }
        let mut r = self.mask(&self.acl(kind, class, oid), role, self.owner(class, oid), mask, all);
        let has = |x: u32| self.has_privs_of(role, x);
        if class == CLASS_REL {
            if mask & SELECT != 0 && r & SELECT == 0 && has(READ_ALL_DATA) {
                r |= SELECT;
            }
            let dml = INSERT | UPDATE | DELETE;
            if mask & dml != 0 && r & dml == 0 && has(WRITE_ALL_DATA) {
                r |= mask & dml;
            }
            if mask & MAINTAIN != 0 && r & MAINTAIN == 0 && has(PG_MAINTAIN) {
                r |= MAINTAIN;
            }
        }
        if class == CLASS_SCHEMA && mask & USAGE != 0 && r & USAGE == 0 && (has(READ_ALL_DATA) || has(WRITE_ALL_DATA)) {
            r |= USAGE;
        }
        r
    }

    /// object_aclcheck(): any of these
    pub fn allows(&self, kind: Kind, class: u32, oid: u32, role: u32, mask: AclMode) -> bool {
        self.object_mask(kind, class, oid, role, mask, false) != 0
    }

    /// The privileges on a column alone (pg_attribute_aclmask())
    pub fn column_allows(&self, oid: u32, column: &str, role: u32, mask: AclMode) -> bool {
        if self.is_superuser(role) {
            return true;
        }
        // (system_views.sql: all but the connection string)
        if oid == CLASS_SUBSCRIPTION && mask & SELECT != 0 && column != "subconninfo" {
            return true;
        }
        let Some(a) = self.rights.get(&(CLASS_REL, oid)).and_then(|r| r.columns.get(column)) else { return false };
        self.mask(a, role, self.owner(CLASS_REL, oid), mask, false) != 0
    }

    /// The privileges on a schema; those on a temporary one are those on the
    /// database's temporary tables
    pub fn schema_allows(&self, name: &str, oid: u32, role: u32, mask: AclMode) -> bool {
        if self.is_superuser(role) {
            return true;
        }
        if names::is_temp(name) {
            return mask & USAGE != 0 || self.allows(Kind::Database, CLASS_DATABASE, crate::syscat::DATABASE_OID, role, TEMP);
        }
        self.allows(Kind::Schema, CLASS_SCHEMA, oid, role, mask)
    }

    // ------------------------------------------------------------------
    // Changing lists
    // ------------------------------------------------------------------

    /// aclupdate(). `add`: grant, or revoke
    fn update(&self, old: &Acl, m: &AclItem, add: bool, owner: u32, cascade: bool) -> PgResult<Acl> {
        if add && m.goptions() != 0 {
            self.check_circularity(old, m, owner)?;
        }
        let mut v = old.clone();
        let at = v.iter().position(|i| i.matches(m)).unwrap_or_else(|| {
            v.push(AclItem { privs: 0, ..*m });
            v.len() - 1
        });
        let before = v[at];
        if add {
            v[at].privs |= m.privs;
        } else {
            v[at].privs &= !m.privs;
        }
        let after = v[at];
        if after.privs == 0 {
            v.remove(at);
        }
        let lost = before.goptions() & !after.goptions();
        if lost != 0 {
            v = self.recursive_revoke(v, m.grantee, lost, owner, cascade)?;
        }
        Ok(v)
    }

    fn check_circularity(&self, old: &Acl, m: &AclItem, owner: u32) -> PgResult<()> {
        if m.grantor == owner {
            return Ok(());
        }
        let mut acl = old.clone();
        while let Some(i) = acl.iter().find(|i| i.grantee == m.grantee && i.goptions() != 0).copied() {
            acl = self.update(&acl, &i, false, owner, true)?;
        }
        let own = self.mask(&acl, m.grantor, owner, option_for(m.goptions()), true) >> 32;
        if m.goptions() & !own != 0 {
            return pg_err!(code::INVALID_GRANT_OPERATION, "grant options cannot be granted back to your own grantor");
        }
        Ok(())
    }

    fn recursive_revoke(&self, mut acl: Acl, grantee: u32, privs: AclMode, owner: u32, cascade: bool) -> PgResult<Acl> {
        if grantee == owner {
            return Ok(acl);
        }
        let still = self.mask(&acl, grantee, owner, option_for(privs), true) >> 32;
        let privs = privs & !still;
        if privs == 0 {
            return Ok(acl);
        }
        while let Some(i) = acl.iter().find(|i| i.grantor == grantee && i.rights() & privs != 0).copied() {
            if !cascade {
                return Err(dependent());
            }
            acl = self.update(&acl, &AclItem::new(i.grantee, grantee, privs, privs), false, owner, cascade)?;
        }
        Ok(acl)
    }

    /// merge_acl_with_grant()
    #[allow(clippy::too_many_arguments)]
    pub fn merge(&self, old: Acl, grant: bool, option: bool, cascade: bool, grantees: &[u32], privs: AclMode, grantor: u32, owner: u32) -> PgResult<Acl> {
        let mut acl = old;
        for g in grantees {
            if grant && option && *g == PUBLIC {
                return pg_err!(code::INVALID_GRANT_OPERATION, "grant options can only be granted to roles");
            }
            let item = AclItem::new(*g, grantor, if grant || !option { privs } else { 0 }, if !grant || option { privs } else { 0 });
            acl = self.update(&acl, &item, grant, owner, cascade)?;
        }
        Ok(acl)
    }

    /// select_best_grantor(): who grants, and which grant options he has
    pub fn best_grantor(&self, me: u32, by: Option<u32>, privs: AclMode, acl: &Acl, owner: u32) -> PgResult<(u32, AclMode)> {
        let needed = option_for(privs);
        if let Some(g) = by {
            if !self.has_privs_of(me, g) {
                return pg_err!(code::INSUFFICIENT_PRIVILEGE, "must inherit privileges of role \"{}\"", self.role_name(g));
            }
            return Ok((g, self.mask_direct(acl, g, owner, needed) >> 32));
        }
        if me == owner || self.is_superuser(me) {
            return Ok((owner, privs));
        }
        let mut best = (me, 0u64);
        for r in self.memberships(me, Follow::Privileges) {
            let p = self.mask_direct(acl, r, owner, needed);
            if p == needed {
                return Ok((r, p >> 32));
            }
            if p.count_ones() > best.1.count_ones() {
                best = (r, p >> 32);
            }
        }
        Ok(best)
    }

    /// get_user_default_acl(): the privileges of a new object
    pub fn new_object(&self, kind: Kind, owner: u32, schema: u32) -> PgResult<Option<Acl>> {
        let letter = match kind {
            Kind::Table | Kind::View | Kind::MatView => 'r',
            Kind::Sequence => 'S',
            Kind::Function => 'f',
            Kind::Type => 'T',
            Kind::Schema => 'n',
            Kind::LargeObject => 'L',
            _ => return Ok(None),
        };
        let find = |s: u32| self.defaults.iter().find(|d| d.role == owner && d.schema == s && d.kind == letter).map(|d| &d.acl);
        let (global, local) = (find(0), if schema == 0 { None } else { find(schema) });
        if global.is_none() && local.is_none() {
            return Ok(None);
        }
        let default = default_acl(kind, owner);
        // aclmerge()
        let mut acl = global.cloned().unwrap_or_else(|| default.clone());
        for i in local.into_iter().flatten() {
            acl = self.update(&acl, i, true, owner, false)?;
        }
        Ok(if same(&acl, &default) { None } else { Some(sorted(acl)) })
    }

    // ------------------------------------------------------------------
    // Text
    // ------------------------------------------------------------------

    /// aclitemout()
    pub fn item_text(&self, i: &AclItem) -> String {
        let id = |oid: u32| match self.role(oid) {
            Some(r) => {
                if r.name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') { r.name.clone() } else { format!("\"{}\"", r.name.replace('"', "\"\"")) }
            }
            None => oid.to_string(),
        };
        let mut s = if i.grantee == PUBLIC { String::new() } else { id(i.grantee) };
        s.push('=');
        for (k, c) in LETTERS.chars().enumerate() {
            if i.rights() & 1 << k != 0 {
                s.push(c);
            }
            if i.goptions() & 1 << k != 0 {
                s.push('*');
            }
        }
        s.push('/');
        s.push_str(&id(i.grantor));
        s
    }

    /// aclitemin(); and a word about what was left out
    pub fn item_from_text(&self, s: &str) -> PgResult<(AclItem, Option<String>)> {
        fn id(s: &str) -> (String, &str) {
            let mut out = String::new();
            let mut quoted = false;
            let mut it = s.trim_start().char_indices().peekable();
            let t = s.trim_start();
            let mut end = t.len();
            while let Some((at, c)) = it.next() {
                if c == '"' {
                    if quoted && it.peek().is_some_and(|n| n.1 == '"') {
                        out.push('"');
                        it.next();
                    } else {
                        quoted = !quoted;
                    }
                } else if quoted || c.is_alphanumeric() || c == '_' {
                    out.push(c);
                } else {
                    end = at;
                    break;
                }
            }
            (out, t[end..].trim_start())
        }
        let bad = |m: String| PgError::new(code::INVALID_TEXT_REPRESENTATION, m);
        let missing = |n: &str| PgError::new(code::UNDEFINED_OBJECT, format!("role \"{n}\" does not exist"));
        let (mut name, mut rest) = id(s);
        if !rest.starts_with('=') {
            if name != "group" && name != "user" {
                return Err(bad(format!("unrecognized key word: \"{name}\"")).with_hint("ACL key word must be \"group\" or \"user\"."));
            }
            (name, rest) = id(rest);
            if name.is_empty() {
                return Err(bad("missing name".into()).with_hint("A name must follow the \"group\" or \"user\" key word."));
            }
        }
        // (one that was dropped shows as its oid)
        let named = |n: &str| self.role_named(n).map(|r| r.oid).or_else(|| n.parse().ok()).ok_or_else(|| missing(n));
        let Some(rest) = rest.strip_prefix('=') else { return Err(bad("missing \"=\" sign".into())) };
        let grantee = if name.is_empty() { PUBLIC } else { named(&name)? };
        let (mut privs, mut options, mut read) = (0u64, 0u64, 0u64);
        let mut end = rest.len();
        for (at, c) in rest.char_indices() {
            if c == '*' {
                options |= read;
            } else if let Some(k) = LETTERS.find(c) {
                read = 1 << k;
                privs |= read;
            } else if c.is_ascii_alphabetic() {
                return Err(bad(format!("invalid mode character: must be one of \"{LETTERS}\"")));
            } else {
                end = at;
                break;
            }
        }
        let mut rest = &rest[end..];
        let (grantor, note) = if let Some(r) = rest.strip_prefix('/') {
            let (g, r) = id(r);
            rest = r;
            if g.is_empty() {
                return Err(bad("a name must follow the \"/\" sign".into()));
            }
            (named(&g)?, None)
        } else {
            (BOOTSTRAP, Some(format!("defaulting grantor to user ID {BOOTSTRAP}")))
        };
        if !rest.trim().is_empty() {
            return Err(bad("extra garbage at the end of the ACL specification".into()));
        }
        Ok((AclItem::new(grantee, grantor, privs, options), note))
    }
}

/// aclitemsort()
pub fn sorted(mut a: Acl) -> Acl {
    a.sort_by_key(|i| (i.grantee, i.grantor, i.privs));
    a
}

pub fn same(a: &Acl, b: &Acl) -> bool {
    sorted(a.clone()) == sorted(b.clone())
}

// ----------------------------------------------------------------------
// Errors
// ----------------------------------------------------------------------

/// aclcheck_error(ACLCHECK_NO_PRIV)
pub fn denied(kind: Kind, name: &str) -> PgError {
    PgError::new(code::INSUFFICIENT_PRIVILEGE, format!("permission denied for {} {name}", kind.word()))
}

/// aclcheck_error(ACLCHECK_NOT_OWNER)
pub fn not_owner(kind: Kind, name: &str) -> PgError {
    PgError::new(code::INSUFFICIENT_PRIVILEGE, format!("must be owner of {} {name}", kind.word()))
}

// ----------------------------------------------------------------------
// What a query needs (RTEPermissionInfo, ExecCheckPermissions())
// ----------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
pub struct Need {
    pub oid: u32,
    pub name: String,
    pub kind: Kind,
    pub mode: AclMode,
    /// the whole row is read
    pub whole: bool,
    pub selected: BTreeSet<String>,
    pub inserted: BTreeSet<String>,
    pub updated: BTreeSet<String>,
    /// whose privileges count: the owner of the view it is in
    pub as_role: Option<u32>,
    /// the relation is what a statement changes
    pub target: bool,
    /// how many views it is inside of
    pub inside: usize,
    /// how deeply its query is nested: outer ones are checked first
    pub depth: usize,
    /// all columns, for a whole row
    pub columns: Arc<Vec<String>>,
}

impl Need {
    pub fn new(oid: u32, key: &str, kind: Kind, mode: AclMode, columns: Vec<String>) -> Need {
        Need {
            oid,
            name: names::bare(key).to_string(),
            kind,
            mode,
            whole: false,
            selected: BTreeSet::new(),
            inserted: BTreeSet::new(),
            updated: BTreeSet::new(),
            as_role: None,
            target: false,
            inside: 0,
            depth: 0,
            columns: Arc::new(columns),
        }
    }

    /// ExecCheckOneRelPerms()
    fn granted(&self, sec: &Security, me: u32) -> bool {
        let role = self.as_role.unwrap_or(me);
        if sec.is_superuser(role) || self.mode == 0 {
            return true;
        }
        let left = self.mode & !sec.object_mask(self.kind, CLASS_REL, self.oid, role, self.mode, true);
        if left == 0 {
            return true;
        }
        if left & !(SELECT | INSERT | UPDATE) != 0 {
            return false;
        }
        let column = |c: &String, p: AclMode| sec.column_allows(self.oid, c, role, p);
        let modified = |set: &BTreeSet<String>, p: AclMode| if set.is_empty() { self.columns.iter().any(|c| column(c, p)) } else { set.iter().all(|c| column(c, p)) };
        if left & SELECT != 0 {
            if self.whole && !self.columns.iter().all(|c| column(c, SELECT)) {
                return false;
            }
            if !self.whole && !modified(&self.selected, SELECT) {
                return false;
            }
        }
        (left & INSERT == 0 || modified(&self.inserted, INSERT)) && (left & UPDATE == 0 || modified(&self.updated, UPDATE))
    }
}

/// ExecCheckPermissions(), then the functions that are called
pub fn check(cat: &Catalog, info: &SessionInfo, needs: &[Need], called: &BTreeSet<u32>) -> PgResult<()> {
    let sec = &cat.sec;
    let mut list: Vec<&Need> = needs.iter().collect();
    list.sort_by_key(|n| n.depth);
    for n in list {
        if !n.granted(sec, info.me.role) {
            return Err(denied(n.kind, &n.name));
        }
    }
    if !sec.is_superuser(info.me.role) {
        for o in called {
            match cat.functions.get(o) {
                Some(f) => check_function(cat, info, f)?,
                None if sec.allows(Kind::Function, CLASS_PROC, *o, info.me.role, EXECUTE) => {}
                None => return Err(denied(Kind::Function, crate::pgcat::proc_row(*o).map_or("?", |p| p.name))),
            }
        }
    }
    Ok(())
}

/// ExecInitFunc()'s check
pub fn check_function(cat: &Catalog, info: &SessionInfo, f: &crate::functions::Function) -> PgResult<()> {
    if cat.sec.allows(Kind::Function, CLASS_PROC, f.oid, info.me.role, EXECUTE) {
        return Ok(());
    }
    Err(denied(if f.agg.is_some() { Kind::Aggregate } else if f.procedure { Kind::Procedure } else { Kind::Function }, names::bare(&f.name)))
}

pub fn table_kind(t: &crate::catalog::Table) -> Kind {
    if t.matview.is_some() {
        Kind::MatView
    } else if t.foreign.is_some() {
        Kind::ForeignTable
    } else {
        Kind::Table
    }
}

/// The kind and oid of a relation (get_relkind_objtype())
pub fn relation(cat: &Catalog, key: &str) -> Option<(Kind, u32)> {
    cat.tables
        .get(key)
        .map(|t| (table_kind(t), t.oid))
        .or_else(|| cat.views.get(key).map(|v| (Kind::View, v.oid)))
        .or_else(|| cat.sequences.get(key).map(|s| (Kind::Sequence, s.oid)))
        .or_else(|| cat.broken.get(key).map(|b| (if b.view { Kind::View } else { Kind::Table }, b.oid)))
        .or_else(|| crate::syscat::lookup(key).map(|d| (if d.kind == 'v' { Kind::View } else { Kind::Table }, d.oid)))
}

/// RangeVarCallbackOwnsRelation() and its relatives
pub fn check_owner(cat: &Catalog, info: &SessionInfo, key: &str) -> PgResult<()> {
    match relation(cat, key) {
        Some((kind, oid)) if !cat.sec.owns(info.me.role, CLASS_REL, oid) => Err(not_owner(kind, names::bare(key))),
        _ => Ok(()),
    }
}

/// pg_class_aclcheck() of a command
pub fn check_relation(cat: &Catalog, info: &SessionInfo, key: &str, mode: AclMode) -> PgResult<()> {
    match relation(cat, key) {
        Some((kind, oid)) if !cat.sec.allows(kind, CLASS_REL, oid, info.me.role, mode) => Err(denied(kind, names::bare(key))),
        _ => Ok(()),
    }
}

/// May something be created in the schema of this key?
pub fn check_create(cat: &Catalog, info: &SessionInfo, key: &str) -> PgResult<()> {
    let s = names::schema_of(key);
    if cat.sec.is_superuser(info.me.role) {
        return Ok(());
    }
    if names::is_temp(s) {
        if !cat.sec.allows(Kind::Database, CLASS_DATABASE, crate::syscat::DATABASE_OID, info.me.role, TEMP) {
            return pg_err!(code::INSUFFICIENT_PRIVILEGE, "permission denied to create temporary tables in database \"{}\"", info.database);
        }
        return Ok(());
    }
    match cat.schemas.get(s) {
        Some(x) if !cat.sec.schema_allows(s, x.oid, info.me.role, CREATE) => Err(denied(Kind::Schema, s)),
        _ => Ok(()),
    }
}

/// aclcheck_error_type(): USAGE on the type of a new column or argument
pub fn check_type(cat: &Catalog, info: &SessionInfo, ty: &crate::types::DataType) -> PgResult<()> {
    let mut t = ty;
    while let crate::types::DataType::Array(e) = t {
        t = e;
    }
    let oid = t.oid();
    // a multirange type has the owner and the privileges of its range type
    let of = Some(crate::pgcat::get_multirange_range(oid)).filter(|r| *r != 0).unwrap_or(oid);
    if oid >= crate::pgcat::FIRST_NORMAL_OID && crate::pgtype::relation_of(oid).is_none() && !cat.sec.allows(Kind::Type, CLASS_TYPE, of, info.me.role, USAGE) {
        return Err(denied(Kind::Type, &crate::pgcat::format_type_be(oid)));
    }
    Ok(())
}
