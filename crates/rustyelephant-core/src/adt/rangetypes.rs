//! Range and multirange types: src/backend/utils/adt/rangetypes.c and
//! multirangetypes.c of PostgreSQL 19.0.
//!
//! A multirange is its ranges, none of them empty, in order and neither
//! overlapping nor adjacent. The bounds of a value of any range type are
//! compared by the btree order of its subtype (rng_cmp_proc), which is
//! compare_datums().
//!
//! Portions Copyright (c) 1996-2026, PostgreSQL Global Development Group
//! Portions Copyright (c) 1994, Regents of the University of California

use std::cmp::Ordering;
use std::sync::Arc;

use crate::error::{code, PgError, PgResult};
use crate::pgcat;
use crate::types::{compare_datums, DataType, Datum};

/// RangeBound, without what it is a bound of; None: infinite
#[derive(Debug, Clone, PartialEq)]
pub struct Bound {
    pub val: Option<Datum>,
    /// never of an infinite bound
    pub inc: bool,
}

/// What is between the bounds; None: empty
pub type Span = Option<(Bound, Bound)>;

#[derive(Debug, Clone, PartialEq)]
pub struct RangeVal {
    /// the range type
    pub oid: u32,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq)]
pub struct MultirangeVal {
    /// the multirange type
    pub oid: u32,
    pub ranges: Vec<(Bound, Bound)>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum RangeOp {
    /// range_constructor2(), range_constructor3()
    Make,
    /// multirange_constructor0/1/2()
    MakeMulti,
    Lower,
    Upper,
    Empty,
    LowerInc,
    UpperInc,
    LowerInf,
    UpperInf,
    /// the predicates take a range or a multirange on either side
    Contains,
    ContainedBy,
    ContainsElem,
    ElemContainedBy,
    Overlaps,
    Before,
    After,
    Overleft,
    Overright,
    Adjacent,
    Union,
    /// range_merge(): of two ranges, or of what is in a multirange
    Merge,
    Intersect,
    Minus,
    /// int4range_subdiff() and the like
    Subdiff,
}

fn data(m: &str) -> PgError {
    PgError::new("22000", m)
}

// ----------------------------------------------------------------------
// Bounds
// ----------------------------------------------------------------------

/// range_cmp_bound_values()
fn cmp_values(a: &Bound, a_lower: bool, b: &Bound, b_lower: bool) -> Ordering {
    let end = |lower: bool| if lower { Ordering::Less } else { Ordering::Greater };
    match (&a.val, &b.val) {
        (None, None) if a_lower == b_lower => Ordering::Equal,
        (None, _) => end(a_lower),
        (_, None) => end(b_lower).reverse(),
        (Some(x), Some(y)) => compare_datums(x, y),
    }
}

/// range_cmp_bounds()
pub fn cmp_bounds(a: &Bound, a_lower: bool, b: &Bound, b_lower: bool) -> Ordering {
    let c = cmp_values(a, a_lower, b, b_lower);
    if c != Ordering::Equal || a.val.is_none() {
        return c;
    }
    // an exclusive lower bound is a little above its value, an exclusive
    // upper bound a little below
    let place = |b: &Bound, lower: bool| match (b.inc, lower) {
        (true, _) => 0,
        (false, true) => 1,
        (false, false) => -1,
    };
    place(a, a_lower).cmp(&place(b, b_lower))
}

pub fn cmp_lower(a: &Bound, b: &Bound) -> Ordering {
    cmp_bounds(a, true, b, true)
}

pub fn cmp_upper(a: &Bound, b: &Bound) -> Ordering {
    cmp_bounds(a, false, b, false)
}

type Pair = (Bound, Bound);

/// The bound where the other one ends, as one of the opposite kind
fn turned(b: &Bound) -> Bound {
    Bound { val: b.val.clone(), inc: b.val.is_some() && !b.inc }
}

/// The canonical function of the built-in discrete types: [a,b)
fn canonical(oid: u32, (lower, upper): Pair) -> PgResult<Pair> {
    if !matches!(oid, 3904 | 3926 | 3912) {
        return Ok((lower, upper));
    }
    let next = |v: Datum| -> PgResult<Option<Datum>> {
        Ok(Some(match v {
            Datum::Int4(v) => Datum::Int4(v.checked_add(1).ok_or_else(|| PgError::new(code::NUMERIC_VALUE_OUT_OF_RANGE, "integer out of range"))?),
            Datum::Int8(v) => Datum::Int8(v.checked_add(1).ok_or_else(|| PgError::new(code::NUMERIC_VALUE_OUT_OF_RANGE, "bigint out of range"))?),
            // -infinity and infinity stay what they are
            Datum::Date(i32::MIN | i32::MAX) => return Ok(None),
            Datum::Date(v) => {
                // IS_VALID_DATE()
                if v + 1 >= 2147483494 - 2451545 {
                    return Err(PgError::new("22008", "date out of range"));
                }
                Datum::Date(v + 1)
            }
            v => v,
        }))
    };
    let step = |b: Bound, when: bool| -> PgResult<Bound> {
        match b.val {
            Some(v) if b.inc == when => Ok(match next(v.clone())? {
                Some(n) => Bound { val: Some(n), inc: !when },
                None => Bound { val: Some(v), inc: when },
            }),
            v => Ok(Bound { val: v, inc: b.inc }),
        }
    };
    Ok((step(lower, false)?, step(upper, true)?))
}

fn discrete(oid: u32) -> bool {
    matches!(oid, 3904 | 3926 | 3912)
}

/// range_serialize()
fn checked((mut lower, mut upper): Pair) -> PgResult<Span> {
    lower.inc &= lower.val.is_some();
    upper.inc &= upper.val.is_some();
    Ok(match cmp_values(&lower, true, &upper, false) {
        Ordering::Greater => return Err(data("range lower bound must be less than or equal to range upper bound")),
        Ordering::Equal if !(lower.inc && upper.inc) => None,
        _ => Some((lower, upper)),
    })
}

/// make_range()
pub fn make(oid: u32, lower: Bound, upper: Bound) -> PgResult<Span> {
    match checked((lower, upper))? {
        Some(p) if discrete(oid) => checked(canonical(oid, p)?),
        s => Ok(s),
    }
}

/// bounds_adjacent(): the upper bound of one and the lower bound of another
fn bounds_adjacent(oid: u32, upper: &Bound, lower: &Bound) -> PgResult<bool> {
    Ok(match cmp_values(upper, false, lower, true) {
        // is there nothing between them?
        Ordering::Less => discrete(oid) && make(oid, turned(upper), turned(lower))?.is_none(),
        Ordering::Equal => upper.inc != lower.inc,
        Ordering::Greater => false,
    })
}

// ----------------------------------------------------------------------
// Two ranges that are not empty
// ----------------------------------------------------------------------

/// range_compare()
fn cmp_pairs(a: &Pair, b: &Pair) -> Ordering {
    cmp_lower(&a.0, &b.0).then_with(|| cmp_upper(&a.1, &b.1))
}

fn before(a: &Pair, b: &Pair) -> bool {
    cmp_bounds(&a.1, false, &b.0, true) == Ordering::Less
}

fn overlaps(a: &Pair, b: &Pair) -> bool {
    !before(a, b) && !before(b, a)
}

fn contains(a: &Pair, b: &Pair) -> bool {
    cmp_lower(&a.0, &b.0) != Ordering::Greater && cmp_upper(&a.1, &b.1) != Ordering::Less
}

fn adjacent(oid: u32, a: &Pair, b: &Pair) -> PgResult<bool> {
    Ok(bounds_adjacent(oid, &a.1, &b.0)? || bounds_adjacent(oid, &b.1, &a.0)?)
}

fn has_elem((lower, upper): &Pair, v: &Datum) -> bool {
    let from = lower.val.as_ref().is_none_or(|l| match compare_datums(l, v) {
        Ordering::Less => true,
        Ordering::Equal => lower.inc,
        Ordering::Greater => false,
    });
    from && upper.val.as_ref().is_none_or(|u| match compare_datums(u, v) {
        Ordering::Greater => true,
        Ordering::Equal => upper.inc,
        Ordering::Less => false,
    })
}

fn hull(a: &Pair, b: &Pair) -> Pair {
    let l = if cmp_lower(&a.0, &b.0) == Ordering::Less { &a.0 } else { &b.0 };
    let u = if cmp_upper(&a.1, &b.1) == Ordering::Greater { &a.1 } else { &b.1 };
    (l.clone(), u.clone())
}

/// range_intersect_internal()
fn intersect(oid: u32, a: &Pair, b: &Pair) -> PgResult<Span> {
    if !overlaps(a, b) {
        return Ok(None);
    }
    let l = if cmp_lower(&a.0, &b.0) == Ordering::Less { &b.0 } else { &a.0 };
    let u = if cmp_upper(&a.1, &b.1) == Ordering::Greater { &b.1 } else { &a.1 };
    make(oid, l.clone(), u.clone())
}

/// range_minus_multi_internal(): what of `a` is before `b`, and after it
fn split(oid: u32, a: &Pair, b: &Pair) -> PgResult<(Span, Span)> {
    if !overlaps(a, b) {
        return Ok(if before(a, b) { (Some(a.clone()), None) } else { (None, Some(a.clone())) });
    }
    let left = if cmp_lower(&a.0, &b.0) == Ordering::Less { make(oid, a.0.clone(), turned(&b.0))? } else { None };
    let right = if cmp_upper(&a.1, &b.1) == Ordering::Greater { make(oid, turned(&b.1), a.1.clone())? } else { None };
    Ok((left, right))
}

/// range_minus_multi(): what is left of a range, one or two of them
pub fn minus_multi(a: &RangeVal, b: &RangeVal) -> PgResult<Vec<Datum>> {
    let spans = match (&a.span, &b.span) {
        (None, _) => vec![],
        (s, None) => vec![s.clone()],
        (Some(x), Some(y)) => {
            let (l, r) = split(a.oid, x, y)?;
            vec![l, r]
        }
    };
    Ok(spans.into_iter().filter(Option::is_some).map(|s| range(a.oid, s)).collect())
}

// ----------------------------------------------------------------------
// Values
// ----------------------------------------------------------------------

pub fn range(oid: u32, span: Span) -> Datum {
    Datum::Range(Arc::new(RangeVal { oid, span }))
}

/// make_multirange(), with multirange_canonicalize()
pub fn multirange(oid: u32, ranges: impl IntoIterator<Item = Span>) -> PgResult<Datum> {
    let rng = pgcat::get_multirange_range(oid);
    let mut v: Vec<Pair> = ranges.into_iter().flatten().collect();
    v.sort_by(cmp_pairs);
    let mut out: Vec<Pair> = Vec::with_capacity(v.len());
    for r in v {
        match out.last_mut() {
            Some(last) if adjacent(rng, last, &r)? || !before(last, &r) => {
                let (l, u) = hull(last, &r);
                *last = make(rng, l, u)?.expect("a union of ranges");
            }
            _ => out.push(r),
        }
    }
    Ok(Datum::Multirange(Arc::new(MultirangeVal { oid, ranges: out })))
}

/// The ranges in a range or multirange, in order
fn parts(d: &Datum) -> PgResult<&[Pair]> {
    match d {
        Datum::Range(r) => Ok(r.span.as_slice()),
        Datum::Multirange(m) => Ok(&m.ranges),
        _ => Err(PgError::new("XX000", "a range or multirange expected")),
    }
}

fn range_type(d: &Datum) -> u32 {
    match d {
        Datum::Range(r) => r.oid,
        Datum::Multirange(m) => pgcat::get_multirange_range(m.oid),
        _ => 0,
    }
}

/// range_cmp()
pub fn range_cmp(a: &RangeVal, b: &RangeVal) -> Ordering {
    match (&a.span, &b.span) {
        (None, None) => Ordering::Equal,
        (None, _) => Ordering::Less,
        (_, None) => Ordering::Greater,
        (Some(a), Some(b)) => cmp_pairs(a, b),
    }
}

/// multirange_cmp()
pub fn multirange_cmp(a: &MultirangeVal, b: &MultirangeVal) -> Ordering {
    a.ranges.iter().zip(&b.ranges).map(|(a, b)| cmp_pairs(a, b)).find(|c| c.is_ne()).unwrap_or_else(|| a.ranges.len().cmp(&b.ranges.len()))
}

/// The flags byte (RANGE_EMPTY, RANGE_LB_INC, ...)
pub fn flags(s: Option<&Pair>) -> u8 {
    let Some((l, u)) = s else { return 0x01 };
    (l.inc as u8) << 1 | (u.inc as u8) << 2 | (l.val.is_none() as u8) << 3 | (u.val.is_none() as u8) << 4
}

// ----------------------------------------------------------------------
// Input and output
// ----------------------------------------------------------------------

/// isspace() in the C locale
fn space(c: char) -> bool {
    matches!(c, ' ' | '\t' | '\n' | '\r' | '\x0b' | '\x0c')
}

/// Without "empty" (in any case) in front
fn after_empty(s: &str) -> Option<&str> {
    s.get(..5).filter(|w| w.eq_ignore_ascii_case("empty")).map(|_| &s[5..])
}

/// range_deparse()
fn deparse(out: &mut String, s: Option<&Pair>) {
    let Some((l, u)) = s else { return out.push_str("empty") };
    let bound = |out: &mut String, b: &Bound| {
        let Some(v) = b.val.as_ref().and_then(Datum::to_text) else { return };
        // range_bound_escape()
        let quote = v.is_empty() || v.contains(|c| matches!(c, '"' | '\\' | '(' | ')' | '[' | ']' | ',') || space(c));
        if quote {
            out.push('"');
        }
        for c in v.chars() {
            if matches!(c, '"' | '\\') {
                out.push(c);
            }
            out.push(c);
        }
        if quote {
            out.push('"');
        }
    };
    out.push(if l.inc { '[' } else { '(' });
    bound(out, l);
    out.push(',');
    bound(out, u);
    out.push(if u.inc { ']' } else { ')' });
}

pub fn range_out(r: &RangeVal) -> String {
    let mut out = String::new();
    deparse(&mut out, r.span.as_ref());
    out
}

pub fn multirange_out(m: &MultirangeVal) -> String {
    let mut out = String::from("{");
    for (i, r) in m.ranges.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        deparse(&mut out, Some(r));
    }
    out.push('}');
    out
}

