//! Port of src/backend/access/gist and src/backend/utils/adt/
//! rangetypes_gist.c, and of src/backend/access/gist/gistproc.c (PostgreSQL
//! 19.0), for ranges, multiranges and geometric types, and of
//! src/backend/utils/adt/tsgistidx.c and tsquery_gist.c: which conditions an
//! index can search for, which of its pages can have a match, and how far
//! from a point they are.
//!
//! The entries are in the pages of an ordered tree, as those of every other
//! index are, so that transactions, recovery and checkpoints need nothing
//! of their own. The predicate of a downlink, the union of all that is
//! below it (gistunion()), is kept in memory next to the page: it is made
//! when a search first needs it, and grows with what is inserted
//! (gistinserttuple()). It never shrinks but with a split, which makes it
//! again.
//!
//! Portions Copyright (c) 1996-2026, PostgreSQL Global Development Group
//! Portions Copyright (c) 1994, Regents of the University of California

use crate::adt::basic::{self, Basic, BasicOp, BasicType, Inet};
use crate::adt::geo::{self, Geo, GeoOp, Rect};
use crate::adt::tsquery::{self, QueryOp, TsQuery};
use crate::adt::tsvector::{self, TsVector, VectorOp};
use crate::adt::rangetypes::{Bound, RangeOp, RangeVal, call, cmp_lower, cmp_upper, whole};
use crate::opclasscmds::{GIST, HASH, SPGIST};
use crate::plan::{BExpr, CmpOp, ScalarFunc};
use crate::types::{DataType, Datum};

/// The strategies of the operator classes, and the tests for NULL
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Strategy {
    Op(RangeOp),
    Geo(GeoOp),
    /// no condition: the entries are wanted in the order of this distance
    /// (amcanorderbyop)
    Near(GeoOp),
    /// an operator of inet_ops (network_gist.c, network_spgist.c)
    Net(BasicOp),
    /// tsvector @@ tsquery
    Match,
    /// tsquery @> and <@
    Query(QueryOp),
    /// that of a GIN index, by its number
    Gin(u8),
    /// a comparison, with a BRIN index
    Cmp(CmpOp),
    Equal,
    Null,
    NotNull,
}

/// A condition on a column of the index
#[derive(Debug, Clone, PartialEq)]
pub struct Search {
    pub column: usize,
    pub strategy: Strategy,
    pub value: Datum,
}

/// The same with an expression for the value
#[derive(Debug, Clone, PartialEq)]
pub struct SearchExpr {
    pub column: usize,
    pub strategy: Strategy,
    pub value: BExpr,
}

// ----------------------------------------------------------------------
// The planner's side
// ----------------------------------------------------------------------

/// The same for any access method but btree and hash
/// `value`: what the key may be compared with
pub fn clause_of<'a>(method: u32, c: &'a BExpr, key: &BExpr, value: Values) -> Option<(Strategy, &'a BExpr, bool)> {
    if method == crate::brin::BRIN
        && let Some((op, v, left)) = crate::optimizer::key_condition_with(c, key, value)
    {
        return Some((Strategy::Cmp(op), v, left));
    }
    let found = if method == crate::opclasscmds::GIN { crate::gin::clause(c, key, value) } else { clause(c, key, value) };
    found.filter(|f| !matches!(f.0, Strategy::Geo(op) if !searchable(method, op, false)))
}

type Values<'a> = &'a dyn Fn(&BExpr) -> bool;

