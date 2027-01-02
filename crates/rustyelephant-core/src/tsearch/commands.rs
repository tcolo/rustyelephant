//! CREATE, ALTER and DROP TEXT SEARCH PARSER, DICTIONARY, TEMPLATE and
//! CONFIGURATION: a port of src/backend/commands/tsearchcmds.c (PostgreSQL
//! 19.0).
//!
//! Portions Copyright (c) 1996-2026, PostgreSQL Global Development Group
//! Portions Copyright (c) 1994, Regents of the University of California

use super::objects::{self, existing, named, Body, Class, Object};
use super::tables::TOKENS;
use crate::acl::{self, not_owner};
use crate::analyze::SessionInfo;
use crate::ast::{AlterOpObject, AlterTsConfigStmt, DefElem, TsMapping};
use crate::catalog::Catalog;
use crate::engine::{Database, ExecResult};
use crate::error::{code, PgError, PgResult};
use crate::pg_err;
use crate::names;
use crate::operatorcmds::{def_function, def_name, lookup_function, no_function};
use crate::pgcat::{self, FIRST_NORMAL_OID};
use crate::storage::{Storage, Txn};

const INT4OID: u32 = 23;
const INTERNALOID: u32 = 2281;
const VOIDOID: u32 = 2278;
const TSQUERYOID: u32 = 3615;

fn invalid(m: impl Into<String>) -> PgError {
    PgError::new("42P17", m)
}

/// get_ts_parser_func() and get_ts_template_func()
fn method(d: &DefElem, types: &[u32], result: u32) -> PgResult<u32> {
    let name = def_function(d)?;
    let oid = lookup_function(&name, types)?.ok_or_else(|| no_function(&name, types))?;
    if pgcat::proc_row(oid).is_none_or(|p| p.ret != result) {
        let types: Vec<String> = types.iter().map(|t| pgcat::format_type_be(*t)).collect();
        return Err(invalid(format!("function {}({}) should return type {}", names::dotted(&name), types.join(", "), pgcat::format_type_be(result))));
    }
    Ok(oid)
}

/// As the unique index of the catalog says it
fn taken(cat: &Catalog, class: Class, key: &str) -> PgResult<()> {
    if !cat.ts_objects().any(|o| o.class() == class && o.key == key) {
        return Ok(());
    }
    let (table, column) = match class {
        Class::Parser => ("pg_ts_parser", "prs"),
        Class::Dictionary => ("pg_ts_dict", "dict"),
        Class::Template => ("pg_ts_template", "tmpl"),
        Class::Config => ("pg_ts_config", "cfg"),
        Class::Collation => ("pg_collation", "coll"),
        Class::Conversion => ("pg_conversion", "con"),
    };
    let schema = crate::syscat::ns_oid(cat, key);
    Err(PgError::new(code::UNIQUE_VIOLATION, format!("duplicate key value violates unique constraint \"{table}_{column}name_index\""))
        .with_detail(format!("Key ({column}name, {column}namespace)=({}, {schema}) already exists.", names::bare(key))))
}

/// verify_dictoptions()
fn verify(cat: &Catalog, template: u32, options: &[DefElem]) -> PgResult<()> {
    let Some(Object { body: Body::Template { init, lexize }, key, .. }) = cat.ts_object(Class::Template, template) else {
        return pg_err!(code::INTERNAL_ERROR, "cache lookup failed for text search template {template}");
    };
    if *init == 0 {
        return if options.is_empty() { Ok(()) } else { pg_err!(code::SYNTAX_ERROR, "text search template \"{}\" does not accept options", names::bare(key)) };
    }
    if let Some(t) = objects::template_of(*lexize) {
        objects::build(t, options)?;
    }
    Ok(())
}