/// How the values of the subtype are read
pub type ElemIn<'a> = &'a mut dyn FnMut(&str) -> PgResult<Datum>;

/// range_in() with range_parse()
fn span_in(s: &str, oid: u32, elem_in: ElemIn) -> PgResult<Span> {
    let bad = |d: &str| PgError::new(code::INVALID_TEXT_REPRESENTATION, format!("malformed range literal: \"{s}\"")).with_detail(d);
    let t = s.trim_start_matches(space);
    if let Some(rest) = after_empty(t) {
        return if rest.trim_start_matches(space).is_empty() { Ok(None) } else { Err(bad("Junk after \"empty\" key word.")) };
    }
    let (lower_inc, mut p) = match t.chars().next() {
        Some('[') => (true, &t[1..]),
        Some('(') => (false, &t[1..]),
        _ => return Err(bad("Missing left parenthesis or bracket.")),
    };
    // range_parse_bound()
    let bound = |p: &mut &str| -> PgResult<Option<String>> {
        if p.starts_with([',', ')', ']']) {
            return Ok(None);
        }
        let eof = || bad("Unexpected end of input.");
        let (mut out, mut quoted) = (String::new(), false);
        let mut it = p.char_indices().peekable();
        loop {
            let (at, c) = *it.peek().ok_or_else(eof)?;
            if !quoted && matches!(c, ',' | ')' | ']') {
                *p = &p[at..];
                return Ok(Some(out));
            }
            it.next();
            match c {
                '\\' => out.push(it.next().ok_or_else(eof)?.1),
                '"' if !quoted => quoted = true,
                '"' if it.next_if(|x| x.1 == '"').is_some() => out.push('"'),
                '"' => quoted = false,
                c => out.push(c),
            }
        }
    };
    let lower = bound(&mut p)?;
    p = p.strip_prefix(',').ok_or_else(|| bad("Missing comma after lower bound."))?;
    let upper = bound(&mut p)?;
    let upper_inc = p.starts_with(']');
    if !p.starts_with([']', ')']) {
        return Err(bad("Too many commas."));
    }
    if !p[1..].trim_start_matches(space).is_empty() {
        return Err(bad("Junk after right parenthesis or bracket."));
    }
    let lower = lower.map(|s| elem_in(&s)).transpose()?;
    let upper = upper.map(|s| elem_in(&s)).transpose()?;
    make(oid, Bound { val: lower, inc: lower_inc }, Bound { val: upper, inc: upper_inc })
}

