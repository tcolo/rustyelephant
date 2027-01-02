//! What the catalogs show of roles, owners and privileges, and the
//! functions that ask about them (utils/adt/acl.c).
//!
//! Portions Copyright (c) 1996-2026, PostgreSQL Global Development Group
//! Portions Copyright (c) 1994, Regents of the University of California

use crate::acl::*;
use crate::analyze::SessionInfo;
use crate::catalog::{Catalog, Row};
use crate::error::{PgError, PgResult, code};
use crate::names;
use crate::pg_err;
use crate::syscat::{self, DATABASE_OID, RelDef, row};
use crate::types::{ArrayVal, DataType, Datum, RegKind};
use std::collections::BTreeMap;

fn t(s: impl Into<String>) -> Datum {
    Datum::Text(s.into())
}
fn o(v: u32) -> Datum {
    Datum::Oid(v)
}
fn b(v: bool) -> Datum {
    Datum::Bool(v)
}
fn yn(v: bool) -> Datum {
    t(if v { "YES" } else { "NO" })
}
fn texts(v: Vec<String>) -> Datum {
    ArrayVal::new(v.into_iter().map(t).collect(), &DataType::Text)
}

/// A list as aclitem[]. None: null
pub fn shown(sec: &Security, a: Option<&Acl>) -> Datum {
    a.map_or(Datum::Null, |a| ArrayVal::new(a.iter().map(|i| t(sec.item_text(i))).collect(), &DataType::AclItem))
}

fn config(c: &[(String, String)]) -> Datum {
    if c.is_empty() { Datum::Null } else { texts(c.iter().map(|(n, v)| format!("{n}={v}")).collect()) }
}

