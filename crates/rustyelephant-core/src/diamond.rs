//! Diamond-hardened joins in the planner and the executor: which joins of a
//! plan are run together by `lookup_expand`, and the rows and values for it.
//!
//! PostgreSQL has no such node. `Plan::DiamondJoin` is a wrapper around the
//! tree of inner joins that it runs, so that whatever looks at plans can
//! look at that tree instead.

use crate::catalog::Row;
use crate::error::{PgError, PgResult, code};
use crate::exec::{ExecCtx, Key, Outer, Sink, eval, int_range, run};
use crate::lookup_expand::{Consumer, Id, Joiner, Mix, Shape};
use crate::optimizer::{conjuncts, has_volatile};
use crate::plan::*;
use crate::types::{DataType, Datum};
use std::collections::{BTreeMap, HashMap};

/// rustyelephant.diamond_join
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Mode {
    Off,
    /// joins of three or more relations that would be hash joins
    #[default]
    On,
    /// also those that would look up each row in an index
    Force,
}

impl Mode {
    pub fn from_setting(v: &str) -> Option<Mode> {
        Some(match v.to_lowercase().as_str() {
            "off" | "false" | "no" | "0" => Mode::Off,
            "on" | "true" | "yes" | "1" => Mode::On,
            "force" => Mode::Force,
            _ => return None,
        })
    }

    pub fn name(self) -> &'static str {
        match self {
            Mode::Off => "off",
            Mode::On => "on",
            Mode::Force => "force",
        }
    }
}

/// How a tree of inner joins is run
#[derive(Debug, Clone, PartialEq)]
pub struct Spec {
    pub shape: Shape,
    /// where the columns of each relation start in the joined row
    pub(crate) offsets: Vec<usize>,
    pub(crate) width: usize,
    /// for each relation, for each of its classes: expressions over its own
    /// row that must all have the class's value
    pub(crate) keys: Vec<Vec<Vec<BExpr>>>,
    /// the conditions that are not in the classes, over the joined row
    pub rest: Vec<BExpr>,
    /// for each relation, those of `rest` that can be checked once it is bound
    pub(crate) checks: Vec<Vec<usize>>,
}

/// The relation that a column of the joined row is of. (One without columns
/// starts where the next one does.)
fn owner(offsets: &[usize], i: usize) -> usize {
    offsets.partition_point(|&o| o <= i) - 1
}

impl Spec {
    /// The same join with another relation as its driver
    pub fn driven_by(&self, root: usize) -> Spec {
        let shape = Shape::rooted(self.shape.classes.clone(), root).expect("it is connected");
        let checks = checks(&self.rest, &self.offsets, &shape);
        Spec { shape, checks, ..self.clone() }
    }
}

/// Where each condition can be checked: when the last relation it uses is
/// bound
fn checks(rest: &[BExpr], offsets: &[usize], shape: &Shape) -> Vec<Vec<usize>> {
    let mut checks = vec![Vec::new(); offsets.len()];
    for (n, q) in rest.iter().enumerate() {
        let last = match q.columns_used() {
            Some(cols) => cols.iter().map(|&i| owner(offsets, i)).filter_map(|r| shape.order.iter().position(|&o| o == r)).max().unwrap_or(0),
            None => offsets.len() - 1,
        };
        checks[shape.order[last]].push(n);
    }
    checks
}

/// The relations of a tree of inner joins, with where their columns start,
/// and its conditions over the joined row
/// (None if a condition cannot be moved to it: a correlated subquery knows the
/// columns by their places)
fn flatten<'p>(p: &'p Plan, offset: usize, rels: &mut Vec<(&'p Plan, usize)>, quals: &mut Vec<BExpr>) -> Option<()> {
    match p {
        Plan::NestLoop { join: JoinType::Inner, left, right, qual, left_width, .. } => {
            flatten(left, offset, rels, quals)?;
            flatten(right, offset + left_width, rels, quals)?;
            if offset > 0 && qual.as_ref().is_some_and(|q| q.columns_used().is_none()) {
                return None;
            }
            quals.extend(qual.iter().flat_map(conjuncts).map(|c| c.map_columns(&|i| i + offset)));
        }
        p => rels.push((p, offset)),
    }
    Some(())
}

