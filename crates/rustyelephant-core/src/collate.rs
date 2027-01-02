//! Collations: what there is of them, and a port of
//! src/backend/parser/parse_collate.c (PostgreSQL 19.0), which finds the
//! collation of each expression.
//!
//! Texts are ordered by their bytes in every collation that is supported, so
//! a collation decides only what is a letter, and what its upper and lower
//! case are (LC_CTYPE).
//!
//! PostgreSQL walks over an expression once it is complete. Here its parts
//! are merged while parse_expr.rs transforms them: each call of
//! transform_expr() has a State for what is below it, on a stack.
//!
//! Portions Copyright (c) 1996-2026, PostgreSQL Global Development Group
//! Portions Copyright (c) 1994, Regents of the University of California

use crate::analyze::errpos;
use crate::error::{code, PgError, PgResult};
use crate::names;
use crate::pg_err;
use crate::pgcat;
use crate::types::Datum;
use std::cell::{Cell, RefCell};

/// DEFAULT_COLLATION_OID
pub const DEFAULT: u32 = 100;
/// C_COLLATION_OID
pub const C: u32 = 950;

/// A row of pg_collation, without its name, schema and owner
#[derive(Clone, PartialEq, Debug)]
pub struct Collation {
    /// 'd' (the database's), 'c' (libc), 'b' (builtin) or 'i' (ICU)
    pub provider: char,
    pub deterministic: bool,
    pub encoding: i32,
    pub collate: Option<String>,
    pub ctype: Option<String>,
    pub locale: Option<String>,
    pub rules: Option<String>,
    pub version: Option<String>,
}

/// Those that initdb makes
pub fn builtin() -> impl Iterator<Item = (u32, &'static str, Collation)> {
    let s = |x: &str| (!x.is_empty()).then(|| x.to_string());
    [
        (DEFAULT, "default", 'd', -1, "", ""),
        (811, "pg_c_utf8", 'b', 6, "", "C.UTF-8"),
        (C, "C", 'c', -1, "C", ""),
        (951, "POSIX", 'c', -1, "POSIX", ""),
        (962, "ucs_basic", 'b', 6, "", "C"),
        (963, "unicode", 'i', -1, "", "und"),
        (6411, "pg_unicode_fast", 'b', 6, "", "PG_UNICODE_FAST"),
        // (pg_import_system_collations())
        (12386, "C.utf8", 'c', 6, "C.utf8", ""),
    ]
    .into_iter()
    .map(move |(oid, name, provider, encoding, libc, locale)| {
        let version = s(if provider == 'b' { "1" } else { "" });
        (oid, name, Collation { provider, deterministic: true, encoding, collate: s(libc), ctype: s(libc), locale: s(locale), rules: None, version })
    })
}

/// What decides on letters and their case
#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash, Default)]
pub enum Ctype {
    /// only ASCII has letters
    C,
    /// C.UTF-8 of the C library. The database has it, too
    #[default]
    Libc,
    /// C.UTF-8 of the builtin provider
    Simple,
    /// PG_UNICODE_FAST
    Full,
    /// it could not be determined
    Unknown,
}

impl Collation {
    /// pg_newlocale_from_collation()
    pub fn ctype(&self) -> PgResult<Ctype> {
        match self.provider {
            'i' => pg_err!(code::FEATURE_NOT_SUPPORTED, "ICU is not supported in this build"),
            'b' => Ok(match self.locale.as_deref() {
                Some("C") => Ctype::C,
                Some("PG_UNICODE_FAST") => Ctype::Full,
                _ => Ctype::Simple,
            }),
            'c' => {
                let kind = |n: &Option<String>| {
                    let n = n.as_deref().unwrap_or("");
                    if matches!(n, "C" | "POSIX") {
                        return Ok(Ctype::C);
                    }
                    if matches!(n, "C.UTF-8" | "C.UTF8" | "C.utf8" | "C.utf-8") {
                        return Ok(Ctype::Libc);
                    }
                    Err(PgError::new(code::INVALID_PARAMETER_VALUE, format!("could not create locale \"{n}\": No such file or directory")).with_detail(format!("The operating system could not find any locale data for the locale name \"{n}\".")))
                };
                kind(&self.collate)?;
                kind(&self.ctype)
            }
            _ => Ok(Ctype::default()),
        }
    }

    /// get_collation_actual_version(): C and C.UTF-8 of the C library have
    /// none, since they never change
    pub fn actual_version(&self) -> Option<String> {
        (self.provider == 'b').then(|| "1".to_string())
    }