/// match_clause_to_indexcol(): the condition as one on the key, the value,
/// and is the key on the left?
fn clause<'a>(c: &'a BExpr, key: &BExpr, is_steady: Values) -> Option<(Strategy, &'a BExpr, bool)> {
    use crate::optimizer::{is_compared, is_key};
    use RangeOp as R;
    const NONE: BExpr = BExpr::Const(Datum::Null);
    static NULL: BExpr = NONE;
    match c {
        BExpr::IsNull { expr, negated } if is_key(expr, key) => Some((if *negated { Strategy::NotNull } else { Strategy::Null }, &NULL, true)),
        BExpr::Cmp { op, left, right } if is_address(left) || is_address(right) => {
            let op = if is_compared(left, key) && is_steady(right) {
                return Some((net(*op)?, right, true));
            } else if is_compared(right, key) && is_steady(left) {
                crate::predtest::commuted(*op)
            } else {
                return None;
            };
            Some((net(op)?, left, false))
        }
        BExpr::Func { func: ScalarFunc::Basic(op), args, .. } => {
            let [left, right] = args.as_slice() else { return None };
            let com = match op.name() {
                "network_sub" => "network_sup",
                "network_subeq" => "network_supeq",
                "network_sup" => "network_sub",
                "network_supeq" => "network_subeq",
                "network_overlap" => "network_overlap",
                _ => return None,
            };
            if is_compared(left, key) && is_steady(right) {
                return Some((Strategy::Net(*op), right, true));
            }
            (is_compared(right, key) && is_steady(left)).then_some((Strategy::Net(basic::find(com)?), left, false))
        }
        BExpr::Cmp { op: CmpOp::Eq, left, right } if is_key(left, key) && is_steady(right) => Some((Strategy::Equal, right, true)),
        BExpr::Cmp { op: CmpOp::Eq, left, right } if is_key(right, key) && is_steady(left) => Some((Strategy::Equal, left, false)),
        BExpr::Func { func: ScalarFunc::Range(op), args, .. } => {
            let [left, right] = args.as_slice() else { return None };
            if !matches!(op, R::Contains | R::ContainedBy | R::ContainsElem | R::ElemContainedBy | R::Overlaps | R::Before | R::After | R::Overleft | R::Overright | R::Adjacent) {
                return None;
            }
            if is_key(left, key) && is_steady(right) && *op != R::ElemContainedBy {
                return Some((Strategy::Op(*op), right, true));
            }
            if !is_key(right, key) || !is_steady(left) {
                return None;
            }
            // the commutators
            let op = match op {
                R::Contains => R::ContainedBy,
                R::ContainedBy => R::Contains,
                R::ElemContainedBy => R::ContainsElem,
                R::Overlaps => R::Overlaps,
                R::Before => R::After,
                R::After => R::Before,
                R::Adjacent => R::Adjacent,
                _ => return None,
            };
            Some((Strategy::Op(op), left, false))
        }
        BExpr::Func { func: ScalarFunc::Geo(op), args, .. } => geo_clause(*op, args, key, is_steady, false).map(|(op, v, left)| (Strategy::Geo(op), v, left)),
        BExpr::Func { func: ScalarFunc::TsVector(op @ (VectorOp::MatchVq | VectorOp::MatchQv)), args, .. } => {
            let [left, right] = args.as_slice() else { return None };
            let first = *op == VectorOp::MatchVq;
            let (vector, query) = if first { (left, right) } else { (right, left) };
            (is_key(vector, key) && is_steady(query)).then_some((Strategy::Match, query, first))
        }
        BExpr::Func { func: ScalarFunc::TsQuery(op @ (QueryOp::Contains | QueryOp::Contained)), args, .. } => {
            let [left, right] = args.as_slice() else { return None };
            if is_key(left, key) && is_steady(right) {
                return Some((Strategy::Query(*op), right, true));
            }
            let other = if *op == QueryOp::Contains { QueryOp::Contained } else { QueryOp::Contains };
            (is_key(right, key) && is_steady(left)).then_some((Strategy::Query(other), left, false))
        }
        _ => None,
    }
}

fn is_address(e: &BExpr) -> bool {
    matches!(e, BExpr::Const(Datum::Basic(Basic::Inet(_)))) || matches!(e, BExpr::Cast { to: DataType::Basic(BasicType::Inet | BasicType::Cidr), .. })
}

/// The strategy of an operator of inet_ops
pub fn net_strategy(op: u32) -> Option<Strategy> {
    let f = basic::find(crate::pgcat::proc_row(crate::pgcat::oper_row(op)?.code)?.src)?;
    match f.name() {
        "network_eq" => Some(Strategy::Equal),
        n if n.starts_with("network_") => Some(Strategy::Net(f)),
        _ => None,
    }
}