/// DefineTSParser(), DefineTSTemplate(), DefineTSDictionary() and
/// DefineTSConfiguration()
pub fn create(storage: &Storage, txn: &Txn, cat: &Catalog, info: &SessionInfo, class: Class, name: &str, defs: &[DefElem]) -> PgResult<ExecResult> {
    if !class.owned() && !cat.sec.is_superuser(info.me.role) {
        return pg_err!(code::INSUFFICIENT_PRIVILEGE, "must be superuser to create {}s", class.word());
    }
    let key = names::to_create(cat, &names::path(), name)?;
    if class.owned() {
        acl::check_create(cat, info, &key)?;
    }
    let unknown = |d: &DefElem| PgError::new(code::SYNTAX_ERROR, format!("{} parameter \"{}\" not recognized", class.word(), d.name));
    let required = |what: &str| invalid(format!("{} {what} is required", class.word()));
    let internal = [INTERNALOID; 4];
    let body = match class {
        Class::Parser => {
            let mut f = [0; 5];
            for d in defs {
                match d.name.as_str() {
                    "start" => f[0] = method(d, &[INTERNALOID, INT4OID], INTERNALOID)?,
                    "gettoken" => f[1] = method(d, &internal[..3], INTERNALOID)?,
                    "end" => f[2] = method(d, &internal[..1], VOIDOID)?,
                    "headline" => f[3] = method(d, &[INTERNALOID, INTERNALOID, TSQUERYOID], INTERNALOID)?,
                    "lextypes" => f[4] = method(d, &internal[..1], INTERNALOID)?,
                    _ => return Err(unknown(d)),
                }
            }
            for (i, what) in [(0, "start method"), (1, "gettoken method"), (2, "end method"), (4, "lextypes method")] {
                if f[i] == 0 {
                    return Err(required(what));
                }
            }
            Body::Parser(f)
        }
        Class::Template => {
            let (mut init, mut lexize) = (0, 0);
            for d in defs {
                match d.name.as_str() {
                    "init" => init = method(d, &internal[..1], INTERNALOID)?,
                    "lexize" => lexize = method(d, &internal, INTERNALOID)?,
                    _ => return Err(unknown(d)),
                }
            }
            if lexize == 0 {
                return Err(required("lexize method"));
            }
            Body::Template { init, lexize }
        }
        Class::Dictionary => {
            let mut template = 0;
            let mut options = vec![];
            for d in defs {
                if d.name == "template" {
                    template = existing(cat, Class::Template, &def_name(d)?)?.oid;
                } else {
                    options.push(d.clone());
                }
            }
            if template == 0 {
                return Err(invalid("text search template is required"));
            }
            verify(cat, template, &options)?;
            Body::Dictionary { template, options: if options.is_empty() { None } else { Some(objects::write_options(&options)?) } }
        }
        Class::Collation => Body::Collation(crate::collationcmds::define(cat, defs, &[])?),
        Class::Conversion => return pg_err!(code::INTERNAL_ERROR, "a conversion has no definition"),
        Class::Config => {
            let (mut parser, mut source) = (0, None);
            for d in defs {
                match d.name.as_str() {
                    "parser" => parser = existing(cat, Class::Parser, &def_name(d)?)?.oid,
                    "copy" => source = Some(existing(cat, Class::Config, &def_name(d)?)?),
                    _ => return Err(unknown(d)),
                }
            }
            match source {
                Some(_) if parser != 0 => return pg_err!(code::SYNTAX_ERROR, "cannot specify both PARSER and COPY options"),
                Some(o) => o.body.clone(),
                None if parser == 0 => return Err(invalid("text search parser is required")),
                None => Body::Config { parser, map: vec![] },
            }
        }
    };
    taken(cat, class, &key)?;
    let oid = storage.alloc_oid();
    objects::store(storage, txn, &Object { oid, key, comment: None, body })?;
    if class.owned() && info.me.role != acl::BOOTSTRAP {
        crate::roles::own(storage, txn, cat, class.oid(), oid, info.me.role)?;
    }
    Ok(ExecResult::command(format!("CREATE {}", class.word().to_uppercase())))
}

