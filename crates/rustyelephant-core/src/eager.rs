//! Eager aggregation: aggregates that are computed in part below a join, and
//! finished above it. A port of setup_eager_aggregation() (plan/initsplan.c),
//! create_rel_agg_info() (util/relnode.c), generate_grouped_paths()
//! (path/allpaths.c) and make_grouped_join_rel() (path/joinrels.c).
//!
//! The states of the partial aggregates are the columns of one more
//! relation: one that is grouped has it among its relations.
//!
//! Portions Copyright (c) 1996-2026, PostgreSQL Global Development Group
//! Portions Copyright (c) 1994, Regents of the University of California

use super::*;
use crate::optimizer::has_sublink;

/// What is grouped, over the output columns of the plan
#[derive(Debug, Clone)]
pub struct Eager {
    pub keys: Vec<BExpr>,
    /// columns that depend on the keys, and are read above
    pub others: Vec<BExpr>,
    /// the aggregates; the plan gives their states after its own columns
    pub aggs: Vec<AggSpec>,
}

impl Eager {
    /// what the aggregates and the keys read
    pub fn reads(&self) -> Vec<usize> {
        let all = self.keys.iter().chain(&self.others).chain(self.aggs.iter().flat_map(inputs)).flat_map(row_columns);
        all.fold(vec![], |mut v, c| {
            if !v.contains(&c) {
                v.push(c);
            }
            v
        })
    }
}

fn inputs(a: &AggSpec) -> impl Iterator<Item = &BExpr> {
    a.args.iter().chain(&a.filter)
}

/// Can the aggregate be computed in part, and take in the states of others?
pub fn splits(a: &AggSpec) -> bool {
    a.split == Split::Simple && !a.sorts() && !a.within && a.def.combine.is_some() && a.direct.is_empty()
}

/// The same (without those whose states may grow: is_partial_agg_memory_risky())
pub fn splits_small(a: &AggSpec) -> bool {
    splits(a) && crate::pgcat::partial_aggregate(a.def.aggfnoid).is_some_and(|p| p.transspace >= 0)
}

/// agg_clause_list and group_expr_list, over global columns
pub(super) struct Setup {
    /// the relation of the states, and its first column
    pub leaf: usize,
    pub first: usize,
    keys: Vec<(usize, usize)>,
    aggs: Vec<AggSpec>,
    /// the columns that only aggregates read, and nothing above
    only: BTreeSet<usize>,
    /// the relations that the aggregates read
    at: Rels,
    /// by column: the relations whose joins read it
    joined: Vec<Rels>,
}

/// RelAggInfo
#[derive(Clone)]
pub(super) struct Info {
    /// the relations below the partial aggregation
    at: Rels,
    useful: bool,
    keys: Vec<usize>,
    others: Vec<usize>,
    rows: f64,
}

/// BTEQUALIMAGE_PROC: are values that are equal the same?
fn equal_image(ty: &DataType) -> bool {
    match ty {
        DataType::Array(_) | DataType::Range(_) => false,
        DataType::Enum(_) => true,
        t => matches!(crate::pgtype::base_type(t).oid(), 16..=21 | 23 | 25..=27 | 774 | 829 | 869 | 1042 | 1043 | 1082 | 1083 | 1114 | 1184 | 1266 | 1560 | 1562 | 2950 | 3220 | 5069),
    }
}

