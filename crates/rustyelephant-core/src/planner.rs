//! The choice of scans, join order and join methods by cost: a port of the
//! parts of src/backend/optimizer that make and compare paths:
//! plan/initsplan.c (deconstruct_jointree, make_outerjoininfo,
//! distribute_qual_to_rels), path/equivclass.c, path/allpaths.c,
//! path/indxpath.c, path/joinrels.c, path/joinpath.c, path/pathkeys.c,
//! util/pathnode.c (add_path, set_cheapest) and plan/createplan.c.
//!
//! [`plan`] takes a tree of joins as the analyzer made it. Its columns are
//! numbered through all relations of the tree ("global" columns), and its
//! conditions are taken apart and given to the relations and joins that can
//! check them. Outer joins move past each other by the rules that PostgreSQL
//! had until version 15, which need no marks on the columns that an outer
//! join makes NULL.
//!
//! The numbers come from selfuncs.rs and costsize.rs. What a relation other
//! than a table costs (a subquery, a function, a partitioned table) is what
//! EXPLAIN would say of it.
//!
//! Portions Copyright (c) 1996-2026, PostgreSQL Global Development Group
//! Portions Copyright (c) 1994, Regents of the University of California

use crate::catalog::{Catalog, Table};
use crate::costsize::{Config, Cost, IndexSize, Qual, btree_size, clamp_row_est};
use crate::nodes::{BoolOp, BoolTestType, Node};
use crate::optimizer::{self, Settings, conjuncts, has_volatile, is_const, key_core};
use crate::pgcat;
use crate::plan::*;
use crate::predtest::strict_for;
use crate::rewrite::{hide_marks, lateral_columns, lift, mark, mark_query, marked, marks, move_marks, raise, reads_with, row_columns, substitute, under, unmark};
use crate::selfuncs::{ColInfo, Estimator, JoinSel, RelInfo, StatsRef, type_width};
use crate::types::{DataType, Datum};
use crate::fast::HashMap;
use std::collections::BTreeSet;
use std::rc::Rc;
use std::sync::Arc;

#[path = "partwise.rs"]
mod partwise;
pub use partwise::scans;

#[path = "eager.rs"]
mod eager;
pub use eager::{Eager, splits, splits_small};

/// A set of relations (Relids)
type Rels = u128;

fn bit(i: usize) -> Rels {
    1 << i
}

/// How far the rows of a plan are in the order that was wanted
#[derive(Debug, Clone, Default)]
pub struct Sorted {
    /// the leading keys by which they are sorted
    pub keys: usize,
    /// the keys that say nothing: all rows have the same value, or an
    /// earlier key says it
    pub same: Vec<usize>,
    /// if the first keys could be in any order: the one to sort by of all
    /// keys but `same`. `keys` counts these then
    pub order: Option<Vec<usize>>,
    /// what is disabled, but used
    pub disabled: u32,
}

/// What the plan above wants of the rows
#[derive(Debug, Clone, Default)]
pub struct Want {
    /// their order, by the plan's output columns
    pub order: Vec<SortKey>,
    /// how many of these keys can be in any order (GROUP BY, DISTINCT)
    pub any: usize,
    /// how many of them (0: all; below 1: this share)
    pub limit: f64,
    /// a sort has to give all rows, whatever the limit is
    pub whole: bool,
    /// the columns it reads (None: all)
    pub columns: Option<BTreeSet<usize>>,
    /// the rows of relations as a whole that are read above (BExpr::Row)
    pub rows: Vec<BExpr>,
    /// only these partitions of the tables (by their number among the
    /// relations that are joined); then only these partitions of those
    pub picks: Vec<Picks>,
    /// partial aggregates below a join; their states come after the columns
    pub eager: Option<Arc<Eager>>,
    /// a partial path: its rows are divided among workers. (The plan has
    /// none if there is no such path)
    pub partial: bool,
}

/// Which partition of each table
pub type Picks = Vec<(usize, usize)>;

/// What grouping by partition has to know of the rows that it reads
pub struct Grouped {
    /// the partitions of the tables that each partition of the join is of
    pub parts: Vec<Picks>,
    /// all relations, for EXPLAIN (Joined::tables)
    pub tables: Vec<(Arc<crate::plan::Rel>, f64, f64)>,
    /// every group is in one of them (group_by_has_partkey())
    pub full: bool,
}

// ----------------------------------------------------------------------
// The tree of joins
// ----------------------------------------------------------------------

struct Leaf {
    plan: Plan,
    width: usize,
    /// its first global column
    offset: usize,
    /// conditions on it alone, over global columns
    quals: Vec<BExpr>,
    /// the order that a subquery has
    order: Vec<SortKey>,
    /// the global columns that it reads: those of other relations, if it is
    /// LATERAL (lateral_vars)
    refs: Vec<usize>,
    /// its place in the range table of PostgreSQL: the items of a query come
    /// before those of the subqueries that become a part of it
    place: Vec<u32>,
}

enum Shape {
    Leaf(usize),
    Join { join: JoinType, left: Box<Tree>, right: Box<Tree>, on: Vec<BExpr> },
}

struct Tree {
    shape: Shape,
    /// conditions on its rows
    above: Vec<BExpr>,
}

impl Tree {
    fn has(&self, leaf: usize) -> bool {
        match &self.shape {
            Shape::Leaf(i) => *i == leaf,
            Shape::Join { left, right, .. } => left.has(leaf) || right.has(leaf),
        }
    }

    fn rels(&self) -> Rels {
        match &self.shape {
            Shape::Leaf(i) => bit(*i),
            Shape::Join { left, right, .. } => left.rels() | right.rels(),
        }
    }

    /// All conditions in it
    fn quals<'t>(&'t self, f: &mut dyn FnMut(&'t BExpr)) {
        if let Shape::Join { left, right, on, .. } = &self.shape {
            left.quals(f);
            right.quals(f);
            on.iter().for_each(&mut *f);
        }
        self.above.iter().for_each(f);
    }

    /// The relations that are joined by inner joins only, and the conditions
    /// that hold for all of their rows
    fn region<'t>(&'t self, leaves: &mut Vec<usize>, conds: &mut Vec<&'t BExpr>) {
        conds.extend(&self.above);
        match &self.shape {
            Shape::Leaf(i) => leaves.push(*i),
            Shape::Join { join: JoinType::Inner, left, right, on } => {
                conds.extend(on);
                left.region(leaves, conds);
                right.region(leaves, conds);
            }
            _ => {}
        }
    }

    /// Without the relation `gone`, whose columns `change` replaces
    fn without(self, gone: usize, change: &dyn Fn(BExpr) -> Option<BExpr>) -> Option<Tree> {
        let new = |v: Vec<BExpr>| {
            v.into_iter().filter_map(change).fold(Vec::new(), |mut v: Vec<BExpr>, q| {
                if !v.contains(&q) {
                    v.push(q);
                }
                v
            })
        };
        let mut above = new(self.above);
        let shape = match self.shape {
            Shape::Leaf(i) => Shape::Leaf(i),
            Shape::Join { join, left, right, on } => {
                let on = new(on);
                let only = |t: &Tree| matches!(t.shape, Shape::Leaf(i) if i == gone);
                if only(&left) || only(&right) {
                    let (stays, goes) = if only(&left) { (right, left) } else { (left, right) };
                    let mut t = stays.without(gone, change)?;
                    for q in on.into_iter().chain(new(goes.above)).chain(above) {
                        if !t.above.contains(&q) {
                            t.above.push(q);
                        }
                    }
                    return Some(t);
                }
                Shape::Join { join, left: Box::new(left.without(gone, change)?), right: Box::new(right.without(gone, change)?), on }
            }
        };
        // (what is checked below holds above, unless the join adds rows that
        // lack that side)
        if let Shape::Join { join, left, right, .. } = &shape {
            let keeps = |t: &Tree, others: &[JoinType], q: &BExpr| !others.contains(join) && t.above.contains(q);
            above.retain(|q| !keeps(left, &[JoinType::Right, JoinType::Full, JoinType::RightAnti], q) && !keeps(right, &[JoinType::Left, JoinType::Full, JoinType::Anti], q));
        }
        Some(Tree { shape, above })
    }
}

struct Flat<'a> {
    cat: &'a Catalog,
    leaves: Vec<Leaf>,
    columns: usize,
    /// a condition reads what is not there where it would be checked
    bad: bool,
    /// the place of the subquery whose items are added
    level: Vec<u32>,
}

/// Where an item of FROM is
#[derive(Clone, Copy)]
struct Place<'e> {
    /// what LATERAL items see, as expressions over global columns. None:
    /// they see the row of a join that is not planned here
    row: Option<&'e [BExpr]>,
    /// an outer join may make its columns NULL. (Of a full join, only plain
    /// columns are looked through)
    nulled: Option<JoinType>,
}

/// A subquery on its own
const ALONE: Place = Place { row: Some(&[]), nulled: None };

impl Flat<'_> {
    /// pull_up_sublinks_qual_recurse(): EXISTS and IN as a semi-join of `t`
    /// with the subquery, their opposites as an anti-join
    fn pull(&mut self, t: &mut Tree, q: &BExpr) -> bool {
        let Some((kind, query, test, not)) = sublink(q) else { return false };
        let within = |this: &Self, t: &Tree, e: &BExpr| row_columns(e).into_iter().all(|c| t.has(leaf_of(&this.leaves, c)));
        if !pullable(q) || !within(self, t, q) || self.leaves.len() > 100 {
            // (a LATERAL subquery whose condition is a semi-join for the
            // rows of others is planned by itself)
            self.bad |= !self.level.is_empty() && pullable(q) && !within(self, t, q);
            return false;
        }
        let (leaves, columns) = (self.leaves.len(), self.columns);
        let made = if kind == SubLinkKind::Exists {
            // convert_EXISTS_sublink_to_join()
            let Some((from, quals)) = exists_parts(&query.plan) else { return false };
            if quals.iter().any(|q| has_volatile(q)) {
                return false;
            }
            let Some(width) = optimizer::width_of(from) else { return false };
            let (r, row) = self.nested(true, from, width, ALONE);
            let on: Vec<BExpr> = quals.into_iter().map(|q| lift(q, &row)).collect();
            Some((r, on))
        } else {
            self.any_join(t, query, test.expect("IN has an operand"), not)
        };
        let Some((mut r, on)) = made else {
            self.leaves.truncate(leaves);
            self.columns = columns;
            return false;
        };
        let mut rest = Vec::new();
        for q in on {
            if !(self.pull(&mut r, &q) || (!not && self.pull(t, &q))) {
                rest.push(q);
            }
        }
        let left = std::mem::replace(t, Tree { shape: Shape::Leaf(0), above: vec![] });
        t.shape = Shape::Join { join: if not { JoinType::Anti } else { JoinType::Semi }, left: Box::new(left), right: Box::new(r), on: rest };
        true
    }

    /// convert_ANY_sublink_to_join()
    fn any_join(&mut self, t: &Tree, query: &Query, test: &BExpr, not: bool) -> Option<(Tree, Vec<BExpr>)> {
        let n = query.columns.len();
        let tests: Vec<&BExpr> = match test {
            BExpr::Row(v, _) if n > 1 => v.iter().collect(),
            t => vec![t],
        };
        let plain = |e: &BExpr| !has_volatile(e) && !optimizer::has_sublink(e) && !optimizer::has_set(e);
        if tests.len() != n || !tests.iter().all(|e| plain(e)) {
            return None;
        }
        // (one that only selects becomes part of the query)
        let simple = match &query.plan {
            // (the values as the operator wants them)
            Plan::Project { input, exprs } if exprs.len() == n && exprs.iter().all(plain) => match &**input {
                Plan::Project { input, exprs: own } if own.iter().all(plain) && from_where(input).is_some() => from_where(input).map(|f| (f, exprs.iter().map(|e| substitute(e, own)).collect::<Vec<_>>())),
                _ => from_where(input).map(|f| (f, exprs.clone())),
            },
            _ => None,
        };
        let (r, row, mut on) = match simple {
            Some(((from, quals), exprs)) if !quals.iter().any(|q| has_volatile(q)) => {
                let (r, row) = self.nested(true, from, optimizer::width_of(from)?, ALONE);
                let on = quals.into_iter().map(|q| lift(q, &row)).collect();
                (r, exprs.iter().map(|e| lift(e, &row)).collect::<Vec<_>>(), on)
            }
            _ => {
                // (one that reads the rows is like LATERAL)
                let mut query = query.clone();
                if crate::analyze::plan_refs_outer(&query.plan, 0) {
                    if reads_with(&query.plan) {
                        return None;
                    }
                    query.plan = mark_query(&query.plan);
                }
                let cols = query.columns.iter().map(|c| (c.name.clone(), c.ty.clone())).collect();
                let rel = crate::plan::Rel { alias: "unnamed_subquery".into(), name: String::new(), system: false, cte: false, cols, barrier: false, pulled: 0, virt: None, keep: None, tlist: None, rule: false, parallel: 0, current: None };
                let (r, row) = self.leaf(&Plan::SubqueryScan { query: Box::new(query), rel: Arc::new(rel) }, n, ALONE);
                (r, row, vec![])
            }
        };
        // NOT IN is the opposite only where nothing can be NULL
        if not && !(tests.iter().all(|e| self.not_null(t, e)) && (0..n).all(|i| output_not_null(&query.plan, i, self.cat))) {
            return None;
        }
        on.extend(tests.into_iter().zip(row).map(|(l, r)| BExpr::Cmp { op: CmpOp::Eq, left: Box::new(l.clone()), right: Box::new(r) }));
        Some((r, on))
    }

    /// expr_is_nonnullable()
    fn not_null(&self, t: &Tree, e: &BExpr) -> bool {
        let nulled = nullable_rels(t);
        crate::simplify::nonnull(key_core(e), &|c| {
            let i = leaf_of(&self.leaves, c);
            let l = &self.leaves[i];
            nulled & bit(i) == 0 && crate::simplify::not_null_columns(&l.plan, self.cat).get(c - l.offset).copied().unwrap_or(false)
        })
    }

    fn leaf(&mut self, p: &Plan, width: usize, at: Place) -> (Tree, Vec<BExpr>) {
        let offset = self.columns;
        self.columns += width;
        let (mut plan, mut refs) = (p.clone(), vec![]);
        if let Some(row) = at.row
            && !matches!(p, Plan::SeqScan { .. } | Plan::Append(_) | Plan::Values { .. } | Plan::Result)
        {
            if !lateral_columns(p).is_empty() {
                plan = crate::rewrite::map_lateral(p, usize::MAX, &|i| row.get(i).map_or(BExpr::Const(Datum::Null), mark));
            }
            refs = marks(&plan);
        }
        let place = self.level.iter().copied().chain([0, self.leaves.len() as u32]).collect();
        self.leaves.push(Leaf { order: optimizer::order_of(p), plan, width, offset, quals: vec![], refs, place });
        (Tree { shape: Shape::Leaf(self.leaves.len() - 1), above: vec![] }, (offset..offset + width).map(BExpr::Column).collect())
    }

    fn rels(&self, e: &BExpr) -> Rels {
        row_columns(e).into_iter().fold(0, |a, c| a | bit(leaf_of(&self.leaves, c)))
    }

    /// Are the output columns of an item (its own global columns start with
    /// `from`) NULL if those that they are made of are? If not, an outer join
    /// needs them as they are (pullup_replace_vars(): PlaceHolderVars)
    fn keeps(out: &[BExpr], from: usize, join: JoinType) -> bool {
        out.iter().all(|e| match e {
            BExpr::Column(c) => *c >= from,
            _ if join == JoinType::Full => false,
            e => row_columns(e).into_iter().any(|c| c >= from && strict_for(e, &BExpr::Column(c), false)),
        })
    }

    /// Conditions of an item below an outer join that read what is outside
    /// of it are some of that join's
    fn hoist(&self, t: &mut Tree, own: Rels, to: &mut Vec<BExpr>) {
        let mut take = |quals: &mut Vec<BExpr>| {
            let (out, stay): (Vec<_>, Vec<_>) = std::mem::take(quals).into_iter().partition(|q| self.rels(q) & !own != 0);
            to.extend(out);
            *quals = stay;
        };
        take(&mut t.above);
        match &mut t.shape {
            Shape::Join { join: JoinType::Inner, left, right, on } => {
                take(on);
                self.hoist(left, own, to);
                self.hoist(right, own, to);
            }
            Shape::Join { join: JoinType::Left | JoinType::Semi | JoinType::Anti, left, .. } => self.hoist(left, own, to),
            _ => {}
        }
    }

    /// The items of a subquery that becomes a part of the query
    /// `first`: one of a condition; those are first
    fn nested(&mut self, first: bool, p: &Plan, width: usize, at: Place) -> (Tree, Vec<BExpr>) {
        let n = self.level.len();
        self.level.extend([if first { 1 } else { 2 }, self.leaves.len() as u32]);
        let made = self.add(p, width, at);
        self.level.truncate(n);
        made
    }

    /// A join of two items
    fn join(&mut self, join: JoinType, mut l: Tree, mut r: Tree, mut on: Vec<BExpr>) -> Tree {
        // subqueries go to the side that has no rows of its own
        match join {
            JoinType::Left => on.retain(|q| !self.pull(&mut r, q)),
            JoinType::Right => on.retain(|q| !self.pull(&mut l, q)),
            JoinType::Inner => {
                let mut t = Tree { shape: Shape::Join { join, left: Box::new(l), right: Box::new(r), on: vec![] }, above: vec![] };
                let (mut rest, mut subs) = (vec![], vec![]);
                on.into_iter().for_each(|q| if sublink(&q).is_some() { subs.push(q) } else { rest.push(q) });
                if let Shape::Join { on, .. } = &mut t.shape {
                    *on = rest;
                }
                for q in subs {
                    if !self.pull(&mut t, &q) {
                        t.above.push(q);
                    }
                }
                return t;
            }
            _ => {}
        }
        let (join, l, mut r) = if join == JoinType::Right { (JoinType::Left, r, l) } else { (join, l, r) };
        let own = r.rels();
        if join != JoinType::Full {
            self.hoist(&mut r, own, &mut on);
        }
        let both = own | l.rels();
        self.bad |= on.iter().any(|q| self.rels(q) & !both != 0);
        let mut inside = |t: &Tree, own: Rels| {
            let mut bad = false;
            t.quals(&mut |q| bad |= self.rels(q) & !own != 0);
            self.bad |= bad;
        };
        inside(&r, own);
        if join == JoinType::Full {
            inside(&l, l.rels());
        }
        Tree { shape: Shape::Join { join, left: Box::new(l), right: Box::new(r), on }, above: vec![] }
    }

    /// The joins of a plan, and its output columns as expressions over
    /// global columns
    fn add(&mut self, p: &Plan, width: usize, at: Place) -> (Tree, Vec<BExpr>) {
        let (leaves, columns) = (self.leaves.len(), self.columns);
        let undo = |this: &mut Self| {
            this.leaves.truncate(leaves);
            this.columns = columns;
            this.leaf(p, width, at)
        };
        let over = |e: &BExpr, row: &[BExpr]| unmark(&substitute(e, row));
        match p {
            Plan::NestLoop { .. } | Plan::Lateral { .. } | Plan::LateralFunction { .. } => {
                let function;
                let (join, left, right, qual, left_width, right_width) = match p {
                    Plan::NestLoop { join, left, right, qual, left_width, right_width, method: Method::Auto } => (*join, left, &**right, qual, *left_width, *right_width),
                    // (what the right side sees: the row before this join's
                    // left side, and that)
                    Plan::Lateral { join, left, right, qual, base, left_width, right_width } if at.row.is_some_and(|r| r.len() == *base) => (*join, left, &**right, qual, *left_width, *right_width),
                    Plan::LateralFunction { left, func, args, ordinality, qual, outer, width: own, rel } if at.row.is_some() => {
                        let base = at.row.map_or(0, |r| r.len());
                        let args = args.iter().map(|a| a.map_columns(&|i| i + base)).collect();
                        function = Plan::FunctionScan { func: *func, args, ordinality: *ordinality, rel: rel.clone() };
                        let Some(left_width) = optimizer::width_of(left) else { return self.leaf(p, width, at) };
                        (if *outer { JoinType::Left } else { JoinType::Inner }, left, &function, qual, left_width, *own)
                    }
                    p => return self.leaf(p, width, at),
                };
                let nulled = |here: bool| if here { Some(if join == JoinType::Full || at.nulled == Some(JoinType::Full) { JoinType::Full } else { JoinType::Left }) } else { at.nulled };
                // what an outer join makes NULL has to be NULL if the
                // columns below are
                let (l_at, r_at) = (nulled(matches!(join, JoinType::Right | JoinType::Full)), nulled(matches!(join, JoinType::Left | JoinType::Full)));
                let (mut l, mut lo) = self.add(left, left_width, Place { nulled: l_at, ..at });
                if matches!(join, JoinType::Right | JoinType::Full) && !Self::keeps(&lo, columns, join) {
                    self.leaves.truncate(leaves);
                    self.columns = columns;
                    (l, lo) = self.leaf(left, left_width, at);
                }
                let row: Option<Vec<BExpr>> = at.row.map(|r| r.iter().chain(&lo).cloned().collect());
                let r_at = Place { row: row.as_deref(), nulled: r_at };
                let (n, c) = (self.leaves.len(), self.columns);
                let (mut r, mut ro) = self.add(right, right_width, r_at);
                if matches!(join, JoinType::Left | JoinType::Full) && !Self::keeps(&ro, c, join) {
                    self.leaves.truncate(n);
                    self.columns = c;
                    (r, ro) = self.leaf(right, right_width, r_at);
                }
                lo.extend(ro);
                let on = qual.iter().flat_map(conjuncts).map(|q| over(q, &lo)).collect();
                (self.join(join, l, r, on), lo)
            }
            Plan::Filter { input, qual } => {
                let mut strict = BTreeSet::new();
                for q in conjuncts(qual) {
                    strict.extend(row_columns(q).into_iter().filter(|c| strict_for(q, &BExpr::Column(*c), true)));
                }
                let inner = inner_by(input, &strict);
                let (mut t, out) = self.add(inner.as_ref().unwrap_or(input), width, at);
                let mut rest = Vec::new();
                for q in conjuncts(qual) {
                    let q = over(q, &out);
                    if let Some(list) = values_list(&q) {
                        rest.push(list);
                    } else if !self.pull(&mut t, &q) {
                        rest.push(q);
                    }
                }
                t.above.extend(rest);
                (t, out)
            }
            Plan::Project { input, exprs } if joins(input) || one_row(p) => match optimizer::width_of(input) {
                Some(w) if exprs.iter().all(plain) => {
                    let (t, out) = self.add(input, w, at);
                    (t, exprs.iter().map(|e| over(&crate::simplify::fold(e, &|_| false), &out)).collect())
                }
                _ => self.leaf(p, width, at),
            },
            // pull_up_constant_function(), of a function that the system has
            // (constant_functions() did it for the others)
            Plan::FunctionScan { func: crate::syscat::Srf::Scalar(_), args, ordinality: false, .. } if width == 1 && args.len() == 1 && matches!(optimizer::constant(&args[0]), BExpr::Const(_)) => {
                let (t, _) = self.leaf(&Plan::Result, 0, at);
                (t, vec![optimizer::constant(&args[0])])
            }
            // pull_up_simple_values()
            Plan::ValuesScan { rows } if one_row(p) => {
                let (t, out) = self.leaf(&Plan::Result, 0, at);
                (t, rows[0].iter().map(|e| over(e, &out)).collect())
            }
            // is_simple_subquery()
            Plan::SubqueryScan { query, rel } if !rel.barrier && (joins(&query.plan) || one_row(&query.plan)) && crate::explain::is_simple(&query.plan) => {
                let raised;
                let mut plan = &query.plan;
                if crate::analyze::plan_refs_outer(plan, 0) {
                    let row = at.row.unwrap_or(&[]);
                    if reads_with(plan) || at.row.is_none() && !lateral_columns(p).is_empty() {
                        return self.leaf(p, width, at);
                    }
                    raised = raise(plan, row);
                    plan = &raised;
                }
                let bad = std::mem::replace(&mut self.bad, false);
                let (t, out) = self.nested(false, plan, width, Place { row: Some(&[]), nulled: at.nulled });
                let fails = std::mem::replace(&mut self.bad, bad);
                if fails || out.len() != width || at.nulled.is_some_and(|j| !Self::keeps(&out, columns, j)) {
                    return undo(self);
                }
                match self.leaves.get_mut(leaves).map(|l| &mut l.plan) {
                    Some(Plan::SeqScan { rel, .. }) => Arc::make_mut(rel).pulled += 1,
                    Some(Plan::Append(a)) => Arc::make_mut(&mut a.rel).pulled += 1,
                    _ => {}
                }
                (t, out)
            }
            p => self.leaf(p, width, at),
        }
    }
}

/// reduce_outer_joins(), as far as conditions right above the joins say so:
/// what a left join has on its right side can become a part of the query more
/// often if it is an inner join. None: nothing changes
fn inner_by(p: &Plan, strict: &BTreeSet<usize>) -> Option<Plan> {
    if strict.is_empty() {
        return None;
    }
    let sides = |n: usize| -> (BTreeSet<usize>, BTreeSet<usize>) { (strict.iter().copied().filter(|c| *c < n).collect(), strict.iter().filter(|c| **c >= n).map(|c| c - n).collect()) };
    let mut new = match p {
        Plan::NestLoop { join: JoinType::Left | JoinType::Inner, .. } | Plan::Lateral { join: JoinType::Left | JoinType::Inner, .. } => p.clone(),
        Plan::LateralFunction { left, outer, .. } => {
            let n = optimizer::width_of(left)?;
            let (l, r) = sides(n);
            let (below, hit) = (inner_by(left, &l), *outer && !r.is_empty());
            if below.is_none() && !hit {
                return None;
            }
            let mut new = p.clone();
            if let Plan::LateralFunction { left, outer, .. } = &mut new {
                *outer &= !hit;
                if let Some(b) = below {
                    **left = b;
                }
            }
            return Some(new);
        }
        _ => return None,
    };
    let (Plan::NestLoop { join, left, right, left_width, .. } | Plan::Lateral { join, left, right, left_width, .. }) = &mut new else { return None };
    let (l, r) = sides(*left_width);
    let mut changed = false;
    if *join == JoinType::Left && !r.is_empty() {
        *join = JoinType::Inner;
        changed = true;
    }
    if let Some(b) = inner_by(left, &l) {
        **left = b;
        changed = true;
    }
    if *join == JoinType::Inner
        && let Some(b) = inner_by(right, &r)
    {
        **right = b;
        changed = true;
    }
    changed.then_some(new)
}

/// Does it compare a column as a type that has fewer values? The index is not
/// for that
fn narrowed(e: &BExpr) -> bool {
    let size = |t: &DataType| match t {
        DataType::Int2 => 2,
        DataType::Int4 => 4,
        DataType::Int8 => 8,
        _ => 0,
    };
    let mut found = false;
    e.transform(&mut |x| {
        found |= matches!(x, BExpr::Cast { expr, from, to, .. } if !is_const(expr) && size(to) > 0 && size(to) < size(from));
        None
    });
    found
}

fn is_union_all(p: &Plan) -> bool {
    matches!(p, Plan::SubqueryScan { query, .. } if matches!(query.plan, Plan::SetOp { op: crate::ast::SetOp::Union, all: true, .. }))
}

/// Can it be computed anywhere, and as often as it is read?
fn plain(e: &BExpr) -> bool {
    !has_volatile(e) && !optimizer::has_sublink(e) && !optimizer::has_set(e)
}

/// A subquery without FROM (RTE_RESULT), or a VALUES list with one row
fn one_row(p: &Plan) -> bool {
    match p {
        Plan::Result => true,
        Plan::Filter { input, qual } => one_row(input) && conjuncts(qual).into_iter().all(plain),
        Plan::Project { input, exprs } => one_row(input) && exprs.iter().all(plain),
        Plan::ValuesScan { rows } => rows.len() == 1 && rows[0].iter().all(plain),
        _ => false,
    }
}

/// The relations whose columns an outer join in it may make NULL
fn nullable_rels(t: &Tree) -> Rels {
    let Shape::Join { join, left, right, .. } = &t.shape else { return 0 };
    nullable_rels(left)
        | nullable_rels(right)
        | match join {
            JoinType::Inner | JoinType::Semi => 0,
            JoinType::Full => left.rels() | right.rels(),
            _ => right.rels(),
        }
}

/// query_outputs_are_not_nullable(): is this column of a query never NULL,
/// by what its tables and conditions say?
fn output_not_null(p: &Plan, c: usize, cat: &Catalog) -> bool {
    let strict = |q: &BExpr| conjuncts(q).into_iter().any(|q| match q.bare() {
        BExpr::IsNull { expr, negated: true } => *key_core(expr) == BExpr::Column(c),
        q => crate::predtest::strict_for(q, &BExpr::Column(c), true),
    });
    match p {
        Plan::Unique { input, .. } | Plan::DistinctOn { input, .. } | Plan::Trim { input, .. } | Plan::Sort { input, .. } | Plan::Limit { input, .. } | Plan::LockRows { input, .. } => output_not_null(input, c, cat),
        Plan::Project { input, exprs } => exprs.get(c).is_some_and(|e| crate::simplify::nonnull(key_core(e), &|c| output_not_null(input, c, cat))),
        Plan::Agg { input, group_keys, sets, .. } => sets.is_empty() && group_keys.get(c).is_some_and(|e| crate::simplify::nonnull(key_core(e), &|c| output_not_null(input, c, cat))),
        // (HAVING is not looked at)
        Plan::Filter { input, qual } => output_not_null(input, c, cat) || (!matches!(**input, Plan::Agg { .. }) && strict(qual)),
        Plan::NestLoop { join, left, right, qual, left_width, .. } => {
            let there = match (join, c < *left_width) {
                (JoinType::Inner, true) | (JoinType::Left | JoinType::Semi | JoinType::Anti, true) => output_not_null(left, c, cat),
                (JoinType::Inner | JoinType::Right, false) => output_not_null(right, c - left_width, cat),
                _ => false,
            };
            there || (*join == JoinType::Inner && qual.as_ref().is_some_and(strict))
        }
        p => crate::simplify::not_null_columns(p, cat).get(c).copied().unwrap_or(false),
    }
}

/// EXISTS or IN as a condition, and is it negated?
fn sublink(q: &BExpr) -> Option<(SubLinkKind, &Query, Option<&BExpr>, bool)> {
    match q {
        BExpr::SubLink { kind: kind @ (SubLinkKind::Exists | SubLinkKind::Any), plan, test, negated } => Some((*kind, &**plan, test.as_deref(), *negated)),
        BExpr::Not(x) => sublink(x).map(|(k, p, t, n)| (k, p, t, !n)),
        _ => None,
    }
}

/// convert_VALUES_to_ANY(): x IN (VALUES (1), (2)) is x IN (1, 2)
fn values_list(q: &BExpr) -> Option<BExpr> {
    let (SubLinkKind::Any, query, Some(test), false) = sublink(q)? else { return None };
    let Plan::ValuesScan { rows } = &query.plan else { return None };
    let list: Option<Vec<BExpr>> = rows.iter().map(|r| if let [e] = &r[..] && let c @ BExpr::Const(_) = optimizer::constant(e) { Some(c) } else { None }).collect();
    let list = list.filter(|l| l.len() > 1)?;
    (!has_volatile(test) && !matches!(test, BExpr::Row(..)) && !row_columns(test).is_empty()).then(|| BExpr::InList { expr: Box::new(test.clone()), list, negated: false })
}

/// Not planned yet
fn raw(p: &Plan) -> bool {
    match p {
        Plan::IndexScan { .. } | Plan::IndexNestLoop { .. } | Plan::PartNestLoop(_) => false,
        Plan::NestLoop { left, right, method, .. } => *method == Method::Auto && raw(left) && raw(right),
        Plan::Lateral { left, right, .. } => raw(left) && raw(right),
        Plan::LateralFunction { left, .. } => raw(left),
        Plan::Filter { input, .. } | Plan::Project { input, .. } => raw(input),
        Plan::SubqueryScan { query, .. } => raw(&query.plan),
        _ => true,
    }
}

/// simplify_EXISTS_query(): (FROM, WHERE) of a subquery of which only the
/// existence of rows matters
fn exists_parts(p: &Plan) -> Option<(&Plan, Vec<&BExpr>)> {
    match p {
        Plan::Project { input, exprs } if !exprs.iter().any(BExpr::returns_set) => exists_parts(input),
        Plan::Trim { input, .. } | Plan::Sort { input, .. } | Plan::Unique { input, .. } | Plan::DistinctOn { input, .. } => exists_parts(input),
        Plan::Limit { input, limit, offset: None } => match limit.as_ref().map(optimizer::constant) {
            None | Some(BExpr::Const(Datum::Null)) => exists_parts(input),
            Some(BExpr::Const(d)) if d.as_i64().is_some_and(|n| n > 0) => exists_parts(input),
            _ => None,
        },
        Plan::Agg { input, group_keys, sets, aggs, .. } if !group_keys.is_empty() && sets.is_empty() && aggs.is_empty() => exists_parts(input),
        p => from_where(p),
    }
}

fn from_where(p: &Plan) -> Option<(&Plan, Vec<&BExpr>)> {
    let (from, quals) = match p {
        Plan::Filter { input, qual } => (&**input, conjuncts(qual)),
        p => (p, vec![]),
    };
    let item = matches!(
        from,
        Plan::SeqScan { .. } | Plan::Append(_) | Plan::NestLoop { .. } | Plan::Lateral { .. } | Plan::LateralFunction { .. } | Plan::SubqueryScan { .. } | Plan::FunctionScan { .. } | Plan::Values { .. } | Plan::WorkTableScan { .. } | Plan::CteScan { .. } | Plan::Project { .. } | Plan::Filter { .. }
    );
    // (the columns of USING are a select list over a join)
    let ok = item && raw(from) && lateral_columns(from).is_empty() && !crate::analyze::plan_refs_outer(from, 0) && (!matches!(from, Plan::Project { .. } | Plan::Filter { .. }) || joins(from));
    ok.then_some((from, quals))
}

/// Can it have become a join? (Whether it does is up to Flat::pull())
fn pullable(q: &BExpr) -> bool {
    match sublink(q) {
        Some((SubLinkKind::Exists, p, ..)) => !row_columns(q).is_empty() && exists_parts(&p.plan).is_some(),
        Some((_, _, Some(t), _)) => !row_columns(t).is_empty(),
        _ => false,
    }
}

