//! Port of src/backend/commands/opclasscmds.c (PostgreSQL 19.0), and of the
//! amadjustmembers() functions of the access methods: CREATE, ALTER and
//! DROP OPERATOR CLASS and OPERATOR FAMILY.
//!
//! Portions Copyright (c) 1996-2026, PostgreSQL Global Development Group
//! Portions Copyright (c) 1994, Regents of the University of California

use crate::acl::{self, CLASS_OPCLASS, CLASS_OPFAMILY, Kind, not_owner};
use crate::analyze::SessionInfo;
use crate::ast::{AlterOpObject, FunctionRef, OpItem, RoleSpec, TypeName};
use crate::catalog::Catalog;
use crate::engine::{Database, ExecResult};
use crate::error::{PgError, PgResult, code};
use crate::names;
use crate::operatorcmds::{lookup, lookup_function, no_function, type_id};
use crate::pg_err;
use crate::pgcat::{self, FIRST_NORMAL_OID};
use crate::pgtype::{pack, unpack};
use crate::storage::{CATALOG_TREE, Storage, Txn, WriteMode};
use crate::types::Datum;
use std::sync::OnceLock;

const BOOLOID: u32 = 16;
const INT8OID: u32 = 20;
const INT4OID: u32 = 23;
const INTERNALOID: u32 = 2281;
const VOIDOID: u32 = 2278;

pub const BTREE: u32 = 403;
pub const HASH: u32 = 405;
pub const GIST: u32 = 783;
pub const GIN: u32 = 2742;
pub const SPGIST: u32 = 4000;

/// What an index access method says of itself (IndexAmRoutine)
struct Method {
    oid: u32,
    name: &'static str,
    strategies: i32,
    support: i32,
    options: i32,
    storage: bool,
    order_by: bool,
}

const METHODS: [Method; 6] = [
    Method { oid: BTREE, name: "btree", strategies: 5, support: 6, options: 5, storage: false, order_by: false },
    Method { oid: HASH, name: "hash", strategies: 1, support: 3, options: 3, storage: false, order_by: false },
    Method { oid: GIST, name: "gist", strategies: 0, support: 12, options: 10, storage: true, order_by: true },
    Method { oid: GIN, name: "gin", strategies: 0, support: 7, options: 7, storage: true, order_by: false },
    Method { oid: SPGIST, name: "spgist", strategies: 0, support: 7, options: 7, storage: true, order_by: true },
    Method { oid: 3580, name: "brin", strategies: 0, support: 15, options: 5, storage: true, order_by: false },
];

/// get_index_am_oid() and GetIndexAmRoutineByAmId()
fn method(name: &str) -> PgResult<&'static Method> {
    // (the name that rtree indexes had)
    let name = if name == "rtree" { "gist" } else { name };
    match METHODS.iter().find(|m| m.name == name) {
        Some(m) => Ok(m),
        None if name == "heap" => pg_err!(code::OBJECT_NOT_IN_PREREQUISITE_STATE, "access method \"{name}\" is not of type INDEX"),
        None => pg_err!(code::UNDEFINED_OBJECT, "access method \"{name}\" does not exist"),
    }
}

/// The access method of CREATE INDEX
pub fn index_method(name: &str) -> PgResult<u32> {
    if name == "heap" {
        return pg_err!(code::INTERNAL_ERROR, "index access method handler function 3 did not return an IndexAmRoutine struct");
    }
    method(if name.is_empty() { "btree" } else { name }).map(|m| m.oid)
}

pub fn method_name(oid: u32) -> &'static str {
    METHODS.iter().find(|m| m.oid == oid).map_or("???", |m| m.name)
}

/// A pg_opclass row
#[derive(Debug, Clone, PartialEq)]
pub struct Class {
    pub oid: u32,
    pub method: u32,
    pub key: String,
    pub family: u32,
    pub input: u32,
    pub default: bool,
    pub stored: u32,
    pub comment: Option<String>,
}

/// A pg_opfamily row
#[derive(Debug, Clone, PartialEq)]
pub struct Family {
    pub oid: u32,
    pub method: u32,
    pub key: String,
    pub comment: Option<String>,
}

/// A pg_amop or pg_amproc row
#[derive(Debug, Clone, PartialEq)]
pub struct Member {
    pub oid: u32,
    pub func: bool,
    pub method: u32,
    pub family: u32,
    pub left: u32,
    pub right: u32,
    pub number: i32,
    pub object: u32,
    pub sort: u32,
    /// what it belongs to: a class (an internal dependency), or its family
    /// (0; an automatic one)
    pub class: u32,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Classes {
    pub classes: Vec<Class>,
    pub families: Vec<Family>,
    pub members: Vec<Member>,
}

/// Those that PostgreSQL has built in
pub fn builtin() -> &'static Classes {
    static ALL: OnceLock<Classes> = OnceLock::new();
    ALL.get_or_init(|| {
        let rows = |s: &'static str| s.lines().map(|l| l.split('\t').collect::<Vec<_>>());
        let n = |s: &str| s.parse::<u32>().unwrap_or(0);
        let key = |s: &str| names::key("pg_catalog", s);
        Classes {
            classes: rows(include_str!("pgcat/rows/pg_opclass.tsv")).map(|r| Class { oid: n(r[0]), method: n(r[1]), key: key(r[2]), family: n(r[5]), input: n(r[6]), default: r[7] == "t", stored: n(r[8]), comment: None }).collect(),
            families: rows(include_str!("pgcat/rows/pg_opfamily.tsv")).map(|r| Family { oid: n(r[0]), method: n(r[1]), key: key(r[2]), comment: None }).collect(),
            members: rows(include_str!("pgcat/rows/pg_amop.tsv"))
                .map(|r| Member { oid: n(r[0]), func: false, family: n(r[1]), left: n(r[2]), right: n(r[3]), number: n(r[4]) as i32, object: n(r[6]), method: n(r[7]), sort: n(r[8]), class: 0 })
                .chain(rows(include_str!("pgcat/rows/pg_amproc.tsv")).map(|r| Member { oid: n(r[0]), func: true, family: n(r[1]), left: n(r[2]), right: n(r[3]), number: n(r[4]) as i32, object: n(r[5]), method: 0, sort: 0, class: 0 }))
                .collect(),
        }
    })
}