/// The relations of the catalog that this module has all of. None: another
pub fn rows(def: &RelDef, cat: &Catalog, sess: &SessionInfo) -> Option<Vec<Row>> {
    let cols = syscat::columns(def);
    let sec = &cat.sec;
    let me = sess.me.role;
    let mut out = Vec::new();
    // (two relations that differ in a column share the code)
    let mut push = |mut v: Vec<(&str, Datum)>| {
        v.retain(|x| cols.iter().any(|c| c.0 == x.0));
        out.push(row(cols, v));
    };
    match (def.schema, def.name) {
        ("pg_catalog", "pg_authid" | "pg_roles") => {
            for r in sec.roles.values() {
                push(vec![
                    ("oid", o(r.oid)),
                    ("rolname", t(&r.name)),
                    ("rolsuper", b(r.superuser)),
                    ("rolinherit", b(r.inherit)),
                    ("rolcreaterole", b(r.createrole)),
                    ("rolcreatedb", b(r.createdb)),
                    ("rolcanlogin", b(r.login)),
                    ("rolreplication", b(r.replication)),
                    ("rolbypassrls", b(r.bypassrls)),
                    ("rolconnlimit", Datum::Int4(r.limit)),
                    ("rolpassword", if def.name == "pg_roles" { t("********") } else { r.password.as_ref().map_or(Datum::Null, t) }),
                    ("rolvaliduntil", r.valid_until.map_or(Datum::Null, Datum::TimestampTz)),
                    ("rolconfig", config(&r.config)),
                ]);
            }
        }
        ("pg_catalog", "pg_user" | "pg_shadow") => {
            for r in sec.roles.values().filter(|r| r.login) {
                push(vec![
                    ("usename", t(&r.name)),
                    ("usesysid", o(r.oid)),
                    ("usecreatedb", b(r.createdb)),
                    ("usesuper", b(r.superuser)),
                    ("userepl", b(r.replication)),
                    ("usebypassrls", b(r.bypassrls)),
                    ("passwd", if def.name == "pg_user" { t("********") } else { r.password.as_ref().map_or(Datum::Null, t) }),
                    ("valuntil", r.valid_until.map_or(Datum::Null, Datum::TimestampTz)),
                    ("useconfig", config(&r.config)),
                ]);
            }
        }
        ("pg_catalog", "pg_group") => {
            for r in sec.roles.values().filter(|r| !r.login) {
                let list = sec.members.iter().filter(|m| m.role == r.oid).map(|m| o(m.member)).collect();
                push(vec![("groname", t(&r.name)), ("grosysid", o(r.oid)), ("grolist", ArrayVal::new(list, &DataType::Oid))]);
            }
        }
        ("pg_catalog", "pg_auth_members") => {
            for m in &sec.members {
                push(vec![("oid", o(m.oid)), ("roleid", o(m.role)), ("member", o(m.member)), ("grantor", o(m.grantor)), ("admin_option", b(m.admin)), ("inherit_option", b(m.inherit)), ("set_option", b(m.set))]);
            }
        }
        ("pg_catalog", "pg_db_role_setting") => {
            for r in sec.roles.values().filter(|r| !r.config.is_empty()) {
                push(vec![("setdatabase", o(0)), ("setrole", o(r.oid)), ("setconfig", config(&r.config))]);
            }
            for s in &sec.settings {
                push(vec![("setdatabase", o(s.database)), ("setrole", o(s.role)), ("setconfig", config(&s.config))]);
            }
        }
        ("pg_catalog", "pg_default_acl") => {
            for d in &sec.defaults {
                push(vec![("oid", o(d.oid)), ("defaclrole", o(d.role)), ("defaclnamespace", o(d.schema)), ("defaclobjtype", t(d.kind.to_string())), ("defaclacl", shown(sec, Some(&d.acl)))]);
            }
        }
        ("pg_catalog", "pg_shdescription") => {
            for x in cat.tablespaces.iter().filter(|x| x.comment.is_some()) {
                push(vec![("objoid", o(x.oid)), ("classoid", o(CLASS_TABLESPACE)), ("description", x.comment.as_ref().map_or(Datum::Null, t))]);
            }
            for r in sec.roles.values().filter(|r| r.comment.is_some()) {
                push(vec![("objoid", o(r.oid)), ("classoid", o(1260)), ("description", r.comment.as_ref().map_or(Datum::Null, t))]);
            }
        }
        ("pg_catalog", "pg_shdepend") => {
            for x in &cat.tablespaces {
                for (oid, ..) in crate::tablespace::dependents(cat, x.oid) {
                    push(vec![("dbid", o(DATABASE_OID)), ("classid", o(CLASS_REL)), ("objid", o(oid)), ("objsubid", Datum::Int4(0)), ("refclassid", o(CLASS_TABLESPACE)), ("refobjid", o(x.oid)), ("deptype", t(&"t".to_string()))]);
                }
            }
            for (class, oid, sub, role, kind) in crate::roles::shared_dependencies(cat) {
                let shared = matches!(class, CLASS_DATABASE | CLASS_TABLESPACE | 1261);
                push(vec![
                    ("dbid", o(if shared { 0 } else { DATABASE_OID })),
                    ("classid", o(class)),
                    ("objid", o(oid)),
                    ("objsubid", Datum::Int4(sub as i32)),
                    ("refclassid", o(1260)),
                    ("refobjid", o(role)),
                    ("deptype", t(kind.to_string())),
                ]);
            }
        }
        ("pg_catalog", "pg_init_privs") => {
            let mut add = |class: u32, oid: u32| {
                if let Some(a) = sec.initial(class, oid) {
                    push(vec![("objoid", o(oid)), ("classoid", o(class)), ("objsubid", Datum::Int4(0)), ("privtype", t("i")), ("initprivs", shown(sec, Some(&a)))]);
                }
            };
            for s in [syscat::NS_PG_CATALOG, syscat::NS_PUBLIC, syscat::NS_INFORMATION_SCHEMA] {
                add(CLASS_SCHEMA, s);
            }
            for d in syscat::all_relations() {
                add(CLASS_REL, d.oid);
            }
            for p in crate::pgcat::data::PROCS {
                add(CLASS_PROC, p.oid);
            }
        }
        ("information_schema", "enabled_roles") => {
            for r in sec.roles.values().filter(|r| sec.has_privs_of(me, r.oid)) {
                push(vec![("role_name", t(&r.name))]);
            }
        }
        ("information_schema", "applicable_roles" | "administrable_role_authorizations") => {
            let mut list: Vec<(u32, u32, bool)> = sec.members.iter().map(|m| (m.member, m.role, m.admin)).collect();
            list.push((sec.database_owner(), DATABASE_OWNER, false));
            list.sort();
            list.dedup();
            for (member, role, admin) in list {
                if sec.has_privs_of(me, member) && (admin || def.name == "applicable_roles") {
                    push(vec![("grantee", t(sec.role_name(member))), ("role_name", t(sec.role_name(role))), ("is_grantable", yn(admin))]);
                }
            }
        }
        ("information_schema", n) => {
            let enabled = n.starts_with("role_") && n.ends_with("_grants");
            let what = match n {
                "table_privileges" | "role_table_grants" => CLASS_REL,
                "column_privileges" | "role_column_grants" => 1249,
                "routine_privileges" | "role_routine_grants" => CLASS_PROC,
                "udt_privileges" | "role_udt_grants" => CLASS_TYPE,
                "usage_privileges" | "role_usage_grants" => 0,
                _ => return None,
            };
            // who sees a grant: those with the privileges of either side
            let has = |r: u32| r != PUBLIC && sec.has_privs_of(me, r);
            let sees = |i: &AclItem| has(i.grantor) || has(i.grantee) || i.grantee == PUBLIC && !enabled;
            let name = |r: u32| t(if r == PUBLIC { "PUBLIC".to_string() } else { sec.role_name(r) });
            let grants = |a: &Acl, only: AclMode, owner: u32| -> Vec<(AclItem, &'static str, bool)> {
                let mut v = Vec::new();
                for i in a.iter().filter(|i| sees(i)) {
                    for (p, w) in listed(i.rights() & only) {
                        v.push((*i, w, i.goptions() & p != 0 || i.grantee != PUBLIC && sec.has_privs_of(i.grantee, owner)));
                    }
                }
                v
            };
            match what {
                CLASS_REL | 1249 => {
                    for (key, kind, oid, columns) in relations(cat, sess) {
                        if kind == Kind::Sequence {
                            continue;
                        }
                        let owner = sec.owner(CLASS_REL, oid);
                        let acl = sec.acl(Kind::Table, CLASS_REL, oid);
                        let place = |v: &mut Vec<(&str, Datum)>, g: &AclItem, w: &str, grantable: bool| {
                            v.extend([
                                ("grantor", name(g.grantor)),
                                ("grantee", name(g.grantee)),
                                ("table_catalog", t(&sess.database)),
                                ("table_schema", t(names::schema_of(&key))),
                                ("table_name", t(names::bare(&key))),
                                ("privilege_type", t(w)),
                                ("is_grantable", yn(grantable)),
                            ]);
                        };
                        if what == CLASS_REL {
                            for (g, w, grantable) in grants(&acl, INSERT | SELECT | UPDATE | DELETE | TRUNCATE | REFERENCES | TRIGGER, owner) {
                                let mut v = vec![("with_hierarchy", yn(w == "SELECT"))];
                                place(&mut v, &g, w, grantable);
                                push(v);
                            }
                            continue;
                        }
                        let some = SELECT | INSERT | UPDATE | REFERENCES;
                        for c in columns {
                            let mut list = grants(&acl, some, owner);
                            if let Some(a) = sec.rights.get(&(CLASS_REL, oid)).and_then(|r| r.columns.get(&c)) {
                                list.extend(grants(a, some, owner));
                            }
                            // (UNION)
                            let mut seen = Vec::new();
                            for (g, w, grantable) in list {
                                let k = (g.grantor, g.grantee, w, grantable);
                                if seen.contains(&k) {
                                    continue;
                                }
                                seen.push(k);
                                let mut v = vec![("column_name", t(&c))];
                                place(&mut v, &g, w, grantable);
                                push(v);
                            }
                        }
                    }
                }
                CLASS_PROC => {
                    for f in cat.functions.values() {
                        let bare = names::bare(&f.name);
                        for (g, w, grantable) in grants(&sec.acl(Kind::Function, CLASS_PROC, f.oid), EXECUTE, sec.owner(CLASS_PROC, f.oid)) {
                            push(vec![
                                ("grantor", name(g.grantor)),
                                ("grantee", name(g.grantee)),
                                ("specific_catalog", t(&sess.database)),
                                ("specific_schema", t(names::schema_of(&f.name))),
                                ("specific_name", t(format!("{bare}_{}", f.oid))),
                                ("routine_catalog", t(&sess.database)),
                                ("routine_schema", t(names::schema_of(&f.name))),
                                ("routine_name", t(bare)),
                                ("privilege_type", t(w)),
                                ("is_grantable", yn(grantable)),
                            ]);
                        }
                    }
                }
                CLASS_TYPE => {
                    for y in cat.types.list().into_iter().filter(|y| y.composite().is_some()) {
                        // (the row type of a table is its owner's)
                        let relid = y.composite().map_or(0, |c| c.relid);
                        let owner = if y.own() { sec.owner(CLASS_TYPE, y.oid) } else { sec.owner(CLASS_REL, relid) };
                        let acl = sec.stored(CLASS_TYPE, y.oid).unwrap_or_else(|| default_acl(Kind::Type, owner));
                        for (g, _, grantable) in grants(&acl, USAGE, owner) {
                            push(vec![
                                ("grantor", name(g.grantor)),
                                ("grantee", name(g.grantee)),
                                ("udt_catalog", t(&sess.database)),
                                ("udt_schema", t(names::schema_of(&y.key))),
                                ("udt_name", t(names::bare(&y.key))),
                                ("privilege_type", t("TYPE USAGE")),
                                ("is_grantable", yn(grantable)),
                            ]);
                        }
                    }
                }
                _ => {
                    // (collations, which everybody can use, are left out)
                    let domains = cat.types.list().into_iter().filter(|y| y.own() && y.domain().is_some()).map(|y| (y.key.clone(), "DOMAIN", Kind::Type, CLASS_TYPE, y.oid)).collect::<Vec<_>>();
                    let sequences = cat.sequences.values().map(|s| (s.name.clone(), "SEQUENCE", Kind::Sequence, CLASS_REL, s.oid));
                    let bare = |n: &str| names::key("", n);
                    let wrappers = cat.foreign.wrappers.iter().map(|w| (bare(&w.name), "FOREIGN DATA WRAPPER", Kind::ForeignDataWrapper, CLASS_WRAPPER, w.oid));
                    let servers = cat.foreign.servers.iter().map(|w| (bare(&w.name), "FOREIGN SERVER", Kind::ForeignServer, CLASS_SERVER, w.oid));
                    for (key, word, kind, class, oid) in domains.into_iter().chain(sequences).chain(wrappers).chain(servers) {
                        let foreign = matches!(kind, Kind::ForeignDataWrapper | Kind::ForeignServer);
                        for (g, w, grantable) in grants(&sec.acl(kind, class, oid), USAGE, sec.owner(class, oid)) {
                            push(vec![
                                ("grantor", name(g.grantor)),
                                ("grantee", name(g.grantee)),
                                ("object_catalog", t(&sess.database)),
                                ("object_schema", t(if foreign { "" } else { names::schema_of(&key) })),
                                ("object_name", t(names::bare(&key))),
                                ("object_type", t(word)),
                                ("privilege_type", t(w)),
                                ("is_grantable", yn(grantable)),
                            ]);
                        }
                    }
                }
            }
        }
        _ => return None,
    }
    Some(out)
}