impl<'a> Planner<'a> {
    /// setup_eager_aggregation(): None if it cannot be done. `out`: the
    /// output columns of the plan
    pub(super) fn setup_eager(&mut self, eager: &Eager, out: &[BExpr]) -> Option<Setup> {
        if self.s.secured || self.all.count_ones() < 2 || self.lateral.iter().any(|l| *l != 0) || eager.keys.is_empty() || eager.aggs.is_empty() {
            return None;
        }
        // create_agg_clause_infos()
        let mut aggs = eager.aggs.clone();
        let mut at = 0;
        let mut read = BTreeSet::new();
        for a in &mut aggs {
            a.args.iter_mut().chain(&mut a.filter).for_each(|e| *e = substitute(e, out));
            if inputs(a).any(|e| has_volatile(e) || has_sublink(e) || optimizer::has_set(e)) {
                return None;
            }
            for e in inputs(a) {
                at |= self.rels(e);
                read.extend(row_columns(e));
            }
        }
        if within(self.all, at) {
            return None;
        }
        // create_grouping_expr_infos()
        let mut keys = Vec::new();
        for k in &eager.keys {
            let e @ BExpr::Column(c) = substitute(k, out) else { return None };
            if !equal_image(&self.types[c]) {
                return None;
            }
            keys.push((c, self.class_of(&e)));
        }
        let others: BTreeSet<usize> = eager.others.iter().flat_map(|e| row_columns(&substitute(e, out))).collect();
        read.retain(|c| !others.contains(c) && !keys.iter().any(|k| k.0 == *c));
        // (attr_needed)
        let mut joined = vec![0; self.needed.len()];
        for c in &self.clauses {
            row_columns(&c.expr).into_iter().for_each(|i| joined[i] |= c.required);
        }
        for c in self.classes.iter().filter(|c| c.merged.is_none() && c.constant.is_none()) {
            let rels = c.members.iter().fold(0, |a, m| a | m.1);
            c.members.iter().flat_map(|m| row_columns(&m.0)).for_each(|i| joined[i] |= rels);
        }
        let (leaf, first) = (self.leaves.len(), self.needed.len());
        for (i, a) in aggs.iter().enumerate() {
            let ty = crate::node_agg::state_type(&a.def);
            let width = crate::selfuncs::type_width(ty.oid(), -1);
            self.est.cols.insert(first + i, ColInfo { rel: leaf, stats: None, unique: false, ends: None, width });
            self.types.push(ty);
            self.needed.push(Rels::MAX);
        }
        self.leaves.push(Leaf { plan: Plan::Result, width: aggs.len(), offset: first, quals: vec![], order: vec![], refs: vec![], place: vec![] });
        self.est.rels.push(RelInfo::default());
        self.tables.push(None);
        self.scans.push(None);
        self.sources.push(None);
        self.lateral.push(0);
        self.given.push(vec![]);
        self.arms.push(false);
        self.tlists.insert(bit(leaf), vec![]);
        Some(Setup { leaf, first, keys, aggs, only: read, at, joined })
    }

    /// create_rel_agg_info()
    fn agg_info(&self, rel: &Rel) -> Option<Info> {
        let e = self.eager.as_ref()?;
        let rels = rel.rels;
        // eager_aggregation_possible_for_relation()
        let nulled = self.specials.iter().any(|s| s.nulls() & rels != 0 && !within(s.syn_left | s.syn_right, rels));
        let inner = self.specials.iter().any(|s| matches!(s.kind, JoinType::Semi | JoinType::Anti) && rels & s.min_right != 0 && !within(s.min_left, rels));
        let volatile = self.clauses.iter().any(|c| c.required & rels != 0 && !within(c.required, rels) && has_volatile(&c.expr));
        if nulled || inner || volatile || !within(e.at, rels) {
            return None;
        }
        // init_grouping_targets()
        let (mut keys, mut others): (Vec<usize>, Vec<usize>) = (vec![], vec![]);
        let mut rest = Vec::new();
        let mut used: Vec<usize> = Vec::new();
        for &c in self.tlists.get(&rels)? {
            // get_expression_sortgroupref()
            let class = |k: usize| self.classes[self.live(k)].members.iter().any(|m| m.0 == BExpr::Column(c));
            if let Some(n) = e.keys.iter().position(|(k, class_of)| *k == c || (self.types[*k] == self.types[c] && class(*class_of))) {
                // (two columns for the same key)
                if used.contains(&n) {
                    others.push(c);
                } else {
                    used.push(n);
                    keys.push(c);
                }
            } else if e.joined[c] & !rels != 0 {
                if !equal_image(&self.types[c]) {
                    return None;
                }
                keys.push(c);
            } else if !e.only.contains(&c) {
                rest.push(c);
            }
        }
        for c in rest {
            // check_functional_grouping()
            let (t, offset) = self.tables[leaf_of(&self.leaves, c)]?;
            let primary = t.unique.iter().any(|u| u.primary && !u.deferrable);
            if !primary || !t.pk_columns()?.iter().all(|p| keys.contains(&(offset + p))) {
                return None;
            }
            others.push(c);
        }
        if keys.is_empty() {
            return None;
        }
        let rows = self.groups(&keys, rel.rows);
        Some(Info { at: rels, useful: rel.rows / rows >= self.conf.min_group, keys, others, rows })
    }