/// Is it a join or a table, under conditions and select lists?
fn joins(p: &Plan) -> bool {
    match p {
        Plan::Append(a) => a.joined.is_none() && a.order.is_empty(),
        Plan::Filter { input, qual } => joins(input) || (matches!(**input, Plan::SubqueryScan { .. } | Plan::FunctionScan { .. } | Plan::Values { .. } | Plan::WorkTableScan { .. } | Plan::CteScan { .. }) && conjuncts(qual).into_iter().any(pullable)),
        Plan::Project { input, .. } => joins(input),
        Plan::SubqueryScan { query, rel } => !rel.barrier && joins(&query.plan),
        Plan::NestLoop { method: Method::Auto, .. } | Plan::Lateral { .. } | Plan::LateralFunction { .. } | Plan::SeqScan { .. } => true,
        _ => false,
    }
}

/// The expression that a condition's columns belong to: the leaf of each
fn leaf_of(leaves: &[Leaf], column: usize) -> usize {
    leaves.partition_point(|l| l.offset <= column) - 1
}

// ----------------------------------------------------------------------
// Conditions
// ----------------------------------------------------------------------

/// RestrictInfo
struct Clause {
    /// over global columns
    expr: BExpr,
    node: Node,
    /// the relations it reads (clause_relids)
    rels: Rels,
    /// where it can be checked first (required_relids)
    required: Rels,
    /// an equality of two sides that read different relations
    sides: Option<Sides>,
    /// a condition of an outer join that reads what one below it may have
    /// made NULL
    delayed: bool,
    /// not a condition of an outer join itself (is_pushed_down)
    pushed: bool,
    /// the relations of the join whose rows stay without a match of it
    /// (outer_relids)
    outer: Rels,
    cost: Qual,
}

#[derive(Clone, Copy)]
struct Sides {
    left: Rels,
    right: Rels,
    /// their equivalence classes
    left_class: usize,
    right_class: usize,
}

/// EquivalenceClass: expressions that are equal in every row
struct Class {
    members: Vec<(BExpr, Rels)>,
    /// something constant that they are equal to
    constant: Option<BExpr>,
    /// the conditions that say so
    sources: Vec<BExpr>,
    /// it is about rows that an outer join above may make NULL
    below: bool,
    /// became part of another one
    merged: Option<usize>,
    /// it has two constants that differ
    never: bool,
}

/// PathKey
#[derive(Debug, Clone, Copy, PartialEq)]
struct Key {
    class: usize,
    desc: bool,
    nulls_first: bool,
}

/// SpecialJoinInfo
#[derive(Clone)]
struct Special {
    /// Left, Full, Semi or Anti
    kind: JoinType,
    full: bool,
    /// Semi: the columns of the right side that are compared, if its
    /// duplicates can be left out by them (compute_semijoin_info())
    unique: Option<Vec<usize>>,
    min_left: Rels,
    min_right: Rels,
    syn_left: Rels,
    syn_right: Rels,
    lhs_strict: bool,
    delay_upper: bool,
}

impl Special {
    /// the relations whose columns it makes NULL
    fn nulls(&self) -> Rels {
        match self.kind {
            JoinType::Semi => 0,
            JoinType::Full => self.syn_left | self.syn_right,
            _ => self.syn_right,
        }
    }
}

/// joinlist
enum Item {
    Rel(usize),
    List(Vec<Item>),
}

// ----------------------------------------------------------------------
// Paths
// ----------------------------------------------------------------------

struct Path {
    kind: Kind,
    cost: Cost,
    disabled: u32,
    keys: Vec<Key>,
    /// parallel_workers: several processes give the rows, a part each
    workers: u32,
    /// parallel_aware: this node itself divides the work among them
    aware: bool,
    /// parallel_safe: a worker can run it
    safe: bool,
}

impl Path {
    fn new() -> Path {
        Path { kind: Kind::Dummy(0), cost: Cost::default(), disabled: 0, keys: vec![], workers: 0, aware: false, safe: false }
    }
}

enum Kind {
    /// relations that have no rows, or whose join has none (mark_dummy_rel())
    Dummy(Rels),
    /// partitions, or joins of them: which of the planners below made the
    /// path of each. `keys`: their order, if they have one; and are they
    /// merged?
    /// Parallel Append: the first `alone` of them are no partial paths
    Append { rels: Rels, items: Vec<(Vec<usize>, Rc<Path>)>, keys: Vec<Key>, merge: bool, alone: usize },
    /// a relation as it is, or a table from start to end
    Whole(usize),
    Index { leaf: usize, index: usize, order: ScanOrder },
    /// a table by a bitmap of several indexes
    Bitmap { leaf: usize, tree: Arc<BitmapTree> },
    Join(Box<JoinPath>),
    /// without duplicates in the first `keys` of these columns; by a hash
    /// table or in order, after a sort if there are keys for it (and how
    /// many of them it is in the order of already)
    Unique { input: Rc<Path>, keys: usize, columns: Vec<usize>, sort: Option<(Vec<Key>, usize)> },
    /// partial aggregates by these columns (with others that depend on
    /// them), sorted likewise
    Partial { input: Rc<Path>, keys: Vec<usize>, others: Vec<usize>, sort: Option<(Vec<Key>, usize)> },
    /// the rows of a partial path. GatherMerge: in the order of these keys,
    /// by which each worker sorts first (`sort`: and how many of them its
    /// rows are in the order of already)
    Gather { input: Rc<Path>, rels: Rels, merge: Option<Vec<Key>>, sort: Option<usize> },
}

struct JoinPath {
    join: JoinType,
    outer: Rc<Path>,
    inner: Rc<Path>,
    clauses: Rc<Vec<Rc<Clause>>>,
    /// inner_unique
    unique: bool,
    how: How,
}

enum How {
    Loop { keep: bool },
    /// the inner side's index `index`, for each row of the outer one
    Lookup { look: Rc<Look>, bitmap: bool, memo: Option<Arc<Memo>> },
    /// the same for all partitions of the inner side
    Spread { spread: Rc<partwise::Spread>, memo: Option<Arc<Memo>> },
    /// the inner side is run for each outer row, which it reads
    Lateral { memo: Option<Arc<Memo>> },
    /// a bitmap of several indexes of the inner side, for each outer row
    Bitmap { look: Rc<BitLook>, memo: Option<Arc<Memo>> },
    Hash,
    Merge { clauses: Vec<Rc<Clause>>, outer_sort: Vec<Key>, presorted: usize, inner_sort: Vec<Key>, keys: Vec<Key>, keep: bool },
}

/// A way to look up the rows of a table by values of others: a path with
/// parameters
struct Look {
    leaf: usize,
    index: usize,
    /// one list for each alternative of an OR
    keys: Vec<Vec<BExpr>>,
    /// bounds of the key after those
    lower: Option<(BExpr, bool)>,
    upper: Option<(BExpr, bool)>,
    /// what else an index that is no btree looks for
    search: Vec<crate::gist::SearchExpr>,
    /// the conditions of the join that the index checks, and all those that
    /// the scan can check (ppi_clauses)
    used: Vec<Rc<Clause>>,
    all: Vec<Rc<Clause>>,
    /// which conditions of the table the index checks
    own: Vec<usize>,
    /// the relations whose values it takes
    from: Rels,
}

impl Look {
    /// The alternatives of an OR are one list of values: key = ANY (...)
    fn listed(&self) -> bool {
        self.used.iter().any(|q| optimizer::all_equal(q.expr.bare()))
    }
}

/// A bitmap that is made of values of other relations: a BitmapHeapPath with
/// parameters
struct BitLook {
    leaf: usize,
    /// the conditions of the join that the scan checks (ppi_clauses)
    all: Vec<Rc<Clause>>,
    tree: Arc<BitmapTree>,
    cost: Cost,
    loops: f64,
}

/// RelOptInfo
struct Rel {
    rels: Rels,
    rows: f64,
    paths: Vec<Rc<Path>>,
    total: Option<Rc<Path>>,
    startup: Option<Rc<Path>>,
    parts: Option<partwise::Parts>,
    /// the relations whose rows all its paths need (lateral_relids)
    lateral: Rels,
    /// the same with partial aggregates; and of such a one, what is grouped
    grouped: Option<Rc<Rel>>,
    info: Option<eager::Info>,
    /// partial_pathlist, the cheapest one first; and consider_parallel
    partial: Vec<Rc<Path>>,
    safe: bool,
    /// for partial joins: the cheapest path of all is none that a worker
    /// can run
    parallel_only: bool,
}

impl Rel {
    /// mark_dummy_rel()
    fn dummy(rels: Rels) -> Rel {
        let p = Rc::new(Path { kind: Kind::Dummy(rels), cost: Cost::default(), disabled: 0, keys: vec![], ..Path::new() });
        Rel { rels, rows: 0.0, paths: vec![p.clone()], total: Some(p.clone()), startup: Some(p), parts: None, lateral: 0, grouped: None, info: None, partial: vec![], safe: false, parallel_only: false }
    }

    /// is_dummy_rel()
    fn is_dummy(&self) -> bool {
        self.paths.first().is_some_and(|p| matches!(p.kind, Kind::Dummy(_)))
    }
}

/// An index that a leaf could use, and what its own conditions find in it
struct Choice {
    classes: Vec<crate::gin::Class>,
    /// pages_per_range of a BRIN index
    per_range: f64,
    /// and the size of its entries
    entry: f64,
    name: String,
    /// the access method
    method: u32,
    /// over the leaf's columns
    keys: Vec<BExpr>,
    unique: bool,
    ranges: Option<Vec<KeyRangeExpr>>,
    /// which of the leaf's conditions they are made of
    used: Vec<usize>,
    /// and conditions that follow from others (optimizer::derived())
    extra: Vec<Rc<Clause>>,
    /// and which ones they follow from
    lossy: Vec<usize>,
    /// the predicate, but for what those say already; and which conditions
    /// it makes true
    pred: Vec<Node>,
    implied: Vec<usize>,
    /// it has all columns that are read (check_index_only())
    only: bool,
    /// the leading keys that have one value
    fixed: usize,
    size: IndexSize,
    /// the predicate as it is, over the leaf's columns
    rule: Vec<BExpr>,
}

/// A path for a bitmap (IndexPath, BitmapAndPath, BitmapOrPath)
#[derive(Clone)]
struct Bits {
    tree: Bitmap,
    /// the conditions and predicates that it checks (PathClauseUsage)
    quals: Vec<BExpr>,
    preds: Vec<BExpr>,
    pages: f64,
    /// which index of the leaf it is, if it is only that, for the conditions
    /// of the leaf itself
    index: Option<usize>,
}

/// What is known of a leaf that is a table
struct TableLeaf<'a> {
    table: &'a Table,
    /// its conditions, in the order to check them
    quals: Vec<Rc<Clause>>,
    /// the same over the leaf's columns
    local: Vec<BExpr>,
    /// where each of them is among those that are given
    given: Vec<usize>,
    choices: Vec<Choice>,
}

struct Planner<'a> {
    cat: &'a Catalog,
    s: &'a Settings,
    conf: Config,
    leaves: Vec<Leaf>,
    est: Estimator,
    types: Vec<DataType>,
    tables: Vec<Option<(&'a Table, usize)>>,
    scans: Vec<Option<TableLeaf<'a>>>,
    clauses: Vec<Rc<Clause>>,
    classes: Vec<Class>,
    specials: Vec<Special>,
    made: HashMap<(usize, usize, usize), Rc<Clause>>,
    /// those of which no row is ever read
    dummies: BTreeSet<Rels>,
    /// reltarget: the columns that are read above each relation or join
    tlists: HashMap<Rels, Vec<usize>>,
    /// relations without their duplicates
    uniques: HashMap<Rels, Rc<Rel>>,
    /// the order that is wanted
    order: Vec<Key>,
    /// how many of its keys can be in any order
    any: usize,
    /// by global column: the relations that read it, but for the bit of its
    /// own (all bits: the plan above)
    needed: Vec<Rels>,
    /// consider_startup
    startup: bool,
    /// the partitioned tables, and the planners for their partitions
    sources: Vec<Option<partwise::Source>>,
    kids: Vec<partwise::Kid<'a>>,
    /// in the place of a partition: what the columns of the planner above
    /// are here, and how many classes both have
    origin: Vec<BExpr>,
    known: usize,
    /// relations that are read as whole rows
    whole: Rels,
    /// in the place of a partition: loop_rows(), which count the rows of
    /// whole tables
    loops: Option<Rc<Vec<Vec<f64>>>>,
    /// tuple_fraction, limit_tuples
    fraction: f64,
    bound: f64,
    /// all_query_rels
    all: Rels,
    /// what the rows are grouped by, if only the partitions are asked for
    keys: Option<Vec<BExpr>>,
    grouped: Option<Grouped>,
    /// lateral_relids: by relation, those whose rows it needs
    lateral: Vec<Rels>,
    /// ppi_clauses: the conditions with those that it checks itself, and the
    /// classes that some are from
    given: Vec<Vec<Rc<Clause>>>,
    implied: Vec<(usize, usize)>,
    /// a LATERAL item is UNION ALL
    arms: Vec<bool>,
    /// the relations that stand for others, too (remove_self_joins_all())
    both: Rels,
    /// no way to join all of them was found
    lost: bool,
    /// the share of the rows that relations have left out already because of
    /// a condition, by its address
    again: HashMap<usize, f64>,
    /// aggregates that can be computed in part below a join
    eager: Option<eager::Setup>,
    /// can there be workers at all? And the relations that are partitions
    parallel: bool,
    members: Rels,
    /// loop_count of the bitmaps that are being looked at
    loop_now: std::cell::Cell<f64>,
    /// bit_look(), by the relation and the addresses of the conditions
    #[allow(clippy::type_complexity)]
    looks: std::cell::RefCell<HashMap<(usize, Vec<usize>), Option<Rc<BitLook>>>>,
}

thread_local! {
    static CHOSEN: std::cell::Cell<(f64, f64)> = const { std::cell::Cell::new((0.0, 0.0)) };
}

/// The cost and the rows of the largest scan or join that was planned since
/// this was called last
pub fn take_chosen() -> (f64, f64) {
    CHOSEN.with(|c| c.take())
}

/// The best plan for a tree of joins, or for a table with conditions; and
/// by how many keys of the order that is wanted its rows are sorted. None:
/// not such a tree
pub fn plan(p: &Plan, cat: &Catalog, s: &Settings, w: &Want) -> Option<(Plan, Sorted)> {
    if let Some(one) = by_unique(p, cat, s, w) {
        #[cfg(debug_assertions)]
        {
            let chosen = CHOSEN.take();
            let (mut pl, tree, out) = prepare(p, cat, s, w, false).expect("a table");
            let all = pl.run(tree, out, w).expect("a plan");
            assert!(all.0 == one.0 && all.1.keys == one.1.keys && all.1.disabled == one.1.disabled, "by_unique() {:?}\nis not {:?}", one.0, all.0);
            CHOSEN.set(chosen);
        }
        return Some(one);
    }
    let (mut pl, tree, out) = prepare(p, cat, s, w, false)?;
    pl.run(tree, out, w)
}

/// SELECT columns FROM a table WHERE column = constant, where the column has
/// a unique index of its own, no other index knows it, and the table is not
/// small: nothing costs less than that index, so that nothing else has to be
/// looked at. The result is the same as that of [`Planner::run`]
fn by_unique(p: &Plan, cat: &Catalog, s: &Settings, w: &Want) -> Option<(Plan, Sorted)> {
    let (input, out) = match p {
        Plan::Project { input, exprs } => (&**input, Some(exprs)),
        p => (p, None),
    };
    let Plan::Filter { input, qual } = input else { return None };
    let (Plan::SeqScan { table, rel }, BExpr::Cmp { op: CmpOp::Eq, left, right }) = (&**input, qual) else { return None };
    let (BExpr::Column(k), BExpr::Const(v)) = (&**left, &**right) else { return None };
    if v.is_null() || s.secured || s.parallel || !s.enable.indexscan || s.exclusion == crate::constraint_exclusion::Exclusion::On {
        return None;
    }
    if !w.order.is_empty() || !w.rows.is_empty() || !w.picks.is_empty() || w.eager.is_some() || w.partial {
        return None;
    }
    let t = cat.scanned(table)?;
    if t.partitioned() || t.columns.iter().any(|c| c.generated == Some('v')) || t.unique.iter().any(|u| u.primary && u.more.is_some()) {
        return None;
    }
    // the only index with this column
    let pk = t.pk_columns().unwrap_or(&[]);
    let mut with = t.indexes.iter().filter(|i| i.columns.contains(k) || i.include().contains(k));
    let index = match (pk.contains(k), with.next(), with.next()) {
        (true, None, _) if pk == [*k] => optimizer::pk_name(t),
        (false, Some(i), None) if i.unique && i.columns == [*k] && i.include().is_empty() && i.method() == crate::opclasscmds::BTREE => i.name.clone(),
        _ => return None,
    };
    if !t.indexes.iter().all(|i| i.plain()) {
        return None;
    }
    // what is read above
    let width = optimizer::width_of(input)?;
    let mut read: Vec<usize> = Vec::new();
    for i in (0..out.map_or(width, |v| v.len())).filter(|i| w.columns.as_ref().is_none_or(|c| c.contains(i))) {
        let c = match out.map(|v| &v[i]) {
            None => i,
            Some(BExpr::Column(c)) => *c,
            Some(_) => return None,
        };
        if !read.contains(&c) {
            read.push(c);
        }
    }
    // (or else the index alone may do)
    if read.iter().all(|c| c == k) || out.is_some_and(|v| !v.iter().all(|e| matches!(e, BExpr::Column(_)))) {
        return None;
    }
    // to read all of it costs several times as much as two pages at random
    let (_, pages, tuples, _) = crate::statistics::estimate_size(cat, t, s.exact);
    let two = 2.0 * s.config.random_page;
    if pages * s.config.seq_page < 4.0 * two || tuples < 500.0 || s.config.cpu_operator * 1000.0 > two || s.config.cpu_index_tuple * 100.0 > two {
        return None;
    }
    let (ranges, ..) = optimizer::ranges_for_keys(&[BExpr::Column(*k)], &[qual])?;
    CHOSEN.with(|c| {
        let (total, rows) = c.get();
        c.set((total.max(two), rows.max(1.0)));
    });
    let mut rel = rel.clone();
    let own = Arc::make_mut(&mut rel);
    (own.tlist, own.parallel) = (Some(read.into()), 0);
    let scan = Plan::IndexScan { table: table.clone(), index, ranges, rel, order: ScanOrder::Forward, only: false, tree: None };
    let plan = Plan::Filter { input: Box::new(scan), qual: qual.clone() };
    let plan = match out {
        Some(v) if v.len() != width || !v.iter().enumerate().all(|(i, e)| *e == BExpr::Column(i)) => optimizer::project(plan, v.clone()),
        _ => plan,
    };
    Some((plan, Sorted::default()))
}

/// The partitions of the rows of this plan, and is every group by these keys
/// in one of them?
pub fn grouped(p: &Plan, keys: &[BExpr], cat: &Catalog, s: &Settings, w: &Want) -> Option<Grouped> {
    let (mut pl, tree, out) = prepare(p, cat, s, w, true)?;
    pl.keys = Some(keys.to_vec());
    pl.run(tree, out, w);
    pl.grouped
}

/// Is there a plan with partial aggregates below a join?
pub fn has_eager(p: &Plan, cat: &Catalog, s: &Settings, w: &Want) -> bool {
    prepare(p, cat, s, w, false).is_some_and(|(mut pl, tree, out)| pl.leaves.len() > 1 && pl.run(tree, out, w).is_some())
}

/// (`ask`: only for the partitions)
fn prepare<'a>(p: &Plan, cat: &'a Catalog, s: &'a Settings, w: &Want, ask: bool) -> Option<(Planner<'a>, Tree, Vec<BExpr>)> {
    if !joins(p) {
        return None;
    }
    let width = optimizer::width_of(p)?;
    let mut flat = Flat { cat, leaves: vec![], columns: 0, bad: false, level: vec![] };
    // (below a join of LATERAL items that is not planned here)
    let row: Option<&[BExpr]> = if lateral_columns(p).is_empty() { Some(&[]) } else { None };
    let (mut tree, mut out) = flat.add(p, width, Place { row, nulled: None });
    if flat.bad {
        return None;
    }
    for p in &w.picks {
        (tree, out) = flat.only(tree, out, p);
    }
    if flat.leaves.len() > 120 {
        return None;
    }
    // (a select list over one relation that is no table)
    if flat.leaves.len() == 1 && w.picks.is_empty() {
        let ordered = |p: &Plan| matches!(p, Plan::SeqScan { table, .. } if cat.scanned(table).is_some_and(|t| t.pk_columns().is_some() || !t.indexes.is_empty()));
        match &flat.leaves[0].plan {
            Plan::SeqScan { table, .. } if cat.scanned(table).is_some() => {}
            // (one whose parts can have an order)
            Plan::Append(a) if a.tag == Tag::Oid && ask && !a.steps.is_empty() => {}
            Plan::Append(a) if a.tag == Tag::Oid && a.joined.is_none() && w.partial => {}
            Plan::Append(a) if a.tag == Tag::Oid && !w.order.is_empty() && a.parts.iter().any(|p| ordered(&p.plan)) => {}
            _ => return None,
        }
    }
    let pl = Planner {
        cat,
        s,
        conf: s.config.clone(),
        types: Vec::new(),
        est: Estimator::default(),
        tables: Vec::new(),
        scans: Vec::new(),
        clauses: Vec::new(),
        classes: Vec::new(),
        specials: Vec::new(),
        made: HashMap::default(),
        dummies: BTreeSet::new(),
        tlists: HashMap::default(),
        uniques: HashMap::default(),
        order: Vec::new(),
        any: 0,
        needed: vec![0; flat.columns],
        startup: w.limit > 0.0,
        sources: Vec::new(),
        kids: Vec::new(),
        origin: Vec::new(),
        known: usize::MAX,
        whole: 0,
        loops: None,
        fraction: w.limit,
        all: 0,
        bound: if w.limit >= 1.0 && !w.whole { w.limit } else { 0.0 },
        leaves: flat.leaves,
        keys: None,
        grouped: None,
        lateral: Vec::new(),
        given: Vec::new(),
        implied: Vec::new(),
        arms: Vec::new(),
        both: 0,
        lost: false,
        again: HashMap::default(),
        eager: None,
        parallel: s.parallel && s.config.workers > 0,
        members: 0,
        loop_now: std::cell::Cell::new(1.0),
        looks: Default::default(),
    };
    Some((pl, tree, out))
}

impl<'a> Planner<'a> {
    fn run(&mut self, tree: Tree, mut out: Vec<BExpr>, w: &Want) -> Option<(Plan, Sorted)> {
        let mut gates = Vec::new();
        let not_null: Vec<bool> = self.leaves.iter().flat_map(|l| {
            let c = crate::simplify::not_null_columns(&l.plan, self.cat);
            (0..l.width).map(move |i| c.get(i).copied().unwrap_or(false))
        }).collect();
        let mut tree = tree;
        self.fold(&mut tree, &not_null, true);
        let nulled = nullable_rels(&tree);
        for e in &mut out {
            *e = crate::simplify::fold(e, &|c| not_null[c] && bit(leaf_of(&self.leaves, c)) & nulled == 0);
        }
        let mut tree = self.reduce(tree, &BTreeSet::new(), &BTreeSet::new());
        self.drop_null_tests(&mut tree);
        self.fold(&mut tree, &not_null, false);
        let tree = self.drop_results(tree);
        let tree = self.remove_useless(tree, &mut out, w);
        let all = tree.rels();
        self.all = all;
        let mut gone = 0;
        for i in (0..self.leaves.len()).filter(|i| all & bit(*i) == 0) {
            self.leaves[i].plan = Plan::Result;
            gone += 1;
        }
        // (EXPLAIN counts them)
        if gone > 0 {
            let scan = self.leaves.iter_mut().find_map(|l| if let Plan::SeqScan { rel, .. } = &mut l.plan { Some(rel) } else { None });
            if let Some(rel) = scan {
                Arc::make_mut(rel).pulled += gone;
            }
        }
        let (_, _, list) = self.deconstruct(tree, all, &mut gates);
        // (the operators of the conditions depend on them)
        for l in &self.leaves {
            let own = match &l.plan {
                Plan::SeqScan { table, .. } => self.cat.scanned(table).map(|t| t.columns.iter().map(|c| c.ty.clone()).collect()),
                _ => None,
            };
            let (start, rest) = if own.is_some() { (l.offset, DataType::Int8) } else { (l.offset, DataType::Text) };
            self.types.resize(start, DataType::Text);
            self.types.extend(own.or_else(|| column_types(&l.plan, l.width)).unwrap_or_default());
            self.types.resize(start + l.width, rest);
        }
        self.equalities();
        // what holds below an outer join need not hold for the rows that it
        // makes NULL (ec_below_outer_join)
        let nullable = self.specials.iter().fold(0, |a, s| a | s.nulls());
        for i in 0..self.classes.len() {
            self.classes[i].below = self.classes[i].members.iter().any(|m| m.1 & nullable != 0);
        }
        // what the plan above reads
        let mut seen: Vec<usize> = Vec::new();
        // (first what is grouped, in the order of the aggregates)
        let grouped = w.eager.as_ref().map_or_else(Vec::new, |e| e.reads());
        let both = grouped.iter().copied().chain((0..out.len()).filter(|i| !grouped.contains(i)));
        for (i, e) in both.map(|i| (i, &out[i])) {
            if grouped.contains(&i) || w.columns.as_ref().is_none_or(|c| c.contains(&i)) || w.order.iter().any(|k| k.expr.columns_used().is_none_or(|c| c.contains(&i))) {
                row_columns(e).into_iter().for_each(|c| self.needed[c] = Rels::MAX);
                seen.extend(row_columns(e));
            }
        }
        for c in &self.clauses {
            row_columns(&c.expr).into_iter().for_each(|i| self.needed[i] |= c.required);
            seen.extend(row_columns(&c.expr));
        }
        for c in self.classes.iter().filter(|c| c.merged.is_none() && c.constant.is_none()) {
            let rels = c.members.iter().fold(0, |a, m| a | m.1);
            for (e, _) in &c.members {
                row_columns(e).into_iter().for_each(|i| self.needed[i] |= rels);
                seen.extend(row_columns(e));
            }
        }
        for i in (0..self.leaves.len()).filter(|i| all & bit(*i) != 0) {
            for c in self.leaves[i].refs.clone() {
                self.needed[c] |= bit(i);
                seen.push(c);
            }
        }
        for i in 0..self.leaves.len() {
            let mut list: Vec<usize> = Vec::new();
            for c in seen.iter().filter(|c| leaf_of(&self.leaves, **c) == i && self.needed[**c] & !bit(i) != 0) {
                if !list.contains(c) {
                    list.push(*c);
                }
            }
            self.tlists.insert(bit(i), list);
        }
        let never = |q: &BExpr| matches!(q.bare(), BExpr::Const(Datum::Null | Datum::Bool(false)));
        if self.s.enable.partwise_join || self.s.enable.partwise_agg {
            let above: Vec<BExpr> = w.rows.iter().map(|e| substitute(e, &out)).collect();
            self.whole = self.whole_rows(out.iter().chain(&above).chain(self.clauses.iter().map(|c| &c.expr)));
        }
        let n = self.leaves.len();
        self.est.rels = vec![RelInfo::default(); n];
        self.tables = vec![None; n];
        self.scans = (0..n).map(|_| None).collect();
        self.sources = (0..n).map(|_| None).collect();
        self.lateral_info(all);
        let mut rels = Vec::new();
        for i in 0..self.leaves.len() {
            rels.push(self.base(i));
        }
        // the order that is wanted
        let mut ordered = !w.order.is_empty();
        let mut order = Vec::new();
        // how many of them there are after each key
        let mut upto = Vec::new();
        for k in &w.order {
            upto.push(order.len());
            let e = substitute(&k.expr, &out);
            if has_volatile(&e) || optimizer::has_sublink(&e) || optimizer::has_set(&e) {
                ordered = false;
                break;
            }
            if is_const(&e) {
                continue;
            }
            let class = self.class_of(key_core(&e));
            if self.redundant(class) || order.iter().any(|x: &Key| x.class == class) {
                continue;
            }
            order.push(Key { class, desc: k.desc, nulls_first: k.nulls_first });
        }
        if ordered {
            self.any = upto.get(w.any).copied().unwrap_or(order.len()).min(order.len());
            self.order = order;
        }
        self.reduce_unique();
        for (i, r) in rels.iter_mut().enumerate() {
            debug_assert_eq!(r.rels, bit(i));
            self.rescan(i, r);
        }
        if let Some(e) = &w.eager {
            self.eager = Some(self.setup_eager(e, &out)?);
            rels.iter_mut().for_each(|r| self.group_base(r));
        }
        let base: Vec<Rc<Rel>> = rels.into_iter().map(Rc::new).collect();
        self.indexed_clauses(Rels::MAX);
        let top = self.join_list(&list, &base);
        if self.lost || top.lateral != 0 {
            return None;
        }
        if let Some(keys) = self.keys.take() {
            self.grouped = self.group_parts(&top, &keys, &out);
            return None;
        }
        let top = if self.eager.is_some() { top.grouped.clone()? } else { top };
        let empty = top.is_dummy();
        if w.partial && (empty || top.partial.is_empty() || !gates.is_empty() || self.eager.is_some()) {
            return None;
        }
        // (apply_scanjoin_target_to_paths())
        let top = if empty || top.partial.is_empty() || self.eager.is_some() {
            top
        } else if w.partial {
            let all = top.partial.clone();
            Rc::new(Rel { rels: top.rels, rows: all[0].cost.rows, total: Some(all[0].clone()), startup: Some(all[0].clone()), paths: all, parts: None, lateral: 0, grouped: None, info: None, partial: vec![], safe: true, parallel_only: false })
        } else {
            let mut new = Rel { rels: top.rels, rows: top.rows, paths: top.paths.clone(), total: None, startup: None, parts: None, lateral: 0, grouped: None, info: None, partial: top.partial.clone(), safe: true, parallel_only: false };
            self.gathers(&mut new);
            set_cheapest(&mut new);
            Rc::new(new)
        };
        let safe = out.iter().all(crate::parallel::is_safe);
        let (path, sorted, order, disabled) = self.choose(&top, w, ordered, safe);
        CHOSEN.with(|c| {
            let (total, rows) = c.get();
            c.set((total.max(path.cost.total), rows.max(path.cost.rows)));
        });
        // (a key that says nothing new is there with those before it)
        upto.push(self.order.len());
        let same: Vec<usize> = if ordered { (0..w.order.len()).filter(|n| upto[*n] == upto[*n + 1]).collect() } else { vec![] };
        let sorted = match ordered {
            true if w.any > 0 => {
                let own: Vec<usize> = (0..w.order.len()).filter(|k| !same.contains(k)).collect();
                Sorted { keys: sorted, same, order: Some(order.into_iter().map(|k| own[k]).collect()), disabled }
            }
            true => Sorted { keys: (0..=w.order.len()).rev().find(|n| upto[*n] <= sorted).unwrap_or(0), same, order: None, disabled },
            false => Sorted { disabled, ..Default::default() },
        };
        let (mut plan, columns) = if empty { self.cross(top.rels) } else { self.build(&path) };
        // the columns where they were
        let mut at = vec![usize::MAX; self.needed.len()];
        columns.iter().enumerate().for_each(|(i, c)| at[*c] = i);
        // (what only the partial aggregates read is not there)
        let gone = |e: &BExpr| self.eager.is_some() && row_columns(e).iter().any(|c| at[*c] == usize::MAX);
        let mut exprs: Vec<BExpr> = out.iter().map(|e| if gone(e) { BExpr::Const(Datum::Null) } else { e.map_columns(&|i| at[i]) }).collect();
        if let Some(e) = &self.eager {
            exprs.extend((e.first..self.needed.len()).map(|c| BExpr::Column(at[c])));
        }
        if exprs.len() != columns.len() || !exprs.iter().enumerate().all(|(i, e)| *e == BExpr::Column(i)) {
            plan = optimizer::project(plan, exprs);
        }
        if empty {
            return Some((Plan::OneTimeFilter { input: Box::new(plan), qual: BExpr::Const(Datum::Bool(false)) }, Sorted { keys: w.order.len(), ..Default::default() }));
        }
        // conditions that read none of the rows
        gates.retain(|g| *g != BExpr::Const(Datum::Bool(true)));
        let gates: Vec<BExpr> = gates.into_iter().map(|g| optimizer::expr(optimizer::simplify_qual(g), self.cat, self.s)).filter(|g| *g != BExpr::Const(Datum::Bool(true))).collect();
        if gates.iter().any(never) {
            return Some((Plan::OneTimeFilter { input: Box::new(plan), qual: BExpr::Const(Datum::Bool(false)) }, Sorted { keys: w.order.len(), ..Default::default() }));
        }
        if let Some(q) = optimizer::and_all(gates) {
            plan = Plan::OneTimeFilter { input: Box::new(plan), qual: q };
        }
        Some((plan, sorted))
    }

    /// eval_const_expressions() of the conditions; later, when the outer
    /// joins are known, only restriction_is_always_true() and ..._false()
    fn fold(&self, t: &mut Tree, not_null: &[bool], first: bool) {
        let all = |quals: &mut Vec<BExpr>, nulled: Rels| {
            let known = |c: usize| not_null[c] && bit(leaf_of(&self.leaves, c)) & nulled == 0;
            let one = |q: &BExpr| -> BExpr {
                match q {
                    BExpr::Secure { .. } => q.clone(),
                    _ if first => optimizer::simplify_qual(crate::simplify::fold(q, &known)),
                    BExpr::IsNull { .. } | BExpr::Or(..) => crate::simplify::fold(q, &known),
                    _ => q.clone(),
                }
            };
            let new = quals.iter().map(one).flat_map(|q| conjuncts(&q).into_iter().cloned().collect::<Vec<_>>());
            *quals = new.filter(|q| *q != BExpr::Const(Datum::Bool(true))).collect();
            if quals.contains(&BExpr::Const(Datum::Bool(false))) {
                *quals = vec![BExpr::Const(Datum::Bool(false))];
            }
        };
        let nulled = nullable_rels(t);
        all(&mut t.above, nulled);
        if let Shape::Join { left, right, on, .. } = &mut t.shape {
            let nulled = nullable_rels(left) | nullable_rels(right);
            all(on, nulled);
            self.fold(left, not_null, first);
            self.fold(right, not_null, first);
        }
    }

    fn rels(&self, e: &BExpr) -> Rels {
        row_columns(e).into_iter().fold(0, |a, c| a | bit(leaf_of(&self.leaves, c)))
    }

