//! Port of src/backend/utils/adt/geo_ops.c (PostgreSQL 19.0): points, line
//! segments, lines, boxes, paths, polygons and circles.
//!
//! The functions have the names and the order of steps of the C ones, since
//! the results of comparisons within EPSILON depend on both.
//!
//! Portions Copyright (c) 1996-2026, PostgreSQL Global Development Group
//! Portions Copyright (c) 1994, Regents of the University of California

use crate::adt::float::{ArithKind, float8_arith, float8in_internal, float8out};
use crate::error::{PgError, PgResult, code};
use crate::types::Datum;
use std::cmp::Ordering;
use std::sync::Arc;

pub const EPSILON: f64 = 1.0E-06;

/// The types, with their pg_type oids
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum GeoType {
    Point = 600,
    Lseg = 601,
    Path = 602,
    Box = 603,
    Polygon = 604,
    Line = 628,
    Circle = 718,
}

impl GeoType {
    pub const ALL: [GeoType; 7] = [GeoType::Point, GeoType::Lseg, GeoType::Path, GeoType::Box, GeoType::Polygon, GeoType::Line, GeoType::Circle];

    pub fn oid(self) -> u32 {
        self as u32
    }

    pub fn from_oid(oid: u32) -> Option<GeoType> {
        Self::ALL.into_iter().find(|t| t.oid() == oid)
    }

    pub fn array_oid(self) -> u32 {
        match self {
            GeoType::Point => 1017,
            GeoType::Lseg => 1018,
            GeoType::Path => 1019,
            GeoType::Box => 1020,
            GeoType::Polygon => 1027,
            GeoType::Line => 629,
            GeoType::Circle => 719,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            GeoType::Point => "point",
            GeoType::Lseg => "lseg",
            GeoType::Path => "path",
            GeoType::Box => "box",
            GeoType::Polygon => "polygon",
            GeoType::Line => "line",
            GeoType::Circle => "circle",
        }
    }