/// The privileges of a set, by bit, with their names
fn listed(m: AclMode) -> Vec<(AclMode, &'static str)> {
    (0..32).map(|k| 1u64 << k).filter(|p| m & p != 0).map(|p| (p, privilege_name(p))).collect()
}

/// All relations but indexes: key, kind, oid, columns
fn relations(cat: &Catalog, sess: &SessionInfo) -> Vec<(String, Kind, u32, Vec<String>)> {
    let mine = |k: &str| !names::is_temp(names::schema_of(k)) || names::schema_of(k) == sess.temp.schema;
    let mut v = Vec::new();
    v.extend(cat.tables.values().filter(|x| mine(&x.name)).map(|x| (x.name.clone(), Kind::Table, x.oid, x.columns.iter().map(|c| c.name.clone()).collect())));
    v.extend(cat.views.values().filter(|x| mine(&x.name)).map(|x| (x.name.clone(), Kind::View, x.oid, x.columns.iter().map(|c| c.0.clone()).collect())));
    v.extend(cat.sequences.values().filter(|x| mine(&x.name)).map(|x| (x.name.clone(), Kind::Sequence, x.oid, vec![])));
    v.extend(syscat::all_relations().iter().map(|d| (names::qualified(d.schema, d.name), if d.kind == 'v' { Kind::View } else { Kind::Table }, d.oid, syscat::columns(d).iter().map(|c| c.0.clone()).collect())));
    v
}