/// For EXPLAIN: the conditions that are lookups, and the others
pub fn conditions(tree: &Plan, spec: &Spec) -> (Vec<BExpr>, Vec<BExpr>) {
    let (mut rels, mut quals) = (Vec::new(), Vec::new());
    let _ = flatten(tree, 0, &mut rels, &mut quals);
    quals.into_iter().partition(|q| !spec.rest.contains(q))
}

/// The relations it joins
pub fn relations(tree: &Plan) -> Vec<&Plan> {
    let mut rels = Vec::new();
    walk(tree, &mut rels);
    fn walk<'p>(p: &'p Plan, rels: &mut Vec<&'p Plan>) {
        match p {
            Plan::NestLoop { join: JoinType::Inner, left, right, .. } => {
                walk(left, rels);
                walk(right, rels);
            }
            p => rels.push(p),
        }
    }
    rels
}

/// Can the tree be run this way? It must join three or more relations, all
/// connected by equalities: a join of two has nothing to reorder, and is
/// only run this way for a file of columns.
fn spec(p: &Plan) -> Option<Spec> {
    let Plan::NestLoop { join: JoinType::Inner, left_width, right_width, .. } = p else { return None };
    let width = left_width + right_width;
    let (mut rels, mut quals) = (Vec::new(), Vec::new());
    flatten(p, 0, &mut rels, &mut quals)?;
    // (a file is joined in batches of columns, which only this join does)
    let least = if rels.iter().any(|r| crate::vector::chain(r.0)) { 2 } else { 3 };
    // A policy's condition has to come before any that could give away the
    // rows it hides. These joins check conditions in an order of their own, so
    // such a join keeps the plan it has.
    let kept_apart = |q: &BExpr| has_volatile(q) || matches!(q, BExpr::Secure { .. });
    if rels.len() < least || quals.iter().any(kept_apart) {
        return None;
    }
    let offsets: Vec<usize> = rels.iter().map(|r| r.1).collect();
    let of = |i: usize| owner(&offsets, i);
    // the one relation whose columns it uses
    let one = |e: &BExpr| -> Option<usize> {
        let cols = e.columns_used()?;
        let r = of(*cols.first()?);
        cols.iter().all(|&i| of(i) == r).then_some(r)
    };
    // equivclass.c, for these joins only: expressions that must be equal
    let mut classes: Vec<Vec<(usize, BExpr)>> = Vec::new();
    let mut rest = Vec::new();
    for q in quals {
        let sides = match &q {
            BExpr::Cmp { op: CmpOp::Eq, left, right } => one(left).zip(one(right)).filter(|(a, b)| a != b).map(|(a, b)| ((a, (**left).clone()), (b, (**right).clone()))),
            _ => None,
        };
        let Some((a, b)) = sides else {
            rest.push(q);
            continue;
        };
        let find = |m: &(usize, BExpr)| classes.iter().position(|c| c.contains(m));
        match (find(&a), find(&b)) {
            (Some(x), Some(y)) if x == y => {}
            (Some(x), Some(y)) => {
                let moved = classes.remove(x.max(y));
                classes[x.min(y)].extend(moved);
            }
            (Some(x), None) => classes[x].push(b),
            (None, Some(y)) => classes[y].push(a),
            (None, None) => classes.push(vec![a, b]),
        }
    }
    let mut of_rel = vec![Vec::new(); rels.len()];
    let mut keys = vec![Vec::new(); rels.len()];
    for r in 0..rels.len() {
        for (c, members) in classes.iter().enumerate() {
            let own: Vec<BExpr> = members.iter().filter(|m| m.0 == r).map(|m| m.1.map_columns(&|i| i - offsets[r])).collect();
            if !own.is_empty() {
                of_rel[r].push(c);
                keys[r].push(own);
            }
        }
    }
    let shape = Shape::new(of_rel)?;
    let checks = checks(&rest, &offsets, &shape);
    Some(Spec { shape, offsets, width, keys, rest, checks })
}

