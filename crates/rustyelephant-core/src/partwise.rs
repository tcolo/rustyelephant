//! Joins of partitioned tables, one pair of partitions after the other.
//!
//! PostgreSQL plans them with relations of their own for the partitions and
//! the joins of these. Here a second `Planner` has them: the same leaves and
//! classes, but in the place of each partitioned table one partition of it.
//! `picked` says which; a join of other partitions needs another planner.
//! The paths of one can be used by any other that has the same partitions in
//! the places that the path reads.
//!
//! Ported from joinrels.c, relnode.c, allpaths.c and pathnode.c of
//! PostgreSQL.
//!
//! Portions Copyright (c) 1996-2026, PostgreSQL Global Development Group
//! Portions Copyright (c) 1994, Regents of the University of California

use super::*;
use crate::partition::PartDesc;
use crate::partmerge::{self, Bounds, Pairs};

/// A partitioned table, before its partitions are planned
pub(super) struct Source {
    pub append: Append,
    /// conditions on it, over global columns
    pub quals: Vec<BExpr>,
    /// the partitions that are read
    pub live: BTreeSet<u32>,
}

/// The relations of one combination of partitions
pub(super) struct Kid<'a> {
    pub planner: Planner<'a>,
    picked: Vec<Option<usize>>,
    base: Vec<Option<Rc<Rel>>>,
}

/// How a relation or join is partitioned (part_scheme and what belongs to
/// it)
pub(super) struct Parts {
    scheme: Arc<PartDesc>,
    /// partexprs, nullable_partexprs: of each key
    keys: Vec<(Vec<BExpr>, Vec<BExpr>)>,
    /// None: not known yet
    bounds: Option<Bounds>,
    merged: bool,
    /// its partitions cannot be joined (nparts = 0): but what is joined with
    /// it may still be partitioned by another order of the joins
    failed: bool,
    /// part_rels (None: it is not read)
    segments: Vec<Option<Segment>>,
}

struct Segment {
    /// which partition of each partitioned table
    picks: Vec<(usize, usize)>,
    kid: usize,
    /// of a join
    rel: Option<Rc<Rel>>,
}

/// A partitioned table that is read by values of other relations: a path of
/// an Append with parameters
pub(super) struct Spread {
    pub leaf: usize,
    /// the conditions of the join that its parts check (ppi_clauses)
    pub all: Vec<Rc<Clause>>,
    /// by the planner of each
    parts: Vec<(Vec<usize>, Part)>,
    pub cost: Cost,
    pub disabled: u32,
}

/// The scan of one part: by an index of these or as a whole
#[derive(Clone)]
struct Part {
    index: Option<(usize, ScanOrder)>,
    loops: f64,
    cost: Cost,
    disabled: u32,
}

/// The table that a part reads
fn table_of(p: &Plan) -> Option<&str> {
    match p {
        Plan::SeqScan { table, .. } => Some(table),
        Plan::Filter { input, .. } => table_of(input),
        _ => None,
    }
}

/// create_join_clause(): what follows from an equivalence class is made
/// anew for a partition. Its column comes first if an index has it (`own`),
/// otherwise last
fn turned(c: &Rc<Clause>, leaf: usize, own: bool) -> Rc<Clause> {
    match (&c.expr, &c.node, c.sides) {
        (BExpr::Cmp { op: CmpOp::Eq, left, right }, Node::OpExpr { .. }, Some(s)) if (if own { s.right } else { s.left }) == bit(leaf) && s.left_class == s.right_class => {
            let expr = BExpr::Cmp { op: CmpOp::Eq, left: right.clone(), right: left.clone() };
            let sides = Some(Sides { left: s.right, right: s.left, left_class: s.right_class, right_class: s.left_class });
            Rc::new(Clause { node: c.node.clone(), expr, rels: c.rels, required: c.required, sides, delayed: c.delayed, pushed: c.pushed, outer: c.outer, cost: c.cost })
        }
        _ => c.clone(),
    }
}

/// The type by which a partition key is compared (partopcintype)
fn key_type(t: &DataType) -> DataType {
    match t {
        DataType::Varchar(_) => DataType::Text,
        DataType::Char(_) => DataType::Char(0),
        DataType::Numeric(_) => DataType::Numeric(None),
        t => t.clone(),
    }
}

/// find_partition_scheme(): do both have the same?
fn same_scheme(a: &PartDesc, b: &PartDesc) -> bool {
    a.strategy == b.strategy && a.key.len() == b.key.len() && a.key.iter().zip(&b.key).all(|(x, y)| key_type(&x.ty) == key_type(&y.ty) && x.call.is_none() && y.call.is_none())
}

/// Is there a reference to the whole row of the relation with these columns?
fn whole_row(e: &BExpr, columns: std::ops::Range<usize>) -> bool {
    let mut found = false;
    e.transform(&mut |x| {
        if let BExpr::Row(items, info) = x {
            found |= info.typ != 0 && items.len() == columns.len() && items.len() > 1 && items.iter().zip(columns.clone()).all(|(i, c)| *i == BExpr::Column(c));
        }
        None
    });
    found
}

/// expand_single_inheritance_child(): partition `j` of a table or one that
/// inherits from it; and where its columns have those of the table
fn member(cat: &Catalog, a: &Append, j: usize) -> (Plan, Vec<BExpr>) {
    let width = a.rel.cols.len();
    let step = a.steps.first();
    let oid = step.map_or_else(|| a.parts[j].oid, |t| t.desc.parts[j].0);
    if let Some(p) = a.parts.iter().find(|p| p.oid == oid) {
        let at = |c: usize| if c == width { BExpr::Const(Datum::Oid(oid)) } else { BExpr::Column(p.map.as_ref().map_or(c, |m| m[c])) };
        return (p.plan.clone(), (0..=width).map(at).collect());
    }
    // it has partitions itself
    let mut steps: Vec<PruneStep> = Vec::new();
    for t in &a.steps {
        if t.desc.oid == oid || steps.iter().any(|a| a.desc.parts.iter().any(|p| p.0 == t.desc.oid)) {
            steps.push(t.clone());
        }
    }
    let mut rel = a.rel.clone();
    if let Some(t) = cat.table_by_oid(oid).filter(|_| steps.first().is_some_and(|s| s.map.is_none())) {
        Arc::make_mut(&mut rel).name = t.name.clone();
    }
    let parts = a.parts.iter().filter(|p| step.is_some_and(|t| t.below[j].contains(&p.oid))).cloned().collect();
    let sub = Append { parts, rel, tag: a.tag, steps, removed: 0, joined: None, order: vec![], merge: false, within: true, arms: false, parallel: 0, alone: 0, places: vec![] };
    (Plan::Append(Box::new(sub)), (0..=width).map(BExpr::Column).collect())
}

impl Tree {
    fn map(self, f: &dyn Fn(&BExpr) -> BExpr) -> Tree {
        let shape = match self.shape {
            Shape::Leaf(i) => Shape::Leaf(i),
            Shape::Join { join, left, right, on } => Shape::Join { join, left: Box::new(left.map(f)), right: Box::new(right.map(f)), on: on.iter().map(f).collect() },
        };
        Tree { shape, above: self.above.iter().map(f).collect() }
    }
}

impl Flat<'_> {
    /// With one partition in the place of each of these tables
    pub(super) fn only(&mut self, tree: Tree, out: Vec<BExpr>, picks: &[(usize, usize)]) -> (Tree, Vec<BExpr>) {
        let mut origin: Vec<BExpr> = Vec::new();
        let mut columns = 0;
        let mut quals: Vec<Vec<BExpr>> = Vec::new();
        for (i, l) in self.leaves.iter_mut().enumerate() {
            let mut own: Vec<BExpr> = std::mem::take(&mut l.quals);
            // (a filter that an outer join keeps there)
            if let Plan::Filter { input, qual } = &mut l.plan
                && matches!(**input, Plan::Append(_))
            {
                own.extend(conjuncts(qual).into_iter().map(|q| q.map_columns(&|c| c + l.offset)));
                l.plan = std::mem::replace(&mut **input, Plan::Result);
            }
            quals.push(own);
            let pick = picks.iter().find(|p| p.0 == i).map(|p| p.1);
            match (&l.plan, pick) {
                (Plan::Append(a), Some(j)) => {
                    let (plan, c) = member(self.cat, a, j);
                    origin.extend(c.iter().map(|e| e.map_columns(&|c| c + columns)));
                    l.width = optimizer::width_of(&plan).unwrap_or(l.width);
                    l.plan = plan;
                }
                _ => origin.extend((0..l.width).map(|c| BExpr::Column(c + columns))),
            }
            l.offset = columns;
            columns += l.width;
        }
        self.columns = columns;
        let new = |e: &BExpr| substitute(e, &origin);
        for (l, q) in self.leaves.iter_mut().zip(quals) {
            if !l.refs.is_empty() {
                l.plan = move_marks(&l.plan, &|c| origin[c].clone());
                l.refs = marks(&l.plan);
            }
            l.quals = q.iter().map(new).collect();
        }
        (tree.map(&new), out.iter().map(new).collect())
    }
}