/// The comparisons of addresses
fn net(op: CmpOp) -> Option<Strategy> {
    basic::find(match op {
        CmpOp::Eq => return Some(Strategy::Equal),
        CmpOp::Ne => "network_ne",
        CmpOp::Lt => "network_lt",
        CmpOp::Le => "network_le",
        CmpOp::Gt => "network_gt",
        CmpOp::Ge => "network_ge",
    })
    .map(Strategy::Net)
}

/// A distance from the key that an index can give the entries in the order
/// of (match_clause_to_ordering_op())
pub fn distance<'a>(method: u32, e: &'a BExpr, key: &BExpr) -> Option<(GeoOp, &'a BExpr)> {
    let BExpr::Func { func: ScalarFunc::Geo(op), args, .. } = e.bare() else { return None };
    geo_clause(*op, args, key, &crate::optimizer::is_steady, true).filter(|f| searchable(method, f.0, true)).map(|(op, v, _)| (op, v))
}

/// An operator of geometric types with the key on its left, the commutator
/// if it has to be
fn geo_clause<'a>(op: GeoOp, args: &'a [BExpr], key: &BExpr, is_steady: Values, sort: bool) -> Option<(GeoOp, &'a BExpr, bool)> {
    use crate::optimizer::is_key;
    let [left, right] = args else { return None };
    let any = |op| [GIST, SPGIST, crate::brin::BRIN].into_iter().any(|m| searchable(m, op, sort));
    if is_key(left, key) && is_steady(right) && any(op) {
        return Some((op, right, true));
    }
    if !is_key(right, key) || !is_steady(left) {
        return None;
    }
    let com = crate::pgcat::oper_row(crate::planner::geo_operator(op, 2))?.com;
    let op = geo_function(com)?;
    any(op).then_some((op, left, false))
}

/// The function of a built-in operator, if it is one of geo_ops.c
pub fn geo_function(op: u32) -> Option<GeoOp> {
    geo::find(crate::pgcat::proc_row(crate::pgcat::oper_row(op)?.code)?.src)
}

/// Is it in an operator class of the access method, for searches or for
/// ORDER BY?
pub fn searchable(method: u32, op: GeoOp, sort: bool) -> bool {
    static FOUND: std::sync::OnceLock<Vec<(u32, GeoOp, bool)>> = std::sync::OnceLock::new();
    FOUND.get_or_init(|| crate::opclasscmds::builtin_operators(&[GIST, SPGIST, crate::brin::BRIN]).into_iter().filter_map(|(m, o, sort)| Some((m, geo_function(o)?, sort))).collect()).contains(&(method, op, sort))
}

/// Can an index give back the values of a column (gistcanreturn())?
/// That of multiranges has only the range around each, and that of polygons
/// and circles the box
pub fn can_return(method: u32, ty: &DataType) -> bool {
    match method {
        HASH | crate::opclasscmds::GIN | crate::brin::BRIN => false,
        GIST | SPGIST => matches!(crate::pgtype::base_type(ty), DataType::Range(_) | DataType::Geo(geo::GeoType::Point | geo::GeoType::Box) | DataType::Basic(_)),
        _ => true,
    }
}

// ----------------------------------------------------------------------
// Text search
// ----------------------------------------------------------------------

/// The words of a page, as bits (SignTSVector). The parameter siglen says how
/// many PostgreSQL has; here it changes nothing
type Words = [u64; 64];

/// More than so many words are bits in an entry, too
const MANY: usize = 120;

/// gtsvector_compress() and gtsquery_compress(): what the index has of a
/// value. That is not all of it: the row decides
pub fn compress(d: Datum) -> Datum {
    match d {
        Datum::TsVector(v) => crate::adt::bytea::datum(hashes(&v)),
        Datum::TsQuery(q) => Datum::Int8(tsquery::sign(&q) as i64),
        d => d,
    }
}

