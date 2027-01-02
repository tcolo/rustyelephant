//! The jsonpath executor: src/backend/utils/adt/jsonpath_exec.c
//! (PostgreSQL 19.0).
//!
//! JsonPathExecResult is `Res`: Ok(true) is jperOk, Ok(false) jperNotFound
//! and Err(None) jperError, an error that is not to be thrown. Err(Some(e))
//! is one that PostgreSQL would ereport().
//!
//! Portions Copyright (c) 1996-2026, PostgreSQL Global Development Group
//! Portions Copyright (c) 1994, Regents of the University of California

use std::borrow::Cow;
use std::cell::OnceCell;
use std::cmp::Ordering;
use std::collections::HashMap;
use std::sync::OnceLock;

use super::formatting_dch::{self as dch, DateTime, DateTimeType as T, USECS_PER_DAY, USECS_PER_SEC};
use super::json::{datum, Jb};
use super::jsonpath::{convert_regex_flags, Item, JsonPath, Kind, Method, Op, ANY_LAST};
use super::numutils::{pg_strtoint32, pg_strtoint64};
use crate::datetime::{local_to_tz, session_tz, tz_to_local};
use crate::error::{code, PgError, PgResult};
use crate::numeric::Numeric;
use crate::types::{round_prec, Datum};

const INVALID_DATETIME_ARGUMENT: &str = "22031";
const INVALID_SUBSCRIPT: &str = "22033";
const NON_NUMERIC_ITEM: &str = "22036";
const SINGLETON_REQUIRED: &str = "22038";
const ARRAY_NOT_FOUND: &str = "22039";
const MEMBER_NOT_FOUND: &str = "2203A";
const NUMBER_NOT_FOUND: &str = "2203B";
const OBJECT_NOT_FOUND: &str = "2203C";

/// The SQL functions, without the set-returning one. `tz`: the ..._tz
/// variant, which can compare values with and without a time zone.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum PathOp {
    Exists { tz: bool },
    Match { tz: bool },
    QueryArray { tz: bool },
    QueryFirst { tz: bool },
}

/// JsonbValue: a container is always borrowed
#[derive(Debug, Clone)]
enum Val<'a> {
    J(Cow<'a, Jb>),
    Dt(DateTime),
}

type Res = Result<bool, Option<PgError>>;
type Found<'f, 'a> = Option<&'f mut Vec<Val<'a>>>;
/// JsonPathBool: None is jpbUnknown
type Bool = PgResult<Option<bool>>;

/// The objects that .keyvalue() makes live here as long as the query runs
#[derive(Default)]
struct Arena {
    head: Slot,
}

type Slot = OnceCell<Box<Link>>;

struct Link {
    value: Jb,
    next: Slot,
}

impl Drop for Arena {
    fn drop(&mut self) {
        // not recursive: there can be many
        let mut cur = self.head.take();
        while let Some(mut l) = cur {
            cur = l.next.take();
        }
    }
}

impl<'a> Val<'a> {
    fn own(j: Jb) -> Val<'a> {
        Val::J(Cow::Owned(j))
    }

    fn num(n: i64) -> Val<'a> {
        Val::own(Jb::Num(Numeric::from_i64(n)))
    }

    /// jbvBinary
    fn container(&self) -> Option<&'a Jb> {
        match self {
            Val::J(Cow::Borrowed(j @ (Jb::Arr(_) | Jb::Obj(_)))) => Some(j),
            _ => None,
        }
    }

    fn array(&self) -> Option<&'a Vec<Jb>> {
        match self.container() {
            Some(Jb::Arr(v)) => Some(v),
            _ => None,
        }
    }

    fn scalar(&self) -> Option<&Jb> {
        match self {
            Val::J(j) if j.is_scalar() => Some(j),
            _ => None,
        }
    }

    fn numeric(&self) -> Option<&Numeric> {
        match self.scalar() {
            Some(Jb::Num(n)) => Some(n),
            _ => None,
        }
    }

    fn string(&self) -> Option<&str> {
        match self.scalar() {
            Some(Jb::Str(s)) => Some(s),
            _ => None,
        }
    }

    /// JsonbTypeName()
    fn type_name(&self) -> &'static str {
        match self {
            Val::J(j) => match &**j {
                Jb::Null => "null",
                Jb::Str(_) => "string",
                Jb::Num(_) => "number",
                Jb::Bool(_) => "boolean",
                Jb::Arr(_) => "array",
                Jb::Obj(_) => "object",
            },
            Val::Dt(d) => match d.ty {
                T::Date => "date",
                T::Time => "time without time zone",
                T::TimeTz => "time with time zone",
                T::Timestamp => "timestamp without time zone",
                T::TimestampTz => "timestamp with time zone",
            },
        }
    }

    /// JsonbValueToJsonb()
    fn into_jb(self) -> Jb {
        match self {
            Val::J(j) => j.into_owned(),
            Val::Dt(d) => Jb::Str(encode(&d)),
        }
    }
}

/// JsonEncodeDateTime(): ISO 8601, zones always with minutes
fn encode(d: &DateTime) -> String {
    use crate::adt::datetime::{encode_timezone, DateStyle::Xsd};
    use crate::datetime::{date_out_as, time_out, timestamp_out_as, timetz_out_as};
    let order = Default::default();
    match d.ty {
        T::Date => date_out_as(d.value as i32, Xsd, order),
        T::Time => time_out(d.value),
        T::TimeTz => timetz_out_as(d.value, d.tz, Xsd),
        T::Timestamp => timestamp_out_as(d.value, Xsd, order),
        T::TimestampTz => {
            let s = timestamp_out_as(d.value + d.tz as i64 * USECS_PER_SEC, Xsd, order);
            let zone = encode_timezone(-d.tz, Xsd);
            match s.strip_suffix(" BC") {
                Some(b) => format!("{b}{zone} BC"),
                None => s + &zone,
            }
        }
    }
}

/// Where the containers of a value are in the binary format of jsonb.h,
/// relative to the outermost one (see json_size() in statistics.rs)
fn offsets(j: &Jb, at: usize, map: &mut HashMap<*const Jb, usize>) -> usize {
    match j {
        Jb::Arr(v) => {
            let start = at.next_multiple_of(4);
            map.insert(j, start);
            v.iter().fold(start + 4 + 4 * v.len(), |n, x| offsets(x, n, map))
        }
        Jb::Obj(v) => {
            let start = at.next_multiple_of(4);
            map.insert(j, start);
            let keys: usize = v.iter().map(|(k, _)| k.len()).sum();
            v.iter().fold(start + 4 + 8 * v.len() + keys, |n, (_, x)| offsets(x, n, map))
        }
        j => at + crate::statistics::json_size(j, at),
    }
}

/// JsonPathVariable: the value of one of PASSING
#[derive(Debug, Clone)]
pub enum Var {
    Json(Jb),
    Dt(DateTime),
    /// one that a path cannot have
    Bad(String),
}