pub fn range_in(s: &str, oid: u32, elem_in: ElemIn) -> PgResult<Datum> {
    crate::stack::check_stack_depth()?;
    Ok(range(oid, span_in(s, oid, elem_in)?))
}

pub fn multirange_in(s: &str, oid: u32, elem_in: ElemIn) -> PgResult<Datum> {
    let bad = |d: &str| PgError::new(code::INVALID_TEXT_REPRESENTATION, format!("malformed multirange literal: \"{s}\"")).with_detail(d);
    let eof = || bad("Unexpected end of input.");
    let rng = pgcat::get_multirange_range(oid);
    let mut p = s.trim_start_matches(space).strip_prefix('{').ok_or_else(|| bad("Missing left brace."))?;
    let mut spans = Vec::new();
    loop {
        // MULTIRANGE_BEFORE_RANGE
        p = p.trim_start_matches(space);
        match p.chars().next().ok_or_else(eof)? {
            '[' | '(' => {
                let mut quoted = false;
                let mut it = p.char_indices().peekable();
                let end = loop {
                    let (at, c) = it.next().ok_or_else(eof)?;
                    match c {
                        ')' | ']' if !quoted => break at + 1,
                        '\\' => {
                            // (white space is passed over in all states)
                            while it.next().ok_or_else(eof)?.1.is_ascii_whitespace() {}
                        }
                        '"' if quoted && it.next_if(|x| x.1 == '"').is_some() => {}
                        '"' => quoted = !quoted,
                        _ => {}
                    }
                };
                spans.push(span_in(&p[..end], rng, elem_in)?);
                p = &p[end..];
            }
            '}' if spans.is_empty() => {
                p = &p[1..];
                break;
            }
            _ => {
                p = after_empty(p).ok_or_else(|| bad("Expected range start."))?;
                spans.push(None);
            }
        }
        // MULTIRANGE_AFTER_RANGE
        p = p.trim_start_matches(space);
        let c = p.chars().next().ok_or_else(eof)?;
        match c {
            ',' => p = &p[1..],
            '}' => {
                p = &p[1..];
                break;
            }
            _ => return Err(bad("Expected comma or end of multirange.")),
        }
    }
    if !p.trim_start_matches(space).is_empty() {
        return Err(bad("Junk after closing right brace."));
    }
    multirange(oid, spans)
}