/// The hash values of the words, in their order; or the bits that they are
fn hashes(v: &TsVector) -> Vec<u8> {
    let mut all: Vec<u32> = v.iter().map(|w| tsquery::legacy_crc32(w.0.as_bytes()) as u32).collect();
    if all.len() > MANY {
        let mut words = [0; 64];
        all.iter().for_each(|h| set(&mut words, *h));
        return std::iter::once(1).chain(words.iter().flat_map(|w| w.to_be_bytes())).collect();
    }
    all.sort_unstable();
    all.dedup();
    std::iter::once(0).chain(all.iter().flat_map(|h| h.to_be_bytes())).collect()
}

fn set(words: &mut Words, hash: u32) {
    words[hash as usize / 64 % 64] |= 1 << (hash % 64);
}

fn is_set(words: &Words, hash: u32) -> bool {
    words[hash as usize / 64 % 64] & 1 << (hash % 64) != 0
}

/// The bits of an entry
fn words_of(b: &[u8]) -> Words {
    let mut words = [0; 64];
    if b.first() == Some(&1) {
        words.iter_mut().zip(b[1..].chunks_exact(8)).for_each(|(w, c)| *w = u64::from_be_bytes(c.try_into().unwrap_or_default()));
    } else {
        b.get(1..).unwrap_or(&[]).chunks_exact(4).for_each(|c| set(&mut words, u32::from_be_bytes(c.try_into().unwrap_or_default())));
    }
    words
}

/// gtsvector_consistent(), where `has` knows the hash values
fn query_consistent(q: &TsQuery, has: &dyn Fn(u32) -> bool) -> bool {
    use tsvector::Match;
    !q.items.is_empty()
        && tsvector::execute(&q.items, 0, tsvector::PHRASE_NO_POS, &mut |_, v, _| if v.prefix || has(v.crc as u32) { Match::Maybe } else { Match::No }).map_or(true, |m| m != Match::No)
}

fn entry_consistent(entry: &[u8], q: &TsQuery) -> bool {
    if entry.first() == Some(&1) {
        let words = words_of(entry);
        return query_consistent(q, &|h| is_set(&words, h));
    }
    let list: Vec<&[u8]> = entry.get(1..).unwrap_or(&[]).chunks_exact(4).collect();
    query_consistent(q, &|h| list.binary_search(&&h.to_be_bytes()[..]).is_ok())
}

// ----------------------------------------------------------------------
// The unions of pages
// ----------------------------------------------------------------------

/// What is below a downlink, in one column (range_super_union(),
/// gist_box_union())
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Union {
    oid: u32,
    span: Option<(Bound, Bound)>,
    /// the box around geometric values
    rect: Option<Rect>,
    words: Option<Box<Words>>,
    /// of addresses: the first and the last one, and the network around all
    /// if they are of one family
    net: Option<(Inet, Inet, Option<Inet>)>,
    /// of tsquery
    sign: Option<u64>,
    empty: bool,
    nulls: bool,
    /// a value that has neither: nothing is known then
    other: bool,
}

impl Union {
    pub fn add(&mut self, d: &Datum) {
        match d {
            Datum::Null => self.nulls = true,
            Datum::Range(r) => self.extend(r.oid, whole(d)),
            Datum::Multirange(m) => self.extend(crate::pgcat::get_multirange_range(m.oid), whole(d)),
            Datum::Geo(g) => match geo::bounds(g) {
                Some(b) => self.widen(b),
                // (NaN)
                None => self.other = true,
            },
            Datum::Bytea(b) => self.add_words(&words_of(b)),
            Datum::Basic(Basic::Inet(i)) => self.enclose(&(*i, *i, Some(*i))),
            Datum::Int8(s) => self.sign = Some(self.sign.unwrap_or(0) | *s as u64),
            _ => self.other = true,
        }
    }

    fn enclose(&mut self, n: &(Inet, Inet, Option<Inet>)) {
        let order = |a: &Inet, b: &Inet| basic::cmp(&Basic::Inet(*a), &Basic::Inet(*b));
        self.net = Some(match &self.net {
            None => *n,
            Some(s) => {
                let first = if order(&n.0, &s.0).is_lt() { n.0 } else { s.0 };
                let last = if order(&n.1, &s.1).is_gt() { n.1 } else { s.1 };
                (first, last, s.2.zip(n.2).and_then(|(a, b)| basic::joined(&a, &b)))
            }
        });
    }

