//! Descriptions, identities and addresses of objects, a port of
//! src/backend/catalog/objectaddress.c (PostgreSQL 19.0), from the rows that
//! the catalogs show.
//!
//! Portions Copyright (c) 1996-2026, PostgreSQL Global Development Group
//! Portions Copyright (c) 1994, Regents of the University of California

use crate::analyze::SessionInfo;
use crate::catalog::{Catalog, Row};
use crate::error::{PgError, PgResult, code};
use crate::names;
use crate::pg_err;
use crate::pgcat::{self, quote_identifier};
use crate::syscat;
use crate::types::{ArrayVal, DataType, Datum, RegKind};

/// A row of a catalog, by its columns' names
struct Tuple {
    cols: &'static [(String, DataType)],
    row: Row,
}

impl Tuple {
    fn find(cat: &Catalog, sess: &SessionInfo, table: &str, oid: u32) -> Option<Tuple> {
        if table == "pg_largeobject_metadata" {
            // (see large::shown_to())
            let there = cat.sec.rights.contains_key(&(crate::large::CLASS, oid));
            return there.then(|| Tuple { cols: &[], row: vec![] });
        }
        let def = syscat::lookup(&names::qualified("pg_catalog", table)).or_else(|| syscat::lookup(table))?;
        let cols = syscat::columns(def);
        let row = syscat::rows(def, cat, sess).into_iter().find(|r| r[0].as_oid() == Some(oid))?;
        Some(Tuple { cols, row })
    }
    fn get(&self, col: &str) -> &Datum {
        self.cols.iter().position(|c| c.0 == col).map_or(&Datum::Null, |i| &self.row[i])
    }
    fn oid(&self, col: &str) -> u32 {
        self.get(col).as_oid().unwrap_or(0)
    }
    fn text(&self, col: &str) -> String {
        self.get(col).to_text().unwrap_or_default()
    }
}

pub fn describe(cat: &Catalog, sess: &SessionInfo, class: u32, oid: u32, sub: i32) -> Option<String> {
    names::enter(cat, sess);
    let find = |table: &str| Tuple::find(cat, sess, table, oid);
    let relation = |oid: u32| {
        let t = Tuple::find(cat, sess, "pg_class", oid)?;
        let kind = match t.text("relkind").as_str() {
            "r" | "p" => "table",
            "i" | "I" => "index",
            "S" => "sequence",
            "t" => "toast table",
            "v" => "view",
            "m" => "materialized view",
            "c" => "composite type",
            "f" => "foreign table",
            _ => "relation",
        };
        Some(format!("{kind} {}", syscat::reg_name(cat, sess, RegKind::Class, oid)?))
    };
    let schema = |oid: u32| syscat::namespaces(cat).into_iter().find(|n| n.0 == oid).map(|n| n.1.to_string()).unwrap_or_default();
    // quote_qualified_identifier(), without a schema that is not needed
    let named = |name: &str, ns: u32| {
        let s = schema(ns);
        let path = names::path();
        if s == "pg_catalog" || path.schemas.contains(&s) { quote_identifier(name) } else { format!("{}.{}", quote_identifier(&s), quote_identifier(name)) }
    };
    let method = |oid: u32| Tuple::find(cat, sess, "pg_am", oid).map(|t| t.text("amname")).unwrap_or_default();
    let family = |oid: u32| Tuple::find(cat, sess, "pg_opfamily", oid).map(|t| format!("operator family {} for access method {}", named(&t.text("opfname"), t.oid("opfnamespace")), method(t.oid("opfmethod"))));
    let ty = pgcat::format_type_be;
    Some(match class {
        1259 => match sub {
            0 => relation(oid)?,
            n => {
                let def = syscat::lookup("pg_attribute").or_else(|| syscat::lookup(&names::qualified("pg_catalog", "pg_attribute")))?;
                let cols = syscat::columns(def);
                let row = syscat::rows(def, cat, sess).into_iter().map(|row| Tuple { cols, row }).find(|t| t.oid("attrelid") == oid && t.get("attnum").as_i64() == Some(n as i64))?;
                format!("column {} of {}", &row.text("attname"), relation(oid)?)
            }
        },
        1255 => format!("function {}", syscat::reg_name(cat, sess, RegKind::Procedure, oid)?),
        1247 => format!("type {}", pgcat::type_row(oid).map(|_| ty(oid))?),
        crate::large::CLASS => find("pg_largeobject_metadata").map(|_| format!("large object {oid}"))?,
        2605 => {
            let t = find("pg_cast")?;
            format!("cast from {} to {}", ty(t.oid("castsource")), ty(t.oid("casttarget")))
        }
        3456 => {
            let t = find("pg_collation")?;
            format!("collation {}", named(&t.text("collname"), t.oid("collnamespace")))
        }
        2607 => {
            let t = find("pg_conversion")?;
            format!("conversion {}", named(&t.text("conname"), t.oid("connamespace")))
        }
        2606 => {
            let t = find("pg_constraint")?;
            let name = &t.text("conname");
            match t.oid("conrelid") {
                0 => format!("constraint {name}"),
                r => format!("constraint {name} on {}", relation(r)?),
            }
        }
        2604 => {
            let t = find("pg_attrdef")?;
            format!("default value for {}", describe(cat, sess, 1259, t.oid("adrelid"), t.get("adnum").as_i64()? as i32)?)
        }
        2612 => format!("language {}", find("pg_language")?.text("lanname")),
        2617 => format!("operator {}", crate::operatorcmds::format(oid)?),
        2616 => {
            let t = find("pg_opclass")?;
            format!("operator class {} for access method {}", named(&t.text("opcname"), t.oid("opcnamespace")), method(t.oid("opcmethod")))
        }
        2753 => family(oid)?,
        2601 => format!("access method {}", find("pg_am")?.text("amname")),
        2602 => {
            let t = find("pg_amop")?;
            format!("operator {} ({}, {}) of {}: {}", t.text("amopstrategy"), ty(t.oid("amoplefttype")), ty(t.oid("amoprighttype")), family(t.oid("amopfamily"))?, crate::operatorcmds::format(t.oid("amopopr"))?)
        }
        2603 => {
            let t = find("pg_amproc")?;
            let proc = syscat::reg_name(cat, sess, RegKind::Procedure, t.oid("amproc"))?;
            format!("function {} ({}, {}) of {}: {proc}", t.text("amprocnum"), ty(t.oid("amproclefttype")), ty(t.oid("amprocrighttype")), family(t.oid("amprocfamily"))?)
        }
        2618 => {
            let t = find("pg_rewrite")?;
            format!("rule {} on {}", t.text("rulename"), relation(t.oid("ev_class"))?)
        }
        2620 => {
            let t = find("pg_trigger")?;
            format!("trigger {} on {}", &t.text("tgname"), relation(t.oid("tgrelid"))?)
        }
        3600 | 3601 | 3602 | 3764 => crate::tsearch::objects::describe(cat, crate::tsearch::objects::Class::of(class)?, oid)?,
        2328 | 1417 | 1418 => crate::foreign::describe(cat, class, oid)?,
        6100 => format!("subscription {}", &cat.subscriptions.iter().find(|s| s.oid == oid)?.name),
        6104 | 6106 | 6237 => crate::publication::describe(cat, class, oid)?,
        3381 => crate::statext::by_oid(cat, oid)?.describe(),
        3256 => {
            let t = find("pg_policy")?;
            format!("policy {} on {}", &t.text("polname"), relation(t.oid("polrelid"))?)
        }
        crate::event_trigger::CLASS => format!("event trigger {}", cat.event_triggers.iter().find(|t| t.oid == oid)?.name),
        2615 => format!("schema {}", syscat::namespaces(cat).into_iter().find(|n| n.0 == oid).map(|n| n.1)?),
        1260 => format!("role {}", &cat.sec.role(oid)?.name),
        1262 => format!("database {}", &find("pg_database")?.text("datname")),
        1213 => format!("tablespace {}", find("pg_tablespace")?.text("spcname")),
        3079 => format!("extension {}", &find("pg_extension")?.text("extname")),
        _ => return None,
    })
}