    /// create_lateral_join_info(), and the conditions that a LATERAL item can
    /// check itself (get_baserel_parampathinfo())
    fn lateral_info(&mut self, all: Rels) {
        let n = self.leaves.len();
        self.lateral = (0..n).map(|i| if all & bit(i) == 0 { 0 } else { self.leaves[i].refs.iter().fold(0, |a, c| a | bit(leaf_of(&self.leaves, *c))) & all & !bit(i) }).collect();
        self.given = vec![vec![]; n];
        self.arms = vec![false; n];
        if self.lateral.iter().all(|l| *l == 0) {
            return;
        }
        for _ in 0..n {
            for i in 0..n {
                self.lateral[i] |= (0..n).filter(|j| self.lateral[i] & bit(*j) != 0).fold(0, |a, j| a | self.lateral[j]);
            }
        }
        for i in 0..n {
            if self.lateral[i] == 0 {
                continue;
            }
            let there = bit(i) | self.lateral[i];
            let movable = |c: &Clause| within(c.required, there) && self.movable(c, i);
            // (get_appendrel_parampathinfo(): not UNION ALL)
            let arms = is_union_all(&self.leaves[i].plan);
            let mut given: Vec<Rc<Clause>> = self.clauses.iter().filter(|c| !arms && movable(c)).cloned().collect();
            for k in 0..self.classes.len() {
                let c = &self.classes[k];
                if c.merged.is_some() || c.constant.is_some() {
                    continue;
                }
                let find = |side: Rels| c.members.iter().position(|m| within(m.1, side));
                if let (Some(own), Some(other)) = (find(bit(i)), find(self.lateral[i])) {
                    given.push(self.derived(k, other, own));
                    self.implied.push((i, k));
                }
            }
            self.given[i] = given;
            self.arms[i] = arms;
        }
    }

    /// join_clause_is_movable_to(): can relation `i` check this condition of
    /// a join, if it is given the values of the others?
    fn movable(&self, c: &Clause, i: usize) -> bool {
        c.rels & bit(i) != 0
            && c.rels != bit(i)
            && c.outer & bit(i) == 0
            && !has_volatile(&c.expr)
            && !optimizer::has_sublink(&c.expr)
            && self.specials.iter().filter(|s| s.nulls() & bit(i) != 0).all(|s| !s.full && (within(c.required, s.syn_right) || (!c.pushed && c.outer == s.syn_left)))
    }

    /// extract_or_clause(): what an OR over several relations says of one
    fn or_part(&self, e: &BExpr, own: Rels) -> Option<BExpr> {
        let mut arms = Vec::new();
        for arm in optimizer::disjuncts(e) {
            let mut parts = Vec::new();
            for q in conjuncts(arm) {
                if matches!(q, BExpr::Or(..)) {
                    parts.extend(self.or_part(q, own));
                } else if self.rels(q) == own && !has_volatile(q) && !optimizer::has_sublink(q) {
                    parts.push(q.clone());
                }
            }
            arms.push(optimizer::and_all(parts)?);
        }
        arms.into_iter().reduce(|a, b| BExpr::Or(Box::new(a), Box::new(b)))
    }

    /// The relations out of these whose rows others of them need
    fn lateral_of(&self, rels: Rels) -> Rels {
        (0..self.lateral.len()).filter(|i| rels & bit(*i) != 0).fold(0, |a, i| a | self.lateral[i]) & !rels
    }

    /// remove_useless_result_rtes(): a row without columns adds nothing to
    /// what it is joined with
    fn drop_results(&self, t: Tree) -> Tree {
        let Shape::Join { join, left, right, on } = t.shape else { return t };
        let (mut left, mut right) = (self.drop_results(*left), self.drop_results(*right));
        let empty = |t: &Tree| matches!(t.shape, Shape::Leaf(i) if self.leaves[i].width == 0 && self.leaves[i].plan == Plan::Result);
        if join == JoinType::Inner && empty(&left) {
            std::mem::swap(&mut left, &mut right);
        }
        if matches!(join, JoinType::Inner | JoinType::Semi) && empty(&right) {
            left.above.extend(on.into_iter().chain(right.above).chain(t.above));
            return left;
        }
        Tree { shape: Shape::Join { join, left: Box::new(left), right: Box::new(right), on }, above: t.above }
    }

    // ------------------------------------------------------------------
    // analyzejoins.c
    // ------------------------------------------------------------------

    /// remove_useless_joins(), remove_useless_self_joins(): relations that
    /// change neither the rows nor what is read of them
    fn remove_useless(&mut self, mut t: Tree, out: &mut [BExpr], w: &Want) -> Tree {
        if matches!(t.shape, Shape::Leaf(_)) {
            return t;
        }
        // what the plan above does not read
        for (i, e) in out.iter_mut().enumerate() {
            let read = w.columns.as_ref().is_none_or(|c| c.contains(&i)) || w.order.iter().any(|k| k.expr.columns_used().is_none_or(|c| c.contains(&i)));
            if !read && !has_volatile(e) && !optimizer::has_set(e) {
                *e = BExpr::Const(Datum::Null);
            }
        }
        loop {
            loop {
                let mut uses = vec![0usize; self.leaves.len()];
                let mut count = |e: &BExpr| {
                    let r = self.rels(e);
                    (0..uses.len()).filter(|i| r & bit(*i) != 0).for_each(|i| uses[i] += 1);
                };
                out.iter().for_each(&mut count);
                t.quals(&mut count);
                for l in (0..self.leaves.len()).filter(|i| t.has(*i)).map(|i| &self.leaves[i]) {
                    l.refs.iter().for_each(|c| count(&BExpr::Column(*c)));
                }
                let mut changed = false;
                t = self.drop_left_joins(t, &uses, &mut changed);
                if !changed {
                    break;
                }
            }
            self.plain_joins(&mut t);
            let mut again = false;
            while self.s.enable.selfjoin
                && let Some((gone, stays)) = self.self_join(&t, out)
            {
                again = true;
                self.both |= bit(stays);
                let (from, to, n) = (self.leaves[gone].offset, self.leaves[stays].offset, self.leaves[gone].width);
                let moved = |e: &BExpr| e.map_columns(&|c| if (from..from + n).contains(&c) { c - from + to } else { c });
                let change = |e: BExpr| {
                    let e = moved(&e);
                    // what equals itself is not NULL
                    if let BExpr::Cmp { op: CmpOp::Eq, left, right } = &e
                        && key_core(left) == key_core(right)
                        && !has_volatile(left)
                    {
                        return Some(BExpr::IsNull { expr: Box::new(key_core(left).clone()), negated: true });
                    }
                    Some(e)
                };
                t = t.without(gone, &change).expect("the other relation");
                out.iter_mut().for_each(|e| *e = moved(e));
                for l in self.leaves.iter_mut().filter(|l| l.refs.iter().any(|c| (from..from + n).contains(c))) {
                    l.plan = move_marks(&l.plan, &|c| moved(&BExpr::Column(c)));
                    l.refs = marks(&l.plan);
                }
            }
            if !again {
                return t;
            }
        }
    }

    /// join_is_removable(): a left join with a relation that has a match at
    /// most, of which nothing is read
    fn drop_left_joins(&self, t: Tree, uses: &[usize], changed: &mut bool) -> Tree {
        let Shape::Join { join, left, right, on } = t.shape else { return t };
        let mut left = self.drop_left_joins(*left, uses, changed);
        let right = self.drop_left_joins(*right, uses, changed);
        if let (JoinType::Left, Shape::Leaf(i)) = (join, &right.shape) {
            let here = on.iter().chain(&right.above).filter(|q| self.rels(q) & bit(*i) != 0).count();
            let conds: Vec<&BExpr> = on.iter().chain(&right.above).collect();
            if here == uses[*i] && self.one_match(*i, &conds) {
                *changed = true;
                left.above.extend(t.above);
                return left;
            }
        }
        Tree { shape: Shape::Join { join, left: Box::new(left), right: Box::new(right), on }, above: t.above }
    }

    /// reduce_unique_semijoins(), as far as the conditions of the query say
    /// so (what they imply comes later)
    fn plain_joins(&self, t: &mut Tree) {
        let Shape::Join { join, left, right, on } = &mut t.shape else { return };
        self.plain_joins(left);
        self.plain_joins(right);
        if let (JoinType::Semi, Shape::Leaf(i)) = (*join, &right.shape)
            && self.one_match(*i, &on.iter().chain(&right.above).collect::<Vec<_>>())
        {
            *join = JoinType::Inner;
        }
    }

    /// rel_is_distinct_for(), before anything is known of the relations: do
    /// the conditions leave a row of leaf `i` at most, given those of others?
    fn one_match(&self, i: usize, conds: &[&BExpr]) -> bool {
        let l = &self.leaves[i];
        let mut equal = Vec::new();
        for q in conds {
            let BExpr::Cmp { op: CmpOp::Eq, left, right } = q else { continue };
            for (a, b) in [(left, right), (right, left)] {
                if let BExpr::Column(c) = key_core(a)
                    && self.rels(a) == bit(i)
                    && self.rels(b) & bit(i) == 0
                    && (self.rels(b) != 0 || is_const(b))
                    && !has_volatile(b)
                {
                    equal.push(c - l.offset);
                }
            }
        }
        self.keys_of(i).iter().any(|k| k.iter().all(|c| equal.contains(c)))
    }

    /// Columns of a leaf of which there are no two equal rows
    fn keys_of(&self, i: usize) -> Vec<Vec<usize>> {
        let l = &self.leaves[i];
        if let Plan::SeqScan { table, .. } = &l.plan
            && let Some(t) = self.cat.scanned(table)
        {
            let pk = t.pk_columns().map(|c| c.to_vec());
            return pk.into_iter().chain(t.indexes.iter().filter(|x| x.unique && x.plain()).map(|x| x.columns.clone())).filter(|k| !k.is_empty()).collect();
        }
        distinct_columns(&l.plan).into_iter().collect()
    }

    /// remove_self_joins_one_group(): two relations of a table that are
    /// joined by a unique key, so that they are the same row: (the one that
    /// goes, the one that stays)
    fn self_join(&self, t: &Tree, out: &[BExpr]) -> Option<(usize, usize)> {
        let Shape::Join { join, left, right, .. } = &t.shape else { return None };
        if *join != JoinType::Inner {
            return self.self_join(left, out).or_else(|| self.self_join(right, out));
        }
        let (mut leaves, mut conds) = (Vec::new(), Vec::new());
        t.region(&mut leaves, &mut conds);
        leaves.sort_by(|a, b| self.leaves[*a].place.cmp(&self.leaves[*b].place));
        let table = |i: usize| match &self.leaves[i].plan {
            Plan::SeqScan { table, .. } => self.cat.scanned(table),
            _ => None,
        };
        // (the rows to change or to lock are read by their place)
        let place = |i: usize, t: &Table| {
            let l = &self.leaves[i];
            let from = l.offset + t.columns.len();
            out.iter().any(|e| row_columns(e).into_iter().any(|c| (from..l.offset + l.width).contains(&c)))
        };
        let mut equal: Vec<Vec<&BExpr>> = Vec::new();
        let mut made = false;
        for (n, &r) in leaves.iter().enumerate() {
            for &k in &leaves[n + 1..] {
                let (Some(a), Some(b)) = (table(r), table(k)) else { continue };
                if a.oid != b.oid || self.leaves[r].width != self.leaves[k].width || place(r, a) || place(k, b) {
                    continue;
                }
                if !std::mem::replace(&mut made, true) {
                    for q in &conds {
                        let BExpr::Cmp { op: CmpOp::Eq, left, right } = q else { continue };
                        let (l, r) = (key_core(left), key_core(right));
                        let known = match (self.kind_of(l), self.kind_of(r)) {
                            (Some(a), Some(b)) => a == b,
                            (Some(_), None) => self.same_kind(l, r),
                            (None, Some(_)) => self.same_kind(r, l),
                            _ => false,
                        };
                        if !known || matches!(l, BExpr::Const(Datum::Null)) || matches!(r, BExpr::Const(Datum::Null)) {
                            continue;
                        }
                        let (mut one, rest): (Vec<_>, Vec<_>) = equal.into_iter().partition(|c| c.contains(&l) || c.contains(&r));
                        equal = rest;
                        one.push(vec![l, r]);
                        equal.push(one.concat());
                    }
                }
                let same = |c: &usize| {
                    let (x, y) = (BExpr::Column(self.leaves[r].offset + c), BExpr::Column(self.leaves[k].offset + c));
                    // (values of any type equal themselves)
                    let direct = |q: &&BExpr| matches!(q, BExpr::Cmp { op: CmpOp::Eq, left, right } if (**left == x && **right == y) || (**left == y && **right == x));
                    equal.iter().any(|v| v.contains(&&x) && v.contains(&&y)) || conds.iter().any(direct)
                };
                // (PostgreSQL wants a condition that joins them)
                let own = |i: usize| move |e: &&BExpr| self.rels(e) == bit(i);
                let joined = equal.iter().any(|v| v.iter().any(own(r)) && v.iter().any(own(k)) && !v.iter().any(|e| is_const(e)))
                    || conds.iter().any(|q| matches!(q, BExpr::Cmp { op: CmpOp::Eq, .. }) && self.rels(q) == bit(r) | bit(k));
                if joined && self.keys_of(r).iter().any(|key| key.iter().all(same)) {
                    return Some((r, k));
                }
            }
        }
        // (what is below other joins)
        fn below<'t>(t: &'t Tree, f: &mut dyn FnMut(&'t Tree) -> Option<(usize, usize)>) -> Option<(usize, usize)> {
            match &t.shape {
                Shape::Join { join: JoinType::Inner, left, right, .. } => below(left, f).or_else(|| below(right, f)),
                Shape::Join { .. } => f(t),
                _ => None,
            }
        }
        below(t, &mut |t| self.self_join(t, out))
    }

    // ------------------------------------------------------------------
    // initsplan.c
    // ------------------------------------------------------------------

    /// reduce_outer_joins(): `strict`: columns of which something above is
    /// not true if they are NULL
    fn reduce(&self, mut t: Tree, strict: &BTreeSet<usize>, nulls: &BTreeSet<usize>) -> Tree {
        // `nulls`: columns that something above wants to be NULL
        let null = |q: &BExpr| match q {
            BExpr::IsNull { expr, negated: false } => if let BExpr::Column(c) = **expr { Some(c) } else { None },
            _ => None,
        };
        let mut nulls = nulls.clone();
        nulls.extend(t.above.iter().filter_map(null));
        let mut strict = strict.clone();
        let add = |to: &mut BTreeSet<usize>, quals: &[BExpr]| {
            for q in quals {
                to.extend(row_columns(q).into_iter().filter(|c| strict_for(q, &BExpr::Column(*c), true)));
            }
        };
        add(&mut strict, &t.above);
        let shape = match t.shape {
            Shape::Join { join, left, right, on } => {
                let hit = |t: &Tree| strict.iter().any(|c| t.has(leaf_of(&self.leaves, *c)));
                let (l, r) = (hit(&left), hit(&right));
                // a left join of which only the rows without a match are
                // wanted
                let mut on_strict = BTreeSet::new();
                add(&mut on_strict, &on);
                let not_null = |c: usize| {
                    let l = &self.leaves[leaf_of(&self.leaves, c)];
                    matches!(&l.plan, Plan::SeqScan { table, .. } if self.cat.scanned(table).is_some_and(|t| t.columns.get(c - l.offset).is_some_and(|c| c.never_null())))
                };
                let nulled = nullable_rels(&right);
                let missing = |c: &usize| right.has(leaf_of(&self.leaves, *c)) && (on_strict.contains(c) || (nulled & bit(leaf_of(&self.leaves, *c)) == 0 && not_null(*c)));
                let anti = join == JoinType::Left && !r && nulls.iter().any(missing);
                if anti {
                    // (it is always so)
                    t.above.retain(|q| !null(q).is_some_and(|c| right.has(leaf_of(&self.leaves, c))));
                }
                let (join, left, right) = match join {
                    JoinType::Left if anti => (JoinType::Anti, left, right),
                    JoinType::Left if r => (JoinType::Inner, left, right),
                    JoinType::Full if l && r => (JoinType::Inner, left, right),
                    JoinType::Full if l => (JoinType::Left, left, right),
                    JoinType::Full if r => (JoinType::Left, right, left),
                    j => (j, left, right),
                };
                let (mut ls, mut rs) = (BTreeSet::new(), BTreeSet::new());
                if join != JoinType::Full {
                    ls = strict.clone();
                    add(&mut rs, &on);
                    if matches!(join, JoinType::Inner | JoinType::Semi) {
                        ls.extend(rs.iter().copied());
                        rs.extend(strict.iter().copied());
                    }
                }
                let none = BTreeSet::new();
                let on_nulls: BTreeSet<usize> = on.iter().filter_map(null).collect();
                let all_nulls: BTreeSet<usize> = nulls.union(&on_nulls).copied().collect();
                let (ln, rn) = match join {
                    JoinType::Inner => (&all_nulls, &all_nulls),
                    JoinType::Full => (&none, &none),
                    JoinType::Semi => (&all_nulls, &on_nulls),
                    _ => (&nulls, &on_nulls),
                };
                Shape::Join { join, left: Box::new(self.reduce(*left, &ls, ln)), right: Box::new(self.reduce(*right, &rs, rn)), on }
            }
            s => s,
        };
        Tree { shape, above: t.above }
    }

    /// The columns of the right side of an anti-join are NULL in all of its
    /// rows: `IS NULL` above it says nothing
    fn drop_null_tests(&self, t: &mut Tree) -> Rels {
        let gone = match &mut t.shape {
            Shape::Leaf(_) => 0,
            Shape::Join { join, left, right, on } => {
                let own = if *join == JoinType::Anti { right.rels() } else { 0 };
                let below = self.drop_null_tests(left) | self.drop_null_tests(right);
                on.retain(|q| !matches!(q, BExpr::IsNull { expr, negated: false } if matches!(**expr, BExpr::Column(c) if below & bit(leaf_of(&self.leaves, c)) != 0)));
                below | own
            }
        };
        t.above.retain(|q| !matches!(q, BExpr::IsNull { expr, negated: false } if matches!(**expr, BExpr::Column(c) if gone & bit(leaf_of(&self.leaves, c)) != 0)));
        gone
    }

    /// deconstruct_jointree(): (relations, those joined by inner joins only,
    /// what to join)
    fn deconstruct(&mut self, t: Tree, all: Rels, gates: &mut Vec<BExpr>) -> (Rels, Rels, Vec<Item>) {
        const COLLAPSE: usize = 8;
        let merge = |l: Vec<Item>, r: Vec<Item>| {
            if l.len() + r.len() <= COLLAPSE {
                l.into_iter().chain(r).collect()
            } else {
                let one = |mut l: Vec<Item>| if l.len() == 1 { l.pop().expect("one") } else { Item::List(l) };
                vec![one(l), one(r)]
            }
        };
        let (scope, inner, list) = match t.shape {
            // (inner_join_rels: only those of inner joins)
            Shape::Leaf(i) => (bit(i), 0, vec![Item::Rel(i)]),
            Shape::Join { join, left, right, on } => {
                let (l, li, ll) = self.deconstruct(*left, all, gates);
                let (r, ri, rl) = self.deconstruct(*right, all, gates);
                if join == JoinType::Inner {
                    for q in on {
                        self.distribute(q, l | r, None, all, gates);
                    }
                    (l | r, l | r, merge(ll, rl))
                } else {
                    let full = join == JoinType::Full;
                    let sj = self.outer_join(join, l, r, li | ri, &on);
                    let scope = sj.min_left | sj.min_right;
                    for q in on {
                        // (a semi-join makes nothing NULL: its conditions are like
                        // those of an inner join)
                        let outer = (join != JoinType::Semi).then_some((scope, if full { l | r } else { l }));
                        self.distribute(q, l | r, outer, all, gates);
                    }
                    self.specials.push(sj);
                    let list = if full {
                        vec![Item::List(vec![Item::List(ll), Item::List(rl)])]
                    } else {
                        merge(ll, rl)
                    };
                    (l | r, li | ri, list)
                }
            }
        };
        for q in t.above {
            self.distribute(q, scope, None, all, gates);
        }
        (scope, inner, list)
    }

    /// make_outerjoininfo()
    fn outer_join(&self, kind: JoinType, left: Rels, right: Rels, inner: Rels, on: &[BExpr]) -> Special {
        let full = kind == JoinType::Full;
        if full {
            return Special { kind, unique: None, full, min_left: left, min_right: right, syn_left: left, syn_right: right, lhs_strict: false, delay_upper: false };
        }
        let clause = on.iter().fold(0, |a, q| a | self.rels(q));
        // find_nonnullable_rels()
        let mut strict: Rels = 0;
        for q in on {
            for c in row_columns(q) {
                if strict_for(q, &BExpr::Column(c), true) {
                    strict |= bit(leaf_of(&self.leaves, c));
                }
            }
        }
        let mut min_left = clause & left;
        let mut min_right = (clause | inner) & right;
        for o in &self.specials {
            let syn = o.syn_left | o.syn_right;
            if o.full {
                if left & syn != 0 {
                    min_left |= syn;
                }
                if right & syn != 0 {
                    min_right |= syn;
                }
                continue;
            }
            if left & o.syn_right != 0 && clause & o.syn_right != 0 && (kind != JoinType::Left || strict & o.min_right == 0) {
                min_left |= syn;
            }
            if right & o.syn_right != 0 && (clause & o.syn_right != 0 || clause & o.min_left == 0 || kind != JoinType::Left || o.kind != JoinType::Left || !o.lhs_strict || o.delay_upper) {
                min_right |= syn;
            }
        }
        if min_left == 0 {
            min_left = left;
        }
        if min_right == 0 {
            min_right = right;
        }
        // compute_semijoin_info()
        let unique = if kind == JoinType::Semi { self.unique_keys(right, on) } else { None };
        Special { kind, unique, full, min_left, min_right, syn_left: left, syn_right: right, lhs_strict: strict & left != 0, delay_upper: false }
    }

    fn unique_keys(&self, right: Rels, on: &[BExpr]) -> Option<Vec<usize>> {
        let mut keys = Vec::new();
        for q in on {
            let rels = self.rels(q);
            if rels & right == 0 || rels & !right == 0 {
                continue;
            }
            let BExpr::Cmp { op: CmpOp::Eq, left: a, right: b } = q else { return None };
            let (x, y) = (self.rels(a), self.rels(b));
            let side = if y != 0 && within(y, right) && x & right == 0 {
                b
            } else if x != 0 && within(x, right) && y & right == 0 {
                a
            } else {
                return None;
            };
            // (expressions are not computed for it)
            let BExpr::Column(c) = key_core(side) else { return None };
            if !keys.contains(c) {
                keys.push(*c);
            }
        }
        (!keys.is_empty()).then_some(keys)
    }

    /// distribute_qual_to_rels(). `outer`: a condition of an outer join,
    /// with its minimal relations and those that it does not make NULL
    fn distribute(&mut self, q: BExpr, scope: Rels, outer: Option<(Rels, Rels)>, all: Rels, gates: &mut Vec<BExpr>) {
        if q == BExpr::Const(Datum::Bool(true)) {
            return;
        }
        let rels = self.rels(&q);
        let mut required = rels;
        if rels == 0 {
            match outer {
                Some((o, _)) => required = o,
                None if scope == all && !has_volatile(&q) => return gates.push(q),
                None => required = scope,
            }
        }
        let mut pushed = true;
        let mut delayed = false;
        match outer {
            Some((o, kept)) if required & kept != 0 => {
                pushed = false;
                required |= o;
            }
            _ => {
                // check_outerjoin_delay()
                let mut again = true;
                while again {
                    again = false;
                    for sj in &mut self.specials {
                        if required & sj.min_right != 0 || (sj.full && required & sj.min_left != 0) {
                            if sj.min_left & !required != 0 || sj.min_right & !required != 0 {
                                required |= sj.min_left | sj.min_right;
                                again = true;
                            }
                            delayed = true;
                            if !sj.full && required & sj.min_left != 0 {
                                sj.delay_upper = true;
                            }
                        }
                    }
                }
            }
        }
        if pushed && !delayed && rels != 0 {
            if self.equate(&q) {
                return;
            }
            // process_equivalence(): X = X
            if let BExpr::Cmp { op: CmpOp::Eq, left, right } = &q
                && key_core(left) == key_core(right)
                && !has_volatile(&q)
                && !matches!(key_core(left), BExpr::Row(..))
            {
                let q = BExpr::IsNull { expr: Box::new(key_core(left).clone()), negated: true };
                return self.give(q, rels, required, pushed);
            }
        }
        if let (false, Some((_, kept))) = (pushed, outer)
            && required.count_ones() > 1
        {
            let c = self.clause(q, rels, required, pushed);
            self.clauses.push(Rc::new(Clause { outer: kept, ..c }));
            return;
        }
        self.give(q, rels, required, pushed);
    }

    /// distribute_restrictinfo_to_rels()
    fn give(&mut self, q: BExpr, rels: Rels, required: Rels, pushed: bool) {
        if required.count_ones() == 1 {
            self.leaves[required.trailing_zeros() as usize].quals.push(q);
            return;
        }
        let c = self.clause(q, rels, required, pushed);
        self.clauses.push(Rc::new(c));
    }

    fn clause(&mut self, expr: BExpr, rels: Rels, required: Rels, pushed: bool) -> Clause {
        let mut sides = None;
        if let BExpr::Cmp { op: CmpOp::Eq, left, right } = &expr
            && !has_volatile(&expr)
        {
            let (l, r) = (self.rels(left), self.rels(right));
            if l != 0 && r != 0 && l & r == 0 {
                sides = Some(Sides { left: l, right: r, left_class: self.class_of(key_core(left)), right_class: self.class_of(key_core(right)) });
            }
        }
        // (the outer joins known so far are those below it)
        let delayed = !pushed && self.specials.iter().any(|j| rels & j.nulls() != 0);
        Clause { node: Node::Raw(String::new(), DataType::Bool), expr, rels, required, sides, delayed, pushed, outer: 0, cost: Qual::default() }
    }

    // ------------------------------------------------------------------
    // equivclass.c
    // ------------------------------------------------------------------

    /// The type of a column, if values of its kind can be compared as they
    /// are with those of others of the same kind
    fn kind_of(&self, e: &BExpr) -> Option<u32> {
        let BExpr::Column(c) = e else { return None };
        let l = &self.leaves[leaf_of(&self.leaves, *c)];
        let t = column_types(&l.plan, l.width)?.get(c - l.offset)?.clone();
        Some(match t {
            DataType::Text | DataType::Varchar(_) => 25,
            t if t.is_integer() => 20,
            DataType::Date | DataType::Oid | DataType::Bool | DataType::Name | DataType::Enum(_) => t.oid(),
            _ => return None,
        })
    }

    /// process_equivalence()
    fn equate(&mut self, q: &BExpr) -> bool {
        let BExpr::Cmp { op: CmpOp::Eq, left, right } = q else { return false };
        let (l, r) = (key_core(left), key_core(right));
        let (a, b) = match (self.kind_of(l), self.kind_of(r)) {
            (Some(a), Some(b)) if a == b && l != r => (l, r),
            (Some(_), None) if is_const(right) && !matches!(**right, BExpr::Const(Datum::Null)) && self.same_kind(l, right) => {
                let c = self.class_of(l);
                return self.fix(c, right, q);
            }
            (None, Some(_)) if is_const(left) && !matches!(**left, BExpr::Const(Datum::Null)) && self.same_kind(r, left) => {
                let c = self.class_of(r);
                return self.fix(c, left, q);
            }
            _ => return false,
        };
        let (x, y) = (self.class_of(a), self.class_of(b));
        if x != y {
            let old = std::mem::take(&mut self.classes[y].members);
            self.classes[x].members.extend(old);
            let more = std::mem::take(&mut self.classes[y].sources);
            self.classes[x].sources.extend(more);
            match (self.classes[x].constant.is_some(), self.classes[y].constant.take()) {
                // two constants: both have to hold
                (true, Some(c)) if self.differ(x, &c).is_some() => self.classes[x].never |= self.differ(x, &c) == Some(true),
                (true, Some(c)) => {
                    let m = self.classes[x].members[0].clone();
                    let q = BExpr::Cmp { op: CmpOp::Eq, left: Box::new(m.0), right: Box::new(c) };
                    self.give(q, m.1, m.1, true);
                }
                (false, c) => self.classes[x].constant = c,
                _ => {}
            }
            self.classes[x].never |= self.classes[y].never;
            self.classes[y].merged = Some(x);
        }
        self.classes[x].sources.push(q.clone());
        true
    }

    /// A constant as it is compared with the column, without casts
    fn same_kind(&self, column: &BExpr, value: &BExpr) -> bool {
        match (self.kind_of(column), value) {
            (Some(20), BExpr::Const(d)) => d.as_i64().is_some(),
            (Some(25), BExpr::Const(d)) => matches!(d, Datum::Text(_)),
            (Some(_), BExpr::Const(_)) => true,
            // (of the types of others nothing is known here)
            _ => false,
        }
    }

    /// Is this another value than the constant of the class? None: that is
    /// not known before it runs
    fn differ(&self, class: usize, value: &BExpr) -> Option<bool> {
        match (self.classes[class].constant.as_ref()?, value) {
            (BExpr::Const(a), BExpr::Const(b)) if !a.is_null() && !b.is_null() && std::mem::discriminant(a) == std::mem::discriminant(b) => Some(crate::types::compare_datums(a, b).is_ne()),
            _ => None,
        }
    }

    fn fix(&mut self, class: usize, value: &BExpr, q: &BExpr) -> bool {
        if let Some(d) = self.differ(class, value) {
            self.classes[class].never |= d;
            // (said twice: it is made anew from the class)
            self.classes[class].sources.push(q.clone());
            return true;
        }
        if self.classes[class].constant.as_ref().is_some_and(|c| c != value) {
            return false;
        }
        self.classes[class].constant = Some(value.clone());
        self.classes[class].sources.push(q.clone());
        true
    }

    /// The class of an expression, which may be its only member
    fn class_of(&mut self, e: &BExpr) -> usize {
        if let Some(i) = self.classes.iter().position(|c| c.merged.is_none() && c.members.iter().any(|m| m.0 == *e)) {
            return i;
        }
        let rels = self.rels(e);
        self.classes.push(Class { members: vec![(e.clone(), rels)], constant: None, sources: vec![], below: false, merged: None, never: false });
        self.classes.len() - 1
    }

    /// EC_MUST_BE_REDUNDANT()
    fn redundant(&self, class: usize) -> bool {
        self.classes[class].constant.is_some() && !self.classes[class].below
    }

    fn live(&self, mut class: usize) -> usize {
        while let Some(c) = self.classes[class].merged {
            class = c;
        }
        class
    }

    /// generate_base_implied_equalities(), reconsider_outer_join_clauses()
    fn equalities(&mut self) {
        // reconsider_full_join_clause(): a.x = b.y of a full join, whose
        // COALESCE(a.x, b.y) is constant
        let mut full: Option<(usize, usize, BExpr, BExpr, BExpr)> = None;
        loop {
            for (i, c) in self.clauses.iter().enumerate() {
                let (Some(s), false, BExpr::Cmp { left, right, .. }) = (c.sides, c.pushed || c.delayed, &c.expr) else { continue };
                let joins = |j: &Special| j.full && ((within(s.left, j.syn_left) && within(s.right, j.syn_right)) || (within(s.right, j.syn_left) && within(s.left, j.syn_right)));
                let (l, r) = (key_core(left), key_core(right));
                if !self.specials.iter().any(joins) || self.kind_of(l).is_none() || self.kind_of(l) != self.kind_of(r) {
                    continue;
                }
                full = self.clauses.iter().enumerate().filter(|(_, q)| q.pushed).find_map(|(k, q)| {
                    let BExpr::Cmp { op: CmpOp::Eq, left: a, right: b } = &q.expr else { return None };
                    let (e, v) = if is_const(b) { (a, b) } else { (b, a) };
                    let BExpr::Func { func: ScalarFunc::Coalesce, args, .. } = key_core(e) else { return None };
                    let [x, y] = &args[..] else { return None };
                    let same = key_core(x) == l && key_core(y) == r;
                    (same && matches!(**v, BExpr::Const(_)) && **v != BExpr::Const(Datum::Null) && self.same_kind(l, v)).then(|| (i, k, l.clone(), r.clone(), (**v).clone()))
                });
                if full.is_some() {
                    break;
                }
            }
            let Some((i, k, l, r, v)) = full.take() else { break };
            for e in [l, r] {
                let rels = self.rels(&e);
                let q = BExpr::Cmp { op: CmpOp::Eq, left: Box::new(e), right: Box::new(v.clone()) };
                if !self.equate(&q) {
                    self.give(q, rels, rels, true);
                }
            }
            self.clauses.remove(i.max(k));
            self.clauses.remove(i.min(k));
        }
        // an outer join's outer.x = inner.y where outer.x is constant
        let mut twice: Vec<BExpr> = Vec::new();
        let mut found = true;
        while std::mem::take(&mut found) {
            for i in 0..self.clauses.len() {
                let c = &self.clauses[i];
                let (Some(s), false) = (c.sides, c.pushed || twice.contains(&c.expr)) else { continue };
                // (where another join may have made outer.x NULL, or may be
                // moved below this one, the condition has to stay)
                let delayed = c.delayed;
                let whole = c.expr.clone();
                let BExpr::Cmp { left, right, .. } = &c.expr else { continue };
                let (l, r) = (key_core(left).clone(), key_core(right).clone());
                let side = |x: Rels| self.specials.iter().any(|j| matches!(j.kind, JoinType::Left | JoinType::Anti) && x & !j.syn_right == 0 && c.required & j.syn_left != 0);
                let (from, from_rels, to, to_rels) = match (side(s.left), side(s.right)) {
                    (false, true) => (s.left_class, s.left, r.clone(), s.right),
                    (true, false) => (s.right_class, s.right, l.clone(), s.left),
                    _ => continue,
                };
                let stays = delayed || self.specials.iter().any(|j| j.nulls() & from_rels != 0);
                let from = self.live(from);
                let Some(v) = self.classes[from].constant.clone() else { continue };
                let other = if to == r { &l } else { &r };
                if self.kind_of(&to).is_none() || self.kind_of(&to) != self.kind_of(other) {
                    continue;
                }
                let q = BExpr::Cmp { op: CmpOp::Eq, left: Box::new(to.clone()), right: Box::new(v) };
                if !self.equate(&q) {
                    self.give(q, to_rels, to_rels, true);
                }
                if stays {
                    twice.push(whole);
                } else {
                    self.clauses.remove(i);
                }
                found = true;
                break;
            }
        }
        for i in 0..self.classes.len() {
            if self.classes[i].merged.is_some() || self.classes[i].sources.is_empty() {
                continue;
            }
            let (members, sources) = (self.classes[i].members.clone(), self.classes[i].sources.clone());
            if self.classes[i].never {
                let rels = members.iter().fold(0, |a, m| a | m.1);
                self.give(BExpr::Const(Datum::Bool(false)), rels, rels, true);
            }
            if let Some(v) = self.classes[i].constant.clone() {
                if members.len() == 1 && sources.len() == 1 {
                    self.give(sources[0].clone(), members[0].1, members[0].1, true);
                } else {
                    for (e, rels) in members {
                        self.give(BExpr::Cmp { op: CmpOp::Eq, left: Box::new(e), right: Box::new(v.clone()) }, rels, rels, true);
                    }
                }
                continue;
            }
            // two columns of one relation
            let mut last: Vec<(Rels, BExpr)> = Vec::new();
            for (e, rels) in members {
                match last.iter_mut().find(|l| l.0 == rels) {
                    Some(l) => {
                        let q = same(&sources, &l.1, &e);
                        l.1 = e;
                        self.give(q, rels, rels, true);
                    }
                    None => last.push((rels, e)),
                }
            }
        }
        // the classes that conditions name, now that they are settled
        let mut all = std::mem::take(&mut self.clauses);
        for c in &mut all {
            let node = self.node(&c.expr);
            let sides = c.sides.map(|s| Sides { left_class: self.live(s.left_class), right_class: self.live(s.right_class), ..s });
            let c = Rc::get_mut(c).expect("not shared yet");
            c.cost = self.conf.expr(&node, &self.est, &|_, _| Qual::default());
            c.node = node;
            c.sides = sides;
        }
        self.clauses = all;
    }

