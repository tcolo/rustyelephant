//! The objects of text search: pg_ts_parser, pg_ts_template, pg_ts_dict,
//! pg_ts_config and pg_ts_config_map, those that PostgreSQL has built in and
//! those of users (collations, which have a name, a schema and an owner in the
//! same way, are kept with them: see collationcmds.rs), and the caches of src/backend/utils/cache/ts_cache.c.
//!
//! Portions Copyright (c) 1996-2026, PostgreSQL Global Development Group
//! Portions Copyright (c) 1994, Regents of the University of California

use super::dictionary::{Dictionary, Kind as Template};
use super::search::Config;
use crate::acl::{CLASS_COLLATION, CLASS_TSCONFIG, CLASS_TSDICT, CLASS_TSPARSER, CLASS_TSTEMPLATE, Kind};
use crate::analyze::SessionInfo;
use crate::ast::{DefArg, DefElem};
use crate::catalog::Catalog;
use crate::error::{code, PgError, PgResult};
use crate::pg_err;
use crate::names;
use crate::operatorcmds::def_string;
use crate::pgcat::quote_identifier;
use crate::pgtype::{pack, unpack};
use crate::storage::{Storage, Txn, WriteMode, CATALOG_TREE};
use crate::types::Datum;
use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex, OnceLock};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Class {
    Parser,
    Dictionary,
    Template,
    Config,
    Collation,
    Conversion,
}

impl Class {
    pub fn word(self) -> &'static str {
        self.kind().word()
    }

    pub fn kind(self) -> Kind {
        match self {
            Class::Parser => Kind::TsParser,
            Class::Dictionary => Kind::TsDictionary,
            Class::Template => Kind::TsTemplate,
            Class::Config => Kind::TsConfig,
            Class::Collation => Kind::Collation,
            Class::Conversion => Kind::Conversion,
        }
    }

    /// The oid of its catalog
    pub fn oid(self) -> u32 {
        match self {
            Class::Parser => CLASS_TSPARSER,
            Class::Dictionary => CLASS_TSDICT,
            Class::Template => CLASS_TSTEMPLATE,
            Class::Config => CLASS_TSCONFIG,
            Class::Collation => CLASS_COLLATION,
            Class::Conversion => crate::acl::CLASS_CONVERSION,
        }
    }

    pub fn of(oid: u32) -> Option<Class> {
        [Class::Parser, Class::Dictionary, Class::Template, Class::Config, Class::Collation, Class::Conversion].into_iter().find(|c| c.oid() == oid)
    }

    /// Do they belong to a role?
    pub fn owned(self) -> bool {
        matches!(self, Class::Dictionary | Class::Config | Class::Collation | Class::Conversion)
    }

    fn stored(self) -> &'static str {
        match self {
            Class::Parser => "tsparser",
            Class::Dictionary => "tsdict",
            Class::Template => "tstemplate",
            Class::Config => "tsconfig",
            Class::Collation => "collation",
            Class::Conversion => "conversion",
        }
    }
}

/// What is special of each class
#[derive(Clone, PartialEq, Debug)]
pub enum Body {
    /// start, gettoken, end, headline, lextypes
    Parser([u32; 5]),
    Template { init: u32, lexize: u32 },
    Dictionary { template: u32, options: Option<String> },
    /// the parser; the kind of token, the number in its list and the
    /// dictionary, in this order
    Config { parser: u32, map: Vec<(i32, i32, u32)> },
    Collation(crate::collate::Collation),
    /// (between two encodings)
    Conversion { from: i32, to: i32, func: u32, default: bool },
}

#[derive(Clone, PartialEq, Debug)]
pub struct Object {
    pub oid: u32,
    pub key: String,
    pub comment: Option<String>,
    pub body: Body,
}

impl Object {
    pub fn class(&self) -> Class {
        match self.body {
            Body::Parser(_) => Class::Parser,
            Body::Template { .. } => Class::Template,
            Body::Dictionary { .. } => Class::Dictionary,
            Body::Config { .. } => Class::Config,
            Body::Collation(_) => Class::Collation,
            Body::Conversion { .. } => Class::Conversion,
        }
    }
}