impl Var {
    /// JsonItemFromDatum()
    pub fn new(d: Datum, ty: &crate::types::DataType) -> PgResult<Var> {
        use crate::types::DataType as D;
        let dt = |ty, value, tz| Var::Dt(DateTime { ty, value, tz });
        Ok(match (d, ty) {
            (Datum::Null, _) => Var::Json(Jb::Null),
            (Datum::Date(v), _) => dt(T::Date, v as i64, 0),
            (Datum::Time(v), _) => dt(T::Time, v, 0),
            (Datum::TimeTz(v, z), _) => dt(T::TimeTz, v, z),
            (Datum::Timestamp(v), _) => dt(T::Timestamp, v, 0),
            (Datum::TimestampTz(v), _) => dt(T::TimestampTz, v, 0),
            (Datum::Jsonb(j), _) => Var::Json((*j).clone()),
            (Datum::Text(s), D::Json) => Var::Json(super::json::jsonb_in(&s)?),
            (d @ (Datum::Bool(_) | Datum::Int2(_) | Datum::Int4(_) | Datum::Int8(_) | Datum::Float4(_) | Datum::Float8(_) | Datum::Numeric(_)), _) => match super::json::convert(super::json::Conv::Jsonb, &[d], ty)? {
                Datum::Jsonb(j) => Var::Json((*j).clone()),
                _ => Var::Json(Jb::Null),
            },
            (d, ty) if crate::pgcat::parse_coerce::type_category(ty.oid()) == 'S' => Var::Json(Jb::Str(d.to_text().unwrap_or_default())),
            (_, ty) => Var::Bad(crate::pgcat::format_type_be(ty.oid())),
        })
    }
}

/// The variables: the members of an object, or those of PASSING
#[derive(Clone, Copy)]
enum Vars<'a> {
    Object(Option<&'a Jb>),
    List(&'a [(String, Var)]),
}

/// JsonPathExecContext
struct Exec<'a> {
    vars: Vars<'a>,
    root: Val<'a>,
    current: Val<'a>,
    /// baseObject: the container that .keyvalue() ids refer to, and its id
    base: (Option<&'a Jb>, i64),
    last_generated_id: i64,
    /// the size of the innermost array, for LAST
    innermost_size: i64,
    lax: bool,
    ignore_structural: bool,
    throw: bool,
    use_tz: bool,
    tail: &'a Slot,
    offsets: Option<(*const Jb, HashMap<*const Jb, usize>)>,
    warnings: Vec<String>,
}

fn find_key<'a>(members: &'a [(String, Jb)], key: &str) -> Option<&'a Jb> {
    let i = members.binary_search_by(|(k, _)| k.len().cmp(&key.len()).then_with(|| k.as_bytes().cmp(key.as_bytes()))).ok()?;
    Some(&members[i].1)
}

/// numeric_int4_safe()
fn to_int4(n: &Numeric) -> Option<i32> {
    n.to_i64().and_then(|v| i32::try_from(v).ok())
}

/// checkTimezoneIsUsedForCast()
fn check_timezone(use_tz: bool, from: &str, to: &str) -> PgResult<()> {
    if use_tz {
        return Ok(());
    }
    Err(PgError::new(code::FEATURE_NOT_SUPPORTED, format!("cannot convert value from {from} to {to} without time zone usage"))
        .with_hint("Use *_tz() function for time zone support."))
}

fn time_timetz(t: i64) -> DateTime {
    let (value, tz) = crate::datetime::time_timetz(t);
    DateTime { ty: T::TimeTz, value, tz }
}

/// compareDatetime(): None when the types cannot be compared
fn compare_datetime(a: &DateTime, b: &DateTime, use_tz: bool) -> PgResult<Option<Ordering>> {
    let days = |d: &DateTime| d.value as i128 * USECS_PER_DAY as i128;
    let local = |t: i128| match i64::try_from(t) {
        Ok(t) => local_to_tz(t, &session_tz()) as i128,
        Err(_) => t,
    };
    let timetz = |a: &DateTime, b: &DateTime| crate::datetime::timetz_cmp((a.value, a.tz), (b.value, b.tz));
    Ok(Some(match (a.ty, b.ty) {
        (T::Date, T::Date) | (T::Time, T::Time) | (T::Timestamp, T::Timestamp) | (T::TimestampTz, T::TimestampTz) => a.value.cmp(&b.value),
        (T::TimeTz, T::TimeTz) => timetz(a, b),
        (T::Date, T::Timestamp) => days(a).cmp(&(b.value as i128)),
        (T::Date, T::TimestampTz) => {
            check_timezone(use_tz, "date", "timestamptz")?;
            local(days(a)).cmp(&(b.value as i128))
        }
        (T::Timestamp, T::TimestampTz) => {
            check_timezone(use_tz, "timestamp", "timestamptz")?;
            local(a.value as i128).cmp(&(b.value as i128))
        }
        (T::Time, T::TimeTz) => {
            check_timezone(use_tz, "time", "timetz")?;
            timetz(&time_timetz(a.value), b)
        }
        (T::Timestamp, T::Date) | (T::TimestampTz, T::Date | T::Timestamp) | (T::TimeTz, T::Time) => return Ok(compare_datetime(b, a, use_tz)?.map(Ordering::reverse)),
        _ => return Ok(None),
    }))
}

/// compareItems()
fn compare_items(op: Op, a: &Val, b: &Val, use_tz: bool) -> Bool {
    let cmp = match (a, b) {
        (Val::Dt(a), Val::Dt(b)) => match compare_datetime(a, b, use_tz)? {
            Some(c) => c,
            None => return Ok(None),
        },
        (Val::J(x), Val::J(y)) => match (&**x, &**y) {
            (Jb::Null, Jb::Null) => Ordering::Equal,
            // null and anything else are not equal, and in no order
            (Jb::Null, _) | (_, Jb::Null) => return Ok(Some(op == Op::NotEqual)),
            (Jb::Bool(x), Jb::Bool(y)) => x.cmp(y),
            (Jb::Num(x), Jb::Num(y)) => x.cmp(y),
            (Jb::Str(x), Jb::Str(y)) => x.as_bytes().cmp(y.as_bytes()),
            _ => return Ok(None),
        },
        (Val::J(j), _) | (_, Val::J(j)) if matches!(**j, Jb::Null) => return Ok(Some(op == Op::NotEqual)),
        _ => return Ok(None),
    };
    Ok(Some(match op {
        Op::Equal => cmp.is_eq(),
        Op::NotEqual => cmp.is_ne(),
        Op::Less => cmp.is_lt(),
        Op::Greater => cmp.is_gt(),
        Op::LessOrEqual => cmp.is_le(),
        _ => cmp.is_ge(),
    }))
}