impl Catalog {
    pub fn all_classes(&self) -> impl Iterator<Item = &Class> {
        self.opclasses.classes.iter().chain(&builtin().classes)
    }
    pub fn all_families(&self) -> impl Iterator<Item = &Family> {
        self.opclasses.families.iter().chain(&builtin().families)
    }
    pub fn all_members(&self) -> impl Iterator<Item = &Member> {
        self.opclasses.members.iter().chain(&builtin().members)
    }
}

// ----------------------------------------------------------------------
// How they are stored
// ----------------------------------------------------------------------

fn catalog_key(oid: u32) -> String {
    format!("\u{5}{oid}")
}

fn write(storage: &Storage, txn: &Txn, oid: u32, kind: &str, v: Vec<String>) -> PgResult<()> {
    crate::engine::catalog_insert(storage, txn, &catalog_key(oid), oid, &pack(&v), kind)
}

pub fn delete(storage: &Storage, txn: &Txn, oid: u32) -> PgResult<()> {
    storage.write(txn, CATALOG_TREE, vec![Datum::Text(catalog_key(oid))], WriteMode::Delete, None)?;
    Ok(())
}

fn flag(b: bool) -> String {
    if b { "t" } else { "f" }.into()
}

fn store_class(storage: &Storage, txn: &Txn, c: &Class) -> PgResult<()> {
    let mut v = vec![c.key.clone(), flag(c.default)];
    v.extend([c.method, c.family, c.input, c.stored].map(|n| n.to_string()));
    v.extend(c.comment.clone());
    write(storage, txn, c.oid, "opclass", v)
}

fn store_family(storage: &Storage, txn: &Txn, f: &Family) -> PgResult<()> {
    let mut v = vec![f.key.clone(), f.method.to_string()];
    v.extend(f.comment.clone());
    write(storage, txn, f.oid, "opfamily", v)
}

fn store_member(storage: &Storage, txn: &Txn, m: &Member) -> PgResult<()> {
    let mut v = vec![flag(m.func), m.number.to_string()];
    v.extend([m.method, m.family, m.left, m.right, m.object, m.sort, m.class].map(|n| n.to_string()));
    write(storage, txn, m.oid, "opmember", v)
}

/// One row of the catalog tree. False: it cannot be read
pub fn load(all: &mut Classes, oid: u32, kind: &str, text: &str) -> bool {
    let Some(v) = unpack(text) else { return false };
    let n = |i: usize| v.get(i).and_then(|s| s.parse::<u32>().ok());
    let mut read = || {
        Some(match kind {
            "opclass" => all.classes.push(Class { oid, key: v.first()?.clone(), default: v.get(1)? == "t", method: n(2)?, family: n(3)?, input: n(4)?, stored: n(5)?, comment: v.get(6).cloned() }),
            "opfamily" => all.families.push(Family { oid, key: v.first()?.clone(), method: n(1)?, comment: v.get(2).cloned() }),
            _ => all.members.push(Member { oid, func: v.first()? == "t", number: v.get(1)?.parse().ok()?, method: n(2)?, family: n(3)?, left: n(4)?, right: n(5)?, object: n(6)?, sort: n(7)?, class: n(8)? }),
        })
    };
    read().is_some()
}

// ----------------------------------------------------------------------
// Finding them
// ----------------------------------------------------------------------

/// OpclassnameGetOpcid(), OpfamilynameGetOpfid() and LookupExplicitNamespace()
pub fn find<'a, T>(list: impl Iterator<Item = &'a T>, key: impl Fn(&'a T) -> &'a str, name: &str) -> PgResult<Option<&'a T>> {
    let path = names::path();
    let all: Vec<(&'a T, &'a str)> = list.map(|x| (x, key(x))).filter(|x| names::bare(x.1) == names::bare(name)).collect();
    let within = |s: &str| all.iter().find(|x| names::schema_of(x.1) == s).map(|x| x.0);
    match names::explicit(name) {
        Some(names::TEMP) => Ok(within(&path.temp)),
        Some(s) if !names::schema_exists(s) => Err(names::no_schema(s)),
        Some(s) => Ok(within(s)),
        None => {
            let mut places: Vec<&str> = path.schemas.iter().map(String::as_str).collect();
            places.insert(path.system.min(places.len()), "pg_catalog");
            Ok(places.into_iter().filter(|s| path.temp.is_empty() || *s != path.temp).find_map(within))
        }
    }
}

pub fn class_named<'c>(cat: &'c Catalog, method: u32, name: &str) -> PgResult<Option<&'c Class>> {
    find(cat.all_classes().filter(move |c| c.method == method), |c| &c.key, name)
}

fn family_named<'c>(cat: &'c Catalog, method: u32, name: &str) -> PgResult<Option<&'c Family>> {
    find(cat.all_families().filter(move |c| c.method == method), |c| &c.key, name)
}

fn missing(what: &str, name: &str, method: &str) -> PgError {
    PgError::new(code::UNDEFINED_OBJECT, format!("{what} \"{}\" does not exist for access method \"{method}\"", names::dotted(name)))
}

/// get_opfamily_oid()
fn family_of<'c>(cat: &'c Catalog, m: &Method, name: &str) -> PgResult<&'c Family> {
    family_named(cat, m.oid, name)?.ok_or_else(|| missing("operator family", name, m.name))
}

/// The description, with its schema where the path does not find it
pub fn describe(cat: &Catalog, class: bool, oid: u32) -> Option<String> {
    let (what, key, method, same) = if class {
        let c = cat.all_classes().find(|c| c.oid == oid)?;
        ("class", &c.key, c.method, class_named(cat, c.method, names::bare(&c.key)).ok().flatten().is_some_and(|x| x.oid == oid))
    } else {
        let f = cat.all_families().find(|f| f.oid == oid)?;
        ("family", &f.key, f.method, family_named(cat, f.method, names::bare(&f.key)).ok().flatten().is_some_and(|x| x.oid == oid))
    };
    let name = if same { pgcat::quote_identifier(names::bare(key)) } else { names::full(key) };
    Some(format!("operator {what} {name} for access method {}", method_name(method)))
}