    pub fn pack(&self) -> Vec<String> {
        let o = |s: &Option<String>| s.as_ref().map_or_else(String::new, |s| format!("={s}"));
        vec![self.provider.to_string(), self.deterministic.to_string(), self.encoding.to_string(), o(&self.collate), o(&self.ctype), o(&self.locale), o(&self.rules), o(&self.version)]
    }

    pub fn unpack(v: &[String]) -> Option<Collation> {
        let [provider, deterministic, encoding, collate, ctype, locale, rules, version] = v else { return None };
        let o = |s: &String| s.strip_prefix('=').map(String::from);
        Some(Collation { provider: provider.chars().next()?, deterministic: deterministic == "true", encoding: encoding.parse().ok()?, collate: o(collate), ctype: o(ctype), locale: o(locale), rules: o(rules), version: o(version) })
    }

    pub fn row(&self, oid: Datum, name: Datum, schema: Datum, owner: Datum) -> Vec<(&'static str, Datum)> {
        let t = |s: &Option<String>| s.clone().map_or(Datum::Null, Datum::Text);
        vec![
            ("oid", oid),
            ("collname", name),
            ("collnamespace", schema),
            ("collowner", owner),
            ("collprovider", Datum::Text(self.provider.to_string())),
            ("collisdeterministic", Datum::Bool(self.deterministic)),
            ("collencoding", Datum::Int4(self.encoding)),
            ("collcollate", t(&self.collate)),
            ("collctype", t(&self.ctype)),
            ("colllocale", t(&self.locale)),
            ("collicurules", t(&self.rules)),
            ("collversion", t(&self.version)),
        ]
    }
}

// ----------------------------------------------------------------------
// Names: in the text of definitions, one that PostgreSQL has built in is
// there by its name, and one that somebody made by its oid, as types are
// ----------------------------------------------------------------------

/// LookupCollation(): the name that is stored for one as written
pub fn lookup(name: &str) -> PgResult<Option<String>> {
    if crate::pgtype::token_oid(name).is_some() {
        return Ok(Some(name.to_string()));
    }
    Ok(crate::tsearch::objects::collation_named(name)?.map(stored))
}

pub fn no_collation(name: &str) -> PgError {
    PgError::new(code::UNDEFINED_OBJECT, format!("collation \"{}\" for encoding \"UTF8\" does not exist", names::dotted(name)))
}

pub fn existing(name: &str) -> PgResult<u32> {
    match lookup(name)? {
        Some(n) => Ok(oid_of(&n)),
        None => Err(no_collation(name)),
    }
}

pub fn stored(oid: u32) -> String {
    match builtin().find(|b| b.0 == oid) {
        Some(b) => b.1.to_string(),
        None => crate::pgtype::token(oid),
    }
}

/// Of a stored name
pub fn oid_of(name: &str) -> u32 {
    crate::pgtype::token_oid(name).or_else(|| builtin().find(|b| b.1 == names::bare(name)).map(|b| b.0)).unwrap_or(0)
}

/// generate_collation_name()
pub fn shown(oid: u32) -> String {
    let key = crate::tsearch::objects::with_collation(oid, |_, key| key.to_string()).unwrap_or_default();
    if crate::tsearch::objects::collation_named(names::bare(&key)).ok().flatten() == Some(oid) { pgcat::quote_identifier(names::bare(&key)) } else { names::full(&key) }
}

/// The name of its schema
pub fn schema(oid: u32) -> String {
    crate::tsearch::objects::with_collation(oid, |_, key| names::schema_of(key).to_string()).unwrap_or_default()
}

/// get_collation_name()
pub fn name(oid: u32) -> String {
    crate::tsearch::objects::with_collation(oid, |_, key| names::bare(key).to_string()).unwrap_or_default()
}

pub fn version_differs(_recorded: &str, _actual: &str) {
    crate::tsearch::notice("collation has version mismatch".to_string())
}

pub fn ctype(oid: u32) -> PgResult<Ctype> {
    match oid {
        0 | DEFAULT => Ok(Ctype::default()),
        C => Ok(Ctype::C),
        _ => crate::tsearch::objects::with_collation(oid, |c, _| c.ctype()).unwrap_or(Ok(Ctype::default())),
    }
}

/// The collation of a column with this type: 0 is the type's
pub fn effective(ty: &crate::types::DataType, own: u32) -> u32 {
    if own != 0 { own } else { of_type(ty.oid()) }
}