/// CREATE COLLATION
#[allow(clippy::too_many_arguments)]
pub fn create_collation(storage: &Storage, txn: &Txn, cat: &Catalog, info: &SessionInfo, name: &str, defs: &[DefElem], locs: &[crate::ast::Loc], if_not_exists: bool) -> PgResult<ExecResult> {
    let key = names::to_create(cat, &names::path(), name)?;
    acl::check_create(cat, info, &key)?;
    let new = crate::collationcmds::define(cat, defs, locs).map_err(|e| PgError { message: e.message.replacen("collation has no", &format!("collation \"{}\" has no", names::bare(&key)), 1), ..e })?;
    // CollationCreate()
    if let Some(Body::Collation(old)) = cat.ts_objects().find(|o| o.class() == Class::Collation && o.key == key).map(|o| &o.body) {
        let encoding = if new.encoding == -1 || old.encoding != new.encoding { "" } else { " for encoding \"UTF8\"" };
        let what = format!("collation \"{}\"{encoding} already exists", names::bare(&key));
        if if_not_exists {
            return Ok(ExecResult::command("CREATE COLLATION").with_notice(format!("{what}, skipping")));
        }
        return Err(PgError::new(code::DUPLICATE_OBJECT, what));
    }
    let oid = storage.alloc_oid();
    objects::store(storage, txn, &Object { oid, key, comment: None, body: Body::Collation(new) })?;
    if info.me.role != acl::BOOTSTRAP {
        crate::roles::own(storage, txn, cat, Class::Collation.oid(), oid, info.me.role)?;
    }
    Ok(ExecResult::command("CREATE COLLATION"))
}

/// What the conversion functions say that are to convert an empty string:
/// check_encoding_conversion_args(). Each is for the pairs of the built-in
/// conversions
fn converts(func: u32, from: i32, to: i32) -> PgResult<()> {
    let pairs: Vec<(i32, i32)> = objects::user_and_builtin(&[]).filter_map(|o| match o.body {
        Body::Conversion { from, to, func: f, .. } if f == func => Some((from, to)),
        _ => None,
    }).collect();
    if pairs.contains(&(from, to)) {
        return Ok(());
    }
    let name = crate::encoding::name;
    let Some(first) = pairs.first() else { return Err(invalid(format!("encoding conversion function {} returned incorrect result for empty input", pgcat::proc_row(func).map_or("", |p| p.name)))) };
    let only = |v: i32, f: fn(&(i32, i32)) -> i32| pairs.iter().all(|p| f(p) == v);
    if only(first.0, |p| p.0) && from != first.0 {
        return pg_err!(code::INTERNAL_ERROR, "expected source encoding \"{}\", but got \"{}\"", name(first.0), name(from));
    }
    if only(first.1, |p| p.1) && to != first.1 {
        return pg_err!(code::INTERNAL_ERROR, "expected destination encoding \"{}\", but got \"{}\"", name(first.1), name(to));
    }
    let what = if pairs.iter().any(|p| [p.0, p.1].contains(&crate::encoding::number("latin2"))) { "ISO 8859" } else { "WIN" };
    pg_err!(code::INTERNAL_ERROR, "unexpected encoding ID {} for {what} character sets", if from == crate::encoding::UTF8 { to } else { from })
}

/// CreateConversionCommand()
#[allow(clippy::too_many_arguments)]
pub fn create_conversion(storage: &Storage, txn: &Txn, cat: &Catalog, info: &SessionInfo, name: &str, default: bool, from: &str, to: &str, func: &str) -> PgResult<ExecResult> {
    const ARGS: [u32; 6] = [INT4OID, INT4OID, 2275, INTERNALOID, INT4OID, 16];
    let key = names::to_create(cat, &names::path(), name)?;
    acl::check_create(cat, info, &key)?;
    let encoding = |n: &str, what: &str| match crate::encoding::number(n) {
        -1 => pg_err!(code::UNDEFINED_OBJECT, "{what} encoding \"{n}\" does not exist"),
        e => Ok(e),
    };
    let (from, to) = (encoding(from, "source")?, encoding(to, "destination")?);
    if [from, to].contains(&crate::encoding::SQL_ASCII) {
        return Err(invalid("encoding conversion to or from \"SQL_ASCII\" is not supported"));
    }
    let oid = lookup_function(func, &ARGS)?.ok_or_else(|| no_function(func, &ARGS))?;
    if pgcat::proc_row(oid).is_none_or(|p| p.ret != INT4OID) {
        return Err(invalid(format!("encoding conversion function {} must return type integer", names::dotted(func))));
    }
    crate::operatorcmds::check_execute(cat, info, oid, func)?;
    converts(oid, from, to)?;
    // ConversionCreate()
    let others = || cat.ts_objects().filter(|o| o.class() == Class::Conversion);
    if others().any(|o| o.key == key) {
        return pg_err!(code::DUPLICATE_OBJECT, "conversion \"{}\" already exists", names::bare(&key));
    }
    let same = |o: &Object| matches!(o.body, Body::Conversion { from: f, to: t, default: true, .. } if (f, t) == (from, to)) && names::schema_of(&o.key) == names::schema_of(&key);
    if default && others().any(same) {
        return pg_err!(code::DUPLICATE_OBJECT, "default conversion for {} to {} already exists", crate::encoding::name(from), crate::encoding::name(to));
    }
    let id = storage.alloc_oid();
    objects::store(storage, txn, &Object { oid: id, key, comment: None, body: Body::Conversion { from, to, func: oid, default } })?;
    if info.me.role != acl::BOOTSTRAP {
        crate::roles::own(storage, txn, cat, Class::Conversion.oid(), id, info.me.role)?;
    }
    Ok(ExecResult::command("CREATE CONVERSION"))
}