/// The owners and lists in rows that another module made, and in the
/// information schema only what the role may know of
pub fn finish(def: &RelDef, cat: &Catalog, sess: &SessionInfo, out: &mut Vec<Row>) {
    let sec = &cat.sec;
    let cols = syscat::columns(def);
    let at = |n: &str| cols.iter().position(|c| c.0 == n);
    let oid = |r: &Row, k: usize| r[k].as_oid().unwrap_or(0);
    if def.schema == "information_schema" {
        return visible(def, cat, sess, out);
    }
    let fill = |out: &mut Vec<Row>, class: u32, owner: &str, acl: &str| {
        let (i, w, a) = (at("oid"), at(owner), at(acl));
        for r in out.iter_mut() {
            let id = i.map_or(0, |i| oid(r, i));
            if let Some(w) = w {
                r[w] = o(sec.owner(class, id));
            }
            if let Some(a) = a {
                r[a] = shown(sec, sec.stored(class, id).as_ref());
            }
        }
    };
    match def.name {
        "pg_class" => {
            fill(out, CLASS_REL, "relowner", "relacl");
            let (Some(i), Some(k), Some(w)) = (at("oid"), at("relkind"), at("relowner")) else { return };
            // an index belongs to the table's owner
            let of: BTreeMap<u32, u32> = cat.tables.values().flat_map(|x| syscat::table_indexes(x).into_iter().map(|y| (y.oid, x.oid))).collect();
            let of_type: BTreeMap<u32, u32> = cat.types.list().iter().filter_map(|y| Some((y.composite()?.relid, y.oid))).collect();
            for r in out.iter_mut() {
                let kind = r[k].to_text();
                let id = oid(r, i);
                match kind.as_deref() {
                    Some("i") => r[w] = o(of.get(&id).map_or(BOOTSTRAP, |x| sec.owner(CLASS_REL, *x))),
                    // the row type's relation
                    Some("c") => {
                        if let Some(y) = of_type.get(&id) {
                            r[w] = o(sec.owner(CLASS_TYPE, *y));
                        }
                    }
                    _ => {}
                }
            }
        }
        "pg_attribute" => {
            let (Some(rel), Some(n), Some(a)) = (at("attrelid"), at("attname"), at("attacl")) else { return };
            if sec.rights.values().all(|r| r.columns.is_empty()) {
                return;
            }
            for r in out.iter_mut() {
                let l = sec.rights.get(&(CLASS_REL, oid(r, rel))).and_then(|x| x.columns.get(&r[n].to_text().unwrap_or_default()));
                r[a] = shown(sec, l);
            }
        }
        "pg_type" => {
            fill(out, CLASS_TYPE, "typowner", "typacl");
            let (Some(i), Some(e), Some(rel), Some(w)) = (at("oid"), at("typelem"), at("typrelid"), at("typowner")) else { return };
            let owner = |id: u32, relid: u32| {
                let table = relid != 0 && cat.types.get(id).is_none_or(|y| !y.own());
                if table { sec.owner(CLASS_REL, relid) } else { sec.owner(CLASS_TYPE, id) }
            };
            let of: BTreeMap<u32, u32> = out.iter().map(|r| (oid(r, i), owner(oid(r, i), oid(r, rel)))).collect();
            for r in out.iter_mut() {
                let elem = oid(r, e);
                r[w] = o(of[&if elem >= crate::pgcat::FIRST_NORMAL_OID { elem } else { oid(r, i) }]);
            }
        }
        "pg_proc" => fill(out, CLASS_PROC, "proowner", "proacl"),
        "pg_operator" | "pg_opclass" | "pg_opfamily" | "pg_statistic_ext" => {
            let (class, col) = match def.name {
                "pg_operator" => (CLASS_OPERATOR, "oprowner"),
                "pg_opclass" => (CLASS_OPCLASS, "opcowner"),
                "pg_statistic_ext" => (CLASS_STATEXT, "stxowner"),
                _ => (CLASS_OPFAMILY, "opfowner"),
            };
            let (Some(i), Some(w)) = (at("oid"), at(col)) else { return };
            out.iter_mut().filter(|r| oid(r, i) >= crate::pgcat::FIRST_NORMAL_OID).for_each(|r| r[w] = o(sec.owner(class, oid(r, i))));
        }
        "pg_namespace" => fill(out, CLASS_SCHEMA, "nspowner", "nspacl"),
        "pg_foreign_data_wrapper" => fill(out, CLASS_WRAPPER, "fdwowner", "fdwacl"),
        "pg_foreign_server" => fill(out, CLASS_SERVER, "srvowner", "srvacl"),
        "pg_language" => fill(out, CLASS_LANGUAGE, "lanowner", "lanacl"),
        "pg_database" => fill(out, CLASS_DATABASE, "datdba", "datacl"),
        "pg_tablespace" => fill(out, CLASS_TABLESPACE, "spcowner", "spcacl"),
        "pg_tables" | "pg_views" | "pg_matviews" | "pg_sequences" => {
            let (name, owner) = match def.name {
                "pg_tables" => ("tablename", "tableowner"),
                "pg_views" => ("viewname", "viewowner"),
                "pg_matviews" => ("matviewname", "matviewowner"),
                _ => ("sequencename", "sequenceowner"),
            };
            let (Some(s), Some(n), Some(w)) = (at("schemaname"), at(name), at(owner)) else { return };
            for r in out.iter_mut() {
                let key = names::key(&r[s].to_text().unwrap_or_default(), &r[n].to_text().unwrap_or_default());
                let Some((kind, id)) = relation(cat, &key) else { continue };
                r[w] = t(sec.role_name(sec.owner(CLASS_REL, id)));
                if let (Some(l), Kind::Sequence) = (at("last_value"), kind)
                    && !sec.allows(kind, CLASS_REL, id, sess.me.role, SELECT | USAGE)
                {
                    r[l] = Datum::Null;
                }
            }
        }
        _ => {}
    }
}

