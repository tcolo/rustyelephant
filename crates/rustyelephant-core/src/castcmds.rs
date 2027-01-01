//! Port of CreateCast() in src/backend/commands/functioncmds.c and
//! src/backend/catalog/pg_cast.c (PostgreSQL 19.0): CREATE and DROP CAST.
//!
//! Portions Copyright (c) 1996-2026, PostgreSQL Global Development Group
//! Portions Copyright (c) 1994, Regents of the University of California
//!
//! A cast is a row of the catalog tree under its oid.

use crate::acl::{self, CLASS_TYPE};
use crate::analyze::SessionInfo;
use crate::ast::{CastStmt, TypeName};
use crate::catalog::Catalog;
use crate::engine::{Database, ExecResult};
use crate::error::{PgError, PgResult, code};
use crate::names;
use crate::operatorcmds::type_id;
use crate::pg_err;
use crate::pgcat::parse_coerce::is_binary_coercible;
use crate::pgcat::{self, PgCast, UserCast, format_type_be};
use crate::pgtype::{pack, unpack};
use crate::storage::{CATALOG_TREE, Storage, Txn, WriteMode};
use crate::types::{DataType, Datum};
use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

fn catalog_key(oid: u32) -> String {
    format!("\u{4}{oid}")
}

fn definition(c: &UserCast) -> String {
    let r = c.row;
    let mut v = vec![r.source.to_string(), r.target.to_string(), r.func.to_string(), r.context.to_string(), r.method.to_string()];
    v.extend(c.comment.clone());
    pack(&v)
}

/// The cast of a catalog row
pub fn load(oid: u32, text: &str) -> Option<UserCast> {
    let v = unpack(text)?;
    let n = |i: usize| v.get(i)?.parse::<u32>().ok();
    let c = |i: usize| v.get(i)?.chars().next();
    Some(UserCast { oid, row: row((n(0)?, n(1)?, n(2)?, c(3)?, c(4)?)), comment: v.get(5).cloned() })
}

/// (rows live as long as the server; the same one is not made twice)
fn row(mark: (u32, u32, u32, char, char)) -> &'static PgCast {
    type Mark = (u32, u32, u32, char, char);
    static ROWS: OnceLock<Mutex<HashMap<Mark, &'static PgCast>>> = OnceLock::new();
    let mut rows = ROWS.get_or_init(Default::default).lock().unwrap_or_else(|e| e.into_inner());
    rows.entry(mark).or_insert_with(|| {
        let (source, target, func, context, method) = mark;
        Box::leak(Box::new(PgCast { source, target, func, context, method }))
    })
}

fn store(storage: &Storage, txn: &Txn, c: &UserCast) -> PgResult<()> {
    crate::engine::catalog_insert(storage, txn, &catalog_key(c.oid), c.oid, &definition(c), "cast")
}

/// DropCastById()
pub fn remove(storage: &Storage, txn: &Txn, oid: u32) -> PgResult<()> {
    storage.write(txn, CATALOG_TREE, vec![Datum::Text(catalog_key(oid))], WriteMode::Delete, None)?;
    Ok(())
}

/// getObjectDescription()
pub fn describe(c: &UserCast) -> String {
    format!("cast from {} to {}", format_type_be(c.row.source), format_type_be(c.row.target))
}

fn invalid(m: impl Into<String>) -> PgError {
    PgError::new("42P17", m)
}

