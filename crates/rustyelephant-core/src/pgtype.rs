//! The types that users make: enums, domains and composite types, and the
//! row types of tables and views (src/backend/catalog/pg_type.c,
//! pg_enum.c, utils/cache/typcache.c).
//!
//! A `DataType` has only the oid of such a type. What is known about it is
//! in a registry that belongs to the catalog: a thread sees that of the
//! statement it runs (`enter`). In statements, and in the texts that
//! definitions are stored as, resolve.rs writes a type as `token()`: its
//! oid. So a type can be renamed without touching what uses it.
//!
//! Portions Copyright (c) 1996-2026, PostgreSQL Global Development Group
//! Portions Copyright (c) 1994, Regents of the University of California

use crate::ast::Expr;
use crate::error::{PgError, PgResult, code};
use crate::names;
use crate::pgcat::{self, PgType, quote_identifier};
use crate::types::{DataType, Datum, RegName, RowDesc};
use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};

/// In front of the oid, in the place of a type's name
pub const MARK: char = '\u{1c}';

/// A type of this oid, in SQL that is not shown to anybody
pub fn token(oid: u32) -> String {
    format!("{MARK}{oid}")
}

/// The types that stored SQL text names
pub fn named_in(sql: &str) -> Vec<u32> {
    let mut v: Vec<u32> = sql.split('\u{1c}').skip(1).filter_map(|s| s[..s.find(|c: char| !c.is_ascii_digit()).unwrap_or(s.len())].parse().ok()).collect();
    v.sort_unstable();
    v.dedup();
    v
}

pub fn token_oid(name: &str) -> Option<u32> {
    name.strip_prefix(MARK)?.parse().ok()
}

// The row types of tables and views have oids made from the relation's.
const ROW: u32 = 0x4000_0000;
const ROW_ARRAY: u32 = 0x6000_0000;
const KIND: u32 = 0xF000_0000;

/// pg_class.reltype
pub fn row_type(rel: u32) -> u32 {
    ROW | rel
}

/// The relation whose row type this is
pub fn relation_of(oid: u32) -> Option<u32> {
    (oid & KIND == ROW).then_some(oid & !KIND)
}

/// A pg_enum row. Stored values have `order` in them, which never changes;
/// `shown` is enumsortorder, which RenumberEnumType() may change
#[derive(Debug, Clone, PartialEq)]
pub struct Label {
    pub oid: u32,
    pub order: f64,
    pub shown: f32,
    pub label: String,
}