/// The bounds that a value has
pub fn bound_values(d: &Datum) -> Vec<&Datum> {
    parts(d).unwrap_or_default().iter().flat_map(|(l, u)| l.val.iter().chain(&u.val)).collect()
}

/// The subtype of a range or multirange type
pub fn subtype(t: &DataType) -> Option<DataType> {
    let rng = match t {
        DataType::Range(o) => *o,
        DataType::Multirange(o) => pgcat::get_multirange_range(*o),
        _ => return None,
    };
    DataType::from_oid(pgcat::get_range_subtype(rng))
}

/// The type of the oid of a range type: is it one of the built-in ones, or
/// is a user's known?
pub fn builtin(oid: u32) -> Option<DataType> {
    if pgcat::data::RANGES.iter().any(|r| r.typid == oid) {
        return Some(DataType::Range(oid));
    }
    pgcat::data::RANGES.iter().any(|r| r.multitypid == oid).then_some(DataType::Multirange(oid))
}

// ----------------------------------------------------------------------
// Functions and operators
// ----------------------------------------------------------------------

/// range_parse_flags()
fn parse_flags(s: &str) -> PgResult<(bool, bool)> {
    Ok(match s {
        "[]" => (true, true),
        "[)" => (true, false),
        "(]" => (false, true),
        "()" => (false, false),
        _ => return Err(PgError::new(code::SYNTAX_ERROR, "invalid range bound flags").with_hint("Valid values are \"[]\", \"[)\", \"(]\", and \"()\".")),
    })
}

