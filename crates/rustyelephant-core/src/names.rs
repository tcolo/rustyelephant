//! Names of relations and functions in schemas, and the search path
//! (src/backend/catalog/namespace.c, PostgreSQL 19.0).
//!
//! Portions Copyright (c) 1996-2026, PostgreSQL Global Development Group
//! Portions Copyright (c) 1994, Regents of the University of California
//!
//! The catalog keys its relations and functions by one string: the bare
//! name for those of schema public, and a name marked with its schema for
//! the others. A marked name with an empty schema is one that was looked
//! for along the search path and not found (or, of a function, is still to
//! be looked for when the types of its arguments are known).

use crate::catalog::Catalog;
use crate::error::{PgError, PgResult, code};
use crate::pgcat::quote_identifier;
use crate::analyze::SessionInfo;
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::sync::Arc;

const OPEN: char = '\u{1d}';
const CLOSE: char = '\u{1e}';

pub const PUBLIC: &str = "public";
pub const NOWHERE: &str = "";
/// The session's own temporary schema, however it is called
pub const TEMP: &str = "pg_temp";

/// Is it the temporary schema of a session? (isAnyTempNamespace())
pub fn is_temp(schema: &str) -> bool {
    schema.strip_prefix("pg_temp_").is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
}

/// Is it a relation or function in some temporary schema?
pub fn in_temp(k: &str) -> bool {
    explicit(k).is_some_and(is_temp)
}

/// Is it in the temporary schema of another session?
pub fn elsewhere(k: &str) -> bool {
    in_temp(k) && schema_of(k) != path().temp
}

/// The error for the use of one that is
pub fn of_another(_: &str) -> PgError {
    PgError::new(code::FEATURE_NOT_SUPPORTED, "cannot access temporary tables of other sessions")
}

/// get_namespace_name_or_temp()
pub fn or_temp(schema: &str) -> &str {
    if is_temp(schema) && with(|c| c.is_some_and(|c| c.path.temp == schema)) { TEMP } else { schema }
}

/// `name` marked with its schema, public too: a name as it was written
pub fn qualified(schema: &str, name: &str) -> String {
    format!("{OPEN}{schema}{CLOSE}{name}")
}

/// The catalog's key of `name` in a schema
pub fn key(schema: &str, name: &str) -> String {
    if schema == PUBLIC { name.to_string() } else { qualified(schema, name) }
}

fn split(k: &str) -> (Option<&str>, &str) {
    match k.strip_prefix(OPEN).and_then(|r| r.split_once(CLOSE)) {
        Some((s, n)) => (Some(s), n),
        None => (None, k),
    }
}

/// The name without its schema
pub fn bare(k: &str) -> &str {
    split(k).1
}

/// The schema of a key
pub fn schema_of(k: &str) -> &str {
    split(k).0.unwrap_or(PUBLIC)
}

/// The schema a name is marked with
pub fn explicit(k: &str) -> Option<&str> {
    split(k).0
}

/// A name as written, to a key: one in public is not marked
pub fn settle(k: &str) -> &str {
    match split(k) {
        (Some(PUBLIC), n) => n,
        _ => k,
    }
}

/// The key of another name in the schema of `k`
pub fn beside(k: &str, name: &str) -> String {
    key(schema_of(k), name)
}

/// NameListToString(): schema.name, as errors have it
pub fn dotted(k: &str) -> String {
    match split(k) {
        (None | Some(NOWHERE), n) => n.to_string(),
        (Some(s), n) => format!("{}.{n}", or_temp(s)),
    }
}

/// quote_qualified_identifier() of a key
pub fn quoted(k: &str) -> String {
    match split(k) {
        (None | Some(NOWHERE), n) => quote_identifier(n),
        (Some(s), n) => format!("{}.{}", quote_identifier(s), quote_identifier(n)),
    }
}