/// GetColumnDefCollation(): what a column gets to keep (0: the type's)
pub fn of_column(ty: &crate::types::DataType, c: Option<&crate::ast::Collate>) -> PgResult<u32> {
    let Some(c) = c else { return Ok(0) };
    let oid = existing(&c.name).map_err(|e| errpos(e, c.loc.get()))?;
    match of_type(ty.oid()) {
        0 => Err(errpos(PgError::new(code::DATATYPE_MISMATCH, format!("collations are not supported by type {}", pgcat::format_type_be(ty.oid()))), c.loc.get())),
        t => Ok(if t == oid { 0 } else { oid }),
    }
}

/// " COLLATE ..." for a stored definition
pub fn clause(own: u32) -> String {
    if own == 0 { String::new() } else { format!(" COLLATE {}", names::stored(&stored(own))) }
}

/// What a new column keeps of an expression's collation: that of CREATE
/// TABLE AS and CREATE VIEW
pub fn kept(c: &crate::plan::OutputColumn) -> Option<u32> {
    let (own, ty) = (c.collation.of(&c.ty), of_type(c.ty.oid()));
    match own {
        0 if ty != 0 => None,
        _ => Some(if own == ty { 0 } else { own }),
    }
}

/// The collations of the columns of CREATE TABLE AS and of a materialized
/// view
pub fn of_query(columns: &[crate::plan::OutputColumn], names: &[String]) -> PgResult<Vec<Option<crate::ast::Collate>>> {
    let missing = |i: usize, c: &crate::plan::OutputColumn| {
        PgError::new("42P22", format!("no collation was derived for column \"{}\" with collatable type {}", names.get(i).unwrap_or(&c.name), c.ty.name())).with_hint("Use the COLLATE clause to set the collation explicitly.")
    };
    let clause = |oid: u32| (oid != 0).then(|| crate::ast::Collate { name: stored(oid), loc: crate::ast::Loc::NONE });
    columns.iter().enumerate().map(|(i, c)| kept(c).map(clause).ok_or_else(|| missing(i, c))).collect()
}

/// get_typcollation()
pub fn of_type(ty: u32) -> u32 {
    pgcat::type_row(ty).map_or(0, |r| r.collation)
}

// ----------------------------------------------------------------------
// parse_collate.c
// ----------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug, Default)]
pub enum Strength {
    #[default]
    None,
    Implicit,
    Conflict,
    Explicit,
}

/// assign_collations_context
#[derive(Clone, Copy, Debug, Default)]
pub struct State {
    pub collation: u32,
    pub strength: Strength,
    pub loc: Option<usize>,
    /// of a conflict
    pub collation2: u32,
    pub loc2: Option<usize>,
}

/// (Where it came from is for messages only)
impl PartialEq for State {
    fn eq(&self, o: &State) -> bool {
        (self.collation, self.strength, self.collation2) == (o.collation, o.strength, o.collation2)
    }
}

impl State {
    pub fn implicit(collation: u32, loc: Option<usize>) -> State {
        if collation == 0 { State::default() } else { State { collation, strength: Strength::Implicit, loc, ..State::default() } }
    }

    /// merge_collation_state()
    pub fn merge(&mut self, o: State) -> PgResult<()> {
        if o.strength > self.strength {
            *self = o;
        } else if o.strength == self.strength && o.collation != self.collation {
            match o.strength {
                Strength::Implicit if self.collation == DEFAULT => *self = o,
                Strength::Implicit if o.collation != DEFAULT => {
                    self.strength = Strength::Conflict;
                    (self.collation2, self.loc2) = (o.collation, o.loc);
                }
                Strength::Explicit => {
                    return Err(errpos(PgError::new("42P21", format!("collation mismatch between explicit collations \"{}\" and \"{}\"", name(self.collation), name(o.collation))), o.loc));
                }
                _ => {}
            }
        }
        Ok(())
    }

    /// The error of a conflict, where there has to be a collation
    pub fn settled(&self) -> PgResult<()> {
        if self.strength != Strength::Conflict {
            return Ok(());
        }
        let e = PgError::new("42P21", format!("collation mismatch between implicit collations \"{}\" and \"{}\"", name(self.collation), name(self.collation2)));
        Err(errpos(e.with_hint("You can choose the collation by applying the COLLATE clause to one or both expressions."), self.loc2))
    }

    /// show_sortorder_options(): where it is not that of the type
    pub fn shown(&self, ty: &crate::types::DataType) -> crate::plan::SortCollation {
        let c = self.of(ty);
        crate::plan::SortCollation(if c == of_type(ty.oid()) { 0 } else { c })
    }