/// The templates that .datetime() tries without an argument
fn iso_formats() -> &'static [dch::Format] {
    static FORMATS: OnceLock<Vec<dch::Format>> = OnceLock::new();
    FORMATS.get_or_init(|| {
        [
            "yyyy-mm-dd",
            "HH24:MI:SS.USTZ",
            "HH24:MI:SSTZ",
            "HH24:MI:SS.US",
            "HH24:MI:SS",
            "yyyy-mm-dd HH24:MI:SS.USTZ",
            "yyyy-mm-dd HH24:MI:SSTZ",
            "yyyy-mm-dd\"T\"HH24:MI:SS.USTZ",
            "yyyy-mm-dd\"T\"HH24:MI:SSTZ",
            "yyyy-mm-dd HH24:MI:SS.US",
            "yyyy-mm-dd HH24:MI:SS",
            "yyyy-mm-dd\"T\"HH24:MI:SS.US",
            "yyyy-mm-dd\"T\"HH24:MI:SS",
        ]
        .iter()
        .filter_map(|f| dch::parse_format(f, true).ok())
        .collect()
    })
}

impl<'a> Exec<'a> {
    /// RETURN_ERROR()
    fn fail<X>(&self, state: &'static str, m: impl FnOnce() -> String) -> Result<X, Option<PgError>> {
        Err(self.throw.then(|| PgError::new(state, m())))
    }

