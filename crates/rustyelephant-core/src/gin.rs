//! GIN indexes, for arrays, jsonb and tsvector: a port of the support functions in
//! src/backend/access/gin/ginarrayproc.c and src/backend/utils/adt/
//! jsonb_gin.c and tsginidx.c (PostgreSQL 19.0), and a search after
//! ginget.c.
//!
//! An index has an entry for each key of each row, in an ordered tree like
//! those of all other indexes, so that transactions, recovery and
//! checkpoints need nothing of their own:
//!
//!   column and category | key | primary key of the row
//!
//! There are no posting lists and no pending list: the entries of a key are
//! next to each other, and an insert puts them where they belong at once. A
//! row without keys, or with NULL, has an entry that says so (GinNullCategory).
//!
//! Portions Copyright (c) 1996-2026, PostgreSQL Global Development Group
//! Portions Copyright (c) 1994, Regents of the University of California

use crate::adt::arrays::ArrayOp;
use crate::adt::hashfn;
use crate::adt::json::{Jb, JsonOp};
use crate::adt::jsonpath::{Item, JsonPath, Kind, Op};
use crate::adt::jsonpath_exec::PathOp;
use crate::adt::tsquery::{self, TsQuery};
use crate::adt::tsvector::VectorOp;
use crate::catalog::IndexMore;
use crate::error::PgResult;
use crate::gist::{Search, Strategy};
use crate::plan::{BExpr, CmpOp, ScalarFunc};
use crate::storage::codec::{Key, cmp_keys};
use crate::storage::{KeyRange, Storage, Txn};
use crate::types::{DataType, Datum};
use std::cmp::Ordering;

/// The operator classes
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Class {
    Array,
    Jsonb,
    JsonbPath,
    Text,
    /// one of a BRIN index
    Brin(crate::brin::Kind),
}

// GinNullCategory
const NORMAL: i16 = 0;
const NULL_KEY: i16 = 1;
const EMPTY_ITEM: i16 = 2;
const NULL_ITEM: i16 = 3;

// the strategies of array_ops
const OVERLAP: u8 = 1;
const CONTAINS: u8 = 2;
const CONTAINED: u8 = 3;
const EQUAL: u8 = 4;
// those of jsonb_ops and jsonb_path_ops
const JSON_CONTAINS: u8 = 7;
const EXISTS: u8 = 9;
const EXISTS_ANY: u8 = 10;
const EXISTS_ALL: u8 = 11;
const PATH_EXISTS: u8 = 15;
const PATH_MATCH: u8 = 16;
// that of tsvector_ops
const TEXT_MATCH: u8 = 21;

/// How many columns of an entry are before the primary key
const PREFIX: usize = 2;

/// The operator class of a column, by its type and the name of the class
pub fn class_of(more: Option<&IndexMore>, column: usize, ty: &DataType) -> Class {
    let named = more.and_then(|m| m.options.get(column)?.opclass.as_deref());
    match crate::pgtype::base_type(ty) {
        DataType::Jsonb if named.is_some_and(|n| crate::names::bare(n) == "jsonb_path_ops") => Class::JsonbPath,
        DataType::Jsonb => Class::Jsonb,
        DataType::TsVector => Class::Text,
        _ => Class::Array,
    }
}

/// The type of the keys of a column
pub fn key_type(more: Option<&IndexMore>, column: usize, ty: &DataType) -> DataType {
    match class_of(more, column, ty) {
        Class::Array => crate::pgtype::base_type(ty).elem_type().unwrap_or(DataType::Text),
        Class::Jsonb | Class::Text => DataType::Text,
        Class::JsonbPath => DataType::Int4,
        Class::Brin(_) => ty.clone(),
    }
}

impl Class {
    /// About how many keys a value of this width has: that of jsonb_ops has
    /// one for a name and one for its value
    pub fn keys_of(self, width: f64) -> f64 {
        // (a word, its WordEntry and its positions)
        ((width - 20.0) / if matches!(self, Class::JsonbPath | Class::Text) { 16.0 } else { 8.0 }).max(1.0)
    }

    fn has(self, strategy: u8) -> bool {
        match self {
            Class::Array => strategy <= EQUAL,
            Class::Jsonb => (JSON_CONTAINS..=PATH_MATCH).contains(&strategy),
            Class::Text => strategy == TEXT_MATCH,
            Class::Brin(_) => false,
            Class::JsonbPath => matches!(strategy, JSON_CONTAINS | PATH_EXISTS | PATH_MATCH),
        }
    }
}

// ----------------------------------------------------------------------
// The planner's side
// ----------------------------------------------------------------------