/// OpclassIsVisible() and OpfamilyIsVisible()
pub fn visible(cat: &Catalog, class: bool, oid: u32) -> Option<bool> {
    let found = if class {
        let c = cat.all_classes().find(|c| c.oid == oid)?;
        class_named(cat, c.method, names::bare(&c.key)).ok().flatten().map(|c| c.oid)
    } else {
        let f = cat.all_families().find(|f| f.oid == oid)?;
        family_named(cat, f.method, names::bare(&f.key)).ok().flatten().map(|f| f.oid)
    };
    Some(found == Some(oid))
}

// ----------------------------------------------------------------------
// CREATE OPERATOR CLASS and FAMILY, ALTER OPERATOR FAMILY
// ----------------------------------------------------------------------

fn invalid(m: impl Into<String>) -> PgError {
    PgError::new("42P17", m)
}

fn superuser(cat: &Catalog, info: &SessionInfo, what: &str) -> PgResult<()> {
    if cat.sec.is_superuser(info.me.role) { Ok(()) } else { pg_err!(code::INSUFFICIENT_PRIVILEGE, "must be superuser to {what}") }
}

/// CreateOpFamily()
fn new_family(storage: &Storage, txn: &Txn, cat: &Catalog, info: &SessionInfo, key: String, m: &Method) -> PgResult<u32> {
    if cat.all_families().any(|f| f.method == m.oid && f.key == key) {
        return pg_err!(code::DUPLICATE_OBJECT, "operator family \"{}\" for access method \"{}\" already exists", names::bare(&key), m.name);
    }
    let oid = storage.alloc_oid();
    store_family(storage, txn, &Family { oid, method: m.oid, key, comment: None })?;
    if info.me.role != acl::BOOTSTRAP {
        crate::roles::own(storage, txn, cat, CLASS_OPFAMILY, oid, info.me.role)?;
    }
    Ok(oid)
}

/// DefineOpFamily()
pub fn create_family(storage: &Storage, txn: &Txn, cat: &Catalog, info: &SessionInfo, name: &str, am: &str) -> PgResult<ExecResult> {
    let key = names::to_create(cat, &names::path(), name)?;
    acl::check_create(cat, info, &key)?;
    let m = method(am)?;
    superuser(cat, info, "create an operator family")?;
    new_family(storage, txn, cat, info, key, m)?;
    Ok(ExecResult::command("CREATE OPERATOR FAMILY"))
}

/// processTypesSpec()
fn types_spec(cat: &Catalog, types: &[TypeName]) -> PgResult<(u32, u32)> {
    let left = type_id(cat, &types[0])?;
    let right = types.get(1).map_or(Ok(left), |t| type_id(cat, t))?;
    if types.len() > 2 {
        return pg_err!(code::SYNTAX_ERROR, "one or two argument types must be specified");
    }
    Ok((left, right))
}

fn check_number(n: i32, most: i32, what: &str) -> PgResult<()> {
    let most = if most <= 0 { i16::MAX as i32 } else { most };
    if n <= 0 || n > most { Err(invalid(format!("invalid {what} number {n}, must be between 1 and {most}"))) } else { Ok(()) }
}

/// LookupFuncWithArgs(OBJECT_FUNCTION), of built-in functions too
pub fn function(cat: &Catalog, f: &FunctionRef) -> PgResult<u32> {
    let name = if names::explicit(&f.name).is_some() { f.name.clone() } else { names::qualified(names::NOWHERE, &f.name) };
    match &f.args {
        Some(a) => {
            let types = a.iter().filter(|x| x.0 != 'o').map(|x| type_id(cat, &x.1)).collect::<PgResult<Vec<_>>>()?;
            lookup_function(&name, &types)?.ok_or_else(|| no_function(&name, &types))
        }
        None => match pgcat::procs_called(&name).as_slice() {
            [] => pg_err!(code::UNDEFINED_FUNCTION, "could not find a function named \"{}\"", names::dotted(&name)),
            [p] => Ok(p.oid),
            _ => Err(PgError::new(code::AMBIGUOUS_FUNCTION, format!("function name \"{}\" is not unique", names::dotted(&name))).with_hint("Specify the argument list to select the function unambiguously.")),
        },
    }
}

/// assignOperTypes()
fn operator_types(m: &Method, x: &mut Member) -> PgResult<()> {
    let Some(o) = pgcat::oper_row(x.object) else { return pg_err!(code::INTERNAL_ERROR, "cache lookup failed for operator {}", x.object) };
    if o.kind != 'b' {
        return Err(invalid("index operators must be binary"));
    }
    if x.sort != 0 {
        if !m.order_by {
            return Err(invalid(format!("access method \"{}\" does not support ordering operators", m.name)));
        }
    } else if o.result != BOOLOID {
        return Err(invalid("index search operators must return boolean"));
    }
    (x.left, x.right) = (o.left, o.right);
    Ok(())
}