    fn alloc(&mut self, value: Jb) -> &'a Jb {
        let link = self.tail.get_or_init(|| Box::new(Link { value, next: Slot::new() }));
        self.tail = &link.next;
        &link.value
    }

    /// executeItem()
    fn item(&mut self, jsp: &Item, jb: &Val<'a>, found: Found<'_, 'a>) -> Res {
        self.item_opt_unwrap(jsp, jb, found, self.lax)
    }

    /// executeNextItem()
    fn next(&mut self, cur: &Item, v: &Val<'a>, found: Found<'_, 'a>) -> Res {
        if let Some(n) = &cur.next {
            return self.item(n, v, found);
        }
        if let Some(f) = found {
            f.push(v.clone());
        }
        Ok(true)
    }

    /// executeItemOptUnwrapTarget()
    fn item_opt_unwrap(&mut self, jsp: &Item, jb: &Val<'a>, mut found: Found<'_, 'a>, unwrap: bool) -> Res {
        // nothing to do but to say that there is an item
        let done = jsp.next.is_none() && found.is_none();
        match &jsp.kind {
            Kind::Null | Kind::Bool(_) | Kind::Numeric(_) | Kind::String(_) => {
                if done {
                    return Ok(true);
                }
                let v = match &jsp.kind {
                    Kind::Bool(b) => Jb::Bool(*b),
                    Kind::Numeric(n) => Jb::Num(n.clone()),
                    Kind::String(s) => Jb::Str(s.clone()),
                    _ => Jb::Null,
                };
                self.next(jsp, &Val::own(v), found)
            }
            Kind::Variable(name) => {
                // getJsonPathVariable()
                let (v, base) = match self.vars {
                    Vars::Object(o @ Some(Jb::Obj(m))) => (find_key(m, name).map(|v| Val::J(Cow::Borrowed(v))), (o, 1)),
                    Vars::Object(_) => (None, (None, 0)),
                    // GetJsonPathVar()
                    Vars::List(l) => match l.iter().position(|v| v.0 == *name) {
                        Some(i) => match &l[i].1 {
                            Var::Json(j) => (Some(Val::J(Cow::Borrowed(j))), (Some(j), if matches!(j, Jb::Null) { 0 } else { i as i64 + 1 })),
                            Var::Dt(d) => (Some(Val::Dt(*d)), (None, i as i64 + 1)),
                            Var::Bad(ty) => return Err(Some(PgError::new(code::INVALID_PARAMETER_VALUE, format!("could not convert value of type {ty} to jsonpath")))),
                        },
                        None => (None, (None, 0)),
                    },
                };
                let Some(v) = v else {
                    return Err(Some(PgError::new(code::UNDEFINED_OBJECT, format!("could not find jsonpath variable \"{name}\""))));
                };
                let base = std::mem::replace(&mut self.base, base);
                let r = self.next(jsp, &v, found);
                self.base = base;
                r
            }
            Kind::Binary(op @ (Op::Add | Op::Sub | Op::Mul | Op::Div | Op::Mod), l, r) => self.binary_arithm(jsp, *op, l, r, jb, found),
            Kind::Binary(..) | Kind::Not(_) | Kind::IsUnknown(_) | Kind::Exists(_) | Kind::LikeRegex { .. } => {
                // appendBoolResult()
                let b = self.bool_item(jsp, jb).map_err(Some)?;
                if done {
                    return Ok(true);
                }
                self.next(jsp, &Val::own(b.map_or(Jb::Null, Jb::Bool)), found)
            }
            Kind::Plus(a) => self.unary_arithm(jsp, false, a, jb, found),
            Kind::Minus(a) => self.unary_arithm(jsp, true, a, jb, found),
            Kind::AnyArray => {
                if jb.array().is_some() {
                    self.unwrap_array(jsp.next.as_deref(), jb, found, self.lax)
                } else if self.lax {
                    self.next(jsp, jb, found)
                } else if !self.ignore_structural {
                    self.fail(ARRAY_NOT_FOUND, || "jsonpath wildcard array accessor can only be applied to an array".into())
                } else {
                    Ok(false)
                }
            }
            Kind::AnyKey => match jb.container() {
                Some(c @ Jb::Obj(_)) => self.any_item(jsp.next.as_deref(), c, found, (1, 1, 1), false, self.lax),
                Some(_) if unwrap => self.unwrap_array(Some(jsp), jb, found, false),
                _ if !self.ignore_structural => self.fail(OBJECT_NOT_FOUND, || "jsonpath wildcard member accessor can only be applied to an object".into()),
                _ => Ok(false),
            },
            Kind::IndexArray(list) => {
                if jb.array().is_none() && !self.lax {
                    if self.ignore_structural {
                        return Ok(false);
                    }
                    return self.fail(ARRAY_NOT_FOUND, || "jsonpath array accessor can only be applied to an array".into());
                }
                let size = jb.array().map_or(1, |v| v.len() as i64);
                let outer = std::mem::replace(&mut self.innermost_size, size);
                let r = self.index_array(jsp, list, jb, found, size);
                self.innermost_size = outer;
                r
            }
            Kind::Any(first, last) => {
                let mut res = false;
                if *first == 0 {
                    let saved = std::mem::replace(&mut self.ignore_structural, true);
                    let r = self.next(jsp, jb, found.as_deref_mut());
                    self.ignore_structural = saved;
                    // an error here does not stop the search below
                    res = match r {
                        Err(Some(e)) => return Err(Some(e)),
                        Err(None) if jb.container().is_none() => return Err(None),
                        Err(None) => false,
                        Ok(r) => r,
                    };
                    if res && found.is_none() {
                        return Ok(true);
                    }
                }
                match jb.container() {
                    Some(c) => self.any_item(jsp.next.as_deref(), c, found, (1, *first, *last), true, self.lax),
                    None => Ok(res),
                }
            }
            Kind::Key(key) => match jb.container() {
                Some(Jb::Obj(m)) => match find_key(m, key) {
                    Some(v) => self.next(jsp, &Val::J(Cow::Borrowed(v)), found),
                    None if !self.ignore_structural => self.fail(MEMBER_NOT_FOUND, || format!("JSON object does not contain key \"{key}\"")),
                    None => Ok(false),
                },
                Some(_) if unwrap => self.unwrap_array(Some(jsp), jb, found, false),
                _ if !self.ignore_structural => self.fail(MEMBER_NOT_FOUND, || "jsonpath member accessor can only be applied to an object".into()),
                _ => Ok(false),
            },
            Kind::Current => {
                let v = self.current.clone();
                self.next(jsp, &v, found)
            }
            Kind::Root => {
                let v = self.root.clone();
                let base = std::mem::replace(&mut self.base, (v.container(), 0));
                let r = self.next(jsp, &v, found);
                self.base = base;
                r
            }
            Kind::Filter(p) => {
                if unwrap && jb.array().is_some() {
                    return self.unwrap_array(Some(jsp), jb, found, false);
                }
                // executeNestedBoolItem()
                let prev = std::mem::replace(&mut self.current, jb.clone());
                let b = self.bool_item(p, jb);
                self.current = prev;
                if b.map_err(Some)? == Some(true) { self.next(jsp, jb, found) } else { Ok(false) }
            }
            Kind::Last => {
                if self.innermost_size < 0 {
                    return Err(Some(PgError::new("XX000", "evaluating jsonpath LAST outside of array subscript")));
                }
                if done {
                    return Ok(true);
                }
                self.next(jsp, &Val::num(self.innermost_size - 1), found)
            }
            Kind::Method(m, args) => self.method(jsp, *m, args, jb, found, unwrap),
        }
    }

    fn index_array(&mut self, jsp: &Item, list: &[(Item, Option<Item>)], jb: &Val<'a>, mut found: Found<'_, 'a>, size: i64) -> Res {
        let mut res = false;
        for (from, to) in list {
            let mut first = self.array_index(from, jb)?;
            let mut last = match to {
                Some(to) => self.array_index(to, jb)?,
                None => first,
            };
            if !self.ignore_structural && (first < 0 || first > last || last >= size) {
                return self.fail(INVALID_SUBSCRIPT, || "jsonpath array subscript is out of bounds".into());
            }
            first = first.max(0);
            last = last.min(size - 1);
            res = false;
            for i in first..=last {
                if jsp.next.is_none() && found.is_none() {
                    return Ok(true);
                }
                res = match jb.array() {
                    Some(v) => self.next(jsp, &Val::J(Cow::Borrowed(&v[i as usize])), found.as_deref_mut())?,
                    None => self.next(jsp, jb, found.as_deref_mut())?,
                };
                if res && found.is_none() {
                    return Ok(true);
                }
            }
        }
        Ok(res)
    }

    /// getArrayIndex()
    fn array_index(&mut self, jsp: &Item, jb: &Val<'a>) -> Result<i64, Option<PgError>> {
        let mut found = vec![];
        self.item(jsp, jb, Some(&mut found))?;
        let n = match &found[..] {
            [v] => v.numeric(),
            _ => None,
        };
        let Some(n) = n else {
            return self.fail(INVALID_SUBSCRIPT, || "jsonpath array subscript is not a single numeric value".into());
        };
        match to_int4(&n.trunc(0)) {
            Some(i) => Ok(i as i64),
            None => self.fail(INVALID_SUBSCRIPT, || "jsonpath array subscript is out of integer range".into()),
        }
    }

    /// executeItemUnwrapTargetArray()
    fn unwrap_array(&mut self, jsp: Option<&Item>, jb: &Val<'a>, found: Found<'_, 'a>, unwrap_elements: bool) -> Res {
        match jb.container() {
            Some(c) => self.any_item(jsp, c, found, (1, 1, 1), false, unwrap_elements),
            None => Ok(false),
        }
    }

    /// executeAnyItem(); `levels` are the current, the first and the last
    fn any_item(&mut self, jsp: Option<&Item>, c: &'a Jb, mut found: Found<'_, 'a>, levels: (u32, u32, u32), ignore_structural: bool, unwrap_next: bool) -> Res {
        let (level, first, last) = levels;
        let mut res = false;
        if level > last {
            return Ok(false);
        }
        let children: Box<dyn Iterator<Item = &'a Jb>> = match c {
            Jb::Arr(v) => Box::new(v.iter()),
            Jb::Obj(v) => Box::new(v.iter().map(|(_, x)| x)),
            _ => return Ok(false),
        };
        for v in children {
            let leaf = v.is_scalar();
            if level >= first || (first == ANY_LAST && last == ANY_LAST && leaf) {
                let val = Val::J(Cow::Borrowed(v));
                match (jsp, found.as_deref_mut()) {
                    (Some(jsp), f) => {
                        let none = f.is_none();
                        if ignore_structural {
                            let saved = std::mem::replace(&mut self.ignore_structural, true);
                            let r = self.item_opt_unwrap(jsp, &val, f, unwrap_next);
                            self.ignore_structural = saved;
                            res = r?;
                        } else {
                            res = self.item_opt_unwrap(jsp, &val, f, unwrap_next)?;
                        }
                        if res && none {
                            break;
                        }
                    }
                    (None, Some(f)) => f.push(val),
                    (None, None) => return Ok(true),
                }
            }
            if level < last && !leaf {
                res = self.any_item(jsp, v, found.as_deref_mut(), (level + 1, first, last), ignore_structural, unwrap_next)?;
                if res && found.is_none() {
                    break;
                }
            }
        }
        Ok(res)
    }

    /// executeItemOptUnwrapResult()
    fn item_unwrap_result(&mut self, jsp: &Item, jb: &Val<'a>, unwrap: bool, found: Found<'_, 'a>) -> Res {
        if !(unwrap && self.lax) {
            return self.item(jsp, jb, found);
        }
        let mut seq = vec![];
        self.item(jsp, jb, Some(&mut seq))?;
        if let Some(f) = found {
            for v in seq {
                match v.array() {
                    Some(a) => f.extend(a.iter().map(|x| Val::J(Cow::Borrowed(x)))),
                    None => f.push(v),
                }
            }
        }
        Ok(true)
    }

    /// executeItemOptUnwrapResultNoThrow(): None is an error
    fn item_no_throw(&mut self, jsp: &Item, jb: &Val<'a>, unwrap: bool, found: Found<'_, 'a>) -> PgResult<Option<bool>> {
        let throw = std::mem::replace(&mut self.throw, false);
        let r = self.item_unwrap_result(jsp, jb, unwrap, found);
        self.throw = throw;
        match r {
            Ok(b) => Ok(Some(b)),
            Err(None) => Ok(None),
            Err(Some(e)) => Err(e),
        }
    }

    /// executeBoolItem()
    fn bool_item(&mut self, jsp: &Item, jb: &Val<'a>) -> Bool {
        match &jsp.kind {
            Kind::Binary(Op::And, l, r) => {
                let a = self.bool_item(l, jb)?;
                if a == Some(false) {
                    return Ok(a);
                }
                // the second operand is needed also after unknown, as it
                // can be false
                let b = self.bool_item(r, jb)?;
                Ok(if b == Some(true) { a } else { b })
            }
            Kind::Binary(Op::Or, l, r) => {
                let a = self.bool_item(l, jb)?;
                if a == Some(true) {
                    return Ok(a);
                }
                let b = self.bool_item(r, jb)?;
                Ok(if b == Some(false) { a } else { b })
            }
            Kind::Not(a) => Ok(self.bool_item(a, jb)?.map(|b| !b)),
            Kind::IsUnknown(a) => Ok(Some(self.bool_item(a, jb)?.is_none())),
            Kind::Binary(Op::StartsWith, l, r) => self.predicate(l, Some(r), jb, false, |whole, initial, _| {
                Ok(match (whole.string(), initial.and_then(|i| i.string())) {
                    (Some(w), Some(i)) => Some(w.starts_with(i)),
                    _ => None,
                })
            }),
            Kind::Binary(op, l, r) => {
                let op = *op;
                self.predicate(l, Some(r), jb, true, |a, b, use_tz| match b {
                    Some(b) => compare_items(op, a, b, use_tz),
                    None => Ok(None),
                })
            }
            Kind::LikeRegex { expr, pattern, flags } => {
                let cflags = convert_regex_flags(*flags)?;
                self.predicate(expr, None, jb, false, |s, _, _| s.string().map(|s| super::regexp::re_match(s, pattern, cflags)).transpose())
            }
            Kind::Exists(a) => {
                if !self.lax {
                    // in strict mode all items must be got, to find errors
                    let mut vals = vec![];
                    let r = self.item_no_throw(a, jb, false, Some(&mut vals))?;
                    return Ok(r.map(|_| !vals.is_empty()));
                }
                self.item_no_throw(a, jb, false, None)
            }
            _ => Err(PgError::new("XX000", "invalid boolean jsonpath item type")),
        }
    }

    /// executePredicate()
    fn predicate(&mut self, l: &Item, r: Option<&Item>, jb: &Val<'a>, unwrap_right: bool, exec: impl Fn(&Val<'a>, Option<&Val<'a>>, bool) -> Bool) -> Bool {
        let (mut lseq, mut rseq) = (vec![], vec![]);
        if self.item_no_throw(l, jb, true, Some(&mut lseq))?.is_none() {
            return Ok(None);
        }
        if let Some(r) = r {
            if self.item_no_throw(r, jb, unwrap_right, Some(&mut rseq))?.is_none() {
                return Ok(None);
            }
        }
        let (mut error, mut found) = (false, false);
        let right: Vec<Option<&Val<'a>>> = if r.is_some() { rseq.iter().map(Some).collect() } else { vec![None] };
        for lval in &lseq {
            for rval in &right {
                match exec(lval, *rval, self.use_tz)? {
                    None if !self.lax => return Ok(None),
                    None => error = true,
                    Some(true) if self.lax => return Ok(Some(true)),
                    Some(b) => found |= b,
                }
            }
        }
        Ok(if found {
            Some(true)
        } else if error {
            None
        } else {
            Some(false)
        })
    }

    /// executeBinaryArithmExpr()
    fn binary_arithm(&mut self, jsp: &Item, op: Op, l: &Item, r: &Item, jb: &Val<'a>, found: Found<'_, 'a>) -> Res {
        let (mut lseq, mut rseq) = (vec![], vec![]);
        self.item_unwrap_result(l, jb, true, Some(&mut lseq))?;
        self.item_unwrap_result(r, jb, true, Some(&mut rseq))?;
        let single = |v: &[Val<'a>]| match v {
            [v] => v.numeric().cloned(),
            _ => None,
        };
        let Some(a) = single(&lseq) else {
            return self.fail(SINGLETON_REQUIRED, || format!("left operand of jsonpath operator {} is not a single numeric value", op.name()));
        };
        let Some(b) = single(&rseq) else {
            return self.fail(SINGLETON_REQUIRED, || format!("right operand of jsonpath operator {} is not a single numeric value", op.name()));
        };
        let n = match op {
            Op::Add => a.add(&b),
            Op::Sub => a.sub(&b),
            Op::Mul => a.mul(&b),
            Op::Div => a.div(&b),
            _ => a.rem(&b),
        };
        let n = n.map_err(|e| self.throw.then_some(e))?;
        self.next(jsp, &Val::own(Jb::Num(n)), found)
    }

    /// executeUnaryArithmExpr()
    fn unary_arithm(&mut self, jsp: &Item, minus: bool, a: &Item, jb: &Val<'a>, mut found: Found<'_, 'a>) -> Res {
        let mut seq = vec![];
        self.item_unwrap_result(a, jb, true, Some(&mut seq))?;
        let done = jsp.next.is_none() && found.is_none();
        let mut res = false;
        for v in seq {
            let Some(n) = v.numeric() else {
                if done {
                    continue;
                }
                return self.fail(NUMBER_NOT_FOUND, || format!("operand of unary jsonpath operator {} is not a numeric value", if minus { "-" } else { "+" }));
            };
            if done {
                return Ok(true);
            }
            let v = if minus { Val::own(Jb::Num(n.neg())) } else { v };
            if self.next(jsp, &v, found.as_deref_mut())? {
                res = true;
                if found.is_none() {
                    break;
                }
            }
        }
        Ok(res)
    }

    /// The item methods
    fn method(&mut self, jsp: &Item, m: Method, args: &[Item], jb: &Val<'a>, found: Found<'_, 'a>, unwrap: bool) -> Res {
        use Method as M;
        let name = m.name();
        match m {
            M::Type => return self.next(jsp, &Val::own(Jb::Str(jb.type_name().into())), found),
            M::Size => {
                let size = match jb.array() {
                    Some(v) => v.len() as i64,
                    None if self.lax => 1,
                    None if self.ignore_structural => return Ok(false),
                    None => return self.fail(ARRAY_NOT_FOUND, || format!("jsonpath item method .{name}() can only be applied to an array")),
                };
                return self.next(jsp, &Val::num(size), found);
            }
            _ => {}
        }
        if unwrap && jb.array().is_some() {
            return self.unwrap_array(Some(jsp), jb, found, false);
        }
        let only = |what: &str| format!("jsonpath item method .{name}() can only be applied to {what}");
        let invalid = |arg: &str, ty: &str| format!("argument \"{arg}\" of jsonpath item method .{name}() is invalid for type {ty}");
        let nan = || format!("NaN or Infinity is not allowed for jsonpath item method .{name}()");
        const STR_NUM: &str = "a string or numeric value";
        let scalar = jb.scalar();
        let out = match m {
            M::Abs | M::Floor | M::Ceiling => match jb.numeric() {
                Some(n) => Jb::Num(match m {
                    M::Abs => n.abs(),
                    M::Floor => n.floor(),
                    _ => n.ceil(),
                }),
                None => return self.fail(NON_NUMERIC_ITEM, || only("a numeric value")),
            },
            M::Double => {
                let text = match scalar {
                    Some(Jb::Num(n)) => n.to_string(),
                    Some(Jb::Str(s)) => s.clone(),
                    _ => return self.fail(NON_NUMERIC_ITEM, || only(STR_NUM)),
                };
                match super::float::float8in(&text) {
                    Err(_) => return self.fail(NON_NUMERIC_ITEM, || invalid(&text, "double precision")),
                    Ok(v) if !v.is_finite() => return self.fail(NON_NUMERIC_ITEM, nan),
                    // a number stays as it is
                    Ok(_) if jb.numeric().is_some() => return self.next(jsp, jb, found),
                    Ok(v) => Jb::Num(Numeric::from_f64(v).map_err(Some)?),
                }
            }
            M::Bigint | M::Integer => {
                let ty = name;
                let (v, text) = match scalar {
                    Some(Jb::Num(n)) if m == M::Bigint => (n.to_i64(), n.to_string()),
                    Some(Jb::Num(n)) => (to_int4(n).map(i64::from), n.to_string()),
                    Some(Jb::Str(s)) if m == M::Bigint => (pg_strtoint64(s).ok(), s.clone()),
                    Some(Jb::Str(s)) => (pg_strtoint32(s).ok().map(i64::from), s.clone()),
                    _ => return self.fail(NON_NUMERIC_ITEM, || only(STR_NUM)),
                };
                match v {
                    Some(v) => Jb::Num(Numeric::from_i64(v)),
                    None => return self.fail(NON_NUMERIC_ITEM, || invalid(&text, ty)),
                }
            }
            M::Boolean => {
                let (v, text) = match scalar {
                    Some(Jb::Bool(b)) => (Some(*b), String::new()),
                    Some(Jb::Num(n)) => (pg_strtoint32(&n.to_string()).ok().map(|i| i != 0), n.to_string()),
                    Some(Jb::Str(s)) => (crate::roles::parse_bool(s), s.clone()),
                    _ => return self.fail(NON_NUMERIC_ITEM, || only("a boolean, string, or numeric value")),
                };
                match v {
                    Some(b) => Jb::Bool(b),
                    None => return self.fail(NON_NUMERIC_ITEM, || invalid(&text, "boolean")),
                }
            }
            M::Decimal | M::Number => {
                let (n, text) = match scalar {
                    Some(Jb::Num(n)) => (n.clone(), n.to_string()),
                    Some(Jb::Str(s)) => match Numeric::parse(s) {
                        Ok(n) => (n, s.clone()),
                        Err(_) => return self.fail(NON_NUMERIC_ITEM, || invalid(s, "numeric")),
                    },
                    _ => return self.fail(NON_NUMERIC_ITEM, || only(STR_NUM)),
                };
                if !n.is_finite() {
                    return self.fail(NON_NUMERIC_ITEM, nan);
                }
                Jb::Num(match args {
                    [] => n,
                    args => {
                        // .decimal(precision [, scale])
                        let mut typmod = [0, 0];
                        for (i, what) in ["precision", "scale"].iter().enumerate().take(args.len()) {
                            let Kind::Numeric(v) = &args[i].kind else { continue };
                            let Some(v) = to_int4(v) else {
                                return self.fail(NON_NUMERIC_ITEM, || format!("{what} of jsonpath item method .{name}() is out of range for type integer"));
                            };
                            typmod[i] = v;
                        }
                        let [precision, scale] = typmod;
                        // make_numeric_typmod_safe()
                        if !(1..=1000).contains(&precision) {
                            return self.fail(code::INVALID_PARAMETER_VALUE, || format!("NUMERIC precision {precision} must be between 1 and 1000"));
                        }
                        if !(-1000..=1000).contains(&scale) {
                            return self.fail(code::INVALID_PARAMETER_VALUE, || format!("NUMERIC scale {scale} must be between -1000 and 1000"));
                        }
                        match n.apply_typmod(precision as u32, scale) {
                            Ok(n) => n,
                            Err(_) => return self.fail(NON_NUMERIC_ITEM, || invalid(&text, "numeric")),
                        }
                    }
                })
            }
            M::String => Jb::Str(match (jb, scalar) {
                (Val::Dt(d), _) => encode(d),
                (_, Some(Jb::Str(s))) => s.clone(),
                (_, Some(Jb::Num(n))) => n.to_string(),
                (_, Some(Jb::Bool(b))) => b.to_string(),
                _ => return self.fail(NON_NUMERIC_ITEM, || only("a boolean, string, numeric, or datetime value")),
            }),
            M::Datetime | M::Date | M::Time | M::TimeTz | M::Timestamp | M::TimestampTz => {
                let d = self.datetime(m, args, jb)?;
                return self.next(jsp, &Val::Dt(d), found);
            }
            M::KeyValue => return self.key_value(jsp, jb, found),
            M::Lower | M::Upper | M::Initcap | M::Replace | M::SplitPart | M::Ltrim | M::Rtrim | M::Btrim => {
                // executeStringInternalMethod()
                let Some(s) = jb.string() else {
                    return self.fail(code::INVALID_PARAMETER_VALUE, || only("a string"));
                };
                let arg = |i: usize| match args.get(i).map(|a| &a.kind) {
                    Some(Kind::String(s)) => Some(s.as_str()),
                    _ => None,
                };
                let set = arg(0).unwrap_or(" ");
                let trim = |c: char| set.contains(c);
                Jb::Str(match m {
                    M::Lower => crate::adt::ctype::lower(s),
                    M::Upper => crate::adt::ctype::upper(s),
                    M::Initcap => crate::adt::ctype::initcap(s),
                    M::Ltrim => s.trim_start_matches(trim).to_string(),
                    M::Rtrim => s.trim_end_matches(trim).to_string(),
                    M::Btrim => s.trim_matches(trim).to_string(),
                    M::Replace => match (arg(0), arg(1)) {
                        (Some(from), Some(to)) if !from.is_empty() => s.replace(from, to),
                        _ => s.to_string(),
                    },
                    _ => {
                        let n = match args.get(1).map(|a| &a.kind) {
                            Some(Kind::Numeric(n)) => to_int4(n),
                            _ => None,
                        };
                        match n {
                            None => return self.fail(code::INVALID_PARAMETER_VALUE, || format!("field position of jsonpath item method .{name}() is out of range for type integer")),
                            Some(0) => return self.fail(code::INVALID_PARAMETER_VALUE, || format!("field position of jsonpath item method .{name}() must not be zero")),
                            Some(n) => crate::funcs::split_part(s, arg(0).unwrap_or(""), n as i64),
                        }
                    }
                })
            }
            M::Type | M::Size => return Ok(false),
        };
        self.next(jsp, &Val::own(out), found)
    }

    /// executeDateTimeMethod()
    fn datetime(&mut self, m: Method, args: &[Item], jb: &Val<'a>) -> Result<DateTime, Option<PgError>> {
        use Method as M;
        let name = m.name();
        let Some(s) = jb.string() else {
            return self.fail(INVALID_DATETIME_ARGUMENT, || format!("jsonpath item method .{name}() can only be applied to a string"));
        };
        let mut precision = None;
        let mut d = match args.first().map(|a| &a.kind) {
            Some(Kind::String(template)) if m == M::Datetime => {
                let fmt = dch::parse_format(template, true).map_err(Some)?;
                return dch::parse_datetime(s, &fmt, true).map_err(|e| self.throw.then_some(e));
            }
            arg => {
                if let Some(Kind::Numeric(n)) = arg {
                    precision = to_int4(n);
                    if precision.is_none() {
                        return self.fail(INVALID_DATETIME_ARGUMENT, || format!("time precision of jsonpath item method .{name}() is out of range for type integer"));
                    }
                }
                match iso_formats().iter().find_map(|f| dch::parse_datetime(s, f, true).ok()) {
                    Some(d) => d,
                    None if m == M::Datetime => {
                        let e = PgError::new(INVALID_DATETIME_ARGUMENT, format!("datetime format is not recognized: \"{s}\""));
                        return Err(self.throw.then(|| e.with_hint("Use a datetime template argument to specify the input data format.")));
                    }
                    None => return self.fail(INVALID_DATETIME_ARGUMENT, || format!("{name} format is not recognized: \"{s}\"")),
                }
            }
        };
        let to = match m {
            M::Date => T::Date,
            M::Time => T::Time,
            M::TimeTz => T::TimeTz,
            M::Timestamp => T::Timestamp,
            M::TimestampTz => T::TimestampTz,
            _ => return Ok(d),
        };
        let need_tz = |from: &str, to: &str| check_timezone(self.use_tz, from, to).map_err(Some);
        let tz = session_tz();
        let local = |t: i64| tz_to_local(t, &tz);
        let zoned = |t: i64| {
            let utc = local_to_tz(t, &tz);
            DateTime { ty: T::TimestampTz, value: utc, tz: ((t - utc) / USECS_PER_SEC) as i32 }
        };
        let midnight = |v: i64| {
            v.checked_mul(USECS_PER_DAY).filter(|t| crate::datetime::ts_in_range(*t)).ok_or_else(|| Some(PgError::new(code::DATETIME_VALUE_OUT_OF_RANGE, "date out of range for timestamp")))
        };
        d = match (d.ty, to) {
            (a, b) if a == b => d,
            (T::Timestamp, T::Date) => DateTime { ty: to, value: d.value.div_euclid(USECS_PER_DAY), tz: 0 },
            (T::TimestampTz, T::Date) => {
                need_tz("timestamptz", "date")?;
                DateTime { ty: to, value: local(d.value).0.div_euclid(USECS_PER_DAY), tz: 0 }
            }
            (T::TimeTz, T::Time) => {
                need_tz("timetz", "time")?;
                DateTime { ty: to, value: d.value, tz: 0 }
            }
            (T::Timestamp, T::Time) => DateTime { ty: to, value: d.value.rem_euclid(USECS_PER_DAY), tz: 0 },
            (T::TimestampTz, T::Time) => {
                need_tz("timestamptz", "time")?;
                DateTime { ty: to, value: local(d.value).0.rem_euclid(USECS_PER_DAY), tz: 0 }
            }
            (T::Time, T::TimeTz) => {
                need_tz("time", "timetz")?;
                time_timetz(d.value)
            }
            (T::TimestampTz, T::TimeTz) => {
                let (t, off, _) = local(d.value);
                DateTime { ty: to, value: t.rem_euclid(USECS_PER_DAY), tz: off }
            }
            (T::Date, T::Timestamp) => DateTime { ty: to, value: midnight(d.value)?, tz: 0 },
            (T::TimestampTz, T::Timestamp) => {
                need_tz("timestamptz", "timestamp")?;
                DateTime { ty: to, value: local(d.value).0, tz: 0 }
            }
            (T::Date, T::TimestampTz) => {
                need_tz("date", "timestamptz")?;
                zoned(midnight(d.value)?)
            }
            (T::Timestamp, T::TimestampTz) => {
                need_tz("timestamp", "timestamptz")?;
                zoned(d.value)
            }
            _ => return self.fail(INVALID_DATETIME_ARGUMENT, || format!("{name} format is not recognized: \"{s}\"")),
        };
        if let Some(p) = precision {
            // anytime_typmod_check(), anytimestamp_typmod_check()
            let ty = if matches!(to, T::Time | T::TimeTz) { "TIME" } else { "TIMESTAMP" };
            let with = if matches!(to, T::TimeTz | T::TimestampTz) { " WITH TIME ZONE" } else { "" };
            if p < 0 {
                return Err(Some(PgError::new(code::INVALID_PARAMETER_VALUE, format!("{ty}({p}){with} precision must not be negative"))));
            }
            if p > 6 {
                self.warnings.push(format!("{ty}({p}){with} precision reduced to maximum allowed, 6"));
            }
            d.value = round_prec(d.value, Some(p.min(6) as u32));
        }
        Ok(d)
    }

    /// executeKeyValueMethod()
    fn key_value(&mut self, jsp: &Item, jb: &Val<'a>, mut found: Found<'_, 'a>) -> Res {
        let Some(c @ Jb::Obj(members)) = jb.container() else {
            return self.fail(OBJECT_NOT_FOUND, || "jsonpath item method .keyvalue() can only be applied to an object".into());
        };
        if members.is_empty() {
            return Ok(false);
        }
        if jsp.next.is_none() && found.is_none() {
            return Ok(true);
        }
        // the object's id: its place in the base object and that one's id
        let mut id = self.base.1 * 10_000_000_000;
        if let Some(base) = self.base.0 {
            if self.offsets.as_ref().is_none_or(|(b, _)| !std::ptr::eq(*b, base)) {
                let mut map = HashMap::new();
                offsets(base, 0, &mut map);
                self.offsets = Some((base, map));
            }
            let at = self.offsets.as_ref().and_then(|(_, m)| m.get(&(c as *const Jb)));
            id += at.copied().unwrap_or(0) as i64;
        }
        let mut res = false;
        for (k, v) in members {
            let obj = Jb::Obj(vec![("id".into(), Jb::Num(Numeric::from_i64(id))), ("key".into(), Jb::Str(k.clone())), ("value".into(), v.clone())]);
            let obj = self.alloc(obj);
            let base = std::mem::replace(&mut self.base, (Some(obj), self.last_generated_id));
            self.last_generated_id += 1;
            let r = self.next(jsp, &Val::J(Cow::Borrowed(obj)), found.as_deref_mut());
            self.base = base;
            res = r?;
            if res && found.is_none() {
                break;
            }
        }
        Ok(res)
    }
}