// ----------------------------------------------------------------------
// Types and identities
// ----------------------------------------------------------------------

/// A class of objects (ObjectProperty and getObjectTypeDescription())
struct Class {
    oid: u32,
    catalog: &'static str,
    kind: &'static str,
    /// the columns of the name and of the schema ("": it has none)
    name: &'static str,
    schema: &'static str,
    /// is_nsp_name_unique: the name says which one it is
    unique: bool,
}

const fn class(oid: u32, catalog: &'static str, kind: &'static str, name: &'static str, schema: &'static str, unique: bool) -> Class {
    Class { oid, catalog, kind, name, schema, unique }
}

const CLASSES: &[Class] = &[
    class(1259, "pg_class", "relation", "relname", "relnamespace", true),
    class(1255, "pg_proc", "routine", "proname", "pronamespace", false),
    class(1247, "pg_type", "type", "typname", "typnamespace", true),
    class(2605, "pg_cast", "cast", "", "", false),
    class(3456, "pg_collation", "collation", "collname", "collnamespace", true),
    class(2606, "pg_constraint", "constraint", "conname", "connamespace", false),
    class(2607, "pg_conversion", "conversion", "conname", "connamespace", true),
    class(2604, "pg_attrdef", "default value", "", "", false),
    class(2612, "pg_language", "language", "lanname", "", true),
    class(2613, "pg_largeobject_metadata", "large object", "", "", false),
    class(2617, "pg_operator", "operator", "oprname", "oprnamespace", false),
    class(2616, "pg_opclass", "operator class", "opcname", "opcnamespace", true),
    class(2753, "pg_opfamily", "operator family", "opfname", "opfnamespace", true),
    class(2601, "pg_am", "access method", "amname", "", true),
    class(2602, "pg_amop", "operator of access method", "", "", false),
    class(2603, "pg_amproc", "function of access method", "", "", false),
    class(2618, "pg_rewrite", "rule", "rulename", "", false),
    class(2620, "pg_trigger", "trigger", "tgname", "", false),
    class(2615, "pg_namespace", "schema", "nspname", "", true),
    class(3381, "pg_statistic_ext", "statistics object", "stxname", "stxnamespace", true),
    class(3601, "pg_ts_parser", "text search parser", "prsname", "prsnamespace", true),
    class(3600, "pg_ts_dict", "text search dictionary", "dictname", "dictnamespace", true),
    class(3764, "pg_ts_template", "text search template", "tmplname", "tmplnamespace", true),
    class(3602, "pg_ts_config", "text search configuration", "cfgname", "cfgnamespace", true),
    class(1260, "pg_authid", "role", "rolname", "", true),
    class(1261, "pg_auth_members", "role membership", "", "", true),
    class(1262, "pg_database", "database", "datname", "", true),
    class(1213, "pg_tablespace", "tablespace", "spcname", "", true),
    class(2328, "pg_foreign_data_wrapper", "foreign-data wrapper", "fdwname", "", true),
    class(1417, "pg_foreign_server", "server", "srvname", "", true),
    class(1418, "pg_user_mapping", "user mapping", "", "", false),
    class(826, "pg_default_acl", "default acl", "", "", false),
    class(3079, "pg_extension", "extension", "extname", "", true),
    class(3466, "pg_event_trigger", "event trigger", "evtname", "", true),
    class(6243, "pg_parameter_acl", "parameter ACL", "", "", false),
    class(3256, "pg_policy", "policy", "polname", "", false),
    class(6104, "pg_publication", "publication", "pubname", "", true),
    class(6237, "pg_publication_namespace", "publication namespace", "", "", false),
    class(6106, "pg_publication_rel", "publication relation", "", "", false),
    class(6100, "pg_subscription", "subscription", "subname", "", true),
    class(3576, "pg_transform", "transform", "", "", false),
];

/// An object by its name and arguments, as pg_get_object_address() takes it
#[derive(Default)]
struct Identity {
    /// as SQL would have it
    text: String,
    names: Vec<String>,
    args: Vec<String>,
}

/// The objects of a catalog
struct Look<'a> {
    cat: &'a Catalog,
    sess: &'a SessionInfo,
}

