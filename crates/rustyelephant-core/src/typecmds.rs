//! CREATE, ALTER and DROP of types and domains
//! (src/backend/commands/typecmds.c, and AddEnumLabel(), RenameEnumLabel()
//! of catalog/pg_enum.c).
//!
//! Portions Copyright (c) 1996-2026, PostgreSQL Global Development Group
//! Portions Copyright (c) 1994, Regents of the University of California

use crate::analyze::{SessionInfo, errpos};
use crate::ast::{AlterTypeAction, AttrCmd, DomainConstraint, DomainConstraintKind, Expr, TypeAttr, TypeDef, TypeName};
use crate::catalog::{Catalog, Table};
use crate::domains::{Checks, bind_check};
use crate::engine::{Database, ExecResult};
use crate::error::{PgError, PgResult, code};
use crate::exec::{ExecCtx, NoRows, eval};
use crate::names;
use crate::pg_err;
use crate::pgcat::{self, format_type_be, quote_identifier};
use crate::pgtype::{self, Composite, Domain, DomainCheck, Kind, Label, NotNull, Types, UserType};
use crate::schema::{self, Object};
use crate::storage::{CATALOG_TREE, Storage, Txn, WriteMode};
use crate::types::{DataType, Datum, RecordVal};
use std::sync::Arc;

fn write(storage: &Storage, txn: &Txn, t: &UserType, new: bool) -> PgResult<()> {
    let key = pgtype::catalog_key(t.oid);
    if !new {
        storage.mark_ddl(txn, t.oid)?;
        delete(storage, txn, t.oid)?;
    }
    crate::engine::catalog_insert(storage, txn, &key, t.oid, &pgtype::save(t), "type")
}

pub fn delete(storage: &Storage, txn: &Txn, oid: u32) -> PgResult<()> {
    storage.write(txn, CATALOG_TREE, vec![Datum::Text(pgtype::catalog_key(oid))], WriteMode::Delete, None)?;
    Ok(())
}

fn exists(key: &str) -> PgError {
    PgError::new(code::DUPLICATE_OBJECT, format!("type \"{}\" already exists", names::bare(key)))
}

/// Is there a type where one of this name is to be made? An array type is
/// renamed out of the way (moveArrayTypeName())
pub fn make_room(storage: &Storage, txn: &Txn, types: &Types, key: &str) -> PgResult<bool> {
    let Some(oid) = types.named(key) else { return Ok(true) };
    let array_of = types.list().into_iter().find(|t| t.array_oid == oid).cloned();
    match array_of {
        Some(t) if t.own() => {
            let mut t = (*t).clone();
            t.array_name = pgtype::array_name(types, &names::beside(key, &t.array_name));
            write(storage, txn, &t, false)?;
            Ok(true)
        }
        Some(_) => Ok(true),
        None => Ok(false),
    }
}

/// heap_create_with_catalog(): a relation needs its name as a type's too
pub fn check_relation(storage: &Storage, txn: &Txn, cat: &Catalog, key: &str) -> PgResult<()> {
    if cat.types.named(key).and_then(|o| cat.types.get(o)).is_some_and(|t| !t.own()) || make_room(storage, txn, &cat.types, key)? {
        return Ok(());
    }
    if cat.composite_named(key) {
        return pg_err!(code::DUPLICATE_TABLE, "relation \"{}\" already exists", names::bare(key));
    }
    Err(exists(key).with_hint("A relation has an associated type of the same name, so you must use a name that doesn't conflict with any existing type."))
}

pub fn create(db: &Database, txn: &Txn, cat: &Catalog, info: &SessionInfo, key: &str, def: &TypeDef) -> PgResult<ExecResult> {
    let storage = &db.storage;
    let shell = cat.types.named(key).and_then(|o| cat.types.get(o)).filter(|t| t.kind == Kind::Shell).cloned();
    let domain = matches!(def, TypeDef::Domain { .. });
    if matches!(def, TypeDef::Base(_)) && !cat.sec.is_superuser(info.me.role) {
        return pg_err!(code::INSUFFICIENT_PRIVILEGE, "must be superuser to create a base type");
    }
    if (shell.is_none() || matches!(def, TypeDef::Shell) || domain) && !make_room(storage, txn, &cat.types, key)? {
        return Err(exists(key));
    }
    if let TypeDef::Range(attrs) = def {
        return create_range(storage, txn, cat, info, key, shell.as_deref(), attrs);
    }
    if let TypeDef::Base(defs) = def {
        return create_base(storage, txn, cat, key, shell.as_deref(), defs);
    }
    let oid = match &shell {
        Some(t) => t.oid,
        None => storage.alloc_oid(),
    };
    let kind = match def {
        TypeDef::Shell => Kind::Shell,
        TypeDef::Enum(labels) => {
            let mut out: Vec<Label> = Vec::new();
            for l in labels {
                check_label(l)?;
                if out.iter().any(|o| o.label == *l) {
                    return pg_err!(code::DUPLICATE_OBJECT, "enum label \"{l}\" used more than once");
                }
                let n = out.len() + 1;
                out.push(Label { oid: storage.alloc_oid(), order: n as f64, shown: n as f32, label: l.clone() });
            }
            Kind::Enum(out)
        }
        TypeDef::Composite(attrs) => {
            if cat.relation_exists(key) {
                return pg_err!(code::DUPLICATE_TABLE, "relation \"{key}\" already exists");
            }
            let mut desc: Vec<(String, DataType)> = Vec::new();
            let mut collations = vec![];
            for a in attrs {
                let ty = attribute_type(a)?;
                if desc.iter().any(|d| d.0 == a.name) {
                    return pg_err!(code::DUPLICATE_COLUMN, "column \"{}\" specified more than once", a.name);
                }
                let c = crate::collate::of_column(&ty, a.collate.as_ref()).map_err(|e| if e.sqlstate == code::DATATYPE_MISMATCH { PgError { position: a.ty.loc.get().map(|p| p + 1), ..e } } else { e })?;
                if c != 0 {
                    collations.push((a.name.clone(), c));
                }
                desc.push((a.name.clone(), ty));
            }
            Kind::Composite(Composite { relid: storage.alloc_oid(), desc: Arc::new(desc), alone: true, of_type: 0, parents: vec![], comments: vec![], collations })
        }
        TypeDef::Range(_) | TypeDef::Base(_) => unreachable!("made above"),
        TypeDef::Domain { ty, collate, constraints } => Kind::Domain(define_domain(storage, cat, info, key, ty, collate.as_ref(), constraints)?),
    };
    let array = kind != Kind::Shell;
    let t = UserType {
        oid,
        key: key.to_string(),
        array_oid: if array { storage.alloc_oid() } else { 0 },
        array_name: if array { pgtype::array_name(&cat.types, key) } else { String::new() },
        comment: None,
        kind,
    };
    write(storage, txn, &t, shell.is_none())?;
    Ok(ExecResult::command(if domain { "CREATE DOMAIN" } else { "CREATE TYPE" }))
}