/// Wrap the trees of joins of a plan (not those of its subqueries, which
/// are planned for themselves)
pub fn choose(p: &mut Plan, mode: Mode) {
    if mode == Mode::Off {
        return;
    }
    if matches!(p, Plan::NestLoop { join: JoinType::Inner, .. } | Plan::IndexNestLoop { join: JoinType::Inner, .. }) {
        let candidate = if mode == Mode::Force { without_lookups(p) } else { None };
        if let Some(spec) = spec(candidate.as_ref().unwrap_or(p)) {
            let mut tree = candidate.unwrap_or_else(|| std::mem::replace(p, Plan::Result));
            below(&mut tree, mode);
            *p = Plan::DiamondJoin { tree: Box::new(tree), spec: std::sync::Arc::new(spec) };
            return;
        }
    }
    children(p, &mut |c| choose(c, mode));
}

/// The relations below a tree of joins
fn below(p: &mut Plan, mode: Mode) {
    match p {
        Plan::NestLoop { join: JoinType::Inner, left, right, .. } => {
            below(left, mode);
            below(right, mode);
        }
        p => choose(p, mode),
    }
}

/// The tree with joins of sequential scans in place of index lookups
fn without_lookups(p: &Plan) -> Option<Plan> {
    match p {
        Plan::IndexNestLoop { join: JoinType::Inner, left, table, qual, left_width, right_width, rel, .. } => Some(Plan::NestLoop {
            join: JoinType::Inner,
            left: Box::new(without_lookups(left).unwrap_or_else(|| (**left).clone())),
            right: Box::new(Plan::SeqScan { table: table.clone(), rel: rel.clone() }),
            qual: qual.clone(),
            left_width: *left_width,
            right_width: *right_width,
        }),
        Plan::NestLoop { join: JoinType::Inner, left, right, qual, left_width, right_width } => {
            let (l, r) = (without_lookups(left), without_lookups(right));
            if l.is_none() && r.is_none() {
                return None;
            }
            Some(Plan::NestLoop {
                join: JoinType::Inner,
                left: Box::new(l.unwrap_or_else(|| (**left).clone())),
                right: Box::new(r.unwrap_or_else(|| (**right).clone())),
                qual: qual.clone(),
                left_width: *left_width,
                right_width: *right_width,
            })
        }
        _ => None,
    }
}

fn children(p: &mut Plan, f: &mut dyn FnMut(&mut Plan)) {
    match p {
        Plan::Append(a) => a.parts.iter_mut().for_each(|x| f(&mut x.plan)),
        Plan::NestLoop { left, right, .. } | Plan::Lateral { left, right, .. } | Plan::SetOp { left, right, .. } => {
            f(left);
            f(right);
        }
        Plan::RecursiveUnion { nonrec, rec, .. } => {
            f(nonrec);
            f(rec);
        }
        Plan::IndexNestLoop { left, .. } | Plan::LateralFunction { left, .. } => f(left),
        Plan::Filter { input, .. }
        | Plan::OneTimeFilter { input, .. }
        | Plan::Agg { input, .. }
        | Plan::Project { input, .. }
        | Plan::WindowAgg { input, .. }
        | Plan::Unique { input, .. }
        | Plan::DistinctOn { input, .. }
        | Plan::Sort { input, .. }
        | Plan::Limit { input, .. }
        | Plan::LockRows { input, .. }
        | Plan::Trim { input, .. } => f(input),
        Plan::DiamondJoin { .. }
        | Plan::Result
        | Plan::SeqScan { .. }
        | Plan::SubqueryScan { .. }
        | Plan::Values { .. }
        | Plan::ValuesScan { .. }
        | Plan::FunctionScan { .. }
        | Plan::WorkTableScan { .. }
        | Plan::IndexScan { .. } => {}
    }
}

/// The ids of the values of a class. Values that compare as equal have the
/// same id.
enum Ids {
    Int(HashMap<i64, Id, Mix>),
    Text(HashMap<String, Id>),
    /// other types, by btree's comparison
    Other(BTreeMap<Key, Id>),
}

impl Ids {
    fn new() -> Self {
        Ids::Int(HashMap::default())
    }