impl Look<'_> {
    fn find(&self, table: &str, oid: u32) -> Option<Tuple> {
        if oid == 0 { None } else { Tuple::find(self.cat, self.sess, table, oid) }
    }

    fn all(&self, table: &str) -> Vec<Tuple> {
        let Some(def) = syscat::lookup(&names::qualified("pg_catalog", table)) else { return vec![] };
        let cols = syscat::columns(def);
        syscat::rows(def, self.cat, self.sess).into_iter().map(|row| Tuple { cols, row }).collect()
    }

    fn schema(&self, oid: u32) -> String {
        syscat::namespaces(self.cat).into_iter().find(|n| n.0 == oid).map(|n| n.1.to_string()).unwrap_or_default()
    }

    /// format_type_be_qualified(): only the types with names of their own in
    /// SQL go without a schema
    fn type_name(&self, oid: u32) -> String {
        let s = pgcat::format_type_be(oid);
        let elem = pgcat::get_element_type(oid);
        const OWN: &[u32] = &[1560, 16, 1042, 700, 701, 21, 23, 20, 1700, 1186, 1083, 1266, 1114, 1184, 1562, 1043, 114];
        let base = if elem != 0 && s.ends_with("[]") { elem } else { oid };
        if base >= pgcat::FIRST_NORMAL_OID || OWN.contains(&base) || s == "???" { s } else { format!("pg_catalog.{s}") }
    }

    /// getRelationIdentity(), and then maybe a column or an object of it
    fn relation(&self, oid: u32) -> Option<Identity> {
        let t = self.find("pg_class", oid)?;
        let (s, n) = (self.schema(t.oid("relnamespace")), t.text("relname"));
        Some(Identity { text: format!("{}.{}", quote_identifier(names::or_temp(&s)), quote_identifier(&n)), names: vec![names::or_temp(&s).to_string(), n], args: vec![] })
    }

    /// The name on a relation
    fn on(&self, name: String, rel: u32) -> Option<Identity> {
        let mut r = self.relation(rel)?;
        r.text = format!("{} on {}", quote_identifier(&name), r.text);
        r.names.push(name);
        Some(r)
    }

    fn column(&self, rel: u32, attnum: i64) -> Option<Tuple> {
        self.all("pg_attribute").into_iter().find(|t| t.oid("attrelid") == rel && t.get("attnum").as_i64() == Some(attnum))
    }

    /// An operator class or family (`family`)
    fn opclass(&self, family: bool, oid: u32) -> Option<Identity> {
        let (table, name, schema, method) = if family { ("pg_opfamily", "opfname", "opfnamespace", "opfmethod") } else { ("pg_opclass", "opcname", "opcnamespace", "opcmethod") };
        let t = self.find(table, oid)?;
        let am = self.find("pg_am", t.oid(method))?.text("amname");
        let (s, n) = (self.schema(t.oid(schema)), t.text(name));
        let s = names::or_temp(&s).to_string();
        Some(Identity { text: format!("{}.{} USING {}", quote_identifier(&s), quote_identifier(&n), quote_identifier(&am)), names: vec![am, s, n], args: vec![] })
    }

    /// getObjectTypeDescription()
    fn kind(&self, class: u32, oid: u32, sub: i32) -> PgResult<String> {
        let c = CLASSES.iter().find(|c| c.oid == class).ok_or_else(|| PgError::new(code::INTERNAL_ERROR, format!("unsupported object class: {class}")))?;
        let row = if matches!(class, 1259 | 1255 | 2606 | 6106) { self.find(c.catalog, oid) } else { None };
        let Some(t) = row else { return Ok(c.kind.into()) };
        Ok(match class {
            1259 => {
                let k = match t.text("relkind").as_str() {
                    "r" | "p" => "table",
                    "i" | "I" => "index",
                    "S" => "sequence",
                    "t" => "toast table",
                    "v" => "view",
                    "m" => "materialized view",
                    "c" => "composite type",
                    "f" => "foreign table",
                    _ => "relation",
                };
                format!("{k}{}", if sub != 0 { " column" } else { "" })
            }
            1255 => match t.text("prokind").as_str() {
                "a" => "aggregate",
                "p" => "procedure",
                _ => "function",
            }
            .into(),
            2606 => if t.oid("conrelid") != 0 { "table constraint" } else { "domain constraint" }.into(),
            _ => if matches!(t.get("prexcept"), Datum::Bool(true)) { "publication excluded relation" } else { "publication relation" }.into(),
        })
    }

    /// getObjectIdentityParts(). None: there is no such object
    fn identity(&self, class: u32, oid: u32, sub: i32) -> PgResult<Option<Identity>> {
        let Some(c) = CLASSES.iter().find(|c| c.oid == class) else {
            return pg_err!(code::INTERNAL_ERROR, "unsupported object class: {class}");
        };
        Ok(self.parts(c, oid, sub))
    }

    fn parts(&self, c: &Class, oid: u32, sub: i32) -> Option<Identity> {
        let t = self.find(c.catalog, oid)?;
        let role = |o: u32| self.cat.sec.role_name(o);
        let one = |n: String| Identity { text: quote_identifier(&n), names: vec![n], args: vec![] };
        Some(match c.oid {
            1259 => {
                let mut r = self.relation(oid)?;
                if sub != 0 {
                    let a = self.column(oid, sub as i64)?.text("attname");
                    r.text = format!("{}.{}", r.text, quote_identifier(&a));
                    r.names.push(a);
                }
                r
            }
            1255 => {
                let schema = self.schema(t.oid("pronamespace"));
                let inputs = self.cat.functions.get(&oid).map_or_else(|| pgcat::proc_row(oid).map(|p| p.args.to_vec()).unwrap_or_default(), |f| f.input_types());
                let args: Vec<String> = inputs.iter().map(|t| self.type_name(*t)).collect();
                let name = t.text("proname");
                Identity { text: format!("{}.{}({})", quote_identifier(&schema), quote_identifier(&name), args.join(",")), names: vec![schema, name], args }
            }
            1247 => {
                let mut n = self.type_name(oid);
                let (real, schema) = (&self.sess.temp.schema, self.schema(t.oid("typnamespace")));
                if names::or_temp(&schema) == names::TEMP && let Some(rest) = n.strip_prefix(&format!("{real}.")) {
                    n = format!("{}.{rest}", names::TEMP);
                }
                Identity { text: n.clone(), names: vec![n], args: vec![] }
            }
            2605 => {
                let (a, b) = (self.type_name(t.oid("castsource")), self.type_name(t.oid("casttarget")));
                Identity { text: format!("({a} AS {b})"), names: vec![a], args: vec![b] }
            }
            2606 => match t.oid("conrelid") {
                0 => {
                    let (n, d) = (t.text("conname"), self.type_name(t.oid("contypid")));
                    Identity { text: format!("{} on {d}", quote_identifier(&n)), names: vec![d], args: vec![n] }
                }
                r => self.on(t.text("conname"), r)?,
            },
            2604 => {
                let class = CLASSES.iter().find(|c| c.oid == 1259)?;
                let mut r = self.parts(class, t.oid("adrelid"), t.get("adnum").as_i64()? as i32)?;
                r.text = format!("for {}", r.text);
                r
            }
            2613 => Identity { text: oid.to_string(), names: vec![oid.to_string()], args: vec![] },
            2617 => {
                let schema = self.schema(t.oid("oprnamespace"));
                let ty = |c: &str| Some(t.oid(c)).filter(|o| *o != 0).map(|o| self.type_name(o));
                let (l, r, n) = (ty("oprleft"), ty("oprright"), t.text("oprname"));
                let none = || "NONE".to_string();
                Identity { text: format!("{}.{n}({},{})", quote_identifier(&schema), l.clone().unwrap_or_else(none), r.clone().unwrap_or_else(none)), names: vec![schema, n], args: l.into_iter().chain(r).collect() }
            }
            2616 => self.opclass(false, oid)?,
            2753 => self.opclass(true, oid)?,
            2602 | 2603 => {
                let (what, family, number, l, r) = if c.oid == 2602 { ("operator", "amopfamily", "amopstrategy", "amoplefttype", "amoprighttype") } else { ("function", "amprocfamily", "amprocnum", "amproclefttype", "amprocrighttype") };
                let mut f = self.opclass(true, t.oid(family))?;
                let (n, l, r) = (t.text(number), self.type_name(t.oid(l)), self.type_name(t.oid(r)));
                f.text = format!("{what} {n} ({l}, {r}) of {}", f.text);
                f.names.push(n);
                f.args = vec![l, r];
                f
            }
            2618 => self.on(t.text("rulename"), t.oid("ev_class"))?,
            2620 => self.on(t.text("tgname"), t.oid("tgrelid"))?,
            3256 => self.on(t.text("polname"), t.oid("polrelid"))?,
            1261 => Identity { text: format!("membership of role {} in role {}", role(t.oid("member")), role(t.oid("roleid"))), ..Default::default() },
            1418 => {
                let user = match t.oid("umuser") {
                    0 => "public".to_string(),
                    u => role(u),
                };
                let server = self.find("pg_foreign_server", t.oid("umserver"))?.text("srvname");
                Identity { text: format!("{} on server {server}", quote_identifier(&user)), names: vec![user], args: vec![server] }
            }
            826 => {
                let user = role(t.oid("defaclrole"));
                let kind = t.text("defaclobjtype");
                let mut r = Identity { text: format!("for role {}", quote_identifier(&user)), names: vec![user], args: vec![kind.clone()] };
                if t.oid("defaclnamespace") != 0 {
                    let s = names::or_temp(&self.schema(t.oid("defaclnamespace"))).to_string();
                    r.text = format!("{} in schema {}", r.text, quote_identifier(&s));
                    r.names.push(s);
                }
                r.text = format!("{} on {}", r.text, default_acl_kind(&kind).unwrap_or_default());
                r
            }
            6243 => {
                let n = t.text("parname");
                Identity { text: n.clone(), names: vec![n], args: vec![] }
            }
            6237 => {
                let (p, s) = (self.find("pg_publication", t.oid("pnpubid"))?.text("pubname"), self.schema(t.oid("pnnspid")));
                Identity { text: format!("{s} in publication {p}"), names: vec![s], args: vec![p] }
            }
            6106 => {
                let p = self.find("pg_publication", t.oid("prpubid"))?.text("pubname");
                let mut r = self.relation(t.oid("prrelid"))?;
                r.text = format!("{} {} publication {p}", r.text, if matches!(t.get("prexcept"), Datum::Bool(true)) { "excluded from" } else { "in" });
                r.args.push(p);
                r
            }
            3576 => {
                let (ty, lang) = (self.type_name(t.oid("trftype")), syscat::language(t.oid("trflang")).unwrap_or_default().to_string());
                Identity { text: format!("for {ty} language {lang}"), names: vec![ty], args: vec![lang] }
            }
            // with a name alone, or one in a schema
            _ if c.schema.is_empty() => one(t.text(c.name)),
            _ => {
                let s = self.schema(t.oid(c.schema));
                let (s, n) = (names::or_temp(&s).to_string(), t.text(c.name));
                Identity { text: format!("{}.{}", quote_identifier(&s), quote_identifier(&n)), names: vec![s, n], args: vec![] }
            }
        })
    }
}

