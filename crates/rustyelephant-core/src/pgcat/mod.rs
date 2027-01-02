//! PostgreSQL's built-in catalog contents (pg_type, pg_proc, pg_operator,
//! pg_cast, pg_aggregate), generated from PostgreSQL 19.0's bootstrap data
//! by tools/gen_catalog.py, plus lookups over them (the syscache role).
//!
//! Ported code that consults these catalogs lives in submodules named after
//! the PostgreSQL source file they come from (`parse_coerce`, ...).
//!
//! Portions Copyright (c) 1996-2026, PostgreSQL Global Development Group
//! Portions Copyright (c) 1994, Regents of the University of California

pub mod argnames;
pub mod data;
pub mod kwlist;
pub mod namespace;
pub mod parse_coerce;
pub mod parse_func;
pub mod parse_oper;
pub mod sysviews;

use crate::fast::HashMap;
use std::sync::OnceLock;

/// A pg_type row (the columns rustyelephant uses).
#[derive(Debug)]
pub struct PgType {
    pub oid: u32,
    pub name: &'static str,
    pub len: i16,
    pub byval: bool,
    pub typtype: char,
    pub category: char,
    pub preferred: bool,
    pub delim: char,
    pub elem: u32,
    pub array: u32,
    pub input: &'static str,
    pub output: &'static str,
    pub align: char,
    pub storage: char,
    pub collation: u32,
}

/// A pg_proc row.
#[derive(Debug)]
pub struct PgProc {
    pub oid: u32,
    pub name: &'static str,
    pub args: &'static [u32],
    pub ret: u32,
    pub retset: bool,
    pub strict: bool,
    pub volatile: char,
    pub kind: char,
    pub variadic: u32,
    pub nargdefaults: u16,
    /// proargdefaults: input literals for the last `nargdefaults`
    /// arguments (None = NULL), as bootstrap.c reads them
    pub defaults: &'static [Option<&'static str>],
    /// prosrc: the C function implementing it (internal language)
    pub src: &'static str,
    /// prolang: 'i' internal, 's' sql, 'c' C
    pub lang: char,
    /// for SQL-language functions with a single-expression body (from
    /// prosrc or system_functions.sql): the expression, with $n arguments
    pub sql_body: Option<&'static str>,
}

/// A pg_operator row.
#[derive(Debug)]
pub struct PgOperator {
    pub oid: u32,
    pub name: &'static str,
    pub kind: char,
    pub left: u32,
    pub right: u32,
    pub result: u32,
    pub com: u32,
    pub negate: u32,
    pub code: u32,
}

/// A pg_cast row.
#[derive(Debug)]
pub struct PgCast {
    pub source: u32,
    pub target: u32,
    pub func: u32,
    pub context: char,
    pub method: char,
}

/// A pg_aggregate row.
#[derive(Debug)]
pub struct PgAggregate {
    pub func: u32,
    pub kind: char,
    pub transfn: u32,
    pub finalfn: u32,
    pub sortop: u32,
    pub transtype: u32,
    pub initval: Option<&'static str>,
}

/// A pg_range row.
#[derive(Debug)]
pub struct PgRange {
    pub typid: u32,
    pub subtype: u32,
    pub multitypid: u32,
}

// type oids used by ported code (pg_type_d.h)
pub const BOOLOID: u32 = 16;
pub const TEXTOID: u32 = 25;
pub const UNKNOWNOID: u32 = 705;
pub const INTERNALOID: u32 = 2281;
pub const ANYOID: u32 = 2276;
pub const ANYELEMENTOID: u32 = 2283;
pub const ANYARRAYOID: u32 = 2277;
pub const ANYNONARRAYOID: u32 = 2776;
pub const ANYCOMPATIBLEOID: u32 = 5077;
pub const ANYCOMPATIBLEARRAYOID: u32 = 5078;
pub const ANYCOMPATIBLENONARRAYOID: u32 = 5079;
pub const RECORDOID: u32 = 2249;
pub const ANYENUMOID: u32 = 3500;
pub const ANYRANGEOID: u32 = 3831;
pub const ANYMULTIRANGEOID: u32 = 4537;
pub const ANYCOMPATIBLERANGEOID: u32 = 5080;
pub const ANYCOMPATIBLEMULTIRANGEOID: u32 = 4538;
pub const TEXTARRAYOID: u32 = 1009;
pub const RECORDARRAYOID: u32 = 2287;
pub const INT2VECTOROID: u32 = 22;
pub const OIDVECTOROID: u32 = 30;