/// DefineType()
fn create_base(storage: &Storage, txn: &Txn, cat: &Catalog, key: &str, shell: Option<&UserType>, defs: &[crate::ast::DefElem]) -> PgResult<ExecResult> {
    use crate::operatorcmds::{def_bool, def_function, def_string, def_type, lookup_function, no_function, type_id};
    const CSTRING: u32 = 2275;
    const INTERNAL: u32 = 2281;
    const KNOWN: [&str; 19] = [
        "like", "internallength", "input", "output", "receive", "send", "typmod_in", "typmod_out", "analyze", "subscript", "category", "preferred", "delimiter", "element", "default", "passedbyvalue", "alignment",
        "storage", "collatable",
    ];
    let invalid = |m: String| PgError::new("42P17", m);
    let Some(shell) = shell else {
        return Err(PgError::new(code::DUPLICATE_OBJECT, format!("type \"{}\" does not exist", names::bare(key)))
            .with_hint("Create the type as a shell type, then create its I/O functions, then do a full CREATE TYPE."));
    };
    let mut r = ExecResult::command("CREATE TYPE");
    let mut given: [Option<&crate::ast::DefElem>; 19] = Default::default();
    for d in defs {
        let name = if d.name == "analyse" { "analyze" } else { &d.name };
        let Some(k) = KNOWN.iter().position(|k| *k == name) else {
            r.notices.push(("WARNING", format!("type attribute \"{}\" not recognized", d.name)));
            continue;
        };
        if given[k].is_some() {
            return pg_err!(code::SYNTAX_ERROR, "conflicting or redundant options");
        }
        given[k] = Some(d);
    }
    let warned = r.notices.clone();
    let mut done = || -> PgResult<()> {
        let get = |n: &str| given[KNOWN.iter().position(|k| *k == n).expect("known")];
        let (mut len, mut byval, mut align, mut kept) = (-1i32, false, 'i', 'p');
        if let Some(d) = get("like") {
            let like = pgcat::type_row(type_id(cat, &def_type(d)?.0)?).ok_or_else(|| PgError::new(code::INTERNAL_ERROR, "cache lookup failed for type"))?;
            (len, byval, align, kept) = (like.len as i32, like.byval, like.align, like.storage);
        }
        if let Some(d) = get("internallength") {
            // defGetTypeLength()
            len = match def_string(d)? {
                s if s == "variable" => -1,
                s => match s.parse() {
                    Ok(n) => n,
                    Err(_) => return pg_err!(code::SYNTAX_ERROR, "invalid argument for {}: \"{s}\"", d.name),
                },
            };
        }
        let mut category = 'U';
        if let Some(d) = get("category") {
            let p = def_string(d)?;
            category = match p.bytes().next() {
                Some(c @ 32..=126) => c as char,
                _ => return pg_err!(code::INVALID_PARAMETER_VALUE, "invalid type category \"{p}\": must be simple ASCII"),
            };
        }
        let preferred = get("preferred").map(def_bool).transpose()?.unwrap_or(false);
        let delim = get("delimiter").map(def_string).transpose()?.and_then(|s| s.chars().next()).unwrap_or(',');
        let elem = get("element").map(|d| type_id(cat, &def_type(d)?.0)).transpose()?.unwrap_or(0);
        if pgcat::type_row(elem).is_some_and(|t| t.typtype == 'p') {
            return pg_err!(code::DATATYPE_MISMATCH, "array element type cannot be {}", format_type_be(elem));
        }
        let default = get("default").map(def_string).transpose()?;
        byval = get("passedbyvalue").map(def_bool).transpose()?.unwrap_or(byval);
        if let Some(d) = get("alignment") {
            let a = def_string(d)?;
            align = match a.to_lowercase().trim_start_matches("pg_catalog.") {
                "double" | "float8" | "double precision" => 'd',
                "int4" | "integer" => 'i',
                "int2" | "smallint" => 's',
                "char" | "bpchar" | "character" => 'c',
                _ => return pg_err!(code::INVALID_PARAMETER_VALUE, "alignment \"{a}\" not recognized"),
            };
        }
        if let Some(d) = get("storage") {
            let a = def_string(d)?;
            kept = match a.to_lowercase().as_str() {
                "plain" => 'p',
                "external" => 'e',
                "extended" => 'x',
                "main" => 'm',
                _ => return pg_err!(code::INVALID_PARAMETER_VALUE, "storage \"{a}\" not recognized"),
            };
        }
        let collation = if get("collatable").map(def_bool).transpose()?.unwrap_or(false) { 100 } else { 0 };
        for (what, n) in [("input", "input"), ("output", "output")] {
            if get(n).is_none() {
                return Err(invalid(format!("type {what} function must be specified")));
            }
        }
        if get("typmod_in").is_none() && get("typmod_out").is_some() {
            return Err(invalid("type modifier output function is useless without a type modifier input function".into()));
        }
        // findTypeInputFunction() and its relatives: of one argument, or of
        // three
        let me = shell.oid;
        let shown = || format_type_be(me);
        let mut warn = vec![];
        let mut volatile = |oid: u32, what: &str, name: &str| {
            if pgcat::proc_row(oid).is_some_and(|p| p.volatile == 'v') {
                warn.push(("WARNING", format!("type {what} function {} should not be volatile", names::dotted(name))));
            }
        };
        let reader = |what: &str, first: u32| -> PgResult<Option<(u32, String)>> {
            let Some(d) = get(what) else { return Ok(None) };
            let name = def_function(d)?;
            let types = [first, DataType::Oid.oid(), DataType::Int4.oid()];
            let oid = match (lookup_function(&name, &types[..1])?, lookup_function(&name, &types)?) {
                (Some(_), Some(_)) => return pg_err!(code::AMBIGUOUS_FUNCTION, "type {what} function {} has multiple matches", names::dotted(&name)),
                (Some(o), _) | (_, Some(o)) => o,
                _ => return Err(no_function(&name, &types[..1])),
            };
            if pgcat::proc_row(oid).is_none_or(|p| p.ret != me) {
                return Err(invalid(format!("type {what} function {} must return type {}", names::dotted(&name), shown())));
            }
            Ok(Some((oid, name)))
        };
        let writer = |what: &str, ret: u32| -> PgResult<Option<(u32, String)>> {
            let Some(d) = get(what) else { return Ok(None) };
            let name = def_function(d)?;
            let oid = lookup_function(&name, &[me])?.ok_or_else(|| no_function(&name, &[me]))?;
            if pgcat::proc_row(oid).is_none_or(|p| p.ret != ret) {
                return Err(invalid(format!("type {what} function {} must return type {}", names::dotted(&name), format_type_be(ret))));
            }
            Ok(Some((oid, name)))
        };
        let found = [(reader("input", CSTRING)?, "input"), (writer("output", CSTRING)?, "output"), (reader("receive", INTERNAL)?, "receive"), (writer("send", DataType::Bytea.oid())?, "send")];
        let mut oids = [0; 7];
        for (k, (f, what)) in found.iter().enumerate() {
            if let Some((oid, name)) = f {
                volatile(*oid, what, name);
                oids[k] = *oid;
            }
        }
        for (k, what, of, arg, ret) in [(4, "typmod_in", "typmod_in", 1263, DataType::Int4.oid()), (5, "typmod_out", "typmod_out", DataType::Int4.oid(), CSTRING)] {
            let Some(d) = get(what) else { continue };
            let name = def_function(d)?;
            oids[k] = lookup_function(&name, &[arg])?.ok_or_else(|| no_function(&name, &[arg]))?;
            if pgcat::proc_row(oids[k]).is_none_or(|p| p.ret != ret) {
                return Err(invalid(format!("{of} function {} must return type {}", names::dotted(&name), format_type_be(ret))));
            }
            volatile(oids[k], if k == 4 { "modifier input" } else { "modifier output" }, &name);
        }
        oids[6] = elem;
        if elem != 0 && !(len > 0 && !byval && pgcat::type_row(elem).is_some_and(|t| t.len > 0)) {
            return pg_err!(code::INVALID_PARAMETER_VALUE, "element type cannot be specified without a subscripting function");
        }
        // TypeCreate()
        if !(len > 0 || len == -1 || len == -2) || len > i16::MAX as i32 {
            return Err(invalid(format!("invalid type internal size {len}")));
        }
        if byval {
            let Some(want) = [(1, 'c'), (2, 's'), (4, 'i'), (8, 'd')].iter().find(|x| x.0 == len) else {
                return Err(invalid(format!("internal size {len} is invalid for passed-by-value type")));
            };
            if want.1 != align {
                return Err(invalid(format!("alignment \"{align}\" is invalid for passed-by-value type of size {len}")));
            }
        } else if len == -1 && !matches!(align, 'i' | 'd') || len == -2 && align != 'c' {
            return Err(invalid(format!("alignment \"{align}\" is invalid for variable-length type")));
        }
        if kept != 'p' && len != -1 {
            return Err(invalid("fixed-size types must have storage PLAIN".into()));
        }
        // (its values are those of the type whose functions these are)
        let source = |oid: u32| pgcat::proc_row(oid).filter(|p| p.lang == 'i').map_or("", |p| p.src);
        let form = pgcat::data::TYPES.iter().find(|t| t.typtype == 'b' && t.input == source(oids[0]) && t.output == source(oids[1]) && t.elem == 0);
        let Some(form) = form.and_then(|t| DataType::from_oid(t.oid)) else {
            return pg_err!(code::FEATURE_NOT_SUPPORTED, "a type whose input and output functions are not those of one built-in type is not implemented yet");
        };
        let base = pgtype::Base { form, oids, len: len as i16, byval, align, storage: kept, category, preferred, delim, collation, default };
        let t = UserType { oid: shell.oid, key: key.to_string(), array_oid: storage.alloc_oid(), array_name: pgtype::array_name(&cat.types, key), comment: shell.comment.clone(), kind: Kind::Base(Box::new(base)) };
        write(storage, txn, &t, false)?;
        r.notices.extend(warn);
        Ok(())
    };
    done().map_err(|mut e| {
        e.extra().notices.extend(warned);
        e
    })?;
    Ok(r)
}