/// The same with the schema public too
pub fn full(k: &str) -> String {
    format!("{}.{}", quote_identifier(schema_of(k)), quote_identifier(bare(k)))
}

/// SQL text of a key, all of it quoted, as definitions are stored
pub fn stored(k: &str) -> String {
    let q = |s: &str| format!("\"{}\"", s.replace('"', "\"\""));
    match split(k) {
        (None | Some(NOWHERE), n) => q(n),
        (Some(s), n) => format!("{}.{}", q(s), q(n)),
    }
}

/// What a session knows of its temporary relations
#[derive(Debug, Default)]
pub struct Temporary {
    /// the name of its schema for them
    pub schema: String,
    /// the schema may exist
    pub used: std::sync::atomic::AtomicBool,
    /// tables with ON COMMIT DELETE ROWS or DROP, by oid (on_commits; some
    /// may be gone)
    pub on_commit: std::sync::Mutex<Vec<(u32, crate::ast::OnCommit)>>,
}

/// The names in a text, without the marks of their schemas: errors name
/// relations that way
pub fn clean(mut s: String) -> String {
    while let Some(i) = s.find(crate::pgtype::MARK) {
        let digits = s[i + 1..].bytes().take_while(u8::is_ascii_digit).count();
        let name = s[i + 1..i + 1 + digits].parse().map(crate::pgcat::format_type_be).unwrap_or_default();
        s.replace_range(i..i + 1 + digits, &name);
    }
    if !s.contains(OPEN) {
        return s;
    }
    let mut out = String::with_capacity(s.len());
    let mut rest = s.as_str();
    while let Some(i) = rest.find(OPEN) {
        out.push_str(&rest[..i]);
        let tail = &rest[i + 1..];
        rest = match tail.find([CLOSE, OPEN]) {
            Some(j) if tail[j..].starts_with(CLOSE) => &tail[j + 1..],
            _ => {
                out.push(OPEN);
                tail
            }
        };
    }
    out + rest
}

// ----------------------------------------------------------------------
// The search path
// ----------------------------------------------------------------------

/// The effective search path: its schemas that exist
#[derive(Debug, Clone, PartialEq)]
pub struct Path {
    pub schemas: Vec<String>,
    /// where pg_catalog comes among them
    pub system: usize,
    /// pg_catalog was named
    pub explicit_system: bool,
    /// the session's temporary schema: its real name, if it exists, and if
    /// the setting names it. If not, its relations come before all others
    pub temp: String,
    pub temp_there: bool,
    pub temp_listed: bool,
}

impl Path {
    /// The schemas to look for functions in: never the temporary one
    pub fn for_functions(&self) -> impl Iterator<Item = &String> {
        self.schemas.iter().filter(|s| **s != self.temp)
    }

    /// Only public: names need no lookup
    pub fn plain(&self) -> bool {
        self.schemas.len() == 1 && self.schemas[0] == PUBLIC && self.system == 0 && !self.temp_there
    }
}

pub struct Current {
    setting: String,
    user: String,
    role: u32,
    sec: Arc<crate::acl::Security>,
    schemas: Arc<BTreeMap<String, Schema>>,
    twins: Arc<BTreeMap<String, Vec<String>>>,
    path: Arc<Path>,
}

thread_local! {
    static CURRENT: RefCell<Option<Arc<Current>>> = const { RefCell::new(None) };
}

/// A schema of the catalog
#[derive(Debug, Clone, PartialEq)]
pub struct Schema {
    pub oid: u32,
    /// None: none was set (public has a standard one)
    pub comment: Option<Option<String>>,
}

pub fn public_schema() -> Schema {
    Schema { oid: crate::syscat::NS_PUBLIC, comment: None }
}