struct Index {
    types: HashMap<u32, &'static PgType>,
    casts: HashMap<(u32, u32), &'static PgCast>,
    procs: HashMap<u32, &'static PgProc>,
    procs_by_name: HashMap<&'static str, Vec<&'static PgProc>>,
    types_by_name: HashMap<&'static str, &'static PgType>,
    operators_by_name: HashMap<&'static str, Vec<&'static PgOperator>>,
}

fn index() -> &'static Index {
    static I: OnceLock<Index> = OnceLock::new();
    I.get_or_init(|| {
        let mut procs_by_name: HashMap<&'static str, Vec<&'static PgProc>> = HashMap::default();
        for p in data::PROCS {
            procs_by_name.entry(p.name).or_default().push(p);
        }
        let mut operators_by_name: HashMap<&'static str, Vec<&'static PgOperator>> = HashMap::default();
        for o in data::OPERATORS {
            operators_by_name.entry(o.name).or_default().push(o);
        }
        Index {
            types: data::TYPES.iter().map(|t| (t.oid, t)).collect(),
            casts: data::CASTS.iter().map(|c| ((c.source, c.target), c)).collect(),
            procs: data::PROCS.iter().map(|p| (p.oid, p)).collect(),
            procs_by_name,
            types_by_name: data::TYPES.iter().map(|t| (t.name, t)).collect(),
            operators_by_name,
        }
    })
}

/// SearchSysCache(TYPEOID)
pub fn type_row(oid: u32) -> Option<&'static PgType> {
    if crate::pgtype::kept(oid) {
        return crate::pgtype::row(oid);
    }
    index().types.get(&oid).copied()
}

/// SearchSysCache2(CASTSOURCETARGET)
pub fn cast_row(source: u32, target: u32) -> Option<&'static PgCast> {
    if source >= FIRST_NORMAL_OID && target >= FIRST_NORMAL_OID && get_range_multirange(source) == target {
        // made with the range type
        static MADE: OnceLock<std::sync::Mutex<HashMap<(u32, u32), &'static PgCast>>> = OnceLock::new();
        let func = crate::pgtype::get(target).and_then(|t| if let crate::pgtype::Kind::Multirange { make, .. } = t.kind { Some(make[1]) } else { None })?;
        let mut made = MADE.get_or_init(Default::default).lock().unwrap_or_else(|e| e.into_inner());
        return Some(made.entry((source, target)).or_insert_with(|| Box::leak(Box::new(PgCast { source, target, func, context: 'e', method: 'f' }))));
    }
    index().casts.get(&(source, target)).copied().or_else(|| user_cast(source, target))
}

/// The first oid of objects that are not built in (FirstNormalObjectId)
pub const FIRST_NORMAL_OID: u32 = 16384;

thread_local! {
    /// The functions made with CREATE FUNCTION that the running statement
    /// can see (functions.rs sets it with each catalog it loads)
    static USER_PROCS: std::cell::RefCell<std::sync::Arc<Vec<UserProc>>> = Default::default();
}

/// The pg_proc row of a user's function
#[derive(Debug, Clone)]
pub struct UserProc {
    pub row: &'static PgProc,
    pub schema: String,
    /// of an aggregate
    pub agg: Option<(&'static PgAggregate, std::sync::Arc<crate::aggregatecmds::Agg>)>,
    /// names of the input arguments ("" without one), if any has one
    pub argnames: Option<Vec<String>>,
    /// the defaults of the last arguments
    pub defaults: Vec<crate::ast::Expr>,
}

pub fn set_user_procs(p: std::sync::Arc<Vec<UserProc>>) {
    USER_PROCS.with(|u| *u.borrow_mut() = p);
}

/// SearchSysCache(PROCOID)
pub fn proc_row(oid: u32) -> Option<&'static PgProc> {
    if oid >= FIRST_NORMAL_OID {
        return USER_PROCS.with(|u| u.borrow().iter().find(|p| p.row.oid == oid).map(|p| p.row));
    }
    index().procs.get(&oid).copied()
}