/// assignProcTypes()
fn function_types(m: &Method, x: &mut Member, input: u32) -> PgResult<()> {
    let Some(p) = pgcat::proc_row(x.object) else { return pg_err!(code::INTERNAL_ERROR, "cache lookup failed for function {}", x.object) };
    let fill = |x: &mut Member, l: usize, r: usize| {
        if x.left == 0 {
            x.left = p.args[l];
        }
        if x.right == 0 {
            x.right = p.args[r];
        }
    };
    let internal = p.args == [INTERNALOID];
    let test = |ok: bool, m: &str| if ok { Ok(()) } else { Err(invalid(m)) };
    if x.number == m.options {
        if input != 0 {
            test((x.left == 0 || x.left == input) && (x.right == 0 || x.right == input), "associated data types for operator class options parsing functions must match opclass input type")?;
        } else {
            test(x.left == x.right, "left and right associated data types for operator class options parsing functions must match")?;
        }
        if p.ret != VOIDOID || !internal {
            return Err(invalid("invalid operator class options parsing function").with_hint("Valid signature of operator class options parsing function is (internal) RETURNS void."));
        }
    } else if m.oid == BTREE {
        match x.number {
            1 => {
                test(p.args.len() == 2, "ordering comparison functions must have two arguments")?;
                test(p.ret == INT4OID, "ordering comparison functions must return integer")?;
                fill(x, 0, 1);
            }
            2 => {
                test(internal, "ordering sort support functions must accept type \"internal\"")?;
                test(p.ret == VOIDOID, "ordering sort support functions must return void")?;
            }
            3 => {
                test(p.args.len() == 5, "ordering in_range functions must have five arguments")?;
                test(p.ret == BOOLOID, "ordering in_range functions must return boolean")?;
                fill(x, 0, 2);
            }
            4 => {
                test(p.args.len() == 1, "ordering equal image functions must have one argument")?;
                test(p.ret == BOOLOID, "ordering equal image functions must return boolean")?;
                test(x.left == x.right, "ordering equal image functions must not be cross-type")?;
            }
            6 => {
                test(internal, "btree skip support functions must accept type \"internal\"")?;
                test(p.ret == VOIDOID, "btree skip support functions must return void")?;
                test(x.left == x.right, "btree skip support functions must not be cross-type")?;
            }
            _ => {}
        }
    } else if m.oid == HASH {
        match x.number {
            1 => {
                test(p.args.len() == 1, "hash function 1 must have one argument")?;
                test(p.ret == INT4OID, "hash function 1 must return integer")?;
            }
            2 => {
                test(p.args.len() == 2, "hash function 2 must have two arguments")?;
                test(p.ret == INT8OID, "hash function 2 must return bigint")?;
            }
            _ => {}
        }
        if !p.args.is_empty() {
            fill(x, 0, 0);
        }
    }
    // the default in CREATE OPERATOR CLASS is to use opcintype
    x.left = if x.left == 0 { input } else { x.left };
    x.right = if x.right == 0 { input } else { x.right };
    test(x.left != 0 && x.right != 0, "associated data types must be specified for index support function")
}

/// addFamilyMember()
fn add(list: &mut Vec<Member>, x: Member) -> PgResult<()> {
    if list.iter().any(|o| (o.func, o.number, o.left, o.right) == (x.func, x.number, x.left, x.right)) {
        return Err(invalid(format!(
            "{} number {} for ({},{}) appears more than once",
            if x.func { "function" } else { "operator" },
            x.number,
            pgcat::format_type_be(x.left),
            pgcat::format_type_be(x.right)
        )));
    }
    list.push(x);
    Ok(())
}

/// The members of a list of items; `input`: the type of the new class, or 0
/// for ALTER OPERATOR FAMILY
fn members(cat: &Catalog, m: &Method, family: u32, input: u32, items: &[OpItem]) -> PgResult<(Vec<Member>, u32)> {
    let mut out = Vec::new();
    let mut stored = 0;
    for item in items {
        let mut x = Member { oid: 0, func: false, method: m.oid, family, left: 0, right: 0, number: 0, object: 0, sort: 0, class: 0 };
        match item {
            OpItem::Operator { number, op, typed, sort } => {
                check_number(*number, m.strategies, "operator")?;
                x.number = *number;
                x.object = if *typed {
                    lookup(cat, op)?
                } else if input == 0 {
                    return pg_err!(code::SYNTAX_ERROR, "operator argument types must be specified in ALTER OPERATOR FAMILY");
                } else {
                    match pgcat::namespace::opername_get_oprid(&op.name, input, input) {
                        0 => return pg_err!(code::UNDEFINED_FUNCTION, "operator does not exist: {}", pgcat::parse_oper::op_signature_string(&names::dotted(&op.name), input, input)),
                        o => o,
                    }
                };
                if let Some(f) = sort {
                    x.sort = family_of(cat, &METHODS[0], f)?.oid;
                }
                operator_types(m, &mut x)?;
            }
            OpItem::Function { number, func, types } => {
                check_number(*number, m.support, "function")?;
                x.func = true;
                x.number = *number;
                let Some(f) = func else { return pg_err!(code::INTERNAL_ERROR, "a function without a name") };
                x.object = function(cat, f)?;
                if !types.is_empty() {
                    (x.left, x.right) = types_spec(cat, types)?;
                }
                function_types(m, &mut x, input)?;
            }
            OpItem::Storage(_) if input == 0 => return pg_err!(code::SYNTAX_ERROR, "STORAGE cannot be specified in ALTER OPERATOR FAMILY"),
            OpItem::Storage(t) => {
                if stored != 0 {
                    return Err(invalid("storage type specified more than once"));
                }
                stored = type_id(cat, t)?;
            }
        }
        if !matches!(item, OpItem::Storage(_)) {
            add(&mut out, x)?;
        }
    }
    Ok((out, stored))
}

/// amadjustmembers(): what each member belongs to. `class`: the new one and
/// its input type
fn adjust(cat: &Catalog, m: &Method, family: u32, class: (u32, u32), list: &mut [Member]) {
    for x in list {
        let own = |hard: bool| if hard { class.0 } else { 0 };
        x.class = match m.oid {
            BTREE | HASH if x.func && x.number != 1 || x.left != x.right => 0,
            BTREE | HASH if x.left == class.1 => class.0,
            // opclass_for_family_datatype()
            BTREE | HASH => cat.all_classes().find(|c| c.method == m.oid && c.family == family && c.input == x.left).map_or(0, |c| c.oid),
            GIST => own(x.func && matches!(x.number, 1 | 2 | 5 | 6 | 7)),
            GIN => own(x.func && matches!(x.number, 2 | 3)),
            SPGIST => own(x.func && x.number <= 5),
            _ => class.0,
        };
    }
}