/// match_clause_to_indexcol(): the condition as one on the key, the value,
/// and is the key on the left?
pub fn clause<'a>(c: &'a BExpr, key: &BExpr, is_steady: &dyn Fn(&BExpr) -> bool) -> Option<(Strategy, &'a BExpr, bool)> {
    use crate::optimizer::is_key;
    let (left, right, n, commuted) = match c {
        BExpr::Cmp { op: CmpOp::Eq, left, right } => (&**left, &**right, EQUAL, EQUAL),
        BExpr::Func { func, args, .. } => {
            let [left, right] = args.as_slice() else { return None };
            let (n, commuted) = match func {
                ScalarFunc::Array(ArrayOp::Overlap) => (OVERLAP, OVERLAP),
                ScalarFunc::Array(ArrayOp::Contains) => (CONTAINS, CONTAINED),
                ScalarFunc::Array(ArrayOp::Contained) => (CONTAINED, CONTAINS),
                ScalarFunc::Json(JsonOp::Contains) => (JSON_CONTAINS, 0),
                ScalarFunc::Json(JsonOp::Contained) => (0, JSON_CONTAINS),
                ScalarFunc::Json(JsonOp::Exists) => (EXISTS, 0),
                ScalarFunc::Json(JsonOp::ExistsAny) => (EXISTS_ANY, 0),
                ScalarFunc::Json(JsonOp::ExistsAll) => (EXISTS_ALL, 0),
                ScalarFunc::JsonPath(PathOp::Exists { tz: false }) => (PATH_EXISTS, 0),
                ScalarFunc::JsonPath(PathOp::Match { tz: false }) => (PATH_MATCH, 0),
                ScalarFunc::TsVector(VectorOp::MatchVq) => (TEXT_MATCH, 0),
                ScalarFunc::TsVector(VectorOp::MatchQv) => (0, TEXT_MATCH),
                _ => return None,
            };
            (left, right, n, commuted)
        }
        _ => return None,
    };
    if n != 0 && is_key(left, key) && is_steady(right) {
        return Some((Strategy::Gin(n), right, true));
    }
    (commuted != 0 && is_key(right, key) && is_steady(left)).then_some((Strategy::Gin(commuted), left, false))
}

/// The same, if the operator is one of the class
pub fn searchable(class: Class, s: Strategy) -> bool {
    if let Class::Brin(k) = class {
        return k.searchable(s);
    }
    matches!(s, Strategy::Gin(n) if class.has(n))
}

/// What gincost_pattern() counts
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Counts {
    pub entries: f64,
    /// those that are the beginning of a key
    pub partial: f64,
    /// all entries of the column are needed
    pub full: bool,
    pub impossible: bool,
}

pub fn counts(class: Class, s: Strategy, value: Option<&Datum>) -> Counts {
    let (Strategy::Gin(n), Some(v)) = (s, value) else { return Counts { entries: 1.0, ..Counts::default() } };
    fn leaves(q: &Query) -> f64 {
        match q {
            Query::Key(..) | Query::Prefix(_) => 1.0,
            Query::And(v) | Query::Or(v) => v.iter().map(leaves).sum(),
            Query::All => 0.0,
        }
    }
    let q = query(class, n, v);
    let mut c = Counts { entries: leaves(&q), partial: 0.0, full: q == Query::All, impossible: q == Query::Or(vec![]) };
    if let (Class::Text, Datum::TsQuery(t)) = (class, v) {
        // (all words of a query are looked for)
        let words = || t.items.iter().filter_map(|i| if let tsquery::Item::Val(v) = i { Some(v) } else { None });
        c.entries = words().count() as f64;
        c.partial = words().filter(|v| v.prefix).count() as f64 * 100.0;
    }
    c
}

/// The same by the name of the operator
pub fn counts_of(class: Class, operator: &str, value: Option<&Datum>) -> Counts {
    let n = match (operator, class) {
        ("&&", _) => OVERLAP,
        ("@>", Class::Array) => CONTAINS,
        ("<@", _) => CONTAINED,
        ("=", _) => EQUAL,
        ("@>", _) => JSON_CONTAINS,
        ("?", _) => EXISTS,
        ("?|", _) => EXISTS_ANY,
        ("?&", _) => EXISTS_ALL,
        ("@?", _) => PATH_EXISTS,
        (_, Class::Text) => TEXT_MATCH,
        _ => PATH_MATCH,
    };
    counts(class, Strategy::Gin(n), value)
}