    fn groups(&self, keys: &[usize], rows: f64) -> f64 {
        let nodes: Vec<Node> = keys.iter().map(|c| self.node(&BExpr::Column(*c))).collect();
        self.est.num_groups(&nodes.iter().collect::<Vec<_>>(), rows, &|_| 1.0)
    }

    /// build_grouped_rel()
    fn grouped_rel(&mut self, rel: &Rel, info: Info) -> Rel {
        let leaf = self.eager.as_ref().expect("eager aggregation").leaf;
        let rels = rel.rels | bit(leaf);
        if !self.tlists.contains_key(&rels) {
            let states = self.leaves[leaf].offset..self.leaves[leaf].offset + self.leaves[leaf].width;
            self.tlists.insert(rels, info.keys.iter().chain(&info.others).copied().chain(states).collect());
        }
        Rel { rels, rows: info.rows, paths: vec![], total: None, startup: None, parts: None, lateral: 0, grouped: None, info: Some(info), partial: vec![], safe: false, parallel_only: false }
    }

    /// build_simple_grouped_rel()
    pub(super) fn group_base(&mut self, rel: &mut Rel) {
        if self.eager.is_none() || rel.is_dummy() || rel.rels & self.all == 0 {
            return;
        }
        let Some(info) = self.agg_info(rel) else { return };
        if info.useful {
            rel.grouped = Some(Rc::new(self.grouped_rel(rel, info)));
        }
        self.group_paths(rel);
    }

    /// generate_grouped_paths(), set_cheapest()
    pub(super) fn group_paths(&mut self, rel: &mut Rel) {
        let Some(g) = rel.grouped.take() else { return };
        let Some(mut g) = Rc::into_inner(g) else { return };
        if rel.is_dummy() {
            return;
        }
        let info = g.info.clone().expect("a grouped relation");
        if info.at == rel.rels && info.useful {
            self.partial_paths(rel, &mut g, &info);
        }
        if g.paths.is_empty() {
            return;
        }
        set_cheapest(&mut g);
        rel.grouped = Some(Rc::new(g));
    }

    fn partial_paths(&mut self, rel: &Rel, g: &mut Rel, info: &Info) {
        let Some(input) = rel.total.clone() else { return };
        // get_agg_clause_costs()
        let (mut trans, mut fin, mut space) = (Qual::default(), Qual::default(), 0.0);
        let e = self.eager.as_ref().expect("eager aggregation");
        let state = |a: &AggSpec| (crate::pgcat::aggregate(a.def.aggfnoid).map(|r| r.transfn), a.args.clone(), a.filter.clone());
        let mut states = Vec::new();
        for a in &e.aggs {
            let s = state(a);
            if states.contains(&s) {
                continue;
            }
            states.push(s);
            let (t, f, m) = self.conf.agg_state(a.def.aggfnoid, Split::Partial);
            trans = inputs(a).map(|x| self.conf.expr(&self.node(x), &self.est, &|_, _| Qual::default())).fold(trans + t, |a, b| a + b);
            fin = fin + f;
            space += m;
        }
        let n = states.len();
        let groups = self.groups(&info.keys, input.cost.rows);
        // make_pathkeys_for_sortclauses()
        let mut order: Vec<Key> = Vec::new();
        for c in &info.keys {
            let class = self.class_of(&BExpr::Column(*c));
            if self.redundant(class) || order.iter().any(|k| k.class == class) {
                continue;
            }
            let like = self.order.iter().find(|k| k.class == class).copied();
            order.push(like.unwrap_or(Key { class, desc: false, nulls_first: false }));
        }
        let width = self.width(g.rels);
        for p in &rel.paths {
            let there = self.presorted(&p.keys, &order);
            if there == 0 && !order.is_empty() && !Rc::ptr_eq(p, &input) {
                continue;
            }
            let (c, disabled) = self.sorted(p, &order, there, 0.0);
            let cost = Cost { width, ..self.conf.agg('s', c, info.keys.len(), groups, trans, fin, n, space) };
            let done = there == order.len();
            let keys = if done { p.keys.clone() } else { order.clone() };
            let kind = Kind::Partial { input: p.clone(), keys: info.keys.clone(), others: info.others.clone(), sort: Some((if done { vec![] } else { order.clone() }, there)) };
            self.add_path(g, Path { kind, cost, disabled, keys, ..Path::new() });
        }
        let cost = Cost { width, ..self.conf.agg('h', input.cost, info.keys.len(), groups, trans, fin, n, space) };
        let kind = Kind::Partial { input: input.clone(), keys: info.keys.clone(), others: info.others.clone(), sort: None };
        self.add_path(g, Path { kind, cost, disabled: input.disabled + u32::from(!self.s.enable.hashagg), keys: vec![], ..Path::new() });
    }