/// storeOperators() and storeProcedures()
fn store(storage: &Storage, txn: &Txn, cat: &Catalog, name: &str, list: Vec<Member>, adding: bool) -> PgResult<()> {
    for mut x in list {
        if adding && cat.all_members().any(|o| (o.func, o.family, o.left, o.right, o.number) == (x.func, x.family, x.left, x.right, x.number)) {
            return pg_err!(
                code::DUPLICATE_OBJECT,
                "{} {}({},{}) already exists in operator family \"{}\"",
                if x.func { "function" } else { "operator" },
                x.number,
                pgcat::format_type_be(x.left),
                pgcat::format_type_be(x.right),
                names::dotted(name)
            );
        }
        x.oid = storage.alloc_oid();
        store_member(storage, txn, &x)?;
    }
    Ok(())
}

pub struct NewClass<'a> {
    pub name: &'a str,
    pub default: bool,
    pub ty: &'a TypeName,
    pub method: &'a str,
    pub family: Option<&'a str>,
    pub items: &'a [OpItem],
}

/// TypeNameToString(), of names that the grammar replaces
fn type_text(t: &TypeName) -> String {
    let n = match t.name.as_str() {
        "int" | "integer" => "int4",
        "smallint" => "int2",
        "bigint" => "int8",
        "real" => "float4",
        "float" | "double precision" => "float8",
        "boolean" => "bool",
        "decimal" => "numeric",
        "char" | "character" => "bpchar",
        n @ ("numeric" | "varchar" | "time" | "timetz" | "timestamp" | "timestamptz" | "interval" | "bit" | "varbit") => n,
        n => return names::dotted(n),
    };
    format!("pg_catalog.{n}")
}

/// DefineOpClass()
pub fn create_class(storage: &Storage, txn: &Txn, cat: &Catalog, info: &SessionInfo, c: &NewClass) -> PgResult<ExecResult> {
    let key = names::to_create(cat, &names::path(), c.name)?;
    acl::check_create(cat, info, &key)?;
    let m = method(c.method)?;
    superuser(cat, info, "create an operator class")?;
    let input = type_id(cat, c.ty)?;
    // a family of the class's name is taken, or made
    let family = match c.family {
        Some(f) => Some(family_of(cat, m, f)?.oid),
        None => cat.all_families().find(|f| f.method == m.oid && f.key == key).map(|f| f.oid),
    };
    let (mut list, mut stored) = members(cat, m, family.unwrap_or(0), input, c.items)?;
    if stored == input {
        stored = 0;
    } else if stored != 0 && !m.storage {
        return Err(invalid(format!("storage type cannot be different from data type for access method \"{}\"", m.name)));
    }
    let shown = names::bare(&key).to_string();
    if cat.all_classes().any(|x| x.method == m.oid && x.key == key) {
        return pg_err!(code::DUPLICATE_OBJECT, "operator class \"{shown}\" for access method \"{}\" already exists", m.name);
    }
    if c.default
        && let Some(o) = cat.all_classes().find(|x| x.method == m.oid && x.input == input && x.default)
    {
        return Err(PgError::new(code::DUPLICATE_OBJECT, format!("could not make operator class \"{shown}\" be default for type {}", type_text(c.ty)))
            .with_detail(format!("Operator class \"{}\" already is the default.", names::bare(&o.key))));
    }
    let family = match family {
        Some(f) => f,
        None => new_family(storage, txn, cat, info, key.clone(), m)?,
    };
    let oid = storage.alloc_oid();
    list.iter_mut().for_each(|x| x.family = family);
    adjust(cat, m, family, (oid, input), &mut list);
    store_class(storage, txn, &Class { oid, method: m.oid, key, family, input, default: c.default, stored, comment: None })?;
    if info.me.role != acl::BOOTSTRAP {
        crate::roles::own(storage, txn, cat, CLASS_OPCLASS, oid, info.me.role)?;
    }
    store(storage, txn, cat, c.family.unwrap_or(c.name), list, false)?;
    Ok(ExecResult::command("CREATE OPERATOR CLASS"))
}

/// AlterOpFamily()
pub fn alter_family(db: &Database, txn: &Txn, cat: &Catalog, info: &SessionInfo, name: &str, am: &str, dropping: bool, items: &[OpItem]) -> PgResult<ExecResult> {
    let storage = &db.storage;
    let m = method(am)?;
    crate::resolve::usage(cat, info, name)?;
    let family = family_of(cat, m, name)?.oid;
    superuser(cat, info, "alter an operator family")?;
    let done = ExecResult::command("ALTER OPERATOR FAMILY");
    if !dropping {
        let (mut list, _) = members(cat, m, family, 0, items)?;
        adjust(cat, m, family, (0, 0), &mut list);
        store(storage, txn, cat, name, list, true)?;
        return Ok(done);
    }
    // AlterOpFamilyDrop()
    let mut list = Vec::new();
    for item in items {
        let (func, number, types, most) = match item {
            OpItem::Operator { number, op, .. } => (false, *number, op.left.iter().chain(&op.right).cloned().collect(), m.strategies),
            OpItem::Function { number, types, .. } => (true, *number, types.clone(), m.support),
            OpItem::Storage(_) => continue,
        };
        check_number(number, most, if func { "function" } else { "operator" })?;
        let (left, right) = types_spec(cat, &types)?;
        add(&mut list, Member { oid: 0, func, method: m.oid, family, left, right, number, object: 0, sort: 0, class: 0 })?;
    }
    for x in list {
        let what = if x.func { "function" } else { "operator" };
        let shown = format!("{}({},{})", x.number, pgcat::format_type_be(x.left), pgcat::format_type_be(x.right));
        let Some(o) = cat.all_members().find(|o| (o.func, o.family, o.left, o.right, o.number) == (x.func, x.family, x.left, x.right, x.number)) else {
            return pg_err!(code::UNDEFINED_OBJECT, "{what} {shown} does not exist in operator family \"{}\"", names::dotted(name));
        };
        let described = crate::objectaddress::describe(cat, info, if o.func { 2603 } else { 2602 }, o.oid, 0).unwrap_or_default();
        if o.oid < FIRST_NORMAL_OID {
            return pg_err!(code::DEPENDENT_OBJECTS_STILL_EXIST, "cannot drop {described} because it is required by the database system");
        }
        // an internal dependency: only the class can be dropped
        if o.class != 0 {
            let class = describe(cat, true, o.class).unwrap_or_default();
            return Err(PgError::new(code::DEPENDENT_OBJECTS_STILL_EXIST, format!("cannot drop {described} because {class} requires it")).with_hint(format!("You can drop {class} instead.")));
        }
        delete(storage, txn, o.oid)?;
    }
    Ok(done)
}