/// How many keys a search for all these conditions looks for, and how many
/// it finds by their beginning. None: nothing can match; Some(None): it reads
/// the whole index
pub fn sought(all: &[(usize, Counts)]) -> Option<Option<(f64, f64)>> {
    if all.iter().any(|c| c.1.impossible) {
        return None;
    }
    let normal = |k: usize| all.iter().any(|c| c.0 == k && !c.1.full);
    let whole = all.is_empty() || all.iter().any(|c| !normal(c.0));
    Some((!whole).then(|| all.iter().fold((0.0, 0.0), |s, c| (s.0 + c.1.entries, s.1 + c.1.partial))))
}

// ----------------------------------------------------------------------
// extractValue
// ----------------------------------------------------------------------

/// The entries of a row: the values of the index's columns, and the row's
/// primary key. Each only once, and in the order of the tree
pub fn entries(classes: &[Class], values: &[Datum], pk: &[Datum]) -> Vec<Key> {
    let mut out: Vec<Key> = Vec::new();
    for (column, (class, v)) in classes.iter().zip(values).enumerate() {
        let mut put = |category: i16, key: Datum| {
            let mut e = Vec::with_capacity(PREFIX + pk.len());
            e.push(tag(column, category));
            e.push(key);
            e.extend_from_slice(pk);
            out.push(e);
        };
        if v.is_null() {
            put(NULL_ITEM, Datum::Null);
            continue;
        }
        let keys = keys(*class, v);
        if keys.is_empty() {
            put(EMPTY_ITEM, Datum::Null);
        }
        for k in keys {
            put(if k.is_null() { NULL_KEY } else { NORMAL }, k);
        }
    }
    out.sort_by(|a, b| cmp_keys(a, b));
    out.dedup_by(|a, b| cmp_keys(a, b).is_eq());
    out
}

fn tag(column: usize, category: i16) -> Datum {
    Datum::Int2(column as i16 * 4 + category)
}

/// ginarrayextract(), gin_extract_jsonb() and gin_extract_jsonb_path()
fn keys(class: Class, v: &Datum) -> Vec<Datum> {
    match (class, v) {
        (Class::Array, Datum::Array(a)) => a.items.clone(),
        (Class::Jsonb, Datum::Jsonb(j)) => {
            let mut out = vec![];
            json_keys(&rooted(j), &mut out);
            out
        }
        (Class::JsonbPath, Datum::Jsonb(j)) => {
            let mut out = vec![];
            path_hashes(&rooted(j), 0, &mut out);
            out
        }
        // gin_extract_tsvector()
        (Class::Text, Datum::TsVector(v)) => v.iter().map(|w| Datum::Text(w.0.to_string())).collect(),
        _ => vec![],
    }
}

/// (a scalar is stored as an array of one)
fn rooted(j: &Jb) -> std::borrow::Cow<'_, Jb> {
    use std::borrow::Cow;
    if matches!(j, Jb::Arr(_) | Jb::Obj(_)) { Cow::Borrowed(j) } else { Cow::Owned(Jb::Arr(vec![j.clone()])) }
}

fn json_keys(j: &Jb, out: &mut Vec<Datum>) {
    match j {
        Jb::Arr(v) => {
            for x in v {
                match x {
                    Jb::Arr(_) | Jb::Obj(_) => json_keys(x, out),
                    // string array elements are keys, see jsonb.h
                    x => out.push(scalar_key(x, true)),
                }
            }
        }
        Jb::Obj(v) => {
            for (k, x) in v {
                out.push(text_key(KEY, k));
                match x {
                    Jb::Arr(_) | Jb::Obj(_) => json_keys(x, out),
                    x => out.push(scalar_key(x, false)),
                }
            }
        }
        _ => {}
    }
}

// JGINFLAG_*
const KEY: u8 = 1;
const NULL: u8 = 2;
const BOOL: u8 = 3;
const NUM: u8 = 4;
const STR: u8 = 5;
const HASHED: u8 = 0x10;

/// make_text_key(): a long text goes by its hash value
fn text_key(flag: u8, s: &str) -> Datum {
    let mut k = String::with_capacity(s.len().min(125) + 1);
    if s.len() > 125 {
        k.push(char::from(flag | HASHED));
        k.push_str(&format!("{:08x}", hashfn::hash_bytes(s.as_bytes())));
    } else {
        k.push(char::from(flag));
        k.push_str(s);
    }
    Datum::Text(k)
}

/// make_scalar_key(); `key`: a string is a key
fn scalar_key(j: &Jb, key: bool) -> Datum {
    match j {
        Jb::Bool(b) => text_key(BOOL, if *b { "t" } else { "f" }),
        Jb::Num(n) => {
            // numeric_normalize()
            let s = n.to_string();
            text_key(NUM, if s.contains('.') { s.trim_end_matches('0').trim_end_matches('.') } else { &s })
        }
        Jb::Str(s) => text_key(if key { KEY } else { STR }, s),
        _ => text_key(NULL, ""),
    }
}