    /// The id of a value that is not NULL. If it is new it gets one, or
    /// None with `known`.
    fn get(&mut self, d: Datum, known: bool) -> PgResult<Option<Id>> {
        // the first value tells which kind it is; if others differ (they
        // can only be of types that compare with it) none is special
        let int = |d: &Datum| match d {
            Datum::Int2(_) | Datum::Int4(_) | Datum::Int8(_) => d.as_i64(),
            _ => None,
        };
        let fits = match self {
            Ids::Int(_) => int(&d).is_some(),
            Ids::Text(_) => matches!(d, Datum::Text(_)),
            Ids::Other(_) => true,
        };
        if !fits {
            *self = match std::mem::replace(self, Ids::new()) {
                Ids::Int(m) if m.is_empty() && matches!(d, Datum::Text(_)) => Ids::Text(HashMap::new()),
                Ids::Int(m) => Ids::Other(m.into_iter().map(|(v, id)| (Key(vec![Datum::Int8(v)]), id)).collect()),
                Ids::Text(m) => Ids::Other(m.into_iter().map(|(v, id)| (Key(vec![Datum::Text(v)]), id)).collect()),
                other => other,
            };
        }
        let next = |len: usize| Id::try_from(len).map_err(|_| too_many());
        Ok(match (self, d) {
            (Ids::Int(m), d) => {
                let v = int(&d).expect("an integer");
                match m.get(&v) {
                    Some(id) => Some(*id),
                    None if known => None,
                    None => {
                        let id = next(m.len())?;
                        m.insert(v, id);
                        Some(id)
                    }
                }
            }
            (Ids::Text(m), Datum::Text(v)) => match m.get(&v) {
                Some(id) => Some(*id),
                None if known => None,
                None => {
                    let id = next(m.len())?;
                    m.insert(v, id);
                    Some(id)
                }
            },
            (Ids::Other(m), d) => {
                let k = Key(vec![d]);
                match m.get(&k) {
                    Some(id) => Some(*id),
                    None if known => None,
                    None => {
                        let id = next(m.len())?;
                        m.insert(k, id);
                        Some(id)
                    }
                }
            }
            (Ids::Text(_), _) => unreachable!("not text"),
        })
    }
}

fn too_many() -> PgError {
    PgError::new(code::PROGRAM_LIMIT_EXCEEDED, "too many rows in a join")
}

/// The tables of a running join
struct State<'a> {
    spec: &'a Spec,
    joiner: Joiner<'a>,
    ids: Vec<Ids>,
    rows: Vec<Vec<Row>>,
    /// the ids of the row at hand
    at: Vec<Id>,
}

impl<'a> State<'a> {
    /// Can the row be part of the result? Its ids are left in `at`.
    fn lookup(&mut self, rel: usize, row: &Row, ctx: &ExecCtx, outer: Option<&Outer>) -> PgResult<bool> {
        self.at.clear();
        for (&class, exprs) in self.spec.shape.classes[rel].iter().zip(&self.spec.keys[rel]) {
            let known = rel == self.spec.shape.root() || self.spec.shape.known_below(rel, class);
            let mut first = None;
            for e in exprs {
                let d = eval(e, row, ctx, outer)?;
                // a NULL key joins with nothing
                if d.is_null() {
                    return Ok(false);
                }
                let id = self.ids[class].get(d, known || first.is_some())?;
                let Some(id) = id else { return Ok(false) };
                if first.is_some_and(|f| f != id) {
                    return Ok(false);
                }
                first = Some(id);
            }
            self.at.push(first.expect("an expression"));
        }
        Ok(self.joiner.survives(rel, &self.at))
    }

    /// The tables of all relations but the driver. False: one is empty, and
    /// so is the result.
    fn build(&mut self, rels: &[&Plan], ctx: &ExecCtx, outer: Option<&Outer>) -> PgResult<bool> {
        for &rel in self.spec.shape.order[1..].iter().rev() {
            run(rels[rel], ctx, outer, &mut |row| {
                crate::interrupt::check_for_interrupts()?;
                if self.lookup(rel, &row, ctx, outer)? {
                    if !self.joiner.push(rel, &self.at) {
                        return Err(too_many());
                    }
                    self.rows[rel].push(row);
                }
                Ok(true)
            })?;
            if self.joiner.is_empty(rel) {
                return Ok(false);
            }
        }
        Ok(true)
    }
}