fn default_acl_kind(c: &str) -> Option<&'static str> {
    Some(match c {
        "r" => "tables",
        "S" => "sequences",
        "f" => "functions",
        "T" => "types",
        "n" => "schemas",
        "L" => "large objects",
        _ => return None,
    })
}

fn text(s: impl Into<String>) -> Datum {
    Datum::Text(s.into())
}

fn place(args: &[Datum]) -> (u32, u32, i32) {
    (args[0].as_oid().unwrap_or(0), args[1].as_oid().unwrap_or(0), args[2].as_i64().unwrap_or(0) as i32)
}

/// pg_identify_object()
pub fn identify(cat: &Catalog, sess: &SessionInfo, args: &[Datum]) -> PgResult<Row> {
    names::enter(cat, sess);
    let _path = names::keep();
    names::enter_system("pg_catalog");
    let look = Look { cat, sess };
    let (class, oid, sub) = place(args);
    let kind = look.kind(class, oid, sub)?;
    let Some(id) = look.identity(class, oid, sub)? else { return Ok(vec![text(kind), Datum::Null, Datum::Null, Datum::Null]) };
    let (mut schema, mut name) = (Datum::Null, Datum::Null);
    // (large objects are not in ObjectProperty by the class that they have)
    if let Some(c) = CLASSES.iter().find(|c| c.oid == class)
        && let Some(t) = look.find(c.catalog, oid)
    {
        if !c.schema.is_empty() && t.oid(c.schema) != 0 {
            schema = text(quote_identifier(&look.schema(t.oid(c.schema))));
        }
        if c.unique && !c.name.is_empty() {
            name = text(quote_identifier(&t.text(c.name)));
        }
    }
    Ok(vec![text(kind), schema, name, text(id.text)])
}