    /// create_join_clause(): two members of a class are equal. It stays as it
    /// was made first, whichever side is asked for later
    fn derived(&mut self, class: usize, left: usize, right: usize) -> Rc<Clause> {
        let at = (class, left.min(right), left.max(right));
        if let Some(c) = self.made.get(&at) {
            return c.clone();
        }
        let c = &self.classes[class];
        let (m, n) = (c.members[left].clone(), c.members[right].clone());
        let expr = match same(&c.sources, &m.0, &n.0) {
            // (update_eclasses(): there, those of the query are used)
            BExpr::Cmp { op, left, right } if *key_core(&left) != m.0 && c.members.iter().all(|x| x.1 & self.both == 0) => BExpr::Cmp { op, left: right, right: left },
            e => e,
        };
        let turned = matches!(&expr, BExpr::Cmp { left, .. } if *key_core(left) != m.0);
        let (m, n) = if turned { (n, m) } else { (m, n) };
        let node = self.node(&expr);
        let c = Rc::new(Clause {
            cost: self.conf.expr(&node, &self.est, &|_, _| Qual::default()),
            node,
            expr,
            rels: m.1 | n.1,
            required: m.1 | n.1,
            sides: Some(Sides { left: m.1, right: n.1, left_class: class, right_class: class }),
            delayed: false,
            pushed: true,
            outer: 0,
        });
        self.made.insert(at, c.clone());
        c
    }

    /// generate_implied_equalities_for_column(): those that an index could
    /// use come first, with its column on the left
    /// (`known`: the relations that are there)
    fn indexed_clauses(&mut self, known: Rels) {
        // check_index_predicates(): what others say of a relation with a
        // partial index
        for leaf in (0..self.leaves.len()).filter(|i| known & bit(*i) != 0) {
            let partial = self.scans[leaf].as_ref().is_some_and(|t| t.table.indexes.iter().any(|x| x.more.as_ref().is_some_and(|m| m.pred.is_some())));
            for i in (0..self.classes.len()).filter(|_| partial) {
                let c = &self.classes[i];
                if c.merged.is_some() || c.constant.is_some() {
                    continue;
                }
                let own = c.members.iter().position(|m| m.1 == bit(leaf));
                let other = c.members.iter().position(|m| m.1 & bit(leaf) == 0 && within(m.1, known));
                if let (Some(own), Some(other)) = (own, other) {
                    self.derived(i, other, own);
                }
            }
        }
        for leaf in (0..self.leaves.len()).filter(|i| known & bit(*i) != 0) {
            let Some(t) = &self.scans[leaf] else { continue };
            let offset = self.leaves[leaf].offset;
            let keys: Vec<BExpr> = t.choices.iter().flat_map(|c| c.keys.iter().map(|k| key_core(k).map_columns(&|c| c + offset))).collect();
            for k in keys {
                for i in 0..self.classes.len() {
                    let c = &self.classes[i];
                    if c.merged.is_some() || c.constant.is_some() {
                        continue;
                    }
                    let Some(own) = c.members.iter().position(|m| m.0 == k) else { continue };
                    let others: Vec<usize> = (0..c.members.len()).filter(|&m| c.members[m].1 & bit(leaf) == 0 && within(c.members[m].1, known)).collect();
                    for m in others {
                        self.derived(i, own, m);
                    }
                }
            }
        }
    }

    /// reduce_unique_semijoins(): one whose right side has a match at most
    /// is an ordinary join
    fn reduce_unique(&mut self) {
        let mut i = 0;
        while i < self.specials.len() {
            let s = self.specials[i].clone();
            let one = s.kind == JoinType::Semi && s.min_right.count_ones() == 1 && self.distinct_somehow(s.min_right.trailing_zeros() as usize);
            if one {
                let clauses = self.join_clauses(s.min_left, s.min_right);
                if self.inner_unique(s.min_right, &clauses) {
                    self.specials.remove(i);
                    continue;
                }
            }
            i += 1;
        }
    }

    /// rel_supports_distinctness()
    fn distinct_somehow(&self, i: usize) -> bool {
        match &self.scans[i] {
            Some(t) => t.table.pk_columns().is_some() || t.table.indexes.iter().any(|x| x.unique),
            None => distinct_columns(&self.leaves[i].plan).is_some(),
        }
    }

    /// The conditions that a join checks (build_joinrel_restrictlist())
    fn join_clauses(&mut self, a: Rels, b: Rels) -> Vec<Rc<Clause>> {
        let both = a | b;
        let mut out: Vec<Rc<Clause>> = Vec::new();
        // generate_join_implied_equalities()
        for i in 0..self.classes.len() {
            let c = &self.classes[i];
            if c.merged.is_some() || c.constant.is_some() || c.members.len() < 2 {
                continue;
            }
            let find = |side: Rels| c.members.iter().position(|m| m.1 & !side == 0);
            let (Some(x), Some(y)) = (find(a), find(b)) else { continue };
            // (a LATERAL item has checked it)
            let within_one = |l: usize| [(a, b), (b, a)].iter().any(|(s, o)| s & bit(l) != 0 && c.members.iter().any(|m| within(m.1, self.lateral[l] & o)));
            if self.implied.iter().any(|(l, k)| *k == i && within_one(*l)) {
                continue;
            }
            let c = self.derived(i, x, y);
            out.push(c);
        }
        let checked = |c: &Rc<Clause>| (0..self.given.len()).any(|l| both & bit(l) != 0 && self.given[l].iter().any(|g| Rc::ptr_eq(g, c)));
        let own = self.clauses.iter().filter(|c| c.required & !both == 0 && c.required & !a != 0 && c.required & !b != 0 && !checked(c));
        let own: Vec<Rc<Clause>> = own.cloned().collect();
        // (those of the query itself come first in PostgreSQL, too)
        own.into_iter().chain(out).collect()
    }

    // ------------------------------------------------------------------
    // Expressions as the estimates want them
    // ------------------------------------------------------------------

    fn node(&self, e: &BExpr) -> Node {
        to_node(e, &|i| self.types.get(i).cloned().unwrap_or(DataType::Text))
    }

    fn share(&self, c: &[Rc<Clause>], join: Option<JoinSel>) -> f64 {
        self.est.clauselist(&c.iter().map(|c| &c.node).collect::<Vec<_>>(), join)
    }