/// executeJsonPath(): what the path gives, and whether it gives anything
/// (None after an error that is not thrown). `collect`: the items are
/// wanted; without, the search ends with the first one.
fn execute<X>(
    path: &JsonPath,
    vars: Vars,
    json: &Jb,
    throw: bool,
    use_tz: bool,
    collect: bool,
    warnings: &mut Vec<String>,
    finish: impl FnOnce(Option<bool>, Vec<Val>) -> PgResult<X>,
) -> PgResult<X> {
    // countVariablesFromJsonb()
    if matches!(vars, Vars::Object(Some(v)) if !matches!(v, Jb::Obj(_))) {
        return Err(PgError::new(code::INVALID_PARAMETER_VALUE, "\"vars\" argument is not an object")
            .with_detail("Jsonpath parameters should be encoded as key-value pairs of \"vars\" object."));
    }
    let arena = Arena::default();
    let root = Val::J(Cow::Borrowed(json));
    let mut cxt = Exec {
        vars,
        current: root.clone(),
        root: root.clone(),
        base: (None, 0),
        last_generated_id: 1 + match vars {
            Vars::Object(o) => o.is_some() as i64,
            Vars::List(l) => l.len() as i64,
        },
        innermost_size: -1,
        lax: path.lax,
        ignore_structural: path.lax,
        throw,
        use_tz,
        tail: &arena.head,
        offsets: None,
        warnings: vec![],
    };
    let mut found = vec![];
    // in strict mode, all items must be got to find errors
    let list = collect || !path.lax;
    let r = cxt.item(&path.expr, &root, list.then_some(&mut found));
    warnings.append(&mut cxt.warnings);
    let r = match r {
        Ok(_) if list => Some(!found.is_empty()),
        Ok(b) => Some(b),
        Err(None) => None,
        Err(Some(e)) => return Err(e),
    };
    finish(r, found)
}