    fn add_words(&mut self, w: &Words) {
        self.words.get_or_insert_with(|| Box::new([0; 64])).iter_mut().zip(w).for_each(|(a, b)| *a |= b);
    }

    fn widen(&mut self, b: Rect) {
        self.rect = Some(self.rect.map_or(b, |a| geo::joined(&a, &b)));
    }

    fn extend(&mut self, oid: u32, span: Option<(Bound, Bound)>) {
        self.oid = oid;
        let Some((l, u)) = span else {
            self.empty = true;
            return;
        };
        match &mut self.span {
            None => self.span = Some((l, u)),
            Some((lower, upper)) => {
                if cmp_lower(&l, lower).is_lt() {
                    *lower = l;
                }
                if cmp_upper(&u, upper).is_gt() {
                    *upper = u;
                }
            }
        }
    }

    pub fn join(&mut self, o: &Union) {
        self.empty |= o.empty;
        self.nulls |= o.nulls;
        self.other |= o.other;
        if let Some(s) = &o.span {
            self.extend(o.oid, Some(s.clone()));
        }
        if let Some(r) = o.rect {
            self.widen(r);
        }
        if let Some(n) = &o.net {
            self.enclose(n);
        }
        if let Some(w) = &o.words {
            self.add_words(w);
        }
        if let Some(s) = o.sign {
            self.sign = Some(self.sign.unwrap_or(0) | s);
        }
    }

    /// range_gist_consistent_int_range(), ..._multirange() and
    /// ..._element(): can something below match?
    fn consistent(&self, s: &Search) -> bool {
        use RangeOp as R;
        if self.other {
            return true;
        }
        match s.strategy {
            Strategy::Null => return self.nulls,
            Strategy::NotNull => return self.empty || self.span.is_some() || self.rect.is_some() || self.words.is_some() || self.sign.is_some() || self.net.is_some(),
            Strategy::Net(_) | Strategy::Equal if matches!(s.value, Datum::Basic(_)) => return self.net_consistent(s),
            Strategy::Match => {
                let Datum::TsQuery(q) = &s.value else { return true };
                return self.words.as_ref().is_some_and(|w| query_consistent(q, &|h| is_set(w, h)));
            }
            // (what is contained in the query can have none of its bits)
            Strategy::Query(op) => {
                let Datum::TsQuery(q) = &s.value else { return true };
                let q = tsquery::sign(q);
                return self.sign.is_some_and(|s| op != QueryOp::Contains || s & q == q);
            }
            Strategy::Near(_) => return true,
            Strategy::Geo(op) => return self.rect.is_some_and(|r| rect_consistent(op, &r, &s.value)),
            _ => {}
        }
        // (an element is never empty)
        let nothing = matches!(s.value, Datum::Range(_) | Datum::Multirange(_)) && whole(&s.value).is_none();
        let Some(span) = &self.span else {
            // only empty ranges, or none
            return self.empty
                && match s.strategy {
                    Strategy::Op(R::ContainedBy) => true,
                    Strategy::Op(R::Contains) | Strategy::Equal => nothing,
                    _ => false,
                };
        };
        let key = Datum::Range(std::sync::Arc::new(RangeVal { oid: self.oid, span: Some(span.clone()) }));
        let test = |op: RangeOp| call(op, &[key.clone(), s.value.clone()], &DataType::Bool).map_or(true, |d| d == Datum::Bool(true));
        match s.strategy {
            Strategy::Op(R::Before) => !nothing && !test(R::Overright),
            Strategy::Op(R::Overleft) => !nothing && !test(R::After),
            Strategy::Op(R::Overright) => !nothing && !test(R::Before),
            Strategy::Op(R::After) => !nothing && !test(R::Overleft),
            Strategy::Op(R::Adjacent) => !nothing && (test(R::Adjacent) || test(R::Overlaps)),
            Strategy::Op(R::ContainedBy) => self.empty || test(R::Overlaps),
            Strategy::Equal if nothing => self.empty,
            Strategy::Equal => test(R::Contains),
            // (anything contains what is empty)
            Strategy::Op(op) => test(op),
            _ => true,
        }
    }