/// aggnumdirectargs
pub fn direct_args(oid: u32) -> usize {
    const MODE: u32 = 3984;
    match user_aggregate(oid) {
        Some((_, a)) => a.direct as usize,
        None => usize::from(oid != MODE && aggregate(oid).is_some_and(|a| a.kind != 'n')),
    }
}

/// SearchSysCache(AGGFNOID)
pub fn aggregate(oid: u32) -> Option<&'static PgAggregate> {
    if oid >= FIRST_NORMAL_OID {
        return user_aggregate(oid).map(|a| a.0);
    }
    data::AGGREGATES.iter().find(|a| a.func == oid)
}

/// What partial aggregation needs of an aggregate
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Partial {
    pub combinefn: u32,
    pub serialfn: u32,
    pub deserialfn: u32,
    pub transspace: i32,
}

/// The rest of the pg_aggregate row
pub fn partial_aggregate(oid: u32) -> Option<Partial> {
    static ROWS: std::sync::OnceLock<HashMap<u32, Partial>> = std::sync::OnceLock::new();
    if let Some((_, a)) = user_aggregate(oid) {
        return Some(Partial { combinefn: a.combinefn, serialfn: a.serialfn, deserialfn: a.deserialfn, transspace: a.transspace });
    }
    let rows = ROWS.get_or_init(|| {
        let of = |line: &str| {
            let c: Vec<&str> = line.split('\t').collect();
            let n = |i: usize| c.get(i)?.parse::<u32>().ok();
            Some((n(0)?, Partial { combinefn: n(5)?, serialfn: n(6)?, deserialfn: n(7)?, transspace: c.get(17)?.parse().ok()? }))
        };
        include_str!("rows/pg_aggregate.tsv").lines().filter_map(of).collect()
    });
    rows.get(&oid).copied()
}

pub fn user_aggregate(oid: u32) -> Option<(&'static PgAggregate, std::sync::Arc<crate::aggregatecmds::Agg>)> {
    USER_PROCS.with(|u| u.borrow().iter().find(|p| p.row.oid == oid).and_then(|p| p.agg.clone()))
}

/// Is it made with CREATE FUNCTION? (The constructors of range types that
/// users made are internal functions.)
pub fn users_function(oid: u32) -> bool {
    oid >= FIRST_NORMAL_OID && proc_row(oid).is_none_or(|p| p.lang == 'u')
}

pub const REFCURSOROID: u32 = 1790;
pub const TRIGGEROID: u32 = 2279;
pub const EVENT_TRIGGEROID: u32 = 3838;

/// The schema of a function
pub fn proc_schema(oid: u32) -> String {
    if oid < FIRST_NORMAL_OID {
        return "pg_catalog".into();
    }
    USER_PROCS.with(|u| u.borrow().iter().find(|p| p.row.oid == oid).map_or_else(String::new, |p| p.schema.clone()))
}

/// The default expressions of the last arguments of a user's function
pub fn proc_defaults(oid: u32) -> Vec<crate::ast::Expr> {
    USER_PROCS.with(|u| u.borrow().iter().find(|p| p.row.oid == oid).map(|p| p.defaults.clone()).unwrap_or_default())
}

/// The names of a function's input arguments (proargnames)
pub fn proc_argnames(oid: u32) -> Option<Vec<String>> {
    if oid >= FIRST_NORMAL_OID {
        return USER_PROCS.with(|u| u.borrow().iter().find(|p| p.row.oid == oid).and_then(|p| p.argnames.clone()));
    }
    let i = argnames::ARGNAMES.binary_search_by_key(&oid, |a| a.0).ok()?;
    Some(argnames::ARGNAMES[i].1.iter().map(|s| s.to_string()).collect())
}

/// TypenameGetTypid() in pg_catalog
pub fn type_named(name: &str) -> Option<&'static PgType> {
    index().types_by_name.get(name).copied()
}

/// The built-in functions with a name
pub fn builtins_named(name: &str) -> &'static [&'static PgProc] {
    index().procs_by_name.get(name).map_or(&[], |v| v.as_slice())
}

/// Functions with a name (SearchSysCacheList(PROCNAMEARGSNSP) by name), in
/// all schemas
pub fn procs_named(name: &str) -> Vec<&'static PgProc> {
    let name = crate::names::of_call(name).1;
    let mut v: Vec<&'static PgProc> = builtins_named(name).to_vec();
    USER_PROCS.with(|u| v.extend(u.borrow().iter().map(|p| p.row).filter(|p| p.name == name)));
    v
}

