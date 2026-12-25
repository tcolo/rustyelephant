//! getObjectDescription() of src/backend/catalog/objectaddress.c
//! (PostgreSQL 19.0), from the rows that the catalogs show.
//!
//! Portions Copyright (c) 1996-2026, PostgreSQL Global Development Group
//! Portions Copyright (c) 1994, Regents of the University of California

use crate::analyze::SessionInfo;
use crate::catalog::{Catalog, Row};
use crate::names;
use crate::pgcat::{self, quote_identifier};
use crate::syscat;
use crate::types::{DataType, Datum, RegKind};

/// A row of a catalog, by its columns' names
struct Tuple {
    cols: &'static [(String, DataType)],
    row: Row,
}

impl Tuple {
    fn find(cat: &Catalog, sess: &SessionInfo, table: &str, oid: u32) -> Option<Tuple> {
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
                format!("column {} of {}", quote_identifier(&row.text("attname")), relation(oid)?)
            }
        },
        1255 => format!("function {}", syscat::reg_name(cat, sess, RegKind::Procedure, oid)?),
        1247 => format!("type {}", pgcat::type_row(oid).map(|_| ty(oid))?),
        2605 => {
            let t = find("pg_cast")?;
            format!("cast from {} to {}", ty(t.oid("castsource")), ty(t.oid("casttarget")))
        }
        3456 => {
            let t = find("pg_collation")?;
            format!("collation {}", named(&t.text("collname"), t.oid("collnamespace")))
        }
        2606 => {
            let t = find("pg_constraint")?;
            let name = quote_identifier(&t.text("conname"));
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
            format!("trigger {} on {}", quote_identifier(&t.text("tgname")), relation(t.oid("tgrelid"))?)
        }
        3600 | 3601 | 3602 | 3764 => crate::tsearch::objects::describe(cat, crate::tsearch::objects::Class::of(class)?, oid)?,
        2328 | 1417 | 1418 => crate::foreign::describe(cat, class, oid)?,
        6104 | 6106 | 6237 => crate::publication::describe(cat, class, oid)?,
        3381 => crate::statext::by_oid(cat, oid)?.describe(),
        3256 => {
            let t = find("pg_policy")?;
            format!("policy {} on {}", quote_identifier(&t.text("polname")), relation(t.oid("polrelid"))?)
        }
        2615 => format!("schema {}", syscat::namespaces(cat).into_iter().find(|n| n.0 == oid).map(|n| quote_identifier(n.1))?),
        1260 => format!("role {}", quote_identifier(&cat.sec.role(oid)?.name)),
        1262 => format!("database {}", quote_identifier(&find("pg_database")?.text("datname"))),
        1213 => format!("tablespace {}", find("pg_tablespace")?.text("spcname")),
        3079 => format!("extension {}", quote_identifier(&find("pg_extension")?.text("extname"))),
        _ => return None,
    })
}