/// JsonbHashScalarValue()
fn mix(hash: u32, j: &Jb) -> u32 {
    let h = match j {
        Jb::Str(s) => hashfn::hash_bytes(s.as_bytes()),
        Jb::Num(n) => hashfn::hash_extended(&Datum::Numeric(n.clone()), &DataType::Numeric(None), 0) as u32,
        Jb::Bool(b) => if *b { 2 } else { 4 },
        _ => 1,
    };
    hash.rotate_left(1) ^ h
}

fn path_hashes(j: &Jb, hash: u32, out: &mut Vec<Datum>) {
    let mut one = |x: &Jb, hash: u32| match x {
        Jb::Arr(_) | Jb::Obj(_) => path_hashes(x, hash, out),
        x => out.push(Datum::Int4(mix(hash, x) as i32)),
    };
    match j {
        Jb::Arr(v) => v.iter().for_each(|x| one(x, hash)),
        Jb::Obj(v) => v.iter().for_each(|(k, x)| one(x, mix_key(hash, k))),
        _ => {}
    }
}

fn mix_key(hash: u32, k: &str) -> u32 {
    hash.rotate_left(1) ^ hashfn::hash_bytes(k.as_bytes())
}

// ----------------------------------------------------------------------
// extractQuery and consistent
// ----------------------------------------------------------------------

/// Which rows can match: those that have the keys. Only for && and @> of
/// arrays is that the whole condition; so it is always checked again
#[derive(Debug, Clone, PartialEq)]
enum Query {
    Key(i16, Datum),
    /// the keys that begin like this
    Prefix(String),
    And(Vec<Query>),
    /// none: nothing matches
    Or(Vec<Query>),
    /// every value but NULL (GIN_SEARCH_MODE_ALL)
    All,
}

fn all_of(keys: Vec<Datum>) -> Query {
    if keys.is_empty() { Query::All } else { Query::And(keys.into_iter().map(|k| Query::Key(NORMAL, k)).collect()) }
}

/// gin_extract_tsquery() with gin_tsquery_triconsistent(): positions and
/// weights are checked with the row, and so is what must not be there
fn text_query(q: &TsQuery, at: usize) -> Query {
    use tsquery::Item;
    let (oper, left) = match &q.items[at] {
        Item::Val(v) if v.prefix => return Query::Prefix(v.word.clone()),
        Item::Val(v) => return Query::Key(NORMAL, Datum::Text(v.word.clone())),
        Item::Op { oper, left, .. } => (*oper, at + *left as usize),
        Item::Stop => return Query::Or(vec![]),
    };
    if oper == Item::NOT || crate::stack::check_stack_depth().is_err() {
        return Query::All;
    }
    let both = [text_query(q, left), text_query(q, at + 1)];
    let all = both.contains(&Query::All);
    if oper == Item::OR {
        return if all { Query::All } else { Query::Or(both.into()) };
    }
    let mut both: Vec<Query> = both.into_iter().filter(|q| *q != Query::All).collect();
    match both.len() {
        0 => Query::All,
        1 => both.remove(0),
        _ => Query::And(both),
    }
}

/// ginqueryarrayextract() with ginarrayconsistent(), and the same of jsonb
fn query(class: Class, strategy: u8, v: &Datum) -> Query {
    let key = |k: Datum| Query::Key(if k.is_null() { NULL_KEY } else { NORMAL }, k);
    let empty = || Query::Key(EMPTY_ITEM, Datum::Null);
    match strategy {
        OVERLAP => Query::Or(keys(class, v).into_iter().filter(|k| !k.is_null()).map(key).collect()),
        CONTAINS => {
            let k = keys(class, v);
            // (nothing contains a NULL)
            if k.iter().any(Datum::is_null) { Query::Or(vec![]) } else { all_of(k) }
        }
        CONTAINED => Query::Or(keys(class, v).into_iter().map(key).chain([empty()]).collect()),
        EQUAL => {
            let k = keys(class, v);
            if k.is_empty() { empty() } else { Query::And(k.into_iter().map(key).collect()) }
        }
        JSON_CONTAINS => all_of(keys(class, v)),
        TEXT_MATCH => match v {
            Datum::TsQuery(q) if !q.items.is_empty() => text_query(q, 0),
            _ => Query::Or(vec![]),
        },
        EXISTS => Query::Key(NORMAL, text_key(KEY, &v.to_text().unwrap_or_default())),
        EXISTS_ANY | EXISTS_ALL => {
            let texts = if let Datum::Array(a) = v { a.items.iter().filter_map(Datum::to_text).map(|s| text_key(KEY, &s)).collect() } else { vec![] };
            if strategy == EXISTS_ALL { all_of(texts) } else { Query::Or(texts.into_iter().map(|k| Query::Key(NORMAL, k)).collect()) }
        }
        _ => {
            let Datum::JsonPath(p) = v else { return Query::All };
            let c = Paths { hashes: class == Class::JsonbPath, lax: p.lax };
            c.query(p, strategy == PATH_EXISTS).unwrap_or(Query::All)
        }
    }
}