/// SplitIdentifierString()
pub fn split_identifiers(s: &str) -> Option<Vec<String>> {
    let mut out = Vec::new();
    let mut it = s.trim().chars().peekable();
    if it.peek().is_none() {
        return Some(out);
    }
    loop {
        while it.peek().is_some_and(|c| c.is_whitespace()) {
            it.next();
        }
        let mut n = String::new();
        if it.peek() == Some(&'"') {
            it.next();
            loop {
                match it.next()? {
                    '"' if it.peek() == Some(&'"') => {
                        it.next();
                        n.push('"');
                    }
                    '"' => break,
                    c => n.push(c),
                }
            }
        } else {
            while let Some(c) = it.next_if(|c| *c != ',' && !c.is_whitespace()) {
                n.push(c.to_ascii_lowercase());
            }
            if n.is_empty() {
                return None;
            }
        }
        out.push(n);
        while it.peek().is_some_and(|c| c.is_whitespace()) {
            it.next();
        }
        match it.next() {
            None => return Some(out),
            Some(',') => {}
            Some(_) => return None,
        }
    }
}

fn compute(setting: &str, sess: &SessionInfo, cat: &Catalog, temp: &str) -> Path {
    let (user, schemas) = (&sess.user, &cat.schemas);
    // (one that the role cannot use is not searched)
    let usable = |n: &str| schemas.get(n).is_none_or(|s| cat.sec.schema_allows(n, s.oid, sess.me.role, crate::acl::USAGE));
    let mut p = Path { schemas: vec![], system: 0, explicit_system: false, temp: temp.to_string(), temp_there: schemas.contains_key(temp), temp_listed: false };
    for n in split_identifiers(setting).unwrap_or_default() {
        let n = if n == "$user" { user.to_string() } else { n };
        if n == "pg_catalog" {
            if !p.explicit_system {
                p.system = p.schemas.len();
                p.explicit_system = true;
            }
        } else if n == TEMP || (n == temp && !temp.is_empty()) {
            if !p.temp_listed {
                p.schemas.push(temp.to_string());
                p.temp_listed = true;
            }
        } else if (schemas.contains_key(&n) || n == "information_schema" || n == "pg_toast") && !p.schemas.contains(&n) && usable(&n) {
            p.schemas.push(n);
        }
    }
    p
}

/// The session's search path in this catalog; names are looked up along it
/// from now on
pub fn enter(cat: &Catalog, sess: &SessionInfo) -> Arc<Path> {
    let setting = sess.settings.get("search_path").map_or("\"$user\", public", String::as_str);
    CURRENT.with_borrow_mut(|c| {
        if let Some(c) = c
            && c.setting == setting
            && c.user == sess.user
            && c.role == sess.me.role
            && Arc::ptr_eq(&c.sec, &cat.sec)
            && c.path.temp == sess.temp.schema
            && Arc::ptr_eq(&c.schemas, &cat.schemas)
        {
            let path = c.path.clone();
            if !Arc::ptr_eq(&c.twins, &cat.twins) {
                *c = Arc::new(Current { setting: setting.into(), user: sess.user.clone(), role: sess.me.role, sec: cat.sec.clone(), schemas: cat.schemas.clone(), twins: cat.twins.clone(), path: path.clone() });
            }
            return path;
        }
        let path = Arc::new(compute(setting, sess, cat, &sess.temp.schema));
        *c = Some(Arc::new(Current { setting: setting.into(), user: sess.user.clone(), role: sess.me.role, sec: cat.sec.clone(), schemas: cat.schemas.clone(), twins: cat.twins.clone(), path: path.clone() }));
        path
    })
}

/// Puts the path back that is in effect now, when a function that may have
/// its own ends
pub struct Kept(Option<Arc<Current>>);

pub fn keep() -> Kept {
    Kept(CURRENT.with_borrow(|c| c.clone()))
}

/// The path that is in effect, for another thread
pub type Saved = Option<Arc<Current>>;

pub fn save() -> Saved {
    CURRENT.with_borrow(|c| c.clone())
}

pub fn restore(s: &Saved) {
    CURRENT.set(s.clone());
}