/// ALTER COLLATION ... REFRESH VERSION
pub fn refresh_collation(storage: &Storage, txn: &Txn, cat: &Catalog, info: &SessionInfo, name: &str) -> PgResult<ExecResult> {
    let o = existing(cat, Class::Collation, name)?;
    if o.oid == crate::collate::DEFAULT {
        return Err(PgError::new(code::INTERNAL_ERROR, "cannot refresh version of default collation").with_hint("Use ALTER DATABASE ... REFRESH COLLATION VERSION instead."));
    }
    let mut o = mine(cat, info, Class::Collation, name)?.clone();
    let Body::Collation(c) = &mut o.body else { unreachable!() };
    let new = c.actual_version();
    let note = match (&c.version, &new) {
        (None, Some(_)) | (Some(_), None) => return pg_err!(code::INTERNAL_ERROR, "invalid collation version change"),
        (Some(a), Some(b)) if a != b => format!("changing version from {a} to {b}"),
        _ => "version has not changed".to_string(),
    };
    if c.version != new {
        c.version = new;
        objects::replace(storage, txn, cat, &o)?;
    }
    Ok(ExecResult::command("ALTER COLLATION").with_notice(note))
}

/// The object, if the user may change it: check_object_ownership()
fn mine<'c>(cat: &'c Catalog, info: &SessionInfo, class: Class, name: &str) -> PgResult<&'c Object> {
    crate::resolve::usage(cat, info, name)?;
    let o = existing(cat, class, name)?;
    if class.owned() {
        if !cat.sec.owns(info.me.role, class.oid(), o.oid) {
            return Err(not_owner(class.kind(), &names::dotted(name)));
        }
    } else if !cat.sec.is_superuser(info.me.role) {
        return pg_err!(code::INSUFFICIENT_PRIVILEGE, "must be superuser");
    }
    Ok(o)
}

/// AlterTSDictionary()
pub fn alter_dictionary(storage: &Storage, txn: &Txn, cat: &Catalog, info: &SessionInfo, name: &str, defs: &[DefElem]) -> PgResult<ExecResult> {
    let mut o = mine(cat, info, Class::Dictionary, name)?.clone();
    if let Body::Dictionary { template, options } = &mut o.body {
        let mut list = options.as_deref().map_or_else(|| Ok(vec![]), objects::read_options)?;
        for d in defs {
            list.retain(|x| x.name != d.name);
            if d.arg.is_some() {
                list.push(d.clone());
            }
        }
        verify(cat, *template, &list)?;
        *options = if list.is_empty() { None } else { Some(objects::write_options(&list)?) };
        if let Some(Body::Template { lexize, .. }) = cat.ts_object(Class::Template, *template).map(|t| &t.body) {
            objects::forget(objects::template_of(*lexize), options.as_deref());
        }
    }
    objects::replace(storage, txn, cat, &o)?;
    Ok(ExecResult::command("ALTER TEXT SEARCH DICTIONARY"))
}