    fn qual_cost<'c>(&self, c: impl IntoIterator<Item = &'c Rc<Clause>>) -> Qual {
        c.into_iter().map(|c| c.cost).sum()
    }

    /// The width of the rows of a join: the columns that are still needed
    fn width(&self, rels: Rels) -> i32 {
        if let (Some(e), Some(list)) = (&self.eager, self.tlists.get(&rels))
            && rels & bit(e.leaf) != 0
        {
            return list.iter().map(|c| self.est.cols.get(c).map_or(32, |c| c.width)).sum();
        }
        let mut w = 0i64;
        for (i, l) in self.leaves.iter().enumerate().filter(|(i, _)| rels & bit(*i) != 0) {
            for c in l.offset..l.offset + l.width {
                if self.needed[c] & !rels != 0 {
                    w += self.est.cols.get(&c).map_or(32, |c| c.width) as i64;
                }
            }
            let _ = i;
        }
        w as i32
    }

    // ------------------------------------------------------------------
    // Paths of one relation (allpaths.c, indxpath.c)
    // ------------------------------------------------------------------

    fn base(&mut self, i: usize) -> Rel {
        let (offset, width) = (self.leaves[i].offset, self.leaves[i].width);
        let local = |e: &BExpr| {
            let map: Vec<BExpr> = (0..offset + width).map(|c| BExpr::Column(c.saturating_sub(offset))).collect();
            substitute(e, &map)
        };
        // (a filter that an outer join keeps there)
        if let Plan::Filter { input, qual } = &mut self.leaves[i].plan
            && matches!(**input, Plan::Append(_))
        {
            let quals: Vec<BExpr> = conjuncts(qual).into_iter().map(|q| q.map_columns(&|c| c + offset)).collect();
            self.leaves[i].plan = std::mem::replace(&mut **input, Plan::Result);
            self.leaves[i].quals.splice(0..0, quals);
        }
        let global = std::mem::take(&mut self.leaves[i].quals);
        let quals: Vec<BExpr> = global.iter().map(local).collect();
        let scanned = match &self.leaves[i].plan {
            Plan::SeqScan { table, .. } => self.cat.scanned(table),
            _ => None,
        };
        let Some(t) = scanned else {
            // (with those that read what it is given)
            let mut quals = quals;
            if !self.given[i].is_empty() {
                let map: Vec<BExpr> = (0..self.needed.len()).map(|c| if (offset..offset + width).contains(&c) { BExpr::Column(c - offset) } else { marked(c) }).collect();
                quals.extend(self.given[i].iter().map(|c| substitute(&c.expr, &map)));
            }
            let p = optimizer::filter(self.leaves[i].plan.clone(), quals);
            let read = matches!(self.leaves[i].plan, Plan::Append(_)).then(|| (0..width).filter(|c| self.needed[offset + c] & !bit(i) != 0).collect());
            let lateral = self.lateral[i] != 0;
            let p = if lateral { hide_marks(&p, true) } else { p };
            let p = optimizer::optimize_whole(p, self.cat, self.s, &Want { columns: read, ..Want::default() }).0;
            let (mut cost, cols) = crate::explain::estimate(self.cat, self.s, &p, width);
            // (a virtual generated column is computed where it is read)
            if let Plan::Project { input, .. } = &p
                && matches!(bare(input), Plan::SeqScan { table, .. } | Plan::IndexScan { table, .. } if self.cat.scanned(table).is_some_and(|t| t.columns.iter().any(|c| c.generated == Some('v'))))
            {
                cost = Cost { width: cost.width, ..crate::explain::estimate(self.cat, self.s, input, 0).0 };
            }
            self.est.rels[i] = RelInfo { tuples: cost.rows, rows: cost.rows, ..Default::default() };
            if let Plan::Append(a) = &self.leaves[i].plan
                && a.tag == Tag::Oid
                && !a.parts.is_empty()
            {
                let mut found = Vec::new();
                optimizer::append_of(&p, &mut found);
                let live = found.iter().flat_map(|a| &a.parts).map(|p| p.oid).collect();
                self.sources[i] = Some(partwise::Source { append: (**a).clone(), quals: global, live });
            }
            let types = column_types(&self.leaves[i].plan, width).unwrap_or_default();
            for c in 0..width {
                self.types[offset + c] = types.get(c).cloned().or_else(|| cols.get(c).map(|c| c.1.clone())).unwrap_or(DataType::Text);
                if let Some((info, _)) = cols.get(c) {
                    self.est.cols.insert(offset + c, ColInfo { rel: i, ends: None, ..info.clone() });
                }
            }
            if let Plan::Append(a) = &p
                && let Some(t) = self.cat.scanned(&a.rel.name)
            {
                crate::statext_sel::relation(self.cat, &mut self.est, t, offset, i, true, &|_, _| None);
            }
            let empty = matches!(&p, Plan::OneTimeFilter { qual, .. } if *qual == BExpr::Const(Datum::Bool(false))) || empty_query(&p);
            let safe = self.parallel && !lateral && crate::parallel::safe_plan(&p);
            self.leaves[i].plan = if lateral { hide_marks(&p, false) } else { p };
            if empty {
                return Rel { lateral: self.lateral[i], ..Rel::dummy(bit(i)) };
            }
            // (what is disabled, but used: of the parts of an Append)
            let mut found = Vec::new();
            optimizer::append_of(&self.leaves[i].plan, &mut found);
            let used = |p: &Plan| match bare(p) {
                Plan::SeqScan { .. } => !self.s.enable.seqscan,
                Plan::IndexScan { order: ScanOrder::Table, .. } => !self.s.enable.bitmapscan,
                Plan::IndexScan { .. } => !self.s.enable.indexscan,
                _ => false,
            };
            let disabled = found.iter().flat_map(|a| &a.parts).filter(|p| used(&p.plan)).count() as u32;
            let cost = Cost { width: self.width(bit(i)), ..cost };
            return Rel { rels: bit(i), rows: cost.rows, paths: vec![Rc::new(Path { kind: Kind::Whole(i), cost, disabled, safe, ..Path::new() })], total: None, startup: None, parts: None, lateral: self.lateral[i], grouped: None, info: None, partial: vec![], safe, parallel_only: false };
        };
        self.tables[i] = Some((t, offset));
        let (rows, pages, tuples, seen) = crate::statistics::estimate_size(self.cat, t, self.s.exact);
        let _ = rows;
        self.est.rels[i] = RelInfo { tuples, rows: tuples, pages, seen, values: false, ext: vec![] };
        self.columns(t, offset, i);
        // the conditions, as the scan will check them
        let mut quals = quals;
        // extract_restriction_or_clauses(), consider_new_or_clause()
        for c in self.clauses.iter().filter(|c| matches!(c.expr, BExpr::Or(..)) && self.movable(c, i)).cloned().collect::<Vec<_>>() {
            let Some(q) = self.or_part(&c.expr, bit(i)) else { continue };
            let share = self.est.clause(&self.node(&q), None);
            if share <= 0.9 && !quals.contains(&local(&q)) {
                quals.push(local(&q));
                // (the join checks it again)
                *self.again.entry(Rc::as_ptr(&c) as usize).or_insert(1.0) *= share;
            }
        }
        let mut given = vec![];
        if !quals.is_empty() {
            let q = optimizer::and_all(quals).expect("there are some");
            let q = optimizer::null_tests(optimizer::simplify_qual(q), &self.leaves[i].plan, self.cat);
            let q = optimizer::expr(q, self.cat, self.s);
            let all: Vec<BExpr> = conjuncts(&q).into_iter().cloned().collect();
            if all.iter().any(|c| matches!(c.bare(), BExpr::Const(Datum::Null | Datum::Bool(false)))) || crate::constraint_exclusion::is_excluded(self.cat, self.s, &self.leaves[i].plan, &all, false) {
                self.leaves[i].plan = Plan::OneTimeFilter { input: Box::new(self.leaves[i].plan.clone()), qual: BExpr::Const(Datum::Bool(false)) };
                self.est.rels[i].rows = 1.0;
                return Rel::dummy(bit(i));
            }
            let written = optimizer::as_given(conjuncts(&q).into_iter().filter(|c| **c != BExpr::Const(Datum::Bool(true))).cloned().collect());
            let q = optimizer::order_quals(q, true, self.s.secured);
            quals = conjuncts(&q).into_iter().filter(|c| **c != BExpr::Const(Datum::Bool(true))).cloned().collect();
            given = quals.iter().map(|q| written.iter().position(|w| w == q).unwrap_or(0)).collect();
        }
        let clauses: Vec<Rc<Clause>> = quals
            .iter()
            .map(|q| {
                let g = q.map_columns(&|c| c + offset);
                let node = self.node(&g);
                Rc::new(Clause { cost: self.conf.expr(&node, &self.est, &|_, _| Qual::default()), node, expr: g, rels: bit(i), required: bit(i), sides: None, delayed: false, pushed: true, outer: 0 })
            })
            .collect();
        let rows = clamp_row_est(tuples * self.share(&clauses, None));
        self.est.rels[i].rows = rows;
        let choices = self.choices(t, offset, &quals, tuples);
        // set_rel_consider_parallel()
        let safe = self.parallel && !crate::names::in_temp(&t.name) && quals.iter().all(crate::parallel::is_safe);
        self.scans[i] = Some(TableLeaf { table: t, quals: clauses, local: quals, given, choices });
        Rel { rels: bit(i), rows, paths: vec![], total: None, startup: None, parts: None, lateral: 0, grouped: None, info: None, partial: vec![], safe, parallel_only: false }
    }

    fn columns(&mut self, t: &Table, offset: usize, rel: usize) {
        let stats = self.cat.stats.get(&t.oid);
        let whole = |x: &&crate::catalog::Index| x.more.as_ref().is_none_or(|m| m.pred.is_none() && m.method == 0);
        let pk = t.pk_columns().unwrap_or(&[]);
        for (i, c) in t.columns.iter().enumerate() {
            let s = stats.and_then(|s| StatsRef::find(s, t, i, false));
            let width = s.as_ref().map(|s| s.width).filter(|w| *w > 0).unwrap_or_else(|| type_width(c.ty.oid(), crate::syscat::typmod_of(&c.ty)));
            let first = |cols: &[usize]| cols.first() == Some(&i);
            let unique = pk == [i] || t.indexes.iter().filter(whole).any(|x| x.unique && x.columns == [i]);
            let index = if first(pk) { Some(t.oid) } else { t.indexes.iter().filter(whole).find(|x| first(&x.columns)).map(|x| x.oid) };
            let ends = index.filter(|_| s.is_some()).map(|x| crate::selfuncs::Ends::of(&self.cat.storage, x));
            self.est.cols.insert(offset + i, ColInfo { rel, stats: s, unique, ends, width });
        }
        // the expressions of indexes
        for x in t.indexes.iter().filter(|x| x.more.is_some()) {
            let Ok(rule) = self.cat.index_rules.get(self.cat, t, x) else { continue };
            for (k, e) in rule.planned.iter().enumerate().filter(|(_, e)| !matches!(e, BExpr::Column(_) | BExpr::WindowRef(_))) {
                let node = crate::selfuncs::strip(&self.node(&e.map_columns(&|c| c + offset))).clone();
                let s = stats.and_then(|s| StatsRef::of_index(s, x.oid, k));
                let width = s.as_ref().map(|s| s.width).filter(|w| *w > 0).unwrap_or_else(|| type_width(rule.types[k].oid(), crate::syscat::typmod_of(&rule.types[k])));
                let ends = (k == 0 && s.is_some() && whole(&x)).then(|| crate::selfuncs::Ends::of(&self.cat.storage, x.oid));
                self.est.exprs.push((node, ColInfo { rel, stats: s, unique: x.unique && x.columns.len() == 1 && whole(&x), ends, width }));
            }
        }
        let mut made: Vec<(u32, usize, Node)> = Vec::new();
        for s in crate::statext::of(self.cat, t.oid).filter(|s| !s.exprs().is_empty()) {
            let Some(rule) = s.as_index(t).and_then(|i| self.cat.index_rules.get(self.cat, t, &i).ok()) else { continue };
            made.extend(rule.planned.iter().enumerate().map(|(k, e)| (s.oid, k, self.node(&e.map_columns(&|c| c + offset)))));
        }
        crate::statext_sel::relation(self.cat, &mut self.est, t, offset, rel, false, &|s, k| made.iter().find(|m| m.0 == s.oid && m.1 == k).map(|m| m.2.clone()));
        for i in t.columns.len()..self.leaves[rel].width {
            self.est.cols.insert(offset + i, ColInfo { rel, stats: None, unique: true, ends: None, width: 6 });
        }
    }

    /// The indexes of a table, the newest first as get_relation_info() has
    /// them. Those with a predicate that the conditions do not imply are not
    /// there
    fn choices(&self, t: &'a Table, offset: usize, quals: &[BExpr], tuples: f64) -> Vec<Choice> {
        let conds: Vec<&BExpr> = quals.iter().collect();
        let mut v = Vec::new();
        for c in optimizer::candidate_indexes(self.cat, t, &optimizer::promotable(conds.clone()), 0) {
            let (mut width, mut distinct) = (0.0, Some(1.0));
            for k in &c.keys {
                let n = self.node(&k.map_columns(&|c| c + offset));
                let w = self.est.width(&n) as f64;
                let align = if w >= 8.0 && w % 8.0 == 0.0 { 8.0 } else if w % 4.0 == 0.0 { 4.0 } else { 1.0 };
                width = (width / align as f64).ceil() * align + w;
                distinct = distinct.zip(self.est.skippable(&n)).map(|(a, b)| a * b);
            }
            let more = match t.indexes.iter().find(|i| i.name == c.name) {
                Some(i) => i.more.as_deref(),
                None => t.unique.iter().find(|u| u.primary).and_then(|u| u.more.as_deref()),
            };
            for &k in more.iter().flat_map(|m| &m.include) {
                let w = self.est.width(&self.node(&BExpr::Column(k + offset))) as f64;
                let align = if w >= 8.0 && w % 8.0 == 0.0 { 8.0 } else if w % 4.0 == 0.0 { 4.0 } else { 1.0 };
                width = (width / align as f64).ceil() * align + w;
                // (_bt_allequalimage(): no deduplication)
                distinct = None;
            }
            let entries = if c.partial {
                let pred: Vec<Node> = c.pred.iter().map(|p| self.node(&p.map_columns(&|c| c + offset))).collect();
                clamp_row_est(tuples * self.est.clauselist(&pred.iter().collect::<Vec<_>>(), None))
            } else {
                tuples
            };
            let size = btree_size(entries, width, if c.unique { None } else { distinct });
            let sorted = c.method == crate::opclasscmds::BTREE;
            let mut given = optimizer::promotable(conds.clone());
            let more: Vec<BExpr> = if sorted { given.iter().flat_map(|q| c.keys.iter().enumerate().flat_map(|(i, k)| optimizer::derived(t, &c.name, q, i, k))).collect() } else { vec![] };
            // (which condition each of them is from)
            let from: Vec<usize> = if sorted { conds.iter().enumerate().flat_map(|(n, q)| optimizer::promotable(vec![*q]).into_iter().flat_map(|q| c.keys.iter().enumerate().flat_map(|(i, k)| optimizer::derived(t, &c.name, q, i, k)).collect::<Vec<_>>()).map(move |_| n).collect::<Vec<_>>()).collect() } else { vec![] };
            given.extend(more.iter());
            let found = if sorted { optimizer::ranges_for_keys(&c.keys, &given) } else { optimizer::searches_for_keys(c.method, &c.classes, &c.keys, &given) };
            let extra = more
                .iter()
                .filter(|m| found.as_ref().is_some_and(|f| f.2.contains(&(*m as *const BExpr))))
                .map(|m| {
                    let e = m.map_columns(&|c| c + offset);
                    let rels = bit(leaf_of(&self.leaves, offset));
                    Rc::new(Clause { node: self.node(&e), expr: e, rels, required: rels, sides: None, delayed: false, pushed: true, outer: 0, cost: Qual::default() })
                })
                .collect();
            let mut lossy: Vec<usize> = if from.len() == more.len() { more.iter().zip(from).filter(|(m, _)| found.as_ref().is_some_and(|f| f.2.contains(&(*m as *const BExpr)))).map(|x| x.1).collect() } else { vec![] };
            lossy.dedup();
            let (ranges, fixed, used) = match found {
                Some((r, eq, used)) => (Some(r), eq, conds.iter().enumerate().filter(|(_, c)| used.contains(&(c.bare() as *const BExpr))).map(|(i, _)| i).collect()),
                None if c.partial => (Some(vec![KeyRangeExpr { prefix: vec![], lower: None, upper: None, not_null: false, nulls: 0, checks: vec![], search: vec![] }]), 0, vec![]),
                None => (None, 0, vec![]),
            };
            let used: Vec<usize> = used;
            let own: Vec<&BExpr> = used.iter().map(|&u| conds[u].bare()).collect();
            let pred = c.pred.iter().filter(|p| !crate::predtest::implied_by(std::slice::from_ref(p), &own)).map(|p| self.node(&p.map_columns(&|c| c + offset))).collect();
            let implied: Vec<usize> = (0..conds.len()).filter(|k| c.partial && !used.contains(k) && crate::predtest::implied_by(std::slice::from_ref(conds[*k]), &c.pred.iter().collect::<Vec<_>>())).collect();
            // (the rows of a scan of the primary key have no other columns)
            let index = t.indexes.iter().find(|i| i.name == c.name);
            let include = index.map_or(&[][..], |i| i.include());
            let key = |x: usize| include.contains(&x) || c.keys.iter().any(|k| *k == BExpr::Column(x));
            let leaf = leaf_of(&self.leaves, offset);
            let above = (0..self.leaves[leaf].width).filter(|x| self.needed[offset + x] & !bit(leaf) != 0);
            let checked = (0..conds.len()).filter(|k: &usize| !implied.contains(k)).flat_map(|k| row_columns(conds[k]));
            // (the types of the columns, if the access method has to know)
            let types: Vec<DataType> = if sorted {
                vec![]
            } else if let Some(i) = t.indexes.iter().find(|i| i.name == c.name) {
                self.cat.index_rules.get(self.cat, t, i).map_or(vec![], |r| r.types.clone())
            } else {
                t.pk_columns().unwrap_or(&[]).iter().map(|&c| t.columns[c].ty.clone()).collect()
            };
            let key = |x: usize| key(x) && (sorted || include.contains(&x) || c.keys.iter().zip(&types).any(|(k, t)| *k == BExpr::Column(x) && crate::gist::can_return(c.method, t)));
            let only = self.s.enable.indexonlyscan && c.method != crate::opclasscmds::HASH && !crate::opclasscmds::only_bitmaps(c.method) && above.chain(checked).all(key);
            let more = t.indexes.iter().find(|i| i.name == c.name).and_then(|i| i.more.as_deref());
            v.push(Choice { rule: c.pred.clone(), per_range: crate::brin::pages_per_range(more), entry: crate::brin::width(more, &c.keys.iter().map(|k| if c.method == crate::brin::BRIN { self.est.width(&self.node(&k.map_columns(&|c| c + offset))) as f64 } else { 0.0 }).collect::<Vec<_>>()), classes: c.classes, only, method: c.method, name: c.name, keys: c.keys, unique: c.unique, ranges, used, extra, lossy, pred, implied, fixed, size });
        }
        v.reverse();
        v
    }

    /// set_rel_pathlist() of a table, once it is known which orders are
    /// useful
    fn rescan(&mut self, i: usize, rel: &mut Rel) {
        if self.scans[i].is_some() {
            self.table_paths(i, rel);
        } else if !self.leaves[i].order.is_empty() {
            // convert_subquery_pathkeys()
            let offset = self.leaves[i].offset;
            let mut keys: Vec<Key> = Vec::new();
            for k in self.leaves[i].order.clone() {
                let class = self.class_of(key_core(&k.expr.map_columns(&|c| c + offset)));
                if !self.redundant(class) && !keys.iter().any(|x| x.class == class) {
                    keys.push(Key { class, desc: k.desc, nulls_first: k.nulls_first });
                }
            }
            let keys = self.useful(keys, bit(i));
            for p in &mut rel.paths {
                Rc::get_mut(p).expect("not shared yet").keys = keys.clone();
            }
        }
        if !rel.is_dummy() {
            rel.parts = self.leaf_parts(i);
            if self.sources[i].is_some() {
                self.ordered_leaf(i, rel);
                self.partial_leaf(i, rel);
            }
        }
        if bit(i) != self.all && self.members & bit(i) == 0 {
            self.gathers(rel);
        }
        set_cheapest(rel);
    }

    fn table_paths(&mut self, i: usize, rel: &mut Rel) {
        let width = self.width(bit(i));
        let offset = self.leaves[i].offset;
        let info = self.est.rels[i].clone();
        let size = (info.tuples, info.pages);
        // (the classes of the keys, before the scan is borrowed)
        let keys: Vec<Vec<BExpr>> = self.scans[i].as_ref().expect("a table").choices.iter().map(|c| c.keys.iter().map(|k| key_core(k).map_columns(&|c| c + offset)).collect()).collect();
        let classes: Vec<Vec<usize>> = keys.iter().map(|k| k.iter().map(|e| self.class_of(e)).collect()).collect();
        let scan = self.scans[i].as_ref().expect("a table");
        let all = self.qual_cost(&scan.quals);
        let mut paths = Vec::new();
        let mut partial: Vec<Path> = Vec::new();
        let mut bits: Vec<Bits> = Vec::new();
        let cost = Cost { width, ..self.conf.seq_scan(size, self.conf.cpu_tuple, all, rel.rows) };
        let asked = scan.table.options.iter().find(|o| o.name == "parallel_workers").and_then(|o| o.value.as_ref()?.parse().ok());
        let workers = |table: Option<f64>, index: Option<f64>| if rel.safe { self.conf.workers_for(asked, self.members & bit(i) != 0, table, index) } else { 0 };
        // create_plain_partial_paths()
        let n = workers(Some(info.pages), None);
        if n > 0 {
            let cost = Cost { width, ..self.conf.shared(n).seq_scan(size, self.conf.cpu_tuple, all, self.conf.part(rel.rows, n)) };
            partial.push(Path { kind: Kind::Whole(i), cost, disabled: u32::from(!self.s.enable.seqscan), workers: n, aware: true, ..Path::new() });
        }
        paths.push(Path { kind: Kind::Whole(i), cost, disabled: u32::from(!self.s.enable.seqscan), keys: vec![], ..Path::new() });
        for (at, c) in scan.choices.iter().enumerate() {
            let n = at;
            // build_index_pathkeys(): the order of the entries
            let sorted = c.method == crate::opclasscmds::BTREE;
            let order = |desc: bool| {
                let mut v: Vec<Key> = Vec::new();
                for &class in classes[n].iter().filter(|_| sorted) {
                    if self.redundant(class) || v.iter().any(|k| k.class == class) {
                        continue;
                    }
                    v.push(Key { class, desc, nulls_first: desc });
                }
                self.useful(v, bit(i))
            };
            let (mut forward, backward) = (order(false), order(true));
            let near = if sorted { vec![] } else { self.near(i, c) };
            let first = if near.is_empty() { ScanOrder::Forward } else { ScanOrder::Near };
            if first == ScanOrder::Near {
                forward = self.order[..near.len()].to_vec();
            }
            // (amoptionalkey: a hash index needs a condition)
            if c.ranges.is_none() && (forward.is_empty() && backward.is_empty() && !c.only || c.method == crate::opclasscmds::HASH || c.method == crate::brin::BRIN) {
                continue;
            }
            let conds: Vec<&Rc<Clause>> = c.used.iter().map(|&u| &scan.quals[u]).chain(&c.extra).collect();
            let (index, share, cor) = self.search(i, c, &conds, &[], 0, 1.0);
            // (genericcostestimate() counts the distances too)
            let index = if near.is_empty() { index } else { (index.0, index.1 + near.len() as f64 * self.conf.cpu_operator * (share * size.0).round_ties_even().max(1.0)) };
            let rest = self.qual_cost(scan.quals.iter().enumerate().filter(|(k, _)| !c.used.contains(k) && !c.implied.contains(k)).map(|q| q.1));
            for (order, keys) in [(first, forward), (ScanOrder::Backward, backward)] {
                // (a GIN index has no amgettuple: only bitmap scans)
                if crate::opclasscmds::only_bitmaps(c.method) {
                    break;
                }
                if order == ScanOrder::Backward && keys.is_empty() {
                    continue;
                }
                let unseen = if c.only { 1.0 - info.seen } else { 1.0 };
                let cost = Cost { width, ..self.conf.index_scan(size, (index.0, index.1), c.size, share, cor, rest, 1.0, rel.rows, unseen) };
                // (amcanparallel)
                if sorted {
                    let heap = (!c.only).then(|| self.conf.pages_fetched(clamp_row_est(share * size.0), size.1, c.size.pages));
                    let leaves = if c.size.pages > 1.0 && c.size.tuples > 1.0 { (clamp_row_est(share * size.0).min(c.size.tuples) * (c.size.pages - 1.0) / c.size.tuples).ceil() } else { 1.0 };
                    let n = workers(heap, Some(leaves));
                    if n > 0 {
                        let cost = Cost { width, ..self.conf.shared(n).index_scan(size, (index.0, index.1), c.size, share, cor, rest, 1.0, self.conf.part(rel.rows, n), unseen) };
                        partial.push(Path { kind: Kind::Index { leaf: i, index: at, order }, cost, disabled: u32::from(!self.s.enable.indexscan), keys: keys.clone(), workers: n, aware: true, ..Path::new() });
                    }
                }
                paths.push(Path { kind: Kind::Index { leaf: i, index: n, order }, cost, disabled: u32::from(!self.s.enable.indexscan), keys, ..Path::new() });
            }
            if c.ranges.is_some() {
                bits.push(Bits { index: Some(n), ..self.bits(i, c, &scan.quals, &scan.local, rel.rows) });
            }
        }
        // generate_bitmap_or_paths(), and the best of all of them
        if scan.local.iter().any(|q| matches!(q, BExpr::Or(..))) && !scan.table.indexes.is_empty() {
            bits.extend(self.bits_of_or(i, &scan.local, &[], rel.rows));
        }
        if !bits.is_empty() {
            let best = self.choose_bits(i, bits, all, rel.rows);
            let (total, share) = best.tree.cost();
            let cost = Cost { width, ..self.conf.bitmap_scan(size, total, best.pages, share, all, 1.0, rel.rows) };
            let tree = if best.index.is_none() { Some(Arc::new(BitmapTree { recheck: Self::rechecked(&best.tree), root: best.tree, pages: best.pages })) } else { None };
            let kind = || match (best.index, &tree) {
                (None, Some(tree)) => Kind::Bitmap { leaf: i, tree: tree.clone() },
                (n, _) => Kind::Index { leaf: i, index: n.unwrap_or(0), order: ScanOrder::Table },
            };
            // create_partial_bitmap_paths(), compute_bitmap_pages()
            let (t, found) = (info.pages.max(1.0), clamp_row_est(share * size.0));
            let fetched = 2.0 * t * found / (2.0 * t + found);
            let n = workers(Some(if fetched >= t { t } else { fetched.ceil() }), None);
            if n > 0 {
                let cost = Cost { width, ..self.conf.shared(n).bitmap_scan(size, total, best.pages, share, all, 1.0, self.conf.part(rel.rows, n)) };
                partial.push(Path { kind: kind(), cost, disabled: u32::from(!self.s.enable.bitmapscan), workers: n, aware: true, ..Path::new() });
            }
            let kind = kind();
            paths.push(Path { kind, cost, disabled: u32::from(!self.s.enable.bitmapscan), keys: vec![], ..Path::new() });
        }
        // (bitmap scans are considered when all index scans are known)
        let (bitmaps, others): (Vec<Path>, Vec<Path>) = paths.into_iter().partition(|p| matches!(p.kind, Kind::Index { order: ScanOrder::Table, .. } | Kind::Bitmap { .. }));
        let safe = rel.safe;
        for p in others.into_iter().chain(bitmaps) {
            self.add_path(rel, Path { safe, ..p });
        }
        for p in partial {
            add_partial_path(rel, Path { safe, ..p });
        }
    }

    /// generate_useful_gather_paths(): the rows of partial paths in one
    /// process
    fn gathers(&self, rel: &mut Rel) {
        let Some(first) = rel.partial.first().cloned() else { return };
        let mut new = vec![self.gather_path(rel.rels, &first, None, None, rel.rows)];
        for p in rel.partial.iter().filter(|p| !p.keys.is_empty()) {
            new.push(self.gather_path(rel.rels, p, Some(p.keys.clone()), None, rel.rows));
        }
        // get_useful_pathkeys_for_relation()
        let n = self.order.iter().take_while(|k| self.sorts_early(k, rel.rels)).count();
        if n > 0 {
            let order = &self.order[..n];
            for p in &rel.partial {
                let there = self.presorted(&p.keys, order);
                if there == n || (there == 0 && !Rc::ptr_eq(p, &first)) {
                    continue;
                }
                new.push(self.gather_path(rel.rels, p, Some(order.to_vec()), Some((there, 0.0)), rel.rows));
            }
        }
        for p in new {
            self.add_path(rel, p);
        }
    }

    /// relation_can_be_sorted_early()
    fn sorts_early(&self, k: &Key, rels: Rels) -> bool {
        self.classes[k.class].members.iter().any(|m| m.1 != 0 && within(m.1, rels) && crate::parallel::is_safe(&m.0))
    }

    /// create_gather_path(), create_gather_merge_path(). `sort`: the workers
    /// sort first, and the keys that they have already, and how many rows
    /// are wanted
    fn gather_path(&self, rels: Rels, p: &Rc<Path>, merge: Option<Vec<Key>>, sort: Option<(usize, f64)>, rows: f64) -> Path {
        let (cost, disabled) = match (&merge, sort) {
            (Some(keys), Some((n, limit))) => self.sorted(p, keys, n, limit),
            _ => (p.cost, p.disabled),
        };
        let off = u32::from(merge.is_some() && !self.s.enable.gathermerge);
        let cost = self.conf.gather(cost, p.workers, merge.is_some(), rows);
        let keys = merge.clone().unwrap_or_default();
        Path { kind: Kind::Gather { input: p.clone(), rels, merge, sort: sort.map(|s| s.0) }, cost, disabled: disabled + off, keys, ..Path::new() }
    }

    /// A bitmap index scan by this index: `local` are the conditions that it
    /// was chosen for
    fn bits(&self, leaf: usize, c: &Choice, quals: &[Rc<Clause>], local: &[BExpr], rows: f64) -> Bits {
        let conds: Vec<&Rc<Clause>> = c.used.iter().map(|&u| &quals[u]).chain(&c.extra).collect();
        let ((_, cost), share, _) = self.search(leaf, c, &conds, &[], 0, self.loop_now.get());
        let mut quals: Vec<BExpr> = c.used.iter().chain(c.lossy.iter().filter(|u| !c.used.contains(u))).map(|&u| local[u].clone()).collect();
        // (by the columns of the index)
        quals.sort_by_key(|q| if c.method == crate::opclasscmds::BTREE { optimizer::btree_clause(q, &c.keys, &optimizer::is_steady).map_or(usize::MAX, |f| f.0) } else { 0 });
        let pred = c.rule.iter().filter(|p| !crate::predtest::implied_by(std::slice::from_ref(p), &quals.iter().collect::<Vec<_>>())).cloned().collect();
        let whole = cost + 0.1 * self.conf.cpu_operator * rows;
        let lossy = c.lossy.iter().filter(|u| !c.used.contains(u)).map(|&u| local[u].clone()).collect();
        let tree = Bitmap::Index(BitmapIndex { lossy, index: c.name.clone(), ranges: c.ranges.clone().unwrap_or_default(), conds: quals.clone(), pred, cost, whole, share });
        Bits { tree, quals, preds: c.rule.clone(), pages: c.size.pages, index: None }
    }

    /// create_bitmap_and_path(), create_bitmap_or_path()
    fn combined(&self, or: bool, parts: Vec<Bits>) -> Bits {
        if parts.len() == 1 {
            return parts.into_iter().next().expect("one");
        }
        let (mut cost, mut share) = (0.0, if or { 0.0 } else { 1.0 });
        for (k, p) in parts.iter().enumerate() {
            let (c, s) = p.tree.cost();
            cost += c;
            if or { share += s } else { share *= s }
            if k > 0 && (!or || !matches!(p.tree, Bitmap::Index(_))) {
                cost += 100.0 * self.conf.cpu_operator;
            }
        }
        let share = f64::min(share, 1.0);
        let mut all = Bits { tree: Bitmap::Or { parts: vec![], cost: 0.0, share: 0.0 }, quals: vec![], preds: vec![], pages: 0.0, index: None };
        let mut trees = Vec::new();
        for p in parts {
            trees.push(p.tree);
            all.quals.extend(p.quals);
            all.preds.extend(p.preds);
            all.pages += p.pages;
        }
        all.tree = if or { Bitmap::Or { parts: trees, cost, share } } else { Bitmap::And { parts: trees, cost, share } };
        all
    }

    /// choose_bitmap_and()
    fn choose_bits(&self, leaf: usize, all: Vec<Bits>, quals: Qual, rows: f64) -> Bits {
        // classify_index_clause_usage()
        let mut list: Vec<BExpr> = Vec::new();
        let mut paths: Vec<(Bits, BTreeSet<usize>)> = Vec::new();
        for p in all {
            let mut ids = BTreeSet::new();
            for q in p.quals.iter().chain(&p.preds) {
                ids.insert(list.iter().position(|x| x == q).unwrap_or_else(|| {
                    list.push(q.clone());
                    list.len() - 1
                }));
            }
            match paths.iter_mut().find(|x| x.1 == ids) {
                Some(old) if p.tree.cost().0 < old.0.tree.cost().0 => old.0 = p,
                Some(_) => {}
                None => paths.push((p, ids)),
            }
        }
        if paths.len() == 1 {
            return paths.remove(0).0;
        }
        paths.sort_by(|a, b| {
            let ((ac, a_s), (bc, bs)) = (a.0.tree.cost(), b.0.tree.cost());
            ac.total_cmp(&bc).then(a_s.total_cmp(&bs))
        });
        let info = &self.est.rels[leaf];
        let heap = |b: &Bits| {
            let (cost, share) = b.tree.cost();
            self.conf.bitmap_scan((info.tuples, info.pages), cost, b.pages, share, quals, self.loop_now.get(), rows).total
        };
        let mut best: Option<(f64, Bits)> = None;
        for (i, (first, ids)) in paths.iter().enumerate() {
            let (mut those, mut had) = (vec![first.clone()], ids.clone());
            let mut said: Vec<BExpr> = first.quals.iter().chain(&first.preds).cloned().collect();
            let mut now = first.clone();
            let mut cost = heap(&now);
            for (p, ids) in &paths[i + 1..] {
                if !had.is_disjoint(ids) || p.preds.iter().any(|q| crate::predtest::implied_by(std::slice::from_ref(q), &said.iter().collect::<Vec<_>>())) {
                    continue;
                }
                those.push(p.clone());
                let both = self.combined(false, those.clone());
                let new = heap(&both);
                if new < cost {
                    (cost, now) = (new, both);
                    said.extend(p.quals.iter().chain(&p.preds).cloned());
                    had.extend(ids);
                } else {
                    those.pop();
                }
            }
            if best.as_ref().is_none_or(|b| cost < b.0) {
                best = Some((cost, now));
            }
        }
        best.expect("a path").1
    }

    /// build_paths_for_OR(): the indexes that `args` can use, together with
    /// what else is known
    fn bits_for(&self, leaf: usize, args: &[&BExpr], others: &[BExpr], rows: f64) -> Vec<Bits> {
        let offset = self.leaves[leaf].offset;
        let scan = self.scans[leaf].as_ref().expect("a table");
        let local: Vec<BExpr> = args.iter().map(|a| (*a).clone()).chain(others.iter().filter(|o| !args.contains(o)).cloned()).collect();
        let quals: Vec<Rc<Clause>> = local
            .iter()
            .map(|q| {
                let expr = q.map_columns(&|c| c + offset);
                let node = self.node(&expr);
                Rc::new(Clause { cost: self.conf.expr(&node, &self.est, &|_, _| Qual::default()), node, expr, rels: bit(leaf), required: bit(leaf), sides: None, delayed: false, pushed: true, outer: 0 })
            })
            .collect();
        let known: Vec<&BExpr> = others.iter().collect();
        let mut out = Vec::new();
        for c in self.choices(scan.table, offset, &local, self.est.rels[leaf].tuples) {
            // (of use only if it needs something of `args`)
            let of_use = c.used.iter().any(|u| *u < args.len() && !narrowed(&local[*u])) || (!c.rule.is_empty() && !crate::predtest::implied_by(&c.rule, &known));
            if c.ranges.is_some() && of_use {
                out.push(self.bits(leaf, &c, &quals, &local, rows));
            }
        }
        out
    }

    /// generate_bitmap_or_paths()
    fn bits_of_or(&self, leaf: usize, clauses: &[BExpr], others: &[BExpr], rows: f64) -> Vec<Bits> {
        let all: Vec<BExpr> = clauses.iter().chain(others).cloned().collect();
        let quals = Qual::default();
        let mut out = Vec::new();
        for q in clauses {
            let BExpr::Or(..) = q else { continue };
            let (arms, grouped) = self.similar_arms(leaf, q);
            let rest: Vec<BExpr> = if grouped { all.iter().filter(|x| *x != q).cloned().collect() } else { vec![] };
            let mut parts: Option<Vec<Bits>> = Some(Vec::new());
            for arm in &arms {
                let Some(found) = &mut parts else { break };
                let made = match arm {
                    BExpr::And(..) => {
                        let args: Vec<BExpr> = conjuncts(arm).into_iter().cloned().collect();
                        let mut v = self.bits_for(leaf, &args.iter().collect::<Vec<_>>(), &all, rows);
                        v.extend(self.bits_of_or(leaf, &args, &all, rows));
                        v
                    }
                    // make_bitmap_paths_for_or_group(): as one list, or one
                    // after the other
                    BExpr::Or(..) => {
                        let one = |a: &BExpr| {
                            let v = self.bits_for(leaf, &[a], &rest, rows);
                            (!v.is_empty()).then(|| self.choose_bits(leaf, v, quals, rows))
                        };
                        let joint = one(arm);
                        let split: Option<Vec<Bits>> = if joint.is_some() && rest.is_empty() { None } else { optimizer::disjuncts(arm).into_iter().map(one).collect() };
                        let sum = |v: &[Bits]| v.iter().map(|b| b.tree.cost().0).sum::<f64>();
                        match (joint, split) {
                            (None, None) => parts = None,
                            (Some(j), None) => found.push(j),
                            (None, Some(s)) => found.extend(s),
                            (Some(j), Some(s)) => if j.tree.cost().0 < sum(&s) { found.push(j) } else { found.extend(s) },
                        }
                        continue;
                    }
                    a => self.bits_for(leaf, &[a], &all, rows),
                };
                if made.is_empty() {
                    parts = None;
                } else {
                    found.push(self.choose_bits(leaf, made, quals, rows));
                }
            }
            if let Some(parts) = parts.filter(|p| !p.is_empty()) {
                out.push(self.combined(true, parts));
            }
        }
        out
    }

    /// group_similar_or_args(): the arms of an OR, those that compare the same
    /// key by the same operator together; and are there any?
    fn similar_arms(&self, leaf: usize, q: &BExpr) -> (Vec<BExpr>, bool) {
        let scan = self.scans[leaf].as_ref().expect("a table");
        let arms = optimizer::disjuncts(q);
        let place = |a: &BExpr| scan.choices.iter().enumerate().find_map(|(n, c)| c.keys.iter().enumerate().find_map(|(k, key)| optimizer::key_condition(a, key).map(|(op, ..)| (n, k, op))));
        let mut out: Vec<(Option<(usize, usize, CmpOp)>, Vec<BExpr>)> = Vec::new();
        for a in arms {
            let at = if matches!(a, BExpr::Cmp { .. }) { place(a) } else { None };
            match out.iter_mut().find(|x| at.is_some() && x.0 == at) {
                Some(x) => x.1.push(a.clone()),
                None => out.push((at, vec![a.clone()])),
            }
        }
        let grouped = out.iter().any(|x| x.1.len() > 1);
        (out.into_iter().map(|x| x.1.into_iter().reduce(|a, b| BExpr::Or(Box::new(a), Box::new(b))).expect("an arm")).collect(), grouped)
    }

    /// The same without the conditions that indexes only check in part, but
    /// for those in an OR
    fn rechecked(b: &Bitmap) -> Vec<BExpr> {
        let lossy = b.lossy();
        Self::rechecks(b).into_iter().filter(|q| !lossy.contains(&q)).collect()
    }

    /// create_bitmap_subplan(): what is true of the rows of a bitmap
    fn rechecks(b: &Bitmap) -> Vec<BExpr> {
        match b {
            Bitmap::Index(i) => i.conds.iter().chain(&i.pred).cloned().collect(),
            Bitmap::And { parts, .. } => {
                let mut v: Vec<BExpr> = Vec::new();
                for q in parts.iter().flat_map(|p| Self::rechecks(p)) {
                    if !v.contains(&q) {
                        v.push(q);
                    }
                }
                v
            }
            Bitmap::Or { parts, .. } => {
                let mut arms = Vec::new();
                for p in parts {
                    let Some(q) = optimizer::and_all(Self::rechecks(p)) else { return vec![] };
                    arms.push(q);
                }
                arms.into_iter().reduce(|a, b| BExpr::Or(Box::new(a), Box::new(b))).into_iter().collect()
            }
        }
    }

    /// match_pathkeys_to_index(): the first keys of the order that is wanted
    /// that are distances from a column of the index
    fn near(&self, leaf: usize, c: &Choice) -> Vec<crate::gist::SearchExpr> {
        let offset = self.leaves[leaf].offset;
        let mut found = vec![];
        for k in &self.order {
            // (only ascending and with NULLs last)
            if k.desc || k.nulls_first {
                break;
            }
            let one = self.classes[k.class].members.iter().filter(|m| m.1 == bit(leaf)).find_map(|m| {
                let e = m.0.map_columns(&|c| c.wrapping_sub(offset));
                c.keys.iter().enumerate().find_map(|(column, key)| crate::gist::distance(c.method, &e, key).map(|(op, v)| crate::gist::SearchExpr { column, strategy: crate::gist::Strategy::Near(op), value: v.clone() }))
            });
            match one {
                Some(s) => found.push(s),
                None => break,
            }
        }
        found
    }

    /// btcostestimate() for conditions of the leaf (`own`) and of a join:
    /// the cost of the search, the share of the table that it finds, and
    /// the correlation of the index with the table
    fn search(&self, leaf: usize, c: &Choice, own: &[&Rc<Clause>], join: &[&Rc<Clause>], equal: usize, loops: f64) -> ((f64, f64), f64, f64) {
        let tuples = self.est.rels[leaf].tuples;
        let mut scans = 1.0;
        let mut arrays = false;
        for q in own {
            if let Node::ScalarArrayOpExpr { args, .. } = &q.node {
                arrays = true;
                scans *= args.get(1).map_or(1.0, |a| crate::selfuncs::array_length(a, None)).max(1.0);
            }
            if let BExpr::Or(..) = q.expr.bare() {
                arrays = true;
                scans *= optimizer::disjuncts(q.expr.bare()).len() as f64;
            }
        }
        let theirs: Vec<Node> = join.iter().map(|c| outer_params(&c.node, &self.est, leaf)).collect();
        // (add_predicate_to_index_quals())
        let share = self.est.with_params(&own.iter().map(|c| &c.node).chain(&c.pred).collect::<Vec<_>>(), &theirs.iter().collect::<Vec<_>>());
        let fixed = c.fixed.max(equal);
        let found = if c.unique && !arrays && (c.fixed == c.keys.len() || (!join.is_empty() && fixed >= c.keys.len())) {
            1.0
        } else {
            scans = f64::min(scans, (c.size.pages * 0.3333333).ceil()).max(1.0);
            (share * tuples / scans).round_ties_even()
        };
        if c.method == crate::opclasscmds::GIN {
            // gincost_opexpr() of each condition
            let offset = self.leaves[leaf].offset;
            let of = |q: &&Rc<Clause>, value: &dyn Fn(&BExpr) -> bool| {
                let e = q.expr.bare().map_columns(&|c| c.wrapping_sub(offset));
                let (k, (s, v, _)) = c.keys.iter().enumerate().find_map(|(k, key)| Some((k, crate::gin::clause(&e, key, value)?)))?;
                Some((k, crate::gin::counts(c.classes[k], s, if let BExpr::Const(d) = v { Some(d) } else { None })))
            };
            let all: Vec<_> = own.iter().filter_map(|q| of(q, &optimizer::is_steady)).chain(join.iter().filter_map(|q| of(q, &|_| true))).collect();
            let Some(keys) = crate::gin::sought(&all) else { return ((0.0, 0.0), 0.0, 0.0) };
            let per_row = c.keys.iter().zip(&c.classes).map(|(k, class)| class.keys_of(self.est.width(&self.node(&k.map_columns(&|c| c + offset))) as f64)).sum();
            let (startup, total) = self.conf.gin(tuples.min(c.size.tuples), per_row, keys, own.len() + join.len(), share, loops);
            return ((startup, total), share, 0.0);
        }
        if c.method == crate::brin::BRIN {
            // (the best correlation of the columns that the query looks at)
            let offset = self.leaves[leaf].offset;
            let used = |k: &BExpr| {
                own.iter().chain(join).any(|q| {
                    let e = q.expr.bare().map_columns(&|c| c.wrapping_sub(offset));
                    crate::gist::clause_of(c.method, &e, k, &|_| true).is_some() || optimizer::brin_list(&e, std::slice::from_ref(k)).is_some()
                })
            };
            let cor = c.keys.iter().filter(|k| used(k)).map(|k| self.est.correlation(&self.node(&k.map_columns(&|c| c + offset))).abs()).fold(0.0, f64::max);
            let (cost, share) = self.conf.brin(self.est.rels[leaf].pages, c.per_range, c.entry, share, cor, Qual::default(), loops);
            return (cost, share, cor);
        }
        if c.method != crate::opclasscmds::BTREE {
            let (startup, total) = self.conf.other_index(c.method, c.size, found, own.len() + join.len(), Qual::default(), loops);
            return ((startup, total), share, 0.0);
        }
        let (found, scans) = self.btree_found(leaf, c, own, join);
        let (startup, total, _) = self.conf.btree(c.size, found, scans, own.len() + join.len(), Qual::default(), loops);
        let first = self.node(&c.keys[0].map_columns(&|c| c + self.leaves[leaf].offset));
        let mut cor = self.est.correlation(&first);
        if c.keys.len() > 1 {
            cor *= 0.75;
        }
        ((startup, total), share, cor)
    }

    // ------------------------------------------------------------------
    // pathkeys.c
    // ------------------------------------------------------------------

    fn mergeable(&self, k: &Key, rels: Rels) -> bool {
        // right_merge_direction()
        let desc = self.order.iter().find(|o| o.class == k.class).is_some_and(|o| o.desc);
        if k.desc != desc {
            return false;
        }
        let c = &self.classes[k.class];
        if c.constant.is_none() && c.members.len() > 1 && c.members.iter().any(|m| m.1 & rels == 0) {
            return true;
        }
        self.clauses.iter().any(|c| c.required & rels != 0 && c.required & !rels != 0 && c.sides.is_some_and(|s| s.left_class == k.class || s.right_class == k.class))
    }

    /// truncate_useless_pathkeys()
    fn useful(&self, mut keys: Vec<Key>, rels: Rels) -> Vec<Key> {
        let merge = keys.iter().take_while(|k| self.mergeable(k, rels)).count();
        let order = common(&keys, &self.order).max(self.leading(&keys));
        keys.truncate(merge.max(order));
        keys
    }

    // ------------------------------------------------------------------
    // pathnode.c
    // ------------------------------------------------------------------

    /// add_path()
    fn add_path(&self, rel: &mut Rel, new: Path) {
        use Costs::*;
        let mut at = 0;
        let mut i = 0;
        while i < rel.paths.len() {
            let old = &rel.paths[i];
            let (mut remove, mut accept) = (false, true);
            let costs = compare(&new, old, 1.01, self.startup);
            if costs != Different {
                // compare_pathkeys()
                let (a, b) = (new.keys.starts_with(&old.keys), old.keys.starts_with(&new.keys));
                match (costs, a, b) {
                    (Equal, true, false) => remove = new.cost.rows <= old.cost.rows && new.safe >= old.safe,
                    (Equal, false, true) => accept = new.cost.rows < old.cost.rows || new.safe > old.safe,
                    (Equal, true, true) if new.safe != old.safe && self.parallel => {
                        if new.safe {
                            remove = new.cost.rows <= old.cost.rows;
                        } else {
                            accept = new.cost.rows < old.cost.rows;
                        }
                    }
                    (Equal, true, true) => {
                        if new.cost.rows < old.cost.rows || (new.cost.rows == old.cost.rows && compare(&new, old, 1.0000000001, self.startup) == Better1) {
                            remove = true;
                        } else {
                            accept = false;
                        }
                    }
                    (Better1, true, _) => remove = new.cost.rows <= old.cost.rows && new.safe >= old.safe,
                    (Better2, _, true) => accept = new.cost.rows < old.cost.rows || new.safe > old.safe,
                    _ => {}
                }
            }
            if !accept {
                return;
            }
            if remove {
                rel.paths.remove(i);
                continue;
            }
            if new.disabled > old.disabled || (new.disabled == old.disabled && new.cost.total >= old.cost.total) {
                at = i + 1;
            }
            i += 1;
        }
        rel.paths.insert(at.min(rel.paths.len()), Rc::new(new));
    }

    /// A path sorted by `order`, of which its rows have the first `n` keys:
    /// (cost, disabled nodes)
    fn sorted(&self, p: &Path, order: &[Key], n: usize, limit: f64) -> (Cost, u32) {
        if n == order.len() {
            return (p.cost, p.disabled);
        }
        if n == 0 {
            return (self.conf.sort(p.cost, limit), p.disabled + u32::from(!self.s.enable.sort));
        }
        let keys: Vec<Node> = order[..n].iter().map(|k| self.node(&self.classes[k.class].members[0].0)).collect();
        let groups = self.est.num_groups(&keys.iter().collect::<Vec<_>>(), p.cost.rows.max(2.0), &|_| 1.0);
        (self.conf.incremental_sort(p.cost, groups, limit), p.disabled)
    }

    /// count_common_leading_pathkeys_unordered(): the leading keys that the
    /// order has among those that can be in any order
    fn leading(&self, keys: &[Key]) -> usize {
        keys.iter().take_while(|k| self.order[..self.any].contains(k)).count()
    }

    /// How many of the keys need no sort (0 without incremental sorts,
    /// unless it is all of them)
    fn presorted(&self, have: &[Key], order: &[Key]) -> usize {
        let n = common(have, order);
        if n == order.len() || self.s.enable.incsort { n } else { 0 }
    }

    /// The path to run (get_cheapest_fractional_path(), after
    /// create_ordered_paths() or what groups the rows): (path, how many
    /// keys of the order its rows have, that order, disabled nodes)
    fn choose(&self, rel: &Rel, w: &Want, ordered: bool, safe: bool) -> (Rc<Path>, usize, Vec<usize>, u32) {
        let cheapest = rel.total.clone().expect("a path");
        // (no order is wanted, or all of it is the same)
        let mut best: Option<(Cost, u32, Rc<Path>, usize, Vec<usize>)> = None;
        let mut limit = w.limit;
        if limit >= 1.0 {
            limit = (limit / cheapest.cost.rows).min(1.0);
        }
        let bound = if w.limit >= 1.0 && !w.whole { w.limit } else { 0.0 };
        let value = |c: &Cost| if limit <= 0.0 || limit >= 1.0 { c.total } else { c.startup + limit * (c.total - c.startup) };
        let first = rel.paths.iter().filter(|p| Rc::ptr_eq(p, &cheapest)).chain(rel.paths.iter().filter(|p| !Rc::ptr_eq(p, &cheapest)));
        let plain: Vec<usize> = (0..self.order.len()).collect();
        // (add_path() to the relation of the sorted rows)
        if ordered && self.any == 0 {
            let mut all: Vec<(Path, Rc<Path>, usize)> = Vec::new();
            for p in &rel.paths {
                let n = self.presorted(&p.keys, &self.order);
                if n == 0 && !self.order.is_empty() && !Rc::ptr_eq(p, &cheapest) {
                    continue;
                }
                let (cost, disabled) = self.sorted(p, &self.order, n, bound);
                let new = Path { kind: Kind::Dummy(0), cost, disabled, keys: vec![], ..Path::new() };
                let mut accept = true;
                all.retain(|(old, ..)| {
                    let mut c = if accept { compare(&new, old, 1.01, self.startup) } else { Costs::Different };
                    if c == Costs::Equal {
                        c = if compare(&new, old, 1.0000000001, self.startup) == Costs::Better1 { Costs::Better1 } else { Costs::Better2 };
                    }
                    accept &= c != Costs::Better2;
                    c != Costs::Better1
                });
                if accept {
                    all.push((new, p.clone(), n));
                }
            }
            // create_ordered_paths(): the workers sort
            let first = rel.partial.first().filter(|_| safe && !self.order.is_empty() && self.order.iter().all(|k| self.sorts_early(k, rel.rels)));
            for p in first.iter().flat_map(|_| &rel.partial) {
                let n = self.presorted(&p.keys, &self.order);
                if n == self.order.len() || (n == 0 && !first.is_some_and(|f| Rc::ptr_eq(p, f))) {
                    continue;
                }
                let rows = self.conf.gathered(p.cost.rows, p.workers);
                let new = self.gather_path(rel.rels, p, Some(self.order.clone()), Some((n, bound)), rows);
                let worse = |old: &Path| match compare(&new, old, 1.01, self.startup) {
                    Costs::Better2 => true,
                    Costs::Equal => !matches!(compare(&new, old, 1.0000000001, self.startup), Costs::Better1),
                    _ => false,
                };
                if all.iter().any(|a| worse(&a.0)) {
                    continue;
                }
                all.retain(|a| !matches!(compare(&new, &a.0, 1.01, self.startup), Costs::Better1 | Costs::Equal));
                let (cost, disabled) = (new.cost, new.disabled);
                all.push((Path { cost, disabled, ..Path::new() }, Rc::new(new), self.order.len()));
            }
            let (new, p, n) = all.into_iter().min_by(|a, b| (a.0.disabled, value(&a.0.cost)).partial_cmp(&(b.0.disabled, value(&b.0.cost))).unwrap_or(std::cmp::Ordering::Equal)).expect("the cheapest one at least");
            return (p, n, plain, new.disabled);
        }
        for p in first {
            if !ordered {
                let better = best.as_ref().is_none_or(|(c, d, ..)| p.disabled < *d || (p.disabled == *d && value(&p.cost) < value(c)));
                if better {
                    best = Some((p.cost, p.disabled, p.clone(), 0, vec![]));
                }
                continue;
            }
            // get_useful_group_keys_orderings(),
            // get_useful_pathkeys_for_distinct()
            let mut orders = vec![plain.clone()];
            let n = self.leading(&p.keys);
            if n > 0 && (self.s.enable.incsort || n == self.any) {
                let lead: Vec<usize> = p.keys[..n].iter().filter_map(|k| self.order.iter().position(|o| o == k)).collect();
                let all: Vec<usize> = lead.iter().copied().chain(plain.iter().copied().filter(|k| !lead.contains(k))).collect();
                if all != plain {
                    orders.push(all);
                }
            }
            for order in orders {
                let keys: Vec<Key> = order.iter().map(|k| self.order[*k]).collect();
                let n = self.presorted(&p.keys, &keys);
                if n == 0 && !keys.is_empty() && !Rc::ptr_eq(p, &cheapest) {
                    continue;
                }
                let (cost, disabled) = self.sorted(p, &keys, n, bound);
                let better = best.as_ref().is_none_or(|(c, d, ..)| disabled < *d || (disabled == *d && value(&cost) < value(c)));
                if better {
                    best = Some((cost, disabled, p.clone(), n, order));
                }
            }
        }
        let (_, disabled, p, n, order) = best.expect("the cheapest one at least");
        (p, n, order, disabled)
    }

    // ------------------------------------------------------------------
    // joinrels.c
    // ------------------------------------------------------------------

    /// make_rel_from_joinlist()
    fn join_list(&mut self, list: &[Item], base: &[Rc<Rel>]) -> Rc<Rel> {
        let initial: Vec<Rc<Rel>> = list
            .iter()
            .map(|i| match i {
                Item::Rel(r) => base[*r].clone(),
                Item::List(l) => self.join_list(l, base),
            })
            .collect();
        if initial.len() == 1 {
            return initial[0].clone();
        }
        // standard_join_search()
        let n = initial.len();
        let mut levels: Vec<Vec<Rc<Rel>>> = vec![vec![], initial.clone()];
        for level in 2..=n {
            let mut found: Vec<Rel> = Vec::new();
            // join_search_one_level()
            for (k, old) in levels[level - 1].iter().enumerate() {
                let first = if level == 2 { k + 1 } else { 0 };
                let clauses = self.has_clauses(old.rels) || self.restricted(old.rels) || self.is_lateral(old.rels);
                for other in &initial[if clauses { first } else { 0 }..] {
                    if old.rels & other.rels == 0 && (!clauses || self.relevant(old.rels, other.rels) || self.order_forced(old.rels, other.rels, &initial)) {
                        self.join_rel(old, other, &mut found);
                    }
                }
            }
            for k in 2..=level / 2 {
                let other = level - k;
                for (x, old) in levels[k].iter().enumerate() {
                    if !self.has_clauses(old.rels) && !self.restricted(old.rels) && !self.is_lateral(old.rels) {
                        continue;
                    }
                    let first = if k == other { x + 1 } else { 0 };
                    for new in &levels[other][first..] {
                        if old.rels & new.rels == 0 && (self.relevant(old.rels, new.rels) || self.order_forced(old.rels, new.rels, &initial)) {
                            self.join_rel(old, new, &mut found);
                        }
                    }
                }
            }
            if found.is_empty() {
                for old in &levels[level - 1] {
                    for other in initial.iter().filter(|o| old.rels & o.rels == 0) {
                        self.join_rel(old, other, &mut found);
                    }
                }
            }
            let rels = found
                .into_iter()
                .map(|mut r| {
                    self.append_paths(&mut r);
                    if r.rels != self.all && !r.is_dummy() {
                        self.gathers(&mut r);
                    }
                    set_cheapest(&mut r);
                    // (above all of them the aggregation is no partial one)
                    if r.rels != self.all {
                        self.group_paths(&mut r);
                    } else if let Some(mut g) = r.grouped.take().and_then(Rc::into_inner)
                        && !g.paths.is_empty()
                    {
                        set_cheapest(&mut g);
                        r.grouped = Some(Rc::new(g));
                    }
                    Rc::new(r)
                })
                .collect();
            levels.push(rels);
        }
        levels[n].first().cloned().unwrap_or_else(|| {
            self.lost = true;
            initial[0].clone()
        })
    }

    /// Does it need the rows of others, or they its?
    fn is_lateral(&self, r: Rels) -> bool {
        self.lateral.iter().enumerate().any(|(i, l)| if r & bit(i) != 0 { l & !r != 0 } else { l & r != 0 })
    }

    /// The relations of `b` whose rows `a` needs
    fn needs(&self, a: Rels, b: Rels) -> Rels {
        self.lateral_of(a) & b
    }

    /// joininfo or has_eclass_joins
    fn has_clauses(&self, r: Rels) -> bool {
        self.clauses.iter().any(|c| c.required & r != 0 && c.required & !r != 0)
            || self.classes.iter().any(|c| c.merged.is_none() && c.members.len() > 1 && c.members.iter().any(|m| m.1 & r != 0) && c.members.iter().any(|m| m.1 & r == 0))
    }

    /// have_relevant_joinclause()
    fn relevant(&self, a: Rels, b: Rels) -> bool {
        self.clauses.iter().any(|c| c.required & a != 0 && c.required & b != 0)
            || self.classes.iter().any(|c| c.merged.is_none() && c.members.len() > 1 && c.members.iter().any(|m| m.1 & a != 0) && c.members.iter().any(|m| m.1 & b != 0))
    }

    /// has_join_restriction()
    fn restricted(&self, r: Rels) -> bool {
        self.specials.iter().filter(|s| !s.full).any(|s| (s.min_left | s.min_right) & !r != 0 && (s.min_left | s.min_right) & r != 0)
    }

    /// have_join_order_restriction()
    fn order_forced(&self, a: Rels, b: Rels, initial: &[Rc<Rel>]) -> bool {
        if self.needs(a, b) | self.needs(b, a) != 0 {
            return true;
        }
        let within = |x: Rels, y: Rels| x & !y == 0;
        let forced = self.specials.iter().filter(|s| !s.full).any(|s| {
            (within(s.min_left, a) && within(s.min_right, b)) || (within(s.min_left, b) && within(s.min_right, a)) || (s.min_right & a != 0 && s.min_right & b != 0) || (s.min_left & a != 0 && s.min_left & b != 0)
        });
        // has_legal_joinclause()
        let other = |r: Rels| initial.iter().any(|x| x.rels & r == 0 && self.relevant(r, x.rels) && self.legal(r, x.rels).is_some());
        forced && !other(a) && !other(b)
    }

    /// join_is_legal(): the outer join that this is (None inside: an inner
    /// join), and is its left side the second one?
    fn legal(&self, a: Rels, b: Rels) -> Option<Option<(usize, bool)>> {
        let semi = |s: &Special| s.kind == JoinType::Semi;
        let both = a | b;
        let within = |x: Rels, y: Rels| x & !y == 0;
        let mut found = None;
        let mut must_be_left = false;
        for (i, s) in self.specials.iter().enumerate() {
            if s.min_right & both == 0 || within(both, s.min_right) {
                continue;
            }
            let sides = s.min_left | s.min_right;
            if within(sides, a) || within(sides, b) {
                continue;
            }
            // (joined already with the duplicates left out)
            if semi(s) && ((within(s.syn_right, a) && s.syn_right != a) || (within(s.syn_right, b) && s.syn_right != b)) {
                continue;
            }
            if within(s.min_left, a) && within(s.min_right, b) {
                if found.is_some() {
                    return None;
                }
                found = Some((i, false));
            } else if within(s.min_left, b) && within(s.min_right, a) {
                if found.is_some() {
                    return None;
                }
                found = Some((i, true));
            } else if semi(s) && s.unique.is_some() && (s.syn_right == b || s.syn_right == a) {
                if found.is_some() {
                    return None;
                }
                found = Some((i, s.syn_right == a));
            } else {
                if a & s.min_right != 0 && b & s.min_right != 0 {
                    continue;
                }
                if s.kind != JoinType::Left || both & s.min_left != 0 {
                    return None;
                }
                must_be_left = true;
            }
        }
        if must_be_left && !found.is_some_and(|(i, _)| self.specials[i].kind == JoinType::Left && self.specials[i].lhs_strict) {
            return None;
        }
        if self.is_lateral(a) || self.is_lateral(b) {
            // the side whose rows are needed is the outer one
            let (from_b, from_a) = (self.needs(a, b) != 0, self.needs(b, a) != 0);
            if from_a && from_b {
                return None;
            }
            if let (true, Some((i, back))) = (from_a || from_b, found)
                && (self.specials[i].full || back != from_b || !within(self.specials[i].min_left, if back { b } else { a }))
            {
                return None;
            }
            // and it has to stay possible to get what is missing: not from
            // the other side of an outer join that is not there yet
            let mut far = both;
            let mut more = true;
            while std::mem::take(&mut more) {
                for s in self.specials.iter().filter(|s| !s.full) {
                    if s.min_left & far != 0 && !within(s.min_right, far) {
                        far |= s.min_right;
                        more = true;
                    }
                }
            }
            if far & self.lateral_of(both) != 0 {
                return None;
            }
        }
        Some(found)
    }

    /// make_join_rel()
    fn join_rel(&mut self, a: &Rc<Rel>, b: &Rc<Rel>, found: &mut Vec<Rel>) {
        let Some(kind) = self.legal(a.rels, b.rels) else { return };
        let (a, b) = if kind.is_some_and(|k| k.1) { (b, a) } else { (a, b) };
        let empty = |r: &Rc<Rel>| if self.dummies.contains(&r.rels) && !r.is_dummy() { Rc::new(Rel::dummy(r.rels)) } else { r.clone() };
        let (a, b) = (&empty(a), empty(b));
        let join = match kind {
            None => JoinType::Inner,
            Some((i, _)) => self.specials[i].kind,
        };
        let clauses = Rc::new(self.join_clauses(a.rels, b.rels));
        let both = a.rels | b.rels;
        let at = match found.iter().position(|r| r.rels == both) {
            Some(i) => i,
            None => {
                let new = self.new_join(a, &b, join, &clauses);
                found.push(new);
                found.len() - 1
            }
        };
        let mut rel = std::mem::replace(&mut found[at], Rel { rels: 0, rows: 0.0, paths: vec![], total: None, startup: None, parts: None, lateral: 0, grouped: None, info: None, partial: vec![], safe: false, parallel_only: false });
        self.populate(&mut rel, a, &b, kind, join, &clauses);
        self.group_join(&mut rel, a, &b, kind, join, &clauses);
        found[at] = rel;
    }

    /// build_join_rel()
    fn new_join(&mut self, a: &Rel, b: &Rel, join: JoinType, clauses: &[Rc<Clause>]) -> Rel {
        let both = a.rels | b.rels;
        let rows = self.join_size(join, a, b, clauses);
        // build_joinrel_tlist()
        if !self.tlists.contains_key(&both) {
            let of = |r: Rels| self.tlists.get(&r).cloned().unwrap_or_default();
            let list = of(a.rels).into_iter().chain(of(b.rels)).filter(|c| self.needed[*c] & !both != 0).collect();
            self.tlists.insert(both, list);
        }
        let parts = if a.lateral | b.lateral == 0 { self.joined_parts(a, b, join, clauses) } else { None };
        let safe = a.safe && b.safe && clauses.iter().all(|c| crate::parallel::is_safe(&c.expr));
        Rel { rels: both, rows, paths: vec![], total: None, startup: None, parts, lateral: self.lateral_of(both), grouped: None, info: None, partial: vec![], safe, parallel_only: false }
    }

    /// populate_joinrel_with_paths()
    fn populate(&mut self, rel: &mut Rel, a: &Rc<Rel>, b: &Rc<Rel>, kind: Option<(usize, bool)>, join: JoinType, clauses: &Rc<Vec<Rc<Clause>>>) {
        let both = rel.rels;
        let mut b = b.clone();
        if rel.is_dummy() {
            return;
        }
        // what has no rows
        // (restriction_is_constant_false())
        let never = |pushed: bool| clauses.iter().any(|c| (!pushed || c.pushed) && matches!(c.expr.bare(), BExpr::Const(Datum::Null | Datum::Bool(false))));
        let none = match join {
            JoinType::Inner | JoinType::Semi => a.is_dummy() || b.is_dummy() || never(false),
            JoinType::Full => (a.is_dummy() && b.is_dummy()) || never(true),
            _ => a.is_dummy() || never(true),
        };
        if none {
            *rel = Rel::dummy(both);
            return;
        }
        if matches!(join, JoinType::Left | JoinType::Anti) && never(false) && kind.is_some_and(|(i, _)| within(b.rels, self.specials[i].syn_right)) && !b.is_dummy() {
            self.dummies.insert(b.rels);
            b = Rc::new(Rel::dummy(b.rels));
        }
        let b = &b;
        let back = match join {
            JoinType::Left => JoinType::Right,
            JoinType::Semi => JoinType::RightSemi,
            JoinType::Anti => JoinType::RightAnti,
            j => j,
        };
        if join == JoinType::Semi {
            let s = self.specials[kind.expect("a semi-join").0].clone();
            let inside = (b.rels, b.rows);
            if within(s.min_left, a.rels) && within(s.min_right, b.rels) {
                self.join_paths(rel, a, b, join, Some(inside), None, clauses);
                self.join_paths(rel, b, a, back, Some(inside), None, clauses);
            }
            // JOIN_UNIQUE_INNER, JOIN_UNIQUE_OUTER
            if s.syn_right == b.rels
                && let Some(keys) = &s.unique
            {
                let u = self.unique_rel(b, keys);
                self.join_paths(rel, a, &u, JoinType::Inner, Some(inside), Some(within(s.min_left, a.rels)), clauses);
                self.join_paths(rel, &u, a, JoinType::Inner, Some(inside), None, clauses);
            }
        } else {
            let inside = (join == JoinType::Anti).then_some((b.rels, b.rows));
            self.join_paths(rel, a, b, join, inside, None, clauses);
            self.join_paths(rel, b, a, back, inside, None, clauses);
        }
        if rel.paths.is_empty() && (self.needs(a.rels, b.rels) | self.needs(b.rels, a.rels)) != 0 {
            self.lost = true;
            *rel = Rel::dummy(both);
            return;
        }
        if rel.paths.is_empty() {
            // (PostgreSQL has no way to run it)
            let (Some(o), Some(i)) = (a.total.clone(), b.total.clone()) else { unreachable!("a path") };
            let cost = self.conf.nest_loop(o.cost, i.cost, (i.cost.startup, i.cost.total), self.qual_cost(clauses.iter()), None, false, rel.rows);
            self.add_path(rel, Path { cost, disabled: o.disabled + i.disabled, keys: vec![], kind: Kind::Join(Box::new(JoinPath { join, outer: o, inner: i, clauses: clauses.clone(), unique: false, how: How::Loop { keep: true } })), ..Path::new() });
        }
        self.try_parts(rel, a, b, kind, join);
    }

    /// create_unique_paths(): a relation without its duplicates
    fn unique_rel(&mut self, r: &Rc<Rel>, keys: &[usize]) -> Rc<Rel> {
        if let Some(u) = self.uniques.get(&r.rels) {
            return u.clone();
        }
        let input = r.total.clone().expect("a path");
        let columns: Vec<usize> = keys.iter().copied().chain((0..self.needed.len()).filter(|c| !keys.contains(c) && r.rels & bit(leaf_of(&self.leaves, *c)) != 0 && self.needed[*c] & !r.rels != 0)).collect();
        let nodes: Vec<Node> = keys.iter().map(|c| self.node(&BExpr::Column(*c))).collect();
        let rows = self.est.num_groups(&nodes.iter().collect::<Vec<_>>(), input.cost.rows, &|_| 1.0);
        let order: Vec<Key> = keys.iter().map(|c| Key { class: self.class_of(&BExpr::Column(*c)), desc: false, nulls_first: false }).fold(vec![], |mut v: Vec<Key>, k| {
            if !v.iter().any(|x| x.class == k.class) {
                v.push(k);
            }
            v
        });
        let mut u = Rel { rels: r.rels, rows, paths: vec![], total: None, startup: None, parts: None, lateral: r.lateral, grouped: None, info: None, partial: vec![], safe: r.safe, parallel_only: false };
        for p in &r.paths {
            let n = self.presorted(&p.keys, &order);
            if n == 0 && !Rc::ptr_eq(p, &input) {
                continue;
            }
            let (c, disabled) = self.sorted(p, &order, n, 0.0);
            let cost = Cost { total: c.total + self.conf.cpu_operator * c.rows * keys.len() as f64, rows, ..c };
            let sort = if n == order.len() { vec![] } else { order.clone() };
            let kind = Kind::Unique { input: p.clone(), keys: keys.len(), columns: columns.clone(), sort: Some((sort, n)) };
            self.add_path(&mut u, Path { kind, cost, disabled, keys: order.clone(), safe: p.safe, ..Path::new() });
        }
        if self.s.enable.hashagg {
            let none = Qual::default();
            let cost = Cost { width: input.cost.width, ..self.conf.agg('h', input.cost, keys.len(), rows, none, none, 0, 0.0) };
            let kind = Kind::Unique { input: input.clone(), keys: keys.len(), columns, sort: None };
            self.add_path(&mut u, Path { kind, cost, disabled: input.disabled, safe: input.safe, ..Path::new() });
        }
        set_cheapest(&mut u);
        let u = Rc::new(u);
        self.uniques.insert(r.rels, u.clone());
        u
    }

    fn set(&self, r: Rels) -> BTreeSet<usize> {
        (0..self.leaves.len()).filter(|i| r & bit(*i) != 0).collect()
    }

    fn join_size(&self, join: JoinType, a: &Rel, b: &Rel, clauses: &[Rc<Clause>]) -> f64 {
        let own = |c: &&Rc<Clause>| !outer_kind(join) || !c.pushed;
        let on: Vec<&Node> = clauses.iter().filter(own).map(|c| &c.node).collect();
        let pushed: Vec<Node> = clauses.iter().filter(|c| !own(c)).map(|c| c.node.clone()).collect();
        let name = match join {
            JoinType::Inner => "Inner",
            JoinType::Left => "Left",
            JoinType::Right => "Right",
            JoinType::Full => "Full",
            JoinType::Semi | JoinType::RightSemi => "Semi",
            JoinType::Anti | JoinType::RightAnti => "Anti",
        };
        let rows = self.est.join_rows(&self.tables, name, a.rows, b.rows, &self.set(a.rels), &self.set(b.rels), &on, &pushed);
        if join != JoinType::Inner || self.again.is_empty() {
            return rows;
        }
        let more: f64 = clauses.iter().filter_map(|c| self.again.get(&(Rc::as_ptr(c) as usize))).map(|s| 1.0 / s.max(1e-9)).product();
        clamp_row_est((rows * more).min(a.rows * b.rows))
    }

    // ------------------------------------------------------------------
    // joinpath.c
    // ------------------------------------------------------------------

    /// innerrel_is_unique()
    fn inner_unique(&self, inner: Rels, clauses: &[Rc<Clause>]) -> bool {
        if inner.count_ones() != 1 {
            return false;
        }
        let i = inner.trailing_zeros() as usize;
        let mut equal = Vec::new();
        let mut unique = false;
        let mut side = |e: &BExpr| {
            if let BExpr::Column(c) = key_core(e) {
                unique |= self.est.cols.get(c).is_some_and(|c| c.rel == i && c.unique);
                equal.push(*c);
            }
        };
        for c in clauses {
            if let (Some(s), BExpr::Cmp { left, right, .. }) = (c.sides, &c.expr) {
                side(if s.left & inner != 0 { left } else { right });
            }
        }
        let offset = self.leaves[i].offset;
        if let Some(t) = &self.scans[i] {
            for q in &t.quals {
                if let BExpr::Cmp { op: CmpOp::Eq, left, right } = &q.expr {
                    if is_const(right) {
                        side(left);
                    } else if is_const(left) {
                        side(right);
                    }
                }
            }
            let covers = |c: &[usize]| !c.is_empty() && c.iter().all(|c| equal.contains(&(offset + c)));
            unique |= covers(t.table.pk_columns().unwrap_or(&[])) || t.table.indexes.iter().any(|x| x.unique && x.plain() && covers(&x.columns));
        }
        unique || distinct_columns(&self.leaves[i].plan).is_some_and(|c| c.iter().all(|c| equal.contains(&(offset + c))))
    }

    /// add_paths_to_joinrel()
    /// (`inside`: the right side of a semi-join or anti-join, and its rows;
    /// `once`: is it known that the inner side has one match at most?)
    #[allow(clippy::too_many_arguments)]
    fn join_paths(&mut self, rel: &mut Rel, outer: &Rc<Rel>, inner: &Rc<Rel>, join: JoinType, inside: Option<(Rels, f64)>, once: Option<bool>, clauses: &Rc<Vec<Rc<Clause>>>) {
        self.join_paths_of(rel, outer, inner, join, inside, once, clauses, false);
        if rel.safe && rel.lateral == 0 && !outer.partial.is_empty() {
            // partial paths of the outer side, with what a worker can run of
            // the inner one
            let of = |r: &Rel, paths: Vec<Rc<Path>>| {
                let mut new = Rel { rels: r.rels, rows: r.rows, paths, total: None, startup: None, parts: None, lateral: 0, grouped: None, info: None, partial: r.partial.clone(), safe: true, parallel_only: false };
                set_cheapest(&mut new);
                new
            };
            let first = outer.partial[0].clone();
            let o = Rel { total: Some(first.clone()), startup: Some(first), ..of(outer, outer.partial.clone()) };
            let mut i = of(inner, inner.paths.iter().filter(|p| p.safe).cloned().collect());
            // (consider_parallel_nestloop() takes the cheapest one or none)
            i.parallel_only = inner.total.as_ref().is_some_and(|t| !t.safe);
            self.join_paths_of(rel, &Rc::new(o), &Rc::new(i), join, inside, once, clauses, true);
        }
    }

    /// (`partial`: for partial paths, of which each process joins a part of
    /// the outer side)
    #[allow(clippy::too_many_arguments)]
    fn join_paths_of(&mut self, rel: &mut Rel, outer: &Rc<Rel>, inner: &Rc<Rel>, join: JoinType, inside: Option<(Rels, f64)>, once: Option<bool>, clauses: &Rc<Vec<Rc<Clause>>>, partial: bool) {
        // they would make false rows without a match
        let wrong = partial && matches!(join, JoinType::Full | JoinType::Right | JoinType::RightAnti);
        if partial && join == JoinType::RightSemi && !self.s.enable.mergejoin {
            return;
        }
        let whole = rel.rows;
        let conf = self.conf.clone();
        let rows = move |o: &Path| conf.part(whole, o.workers);
        let safe = rel.safe;
        let width = self.width(rel.rels);
        let on: Vec<Rc<Clause>> = clauses.iter().filter(|c| !outer_kind(join) || !c.pushed).cloned().collect();
        let unique = match join {
            JoinType::Full => false,
            JoinType::Semi | JoinType::Anti => true,
            _ => once.unwrap_or_else(|| self.inner_unique(inner.rels, &on)),
        };
        let matched = unique.then(|| {
            let set = inside.map(|(r, n)| (self.set(r), n));
            self.est.semi_factors(&on.iter().map(|c| &c.node).collect::<Vec<_>>(), set.as_ref().map(|(r, n)| (r, *n)), inner.rows)
        });
        let all = self.qual_cost(clauses.iter());
        let sided: Vec<Rc<Clause>> = on.iter().filter(|c| c.sides.is_some_and(|s| (within(s.left, outer.rels) && within(s.right, inner.rels)) || (within(s.right, outer.rels) && within(s.left, inner.rels)))).cloned().collect();
        let make = |how: How, cost: Cost, disabled: u32, keys: Vec<Key>, o: &Rc<Path>, i: &Rc<Path>| Path {
            kind: Kind::Join(Box::new(JoinPath { join, outer: o.clone(), inner: i.clone(), clauses: clauses.clone(), unique: unique && !matches!(join, JoinType::Semi | JoinType::Anti), how })),
            cost: Cost { width, ..cost },
            disabled,
            keys,
            workers: o.workers,
            aware: false,
            safe: safe && o.safe && i.safe,
        };
        let (Some(ot), Some(it)) = (outer.total.clone(), inner.total.clone()) else { return };
        let mut new: Vec<Path> = Vec::new();
        if outer.lateral & inner.rels != 0 {
            return;
        }
        // the inner side reads the rows of the outer one
        if inner.lateral & outer.rels != 0 {
            if !matches!(join, JoinType::Inner | JoinType::Left | JoinType::Semi | JoinType::Anti) {
                return;
            }
            let memo = if self.s.enable.memoize && self.s.enable.nestloop && outer.rows >= 2.0 && !matches!(join, JoinType::Semi | JoinType::Anti) && inner.rels.count_ones() == 1 {
                self.lateral_keys(inner.rels.trailing_zeros() as usize, clauses, unique)
            } else {
                None
            };
            let off = u32::from(!self.s.enable.nestloop);
            for o in &outer.paths {
                let keys = self.useful(o.keys.clone(), rel.rels);
                let hashed = matches!(&it.kind, Kind::Join(j) if matches!(j.how, How::Hash)) || matches!(&it.kind, Kind::Whole(l) if matches!(bare(&self.leaves[*l].plan), Plan::FunctionScan { .. }));
                let again = if hashed { (0.0, it.cost.total - it.cost.startup) } else { (it.cost.startup, it.cost.total) };
                let cost = self.conf.nest_loop(o.cost, it.cost, again, all, matched, false, rows(o));
                new.push(make(How::Lateral { memo: None }, cost, o.disabled + it.disabled + off, keys.clone(), o, &it));
                if let Some(m) = &memo {
                    let (memo, cost, again) = self.memoized(inner.rels.trailing_zeros() as usize, it.cost, o, Some(m));
                    let cost = self.conf.nest_loop(o.cost, cost, again, all, matched, false, rows(o));
                    new.push(make(How::Lateral { memo }, cost, o.disabled + it.disabled + off, keys, o, &it));
                }
            }
            for p in new {
                self.add_path(rel, p);
            }
            return;
        }
        // select_mergejoin_clauses()
        let merge = !wrong && join != JoinType::RightSemi && (!matches!(join, JoinType::Right | JoinType::Full | JoinType::RightAnti) || sided.len() == on.len());
        let try_merge = |this: &Self, new: &mut Vec<Path>, o: &Rc<Path>, i: &Rc<Path>, keys: Vec<Key>, cl: Vec<Rc<Clause>>, order: Vec<Key>, os: Vec<Key>, is: Vec<Key>| {
            let os = if o.keys.starts_with(&os) { vec![] } else { os };
            let is = if i.keys.starts_with(&is) { vec![] } else { is };
            // (only the outer side is sorted incrementally)
            let presorted = this.presorted(&o.keys, &os);
            let (oc, od) = this.sorted(o, &os, presorted, 0.0);
            let (ic, id) = if is.is_empty() { (i.cost, i.disabled) } else { this.sorted(i, &is, 0, 0.0) };
            let sel = match (&cl.first(), join) {
                (Some(c), j) if j != JoinType::Full => {
                    let left = within(c.sides.expect("a mergeable clause").left, outer.rels);
                    this.est.merge_range(&c.node, left, order.first().is_some_and(|k| k.desc), matches!(j, JoinType::Left | JoinType::Anti), matches!(j, JoinType::Right | JoinType::RightAnti))
                }
                _ => [0.0, 1.0, 0.0, 1.0],
            };
            let mq = this.qual_cost(cl.iter());
            let rest = Qual { startup: all.startup - mq.startup, per_tuple: all.per_tuple - mq.per_tuple };
            let pairs = clamp_row_est(cl.iter().map(|c| this.est.clause(&c.node, Some(JoinSel::Inner))).product::<f64>() * o.cost.rows * i.cost.rows);
            let once = matched.is_some() && cl.len() == clauses.len();
            let marks = !is.is_empty() || matches!(i.kind, Kind::Index { order: ScanOrder::Forward | ScanOrder::Backward, .. });
            let (cost, keep) = this.conf.merge_join(oc, ic, sel, mq, rest, pairs, once, marks, !is.is_empty(), this.s.enable.material, None, rows(o));
            let disabled = od + id + u32::from(!this.s.enable.mergejoin);
            new.push(make(How::Merge { clauses: cl, outer_sort: os, presorted, inner_sort: is, keys: order, keep }, cost, disabled, keys, o, i));
        };
        let outer_class = |c: &Clause| {
            let s = c.sides.expect("a mergeable clause");
            if within(s.left, outer.rels) { (s.left_class, s.right_class) } else { (s.right_class, s.left_class) }
        };
        // build_join_pathkeys()
        let kept = |this: &Self, keys: &[Key]| if matches!(join, JoinType::Right | JoinType::Full | JoinType::RightSemi | JoinType::RightAnti) { vec![] } else { this.useful(keys.to_vec(), rel.rels) };
        // find_mergeclauses_for_outer_pathkeys(), and the inner keys
        let clauses_for = |keys: &[Key]| {
            let (mut cl, mut ik, mut used): (Vec<Rc<Clause>>, Vec<Key>, Vec<Key>) = Default::default();
            for k in keys {
                let mut any = false;
                for c in &sided {
                    let (o, i) = outer_class(c);
                    if o == k.class {
                        any = true;
                        cl.push(c.clone());
                        if !ik.iter().any(|x| x.class == i) {
                            ik.push(Key { class: i, ..*k });
                        }
                    }
                }
                if !any {
                    break;
                }
                used.push(*k);
            }
            (cl, ik, used)
        };
        // sort_inner_and_outer()
        if merge && !sided.is_empty() {
            let keys = self.merge_keys(&sided, &outer_class, rel.rels);
            for i in 0..keys.len() {
                let mut ok = keys.clone();
                let front = ok.remove(i);
                ok.insert(0, front);
                let (cl, ik, used) = clauses_for(&ok);
                let out = kept(self, &ok);
                try_merge(self, &mut new, &ot, &it, out, cl, used, ok, ik);
            }
        }
        // match_unsorted_outer()
        let loops = matches!(join, JoinType::Inner | JoinType::Left | JoinType::Semi | JoinType::Anti);
        // (one without its duplicates is not looked up)
        let whole = !inner.paths.iter().any(|p| matches!(p.kind, Kind::Unique { .. }));
        let mut lookups = if loops && whole { self.lookups(inner.rels, outer.rels, &on) } else { vec![] };
        let mut spreads = if loops && whole { self.spreads(inner.rels, outer.rels, &on, None) } else { vec![] };
        if loops && whole {
            for (class, own, others) in self.other_members(inner.rels, outer.rels) {
                for m in others {
                    let c = self.derived(class, own, m);
                    if on.iter().any(|q| Rc::ptr_eq(q, &c)) {
                        continue;
                    }
                    // (the join still checks the clause that it stands for)
                    let mut with: Vec<Rc<Clause>> = on.iter().filter(|q| !q.sides.is_some_and(|s| s.left_class == class && s.right_class == class)).cloned().collect();
                    with.push(c.clone());
                    spreads.extend(self.spreads(inner.rels, outer.rels, &with, Some(&c)));
                    lookups.extend(self.lookups(inner.rels, outer.rels, &with).into_iter().filter(|l| l.used.iter().any(|u| Rc::ptr_eq(u, &c))));
                }
            }
        }
        let bitmap = if loops && whole { self.bit_look(inner.rels, outer.rels, &on, inner.rows) } else { None };
        if merge || loops {
            for o in &outer.paths {
                let keys = kept(self, &o.keys);
                if loops {
                    let kind = |k: &Kind| matches!(k, Kind::Join(j) if matches!(j.how, How::Hash));
                    let again = if kind(&it.kind) { (0.0, it.cost.total - it.cost.startup) } else { (it.cost.startup, it.cost.total) };
                    let again = match &it.kind {
                        Kind::Whole(l) if matches!(bare(&self.leaves[*l].plan), Plan::FunctionScan { .. }) => (0.0, it.cost.total - it.cost.startup),
                        _ => again,
                    };
                    let off = u32::from(!self.s.enable.nestloop);
                    if !inner.parallel_only {
                        let cost = self.conf.nest_loop(o.cost, it.cost, again, all, matched, false, rows(o));
                        new.push(make(How::Loop { keep: false }, cost, o.disabled + it.disabled + off, keys.clone(), o, &it));
                    }
                    // (with the first match all is done: a scan that starts
                    // early can win, though it would take longer)
                    let ways: &[Option<bool>] = if matches!(join, JoinType::Semi | JoinType::Anti) { &[Some(false), Some(true)] } else { &[None] };
                    for (l, way) in lookups.iter().flat_map(|l| ways.iter().map(move |w| (l, *w))) {
                        let p = self.lookup_path(l, inner, o, clauses, matched, rows(o), way, None);
                        new.push(make(p.0, p.1, o.disabled + p.2 + off, keys.clone(), o, &it));
                        // get_memoize_path()
                        if way.is_none()
                            && self.s.enable.memoize
                            && self.s.enable.nestloop
                            && outer.rows >= 2.0
                            && let Some(m) = self.memo_keys(l.leaf, &l.all, clauses, unique)
                        {
                            let p = self.lookup_path(l, inner, o, clauses, matched, rows(o), way, Some(&m));
                            new.push(make(p.0, p.1, o.disabled + p.2 + off, keys.clone(), o, &it));
                        }
                    }
                    for l in &spreads {
                        for m in [false, true] {
                            // (a scan that stops at the first match gives no full entry)
                            let memo = if m && !matches!(join, JoinType::Semi | JoinType::Anti) && self.s.enable.memoize && self.s.enable.nestloop && outer.rows >= 2.0 { self.memo_keys(l.leaf, &l.all, clauses, unique) } else { None };
                            if m && memo.is_none() {
                                continue;
                            }
                            let (memo, inner, again) = self.memoized(l.leaf, l.cost, o, memo.as_ref());
                            let left = self.qual_cost(clauses.iter().filter(|q| !l.all.iter().any(|a| Rc::ptr_eq(a, q))));
                            let cost = self.conf.nest_loop(o.cost, inner, again, left, matched, false, rows(o));
                            new.push(make(How::Spread { spread: l.clone(), memo }, cost, o.disabled + l.disabled + off, keys.clone(), o, &it));
                        }
                    }
                    if let Some(l) = &bitmap {
                        for m in [false, true] {
                            let memo = if m && !matches!(join, JoinType::Semi | JoinType::Anti) && self.s.enable.memoize && self.s.enable.nestloop && outer.rows >= 2.0 { self.memo_keys(l.leaf, &l.all, clauses, unique) } else { None };
                            if m && memo.is_none() {
                                continue;
                            }
                            let (memo, inner, again) = self.memoized(l.leaf, l.cost, o, memo.as_ref());
                            let left = self.qual_cost(clauses.iter().filter(|q| !l.all.iter().any(|a| Rc::ptr_eq(a, q))));
                            let cost = self.conf.nest_loop(o.cost, inner, again, left, matched, false, rows(o));
                            new.push(make(How::Bitmap { look: l.clone(), memo }, cost, o.disabled + off, keys.clone(), o, &it));
                        }
                    }
                    // ExecMaterializesOutput()
                    let kept_already = matches!(&it.kind, Kind::Whole(l) if matches!(bare(&self.leaves[*l].plan), Plan::FunctionScan { .. } | Plan::WorkTableScan { .. }) || with_query(&self.leaves[*l].plan));
                    if self.s.enable.material && !kept_already && !inner.parallel_only {
                        let m = self.conf.material(it.cost);
                        let cost = self.conf.nest_loop(o.cost, m, self.conf.reread(m, self.conf.cpu_operator), all, matched, false, rows(o));
                        new.push(make(How::Loop { keep: true }, cost, o.disabled + it.disabled + off, keys.clone(), o, &it));
                    }
                }
                if !merge {
                    continue;
                }
                // generate_mergejoin_paths()
                let (cl, ik, used) = clauses_for(&o.keys);
                let every = matches!(join, JoinType::Right | JoinType::Full | JoinType::RightAnti);
                if cl.is_empty() || (every && cl.len() != sided.len()) {
                    continue;
                }
                try_merge(self, &mut new, o, &it, keys.clone(), cl.clone(), used.clone(), vec![], ik.clone());
                let mut best = it.keys.starts_with(&ik).then(|| it.clone());
                let mut best_start = best.clone();
                for n in (1..=ik.len()).rev() {
                    let want = &ik[..n];
                    let trimmed = || {
                        let cl: Vec<Rc<Clause>> = cl.iter().take_while(|c| want.iter().any(|k| k.class == outer_class(c).1)).cloned().collect();
                        let used: Vec<Key> = used.iter().take_while(|k| cl.iter().any(|c| outer_class(c).0 == k.class)).copied().collect();
                        (cl, used)
                    };
                    let pick = |by: &dyn Fn(&Path) -> f64| inner.paths.iter().filter(|p| p.keys.starts_with(want)).min_by(|a, b| (a.disabled, by(a)).partial_cmp(&(b.disabled, by(b))).unwrap_or(std::cmp::Ordering::Equal)).cloned();
                    if let Some(p) = pick(&|p| p.cost.total)
                        && best.as_ref().is_none_or(|b| p.disabled < b.disabled || (p.disabled == b.disabled && p.cost.total < b.cost.total))
                    {
                        let (c, u) = trimmed();
                        try_merge(self, &mut new, o, &p, keys.clone(), c, u, vec![], vec![]);
                        best = Some(p);
                    }
                    if let Some(p) = pick(&|p| p.cost.startup)
                        && best_start.as_ref().is_none_or(|b| p.disabled < b.disabled || (p.disabled == b.disabled && p.cost.startup < b.cost.startup))
                    {
                        if !best.as_ref().is_some_and(|b| Rc::ptr_eq(b, &p)) {
                            let (c, u) = trimmed();
                            try_merge(self, &mut new, o, &p, keys.clone(), c, u, vec![], vec![]);
                        }
                        best_start = Some(p);
                    }
                    if every {
                        break;
                    }
                }
            }
        }
        // hash_inner_and_outer()
        if !sided.is_empty() {
            let hq = self.qual_cost(sided.iter());
            let rest = Qual { startup: all.startup - hq.startup, per_tuple: all.per_tuple - hq.per_tuple };
            let mut outers = vec![outer.startup.clone().unwrap_or_else(|| ot.clone())];
            if !Rc::ptr_eq(&outers[0], &ot) {
                outers.push(ot.clone());
            }
            let (buckets, batches) = self.conf.hash_table(it.cost.rows, it.cost.width);
            let (mut bucket, mut common, mut pass) = (1.0f64, 1.0f64, 1.0);
            if once.is_some() {
                // (RELATION_WAS_MADE_UNIQUE())
                (bucket, common) = (1.0 / (buckets * batches), 1.0 / it.cost.rows.max(1.0));
            }
            let key = |c: &Rc<Clause>| if let (Some(s), Node::OpExpr { args, .. }) = (c.sides, &c.node) { Some(args[usize::from(!within(s.left, inner.rels))].clone()) } else { None };
            let sides: Vec<Node> = sided.iter().filter_map(&key).collect();
            let (together, left) = if sides.len() == sided.len() { self.est.bucket_size_together(&sides.iter().collect::<Vec<_>>()) } else { (1.0, (0..sided.len()).collect()) };
            if once.is_none() {
                bucket = bucket.min(together);
            }
            for (i, c) in sided.iter().enumerate() {
                pass *= self.est.clause(&c.node, Some(JoinSel::Inner));
                let (Some(s), Node::OpExpr { args, .. }, true) = (c.sides, &c.node, left.contains(&i)) else { continue };
                let (f, b) = self.est.bucket_stats(&args[usize::from(!within(s.left, inner.rels))], buckets * batches);
                if once.is_some() {
                    continue;
                }
                bucket = bucket.min(b);
                if f > 0.0 {
                    common = common.min(f);
                }
            }
            // Parallel Hash: the processes make one table together
            if partial
                && join != JoinType::RightSemi
                && self.s.enable.parallel_hash
                && let Some(i) = inner.partial.first()
            {
                let o = &ot;
                let conf = self.conf.hashed(i.workers);
                let (buckets, batches) = conf.hash_table(i.cost.rows, i.cost.width);
                let (bucket, common) = self.bucket_of(&sided, inner.rels, buckets * batches, once.is_some(), i.cost.rows);
                let pairs = clamp_row_est(pass * o.cost.rows * i.cost.rows);
                let (cost, _) = conf.hash_join(o.cost, i.cost, sided.len(), hq, rest, bucket, common, pairs, matched, join == JoinType::Anti, rows(o));
                new.push(Path { aware: true, ..make(How::Hash, cost, o.disabled + i.disabled + u32::from(!self.s.enable.hashjoin), vec![], o, i) });
            }
            let outers = if wrong || (partial && join == JoinType::RightSemi) { vec![] } else { outers };
            for o in &outers {
                let pairs = clamp_row_est(pass * o.cost.rows * it.cost.rows);
                let (cost, _) = self.conf.hash_join(o.cost, it.cost, sided.len(), hq, rest, bucket, common, pairs, matched, join == JoinType::Anti, rows(o));
                new.push(make(How::Hash, cost, o.disabled + it.disabled + u32::from(!self.s.enable.hashjoin), vec![], o, &it));
            }
        }
        for p in new {
            if partial {
                add_partial_path(rel, p);
            } else {
                self.add_path(rel, p);
            }
        }
    }

    /// final_cost_hashjoin(): the share of the inner rows in a bucket, and of
    /// their most common value
    fn bucket_of(&self, sided: &[Rc<Clause>], inner: Rels, buckets: f64, unique: bool, rows: f64) -> (f64, f64) {
        if unique {
            return (1.0 / buckets, 1.0 / rows.max(1.0));
        }
        let key = |c: &Rc<Clause>| if let (Some(s), Node::OpExpr { args, .. }) = (c.sides, &c.node) { Some(args[usize::from(!within(s.left, inner))].clone()) } else { None };
        let sides: Vec<Node> = sided.iter().filter_map(&key).collect();
        let (mut bucket, left) = if sides.len() == sided.len() { self.est.bucket_size_together(&sides.iter().collect::<Vec<_>>()) } else { (1.0, (0..sided.len()).collect()) };
        bucket = bucket.min(1.0);
        let mut common = 1.0f64;
        for k in sided.iter().enumerate().filter(|(i, _)| left.contains(i)).filter_map(|c| key(c.1)) {
            let (f, b) = self.est.bucket_stats(&k, buckets);
            bucket = bucket.min(b);
            if f > 0.0 {
                common = common.min(f);
            }
        }
        (bucket, common)
    }

    /// select_outer_pathkeys_for_merge()
    fn merge_keys(&self, clauses: &[Rc<Clause>], outer: &dyn Fn(&Clause) -> (usize, usize), rels: Rels) -> Vec<Key> {
        let mut found: Vec<(usize, i64)> = Vec::new();
        for c in clauses {
            let class = outer(c).0;
            if !found.iter().any(|f| f.0 == class) {
                found.push((class, self.classes[class].members.iter().filter(|m| m.1 & rels == 0).count() as i64));
            }
        }
        let mut keys = Vec::new();
        let hits = self.order.iter().take_while(|k| found.iter().any(|f| f.0 == k.class)).count();
        if hits > 0 && hits == self.order.len() {
            keys.extend(self.order.iter().copied());
        } else if hits > 0 && hits == clauses.len() {
            return self.order[..hits].to_vec();
        }
        found.retain(|f| !keys.iter().any(|k: &Key| k.class == f.0));
        found.sort_by_key(|f| -f.1);
        keys.extend(found.into_iter().map(|f| Key { class: f.0, desc: false, nulls_first: false }));
        keys
    }

    /// generate_implied_equalities_for_column(): the classes with a key of an
    /// index of this table and several members on the other side of a join
    fn other_members(&self, inner: Rels, outer: Rels) -> Vec<(usize, usize, Vec<usize>)> {
        if inner.count_ones() != 1 || outer.count_ones() < 2 {
            return vec![];
        }
        let leaf = inner.trailing_zeros() as usize;
        let t = self.scans[leaf].as_ref();
        if t.is_none() && self.sources[leaf].is_none() {
            return vec![];
        }
        let offset = self.leaves[leaf].offset;
        let mut found = Vec::new();
        for (i, c) in self.classes.iter().enumerate().filter(|(_, c)| c.merged.is_none() && c.constant.is_none() && c.members.len() > 2) {
            let others: Vec<usize> = (0..c.members.len()).filter(|m| c.members[*m].1 != 0 && within(c.members[*m].1, outer)).collect();
            if others.len() < 2 {
                continue;
            }
            let own = (0..c.members.len()).find(|m| c.members[*m].1 == inner && t.is_none_or(|t| t.choices.iter().any(|x| x.keys.iter().any(|k| optimizer::is_key(&c.members[*m].0, &k.map_columns(&|c| c + offset))))));
            found.extend(own.map(|o| (i, o, others)));
        }
        found
    }

    /// The ways to look up the rows of a table by values of others
    /// (match_join_clauses_to_index())
    fn lookups(&self, inner: Rels, outer: Rels, on: &[Rc<Clause>]) -> Vec<Rc<Look>> {
        if inner.count_ones() != 1 {
            return vec![];
        }
        let leaf = inner.trailing_zeros() as usize;
        let Some(t) = &self.scans[leaf] else { return vec![] };
        let offset = self.leaves[leaf].offset;
        let mut out = Vec::new();
        // get_baserel_parampathinfo()
        let look = |index: usize, keys: Vec<Vec<BExpr>>, bounds: [Option<(BExpr, bool)>; 2], search: Vec<crate::gist::SearchExpr>, used: Vec<Rc<Clause>>, own: Vec<usize>| {
            let from = used.iter().fold(0, |a, q| a | q.rels) & !inner;
            let all = on.iter().filter(|q| q.rels & inner != 0 && within(q.rels, inner | from) && !has_volatile(&q.expr)).cloned().collect();
            let [lower, upper] = bounds;
            Rc::new(Look { leaf, index, keys, lower, upper, search, used, all, own, from })
        };
        let other = |x: &BExpr| {
            let r = self.rels(x);
            r != 0 && within(r, outer) && !optimizer::has_sublink(x) && !has_volatile(x)
        };
        for (n, c) in t.choices.iter().enumerate() {
            if c.method == crate::opclasscmds::HASH {
                continue;
            }
            if c.method != crate::opclasscmds::BTREE {
                let (mut search, mut used, mut own) = (vec![], vec![], vec![]);
                for (column, k) in c.keys.iter().enumerate() {
                    let k = k.map_columns(&|c| c + offset);
                    let find = |e: &BExpr, value: &dyn Fn(&BExpr) -> bool| {
                        let f = crate::gist::clause_of(c.method, e, &k, value)?;
                        c.classes.get(column).is_none_or(|c| crate::gin::searchable(*c, f.0)).then(|| crate::gist::SearchExpr { column, strategy: f.0, value: f.1.clone() })
                    };
                    for q in on.iter().filter(|q| q.rels & inner != 0) {
                        if let Some(s) = find(&q.expr, &other) {
                            search.push(s);
                            used.push(q.clone());
                        }
                    }
                    for (x, q) in t.quals.iter().enumerate().filter(|q| !matches!(q.1.expr, BExpr::Secure { .. })) {
                        if let Some(s) = find(q.expr.bare(), &|v| optimizer::is_steady(v) && !optimizer::has_sublink(v)) {
                            search.push(s);
                            own.push(x);
                        }
                    }
                }
                if !used.is_empty() {
                    out.push(look(n, vec![vec![]], [None, None], search, used, own));
                }
                continue;
            }
            let (mut keys, mut used, mut own) = (Vec::new(), Vec::new(), Vec::new());
            let mut bounds = [None, None];
            for k in &c.keys {
                let k = k.map_columns(&|c| c + offset);
                let joined = on.iter().find_map(|q| {
                    let (Some(s), BExpr::Cmp { left, right, .. }) = (q.sides, &q.expr) else { return None };
                    if s.left == inner && within(s.right, outer) && optimizer::is_key(left, &k) {
                        Some(((**right).clone(), q.clone()))
                    } else if s.right == inner && within(s.left, outer) && optimizer::is_key(right, &k) {
                        Some(((**left).clone(), q.clone()))
                    } else {
                        None
                    }
                });
                if let Some((e, q)) = joined {
                    keys.push(e);
                    used.push(q);
                    continue;
                }
                let steady = |x: usize| {
                    let q = &t.quals[x].expr;
                    if matches!(q, BExpr::Secure { .. }) { None } else { optimizer::key_condition(q.bare(), &k).filter(|c| !optimizer::has_sublink(c.1)) }
                };
                let fixed = (0..t.quals.len()).find_map(|x| match steady(x) {
                    Some((CmpOp::Eq, v, _)) => Some((v.clone(), x)),
                    _ => None,
                });
                if let Some((v, x)) = fixed {
                    keys.push(v);
                    own.push(x);
                    continue;
                }
                // bounds of the first key that has no single value
                let side = |op: CmpOp| match op {
                    CmpOp::Gt => Some((0, false)),
                    CmpOp::Ge => Some((0, true)),
                    CmpOp::Lt => Some((1, false)),
                    CmpOp::Le => Some((1, true)),
                    _ => None,
                };
                for q in on {
                    let BExpr::Cmp { op, left, right } = &q.expr else { continue };
                    let (Some((l, incl)), Some((r, _))) = (side(*op), side(optimizer::flipped(*op))) else { continue };
                    let (at, v) = if optimizer::is_key(left, &k) && other(right) {
                        (l, right)
                    } else if optimizer::is_key(right, &k) && other(left) {
                        (r, left)
                    } else {
                        continue;
                    };
                    if bounds[at].is_none() {
                        bounds[at] = Some(((**v).clone(), incl));
                        used.push(q.clone());
                    }
                }
                for x in 0..t.quals.len() {
                    if let Some((op, v, _)) = steady(x)
                        && let Some((at, incl)) = side(op)
                        && bounds[at].is_none()
                    {
                        bounds[at] = Some((v.clone(), incl));
                        own.push(x);
                    }
                }
                break;
            }
            if !used.is_empty() {
                let from = used.iter().fold(inner, |a, q: &Rc<Clause>| a | q.rels);
                let bare = |q: &Rc<Clause>| q.expr.bare().map_columns(&|c| c.wrapping_sub(offset));
                let theirs = |e: &BExpr| !optimizer::has_sublink(e) && !has_volatile(e) && self.rels(&e.map_columns(&|c| c.wrapping_add(offset))) & inner == 0;
                for q in on.iter().filter(|q| q.rels & inner != 0 && within(q.rels, from) && !has_volatile(&q.expr)) {
                    if !used.iter().any(|u| Rc::ptr_eq(u, q)) && optimizer::btree_clause(&bare(q), &c.keys, &theirs).is_some() {
                        used.push(q.clone());
                    }
                }
                for (x, q) in t.quals.iter().enumerate().filter(|q| !matches!(q.1.expr, BExpr::Secure { .. })) {
                    if !own.contains(&x) && optimizer::btree_clause(&bare(q), &c.keys, &|e| optimizer::is_steady(e) && !optimizer::has_sublink(e)).is_some() {
                        own.push(x);
                    }
                }
                out.push(look(n, vec![keys], bounds, vec![], used, own));
                continue;
            }
            // a = outer.x OR a = outer.y OR ...: a lookup for each
            let k = c.keys[0].map_columns(&|c| c + offset);
            for q in on.iter().filter(|q| q.rels & inner != 0 && within(q.rels, inner | outer)) {
                let arms = optimizer::disjuncts(q.expr.bare());
                if arms.len() < 2 {
                    continue;
                }
                let one = |arm: &BExpr| {
                    conjuncts(arm).into_iter().find_map(|c| {
                        let BExpr::Cmp { op: CmpOp::Eq, left, right } = c else { return None };
                        let other = |x: &BExpr| within(self.rels(x), outer) && !optimizer::has_sublink(x) && !has_volatile(x);
                        if optimizer::is_key(left, &k) && other(right) {
                            Some(vec![(**right).clone()])
                        } else if optimizer::is_key(right, &k) && other(left) {
                            Some(vec![(**left).clone()])
                        } else {
                            None
                        }
                    })
                };
                if let Some(keys) = arms.into_iter().map(one).collect::<Option<Vec<_>>>() {
                    out.push(look(n, keys, [None, None], vec![], vec![q.clone()], vec![]));
                    break;
                }
            }
        }
        out
    }

    /// get_loop_count()
    fn loop_count(&self, l: &Look) -> f64 {
        let loops = (0..self.leaves.len()).filter(|i| l.from & bit(*i) != 0).map(|i| self.loops.as_ref().map_or_else(|| self.loop_rows(l.leaf, i), |r| r[l.leaf][i])).fold(f64::INFINITY, f64::min);
        if loops.is_finite() { loops.max(1.0) } else { 1.0 }
    }

    /// adjust_rowcount_for_semijoins(): the rows of `outer`, by which the
    /// table `leaf` is looked up. If they come from the right side of a
    /// semi-join, it will be without its duplicates
    fn loop_rows(&self, leaf: usize, outer: usize) -> f64 {
        let mut rows = self.est.rels[outer].rows;
        for s in self.specials.iter().filter(|s| s.kind == JoinType::Semi && s.syn_left & bit(leaf) != 0 && s.syn_right & bit(outer) != 0) {
            let raw = (0..self.leaves.len()).filter(|i| s.syn_right & bit(*i) != 0).map(|i| self.est.rels[i].rows).product();
            let nodes: Vec<Node> = s.unique.iter().flatten().map(|c| self.node(&BExpr::Column(*c))).collect();
            rows = rows.min(self.est.num_groups(&nodes.iter().collect::<Vec<_>>(), raw, &|_| 1.0));
        }
        rows
    }

    /// paraminfo_get_equal_hashops(): what the rows that a lookup finds
    /// depend on, and get_memoize_path()'s other conditions
    fn memo_keys(&self, leaf: usize, all: &[Rc<Clause>], clauses: &[Rc<Clause>], unique: bool) -> Option<(Vec<BExpr>, bool)> {
        // (with one match at most the scan stops there: it has to be one of
        // the join, too)
        if unique && !clauses.iter().all(|q| all.iter().any(|a| Rc::ptr_eq(a, q))) {
            return None;
        }
        let own = self.scans[leaf].iter().flat_map(|t| t.quals.iter().map(|q| &q.expr)).chain(self.sources[leaf].iter().flat_map(|s| &s.quals));
        if own.into_iter().any(has_volatile) {
            return None;
        }
        let (mut keys, mut binary) = (Vec::new(), false);
        for q in all {
            let (left, right, equal) = match &q.expr {
                BExpr::Cmp { op, left, right } => (&**left, &**right, *op == CmpOp::Eq),
                // (an operator of types that can be hashed)
                BExpr::Func { args, .. } if args.len() == 2 => {
                    let hashed = |e: &BExpr| matches!(crate::opclasscmds::default_class(crate::opclasscmds::HASH, crate::nodes::expr_type(&self.node(e))), Ok(Some(_)));
                    if !hashed(&args[0]) || !hashed(&args[1]) {
                        return None;
                    }
                    (&args[0], &args[1], false)
                }
                _ => return None,
            };
            let (a, b) = (self.rels(left), self.rels(right));
            let e = if a == bit(leaf) && b != 0 && b & a == 0 {
                right
            } else if b == bit(leaf) && a != 0 && a & b == 0 {
                left
            } else {
                return None;
            };
            if !keys.contains(e) {
                keys.push(e.clone());
            }
            binary |= !equal;
        }
        Some((keys, binary))
    }

    /// get_memoize_path() for a LATERAL item: what its rows depend on
    fn lateral_keys(&self, leaf: usize, clauses: &[Rc<Clause>], unique: bool) -> Option<(Vec<BExpr>, bool)> {
        if unique && !clauses.is_empty() || self.arms[leaf] || optimizer::traits(&self.leaves[leaf].plan).volatile {
            return None;
        }
        let (mut keys, mut binary) = self.memo_keys(leaf, &self.given[leaf], &[], false)?;
        for c in self.leaves[leaf].refs.iter().map(|c| BExpr::Column(*c)) {
            if !keys.contains(&c) {
                keys.push(c);
            }
            binary = true;
        }
        (!keys.is_empty()).then_some((keys, binary))
    }

    /// create_index_paths(), bitjoinpaths: the best bitmap of several indexes
    /// of `inner` for the values that a join gives it. (One index alone is
    /// lookups()'s)
    fn bit_look(&self, inner: Rels, outer: Rels, on: &[Rc<Clause>], most: f64) -> Option<Rc<BitLook>> {
        if inner.count_ones() != 1 {
            return None;
        }
        let leaf = inner.trailing_zeros() as usize;
        let t = self.scans[leaf].as_ref()?;
        if t.choices.len() + usize::from(t.table.indexes.iter().any(|i| i.more.is_some())) < 2 || !self.s.enable.bitmapscan {
            return None;
        }
        let all: Vec<Rc<Clause>> = on.iter().filter(|q| q.rels & inner != 0 && q.rels & outer != 0 && within(q.rels, inner | outer) && !has_volatile(&q.expr) && !optimizer::has_sublink(&q.expr) && !matches!(q.expr, BExpr::Secure { .. })).cloned().collect();
        let ored = all.iter().any(|q| matches!(q.expr, BExpr::Or(..)));
        if all.is_empty() || (!ored && all.len() < 2 && t.choices.iter().all(|c| c.used.is_empty()) && !t.local.iter().any(|q| matches!(q, BExpr::Or(..)))) {
            return None;
        }
        let mut key: Vec<usize> = all.iter().map(|q| Rc::as_ptr(q) as usize).collect();
        key.sort();
        if let Some(found) = self.looks.borrow().get(&(leaf, key.clone())) {
            return found.clone();
        }
        let l = &self.leaves[leaf];
        let map: Vec<BExpr> = (0..self.needed.len()).map(|c| if (l.offset..l.offset + l.width).contains(&c) { BExpr::Column(c - l.offset) } else { marked(c) }).collect();
        let asked: Vec<BExpr> = all.iter().map(|q| optimizer::expr(optimizer::simplify_qual(substitute(&q.expr, &map)), self.cat, self.s)).collect();
        let from = all.iter().fold(0, |a, q| a | q.rels) & !inner;
        let loops = (0..self.leaves.len()).filter(|i| from & bit(*i) != 0).map(|i| self.loops.as_ref().map_or_else(|| self.loop_rows(leaf, i), |r| r[leaf][i])).fold(f64::INFINITY, f64::min);
        let loops = if loops.is_finite() { loops.max(1.0) } else { 1.0 };
        let rows = self.found(leaf, &all, most);
        self.loop_now.set(loops);
        let mut bits = self.bits_for(leaf, &asked.iter().collect::<Vec<_>>(), &t.local, rows);
        // (and those of its own conditions alone)
        bits.extend(t.choices.iter().filter(|c| c.ranges.is_some()).map(|c| self.bits(leaf, c, &t.quals, &t.local, rows)));
        if ored {
            bits.extend(self.bits_of_or(leaf, &asked, &t.local, rows));
        }
        if t.local.iter().any(|q| matches!(q, BExpr::Or(..))) {
            bits.extend(self.bits_of_or(leaf, &t.local, &asked, rows));
        }
        let every = self.qual_cost(t.quals.iter().chain(all.iter()));
        let best = (!bits.is_empty()).then(|| self.choose_bits(leaf, bits, every, rows));
        self.loop_now.set(1.0);
        let reads = |b: &Bits| {
            let mut any = false;
            b.tree.indexes(&mut |i| any |= i.ranges.iter().flat_map(|r| r.exprs()).any(|e| crate::analyze::expr_refs_outer(e, 0)));
            any
        };
        let made = best.filter(|b| !matches!(b.tree, Bitmap::Index(_)) && reads(b)).map(|b| {
            let info = &self.est.rels[leaf];
            let (total, share) = b.tree.cost();
            let cost = Cost { width: self.width(inner), ..self.conf.bitmap_scan((info.tuples, info.pages), total, b.pages, share, every, loops, rows) };
            let tree = Arc::new(BitmapTree { recheck: Self::rechecked(&b.tree), root: b.tree, pages: b.pages });
            Rc::new(BitLook { leaf, all, tree, cost, loops })
        });
        self.looks.borrow_mut().insert((leaf, key), made.clone());
        made
    }

    /// The nested loop that looks up the inner rows for each outer one
    /// `way`: by a bitmap scan or not (None: the cheaper one); `memo`: keep
    /// what is found
    #[allow(clippy::too_many_arguments)]
    fn lookup_path(&self, l: &Rc<Look>, inner: &Rel, o: &Path, clauses: &[Rc<Clause>], matched: Option<(f64, f64)>, rows: f64, way: Option<bool>, memo: Option<&(Vec<BExpr>, bool)>) -> (How, Cost, u32) {
        let of = |v: &[Rc<Clause>], q: &Rc<Clause>| v.iter().any(|u| Rc::ptr_eq(u, q));
        let (cost, as_bitmap, off) = self.look_cost(l, &l.all, self.loop_count(l), inner.rows, way);
        let left = self.qual_cost(clauses.iter().filter(|q| !of(&l.all, q)));
        // has_indexed_join_quals()
        let indexed = memo.is_none() && clauses.iter().all(|q| of(&l.used, q));
        let (memo, cost, again) = self.memoized(l.leaf, cost, o, memo);
        let cost = self.conf.nest_loop(o.cost, cost, again, left, matched, indexed, rows);
        (How::Lookup { look: l.clone(), bitmap: as_bitmap, memo }, cost, off)
    }

    /// cost_memoize_path(): what the inner side costs, and to read it again
    fn memoized(&self, leaf: usize, cost: Cost, o: &Path, memo: Option<&(Vec<BExpr>, bool)>) -> (Option<Arc<Memo>>, Cost, (f64, f64)) {
        let Some((keys, binary)) = memo else { return (None, cost, (cost.startup, cost.total)) };
        let calls = clamp_row_est(o.cost.rows);
        let nodes: Vec<Node> = keys.iter().map(|k| self.node(k)).collect();
        let (n, guess) = self.est.groups(&nodes.iter().collect::<Vec<_>>(), calls, &|_| 1.0);
        let width = nodes.iter().map(|n| self.est.width(n)).sum();
        let m = self.conf.memoize(Cost { width: self.width(bit(leaf)), ..cost }, calls, (!guess).then_some(n), width);
        (Some(Arc::new(Memo { keys: keys.clone(), binary: *binary, limit: self.conf.hash_mem })), m.cost, m.again)
    }

    /// get_parameterized_baserel_size(): the conditions of the join that the
    /// scan can check are part of it
    fn found(&self, leaf: usize, all: &[Rc<Clause>], most: f64) -> f64 {
        let t = self.scans[leaf].as_ref().expect("a table");
        let theirs: Vec<Node> = all.iter().map(|q| outer_params(&q.node, &self.est, leaf)).collect();
        clamp_row_est(self.est.rels[leaf].tuples * self.est.with_params(&t.quals.iter().map(|q| &q.node).collect::<Vec<_>>(), &theirs.iter().collect::<Vec<_>>())).min(most)
    }

    /// The cost of a scan that looks up the rows and checks the conditions
    /// `all` of the join, whether it is a bitmap scan, and if it is disabled
    fn look_cost(&self, l: &Look, all: &[Rc<Clause>], loops: f64, most: f64, way: Option<bool>) -> (Cost, bool, u32) {
        let t = self.scans[l.leaf].as_ref().expect("a table");
        let c = &t.choices[l.index];
        let info = &self.est.rels[l.leaf];
        let size = (info.tuples, info.pages);
        let of = |v: &[Rc<Clause>], q: &Rc<Clause>| v.iter().any(|u| Rc::ptr_eq(u, q));
        let conds: Vec<&Rc<Clause>> = l.own.iter().map(|&x| &t.quals[x]).collect();
        let joined: Vec<&Rc<Clause>> = l.used.iter().collect();
        let found = self.found(l.leaf, all, most);
        let ((start, total), share, cor) = self.search(l.leaf, c, &conds, &joined, l.keys[0].len(), loops);
        let total = start + (total - start) * l.keys.len() as f64;
        let rest = self.qual_cost(t.quals.iter().enumerate().filter(|(k, _)| !l.own.contains(k) && !c.implied.contains(k)).map(|q| q.1).chain(all.iter().filter(|q| !of(&l.used, q))));
        let every = self.qual_cost(t.quals.iter().chain(all.iter()));
        let plain = self.conf.index_scan(size, (start, total), c.size, share, cor, rest, loops, found, if c.only { 1.0 - info.seen } else { 1.0 });
        let bitmap = self.conf.bitmap_scan(size, total + 0.1 * self.conf.cpu_operator * found, c.size.pages, share, every, loops, found);
        let (po, bo) = (u32::from(!self.s.enable.indexscan), u32::from(!self.s.enable.bitmapscan));
        let a = Path { kind: Kind::Whole(0), cost: plain, disabled: po, keys: vec![], ..Path::new() };
        let b = Path { kind: Kind::Whole(0), cost: bitmap, disabled: bo, keys: vec![], ..Path::new() };
        let as_bitmap = l.keys.len() > 1 && !l.listed() || crate::opclasscmds::only_bitmaps(c.method) || way.unwrap_or_else(|| compare(&b, &a, 1.01, false) == Costs::Better1);
        if as_bitmap { (bitmap, true, bo) } else { (plain, false, po) }
    }

    /// btcostestimate(): how many entries each search of a btree index
    /// reads, and how many searches there are
    fn btree_found(&self, leaf: usize, c: &Choice, own: &[&Rc<Clause>], join: &[&Rc<Clause>]) -> (f64, f64) {
        use optimizer::Found;
        let offset = self.leaves[leaf].offset;
        let tuples = self.est.rels[leaf].tuples;
        let mut all: Vec<(usize, Found, &Rc<Clause>, bool)> = Vec::new();
        for (q, other) in own.iter().map(|q| (*q, false)).chain(join.iter().map(|q| (*q, true))) {
            let e = q.expr.bare().map_columns(&|c| c.wrapping_sub(offset));
            let hit = if other { optimizer::btree_clause(&e, &c.keys, &|_| true) } else { optimizer::btree_clause(&e, &c.keys, &optimizer::is_steady) };
            let (k, f) = hit.unwrap_or((0, Found::Equal));
            all.push((k, f, q, other));
        }
        all.sort_by_key(|a| a.0);
        let conds: Vec<(usize, Found)> = all.iter().map(|a| (a.0, a.1)).collect();
        let distinct = |k: usize| self.est.skippable(&self.node(&c.keys[k].map_columns(&|c| c + offset)));
        let share = |of: &[usize]| self.shares(&of.iter().map(|i| &all[*i]).collect::<Vec<_>>(), &c.pred, leaf);
        crate::costsize::btree_bounds(&conds, c.keys.len(), c.unique, c.size.pages, tuples, &distinct, &share)
    }

    /// The selectivity of such conditions, and of the index predicate
    fn shares(&self, of: &[&(usize, optimizer::Found, &Rc<Clause>, bool)], pred: &[Node], leaf: usize) -> f64 {
        let theirs: Vec<Node> = of.iter().filter(|a| a.3).map(|a| outer_params(&a.2.node, &self.est, leaf)).collect();
        self.est.with_params(&of.iter().filter(|a| !a.3).map(|a| &a.2.node).chain(pred).collect::<Vec<_>>(), &theirs.iter().collect::<Vec<_>>())
    }

    // ------------------------------------------------------------------
    // createplan.c
    // ------------------------------------------------------------------

    /// The plan of a path, and the global columns of its rows
    /// Relations that are not read: a join of them, to name them
    fn cross(&self, rels: Rels) -> (Plan, Vec<usize>) {
        let mut those: Vec<usize> = (0..self.leaves.len()).filter(|i| rels & bit(*i) != 0).collect();
        those.sort_by(|a, b| self.leaves[*a].place.cmp(&self.leaves[*b].place));
        let mut all = those.into_iter().map(|i| {
            let l = &self.leaves[i];
            (l.plan.clone(), (l.offset..l.offset + l.width).collect::<Vec<_>>())
        });
        let first = all.next().expect("a relation");
        all.fold(first, |(left, mut columns), (right, more)| {
            let (left_width, right_width) = (columns.len(), more.len());
            columns.extend(more);
            (Plan::NestLoop { join: JoinType::Inner, left: Box::new(left), right: Box::new(right), qual: None, left_width, right_width, method: Method::Loop { keep: false, unique: false, tlist: None } }, columns)
        })
    }

    fn build(&self, p: &Path) -> (Plan, Vec<usize>) {
        let (mut plan, columns) = self.build_node(p);
        // (a scan's own list, for EXPLAIN)
        if let Kind::Whole(i) | Kind::Index { leaf: i, .. } | Kind::Bitmap { leaf: i, .. } = p.kind {
            let mut below = &mut plan;
            while let Plan::Filter { input, .. } = below {
                below = input;
            }
            if let Plan::SeqScan { rel, .. } | Plan::IndexScan { rel, .. } = below {
                let rel = Arc::make_mut(rel);
                rel.tlist = self.tlist(bit(i), &columns);
                rel.parallel = if p.aware { p.workers } else { 0 };
            }
        }
        if let (Kind::Append { items, alone, rels, .. }, Plan::Append(a)) = (&p.kind, &mut plan)
            && p.aware
            && a.parts.len() == items.len()
        {
            (a.parallel, a.alone) = (p.workers, *alone);
            // (they are named in the order of the range table)
            if rels.count_ones() == 1
                && let Some(s) = &self.sources[rels.trailing_zeros() as usize]
            {
                a.places = s.append.parts.iter().map(|p| p.oid).collect();
            }
        }
        (plan, columns)
    }

    /// Where the columns that are read above these relations are
    fn tlist(&self, rels: Rels, columns: &[usize]) -> crate::plan::Tlist {
        let list = self.tlists.get(&rels)?;
        Some(list.iter().filter_map(|c| columns.iter().position(|x| x == c)).collect())
    }

    fn build_node(&self, p: &Path) -> (Plan, Vec<usize>) {
        let own = |i: usize| (self.leaves[i].offset..self.leaves[i].offset + self.leaves[i].width).collect::<Vec<_>>();
        let filtered = |i: usize, input: Plan| match &self.scans[i] {
            Some(t) => optimizer::filter(input, t.local.clone()),
            None => input,
        };
        match &p.kind {
            Kind::Dummy(rels) => {
                let (p, columns) = self.cross(*rels);
                match p {
                    p @ Plan::OneTimeFilter { .. } => (p, columns),
                    p => (Plan::OneTimeFilter { input: Box::new(p), qual: BExpr::Const(Datum::Bool(false)) }, columns),
                }
            }
            Kind::Append { rels, items, keys, merge, .. } => self.build_append(*rels, items, keys, *merge),
            Kind::Whole(i) => (filtered(*i, self.leaves[*i].plan.clone()), own(*i)),
            Kind::Index { leaf, index, order } => {
                let Plan::SeqScan { table, rel } = &self.leaves[*leaf].plan else { unreachable!() };
                let c = &self.scans[*leaf].as_ref().expect("a table").choices[*index];
                let mut ranges = c.ranges.clone().unwrap_or_else(|| vec![KeyRangeExpr { prefix: vec![], lower: None, upper: None, not_null: false, nulls: 0, checks: vec![], search: vec![] }]);
                if *order == ScanOrder::Near {
                    ranges[0].search.extend(self.near(*leaf, c));
                }
                let only = c.only && *order != ScanOrder::Table;
                let p = Plan::IndexScan { table: table.clone(), index: c.name.clone(), ranges, rel: rel.clone(), order: *order, only, tree: None };
                // (what the predicate implies may read columns that are not there)
                let scan = self.scans[*leaf].as_ref().expect("a table");
                let mut quals: Vec<(usize, BExpr)> = scan.local.iter().enumerate().filter(|(k, _)| !only || !c.implied.contains(k)).map(|(k, q)| (scan.given[k], q.clone())).collect();
                // (EXPLAIN shows those of the index in this order)
                if !self.s.secured && !scan.local.iter().any(|q| matches!(q, BExpr::Secure { .. })) {
                    quals.sort_by_key(|q| q.0);
                }
                let quals = quals.into_iter().map(|q| q.1).collect();
                (optimizer::filter(p, quals), own(*leaf))
            }
            Kind::Bitmap { leaf, tree } => {
                let Plan::SeqScan { table, rel } = &self.leaves[*leaf].plan else { unreachable!() };
                let scan = self.scans[*leaf].as_ref().expect("a table");
                let p = Plan::IndexScan { table: table.clone(), index: String::new(), ranges: vec![], rel: rel.clone(), order: ScanOrder::Table, only: false, tree: Some(tree.clone()) };
                (optimizer::filter(p, scan.local.clone()), own(*leaf))
            }
            Kind::Partial { input, keys, others, sort } => self.build_partial(input, keys, others, sort),
            Kind::Gather { input, rels, merge, sort } => {
                let (mut plan, have) = self.build(input);
                let keys = merge.as_ref().map(|k| self.sort_keys(k, *rels, &have));
                if let (Some(n), Some(by)) = (sort, &keys) {
                    let used: BTreeSet<usize> = by.iter().flat_map(|k| row_columns(&k.expr)).collect();
                    let keep = Some(Arc::new((0..have.len()).filter(|i| used.contains(i) || self.needed.get(have[*i]).is_none_or(|n| n & !rels != 0)).collect()));
                    plan = Plan::Sort { input: Box::new(plan), keys: by.clone(), presorted: *n, keep };
                }
                (Plan::Gather(Box::new(crate::plan::Gather { input: plan, workers: input.workers, merge: keys, single: false })), have)
            }
            Kind::Unique { input, keys, columns, sort } => {
                let (p, have) = self.build(input);
                let at = |c: &usize| BExpr::Column(have.iter().position(|h| h == c).expect("a column of it"));
                let p = Plan::Project { input: Box::new(p), exprs: columns.iter().map(at).collect() };
                let p = match sort {
                    None => Plan::Unique { input: Box::new(p), width: *keys },
                    Some((sort, presorted)) => {
                        let place = |k: &Key| {
                            let c = (0..*keys).find(|i| self.classes[k.class].members.iter().any(|m| m.0 == BExpr::Column(columns[*i]))).expect("a key");
                            SortKey { expr: BExpr::Column(c), desc: false, nulls_first: false, collation: Default::default() }
                        };
                        let p = if sort.is_empty() { p } else { Plan::Sort { input: Box::new(p), keys: sort.iter().map(place).collect(), presorted: *presorted, keep: None } };
                        Plan::DistinctOn { input: Box::new(p), keys: (0..*keys).collect(), sorted: true }
                    }
                };
                (p, columns.clone())
            }
            Kind::Join(j) => {
                let (left, mut columns) = self.build(&j.outer);
                let left_width = columns.len();
                let (right, more) = match &j.how {
                    How::Lookup { look, .. } => (Plan::Result, own(look.leaf)),
                    How::Spread { spread, .. } => (Plan::Result, own(spread.leaf)),
                    How::Bitmap { look, .. } => (Plan::Result, own(look.leaf)),
                    _ => self.build(&j.inner),
                };
                let right_width = more.len();
                columns.extend(more);
                let all = columns.iter().fold(0, |a, c| a | bit(leaf_of(&self.leaves, *c)));
                let tlist = self.tlist(all, &columns);
                let mut at: Vec<BExpr> = vec![BExpr::Const(Datum::Null); self.needed.len()];
                columns.iter().enumerate().for_each(|(i, c)| at[*c] = BExpr::Column(i));
                let here = |e: &BExpr| optimizer::expr(optimizer::simplify_qual(substitute(e, &at)), self.cat, self.s);
                let (mut on, mut above): (Vec<&Rc<Clause>>, Vec<&Rc<Clause>>) = j.clauses.iter().partition(|c| !outer_kind(j.join) || !c.pushed);
                // order_qual_clauses(). (Those of a hash join stay as they are)
                let cost = |c: &&Rc<Clause>| if matches!(j.how, How::Hash) && c.sides.is_some() { -1.0 } else { c.cost.per_tuple };
                if !self.s.secured {
                    on.sort_by(|a, b| cost(a).total_cmp(&cost(b)));
                    above.sort_by(|a, b| a.cost.per_tuple.total_cmp(&b.cost.per_tuple));
                }
                let local = |e: &BExpr| here(e).map_columns(&|c| c - left_width);
                let plan = match &j.how {
                    How::Spread { spread: l, memo } => {
                        let (_, on): (Vec<&Rc<Clause>>, Vec<&Rc<Clause>>) = on.into_iter().partition(|q| l.all.iter().any(|a| Rc::ptr_eq(a, q)));
                        let (right, loops) = self.build_spread(l, &columns[..left_width]);
                        Plan::PartNestLoop(Box::new(crate::plan::PartNestLoop {
                            join: j.join,
                            left,
                            right,
                            memo: memo.as_ref().map(|m| Arc::new(Memo { keys: m.keys.iter().map(here).collect(), ..(**m).clone() })),
                            given: optimizer::and_all(l.all.iter().map(|q| here(&q.expr)).collect()),
                            qual: optimizer::and_all(on.into_iter().map(|q| here(&q.expr)).collect()),
                            left_width,
                            right_width,
                            unique: j.unique,
                            tlist,
                            loops,
                            rows: self.est.rels[l.leaf].rows,
                        }))
                    }
                    How::Bitmap { look: l, memo } => {
                        let Plan::SeqScan { table, rel } = &self.leaves[l.leaf].plan else { unreachable!() };
                        let t = self.scans[l.leaf].as_ref().expect("a table");
                        let on: Vec<&Rc<Clause>> = on.into_iter().filter(|q| !l.all.iter().any(|a| Rc::ptr_eq(a, q))).collect();
                        let offset = self.leaves[l.leaf].offset;
                        let map: Vec<BExpr> = (0..self.needed.len()).map(|c| if own(l.leaf).contains(&c) { BExpr::Column(c - offset) } else { marked(c) }).collect();
                        let asked = l.all.iter().map(|q| optimizer::expr(optimizer::simplify_qual(substitute(&q.expr, &map)), self.cat, self.s));
                        let mut rel = rel.clone();
                        Arc::make_mut(&mut rel).tlist = self.tlist(bit(l.leaf), &own(l.leaf));
                        let scan = Plan::IndexScan { table: table.clone(), index: String::new(), ranges: vec![], rel, order: ScanOrder::Table, only: false, tree: Some(l.tree.clone()) };
                        let scan = optimizer::filter(scan, t.local.iter().cloned().chain(asked).collect());
                        let names = columns[left_width..].iter().map(|c| crate::plan::OutputColumn { name: String::new(), ty: self.types[*c].clone(), table_oid: None, attnum: None, collation: Default::default() }).collect();
                        Plan::PartNestLoop(Box::new(crate::plan::PartNestLoop {
                            join: j.join,
                            left,
                            right: Query { plan: under(&scan, &columns[..left_width]), columns: names },
                            memo: memo.as_ref().map(|m| Arc::new(Memo { keys: m.keys.iter().map(here).collect(), ..(**m).clone() })),
                            given: optimizer::and_all(l.all.iter().map(|q| here(&q.expr)).collect()),
                            qual: optimizer::and_all(on.into_iter().map(|q| here(&q.expr)).collect()),
                            left_width,
                            right_width,
                            unique: j.unique,
                            tlist,
                            loops: vec![l.loops],
                            rows: self.est.rels[l.leaf].rows,
                        }))
                    }
                    How::Lateral { memo } => {
                        let names = columns[left_width..].iter().map(|c| crate::plan::OutputColumn { name: String::new(), ty: self.types[*c].clone(), table_oid: None, attnum: None, collation: Default::default() }).collect();
                        Plan::PartNestLoop(Box::new(crate::plan::PartNestLoop {
                            join: j.join,
                            left,
                            right: Query { plan: under(&right, &columns[..left_width]), columns: names },
                            memo: memo.as_ref().map(|m| Arc::new(Memo { keys: m.keys.iter().map(here).collect(), ..(**m).clone() })),
                            given: None,
                            qual: optimizer::and_all(on.into_iter().map(|q| here(&q.expr)).collect()),
                            left_width,
                            right_width,
                            unique: j.unique,
                            tlist,
                            loops: vec![],
                            rows: 0.0,
                        }))
                    }
                    How::Lookup { look: l, bitmap, memo } => {
                        let Plan::SeqScan { table, rel } = &self.leaves[l.leaf].plan else { unreachable!() };
                        let t = self.scans[l.leaf].as_ref().expect("a table");
                        let c = &t.choices[l.index];
                        let only = c.only && !bitmap;
                        // first those of the table, which row-level security
                        // may have given it: the others only see what is left
                        let own = t.local.iter().enumerate().filter(|(k, _)| !only || !c.implied.contains(k)).map(|(_, q)| q.map_columns(&|c| c + left_width));
                        let (scan, on): (Vec<&Rc<Clause>>, Vec<&Rc<Clause>>) = on.into_iter().partition(|q| l.all.iter().any(|a| Rc::ptr_eq(a, q)));
                        // (a clause that stands for one of the join)
                        let more = l.all.iter().filter(|a| !j.clauses.iter().any(|q| Rc::ptr_eq(a, q)));
                        let scan: Vec<&Rc<Clause>> = scan.into_iter().chain(more).collect();
                        let bound = |b: &Option<(BExpr, bool)>| b.as_ref().map(|(e, incl)| (here(e), *incl));
                        Plan::IndexNestLoop {
                            join: j.join,
                            left: Box::new(left),
                            table: table.clone(),
                            index: c.name.clone(),
                            keys: l.keys.iter().map(|k| k.iter().map(here).collect()).collect(),
                            lower: bound(&l.lower),
                            upper: bound(&l.upper),
                            search: l.search.iter().map(|s| crate::gist::SearchExpr { value: here(&s.value), ..s.clone() }).collect(),
                            own: optimizer::and_all(own.chain(scan.into_iter().map(|q| here(&q.expr))).collect()),
                            memo: memo.as_ref().map(|m| Arc::new(Memo { keys: m.keys.iter().map(here).collect(), ..(**m).clone() })),
                            qual: optimizer::and_all(on.into_iter().map(|q| here(&q.expr)).collect()),
                            left_width,
                            right_width,
                            rel: rel.clone(),
                            bitmap: *bitmap,
                            unique: j.unique,
                            tlist,
                            only,
                            loops: self.loops.is_some().then(|| self.loop_count(l)),
                        }
                    }
                    how => {
                        let on: Vec<BExpr> = on.into_iter().map(|c| here(&c.expr)).collect();
                        let (mut left, mut right) = (left, right);
                        let method = match how {
                            How::Loop { keep } => Method::Loop { keep: *keep, unique: j.unique, tlist },
                            How::Hash => {
                                let parallel = if p.aware { p.workers } else { 0 };
                                let conf = if p.aware { self.conf.hashed(j.inner.workers) } else { self.conf.clone() };
                                let (buckets, batches) = conf.hash_table(j.inner.cost.rows, j.inner.cost.width);
                                let rels = |c: &[usize]| c.iter().fold(0, |a, c| a | bit(leaf_of(&self.leaves, *c)));
                                let (lr, rr) = (rels(&columns[..left_width]), rels(&columns[left_width..]));
                                let keep = columns.iter().enumerate().filter(|(i, c)| self.needed.get(**c).is_none_or(|n| n & !(if *i < left_width { lr } else { rr }) != 0)).map(|c| c.0).collect();
                                Method::Hash(Arc::new(HashPlan { buckets: buckets as u32, batches: batches as u32, unique: j.unique, tlist, keep: Some(Arc::new(keep)), parallel }))
                            }
                            How::Merge { clauses, outer_sort, presorted, inner_sort, keys, keep } => {
                                let rels = |c: &[usize]| c.iter().fold(0, |a, c| a | bit(leaf_of(&self.leaves, *c)));
                                let (lr, rr) = (rels(&columns[..left_width]), rels(&columns[left_width..]));
                                // (the sort keys as the clauses have them)
                                let member = |k: &Key, side: Rels| {
                                    let own = clauses.iter().find_map(|c| {
                                        let (s, BExpr::Cmp { left, right, .. }) = (c.sides?, &c.expr) else { return None };
                                        if s.left_class == k.class && within(s.left, side) {
                                            Some((**left).clone())
                                        } else if s.right_class == k.class && within(s.right, side) {
                                            Some((**right).clone())
                                        } else {
                                            None
                                        }
                                    });
                                    own.or_else(|| self.classes[k.class].members.iter().find(|m| within(m.1, side)).map(|m| m.0.clone())).expect("a member on that side")
                                };
                                let sort = |p: Plan, keys: &[Key], presorted: usize, side: Rels, right: bool| {
                                    if keys.is_empty() {
                                        return p;
                                    }
                                    let key = |k: &Key| {
                                        let e = member(k, side);
                                        SortKey { expr: if right { local(&e) } else { here(&e) }, desc: k.desc, nulls_first: k.nulls_first, collation: Default::default() }
                                    };
                                    {
                                        // (what the join or a plan above reads)
                                        let from = if right { &columns[left_width..] } else { &columns[..left_width] };
                                        let keep = Some(Arc::new((0..from.len()).filter(|i| self.needed.get(from[*i]).is_none_or(|n| n & !side != 0)).collect()));
                                        Plan::Sort { input: Box::new(p), keys: keys.iter().map(key).collect(), presorted, keep }
                                    }
                                };
                                left = sort(left, outer_sort, *presorted, lr, false);
                                right = sort(right, inner_sort, 0, rr, true);
                                let pairs = clauses
                                    .iter()
                                    .map(|c| {
                                        let (s, BExpr::Cmp { left: a, right: b, .. }) = (c.sides.expect("a mergeable clause"), &c.expr) else { unreachable!() };
                                        let first = within(s.left, lr);
                                        let class = if first { s.left_class } else { s.right_class };
                                        let desc = keys.iter().find(|k| k.class == class).is_some_and(|k| k.desc);
                                        let (o, i) = if first { (a, b) } else { (b, a) };
                                        MergeKey { left: here(o), right: local(i), desc }
                                    })
                                    .collect();
                                Method::Merge(Arc::new(Merge { keys: pairs, keep: *keep, unique: j.unique, tlist }))
                            }
                            How::Lookup { .. } | How::Spread { .. } | How::Lateral { .. } | How::Bitmap { .. } => unreachable!(),
                        };
                        Plan::NestLoop { join: j.join, left: Box::new(left), right: Box::new(right), qual: optimizer::and_all(on), left_width, right_width, method }
                    }
                };
                (optimizer::filter(plan, above.into_iter().map(|c| here(&c.expr)).collect()), columns)
            }
        }
    }
}