/// The functions that a call may mean by a name
pub fn procs_called(name: &str) -> Vec<&'static PgProc> {
    let (schema, n) = crate::names::of_call(name);
    let mut v = procs_named(n);
    let path = crate::names::path();
    v.retain(|p| {
        let user = p.oid >= FIRST_NORMAL_OID;
        match schema {
            None => !user || proc_schema(p.oid) == "public",
            Some(crate::names::NOWHERE) => !user || path.for_functions().any(|s| *s == proc_schema(p.oid)),
            Some(s) => if user { proc_schema(p.oid) == if s == crate::names::TEMP { path.temp.as_str() } else { s } } else { s == "pg_catalog" },
        }
    });
    v
}

/// An operator made with CREATE OPERATOR
#[derive(Debug, Clone)]
pub struct UserOper {
    pub row: &'static PgOperator,
    /// its name with its schema
    pub key: String,
    /// oprrest and oprjoin
    pub rest: u32,
    pub join: u32,
    pub merges: bool,
    pub hashes: bool,
    pub comment: Option<String>,
}

/// A cast made with CREATE CAST
#[derive(Debug, Clone)]
pub struct UserCast {
    pub oid: u32,
    pub row: &'static PgCast,
    pub comment: Option<String>,
}

thread_local! {
    static USER_CASTS: std::cell::RefCell<std::sync::Arc<Vec<UserCast>>> = Default::default();
    /// Those that the running statement can see
    static USER_OPERS: std::cell::RefCell<std::sync::Arc<Vec<UserOper>>> = Default::default();
}

pub fn set_user_opers(o: std::sync::Arc<Vec<UserOper>>) {
    USER_OPERS.with(|u| *u.borrow_mut() = o);
}

pub fn set_user_casts(c: std::sync::Arc<Vec<UserCast>>) {
    USER_CASTS.with(|u| *u.borrow_mut() = c);
}

pub fn user_casts() -> std::sync::Arc<Vec<UserCast>> {
    USER_CASTS.with(|u| u.borrow().clone())
}

/// The cast between these types, if it is one of CREATE CAST
pub fn user_cast(source: u32, target: u32) -> Option<&'static PgCast> {
    USER_CASTS.with(|u| u.borrow().iter().filter(|_| source != target).find(|c| c.row.source == source && c.row.target == target).map(|c| c.row))
}

pub fn user_procs() -> std::sync::Arc<Vec<UserProc>> {
    USER_PROCS.with(|u| u.borrow().clone())
}

pub fn user_opers() -> std::sync::Arc<Vec<UserOper>> {
    USER_OPERS.with(|u| u.borrow().clone())
}

/// SearchSysCache(OPEROID)
pub fn oper_row(oid: u32) -> Option<&'static PgOperator> {
    if oid >= FIRST_NORMAL_OID {
        return USER_OPERS.with(|u| u.borrow().iter().find(|o| o.row.oid == oid).map(|o| o.row));
    }
    data::OPERATORS.binary_search_by_key(&oid, |o| o.oid).ok().map(|i| &data::OPERATORS[i])
}

/// The schema of an operator
pub fn oper_schema(oid: u32) -> String {
    if oid < FIRST_NORMAL_OID {
        return "pg_catalog".into();
    }
    USER_OPERS.with(|u| u.borrow().iter().find(|o| o.row.oid == oid).map_or_else(String::new, |o| crate::names::schema_of(&o.key).to_string()))
}

/// Operators with a name, in all schemas
pub fn operators_named(name: &str) -> Vec<&'static PgOperator> {
    let mut v = index().operators_by_name.get(name).cloned().unwrap_or_default();
    USER_OPERS.with(|u| v.extend(u.borrow().iter().map(|o| o.row).filter(|o| o.name == name)));
    v
}

pub fn builtin_operators_named(name: &str) -> &'static [&'static PgOperator] {
    index().operators_by_name.get(name).map_or(&[], |v| v.as_slice())
}

/// get_element_type(): the element type of a "true" array type (typelem
/// set and typlen -1), or 0.
pub fn get_element_type(oid: u32) -> u32 {
    match type_row(oid) {
        Some(t) if t.elem != 0 && t.len == -1 => t.elem,
        _ => 0,
    }
}