    /// The collation that the expression's node would have
    pub fn of(&self, ty: &crate::types::DataType) -> u32 {
        match self.strength {
            Strength::Conflict => 0,
            Strength::None => of_type(ty.oid()),
            _ => self.collation,
        }
    }
}

thread_local! {
    /// of the expressions that are being transformed, the innermost last.
    /// None: what is in it is independent
    static STACK: RefCell<Vec<Option<State>>> = const { RefCell::new(Vec::new()) };
    static LAST: Cell<State> = const { Cell::new(State { collation: 0, strength: Strength::None, loc: None, collation2: 0, loc2: None }) };
}

/// What is below an expression: taken away at the end of it, also by an error
pub struct Level(usize);

fn push(s: Option<State>) -> Level {
    STACK.with_borrow_mut(|v| {
        v.push(s);
        Level(v.len())
    })
}

pub fn enter() -> Level {
    push(Some(State::default()))
}

/// The expressions of a query, or of a list, do not count for each other
pub fn enter_list() -> Level {
    push(None)
}

impl Level {
    /// What came together
    pub fn state(&self) -> State {
        STACK.with_borrow(|s| s.get(self.0 - 1).copied().flatten().unwrap_or_default())
    }

    /// The expression has this, and counts for the one above
    pub fn leave(self, own: State) -> PgResult<()> {
        let at = self.0;
        drop(self);
        LAST.set(own);
        STACK.with_borrow_mut(|s| match at.checked_sub(2).and_then(|i| s.get_mut(i)) {
            Some(Some(above)) => above.merge(own),
            _ => Ok(()),
        })
    }
}

impl Drop for Level {
    fn drop(&mut self) {
        STACK.with_borrow_mut(|s| s.truncate(self.0 - 1));
    }
}

/// assign_expr_collations(): an expression that does not count for the one
/// above
pub fn apart<T>(f: impl FnOnce() -> T) -> T {
    let _level = enter_list();
    f()
}

/// Of the expression that was transformed last
pub fn last() -> State {
    LAST.get()
}

pub fn set_last(s: State) {
    LAST.set(s);
}

/// assign_collations_walker(), for the nodes that are not special: `state`
/// is of what is below
pub fn of_node(state: State, ty: u32, loc: Option<usize>) -> State {
    match of_type(ty) {
        0 => State::default(),
        _ if state.strength > Strength::None => state,
        c => State::implicit(c, loc),
    }
}

// ----------------------------------------------------------------------
// The functions that look at it
// ----------------------------------------------------------------------

thread_local! {
    static CTYPE: Cell<Ctype> = const { Cell::new(Ctype::Libc) };
}

/// PG_GET_COLLATION(), as far as it decides on letters
pub fn current() -> Ctype {
    CTYPE.get()
}

/// Run a function with this as its collation
pub fn with_ctype<T>(c: Ctype, f: impl FnOnce() -> T) -> T {
    struct Back(Ctype);
    impl Drop for Back {
        fn drop(&mut self) {
            CTYPE.set(self.0);
        }
    }
    let _back = Back(CTYPE.replace(c));
    f()
}

/// What a function says if its collation could not be determined, and None if
/// it does not look at it. By its name in pg_proc.prosrc
pub fn needed_for(src: &str) -> Option<&'static str> {
    let like = src.starts_with("text") || src.starts_with("bpchar") || src.starts_with("name");
    Some(match src {
        "lower" => "lower() function",
        "upper" => "upper() function",
        "initcap" => "initcap() function",
        "casefold" => "casefold() function",
        _ if like && (src.ends_with("iclike") || src.ends_with("icnlike")) => "ILIKE",
        _ if like && src.contains("regex") || matches!(src, "similar_escape") || src.starts_with("regexp_") => "regular expression",
        "textlike" | "textnlike" | "bpcharlike" | "bpcharnlike" | "namelike" | "namenlike" => "LIKE",
        "texteq" | "textne" | "text_lt" | "text_le" | "text_gt" | "text_ge" | "bttextcmp" | "bpchareq" | "bpcharne" | "bpcharlt" | "bpcharle" | "bpchargt" | "bpcharge" | "bpcharcmp" | "text_larger" | "text_smaller" | "bpchar_larger" | "bpchar_smaller" => "string comparison",
        _ => return None,
    })
}

/// Does it ask what a letter is?
pub fn by_letters(what: &str) -> bool {
    !matches!(what, "string comparison" | "LIKE")
}

pub fn undetermined(what: &str) -> PgError {
    PgError::new("42P22", format!("could not determine which collation to use for {what}")).with_hint("Use the COLLATE clause to set the collation explicitly.")
}