/// DefineRange()
fn create_range(storage: &Storage, txn: &Txn, cat: &Catalog, info: &SessionInfo, key: &str, shell: Option<&UserType>, attrs: &[crate::ast::RangeAttr]) -> PgResult<ExecResult> {
    const KNOWN: [&str; 6] = ["subtype", "subtype_opclass", "collation", "canonical", "subtype_diff", "multirange_type_name"];
    let mut given: [Option<&TypeName>; 6] = Default::default();
    let mut subtype = None;
    for a in attrs {
        let Some(k) = KNOWN.iter().position(|k| *k == a.name) else {
            return pg_err!(code::SYNTAX_ERROR, "type attribute \"{}\" not recognized", a.name);
        };
        if given[k].is_some() {
            return Err(errpos(PgError::new(code::SYNTAX_ERROR, "conflicting or redundant options"), a.loc.get()));
        }
        let Some(v) = &a.value else { return pg_err!(code::SYNTAX_ERROR, "{} requires a parameter", a.name) };
        given[k] = Some(v);
        if k == 0 {
            subtype = Some(match pgcat::type_named(&v.name).filter(|t| t.typtype == 'p') {
                Some(t) => return pg_err!(code::DATATYPE_MISMATCH, "range subtype cannot be {}", format_type_be(t.oid)),
                None => match v.resolve() {
                    Ok(t) => t,
                    Err(e) if e.sqlstate == code::UNDEFINED_OBJECT => return Err(crate::resolve::missing_type(&v.name)),
                    Err(e) => return Err(e),
                },
            });
        }
    }
    let [_, opclass, collation, canonical, diff, multi] = given;
    let Some(subtype) = subtype else { return pg_err!(code::SYNTAX_ERROR, "type attribute \"subtype\" is required") };
    let sub = pgcat::type_row(subtype.oid()).ok_or_else(|| PgError::new(code::INTERNAL_ERROR, "cache lookup failed for type"))?;
    crate::acl::check_type(cat, info, &subtype)?;
    // findRangeSubOpclass()
    let opclass = match opclass {
        Some(o) => {
            let c = crate::opclasscmds::resolve(crate::opclasscmds::BTREE, Some(&o.name), subtype.oid())?;
            if !crate::opclasscmds::like_default(&c).0 {
                return pg_err!(code::FEATURE_NOT_SUPPORTED, "range types with a comparison function of a user are not implemented yet");
            }
            c.oid
        }
        None if !crate::partition::sortable(&subtype) => {
            return Err(PgError::new(code::UNDEFINED_OBJECT, format!("data type {} has no default operator class for access method \"btree\"", format_type_be(sub.oid)))
                .with_hint("You must specify an operator class for the range type or define a default operator class for the subtype."));
        }
        None => crate::syscat::opclass_of(&subtype),
    };
    let collation = match collation {
        Some(_) if sub.collation == 0 => return pg_err!(code::WRONG_OBJECT_TYPE, "range collation specified but subtype does not support collation"),
        Some(c) => crate::collate::existing(&c.name)?,
        None => sub.collation,
    };
    // findRangeCanonicalFunction() and findRangeSubtypeDiffFunction()
    let function = |n: &TypeName, args: &[u32]| {
        let sig = format!("{}({})", names::dotted(&n.name), args.iter().map(|a| format_type_be(*a)).collect::<Vec<_>>().join(", "));
        match pgcat::procs_called(&n.name).into_iter().find(|p| p.args == args) {
            Some(p) => Ok((p, sig)),
            None => Err(PgError::new(code::UNDEFINED_FUNCTION, format!("function {sig} does not exist"))),
        }
    };
    if let Some(n) = canonical {
        let Some(s) = shell else {
            return Err(PgError::new("42P17", "cannot specify a canonical function without a pre-created shell type")
                .with_hint("Create the type as a shell type, then create its canonicalization function, then do a full CREATE TYPE."));
        };
        function(n, &[s.oid])?;
        return pg_err!(code::FEATURE_NOT_SUPPORTED, "canonical functions of range types are not implemented yet");
    }
    let diff = match diff {
        Some(n) => {
            let (p, sig) = function(n, &[sub.oid, sub.oid])?;
            if p.ret != 701 {
                return pg_err!("42P17", "range subtype diff function {sig} must return type double precision");
            }
            if p.volatile != 'i' {
                return pg_err!("42P17", "range subtype diff function {sig} must be immutable");
            }
            p.oid
        }
        None => 0,
    };
    let multi_key = match multi {
        Some(n) => {
            crate::acl::check_create(cat, info, &n.name)?;
            // (int and the like are names of types in pg_catalog)
            if let Ok(t) = DataType::from_sql_name(names::bare(&n.name), None)
                && t.typname() != names::bare(&n.name)
            {
                return Err(exists(t.typname()));
            }
            if !make_room(storage, txn, &cat.types, &n.name)? || n.name == key {
                return Err(exists(&n.name));
            }
            n.name.clone()
        }
        None => {
            // makeMultirangeTypeName()
            let me = names::bare(key);
            let mut n = match me.find("range") {
                Some(i) => format!("{}multi{}", &me[..i], &me[i..]),
                None => format!("{}_multirange", crate::types::clip(me, 52)),
            };
            n.truncate(crate::types::clip(&n, 63).len());
            let k = names::beside(key, &n);
            if cat.types.named(&k).is_some() {
                return Err(exists(&k)
                    .with_detail(format!("Failed while creating a multirange type for type \"{me}\"."))
                    .with_hint("You can manually specify a multirange type name using the \"multirange_type_name\" attribute."));
            }
            k
        }
    };
    let oid = shell.map_or_else(|| storage.alloc_oid(), |t| t.oid);
    let (array, multirange, multi_array) = (storage.alloc_oid(), storage.alloc_oid(), storage.alloc_oid());
    let next = || storage.alloc_oid();
    let kind = Kind::Range(pgtype::Range { subtype, multirange, collation, opclass, diff, make: [next(), next()] });
    let multi_kind = Kind::Multirange { range: oid, make: [next(), next(), next()] };
    let user = |oid, key: &str, array_oid, kind| UserType { oid, key: key.to_string(), array_oid, array_name: pgtype::array_name(&cat.types, key), comment: None, kind };
    write(storage, txn, &user(oid, key, array, kind), shell.is_none())?;
    write(storage, txn, &user(multirange, &multi_key, multi_array, multi_kind), true)?;
    Ok(ExecResult::command("CREATE TYPE"))
}

/// CheckAttributeType()
fn attribute_type(a: &TypeAttr) -> PgResult<DataType> {
    let ty = a.ty.resolve()?;
    if matches!(ty, DataType::Void | DataType::Unknown | DataType::Record) {
        return pg_err!("42P16", "column \"{}\" has pseudo-type {}", a.name, ty.name());
    }
    Ok(ty)
}

fn check_label(l: &str) -> PgResult<()> {
    if l.len() > 63 {
        return Err(PgError::new(code::INVALID_NAME, format!("invalid enum label \"{l}\"")).with_detail("Labels must be 63 bytes or less."));
    }
    Ok(())
}

// ----------------------------------------------------------------------
// Domains
// ----------------------------------------------------------------------

fn define_domain(storage: &Storage, cat: &Catalog, info: &SessionInfo, key: &str, tn: &TypeName, collate: Option<&crate::ast::Collate>, constraints: &[DomainConstraint]) -> PgResult<Domain> {
    use DomainConstraintKind as K;
    let pseudo = pgcat::type_named(&tn.name).is_some_and(|t| t.typtype == 'p');
    if pseudo {
        return Err(errpos(PgError::new(code::DATATYPE_MISMATCH, format!("\"{}\" is not a valid base type for a domain", tn.name)), tn.loc.get()));
    }
    let base = tn.resolve().map_err(|e| errpos(e, tn.loc.get()))?;
    let collation = crate::collate::of_column(&base, collate).map_err(|e| if e.sqlstate == code::DATATYPE_MISMATCH { PgError { position: tn.loc.get().map(|p| p + 1), ..e } } else { e })?;
    let mut d = Domain { base: base.clone(), collation, default: None, not_null: None, checks: vec![] };
    let (mut saw_default, mut null) = (false, None);
    let mut not_null_name = None;
    for c in constraints {
        let at = |state: &'static str, m: &str| Err(errpos(PgError::new(state, m), c.loc.get()));
        match &c.kind {
            K::Default(e) => {
                if saw_default {
                    return at("42601", "multiple default expressions");
                }
                saw_default = true;
                d.default = cook_default(cat, info, key, &base, e)?;
            }
            K::NotNull { no_inherit } => {
                match null {
                    Some(true) => return at("42601", "conflicting NULL/NOT NULL constraints"),
                    Some(false) => return at("42P17", "redundant NOT NULL constraint definition"),
                    None => {}
                }
                if *no_inherit {
                    return at("42P17", "not-null constraints for domains cannot be marked NO INHERIT");
                }
                null = Some(false);
                not_null_name = Some(c.name.clone());
            }
            K::Null => {
                if null == Some(false) {
                    return at("42601", "conflicting NULL/NOT NULL constraints");
                }
                null = Some(true);
            }
            K::Check { no_inherit: true, .. } => return at("42P17", "check constraints for domains cannot be marked NO INHERIT"),
            K::Check { .. } => {}
            K::Refused(state, m) => return at(state, m),
        }
    }
    // the constraints are made after the domain is
    if let Some(name) = not_null_name {
        d.not_null = Some(NotNull { name: constraint_name(cat, key, &d, name.as_deref(), "not_null")?, oid: storage.alloc_oid(), comment: None });
    }
    for c in constraints {
        if let K::Check { expr, .. } = &c.kind {
            add_check(storage, cat, info, key, &mut d, c.name.as_deref(), expr, true)?;
        }
    }
    Ok(d)
}

/// cookDefault(): None if it is just NULL
fn cook_default(cat: &Catalog, info: &SessionInfo, key: &str, base: &DataType, e: &Expr) -> PgResult<Option<Expr>> {
    crate::engine::check_default(cat, info, e, names::bare(key), base).map_err(|x| crate::analyze::assign_errpos(x, e))?;
    if !matches!(base, DataType::Domain(_)) && matches!(e, Expr::Literal(crate::ast::Literal::Null, _)) {
        return Ok(None);
    }
    Ok(Some(e.clone()))
}