/// Those that PostgreSQL has built in
fn builtin() -> &'static Vec<Object> {
    static ALL: OnceLock<Vec<Object>> = OnceLock::new();
    ALL.get_or_init(|| {
        let rows = |s: &'static str| s.lines().map(|l| l.split('\t').collect::<Vec<_>>());
        let n = |s: &str| s.parse::<u32>().unwrap_or(0);
        let object = |r: &[&str], body: Body| Object { oid: n(r[0]), key: names::key("pg_catalog", r[1]), comment: None, body };
        let mut all: Vec<Object> = vec![];
        all.extend(rows(include_str!("../pgcat/rows/pg_ts_parser.tsv")).map(|r| object(&r, Body::Parser([2, 3, 4, 5, 6].map(|i| n(r[i]))))));
        all.extend(rows(include_str!("../pgcat/rows/pg_ts_template.tsv")).map(|r| object(&r, Body::Template { init: n(r[2]), lexize: n(r[3]) })));
        all.extend(rows(include_str!("../pgcat/rows/pg_ts_dict.tsv")).map(|r| object(&r, Body::Dictionary { template: n(r[2]), options: (r[3] != "\\N").then(|| r[3].to_string()) })));
        let mut maps: HashMap<u32, Vec<(i32, i32, u32)>> = HashMap::new();
        for r in rows(include_str!("../pgcat/rows/pg_ts_config_map.tsv")) {
            maps.entry(n(r[0])).or_default().push((n(r[1]) as i32, n(r[2]) as i32, n(r[3])));
        }
        all.extend(rows(include_str!("../pgcat/rows/pg_ts_config.tsv")).map(|r| object(&r, Body::Config { parser: n(r[2]), map: maps.remove(&n(r[0])).unwrap_or_default() })));
        all.extend(crate::collate::builtin().map(|(oid, name, c)| Object { oid, key: names::key("pg_catalog", name), comment: None, body: Body::Collation(c) }));
        let conversion = |r: &[&str]| Body::Conversion { from: n(r[4]) as i32, to: n(r[5]) as i32, func: n(r[6]), default: r[7] == "t" };
        all.extend(rows(include_str!("../pgcat/rows/pg_conversion.tsv")).map(|r| object(&r, conversion(&r))));
        let comments: HashMap<(u32, u32), &str> = rows(include_str!("../pgcat/rows/pg_description.tsv")).map(|r| ((n(r[0]), n(r[1])), r[3])).collect();
        all.iter_mut().for_each(|o| o.comment = comments.get(&(o.oid, o.class().oid())).map(|c| c.to_string()));
        all
    })
}

/// All: a built-in one that was changed is among those of users
pub fn user_and_builtin(user: &[Object]) -> impl Iterator<Item = &Object> {
    user.iter().chain(builtin().iter().filter(|b| !user.iter().any(|u| u.oid == b.oid)))
}

impl Catalog {
    pub fn ts_objects(&self) -> impl Iterator<Item = &Object> {
        user_and_builtin(&self.tsearch)
    }
    pub fn ts_object(&self, class: Class, oid: u32) -> Option<&Object> {
        find(&self.tsearch, oid).filter(|o| o.class() == class)
    }
}

/// Built-in ones and those of users, by oid
fn find(user: &[Object], oid: u32) -> Option<&Object> {
    user.iter().find(|o| o.oid == oid).or_else(|| {
        static BY_OID: LazyLock<HashMap<u32, usize>> = LazyLock::new(|| builtin().iter().enumerate().map(|(i, o)| (o.oid, i)).collect());
        BY_OID.get(&oid).map(|i| &builtin()[*i])
    })
}

// ----------------------------------------------------------------------
// How they are stored
// ----------------------------------------------------------------------

fn catalog_key(oid: u32) -> String {
    format!("\u{6}{oid}")
}

pub fn store(storage: &Storage, txn: &Txn, o: &Object) -> PgResult<()> {
    let mut v = vec![o.key.clone(), o.comment.as_ref().map_or_else(String::new, |c| format!("={c}"))];
    match &o.body {
        Body::Parser(f) => v.extend(f.iter().map(u32::to_string)),
        Body::Template { init, lexize } => v.extend([init, lexize].map(u32::to_string)),
        Body::Dictionary { template, options } => {
            v.push(template.to_string());
            v.extend(options.clone());
        }
        Body::Config { parser, map } => {
            v.push(parser.to_string());
            v.extend(map.iter().map(|m| format!("{} {} {}", m.0, m.1, m.2)));
        }
        Body::Collation(c) => v.extend(c.pack()),
        Body::Conversion { from, to, func, default } => v.extend([from.to_string(), to.to_string(), func.to_string(), default.to_string()]),
    }
    crate::engine::catalog_insert(storage, txn, &catalog_key(o.oid), o.oid, &pack(&v), o.class().stored())
}