/// What an event trigger is told of an object
#[derive(Debug, Clone)]
pub struct Shown {
    pub kind: String,
    pub schema: Option<String>,
    /// where it says which one it is, with the schema
    pub name: Option<String>,
    pub identity: String,
    pub names: Vec<String>,
    pub args: Vec<String>,
    /// it is the session's temporary schema, or something of a table in it
    pub temp: bool,
    /// the schema of its table, for an object that has none of its own
    pub table_schema: Option<String>,
}

/// The catalogs of the objects that event triggers support
/// (EventTriggerSupportsObject()), by class
pub fn catalogs() -> impl Iterator<Item = (u32, &'static str)> {
    CLASSES.iter().filter(|c| !matches!(c.oid, 1260 | 1261 | 1262 | 1213 | 6243 | 3466 | 2613)).map(|c| (c.oid, c.catalog))
}

pub fn rows_of(cat: &Catalog, sess: &SessionInfo, table: &str) -> Vec<Row> {
    syscat::lookup(&names::qualified("pg_catalog", table)).map(|def| syscat::rows(def, cat, sess)).unwrap_or_default()
}

/// The number of a column in such a row
pub fn column_of(table: &str, column: &str) -> usize {
    let def = syscat::lookup(&names::qualified("pg_catalog", table)).expect("a catalog");
    syscat::columns(def).iter().position(|c| c.0 == column).expect("one of its columns")
}

/// An object as pg_event_trigger_dropped_objects() and
/// pg_event_trigger_ddl_commands() show it. None: it does not exist, or is
/// in the temporary schema of another session
pub fn shown(cat: &Catalog, sess: &SessionInfo, class: u32, oid: u32, sub: i32) -> PgResult<Option<Shown>> {
    names::enter(cat, sess);
    let _path = names::keep();
    names::enter_system("pg_catalog");
    let look = Look { cat, sess };
    let Some(id) = look.identity(class, oid, sub)? else { return Ok(None) };
    let kind = look.kind(class, oid, sub)?;
    let c = CLASSES.iter().find(|c| c.oid == class).expect("it has an identity");
    let t = look.find(c.catalog, oid).expect("it has an identity");
    let own = |oid: u32| (oid != 0).then(|| names::or_temp(&look.schema(oid)).to_string());
    let schema = if c.schema.is_empty() { None } else { own(t.oid(c.schema)) };
    let name = (c.unique && !c.name.is_empty() && sub == 0).then(|| t.text(c.name));
    let of = match class {
        2604 => t.oid("adrelid"),
        2620 => t.oid("tgrelid"),
        3256 => t.oid("polrelid"),
        _ => 0,
    };
    let table_schema = look.find("pg_class", of).and_then(|r| own(r.oid("relnamespace")));
    let elsewhere = |s: &Option<String>| s.as_deref().is_some_and(names::is_temp);
    if elsewhere(&schema) || elsewhere(&table_schema) || class == 2615 && names::or_temp(&t.text("nspname")) != names::TEMP && names::is_temp(&t.text("nspname")) {
        return Ok(None);
    }
    let temp = [&schema, &table_schema].iter().any(|s| s.as_deref() == Some(names::TEMP)) || class == 2615 && names::or_temp(&t.text("nspname")) == names::TEMP;
    Ok(Some(Shown { kind, schema, name, identity: id.text, names: id.names, args: id.args, temp, table_schema }))
}

/// pg_identify_object_as_address()
pub fn as_address(cat: &Catalog, sess: &SessionInfo, args: &[Datum]) -> PgResult<Row> {
    names::enter(cat, sess);
    let _path = names::keep();
    names::enter_system("pg_catalog");
    let look = Look { cat, sess };
    let (class, oid, sub) = place(args);
    let kind = text(look.kind(class, oid, sub)?);
    let list = |v: Vec<String>| ArrayVal::new(v.into_iter().map(Datum::Text).collect(), &DataType::Text);
    Ok(match look.identity(class, oid, sub)? {
        Some(id) => vec![kind, list(id.names), list(id.args)],
        None => vec![kind, Datum::Null, Datum::Null],
    })
}

// ----------------------------------------------------------------------
// Addresses
// ----------------------------------------------------------------------

/// The elements of a text array, without NULLs
fn strings(d: &Datum) -> PgResult<Vec<String>> {
    let Datum::Array(a) = d else { return Ok(vec![]) };
    a.items.iter().map(|e| e.to_text().ok_or_else(|| PgError::new(code::INVALID_PARAMETER_VALUE, "name or argument lists may not contain nulls"))).collect()
}

fn missing<T>(m: String) -> PgResult<T> {
    Err(PgError::new(code::UNDEFINED_OBJECT, m))
}

fn quoted(names: &[String]) -> String {
    names.iter().map(|n| format!("\"{}\"", n.replace('"', "\"\""))).collect::<Vec<_>>().join(".")
}