/// A CHECK constraint of a domain
#[derive(Debug, Clone, PartialEq)]
pub struct DomainCheck {
    pub name: String,
    pub oid: u32,
    pub expr: Expr,
    pub valid: bool,
    pub comment: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct NotNull {
    pub name: String,
    pub oid: u32,
    pub comment: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Domain {
    pub base: DataType,
    /// 0: that of the base type
    pub collation: u32,
    pub default: Option<Expr>,
    pub not_null: Option<NotNull>,
    pub checks: Vec<DomainCheck>,
}

/// A composite type, or the row type of a table or view
#[derive(Debug, Clone, PartialEq)]
pub struct Composite {
    /// pg_type.typrelid
    pub relid: u32,
    pub desc: RowDesc,
    /// made by CREATE TYPE, not with a table or view
    pub alone: bool,
    /// of a typed table: the type that it is of
    pub of_type: u32,
    /// of a table: the row types of those that it inherits from
    pub parents: Vec<u32>,
    /// comments on the attributes
    pub comments: Vec<(String, String)>,
    /// attributes whose collation is not that of their type
    pub collations: Vec<(String, u32)>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Kind {
    /// CREATE TYPE name
    Shell,
    Enum(Vec<Label>),
    Domain(Domain),
    Base(Box<Base>),
    Composite(Composite),
    Range(Range),
    /// of this range type; its constructors, without arguments, of a range,
    /// and of an array of them
    Multirange { range: u32, make: [u32; 3] },
}

/// A type with input and output functions, which are those of a built-in
/// type under other names
#[derive(Debug, Clone, PartialEq)]
pub struct Base {
    /// what its values are like
    pub form: DataType,
    /// typinput, typoutput, typreceive, typsend, typmodin, typmodout and
    /// typelem
    pub oids: [u32; 7],
    pub len: i16,
    pub byval: bool,
    pub align: char,
    pub storage: char,
    pub category: char,
    pub preferred: bool,
    pub delim: char,
    pub collation: u32,
    pub default: Option<String>,
}

/// The oids of the domains of information_schema.sql, which are kept like
/// those that users make
const SHIPPED: std::ops::Range<u32> = 13541..13551;

/// Is a type of this oid one of those in `Types`?
pub fn kept(oid: u32) -> bool {
    oid >= pgcat::FIRST_NORMAL_OID || SHIPPED.contains(&oid)
}

fn shipped() -> &'static [Arc<UserType>] {
    static ALL: OnceLock<Vec<Arc<UserType>>> = OnceLock::new();
    ALL.get_or_init(|| {
        let domain = |k: u32, name: &str, base: DataType, default: Option<&str>, check: Option<(&str, &str)>| {
            let expr = |s: &str| crate::parser::parse_expr(s).expect("an expression");
            let checks = check.iter().map(|(name, sql)| DomainCheck { name: name.to_string(), oid: SHIPPED.start + 6 + k, expr: expr(sql), valid: true, comment: None }).collect();
            let kind = Kind::Domain(Domain { base, collation: 0, default: default.map(expr), not_null: None, checks });
            Arc::new(UserType { oid: SHIPPED.start + k, key: names::key("information_schema", name), array_oid: 0, array_name: String::new(), comment: None, kind })
        };
        vec![
            domain(0, "cardinal_number", DataType::Int4, None, Some(("cardinal_number_domain_check", "VALUE >= 0"))),
            domain(1, "character_data", DataType::Varchar(None), None, None),
            domain(2, "sql_identifier", DataType::Name, None, None),
            domain(3, "time_stamp", DataType::TimestampTz(Some(2)), Some("CURRENT_TIMESTAMP(2)"), None),
            domain(4, "yes_or_no", DataType::Varchar(Some(3)), None, Some(("yes_or_no_check", "VALUE IN ('YES', 'NO')"))),
        ]
    })
}

/// A pg_range row
#[derive(Debug, Clone, PartialEq)]
pub struct Range {
    pub subtype: DataType,
    pub multirange: u32,
    pub collation: u32,
    pub opclass: u32,
    /// subtype_diff: a function's oid, or 0
    pub diff: u32,
    /// its constructors, with two and three arguments
    pub make: [u32; 2],
}

/// A pg_type row
#[derive(Debug, Clone, PartialEq)]
pub struct UserType {
    pub oid: u32,
    /// its key (see names.rs)
    pub key: String,
    pub array_oid: u32,
    pub array_name: String,
    pub comment: Option<String>,
    pub kind: Kind,
}

impl UserType {
    pub fn enum_labels(&self) -> &[Label] {
        match &self.kind {
            Kind::Enum(l) => l,
            _ => &[],
        }
    }
    pub fn domain(&self) -> Option<&Domain> {
        match &self.kind {
            Kind::Domain(d) => Some(d),
            _ => None,
        }
    }
    pub fn base(&self) -> Option<&Base> {
        match &self.kind {
            Kind::Base(b) => Some(b),
            _ => None,
        }
    }
    pub fn composite(&self) -> Option<&Composite> {
        match &self.kind {
            Kind::Composite(c) => Some(c),
            _ => None,
        }
    }
    pub fn range(&self) -> Option<&Range> {
        match &self.kind {
            Kind::Range(r) => Some(r),
            _ => None,
        }
    }
    /// The range type that a multirange type belongs to
    pub fn range_of(&self) -> Option<u32> {
        match self.kind {
            Kind::Multirange { range, .. } => Some(range),
            _ => None,
        }
    }
    /// made by CREATE TYPE or CREATE DOMAIN
    pub fn own(&self) -> bool {
        self.composite().is_none_or(|c| c.alone)
    }
    pub fn typtype(&self) -> char {
        match self.kind {
            Kind::Shell => 'p',
            Kind::Enum(_) => 'e',
            Kind::Domain(_) => 'd',
            Kind::Base(_) => 'b',
            Kind::Composite(_) => 'c',
            Kind::Range(_) => 'r',
            Kind::Multirange { .. } => 'm',
        }
    }
    /// getObjectDescription()
    pub fn described(&self) -> String {
        format!("type {}", self.shown())
    }
    pub fn shown(&self) -> String {
        if visible(&self.key) { quote_identifier(names::bare(&self.key)) } else { names::full(&self.key) }
    }
}

/// The types of a catalog
#[derive(Debug, Default, Clone)]
pub struct Types {
    all: HashMap<u32, Arc<UserType>>,
    by_name: HashMap<String, u32>,
    /// from the oid of the array type to that of its elements
    arrays: HashMap<u32, u32>,
    /// from a label's oid to its type
    labels: HashMap<u32, u32>,
    ranges: Vec<u32>,
    /// labels that cannot be used yet
    new_labels: Vec<u32>,
}

impl Types {
    pub fn add(&mut self, t: UserType) {
        self.share(Arc::new(t));
    }
    pub fn share(&mut self, t: Arc<UserType>) {
        if t.array_oid != 0 {
            self.arrays.insert(t.array_oid, t.oid);
            self.by_name.insert(names::beside(&t.key, &t.array_name), t.array_oid);
        }
        self.by_name.insert(t.key.clone(), t.oid);
        for l in t.enum_labels() {
            self.labels.insert(l.oid, t.oid);
        }
        if matches!(t.kind, Kind::Range(_) | Kind::Multirange { .. }) && !self.ranges.contains(&t.oid) {
            self.ranges.push(t.oid);
        }
        self.all.insert(t.oid, t);
    }
    /// The keys of the range and multirange types
    pub fn ranges(&self) -> impl Iterator<Item = &str> {
        self.ranges.iter().filter_map(|o| self.all.get(o)).map(|t| t.key.as_str())
    }
    pub fn has_ranges(&self) -> bool {
        !self.ranges.is_empty()
    }
    pub fn has_enums(&self) -> bool {
        !self.labels.is_empty()
    }
    /// The enum as others see it: this transaction added the other labels
    pub fn mark_new(&mut self, oid: u32, committed: &str) {
        let Some(old) = unpack(committed).and_then(|v| whole(sketch(oid, &v)?, &v).ok()) else { return };
        let Some(t) = self.get(oid).cloned() else { return };
        let new = t.enum_labels().iter().filter(|l| !old.enum_labels().iter().any(|o| o.oid == l.oid));
        self.new_labels.extend(new.map(|l| l.oid));
    }
    pub fn get(&self, oid: u32) -> Option<&Arc<UserType>> {
        self.all.get(&oid)
    }
    /// The oid of the type with this key: an array type's too
    pub fn named(&self, key: &str) -> Option<u32> {
        self.by_name.get(key).copied()
    }
    /// all, in the order of their oids
    pub fn list(&self) -> Vec<&Arc<UserType>> {
        let mut v: Vec<_> = self.all.values().collect();
        v.sort_by_key(|t| t.oid);
        v
    }
}

thread_local! {
    static CURRENT: RefCell<Arc<Types>> = Default::default();
}

/// The types that the running statement can see
pub fn enter(t: Arc<Types>) {
    CURRENT.set(t);
}

pub fn current() -> Arc<Types> {
    CURRENT.with_borrow(|c| c.clone())
}

pub fn get(oid: u32) -> Option<Arc<UserType>> {
    CURRENT.with_borrow(|c| c.get(oid).cloned())
}

/// The label of an enum value, with the oid of its type
pub fn enum_label(oid: u32) -> Option<(u32, String)> {
    CURRENT.with_borrow(|c| {
        let ty = *c.labels.get(&oid)?;
        let l = c.get(ty)?.enum_labels().iter().find(|l| l.oid == oid)?.label.clone();
        Some((ty, l))
    })
}

/// The type of an oid: one of a user's types, or an array of them
pub fn data_type(oid: u32) -> Option<DataType> {
    if let Some(e) = CURRENT.with_borrow(|c| c.arrays.get(&oid).copied()) {
        return Some(DataType::Array(Box::new(data_type(e)?)));
    }
    let Some(t) = get(oid) else {
        // a definition that is read before the tables are
        return match oid & KIND {
            ROW => Some(DataType::Composite(oid)),
            ROW_ARRAY => Some(DataType::Array(Box::new(DataType::Composite(ROW | oid & !KIND)))),
            _ => None,
        };
    };
    Some(match t.kind {
        Kind::Shell => return None,
        Kind::Enum(_) => DataType::Enum(oid),
        Kind::Domain(_) => DataType::Domain(oid),
        Kind::Base(_) => DataType::Base(oid),
        Kind::Composite(_) => DataType::Composite(oid),
        Kind::Range(_) => DataType::Range(oid),
        Kind::Multirange { .. } => DataType::Multirange(oid),
    })
}

pub fn array_oid(oid: u32) -> u32 {
    match (get(oid), oid & KIND) {
        (Some(t), _) => t.array_oid,
        (None, ROW) => ROW_ARRAY | oid & !KIND,
        _ => 0,
    }
}

/// The fields of a composite type
pub fn row_desc(oid: u32) -> Option<RowDesc> {
    get(oid)?.composite().map(|c| c.desc.clone())
}

/// getBaseTypeAndTypmod(): what a domain is over, in the end
pub fn base_type(t: &DataType) -> DataType {
    let mut t = t.clone();
    while let DataType::Domain(oid) = t {
        match get(oid).and_then(|d| d.domain().map(|d| d.base.clone())) {
            Some(b) => t = b,
            None => break,
        }
    }
    t
}

/// The built-in type that the values of a type are like
pub fn form(t: &DataType) -> DataType {
    match base_type(t) {
        DataType::Base(oid) => get(oid).and_then(|t| t.base().map(|b| b.form.clone())).unwrap_or(DataType::Text),
        DataType::Array(e) => DataType::Array(Box::new(form(&e))),
        t => t,
    }
}

/// getBaseType() by oid
pub fn base_oid(oid: u32) -> u32 {
    if !kept(oid) || !matches!(get(oid).map(|t| t.typtype()), Some('d')) { oid } else { base_type(&DataType::Domain(oid)).oid() }
}

/// Does a value of this type have to pass a domain's constraints, itself or
/// a part of it?
pub fn has_domain(t: &DataType) -> bool {
    match t {
        DataType::Domain(_) => true,
        DataType::Array(e) => has_domain(e),
        DataType::Composite(oid) => row_desc(*oid).is_some_and(|d| d.iter().any(|c| has_domain(&c.1))),
        DataType::Range(o) | DataType::Multirange(o) if *o >= pgcat::FIRST_NORMAL_OID => crate::adt::rangetypes::subtype(t).is_some_and(|s| has_domain(&s)),
        _ => false,
    }
}

/// DomainHasConstraints()
pub fn domain_has_constraints(oid: u32) -> bool {
    let Some(t) = get(oid) else { return false };
    match &t.kind {
        Kind::Domain(d) => d.not_null.is_some() || !d.checks.is_empty() || matches!(d.base, DataType::Domain(o) if domain_has_constraints(o)),
        _ => false,
    }
}

/// Does the type have to do with this one?
pub fn mentions(t: &DataType, oid: u32) -> bool {
    match t {
        DataType::Enum(o) | DataType::Domain(o) | DataType::Base(o) | DataType::Composite(o) | DataType::Range(o) | DataType::Multirange(o) => *o == oid,
        DataType::Array(e) => mentions(e, oid),
        _ => false,
    }
}

// ----------------------------------------------------------------------
// Names
// ----------------------------------------------------------------------

/// TypenameGetTypid(): the oid that a name without a schema means along the
/// path; built-in types come where pg_catalog is
pub fn find(types: &Types, path: &names::Path, name: &str) -> Option<u32> {
    let system = pgcat::type_named(name).map(|t| t.oid);
    if path.temp_there && !path.temp_listed && let Some(o) = types.named(&names::key(&path.temp, name)) {
        return Some(o);
    }
    for i in 0..=path.schemas.len() {
        if i == path.system && system.is_some() {
            return system;
        }
        if let Some(o) = path.schemas.get(i).and_then(|s| types.named(&names::key(s, name))) {
            return Some(o);
        }
    }
    None
}

/// TypeIsVisible()
pub fn visible(key: &str) -> bool {
    CURRENT.with_borrow(|c| {
        let me = c.named(key);
        me.is_some() && find(c, &names::path(), names::bare(key)) == me
    })
}

/// The key of a user's type, or of the array type over one
pub fn key_of(oid: u32) -> Option<String> {
    let elem = CURRENT.with_borrow(|c| c.arrays.get(&oid).copied());
    let t = get(elem.unwrap_or(oid))?;
    Some(if elem.is_some() { names::beside(&t.key, &t.array_name) } else { t.key.clone() })
}

/// format_type_be() of a user's type
pub fn format(oid: u32) -> Option<String> {
    if let Some(e) = CURRENT.with_borrow(|c| c.arrays.get(&oid).copied()) {
        return Some(format!("{}[]", format(e)?));
    }
    get(oid).map(|t| t.shown())
}

/// makeArrayTypeName(): an underscore in front, and more until nothing has
/// the name
pub fn array_name(types: &Types, key: &str) -> String {
    let base = names::bare(key);
    for n in 1.. {
        let mut s = "_".repeat(n) + base;
        while s.len() > 63 {
            s.pop();
        }
        if types.named(&names::beside(key, &s)).is_none() {
            return s;
        }
    }
    unreachable!()
}

// ----------------------------------------------------------------------
// pg_type rows for the resolution of operators and functions
// ----------------------------------------------------------------------

/// typalign of a range type, from that of its subtype
fn range_align(t: &UserType) -> char {
    let range = t.range_of().and_then(get);
    let sub = range.as_deref().unwrap_or(t).range().and_then(|r| pgcat::type_row(r.subtype.oid()));
    if sub.is_some_and(|s| s.align == 'd') { 'd' } else { 'i' }
}

/// SearchSysCache(TYPEOID) for a user's type. The rows live as long as the
/// process, like the built-in ones; there is one for each that was asked for
pub fn row(oid: u32) -> Option<&'static PgType> {
    type Rows = HashMap<(u32, String, u32), &'static PgType>;
    static ROWS: OnceLock<Mutex<Rows>> = OnceLock::new();
    let elem = CURRENT.with_borrow(|c| c.arrays.get(&oid).copied());
    let t = get(elem.unwrap_or(oid))?;
    let key = if elem.is_some() { names::beside(&t.key, &t.array_name) } else { t.key.clone() };
    let base = t.domain().map(|d| pgcat::type_row(base_type(&d.base).oid())).unwrap_or_default();
    let mark = (oid, key, base.map_or(t.typtype() as u32, |b| b.oid));
    // (it asks for other rows)
    let align = range_align(&t);
    let mut rows = ROWS.get_or_init(Default::default).lock().unwrap_or_else(|e| e.into_inner());
    if let Some(r) = rows.get(&mark) {
        return Some(r);
    }
    let name: &'static str = Box::leak(names::bare(&mark.1).to_string().into_boxed_str());
    let plain = PgType { oid, name, len: -1, byval: false, typtype: 'b', category: 'A', preferred: false, delim: ',', elem: 0, array: 0, input: "array_in", output: "array_out", align: 'd', storage: 'x', collation: 0 };
    let r = match (elem, &t.kind) {
        (Some(e), _) => {
            let c = match (base, &t.kind) {
                (Some(b), _) => (b.align, b.collation, b.delim),
                (None, Kind::Composite(_)) => ('d', 0, ','),
                (None, Kind::Base(b)) => (b.align, b.collation, b.delim),
                (None, Kind::Range(_) | Kind::Multirange { .. }) => (align, 0, ','),
                _ => ('i', 0, ','),
            };
            PgType { elem: e, align: if c.0 == 'd' { 'd' } else { 'i' }, collation: c.1, delim: c.2, ..plain }
        }
        (None, Kind::Shell) => PgType { len: 4, byval: true, typtype: 'p', category: 'P', input: "shell_in", output: "shell_out", align: 'i', storage: 'p', ..plain },
        (None, Kind::Base(b)) => {
            let name = |oid: u32| pgcat::proc_row(oid).map_or("-", |p| p.name);
            PgType { len: b.len, byval: b.byval, category: b.category, preferred: b.preferred, delim: b.delim, elem: b.oids[6], array: t.array_oid, input: name(b.oids[0]), output: name(b.oids[1]), align: b.align, storage: b.storage, collation: b.collation, ..plain }
        }
        (None, Kind::Enum(_)) => PgType { len: 4, byval: true, typtype: 'e', category: 'E', array: t.array_oid, input: "enum_in", output: "enum_out", align: 'i', storage: 'p', ..plain },
        (None, Kind::Composite(_)) => PgType { typtype: 'c', category: 'C', array: t.array_oid, input: "record_in", output: "record_out", ..plain },
        (None, Kind::Range(_)) => PgType { typtype: 'r', category: 'R', array: t.array_oid, input: "range_in", output: "range_out", align, ..plain },
        (None, Kind::Multirange { .. }) => PgType { typtype: 'm', category: 'R', array: t.array_oid, input: "multirange_in", output: "multirange_out", align, ..plain },
        (None, Kind::Domain(d)) => {
            let b = base?;
            PgType { len: b.len, byval: b.byval, typtype: 'd', category: b.category, delim: b.delim, array: t.array_oid, input: "domain_in", output: b.output, align: b.align, storage: b.storage, collation: if d.collation != 0 { d.collation } else { b.collation }, ..plain }
        }
    };
    let r: &'static PgType = Box::leak(Box::new(r));
    rows.insert(mark, r);
    Some(r)
}

// ----------------------------------------------------------------------
// Values
// ----------------------------------------------------------------------

/// check_safe_enum_use()
pub fn usable(ty: u32, l: &Label) -> PgResult<Datum> {
    if CURRENT.with_borrow(|c| c.new_labels.contains(&l.oid)) {
        return Err(PgError::new("55P04", format!("unsafe use of new value \"{}\" of enum type {}", l.label, pgcat::format_type_be(ty)))
            .with_hint("New enum values must be committed before they can be used."));
    }
    Ok(Datum::Enum(l.oid, l.order))
}

/// enum_in()
pub fn enum_in(oid: u32, s: &str) -> PgResult<Datum> {
    let t = get(oid);
    match t.iter().flat_map(|t| t.enum_labels()).find(|l| l.label == s) {
        Some(l) => usable(oid, l),
        None => Err(PgError::new(code::INVALID_TEXT_REPRESENTATION, format!("invalid input value for enum {}: \"{s}\"", pgcat::format_type_be(oid)))),
    }
}

/// Is it a user's type, or an array of one?
pub fn is_users(t: &DataType) -> bool {
    match t {
        DataType::Enum(_) | DataType::Domain(_) | DataType::Base(_) | DataType::Composite(_) => true,
        DataType::Range(o) | DataType::Multirange(o) => *o >= pgcat::FIRST_NORMAL_OID,
        DataType::Array(e) => is_users(e),
        _ => false,
    }
}

/// May values of the type need settle()?
pub fn unsettled_type(t: &DataType) -> bool {
    is_users(t) || matches!(t, DataType::Record | DataType::Reg(_)) || matches!(t, DataType::Array(e) if unsettled_type(e))
}

/// Before a value leaves the statement: enum values have their labels only
/// while the catalog is known
pub fn settle(d: &mut Datum) {
    match d {
        Datum::Enum(..) => *d = Datum::Text(d.to_text().unwrap_or_default()),
        Datum::Reg(o, RegName::Of(_)) => *d = Datum::Reg(*o, RegName::Shown(d.to_text().unwrap_or_default().into())),
        Datum::Range(r) if r.span.iter().flat_map(bounds).any(unsettled) => {
            let mut v = (**r).clone();
            v.span.iter_mut().for_each(settle_bounds);
            *r = Arc::new(v);
        }
        Datum::Multirange(m) if m.ranges.iter().flat_map(bounds).any(unsettled) => {
            let mut v = (**m).clone();
            v.ranges.iter_mut().for_each(settle_bounds);
            *m = Arc::new(v);
        }
        Datum::Array(a) if a.items.iter().any(unsettled) => {
            let mut v = (**a).clone();
            v.items.iter_mut().for_each(settle);
            *a = Arc::new(v);
        }
        Datum::Record(r) if r.typ != 0 || r.vals.iter().any(unsettled) => {
            let mut v = (**r).clone();
            v = v.anonymous();
            v.vals.iter_mut().for_each(settle);
            *r = Arc::new(v);
        }
        _ => {}
    }
}

type Bounds = (crate::adt::rangetypes::Bound, crate::adt::rangetypes::Bound);

fn bounds((l, u): &Bounds) -> impl Iterator<Item = &Datum> {
    l.val.iter().chain(&u.val)
}

fn settle_bounds((l, u): &mut Bounds) {
    l.val.iter_mut().chain(&mut u.val).for_each(settle);
}

fn unsettled(d: &Datum) -> bool {
    match d {
        Datum::Enum(..) | Datum::Reg(_, RegName::Of(_)) => true,
        Datum::Array(a) => a.items.iter().any(unsettled),
        Datum::Record(r) => r.typ != 0 || r.vals.iter().any(unsettled),
        Datum::Range(r) => r.span.iter().flat_map(bounds).any(unsettled),
        Datum::Multirange(m) => m.ranges.iter().flat_map(bounds).any(unsettled),
        _ => false,
    }
}

// ----------------------------------------------------------------------
// How types are stored
// ----------------------------------------------------------------------

/// The key of a type's row in the catalog, apart from those of relations
pub fn catalog_key(oid: u32) -> String {
    format!("\u{2}{oid}")
}

/// Strings, each behind its length
pub fn pack(items: &[String]) -> String {
    items.iter().map(|s| format!("{}:{s}", s.len())).collect()
}

pub fn unpack(mut s: &str) -> Option<Vec<String>> {
    let mut out = Vec::new();
    while !s.is_empty() {
        let (n, rest) = s.split_once(':')?;
        let n: usize = n.parse().ok()?;
        out.push(rest.get(..n)?.to_string());
        s = &rest[n..];
    }
    Some(out)
}

fn opt(s: &Option<String>) -> String {
    s.as_ref().map_or_else(String::new, |s| format!("={s}"))
}

pub fn save(t: &UserType) -> String {
    let mut v = vec![t.typtype().to_string(), t.key.clone(), t.array_oid.to_string(), t.array_name.clone(), opt(&t.comment)];
    match &t.kind {
        Kind::Shell => {}
        Kind::Enum(l) => {
            for l in l {
                v.extend([l.oid.to_string(), l.order.to_bits().to_string(), l.shown.to_bits().to_string(), l.label.clone()]);
            }
        }
        Kind::Domain(d) => {
            v.push(d.base.stored());
            v.push(opt(&d.default.as_ref().map(|e| e.to_sql())));
            match &d.not_null {
                Some(n) => v.extend([n.name.clone(), n.oid.to_string(), opt(&n.comment)]),
                None => v.extend([String::new(), "0".into(), String::new()]),
            }
            for c in &d.checks {
                v.extend([c.name.clone(), c.oid.to_string(), c.expr.to_sql(), c.valid.to_string(), opt(&c.comment)]);
            }
            // (a constraint has a name)
            if d.collation != 0 {
                v.extend([String::new(), d.collation.to_string(), String::new(), String::new(), String::new()]);
            }
        }
        Kind::Base(b) => {
            v.push(b.form.stored());
            v.extend(b.oids.map(|n| n.to_string()));
            v.extend([b.len.to_string(), b.byval.to_string(), [b.align, b.storage, b.category, b.delim].iter().collect(), b.preferred.to_string(), b.collation.to_string(), opt(&b.default)]);
        }
        Kind::Range(r) => {
            v.push(r.subtype.stored());
            v.extend([r.multirange, r.collation, r.opclass, r.diff, r.make[0], r.make[1]].map(|n| n.to_string()));
        }
        Kind::Multirange { range, make } => v.extend([*range, make[0], make[1], make[2]].map(|n| n.to_string())),
        Kind::Composite(c) => {
            v.push(c.relid.to_string());
            for (n, ty) in c.desc.iter() {
                let comment = c.comments.iter().find(|x| x.0 == *n).map(|x| x.1.clone());
                v.extend([n.clone(), ty.stored(), opt(&comment)]);
            }
            // (an attribute has a name)
            for (n, oid) in &c.collations {
                v.extend([String::new(), oid.to_string(), n.clone()]);
            }
        }
    }
    pack(&v)
}

/// The kind alone: other types may refer to one before it is read whole
fn sketch(oid: u32, v: &[String]) -> Option<UserType> {
    let kind = match v.first()?.as_str() {
        "p" => Kind::Shell,
        "e" => Kind::Enum(vec![]),
        "d" => Kind::Domain(Domain { base: DataType::Text, collation: 0, default: None, not_null: None, checks: vec![] }),
        "b" => Kind::Base(Box::new(Base { form: DataType::from_sql_name(v.get(5)?, None).ok()?, oids: [0; 7], len: -1, byval: false, align: 'i', storage: 'p', category: 'U', preferred: false, delim: ',', collation: 0, default: None })),
        // (what these are of is needed to read values, so it comes at once)
        "r" => Kind::Range(Range { subtype: DataType::Void, multirange: v.get(6)?.parse().ok()?, collation: 0, opclass: 0, diff: 0, make: [0; 2] }),
        "m" => Kind::Multirange { range: v.get(5)?.parse().ok()?, make: [0; 3] },
        "c" => Kind::Composite(Composite { relid: 0, desc: Default::default(), alone: true, of_type: 0, parents: vec![], comments: vec![], collations: vec![] }),
        _ => return None,
    };
    let given = |s: &String| s.strip_prefix('=').map(str::to_string);
    Some(UserType { oid, key: v.get(1)?.clone(), array_oid: v.get(2)?.parse().ok()?, array_name: v.get(3)?.clone(), comment: given(v.get(4)?), kind })
}

fn whole(mut t: UserType, v: &[String]) -> PgResult<UserType> {
    let bad = || PgError::new("XX001", "corrupt definition of a type");
    let given = |s: &String| s.strip_prefix('=').map(str::to_string);
    let num = |s: &String| s.parse::<u32>().map_err(|_| bad());
    let ty = |s: &String| crate::parser::parse_type_name(s)?.resolve();
    let v = &v[5..];
    match &mut t.kind {
        Kind::Shell => {}
        Kind::Enum(l) => {
            for c in v.chunks(4) {
                let [oid, order, shown, label] = c else { return Err(bad()) };
                l.push(Label { oid: num(oid)?, order: f64::from_bits(order.parse().map_err(|_| bad())?), shown: f32::from_bits(num(shown)?), label: label.clone() });
            }
        }
        Kind::Domain(d) => {
            let [base, default, name, oid, comment, checks @ ..] = v else { return Err(bad()) };
            d.base = ty(base)?;
            d.default = given(default).map(|s| crate::parser::parse_expr(&s)).transpose()?;
            d.not_null = (!name.is_empty()).then(|| num(oid)).transpose()?.map(|oid| NotNull { name: name.clone(), oid, comment: given(comment) });
            for c in checks.chunks(5) {
                let [name, oid, expr, valid, comment] = c else { return Err(bad()) };
                if name.is_empty() {
                    d.collation = num(oid)?;
                    continue;
                }
                d.checks.push(DomainCheck { name: name.clone(), oid: num(oid)?, expr: crate::parser::parse_expr(expr)?, valid: valid == "true", comment: given(comment) });
            }
        }
        Kind::Base(b) => {
            let [_, a, c, d, e, f, g, h, len, byval, chars, preferred, collation, default] = v else { return Err(bad()) };
            for (o, s) in b.oids.iter_mut().zip([a, c, d, e, f, g, h]) {
                *o = num(s)?;
            }
            let [align, storage, category, delim] = chars.chars().collect::<Vec<_>>()[..] else { return Err(bad()) };
            (b.len, b.byval, b.preferred, b.collation, b.default) = (len.parse().map_err(|_| bad())?, byval == "true", preferred == "true", num(collation)?, given(default));
            (b.align, b.storage, b.category, b.delim) = (align, storage, category, delim);
        }
        Kind::Range(r) => {
            let [sub, multirange, collation, opclass, diff, two, three] = v else { return Err(bad()) };
            *r = Range { subtype: ty(sub)?, multirange: num(multirange)?, collation: num(collation)?, opclass: num(opclass)?, diff: num(diff)?, make: [num(two)?, num(three)?] };
        }
        Kind::Multirange { make, .. } => {
            let [_, none, one, array] = v else { return Err(bad()) };
            *make = [num(none)?, num(one)?, num(array)?];
        }
        Kind::Composite(k) => {
            let [relid, attrs @ ..] = v else { return Err(bad()) };
            k.relid = num(relid)?;
            let mut desc = Vec::new();
            for c in attrs.chunks(3) {
                let [name, t, comment] = c else { return Err(bad()) };
                if name.is_empty() {
                    k.collations.push((comment.clone(), num(t)?));
                    continue;
                }
                desc.push((name.clone(), ty(t)?));
                k.comments.extend(given(comment).map(|c| (name.clone(), c)));
            }
            k.desc = Arc::new(desc);
        }
    }
    Ok(t)
}

/// The types that the catalog has rows for; the thread sees them from now on
pub fn load(rows: &[(u32, &str)], report: &mut dyn FnMut(u32, &PgError)) -> Types {
    let mut first = Types::default();
    shipped().iter().for_each(|t| first.share(t.clone()));
    let mut read = Vec::new();
    for (oid, text) in rows {
        match unpack(text).and_then(|v| Some((sketch(*oid, &v)?, v))) {
            Some((t, v)) => {
                first.add(t.clone());
                read.push((t, v));
            }
            None => report(*oid, &PgError::new("XX001", "corrupt definition of a type")),
        }
    }
    enter(Arc::new(first));
    let mut types = Types::default();
    shipped().iter().for_each(|t| types.share(t.clone()));
    for (t, v) in read {
        let oid = t.oid;
        match whole(t, &v) {
            Ok(t) => types.add(t),
            Err(e) => report(oid, &e),
        }
    }
    types
}

/// The row type of a table or view
pub fn of_table(t: &crate::catalog::Table) -> UserType {
    let mut new = of_relation(t.oid, &t.name, t.columns.iter().map(|c| (c.name.clone(), c.ty.clone())).collect(), t.columns.iter().map(|c| c.collation).collect());
    if let Kind::Composite(c) = &mut new.kind {
        c.of_type = t.of_type;
        c.parents = t.parents.iter().map(|p| row_type(*p)).collect();
    }
    new
}

/// typeInheritsFrom() and typeIsOfTypedTable(): does a row of one type have
/// all that the other one needs?
pub fn is_row_of(row: u32, ty: u32) -> bool {
    get(row).is_some_and(|t| t.composite().is_some_and(|c| c.of_type != 0 && c.of_type == ty || c.parents.iter().any(|p| *p == ty || is_row_of(*p, ty))))
}

/// attcollation of an attribute of a composite type
pub fn attribute_collation(ty: u32, name: &str, of: &DataType) -> u32 {
    let own = get(ty).and_then(|t| t.composite()?.collations.iter().find(|c| c.0 == name).map(|c| c.1));
    crate::collate::effective(of, own.unwrap_or(0))
}

pub fn of_relation(rel: u32, key: &str, columns: Vec<(String, DataType)>, collations: Vec<u32>) -> UserType {
    let collations = columns.iter().zip(collations).filter(|x| x.1 != 0).map(|(c, o)| (c.0.clone(), o)).collect();
    UserType {
        oid: row_type(rel),
        key: key.to_string(),
        array_oid: ROW_ARRAY | rel,
        array_name: format!("_{}", names::bare(key)),
        comment: None,
        kind: Kind::Composite(Composite { relid: rel, desc: Arc::new(columns), alone: false, of_type: 0, parents: vec![], comments: vec![], collations }),
    }
}