pub fn delete(storage: &Storage, txn: &Txn, oid: u32) -> PgResult<()> {
    storage.write(txn, CATALOG_TREE, vec![Datum::Text(catalog_key(oid))], WriteMode::Delete, None)?;
    Ok(())
}

/// Write the new state of one that is there. (A built-in one has no row yet)
pub fn replace(storage: &Storage, txn: &Txn, cat: &Catalog, o: &Object) -> PgResult<()> {
    if cat.tsearch.iter().any(|x| x.oid == o.oid) {
        delete(storage, txn, o.oid)?;
    }
    store(storage, txn, o)
}

pub fn is_ours(kind: &str) -> bool {
    matches!(kind, "tsparser" | "tsdict" | "tstemplate" | "tsconfig" | "collation" | "conversion")
}

/// A row of the catalog tree
pub fn load(oid: u32, kind: &str, text: &str) -> Option<Object> {
    let v = unpack(text)?;
    let n = |i: usize| v.get(i).and_then(|s| s.parse::<u32>().ok());
    let body = match kind {
        "tsparser" => Body::Parser([n(2)?, n(3)?, n(4)?, n(5)?, n(6)?]),
        "tstemplate" => Body::Template { init: n(2)?, lexize: n(3)? },
        "collation" => Body::Collation(crate::collate::Collation::unpack(v.get(2..)?)?),
        "conversion" => Body::Conversion { from: n(2)? as i32, to: n(3)? as i32, func: n(4)?, default: v.get(5)? == "true" },
        "tsdict" => Body::Dictionary { template: n(2)?, options: v.get(3).cloned() },
        _ => {
            let entry = |s: &String| {
                let mut p = s.split(' ');
                Some((p.next()?.parse().ok()?, p.next()?.parse().ok()?, p.next()?.parse().ok()?))
            };
            Body::Config { parser: n(2)?, map: v.get(3..)?.iter().map(entry).collect::<Option<_>>()? }
        }
    };
    Some(Object { oid, key: v.first()?.clone(), comment: v.get(1)?.strip_prefix('=').map(String::from), body })
}

// ----------------------------------------------------------------------
// Finding them by name
// ----------------------------------------------------------------------

/// get_ts_parser_oid() and its relatives
pub fn named<'c>(cat: &'c Catalog, class: Class, name: &str) -> PgResult<Option<&'c Object>> {
    crate::opclasscmds::find(cat.ts_objects().filter(move |o| o.class() == class), |o| &o.key, name)
}

pub fn existing<'c>(cat: &'c Catalog, class: Class, name: &str) -> PgResult<&'c Object> {
    named(cat, class, name)?.ok_or_else(|| {
        let encoding = if class == Class::Collation { " for encoding \"UTF8\"" } else { "" };
        PgError::new(code::UNDEFINED_OBJECT, format!("{} \"{}\"{encoding} does not exist", class.word(), names::dotted(name)))
    })
}

/// A collation by its name, for the session's current catalog
pub fn collation_named(name: &str) -> PgResult<Option<u32>> {
    let user = user();
    Ok(crate::opclasscmds::find(user_and_builtin(&user).filter(|o| o.class() == Class::Collation), |o| &o.key, name)?.map(|o| o.oid))
}

/// A collation, and its name
pub fn with_collation<T>(oid: u32, f: impl FnOnce(&crate::collate::Collation, &str) -> T) -> Option<T> {
    let user = user();
    match find(&user, oid) {
        Some(Object { body: Body::Collation(c), key, .. }) => Some(f(c, key)),
        _ => None,
    }
}

/// TSParserIsVisible() and its relatives
pub fn visible(cat: &Catalog, class: Class, oid: u32) -> Option<bool> {
    let o = cat.ts_object(class, oid)?;
    Some(named(cat, class, names::bare(&o.key)).ok().flatten().is_some_and(|x| x.oid == oid))
}

/// The name, with its schema where the path does not find it
pub fn shown(cat: &Catalog, class: Class, oid: u32) -> Option<String> {
    let o = cat.ts_object(class, oid)?;
    Some(if visible(cat, class, oid)? { quote_identifier(names::bare(&o.key)) } else { names::full(&o.key) })
}