fn any_column(cat: &Catalog, oid: u32, role: u32, mask: AclMode) -> bool {
    cat.sec.is_superuser(role) || cat.sec.rights.get(&(CLASS_REL, oid)).is_some_and(|r| r.columns.keys().any(|c| cat.sec.column_allows(oid, c, role, mask)))
}

/// The conditions of the information schema's views
fn visible(def: &RelDef, cat: &Catalog, sess: &SessionInfo, out: &mut Vec<Row>) {
    let sec = &cat.sec;
    let me = sess.me.role;
    let cols = syscat::columns(def);
    let at = |n: &str| cols.iter().position(|c| c.0 == n);
    let text = |r: &Row, k: Option<usize>| k.and_then(|k| r[k].to_text()).unwrap_or_default();
    if def.name == "schemata" {
        let (n, w) = (at("schema_name"), at("schema_owner").expect("a column"));
        let oid = |r: &Row| {
            let n = text(r, n);
            match n.as_str() {
                "pg_catalog" => syscat::NS_PG_CATALOG,
                "information_schema" => syscat::NS_INFORMATION_SCHEMA,
                _ => cat.schemas.get(&n).map_or(0, |s| s.oid),
            }
        };
        out.iter_mut().for_each(|r| r[w] = t(sec.role_name(sec.owner(CLASS_SCHEMA, oid(r)))));
        out.retain(|r| sec.owns(me, CLASS_SCHEMA, oid(r)) || sec.schema_allows(&text(r, n), oid(r), me, CREATE | USAGE));
        return;
    }
    if sec.is_superuser(me) {
        return;
    }
    let (schema, name) = match def.name {
        "triggers" | "triggered_update_columns" => ("event_object_schema", "event_object_table"),
        "sequences" => ("sequence_schema", "sequence_name"),
        "check_constraints" | "referential_constraints" => ("constraint_schema", "constraint_name"),
        _ => ("table_schema", "table_name"),
    };
    let (Some(s), Some(n)) = (at(schema), at(name)) else { return };
    // the table a constraint is on
    let mut of_constraint: BTreeMap<(String, String), u32> = BTreeMap::new();
    if schema == "constraint_schema" {
        for x in cat.tables.values() {
            let named = x.checks.iter().map(|c| c.name.clone()).chain(x.fkeys.iter().map(|f| f.name.clone())).chain(x.columns.iter().filter(|c| c.not_null).map(|c| syscat::not_null_name(x, c)));
            for c in named {
                of_constraint.insert((names::schema_of(&x.name).to_string(), c), x.oid);
            }
        }
    }
    let column = match def.name {
        "triggered_update_columns" => at("event_object_column"),
        _ => at("column_name"),
    };
    let writes = INSERT | UPDATE | DELETE | TRUNCATE | REFERENCES | TRIGGER;
    let hidden = [at("view_definition"), at("column_default"), at("action_condition")];
    out.retain_mut(|r| {
        let (kind, oid) = if schema == "constraint_schema" {
            match of_constraint.get(&(text(r, Some(s)), text(r, Some(n)))) {
                Some(o) => (Kind::Table, *o),
                None => return true,
            }
        } else {
            let key = if text(r, Some(s)) == "pg_catalog" { text(r, Some(n)) } else { names::key(&text(r, Some(s)), &text(r, Some(n))) };
            match relation(cat, &key) {
                Some(x) => x,
                None => return true,
            }
        };
        if sec.owns(me, CLASS_REL, oid) {
            return true;
        }
        for h in hidden.into_iter().flatten() {
            r[h] = Datum::Null;
        }
        let rel = |m: AclMode| sec.allows(kind, CLASS_REL, oid, me, m);
        let col = |m: AclMode| rel(m) || sec.column_allows(oid, &text(r, column), me, m);
        let four = SELECT | INSERT | UPDATE | REFERENCES;
        match def.name {
            "tables" | "views" => rel(SELECT | writes) || any_column(cat, oid, me, four),
            "columns" | "key_column_usage" => col(four),
            "table_constraints" | "triggers" | "referential_constraints" => rel(writes) || any_column(cat, oid, me, INSERT | UPDATE | REFERENCES),
            "triggered_update_columns" => col(INSERT | UPDATE | REFERENCES),
            "sequences" => rel(SELECT | UPDATE | USAGE),
            // check_constraints, constraint_column_usage: owners only
            _ => false,
        }
    });
}

// ----------------------------------------------------------------------
// Functions
// ----------------------------------------------------------------------

/// Which has_..._privilege() it is: of what, whether a role comes first,
/// and whether the role, the object and the column are given by name
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Asks {
    kind: Kind,
    any_column: bool,
    column: Option<bool>,
    role: Option<bool>,
    object: bool,
}