/// Names are looked up in pg_catalog, and in the schema if it is another
/// one, as in the definitions of the system views
pub fn enter_system(schema: &str) {
    let mut schemas = vec![];
    if schema != "pg_catalog" {
        schemas.push(schema.to_string());
    }
    CURRENT.with_borrow_mut(|c| {
        if let Some(c) = c {
            let path = Path { schemas, system: 0, explicit_system: false, temp: c.path.temp.clone(), temp_there: false, temp_listed: false };
            *c = Arc::new(Current { setting: String::new(), user: String::new(), role: c.role, sec: c.sec.clone(), schemas: c.schemas.clone(), twins: Default::default(), path: Arc::new(path) });
        }
    });
}

impl Drop for Kept {
    fn drop(&mut self) {
        CURRENT.set(self.0.take());
    }
}

fn with<T>(f: impl FnOnce(Option<&Current>) -> T) -> T {
    CURRENT.with_borrow(|c| f(c.as_deref()))
}

/// A function's name as resolve.rs leaves it in a call: looked for along
/// the path
pub fn along_path(name: &str) -> String {
    if path().plain() { name.to_string() } else { qualified(NOWHERE, name) }
}

/// The path that is in effect
pub fn path() -> Arc<Path> {
    with(|c| c.map(|c| c.path.clone())).unwrap_or_else(|| Arc::new(Path { schemas: vec![PUBLIC.into()], system: 0, explicit_system: false, temp: String::new(), temp_there: false, temp_listed: false }))
}

/// Does the schema exist?
pub fn schema_exists(s: &str) -> bool {
    matches!(s, "pg_catalog" | "information_schema" | "pg_toast") || with(|c| c.map_or(s == PUBLIC, |c| if s == TEMP { c.path.temp_there } else { c.schemas.contains_key(s) }))
}

/// Is the relation or function found by its name alone? `twin`: the name
/// under which the catalog lists others like it
fn visible_as(k: &str, twin: &str) -> bool {
    let schema = schema_of(k);
    with(|c| {
        let Some(c) = c else { return schema == PUBLIC };
        let twins = c.twins.get(twin);
        let function = twin.contains('(');
        if schema == c.path.temp && (function || !c.path.temp_listed) {
            return !function;
        }
        // hidden by a temporary relation
        if !function && c.path.temp_there && !c.path.temp_listed && twins.is_some_and(|v| v.contains(&c.path.temp)) {
            return false;
        }
        let Some(at) = c.path.schemas.iter().position(|s| s == schema) else { return schema == "pg_catalog" };
        match twins {
            Some(v) => !c.path.schemas[..at].iter().any(|s| v.contains(s)),
            None => true,
        }
    })
}

/// RelationIsVisible()
pub fn visible(k: &str) -> bool {
    // (a bare name that a system relation has is that one's)
    match explicit(k) {
        Some("pg_catalog") => true,
        None if crate::syscat::lookup(k).is_some() => true,
        Some(s) if s == path().temp && !path().temp_listed => true,
        Some(_) if path().system == 0 && crate::syscat::lookup(bare(k)).is_some() => false,
        _ => visible_as(k, bare(k)),
    }
}

/// How two functions of a name and types are listed as twins
pub fn function_twin(name: &str, args: &[u32]) -> String {
    format!("{}({args:?}", bare(name))
}

/// FunctionIsVisible()
pub fn function_visible(k: &str, args: &[u32]) -> bool {
    visible_as(k, &function_twin(k, args))
}

/// A relation's name as regclassout() and
/// getObjectDescription() print it
pub fn shown(k: &str) -> String {
    if explicit(k) == Some(NOWHERE) || visible(k) { quote_identifier(bare(k)) } else { full(k) }
}