/// ChooseConstraintName(), or the name given if it is free
fn constraint_name(cat: &Catalog, key: &str, d: &Domain, given: Option<&str>, label: &str) -> PgResult<String> {
    let mine = |n: &str| d.checks.iter().any(|c| c.name == n) || d.not_null.as_ref().is_some_and(|c| c.name == n);
    if let Some(n) = given {
        if mine(n) {
            return pg_err!(code::DUPLICATE_OBJECT, "constraint \"{n}\" for domain \"{}\" already exists", names::bare(key));
        }
        return Ok(n.to_string());
    }
    let schema = names::schema_of(key);
    let taken = |n: &str| {
        mine(n)
            || cat.types.list().iter().filter(|t| names::schema_of(&t.key) == schema).filter_map(|t| t.domain()).any(|d| d.checks.iter().any(|c| c.name == n) || d.not_null.as_ref().is_some_and(|c| c.name == n))
            || cat.tables.values().filter(|t| names::schema_of(&t.name) == schema).any(|t| t.checks.iter().any(|c| c.name == n) || t.fkeys.iter().any(|c| c.name == n) || t.unique.iter().any(|c| c.name == n))
    };
    let base = format!("{}_{label}", names::bare(key));
    Ok(std::iter::once(base.clone()).chain((1..).map(|i| format!("{base}{i}"))).find(|n| !taken(n)).expect("a free name"))
}

/// domainAddCheckConstraint()
#[allow(clippy::too_many_arguments)]
fn add_check(storage: &Storage, cat: &Catalog, info: &SessionInfo, key: &str, d: &mut Domain, name: Option<&str>, expr: &Expr, valid: bool) -> PgResult<()> {
    let name = constraint_name(cat, key, d, name, "check")?;
    if crate::analyze::contains_sublink(expr) {
        return pg_err!(code::FEATURE_NOT_SUPPORTED, "cannot use subquery in check constraint");
    }
    bind_check(cat, info, &d.base, expr)?;
    d.checks.push(DomainCheck { name, oid: storage.alloc_oid(), expr: expr.clone(), valid, comment: None });
    Ok(())
}

/// get_rels_with_domain(): the tables with columns of the domain (or of a
/// domain over it), and which columns
fn tables_with<'c>(cat: &'c Catalog, oid: u32) -> PgResult<Vec<(&'c Table, Vec<usize>)>> {
    let over = |t: &DataType| {
        let mut t = t.clone();
        while let DataType::Domain(o) = t {
            if o == oid {
                return true;
            }
            t = pgtype::get(o).and_then(|d| d.domain().map(|d| d.base.clone())).unwrap_or(DataType::Void);
        }
        false
    };
    let mut out = Vec::new();
    for t in cat.tables.values() {
        let cols: Vec<usize> = (0..t.columns.len()).filter(|i| over(&t.columns[*i].ty)).collect();
        if let Some(c) = t.columns.iter().find(|c| !over(&c.ty) && contains(&c.ty, &over)) {
            return pg_err!(code::FEATURE_NOT_SUPPORTED, "cannot alter type \"{}\" because column \"{}.{}\" uses it", names::bare(&pgtype::get(oid).map_or(String::new(), |t| t.key.clone())), names::bare(&t.name), c.name);
        }
        if !cols.is_empty() {
            out.push((t, cols));
        }
    }
    out.sort_by_key(|x| x.0.oid);
    Ok(out)
}

/// Is there a part of such a type in values of `ty`?
fn contains(ty: &DataType, what: &dyn Fn(&DataType) -> bool) -> bool {
    what(ty)
        || match ty {
            DataType::Array(e) => contains(e, what),
            DataType::Composite(o) => pgtype::row_desc(*o).unwrap_or_default().iter().any(|c| contains(&c.1, what)),
            DataType::Domain(_) => contains(&pgtype::base_type(ty), what),
            DataType::Range(_) | DataType::Multirange(_) => crate::adt::rangetypes::subtype(ty).is_some_and(|s| contains(&s, what)),
            _ => false,
        }
}

fn validate_not_null(storage: &Storage, txn: &Txn, cat: &Catalog, oid: u32) -> PgResult<()> {
    for (t, cols) in tables_with(cat, oid)? {
        storage.mark_ddl_index(txn, t.oid)?;
        for (_, row) in storage.scan(txn, t.oid)? {
            if let Some(i) = cols.iter().find(|i| row.get(**i).is_none_or(Datum::is_null)) {
                return pg_err!(code::NOT_NULL_VIOLATION, "column \"{}\" of table \"{}\" contains null values", t.columns[*i].name, t.name);
            }
        }
    }
    Ok(())
}

fn validate_check(storage: &Storage, txn: &Txn, cat: &Catalog, info: &SessionInfo, oid: u32, d: &Domain, e: &Expr) -> PgResult<()> {
    let e = bind_check(cat, info, &d.base, e)?;
    let ctx = ExecCtx::new(cat, &NoRows, &[], info);
    for (t, cols) in tables_with(cat, oid)? {
        storage.mark_ddl_index(txn, t.oid)?;
        for (_, row) in storage.scan(txn, t.oid)? {
            for i in &cols {
                let v = vec![row.get(*i).cloned().unwrap_or(Datum::Null)];
                if eval(&e, &v, &ctx, None)? == Datum::Bool(false) {
                    return pg_err!(code::CHECK_VIOLATION, "column \"{}\" of table \"{}\" contains values that violate the new constraint", t.columns[*i].name, t.name);
                }
            }
        }
    }
    Ok(())
}

// ----------------------------------------------------------------------
// ALTER
// ----------------------------------------------------------------------

/// The type that a command names
fn named(cat: &Catalog, tn: &TypeName) -> PgResult<Arc<UserType>> {
    let shown = |oid| format_type_be(oid);
    match pgtype::token_oid(&tn.name) {
        Some(oid) => match cat.types.get(oid) {
            Some(t) => Ok(t.clone()),
            None => {
                let elem = pgcat::get_element_type(oid);
                Err(PgError::new(code::WRONG_OBJECT_TYPE, format!("cannot alter array type {}", shown(oid))).with_hint(format!("You can alter type {}, which will alter the array type as well.", shown(elem))))
            }
        },
        None => match pgcat::type_named(&tn.name).or_else(|| tn.resolve().ok().and_then(|t| pgcat::type_row(t.oid()))) {
            Some(t) => Err(PgError::new("42501", format!("must be owner of type {}", format_type_be(t.oid)))),
            None => Err(crate::resolve::missing_type(&tn.name)),
        },
    }
}

fn not_domain(t: &UserType) -> PgError {
    PgError::new(code::WRONG_OBJECT_TYPE, format!("{} is not a domain", format_type_be(t.oid)))
}

fn row_type(t: &UserType) -> PgError {
    PgError::new(code::WRONG_OBJECT_TYPE, format!("{} is a table's row type", format_type_be(t.oid))).with_hint("Use ALTER TABLE instead.")
}

pub fn alter(db: &Database, txn: &Txn, cat: &Catalog, info: &SessionInfo, domain: bool, tn: &TypeName, action: &AlterTypeAction, ri: &mut crate::ri::RiState) -> PgResult<ExecResult> {
    use AlterTypeAction as A;
    let storage = &db.storage;
    let mut r = ExecResult::command(if domain { "ALTER DOMAIN" } else { "ALTER TYPE" });
    if domain && pgtype::token_oid(&tn.name).is_none() && (pgcat::type_named(&tn.name).is_some() || tn.resolve().is_ok()) {
        return pg_err!(code::WRONG_OBJECT_TYPE, "{} is not a domain", format_type_be(tn.resolve()?.oid()));
    }
    let old = named(cat, tn)?;
    if domain && old.domain().is_none() {
        return Err(not_domain(&old));
    }
    let mut t = (*old).clone();
    match action {
        A::Rename(to) => {
            if !old.own() {
                return Err(row_type(&old));
            }
            rename(storage, txn, cat, &mut t, names::beside(&old.key, to))?;
        }
        A::Schema(to) => {
            if !old.own() {
                return Err(row_type(&old));
            }
            set_schema(storage, txn, cat, &mut t, to)?;
        }
        A::Owner(_) => {
            if !old.own() {
                return Err(row_type(&old));
            }
            return Ok(r);
        }
        A::AddValue { .. } | A::RenameValue { .. } => {
            let Kind::Enum(labels) = &mut t.kind else {
                return pg_err!(code::WRONG_OBJECT_TYPE, "{} is not an enum", format_type_be(old.oid));
            };
            match action {
                A::AddValue { label, if_not_exists, neighbor, after } => {
                    if !add_label(storage, labels, label, *if_not_exists, neighbor.as_deref(), *after)? {
                        r.notices.push(("NOTICE", format!("enum label \"{label}\" already exists, skipping")));
                        return Ok(r);
                    }
                }
                A::RenameValue { from, to } => {
                    check_label(to)?;
                    let i = labels.iter().position(|l| l.label == *from);
                    let Some(i) = i else { return pg_err!(code::INVALID_PARAMETER_VALUE, "\"{from}\" is not an existing enum label") };
                    if labels.iter().any(|l| l.label == *to) {
                        return pg_err!(code::DUPLICATE_OBJECT, "enum label \"{to}\" already exists");
                    }
                    labels[i].label = to.clone();
                    follow_label(storage, txn, cat, info, &t, from, to)?;
                }
                _ => unreachable!(),
            }
        }
        A::Attributes(cmds) => return alter_attributes(db, txn, cat, info, &old, cmds, r, ri),
        A::RenameAttribute { from, to, cascade, .. } => {
            let Kind::Composite(c) = &mut t.kind else { return Err(not_composite(&old)) };
            if !old.own() {
                return Err(not_composite(&old));
            }
            let mut desc = (*c.desc).clone();
            let Some(i) = desc.iter().position(|d| d.0 == *from) else { return pg_err!(code::UNDEFINED_COLUMN, "column \"{from}\" does not exist") };
            if desc.iter().any(|d| d.0 == *to) {
                return pg_err!(code::DUPLICATE_COLUMN, "column \"{to}\" of relation \"{}\" already exists", names::bare(&old.key));
            }
            desc[i].0 = to.clone();
            c.desc = Arc::new(desc);
            c.comments.iter_mut().filter(|x| x.0 == *from).for_each(|x| x.0 = to.clone());
            c.collations.iter_mut().filter(|x| x.0 == *from).for_each(|x| x.0 = to.clone());
            follow_rename(storage, txn, cat, info, &t, from, to)?;
            change_typed_tables(db, txn, cat, info, &old, &[], Some((from, to, *cascade)))?;
        }
        _ => {
            let Kind::Domain(d) = &mut t.kind else { return Err(not_domain(&old)) };
            alter_domain(storage, txn, cat, info, &old, d, action, &mut r)?;
        }
    }
    write(storage, txn, &t, false)?;
    Ok(r)
}