/// JsonPathGinContext
struct Paths {
    /// jsonb_path_ops
    hashes: bool,
    lax: bool,
}

/// JsonPathGinPath, for both classes
#[derive(Clone, Default)]
struct Path {
    hash: u32,
    items: Vec<Step>,
}

#[derive(Clone)]
enum Step {
    Key(String),
    /// [*] and [n]
    Array,
    /// .**
    Any,
    AnyKey,
}

impl Paths {
    /// extract_jsp_query()
    fn query(&self, p: &JsonPath, exists: bool) -> Option<Query> {
        if exists { self.path_expr(Path::default(), &p.expr, None) } else { self.bool_expr(&Path::default(), &p.expr, false) }
    }

    /// add_path_item(): false if the class has nothing for it
    fn add(&self, path: &mut Path, item: &Item) -> bool {
        match &item.kind {
            Kind::Root => *path = Path::default(),
            Kind::Key(k) => {
                path.hash = mix_key(path.hash, k);
                path.items.push(Step::Key(k.clone()));
            }
            Kind::AnyArray | Kind::IndexArray(_) => path.items.push(Step::Array),
            Kind::Any(..) if !self.hashes => path.items.push(Step::Any),
            Kind::AnyKey if !self.hashes => path.items.push(Step::AnyKey),
            _ => return false,
        }
        true
    }

    /// extract_nodes()
    fn nodes(&self, path: &Path, scalar: Option<&Jb>, out: &mut Vec<Query>) {
        let Some(s) = scalar else { return };
        let key = |k| Query::Key(NORMAL, k);
        if self.hashes {
            out.push(key(Datum::Int4(mix(path.hash, s) as i32)));
            return;
        }
        out.extend(path.items.iter().rev().filter_map(|i| if let Step::Key(k) = i { Some(key(text_key(KEY, k))) } else { None }));
        // a string is a key if it is an element of an array
        let element = match (s, path.items.last()) {
            (Jb::Str(_), _) if self.lax => None,
            (Jb::Str(_), None | Some(Step::Array)) => Some(true),
            (Jb::Str(_), Some(Step::Any)) => None,
            _ => Some(false),
        };
        out.push(match element {
            Some(e) => key(scalar_key(s, e)),
            None => Query::Or(vec![key(scalar_key(s, true)), key(scalar_key(s, false))]),
        });
    }

    /// extract_jsp_path_expr(): "path == scalar", or that there is something
    fn path_expr(&self, mut path: Path, item: &Item, scalar: Option<&Jb>) -> Option<Query> {
        let mut found = vec![];
        let mut at = Some(item);
        let whole = loop {
            let Some(i) = at else { break true };
            match &i.kind {
                Kind::Current => {}
                Kind::Filter(f) => found.extend(self.bool_expr(&path, f, false)),
                _ => {
                    if !self.add(&mut path, i) {
                        break false;
                    }
                }
            }
            at = i.next.as_deref();
        };
        if whole {
            self.nodes(&path, scalar, &mut found);
        }
        match found.len() {
            0 | 1 => found.pop(),
            _ => Some(Query::And(found)),
        }
    }

    /// extract_jsp_bool_expr()
    fn bool_expr(&self, path: &Path, item: &Item, not: bool) -> Option<Query> {
        match &item.kind {
            Kind::Binary(op @ (Op::And | Op::Or), l, r) => {
                // De Morgan's laws
                let and = not != (*op == Op::And);
                match (self.bool_expr(path, l, not), self.bool_expr(path, r, not)) {
                    (Some(l), Some(r)) => Some(if and { Query::And(vec![l, r]) } else { Query::Or(vec![l, r]) }),
                    // (the other side is checked with the row)
                    (l, r) if and => l.or(r),
                    _ => None,
                }
            }
            Kind::Not(x) => self.bool_expr(path, x, !not),
            Kind::Exists(x) if !not => self.path_expr(path.clone(), x, None),
            Kind::Binary(Op::Equal, l, r) if !not => {
                let scalar = |i: &Item| match &i.kind {
                    _ if i.next.is_some() => None,
                    Kind::Null => Some(Jb::Null),
                    Kind::Bool(b) => Some(Jb::Bool(*b)),
                    Kind::Numeric(n) => Some(Jb::Num(n.clone())),
                    Kind::String(s) => Some(Jb::Str(s.clone())),
                    _ => None,
                };
                let (s, p) = scalar(l).map(|s| (s, r)).or_else(|| scalar(r).map(|s| (s, l)))?;
                self.path_expr(path.clone(), p, Some(&s))
            }
            _ => None,
        }
    }
}