    /// make_grouped_join_rel()
    pub(super) fn group_join(&mut self, rel: &mut Rel, a: &Rc<Rel>, b: &Rc<Rel>, kind: Option<(usize, bool)>, join: JoinType, clauses: &Rc<Vec<Rc<Clause>>>) {
        if self.eager.is_none() {
            return;
        }
        let one = match (&a.grouped, &b.grouped) {
            (Some(g), None) => Some((g.clone(), b.clone(), g.info.as_ref().expect("grouped").at)),
            (None, Some(g)) => Some((a.clone(), g.clone(), g.info.as_ref().expect("grouped").at)),
            _ => None,
        };
        let mut g = match rel.grouped.take().and_then(Rc::into_inner) {
            Some(g) => g,
            None => {
                let Some(mut info) = self.agg_info(rel) else { return };
                if one.is_none() && !info.useful {
                    return;
                }
                if let Some((x, y, at)) = &one {
                    info.rows = self.join_size(join, x, y, clauses);
                    info.at = *at;
                }
                self.grouped_rel(rel, info)
            }
        };
        if let Some((x, y, at)) = one {
            let info = g.info.as_mut().expect("grouped");
            let mut add = info.at == at;
            if !add && within(at, info.at) {
                info.at = at;
                g.rows = self.join_size(join, &x, &y, clauses);
                add = true;
            }
            if add {
                self.populate(&mut g, &x, &y, kind, join, clauses);
            }
        }
        rel.grouped = (!g.is_dummy()).then(|| Rc::new(g));
    }

    /// The Partial Aggregate node
    pub(super) fn build_partial(&self, input: &Rc<Path>, keys: &[usize], others: &[usize], sort: &Option<(Vec<Key>, usize)>) -> (Plan, Vec<usize>) {
        let e = self.eager.as_ref().expect("eager aggregation");
        let (mut p, have) = self.build(input);
        let place = |c: usize| have.iter().position(|h| *h == c).expect("a column of it");
        if let Some((order, presorted)) = sort
            && !order.is_empty()
        {
            let of = |k: &Key| keys.iter().find(|c| self.classes[k.class].members.iter().any(|m| m.0 == BExpr::Column(**c))).expect("a key");
            let by = order.iter().map(|k| SortKey { expr: BExpr::Column(place(*of(k))), desc: k.desc, nulls_first: k.nulls_first, collation: Default::default() }).collect();
            let rels = have.iter().fold(0, |a, c| a | bit(leaf_of(&self.leaves, *c)));
            let keep = self.tlists.get(&rels).map(|t| {
                let mut v: Vec<usize> = t.iter().map(|c| place(*c)).collect();
                v.sort_unstable();
                Arc::new(v)
            });
            p = Plan::Sort { input: Box::new(p), keys: by, presorted: *presorted, keep };
        }
        let mut at: Vec<BExpr> = vec![BExpr::Const(Datum::Null); self.needed.len()];
        have.iter().enumerate().for_each(|(i, c)| at[*c] = BExpr::Column(i));
        let here = |e: &BExpr| optimizer::expr(substitute(e, &at), self.cat, self.s);
        let mut aggs = Vec::new();
        for c in others {
            let ty = self.types[*c].clone();
            let def = crate::node_agg::agg_def(6291, std::slice::from_ref(&ty)).ok().flatten().expect("any_value()");
            aggs.push(AggSpec { split: Split::Column, def, direct: vec![], within: false, args: vec![at[*c].clone()], distinct: false, filter: None, order: vec![], arg_type: ty.clone(), result_type: ty });
        }
        for a in &e.aggs {
            aggs.push(AggSpec { split: Split::Partial, args: a.args.iter().map(here).collect(), filter: a.filter.as_ref().map(here), result_type: crate::node_agg::state_type(&a.def), ..a.clone() });
        }
        let columns = keys.iter().chain(others).copied().chain(e.first..e.first + e.aggs.len()).collect();
        let group_keys = keys.iter().map(|c| at[*c].clone()).collect();
        (Plan::Agg { input: Box::new(p), group_keys, sets: vec![], aggs, how: Grouping { sorted: sort.is_some(), by: None, split: Split::Partial } }, columns)
    }
}