impl Look<'_> {
    /// DeconstructQualifiedName()
    fn qualified<'n>(&self, n: &'n [String]) -> PgResult<(Option<&'n str>, &'n str)> {
        match n {
            [n] => Ok((None, n)),
            [s, n] => Ok((Some(s), n)),
            [d, s, n] if *d == self.sess.database => Ok((Some(s), n)),
            [_, _, _] => pg_err!(code::FEATURE_NOT_SUPPORTED, "cross-database references are not implemented: {}", n.join(".")),
            _ => pg_err!(code::SYNTAX_ERROR, "improper qualified name (too many dotted names): {}", n.join(".")),
        }
    }

    /// An object of a class whose name is looked for along the search path
    fn named(&self, c: &Class, n: &[String], also: impl Fn(&Tuple) -> bool) -> PgResult<Option<u32>> {
        let (schema, name) = self.qualified(n)?;
        let found: Vec<(String, u32)> = self.all(c.catalog).into_iter().filter(|t| t.text(c.name) == name && also(t)).map(|t| (self.schema(t.oid(c.schema)), t.oid("oid"))).collect();
        let at = |s: &str| found.iter().find(|f| f.0 == s).map(|f| f.1);
        Ok(match schema {
            Some(s) => at(s),
            None => {
                let path = names::path();
                let (a, b) = path.schemas.split_at(path.system.min(path.schemas.len()));
                a.iter().map(String::as_str).chain(["pg_catalog"]).chain(b.iter().map(String::as_str)).find_map(at)
            }
        })
    }

    /// relation_openrv()
    fn class_of(&self, n: &[String]) -> PgResult<u32> {
        if let [d, _, _] = n
            && *d != self.sess.database
        {
            return pg_err!(code::FEATURE_NOT_SUPPORTED, "cross-database references are not implemented: \"{}\"", n.join("."));
        }
        syscat::reg_in_path(self.cat, RegKind::Class, &quoted(n))
    }

    fn type_of(&self, s: &str) -> PgResult<u32> {
        syscat::reg_in_path(self.cat, RegKind::Type, s)
    }

    fn relname(&self, oid: u32) -> String {
        self.find("pg_class", oid).map(|t| t.text("relname")).unwrap_or_default()
    }

    /// get_object_address_opcf()
    fn opclass_named(&self, family: bool, n: &[String]) -> PgResult<u32> {
        let am = self.by_name(2601, &n[0])?;
        let (class, method, what) = if family { (2753, "opfmethod", "operator family") } else { (2616, "opcmethod", "operator class") };
        let c = CLASSES.iter().find(|c| c.oid == class).expect("a class");
        match self.named(c, &n[1..], |t| t.oid(method) == am)? {
            Some(o) => Ok(o),
            None => missing(format!("{what} \"{}\" does not exist for access method \"{}\"", n[1..].join("."), n[0])),
        }
    }

    /// get_object_address_unqualified()
    fn by_name(&self, class: u32, name: &str) -> PgResult<u32> {
        let c = CLASSES.iter().find(|c| c.oid == class).expect("a class");
        let col = if class == 6243 { "parname" } else { c.name };
        let name = if class == 6243 { name.to_lowercase() } else { name.to_string() };
        self.all(c.catalog).into_iter().find(|t| t.text(col) == name).map(|t| t.oid("oid")).ok_or_else(|| {
            let state = match class {
                2615 => code::UNDEFINED_SCHEMA,
                1262 => "3D000",
                _ => code::UNDEFINED_OBJECT,
            };
            PgError::new(state, format!("{} \"{name}\" does not exist", c.kind))
        })
    }

    /// LookupFuncWithArgs()
    fn function(&self, kind: &str, n: &[String], args: &[String]) -> PgResult<u32> {
        self.qualified(n)?;
        let types = args.iter().map(|a| self.type_of(a)).collect::<PgResult<Vec<_>>>()?;
        let list = types.iter().map(|t| pgcat::format_type_be(*t)).collect::<Vec<_>>().join(", ");
        let sig = format!("{}({list})", n.join("."));
        let oid = crate::functions::regproc_in(self.cat, &format!("{}({})", quoted(n), args.join(",")), true).map_err(|e| {
            if e.sqlstate != code::UNDEFINED_FUNCTION {
                return e;
            }
            let list = if kind == "aggregate" && types.is_empty() { "*" } else { list.as_str() };
            PgError::new(code::UNDEFINED_FUNCTION, format!("{kind} {}({list}) does not exist", n.join(".")))
        })?;
        let is = pgcat::proc_row(oid).map_or('f', |p| p.kind);
        match kind {
            "aggregate" if is != 'a' => pg_err!(code::WRONG_OBJECT_TYPE, "function {sig} is not an aggregate"),
            "function" if is == 'p' => pg_err!(code::WRONG_OBJECT_TYPE, "{sig} is not a function"),
            "procedure" if is != 'p' => pg_err!(code::WRONG_OBJECT_TYPE, "{sig} is not a procedure"),
            _ => Ok(oid),
        }
    }

    /// A rule, trigger, constraint or policy
    fn on_relation(&self, class: u32, n: &[String]) -> PgResult<u32> {
        let Some((name, rel)) = n.split_last().filter(|x| !x.1.is_empty()) else { return pg_err!(code::SYNTAX_ERROR, "must specify relation and object name") };
        let oid = self.class_of(rel)?;
        let c = CLASSES.iter().find(|c| c.oid == class).expect("a class");
        let (owner, place) = match class {
            2618 => ("ev_class", "relation"),
            2620 => ("tgrelid", "table"),
            2606 => ("conrelid", "table"),
            _ => ("polrelid", "table"),
        };
        match self.all(c.catalog).into_iter().find(|t| t.oid(owner) == oid && t.text(c.name) == *name) {
            Some(t) => Ok(t.oid("oid")),
            None => missing(format!("{} \"{name}\" for {place} \"{}\" does not exist", c.kind, self.relname(oid))),
        }
    }

    /// An operator or a function of an operator family
    fn member(&self, operator: bool, n: &[String], args: &[String]) -> PgResult<u32> {
        let (number, family) = n.split_last().expect("three names");
        // atoi()
        let digits: String = number.trim_start().chars().enumerate().take_while(|(i, c)| c.is_ascii_digit() || *i == 0 && *c == '-').map(|x| x.1).collect();
        let number: i64 = digits.parse().unwrap_or(0);
        let fam = self.opclass_named(true, family)?;
        let types = args.iter().map(|a| self.type_of(a)).collect::<PgResult<Vec<_>>>()?;
        let (table, f, num, l, r, what) =
            if operator { ("pg_amop", "amopfamily", "amopstrategy", "amoplefttype", "amoprighttype", "operator") } else { ("pg_amproc", "amprocfamily", "amprocnum", "amproclefttype", "amprocrighttype", "function") };
        match self.all(table).into_iter().find(|t| t.oid(f) == fam && t.get(num).as_i64() == Some(number) && t.oid(l) == types[0] && t.oid(r) == types[1]) {
            Some(t) => Ok(t.oid("oid")),
            None => {
                let name = |s: &String| crate::parser::parse_type_name(s).map_or(s.clone(), |t| crate::functions::type_name_text(&t));
                missing(format!("{what} {number} ({}, {}) of {} does not exist", name(&args[0]), name(&args[1]), describe(self.cat, self.sess, 2753, fam, 0).unwrap_or_default()))
            }
        }
    }

    /// get_object_address_defacl()
    fn default_acl(&self, n: &[String], kind: &str) -> PgResult<u32> {
        let k: String = kind.chars().take(1).collect();
        let Some(what) = default_acl_kind(&k) else {
            return Err(PgError::new(code::INVALID_PARAMETER_VALUE, format!("unrecognized default ACL object type \"{k}\"")).with_hint("Valid object types are \"r\", \"S\", \"f\", \"T\", \"n\", \"L\"."));
        };
        let (user, schema) = (&n[0], n.get(1));
        let ns = schema.map(|s| syscat::namespaces(self.cat).iter().find(|x| x.1 == s).map(|x| x.0));
        let found = self.cat.sec.role_named(user).and_then(|r| {
            let ns = match ns {
                None => 0,
                Some(x) => x?,
            };
            self.all("pg_default_acl").into_iter().find(|t| t.oid("defaclrole") == r.oid && t.oid("defaclnamespace") == ns && t.text("defaclobjtype") == k)
        });
        match (found, schema) {
            (Some(t), _) => Ok(t.oid("oid")),
            (None, Some(s)) => missing(format!("default ACL for user \"{user}\" in schema \"{s}\" on {what} does not exist")),
            (None, None) => missing(format!("default ACL for user \"{user}\" on {what} does not exist")),
        }
    }
}