/// A subquery in FROM of which it is known that it has no rows
fn empty_query(p: &Plan) -> bool {
    let Plan::SubqueryScan { query, .. } = p else { return false };
    let mut p = &query.plan;
    while let Plan::Project { input, exprs } = p {
        if exprs.iter().any(BExpr::returns_set) {
            return false;
        }
        p = input;
    }
    matches!(p, Plan::OneTimeFilter { qual, .. } if *qual == BExpr::Const(Datum::Bool(false)))
}

/// IS_OUTER_JOIN()
fn outer_kind(j: JoinType) -> bool {
    !matches!(j, JoinType::Inner | JoinType::Semi | JoinType::RightSemi)
}

/// The leading keys that two orders have in common
fn common(a: &[Key], b: &[Key]) -> usize {
    a.iter().zip(b).take_while(|(a, b)| a == b).count()
}

fn within(a: Rels, b: Rels) -> bool {
    a & !b == 0
}

/// Is it a WITH query, whose rows are kept as they are?
fn with_query(p: &Plan) -> bool {
    match p {
        Plan::Filter { input, .. } => with_query(input),
        Plan::SeqScan { rel, .. } | Plan::Values { rel, .. } | Plan::SubqueryScan { rel, .. } => rel.cte,
        Plan::CteScan { .. } => true,
        _ => false,
    }
}