/// generate_relation_name() and, unless `visible`,
/// generate_qualified_relation_name(): these call the session's temporary
/// schema pg_temp
pub fn deparsed(k: &str, visible: bool) -> String {
    match explicit(k) {
        Some(s) if s != or_temp(s) && !(visible && self::visible(k)) => format!("{TEMP}.{}", quote_identifier(bare(k))),
        _ if visible => shown(k),
        _ => full(k),
    }
}

/// The catalog's names that more than one schema has
pub fn find_twins(cat: &Catalog) -> BTreeMap<String, Vec<String>> {
    let mut all: BTreeMap<String, Vec<String>> = BTreeMap::new();
    if cat.schemas.len() < 2 {
        return all;
    }
    let mut add = |k: &str, twin: &str| all.entry(twin.to_string()).or_default().push(schema_of(k).to_string());
    let rels = cat.tables.keys().chain(cat.views.keys()).chain(cat.sequences.keys());
    rels.for_each(|k| add(k, bare(k)));
    for t in cat.tables.values() {
        crate::syscat::table_indexes(t).iter().for_each(|i| add(&t.name, &i.name));
    }
    for f in cat.functions.values() {
        add(&f.name, &function_twin(&f.name, &f.input_types()));
    }
    all.retain(|_, v| v.len() > 1);
    all
}

/// Is there a relation of any kind with this key?
pub fn relation_there(cat: &Catalog, k: &str) -> bool {
    cat.broken.contains_key(k) || crate::sequence::relation_taken(cat, k) || cat.index_owner(k).is_some()
}

/// RelnameGetRelid(): the key of the relation that a bare name means along
/// the path (that of a system relation is its bare name)
pub fn find_relation(cat: &Catalog, path: &Path, name: &str) -> Option<String> {
    let system = crate::syscat::lookup(name).is_some();
    if path.temp_there && !path.temp_listed {
        let k = key(&path.temp, name);
        if relation_there(cat, &k) {
            return Some(k);
        }
    }
    for i in 0..=path.schemas.len() {
        if i == path.system && system {
            return Some(name.to_string());
        }
        if let Some(s) = path.schemas.get(i) {
            let k = key(s, name);
            if relation_there(cat, &k) || (s == "information_schema" && crate::syscat::lookup(&k).is_some()) {
                return Some(k);
            }
        }
    }
    None
}

/// The key of a name with a schema: pg_temp is the session's
pub fn own(path: &Path, name: &str) -> String {
    match split(name) {
        (Some(TEMP), n) => key(&path.temp, n),
        _ => settle(name).to_string(),
    }
}

/// The key of a relation as it is named, qualified or not
pub fn find(cat: &Catalog, path: &Path, name: &str) -> String {
    match explicit(name) {
        Some(_) => own(path, name),
        None if path.plain() => name.to_string(),
        None => find_relation(cat, path, name).unwrap_or_else(|| qualified(NOWHERE, name)),
    }
}

pub fn no_schema(s: &str) -> PgError {
    PgError::new(code::UNDEFINED_SCHEMA, format!("schema \"{}\" does not exist", or_temp(s)))
}

/// The schema that a name is marked with, if that does not exist
pub fn missing_schema<'k>(cat: &Catalog, k: &'k str) -> Option<&'k str> {
    explicit(k).filter(|s| !matches!(*s, NOWHERE | "pg_catalog" | "information_schema" | "pg_toast") && if *s == TEMP { !schema_exists(TEMP) } else { !cat.schemas.contains_key(*s) })
}