/// The kinds of objects that have a type description but no address
const UNMAPPED: &[&str] = &["toast table", "composite type", "index column", "sequence column", "toast table column", "view column", "materialized view column", "composite type column", "role membership"];

/// One of the three functions, by its oid
pub fn call(f: u32, cat: &Catalog, sess: &SessionInfo, args: &[Datum]) -> PgResult<Row> {
    match f {
        3954 => address(cat, sess, args),
        3839 => identify(cat, sess, args),
        _ => as_address(cat, sess, args),
    }
}

/// pg_get_object_address()
pub fn address(cat: &Catalog, sess: &SessionInfo, args: &[Datum]) -> PgResult<Row> {
    names::enter(cat, sess);
    let look = Look { cat, sess };
    let kind = args[0].to_text().unwrap_or_default();
    let kind = kind.as_str();
    let bad = |m: String| PgError::new(code::INVALID_PARAMETER_VALUE, m);
    if UNMAPPED.contains(&kind) {
        return Err(bad(format!("unsupported object type \"{kind}\"")));
    }
    let relations = ["table", "index", "sequence", "view", "materialized view", "foreign table"];
    let others = ["table column", "foreign table column", "aggregate", "function", "procedure", "table constraint", "domain constraint", "publication excluded relation"];
    let class = CLASSES.iter().find(|c| c.kind == kind && !matches!(c.oid, 1259 | 1255 | 2606));
    if class.is_none() && !relations.contains(&kind) && !others.contains(&kind) {
        return Err(bad(format!("unrecognized object type \"{kind}\"")));
    }
    let exactly = |what: &str, n: usize| bad(format!("{what} list length must be exactly {n}"));
    let count = |d: &Datum| if let Datum::Array(a) = d { a.items.len() } else { 0 };
    // the names
    if matches!(kind, "type" | "cast" | "transform" | "domain constraint" | "large object") && count(&args[1]) != 1 {
        return Err(exactly("name", 1));
    }
    let n = strings(&args[1]).map_err(|e| if kind == "large object" { bad("large object OID may not be null".into()) } else { e })?;
    if n.is_empty() {
        return Err(bad("name list length must be at least 1".into()));
    }
    let a = strings(&args[2])?;
    if matches!(kind, "publication namespace" | "user mapping") && n.len() != 1 {
        return Err(exactly("name", 1));
    }
    let least = match kind {
        "operator family" | "operator class" => 2,
        "operator of access method" | "function of access method" => 3,
        _ => 1,
    };
    if n.len() < least {
        return Err(bad(format!("name list length must be at least {least}")));
    }
    let wanted = match kind {
        "publication namespace" | "user mapping" | "domain constraint" | "cast" | "publication excluded relation" | "publication relation" | "default acl" | "transform" => Some(1),
        "operator of access method" | "function of access method" | "operator" => Some(2),
        _ => None,
    };
    if let Some(w) = wanted.filter(|w| a.len() != *w) {
        return Err(exactly("argument", w));
    }
    let single = matches!(kind, "access method" | "database" | "event trigger" | "extension" | "foreign-data wrapper" | "server" | "language" | "parameter ACL" | "publication" | "role" | "schema" | "subscription" | "tablespace");
    if single && n.len() != 1 {
        return Err(exactly("name", 1));
    }
    // get_object_address()
    let mut sub = 0;
    let class = class.map_or(0, |c| c.oid);
    let (class, oid) = match kind {
        k if relations.contains(&k) => {
            let oid = look.class_of(&n)?;
            if look.kind(1259, oid, 0)? != k {
                let article = if k == "index" { "an" } else { "a" };
                return pg_err!(code::WRONG_OBJECT_TYPE, "\"{}\" is not {article} {k}", look.relname(oid));
            }
            (1259, oid)
        }
        "table column" | "foreign table column" | "default value" => {
            let Some((column, rel)) = n.split_last().filter(|x| !x.1.is_empty()) else { return pg_err!(code::SYNTAX_ERROR, "column name must be qualified") };
            let oid = look.class_of(rel)?;
            let Some(t) = look.all("pg_attribute").into_iter().find(|t| t.oid("attrelid") == oid && t.text("attname") == *column) else {
                return pg_err!(code::UNDEFINED_COLUMN, "column \"{column}\" of relation \"{}\" does not exist", look.relname(oid));
            };
            let num = t.get("attnum").as_i64().unwrap_or(0);
            if kind == "default value" {
                match look.all("pg_attrdef").into_iter().find(|d| d.oid("adrelid") == oid && d.get("adnum").as_i64() == Some(num)) {
                    Some(d) => (2604, d.oid("oid")),
                    None => return pg_err!(code::UNDEFINED_COLUMN, "default value for column \"{column}\" of relation \"{}\" does not exist", look.relname(oid)),
                }
            } else {
                sub = num as i32;
                (1259, oid)
            }
        }
        "rule" | "trigger" | "policy" => (class, look.on_relation(class, &n)?),
        "table constraint" => (2606, look.on_relation(2606, &n)?),
        "domain constraint" => {
            let ty = look.type_of(&n[0])?;
            if pgcat::type_row(ty).is_none_or(|t| t.typtype != 'd') {
                return pg_err!(code::WRONG_OBJECT_TYPE, "\"{}\" is not a domain", n[0]);
            }
            match look.all("pg_constraint").into_iter().find(|t| t.oid("contypid") == ty && t.text("conname") == a[0]) {
                Some(t) => (2606, t.oid("oid")),
                None => return missing(format!("constraint \"{}\" for domain {} does not exist", a[0], pgcat::format_type_be(ty))),
            }
        }
        "type" => (class, look.type_of(&n[0])?),
        "aggregate" | "function" | "procedure" => (1255, look.function(kind, &n, &a)?),
        "operator" => {
            look.qualified(&n)?;
            let types = [look.type_of(&a[0])?, look.type_of(&a[1])?].map(pgcat::format_type_be);
            let gone = |e: PgError| if e.sqlstate == code::UNDEFINED_FUNCTION { PgError::new(e.sqlstate, format!("operator does not exist: {} {} {}", types[0], n.join("."), types[1])) } else { e };
            (class, crate::operatorcmds::reg_in(cat, &format!("{}({},{})", quoted(&n), a[0], a[1]), true).map_err(gone)?)
        }
        "operator class" | "operator family" => (class, look.opclass_named(kind == "operator family", &n)?),
        "operator of access method" | "function of access method" => (class, look.member(class == 2602, &n, &a)?),
        "large object" => {
            let oid: u32 = n[0].trim().parse().map_err(|_| PgError::new(code::INVALID_TEXT_REPRESENTATION, format!("invalid input syntax for type oid: \"{}\"", n[0])))?;
            if look.find("pg_largeobject_metadata", oid).is_none() {
                return missing(format!("large object {oid} does not exist"));
            }
            (class, oid)
        }
        "cast" => {
            let (from, to) = (look.type_of(&n[0])?, look.type_of(&a[0])?);
            match look.all("pg_cast").into_iter().find(|t| t.oid("castsource") == from && t.oid("casttarget") == to) {
                Some(t) => (class, t.oid("oid")),
                None => return missing(format!("cast from type {} to type {} does not exist", pgcat::format_type_be(from), pgcat::format_type_be(to))),
            }
        }
        "transform" => {
            let (ty, lang) = (look.type_of(&n[0])?, look.by_name(2612, &a[0])?);
            match look.all("pg_transform").into_iter().find(|t| t.oid("trftype") == ty && t.oid("trflang") == lang) {
                Some(t) => (class, t.oid("oid")),
                None => return missing(format!("transform for type {} language \"{}\" does not exist", pgcat::format_type_be(ty), a[0])),
            }
        }
        "user mapping" => {
            let gone = || missing(format!("user mapping for user \"{}\" on server \"{}\" does not exist", n[0], a[0]));
            let user = if n[0] == "public" {
                0
            } else {
                match cat.sec.role_named(&n[0]) {
                    Some(r) => r.oid,
                    None => return gone(),
                }
            };
            let server = look.by_name(1417, &a[0])?;
            match look.all("pg_user_mapping").into_iter().find(|t| t.oid("umuser") == user && t.oid("umserver") == server) {
                Some(t) => (class, t.oid("oid")),
                None => return gone(),
            }
        }
        "publication namespace" => {
            let (s, p) = (look.by_name(2615, &n[0])?, look.by_name(6104, &a[0])?);
            match look.all("pg_publication_namespace").into_iter().find(|t| t.oid("pnnspid") == s && t.oid("pnpubid") == p) {
                Some(t) => (class, t.oid("oid")),
                None => return missing(format!("publication schema \"{}\" in publication \"{}\" does not exist", n[0], a[0])),
            }
        }
        "publication relation" | "publication excluded relation" => {
            let (rel, p) = (look.class_of(&n)?, look.by_name(6104, &a[0])?);
            let name = look.relname(rel);
            let Some(t) = look.all("pg_publication_rel").into_iter().find(|t| t.oid("prrelid") == rel && t.oid("prpubid") == p) else {
                return missing(format!("{kind} \"{name}\" in publication \"{}\" does not exist", a[0]));
            };
            if look.kind(6106, t.oid("oid"), 0)? != kind {
                let what = if kind == "publication relation" { "a published" } else { "an excluded" };
                return pg_err!(code::WRONG_OBJECT_TYPE, "\"{name}\" is not {what} relation of publication \"{}\"", a[0]);
            }
            (6106, t.oid("oid"))
        }
        "default acl" => (class, look.default_acl(&n, &a[0])?),
        _ if single => (class, look.by_name(class, &n[0])?),
        // a name in a schema
        _ => {
            let c = CLASSES.iter().find(|c| c.oid == class).expect("a class");
            match look.named(c, &n, |_| true)? {
                Some(o) => (class, o),
                None if class == 3456 => return missing(format!("collation \"{}\" for encoding \"UTF8\" does not exist", n.join("."))),
                None => return missing(format!("{kind} \"{}\" does not exist", n.join("."))),
            }
        }
    };
    Ok(vec![Datum::Oid(class), Datum::Oid(oid), Datum::Int4(sub)])
}