// ----------------------------------------------------------------------
// The search
// ----------------------------------------------------------------------

struct Reader<'a> {
    storage: &'a Storage,
    txn: &'a Txn,
    tree: u32,
}

/// The entries of one key, as far as they have been read
struct List {
    prefix: Key,
    rows: Vec<Key>,
    /// where to go on
    left: Option<KeyRange>,
}

/// So many times the rows that are known already are read of the entries of
/// another key before each row is looked for there
const MORE: usize = 4;

/// The primary keys of the rows that can meet all conditions, in their
/// order (gingetbitmap())
pub fn search(storage: &Storage, txn: &Txn, tree: u32, classes: &[Class], conds: &[Search]) -> PgResult<Vec<Key>> {
    let r = Reader { storage, txn, tree };
    // the conditions on keys, and the columns that must not be NULL
    let (mut keys, mut others, mut full) = (vec![], vec![], vec![]);
    for s in conds {
        let Strategy::Gin(n) = s.strategy else { continue };
        r.flatten(s.column, query(classes[s.column], n, &s.value), &mut keys, &mut others, &mut full);
    }
    let mut known: Option<Vec<Key>> = r.common(keys)?;
    for q in others {
        known = Some(match known {
            None => r.any(&q)?,
            Some(k) if k.len() < 100 && !q.has_prefix() => r.having(k, &q)?,
            Some(k) => both(k, &r.any(&q)?),
        });
    }
    // (every row has an entry for each column)
    let known = match known {
        Some(k) => k,
        None => {
            let c = full.pop();
            let column = c.unwrap_or(0);
            let last = if c.is_some() { EMPTY_ITEM } else { NULL_ITEM };
            let mut rows = r.read(&KeyRange { lo: Some((vec![tag(column, NORMAL)], true)), hi: Some((vec![tag(column, last)], true)), ..Default::default() })?;
            settle(&mut rows);
            rows
        }
    };
    full.sort();
    full.dedup();
    full.into_iter().try_fold(known, |k, column| {
        let null = vec![tag(column, NULL_ITEM), Datum::Null];
        if k.len() < 100 {
            let mut out = vec![];
            for pk in k {
                if !r.has(&null, &pk)? {
                    out.push(pk);
                }
            }
            return Ok(out);
        }
        let nulls = r.read(&of(&null))?;
        Ok(k.into_iter().filter(|pk| nulls.binary_search_by(|x| cmp_keys(x, pk)).is_err()).collect())
    })
}

fn of(prefix: &Key) -> KeyRange {
    KeyRange { lo: Some((prefix.clone(), true)), hi: Some((prefix.clone(), true)), ..Default::default() }
}

fn settle(rows: &mut Vec<Key>) {
    rows.sort_by(|a, b| cmp_keys(a, b));
    rows.dedup_by(|a, b| cmp_keys(a, b).is_eq());
}

/// What is in both of two ordered lists
fn both(a: Vec<Key>, b: &[Key]) -> Vec<Key> {
    let mut i = 0;
    a.into_iter()
        .filter(|x| {
            while i < b.len() && cmp_keys(&b[i], x) == Ordering::Less {
                i += 1;
            }
            b.get(i).is_some_and(|y| cmp_keys(y, x).is_eq())
        })
        .collect()
}

/// A condition on keys, over the columns
enum Cond {
    Key(Key),
    /// the entries between two keys
    Between(KeyRange),
    And(Vec<Cond>),
    Or(Vec<Cond>),
}

impl Cond {
    fn has_prefix(&self) -> bool {
        match self {
            Cond::Key(_) => false,
            Cond::Between(_) => true,
            Cond::And(v) | Cond::Or(v) => v.iter().any(Cond::has_prefix),
        }
    }
}