/// RangeVarGetCreationNamespace(): the key of something to be made
pub fn to_create(cat: &Catalog, path: &Path, name: &str) -> PgResult<String> {
    match explicit(name) {
        Some(s @ ("pg_catalog" | "information_schema" | "pg_toast")) => {
            Err(PgError::new("42501", format!("permission denied to create \"{s}.{}\"", bare(name))).with_detail("System catalog modifications are currently disallowed."))
        }
        // it is made when something gets into it
        Some(s) if s == TEMP || s == path.temp => Ok(own(path, name)),
        Some(s) if is_temp(s) => Err(PgError::new("42P16", "cannot create relations in temporary schemas of other sessions")),
        Some(s) if !cat.schemas.contains_key(s) => Err(no_schema(s)),
        Some(_) => Ok(settle(name).to_string()),
        None if path.plain() => Ok(name.to_string()),
        None => match path.schemas.first() {
            _ if path.explicit_system && path.system == 0 => to_create(cat, path, &qualified("pg_catalog", name)),
            Some(s) => to_create(cat, path, &qualified(s, name)),
            None => Err(PgError::new(code::UNDEFINED_SCHEMA, "no schema has been selected to create in")),
        },
    }
}

/// A name written as text (stringToQualifiedNameList() and
/// makeRangeVarFromNameList()): marked if it has a schema
pub fn from_text(s: &str) -> PgResult<String> {
    let invalid = || PgError::new(code::INVALID_NAME, "invalid name syntax");
    let mut parts = Vec::new();
    let mut it = s.trim().chars().peekable();
    loop {
        while it.next_if(|c| c.is_whitespace()).is_some() {}
        let mut n = String::new();
        if it.next_if_eq(&'"').is_some() {
            loop {
                match it.next().ok_or_else(invalid)? {
                    '"' if it.next_if_eq(&'"').is_some() => n.push('"'),
                    '"' => break,
                    c => n.push(c),
                }
            }
        } else {
            while let Some(c) = it.next_if(|c| *c != '.' && !c.is_whitespace()) {
                n.push(c.to_ascii_lowercase());
            }
        }
        if n.is_empty() {
            return Err(invalid());
        }
        parts.push(n);
        while it.next_if(|c| c.is_whitespace()).is_some() {}
        match it.next() {
            None => break,
            Some('.') => {}
            Some(_) => return Err(invalid()),
        }
    }
    match parts.as_slice() {
        [n] => Ok(n.clone()),
        [s, n] => Ok(qualified(s, n)),
        [_, s, n] => Ok(qualified(s, n)),
        _ => Err(PgError::new(code::SYNTAX_ERROR, format!("improper relation name (too many dotted names): {}", parts.join(".")))),
    }
}

/// The name of a function in a call: "f", "schema.f", or a marked one
pub fn of_call(name: &str) -> (Option<&str>, &str) {
    match split(name) {
        (None, n) => match n.rsplit_once('.') {
            Some((s, f)) if !s.is_empty() => (Some(s), f),
            _ => (None, n),
        },
        k => k,
    }
}

/// A key as the name in a call
pub fn call_name(k: &str) -> String {
    match split(k) {
        (Some(s), n) if s != NOWHERE => format!("{s}.{n}"),
        _ => k.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys() {
        assert_eq!(key("public", "t"), "t");
        let k = key("s", "t");
        assert_eq!((schema_of(&k), bare(&k), dotted(&k)), ("s", "t", "s.t".to_string()));
        assert_eq!(beside(&k, "u"), key("s", "u"));
        assert_eq!(clean(format!("relation \"{k}\" is not {}", qualified("", "x"))), "relation \"t\" is not x");
        assert_eq!(clean("a\u{1d}b".into()), "a\u{1d}b");
        assert_eq!(settle(&qualified("public", "t")), "t");
        assert_eq!(stored(&k), "\"s\".\"t\"");
        assert_eq!(from_text(" \"S\" . T").unwrap(), qualified("S", "t"));
    }

    #[test]
    fn lists() {
        assert_eq!(split_identifiers("\"$user\", Public").unwrap(), ["$user", "public"]);
        assert_eq!(split_identifiers("").unwrap().len(), 0);
        assert_eq!(split_identifiers("\"\"").unwrap(), [""]);
        assert!(split_identifiers("a b").is_none());
        assert!(split_identifiers("a,").is_none());
    }
}