/// getTokenTypes()
fn token_types(names: &[String]) -> PgResult<Vec<(i32, &str)>> {
    let mut out: Vec<(i32, &str)> = vec![];
    for n in names {
        let Some(i) = TOKENS.iter().position(|t| t.0 == n) else { return pg_err!(code::INVALID_PARAMETER_VALUE, "token type \"{n}\" does not exist") };
        if !out.iter().any(|x| x.1 == n) {
            out.push((i as i32 + 1, n));
        }
    }
    Ok(out)
}

/// AlterTSConfiguration()
pub fn alter_config(storage: &Storage, txn: &Txn, cat: &Catalog, info: &SessionInfo, c: &AlterTsConfigStmt) -> PgResult<ExecResult> {
    let mut r = ExecResult::command("ALTER TEXT SEARCH CONFIGURATION");
    let mut o = mine(cat, info, Class::Config, &c.name)?.clone();
    let Body::Config { map, .. } = &mut o.body else { return Ok(r) };
    let tokens = token_types(&c.tokens)?;
    let dictionary = |n: &String| existing(cat, Class::Dictionary, n).map(|d| d.oid);
    match &c.action {
        // DropConfigurationMapping()
        TsMapping::Drop { if_exists } => {
            for (t, name) in tokens {
                let before = map.len();
                map.retain(|m| m.0 != t);
                if map.len() < before {
                    continue;
                }
                let m = format!("mapping for token type \"{name}\" does not exist");
                if !if_exists {
                    return Err(PgError::new(code::UNDEFINED_OBJECT, m));
                }
                r.notices.push(("NOTICE", format!("{m}, skipping")));
            }
        }
        // MakeConfigurationMapping()
        TsMapping::Replace { old, new } => {
            let (old, new) = (dictionary(old)?, dictionary(new)?);
            for m in map.iter_mut().filter(|m| m.2 == old && (c.tokens.is_empty() || tokens.iter().any(|t| t.0 == m.0))) {
                m.2 = new;
            }
        }
        TsMapping::With { dictionaries, over } => {
            if *over {
                map.retain(|m| !tokens.iter().any(|t| t.0 == m.0));
            }
            let dicts = dictionaries.iter().map(dictionary).collect::<PgResult<Vec<_>>>()?;
            for (t, _) in tokens {
                if !dicts.is_empty() && map.iter().any(|m| m.0 == t) {
                    return Err(PgError::new(code::UNIQUE_VIOLATION, "duplicate key value violates unique constraint \"pg_ts_config_map_index\"")
                        .with_detail(format!("Key (mapcfg, maptokentype, mapseqno)=({}, {t}, 1) already exists.", o.oid)));
                }
                map.extend(dicts.iter().enumerate().map(|(i, d)| (t, i as i32 + 1, *d)));
            }
            map.sort();
        }
    }
    objects::replace(storage, txn, cat, &o)?;
    Ok(r)
}