fn args(a: &[Datum]) -> PgResult<(&Jb, &JsonPath, Vars<'_>, bool)> {
    fn jb(d: &Datum) -> PgResult<&Jb> {
        match d {
            Datum::Jsonb(j) => Ok(j),
            _ => Err(PgError::new("XX000", "jsonb argument expected")),
        }
    }
    let Datum::JsonPath(path) = &a[1] else { return Err(PgError::new("XX000", "jsonpath argument expected")) };
    let (vars, silent) = if a.len() == 4 { (Some(jb(&a[2])?), a[3].as_bool() == Some(true)) } else { (None, true) };
    Ok((jb(&a[0])?, path, Vars::Object(vars), silent))
}

/// The functions jsonb_path_exists(), jsonb_path_match(),
/// jsonb_path_query_array(), jsonb_path_query_first() and the operators
/// @? and @@, which have two arguments
pub fn call(op: PathOp, a: &[Datum], warnings: &mut Vec<String>) -> PgResult<Datum> {
    // (all of them are strict)
    if a.iter().any(Datum::is_null) {
        return Ok(Datum::Null);
    }
    let (json, path, vars, silent) = args(a)?;
    match op {
        PathOp::Exists { tz } => execute(path, vars, json, !silent, tz, false, warnings, |r, _| Ok(r.map_or(Datum::Null, Datum::Bool))),
        PathOp::Match { tz } => execute(path, vars, json, !silent, tz, true, warnings, |_, found| match &found[..] {
            [Val::J(j)] if matches!(**j, Jb::Bool(_)) => Ok(Datum::Bool(matches!(**j, Jb::Bool(true)))),
            [Val::J(j)] if matches!(**j, Jb::Null) => Ok(Datum::Null),
            _ if silent => Ok(Datum::Null),
            _ => Err(PgError::new(SINGLETON_REQUIRED, "single boolean result is expected")),
        }),
        PathOp::QueryArray { tz } => {
            execute(path, vars, json, !silent, tz, true, warnings, |_, found| Ok(datum(Jb::Arr(found.into_iter().map(Val::into_jb).collect()))))
        }
        PathOp::QueryFirst { tz } => {
            execute(path, vars, json, !silent, tz, true, warnings, |_, found| Ok(found.into_iter().next().map_or(Datum::Null, |v| datum(v.into_jb()))))
        }
    }
}