/// query_is_distinct_for(): columns of a subquery in FROM of which there
/// are no two equal rows
fn distinct_columns(p: &Plan) -> Option<Vec<usize>> {
    fn of(p: &Plan) -> Option<Vec<usize>> {
        match p {
            Plan::Sort { input, .. } | Plan::Limit { input, .. } | Plan::Trim { input, .. } | Plan::Filter { input, .. } => of(input),
            Plan::Unique { width, .. } => Some((0..*width).collect()),
            Plan::DistinctOn { keys, .. } => Some(keys.clone()),
            Plan::SetOp { all: false, .. } => Some(vec![]),
            Plan::Project { input, exprs } if !exprs.iter().any(BExpr::returns_set) => {
                let mut below = &**input;
                while let Plan::Filter { input, .. } = below {
                    below = input;
                }
                let Plan::Agg { group_keys, sets, .. } = below else { return None };
                if !sets.is_empty() {
                    return None;
                }
                (0..group_keys.len()).map(|k| exprs.iter().position(|e| *e == BExpr::Column(k))).collect()
            }
            _ => None,
        }
    }
    match p {
        Plan::Filter { input, .. } => distinct_columns(input),
        Plan::SubqueryScan { query, .. } => {
            let n = query.columns.len();
            let set = |p: &Plan| matches!(p, Plan::SetOp { all: false, .. }) || matches!(p, Plan::Sort { input, .. } | Plan::Limit { input, .. } if matches!(**input, Plan::SetOp { all: false, .. }));
            if set(&query.plan) {
                return Some((0..n).collect());
            }
            of(&query.plan).filter(|c| c.iter().all(|c| *c < n) && !(c.is_empty() && !matches!(&query.plan, Plan::Project { .. })))
        }
        _ => None,
    }
}