// ----------------------------------------------------------------------
// ALTER ... RENAME, OWNER and SCHEMA, DROP and COMMENT
// ----------------------------------------------------------------------

/// A class or family: its oid, key, method and comment
fn object(cat: &Catalog, class: bool, name: &str, am: &str) -> PgResult<(u32, String)> {
    let m = method(am)?;
    if class {
        class_named(cat, m.oid, name)?.map(|c| (c.oid, c.key.clone())).ok_or_else(|| missing("operator class", name, am))
    } else {
        family_of(cat, m, name).map(|f| (f.oid, f.key.clone()))
    }
}

fn change(storage: &Storage, txn: &Txn, cat: &Catalog, class: bool, oid: u32, key: Option<String>, comment: Option<Option<String>>) -> PgResult<()> {
    let builtin = || PgError::new(code::FEATURE_NOT_SUPPORTED, format!("changing a built-in operator {} is not implemented yet", if class { "class" } else { "family" }));
    if class {
        let mut c = cat.opclasses.classes.iter().find(|c| c.oid == oid).ok_or_else(builtin)?.clone();
        c.key = key.unwrap_or(c.key);
        c.comment = comment.unwrap_or(c.comment);
        delete(storage, txn, oid)?;
        store_class(storage, txn, &c)
    } else {
        let mut f = cat.opclasses.families.iter().find(|c| c.oid == oid).ok_or_else(builtin)?.clone();
        f.key = key.unwrap_or(f.key);
        f.comment = comment.unwrap_or(f.comment);
        delete(storage, txn, oid)?;
        store_family(storage, txn, &f)
    }
}