fn not_composite(t: &UserType) -> PgError {
    match &t.kind {
        Kind::Composite(_) => PgError::new(code::WRONG_OBJECT_TYPE, format!("\"{}\" is not a composite type", names::bare(&t.key))),
        _ => PgError::new(code::UNDEFINED_TABLE, format!("relation \"{}\" does not exist", names::bare(&t.key))),
    }
}

/// RenameTypeInternal()
fn rename(storage: &Storage, txn: &Txn, cat: &Catalog, t: &mut UserType, to: String) -> PgResult<()> {
    if !make_room(storage, txn, &cat.types, &to)? {
        return Err(exists(&to));
    }
    if t.composite().is_some() && cat.relation_exists(&to) {
        return pg_err!(code::DUPLICATE_TABLE, "relation \"{}\" already exists", names::bare(&to));
    }
    t.key = to;
    t.array_name = pgtype::array_name(&cat.types, &t.key);
    Ok(())
}

/// AlterTypeNamespace()
fn set_schema(storage: &Storage, txn: &Txn, cat: &Catalog, t: &mut UserType, to: &str) -> PgResult<()> {
    if !cat.schemas.contains_key(to) {
        return Err(names::no_schema(to));
    }
    schema::check_move(names::schema_of(&t.key), to)?;
    let key = names::key(to, names::bare(&t.key));
    if key == t.key {
        return Ok(());
    }
    if cat.types.named(&key).is_some() {
        return pg_err!(code::DUPLICATE_OBJECT, "type \"{}\" already exists in schema \"{to}\"", names::bare(&key));
    }
    if let Some(s) = cat.schemas.get(to) {
        storage.mark_ddl_use(txn, s.oid)?;
    }
    t.key = key;
    t.array_name = pgtype::array_name(&cat.types, &t.key);
    Ok(())
}

/// AddEnumLabel(). false: it is there already
fn add_label(storage: &Storage, labels: &mut Vec<Label>, new: &str, skip: bool, neighbor: Option<&str>, after: bool) -> PgResult<bool> {
    check_label(new)?;
    if labels.iter().any(|l| l.label == new) {
        return if skip { Ok(false) } else { pg_err!(code::DUPLICATE_OBJECT, "enum label \"{new}\" already exists") };
    }
    let mut at = labels.len();
    if let Some(n) = neighbor {
        let Some(i) = labels.iter().position(|l| l.label == n) else { return pg_err!(code::INVALID_PARAMETER_VALUE, "\"{n}\" is not an existing enum label") };
        at = i + after as usize;
    }
    // (halfway between its neighbors, or next to the first or last one)
    fn place<T: Copy>(v: &[T], at: usize, one: T, mid: impl Fn(T, T) -> T, step: impl Fn(T, T, bool) -> T) -> T {
        match (at.checked_sub(1).map(|i| v[i]), v.get(at)) {
            (None, None) => one,
            (Some(a), None) => step(a, one, true),
            (None, Some(b)) => step(*b, one, false),
            (Some(a), Some(b)) => mid(a, *b),
        }
    }
    let orders: Vec<f64> = labels.iter().map(|l| l.order).collect();
    let order = place(&orders, at, 1.0, |a, b| (a + b) / 2.0, |a, o, up| if up { a + o } else { a - o });
    if orders.contains(&order) {
        return pg_err!(code::PROGRAM_LIMIT_EXCEEDED, "too many labels were added at this place of the enum");
    }
    loop {
        let v: Vec<f32> = labels.iter().map(|l| l.shown).collect();
        let shown = place(&v, at, 1.0, |a, b| (a + b) / 2.0, |a, o, up| if up { a + o } else { a - o });
        if v.contains(&shown) {
            // RenumberEnumType()
            labels.iter_mut().enumerate().for_each(|(i, l)| l.shown = (i + 1) as f32);
            continue;
        }
        labels.insert(at, Label { oid: storage.alloc_oid(), order, shown, label: new.to_string() });
        return Ok(true);
    }
}

#[allow(clippy::too_many_arguments)]
fn alter_domain(storage: &Storage, txn: &Txn, cat: &Catalog, info: &SessionInfo, t: &UserType, d: &mut Domain, action: &AlterTypeAction, r: &mut ExecResult) -> PgResult<()> {
    use AlterTypeAction as A;
    let me = names::bare(&t.key);
    let missing = |n: &str| format!("constraint \"{n}\" of domain \"{me}\" does not exist");
    match action {
        A::SetDefault(e) => d.default = e.as_ref().map(|e| cook_default(cat, info, &t.key, &d.base, e)).transpose()?.flatten(),
        A::SetNotNull(false) => d.not_null = None,
        A::SetNotNull(true) if d.not_null.is_some() => {}
        A::SetNotNull(true) => {
            validate_not_null(storage, txn, cat, t.oid)?;
            d.not_null = Some(NotNull { name: constraint_name(cat, &t.key, d, None, "not_null")?, oid: storage.alloc_oid(), comment: None });
        }
        A::AddConstraint(c) => match &c.kind {
            DomainConstraintKind::Check { no_inherit: true, .. } => return Err(errpos(PgError::new("42P17", "check constraints for domains cannot be marked NO INHERIT"), c.loc.get())),
            DomainConstraintKind::Check { expr, not_valid, .. } => {
                add_check(storage, cat, info, &t.key, d, c.name.as_deref(), expr, !not_valid)?;
                if !not_valid {
                    validate_check(storage, txn, cat, info, t.oid, d, expr)?;
                }
            }
            DomainConstraintKind::NotNull { .. } => {
                if d.not_null.is_none() {
                    let name = constraint_name(cat, &t.key, d, c.name.as_deref(), "not_null")?;
                    validate_not_null(storage, txn, cat, t.oid)?;
                    d.not_null = Some(NotNull { name, oid: storage.alloc_oid(), comment: None });
                }
            }
            _ => unreachable!("the parser lets no others through"),
        },
        A::DropConstraint { name, if_exists, .. } => {
            let n = d.checks.len();
            d.checks.retain(|c| c.name != *name);
            if d.checks.len() == n {
                if d.not_null.as_ref().is_some_and(|c| c.name == *name) {
                    d.not_null = None;
                } else if *if_exists {
                    r.notices.push(("NOTICE", format!("{}, skipping", missing(name))));
                } else {
                    return pg_err!(code::UNDEFINED_OBJECT, "{}", missing(name));
                }
            }
        }
        A::ValidateConstraint(name) => {
            let Some(i) = d.checks.iter().position(|c| c.name == *name) else {
                if d.not_null.as_ref().is_some_and(|c| c.name == *name) {
                    return pg_err!(code::WRONG_OBJECT_TYPE, "constraint \"{name}\" of domain \"{me}\" is not a check constraint");
                }
                return pg_err!(code::UNDEFINED_OBJECT, "{}", missing(name));
            };
            if !d.checks[i].valid {
                validate_check(storage, txn, cat, info, t.oid, d, &d.checks[i].expr)?;
                d.checks[i].valid = true;
            }
        }
        A::RenameConstraint { from, to } => {
            if !d.checks.iter().any(|c| c.name == *from) && d.not_null.as_ref().is_none_or(|c| c.name != *from) {
                return pg_err!(code::UNDEFINED_OBJECT, "constraint \"{from}\" for domain {} does not exist", t.shown());
            }
            if d.checks.iter().any(|c| c.name == *to) || d.not_null.as_ref().is_some_and(|c| c.name == *to) {
                return pg_err!(code::DUPLICATE_OBJECT, "constraint \"{to}\" for domain {} already exists", t.shown());
            }
            d.checks.iter_mut().filter(|c| c.name == *from).for_each(|c| c.name = to.clone());
            d.not_null.iter_mut().filter(|c| c.name == *from).for_each(|c| c.name = to.clone());
        }
        _ => unreachable!("not an action on domains"),
    }
    Ok(())
}