/// The scans of a plan, in the order in which `build()` meets them
pub fn scans<'p>(p: &'p Plan, out: &mut Vec<&'p Arc<crate::plan::Rel>>) {
    match p {
        Plan::SeqScan { rel, .. } | Plan::IndexScan { rel, .. } => out.push(rel),
        Plan::IndexNestLoop { left, rel, .. } => {
            scans(left, out);
            out.push(rel);
        }
        Plan::NestLoop { left, right, .. } => {
            scans(left, out);
            scans(right, out);
        }
        Plan::PartNestLoop(j) => {
            scans(&j.left, out);
            scans(&j.right.plan, out);
        }
        Plan::Append(a) => {
            match &a.joined {
                Some(j) => out.extend(j.tables.iter().map(|t| &t.0)),
                None if a.parts.len() != 1 => out.push(&a.rel),
                None => {}
            }
            a.parts.iter().for_each(|p| scans(&p.plan, out));
        }
        Plan::Filter { input, .. } | Plan::OneTimeFilter { input, .. } | Plan::Project { input, .. } | Plan::Sort { input, .. } | Plan::Unique { input, .. } | Plan::DistinctOn { input, .. } | Plan::Agg { input, .. } => scans(input, out),
        _ => {}
    }
}

impl<'a> Planner<'a> {
    /// The partitions of leaf `i`, if joins of them could be of use
    pub(super) fn leaf_parts(&self, i: usize) -> Option<Parts> {
        if !(self.s.enable.partwise_join || self.s.enable.partwise_agg) || self.whole & bit(i) != 0 {
            return None;
        }
        // (a constant takes the place of tableoid, which an outer join would
        // have to make NULL)
        let oid = self.leaves[i].offset + self.leaves[i].width - 1;
        if self.needed[oid] & !bit(i) != 0 && self.specials.iter().any(|s| s.nulls() & bit(i) != 0) {
            return None;
        }
        let s = self.sources[i].as_ref()?;
        let step = s.append.steps.first()?;
        let offset = self.leaves[i].offset;
        // (the key is over the columns of the partitioned table)
        let above = |c: usize| step.map.as_ref().map_or(Some(c), |m| m.iter().position(|x| *x == c)).map(|c| c + offset);
        let mut keys = Vec::new();
        for k in &step.desc.key {
            if row_columns(&k.expr).into_iter().any(|c| above(c).is_none()) {
                return None;
            }
            keys.push((vec![key_core(&k.expr.map_columns(&|c| above(c).unwrap_or(0))).clone()], vec![]));
        }
        let segments = step.below.iter().enumerate().map(|(j, b)| b.iter().any(|o| s.live.contains(o)).then(|| Segment { picks: vec![(i, j)], kid: 0, rel: None })).collect();
        Some(Parts { scheme: step.desc.clone(), keys, bounds: Some(Bounds::of(&step.desc)), merged: false, failed: false, segments })
    }

    /// group_by_has_partkey(), and the partitions
    pub(super) fn group_parts(&self, top: &Rel, keys: &[BExpr], out: &[BExpr]) -> Option<Grouped> {
        let parts = top.parts.as_ref().filter(|p| !p.failed && p.bounds.is_some() && !top.is_dummy())?;
        let keys: Vec<BExpr> = keys.iter().map(|k| substitute(k, out)).collect();
        let full = parts.keys.iter().all(|(plain, _)| keys.iter().any(|k| plain.contains(key_core(k))));
        let live = parts.segments.iter().flatten().filter(|s| s.rel.as_ref().is_none_or(|r| !r.is_dummy())).map(|s| s.picks.clone()).collect();
        let mut tables = Vec::new();
        for (i, l) in self.leaves.iter().enumerate() {
            let rel = match &self.sources[i] {
                Some(s) => s.append.rel.clone(),
                // (a join that is not needed)
                None => Arc::new(crate::plan::Rel { cols: vec![(String::new(), DataType::Text); l.width.saturating_sub(1)], ..Default::default() }),
            };
            tables.push((rel, self.est.rels[i].tuples, self.est.rels[i].rows));
        }
        Some(Grouped { parts: live, tables, full })
    }