pub fn alter(storage: &Storage, txn: &Txn, cat: &Catalog, info: &SessionInfo, class: bool, name: &str, am: &str, action: &AlterOpObject) -> PgResult<ExecResult> {
    crate::resolve::usage(cat, info, name)?;
    let (oid, key) = object(cat, class, name, am)?;
    let (what, id, kind) = if class { ("class", CLASS_OPCLASS, Kind::OpClass) } else { ("family", CLASS_OPFAMILY, Kind::OpFamily) };
    let me = info.me.role;
    if !cat.sec.owns(me, id, oid) {
        return Err(not_owner(kind, names::bare(&key)));
    }
    let taken = |new: &str| {
        let method = method(am).map_or(0, |m| m.oid);
        if class { cat.all_classes().any(|c| c.method == method && c.key == new) } else { cat.all_families().any(|c| c.method == method && c.key == new) }
    };
    let to = match action {
        AlterOpObject::Owner(to) => {
            let to: &RoleSpec = to;
            let to = crate::roles::role_oid(cat, info, to)?;
            if to != cat.sec.owner(id, oid) && !cat.sec.is_superuser(me) {
                cat.sec.check_can_set_role(me, to)?;
                acl::check_create(cat, &SessionInfo { me: acl::Me { role: to, ..info.me }, ..info.clone() }, &key)?;
            }
            crate::roles::own(storage, txn, cat, id, oid, to)?;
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
    if let Some(new) = to {
        // IsThereOpClassInNamespace() and IsThereOpFamilyInNamespace()
        if taken(&new) {
            return pg_err!(code::DUPLICATE_OBJECT, "operator {what} \"{}\" for access method \"{am}\" already exists in schema \"{}\"", names::bare(&new), names::schema_of(&new));
        }
        change(storage, txn, cat, class, oid, Some(new), None)?;
    }
    Ok(ExecResult::command(format!("ALTER OPERATOR {}", what.to_uppercase())))
}

pub fn comment(storage: &Storage, txn: &Txn, cat: &Catalog, info: &SessionInfo, class: bool, name: &str, am: &str, text: Option<String>) -> PgResult<ExecResult> {
    crate::resolve::usage(cat, info, name)?;
    let (oid, key) = object(cat, class, name, am)?;
    if !cat.sec.owns(info.me.role, if class { CLASS_OPCLASS } else { CLASS_OPFAMILY }, oid) {
        return Err(not_owner(if class { Kind::OpClass } else { Kind::OpFamily }, names::bare(&key)));
    }
    change(storage, txn, cat, class, oid, None, Some(text))?;
    Ok(ExecResult::command("COMMENT"))
}

/// RemoveObjects() for DROP OPERATOR CLASS and FAMILY
#[allow(clippy::too_many_arguments)]
pub fn drop(db: &Database, txn: &Txn, cat: &Catalog, info: &SessionInfo, class: bool, name: &str, am: &str, if_exists: bool, cascade: bool, ri: &mut crate::ri::RiState) -> PgResult<ExecResult> {
    let what = if class { "class" } else { "family" };
    let mut r = ExecResult::command(format!("DROP OPERATOR {}", what.to_uppercase()));
    let (oid, key) = match object(cat, class, name, am) {
        Ok(x) => x,
        Err(_) if if_exists && METHODS.iter().any(|m| m.name == am) => {
            r.notices.push(("NOTICE", match names::explicit(name).filter(|s| !names::schema_exists(s)) {
                Some(s) => format!("schema \"{s}\" does not exist, skipping"),
                None => format!("operator {what} \"{}\" does not exist for access method \"{am}\", skipping", names::dotted(name)),
            }));
            return Ok(r);
        }
        Err(e) => return Err(e),
    };
    if oid < FIRST_NORMAL_OID {
        return pg_err!(code::DEPENDENT_OBJECTS_STILL_EXIST, "cannot drop {} because it is required by the database system", describe(cat, class, oid).unwrap_or_default());
    }
    let id = if class { CLASS_OPCLASS } else { CLASS_OPFAMILY };
    let of_schema = cat.schemas.get(names::schema_of(&key)).is_some_and(|s| cat.sec.owns(info.me.role, acl::CLASS_SCHEMA, s.oid));
    if !cat.sec.owns(info.me.role, id, oid) && !of_schema {
        return Err(not_owner(if class { Kind::OpClass } else { Kind::OpFamily }, names::bare(&key)));
    }
    let root = if class { crate::schema::Object::OpClass(oid) } else { crate::schema::Object::OpFamily(oid) };
    crate::schema::drop_objects(db, txn, cat, info, &[root], cascade, ri, &mut r.notices)?;
    Ok(r)
}

/// ALTER SCHEMA ... RENAME
pub fn schema_renamed(storage: &Storage, txn: &Txn, cat: &Catalog, from: &str, to: &str) -> PgResult<()> {
    let new = |k: &str| (names::schema_of(k) == from).then(|| names::key(to, names::bare(k)));
    for c in &cat.opclasses.classes {
        if let Some(k) = new(&c.key) {
            change(storage, txn, cat, true, c.oid, Some(k), None)?;
        }
    }
    for f in &cat.opclasses.families {
        if let Some(k) = new(&f.key) {
            change(storage, txn, cat, false, f.oid, Some(k), None)?;
        }
    }
    Ok(())
}

/// typeDepNeeded(): a type that the member's object does not have among its
/// arguments
pub fn type_needed(m: &Member, ty: u32) -> bool {
    if ty < FIRST_NORMAL_OID {
        return false;
    }
    if m.func {
        pgcat::proc_row(m.object).is_none_or(|p| !p.args.contains(&ty))
    } else {
        pgcat::oper_row(m.object).is_none_or(|o| o.left != ty && o.right != ty)
    }
}

// ----------------------------------------------------------------------
// Which class a column of an index or of a partition key has
// ----------------------------------------------------------------------

thread_local! {
    static CLASSES: std::cell::RefCell<std::sync::Arc<Classes>> = Default::default();
}

/// Those of users, for the session's current catalog
pub fn set_user_classes(c: std::sync::Arc<Classes>) {
    CLASSES.with(|x| *x.borrow_mut() = c);
}

pub fn user_classes() -> std::sync::Arc<Classes> {
    CLASSES.with(|x| x.borrow().clone())
}

type All<'a, T> = Box<dyn Iterator<Item = &'a T> + 'a>;

fn with_all<R>(f: impl FnOnce(All<Class>, All<Member>) -> R) -> R {
    let own = CLASSES.with(|c| c.borrow().clone());
    let all = builtin();
    f(Box::new(own.classes.iter().chain(&all.classes)), Box::new(own.members.iter().chain(&all.members)))
}

pub fn class(oid: u32) -> Option<Class> {
    with_all(|mut c, _| c.find(|c| c.oid == oid).cloned())
}

/// In stored definitions a class of a user goes by its oid, so that it can
/// be renamed
fn reference(oid: u32) -> String {
    format!("\u{5}{oid}")
}

pub fn referenced(name: &str) -> Option<u32> {
    name.strip_prefix('\u{5}')?.parse().ok()
}

/// GetDefaultOpClass()
pub fn default_class(method: u32, ty: u32) -> PgResult<Option<Class>> {
    let ty = crate::pgtype::base_oid(ty);
    let category = pgcat::parse_coerce::type_category(ty);
    let (mut exact, mut preferred, mut others) = (vec![], vec![], vec![]);
    with_all(|all, _| {
        for c in all.filter(|c| c.method == method && c.default) {
            if c.input == ty {
                exact.push(c.clone());
            } else if exact.is_empty() && pgcat::parse_coerce::is_binary_coercible(ty, c.input) {
                if pgcat::parse_coerce::is_preferred_type(category, c.input) { &mut preferred } else { &mut others }.push(c.clone());
            }
        }
    });
    if exact.len() > 1 {
        return pg_err!(code::DUPLICATE_OBJECT, "there are multiple default operator classes for data type {}", pgcat::format_type_be(ty));
    }
    let one = |mut v: Vec<Class>| if v.len() == 1 { v.pop() } else { None };
    Ok(if !exact.is_empty() {
        one(exact)
    } else if !preferred.is_empty() {
        one(preferred)
    } else {
        one(others)
    })
}

/// ResolveOpClass()
pub fn resolve(method: u32, name: Option<&str>, ty: u32) -> PgResult<Class> {
    let am = method_name(method);
    let Some(name) = name else {
        return default_class(method, ty)?.ok_or_else(|| {
            PgError::new(code::UNDEFINED_OBJECT, format!("data type {} has no default operator class for access method \"{am}\"", pgcat::format_type_be(ty)))
                .with_hint("You must specify an operator class for the index or define a default operator class for the data type.")
        });
    };
    let c = match referenced(name) {
        Some(oid) => class(oid),
        None => with_all(|all, _| find(all.filter(|c| c.method == method), |c| &c.key, name).map(|c| c.cloned()))?,
    };
    let c = c.ok_or_else(|| missing("operator class", name, am))?;
    if !pgcat::parse_coerce::is_binary_coercible(ty, c.input) {
        return pg_err!(code::DATATYPE_MISMATCH, "operator class \"{}\" does not accept data type {}", names::dotted(name), pgcat::format_type_be(ty));
    }
    Ok(c)
}

/// How a definition keeps the class: None is the built-in default
pub fn kept(c: &Class) -> Option<String> {
    if c.oid >= FIRST_NORMAL_OID {
        return Some(reference(c.oid));
    }
    (!c.default).then(|| names::bare(&c.key).to_string())
}

/// get_opclass_name(): nothing for a default class
pub fn shown(name: &str) -> Option<String> {
    let Some(oid) = referenced(name) else {
        // (a name that the default class of a type has is not shown)
        let default = builtin().classes.iter().any(|c| c.default && names::bare(&c.key) == names::bare(name));
        return (!default || names::bare(name) == "bpchar_ops").then(|| pgcat::quote_identifier(names::bare(name)));
    };
    let Some(c) = class(oid) else { return Some(oid.to_string()) };
    if c.default {
        return None;
    }
    let seen = with_all(|all, _| find(all.filter(|x| x.method == c.method), |x| &x.key, names::bare(&c.key)).ok().flatten().is_some_and(|x| x.oid == oid));
    Some(if seen { pgcat::quote_identifier(names::bare(&c.key)) } else { names::full(&c.key) })
}

/// get_opfamily_proc() for the input type of a class
pub fn support(c: &Class, number: i32) -> u32 {
    with_all(|_, mut all| all.find(|m| m.func && m.family == c.family && m.left == c.input && m.right == c.input && m.number == number).map_or(0, |m| m.object))
}

/// get_opfamily_member()
pub fn operator(c: &Class, number: i32) -> u32 {
    with_all(|_, mut all| all.find(|m| !m.func && m.family == c.family && m.left == c.input && m.right == c.input && m.number == number).map_or(0, |m| m.object))
}

/// get_op_opfamily_strategy(), of operators to search with
pub fn strategy_of(family: u32, op: u32) -> Option<i32> {
    with_all(|_, mut all| all.find(|m| !m.func && m.family == family && m.object == op && m.sort == 0).map(|m| m.number))
}

pub fn family_name(oid: u32) -> String {
    let own = CLASSES.with(|c| c.borrow().clone());
    own.families.iter().chain(&builtin().families).find(|f| f.oid == oid).map_or(String::new(), |f| names::bare(&f.key).to_string())
}

/// Do two functions run the same C code?
fn same_function(a: u32, b: u32) -> bool {
    a == b || matches!((pgcat::proc_row(a), pgcat::proc_row(b)), (Some(a), Some(b)) if a.lang == 'i' && b.lang == 'i' && !a.src.is_empty() && a.src == b.src)
}

fn same_operator(a: u32, b: u32) -> bool {
    a == b || matches!((pgcat::oper_row(a), pgcat::oper_row(b)), (Some(a), Some(b)) if same_function(a.code, b.code))
}

/// What a btree class of a user has in common with the default one of its
/// type: (the order, equality, the operators)
pub fn like_default(c: &Class) -> (bool, bool, bool) {
    if c.oid < FIRST_NORMAL_OID && (c.default || !names::bare(&c.key).contains("image")) {
        return (true, true, true);
    }
    let all = builtin();
    let ty = c.input;
    let default = all.classes.iter().find(|d| d.method == c.method && d.default && d.input == ty).or_else(|| all.classes.iter().find(|d| d.method == c.method && d.default && pgcat::parse_coerce::is_binary_coercible(ty, d.input)));
    let Some(d) = default else { return (false, false, false) };
    let order = same_function(support(c, 1), support(d, 1));
    (order, same_operator(operator(c, 3), operator(d, 3)), (1..=5).all(|n| operator(c, n) == operator(d, n)))
}

/// The built-in operators of access methods: the method, the operator, and
/// is it for ORDER BY?
pub fn builtin_operators(methods: &[u32]) -> Vec<(u32, u32, bool)> {
    builtin().members.iter().filter(|m| !m.func && methods.contains(&m.method)).map(|m| (m.method, m.object, m.sort != 0)).collect()
}

/// Can rows only be found all at once (no amgettuple)?
pub fn only_bitmaps(method: u32) -> bool {
    matches!(method, GIN | crate::brin::BRIN)
}

/// The classes whose indexes there are, but for btree
pub fn usable(c: &Class) -> PgResult<()> {
    let known = match c.method {
        GIST => matches!(names::bare(&c.key), "range_ops" | "multirange_ops" | "point_ops" | "box_ops" | "poly_ops" | "circle_ops" | "tsvector_ops" | "tsquery_ops" | "inet_ops") && c.oid < FIRST_NORMAL_OID,
        SPGIST => matches!(names::bare(&c.key), "range_ops" | "quad_point_ops" | "kd_point_ops" | "box_ops" | "poly_ops" | "inet_ops") && c.oid < FIRST_NORMAL_OID,
        GIN => matches!(names::bare(&c.key), "array_ops" | "jsonb_ops" | "jsonb_path_ops" | "tsvector_ops") && c.oid < FIRST_NORMAL_OID,
        crate::brin::BRIN => c.oid < FIRST_NORMAL_OID,
        HASH => {
            let d = default_class(HASH, c.input)?;
            c.oid < FIRST_NORMAL_OID || d.is_some_and(|d| same_operator(operator(c, 1), operator(&d, 1)))
        }
        _ => false,
    };
    if known { Ok(()) } else { pg_err!(code::FEATURE_NOT_SUPPORTED, "{} indexes with operator class \"{}\" are not implemented yet", method_name(c.method), names::bare(&c.key)) }
}

/// A btree index needs a comparison function (_bt_preprocess_keys() and
/// index_getprocinfo() would not find one)
pub fn sorts(c: &Class, ty: &crate::types::DataType) -> PgResult<()> {
    if support(c, 1) == 0 {
        return pg_err!(code::INTERNAL_ERROR, "missing support function 1 for attribute 1 of index with operator class \"{}\"", names::bare(&c.key));
    }
    if !crate::partition::sortable(ty) {
        return pg_err!(code::FEATURE_NOT_SUPPORTED, "indexes on type {} are not implemented yet", pgcat::format_type_be(ty.oid()));
    }
    Ok(())
}

/// An operator that ORDER BY USING can name: descending, and is the order
/// the built-in one (get_ordering_op_properties())
pub fn ordering(op: u32) -> Option<(bool, bool)> {
    let found = with_all(|_, all| all.filter(|m| !m.func && m.method == BTREE && m.object == op && m.sort == 0 && m.left == m.right && matches!(m.number, 1 | 5)).min_by_key(|m| m.family).map(|m| (m.family, m.left, m.number == 5)))?;
    let (family, input, desc) = found;
    let c = Class { oid: if family < FIRST_NORMAL_OID { 0 } else { u32::MAX }, method: BTREE, key: String::new(), family, input, default: false, stored: 0, comment: None };
    // (record_image_ops)
    Some((desc, family != 3194 && like_default(&c).0))
}