/// A range or multirange type's oid, also under a domain
fn result_type(ty: &DataType) -> u32 {
    crate::pgtype::base_type(ty).oid()
}

pub fn call(op: RangeOp, a: &[Datum], ty: &DataType) -> PgResult<Datum> {
    use RangeOp as R;
    match op {
        R::Make => {
            let (lower_inc, upper_inc) = match a.get(2) {
                None => (true, false),
                Some(f) => parse_flags(&f.to_text().ok_or_else(|| data("range constructor flags argument must not be null"))?)?,
            };
            let oid = result_type(ty);
            let bound = |d: &Datum, inc| Bound { val: (!d.is_null()).then(|| d.clone()), inc };
            return Ok(range(oid, make(oid, bound(&a[0], lower_inc), bound(&a[1], upper_inc))?));
        }
        _ if a.iter().any(Datum::is_null) => return Ok(Datum::Null),
        _ => {}
    }
    let b = |v: bool| Ok(Datum::Bool(v));
    match op {
        R::MakeMulti => {
            return match a.first() {
                None => multirange(result_type(ty), []),
                Some(Datum::Array(v)) => {
                    if v.items.iter().any(Datum::is_null) {
                        return Err(PgError::new(code::NULL_VALUE_NOT_ALLOWED, "multirange values cannot contain null members"));
                    }
                    let spans = v.items.iter().filter_map(|d| if let Datum::Range(r) = d { Some(r.span.clone()) } else { None });
                    multirange(result_type(ty), spans)
                }
                Some(d) => multirange(result_type(ty), parts(d)?.iter().cloned().map(Some)),
            };
        }
        R::ContainsElem => return b(parts(&a[0])?.iter().any(|r| has_elem(r, &a[1]))),
        R::ElemContainedBy => return b(parts(&a[1])?.iter().any(|r| has_elem(r, &a[0]))),
        R::Subdiff => return Ok(Datum::Float8(subdiff(&a[0], &a[1]))),
        _ => {}
    }
    let x = parts(&a[0])?;
    let lower = x.first().map(|r| &r.0);
    let upper = x.last().map(|r| &r.1);
    match op {
        R::Lower => return Ok(lower.and_then(|l| l.val.clone()).unwrap_or(Datum::Null)),
        R::Upper => return Ok(upper.and_then(|u| u.val.clone()).unwrap_or(Datum::Null)),
        R::Empty => return b(x.is_empty()),
        R::LowerInc => return b(lower.is_some_and(|l| l.inc)),
        R::UpperInc => return b(upper.is_some_and(|u| u.inc)),
        R::LowerInf => return b(lower.is_some_and(|l| l.val.is_none())),
        R::UpperInf => return b(upper.is_some_and(|u| u.val.is_none())),
        R::Merge if a.len() == 1 => {
            // range_merge_from_multirange()
            let oid = range_type(&a[0]);
            return Ok(range(oid, match (lower, upper) {
                (Some(l), Some(u)) => make(oid, l.clone(), u.clone())?,
                _ => None,
            }));
        }
        _ => {}
    }
    let y = parts(&a[1])?;
    let oid = range_type(&a[0]);
    if oid != range_type(&a[1]) {
        return Err(PgError::new("XX000", "range types do not match"));
    }
    let any = !x.is_empty() && !y.is_empty();
    // the bounds of all of it, where neither is empty
    let ends = || (hull(&x[0], &x[x.len() - 1]), hull(&y[0], &y[y.len() - 1]));
    Ok(match op {
        R::Contains => Datum::Bool(contains_all(&a[0], x, y)),
        R::ContainedBy => Datum::Bool(contains_all(&a[1], y, x)),
        R::Overlaps => Datum::Bool(meet(x, y)),
        R::Before => Datum::Bool(any && before(&ends().0, &ends().1)),
        R::After => Datum::Bool(any && before(&ends().1, &ends().0)),
        R::Overleft => Datum::Bool(any && cmp_upper(&x[x.len() - 1].1, &y[y.len() - 1].1) != Ordering::Greater),
        R::Overright => Datum::Bool(any && cmp_lower(&x[0].0, &y[0].0) != Ordering::Less),
        R::Adjacent => Datum::Bool(any && {
            let (x, y) = ends();
            adjacent(oid, &x, &y)?
        }),
        R::Merge => range(oid, match (x.first(), y.first()) {
            (Some(x), Some(y)) => {
                let (l, u) = hull(x, y);
                make(oid, l, u)?
            }
            (x, y) => x.or(y).cloned(),
        }),
        R::Union | R::Intersect | R::Minus => match &a[0] {
            Datum::Multirange(m) => match op {
                R::Union => multirange(m.oid, x.iter().chain(y).cloned().map(Some))?,
                R::Intersect => multirange(m.oid, intersect_all(oid, x, y)?)?,
                _ => multirange(m.oid, minus_all(oid, x, y)?)?,
            },
            _ => range(oid, match (x.first(), y.first()) {
                (Some(x), Some(y)) => match op {
                    R::Union => {
                        if !overlaps(x, y) && !adjacent(oid, x, y)? {
                            return Err(data("result of range union would not be contiguous"));
                        }
                        let (l, u) = hull(x, y);
                        make(oid, l, u)?
                    }
                    R::Intersect => intersect(oid, x, y)?,
                    _ => {
                        if cmp_lower(&x.0, &y.0) == Ordering::Less && cmp_upper(&x.1, &y.1) == Ordering::Greater {
                            return Err(data("result of range difference would not be contiguous"));
                        }
                        let (l, r) = split(oid, x, y)?;
                        l.or(r)
                    }
                },
                (x, y) if op == R::Union => x.or(y).cloned(),
                (x, _) if op == R::Minus => x.cloned(),
                _ => None,
            }),
        },
        _ => return Err(PgError::new("XX000", "unexpected range function")),
    })
}