/// By the name of its C function
pub fn asks(prosrc: &str) -> Option<Asks> {
    let (what, how) = prosrc.strip_prefix("has_")?.split_once("_privilege")?;
    let mut how: Vec<bool> = how.split('_').filter(|w| !w.is_empty()).map(|w| w == "name").collect();
    let kind = match what {
        "table" | "any_column" => Kind::Table,
        "column" => Kind::Column,
        "sequence" => Kind::Sequence,
        "database" => Kind::Database,
        "function" => Kind::Function,
        "language" => Kind::Language,
        "schema" => Kind::Schema,
        "server" => Kind::ForeignServer,
        "foreign_data_wrapper" => Kind::ForeignDataWrapper,
        "tablespace" => Kind::Tablespace,
        "type" => Kind::Type,
        "largeobject" => Kind::LargeObject,
        _ => return None,
    };
    let column = if what == "column" { how.pop() } else { None };
    let object = how.pop()?;
    Some(Asks { kind, any_column: what == "any_column", column, role: how.pop(), object })
}

/// get_role_oid_or_public()
fn role_arg(sec: &Security, d: &Datum, by_name: bool, public: bool) -> PgResult<u32> {
    if !by_name {
        return Ok(d.as_oid().unwrap_or(0));
    }
    let n = d.to_text().unwrap_or_default();
    if public && n == "public" {
        return Ok(PUBLIC);
    }
    sec.role_named(&n).map(|r| r.oid).ok_or_else(|| crate::roles::missing_role(&n))
}

/// convert_any_priv_string()
fn modes(s: &str, all: AclMode) -> PgResult<AclMode> {
    let mut out = 0;
    for w in s.split(',') {
        let w = w.trim();
        let upper = w.to_uppercase();
        let (n, grant) = match upper.strip_suffix(" WITH GRANT OPTION") {
            Some(n) => (n, true),
            None => (upper.as_str(), false),
        };
        match privilege(n).filter(|p| p & all != 0) {
            Some(p) => out |= if grant { p << 32 } else { p },
            None => return pg_err!(code::INVALID_PARAMETER_VALUE, "unrecognized privilege type: \"{w}\""),
        }
    }
    Ok(out)
}

pub fn has_privilege(ctx: &crate::exec::ExecCtx, a: Asks, args: &[Datum]) -> PgResult<Datum> {
    let (cat, sess) = (ctx.catalog, ctx.session);
    let sec = &cat.sec;
    let mut args = args.iter();
    let mut next = || args.next().cloned().unwrap_or(Datum::Null);
    let role = match a.role {
        Some(by_name) => role_arg(sec, &next(), by_name, true)?,
        None => sess.me.role,
    };
    let object = next();
    let name = object.to_text().unwrap_or_default();
    if a.kind == Kind::LargeObject {
        let mode = modes(&next().to_text().unwrap_or_default(), a.kind.all())?;
        return Ok(crate::large::has_privilege(ctx, role, object.as_oid().unwrap_or(0), mode)?.map_or(Datum::Null, b));
    }
    // the object, by the rules of its kind
    let (class, oid, there) = match a.kind {
        Kind::Table | Kind::Column | Kind::Sequence => {
            let oid = if a.object { syscat::reg_in(cat, sess, RegKind::Class, &name)? } else { object.as_oid().unwrap_or(0) };
            let all = relations(cat, sess);
            let hit = all.iter().find(|r| r.2 == oid);
            if a.kind == Kind::Sequence
                && let Some(r) = hit
                && r.1 != Kind::Sequence
            {
                return pg_err!(code::WRONG_OBJECT_TYPE, "\"{}\" is not a sequence", names::bare(&r.0));
            }
            (CLASS_REL, oid, hit.is_some() || cat.tables.values().any(|x| x.indexes.iter().any(|i| i.oid == oid)))
        }
        Kind::Function => {
            let oid = if a.object { syscat::reg_in(cat, sess, RegKind::Procedure, &name)? } else { object.as_oid().unwrap_or(0) };
            (CLASS_PROC, oid, cat.functions.contains_key(&oid) || crate::pgcat::proc_row(oid).is_some())
        }
        Kind::Schema => {
            let oid = if !a.object {
                object.as_oid().unwrap_or(0)
            } else {
                match name.as_str() {
                    "pg_catalog" => syscat::NS_PG_CATALOG,
                    "information_schema" => syscat::NS_INFORMATION_SCHEMA,
                    _ => cat.schemas.get(&name).map(|s| s.oid).ok_or_else(|| names::no_schema(&name))?,
                }
            };
            let system = [syscat::NS_PG_CATALOG, syscat::NS_INFORMATION_SCHEMA].contains(&oid);
            (CLASS_SCHEMA, oid, system || cat.schemas.values().any(|s| s.oid == oid))
        }
        Kind::Type => {
            let oid = if a.object { syscat::reg_in(cat, sess, RegKind::Type, &name)? } else { object.as_oid().unwrap_or(0) };
            (CLASS_TYPE, oid, crate::pgcat::type_row(oid).is_some())
        }
        Kind::Language => {
            let oid = if a.object { syscat::language_oid(&name).ok_or_else(|| PgError::new(code::UNDEFINED_OBJECT, format!("language \"{name}\" does not exist")))? } else { object.as_oid().unwrap_or(0) };
            (CLASS_LANGUAGE, oid, syscat::language(oid).is_some())
        }
        Kind::ForeignDataWrapper => {
            let oid = if a.object { cat.foreign.wrapper_named(&name)?.oid } else { object.as_oid().unwrap_or(0) };
            (CLASS_WRAPPER, oid, cat.foreign.wrapper(oid).is_some())
        }
        Kind::ForeignServer => {
            let oid = if a.object { cat.foreign.server_named(&name)?.oid } else { object.as_oid().unwrap_or(0) };
            (CLASS_SERVER, oid, cat.foreign.server(oid).is_some())
        }
        Kind::Database => {
            if a.object && name != sess.database {
                return pg_err!("3D000", "database \"{name}\" does not exist");
            }
            let oid = if a.object { DATABASE_OID } else { object.as_oid().unwrap_or(0) };
            (CLASS_DATABASE, oid, oid == DATABASE_OID)
        }
        _ => {
            let oid = match name.as_str() {
                _ if !a.object => object.as_oid().unwrap_or(0),
                _ => crate::tablespace::named(cat, &name)?,
            };
            (CLASS_TABLESPACE, oid, crate::tablespace::name(cat, oid).is_some())
        }
    };
    if let Some(by_name) = a.column {
        let c = next();
        let mode = modes(&next().to_text().unwrap_or_default(), Kind::Column.all())?;
        let all = relations(cat, sess);
        let Some((key, kind, _, columns)) = all.iter().find(|r| r.2 == oid) else { return Ok(Datum::Null) };
        let column = if by_name {
            let n = c.to_text().unwrap_or_default();
            match columns.iter().find(|x| **x == n) {
                Some(n) => n,
                None => return pg_err!(code::UNDEFINED_COLUMN, "column \"{n}\" of relation \"{}\" does not exist", names::bare(key)),
            }
        } else {
            match c.as_i64().and_then(|i| usize::try_from(i - 1).ok()).and_then(|i| columns.get(i)) {
                Some(n) => n,
                None => return Ok(Datum::Null),
            }
        };
        return Ok(b(sec.allows(*kind, class, oid, role, mode) || sec.column_allows(oid, column, role, mode)));
    }
    let all = if a.any_column { Kind::Column.all() } else { a.kind.all() };
    let mode = modes(&next().to_text().unwrap_or_default(), all)?;
    if !there {
        return Ok(Datum::Null);
    }
    let kind = match (a.kind, relation_kind(cat, oid)) {
        (Kind::Table, Some(k)) => k,
        (k, _) => k,
    };
    let schema = cat.schemas.iter().find(|s| s.1.oid == oid).map(|s| s.0.as_str());
    let ok = match (class, schema) {
        (CLASS_SCHEMA, Some(s)) => sec.schema_allows(s, oid, role, mode),
        _ => sec.allows(kind, class, oid, role, mode),
    };
    Ok(b(ok || a.any_column && any_column(cat, oid, role, mode)))
}