pub fn describe(cat: &Catalog, class: Class, oid: u32) -> Option<String> {
    Some(format!("{} {}", class.word(), shown(cat, class, oid)?))
}

/// regconfigin() and regdictionaryin()
pub fn reg_in(cat: &Catalog, class: Class, s: &str) -> PgResult<u32> {
    existing(cat, class, &names::from_text(s)?).map(|o| o.oid)
}

// ----------------------------------------------------------------------
// Those that are in use
// ----------------------------------------------------------------------

struct Current {
    user: Arc<Vec<Object>>,
    configs: HashMap<u32, Arc<Config>>,
}

thread_local! {
    static CURRENT: RefCell<Current> = RefCell::new(Current { user: Arc::default(), configs: HashMap::new() });
}

/// Those of users, for the session's current catalog
pub fn set_user_objects(o: Arc<Vec<Object>>) {
    CURRENT.with_borrow_mut(|c| {
        if !Arc::ptr_eq(&c.user, &o) {
            *c = Current { user: o, configs: HashMap::new() };
        }
    });
}

pub fn user_objects() -> Arc<Vec<Object>> {
    user()
}

fn user() -> Arc<Vec<Object>> {
    CURRENT.with_borrow(|c| c.user.clone())
}

/// lookup_ts_config_cache()
pub fn config(oid: u32) -> PgResult<Arc<Config>> {
    if let Some(c) = CURRENT.with_borrow(|c| c.configs.get(&oid).cloned()) {
        return Ok(c);
    }
    let user = user();
    let Some(Body::Config { map, .. }) = find(&user, oid).map(|o| &o.body) else {
        return pg_err!(code::INTERNAL_ERROR, "cache lookup failed for text search configuration {oid}");
    };
    let mut lists: Vec<Vec<u32>> = vec![];
    for (token, _, dict) in map {
        let n = (*token).max(0) as usize;
        lists.resize_with(lists.len().max(n + 1), Vec::new);
        lists[n].push(*dict);
    }
    let c = Arc::new(Config { map: lists });
    CURRENT.with_borrow_mut(|x| x.configs.insert(oid, c.clone()));
    Ok(c)
}

/// The dictionaries that were read, by their templates and options. Those
/// of ispell can be large: all sessions share them
type Known = HashMap<(Template, String), Arc<Dictionary>>;
static KNOWN: LazyLock<Mutex<Known>> = LazyLock::new(Mutex::default);

fn known() -> std::sync::MutexGuard<'static, Known> {
    KNOWN.lock().unwrap_or_else(|e| e.into_inner())
}

/// ALTER TEXT SEARCH DICTIONARY: its files are read again
pub fn forget(template: Option<Template>, options: Option<&str>) {
    known().retain(|k, _| Some(k.0) != template || k.1 != options.unwrap_or(""));
}

/// The template that a function belongs to
pub fn template_of(lexize: u32) -> Option<Template> {
    Some(match lexize {
        // dsimple_lexize() and so on
        3726 => Template::Simple,
        3729 => Template::Synonym,
        3732 => Template::Ispell,
        3741 => Template::Thesaurus,
        12388 => Template::Snowball,
        _ => return None,
    })
}

/// Read a dictionary: the call of a template's init method
pub fn build(template: Template, options: &[DefElem]) -> PgResult<Dictionary> {
    Dictionary::new(template, options, &mut |name| {
        let user = user();
        let name = names::from_text(name)?;
        let found = crate::opclasscmds::find(user_and_builtin(&user).filter(|o| o.class() == Class::Dictionary), |o| &o.key, &name)?;
        match found {
            Some(o) => dictionary(o.oid),
            None => pg_err!(code::UNDEFINED_OBJECT, "text search dictionary \"{}\" does not exist", names::dotted(&name)),
        }
    })
}