/// jsonb_path_query()
pub fn query(tz: bool, a: &[Datum], warnings: &mut Vec<String>) -> PgResult<Vec<Datum>> {
    let (json, path, vars, silent) = args(a)?;
    execute(path, vars, json, !silent, tz, true, warnings, |_, found| Ok(found.into_iter().map(|v| datum(v.into_jb())).collect()))
}

/// What a path gives to a SQL/JSON function
pub enum Got {
    Json(Jb),
    /// a date or time, and as it is in json
    Other(Datum, String),
}

impl Got {
    pub fn into_jb(self) -> Jb {
        match self {
            Got::Json(j) => j,
            Got::Other(_, s) => Jb::Str(s),
        }
    }
}

/// JsonPathExists(); None: an error that is not thrown
pub fn exists(path: &JsonPath, vars: &[(String, Var)], json: &Jb, throw: bool) -> PgResult<Option<bool>> {
    execute(path, Vars::List(vars), json, throw, true, false, &mut vec![], |r, _| Ok(r))
}

/// The items that a path gives; None: an error that is not thrown
pub fn items(path: &JsonPath, vars: &[(String, Var)], json: &Jb, throw: bool) -> PgResult<Option<Vec<Got>>> {
    execute(path, Vars::List(vars), json, throw, true, true, &mut vec![], |r, found| {
        Ok(r.map(|_| {
            let item = |v| match v {
                Val::Dt(d) => {
                    let value = match d.ty {
                        T::Date => Datum::Date(d.value as i32),
                        T::Time => Datum::Time(d.value),
                        T::TimeTz => Datum::TimeTz(d.value, d.tz),
                        T::Timestamp => Datum::Timestamp(d.value),
                        T::TimestampTz => Datum::TimestampTz(d.value),
                    };
                    Got::Other(value, encode(&d))
                }
                v => Got::Json(v.into_jb()),
            };
            found.into_iter().map(item).collect()
        }))
    })
}