fn relation_kind(cat: &Catalog, oid: u32) -> Option<Kind> {
    cat.sequences.values().any(|s| s.oid == oid).then_some(Kind::Sequence)
}

/// pg_has_role(): whether the user and the role are given by name
pub fn has_role_args(prosrc: &str) -> Option<(Option<bool>, bool)> {
    let mut how: Vec<bool> = prosrc.strip_prefix("pg_has_role_")?.split('_').map(|w| w == "name").collect();
    let role = how.pop()?;
    Some((how.pop(), role))
}

pub fn has_role(cat: &Catalog, sess: &SessionInfo, (user, role): (Option<bool>, bool), args: &[Datum]) -> PgResult<Datum> {
    let sec = &cat.sec;
    let mut args = args.iter();
    let who = match user {
        Some(n) => role_arg(sec, args.next().unwrap_or(&Datum::Null), n, false)?,
        None => sess.me.role,
    };
    let of = role_arg(sec, args.next().unwrap_or(&Datum::Null), role, false)?;
    let mut ok = false;
    for w in args.next().and_then(Datum::to_text).unwrap_or_default().split(',') {
        ok |= match w.trim().to_uppercase().as_str() {
            "USAGE" => sec.has_privs_of(who, of),
            "MEMBER" => sec.is_member(who, of),
            "SET" => sec.can_set_role(who, of),
            "USAGE WITH GRANT OPTION" | "USAGE WITH ADMIN OPTION" | "MEMBER WITH GRANT OPTION" | "MEMBER WITH ADMIN OPTION" | "SET WITH GRANT OPTION" | "SET WITH ADMIN OPTION" => sec.is_admin(who, of),
            _ => return pg_err!(code::INVALID_PARAMETER_VALUE, "unrecognized privilege type: \"{}\"", w.trim()),
        };
    }
    Ok(b(ok))
}

fn items(sec: &Security, d: &Datum) -> PgResult<Acl> {
    let Datum::Array(a) = d else { return Ok(vec![]) };
    a.items
        .iter()
        .map(|i| match i.to_text() {
            Some(s) => sec.item_from_text(&s).map(|x| x.0),
            None => pg_err!("22004", "ACL arrays must not contain null values"),
        })
        .collect()
}

/// aclexplode(): grantor, grantee, privilege_type, is_grantable
pub fn explode(sec: &Security, d: &Datum) -> PgResult<Vec<Vec<Datum>>> {
    let mut out = Vec::new();
    for i in items(sec, d)? {
        for (p, w) in listed(i.rights()) {
            out.push(vec![o(i.grantor), o(i.grantee), t(w), b(i.goptions() & p != 0)]);
        }
    }
    Ok(out)
}

