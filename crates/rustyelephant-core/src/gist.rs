//! Port of src/backend/access/gist and src/backend/utils/adt/
//! rangetypes_gist.c (PostgreSQL 19.0), for ranges and multiranges: which
//! conditions an index can search for, and which of its pages can have a
//! match.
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

use crate::adt::rangetypes::{Bound, RangeOp, RangeVal, call, cmp_lower, cmp_upper, whole};
use crate::opclasscmds::{GIST, HASH, SPGIST};
use crate::plan::{BExpr, CmpOp, ScalarFunc};
use crate::types::{DataType, Datum};

/// The strategies of range_ops and multirange_ops, and the tests for NULL
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Strategy {
    Op(RangeOp),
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

/// match_clause_to_indexcol(): the condition as one on the key, the value,
/// and is the key on the left?
pub fn clause<'a>(c: &'a BExpr, key: &BExpr) -> Option<(Strategy, &'a BExpr, bool)> {
    use crate::optimizer::{is_key, is_steady};
    use RangeOp as R;
    const NONE: BExpr = BExpr::Const(Datum::Null);
    static NULL: BExpr = NONE;
    match c {
        BExpr::IsNull { expr, negated } if is_key(expr, key) => Some((if *negated { Strategy::NotNull } else { Strategy::Null }, &NULL, true)),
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
        _ => None,
    }
}

/// Can the index give back the values of its columns (gistcanreturn())?
/// That of multiranges has only the range around each
pub fn can_return(method: u32, types: &[DataType]) -> bool {
    match method {
        HASH => false,
        GIST | SPGIST => types.iter().all(|t| matches!(crate::pgtype::base_type(t), DataType::Range(_))),
        _ => true,
    }
}

// ----------------------------------------------------------------------
// The unions of pages
// ----------------------------------------------------------------------

/// What is below a downlink, in one column (range_super_union())
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Union {
    oid: u32,
    span: Option<(Bound, Bound)>,
    empty: bool,
    nulls: bool,
    /// a value that is no range: nothing is known then
    other: bool,
}

impl Union {
    pub fn add(&mut self, d: &Datum) {
        match d {
            Datum::Null => self.nulls = true,
            Datum::Range(r) => self.extend(r.oid, whole(d)),
            Datum::Multirange(m) => self.extend(crate::pgcat::get_multirange_range(m.oid), whole(d)),
            _ => self.other = true,
        }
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
            Strategy::NotNull => return self.empty || self.span.is_some(),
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
            Strategy::Null | Strategy::NotNull => true,
        }
    }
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
            _ if d.is_null() => false,
            Strategy::Equal => crate::types::compare_datums(d, &s.value).is_eq(),
            Strategy::Op(op) => call(op, &[d.clone(), s.value.clone()], &DataType::Bool).map_or(true, |d| d == Datum::Bool(true)),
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