    /// inet_gist_consistent(), for inner pages
    fn net_consistent(&self, s: &Search) -> bool {
        let (Some((first, last, around)), Datum::Basic(q @ Basic::Inet(v))) = (&self.net, &s.value) else { return false };
        let below = |a: &Inet, b: &Basic| basic::cmp(&Basic::Inet(*a), b);
        let name = if let Strategy::Net(op) = s.strategy { op.name() } else { "network_eq" };
        match name {
            "network_lt" => below(first, q).is_lt(),
            "network_le" => below(first, q).is_le(),
            "network_gt" => below(last, q).is_gt(),
            "network_ge" => below(last, q).is_ge(),
            "network_eq" => below(first, q).is_le() && below(last, q).is_ge(),
            "network_ne" => true,
            _ => {
                // (what is in a network lies between two values, and what a
                // network is in starts with the same bits)
                let (low, high) = basic::scan_bounds(v);
                let within = below(first, &Basic::Inet(high)).is_le() && below(last, &Basic::Inet(low)).is_ge();
                let near = around.is_none_or(|a| basic::overlap(&a, v));
                if name.starts_with("network_sub") { within && near } else { near }
            }
        }
    }

    /// gist_bbox_distance(): nothing below is nearer
    fn nearest(&self, s: &Search) -> Rank {
        let Datum::Geo(g) = &s.value else { return Rank(None) };
        if self.other {
            return Rank(Some(0.0));
        }
        match (&**g, &self.rect) {
            (_, None) => Rank(None),
            (Geo::Point(p), Some(r)) => {
                let d = geo::box_distance(r, p) - slack(&[r, &Rect { high: *p, low: *p }]);
                Rank(Some(if d > 0.0 { d } else { 0.0 }))
            }
            _ => Rank(Some(0.0)),
        }
    }
}

/// What rounding and the tolerance of the comparisons (EPSILON) can make
fn slack(all: &[&Rect]) -> f64 {
    let most = all.iter().flat_map(|r| [r.high.x, r.high.y, r.low.x, r.low.y]).map(f64::abs).filter(|v| v.is_finite()).fold(0.0, f64::max);
    1e-5 + most * 1e-12
}

/// gist_box_consistent() and the others, for inner pages: can something in
/// the box match? (rtree_internal_consistent())
fn rect_consistent(op: GeoOp, page: &Rect, value: &Datum) -> bool {
    let Datum::Geo(g) = value else { return false };
    // (NaN: every entry is looked at)
    let Some(q) = geo::bounds(g) else { return true };
    let e = slack(&[page, &q]);
    let (low, high) = (geo::Point { x: page.low.x - e, y: page.low.y - e }, geo::Point { x: page.high.x + e, y: page.high.y + e });
    let overlap = low.x <= q.high.x && q.low.x <= high.x && low.y <= q.high.y && q.low.y <= high.y;
    let name = op.name();
    match name.split_once('_').map_or(name, |n| n.1) {
        "left" => low.x <= q.low.x,
        "overleft" => low.x <= q.high.x,
        "right" => high.x >= q.high.x,
        "overright" => high.x >= q.low.x,
        "below" => low.y <= q.low.y,
        "overbelow" => low.y <= q.high.y,
        "above" => high.y >= q.high.y,
        "overabove" => high.y >= q.low.y,
        "contain" => low.x <= q.low.x && high.x >= q.high.x && low.y <= q.low.y && high.y >= q.high.y,
        // box_overlap, box_same, point_eq, box_contained, on_pb,
        // pt_contained_poly and others
        _ => overlap,
    }
}

/// A distance, or that of NULL. In the order of ORDER BY
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Rank(Option<f64>);

impl Rank {
    fn cmp(&self, o: &Rank) -> std::cmp::Ordering {
        use std::cmp::Ordering;
        match (self.0, o.0) {
            (None, None) => Ordering::Equal,
            (None, _) => Ordering::Greater,
            (_, None) => Ordering::Less,
            (Some(a), Some(b)) => a.partial_cmp(&b).unwrap_or_else(|| a.is_nan().cmp(&b.is_nan())),
        }
    }
}