/// Does `x` contain `y`? A range that contains the bounds of a multirange
/// contains what is between them, too
fn contains_all(whole: &Datum, x: &[Pair], y: &[Pair]) -> bool {
    match (y.first(), y.last()) {
        (Some(f), Some(l)) if matches!(whole, Datum::Range(_)) => x.first().is_some_and(|x| contains(x, &hull(f, l))),
        _ => y.iter().all(|y| find(x, y).is_some_and(|x| contains(x, y))),
    }
}

/// multirange_bsearch_match(): the first of the ranges that is not before
/// this one
fn find<'a>(v: &'a [Pair], r: &Pair) -> Option<&'a Pair> {
    v.get(v.partition_point(|x| before(x, r)))
}

fn meet(x: &[Pair], y: &[Pair]) -> bool {
    let (few, many) = if x.len() < y.len() { (x, y) } else { (y, x) };
    few.iter().any(|r| find(many, r).is_some_and(|o| overlaps(o, r)))
}

/// multirange_intersect_internal()
fn intersect_all(oid: u32, x: &[Pair], y: &[Pair]) -> PgResult<Vec<Span>> {
    let (mut i, mut j, mut out) = (0, 0, Vec::new());
    while let (Some(a), Some(b)) = (x.get(i), y.get(j)) {
        out.push(intersect(oid, a, b)?);
        if cmp_upper(&a.1, &b.1) == Ordering::Less {
            i += 1;
        } else {
            j += 1;
        }
    }
    Ok(out)
}