// ----------------------------------------------------------------------
// ALTER TYPE ... ADD, DROP, ALTER ATTRIBUTE
// ----------------------------------------------------------------------

/// What cannot do without a composite type's attributes as they are
enum User {
    DomainCheck(u32, String, PgError),
    Check(String, String, PgError),
    View(String),
}

impl User {
    fn same(&self, other: &User) -> bool {
        match (self, other) {
            (User::DomainCheck(o, n, _), User::DomainCheck(p, m, _)) => o == p && n == m,
            (User::Check(o, n, _), User::Check(p, m, _)) => o == p && n == m,
            (User::View(n), User::View(m)) => n == m,
            _ => false,
        }
    }
}

/// The expressions and views that work now and would not with the type
/// changed to `new`
fn broken_by(cat: &Catalog, info: &SessionInfo, new: &UserType, was: &Catalog) -> Vec<User> {
    let mut changed = cat.clone();
    let mut types = (*cat.types).clone();
    types.add(new.clone());
    changed.types = Arc::new(types);
    let run = |cat: &Catalog| {
        pgtype::enter(cat.types.clone());
        let mut v = Vec::new();
        for t in cat.types.list().into_iter().filter(|t| t.own()) {
            if let Some(d) = t.domain() {
                v.extend(d.checks.iter().filter_map(|c| Some(User::DomainCheck(t.oid, c.name.clone(), crate::domains::bind_check(cat, info, &d.base, &c.expr).err()?))));
            }
        }
        for t in cat.tables.values() {
            for c in &t.checks {
                let mut b = crate::analyze::Binder::plain(cat, info);
                b.push_table_scope(t, None);
                if let Err(e) = b.bind_bool(&c.expr, "CHECK") {
                    v.push(User::Check(t.name.clone(), c.name.clone(), PgError { position: None, ..e }));
                }
            }
        }
        for w in cat.rules() {
            if crate::views::query_columns(cat, info, &w.query).is_err() {
                v.push(User::View(w.name.clone()));
            }
        }
        v
    };
    let after = run(&changed);
    let before = run(was);
    after.into_iter().filter(|a| !before.iter().any(|b| a.same(b))).collect()
}

/// RENAME VALUE: stored expressions have labels as they were written, where
/// PostgreSQL has their oids
fn follow_label(storage: &Storage, txn: &Txn, cat: &Catalog, info: &SessionInfo, new: &UserType, from: &str, to: &str) -> PgResult<()> {
    fn walk(e: &mut Expr, token: &str, from: &str, to: &str) -> bool {
        if let Expr::Cast { expr, type_name, .. } = e
            && type_name.name == token
            && let Expr::Literal(crate::ast::Literal::String(s), _) = &mut **expr
            && s == from
        {
            *s = to.to_string();
            return true;
        }
        let mut hit = false;
        e.for_each_child_mut(&mut |c| hit |= walk(c, token, from, to));
        hit
    }
    let token = crate::pgtype::token(new.oid);
    names::enter(cat, info);
    // as it is shown, with the types of its constants
    let follow = |t: &crate::catalog::Table, e: &mut Expr, sql: String| {
        let Some(mut x) = crate::indexing::again(cat, info, t, &sql) else { return false };
        let hit = walk(&mut x, &token, from, to);
        if hit {
            *e = x;
        }
        hit
    };
    let mut done = cat.clone();
    for old in cat.tables.values() {
        let mut t = old.clone();
        let mut changed = false;
        for c in &mut t.checks {
            let sql = crate::syscat::check_expr_sql(old, &c.expr, false);
            changed |= follow(old, &mut c.expr, sql);
        }
        for (i, c) in t.columns.iter_mut().enumerate().filter(|(_, c)| !c.serial) {
            if let (Some(e), Some(sql)) = (&mut c.default, crate::syscat::default_expr(old, i + 1, false)) {
                changed |= follow(old, e, sql);
            }
        }
        for m in t.indexes.iter_mut().filter_map(|i| i.more.as_mut()) {
            let m = Arc::make_mut(m);
            for e in &mut m.exprs {
                let sql = crate::partition::key_expr_sql(old, e, false).0;
                changed |= follow(old, e, sql);
            }
            if let Some(p) = &mut m.pred {
                let sql = crate::syscat::check_expr_sql(old, p, false);
                changed |= follow(old, p, sql);
            }
        }
        let bound = |t: &crate::catalog::Table| t.bound.as_ref().is_some_and(|b| format!("{b:?}").contains(&format!("String({from:?})")));
        if bound(old) && cat.ancestors(old).iter().any(|p| p.columns.iter().any(|c| pgtype::mentions(&c.ty, new.oid))) {
            return pg_err!(code::FEATURE_NOT_SUPPORTED, "renaming a label that the bound of partition \"{}\" uses is not implemented yet", names::bare(&old.name));
        }
        if changed {
            storage.mark_ddl(txn, t.oid)?;
            crate::schema::rewrite_table(storage, txn, old, &t)?;
            done.tables.insert(t.name.clone(), t);
        }
    }
    // what else has it
    if let Some(u) = broken_by(&done, info, new, cat).into_iter().next() {
        let what = match u {
            User::View(n) => format!("view {}", names::shown(&n)),
            User::DomainCheck(o, n, _) => format!("constraint {n} on domain {}", format_type_be(o)),
            User::Check(t, n, _) => format!("constraint {n} on table {}", names::shown(&t)),
        };
        return pg_err!(code::FEATURE_NOT_SUPPORTED, "renaming a label that {what} uses is not implemented yet");
    }
    Ok(())
}