/// lookup_ts_dictionary_cache()
pub fn dictionary(oid: u32) -> PgResult<Arc<Dictionary>> {
    crate::stack::check_stack_depth()?;
    let user = user();
    let failed = |what: &str, oid: u32| PgError::new(code::INTERNAL_ERROR, format!("cache lookup failed for text search {what} {oid}"));
    let Some(Body::Dictionary { template, options }) = find(&user, oid).map(|o| &o.body) else { return Err(failed("dictionary", oid)) };
    let Some(Body::Template { lexize, .. }) = find(&user, *template).map(|o| &o.body) else { return Err(failed("template", *template)) };
    let template = template_of(*lexize).ok_or_else(|| PgError::new(code::FEATURE_NOT_SUPPORTED, "text search templates with functions of their own are not implemented yet"))?;
    let key = (template, options.clone().unwrap_or_default());
    let known_one = if template == Template::Thesaurus { thesaurus(oid, &user) } else { known().get(&key).cloned() };
    if let Some(d) = known_one {
        return Ok(d);
    }
    let d = Arc::new(build(template, &options.as_deref().map_or_else(|| Ok(vec![]), read_options)?)?);
    // (what a thesaurus calls by name can be another one tomorrow)
    if template != Template::Thesaurus {
        known().insert(key, d.clone());
        return Ok(d);
    }
    THESAURI.with_borrow_mut(|t| {
        if t.0.as_ref().is_none_or(|u| !Arc::ptr_eq(u, &user)) {
            *t = (Some(user.clone()), HashMap::new());
        }
        t.1.insert(oid, d.clone());
    });
    Ok(d)
}

thread_local! {
    static THESAURI: RefCell<(Option<Arc<Vec<Object>>>, HashMap<u32, Arc<Dictionary>>)> = RefCell::default();
}

/// A thesaurus that this session has read for the same catalog
fn thesaurus(oid: u32, user: &Arc<Vec<Object>>) -> Option<Arc<Dictionary>> {
    THESAURI.with_borrow(|t| t.0.as_ref().filter(|u| Arc::ptr_eq(u, user)).and_then(|_| t.1.get(&oid).cloned()))
}

/// getTSCurrentConfig()
pub fn current(cat: &Catalog, session: &SessionInfo) -> PgResult<u32> {
    let name = session.setting("default_text_search_config").unwrap_or_default();
    if name.is_empty() {
        return pg_err!(code::OBJECT_NOT_IN_PREREQUISITE_STATE, "text search configuration isn't set");
    }
    reg_in(cat, Class::Config, &name)
}

// ----------------------------------------------------------------------
// Options as text
// ----------------------------------------------------------------------

/// serialize_deflist()
pub fn write_options(list: &[DefElem]) -> PgResult<String> {
    let mut out = vec![];
    for d in list {
        let v = def_string(d)?;
        let v = if matches!(d.arg, Some(DefArg::Number(_))) {
            v
        } else {
            format!("{}'{}'", if v.contains('\\') { "E" } else { "" }, v.replace('\\', "\\\\").replace('\'', "''"))
        };
        out.push(format!("{} = {v}", quote_identifier(&d.name)));
    }
    Ok(out.join(", "))
}

/// deserialize_deflist() and buildDefItem()
pub fn read_options(s: &str) -> PgResult<Vec<DefElem>> {
    use super::files::is_space;
    let wrong = || PgError::new(code::SYNTAX_ERROR, format!("invalid parameter list format: \"{s}\""));
    let mut out = vec![];
    let mut it = s.chars().peekable();
    /// Up to a quote; a doubled one is part of it
    fn quoted(it: &mut std::iter::Peekable<std::str::Chars>, quote: char, back: bool) -> Option<String> {
        let mut t = String::new();
        loop {
            match it.next()? {
                c if c == quote => {
                    if it.next_if_eq(&quote).is_none() {
                        return Some(t);
                    }
                    t.push(c);
                }
                '\\' if back => {
                    it.next_if_eq(&'\\');
                    t.push('\\');
                }
                c => t.push(c),
            }
        }
    }
    loop {
        while it.next_if(|c| is_space(*c) || *c == ',').is_some() {}
        let Some(c) = it.next() else { return Ok(out) };
        let mut name;
        if c == '"' {
            name = quoted(&mut it, '"', false).ok_or_else(wrong)?;
        } else {
            name = c.to_string();
            while let Some(c) = it.next_if(|c| !is_space(*c) && *c != '=') {
                name.push(c);
            }
        }
        while it.next_if(|c| is_space(*c)).is_some() {}
        if it.next() != Some('=') {
            return Err(wrong());
        }
        while it.next_if(|c| is_space(*c)).is_some() {}
        let arg = match it.next().ok_or_else(wrong)? {
            '\'' => DefArg::String(quoted(&mut it, '\'', true).ok_or_else(wrong)?),
            'E' if it.peek() == Some(&'\'') => {
                it.next();
                DefArg::String(quoted(&mut it, '\'', true).ok_or_else(wrong)?)
            }
            '"' => DefArg::String(quoted(&mut it, '"', false).ok_or_else(wrong)?),
            c => {
                let mut v = c.to_string();
                while let Some(c) = it.next_if(|c| !is_space(*c) && *c != ',') {
                    v.push(c);
                }
                if v.parse::<f64>().is_ok() {
                    DefArg::Number(v)
                } else if v == "true" || v == "false" {
                    DefArg::Word(v)
                } else {
                    DefArg::String(v)
                }
            }
        };
        out.push(DefElem { name, arg: Some(arg) });
    }
}