/// CreateCast() and CastCreate()
pub fn create(storage: &Storage, txn: &Txn, cat: &Catalog, info: &SessionInfo, c: &CastStmt) -> PgResult<ExecResult> {
    let mut r = ExecResult::command("CREATE CAST");
    let (from, to) = (type_id(cat, &c.source)?, type_id(cat, &c.target)?);
    let kind = |t: u32| pgcat::type_row(t).map_or('b', |t| t.typtype);
    let (from_kind, to_kind) = (kind(from), kind(to));
    for (k, what, t) in [(from_kind, "source", &c.source), (to_kind, "target", &c.target)] {
        if k == 'p' {
            return pg_err!(code::WRONG_OBJECT_TYPE, "{what} data type {} is a pseudo-type", names::dotted(&t.name));
        }
    }
    let me = info.me.role;
    if !cat.sec.owns(me, CLASS_TYPE, from) && !cat.sec.owns(me, CLASS_TYPE, to) {
        return pg_err!(code::INSUFFICIENT_PRIVILEGE, "must be owner of type {} or type {}", format_type_be(from), format_type_be(to));
    }
    for t in [from, to] {
        DataType::from_oid(t).map_or(Ok(()), |t| acl::check_type(cat, info, &t))?;
    }
    // Domains are allowed for historical reasons, but we warn
    if from_kind == 'd' {
        r.notices.push(("WARNING", "cast will be ignored because the source data type is a domain".into()));
    } else if to_kind == 'd' {
        r.notices.push(("WARNING", "cast will be ignored because the target data type is a domain".into()));
    }
    let warned = r.notices.clone();
    let done = || -> PgResult<()> {
        let (mut func, mut nargs, mut method) = (0, 0, if c.inout { 'i' } else { 'b' });
        if let Some(f) = &c.func {
            method = 'f';
            func = crate::opclasscmds::function(cat, f)?;
            let Some(p) = pgcat::proc_row(func) else { return pg_err!(code::INTERNAL_ERROR, "cache lookup failed for function {func}") };
            nargs = p.args.len();
            if !(1..=3).contains(&nargs) {
                return Err(invalid("cast function must take one to three arguments"));
            }
            if !is_binary_coercible(from, p.args[0]) {
                return Err(invalid("argument of cast function must match or be binary-coercible from source data type"));
            }
            if nargs > 1 && p.args[1] != DataType::Int4.oid() {
                return Err(invalid("second argument of cast function must be type integer"));
            }
            if nargs > 2 && p.args[2] != DataType::Bool.oid() {
                return Err(invalid("third argument of cast function must be type boolean"));
            }
            if !is_binary_coercible(p.ret, to) {
                return Err(invalid("return data type of cast function must match or be binary-coercible to target data type"));
            }
            if p.kind != 'f' {
                return Err(invalid("cast function must be a normal function"));
            }
            if p.retset {
                return Err(invalid("cast function must not return a set"));
            }
        } else if !c.inout {
            if !cat.sec.is_superuser(me) {
                return pg_err!(code::INSUFFICIENT_PRIVILEGE, "must be superuser to create a cast WITHOUT FUNCTION");
            }
            let form = |t: u32| pgcat::type_row(t).map(|t| (t.len, t.byval, t.align));
            if form(from) != form(to) {
                return Err(invalid("source and target data types are not physically compatible"));
            }
            let either = |k: &[char]| k.contains(&from_kind) || k.contains(&to_kind);
            let array = |t: u32| pgcat::get_element_type(t) != 0;
            for (bad, what) in [(either(&['c']), "composite data types are"), (array(from) || array(to), "array data types are"), (either(&['r', 'm']), "range data types are"), (either(&['e']), "enum data types are")] {
                if bad {
                    return Err(invalid(format!("{what} not binary-compatible")));
                }
            }
            if either(&['d']) {
                return Err(invalid("domain data types must not be marked binary-compatible"));
            }
            // (a value carries its form here, so more than its size counts)
            let of = |t: u32| DataType::from_oid(t).map(|t| crate::pgtype::form(&t));
            let same = of(from).zip(of(to)).is_some_and(|(a, b)| a.same_base(&b) || a.is_string() && b.is_string() || crate::types::same_bits(&a, &b));
            if !same {
                return pg_err!(code::FEATURE_NOT_SUPPORTED, "a cast WITHOUT FUNCTION between types that are stored in different ways is not implemented yet");
            }
        }
        // Allow source and target types to be same only for length coercion
        // functions. We assume a multi-arg function does length coercion.
        if from == to && nargs < 2 {
            return Err(invalid("source data type and target data type are the same"));
        }
        if pgcat::cast_row(from, to).is_some() {
            return pg_err!("42710", "cast from type {} to type {} already exists", format_type_be(from), format_type_be(to));
        }
        store(storage, txn, &UserCast { oid: storage.alloc_oid(), row: row((from, to, func, c.context, method)), comment: None })
    };
    done().map_err(|mut e| {
        e.extra().notices.extend(warned);
        e
    })?;
    Ok(r)
}