/// Run the driver, and `each` for those of its rows that have a match in
/// each relation next to it. False: `each` wants no more.
fn drive(tree: &Plan, spec: &Spec, ctx: &ExecCtx, outer: Option<&Outer>, each: &mut dyn FnMut(&mut State, Row) -> PgResult<bool>) -> PgResult<bool> {
    let rels = relations(tree);
    let classes = spec.shape.classes.iter().flatten().max().map_or(0, |m| m + 1);
    let mut state =
        State { spec, joiner: Joiner::new(&spec.shape), ids: (0..classes).map(|_| Ids::new()).collect(), rows: vec![vec![]; rels.len()], at: vec![] };
    let (mut built, mut empty) = (false, false);
    let more = run(rels[0], ctx, outer, &mut |row| {
        crate::interrupt::check_for_interrupts()?;
        // the others run when the driver has a row, as in a hash join
        if !built {
            built = true;
            empty = !state.build(&rels, ctx, outer)?;
            if empty {
                return Ok(false);
            }
        }
        if state.lookup(0, &row, ctx, outer)? { each(&mut state, row) } else { Ok(true) }
    })?;
    Ok(more || empty)
}

/// Makes the joined row as its parts are bound
struct Output<'a, 's> {
    spec: &'a Spec,
    rows: &'a [Vec<Row>],
    row: &'a mut Row,
    ctx: &'a ExecCtx<'a>,
    outer: Option<&'a Outer<'a>>,
    sink: &'a mut Sink<'s>,
}

impl Consumer for Output<'_, '_> {
    type Error = PgError;
    fn bind(&mut self, rel: usize, row: usize) {
        let from = &self.rows[rel][row];
        let at = self.spec.offsets[rel];
        self.row[at..at + from.len()].clone_from_slice(from);
    }
    fn check(&mut self, rel: usize) -> PgResult<bool> {
        crate::interrupt::check_for_interrupts()?;
        for &n in &self.spec.checks[rel] {
            if eval(&self.spec.rest[n], self.row, self.ctx, self.outer)? != Datum::Bool(true) {
                return Ok(false);
            }
        }
        Ok(true)
    }
    fn emit(&mut self) -> PgResult<bool> {
        (self.sink)(self.row.clone())
    }
}

pub fn exec(tree: &Plan, spec: &Spec, ctx: &ExecCtx, outer: Option<&Outer>, sink: &mut Sink) -> PgResult<bool> {
    let mut joined = vec![Datum::Null; spec.width];
    drive(tree, spec, ctx, outer, &mut |state, row| {
        for (to, d) in joined[spec.offsets[0]..].iter_mut().zip(row) {
            *to = d;
        }
        let State { joiner, rows, .. } = state;
        let mut out = Output { spec, rows, row: &mut joined, ctx, outer, sink: &mut *sink };
        if !out.check(0)? {
            return Ok(true);
        }
        joiner.expand(&mut out)
    })
}

/// Are the aggregates of a join all `count(*)`, for which its rows need not
/// be made?
pub(crate) fn only_counts(spec: &Spec, aggs: &[AggSpec], ctx: &ExecCtx) -> bool {
    const COUNT_STAR: u32 = 2803;
    let star = |a: &AggSpec| a.def.aggfnoid == COUNT_STAR && a.filter.is_none() && !a.distinct && a.order.is_empty();
    // (EXPLAIN ANALYZE shows the rows of the join)
    ctx.instr.is_none() && spec.shape.acyclic && spec.rest.is_empty() && !aggs.is_empty() && aggs.iter().all(star)
}

/// `count(*)` of a join (eager aggregation): the rows need not be made if
/// it is acyclic and has no other conditions
pub fn exec_count(input: &Plan, aggs: &[AggSpec], ctx: &ExecCtx, outer: Option<&Outer>) -> Option<PgResult<Row>> {
    let Plan::DiamondJoin { tree, spec } = input else { return None };
    if !only_counts(spec, aggs, ctx) {
        return None;
    }
    let mut total = 0i64;
    let r = drive(tree, spec, ctx, outer, &mut |state, _| {
        let n = state.joiner.count().and_then(|n| i64::try_from(n).ok());
        total = n.and_then(|n| total.checked_add(n)).ok_or_else(|| int_range(&DataType::Int8))?;
        Ok(true)
    });
    Some(r.map(|_| vec![Datum::Int8(total); aggs.len()]))
}