/// The entries of a column whose keys begin like this
fn beginning(column: usize, s: &str) -> KeyRange {
    let mut next = s.to_string();
    let after = loop {
        let Some(c) = next.pop() else { break None };
        if let Some(n) = (c as u32 + 1..=char::MAX as u32).find_map(char::from_u32) {
            next.push(n);
            break Some(Datum::Text(next));
        }
    };
    let (hi, inclusive) = match after {
        Some(k) => (vec![tag(column, NORMAL), k], false),
        None => (vec![tag(column, NORMAL)], true),
    };
    KeyRange { lo: Some((vec![tag(column, NORMAL), Datum::Text(s.into())], true)), hi: Some((hi, inclusive)), ..Default::default() }
}

impl Reader<'_> {
    /// All must hold: single keys, other conditions, and columns with any
    /// value
    fn flatten(&self, column: usize, q: Query, keys: &mut Vec<Key>, others: &mut Vec<Cond>, full: &mut Vec<usize>) {
        match q {
            Query::Key(cat, k) => {
                let k = vec![tag(column, cat), k];
                if !keys.iter().any(|x| cmp_keys(x, &k).is_eq()) {
                    keys.push(k);
                }
            }
            Query::And(v) => v.into_iter().for_each(|q| self.flatten(column, q, keys, others, full)),
            Query::All => full.push(column),
            q => others.push(Self::cond(column, q)),
        }
    }

    fn cond(column: usize, q: Query) -> Cond {
        match q {
            Query::Key(cat, k) => Cond::Key(vec![tag(column, cat), k]),
            Query::Prefix(p) => Cond::Between(beginning(column, &p)),
            Query::And(v) => Cond::And(v.into_iter().map(|q| Self::cond(column, q)).collect()),
            Query::Or(v) => Cond::Or(v.into_iter().map(|q| Self::cond(column, q)).collect()),
            // (only ever alone)
            Query::All => Cond::And(vec![]),
        }
    }

    fn read(&self, range: &KeyRange) -> PgResult<Vec<Key>> {
        Ok(self.storage.scan_range(self.txn, self.tree, range)?.into_iter().map(|(mut e, _)| e.split_off(PREFIX)).collect())
    }

    /// Is there an entry of a key for a row?
    fn has(&self, prefix: &Key, pk: &Key) -> PgResult<bool> {
        let e: Key = prefix.iter().chain(pk).cloned().collect();
        Ok(self.storage.get(self.txn, self.tree, &e)?.is_some())
    }

    /// Read on, until there are `n` rows; is that all?
    fn more(&self, l: &mut List, n: usize) -> PgResult<bool> {
        while l.rows.len() < n
            && let Some(r) = l.left.take()
        {
            let (found, last) = self.storage.scan_some(self.txn, self.tree, &r, false, (n - l.rows.len()).clamp(64, 5000), None)?;
            l.rows.extend(found.into_iter().map(|(mut e, _)| e.split_off(PREFIX)));
            l.left = last.map(|k| KeyRange { lo: Some((k, false)), ..of(&l.prefix) });
        }
        Ok(l.left.is_none())
    }

    /// The rows that have all these keys (None: there are no keys). The
    /// lists are read side by side until the shortest ends; then its rows
    /// are looked for in the others, which can be much longer
    fn common(&self, keys: Vec<Key>) -> PgResult<Option<Vec<Key>>> {
        if keys.is_empty() {
            return Ok(None);
        }
        let mut lists: Vec<List> = keys.into_iter().map(|prefix| List { left: Some(of(&prefix)), rows: vec![], prefix }).collect();
        let mut n = if lists.len() == 1 { usize::MAX } else { 64 };
        let first = 'found: loop {
            for (i, l) in lists.iter_mut().enumerate() {
                if self.more(l, n)? {
                    break 'found i;
                }
            }
            n = n.saturating_mul(4);
        };
        let mut rows = lists.swap_remove(first).rows;
        // (what is known of the others says which are short)
        lists.sort_by_key(|l| (l.left.is_some(), l.rows.len()));
        for mut l in lists {
            if rows.is_empty() {
                break;
            }
            rows = if self.more(&mut l, rows.len().saturating_mul(MORE))? {
                both(rows, &l.rows)
            } else {
                // the part that was read, and each row after that
                let end = l.rows.last().cloned().unwrap_or_default();
                let mut out = vec![];
                for pk in rows {
                    let there = if cmp_keys(&pk, &end).is_le() { l.rows.binary_search_by(|x| cmp_keys(x, &pk)).is_ok() } else { self.has(&l.prefix, &pk)? };
                    if there {
                        out.push(pk);
                    }
                }
                out
            };
        }
        Ok(Some(rows))
    }

    /// The rows of a condition
    fn any(&self, c: &Cond) -> PgResult<Vec<Key>> {
        match c {
            Cond::Key(k) => self.read(&of(k)),
            Cond::Between(r) => {
                let mut rows = self.read(r)?;
                settle(&mut rows);
                Ok(rows)
            }
            Cond::Or(v) => {
                let mut all = vec![];
                for c in v {
                    all.extend(self.any(c)?);
                }
                settle(&mut all);
                Ok(all)
            }
            Cond::And(v) => {
                let (mut keys, mut others) = (vec![], vec![]);
                for c in v {
                    match c {
                        Cond::Key(k) => keys.push(k.clone()),
                        c => others.push(c),
                    }
                }
                let mut rows = self.common(keys)?;
                for c in others {
                    let found = self.any(c)?;
                    rows = Some(match rows {
                        Some(r) => both(r, &found),
                        None => found,
                    });
                }
                Ok(rows.unwrap_or_default())
            }
        }
    }

    /// Those of a few rows that meet a condition
    fn having(&self, rows: Vec<Key>, c: &Cond) -> PgResult<Vec<Key>> {
        fn test(r: &Reader, c: &Cond, pk: &Key) -> PgResult<bool> {
            match c {
                Cond::Key(k) => r.has(k, pk),
                Cond::Between(_) => Ok(r.any(c)?.binary_search_by(|x| cmp_keys(x, pk)).is_ok()),
                Cond::And(v) => {
                    for c in v {
                        if !test(r, c, pk)? {
                            return Ok(false);
                        }
                    }
                    Ok(true)
                }
                Cond::Or(v) => {
                    for c in v {
                        if test(r, c, pk)? {
                            return Ok(true);
                        }
                    }
                    Ok(false)
                }
            }
        }
        let mut out = vec![];
        for pk in rows {
            if test(self, c, &pk)? {
                out.push(pk);
            }
        }
        Ok(out)
    }
}