/// acldefault("char", oid)
pub fn default_list(sec: &Security, kind: &str, owner: u32) -> PgResult<Datum> {
    let k = match kind {
        "c" => Kind::Column,
        "r" => Kind::Table,
        "s" => Kind::Sequence,
        "d" => Kind::Database,
        "f" => Kind::Function,
        "l" => Kind::Language,
        "L" => Kind::LargeObject,
        "n" => Kind::Schema,
        "p" => Kind::Parameter,
        "t" => Kind::Tablespace,
        "F" => Kind::ForeignDataWrapper,
        "S" => Kind::ForeignServer,
        "T" => Kind::Type,
        _ => return pg_err!(code::INTERNAL_ERROR, "unrecognized object type abbreviation: {kind}"),
    };
    Ok(shown(sec, Some(&default_acl(k, owner))))
}

/// makeaclitem(grantee, grantor, privileges, grantable)
pub fn make_item(sec: &Security, args: &[Datum]) -> PgResult<Datum> {
    let p = modes(&args[2].to_text().unwrap_or_default(), 0xffff_ffff)?;
    let g = args[3].as_bool() == Some(true);
    let i = AclItem::new(args[0].as_oid().unwrap_or(0), args[1].as_oid().unwrap_or(0), p, if g { p } else { 0 });
    Ok(t(sec.item_text(&i)))
}

/// aclcontains()
pub fn contains(sec: &Security, args: &[Datum]) -> PgResult<Datum> {
    let i = sec.item_from_text(&args[1].to_text().unwrap_or_default())?.0;
    Ok(b(items(sec, &args[0])?.iter().any(|x| x.grantee == i.grantee && x.grantor == i.grantor && x.privs & i.privs == i.privs)))
}

/// pg_signal_backend()
pub fn may_signal(cat: &Catalog, sess: &SessionInfo, role: u32, terminate: bool) -> PgResult<()> {
    let (sec, me) = (&cat.sec, sess.me.role);
    let (what, verb, done, thing) = if terminate { ("terminate process", "terminate", "terminated", "process") } else { ("cancel query", "cancel", "canceled", "query") };
    let things = if terminate { "processes" } else { "queries" };
    let refused = |d: String| Err(PgError::new(code::INSUFFICIENT_PRIVILEGE, format!("permission denied to {what}")).with_detail(d));
    if sec.is_superuser(role) && !sec.is_superuser(me) {
        return refused(format!("Only roles with the SUPERUSER attribute may {verb} {things} of roles with the SUPERUSER attribute."));
    }
    if !sec.has_privs_of(me, role) && !sec.has_privs_of(me, SIGNAL_BACKEND) {
        return refused(format!("Only roles with privileges of the role whose {thing} is being {done} or with privileges of the \"pg_signal_backend\" role may {verb} this {thing}."));
    }
    Ok(())
}

/// May the role read these columns?
pub fn may_see(cat: &Catalog, sess: &SessionInfo, table: u32, columns: &[String]) -> bool {
    let (sec, me) = (&cat.sec, sess.me.role);
    sec.allows(Kind::Table, CLASS_REL, table, me, SELECT) || columns.iter().all(|c| sec.column_allows(table, c, me, SELECT))
}

/// An error about a row of a table, without the values that the role may
/// not read (ExecBuildSlotValueDescription(), BuildIndexValueDescription()).
/// `given`: the columns that the statement gave a value
pub fn censor(cat: &Catalog, sess: &SessionInfo, mut e: PgError, given: &[String]) -> PgError {
    if cat.sec.is_superuser(sess.me.role) || !(e.sqlstate.starts_with("23") || e.sqlstate == "44000") {
        return e;
    }
    let Some(x) = &e.extra else { return e };
    if let Some((oid, row)) = &x.row {
        let Some(t) = cat.tables.values().find(|t| t.oid == *oid) else { return e };
        if crate::policy::active(cat, sess, t) {
            e.detail = None;
            return e;
        }
        if cat.sec.allows(Kind::Table, CLASS_REL, *oid, sess.me.role, SELECT) {
            return e;
        }
        let some: Vec<(&String, &Datum)> = t.columns.iter().map(|c| &c.name).zip(row).filter(|(c, _)| given.contains(c) || cat.sec.column_allows(*oid, c, sess.me.role, SELECT)).collect();
        e.detail = (!some.is_empty()).then(|| {
            let names: Vec<&str> = some.iter().map(|c| c.0.as_str()).collect();
            let vals: Vec<Datum> = some.iter().map(|c| c.1.clone()).collect();
            format!("Failing row contains ({}) = ({}).", names.join(", "), crate::engine::format_failing(&vals))
        });
        return e;
    }
    if e.sqlstate == code::UNIQUE_VIOLATION
        && let [Some(s), Some(n), _, _, Some(c)] = &x.names
        && let Some(t) = cat.tables.get(&names::key(s, n))
    {
        let columns = t.unique.iter().find(|u| u.name == *c).map(|u| &u.columns).or_else(|| t.indexes.iter().find(|i| i.name == *c).map(|i| &i.columns));
        let names: Vec<String> = columns.into_iter().flatten().map(|&i| t.columns.get(i).map_or(String::new(), |c| c.name.clone())).collect();
        if names.is_empty() || crate::policy::active(cat, sess, t) || !may_see(cat, sess, t.oid, &names) {
            e.detail = None;
        }
    }
    e
}

/// ExecCheckpoint()'s check
pub fn may_checkpoint(cat: &Catalog, sess: &SessionInfo) -> PgResult<()> {
    if cat.sec.has_privs_of(sess.me.role, CHECKPOINT) {
        return Ok(());
    }
    Err(PgError::new(code::INSUFFICIENT_PRIVILEGE, "permission denied to execute CHECKPOINT command").with_detail("Only roles with privileges of the \"pg_checkpoint\" role may execute this command."))
}