/// multirange_minus_internal()
fn minus_all(oid: u32, x: &[Pair], y: &[Pair]) -> PgResult<Vec<Span>> {
    let mut out = Vec::new();
    for a in x {
        let mut rest = Some(a.clone());
        for b in &y[y.partition_point(|b| before(b, a))..] {
            let Some(r) = &rest else { break };
            if before(r, b) {
                break;
            }
            let (l, after) = split(oid, r, b)?;
            out.push(l);
            rest = after;
        }
        out.push(rest);
    }
    Ok(out)
}

/// multirange_minus_multi(): no row for nothing
pub fn multirange_minus_multi(a: &Datum, b: &Datum) -> PgResult<Vec<Datum>> {
    let d = call(RangeOp::Minus, &[a.clone(), b.clone()], &DataType::Void)?;
    Ok(if parts(&d)?.is_empty() { vec![] } else { vec![d] })
}

/// multirange_unnest()
pub fn unnest(m: &MultirangeVal) -> Vec<Datum> {
    let oid = pgcat::get_multirange_range(m.oid);
    m.ranges.iter().map(|r| range(oid, Some(r.clone()))).collect()
}

/// range_agg(): of ranges or multiranges, None: there was no value
pub fn range_agg(vals: &[Datum], oid: u32) -> PgResult<Datum> {
    let mut v = Vec::new();
    let mut any = false;
    for d in vals.iter().filter(|d| !d.is_null()) {
        any = true;
        v.extend(parts(d)?.iter().cloned().map(Some));
    }
    if any { multirange(oid, v) } else { Ok(Datum::Null) }
}