/// ALTER ... RENAME, OWNER and SCHEMA
pub fn alter(storage: &Storage, txn: &Txn, cat: &Catalog, info: &SessionInfo, class: Class, name: &str, action: &AlterOpObject) -> PgResult<ExecResult> {
    crate::resolve::usage(cat, info, name)?;
    let mut o = existing(cat, class, name)?.clone();
    let me = info.me.role;
    if !class.owned() && !cat.sec.is_superuser(me) {
        let what = objects::describe(cat, class, o.oid).unwrap_or_default();
        return match action {
            AlterOpObject::Schema(_) => pg_err!(code::INSUFFICIENT_PRIVILEGE, "must be superuser to set schema of {what}"),
            _ => pg_err!(code::INSUFFICIENT_PRIVILEGE, "must be superuser to rename {what}"),
        };
    }
    if class.owned() && !cat.sec.owns(me, class.oid(), o.oid) {
        return Err(not_owner(class.kind(), names::bare(&o.key)));
    }
    let key = o.key.clone();
    let new = match action {
        AlterOpObject::Owner(to) => {
            let to = crate::roles::role_oid(cat, info, to)?;
            if to != cat.sec.owner(class.oid(), o.oid) && !cat.sec.is_superuser(me) {
                cat.sec.check_can_set_role(me, to)?;
                acl::check_create(cat, &SessionInfo { me: acl::Me { role: to, ..info.me }, ..info.clone() }, &key)?;
            }
            crate::roles::own(storage, txn, cat, class.oid(), o.oid, to)?;
            None
        }
        AlterOpObject::Rename(n) => {
            acl::check_create(cat, info, &key)?;
            Some(names::beside(&key, n))
        }
        AlterOpObject::Schema(s) => {
            if !cat.schemas.contains_key(s) {
                return Err(names::no_schema(s));
            }
            crate::schema::check_move(names::schema_of(&key), s)?;
            let new = names::key(s, names::bare(&key));
            acl::check_create(cat, info, &new)?;
            Some(new).filter(|n| *n != key)
        }
    };
    if let Some(new) = new {
        // report_namespace_conflict()
        if cat.ts_objects().any(|x| x.class() == class && x.key == new) {
            if let Body::Collation(c) = &o.body {
                let encoding = if c.encoding == -1 { "" } else { " for encoding \"UTF8\"" };
                return pg_err!(code::DUPLICATE_OBJECT, "collation \"{}\"{encoding} already exists in schema \"{}\"", names::bare(&new), names::schema_of(&new));
            }
            return pg_err!(code::DUPLICATE_OBJECT, "{} \"{}\" already exists in schema \"{}\"", class.word(), names::bare(&new), names::schema_of(&new));
        }
        o.key = new;
        objects::replace(storage, txn, cat, &o)?;
    }
    Ok(ExecResult::command(format!("ALTER {}", class.word().to_uppercase())))
}

pub fn comment(storage: &Storage, txn: &Txn, cat: &Catalog, info: &SessionInfo, class: Class, name: &str, text: Option<String>) -> PgResult<ExecResult> {
    let o = Object { comment: text, ..mine(cat, info, class, name)?.clone() };
    objects::replace(storage, txn, cat, &o)?;
    Ok(ExecResult::command("COMMENT"))
}

/// RemoveObjects()
#[allow(clippy::too_many_arguments)]
pub fn drop(db: &Database, txn: &Txn, cat: &Catalog, info: &SessionInfo, class: Class, list: &[String], if_exists: bool, cascade: bool, ri: &mut crate::ri::RiState) -> PgResult<ExecResult> {
    let mut r = ExecResult::command(format!("DROP {}", class.word().to_uppercase()));
    let mut roots = vec![];
    for name in list {
        let missing_schema = names::explicit(name).filter(|s| !names::schema_exists(s));
        if if_exists && (missing_schema.is_some() || named(cat, class, name)?.is_none()) {
            r.notices.push(("NOTICE", match missing_schema {
                Some(s) => format!("schema \"{s}\" does not exist, skipping"),
                None => format!("{} \"{}\" does not exist, skipping", class.word(), names::dotted(name)),
            }));
            continue;
        }
        let o = existing(cat, class, name)?;
        // (the owner of the schema may as well)
        let of_schema = cat.schemas.get(names::schema_of(&o.key)).is_some_and(|s| cat.sec.owns(info.me.role, acl::CLASS_SCHEMA, s.oid));
        if !of_schema {
            mine(cat, info, class, name)?;
        }
        if o.oid < FIRST_NORMAL_OID {
            return pg_err!(code::DEPENDENT_OBJECTS_STILL_EXIST, "cannot drop {} because it is required by the database system", objects::describe(cat, class, o.oid).unwrap_or_default());
        }
        let root = crate::schema::Object::TextSearch(class, o.oid);
        if !roots.contains(&root) {
            roots.push(root);
        }
    }
    if !roots.is_empty() {
        crate::schema::drop_objects(db, txn, cat, info, &roots, cascade, ri, &mut r.notices)?;
    }
    Ok(r)
}

/// ALTER SCHEMA ... RENAME
pub fn schema_renamed(storage: &Storage, txn: &Txn, cat: &Catalog, from: &str, to: &str) -> PgResult<()> {
    for o in cat.tsearch.iter().filter(|o| names::schema_of(&o.key) == from) {
        objects::replace(storage, txn, cat, &Object { key: names::key(to, names::bare(&o.key)), ..o.clone() })?;
    }
    Ok(())
}