/// get_array_type(): pg_type.typarray, or 0.
pub fn get_array_type(oid: u32) -> u32 {
    type_row(oid).map(|t| t.array).unwrap_or(0)
}

/// get_range_subtype(): the subtype of a range type, or 0.
pub fn get_range_subtype(oid: u32) -> u32 {
    if oid >= FIRST_NORMAL_OID {
        return crate::pgtype::get(oid).and_then(|t| t.range().map(|r| r.subtype.oid())).unwrap_or(0);
    }
    data::RANGES.iter().find(|r| r.typid == oid).map(|r| r.subtype).unwrap_or(0)
}

/// get_multirange_range(): the range type of a multirange type, or 0.
pub fn get_multirange_range(oid: u32) -> u32 {
    if oid >= FIRST_NORMAL_OID {
        return crate::pgtype::get(oid).and_then(|t| t.range_of()).unwrap_or(0);
    }
    data::RANGES.iter().find(|r| r.multitypid == oid).map(|r| r.typid).unwrap_or(0)
}

/// get_range_multirange(): the multirange type of a range type, or 0.
pub fn get_range_multirange(oid: u32) -> u32 {
    if oid >= FIRST_NORMAL_OID {
        return crate::pgtype::get(oid).and_then(|t| t.range().map(|r| r.multirange)).unwrap_or(0);
    }
    data::RANGES.iter().find(|r| r.typid == oid).map(|r| r.multitypid).unwrap_or(0)
}

/// type_is_enum()
pub fn type_is_enum(oid: u32) -> bool {
    type_row(oid).is_some_and(|t| t.typtype == 'e')
}

/// format_type_be() for built-in types: the SQL-standard spellings that
/// format_type.c uses, otherwise the type name; arrays get "[]".
pub fn format_type_be(oid: u32) -> String {
    if crate::pgtype::kept(oid) {
        return crate::pgtype::format(oid).unwrap_or_else(|| "???".into());
    }
    let Some(t) = type_row(oid) else { return "???".into() };
    let elem = get_element_type(oid);
    if elem != 0 && t.name.starts_with('_') {
        return format!("{}[]", format_type_be(elem));
    }
    match oid {
        16 => "boolean",
        21 => "smallint",
        23 => "integer",
        20 => "bigint",
        700 => "real",
        701 => "double precision",
        1700 => "numeric",
        1043 => "character varying",
        1042 => "character",
        18 => "\"char\"",
        1083 => "time without time zone",
        1266 => "time with time zone",
        1114 => "timestamp without time zone",
        1184 => "timestamp with time zone",
        1560 => "bit",
        1562 => "bit varying",
        // a reserved word
        ANYOID => "\"any\"",
        _ => t.name,
    }
    .to_string()
}

/// get_type_category_preferred()
pub fn type_category_preferred(oid: u32) -> (char, bool) {
    match type_row(oid) {
        Some(t) => (t.category, t.preferred),
        None => ('\0', false),
    }
}

/// Keyword categories (src/include/common/keywords.h)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeywordCategory {
    Unreserved,
    ColName,
    TypeFuncName,
    Reserved,
}

/// ScanKeywordLookup(): the category of a keyword (lower case)
pub fn keyword_category(w: &str) -> Option<KeywordCategory> {
    kwlist::KEYWORDS.binary_search_by(|(k, _, _)| (*k).cmp(w)).ok().map(|i| kwlist::KEYWORDS[i].1)
}

/// BareColLabel: an identifier, or a keyword marked BARE_LABEL in kwlist.h
pub fn is_bare_label(w: &str) -> bool {
    match kwlist::KEYWORDS.binary_search_by(|(k, _, _)| (*k).cmp(w)) {
        Ok(i) => kwlist::KEYWORDS[i].2,
        Err(_) => true,
    }
}

/// ruleutils.c quote_identifier(): quote unless the name is a lower-case
/// identifier that is not a keyword (unreserved keywords are fine)
pub fn quote_identifier(ident: &str) -> String {
    let safe = ident.chars().next().is_some_and(|c| c.is_ascii_lowercase() || c == '_')
        && ident.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
        && !matches!(keyword_category(ident), Some(k) if k != KeywordCategory::Unreserved);
    if safe { ident.to_string() } else { format!("\"{}\"", ident.replace('"', "\"\"")) }
}