pub fn cmp_ranks(a: &[Rank], b: &[Rank]) -> std::cmp::Ordering {
    a.iter().zip(b).map(|(a, b)| a.cmp(b)).find(|o| o.is_ne()).unwrap_or(std::cmp::Ordering::Equal)
}

fn nears(all: &[Search]) -> impl Iterator<Item = (&Search, GeoOp)> {
    all.iter().filter_map(|s| match s.strategy {
        Strategy::Near(op) => Some((s, op)),
        _ => None,
    })
}

/// Is it a distance from a polygon or a circle, of which PostgreSQL's index
/// has only the box around it?
pub fn lossy(op: GeoOp) -> bool {
    matches!(op.name(), "dist_polyp" | "dist_cpoint")
}

/// Are the entries wanted in the order of a distance?
pub fn by_distance(all: &[Search]) -> bool {
    nears(all).next().is_some()
}

/// How near something in a page can be, at best
pub fn page_ranks(page: &[Union], all: &[Search]) -> Vec<Rank> {
    nears(all).map(|(s, _)| page.get(s.column).map_or(Rank(Some(0.0)), |u| u.nearest(s))).collect()
}

/// The distances of an entry
pub fn ranks(key: &[Datum], all: &[Search]) -> Vec<Rank> {
    nears(all)
        .map(|(s, op)| {
            let d = key.get(s.column).map(|d| geo::call(op, &[d.clone(), s.value.clone()]));
            Rank(match d {
                Some(Ok(Datum::Float8(v))) => Some(v),
                _ => None,
            })
        })
        .collect()
}

/// Can a page with these unions have a match (gistindex_keytest())?
pub fn may_match(page: &[Union], all: &[Search]) -> bool {
    all.iter().all(|s| page.get(s.column).is_none_or(|u| u.consistent(s)))
}

/// Does an entry match?
pub fn matches(key: &[Datum], all: &[Search]) -> bool {
    all.iter().all(|s| {
        let Some(d) = key.get(s.column) else { return true };
        match s.strategy {
            Strategy::Null => d.is_null(),
            Strategy::NotNull => !d.is_null(),
            Strategy::Near(_) | Strategy::Gin(_) | Strategy::Cmp(_) => true,
            _ if d.is_null() => false,
            Strategy::Match => match (d, &s.value) {
                (Datum::Bytea(b), Datum::TsQuery(q)) => entry_consistent(b, q),
                _ => true,
            },
            Strategy::Query(op) => match (d, &s.value) {
                (Datum::Int8(key), Datum::TsQuery(q)) => {
                    let (key, q) = (*key as u64, tsquery::sign(q));
                    key & q == if op == QueryOp::Contains { q } else { key }
                }
                _ => true,
            },
            Strategy::Net(op) => basic::call(op, &[d.clone(), s.value.clone()]).map_or(true, |d| d == Datum::Bool(true)),
            Strategy::Equal => crate::types::compare_datums(d, &s.value).is_eq(),
            Strategy::Op(op) => call(op, &[d.clone(), s.value.clone()], &DataType::Bool).map_or(true, |d| d == Datum::Bool(true)),
            // gist_point_consistent(): the box around it first, in which NaN
            // never is
            Strategy::Geo(op) if op.name().starts_with("pt_contained") && matches!(d, Datum::Geo(g) if geo::bounds(g).is_none()) => false,
            Strategy::Geo(op) => geo::call(op, &[d.clone(), s.value.clone()]).map_or(true, |d| d == Datum::Bool(true)),
        }
    })
}

pub fn add_key(page: &mut Vec<Union>, key: &[Datum]) {
    if page.len() < key.len() {
        page.resize(key.len(), Union::default());
    }
    page.iter_mut().zip(key).for_each(|(u, d)| u.add(d));
}

pub fn join(page: &mut Vec<Union>, o: &[Union]) {
    if page.len() < o.len() {
        page.resize(o.len(), Union::default());
    }
    page.iter_mut().zip(o).for_each(|(u, o)| u.join(o));
}