/// get_cast_oid() and check_object_ownership()
fn find<'a>(cat: &'a Catalog, info: &SessionInfo, from: u32, to: u32) -> PgResult<&'a UserCast> {
    let gone = || PgError::new(code::UNDEFINED_OBJECT, format!("cast from type {} to type {} does not exist", format_type_be(from), format_type_be(to)));
    if pgcat::cast_row(from, to).is_none() {
        return Err(gone());
    }
    let me = info.me.role;
    if !cat.sec.owns(me, CLASS_TYPE, from) && !cat.sec.owns(me, CLASS_TYPE, to) {
        return pg_err!(code::INSUFFICIENT_PRIVILEGE, "must be owner of type {} or type {}", format_type_be(from), format_type_be(to));
    }
    cat.casts.iter().find(|c| c.row.source == from && c.row.target == to).ok_or_else(|| {
        PgError::new(code::DEPENDENT_OBJECTS_STILL_EXIST, format!("cannot drop cast from {} to {} because it is required by the database system", format_type_be(from), format_type_be(to)))
    })
}

/// RemoveObjects() for DROP CAST
#[allow(clippy::too_many_arguments)]
pub fn drop(db: &Database, txn: &Txn, cat: &Catalog, info: &SessionInfo, source: &TypeName, target: &TypeName, if_exists: bool, cascade: bool, ri: &mut crate::ri::RiState) -> PgResult<ExecResult> {
    let mut r = ExecResult::command("DROP CAST");
    let mut ids = [0, 0];
    for (i, t) in [source, target].into_iter().enumerate() {
        ids[i] = match type_id(cat, t) {
            Ok(o) => o,
            // type_in_list_does_not_exist_skipping()
            Err(_) if if_exists => {
                r.notices.push(("NOTICE", match names::explicit(&t.name).filter(|s| !names::schema_exists(s)) {
                    Some(s) => format!("schema \"{s}\" does not exist, skipping"),
                    None => format!("type \"{}\" does not exist, skipping", names::dotted(&t.name)),
                }));
                return Ok(r);
            }
            Err(e) => return Err(e),
        };
    }
    let c = match find(cat, info, ids[0], ids[1]) {
        Ok(c) => c,
        Err(e) if if_exists && e.sqlstate == code::UNDEFINED_OBJECT => {
            r.notices.push(("NOTICE", format!("cast from type {} to type {} does not exist, skipping", names::dotted(&source.name), names::dotted(&target.name))));
            return Ok(r);
        }
        Err(e) => return Err(e),
    };
    crate::schema::drop_objects(db, txn, cat, info, &[crate::schema::Object::Cast(c.oid)], cascade, ri, &mut r.notices)?;
    Ok(r)
}

pub fn comment(storage: &Storage, txn: &Txn, cat: &Catalog, info: &SessionInfo, source: &TypeName, target: &TypeName, text: Option<String>) -> PgResult<ExecResult> {
    let c = find(cat, info, type_id(cat, source)?, type_id(cat, target)?)?;
    remove(storage, txn, c.oid)?;
    store(storage, txn, &UserCast { comment: text, ..c.clone() })?;
    Ok(ExecResult::command("COMMENT"))
}