    pub fn array_name(self) -> &'static str {
        match self {
            GeoType::Point => "_point",
            GeoType::Lseg => "_lseg",
            GeoType::Path => "_path",
            GeoType::Box => "_box",
            GeoType::Polygon => "_polygon",
            GeoType::Line => "_line",
            GeoType::Circle => "_circle",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Point {
    pub x: f64,
    pub y: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Lseg {
    pub p: [Point; 2],
}

/// Ax + By + C = 0
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Line {
    pub a: f64,
    pub b: f64,
    pub c: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Rect {
    pub high: Point,
    pub low: Point,
}

#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Circle {
    pub center: Point,
    pub radius: f64,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Path {
    pub closed: bool,
    pub p: Vec<Point>,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Polygon {
    pub bound: Rect,
    pub p: Vec<Point>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Geo {
    Point(Point),
    Lseg(Lseg),
    Path(Path),
    Box(Rect),
    Polygon(Polygon),
    Line(Line),
    Circle(Circle),
}

// ----------------------------------------------------------------------
// float.h and geo_decls.h
// ----------------------------------------------------------------------

fn pl(a: f64, b: f64) -> PgResult<f64> {
    float8_arith(ArithKind::Add, a, b)
}
fn mi(a: f64, b: f64) -> PgResult<f64> {
    float8_arith(ArithKind::Sub, a, b)
}
fn mul(a: f64, b: f64) -> PgResult<f64> {
    float8_arith(ArithKind::Mul, a, b)
}
fn div(a: f64, b: f64) -> PgResult<f64> {
    float8_arith(ArithKind::Div, a, b)
}
/// float8_eq() and the others: NaN is equal to itself and above the rest
fn eq(a: f64, b: f64) -> bool {
    if a.is_nan() { b.is_nan() } else { !b.is_nan() && a == b }
}
fn lt(a: f64, b: f64) -> bool {
    if b.is_nan() { !a.is_nan() } else { !a.is_nan() && a < b }
}
fn gt(a: f64, b: f64) -> bool {
    if a.is_nan() { !b.is_nan() } else { !b.is_nan() && a > b }
}
fn min(a: f64, b: f64) -> f64 {
    if lt(a, b) { a } else { b }
}
fn max(a: f64, b: f64) -> f64 {
    if gt(a, b) { a } else { b }
}

fn fp_zero(a: f64) -> bool {
    a.abs() <= EPSILON
}
fn fp_eq(a: f64, b: f64) -> bool {
    a == b || (a - b).abs() <= EPSILON
}
fn fp_ne(a: f64, b: f64) -> bool {
    a != b && (a - b).abs() > EPSILON
}
fn fp_lt(a: f64, b: f64) -> bool {
    a + EPSILON < b
}
fn fp_le(a: f64, b: f64) -> bool {
    a <= b + EPSILON
}
fn fp_gt(a: f64, b: f64) -> bool {
    a > b + EPSILON
}
fn fp_ge(a: f64, b: f64) -> bool {
    a + EPSILON >= b
}

// ----------------------------------------------------------------------
// Input and output
// ----------------------------------------------------------------------

/// A string that is read, as a C string: 0 after its end
struct Input<'a> {
    s: &'a str,
    at: usize,
    ty: &'static str,
}

impl Input<'_> {
    fn peek(&self) -> u8 {
        self.at(self.at)
    }
    fn at(&self, i: usize) -> u8 {
        self.s.as_bytes().get(i).copied().unwrap_or(0)
    }
    /// isspace()
    fn space(c: u8) -> bool {
        matches!(c, b' ' | b'\t' | b'\n' | b'\r' | 0x0b | 0x0c)
    }
    fn skip(&mut self) {
        while Self::space(self.peek()) {
            self.at += 1;
        }
    }
    fn after_space(&self, mut i: usize) -> usize {
        while Self::space(self.at(i)) {
            i += 1;
        }
        i
    }
    /// strrchr(str, c) == str
    fn is_last(&self, c: u8) -> bool {
        self.s.as_bytes()[self.at..].iter().rposition(|x| *x == c) == Some(0)
    }
    fn fail(&self) -> PgError {
        PgError::new(code::INVALID_TEXT_REPRESENTATION, format!("invalid input syntax for type {}: \"{}\"", self.ty, self.s))
    }
    fn expect(&mut self, c: u8) -> PgResult<()> {
        if self.peek() != c {
            return Err(self.fail());
        }
        self.at += 1;
        Ok(())
    }
    fn end(&self) -> PgResult<()> {
        if self.peek() == 0 { Ok(()) } else { Err(self.fail()) }
    }

    /// single_decode()
    fn single(&mut self) -> PgResult<f64> {
        let (v, end) = float8in_internal(self.s, self.at, self.ty)?;
        self.at = end;
        Ok(v)
    }

    /// pair_decode(), which leaves the end to the caller
    fn pair(&mut self) -> PgResult<Point> {
        self.skip();
        let delim = self.peek() == b'(';
        if delim {
            self.at += 1;
        }
        let x = self.single()?;
        self.expect(b',')?;
        let y = self.single()?;
        if delim {
            self.expect(b')')?;
            self.skip();
        }
        Ok(Point { x, y })
    }

    /// path_decode(): the points, and is it open?
    fn path(&mut self, opentype: bool, npts: usize) -> PgResult<(Vec<Point>, bool)> {
        let mut depth = 0;
        self.skip();
        let open = self.peek() == b'[';
        if open {
            if !opentype {
                return Err(self.fail());
            }
            depth += 1;
            self.at += 1;
        } else if self.peek() == b'(' {
            let cp = self.after_space(self.at + 1);
            // nested delimiters with only one point?, or only one of them
            if self.at(cp) == b'(' || self.is_last(b'(') {
                depth += 1;
                self.at = cp;
            }
        }
        let mut p = Vec::with_capacity(npts.min(4096));
        for _ in 0..npts {
            p.push(self.pair()?);
            if self.peek() == b',' {
                self.at += 1;
            }
        }
        while depth > 0 {
            if self.peek() == b')' || (self.peek() == b']' && open && depth == 1) {
                depth -= 1;
                self.at += 1;
                self.skip();
            } else {
                return Err(self.fail());
            }
        }
        Ok((p, open))
    }

    /// pair_count(): None if the number of coordinates is odd
    fn pairs(&self) -> Option<usize> {
        let n = self.s.bytes().filter(|c| *c == b',').count();
        (n % 2 == 1).then_some(n.div_ceil(2))
    }
}

/// The input functions of the types
pub fn input(ty: GeoType, s: &str) -> PgResult<Geo> {
    let mut i = Input { s, at: 0, ty: ty.name() };
    Ok(match ty {
        GeoType::Point => {
            let p = i.pair()?;
            i.end()?;
            Geo::Point(p)
        }
        GeoType::Lseg => {
            let (p, _) = i.path(true, 2)?;
            i.end()?;
            Geo::Lseg(Lseg { p: [p[0], p[1]] })
        }
        GeoType::Box => {
            let (p, _) = i.path(false, 2)?;
            i.end()?;
            Geo::Box(ordered(p[0], p[1]))
        }
        GeoType::Line => {
            i.skip();
            if i.peek() == b'{' {
                // line_decode()
                i.at += 1;
                let a = i.single()?;
                i.expect(b',')?;
                let b = i.single()?;
                i.expect(b',')?;
                let c = i.single()?;
                i.expect(b'}')?;
                i.skip();
                i.end()?;
                if fp_zero(a) && fp_zero(b) {
                    return Err(no_line(code::INVALID_TEXT_REPRESENTATION));
                }
                Geo::Line(Line { a, b, c })
            } else {
                let (p, _) = i.path(true, 2)?;
                i.end()?;
                if point_eq_point(&p[0], &p[1]) {
                    return Err(PgError::new(code::INVALID_TEXT_REPRESENTATION, "invalid line specification: must be two distinct points"));
                }
                Geo::Line(line_construct(&p[0], point_sl(&p[0], &p[1])?)?)
            }
        }
        GeoType::Path => {
            let npts = i.pairs().ok_or_else(|| i.fail())?;
            i.skip();
            // skip single leading paren
            let depth = i.peek() == b'(' && i.is_last(b'(');
            if depth {
                i.at += 1;
            }
            let (p, open) = i.path(true, npts)?;
            if depth {
                i.expect(b')')?;
                i.skip();
            }
            i.end()?;
            Geo::Path(Path { closed: !open, p })
        }
        GeoType::Polygon => {
            let npts = i.pairs().ok_or_else(|| i.fail())?;
            let (p, _) = i.path(false, npts)?;
            i.end()?;
            Geo::Polygon(polygon(p))
        }
        GeoType::Circle => {
            let mut depth = 0;
            i.skip();
            if i.peek() == b'<' {
                depth += 1;
                i.at += 1;
            } else if i.peek() == b'(' {
                let cp = i.after_space(i.at + 1);
                if i.at(cp) == b'(' {
                    depth += 1;
                    i.at = cp;
                }
            }
            let center = i.pair()?;
            if i.peek() == b',' {
                i.at += 1;
            }
            let radius = i.single()?;
            // (we have to accept NaN)
            if radius < 0.0 {
                return Err(i.fail());
            }
            while depth > 0 {
                if i.peek() == b')' || (i.peek() == b'>' && depth == 1) {
                    depth -= 1;
                    i.at += 1;
                    i.skip();
                } else {
                    return Err(i.fail());
                }
            }
            i.end()?;
            Geo::Circle(Circle { center, radius })
        }
    })
}

fn no_line(state: &'static str) -> PgError {
    PgError::new(state, "invalid line specification: A and B cannot both be zero")
}

/// path_encode()
fn encode(p: &[Point], open: &str, close: &str) -> String {
    let pairs: Vec<String> = p.iter().map(|p| format!("({},{})", float8out(p.x), float8out(p.y))).collect();
    format!("{open}{}{close}", pairs.join(","))
}

/// The output functions
pub fn output(g: &Geo) -> String {
    match g {
        Geo::Point(p) => encode(&[*p], "", ""),
        Geo::Lseg(l) => encode(&l.p, "[", "]"),
        Geo::Box(b) => encode(&[b.high, b.low], "", ""),
        Geo::Path(p) if p.closed => encode(&p.p, "(", ")"),
        Geo::Path(p) => encode(&p.p, "[", "]"),
        Geo::Polygon(p) => encode(&p.p, "(", ")"),
        Geo::Line(l) => format!("{{{},{},{}}}", float8out(l.a), float8out(l.b), float8out(l.c)),
        Geo::Circle(c) => format!("<{},{}>", encode(&[c.center], "", ""), float8out(c.radius)),
    }
}

/// The numbers of a value, in the order of its binary format
fn numbers(g: &Geo) -> Vec<f64> {
    let of = |p: &[Point]| p.iter().flat_map(|p| [p.x, p.y]).collect::<Vec<f64>>();
    match g {
        Geo::Point(p) => vec![p.x, p.y],
        Geo::Lseg(l) => of(&l.p),
        Geo::Box(b) => of(&[b.high, b.low]),
        Geo::Path(p) => of(&p.p),
        Geo::Polygon(p) => of(&p.p),
        Geo::Line(l) => vec![l.a, l.b, l.c],
        Geo::Circle(c) => vec![c.center.x, c.center.y, c.radius],
    }
}

/// The send functions
pub fn send(g: &Geo) -> Vec<u8> {
    let mut out = Vec::new();
    match g {
        Geo::Path(p) => {
            out.push(p.closed as u8);
            out.extend((p.p.len() as i32).to_be_bytes());
        }
        Geo::Polygon(p) => out.extend((p.p.len() as i32).to_be_bytes()),
        _ => {}
    }
    numbers(g).iter().for_each(|v| out.extend(v.to_be_bytes()));
    out
}

/// The receive functions
pub fn recv(ty: GeoType, b: &[u8]) -> PgResult<Geo> {
    let bad = |m: &str| PgError::new("22P03", m);
    let short = || PgError::new("08P01", "insufficient data left in message");
    let (mut closed, mut n, mut rest) = (false, None, b);
    if ty == GeoType::Path {
        closed = *rest.first().ok_or_else(short)? != 0;
        rest = &rest[1..];
    }
    if matches!(ty, GeoType::Path | GeoType::Polygon) {
        let k = i32::from_be_bytes(rest.get(..4).ok_or_else(short)?.try_into().expect("four bytes"));
        if k <= 0 || k as i64 >= (i32::MAX as i64 - 40) / 16 {
            return Err(bad(&format!("invalid number of points in external \"{}\" value", ty.name())));
        }
        (n, rest) = (Some(k as usize), &rest[4..]);
    }
    let want = 8 * match ty {
        GeoType::Point => 2,
        GeoType::Lseg | GeoType::Box => 4,
        GeoType::Line | GeoType::Circle => 3,
        GeoType::Path | GeoType::Polygon => 2 * n.unwrap_or(0),
    };
    if rest.len() < want {
        return Err(short());
    }
    if rest.len() > want {
        return Err(bad("incorrect binary data format"));
    }
    let v: Vec<f64> = rest.chunks_exact(8).map(|c| f64::from_be_bytes(c.try_into().expect("eight bytes"))).collect();
    from_numbers(ty, closed, &v, false).ok_or_else(|| match ty {
        GeoType::Line => no_line("22P03"),
        _ => bad("invalid radius in external \"circle\" value"),
    })
}

/// `stored`: as they were, without a check
fn from_numbers(ty: GeoType, closed: bool, v: &[f64], stored: bool) -> Option<Geo> {
    let p: Vec<Point> = v.chunks_exact(2).map(|c| Point { x: c[0], y: c[1] }).collect();
    Some(match ty {
        GeoType::Point => Geo::Point(*p.first()?),
        GeoType::Lseg => Geo::Lseg(Lseg { p: [*p.first()?, *p.get(1)?] }),
        GeoType::Box if stored => Geo::Box(Rect { high: *p.first()?, low: *p.get(1)? }),
        GeoType::Box => Geo::Box(ordered(*p.first()?, *p.get(1)?)),
        GeoType::Path => Geo::Path(Path { closed, p }),
        GeoType::Polygon if p.is_empty() => return None,
        GeoType::Polygon => Geo::Polygon(polygon(p)),
        GeoType::Line => {
            let [a, b, c] = *v else { return None };
            if !stored && fp_zero(a) && fp_zero(b) {
                return None;
            }
            Geo::Line(Line { a, b, c })
        }
        GeoType::Circle => {
            let [x, y, radius] = *v else { return None };
            if !stored && radius < 0.0 {
                return None;
            }
            Geo::Circle(Circle { center: Point { x, y }, radius })
        }
    })
}

/// A value as the storage has it
pub fn to_stored(g: &Geo) -> Vec<u8> {
    let mut out = vec![type_of(g) as u32 as u16 as u8, ((type_of(g) as u32) >> 8) as u8, matches!(g, Geo::Path(Path { closed: true, .. })) as u8];
    numbers(g).iter().for_each(|v| out.extend(v.to_le_bytes()));
    out
}

pub fn from_stored(b: &[u8]) -> Option<Geo> {
    let ty = GeoType::from_oid(*b.first()? as u32 | (*b.get(1)? as u32) << 8)?;
    let v: Vec<f64> = b.get(3..)?.chunks_exact(8).map(|c| f64::from_le_bytes(c.try_into().expect("eight bytes"))).collect();
    from_numbers(ty, b[2] != 0, &v, true)
}

pub fn type_of(g: &Geo) -> GeoType {
    match g {
        Geo::Point(_) => GeoType::Point,
        Geo::Lseg(_) => GeoType::Lseg,
        Geo::Path(_) => GeoType::Path,
        Geo::Box(_) => GeoType::Box,
        Geo::Polygon(_) => GeoType::Polygon,
        Geo::Line(_) => GeoType::Line,
        Geo::Circle(_) => GeoType::Circle,
    }
}

/// VARSIZE() or the length of the type
pub fn size(g: &Geo) -> usize {
    match g {
        Geo::Path(p) => 16 + 16 * p.p.len(),
        Geo::Polygon(p) => 40 + 16 * p.p.len(),
        g => 8 * numbers(g).len(),
    }
}

/// ieee_float32_to_uint32(): integers in the order of the numbers
fn ordered_bits(v: f64) -> u32 {
    let f = v as f32;
    if f.is_nan() {
        return u32::MAX;
    }
    // (-0 is 0)
    let i = (f + 0.0).to_bits();
    if i & 0x8000_0000 != 0 { i ^ 0xffff_ffff } else { i | 0x8000_0000 }
}

/// point_zorder_internal(): the bits of both coordinates in turn
fn zorder(p: &Point) -> u64 {
    let spread = |v: u32| {
        let mut n = v as u64;
        n = (n | (n << 16)) & 0x0000_FFFF_0000_FFFF;
        n = (n | (n << 8)) & 0x00FF_00FF_00FF_00FF;
        n = (n | (n << 4)) & 0x0F0F_0F0F_0F0F_0F0F;
        n = (n | (n << 2)) & 0x3333_3333_3333_3333;
        (n | (n << 1)) & 0x5555_5555_5555_5555
    };
    spread(ordered_bits(p.x)) | (spread(ordered_bits(p.y)) << 1)
}

/// An order for the entries of an index: what is near is mostly on the same
/// page (gist_bbox_zorder_cmp()). The types have none in SQL
pub fn cmp(a: &Geo, b: &Geo) -> Ordering {
    let place = |g: &Geo| match g {
        Geo::Point(p) => zorder(p),
        Geo::Box(b) => zorder(&Point { x: (b.high.x + b.low.x) / 2.0, y: (b.high.y + b.low.y) / 2.0 }),
        Geo::Polygon(p) => zorder(&Point { x: (p.bound.high.x + p.bound.low.x) / 2.0, y: (p.bound.high.y + p.bound.low.y) / 2.0 }),
        Geo::Circle(c) => zorder(&c.center),
        _ => 0,
    };
    (type_of(a) as u32).cmp(&(type_of(b) as u32)).then_with(|| place(a).cmp(&place(b))).then_with(|| {
        let closed = |g: &Geo| matches!(g, Geo::Path(p) if p.closed);
        let (x, y) = (numbers(a), numbers(b));
        let by_number = x.iter().zip(&y).map(|(a, b)| a.total_cmp(b)).find(|o| o.is_ne()).unwrap_or(Ordering::Equal);
        by_number.then(x.len().cmp(&y.len())).then(closed(a).cmp(&closed(b)))
    })
}

pub fn datum(g: Geo) -> Datum {
    Datum::Geo(Arc::new(g))
}

// ----------------------------------------------------------------------
// Points
// ----------------------------------------------------------------------

fn point_eq_point(p: &Point, q: &Point) -> bool {
    if [p.x, p.y, q.x, q.y].iter().any(|v| v.is_nan()) {
        return eq(p.x, q.x) && eq(p.y, q.y);
    }
    fp_eq(p.x, q.x) && fp_eq(p.y, q.y)
}

pub fn point_dt(p: &Point, q: &Point) -> PgResult<f64> {
    Ok(mi(p.x, q.x)?.hypot(mi(p.y, q.y)?))
}

/// The slope of the line through two points
fn point_sl(p: &Point, q: &Point) -> PgResult<f64> {
    if fp_eq(p.x, q.x) {
        return Ok(f64::INFINITY);
    }
    if fp_eq(p.y, q.y) {
        return Ok(0.0);
    }
    div(mi(p.y, q.y)?, mi(p.x, q.x)?)
}

/// The slope of a line that is perpendicular to it
fn point_invsl(p: &Point, q: &Point) -> PgResult<f64> {
    if fp_eq(p.x, q.x) {
        return Ok(0.0);
    }
    if fp_eq(p.y, q.y) {
        return Ok(f64::INFINITY);
    }
    div(mi(p.x, q.x)?, mi(q.y, p.y)?)
}

fn point_add_point(p: &Point, q: &Point) -> PgResult<Point> {
    Ok(Point { x: pl(p.x, q.x)?, y: pl(p.y, q.y)? })
}
fn point_sub_point(p: &Point, q: &Point) -> PgResult<Point> {
    Ok(Point { x: mi(p.x, q.x)?, y: mi(p.y, q.y)? })
}
fn point_mul_point(p: &Point, q: &Point) -> PgResult<Point> {
    Ok(Point { x: mi(mul(p.x, q.x)?, mul(p.y, q.y)?)?, y: pl(mul(p.x, q.y)?, mul(p.y, q.x)?)? })
}
fn point_div_point(p: &Point, q: &Point) -> PgResult<Point> {
    let d = pl(mul(q.x, q.x)?, mul(q.y, q.y)?)?;
    Ok(Point { x: div(pl(mul(p.x, q.x)?, mul(p.y, q.y)?)?, d)?, y: div(mi(mul(p.y, q.x)?, mul(p.x, q.y)?)?, d)? })
}

/// 0: outside, 1: inside, 2: on the edge
fn point_inside(p: &Point, plist: &[Point]) -> PgResult<i32> {
    let x0 = mi(plist[0].x, p.x)?;
    let y0 = mi(plist[0].y, p.y)?;
    let (mut prev_x, mut prev_y) = (x0, y0);
    let mut total = 0;
    for q in &plist[1..] {
        let x = mi(q.x, p.x)?;
        let y = mi(q.y, p.y)?;
        let Some(cross) = lseg_crossing(x, y, prev_x, prev_y)? else { return Ok(2) };
        total += cross;
        (prev_x, prev_y) = (x, y);
    }
    let Some(cross) = lseg_crossing(x0, y0, prev_x, prev_y)? else { return Ok(2) };
    Ok((total + cross != 0) as i32)
}

/// How often the segment crosses the positive X axis; None: the origin is
/// on it (POINT_ON_POLYGON)
fn lseg_crossing(x: f64, y: f64, prev_x: f64, prev_y: f64) -> PgResult<Option<i32>> {
    if fp_zero(y) {
        // y == 0, on X axis
        return Ok(if fp_zero(x) {
            None
        } else if fp_gt(x, 0.0) {
            if fp_zero(prev_y) {
                if fp_gt(prev_x, 0.0) { Some(0) } else { None }
            } else {
                Some(if fp_lt(prev_y, 0.0) { 1 } else { -1 })
            }
        } else if fp_zero(prev_y) {
            if fp_lt(prev_x, 0.0) { Some(0) } else { None }
        } else {
            Some(0)
        });
    }
    // compute y crossing direction from previous point
    let sign = if fp_gt(y, 0.0) { 1 } else { -1 };
    if fp_zero(prev_y) {
        return Ok(Some(if fp_lt(prev_x, 0.0) { 0 } else { sign }));
    }
    if (sign < 0 && fp_lt(prev_y, 0.0)) || (sign > 0 && fp_gt(prev_y, 0.0)) {
        // both above or below X axis
        return Ok(Some(0));
    }
    // y crosses X axis
    if fp_ge(x, 0.0) && fp_gt(prev_x, 0.0) {
        return Ok(Some(2 * sign));
    }
    if fp_lt(x, 0.0) && fp_le(prev_x, 0.0) {
        return Ok(Some(0));
    }
    // x crosses Y axis
    let z = mi(mul(mi(x, prev_x)?, y)?, mul(mi(y, prev_y)?, x)?)?;
    if fp_zero(z) {
        return Ok(None);
    }
    if (sign < 0 && fp_lt(z, 0.0)) || (sign > 0 && fp_gt(z, 0.0)) {
        return Ok(Some(0));
    }
    Ok(Some(2 * sign))
}

// ----------------------------------------------------------------------
// Lines
// ----------------------------------------------------------------------

fn line_construct(pt: &Point, m: f64) -> PgResult<Line> {
    Ok(if m.is_infinite() {
        // vertical - use "x = C"
        Line { a: -1.0, b: 0.0, c: pt.x }
    } else if m == 0.0 {
        // horizontal - use "y = C"
        Line { a: 0.0, b: -1.0, c: pt.y }
    } else {
        // use "mx - y + yinter = 0"
        let c = mi(pt.y, mul(m, pt.x)?)?;
        // (no -0)
        Line { a: m, b: -1.0, c: if c == 0.0 { 0.0 } else { c } }
    })
}

fn line_sl(l: &Line) -> PgResult<f64> {
    if fp_zero(l.a) {
        return Ok(0.0);
    }
    if fp_zero(l.b) {
        return Ok(f64::INFINITY);
    }
    div(l.a, -l.b)
}

fn line_invsl(l: &Line) -> PgResult<f64> {
    if fp_zero(l.a) {
        return Ok(f64::INFINITY);
    }
    if fp_zero(l.b) {
        return Ok(0.0);
    }
    div(l.b, l.a)
}

fn line_interpt_line(l1: &Line, l2: &Line) -> PgResult<Option<Point>> {
    let (x, y);
    if !fp_zero(l1.b) {
        if fp_eq(l2.a, mul(l1.a, div(l2.b, l1.b)?)?) {
            return Ok(None);
        }
        x = div(mi(mul(l1.b, l2.c)?, mul(l2.b, l1.c)?)?, mi(mul(l1.a, l2.b)?, mul(l2.a, l1.b)?)?)?;
        y = div(-pl(mul(l1.a, x)?, l1.c)?, l1.b)?;
    } else if !fp_zero(l2.b) {
        if fp_eq(l1.a, mul(l2.a, div(l1.b, l2.b)?)?) {
            return Ok(None);
        }
        x = div(mi(mul(l2.b, l1.c)?, mul(l1.b, l2.c)?)?, mi(mul(l2.a, l1.b)?, mul(l1.a, l2.b)?)?)?;
        y = div(-pl(mul(l2.a, x)?, l2.c)?, l2.b)?;
    } else {
        return Ok(None);
    }
    // (no -0)
    Ok(Some(Point { x: if x == 0.0 { 0.0 } else { x }, y: if y == 0.0 { 0.0 } else { y } }))
}

fn line_contain_point(l: &Line, p: &Point) -> PgResult<bool> {
    Ok(fp_zero(pl(pl(mul(l.a, p.x)?, mul(l.b, p.y)?)?, l.c)?))
}

/// The distance, and the point of the line that is closest
fn line_closept_point(l: &Line, p: &Point) -> PgResult<(f64, Point)> {
    // we drop a perpendicular to find the intersection point
    let tmp = line_construct(p, line_invsl(l)?)?;
    match line_interpt_line(&tmp, l)? {
        None => Ok((f64::NAN, *p)),
        Some(c) => Ok((point_dt(&c, p)?, c)),
    }
}

fn line_eq(l1: &Line, l2: &Line) -> PgResult<bool> {
    // If any NaNs are involved, insist on exact equality
    if [l1.a, l1.b, l1.c, l2.a, l2.b, l2.c].iter().any(|v| v.is_nan()) {
        return Ok(eq(l1.a, l2.a) && eq(l1.b, l2.b) && eq(l1.c, l2.c));
    }
    // Otherwise, lines whose parameters are proportional are the same
    let ratio = if !fp_zero(l2.a) {
        div(l1.a, l2.a)?
    } else if !fp_zero(l2.b) {
        div(l1.b, l2.b)?
    } else if !fp_zero(l2.c) {
        div(l1.c, l2.c)?
    } else {
        1.0
    };
    Ok(fp_eq(l1.a, mul(ratio, l2.a)?) && fp_eq(l1.b, mul(ratio, l2.b)?) && fp_eq(l1.c, mul(ratio, l2.c)?))
}

fn line_perp(l1: &Line, l2: &Line) -> PgResult<bool> {
    if fp_zero(l1.a) {
        return Ok(fp_zero(l2.b));
    }
    if fp_zero(l2.a) {
        return Ok(fp_zero(l1.b));
    }
    if fp_zero(l1.b) {
        return Ok(fp_zero(l2.a));
    }
    if fp_zero(l2.b) {
        return Ok(fp_zero(l1.a));
    }
    Ok(fp_eq(div(mul(l1.a, l2.a)?, mul(l1.b, l2.b)?)?, -1.0))
}

fn line_distance(l1: &Line, l2: &Line) -> PgResult<f64> {
    if line_interpt_line(l1, l2)?.is_some() {
        return Ok(0.0);
    }
    let some = |v: f64| !fp_zero(v) && !v.is_nan();
    let ratio = if some(l1.a) && some(l2.a) {
        div(l1.a, l2.a)?
    } else if some(l1.b) && some(l2.b) {
        div(l1.b, l2.b)?
    } else {
        1.0
    };
    div(mi(l1.c, mul(ratio, l2.c)?)?.abs(), l1.a.hypot(l1.b))
}

// ----------------------------------------------------------------------
// Line segments
// ----------------------------------------------------------------------

fn seg(a: &Point, b: &Point) -> Lseg {
    Lseg { p: [*a, *b] }
}

fn lseg_sl(l: &Lseg) -> PgResult<f64> {
    point_sl(&l.p[0], &l.p[1])
}

fn lseg_len(l: &Lseg) -> PgResult<f64> {
    point_dt(&l.p[0], &l.p[1])
}

fn lseg_contain_point(l: &Lseg, p: &Point) -> PgResult<bool> {
    Ok(fp_eq(point_dt(p, &l.p[0])? + point_dt(p, &l.p[1])?, lseg_len(l)?))
}

fn lseg_interpt_line(l: &Lseg, line: &Line) -> PgResult<Option<Point>> {
    // First, we promote the line segment to a line
    let tmp = line_construct(&l.p[0], lseg_sl(l)?)?;
    let Some(p) = line_interpt_line(&tmp, line)? else { return Ok(None) };
    // Then, we check whether the intersection point is on the segment
    if !lseg_contain_point(l, &p)? {
        return Ok(None);
    }
    // If there is an intersection, then check explicitly for matching
    // endpoints since there may be rounding effects
    Ok(Some(if point_eq_point(&l.p[0], &p) {
        l.p[0]
    } else if point_eq_point(&l.p[1], &p) {
        l.p[1]
    } else {
        p
    }))
}

fn lseg_interpt_lseg(l1: &Lseg, l2: &Lseg) -> PgResult<Option<Point>> {
    let tmp = line_construct(&l2.p[0], lseg_sl(l2)?)?;
    let Some(p) = lseg_interpt_line(l1, &tmp)? else { return Ok(None) };
    Ok(lseg_contain_point(l2, &p)?.then_some(p))
}

fn lseg_closept_line(l: &Lseg, line: &Line) -> PgResult<(f64, Point)> {
    if let Some(p) = lseg_interpt_line(l, line)? {
        return Ok((0.0, p));
    }
    let d1 = line_closept_point(line, &l.p[0])?.0;
    let d2 = line_closept_point(line, &l.p[1])?.0;
    Ok(if d1 < d2 { (d1, l.p[0]) } else { (d2, l.p[1]) })
}

fn lseg_closept_point(l: &Lseg, p: &Point) -> PgResult<(f64, Point)> {
    // To find the closest point, we draw a perpendicular line from the
    // point to the line segment
    let tmp = line_construct(p, point_invsl(&l.p[0], &l.p[1])?)?;
    let c = lseg_closept_line(l, &tmp)?.1;
    Ok((point_dt(&c, p)?, c))
}

fn lseg_closept_lseg(on: &Lseg, to: &Lseg) -> PgResult<(f64, Point)> {
    // First, we handle the case when the line segments are intersecting
    if let Some(p) = lseg_interpt_lseg(on, to)? {
        return Ok((0.0, p));
    }
    // Then, we find the closest points from the endpoints of the second
    // segment, and return the closest one
    let mut best = lseg_closept_point(on, &to.p[0])?;
    let b = lseg_closept_point(on, &to.p[1])?;
    if lt(b.0, best.0) {
        best = b;
    }
    // The closest point can still be one of the endpoints
    for p in on.p {
        let d = lseg_closept_point(to, &p)?.0;
        if lt(d, best.0) {
            best = (d, p);
        }
    }
    Ok(best)
}

// ----------------------------------------------------------------------
// Boxes
// ----------------------------------------------------------------------

/// The corners of two points, as box_in() has them
fn ordered(a: Point, b: Point) -> Rect {
    let (mut high, mut low) = (a, b);
    if lt(high.x, low.x) {
        std::mem::swap(&mut high.x, &mut low.x);
    }
    if lt(high.y, low.y) {
        std::mem::swap(&mut high.y, &mut low.y);
    }
    Rect { high, low }
}

fn box_construct(p: &Point, q: &Point) -> Rect {
    let (hx, lx) = if gt(p.x, q.x) { (p.x, q.x) } else { (q.x, p.x) };
    let (hy, ly) = if gt(p.y, q.y) { (p.y, q.y) } else { (q.y, p.y) };
    Rect { high: Point { x: hx, y: hy }, low: Point { x: lx, y: ly } }
}

fn box_ov(a: &Rect, b: &Rect) -> bool {
    fp_le(a.low.x, b.high.x) && fp_le(b.low.x, a.high.x) && fp_le(a.low.y, b.high.y) && fp_le(b.low.y, a.high.y)
}

fn box_contain_box(a: &Rect, b: &Rect) -> bool {
    fp_ge(a.high.x, b.high.x) && fp_le(a.low.x, b.low.x) && fp_ge(a.high.y, b.high.y) && fp_le(a.low.y, b.low.y)
}

fn box_contain_point(b: &Rect, p: &Point) -> bool {
    b.high.x >= p.x && b.low.x <= p.x && b.high.y >= p.y && b.low.y <= p.y
}

fn box_ar(b: &Rect) -> PgResult<f64> {
    mul(mi(b.high.x, b.low.x)?, mi(b.high.y, b.low.y)?)
}

fn box_cn(b: &Rect) -> PgResult<Point> {
    Ok(Point { x: div(pl(b.high.x, b.low.x)?, 2.0)?, y: div(pl(b.high.y, b.low.y)?, 2.0)? })
}

/// Its sides, in the order in which the C functions look at them
fn sides(b: &Rect) -> [Lseg; 4] {
    let left = Point { x: b.low.x, y: b.high.y };
    let right = Point { x: b.high.x, y: b.low.y };
    [seg(&b.low, &left), seg(&b.high, &left), seg(&b.low, &right), seg(&b.high, &right)]
}

fn box_closept_point(b: &Rect, p: &Point) -> PgResult<(f64, Point)> {
    if box_contain_point(b, p) {
        return Ok((0.0, *p));
    }
    closest(b, |s| lseg_closept_point(s, p))
}

fn closest(b: &Rect, f: impl Fn(&Lseg) -> PgResult<(f64, Point)>) -> PgResult<(f64, Point)> {
    let s = sides(b);
    let mut best = f(&s[0])?;
    for s in &s[1..] {
        let d = f(s)?;
        if lt(d.0, best.0) {
            best = d;
        }
    }
    Ok(best)
}

/// Do they overlap? With the point of the segment closest to the center
fn box_interpt_lseg(b: &Rect, l: &Lseg, point: bool) -> PgResult<Option<Point>> {
    let [p, q] = &l.p;
    let lbox = Rect { low: Point { x: min(p.x, q.x), y: min(p.y, q.y) }, high: Point { x: max(p.x, q.x), y: max(p.y, q.y) } };
    // nothing close to overlap? then not going to intersect
    if !box_ov(&lbox, b) {
        return Ok(None);
    }
    let at = if point { lseg_closept_point(l, &box_cn(b)?)?.1 } else { Point::default() };
    // an endpoint of segment is inside box? then clearly intersects
    if box_contain_point(b, p) || box_contain_point(b, q) {
        return Ok(Some(at));
    }
    // pairwise check lseg intersections
    for s in sides(b) {
        if lseg_interpt_lseg(&s, l)?.is_some() {
            return Ok(Some(at));
        }
    }
    Ok(None)
}

fn box_closept_lseg(b: &Rect, l: &Lseg) -> PgResult<(f64, Point)> {
    if let Some(p) = box_interpt_lseg(b, l, true)? {
        return Ok((0.0, p));
    }
    closest(b, |s| lseg_closept_lseg(s, l))
}

/// The box around both
fn bound(a: &Rect, b: &Rect) -> Rect {
    Rect { high: Point { x: max(a.high.x, b.high.x), y: max(a.high.y, b.high.y) }, low: Point { x: min(a.low.x, b.low.x), y: min(a.low.y, b.low.y) } }
}

// ----------------------------------------------------------------------
// Paths and polygons
// ----------------------------------------------------------------------

/// The segments of a path, or of a polygon with `closed`
fn segments(p: &[Point], closed: bool) -> impl Iterator<Item = Lseg> + '_ {
    let last = p.len() - 1;
    (0..p.len()).filter(move |i| closed || *i > 0).map(move |i| seg(&p[if i > 0 { i - 1 } else { last }], &p[i]))
}

fn nearest(all: impl Iterator<Item = PgResult<f64>>) -> PgResult<Option<f64>> {
    let mut best = None;
    for d in all {
        let d = d?;
        if best.is_none_or(|b| lt(d, b)) {
            best = Some(d);
        }
    }
    Ok(best)
}

fn between(a: &[Point], ca: bool, b: &[Point], cb: bool) -> PgResult<Option<f64>> {
    nearest(segments(a, ca).flat_map(|s| segments(b, cb).map(move |t| lseg_closept_lseg(&s, &t).map(|d| d.0))))
}

/// make_bound_box()
fn bound_of(p: &[Point]) -> Rect {
    let (mut high, mut low) = (p[0], p[0]);
    for q in &p[1..] {
        if lt(q.x, low.x) {
            low.x = q.x;
        }
        if gt(q.x, high.x) {
            high.x = q.x;
        }
        if lt(q.y, low.y) {
            low.y = q.y;
        }
        if gt(q.y, high.y) {
            high.y = q.y;
        }
    }
    Rect { high, low }
}

fn polygon(p: Vec<Point>) -> Polygon {
    Polygon { bound: bound_of(&p), p }
}

fn path_inter(a: &Path, b: &Path) -> PgResult<bool> {
    let around = |p: &[Point]| {
        let mut r = Rect { high: p[0], low: p[0] };
        for q in &p[1..] {
            r = Rect { high: Point { x: max(q.x, r.high.x), y: max(q.y, r.high.y) }, low: Point { x: min(q.x, r.low.x), y: min(q.y, r.low.y) } };
        }
        r
    };
    if !box_ov(&around(&a.p), &around(&b.p)) {
        return Ok(false);
    }
    for s in segments(&a.p, a.closed) {
        for t in segments(&b.p, b.closed) {
            if lseg_interpt_lseg(&s, &t)?.is_some() {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

fn on_ppath(pt: &Point, path: &Path) -> PgResult<bool> {
    // -- close open path?
    if path.closed {
        return Ok(point_inside(pt, &path.p)? != 0);
    }
    let mut a = point_dt(pt, &path.p[0])?;
    for w in path.p.windows(2) {
        let b = point_dt(pt, &w[1])?;
        if fp_eq(pl(a, b)?, point_dt(&w[0], &w[1])?) {
            return Ok(true);
        }
        a = b;
    }
    Ok(false)
}

fn path_area(path: &Path) -> PgResult<f64> {
    let mut area = 0.0;
    for (i, p) in path.p.iter().enumerate() {
        let q = &path.p[(i + 1) % path.p.len()];
        area = pl(area, mul(p.x, q.y)?)?;
        area = mi(area, mul(p.y, q.x)?)?;
    }
    div(area.abs(), 2.0)
}

fn dist_ppoly(pt: &Point, poly: &Polygon) -> PgResult<f64> {
    if point_inside(pt, &poly.p)? != 0 {
        return Ok(0.0);
    }
    // initialize distance with segment between first and last points
    let mut result = lseg_closept_point(&seg(&poly.p[0], &poly.p[poly.p.len() - 1]), pt)?.0;
    for w in poly.p.windows(2) {
        let d = lseg_closept_point(&seg(&w[0], &w[1]), pt)?.0;
        if lt(d, result) {
            result = d;
        }
    }
    Ok(result)
}

fn poly_overlap(a: &Polygon, b: &Polygon) -> PgResult<bool> {
    // Quick check by bounding box
    if !box_ov(&a.bound, &b.bound) {
        return Ok(false);
    }
    // Brute-force algorithm - try to find intersected edges, if so then
    // polygons are overlapped else check is one polygon inside other or
    // not by testing single point of them.
    for s in segments(&a.p, true) {
        for t in segments(&b.p, true) {
            if lseg_interpt_lseg(&s, &t)?.is_some() {
                return Ok(true);
            }
        }
    }
    Ok(point_inside(&a.p[0], &b.p)? != 0 || point_inside(&b.p[0], &a.p)? != 0)
}

/// Is the part of a segment that is not on the edge `s` inside?
fn touched_lseg_inside_poly(a: &Point, b: &Point, s: &Lseg, poly: &Polygon, start: usize) -> PgResult<bool> {
    let t = seg(a, b);
    if point_eq_point(a, &s.p[0]) {
        if lseg_contain_point(&t, &s.p[1])? {
            return lseg_inside_poly(b, &s.p[1], poly, start);
        }
    } else if point_eq_point(a, &s.p[1]) {
        if lseg_contain_point(&t, &s.p[0])? {
            return lseg_inside_poly(b, &s.p[0], poly, start);
        }
    } else if lseg_contain_point(&t, &s.p[0])? {
        return lseg_inside_poly(b, &s.p[0], poly, start);
    } else if lseg_contain_point(&t, &s.p[1])? {
        return lseg_inside_poly(b, &s.p[1], poly, start);
    }
    Ok(true) // may be not true, but that will check later
}

fn lseg_inside_poly(a: &Point, b: &Point, poly: &Polygon, start: usize) -> PgResult<bool> {
    // since this function recurses, it could be driven to stack overflow
    crate::stack::check_stack_depth()?;
    let t = seg(a, b);
    let n = poly.p.len();
    let mut s = seg(&poly.p[if start == 0 { n - 1 } else { start - 1 }], &poly.p[0]);
    let (mut res, mut intersection) = (true, false);
    let mut i = start;
    while i < n && res {
        crate::interrupt::check_for_interrupts()?;
        s.p[1] = poly.p[i];
        if lseg_contain_point(&s, &t.p[0])? {
            if lseg_contain_point(&s, &t.p[1])? {
                return Ok(true); // t is contained by s
            }
            // Y-cross
            res = touched_lseg_inside_poly(&t.p[0], &t.p[1], &s, poly, i + 1)?;
        } else if lseg_contain_point(&s, &t.p[1])? {
            res = touched_lseg_inside_poly(&t.p[1], &t.p[0], &s, poly, i + 1)?;
        } else if let Some(p) = lseg_interpt_lseg(&t, &s)? {
            // segments are X-crossing, go to check each subsegment
            intersection = true;
            res = lseg_inside_poly(&t.p[0], &p, poly, i + 1)? && lseg_inside_poly(&t.p[1], &p, poly, i + 1)?;
        }
        s.p[0] = s.p[1];
        i += 1;
    }
    if res && !intersection {
        // if X-intersection wasn't found, then check central point of tested
        // segment. In opposite case we already check all subsegments
        let p = Point { x: div(pl(t.p[0].x, t.p[1].x)?, 2.0)?, y: div(pl(t.p[0].y, t.p[1].y)?, 2.0)? };
        res = point_inside(&p, &poly.p)? != 0;
    }
    Ok(res)
}

fn poly_contain_poly(a: &Polygon, b: &Polygon) -> PgResult<bool> {
    // Quick check to see if contained's bounding box is contained in
    // contains' bb.
    if !box_contain_box(&a.bound, &b.bound) {
        return Ok(false);
    }
    for s in segments(&b.p, true) {
        if !lseg_inside_poly(&s.p[0], &s.p[1], a, 0)? {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Are they the same points, from another start or backwards?
fn plist_same(p: &[Point], q: &[Point]) -> bool {
    let n = p.len();
    if n != q.len() {
        return false;
    }
    (0..n).filter(|&i| point_eq_point(&q[i], &p[0])).any(|i| (1..n).all(|k| point_eq_point(&q[(i + k) % n], &p[k])) || (1..n).all(|k| point_eq_point(&q[(i + n - k) % n], &p[k])))
}

fn poly_to_circle(poly: &Polygon) -> PgResult<Circle> {
    let n = poly.p.len() as f64;
    let mut center = Point::default();
    for p in &poly.p {
        center = point_add_point(&center, p)?;
    }
    center.x = div(center.x, n)?;
    center.y = div(center.y, n)?;
    let mut radius = 0.0;
    for p in &poly.p {
        radius = pl(radius, point_dt(p, &center)?)?;
    }
    Ok(Circle { center, radius: div(radius, n)? })
}

fn circle_poly(npts: i32, c: &Circle) -> PgResult<Polygon> {
    if fp_zero(c.radius) {
        return Err(PgError::new(code::FEATURE_NOT_SUPPORTED, "cannot convert circle with radius zero to polygon"));
    }
    if npts < 2 {
        return Err(PgError::new(code::INVALID_PARAMETER_VALUE, "must request at least 2 points"));
    }
    if npts as i64 * 16 + 40 > i32::MAX as i64 {
        return Err(PgError::new("54000", "too many points requested"));
    }
    let step = div(2.0 * std::f64::consts::PI, npts as f64)?;
    let mut p = Vec::with_capacity(npts as usize);
    for i in 0..npts {
        let angle = mul(step, i as f64)?;
        p.push(Point { x: mi(c.center.x, mul(c.radius, angle.cos())?)?, y: pl(c.center.y, mul(c.radius, angle.sin())?)? });
    }
    Ok(polygon(p))
}

fn circle_ar(c: &Circle) -> PgResult<f64> {
    mul(mul(c.radius, c.radius)?, std::f64::consts::PI)
}

/// The box around a value, for the pages of an index. None: it has none
pub fn bounds(g: &Geo) -> Option<Rect> {
    let b = match g {
        Geo::Point(p) => Rect { high: *p, low: *p },
        Geo::Box(b) => *b,
        Geo::Polygon(p) => p.bound,
        Geo::Circle(c) => {
            let r = |s: f64| Point { x: c.center.x + s * c.radius, y: c.center.y + s * c.radius };
            Rect { high: r(1.0), low: r(-1.0) }
        }
        Geo::Lseg(l) => bound_of(&l.p),
        Geo::Path(p) => bound_of(&p.p),
        Geo::Line(_) => return None,
    };
    [b.high.x, b.high.y, b.low.x, b.low.y].iter().all(|v| !v.is_nan()).then_some(b)
}

pub fn joined(a: &Rect, b: &Rect) -> Rect {
    bound(a, b)
}

/// The distance of a point from a box, for the order of pages: never more
/// than that of anything in it (computeDistance() of gistproc.c)
pub fn box_distance(b: &Rect, p: &Point) -> f64 {
    let out = |v: f64, lo: f64, hi: f64| if v < lo { lo - v } else if v > hi { v - hi } else { 0.0 };
    out(p.x, b.low.x, b.high.x).hypot(out(p.y, b.low.y, b.high.y))
}

// ----------------------------------------------------------------------
// The functions in pg_proc
// ----------------------------------------------------------------------

/// One of FUNCTIONS
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct GeoOp(pub u16);

type Call = fn(&[Datum]) -> PgResult<Datum>;

macro_rules! arg {
    ($name:ident, $kind:ident, $ty:ty) => {
        fn $name(a: &[Datum], i: usize) -> $ty {
            match a.get(i) {
                Some(Datum::Geo(g)) if let Geo::$kind(v) = &**g => v.clone(),
                // (the binder has made it one)
                _ => unreachable!(stringify!($kind)),
            }
        }
    };
}
arg!(pt, Point, Point);
arg!(ls, Lseg, Lseg);
arg!(pa, Path, Path);
arg!(bx, Box, Rect);
arg!(po, Polygon, Polygon);
arg!(li, Line, Line);
arg!(ci, Circle, Circle);

fn num(a: &[Datum], i: usize) -> f64 {
    a.get(i).and_then(Datum::as_f64).unwrap_or(f64::NAN)
}
fn b(v: bool) -> PgResult<Datum> {
    Ok(Datum::Bool(v))
}
fn f(v: f64) -> PgResult<Datum> {
    Ok(Datum::Float8(v))
}
fn point(p: Point) -> PgResult<Datum> {
    Ok(datum(Geo::Point(p)))
}
fn rect(r: Rect) -> PgResult<Datum> {
    Ok(datum(Geo::Box(r)))
}
fn maybe(p: Option<Point>) -> PgResult<Datum> {
    p.map_or(Ok(Datum::Null), point)
}
/// A closest point, unless the distance is NaN
fn close(c: (f64, Point)) -> PgResult<Datum> {
    maybe((!c.0.is_nan()).then_some(c.1))
}
fn moved(path: Path, q: Point, by: fn(&Point, &Point) -> PgResult<Point>) -> PgResult<Datum> {
    let p = path.p.iter().map(|p| by(p, &q)).collect::<PgResult<Vec<_>>>()?;
    Ok(datum(Geo::Path(Path { closed: path.closed, p })))
}
fn not_below_zero(v: f64) -> PgResult<Datum> {
    f(if v < 0.0 { 0.0 } else { v })
}
fn dist_pc(p: &Point, c: &Circle) -> PgResult<Datum> {
    not_below_zero(mi(point_dt(p, &c.center)?, c.radius)?)
}
fn dist_path(p: &Point, path: &Path) -> PgResult<Datum> {
    // (with one point and open it has no segments)
    f(nearest(segments(&path.p, path.closed).map(|s| lseg_closept_point(&s, p).map(|d| d.0)))?.unwrap_or(0.0))
}

pub static FUNCTIONS: &[(&str, Call)] = &[
    // points
    ("construct_point", |a| point(Point { x: num(a, 0), y: num(a, 1) })),
    ("point_left", |a| b(fp_lt(pt(a, 0).x, pt(a, 1).x))),
    ("point_right", |a| b(fp_gt(pt(a, 0).x, pt(a, 1).x))),
    ("point_above", |a| b(fp_gt(pt(a, 0).y, pt(a, 1).y))),
    ("point_below", |a| b(fp_lt(pt(a, 0).y, pt(a, 1).y))),
    ("point_vert", |a| b(fp_eq(pt(a, 0).x, pt(a, 1).x))),
    ("point_horiz", |a| b(fp_eq(pt(a, 0).y, pt(a, 1).y))),
    ("point_eq", |a| b(point_eq_point(&pt(a, 0), &pt(a, 1)))),
    ("point_ne", |a| b(!point_eq_point(&pt(a, 0), &pt(a, 1)))),
    ("point_distance", |a| f(point_dt(&pt(a, 0), &pt(a, 1))?)),
    ("point_slope", |a| f(point_sl(&pt(a, 0), &pt(a, 1))?)),
    ("point_add", |a| point(point_add_point(&pt(a, 0), &pt(a, 1))?)),
    ("point_sub", |a| point(point_sub_point(&pt(a, 0), &pt(a, 1))?)),
    ("point_mul", |a| point(point_mul_point(&pt(a, 0), &pt(a, 1))?)),
    ("point_div", |a| point(point_div_point(&pt(a, 0), &pt(a, 1))?)),
    ("point_box", |a| rect(Rect { high: pt(a, 0), low: pt(a, 0) })),
    ("points_box", |a| rect(box_construct(&pt(a, 0), &pt(a, 1)))),
    // what a point is on or in, and how far from
    ("on_pb", |a| b(box_contain_point(&bx(a, 1), &pt(a, 0)))),
    ("on_ppath", |a| b(on_ppath(&pt(a, 0), &pa(a, 1))?)),
    ("path_contain_pt", |a| b(on_ppath(&pt(a, 1), &pa(a, 0))?)),
    ("on_ps", |a| b(lseg_contain_point(&ls(a, 1), &pt(a, 0))?)),
    ("on_pl", |a| b(line_contain_point(&li(a, 1), &pt(a, 0))?)),
    ("pt_contained_poly", |a| b(point_inside(&pt(a, 0), &po(a, 1).p)? != 0)),
    ("pt_contained_circle", |a| b(point_dt(&ci(a, 1).center, &pt(a, 0))? <= ci(a, 1).radius)),
    ("dist_ps", |a| f(lseg_closept_point(&ls(a, 1), &pt(a, 0))?.0)),
    ("dist_sp", |a| f(lseg_closept_point(&ls(a, 0), &pt(a, 1))?.0)),
    ("dist_pb", |a| f(box_closept_point(&bx(a, 1), &pt(a, 0))?.0)),
    ("dist_bp", |a| f(box_closept_point(&bx(a, 0), &pt(a, 1))?.0)),
    ("dist_pl", |a| f(line_closept_point(&li(a, 1), &pt(a, 0))?.0)),
    ("dist_lp", |a| f(line_closept_point(&li(a, 0), &pt(a, 1))?.0)),
    ("dist_ppath", |a| dist_path(&pt(a, 0), &pa(a, 1))),
    ("dist_pathp", |a| dist_path(&pt(a, 1), &pa(a, 0))),
    ("dist_ppoly", |a| f(dist_ppoly(&pt(a, 0), &po(a, 1))?)),
    ("dist_polyp", |a| f(dist_ppoly(&pt(a, 1), &po(a, 0))?)),
    ("dist_pc", |a| dist_pc(&pt(a, 0), &ci(a, 1))),
    ("dist_cpoint", |a| dist_pc(&pt(a, 1), &ci(a, 0))),
    ("close_ps", |a| close(lseg_closept_point(&ls(a, 1), &pt(a, 0))?)),
    ("close_pb", |a| close(box_closept_point(&bx(a, 1), &pt(a, 0))?)),
    ("close_pl", |a| close(line_closept_point(&li(a, 1), &pt(a, 0))?)),
    // line segments
    ("lseg_construct", |a| Ok(datum(Geo::Lseg(seg(&pt(a, 0), &pt(a, 1)))))),
    ("lseg_length", |a| f(lseg_len(&ls(a, 0))?)),
    ("lseg_intersect", |a| b(lseg_interpt_lseg(&ls(a, 0), &ls(a, 1))?.is_some())),
    ("lseg_parallel", |a| b(fp_eq(lseg_sl(&ls(a, 0))?, lseg_sl(&ls(a, 1))?))),
    ("lseg_perp", |a| b(fp_eq(lseg_sl(&ls(a, 0))?, point_invsl(&ls(a, 1).p[0], &ls(a, 1).p[1])?))),
    ("lseg_vertical", |a| b(fp_eq(ls(a, 0).p[0].x, ls(a, 0).p[1].x))),
    ("lseg_horizontal", |a| b(fp_eq(ls(a, 0).p[0].y, ls(a, 0).p[1].y))),
    ("lseg_eq", |a| b(lseg_same(&ls(a, 0), &ls(a, 1)))),
    ("lseg_ne", |a| b(!lseg_same(&ls(a, 0), &ls(a, 1)))),
    ("lseg_lt", |a| b(fp_lt(lseg_len(&ls(a, 0))?, lseg_len(&ls(a, 1))?))),
    ("lseg_le", |a| b(fp_le(lseg_len(&ls(a, 0))?, lseg_len(&ls(a, 1))?))),
    ("lseg_gt", |a| b(fp_gt(lseg_len(&ls(a, 0))?, lseg_len(&ls(a, 1))?))),
    ("lseg_ge", |a| b(fp_ge(lseg_len(&ls(a, 0))?, lseg_len(&ls(a, 1))?))),
    ("lseg_distance", |a| f(lseg_closept_lseg(&ls(a, 0), &ls(a, 1))?.0)),
    ("lseg_center", |a| {
        let [p, q] = ls(a, 0).p;
        point(Point { x: div(pl(p.x, q.x)?, 2.0)?, y: div(pl(p.y, q.y)?, 2.0)? })
    }),
    ("lseg_interpt", |a| maybe(lseg_interpt_lseg(&ls(a, 0), &ls(a, 1))?)),
    ("dist_sl", |a| f(lseg_closept_line(&ls(a, 0), &li(a, 1))?.0)),
    ("dist_ls", |a| f(lseg_closept_line(&ls(a, 1), &li(a, 0))?.0)),
    ("dist_sb", |a| f(box_closept_lseg(&bx(a, 1), &ls(a, 0))?.0)),
    ("dist_bs", |a| f(box_closept_lseg(&bx(a, 0), &ls(a, 1))?.0)),
    ("close_lseg", |a| {
        let (l1, l2) = (ls(a, 0), ls(a, 1));
        if lseg_sl(&l1)? == lseg_sl(&l2)? { Ok(Datum::Null) } else { close(lseg_closept_lseg(&l2, &l1)?) }
    }),
    ("close_ls", |a| {
        let (line, l) = (li(a, 0), ls(a, 1));
        if lseg_sl(&l)? == line_sl(&line)? { Ok(Datum::Null) } else { close(lseg_closept_line(&l, &line)?) }
    }),
    ("close_sb", |a| close(box_closept_lseg(&bx(a, 1), &ls(a, 0))?)),
    ("on_sl", |a| b(line_contain_point(&li(a, 1), &ls(a, 0).p[0])? && line_contain_point(&li(a, 1), &ls(a, 0).p[1])?)),
    ("on_sb", |a| b(ls(a, 0).p.iter().all(|p| box_contain_point(&bx(a, 1), p)))),
    ("inter_sl", |a| b(lseg_interpt_line(&ls(a, 0), &li(a, 1))?.is_some())),
    ("inter_sb", |a| b(box_interpt_lseg(&bx(a, 1), &ls(a, 0), false)?.is_some())),
    // lines
    ("line_construct_pp", |a| {
        let (p, q) = (pt(a, 0), pt(a, 1));
        if point_eq_point(&p, &q) {
            return Err(PgError::new(code::INVALID_PARAMETER_VALUE, "invalid line specification: must be two distinct points"));
        }
        Ok(datum(Geo::Line(line_construct(&p, point_sl(&p, &q)?)?)))
    }),
    ("line_eq", |a| b(line_eq(&li(a, 0), &li(a, 1))?)),
    ("line_intersect", |a| b(line_interpt_line(&li(a, 0), &li(a, 1))?.is_some())),
    ("line_parallel", |a| b(line_interpt_line(&li(a, 0), &li(a, 1))?.is_none())),
    ("line_perp", |a| b(line_perp(&li(a, 0), &li(a, 1))?)),
    ("line_vertical", |a| b(fp_zero(li(a, 0).b))),
    ("line_horizontal", |a| b(fp_zero(li(a, 0).a))),
    ("line_distance", |a| f(line_distance(&li(a, 0), &li(a, 1))?)),
    ("line_interpt", |a| maybe(line_interpt_line(&li(a, 0), &li(a, 1))?)),
    ("inter_lb", |a| {
        let (line, x) = (li(a, 0), bx(a, 1));
        let (left, right) = (Point { x: x.low.x, y: x.high.y }, Point { x: x.high.x, y: x.low.y });
        for s in [seg(&x.low, &left), seg(&x.high, &left), seg(&x.high, &right), seg(&x.low, &right)] {
            if lseg_interpt_line(&s, &line)?.is_some() {
                return b(true);
            }
        }
        b(false)
    }),
    // boxes
    ("box_same", |a| b(point_eq_point(&bx(a, 0).high, &bx(a, 1).high) && point_eq_point(&bx(a, 0).low, &bx(a, 1).low))),
    ("box_overlap", |a| b(box_ov(&bx(a, 0), &bx(a, 1)))),
    ("box_left", |a| b(fp_lt(bx(a, 0).high.x, bx(a, 1).low.x))),
    ("box_overleft", |a| b(fp_le(bx(a, 0).high.x, bx(a, 1).high.x))),
    ("box_right", |a| b(fp_gt(bx(a, 0).low.x, bx(a, 1).high.x))),
    ("box_overright", |a| b(fp_ge(bx(a, 0).low.x, bx(a, 1).low.x))),
    ("box_below", |a| b(fp_lt(bx(a, 0).high.y, bx(a, 1).low.y))),
    ("box_overbelow", |a| b(fp_le(bx(a, 0).high.y, bx(a, 1).high.y))),
    ("box_above", |a| b(fp_gt(bx(a, 0).low.y, bx(a, 1).high.y))),
    ("box_overabove", |a| b(fp_ge(bx(a, 0).low.y, bx(a, 1).low.y))),
    ("box_contained", |a| b(box_contain_box(&bx(a, 1), &bx(a, 0)))),
    ("box_contain", |a| b(box_contain_box(&bx(a, 0), &bx(a, 1)))),
    ("box_contain_pt", |a| b(box_contain_point(&bx(a, 0), &pt(a, 1)))),
    ("box_below_eq", |a| b(fp_le(bx(a, 0).high.y, bx(a, 1).low.y))),
    ("box_above_eq", |a| b(fp_ge(bx(a, 0).low.y, bx(a, 1).high.y))),
    ("box_lt", |a| b(fp_lt(box_ar(&bx(a, 0))?, box_ar(&bx(a, 1))?))),
    ("box_gt", |a| b(fp_gt(box_ar(&bx(a, 0))?, box_ar(&bx(a, 1))?))),
    ("box_eq", |a| b(fp_eq(box_ar(&bx(a, 0))?, box_ar(&bx(a, 1))?))),
    ("box_le", |a| b(fp_le(box_ar(&bx(a, 0))?, box_ar(&bx(a, 1))?))),
    ("box_ge", |a| b(fp_ge(box_ar(&bx(a, 0))?, box_ar(&bx(a, 1))?))),
    ("box_area", |a| f(box_ar(&bx(a, 0))?)),
    ("box_width", |a| f(mi(bx(a, 0).high.x, bx(a, 0).low.x)?)),
    ("box_height", |a| f(mi(bx(a, 0).high.y, bx(a, 0).low.y)?)),
    ("box_distance", |a| f(point_dt(&box_cn(&bx(a, 0))?, &box_cn(&bx(a, 1))?)?)),
    ("box_center", |a| point(box_cn(&bx(a, 0))?)),
    ("box_intersect", |a| {
        let (x, y) = (bx(a, 0), bx(a, 1));
        if !box_ov(&x, &y) {
            return Ok(Datum::Null);
        }
        rect(Rect { high: Point { x: min(x.high.x, y.high.x), y: min(x.high.y, y.high.y) }, low: Point { x: max(x.low.x, y.low.x), y: max(x.low.y, y.low.y) } })
    }),
    ("box_diagonal", |a| Ok(datum(Geo::Lseg(seg(&bx(a, 0).high, &bx(a, 0).low))))),
    ("boxes_bound_box", |a| rect(bound(&bx(a, 0), &bx(a, 1)))),
    ("box_add", |a| rect(Rect { high: point_add_point(&bx(a, 0).high, &pt(a, 1))?, low: point_add_point(&bx(a, 0).low, &pt(a, 1))? })),
    ("box_sub", |a| rect(Rect { high: point_sub_point(&bx(a, 0).high, &pt(a, 1))?, low: point_sub_point(&bx(a, 0).low, &pt(a, 1))? })),
    ("box_mul", |a| rect(box_construct(&point_mul_point(&bx(a, 0).high, &pt(a, 1))?, &point_mul_point(&bx(a, 0).low, &pt(a, 1))?))),
    ("box_div", |a| rect(box_construct(&point_div_point(&bx(a, 0).high, &pt(a, 1))?, &point_div_point(&bx(a, 0).low, &pt(a, 1))?))),
    ("box_poly", |a| {
        let x = bx(a, 0);
        let p = vec![x.low, Point { x: x.low.x, y: x.high.y }, x.high, Point { x: x.high.x, y: x.low.y }];
        Ok(datum(Geo::Polygon(Polygon { bound: box_construct(&x.high, &x.low), p })))
    }),
    ("box_circle", |a| {
        let center = box_cn(&bx(a, 0))?;
        Ok(datum(Geo::Circle(Circle { center, radius: point_dt(&center, &bx(a, 0).high)? })))
    }),
    // paths
    ("path_area", |a| if pa(a, 0).closed { f(path_area(&pa(a, 0))?) } else { Ok(Datum::Null) }),
    ("path_n_lt", |a| b(pa(a, 0).p.len() < pa(a, 1).p.len())),
    ("path_n_gt", |a| b(pa(a, 0).p.len() > pa(a, 1).p.len())),
    ("path_n_eq", |a| b(pa(a, 0).p.len() == pa(a, 1).p.len())),
    ("path_n_le", |a| b(pa(a, 0).p.len() <= pa(a, 1).p.len())),
    ("path_n_ge", |a| b(pa(a, 0).p.len() >= pa(a, 1).p.len())),
    ("path_isclosed", |a| b(pa(a, 0).closed)),
    ("path_isopen", |a| b(!pa(a, 0).closed)),
    ("path_npoints", |a| Ok(Datum::Int4(pa(a, 0).p.len() as i32))),
    ("path_close", |a| Ok(datum(Geo::Path(Path { closed: true, p: pa(a, 0).p })))),
    ("path_open", |a| Ok(datum(Geo::Path(Path { closed: false, p: pa(a, 0).p })))),
    ("path_inter", |a| b(path_inter(&pa(a, 0), &pa(a, 1))?)),
    ("path_distance", |a| {
        let (x, y) = (pa(a, 0), pa(a, 1));
        Ok(between(&x.p, x.closed, &y.p, y.closed)?.map_or(Datum::Null, Datum::Float8))
    }),
    ("path_length", |a| {
        let x = pa(a, 0);
        let mut n = 0.0;
        for s in segments(&x.p, x.closed) {
            n = pl(n, lseg_len(&s)?)?;
        }
        f(n)
    }),
    ("path_add", |a| {
        let (x, y) = (pa(a, 0), pa(a, 1));
        if x.closed || y.closed {
            return Ok(Datum::Null);
        }
        Ok(datum(Geo::Path(Path { closed: false, p: x.p.into_iter().chain(y.p).collect() })))
    }),
    ("path_add_pt", |a| moved(pa(a, 0), pt(a, 1), point_add_point)),
    ("path_sub_pt", |a| moved(pa(a, 0), pt(a, 1), point_sub_point)),
    ("path_mul_pt", |a| moved(pa(a, 0), pt(a, 1), point_mul_point)),
    ("path_div_pt", |a| moved(pa(a, 0), pt(a, 1), point_div_point)),
    ("path_poly", |a| {
        let x = pa(a, 0);
        if !x.closed {
            return Err(PgError::new(code::INVALID_PARAMETER_VALUE, "open path cannot be converted to polygon"));
        }
        Ok(datum(Geo::Polygon(polygon(x.p))))
    }),
    // polygons
    ("poly_left", |a| b(po(a, 0).bound.high.x < po(a, 1).bound.low.x)),
    ("poly_overleft", |a| b(po(a, 0).bound.high.x <= po(a, 1).bound.high.x)),
    ("poly_right", |a| b(po(a, 0).bound.low.x > po(a, 1).bound.high.x)),
    ("poly_overright", |a| b(po(a, 0).bound.low.x >= po(a, 1).bound.low.x)),
    ("poly_below", |a| b(po(a, 0).bound.high.y < po(a, 1).bound.low.y)),
    ("poly_overbelow", |a| b(po(a, 0).bound.high.y <= po(a, 1).bound.high.y)),
    ("poly_above", |a| b(po(a, 0).bound.low.y > po(a, 1).bound.high.y)),
    ("poly_overabove", |a| b(po(a, 0).bound.low.y >= po(a, 1).bound.low.y)),
    ("poly_same", |a| b(plist_same(&po(a, 0).p, &po(a, 1).p))),
    ("poly_overlap", |a| b(poly_overlap(&po(a, 0), &po(a, 1))?)),
    ("poly_contain", |a| b(poly_contain_poly(&po(a, 0), &po(a, 1))?)),
    ("poly_contained", |a| b(poly_contain_poly(&po(a, 1), &po(a, 0))?)),
    ("poly_contain_pt", |a| b(point_inside(&pt(a, 1), &po(a, 0).p)? != 0)),
    ("poly_distance", |a| {
        let (x, y) = (po(a, 0), po(a, 1));
        if poly_overlap(&x, &y)? {
            return f(0.0);
        }
        Ok(between(&x.p, true, &y.p, true)?.map_or(Datum::Null, Datum::Float8))
    }),
    ("poly_npoints", |a| Ok(Datum::Int4(po(a, 0).p.len() as i32))),
    ("poly_center", |a| point(poly_to_circle(&po(a, 0))?.center)),
    ("poly_box", |a| rect(po(a, 0).bound)),
    ("poly_path", |a| Ok(datum(Geo::Path(Path { closed: true, p: po(a, 0).p })))),
    ("poly_circle", |a| Ok(datum(Geo::Circle(poly_to_circle(&po(a, 0))?)))),
    // circles
    ("cr_circle", |a| Ok(datum(Geo::Circle(Circle { center: pt(a, 0), radius: num(a, 1) })))),
    ("circle_same", |a| {
        let (x, y) = (ci(a, 0), ci(a, 1));
        b(((x.radius.is_nan() && y.radius.is_nan()) || fp_eq(x.radius, y.radius)) && point_eq_point(&x.center, &y.center))
    }),
    ("circle_overlap", |a| b(fp_le(point_dt(&ci(a, 0).center, &ci(a, 1).center)?, pl(ci(a, 0).radius, ci(a, 1).radius)?))),
    ("circle_overleft", |a| b(fp_le(right(&ci(a, 0))?, right(&ci(a, 1))?))),
    ("circle_left", |a| b(fp_lt(right(&ci(a, 0))?, left(&ci(a, 1))?))),
    ("circle_right", |a| b(fp_gt(left(&ci(a, 0))?, right(&ci(a, 1))?))),
    ("circle_overright", |a| b(fp_ge(left(&ci(a, 0))?, left(&ci(a, 1))?))),
    ("circle_contained", |a| b(fp_le(point_dt(&ci(a, 0).center, &ci(a, 1).center)?, mi(ci(a, 1).radius, ci(a, 0).radius)?))),
    ("circle_contain", |a| b(fp_le(point_dt(&ci(a, 0).center, &ci(a, 1).center)?, mi(ci(a, 0).radius, ci(a, 1).radius)?))),
    ("circle_below", |a| b(fp_lt(top(&ci(a, 0))?, bottom(&ci(a, 1))?))),
    ("circle_above", |a| b(fp_gt(bottom(&ci(a, 0))?, top(&ci(a, 1))?))),
    ("circle_overbelow", |a| b(fp_le(top(&ci(a, 0))?, top(&ci(a, 1))?))),
    ("circle_overabove", |a| b(fp_ge(bottom(&ci(a, 0))?, bottom(&ci(a, 1))?))),
    ("circle_eq", |a| b(fp_eq(circle_ar(&ci(a, 0))?, circle_ar(&ci(a, 1))?))),
    ("circle_ne", |a| b(fp_ne(circle_ar(&ci(a, 0))?, circle_ar(&ci(a, 1))?))),
    ("circle_lt", |a| b(fp_lt(circle_ar(&ci(a, 0))?, circle_ar(&ci(a, 1))?))),
    ("circle_gt", |a| b(fp_gt(circle_ar(&ci(a, 0))?, circle_ar(&ci(a, 1))?))),
    ("circle_le", |a| b(fp_le(circle_ar(&ci(a, 0))?, circle_ar(&ci(a, 1))?))),
    ("circle_ge", |a| b(fp_ge(circle_ar(&ci(a, 0))?, circle_ar(&ci(a, 1))?))),
    ("circle_add_pt", |a| Ok(datum(Geo::Circle(Circle { center: point_add_point(&ci(a, 0).center, &pt(a, 1))?, radius: ci(a, 0).radius })))),
    ("circle_sub_pt", |a| Ok(datum(Geo::Circle(Circle { center: point_sub_point(&ci(a, 0).center, &pt(a, 1))?, radius: ci(a, 0).radius })))),
    ("circle_mul_pt", |a| {
        let (c, p) = (ci(a, 0), pt(a, 1));
        Ok(datum(Geo::Circle(Circle { center: point_mul_point(&c.center, &p)?, radius: mul(c.radius, p.x.hypot(p.y))? })))
    }),
    ("circle_div_pt", |a| {
        let (c, p) = (ci(a, 0), pt(a, 1));
        Ok(datum(Geo::Circle(Circle { center: point_div_point(&c.center, &p)?, radius: div(c.radius, p.x.hypot(p.y))? })))
    }),
    ("circle_area", |a| f(circle_ar(&ci(a, 0))?)),
    ("circle_diameter", |a| f(mul(ci(a, 0).radius, 2.0)?)),
    ("circle_radius", |a| f(ci(a, 0).radius)),
    ("circle_distance", |a| not_below_zero(mi(point_dt(&ci(a, 0).center, &ci(a, 1).center)?, pl(ci(a, 0).radius, ci(a, 1).radius)?)?)),
    ("circle_center", |a| point(ci(a, 0).center)),
    ("circle_contain_pt", |a| b(point_dt(&ci(a, 0).center, &pt(a, 1))? <= ci(a, 0).radius)),
    ("circle_poly", |a| Ok(datum(Geo::Polygon(circle_poly(a[0].as_i64().unwrap_or(0) as i32, &ci(a, 1))?)))),
    ("circle_to_poly", |a| Ok(datum(Geo::Polygon(circle_poly(12, &ci(a, 0))?)))),
    ("circle_box", |a| {
        let c = ci(a, 0);
        let d = div(c.radius, 2f64.sqrt())?;
        let high_x = pl(c.center.x, d)?;
        let low_x = mi(c.center.x, d)?;
        rect(Rect { high: Point { x: high_x, y: pl(c.center.y, d)? }, low: Point { x: low_x, y: mi(c.center.y, d)? } })
    }),
    ("dist_cpoly", |a| not_below_zero(mi(dist_ppoly(&ci(a, 0).center, &po(a, 1))?, ci(a, 0).radius)?)),
    ("dist_polyc", |a| not_below_zero(mi(dist_ppoly(&ci(a, 1).center, &po(a, 0))?, ci(a, 1).radius)?)),
];

fn lseg_same(a: &Lseg, b: &Lseg) -> bool {
    point_eq_point(&a.p[0], &b.p[0]) && point_eq_point(&a.p[1], &b.p[1])
}
fn left(c: &Circle) -> PgResult<f64> {
    mi(c.center.x, c.radius)
}
fn right(c: &Circle) -> PgResult<f64> {
    pl(c.center.x, c.radius)
}
fn bottom(c: &Circle) -> PgResult<f64> {
    mi(c.center.y, c.radius)
}
fn top(c: &Circle) -> PgResult<f64> {
    pl(c.center.y, c.radius)
}

/// The function with this prosrc
pub fn find(prosrc: &str) -> Option<GeoOp> {
    FUNCTIONS.iter().position(|f| f.0 == prosrc).map(|i| GeoOp(i as u16))
}

impl GeoOp {
    pub fn name(self) -> &'static str {
        FUNCTIONS[self.0 as usize].0
    }
}

/// pg_type.typelem, for raw_array_subscript_handler(): what value[i] is
pub fn element_type(ty: GeoType) -> Option<crate::types::DataType> {
    use crate::types::DataType;
    match ty {
        GeoType::Point | GeoType::Line => Some(DataType::Float8),
        GeoType::Lseg | GeoType::Box => Some(DataType::Geo(GeoType::Point)),
        _ => None,
    }
}

/// value[i], from 0 on
pub fn element(g: &Geo, i: i64) -> Datum {
    let v = numbers(g);
    let Ok(i) = usize::try_from(i) else { return Datum::Null };
    match g {
        Geo::Point(_) | Geo::Line(_) => v.get(i).map_or(Datum::Null, |v| Datum::Float8(*v)),
        Geo::Lseg(_) | Geo::Box(_) => v.chunks_exact(2).nth(i).map_or(Datum::Null, |c| datum(Geo::Point(Point { x: c[0], y: c[1] }))),
        _ => Datum::Null,
    }
}

/// value[i] = new. The number is there without a check, as in PostgreSQL:
/// the corners of a box may be in the wrong order then
pub fn with_element(g: &Geo, i: i64, new: &Datum) -> PgResult<Datum> {
    let (each, mut v) = (if matches!(g, Geo::Point(_) | Geo::Line(_)) { 1 } else { 2 }, numbers(g));
    let at = usize::try_from(i).ok().filter(|i| (i + 1) * each <= v.len()).ok_or_else(|| PgError::new("2202E", "array subscript out of range"))? * each;
    match new {
        Datum::Geo(p) => v[at..at + each].copy_from_slice(&numbers(p)[..each]),
        d => v[at] = d.as_f64().unwrap_or(f64::NAN),
    }
    from_numbers(type_of(g), false, &v, true).map(datum).ok_or_else(|| PgError::new("XX000", "not a geometric value"))
}

/// All of them are strict
pub fn call(op: GeoOp, a: &[Datum]) -> PgResult<Datum> {
    if a.iter().any(Datum::is_null) {
        return Ok(Datum::Null);
    }
    FUNCTIONS[op.0 as usize].1(a)
}