/// The first and the last bound of what a value has; None: it is empty
pub fn whole(d: &Datum) -> Option<Pair> {
    let p = parts(d).ok()?;
    Some((p.first()?.0.clone(), p.last()?.1.clone()))
}

/// The difference of two values by the subtype_diff of a type of ranges
pub fn distance(oid: u32, a: &Datum, b: &Datum) -> Option<f64> {
    let has = oid < pgcat::FIRST_NORMAL_OID || crate::pgtype::get(oid).is_some_and(|t| t.range().is_some_and(|r| r.diff != 0));
    // (that of textrange and the like is nothing)
    has.then(|| subdiff(a, b)).filter(|d| !d.is_nan())
}

/// How long it is by the type's subtype_diff; 1 without that function
pub fn length(oid: u32, (l, u): &Pair) -> f64 {
    let (Some(l), Some(u)) = (&l.val, &u.val) else { return f64::INFINITY };
    // (users' types: only the difference of numbers and times)
    let has = oid < pgcat::FIRST_NORMAL_OID || crate::pgtype::get(oid).is_some_and(|t| t.range().is_some_and(|r| r.diff != 0));
    if has { subdiff(u, l) } else { 1.0 }
}

fn subdiff(a: &Datum, b: &Datum) -> f64 {
    match (a, b) {
        (Datum::Numeric(x), Datum::Numeric(y)) => x.sub(y).map_or(f64::INFINITY, |d| d.to_f64()),
        (Datum::Date(x), Datum::Date(y)) => *x as f64 - *y as f64,
        (Datum::Timestamp(x), Datum::Timestamp(y)) | (Datum::TimestampTz(x), Datum::TimestampTz(y)) => (*x as f64 - *y as f64) / 1e6,
        _ => a.as_f64().unwrap_or(0.0) - b.as_f64().unwrap_or(0.0),
    }
}


#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{datum_from_text, ArrayVal};

    fn array(items: Vec<Datum>, oid: u32) -> Datum {
        ArrayVal::new(items, &DataType::Range(oid))
    }

    fn r(s: &str) -> Datum {
        datum_from_text(s, &DataType::Range(3904)).unwrap()
    }
    fn m(s: &str) -> Datum {
        datum_from_text(s, &DataType::Multirange(4451)).unwrap()
    }
    fn t(op: RangeOp, a: Datum, b: Datum) -> String {
        call(op, &[a, b], &DataType::Void).map_or_else(|e| e.message.clone(), |d| d.to_text().unwrap())
    }

    #[test]
    fn canonical_forms() {
        assert_eq!(r(" ( 1 , 4 ] ").to_text().unwrap(), "[2,5)");
        assert_eq!(r("(1,2)").to_text().unwrap(), "empty");
        assert_eq!(r("(,5]").to_text().unwrap(), "(,6)");
        assert_eq!(m("{[1,3), [3,5) ,[10,20),empty,[12,30]}").to_text().unwrap(), "{[1,5),[10,31)}");
        let v = call(RangeOp::MakeMulti, &[array(vec![r("[5,6)"), r("[1,2)")], 3904)], &DataType::Multirange(4451)).unwrap();
        assert_eq!(v.to_text().unwrap(), "{[1,2),[5,6)}");
    }

    #[test]
    fn operations() {
        use RangeOp as R;
        assert_eq!(t(R::Minus, r("[1,10)"), r("[3,5)")), "result of range difference would not be contiguous");
        assert_eq!(t(R::Minus, r("[1,10)"), r("[5,20)")), "[1,5)");
        assert_eq!(t(R::Union, r("[1,3)"), r("[3,5)")), "[1,5)");
        assert_eq!(t(R::Adjacent, r("[1,3)"), r("[3,5)")), "t");
        assert_eq!(t(R::Minus, m("{[1,10),[20,30)}"), m("{[3,5),[8,22),[25,26)}")), "{[1,3),[5,8),[22,25),[26,30)}");
        assert_eq!(t(R::Intersect, m("{[1,10),[20,30)}"), m("{[3,5),[8,22),[25,26)}")), "{[3,5),[8,10),[20,22),[25,26)}");
        assert_eq!(t(R::Contains, r("[1,30)"), m("{[3,5),[8,22)}")), "t");
        assert_eq!(t(R::Contains, m("{[1,6),[7,30)}"), r("[3,9)")), "f");
    }
}