/// A relation without the conditions on it
fn bare(p: &Plan) -> &Plan {
    match p {
        Plan::Filter { input, .. } => bare(input),
        Plan::SubqueryScan { query, rel } if !rel.barrier && crate::explain::is_simple(&query.plan) => bare(&query.plan),
        Plan::Project { input, .. } => bare(input),
        p => p,
    }
}

/// The equality of two members of a class, as the query has it if it has
fn same(sources: &[BExpr], a: &BExpr, b: &BExpr) -> BExpr {
    let found = sources.iter().find(|s| match s {
        BExpr::Cmp { left, right, .. } => (key_core(left) == a && key_core(right) == b) || (key_core(left) == b && key_core(right) == a),
        _ => false,
    });
    found.cloned().unwrap_or_else(|| BExpr::Cmp { op: CmpOp::Eq, left: Box::new(a.clone()), right: Box::new(b.clone()) })
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Costs {
    Equal,
    Better1,
    Better2,
    Different,
}

/// compare_path_costs_fuzzily()
fn compare(a: &Path, b: &Path, fuzz: f64, startup: bool) -> Costs {
    use Costs::*;
    if a.disabled != b.disabled {
        return if a.disabled < b.disabled { Better1 } else { Better2 };
    }
    let (x, y) = (&a.cost, &b.cost);
    if x.total > y.total * fuzz {
        return if startup && y.startup > x.startup * fuzz { Different } else { Better2 };
    }
    if y.total > x.total * fuzz {
        return if startup && x.startup > y.startup * fuzz { Different } else { Better1 };
    }
    if x.startup > y.startup * fuzz {
        return Better2;
    }
    if y.startup > x.startup * fuzz {
        return Better1;
    }
    Equal
}

/// add_partial_path()
fn add_partial_path(rel: &mut Rel, new: Path) {
    use Costs::*;
    let (mut at, mut i) = (0, 0);
    while i < rel.partial.len() {
        let old = &rel.partial[i];
        let (a, b) = (new.keys.starts_with(&old.keys), old.keys.starts_with(&new.keys));
        let (mut remove, mut accept) = (false, true);
        if a || b {
            // (they are all run to the end: the startup cost matters, too)
            match compare(&new, old, 1.01, true) {
                Better1 => remove = a,
                Better2 => accept = !b,
                Equal => match (a, b) {
                    (true, false) => remove = true,
                    (false, _) => accept = false,
                    _ if matches!(compare(&new, old, 1.0000000001, true), Better1) => remove = true,
                    _ => accept = false,
                },
                Different => {}
            }
        }
        if !accept {
            return;
        }
        if remove {
            rel.partial.remove(i);
            continue;
        }
        if new.disabled > old.disabled || (new.disabled == old.disabled && new.cost.total >= old.cost.total) {
            at = i + 1;
        }
        i += 1;
    }
    rel.partial.insert(at.min(rel.partial.len()), Rc::new(new));
}

/// set_cheapest()
fn set_cheapest(r: &mut Rel) {
    let better = |a: &Path, b: &Path, x: f64, y: f64, x2: f64, y2: f64| b.disabled < a.disabled || (b.disabled == a.disabled && (y < x || (y == x && (y2 < x2 || (y2 == x2 && b.keys.len() > a.keys.len() && b.keys.starts_with(&a.keys))))));
    for p in &r.paths {
        if r.total.as_ref().is_none_or(|t| better(t, p, t.cost.total, p.cost.total, t.cost.startup, p.cost.startup)) {
            r.total = Some(p.clone());
        }
        if r.startup.as_ref().is_none_or(|t| better(t, p, t.cost.startup, p.cost.startup, t.cost.total, p.cost.total)) {
            r.startup = Some(p.clone());
        }
    }
}

/// A condition with the columns of other relations than `leaf` as values
/// that are not known yet
fn outer_params(n: &Node, est: &Estimator, leaf: usize) -> Node {
    n.clone().map(&mut |x| match x {
        Node::Var { index, levels_up: 0, ty } if est.cols.get(index).is_none_or(|c| c.rel != leaf) => Some(Node::Param { index: 0, ty: ty.clone() }),
        _ => None,
    })
}

/// The types of a FROM item's columns
fn column_types(p: &Plan, width: usize) -> Option<Vec<DataType>> {
    let v: Vec<DataType> = match p {
        Plan::SeqScan { rel, .. } | Plan::Values { rel, .. } | Plan::FunctionScan { rel, .. } | Plan::WorkTableScan { rel, .. } | Plan::CteScan { rel, .. } => rel.cols.iter().map(|c| c.1.clone()).collect(),
        Plan::SubqueryScan { query, .. } => query.columns.iter().map(|c| c.ty.clone()).collect(),
        Plan::Append(a) if a.joined.is_some() => a.rel.cols.iter().map(|c| c.1.clone()).collect(),
        Plan::Append(a) => a.rel.cols.iter().map(|c| c.1.clone()).chain([DataType::Oid]).collect(),
        Plan::Filter { input, .. } | Plan::OneTimeFilter { input, .. } => return column_types(input, width),
        _ => return None,
    };
    (!v.is_empty()).then_some(v)
}

thread_local! {
    /// comparison operators by name and types
    static OPERATORS: std::cell::RefCell<HashMap<(&'static str, u32, u32), u32>> = Default::default();
}

fn operator(name: &'static str, l: u32, r: u32) -> u32 {
    let find = || pgcat::parse_oper::oper(name, l, r).map_or(0, |o| o.oid);
    // (what users make can change)
    if l >= pgcat::FIRST_NORMAL_OID || r >= pgcat::FIRST_NORMAL_OID || !pgcat::user_opers().is_empty() || !pgcat::user_casts().is_empty() {
        return find();
    }
    OPERATORS.with(|o| *o.borrow_mut().entry((name, l, r)).or_insert_with(find))
}

fn array_operator(op: crate::adt::arrays::ArrayOp) -> u32 {
    use crate::adt::arrays::ArrayOp as A;
    match op {
        A::Overlap => 2750,
        A::Contains => 2751,
        A::Contained => 2752,
        _ => 0,
    }
}

/// The operator that a function of geo_ops.c implements
pub(crate) fn geo_operator(op: crate::adt::geo::GeoOp, args: usize) -> u32 {
    static FOUND: std::sync::OnceLock<Vec<[u32; 2]>> = std::sync::OnceLock::new();
    let all = FOUND.get_or_init(|| {
        let mut v = vec![[0; 2]; crate::adt::geo::FUNCTIONS.len()];
        for o in pgcat::data::OPERATORS {
            if let Some(f) = pgcat::proc_row(o.code).and_then(|p| crate::adt::geo::find(p.src)) {
                // (<<| and |>> of points are also <^ and >^)
                let v = &mut v[f.0 as usize][(o.left != 0) as usize];
                if *v == 0 || !o.name.contains('^') {
                    *v = o.oid;
                }
            }
        }
        v
    });
    if (1..=2).contains(&args) { all[op.0 as usize][args - 1] } else { 0 }
}

/// The operator of a function of the small types
pub(crate) fn basic_operator(op: crate::adt::basic::BasicOp, args: usize) -> u32 {
    static FOUND: std::sync::OnceLock<Vec<[u32; 2]>> = std::sync::OnceLock::new();
    let all = FOUND.get_or_init(|| {
        let mut v = vec![[0; 2]; crate::adt::basic::FUNCTIONS.len()];
        for o in pgcat::data::OPERATORS {
            if let Some(f) = pgcat::proc_row(o.code).and_then(|p| crate::adt::basic::find(if p.src.starts_with("see ") { p.name } else { p.src })) {
                let v = &mut v[f.0 as usize][(o.left != 0) as usize];
                if *v == 0 {
                    *v = o.oid;
                }
            }
        }
        v
    });
    if (1..=2).contains(&args) { all[op.0 as usize][args - 1] } else { 0 }
}

/// The name of a predicate of ranges
fn range_operator(op: crate::adt::rangetypes::RangeOp) -> Option<&'static str> {
    use crate::adt::rangetypes::RangeOp as R;
    Some(match op {
        R::Contains | R::ContainsElem => "@>",
        R::ContainedBy | R::ElemContainedBy => "<@",
        R::Overlaps => "&&",
        R::Before => "<<",
        R::After => ">>",
        R::Overleft => "&<",
        R::Overright => "&>",
        R::Adjacent => "-|-",
        _ => return None,
    })
}

/// A value as far as the estimates look at it: no statistics have more of a
/// long one than its start, which can be hundreds of megabytes
pub fn looked_at(d: &Datum) -> Datum {
    const START: usize = 4096;
    match d {
        Datum::Text(t) if t.len() > START => Datum::Text(t[..t.floor_char_boundary(START)].into()),
        Datum::Bytea(b) if b.len() > START => Datum::Bytea(b[..START].to_vec().into()),
        d => d.clone(),
    }
}

/// An expression as far as the estimates look at it. (The binder's own nodes
/// are only kept for EXPLAIN)
pub fn to_node(e: &BExpr, ty: &dyn Fn(usize) -> DataType) -> Node {
    use crate::nodes::expr_type;
    let n = |e: &BExpr| to_node(e, ty);
    let all = |v: &[BExpr]| v.iter().map(n).collect::<Vec<_>>();
    let constant = |d: &Datum| {
        let t = match d {
            Datum::Bool(_) => 16,
            Datum::Int2(_) => 21,
            Datum::Int4(_) => 23,
            Datum::Int8(_) => 20,
            Datum::Float4(_) => 700,
            Datum::Float8(_) => 701,
            Datum::Numeric(_) => 1700,
            Datum::Date(_) => 1082,
            Datum::Timestamp(_) => 1114,
            Datum::TimestampTz(_) => 1184,
            Datum::Interval(_) => 1186,
            Datum::Oid(_) => 26,
            Datum::Bytea(_) => 17,
            Datum::Array(a) => pgcat::get_array_type(a.elem_oid),
            Datum::Range(r) => r.oid,
            Datum::Multirange(m) => m.oid,
            Datum::Geo(g) => crate::adt::geo::type_of(g).oid(),
            Datum::Basic(b) => crate::adt::basic::type_of(b).oid(),
            Datum::TsVector(_) => 3614,
            Datum::TsQuery(_) => 3615,
            _ => 25,
        };
        Node::Const { ty: t, typmod: -1, value: looked_at(d) }
    };
    // the operators compare the operands as they are
    fn own(e: &BExpr) -> &BExpr {
        match e {
            BExpr::Cast { expr, explicit: false, .. } => own(expr),
            e => e,
        }
    }
    let compare = |name: &'static str, l: &BExpr, r: &BExpr| {
        let (mut a, mut b) = (n(own(l)), n(own(r)));
        // (a literal has the other side's type)
        if operator(name, expr_type(&a), expr_type(&b)) == 0 {
            (a, b) = (n(l), n(r));
        }
        Node::OpExpr { opno: operator(name, expr_type(&a), expr_type(&b)), ret: pgcat::BOOLOID, args: vec![a, b] }
    };
    match e {
        BExpr::Secure { expr, .. } | BExpr::Context { expr, .. } => n(expr),
        BExpr::Column(i) => Node::Var { index: *i, levels_up: 0, ty: ty(*i) },
        BExpr::OuterColumn { .. } | BExpr::Param(_) | BExpr::SubLink { kind: SubLinkKind::Scalar, .. } => Node::Param { index: 0, ty: DataType::Unknown },
        BExpr::Const(d) => constant(d),
        BExpr::And(a, b) => Node::BoolExpr { op: BoolOp::And, args: vec![n(a), n(b)] },
        BExpr::Or(a, b) => {
            let mut args = Vec::new();
            for x in [a, b] {
                match n(x) {
                    Node::BoolExpr { op: BoolOp::Or, args: v } => args.extend(v),
                    x => args.push(x),
                }
            }
            Node::BoolExpr { op: BoolOp::Or, args }
        }
        BExpr::Not(a) => Node::BoolExpr { op: BoolOp::Not, args: vec![n(a)] },
        BExpr::IsNull { expr, negated } => Node::NullTest { arg: Box::new(n(expr)), is_null: !negated, flat: true },
        BExpr::IsBool { expr, value, negated } => {
            let kind = match (value, negated) {
                (Some(true), false) => BoolTestType::IsTrue,
                (Some(true), true) => BoolTestType::IsNotTrue,
                (Some(false), false) => BoolTestType::IsFalse,
                (Some(false), true) => BoolTestType::IsNotFalse,
                (None, false) => BoolTestType::IsUnknown,
                (None, true) => BoolTestType::IsNotUnknown,
            };
            Node::BooleanTest { arg: Box::new(n(expr)), kind }
        }
        BExpr::Cmp { op, left, right } => {
            let name = match op {
                CmpOp::Eq => "=",
                CmpOp::Ne => "<>",
                CmpOp::Lt => "<",
                CmpOp::Le => "<=",
                CmpOp::Gt => ">",
                CmpOp::Ge => ">=",
            };
            // a value whose type is not known here has that of the column
            match (own(left), own(right)) {
                (BExpr::Param(_) | BExpr::OuterColumn { .. } | BExpr::SubLink { kind: SubLinkKind::Scalar, .. }, r) => {
                    let r = n(r);
                    let t = DataType::from_oid(expr_type(&r)).unwrap_or(DataType::Text);
                    Node::OpExpr { opno: operator(name, t.oid(), t.oid()), ret: 16, args: vec![Node::Param { index: 0, ty: t }, r] }
                }
                (l, BExpr::Param(_) | BExpr::OuterColumn { .. } | BExpr::SubLink { kind: SubLinkKind::Scalar, .. }) => {
                    let l = n(l);
                    let t = DataType::from_oid(expr_type(&l)).unwrap_or(DataType::Text);
                    Node::OpExpr { opno: operator(name, t.oid(), t.oid()), ret: 16, args: vec![l, Node::Param { index: 0, ty: t }] }
                }
                _ => compare(name, left, right),
            }
        }
        BExpr::Func { func: ScalarFunc::Range(op), args, .. } if args.len() == 2 && range_operator(*op).is_some() => compare(range_operator(*op).unwrap_or_default(), &args[0], &args[1]),
        BExpr::Func { func: ScalarFunc::Array(op), args, ty: t } if array_operator(*op) != 0 => Node::OpExpr { opno: array_operator(*op), ret: t.oid(), args: all(args) },
        BExpr::Func { func: ScalarFunc::Basic(op), args, ty: t } if basic_operator(*op, args.len()) != 0 => Node::OpExpr { opno: basic_operator(*op, args.len()), ret: t.oid(), args: all(args) },
        BExpr::Func { func: ScalarFunc::Geo(op), args, ty: t } if geo_operator(*op, args.len()) != 0 => Node::OpExpr { opno: geo_operator(*op, args.len()), ret: t.oid(), args: all(args) },
        BExpr::IsDistinct { left, right, negated } => {
            let Node::OpExpr { opno, args, .. } = compare("=", left, right) else { unreachable!() };
            let d = Node::DistinctExpr { opno, args };
            if *negated { Node::BoolExpr { op: BoolOp::Not, args: vec![d] } } else { d }
        }
        BExpr::Like { expr, pattern, case_insensitive, negated } => compare(
            match (case_insensitive, negated) {
                (false, false) => "~~",
                (false, true) => "!~~",
                (true, false) => "~~*",
                (true, true) => "!~~*",
            },
            expr,
            pattern,
        ),
        BExpr::Regex { expr, pattern, case_insensitive, negated } => compare(
            match (case_insensitive, negated) {
                (false, false) => "~",
                (false, true) => "!~",
                (true, false) => "~*",
                (true, true) => "!~*",
            },
            expr,
            pattern,
        ),
        BExpr::InList { expr, list, negated } => {
            let l = n(own(expr));
            let elements: Vec<Node> = list.iter().map(|x| n(own(x))).collect();
            let elem = elements.first().map_or(25, expr_type);
            let opno = operator(if *negated { "<>" } else { "=" }, expr_type(&l), elem);
            Node::ScalarArrayOpExpr { opno, use_or: !negated, args: vec![l, Node::ArrayExpr { array_ty: pgcat::get_array_type(elem), elem_ty: elem, elements, multidims: false }] }
        }
        BExpr::ScalarArrayOp { op, left, right, all } => {
            let (l, r) = (n(own(left)), n(right));
            let name = match op {
                CmpOp::Eq => "=",
                CmpOp::Ne => "<>",
                CmpOp::Lt => "<",
                CmpOp::Le => "<=",
                CmpOp::Gt => ">",
                CmpOp::Ge => ">=",
            };
            let elem = pgcat::get_element_type(expr_type(&r));
            Node::ScalarArrayOpExpr { opno: operator(name, expr_type(&l), if elem == 0 { expr_type(&l) } else { elem }), use_or: !all, args: vec![l, r] }
        }
        BExpr::RowCompare { eqs, ops, .. } => Node::RowCompare { op: String::new(), eqs: all(eqs), ops: all(ops) },
        BExpr::Cast { expr, from, to, .. } if optimizer::keeps_order(from, to) || from.oid() == to.oid() => Node::RelabelType { arg: Box::new(n(expr)), ty: to.oid(), typmod: -1, format: crate::nodes::CoercionForm::ImplicitCast },
        BExpr::Cast { expr, to, .. } => Node::FuncExpr { funcid: 0, ret: to.oid(), variadic: false, format: crate::nodes::CoercionForm::ExplicitCast, args: vec![n(expr)] },
        BExpr::Arith { ty, left, right, .. } => Node::FuncExpr { funcid: 0, ret: ty.oid(), variadic: false, format: crate::nodes::CoercionForm::ExplicitCall, args: vec![n(left), n(right)] },
        BExpr::Neg { ty, expr } => Node::FuncExpr { funcid: 0, ret: ty.oid(), variadic: false, format: crate::nodes::CoercionForm::ExplicitCall, args: vec![n(expr)] },
        BExpr::Concat(a, b) => Node::FuncExpr { funcid: 0, ret: 25, variadic: false, format: crate::nodes::CoercionForm::ExplicitCall, args: vec![n(a), n(b)] },
        BExpr::Func { func: ScalarFunc::Coalesce, args, ty: t } => Node::CoalesceExpr { ty: t.oid(), args: all(args) },
        BExpr::Func { args, ty: t, .. } | BExpr::Cat { args, ty: t, .. } | BExpr::JsonConv { args, ty: t, .. } | BExpr::SqlJson { args, ty: t, .. } => Node::FuncExpr { funcid: 0, ret: t.oid(), variadic: false, format: crate::nodes::CoercionForm::ExplicitCall, args: all(args) },
        BExpr::UserFn { args, .. } => Node::FuncExpr { funcid: pgcat::FIRST_NORMAL_OID, ret: 25, variadic: false, format: crate::nodes::CoercionForm::ExplicitCall, args: all(args) },
        BExpr::ArrayCons { items, elem } => Node::ArrayExpr { array_ty: pgcat::get_array_type(elem.oid()), elem_ty: elem.oid(), elements: all(items), multidims: false },
        BExpr::Case { whens, else_expr } => Node::CaseExpr {
            ty: 25,
            arg: None,
            whens: whens.iter().map(|(a, b)| (n(a), n(b))).collect(),
            defresult: Box::new(else_expr.as_ref().map_or(Node::Const { ty: 25, typmod: -1, value: Datum::Null }, |e| n(e))),
        },
        BExpr::Domain { expr, .. } | BExpr::Field { expr, .. } | BExpr::RowIsNull { expr, .. } => Node::FuncExpr { funcid: 0, ret: 25, variadic: false, format: crate::nodes::CoercionForm::ExplicitCall, args: vec![n(expr)] },
        _ => {
            // whatever it is, it reads these columns
            let args = row_columns(e).into_iter().map(|c| Node::Var { index: c, levels_up: 0, ty: ty(c) }).collect();
            Node::FuncExpr { funcid: 0, ret: 16, variadic: false, format: crate::nodes::CoercionForm::ExplicitCall, args }
        }
    }
}