/// The entries that are only in the first of two ordered lists
pub fn without<'a>(a: &'a [Key], b: &[Key]) -> Vec<&'a Key> {
    a.iter().filter(|e| b.binary_search_by(|x| cmp_keys(x, e)).is_err()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn json(s: &str) -> Datum {
        crate::types::datum_from_text(s, &DataType::Jsonb).unwrap()
    }

    #[test]
    fn keys_of_rows() {
        let one = |c, v: Datum| entries(&[c], &[v], &[Datum::Int4(7)]).into_iter().map(|mut e| (e.remove(0), e.remove(0))).collect::<Vec<_>>();
        let ints = |s| crate::types::datum_from_text(s, &DataType::Array(Box::new(DataType::Int4))).unwrap();
        assert_eq!(one(Class::Array, ints("{3,1,3,NULL}")), vec![(tag(0, 0), Datum::Int4(1)), (tag(0, 0), Datum::Int4(3)), (tag(0, 1), Datum::Null)]);
        assert_eq!(one(Class::Array, ints("{}")), vec![(tag(0, 2), Datum::Null)]);
        assert_eq!(one(Class::Array, Datum::Null), vec![(tag(0, 3), Datum::Null)]);
        // an element of an array is a key, a value is not, and 1.0 is 1
        let t = |s: &str| (tag(0, 0), Datum::Text(s.into()));
        assert_eq!(one(Class::Jsonb, json(r#"{"a": ["x", 1.0], "b": "x"}"#)), vec![t("\u{1}a"), t("\u{1}b"), t("\u{1}x"), t("\u{4}1"), t("\u{5}x")]);
        // the same value under another key has another hash
        assert_ne!(one(Class::JsonbPath, json(r#"{"a": 1}"#)), one(Class::JsonbPath, json(r#"{"b": 1}"#)));
        assert_eq!(one(Class::JsonbPath, json(r#"{"a": 1}"#)), one(Class::JsonbPath, json(r#"{"a": [1.00]}"#)));
    }

    #[test]
    fn queries() {
        let path = |c, s: &str, n| query(c, n, &crate::adt::jsonpath::jsonpath_in(s).unwrap());
        assert_eq!(path(Class::Jsonb, "$.a > 1", PATH_MATCH), Query::All);
        assert_eq!(path(Class::Jsonb, "$.a == 1 || $.b > 2", PATH_MATCH), Query::All);
        assert!(matches!(path(Class::Jsonb, "$.a == 1 && $.b > 2", PATH_MATCH), Query::And(v) if v.len() == 2));
        assert!(matches!(path(Class::JsonbPath, "$.a[*] ? (@.b == 1 || @.c == 2)", PATH_EXISTS), Query::Or(v) if v.len() == 2));
        assert_eq!(query(Class::Jsonb, JSON_CONTAINS, &json("{}")), Query::All);
    }
}