    /// Which relations are read as whole rows?
    pub(super) fn whole_rows<'e>(&self, exprs: impl Iterator<Item = &'e BExpr>) -> Rels {
        let mut found = 0;
        for e in exprs {
            for (i, l) in self.leaves.iter().enumerate().filter(|(_, l)| matches!(l.plan, Plan::Append(_))) {
                if found & bit(i) == 0 && whole_row(e, l.offset..l.offset + l.width - 1) {
                    found |= bit(i);
                }
            }
        }
        found
    }

    // ------------------------------------------------------------------
    // relnode.c
    // ------------------------------------------------------------------

    /// build_joinrel_partition_info()
    pub(super) fn joined_parts(&self, a: &Rel, b: &Rel, join: JoinType, clauses: &[Rc<Clause>]) -> Option<Parts> {
        let (x, y) = (a.parts.as_ref()?, b.parts.as_ref()?);
        if !self.s.enable.partwise_join || !same_scheme(&x.scheme, &y.scheme) || !self.keys_equal(a, b, x, y, join, clauses) {
            return None;
        }
        // set_joinrel_partition_key_exprs()
        let keys = x
            .keys
            .iter()
            .zip(&y.keys)
            .map(|((o, on), (i, inn))| {
                let join_lists = |l: &[&Vec<BExpr>]| l.iter().flat_map(|v| v.iter().cloned()).collect::<Vec<_>>();
                match join {
                    JoinType::Semi | JoinType::Anti => (o.clone(), on.clone()),
                    JoinType::Left => (o.clone(), join_lists(&[i, on, inn])),
                    JoinType::Full => {
                        let mut all = join_lists(&[o, i, on, inn]);
                        let ty = |e: &BExpr| if let BExpr::Column(c) = e { self.types[*c].clone() } else { DataType::Text };
                        for l in o.iter().chain(on) {
                            for r in i.iter().chain(inn) {
                                all.push(BExpr::Func { func: ScalarFunc::Coalesce, args: vec![l.clone(), r.clone()], ty: ty(l) });
                            }
                        }
                        (vec![], all)
                    }
                    _ => (join_lists(&[o, i]), join_lists(&[on, inn])),
                }
            })
            .collect();
        Some(Parts { scheme: x.scheme.clone(), keys, bounds: None, merged: false, failed: false, segments: vec![] })
    }

    /// have_partkey_equi_join()
    fn keys_equal(&self, a: &Rel, b: &Rel, x: &Parts, y: &Parts, join: JoinType, clauses: &[Rc<Clause>]) -> bool {
        // match_expr_to_partition_keys()
        let place = |p: &Parts, e: &BExpr| {
            let e = key_core(e);
            p.keys.iter().position(|(plain, nullable)| {
                plain.iter().chain(nullable).any(|k| match (k, e) {
                    // (its type does not matter)
                    (BExpr::Func { func: ScalarFunc::Coalesce, args: a, .. }, BExpr::Func { func: ScalarFunc::Coalesce, args: b, .. }) => a.len() == b.len() && a.iter().zip(b).all(|(a, b)| a == key_core(b)),
                    (k, e) => k == e,
                })
            })
        };
        let mut known = vec![false; x.keys.len()];
        for c in clauses.iter().filter(|c| !outer_kind(join) || !c.pushed) {
            let (Some(s), BExpr::Cmp { op: CmpOp::Eq, left, right }) = (c.sides, &c.expr) else { continue };
            let (l, r) = if within(s.left, a.rels) && within(s.right, b.rels) {
                (left, right)
            } else if within(s.left, b.rels) && within(s.right, a.rels) {
                (right, left)
            } else {
                continue;
            };
            if let (Some(i), Some(j)) = (place(x, l), place(y, r))
                && i == j
            {
                known[i] = true;
            }
        }
        // exprs_known_equal()
        known.iter().enumerate().all(|(k, known)| *known || self.classes.iter().filter(|c| c.merged.is_none()).any(|c| x.keys[k].0.iter().any(|e| c.members.iter().any(|m| *key_core(&m.0) == *e)) && y.keys[k].0.iter().any(|e| c.members.iter().any(|m| *key_core(&m.0) == *e))))
    }

    // ------------------------------------------------------------------
    // The partitions' relations
    // ------------------------------------------------------------------

    /// A planner that has these partitions
    fn kid_with(&self, kids: &mut Vec<Kid<'a>>, picks: &[(usize, usize)]) -> usize {
        let at = kids.iter().position(|k| picks.iter().all(|(l, j)| k.picked[*l].is_none_or(|p| p == *j))).unwrap_or_else(|| {
            kids.push(self.kid());
            kids.len() - 1
        });
        for (l, j) in picks {
            if kids[at].picked[*l].is_none() {
                self.pick(&mut kids[at], *l, *j);
            }
        }
        at
    }

    fn kid(&self) -> Kid<'a> {
        let mut leaves = Vec::new();
        let mut origin = Vec::new();
        let mut columns = 0;
        for (i, l) in self.leaves.iter().enumerate() {
            let more = self.sources[i].iter().flat_map(|s| &s.append.parts).filter_map(|p| optimizer::width_of(&p.plan)).max().unwrap_or(0);
            leaves.push(Leaf { plan: Plan::Result, width: 0, offset: columns, quals: vec![], order: vec![], refs: vec![], place: vec![] });
            // (a place that stands for a partition has room for others, too)
            let room = self.leaves.get(i + 1).map_or(self.needed.len(), |n| n.offset) - l.offset;
            origin.extend((0..room).map(|c| BExpr::Column(columns + c)));
            columns += room.max(more);
        }
        let n = leaves.len();
        // (the columns of the others, by which it is looked up)
        let mut types = vec![DataType::Text; columns];
        for (c, e) in origin.iter().enumerate() {
            if let (BExpr::Column(x), Some(t)) = (e, self.types.get(c)) {
                types[*x] = t.clone();
            }
        }
        let new = |e: &BExpr| substitute(e, &origin);
        let classes: Vec<Class> = self.classes.iter().map(|c| Class { members: c.members.iter().map(|m| (new(&m.0), m.1)).collect(), sources: c.sources.iter().map(new).collect(), constant: c.constant.clone(), below: c.below, merged: c.merged, never: c.never }).collect();
        let planner = Planner {
            cat: self.cat,
            s: self.s,
            conf: self.conf.clone(),
            types,
            est: Estimator { rels: vec![RelInfo::default(); n], ..Default::default() },
            tables: vec![None; n],
            scans: (0..n).map(|_| None).collect(),
            clauses: self.clauses.clone(),
            specials: self.specials.clone(),
            made: HashMap::default(),
            dummies: BTreeSet::new(),
            tlists: HashMap::default(),
            uniques: HashMap::default(),
            order: self.order.clone(),
            any: self.any,
            needed: vec![0; columns],
            startup: self.startup,
            sources: (0..n).map(|_| None).collect(),
            kids: vec![],
            origin,
            whole: self.whole,
            fraction: self.fraction,
            bound: self.bound,
            all: self.all,
            keys: None,
            grouped: None,
            lateral: vec![0; self.leaves.len()],
            given: vec![vec![]; self.leaves.len()],
            implied: vec![],
            arms: vec![],
            both: self.both,
            lost: false,
            again: HashMap::default(),
            eager: None,
            parallel: self.parallel,
            members: self.members,
            loop_now: std::cell::Cell::new(1.0),
            looks: Default::default(),
            loops: Some(self.loops.clone().unwrap_or_else(|| Rc::new((0..n).map(|l| (0..n).map(|i| self.loop_rows(l, i)).collect()).collect()))),
            leaves,
            known: classes.len(),
            classes,
        };
        Kid { planner, picked: vec![None; n], base: vec![None; n] }
    }

    /// build_simple_rel() of partition `j` of leaf `leaf`, and its paths
    fn pick(&self, kid: &mut Kid<'a>, leaf: usize, j: usize) {
        let s = self.sources[leaf].as_ref().expect("a partitioned table");
        let (from, width) = (self.leaves[leaf].offset, self.leaves[leaf].width);
        let k = &mut kid.planner;
        let to = k.leaves[leaf].offset;
        let (plan, columns) = member(self.cat, &s.append, j);
        let columns: Vec<BExpr> = columns.iter().map(|e| e.map_columns(&|c| c + to)).collect();
        let own = optimizer::width_of(&plan).unwrap_or(width);
        if let Some(t) = column_types(&plan, own) {
            t.into_iter().enumerate().for_each(|(c, t)| k.types[to + c] = t);
        }
        for (c, e) in columns.iter().enumerate() {
            if let BExpr::Column(x) = e {
                k.needed[*x] = self.needed[from + c];
            }
            k.origin[from + c] = e.clone();
        }
        let mut quals: Vec<BExpr> = s.quals.iter().map(|q| substitute(q, &k.origin)).collect();
        // (the conditions of an arm of UNION ALL)
        let plan = match plan {
            Plan::Filter { input, qual } => {
                quals.splice(0..0, conjuncts(&qual).into_iter().map(|q| q.map_columns(&|c| c + to)));
                *input
            }
            p => p,
        };
        k.leaves[leaf] = Leaf { plan, width: own, offset: to, quals, order: vec![], refs: vec![], place: vec![] };
        let here = bit(leaf);
        for (i, c) in self.classes[..k.known].iter().enumerate() {
            for (m, x) in c.members.iter().enumerate().filter(|(_, x)| x.1 & here != 0) {
                k.classes[i].members[m].0 = substitute(&x.0, &k.origin);
            }
            k.classes[i].sources = c.sources.iter().map(|e| substitute(e, &k.origin)).collect();
        }
        for (i, c) in self.clauses.iter().enumerate().filter(|(_, c)| c.rels & here != 0) {
            let expr = substitute(&c.expr, &k.origin);
            k.clauses[i] = Rc::new(Clause { node: k.node(&expr), expr, rels: c.rels, required: c.required, sides: c.sides, delayed: c.delayed, pushed: c.pushed, outer: c.outer, cost: c.cost });
        }
        for (i, x) in self.specials.iter().enumerate() {
            k.specials[i].unique = x.unique.as_ref().and_then(|u| u.iter().map(|c| if let BExpr::Column(n) = k.origin[*c] { Some(n) } else { None }).collect());
        }
        k.tlists.insert(here, self.tlist_below(k, here));
        k.members |= here;
        let mut rel = k.base(leaf);
        // (foreign keys are those of the tables that the query names)
        k.tables[leaf] = None;
        k.rescan(leaf, &mut rel);
        kid.picked[leaf] = Some(j);
        kid.base[leaf] = Some(Rc::new(rel));
        let all = (0..kid.picked.len()).filter(|i| kid.picked[*i].is_some()).fold(0, |a, i| a | bit(i));
        kid.planner.indexed_clauses(all);
    }

    /// build_child_join_reltarget()
    fn tlist_below(&self, kid: &Planner, rels: Rels) -> Vec<usize> {
        self.tlists.get(&rels).into_iter().flatten().filter_map(|c| if let BExpr::Column(n) = kid.origin[*c] { Some(n) } else { None }).collect()
    }

    // ------------------------------------------------------------------
    // allpaths.c: an Append whose parts take values of other relations
    // ------------------------------------------------------------------

    /// The planner that a path is of
    fn at(&self, route: &[usize]) -> &Planner<'a> {
        route.iter().fold(self, |p, k| &p.kids[*k].planner)
    }

    /// The partitions of a leaf, each with the planner that has it and with
    /// the conditions of a join as they are there. False: not all can be
    /// scanned
    fn reach(&mut self, leaf: usize, on: &[Rc<Clause>], route: &mut Vec<usize>, out: &mut Vec<(Vec<usize>, Vec<Rc<Clause>>)>) -> bool {
        if self.scans[leaf].is_some() {
            out.push((route.clone(), on.to_vec()));
            return true;
        }
        let Some(s) = &self.sources[leaf] else { return false };
        let there: Vec<usize> = match s.append.steps.first() {
            Some(t) => (0..t.below.len()).filter(|j| t.below[*j].iter().any(|o| s.live.contains(o))).collect(),
            None => (0..s.append.parts.len()).filter(|j| s.live.contains(&s.append.parts[*j].oid)).collect(),
        };
        for j in there {
            let mut kids = std::mem::take(&mut self.kids);
            let k = self.kid_with(&mut kids, &[(leaf, j)]);
            self.kids = kids;
            if self.kids[k].base[leaf].as_ref().is_none_or(|r| r.is_dummy()) {
                continue;
            }
            let kid = &mut self.kids[k].planner;
            let there: Vec<Rc<Clause>> = on
                .iter()
                .map(|c| {
                    let c = turned(c, leaf, true);
                    let expr = substitute(&c.expr, &kid.origin);
                    Rc::new(Clause { node: kid.node(&expr), expr, rels: c.rels, required: c.required, sides: c.sides, delayed: c.delayed, pushed: c.pushed, outer: c.outer, cost: c.cost })
                })
                .collect();
            route.push(k);
            let all = kid.reach(leaf, &there, route, out);
            route.pop();
            if !all {
                return false;
            }
        }
        true
    }

    /// add_paths_to_append_rel(): for each set of relations whose values a
    /// path of a partition takes, a path that takes these for all of them.
    /// `with`: only those that use this condition
    pub(super) fn spreads(&mut self, inner: Rels, outer: Rels, on: &[Rc<Clause>], with: Option<&Rc<Clause>>) -> Vec<Rc<Spread>> {
        if inner.count_ones() != 1 {
            return vec![];
        }
        let leaf = inner.trailing_zeros() as usize;
        let Some(s) = &self.sources[leaf] else { return vec![] };
        let indexed = |p: &AppendPart| table_of(&p.plan).and_then(|t| self.cat.scanned(t)).is_some_and(|t| t.pk_columns().is_some() || !t.indexes.is_empty());
        if !on.iter().any(|q| q.rels & inner != 0 && q.rels & outer != 0) || !s.append.parts.iter().any(|p| s.live.contains(&p.oid) && indexed(p)) || s.quals.iter().any(optimizer::has_sublink) {
            return vec![];
        }
        let mut parts = Vec::new();
        if !self.reach(leaf, on, &mut vec![], &mut parts) || parts.is_empty() {
            return vec![];
        }
        let looks: Vec<Vec<Rc<Look>>> = parts.iter().map(|(route, on)| {
            // (what a BitmapOr would have to find is left out)
            let mut looks = self.at(route).lookups(inner, outer, on);
            looks.retain(|l| l.keys.len() == 1 || l.listed());
            looks
        }).collect();
        let place = |on: &[Rc<Clause>], q: &Rc<Clause>| on.iter().position(|x| Rc::ptr_eq(x, q));
        let with = with.and_then(|q| place(on, q));
        let mut sets: Vec<Rels> = Vec::new();
        for (l, (_, on)) in looks.iter().zip(&parts).flat_map(|(l, p)| l.iter().map(move |l| (l, p))) {
            if !sets.contains(&l.from) && with.is_none_or(|w| l.used.iter().any(|u| Rc::ptr_eq(u, &on[w]))) {
                sets.push(l.from);
            }
        }
        let mut out = Vec::new();
        for from in sets {
            let those: Vec<usize> = (0..on.len()).filter(|i| on[*i].rels & inner != 0 && within(on[*i].rels, inner | from) && !has_volatile(&on[*i].expr)).collect();
            if those.iter().any(|i| optimizer::has_sublink(&on[*i].expr)) {
                continue;
            }
            let of = |(k, (route, there)): (usize, &(Vec<usize>, Vec<Rc<Clause>>))| {
                let all: Vec<Rc<Clause>> = those.iter().map(|i| there[*i].clone()).collect();
                (route.clone(), self.at(route).cheapest_part(leaf, from, &all, &looks[k]))
            };
            let parts: Vec<(Vec<usize>, Part)> = parts.iter().enumerate().map(of).collect();
            let mut cost = Cost { startup: parts[0].1.cost.startup, width: self.width(inner), ..Default::default() };
            for (_, p) in &parts {
                cost.total += p.cost.total;
                cost.rows += p.cost.rows;
            }
            if parts.len() > 1 {
                cost.total += self.conf.cpu_tuple * 0.5 * cost.rows;
            }
            let disabled = parts.iter().map(|p| p.1.disabled).sum();
            out.push(Rc::new(Spread { leaf, all: those.iter().map(|i| on[*i].clone()).collect(), parts, cost, disabled }));
        }
        out
    }

    /// get_cheapest_parameterized_child_path()
    fn cheapest_part(&self, leaf: usize, from: Rels, all: &[Rc<Clause>], looks: &[Rc<Look>]) -> Part {
        let most = self.est.rels[leaf].rows;
        let before = |a: &Part, b: &Part| (a.disabled, a.cost.total) < (b.disabled, b.cost.total);
        // what it costs with the values that it takes already
        let mut paths: Vec<(Part, Option<Rc<Look>>)> = Vec::new();
        for l in looks.iter().filter(|l| within(l.from, from)) {
            let loops = self.loop_count(l);
            let (cost, bitmap, disabled) = self.look_cost(l, &l.all, loops, most, None);
            paths.push((Part { index: Some((l.index, if bitmap { ScanOrder::Table } else { ScanOrder::Forward })), loops, cost, disabled }, Some(l.clone())));
        }
        paths.push((self.with_conditions(leaf, None, &[]), None));
        for i in 0..self.scans[leaf].as_ref().expect("a table").choices.len() {
            for order in [ScanOrder::Forward, ScanOrder::Table] {
                paths.extend(self.plain_path(leaf, i, order).then(|| (self.with_conditions(leaf, Some((i, order)), &[]), None)));
            }
        }
        paths.sort_by(|a, b| (a.0.disabled, a.0.cost.total).partial_cmp(&(b.0.disabled, b.0.cost.total)).unwrap_or(std::cmp::Ordering::Equal));
        if let (p, Some(l)) = &paths[0]
            && l.from == from
        {
            return p.clone();
        }
        let mut best: Option<Part> = None;
        for (p, l) in paths {
            if best.as_ref().is_some_and(|b| !before(&p, b)) {
                continue;
            }
            // reparameterize_path()
            let p = match &l {
                Some(l) if l.from == from => p,
                Some(l) => {
                    let way = p.index.is_some_and(|i| i.1 == ScanOrder::Table);
                    let (cost, _, disabled) = self.look_cost(l, all, 1.0, most, Some(way));
                    Part { loops: 1.0, cost, disabled, ..p }
                }
                None => self.with_conditions(leaf, p.index, all),
            };
            if best.as_ref().is_none_or(|b| before(&p, b)) {
                best = Some(p);
            }
        }
        best.expect("a scan of the table")
    }

    /// Could the table be scanned that way without the values of others?
    fn plain_path(&self, leaf: usize, index: usize, order: ScanOrder) -> bool {
        let c = &self.scans[leaf].as_ref().expect("a table").choices[index];
        match order {
            ScanOrder::Table => c.ranges.is_some() && c.method != crate::opclasscmds::HASH,
            _ => !crate::opclasscmds::only_bitmaps(c.method) && (c.ranges.is_some() || c.only && c.method == crate::opclasscmds::BTREE),
        }
    }

    /// A scan that does not look for the values of other relations, but
    /// checks these conditions, too
    fn with_conditions(&self, leaf: usize, index: Option<(usize, ScanOrder)>, all: &[Rc<Clause>]) -> Part {
        let t = self.scans[leaf].as_ref().expect("a table");
        let info = &self.est.rels[leaf];
        let size = (info.tuples, info.pages);
        let width = self.width(bit(leaf));
        let found = if all.is_empty() { info.rows } else { self.found(leaf, all, info.rows) };
        let every = self.qual_cost(t.quals.iter().chain(all));
        let Some((i, order)) = index else {
            let cost = self.conf.seq_scan(size, self.conf.cpu_tuple, every, found);
            return Part { index, loops: 1.0, cost: Cost { width, ..cost }, disabled: u32::from(!self.s.enable.seqscan) };
        };
        let c = &t.choices[i];
        let conds: Vec<&Rc<Clause>> = c.used.iter().map(|&u| &t.quals[u]).chain(&c.extra).collect();
        let (ix, share, cor) = self.search(leaf, c, &conds, &[], 0, 1.0);
        let (cost, on) = if order == ScanOrder::Table {
            (self.conf.bitmap_scan(size, ix.1 + 0.1 * self.conf.cpu_operator * found, c.size.pages, share, every, 1.0, found), self.s.enable.bitmapscan)
        } else {
            let rest = self.qual_cost(t.quals.iter().enumerate().filter(|(k, _)| !c.used.contains(k) && !c.implied.contains(k)).map(|q| q.1).chain(all));
            (self.conf.index_scan(size, ix, c.size, share, cor, rest, 1.0, found, if c.only { 1.0 - info.seen } else { 1.0 }), self.s.enable.indexscan)
        };
        Part { index, loops: 1.0, cost: Cost { width, ..cost }, disabled: u32::from(!on) }
    }

    /// The plan of it, over the row that has the columns `left`, and how
    /// many times each part is expected to be read
    pub(super) fn build_spread(&self, s: &Spread, left: &[usize]) -> (crate::plan::Query, Vec<f64>) {
        let l = &self.leaves[s.leaf];
        let source = &self.sources[s.leaf].as_ref().expect("a partitioned table").append;
        let value = |c: usize| BExpr::OuterColumn { levels_up: 1, index: left.iter().position(|x| *x == c).expect("a column of the left side") };
        let here = |e: &BExpr, own: &dyn Fn(usize) -> BExpr| {
            let e = crate::rewrite::below(e, &|c| if (l.offset..l.offset + l.width).contains(&c) { own(c) } else { value(c) });
            optimizer::expr(optimizer::simplify_qual(e), self.cat, self.s)
        };
        let deeper = |e: &BExpr| crate::rewrite::below(e, &BExpr::Column);
        let mut parts = Vec::new();
        for (route, p) in &s.parts {
            let mut at = self;
            let mut columns: Vec<BExpr> = (0..self.needed.len()).map(BExpr::Column).collect();
            for r in route {
                at = &at.kids[*r].planner;
                // (the states of partial aggregates came later)
                columns = columns.iter().map(|e| if matches!(e, BExpr::Column(c) if *c >= at.origin.len()) { e.clone() } else { substitute(e, &at.origin) }).collect();
            }
            let offset = at.leaves[s.leaf].offset;
            let t = at.scans[s.leaf].as_ref().expect("a table");
            let Plan::SeqScan { table, rel } = &at.leaves[s.leaf].plan else { unreachable!() };
            let asked: Vec<BExpr> = s
                .all
                .iter()
                .map(|q| {
                    let own = |c: usize| columns[c].map_columns(&|x| x - offset);
                    let e = here(&turned(q, s.leaf, true).expr, &own);
                    let keyed = matches!(&e, BExpr::Cmp { left, .. } if t.choices.iter().any(|c| c.keys.iter().any(|k| optimizer::is_key(left, k))));
                    if keyed { e } else { here(&turned(q, s.leaf, false).expr, &own) }
                })
                .collect();
            let mut rel = rel.clone();
            // (adjust_appendrel_attrs() of the target list)
            let tlist = self.tlists.get(&bit(s.leaf)).map(|l| l.iter().filter_map(|c| if let BExpr::Column(x) = columns[*c] { Some(x - offset) } else { None }).collect());
            Arc::make_mut(&mut rel).tlist = tlist;
            let all: Vec<BExpr> = t.local.iter().map(deeper).chain(asked.iter().cloned()).collect();
            let ranges = p.index.and_then(|(i, order)| {
                let c = &t.choices[i];
                let mut given = optimizer::promotable(all.iter().collect());
                let sorted = c.method == crate::opclasscmds::BTREE;
                let more: Vec<BExpr> = if sorted { given.iter().flat_map(|q| c.keys.iter().enumerate().flat_map(|(i, k)| optimizer::derived(t.table, &c.name, q, i, k))).collect() } else { vec![] };
                given.extend(more.iter());
                let found = if sorted { optimizer::ranges_for_keys(&c.keys, &given) } else { optimizer::searches_for_keys(c.method, &c.classes, &c.keys, &given) };
                let whole = || (sorted || c.pred.len() + c.implied.len() > 0).then(|| vec![KeyRangeExpr { prefix: vec![], lower: None, upper: None, not_null: false, nulls: 0, checks: vec![], search: vec![] }]);
                Some((c, order, found.map(|f| f.0).or_else(whole)?))
            });
            let plan = match ranges {
                None => optimizer::filter(Plan::SeqScan { table: table.clone(), rel }, all),
                Some((c, order, ranges)) => {
                    let only = c.only && order != ScanOrder::Table;
                    let quals = all.into_iter().enumerate().filter(|(k, _)| !only || !c.implied.contains(k)).map(|q| q.1).collect();
                    optimizer::filter(Plan::IndexScan { table: table.clone(), index: c.name.clone(), ranges, rel, order, only, tree: None }, quals)
                }
            };
            // (without partitions, a part is known by its number)
            let part = match (source.steps.is_empty(), &route[..]) {
                (true, [k]) => self.kids[*k].picked[s.leaf].and_then(|j| source.parts.get(j)),
                _ => source.parts.iter().find(|p| p.oid == t.table.oid),
            };
            parts.push(match part {
                Some(s) => AppendPart { plan, ..s.clone() },
                None => AppendPart { plan, oid: 0, map: None, key: vec![] },
            });
        }
        // (PartitionPruneInfo.exec_pruning_steps)
        let mut now = Vec::new();
        optimizer::append_of(&l.plan, &mut now);
        let mut steps = now.first().map_or(vec![], |a| a.steps.clone());
        let oid = l.offset + l.width - 1;
        let asked: Vec<BExpr> = s.all.iter().filter(|q| !row_columns(&q.expr).contains(&oid)).map(|q| here(&q.expr, &|c| BExpr::Column(c - l.offset))).collect();
        for step in &mut steps {
            step.quals = step.quals.iter().map(deeper).collect();
            step.quals.extend(asked.iter().map(|q| q.map_columns(&|i| step.map.as_ref().map_or(i, |m| m[i]))));
        }
        let plan = Plan::Append(Box::new(Append { parts, rel: source.rel.clone(), tag: source.tag, steps, removed: 0, joined: None, order: vec![], merge: false, within: false, arms: source.arms, parallel: 0, alone: 0, places: vec![] }));
        let columns = (l.offset..l.offset + l.width).map(|c| crate::plan::OutputColumn { name: String::new(), ty: self.types[c].clone(), table_oid: None, attnum: None, collation: Default::default() }).collect();
        (crate::plan::Query { plan, columns }, s.parts.iter().map(|p| p.1.loops).collect())
    }

    // ------------------------------------------------------------------
    // joinrels.c
    // ------------------------------------------------------------------

    /// try_partitionwise_join()
    pub(super) fn try_parts(&mut self, rel: &mut Rel, a: &Rel, b: &Rel, kind: Option<(usize, bool)>, join: JoinType) {
        let (Some(mut parts), Some(x), Some(y)) = (rel.parts.take(), &a.parts, &b.parts) else { return };
        if !parts.failed && !x.failed && !y.failed && x.bounds.is_some() && y.bounds.is_some() {
            let mut kids = std::mem::take(&mut self.kids);
            parts.failed = self.join_parts(&mut kids, &mut parts, rel.rels, x, y, kind, join).is_none();
            self.kids = kids;
        }
        rel.parts = Some(parts);
    }

    /// None: it cannot be done
    #[allow(clippy::too_many_arguments)]
    fn join_parts(&self, kids: &mut Vec<Kid<'a>>, parts: &mut Parts, rels: Rels, x: &Parts, y: &Parts, kind: Option<(usize, bool)>, join: JoinType) -> Option<()> {
        let empty = |s: &Option<Segment>| s.as_ref().is_none_or(|s| s.rel.as_ref().is_some_and(|r| r.is_dummy()));
        // compute_partition_bounds()
        let pairs: Pairs = if parts.bounds.is_none() {
            let (p, q) = (x.bounds.as_ref()?, y.bounds.as_ref()?);
            let pairs = if !x.merged && !y.merged && p == q {
                parts.bounds = Some(p.clone());
                (0..p.count).map(|i| (Some(i), Some(i))).collect()
            } else {
                let (bounds, pairs) = partmerge::merge(p, q, &|i| empty(&x.segments[i]), &|i| empty(&y.segments[i]), join)?;
                parts.bounds = Some(bounds);
                parts.merged = true;
                pairs
            };
            parts.segments = pairs.iter().map(|_| None).collect();
            pairs
        } else if parts.merged {
            // get_matching_part_pairs()
            let find = |p: &Parts, s: &Segment| p.segments.iter().position(|x| x.as_ref().is_some_and(|x| x.picks.iter().all(|k| s.picks.contains(k))));
            parts.segments.iter().map(|s| s.as_ref().map_or((None, None), |s| (find(x, s), find(y, s)))).collect()
        } else {
            (0..parts.segments.len()).map(|i| (Some(i), Some(i))).collect()
        };
        for (at, (i, j)) in pairs.into_iter().enumerate() {
            let (s, t) = (i.and_then(|i| x.segments[i].as_ref()), j.and_then(|j| y.segments[j].as_ref()));
            let skip = |e1: bool, e2: bool| match join {
                JoinType::Inner | JoinType::Semi => e1 || e2,
                JoinType::Full => e1 && e2,
                _ => e1,
            };
            let gone = |s: Option<&Segment>| s.is_none_or(|s| s.rel.as_ref().is_some_and(|r| r.is_dummy()));
            if skip(gone(s), gone(t)) {
                continue;
            }
            let (s, t) = (s?, t?);
            let picks: Vec<(usize, usize)> = s.picks.iter().chain(&t.picks).copied().collect();
            let k = match &parts.segments[at] {
                Some(s) => s.kid,
                None => self.kid_with(kids, &picks),
            };
            let kid = &mut kids[k];
            let side = |s: &Segment| s.rel.clone().or_else(|| kid.base[s.picks[0].0].clone()).expect("a relation");
            let (c, d) = (side(s), side(t));
            let (e1, e2) = (c.is_dummy(), d.is_dummy());
            if skip(e1, e2) {
                continue;
            }
            // (a table of which nothing is read has no target list)
            if (e1 && s.rel.is_none()) || (e2 && t.rel.is_none()) {
                return None;
            }
            let list = self.tlist_below(&kid.planner, rels);
            kid.planner.tlists.insert(rels, list);
            let seg = parts.segments[at].get_or_insert_with(|| Segment { picks, kid: k, rel: None });
            let clauses = Rc::new(kid.planner.join_clauses(c.rels, d.rels));
            if seg.rel.is_none() {
                seg.rel = Some(Rc::new(kid.planner.new_join(&c, &d, join, &clauses)));
            }
            let r = Rc::get_mut(seg.rel.as_mut()?).expect("not shared yet");
            kid.planner.populate(r, &c, &d, kind, join, &clauses);
        }
        Some(())
    }

    // ------------------------------------------------------------------
    // allpaths.c
    // ------------------------------------------------------------------

    /// generate_partitionwise_join_paths()
    pub(super) fn append_paths(&mut self, rel: &mut Rel) {
        if rel.is_dummy() {
            return;
        }
        if rel.parts.as_ref().is_none_or(|p| p.failed || p.bounds.is_none()) {
            return;
        }
        let Some(mut parts) = rel.parts.take() else { return };
        let mut live: Vec<usize> = Vec::new();
        for (i, s) in parts.segments.iter_mut().enumerate() {
            let Some(s) = s else { continue };
            let kid = &mut self.kids[s.kid];
            let r = Rc::get_mut(s.rel.as_mut().expect("a join")).expect("not shared yet");
            kid.planner.append_paths(r);
            if r.paths.is_empty() {
                parts.failed = true;
                rel.parts = Some(parts);
                return;
            }
            set_cheapest(r);
            if !r.is_dummy() {
                live.push(i);
            }
        }
        if live.is_empty() {
            *rel = Rel::dummy(rel.rels);
            return;
        }
        // add_paths_to_append_rel()
        let live: Vec<(usize, Rc<Rel>)> = live.iter().filter_map(|i| parts.segments[*i].as_ref().and_then(|s| Some((s.kid, s.rel.clone()?)))).collect();
        rel.parts = Some(parts);
        let all = live.iter().map(|(k, r)| (*k, r.total.clone().expect("a path"))).collect();
        let p = self.append_path(rel.rels, all, vec![], false);
        self.add_path(rel, p);
        if self.startup {
            let all = live.iter().map(|(k, r)| (*k, self.fractional(r, &[]).expect("a path"))).collect();
            let p = self.append_path(rel.rels, all, vec![], false);
            self.add_path(rel, p);
        }
        self.partial_append(rel, &live);
        self.ordered_paths(rel, &live, None);
    }

    /// The partial paths of a table's partitions, or of the tables that
    /// inherit from it
    pub(super) fn partial_leaf(&mut self, i: usize, rel: &mut Rel) {
        // (what costs less than to start a worker is never worth one)
        if !rel.safe || rel.total.as_ref().or(rel.paths.first()).is_none_or(|p| p.cost.total <= self.conf.parallel_setup && p.disabled == 0) {
            return;
        }
        let s = self.sources[i].as_ref().expect("a table with others below");
        let there: Vec<usize> = match s.append.steps.first() {
            Some(t) => (0..t.below.len()).filter(|j| t.below[*j].iter().any(|o| s.live.contains(o))).collect(),
            None => (0..s.append.parts.len()).filter(|j| s.live.contains(&s.append.parts[*j].oid)).collect(),
        };
        let mut kids = std::mem::take(&mut self.kids);
        let mut live: Vec<(usize, Rc<Rel>)> = Vec::new();
        for j in there {
            let k = self.kid_with(&mut kids, &[(i, j)]);
            live.extend(kids[k].base[i].clone().filter(|r| !r.is_dummy()).map(|r| (k, r)));
        }
        self.kids = kids;
        if !live.is_empty() {
            self.partial_append(rel, &live);
        }
    }

    /// add_paths_to_append_rel(): those that workers run
    fn partial_append(&self, rel: &mut Rel, live: &[(usize, Rc<Rel>)]) {
        if !rel.safe {
            return;
        }
        type Items = Vec<(Vec<usize>, Rc<Path>)>;
        // accumulate_append_subpath()
        fn add(k: usize, p: &Rc<Path>, to: &mut Items, mut alone: Option<&mut Items>) {
            let route = |r: &Vec<usize>| [&[k], &r[..]].concat();
            if let Kind::Append { items, alone: n, merge: false, .. } = &p.kind {
                let all = items.iter().map(|(r, p)| (route(r), p.clone()));
                if !p.aware || *n == 0 {
                    to.extend(all);
                    return;
                }
                if let Some(a) = &mut alone {
                    let (one, more): (Vec<_>, Vec<_>) = all.enumerate().partition(|x| x.0 < *n);
                    a.extend(one.into_iter().map(|x| x.1));
                    to.extend(more.into_iter().map(|x| x.1));
                    return;
                }
            }
            to.push((vec![k], p.clone()));
        }
        let mut only: Option<Items> = Some(vec![]);
        let (mut one, mut more): (Items, Items) = Default::default();
        let mut valid = self.s.enable.parallel_append;
        for (k, r) in live {
            let partial = r.partial.first();
            match (partial, &mut only) {
                (Some(p), Some(all)) => add(*k, p, all, None),
                _ => only = None,
            }
            // get_cheapest_parallel_safe_total_inner()
            let whole = r.paths.iter().filter(|p| p.safe).min_by(|a, b| (a.disabled, a.cost.total).partial_cmp(&(b.disabled, b.cost.total)).unwrap_or(std::cmp::Ordering::Equal));
            match (partial, whole) {
                (None, None) => valid = false,
                (Some(p), w) if w.is_none_or(|w| p.cost.total < w.cost.total) => add(*k, p, &mut more, Some(&mut one)),
                (_, Some(w)) => add(*k, w, &mut one, None),
                (Some(_), None) => unreachable!("tested"),
            }
        }
        let least = usize::BITS - live.len().leading_zeros();
        let mut given = None;
        if let Some(all) = only {
            let mut n = all.iter().map(|p| p.1.workers).max().unwrap_or(0);
            if self.s.enable.parallel_append {
                n = n.max(least).min(self.conf.workers);
            }
            let p = self.shared_append(rel.rels, vec![], all, n, self.s.enable.parallel_append);
            given = Some(p.cost.rows);
            add_partial_path(rel, p);
        }
        if valid && !one.is_empty() {
            let n = more.iter().map(|p| p.1.workers).max().unwrap_or(0).max(least).min(self.conf.workers);
            let mut p = self.shared_append(rel.rels, one, more, n, true);
            p.cost.rows = given.unwrap_or(p.cost.rows);
            add_partial_path(rel, p);
        }
    }

    /// create_append_path(), of partial paths and of others that one process
    /// runs each
    fn shared_append(&self, rels: Rels, mut one: Vec<(Vec<usize>, Rc<Path>)>, mut more: Vec<(Vec<usize>, Rc<Path>)>, workers: u32, aware: bool) -> Path {
        let width = self.width(rels);
        if aware {
            let by = |x: f64, y: f64, a: f64, b: f64| (y, b).partial_cmp(&(x, a)).unwrap_or(std::cmp::Ordering::Equal);
            one.sort_by(|a, b| a.1.disabled.cmp(&b.1.disabled).reverse().then(by(a.1.cost.total, b.1.cost.total, a.1.cost.startup, b.1.cost.startup)));
            more.sort_by(|a, b| a.1.disabled.cmp(&b.1.disabled).reverse().then(by(a.1.cost.startup, b.1.cost.startup, a.1.cost.total, b.1.cost.total)));
        }
        let alone = one.len();
        let items: Vec<(Vec<usize>, Rc<Path>)> = one.into_iter().chain(more).collect();
        let disabled = items.iter().map(|i| i.1.disabled).sum();
        let cost = match &items[..] {
            [(_, p)] if p.aware == aware => p.cost,
            _ if aware => self.conf.parallel_append(&items.iter().map(|i| (i.1.cost, i.1.workers)).collect::<Vec<_>>(), alone, workers),
            _ => {
                let mut c = Cost { startup: items[0].1.cost.startup, ..Default::default() };
                for (_, p) in &items {
                    c.rows += p.cost.rows;
                    c.total += p.cost.total;
                }
                c.total += self.conf.cpu_tuple * 0.5 * c.rows;
                c
            }
        };
        Path { kind: Kind::Append { rels, items, keys: vec![], merge: false, alone }, cost: Cost { width, ..cost }, disabled, workers, aware, safe: true, ..Path::new() }
    }

    /// get_cheapest_fractional_path_for_pathkeys(), of the share of the rows
    /// that is wanted
    fn fractional(&self, r: &Rel, keys: &[Key]) -> Option<Rc<Path>> {
        let total = r.total.as_ref()?;
        let share = if self.fraction >= 1.0 { self.fraction / total.cost.rows.max(1.0) } else { self.fraction };
        // compare_fractional_path_costs()
        let value = |p: &Path| (p.disabled, if share <= 0.0 || share >= 1.0 { p.cost.total } else { p.cost.startup + share * (p.cost.total - p.cost.startup) });
        let mut best: Option<&Rc<Path>> = keys.is_empty().then_some(total);
        for p in r.paths.iter().filter(|p| p.keys.starts_with(keys)) {
            if best.is_none_or(|b| value(p) < value(b)) {
                best = Some(p);
            }
        }
        best.cloned()
    }

    /// The paths of a table's partitions, or of the tables that inherit from
    /// it, in an order that these have
    pub(super) fn ordered_leaf(&mut self, i: usize, rel: &mut Rel) {
        let s = self.sources[i].as_ref().expect("a table with others below");
        let wanted = !self.order.is_empty() || self.classes.iter().any(|c| c.merged.is_none() && c.members.len() > 1 && c.members.iter().any(|m| m.1 & bit(i) != 0));
        let indexed = |p: &AppendPart| table_of(&p.plan).and_then(|t| self.cat.scanned(t)).is_some_and(|t| t.pk_columns().is_some() || !t.indexes.is_empty());
        if !wanted || !s.append.parts.iter().any(|p| s.live.contains(&p.oid) && indexed(p)) {
            return;
        }
        let there: Vec<usize> = match s.append.steps.first() {
            Some(t) => (0..t.below.len()).filter(|j| t.below[*j].iter().any(|o| s.live.contains(o))).collect(),
            None => (0..s.append.parts.len()).filter(|j| s.live.contains(&s.append.parts[*j].oid)).collect(),
        };
        let bounds = s.append.steps.first().map(|t| Bounds::of(&t.desc)).filter(|b| b.ordered(&there));
        let mut kids = std::mem::take(&mut self.kids);
        let mut live: Vec<(usize, Rc<Rel>)> = Vec::new();
        for j in there {
            let k = self.kid_with(&mut kids, &[(i, j)]);
            live.extend(kids[k].base[i].clone().filter(|r| !r.is_dummy()).map(|r| (k, r)));
        }
        self.kids = kids;
        if live.is_empty() {
            return;
        }
        let order = bounds.map(|_| [self.partition_keys(i, false), self.partition_keys(i, true)]);
        self.ordered_paths(rel, &live, order);
    }

    /// build_partition_pathkeys(), and are these all keys?
    fn partition_keys(&self, i: usize, back: bool) -> (Vec<Key>, bool) {
        let step = &self.sources[i].as_ref().expect("a partitioned table").append.steps[0];
        let offset = self.leaves[i].offset;
        let mut keys: Vec<Key> = Vec::new();
        for k in &step.desc.key {
            let e = key_core(&k.expr.map_columns(&|c| step.map.as_ref().map_or(c, |m| m.iter().position(|x| *x == c).unwrap_or(usize::MAX / 2)) + offset)).clone();
            let Some(class) = self.classes.iter().position(|c| c.merged.is_none() && c.members.iter().any(|m| m.0 == e)) else {
                // partkey_is_bool_constant_for_query()
                let fixed = self.sources[i].iter().flat_map(|s| &s.quals).any(|q| *q == e || matches!(q, BExpr::Not(x) if **x == e));
                if fixed {
                    continue;
                }
                return (keys, false);
            };
            if !self.redundant(class) && !keys.iter().any(|x| x.class == class) {
                keys.push(Key { class, desc: back, nulls_first: back });
            }
        }
        (keys, true)
    }

    /// generate_orderedappend_paths(). `parts`: the order in which the
    /// partitions come, forward and backward
    fn ordered_paths(&self, rel: &mut Rel, live: &[(usize, Rc<Rel>)], parts: Option<[(Vec<Key>, bool); 2]>) {
        let mut orders: Vec<Vec<Key>> = Vec::new();
        for (k, r) in live {
            for p in &r.paths {
                let keys: Vec<Key> = p.keys.iter().take_while(|x| x.class < self.kids[*k].planner.known).copied().collect();
                if !keys.is_empty() && !orders.contains(&keys) {
                    orders.push(keys);
                }
            }
        }
        for keys in orders {
            let matches = |i: usize| parts.as_ref().is_some_and(|p| p[i].0.starts_with(&keys) || (p[i].1 && keys.starts_with(&p[i].0)));
            let forward = matches(0);
            let back = !forward && matches(1);
            let children: Vec<&(usize, Rc<Rel>)> = if back { live.iter().rev().collect() } else { live.iter().collect() };
            // get_cheapest_path_for_pathkeys()
            let cheapest = |r: &Rel, by: &dyn Fn(&Path) -> (f64, f64)| {
                let mut best: Option<&Rc<Path>> = None;
                for p in r.paths.iter().filter(|p| p.keys.starts_with(&keys)) {
                    if best.is_none_or(|b| (p.disabled, by(p)) < (b.disabled, by(b))) {
                        best = Some(p);
                    }
                }
                best.or(r.total.as_ref()).cloned().expect("a path")
            };
            let startup: Vec<_> = children.iter().map(|(k, r)| (*k, cheapest(r, &|p| (p.cost.startup, p.cost.total)))).collect();
            let total: Vec<_> = children.iter().map(|(k, r)| (*k, cheapest(r, &|p| (p.cost.total, p.cost.startup)))).collect();
            let share: Vec<_> = children.iter().zip(&total).map(|((k, r), t)| (*k, Some(r).filter(|_| self.fraction > 0.0).and_then(|r| self.fractional(r, &keys)).unwrap_or_else(|| t.1.clone()))).collect();
            let differ = |a: &[(usize, Rc<Path>)]| a.iter().zip(&total).any(|(a, b)| !Rc::ptr_eq(&a.1, &b.1));
            let merge = !forward && !back;
            let mut new = vec![self.append_path(rel.rels, startup.clone(), keys.clone(), merge)];
            if differ(&startup) {
                new.push(self.append_path(rel.rels, total.clone(), keys.clone(), merge));
            }
            if differ(&share) {
                new.push(self.append_path(rel.rels, share, keys.clone(), merge));
            }
            for p in new {
                self.add_path(rel, p);
            }
        }
    }

    /// create_append_path(), create_merge_append_path()
    fn append_path(&self, rels: Rels, paths: Vec<(usize, Rc<Path>)>, keys: Vec<Key>, merge: bool) -> Path {
        // (of one path, it is that path)
        let own = match &paths[..] {
            [(k, p)] => Some(p.keys.iter().take_while(|x| x.class < self.kids[*k].planner.known).copied().collect::<Vec<_>>()),
            _ => None,
        };
        // accumulate_append_subpath(), get_singleton_append_subpath()
        let mut items: Vec<(Vec<usize>, Rc<Path>)> = Vec::new();
        for (k, p) in paths {
            match &p.kind {
                Kind::Append { items: below, .. } if keys.is_empty() || merge || below.len() == 1 => items.extend(below.iter().map(|(route, p)| ([&[k], &route[..]].concat(), p.clone()))),
                _ => items.push((vec![k], p)),
            }
        }
        // (limit_tuples, if this is all that the query reads)
        let bound = if rels == self.all { self.bound } else { 0.0 };
        let mut cost = Cost { width: self.width(rels), ..Default::default() };
        let mut disabled = 0;
        for (n, (_, p)) in items.iter().enumerate() {
            let (c, d) = self.sorted(p, &keys, self.presorted(&p.keys, &keys), bound);
            if n == 0 || !keys.is_empty() {
                cost.startup += c.startup;
            }
            cost.total += c.total;
            cost.rows += c.rows;
            disabled += d;
        }
        if items.len() > 1 {
            if merge {
                cost = self.conf.merge_append(cost, items.len());
            } else {
                cost.total += self.conf.cpu_tuple * 0.5 * cost.rows;
            }
        }
        let order = own.filter(|o| o.starts_with(&keys)).unwrap_or_else(|| keys.clone());
        let safe = items.iter().all(|i| i.1.safe);
        Path { kind: Kind::Append { rels, items, keys, merge, alone: 0 }, cost, disabled, keys: order, safe, ..Path::new() }
    }

    // ------------------------------------------------------------------
    // createplan.c
    // ------------------------------------------------------------------

    /// The planner that a path is of, and the partitions on the way there
    fn follow<'s>(&'s self, route: &[usize], picks: &mut [Vec<usize>]) -> &'s Planner<'a> {
        let mut at = self;
        for k in route {
            let kid = &at.kids[*k];
            kid.picked.iter().enumerate().for_each(|(l, p)| picks[l].extend(p));
            at = &kid.planner;
        }
        at
    }

    /// prepare_sort_from_pathkeys(): the keys over a row with the global
    /// columns `have`
    pub(super) fn sort_keys(&self, keys: &[Key], rels: Rels, have: &[usize]) -> Vec<SortKey> {
        let place = |c: usize| have.iter().position(|h| *h == c);
        // (find_ec_member_matching_expr(): one that is in the target list. A
        // join gives no others: what is equal may have been left out below)
        let given = |c: usize| self.needed.get(c).is_none_or(|n| n & !rels != 0);
        let key = |k: &Key| {
            let there = || self.classes[k.class].members.iter().filter(|m| m.1 != 0 && within(m.1, rels) && row_columns(&m.0).into_iter().all(|c| place(c).is_some()));
            let e = there().find(|m| row_columns(&m.0).into_iter().all(given)).or_else(|| there().next()).expect("a member there");
            SortKey { expr: e.0.map_columns(&|c| place(c).expect("tested")), desc: k.desc, nulls_first: k.nulls_first, collation: Default::default() }
        };
        keys.iter().map(key).collect()
    }

    /// The plan of a part, sorted if its path is not
    fn build_part(&self, p: &Path, keys: &[Key], rels: Rels) -> (Plan, Vec<usize>) {
        let (plan, have) = self.build(p);
        let presorted = self.presorted(&p.keys, keys);
        if presorted == keys.len() {
            return (plan, have);
        }
        let by = self.sort_keys(keys, rels, &have);
        let used: BTreeSet<usize> = by.iter().flat_map(|k| row_columns(&k.expr)).collect();
        let keep = Some(Arc::new((0..have.len()).filter(|i| used.contains(i) || self.needed.get(have[*i]).is_none_or(|n| n & !rels != 0)).collect()));
        (Plan::Sort { input: Box::new(plan), keys: by, presorted, keep }, have)
    }

    /// create_append_plan(), create_merge_append_plan(): the plan, and the
    /// global columns of its rows
    pub(super) fn build_append(&self, rels: Rels, items: &[(Vec<usize>, Rc<Path>)], keys: &[Key], merge: bool) -> (Plan, Vec<usize>) {
        let leaves: Vec<usize> = (0..self.leaves.len()).filter(|i| rels & bit(*i) != 0).collect();
        if let [i] = leaves[..] {
            return self.build_leaf_append(i, items, keys, merge);
        }
        let columns: Vec<usize> = leaves.iter().flat_map(|i| self.leaves[*i].offset..self.leaves[*i].offset + self.leaves[*i].width).filter(|c| self.needed[*c] & !rels != 0).collect();
        let mut parts = Vec::new();
        let mut ranks: Vec<Vec<usize>> = Vec::new();
        for (route, p) in items {
            let mut picks: Vec<Vec<usize>> = vec![vec![]; self.leaves.len()];
            let at = self.follow(route, &mut picks);
            let mut exprs: Vec<BExpr> = columns.iter().map(|c| BExpr::Column(*c)).collect();
            let mut k = self;
            for r in route {
                k = &k.kids[*r].planner;
                exprs = exprs.iter().map(|e| substitute(e, &k.origin)).collect();
            }
            let (mut plan, have) = at.build_part(p, keys, rels);
            at.scan_order(p, &picks, &mut ranks);
            let place = |c: usize| have.iter().position(|h| *h == c).expect("a column of it");
            let only: Option<Vec<usize>> = exprs.iter().map(|e| if let BExpr::Column(c) = e { Some(place(*c)) } else { None }).collect();
            let map = match only {
                Some(m) => m,
                None => {
                    plan = Plan::Project { input: Box::new(plan), exprs: exprs.iter().map(|e| e.map_columns(&place)).collect() };
                    (0..columns.len()).collect()
                }
            };
            parts.push(AppendPart { plan, oid: 0, map: Some(map), key: vec![] });
        }
        // (setrefs.c)
        if parts.len() == 1 {
            let AppendPart { plan, map: Some(map), .. } = parts.remove(0) else { unreachable!() };
            let width = optimizer::width_of(&plan);
            let mut all = vec![usize::MAX; width.unwrap_or(0).max(map.iter().map(|m| m + 1).max().unwrap_or(0))];
            map.iter().zip(&columns).for_each(|(m, c)| all[*m] = *c);
            if !all.contains(&usize::MAX) {
                return (plan, all);
            }
            return (Plan::Project { input: Box::new(plan), exprs: map.into_iter().map(BExpr::Column).collect() }, columns);
        }
        // the place of each scan in the range table
        let mut place: Vec<usize> = (0..ranks.len()).collect();
        place.sort_by(|a, b| ranks[*a].cmp(&ranks[*b]));
        let tables = leaves
            .iter()
            .map(|i| {
                let Some(s) = &self.sources[*i] else { unreachable!("a partitioned table") };
                (s.append.rel.clone(), self.est.rels[*i].tuples, self.est.rels[*i].rows)
            })
            .collect();
        let names = columns.iter().map(|c| (String::new(), self.types[*c].clone())).collect();
        let rel = crate::plan::Rel { cols: names, ..Default::default() };
        let of = |c: &usize| {
            let l = leaf_of(&self.leaves, *c);
            (leaves.iter().position(|i| *i == l).expect("one of them"), c - self.leaves[l].offset)
        };
        let joined = Joined { set: false, tables, columns: columns.iter().map(of).collect(), order: place, groups: false };
        let order = self.sort_keys(keys, rels, &columns);
        (Plan::Append(Box::new(Append { parts, rel: Arc::new(rel), tag: Tag::Oid, steps: vec![], removed: 0, joined: Some(Box::new(joined)), order, merge, within: false, arms: false, parallel: 0, alone: 0, places: vec![] })), columns)
    }

    /// The same for the partitions of one table
    fn build_leaf_append(&self, i: usize, items: &[(Vec<usize>, Rc<Path>)], keys: &[Key], merge: bool) -> (Plan, Vec<usize>) {
        let source = &self.sources[i].as_ref().expect("a partitioned table").append;
        let l = &self.leaves[i];
        let mut parts = Vec::new();
        for (route, p) in items {
            let at = self.follow(route, &mut vec![vec![]; self.leaves.len()]);
            let (plan, _) = at.build_part(p, keys, bit(i));
            let table = match &at.leaves[i].plan {
                Plan::SeqScan { table, .. } => self.cat.scanned(table).map(|t| t.oid),
                _ => None,
            };
            let part = match (source.steps.is_empty(), &route[..]) {
                (true, [k]) => self.kids[*k].picked[i].and_then(|j| source.parts.get(j)),
                _ => source.parts.iter().find(|p| Some(p.oid) == table),
            };
            parts.push(match part {
                Some(s) => AppendPart { plan, ..s.clone() },
                // (it has partitions itself)
                None => AppendPart { plan, oid: 0, map: None, key: vec![] },
            });
        }
        let mut now = Vec::new();
        optimizer::append_of(&l.plan, &mut now);
        let columns: Vec<usize> = (l.offset..l.offset + l.width).collect();
        let order = if parts.len() > 1 { self.sort_keys(keys, bit(i), &columns) } else { vec![] };
        let steps = now.first().map_or(vec![], |a| a.steps.clone());
        (Plan::Append(Box::new(Append { parts, rel: source.rel.clone(), tag: source.tag, steps, removed: 0, joined: None, order, merge, within: false, arms: source.arms, parallel: 0, alone: 0, places: vec![] })), columns)
    }

    /// The places in the range table of what `scans()` finds
    fn scan_order(&self, p: &Path, picks: &[Vec<usize>], out: &mut Vec<Vec<usize>>) {
        let mut leaf = |i: usize| {
            let mut all = Vec::new();
            scans(&self.leaves[i].plan, &mut all);
            for n in 0..all.len() {
                out.push([&[i], &picks[i][..], &[n]].concat());
            }
        };
        match &p.kind {
            Kind::Dummy(rels) => (0..self.leaves.len()).filter(|i| rels & bit(*i) != 0).for_each(leaf),
            Kind::Whole(i) | Kind::Index { leaf: i, .. } | Kind::Bitmap { leaf: i, .. } => leaf(*i),
            Kind::Unique { input, .. } | Kind::Partial { input, .. } | Kind::Gather { input, .. } => self.scan_order(input, picks, out),
            Kind::Join(j) => {
                self.scan_order(&j.outer, picks, out);
                match &j.how {
                    How::Lookup { look, .. } => out.push([&[look.leaf], &picks[look.leaf][..], &[0]].concat()),
                    How::Bitmap { look, .. } => out.push([&[look.leaf], &picks[look.leaf][..], &[0]].concat()),
                    How::Spread { spread, .. } => {
                        let l = spread.leaf;
                        if spread.parts.len() > 1 {
                            out.push([&[l], &picks[l][..]].concat());
                        }
                        for (route, _) in &spread.parts {
                            let mut picks = picks.to_vec();
                            self.follow(route, &mut picks);
                            out.push([&[l], &picks[l][..], &[0]].concat());
                        }
                    }
                    _ => self.scan_order(&j.inner, picks, out),
                }
            }
            // (one that is not a part of the Append above)
            Kind::Append { rels, items, .. } => {
                if items.len() > 1 {
                    (0..self.leaves.len()).filter(|i| rels & bit(*i) != 0).for_each(|i| out.push([&[i], &picks[i][..]].concat()));
                }
                for (route, p) in items {
                    let mut picks = picks.to_vec();
                    let at = self.follow(route, &mut picks);
                    at.scan_order(p, &picks, out);
                }
            }
        }
    }
}