// ----------------------------------------------------------------------
// The catalogs
// ----------------------------------------------------------------------

impl Object {
    /// What it cannot be without
    pub fn needs(&self) -> Vec<(Class, u32)> {
        let mut v = match &self.body {
            Body::Dictionary { template, .. } => vec![(Class::Template, *template)],
            Body::Config { parser, map } => std::iter::once((Class::Parser, *parser)).chain(map.iter().map(|m| (Class::Dictionary, m.2))).collect(),
            _ => vec![],
        };
        v.sort_by_key(|x| x.1);
        v.dedup();
        v
    }
}

/// The rows of one of the five catalogs
pub fn rows(cat: &Catalog, table: &str, push: &mut dyn FnMut(Vec<(&str, Datum)>)) {
    use crate::types::{RegKind, RegName};
    let mut all: Vec<&Object> = cat.ts_objects().collect();
    all.sort_by_key(|o| o.oid);
    let proc = |o: u32| Datum::Reg(o, RegName::Of(RegKind::Proc));
    let oid = Datum::Oid;
    for o in all {
        let (name, schema) = (Datum::Text(names::bare(&o.key).to_string()), oid(crate::syscat::ns_oid(cat, &o.key)));
        let owner = || oid(if o.oid < crate::pgcat::FIRST_NORMAL_OID { crate::acl::BOOTSTRAP } else { cat.sec.owner(o.class().oid(), o.oid) });
        match (&o.body, table) {
            (Body::Collation(c), "pg_collation") => push(c.row(oid(o.oid), name, schema, owner())),
            (Body::Conversion { from, to, func, default }, "pg_conversion") => push(vec![
                ("oid", oid(o.oid)),
                ("conname", name),
                ("connamespace", schema),
                ("conowner", owner()),
                ("conforencoding", Datum::Int4(*from)),
                ("contoencoding", Datum::Int4(*to)),
                ("conproc", proc(*func)),
                ("condefault", Datum::Bool(*default)),
            ]),
            (Body::Parser(f), "pg_ts_parser") => push(vec![
                ("oid", oid(o.oid)),
                ("prsname", name),
                ("prsnamespace", schema),
                ("prsstart", proc(f[0])),
                ("prstoken", proc(f[1])),
                ("prsend", proc(f[2])),
                ("prsheadline", proc(f[3])),
                ("prslextype", proc(f[4])),
            ]),
            (Body::Template { init, lexize }, "pg_ts_template") => {
                push(vec![("oid", oid(o.oid)), ("tmplname", name), ("tmplnamespace", schema), ("tmplinit", proc(*init)), ("tmpllexize", proc(*lexize))])
            }
            (Body::Dictionary { template, options }, "pg_ts_dict") => push(vec![
                ("oid", oid(o.oid)),
                ("dictname", name),
                ("dictnamespace", schema),
                ("dictowner", owner()),
                ("dicttemplate", oid(*template)),
                ("dictinitoption", options.clone().map_or(Datum::Null, Datum::Text)),
            ]),
            (Body::Config { parser, .. }, "pg_ts_config") => push(vec![("oid", oid(o.oid)), ("cfgname", name), ("cfgnamespace", schema), ("cfgowner", owner()), ("cfgparser", oid(*parser))]),
            (Body::Config { map, .. }, "pg_ts_config_map") => {
                for (token, seq, dict) in map {
                    push(vec![("mapcfg", oid(o.oid)), ("maptokentype", Datum::Int4(*token)), ("mapseqno", Datum::Int4(*seq)), ("mapdict", oid(*dict))]);
                }
            }
            _ => {}
        }
    }
}