/// RENAME ATTRIBUTE: the constraints of domains name it
fn follow_rename(storage: &Storage, txn: &Txn, cat: &Catalog, info: &SessionInfo, new: &UserType, from: &str, to: &str) -> PgResult<()> {
    fn walk(e: &mut Expr, from: &str, to: &str) {
        if let Expr::Field { name, .. } = e
            && name == from
        {
            *name = to.to_string();
        }
        e.for_each_child_mut(&mut |c| walk(c, from, to));
    }
    let mut domains: Vec<UserType> = Vec::new();
    for u in broken_by(cat, info, new, cat) {
        let User::DomainCheck(oid, name, _) = u else {
            return pg_err!(code::FEATURE_NOT_SUPPORTED, "renaming an attribute that a view or a table's constraint uses is not implemented yet");
        };
        if !domains.iter().any(|d| d.oid == oid) {
            domains.push((**cat.types.get(oid).expect("just seen")).clone());
        }
        let d = domains.iter_mut().find(|d| d.oid == oid).expect("just added");
        let Kind::Domain(d) = &mut d.kind else { continue };
        d.checks.iter_mut().filter(|c| c.name == name).for_each(|c| walk(&mut c.expr, from, to));
    }
    for d in &domains {
        storage.mark_ddl(txn, d.oid)?;
        write(storage, txn, d, false)?;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn alter_attributes(db: &Database, txn: &Txn, cat: &Catalog, info: &SessionInfo, t: &UserType, cmds: &[AttrCmd], mut r: ExecResult, ri: &mut crate::ri::RiState) -> PgResult<ExecResult> {
    let Some(c) = t.composite().filter(|c| c.alone) else { return Err(not_composite(t)) };
    let mut desc = (*c.desc).clone();
    let mut comments = c.comments.clone();
    let mut collations = c.collations.clone();
    // what each new attribute was
    let mut from: Vec<Option<usize>> = (0..desc.len()).map(Some).collect();
    let me = names::bare(&t.key);
    let missing = |n: &str| pg_err!(code::UNDEFINED_COLUMN, "column \"{n}\" of relation \"{me}\" does not exist");
    for cmd in cmds {
        match cmd {
            AttrCmd::Add { attr, .. } => {
                let ty = attribute_type(attr)?;
                check_member(&ty, t.oid)?;
                if desc.iter().any(|d| d.0 == attr.name) {
                    return pg_err!(code::DUPLICATE_COLUMN, "column \"{}\" of relation \"{me}\" already exists", attr.name);
                }
                let c = crate::collate::of_column(&ty, attr.collate.as_ref())?;
                collations.extend((c != 0).then(|| (attr.name.clone(), c)));
                desc.push((attr.name.clone(), ty));
                from.push(None);
            }
            AttrCmd::Drop { name, if_exists, .. } => match desc.iter().position(|d| d.0 == *name) {
                Some(i) => {
                    desc.remove(i);
                    from.remove(i);
                    comments.retain(|x| x.0 != *name);
                    collations.retain(|x| x.0 != *name);
                }
                None if *if_exists => r.notices.push(("NOTICE", format!("column \"{name}\" of relation \"{me}\" does not exist, skipping"))),
                None => return missing(name),
            },
            AttrCmd::Alter { attr, .. } => {
                let ty = attribute_type(attr)?;
                let Some(i) = desc.iter().position(|d| d.0 == attr.name) else { return missing(&attr.name) };
                used_by_column(cat, t.oid, &format!("cannot alter type \"{me}\" because "), "uses it")?;
                let c = crate::collate::of_column(&ty, attr.collate.as_ref())?;
                collations.retain(|x| x.0 != attr.name);
                collations.extend((c != 0).then(|| (attr.name.clone(), c)));
                desc[i].1 = ty;
            }
        }
    }
    let new = UserType { kind: Kind::Composite(Composite { relid: c.relid, desc: Arc::new(desc), alone: true, of_type: 0, parents: vec![], comments, collations }), ..t.clone() };
    // what uses each attribute that goes, and then what the new types break
    let mut gone: Vec<(Option<(&String, bool)>, Vec<User>)> = Vec::new();
    for cmd in cmds {
        if let AttrCmd::Drop { name, cascade, .. } = cmd
            && c.desc.iter().any(|d| d.0 == *name)
        {
            let rest = c.desc.iter().filter(|d| d.0 != *name).cloned().collect();
            let without = UserType { kind: Kind::Composite(Composite { relid: c.relid, desc: Arc::new(rest), alone: true, of_type: 0, parents: vec![], comments: vec![], collations: c.collations.clone() }), ..t.clone() };
            let mut users = broken_by(cat, info, &without, cat);
            users.retain(|u| !gone.iter().any(|g| g.1.iter().any(|x| u.same(x))));
            gone.push((Some((name, *cascade)), users));
        }
    }
    if cmds.iter().any(|c| matches!(c, AttrCmd::Alter { .. })) {
        let mut users = broken_by(cat, info, &new, cat);
        users.retain(|u| !gone.iter().any(|g| g.1.iter().any(|x| u.same(x))));
        gone.push((None, users));
    }
    for (dropped, users) in gone {
        if users.is_empty() {
            continue;
        }
        let Some((name, cascade)) = dropped else {
            // the constraint is parsed again (ATPostAlterTypeParse())
            return Err(users
                .into_iter()
                .find_map(|u| match u {
                    User::DomainCheck(_, _, e) | User::Check(_, _, e) => Some(e),
                    User::View(_) => None,
                })
                .unwrap_or_else(|| PgError::new(code::FEATURE_NOT_SUPPORTED, "cannot alter type of a column used by a view or rule")));
        };
        let told: Vec<String> = users
            .iter()
            .map(|u| match u {
                User::DomainCheck(_, c, _) => format!("constraint {}", c),
                User::Check(t, c, _) => format!("constraint {} on table {}", c, names::shown(t)),
                User::View(v) => format!("view {}", names::shown(v)),
            })
            .collect();
        let what = format!("column {} of composite type {}", name, t.shown());
        if !cascade {
            let lines = told.iter().map(|u| format!("{u} depends on {what}")).collect();
            return Err(PgError::new(code::DEPENDENT_OBJECTS_STILL_EXIST, format!("cannot drop {what} because other objects depend on it"))
                .with_detail(crate::engine::first_hundred(lines))
                .with_hint("Use DROP ... CASCADE to drop the dependent objects too."));
        }
        r.notices.push(("NOTICE", crate::engine::cascade_notice(&told)));
        for u in users {
            let cat = db.catalog(txn, info)?;
            match u {
                User::DomainCheck(oid, name, _) => {
                    let tn = TypeName { name: pgtype::token(oid), typmod: None, scale: None, loc: crate::ast::Loc::NONE };
                    alter(db, txn, &cat, info, true, &tn, &AlterTypeAction::DropConstraint { name, if_exists: true, cascade }, ri)?;
                }
                User::Check(t, c, _) => schema::drop_objects(db, txn, &cat, info, &[Object::Constraint(t, c)], true, ri, &mut vec![])?,
                User::View(v) => schema::drop_objects(db, txn, &cat, info, &[Object::View(v)], true, ri, &mut vec![])?,
            }
        }
    }
    change_typed_tables(db, txn, cat, info, t, cmds, None)?;
    write(&db.storage, txn, &new, false)?;
    let same = from.len() == c.desc.len() && from.iter().enumerate().all(|(i, f)| *f == Some(i));
    if !same {
        reshape(&db.storage, txn, cat, info, t.oid, &from)?;
    }
    Ok(r)
}

/// check_of_type()
fn of_type(cat: &Catalog, info: &SessionInfo, t: &TypeName) -> PgResult<Arc<UserType>> {
    let oid = crate::operatorcmds::type_id(cat, t).map_err(|e| crate::analyze::errpos(e, t.loc.get()))?;
    let Some(u) = pgtype::get(oid).filter(|u| u.composite().is_some()) else {
        return pg_err!(code::WRONG_OBJECT_TYPE, "type {} is not a composite type", format_type_be(oid));
    };
    if u.composite().is_some_and(|c| !c.alone) {
        return Err(PgError::new(code::WRONG_OBJECT_TYPE, format!("type {} is the row type of another table", format_type_be(oid))).with_detail("A typed table must use a stand-alone composite type created with CREATE TYPE."));
    }
    crate::acl::check_type(cat, info, &DataType::Composite(oid))?;
    Ok(u)
}

/// transformOfType(), and the options that the command has for the columns
pub fn typed_table(cat: &Catalog, info: &SessionInfo, c: &crate::ast::CreateTableStmt, t: &TypeName) -> PgResult<crate::ast::CreateTableStmt> {
    let u = of_type(cat, info, t)?;
    let mut new = crate::ast::CreateTableStmt { typed: u.oid, of_type: None, source: String::new(), columns: vec![], ..c.clone() };
    let desc = pgtype::row_desc(u.oid).unwrap_or_default();
    for (i, x) in c.columns.iter().enumerate() {
        if c.columns[..i].iter().any(|y| y.name == x.name) {
            return pg_err!(code::DUPLICATE_COLUMN, "column \"{}\" specified more than once", x.name);
        }
        if !desc.iter().any(|d| d.0 == x.name) {
            return pg_err!(code::UNDEFINED_COLUMN, "column \"{}\" does not exist", x.name);
        }
    }
    if c.columns.iter().any(|x| x.identity.is_some()) {
        return pg_err!(code::FEATURE_NOT_SUPPORTED, "identity columns are not supported on typed tables");
    }
    for (name, ty) in desc.iter() {
        let mut col = match c.columns.iter().find(|x| x.name == *name) {
            Some(x) => x.clone(),
            None => crate::parser::plain_column(name)?,
        };
        col.type_name = crate::parser::parse_type_name(&ty.stored())?;
        let own = u.composite().and_then(|k| k.collations.iter().find(|x| x.0 == *name)).map(|x| x.1);
        col.collate = own.map(|o| crate::ast::Collate { name: crate::collate::stored(o), loc: crate::ast::Loc::NONE });
        new.columns.push(col);
    }
    Ok(new)
}

/// ATExecAddOf()
pub fn attach_type(cat: &Catalog, info: &SessionInfo, t: &crate::catalog::Table, n: &TypeName) -> PgResult<u32> {
    let u = of_type(cat, info, n)?;
    if !t.parents.is_empty() {
        return pg_err!(code::WRONG_OBJECT_TYPE, "typed tables cannot inherit");
    }
    let desc = pgtype::row_desc(u.oid).unwrap_or_default();
    let wrong = |m: String| PgError::new(code::DATATYPE_MISMATCH, m);
    for (i, (name, ty)) in desc.iter().enumerate() {
        let Some(c) = t.columns.get(i) else { return Err(wrong(format!("table is missing column \"{name}\""))) };
        if c.name != *name {
            return Err(wrong(format!("table has column \"{}\" where type requires \"{name}\"", c.name)));
        }
        if c.ty != *ty {
            return Err(wrong(format!("table \"{}\" has different type for column \"{name}\"", names::bare(&t.name))));
        }
    }
    match t.columns.get(desc.len()) {
        Some(c) => Err(wrong(format!("table has extra column \"{}\"", c.name))),
        None => Ok(u.oid),
    }
}

/// find_typed_table_dependencies(), and what ALTER TYPE changes in them
fn change_typed_tables(db: &Database, txn: &Txn, cat: &Catalog, info: &SessionInfo, t: &UserType, cmds: &[AttrCmd], rename: Option<(&str, &str, bool)>) -> PgResult<()> {
    use crate::ast::AlterAction as A;
    let tables: Vec<String> = cat.tables.values().filter(|x| x.of_type == t.oid).map(|x| x.name.clone()).collect();
    if tables.is_empty() {
        return Ok(());
    }
    if rename.is_some_and(|r| !r.2) || cmds.iter().any(|c| !matches!(c, AttrCmd::Add { cascade: true, .. } | AttrCmd::Drop { cascade: true, .. } | AttrCmd::Alter { cascade: true, .. })) {
        return Err(PgError::new(code::DEPENDENT_OBJECTS_STILL_EXIST, format!("cannot alter type \"{}\" because it is the type of a typed table", names::bare(&t.key))).with_hint("Use ALTER ... CASCADE to alter the typed tables too."));
    }
    for table in tables {
        let mut actions = vec![A::Typed(0)];
        actions.extend(rename.map(|(from, to, _)| A::RenameColumn { from: from.into(), to: to.into() }));
        for c in cmds {
            actions.push(match c {
                AttrCmd::Add { attr, .. } => A::AddColumn { col: crate::ast::ColumnDef { type_name: attr.ty.clone(), collate: attr.collate.clone(), ..crate::parser::plain_column(&attr.name)? }, if_not_exists: false },
                AttrCmd::Drop { name, if_exists, .. } => A::DropColumn { name: name.clone(), if_exists: *if_exists, cascade: true },
                AttrCmd::Alter { attr, .. } => A::AlterType { column: attr.name.clone(), type_name: attr.ty.clone(), collate: attr.collate.clone(), using: None, loc: crate::ast::Loc::NONE },
            });
        }
        actions.push(A::Typed(t.oid));
        let a = crate::ast::AlterTableStmt { view: false, foreign: false, matview: false, only: false, table, if_exists: false, actions };
        let cat = db.catalog(txn, info)?;
        crate::engine::alter_table(&db.storage, txn, &cat, info, &a)?;
    }
    Ok(())
}

/// CheckAttributeType(): a row cannot have itself in it
pub fn check_member(ty: &DataType, of: u32) -> PgResult<()> {
    if contains(ty, &|x| *x == DataType::Composite(of)) {
        return pg_err!("42P16", "composite type {} cannot be made a member of itself", format_type_be(of));
    }
    Ok(())
}

/// find_composite_type_dependencies()
pub fn used_by_column(cat: &Catalog, oid: u32, what: &str, how: &str) -> PgResult<()> {
    let is = |x: &DataType| *x == DataType::Composite(oid);
    // (what uses the array type is found first)
    for (array, t) in [true, false].into_iter().flat_map(|a| cat.tables.values().map(move |t| (a, t))) {
        if let Some(c) = t.columns.iter().find(|c| matches!(c.ty, DataType::Array(_)) == array && contains(&c.ty, &is)) {
            return pg_err!(code::FEATURE_NOT_SUPPORTED, "{what}column \"{}.{}\" {how}", names::bare(&t.name), c.name);
        }
    }
    Ok(())
}

/// The stored values of a composite type get and lose fields: `from` has
/// what each of the new fields was
pub fn reshape(storage: &Storage, txn: &Txn, cat: &Catalog, info: &SessionInfo, oid: u32, from: &[Option<usize>]) -> PgResult<()> {
    fn change(d: &mut Datum, oid: u32, from: &[Option<usize>]) {
        match d {
            Datum::Array(a) => {
                let mut v = (**a).clone();
                v.items.iter_mut().for_each(|x| change(x, oid, from));
                *a = Arc::new(v);
            }
            Datum::Record(r) => {
                let mut vals = r.vals.clone();
                vals.iter_mut().for_each(|x| change(x, oid, from));
                if r.typ == oid {
                    vals = from.iter().map(|f| f.and_then(|i| vals.get(i).cloned()).unwrap_or(Datum::Null)).collect();
                }
                *d = RecordVal::of_type(vals, r.typ);
            }
            _ => {}
        }
    }
    let is = |x: &DataType| *x == DataType::Composite(oid);
    for t in cat.tables.values() {
        let cols: Vec<usize> = (0..t.columns.len()).filter(|i| contains(&t.columns[*i].ty, &is)).collect();
        if cols.is_empty() {
            continue;
        }
        storage.mark_ddl(txn, t.oid)?;
        crate::engine::change_rows(storage, txn, cat, info, t, &|row| cols.iter().for_each(|i| change(&mut row[*i], oid, from)))?;
    }
    Ok(())
}

// ----------------------------------------------------------------------
// DROP and COMMENT
// ----------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
pub fn drop(db: &Database, txn: &Txn, cat: &Catalog, info: &SessionInfo, domain: bool, list: &[TypeName], if_exists: bool, cascade: bool, ri: &mut crate::ri::RiState) -> PgResult<ExecResult> {
    let mut r = ExecResult::command(if domain { "DROP DOMAIN" } else { "DROP TYPE" });
    let mut roots = Vec::new();
    for tn in list {
        let known = pgtype::token_oid(&tn.name).or_else(|| tn.resolve().ok().map(|t| t.oid()));
        let Some(oid) = known else {
            if !if_exists {
                return Err(crate::resolve::missing_type(&tn.name));
            }
            // schema_does_not_exist_skipping()
            r.notices.push((
                "NOTICE",
                match names::missing_schema(cat, &tn.name) {
                    Some(s) => format!("schema \"{s}\" does not exist, skipping"),
                    None => format!("type \"{}\" does not exist, skipping", names::dotted(&tn.name)),
                },
            ));
            continue;
        };
        if domain && pgcat::type_row(oid).is_none_or(|t| t.typtype != 'd') {
            return pg_err!(code::WRONG_OBJECT_TYPE, "\"{}\" is not a domain", names::dotted(&tn.name));
        }
        let Some(t) = cat.types.get(oid) else {
            let e = pgcat::get_element_type(oid);
            if oid >= pgcat::FIRST_NORMAL_OID {
                return Err(PgError::new(code::DEPENDENT_OBJECTS_STILL_EXIST, format!("cannot drop type {} because type {} requires it", format_type_be(oid), format_type_be(e))).with_hint(format!("You can drop type {} instead.", format_type_be(e))));
            }
            return pg_err!(code::DEPENDENT_OBJECTS_STILL_EXIST, "cannot drop type {} because it is required by the database system", format_type_be(oid));
        };
        if !t.own() {
            let rel = schema::relation_described(cat, &t.key);
            return Err(PgError::new(code::DEPENDENT_OBJECTS_STILL_EXIST, format!("cannot drop type {} because {rel} requires it", t.shown())).with_hint(format!("You can drop {rel} instead.")));
        }
        if let Some(r) = t.range_of() {
            let r = format_type_be(r);
            return Err(PgError::new(code::DEPENDENT_OBJECTS_STILL_EXIST, format!("cannot drop type {} because type {r} requires it", t.shown())).with_hint(format!("You can drop type {r} instead.")));
        }
        if !roots.contains(&Object::Type(oid)) {
            roots.push(Object::Type(oid));
        }
    }
    schema::drop_objects(db, txn, cat, info, &roots, cascade, ri, &mut r.notices)?;
    Ok(r)
}

/// COMMENT ON TYPE, DOMAIN and the constraints of domains
pub fn comment(storage: &Storage, txn: &Txn, cat: &Catalog, tn: &TypeName, constraint: Option<&str>, domain: bool, text: Option<String>) -> PgResult<ExecResult> {
    let t = named(cat, tn)?;
    if domain && t.domain().is_none() {
        return Err(if constraint.is_some() { not_domain(&t) } else { PgError::new(code::WRONG_OBJECT_TYPE, format!("\"{}\" is not a domain", names::dotted(names::bare(&t.key)))) });
    }
    if !t.own() {
        return pg_err!(code::FEATURE_NOT_SUPPORTED, "COMMENT ON TYPE of a table's row type is not implemented yet");
    }
    let mut t = (*t).clone();
    match (constraint, &mut t.kind) {
        (Some(n), Kind::Domain(d)) => {
            if let Some(c) = d.checks.iter_mut().find(|c| c.name == n) {
                c.comment = text;
            } else if let Some(c) = d.not_null.as_mut().filter(|c| c.name == n) {
                c.comment = text;
            } else {
                return pg_err!(code::UNDEFINED_OBJECT, "constraint \"{n}\" for domain {} does not exist", quote_identifier(names::bare(&t.key)));
            }
        }
        _ => t.comment = text,
    }
    write(storage, txn, &t, false)?;
    Ok(ExecResult::command("COMMENT"))
}

/// COMMENT ON COLUMN of a composite type
pub fn comment_attribute(storage: &Storage, txn: &Txn, t: &UserType, name: &str, text: Option<String>) -> PgResult<ExecResult> {
    let mut t = t.clone();
    let me = names::bare(&t.key).to_string();
    let Kind::Composite(c) = &mut t.kind else { return Err(PgError::new(code::UNDEFINED_TABLE, format!("relation \"{me}\" does not exist"))) };
    if !c.desc.iter().any(|d| d.0 == name) {
        return pg_err!(code::UNDEFINED_COLUMN, "column \"{name}\" of relation \"{me}\" does not exist");
    }
    c.comments.retain(|x| x.0 != name);
    c.comments.extend(text.map(|s| (name.to_string(), s)));
    storage.mark_ddl_shared(txn, t.oid)?;
    write(storage, txn, &t, false)?;
    Ok(ExecResult::command("COMMENT"))
}

/// What a value given as text is, checked: domain_in(), array_in(),
/// record_in()
pub fn input(cat: &Catalog, info: &SessionInfo, s: &str, ty: &DataType) -> PgResult<Datum> {
    let d = crate::syscat::datum_in(cat, info, s, ty)?;
    if let Some(c) = Checks::new(cat, info, ty)? {
        c.run_alone(&d, cat, info)?;
    }
    Ok(d)
}
