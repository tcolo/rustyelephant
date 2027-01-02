//! The costs and numbers of rows that EXPLAIN shows: what the planner of
//! PostgreSQL would expect of each node of a plan that looks like this one.
//!
//! A plan node is costed from what its paths' functions in pathnode.c take:
//! the nodes below it, the conditions it checks and the columns that the
//! nodes above it need ([`Coster::node`]). The formulas are in costsize.rs,
//! the numbers of rows come from selfuncs.rs.
//!
//! Portions Copyright (c) 1996-2026, PostgreSQL Global Development Group
//! Portions Copyright (c) 1994, Regents of the University of California

use super::*;
use crate::optimizer::Settings;
use crate::catalog::Table;
use crate::costsize::{Config, Cost, IndexSize, Qual, btree_size, clamp_row_est};
use crate::selfuncs::{ColInfo, Ends, Estimator, JoinSel, RelInfo, StatsRef, array_length, children, equality, strip, strip_below, type_width};
use std::collections::BTreeSet;

/// A SubPlan, for cost_subplan()
struct SubCost {
    cost: Cost,
    /// it keeps its rows, and does not depend on the query around it
    keeps: bool,
}

/// The outer side of a nested loop that reads an index for each of its rows
#[derive(Clone)]
struct Outer {
    loops: f64,
    /// the rows of the outer side
    calls: f64,
    vars: HashSet<usize>,
    rels: BTreeSet<usize>,
}

pub(super) struct Coster<'a> {
    pub cat: &'a Catalog,
    pub conf: Config,
    exact: bool,
    /// is this the plan that finds the rows of UPDATE, DELETE or MERGE?
    changes: bool,
    est: Estimator,
    /// the tables of the relations, and their first Var
    tables: Vec<Option<(&'a Table, usize)>>,
    subs: HashMap<String, SubCost>,
    /// relations without their duplicates, and their rows
    unified: Vec<(Rels, f64)>,
    /// the rows of the non-recursive terms of the queries being costed
    work: Vec<Cost>,
}

type Rels = BTreeSet<usize>;

/// An expression as the node that computes it has it
fn norm(n: &Node) -> Node {
    strip_below(n).clone().map(&mut |x| match x {
        Node::Var { index, levels_up, ty } if *levels_up > 0 => Some(Node::Var { index: *index, levels_up: 0, ty: ty.clone() }),
        Node::Below(x) => Some(norm(x)),
        _ => None,
    })
}

/// What an expression takes from the nodes below
fn refs(n: &Node, out: &mut Vec<Node>) {
    match n {
        Node::Below(_) | Node::Var { .. } => {
            let n = norm(n);
            if !out.contains(&n) {
                out.push(n);
            }
        }
        n => children(n).iter().for_each(|c| refs(c, out)),
    }
}

fn prop_nodes<'e>(p: &'e Prop, out: &mut Vec<&'e Node>) {
    match p {
        Prop::Scan(q) | Prop::Upper(q) => out.extend(q),
        Prop::Keys(ks) => out.extend(ks.iter().map(|k| &k.0)),
        Prop::Sets(s) => out.extend(s.iter().flat_map(|s| &s.1)),
        Prop::Window { partition, order, .. } => out.extend(partition.iter().chain(order).map(|k| &k.0)),
        _ => {}
    }
}

/// The conditions and keys of a node
fn own<'e>(ex: &'e Ex) -> Vec<&'e Node> {
    let mut v: Vec<&Node> = ex.filter.iter().collect();
    ex.props.iter().for_each(|p| prop_nodes(&p.1, &mut v));
    v.extend(&ex.call);
    v
}

fn prop<'e>(ex: &'e Ex, name: &str) -> Vec<&'e Node> {
    let mut v = Vec::new();
    ex.props.iter().filter(|p| p.0 == name).for_each(|p| prop_nodes(&p.1, &mut v));
    v
}

/// What the nodes of a plan take from the rows of plans around it
fn params(ex: &Ex, out: &mut Vec<Node>) {
    fn one(n: &Node, out: &mut Vec<Node>) {
        match n {
            Node::Var { levels_up: 0, .. } => {}
            Node::Var { .. } => refs(n, out),
            Node::Below(x) => {
                let mut outer = false;
                (**x).clone().map(&mut |y| {
                    outer |= matches!(y, Node::Var { levels_up, .. } if *levels_up > 0);
                    None
                });
                if outer {
                    refs(n, out);
                }
            }
            n => children(n).iter().for_each(|c| one(c, out)),
        }
    }
    own(ex).into_iter().chain(&ex.output).for_each(|n| one(n, out));
    ex.children.iter().chain(ex.before.iter().chain(&ex.after).map(|x| &x.2)).for_each(|c| params(c, out));
}

/// expression_returns_set_rows(): the rows that a function is expected to
/// return
fn set_rows(n: &Node, est: Option<&Estimator>) -> f64 {
    let (oid, name, args) = match n {
        Node::Call { name, args } => {
            let p = pgcat::procs_called(name).into_iter().filter(|p| p.retset).find(|p| p.args.len() == args.len() || p.args.len() > args.len());
            let Some(p) = p else { return 1.0 };
            (p.oid, name.as_str(), args)
        }
        Node::FuncExpr { funcid, args, .. } => match pgcat::proc_row(*funcid) {
            Some(p) if p.retset => (p.oid, p.name, args),
            _ => return children(n).iter().map(|n| set_rows(n, est)).fold(1.0, f64::max),
        },
        Node::Bound { .. } | Node::Raw(..) | Node::Var { .. } | Node::Below(_) => return 1.0,
        n => return children(n).iter().map(|n| set_rows(n, est)).fold(1.0, f64::max),
    };
    let known: Option<Vec<&Datum>> = args.iter().map(|a| if let Node::Const { value, .. } = strip(a) { Some(value) } else { None }).collect();
    if name == "generate_series" && args.iter().any(|a| matches!(strip(a), Node::Const { value: Datum::Null, .. })) {
        return 0.0;
    }
    if name == "generate_series"
        && let Some(v) = known
        && v.len() >= 2
    {
        let span = |i: &crate::datetime::Interval| (i.months as f64 * 30.0 + i.days as f64) * 86_400_000_000.0 + i.micros as f64;
        let n = match (v[0], v[1], v.get(2)) {
            (Datum::Timestamp(a) | Datum::TimestampTz(a), Datum::Timestamp(b) | Datum::TimestampTz(b), Some(Datum::Interval(s))) if span(s) != 0.0 => Some(((b - a) as f64 / span(s) + 1.0).floor()),
            (a, b, s) => match (a.as_f64(), b.as_f64(), s.map_or(Some(1.0), |s| s.as_f64())) {
                (Some(a), Some(b), Some(s)) if s != 0.0 => Some(((b - a + s) / s).floor()),
                _ => None,
            },
        };
        if let Some(n) = n {
            return n;
        }
    }
    if name == "unnest" && args.len() == 1 {
        return array_length(&args[0], est);
    }
    if oid >= pgcat::FIRST_NORMAL_OID {
        return 1000.0;
    }
    pgcat::data::PROC_COSTS.binary_search_by_key(&oid, |p| p.0).map_or(1000.0, |i| pgcat::data::PROC_COSTS[i].2 as f64)
}

impl<'a> Coster<'a> {
    pub fn new(cat: &'a Catalog, s: &Settings) -> Coster<'a> {
        Coster { cat, conf: s.config.clone(), exact: s.exact, changes: false, est: Estimator::default(), tables: vec![], subs: HashMap::new(), unified: vec![], work: vec![] }
    }

    // ------------------------------------------------------------------
    // Expressions (cost_qual_eval_walker())
    // ------------------------------------------------------------------

    fn ops(&self, n: f64) -> Qual {
        Qual { startup: 0.0, per_tuple: n * self.conf.cpu_operator }
    }

    fn expr(&self, n: &Node) -> Qual {
        self.conf.expr(n, &self.est, &|text, test| self.subplan(text, test))
    }

    fn exprs<'n>(&self, l: impl IntoIterator<Item = &'n Node>) -> Qual {
        l.into_iter().map(|n| self.expr(n)).sum()
    }

    /// cost_subplan(), for the text that names it; `test`: ANY or ALL
    fn subplan(&self, text: &str, test: Option<&str>) -> Qual {
        let Some(at) = text.find("SubPlan ") else { return Qual::default() };
        let name: String = text[at..].chars().take_while(|c| *c != ')').collect();
        let Some(s) = self.subs.get(&name) else { return Qual::default() };
        let c = s.cost;
        if text.contains("hashed ") {
            return Qual { startup: c.total + self.conf.cpu_operator * c.rows, per_tuple: 0.0 };
        }
        let run = c.total - c.startup;
        let mut q = Qual::default();
        q.per_tuple += match test {
            Some("ANY " | "ALL ") => 0.5 * run + 0.5 * c.rows * self.conf.cpu_operator,
            _ if text.starts_with("EXISTS(") => run / clamp_row_est(c.rows),
            _ => run,
        };
        if s.keeps { q.startup += c.startup } else { q.per_tuple += c.startup }
        q
    }

    /// What is known of a column of the plan's rows
    pub fn column_info(&self, n: &Node) -> ColInfo {
        let n = norm(n);
        let known = if let Node::Var { index, .. } = &n { self.est.cols.get(index) } else { None };
        let known = known.or_else(|| self.est.exprs.iter().find(|e| e.0 == n).map(|e| &e.1));
        known.cloned().unwrap_or_else(|| ColInfo { rel: 0, stats: None, unique: false, ends: None, width: self.est.width(&n) })
    }

    // ------------------------------------------------------------------
    // Relations
    // ------------------------------------------------------------------

    fn add_rel(&mut self, r: RelInfo, table: Option<(&'a Table, usize)>) -> usize {
        self.est.rels.push(r);
        self.tables.push(table);
        self.est.rels.len() - 1
    }

    fn column(&mut self, var: usize, rel: usize, stats: Option<StatsRef>, ty: &DataType, unique: bool, ends: Option<Ends>) {
        let width = stats.as_ref().map(|s| s.width).filter(|w| *w > 0).unwrap_or_else(|| type_width(ty.oid(), crate::syscat::typmod_of(ty)));
        self.est.cols.insert(var, ColInfo { rel, stats, unique, ends, width });
    }

    /// estimate_rel_size() and the statistics of the columns
    fn table(&mut self, t: &'a Table, base: usize, inherited: bool) -> usize {
        let (_, pages, tuples, seen) = crate::statistics::estimate_size(self.cat, t, self.exact);
        let rel = self.add_rel(RelInfo { tuples, rows: tuples, pages, seen, values: false, ext: vec![] }, Some((t, base)));
        self.columns(t, base, rel, inherited);
        rel
    }

    fn columns(&mut self, t: &'a Table, base: usize, rel: usize, inherited: bool) {
        let stats = self.cat.stats.get(&t.oid).cloned();
        for (i, c) in t.columns.iter().enumerate() {
            let s = stats.as_ref().and_then(|s| StatsRef::find(s, t, i, inherited));
            let first = |cols: &[usize]| cols.first() == Some(&i);
            let pk = t.pk_columns().unwrap_or(&[]);
            let whole = |x: &&crate::catalog::Index| x.more.as_ref().is_none_or(|m| m.pred.is_none() && m.method == 0);
            let unique = !inherited && (pk == [i] || t.indexes.iter().filter(whole).any(|x| x.unique && x.columns == [i]));
            // get_actual_variable_range()
            let index = if first(pk) { Some(t.oid) } else { t.indexes.iter().filter(whole).find(|x| first(&x.columns)).map(|x| x.oid) };
            let ends = index.filter(|_| !inherited && s.is_some()).map(|x| Ends::of(&self.cat.storage, x));
            self.column(base + i, rel, s, &c.ty, unique, ends);
        }
    }

    /// An index of a table with as many rows
    fn index_size(&self, t: &Table, index: &str, base: usize, tuples: f64, made: &[(Node, u32, usize)]) -> (IndexSize, Vec<Node>, bool) {
        let ix = t.indexes.iter().find(|i| i.name == index);
        let (keys, pred) = crate::optimizer::index_keys(self.cat, t, index);
        let mut width = 0.0;
        let mut distinct = Some(1.0);
        let mut nodes = Vec::new();
        for (i, k) in keys.iter().enumerate() {
            let n = match k {
                BExpr::Column(c) => Node::Var { index: base + c, levels_up: 0, ty: t.columns[*c].ty.clone() },
                _ if ix.is_some_and(|x| made.iter().any(|m| m.1 == x.oid && m.2 == i)) => {
                    let m = made.iter().find(|m| ix.is_some_and(|x| m.1 == x.oid) && m.2 == i).expect("tested");
                    strip(&norm(&m.0)).clone()
                }
                _ => {
                    let ty = ix.and_then(|x| self.cat.index_rules.get(self.cat, t, x).ok()).map_or(DataType::Text, |r| r.types[i].clone());
                    Node::Raw(String::new(), ty)
                }
            };
            let w = self.est.width(&n) as f64;
            let align = if w >= 8.0 && w % 8.0 == 0.0 { 8.0 } else if w % 4.0 == 0.0 { 4.0 } else { 1.0 };
            width = (width / align as f64).ceil() * align + w;
            distinct = distinct.zip(self.est.skippable(&n)).map(|(a, b)| a * b);
            nodes.push(n);
        }
        let unique = ix.is_none_or(|i| i.unique);
        let tuples = if pred.is_empty() {
            tuples
        } else {
            let pred: Vec<Node> = pred.iter().filter_map(|p| self.plain(p, t, base)).collect();
            clamp_row_est(tuples * self.est.clauselist(&pred.iter().collect::<Vec<_>>(), None))
        };
        (btree_size(tuples, width, if unique { None } else { distinct }), nodes, unique)
    }

    /// The simplest conditions of a predicate as nodes
    fn plain(&self, e: &BExpr, t: &Table, base: usize) -> Option<Node> {
        let col = |e: &BExpr| if let BExpr::Column(c) = e { Some(Node::Var { index: base + c, levels_up: 0, ty: t.columns[*c].ty.clone() }) } else { None };
        match e {
            BExpr::Column(_) => col(e),
            BExpr::Not(x) => Some(Node::BoolExpr { op: BoolOp::Not, args: vec![self.plain(x, t, base)?] }),
            BExpr::IsNull { expr, negated } => Some(Node::NullTest { arg: Box::new(col(expr)?), is_null: !negated, flat: true }),
            BExpr::Cmp { op, left, right } => {
                let l = col(left)?;
                let BExpr::Const(d) = &**right else { return None };
                let ty = expr_type(&l);
                let name = match op {
                    CmpOp::Eq => "=",
                    CmpOp::Ne => "<>",
                    CmpOp::Lt => "<",
                    CmpOp::Le => "<=",
                    CmpOp::Gt => ">",
                    CmpOp::Ge => ">=",
                };
                let o = pgcat::parse_oper::oper(name, ty, ty).ok()?;
                Some(Node::OpExpr { opno: o.oid, ret: pgcat::BOOLOID, args: vec![l, Node::Const { ty, typmod: -1, value: d.clone() }] })
            }
            _ => None,
        }
    }

    // ------------------------------------------------------------------
    // Plan nodes
    // ------------------------------------------------------------------

    /// Cost a node and those below it. `want`: what the node above takes
    /// from it (None: everything). Returns the relations in it
    pub fn node(&mut self, ex: &mut Ex, want: Option<&[Node]>, limit: f64) -> Rels {
        self.visit(ex, want, limit, None)
    }

    fn visit(&mut self, ex: &mut Ex, want: Option<&[Node]>, limit: f64, outer: Option<&Outer>) -> Rels {
        let changes = self.changes;
        for (_, name, x) in ex.before.iter_mut().chain(&mut ex.after) {
            self.changes = false;
            self.visit(x, None, 0.0, None);
            let mut p = Vec::new();
            params(x, &mut p);
            let keeps = p.is_empty() && matches!(x.sname, "Materialize" | "Function Scan" | "CTE Scan" | "WorkTable Scan" | "Sort");
            self.subs.insert(name.clone(), SubCost { cost: x.cost, keeps });
        }
        self.changes = changes && ex.sname != "Subquery Scan";
        let wanted = |n: &Node| want.is_none_or(|w| w.contains(&norm(n)));
        let mut target: Vec<Node> = ex.output.iter().filter(|n| wanted(n)).cloned().collect();
        if let Some(w) = want {
            let mut seen: Vec<Node> = Vec::new();
            target.retain(|n| {
                let n = norm(n);
                let new = !seen.contains(&n);
                seen.push(n);
                new
            });
            if ex.partitioned {
                ex.computed = w.iter().filter(|n| !matches!(n, Node::Var { .. } | Node::Below(_) | Node::Const { .. }) && !seen.contains(n)).cloned().collect();
            }
            // what the node above only sorts or groups by
            if ex.projects && ex.sname != "Subquery Scan" {
                target.extend(w.iter().filter(|n| !matches!(n, Node::Var { .. }) && !seen.contains(n)).cloned());
            }
        }
        // the keys of groups are in the target list, used or not
        if matches!(ex.sname, "Aggregate" | "Group" | "Unique" | "WindowAgg") || !ex.projects {
            let mut keys = Vec::new();
            for p in &ex.props {
                if matches!(p.1, Prop::Keys(_) | Prop::Sets(_) | Prop::Window { .. }) {
                    prop_nodes(&p.1, &mut keys);
                }
            }
            if ex.sname == "WindowAgg" {
                let mut x = &*ex;
                while let [c] = &x.children[..]
                    && matches!(c.sname, "WindowAgg" | "Sort" | "Incremental Sort")
                {
                    if c.sname == "WindowAgg" {
                        c.props.iter().filter(|p| matches!(p.1, Prop::Window { .. })).for_each(|p| prop_nodes(&p.1, &mut keys));
                    }
                    x = c;
                }
            }
            for k in keys {
                let k = norm(k);
                if ex.for_aggregates && !matches!(k, Node::Var { .. }) {
                    continue;
                }
                if !matches!(k, Node::Const { .. }) && !target.iter().any(|t| norm(t) == k) {
                    target.push(if ex.projects { k } else { Node::Below(Box::new(k)) });
                }
            }
        }
        target.extend(ex.more.iter().cloned());
        let mut need = Vec::new();
        // make_group_input_target(): the keys that are expressions are
        // computed below
        let mut keys: Vec<Node> = Vec::new();
        if matches!(ex.sname, "Aggregate" | "Group") {
            for p in ex.props.iter().filter(|p| matches!(p.1, Prop::Keys(_) | Prop::Sets(_))) {
                let mut v = Vec::new();
                prop_nodes(&p.1, &mut v);
                keys.extend(v.into_iter().map(norm).filter(|k| !matches!(k, Node::Var { .. } | Node::Const { .. })));
            }
        }
        if !keys.is_empty() {
            let over = |n: &Node| n.clone().map(&mut |x| keys.contains(x).then(|| Node::Below(Box::new(x.clone()))));
            target.iter().chain(own(ex)).for_each(|n| refs(&over(n), &mut need));
        }
        if ex.for_aggregates {
            // (make_agg() sorts by what no target list has)
            target.iter().for_each(|n| refs(n, &mut need));
            own(ex).into_iter().for_each(|n| refs(strip_below(n), &mut need));
        } else if keys.is_empty() {
            target.iter().chain(own(ex)).for_each(|n| refs(n, &mut need));
        }
        if ex.split == Split::Final {
            // (the states that partial aggregates made)
            let mut aggs = Vec::new();
            for n in target.iter().chain(&ex.filter) {
                n.clone().map(&mut |x| {
                    if matches!(x, Node::Aggref { .. }) {
                        aggs.push(norm(x));
                    }
                    None
                });
            }
            for n in ex.children.iter().flat_map(|c| &c.output) {
                if let n @ Node::Partial(..) = norm(n)
                    && let Node::Partial(x, _) = &n
                    && aggs.contains(x)
                    && !need.contains(&n)
                {
                    need.push(n);
                }
            }
        }
        ex.after.iter().for_each(|x| params(&x.2, &mut need));
        // Aggref and window functions take their arguments from below
        let mut rels = self.cost(ex, &target, &need, limit, outer);
        self.changes = changes;
        if changes || ex.children.iter().any(|c| c.junk > 0) {
            // preprocess_targetlist(): ctid, and tableoid for one of several
            // tables
            ex.junk = match ex.sname {
                "Seq Scan" | "Tid Scan" | "Index Scan" | "Index Only Scan" | "Bitmap Heap Scan" if ex.table.is_some() => 6,
                "Subquery Scan" => 0,
                "Append" | "Merge Append" => ex.children.first().map_or(0, |c| c.junk),
                _ => ex.children.iter().map(|c| c.junk).sum(),
            };
            if ex.is_scan || (ex.projects && !ex.children.is_empty() && !matches!(ex.sname, "Hash" | "Materialize")) {
                ex.cost.width += ex.junk;
            }
        }
        // a subquery that PostgreSQL plans on its own, though its scan is
        // not shown: another relation
        if ex.subquery {
            let rel = self.add_rel(RelInfo { tuples: ex.cost.rows, rows: ex.cost.rows, ..Default::default() }, None);
            for (e, info) in self.subquery_columns(ex, rel) {
                match &e {
                    Node::Var { index, .. } => drop(self.est.cols.insert(*index, info)),
                    _ => self.est.exprs.push((e, info)),
                }
            }
            rels = [rel].into();
        }
        // SS_charge_for_initplans()
        // (one row of EXISTS is enough)
        let cost = |c: Cost, one: bool| if one { c.startup + (c.total - c.startup) / clamp_row_est(c.rows) } else { c.total };
        let extra: f64 = ex.before.iter().map(|x| cost(x.2.cost, x.1.contains(" exists_"))).sum();
        ex.cost.startup += extra;
        ex.cost.total += extra;
        if ex.unified {
            self.unified.push((rels.clone(), ex.cost.rows));
        }
        rels
    }

    fn target_cost(&self, target: &[Node]) -> Qual {
        self.exprs(target)
    }

    fn width(&self, target: &[Node]) -> i32 {
        target.iter().map(|n| self.est.width(n) as i64).sum::<i64>().min(1073741823) as i32
    }

    /// The target list of a node above the joins: whole expressions, even
    /// if parts of them are computed below (set_pathtarget_cost_width())
    fn project_upper(&self, c: Cost, target: &[Node]) -> Cost {
        fn whole(n: &Node) -> Node {
            n.clone().map(&mut |x| if let Node::Below(x) = x { Some(whole(x)) } else { None })
        }
        self.project(c, &target.iter().map(whole).collect::<Vec<_>>())
    }

    /// The target list of a node that computes it (apply_projection_to_path())
    fn project(&self, c: Cost, target: &[Node]) -> Cost {
        let t = self.target_cost(target);
        Cost { startup: c.startup + t.startup, total: c.total + t.startup + t.per_tuple * c.rows, rows: c.rows, width: self.width(target) }
    }

    fn cost(&mut self, ex: &mut Ex, target: &[Node], need: &[Node], limit: f64, outer: Option<&Outer>) -> Rels {
        let rels = self.cost_of(ex, target, need, limit, outer);
        // path->parallel_workers
        let (workers, full) = match ex.sname {
            "Gather" | "Gather Merge" => (0, 0.0),
            "Nested Loop" | "Hash Join" | "Merge Join" => (ex.children[0].workers, ex.full),
            "Append" | "Merge Append" if ex.parallel > 0 => (ex.parallel, self.conf.gathered(ex.cost.rows, ex.parallel)),
            "Append" | "Merge Append" => {
                let n = ex.children.iter().map(|c| c.workers).max().unwrap_or(0);
                (n, ex.children.iter().map(|c| if c.workers > 0 { c.full } else { c.cost.rows }).sum())
            }
            _ if ex.parallel > 0 && ex.is_scan => (ex.parallel, ex.full),
            "Sort" | "Incremental Sort" | "Materialize" | "Hash" | "Memoize" => ex.children.first().map_or((0, 0.0), |c| (c.workers, c.full)),
            _ => ex.children.first().filter(|_| ex.sname != "Bitmap Heap Scan").map_or((0, 0.0), |c| (c.workers, 0.0)),
        };
        ex.workers = workers;
        ex.full = if workers == 0 { ex.cost.rows } else { full };
        rels
    }

    fn cost_of(&mut self, ex: &mut Ex, target: &[Node], need: &[Node], limit: f64, outer: Option<&Outer>) -> Rels {
        let conf = self.conf.clone();
        match ex.sname {
            "Nested Loop" | "Hash Join" | "Merge Join" => return self.join(ex, target, need),
            "Append" | "Merge Append" => return self.append(ex, target, need, limit, outer),
            "Seq Scan" | "Tid Scan" | "Index Scan" | "Index Only Scan" | "Bitmap Heap Scan" if ex.table.is_some() => return self.scan(ex, target, outer),
            _ => {}
        }
        let mut rels = Rels::new();
        // a query of its own, all of whose columns are computed
        let subquery = ex.sname == "Subquery Scan";
        let bounded = match (&ex.limit, ex.sname) {
            (Some(l), "Limit") => {
                let (o, n) = limits(l);
                if n > 0.0 && o >= 0.0 { n + o } else { 0.0 }
            }
            _ => 0.0,
        };
        if ex.sname == "ModifyTable" {
            let insert = ex.operation == Some("Insert");
            self.changes = !insert;
            let c = &mut ex.children[0];
            self.visit(c, if insert { None } else { Some(need) }, 0.0, None);
            self.changes = false;
            let wide = |t: &DataType| type_width(t.oid(), crate::syscat::typmod_of(t));
            c.cost.width += ex.extra.iter().map(wide).sum::<i32>();
            // the values become those of the columns
            let made: Vec<Node> = if insert { c.output.clone() } else { c.more.clone() };
            for (n, t) in made.iter().zip(&ex.into) {
                let n = norm(n);
                if expr_type(&n) != t.oid() || !matches!(n, Node::Var { .. }) {
                    c.cost.width += wide(t) - self.est.width(&n);
                }
                if expr_type(&n) != t.oid() && !matches!(n, Node::Const { .. }) {
                    c.cost.total += self.conf.cpu_operator * c.cost.rows;
                }
            }
            ex.cost = if ex.returning { c.cost } else { Cost { rows: 0.0, width: 0, ..c.cost } };
            return rels;
        }
        if ex.sname == "Recursive Union" {
            let [a, b] = &mut ex.children[..] else { return rels };
            self.visit(a, None, 0.0, None);
            self.work.push(a.cost);
            self.visit(b, None, 0.0, None);
            self.work.pop();
            let (a, b) = (a.cost, b.cost);
            let rows = a.rows + 10.0 * b.rows;
            ex.cost = Cost { startup: a.startup, total: a.total + 10.0 * b.total + conf.cpu_tuple * rows, rows, width: a.width.max(b.width) };
            return rels;
        }
        // preprocess_rowmarks()
        self.changes |= ex.sname == "LockRows";
        for c in &mut ex.children {
            rels.append(&mut self.visit(c, if subquery || ex.sname == "SetOp" { None } else { Some(need) }, if ex.sname == "Gather Merge" { limit } else { bounded }, if ex.sname == "Memoize" { outer } else { None }));
        }
        let input = ex.children.first().map(|c| c.cost).unwrap_or_default();
        ex.cost = match ex.sname {
            "Sort" => conf.sort(input, limit),
            "Incremental Sort" => {
                let first = prop(ex, "Presorted Key");
                // (the columns of a set operation belong to no relation)
                let mut below = &ex.children[0];
                while matches!(below.sname, "Unique" | "Aggregate" | "Limit" | "Gather" | "Gather Merge") {
                    below = &below.children[0];
                }
                let n = if below.sname == "SetOp" || (below.members && !below.of_joins) {
                    input.rows.max(2.0).min(crate::selfuncs::DEFAULT_NUM_DISTINCT)
                } else {
                    self.est.num_groups(&first.into_iter().map(strip_below).collect::<Vec<_>>(), input.rows.max(2.0), &|_| 1.0)
                };
                conf.incremental_sort(input, n, limit)
            }
            // (its keys are not asked of the scan below)
            "Memoize" => {
                let keys: Vec<Node> = ex.cached.iter().map(norm).collect();
                let calls = clamp_row_est(outer.map_or(1.0, |o| o.calls));
                let (n, guess) = self.est.groups(&keys.iter().collect::<Vec<_>>(), calls, &|_| 1.0);
                let m = conf.memoize(input, calls, (!guess).then_some(n), keys.iter().map(|k| self.est.width(k)).sum());
                (ex.memo, ex.lookups) = (m, calls);
                m.cost
            }
            "Hash" => Cost { startup: input.total, ..input },
            "Materialize" => conf.material(input),
            "Gather" | "Gather Merge" => {
                let c = &ex.children[0];
                // (rel->rows, or what the parts make together)
                let rows = if c.workers == 0 { input.rows } else if c.full > 0.0 && !(limit > 0.0 && matches!(c.sname, "Sort" | "Incremental Sort")) { c.full } else { conf.gathered(input.rows, c.workers) };
                let g = conf.gather(input, ex.workers.max(1), ex.sname == "Gather Merge", rows);
                let passed = target.iter().all(|n| matches!(n, Node::Var { .. } | Node::Below(_) | Node::Const { .. }));
                if passed { Cost { width: self.width(target), ..g } } else { self.project(g, target) }
            }
            "LockRows" => Cost { total: input.total + conf.cpu_tuple * input.rows, ..input },
            "Limit" => {
                let (o, n) = ex.limit.as_ref().map_or((0.0, 0.0), limits);
                conf.limit(input, o, n)
            }
            "Unique" => {
                let keys: Vec<&Node> = ex.call.iter().map(strip_below).collect();
                // (the rows of a UNION are all taken to be different)
                let below = &ex.children[0];
                let arms = below.members || below.sname == "Sort" && below.children[0].members;
                let n = if arms { input.rows } else { self.est.num_groups(&keys, input.rows, &|n| set_rows(n, Some(&self.est))) };
                Cost { total: input.total + conf.cpu_operator * input.rows * keys.len() as f64, rows: n, ..input }
            }
            "ProjectSet" => {
                let t = self.target_cost(target);
                let rows = input.rows * target.iter().map(|n| set_rows(n, Some(&self.est))).fold(1.0, f64::max);
                Cost {
                    startup: input.startup + t.startup,
                    total: input.total + t.startup + (conf.cpu_tuple + t.per_tuple) * input.rows + (rows - input.rows) * conf.cpu_tuple / 2.0,
                    rows,
                    width: self.width(target),
                }
            }
            "Aggregate" | "Group" => self.aggregate(ex, input, target),
            "WindowAgg" => self.window(ex, input, target),
            "SetOp" => self.set_op(ex, target),
            "Subquery Scan" => {
                rels = [self.subquery(ex)].into();
                let rel = *rels.first().expect("added");
                let filter: Vec<&Node> = ex.filter.iter().collect();
                let rows = clamp_row_est(input.rows * self.est.clauselist(&filter, None));
                self.est.rels[rel].rows = rows;
                let trivial = !ex.hidden && target.iter().all(|n| matches!(n, Node::Var { .. })) && target.len() == ex.children[0].output.len();
                if filter.is_empty() && trivial {
                    Cost { rows, width: self.width(target), ..input }
                } else {
                    let q = self.exprs(filter);
                    let c = Cost { startup: input.startup + q.startup, total: input.total + q.startup + (conf.cpu_tuple + q.per_tuple) * input.rows, rows, width: 0 };
                    self.project(c, target)
                }
            }
            "Result" => self.result(ex, input, target),
            // Values Scan, Function Scan, CTE Scan, WorkTable Scan and the
            // scans of catalogs
            _ => return self.other_scan(ex, target),
        };
        rels
    }

    fn result(&mut self, ex: &Ex, input: Cost, target: &[Node]) -> Cost {
        let once = prop(ex, "One-Time Filter");
        if ex.props.iter().any(|p| p.0 == "Replaces" && !matches!(&p.1, Prop::Text(t) if t == "MinMaxAggregate" || t == "Aggregate")) || matches!(once[..], [Node::Const { value: Datum::Bool(false) | Datum::Null, .. }]) {
            // make_one_rel() of a relation that is known to be empty
            return Cost { startup: 0.0, total: 0.0, rows: 0.0, width: 0 };
        }
        if ex.children.is_empty() {
            let q = self.exprs(once);
            let q = q.startup + q.per_tuple;
            return self.project(Cost { startup: q, total: self.conf.cpu_tuple + q, rows: 1.0, width: 0 }, target);
        }
        if !once.is_empty() {
            return Cost { width: self.width(target), ..input };
        }
        let filter: Vec<&Node> = ex.filter.iter().collect();
        let q = self.exprs(filter.iter().copied());
        let rows = if filter.is_empty() { input.rows } else { clamp_row_est(input.rows * self.est.clauselist(&filter, None)) };
        let c = Cost { startup: input.startup + q.startup, total: input.total + q.startup + (self.conf.cpu_tuple + q.per_tuple) * input.rows, rows, width: 0 };
        self.project(c, target)
    }

    /// The columns of a subquery in FROM (examine_simple_variable())
    fn subquery(&mut self, ex: &Ex) -> usize {
        let inner = &ex.children[0];
        let rows = inner.cost.rows;
        let rel = self.add_rel(RelInfo { tuples: rows, rows, ..Default::default() }, None);
        let Some((base, n)) = ex.vars else { return rel };
        for (i, (_, info)) in self.subquery_columns(inner, rel).into_iter().enumerate().take(n) {
            self.est.cols.insert(base + i, info);
        }
        rel
    }

    fn subquery_columns(&self, inner: &Ex, rel: usize) -> Vec<(Node, ColInfo)> {
        let mut top = inner;
        let mut keys: Option<Vec<Node>> = None;
        while matches!(top.sname, "Limit" | "LockRows" | "Sort" | "Unique" | "Result") && top.children.len() == 1 {
            if top.sname == "Unique" {
                keys = Some(top.call.iter().map(norm).collect());
            }
            top = &top.children[0];
        }
        let sets = top.sname == "SetOp" || top.members || top.props.iter().any(|p| matches!(p.1, Prop::Sets(_)));
        if matches!(top.sname, "Aggregate" | "Group") && top.strategy != Some("Plain") {
            keys = Some(prop(top, "Group Key").into_iter().map(norm).collect());
        }
        let column = |e: &Node| {
            let e = norm(e);
            let mut info = ColInfo { rel, stats: None, unique: false, ends: None, width: self.est.width(&e) };
            match &keys {
                _ if sets => {}
                Some(k) => info.unique = k.len() == 1 && k[0] == e,
                None => {
                    if let Node::Var { index, .. } = &e {
                        info.stats = self.est.cols.get(index).and_then(|c| c.stats.clone());
                    }
                }
            }
            (e, info)
        };
        inner.output.iter().map(column).collect()
    }

    fn other_scan(&mut self, ex: &mut Ex, target: &[Node]) -> Rels {
        let conf = &self.conf;
        let mut per_row = conf.cpu_tuple;
        let mut call = 0.0;
        let mut pages = 0.0;
        let tuples = match ex.sname {
            "Function Scan" => {
                let q = self.exprs(&ex.call);
                call = q.startup + q.per_tuple;
                clamp_row_est(ex.call.iter().map(|n| set_rows(n, Some(&self.est))).fold(0.0, f64::max))
            }
            // set_tablefunc_size_estimates()
            "Table Function Scan" => {
                let q = self.exprs(&ex.call);
                call = q.startup + q.per_tuple;
                100.0
            }
            "WorkTable Scan" => {
                per_row += conf.cpu_tuple;
                clamp_row_est(10.0 * self.work.last().map_or_else(crate::optimizer::work_rows, |c| c.rows))
            }
            "CTE Scan" => {
                per_row += conf.cpu_tuple;
                match ex.cte.as_ref().and_then(|c| self.subs.get(c)) {
                    Some(s) => s.cost.rows,
                    None => ex.count.unwrap_or(1.0),
                }
            }
            "Values Scan" => {
                per_row += conf.cpu_operator;
                ex.count.unwrap_or(1.0)
            }
            _ => ex.count.unwrap_or(1.0),
        };
        if ex.sname == "Seq Scan" {
            // a catalog
            let w: i32 = ex.output.iter().map(|n| self.est.width(n)).sum();
            pages = (tuples * (w as f64 + 28.0) / 8168.0).ceil();
        }
        let filter: Vec<Node> = ex.filter.clone();
        let rel = self.add_rel(RelInfo { tuples, rows: tuples, pages, values: ex.sname == "Values Scan", ..Default::default() }, None);
        if let Some((base, n)) = ex.vars {
            for (i, ty) in ex.types.iter().enumerate().take(n) {
                self.column(base + i, rel, None, ty, i == 0 && ex.has_oid, None);
            }
        }
        let filter: Vec<&Node> = filter.iter().collect();
        let rows = clamp_row_est(tuples * self.est.clauselist(&filter, None));
        self.est.rels[rel].rows = rows;
        let mut c = self.conf.seq_scan((tuples, pages), per_row, self.exprs(filter), rows);
        c.startup += call;
        c.total += call;
        ex.cost = self.project(c, target);
        [rel].into()
    }

    /// Scans of a table, through an index or not
    fn scan(&mut self, ex: &mut Ex, target: &[Node], outer: Option<&Outer>) -> Rels {
        let t = ex.table.as_ref().and_then(|t| self.cat.scanned(t)).expect("a table");
        let base = ex.vars.map_or(0, |v| v.0);
        let rel = self.table(t, base, false);
        // the expressions of indexes
        let known = self.cat.stats.get(&t.oid);
        for (n, index, k) in &ex.keys {
            let Some(x) = t.indexes.iter().find(|x| x.oid == *index) else { continue };
            let Ok(rule) = self.cat.index_rules.get(self.cat, t, x) else { continue };
            let ty = &rule.types[*k];
            let s = known.and_then(|s| StatsRef::of_index(s, *index, *k));
            let width = s.as_ref().map(|s| s.width).filter(|w| *w > 0).unwrap_or_else(|| type_width(ty.oid(), crate::syscat::typmod_of(ty)));
            let whole = x.more.as_ref().is_none_or(|m| m.pred.is_none());
            let ends = (*k == 0 && s.is_some() && whole).then(|| Ends::of(&self.cat.storage, *index));
            self.est.exprs.push((strip(&norm(n)).clone(), ColInfo { rel, stats: s, unique: x.unique && x.columns.len() == 1 && whole, ends, width }));
        }
        crate::statext_sel::relation(self.cat, &mut self.est, t, base, rel, false, &|s, k| ex.keys.iter().find(|x| x.1 == s.oid && x.2 == k).map(|x| norm(&x.0)));
        // (what is grouped above are the rows of the whole table)
        if let Some(p) = ex.above.as_ref().and_then(|p| self.cat.scanned(p)).filter(|_| self.est.rels[rel].ext.is_empty()) {
            crate::statext_sel::relation(self.cat, &mut self.est, p, base, rel, true, &|_, _| None);
        }
        let r = self.est.rels[rel].clone();
        let conds = prop(ex, "Index Cond");
        let conds = if ex.tree.is_some() { vec![] } else if ex.sname == "Bitmap Heap Scan" { prop(&ex.children[0], "Index Cond") } else { conds };
        let all: Vec<&Node> = if ex.tree.is_some() { ex.whole.iter().collect() } else { conds.iter().copied().chain(&ex.filter).chain(&ex.implied).collect() };
        // those that use the outer side of the nested loop are not this
        // relation's own
        let joins = |n: &Node| {
            outer.is_some_and(|o| {
                let mut hit = false;
                n.clone().map(&mut |x| {
                    hit |= matches!(x, Node::Var { index, .. } if o.vars.contains(index));
                    None
                });
                hit
            })
        };
        let mine: Vec<&Node> = all.iter().copied().filter(|n| !joins(n)).collect();
        self.est.rels[rel].rows = clamp_row_est(r.tuples * self.est.clauselist(&mine, None));
        let theirs: Vec<&Node> = all.iter().copied().filter(|n| joins(n)).collect();
        if ex.sname == "Tid Scan" {
            // CURRENT OF selects at most one row
            self.est.rels[rel].rows = 1.0;
        }
        let rows = clamp_row_est(r.tuples * self.est.with_params(&mine, &theirs)).min(self.est.rels[rel].rows);
        let full = rows;
        let rows = self.conf.part(rows, ex.parallel);
        let conf = self.conf.shared(ex.parallel);
        let size = (r.tuples, r.pages);
        let filter = self.exprs(&ex.filter);
        let loops = outer.map_or(1.0, |o| o.loops);
        let mut bitmap = None;
        let tree = ex.tree;
        let c = if let Some((cost, share, pages)) = tree {
            conf.bitmap_scan(size, cost, pages, share, self.exprs(&ex.whole), loops, rows)
        } else if ex.sname == "Tid Scan" {
            // cost_tidscan()
            Cost { total: conf.random_page + conf.cpu_tuple + filter.startup + filter.per_tuple, startup: filter.startup, rows, width: 0 }
        } else if ex.sname == "Seq Scan" {
            conf.seq_scan(size, self.conf.cpu_tuple, filter, rows)
        } else {
            let index = ex.index.clone().or_else(|| ex.children.first().and_then(|c| c.index.clone())).unwrap_or_default();
            let (ix, keys, unique) = self.index_size(t, &index, base, r.tuples, &ex.keys);
            // btcostestimate(): conditions on the first keys
            let mut scans = 1.0;
            let mut arrays = false;
            let mut equal = vec![false; keys.len()];
            for c in &conds {
                let (left, eq) = match c {
                    Node::ScalarArrayOpExpr { args, .. } => {
                        arrays = true;
                        scans *= args.get(1).map_or(1.0, |a| array_length(a, None)).max(1.0);
                        (args.first(), true)
                    }
                    c => (children(c).first().map(|_| c).and_then(|c| if let Node::OpExpr { args, .. } = c { args.first() } else { None }), equality(c).is_some()),
                };
                let at = left.and_then(|l| keys.iter().position(|k| *k == norm(strip(l)))).or_else(|| keys.iter().position(|k| matches!(k, Node::Raw(..))));
                if let Some(k) = at {
                    equal[k] |= eq;
                }
            }
            // (add_predicate_to_index_quals())
            let (theirs, quals): (Vec<&Node>, Vec<&Node>) = conds.iter().copied().chain(&ex.implied).partition(|n| joins(n));
            let share = self.est.with_params(&quals, &theirs);
            let found = if unique && !arrays && equal.iter().all(|e| *e) {
                1.0
            } else {
                scans = scans.min((ix.pages * 0.3333333).ceil()).max(1.0);
                (share * r.tuples / scans).round_ties_even()
            };
            let args = conds.iter().filter_map(|c| if let Node::OpExpr { args, .. } | Node::ScalarArrayOpExpr { args, .. } = c { args.get(1) } else { None });
            let args = self.exprs(args);
            let method = t.index_method(&index);
            let sorted = method == crate::opclasscmds::BTREE;
            let mut share = share;
            let (startup, total) = if sorted {
                use crate::optimizer::Found;
                let place = |n: &Node| keys.iter().position(|k| *k == norm(strip(n))).or_else(|| keys.iter().position(|k| matches!(k, Node::Raw(..)))).unwrap_or(0);
                let mut all: Vec<(usize, Found, &Node)> = conds.iter().map(|c| match c {
                    Node::OpExpr { args, .. } => (args.first().map_or(0, place), if equality(c).is_some() { Found::Equal } else { Found::Bound }, *c),
                    Node::ScalarArrayOpExpr { opno, args, .. } => {
                        let len = args.get(1).map(|a| array_length(a, None) as usize);
                        (args.first().map_or(0, place), Found::Array { len, equal: crate::pgcat::oper_row(*opno).is_some_and(|o| o.name == "=") }, *c)
                    }
                    Node::NullTest { arg, is_null, .. } => (place(arg), if *is_null { Found::Null } else { Found::NotNull }, *c),
                    Node::RowCompare { ops, .. } => (ops.first().map_or(0, |o| if let Node::OpExpr { args, .. } = o { args.first().map_or(0, place) } else { 0 }), Found::Row, *c),
                    c => (place(c), Found::Equal, *c),
                }).collect();
                all.sort_by_key(|a| a.0);
                let kinds: Vec<(usize, Found)> = all.iter().map(|a| (a.0, a.1)).collect();
                let share = |of: &[usize]| {
                    let (theirs, quals): (Vec<&Node>, Vec<&Node>) = of.iter().map(|i| all[*i].2).chain(&ex.implied).partition(|n| joins(n));
                    self.est.with_params(&quals, &theirs)
                };
                let (found, scans) = crate::costsize::btree_bounds(&kinds, keys.len(), unique, ix.pages, r.tuples, &|k| self.est.skippable(&keys[k]), &share);
                let c = self.conf.btree(ix, found, scans, conds.len(), args, loops);
                (c.0, c.1)
            } else if method == crate::opclasscmds::GIN {
                let classes = t.indexes.iter().find(|i| i.name == index).and_then(|i| Some(self.cat.index_rules.get(self.cat, t, i).ok()?.classes(i))).unwrap_or_default();
                let all: Vec<_> = conds.iter().filter_map(|c| {
                    let Node::OpExpr { opno, args, .. } = c else { return None };
                    let k = keys.iter().position(|k| *k == norm(strip(&args[0]))).unwrap_or(0);
                    let value = if let Some(Node::Const { value, .. }) = args.get(1).map(strip) { Some(value) } else { None };
                    Some((k, crate::gin::counts_of(*classes.get(k)?, crate::pgcat::oper_row(*opno)?.name, value)))
                }).collect();
                let per_row = keys.iter().zip(&classes).map(|(k, class)| class.keys_of(self.est.width(k) as f64)).sum();
                crate::gin::sought(&all).map_or((0.0, 0.0), |n| self.conf.gin(r.tuples.min(ix.tuples), per_row, n, conds.len(), share, loops))
            } else if method == crate::brin::BRIN {
                let more = t.indexes.iter().find(|i| i.name == index).and_then(|i| i.more.as_deref());
                let used = |k: &Node| conds.iter().any(|c| match c {
                    Node::OpExpr { args, .. } | Node::ScalarArrayOpExpr { args, .. } => args.first().is_some_and(|a| *k == norm(strip(a))),
                    _ => false,
                });
                let cor = keys.iter().filter(|k| used(k)).map(|k| self.est.correlation(k).abs()).fold(0.0, f64::max);
                let (cost, part) = self.conf.brin(size.1, crate::brin::pages_per_range(more), crate::brin::width(more, &keys.iter().map(|k| self.est.width(k) as f64).collect::<Vec<_>>()), share, cor, args, loops);
                share = part;
                cost
            } else {
                self.conf.other_index(method, ix, found, conds.len(), args, loops)
            };
            if ex.sname != "Bitmap Heap Scan" {
                let mut cor = keys.first().filter(|_| sorted).map_or(0.0, |k| self.est.correlation(k));
                if keys.len() > 1 {
                    cor *= 0.75;
                }
                conf.index_scan(size, (startup, total), ix, share, cor, filter, loops, rows, if ex.sname == "Index Only Scan" { 1.0 - r.seen } else { 1.0 })
            } else {
                let found = clamp_row_est(share * r.tuples);
                bitmap = Some(Cost { startup: 0.0, total, rows: found, width: 0 });
                // cost_bitmap_tree_node()
                let index = total + 0.1 * self.conf.cpu_operator * rows;
                conf.bitmap_scan(size, index, ix.pages, share, self.exprs(conds) + filter, loops, rows)
            }
        };
        ex.full = full;
        if let Some(b) = bitmap {
            ex.children[0].cost = b;
        }
        if tree.is_some() {
            fn costs(ex: &mut Ex, tuples: f64) {
                if let Some((cost, share, _)) = ex.tree {
                    let whole = ex.sname != "Bitmap Index Scan";
                    ex.cost = Cost { startup: if whole { cost } else { 0.0 }, total: cost, rows: clamp_row_est(share * tuples), width: 0 };
                }
                ex.children.iter_mut().for_each(|c| costs(c, tuples));
            }
            ex.children.iter_mut().for_each(|c| costs(c, r.tuples));
        }
        ex.cost = self.project(c, target);
        [rel].into()
    }

    fn append(&mut self, ex: &mut Ex, target: &[Node], need: &[Node], limit: f64, outer: Option<&Outer>) -> Rels {
        let conf = self.conf.clone();
        let mut out = Cost::default();
        let mut bytes = 0.0;
        let mut own = RelInfo::default();
        for (k, c) in ex.children.iter_mut().enumerate() {
            let want: Option<Vec<Node>> = match (&ex.maps, ex.vars) {
                (Some(maps), Some((base, n))) => {
                    let column = |i: usize| c.output.get(maps[k].as_ref().map_or(i, |m| m[i])).map(norm);
                    Some(need.iter().filter_map(|w| if let Node::Var { index, .. } = w { index.checked_sub(base).filter(|i| *i < n).and_then(column) } else { None }).collect())
                }
                _ => None,
            };
            let looked = outer.map(|o| Outer { loops: c.loops.unwrap_or(1.0), ..o.clone() });
            let rels = self.visit(c, want.as_deref(), if ex.ordered { limit } else { 0.0 }, looked.as_ref());
            if ex.maps.is_some() && ex.tables.is_empty() {
                if self.changes {
                    c.junk += 4;
                    c.cost.width += 4;
                }
                // (the parent's tableoid is computed in each part)
                c.cost.width += target.iter().filter(|t| matches!(t, Node::Var { index, .. } if ex.vars.is_some_and(|v| *index == v.0 + v.1))).count() as i32 * 4;
                own.tuples += rels.iter().map(|r| self.est.rels[*r].tuples).sum::<f64>();
            }
            if !ex.computed.is_empty() {
                let q = self.exprs(&ex.computed);
                c.cost.startup += q.startup;
                c.cost.total += q.startup + q.per_tuple * c.cost.rows;
                c.cost.width += self.width(&ex.computed);
            }
            if k == 0 || ex.ordered {
                out.startup += c.cost.startup;
            }
            out.total += c.cost.total;
            out.rows += c.cost.rows;
            bytes += c.cost.rows * c.cost.width as f64;
        }
        if ex.parallel > 0 {
            let parts: Vec<(Cost, u32)> = ex.children.iter().map(|c| (c.cost, c.workers)).collect();
            out = conf.parallel_append(&parts, ex.alone, ex.parallel);
        } else if ex.sname == "Merge Append" {
            out = conf.merge_append(out, ex.children.len());
        } else if ex.children.len() > 1 {
            out.total += conf.cpu_tuple * 0.5 * out.rows;
        }
        own.rows = out.rows;
        out.width = if out.rows > 0.0 { (bytes / out.rows).round_ties_even() as i32 } else { 0 };
        if ex.maps.is_none() {
            // a set operation: its columns have no statistics
            if ex.set_op {
                out.width = ex.children[0].output.iter().map(|n| type_width(expr_type(n), -1)).sum();
            }
            ex.cost = out;
            return Rels::new();
        }
        ex.cost = out;
        if !ex.tables.is_empty() {
            let mut rels = Rels::new();
            for (name, base, tuples, rows) in &ex.tables {
                let rel = self.add_rel(RelInfo { tuples: *tuples, rows: *rows, ..Default::default() }, None);
                rels.insert(rel);
                if let Some(t) = self.cat.scanned(name) {
                    self.columns(t, *base, rel, true);
                    crate::statext_sel::relation(self.cat, &mut self.est, t, *base, rel, true, &|_, _| None);
                }
            }
            return rels;
        }
        let t = ex.table.as_ref().and_then(|t| self.cat.scanned(t));
        let rel = self.add_rel(own, None);
        // (nothing is known of the columns of a UNION ALL)
        if let (None, Some((base, n))) = (t, ex.vars) {
            for (i, ty) in ex.types.iter().enumerate().take(n) {
                self.column(base + i, rel, None, ty, false, None);
            }
        }
        if let (Some(t), Some((base, _))) = (t, ex.vars) {
            self.columns(t, base, rel, true);
            // (the expressions are in the scans below)
            crate::statext_sel::relation(self.cat, &mut self.est, t, base, rel, true, &|_, _| None);
        }
        [rel].into()
    }

    fn set_op(&mut self, ex: &mut Ex, target: &[Node]) -> Cost {
        let mut swapped = false;
        let c = self.set_op_cost(ex, target, &mut swapped);
        ex.swap = swapped;
        c
    }

    fn set_op_cost(&mut self, ex: &Ex, target: &[Node], swapped: &mut bool) -> Cost {
        let (l, r) = (&ex.children[0], &ex.children[1]);
        let grouped = |x: &Ex| {
            let mut x = x;
            while matches!(x.sname, "Limit" | "Sort") && x.children.len() == 1 {
                x = &x.children[0];
            }
            matches!(x.sname, "Aggregate" | "Group" | "Unique")
        };
        let groups = |x: &Ex| if grouped(x) { x.cost.rows } else { self.est.num_groups(&x.output.iter().map(strip_below).collect::<Vec<_>>(), x.cost.rows, &|n| set_rows(n, Some(&self.est))) };
        let command = ex.command.unwrap_or("");
        let (gl, gr) = (groups(l), groups(r));
        let (n, swap) = if command.starts_with("Intersect") { (gl.min(gr), gr < gl) } else { (gl, false) };
        *swapped = swap;
        let (l, r) = if swap { (r.cost, l.cost) } else { (l.cost, r.cost) };
        let rows = match command {
            "Except All" => l.rows,
            "Intersect All" => l.rows.min(r.rows),
            _ => n,
        };
        let compare = self.conf.cpu_operator * (l.rows + r.rows) * ex.output.len().max(target.len()) as f64;
        if ex.strategy == Some("Sorted") {
            let total = l.total + r.total + compare + self.conf.cpu_operator * rows;
            return Cost { startup: l.startup + r.startup, total, rows, width: target.iter().map(|n| type_width(expr_type(n), -1)).sum() };
        }
        let startup = l.total + r.total + compare;
        Cost { startup, total: startup + self.conf.cpu_operator * rows, rows, width: target.iter().map(|n| type_width(expr_type(n), -1)).sum() }
    }

    fn aggregate(&mut self, ex: &mut Ex, input: Cost, target: &[Node]) -> Cost {
        // the aggregates, each once (preprocess_aggrefs())
        let mut aggs: Vec<Node> = Vec::new();
        for n in target.iter().chain(&ex.filter) {
            n.clone().map(&mut |x| {
                if matches!(x, Node::Aggref { .. }) && !aggs.contains(x) {
                    aggs.push(x.clone());
                }
                None
            });
        }
        let (mut trans, mut fin, mut space) = (Qual::default(), Qual::default(), 0.0);
        let mut states: Vec<(u32, &Vec<Node>, bool, &Option<Box<Node>>)> = Vec::new();
        for a in &aggs {
            let Node::Aggref { aggfnoid, direct, args, distinct, filter, .. } = a else { continue };
            let Some(row) = pgcat::aggregate(*aggfnoid) else { continue };
            let (t, f, m) = self.conf.agg_state(*aggfnoid, ex.split);
            if ex.split != Split::Partial {
                fin = fin + f;
            }
            fin = fin + self.exprs(direct.iter().flatten());
            let state = (row.transfn, args, *distinct, filter);
            if states.contains(&state) {
                continue;
            }
            states.push(state);
            trans = trans + t;
            if ex.split != Split::Final {
                trans = trans + self.exprs(args) + filter.as_ref().map_or(Qual::default(), |f| self.expr(f));
            }
            if ex.split == Split::Partial {
                fin = fin + f;
            }
            space += m;
        }
        let n = states.len();
        let sets = ex.props.iter().find_map(|p| if let Prop::Sets(s) = &p.1 { Some(s) } else { None });
        let groups = |keys: &[&Node]| self.est.num_groups(&keys.iter().map(|k| strip_below(k)).collect::<Vec<_>>(), input.rows, &|n| set_rows(n, Some(&self.est)));
        let having: Vec<&Node> = ex.filter.iter().collect();
        let q = self.exprs(having.iter().copied());
        let share = self.est.clauselist(&having, None);
        // the end of cost_agg()
        let kept = |mut c: Cost| {
            if !having.is_empty() {
                c.startup += q.startup;
                c.total += q.startup + c.rows * q.per_tuple;
                c.rows = clamp_row_est(c.rows * share);
            }
            c
        };
        let mut partitions = None;
        let c = if let Some(sets) = sets {
            // create_groupingsets_path()
            let mut out: Option<Cost> = None;
            let nothing = Cost { startup: 0.0, total: 0.0, ..input };
            let empty = sets.iter().filter(|s| s.1.is_empty()).count() as f64;
            let hashed = sets.iter().filter(|s| !s.1.is_empty()).count();
            if empty > 0.0 {
                let how = if hashed > 0 { 'm' } else { 'p' };
                let mut c = self.conf.agg(how, input, 0, empty, trans, fin, n, space);
                if hashed == 0 {
                    c.rows = empty;
                }
                out = Some(kept(c));
            }
            for s in sets.iter().filter(|s| !s.1.is_empty()) {
                let keys: Vec<&Node> = s.1.iter().collect();
                partitions.get_or_insert(self.conf.agg_partitions(groups(&keys), n, input.width, space));
                let from = if out.is_none() { input } else { nothing };
                let c = kept(self.conf.agg('h', from, keys.len(), groups(&keys), trans, fin, n, space));
                out = Some(match out {
                    None => c,
                    Some(o) => Cost { total: o.total + c.total, rows: o.rows + c.rows, ..o },
                });
            }
            out.unwrap_or_default()
        } else {
            let keys = prop(ex, "Group Key");
            let how = match ex.strategy {
                Some("Plain") => 'p',
                Some("Sorted") => 's',
                _ => 'h',
            };
            // (the rows of a set operation are all taken to be different)
            let union = ex.children[0].members && ex.children[0].set_op;
            let groups = if union { input.rows } else { groups(&keys) };
            partitions = if how == 'h' { Some(self.conf.agg_partitions(groups, n, input.width, space)) } else { None };
            if ex.sname == "Group" {
                // cost_group()
                kept(Cost { total: input.total + self.conf.cpu_operator * input.rows * keys.len() as f64, rows: groups, ..input })
            } else {
                kept(self.conf.agg(how, input, keys.len(), groups, trans, fin, n, space))
            }
        };
        ex.partitions = partitions;
        self.project_upper(c, target)
    }

    /// cost_windowagg()
    fn window(&mut self, ex: &Ex, input: Cost, target: &[Node]) -> Cost {
        let conf = &self.conf;
        let Some(Prop::Window { name, partition, order, frame }) = ex.props.iter().map(|p| &p.1).find(|p| matches!(p, Prop::Window { .. })) else { return input };
        let (mut startup, mut total) = (input.startup, input.total);
        let mut funcs: Vec<&Node> = Vec::new();
        let mut seen: Vec<Node> = Vec::new();
        for t in target {
            t.clone().map(&mut |x| {
                if matches!(x, Node::Over { window, .. } if window == name) && !seen.contains(x) {
                    seen.push(x.clone());
                }
                if matches!(x, Node::Below(_)) { Some(Node::Raw(String::new(), DataType::Text)) } else { None }
            });
        }
        funcs.extend(&seen);
        for f in funcs {
            let Node::Over { args, filter, .. } = f else { continue };
            let q = self.exprs(args) + filter.as_ref().map_or(Qual::default(), |f| self.expr(f)) + self.ops(1.0);
            startup += q.startup;
            total += q.per_tuple * input.rows;
        }
        total += conf.cpu_operator * (partition.len() + order.len()) as f64 * input.rows;
        total += conf.cpu_tuple * input.rows;
        // get_windowclause_startup_tuples()
        let groups = |k: &[(Node, String)], rows: f64| self.est.num_groups(&k.iter().map(|k| strip_below(&k.0)).collect::<Vec<_>>(), rows, &|n| set_rows(n, Some(&self.est)));
        let part = if partition.is_empty() { input.rows } else { input.rows / groups(partition, input.rows) };
        let peers = if order.is_empty() { 1.0 } else { part / groups(order, part) };
        let text: String = frame.iter().map(|f| if let Frag::Text(t) = f { t } else { "?" }).collect();
        let (mode, end) = (text.split(' ').next().unwrap_or("").to_string(), text.split("AND ").nth(1).unwrap_or("CURRENT ROW").to_string());
        let mut first = if end.starts_with("UNBOUNDED FOLLOWING") {
            part
        } else if end.starts_with("CURRENT ROW") {
            match mode.as_str() {
                "ROWS" => 1.0,
                _ if order.is_empty() => part,
                _ => peers,
            }
        } else if end.contains("PRECEDING") {
            1.0
        } else {
            let offset = match frame.iter().rev().find_map(|f| if let Frag::Expr(n) = f { Some(n) } else { None }) {
                Some(Node::Const { value: Datum::Null, .. }) => 1.0,
                Some(Node::Const { value, .. }) if value.as_i64().is_some() => value.as_i64().unwrap_or(1) as f64,
                _ => part / peers * crate::selfuncs::DEFAULT_INEQ_SEL,
            };
            if mode == "ROWS" { offset + 1.0 } else { peers * (offset + 1.0) }
        };
        if !partition.is_empty() || !order.is_empty() {
            first += 1.0;
        }
        let first = clamp_row_est(first.min(part));
        if first > 1.0 {
            startup += (total - startup) / input.rows * (first - 1.0);
        }
        self.project_upper(Cost { startup, total, rows: input.rows, width: 0 }, target)
    }

    // ------------------------------------------------------------------
    // Joins
    // ------------------------------------------------------------------

    /// Has the inner relation at most one row for each outer one
    /// (innerrel_is_unique())? `clauses` join them
    fn inner_unique(&self, inner: &Ex, rels: &Rels, clauses: &[&Node]) -> bool {
        if rels.len() != 1 {
            return false;
        }
        let rel = *rels.first().expect("tested");
        let mut equal: Vec<usize> = Vec::new();
        let mut unique = false;
        let mut side = |a: &Node, b: &Node| {
            if self.est.relids(b).contains(&rel) {
                return;
            }
            if let Node::Var { index, .. } = strip(a)
                && let Some(c) = self.est.cols.get(index)
                && c.rel == rel
            {
                unique |= c.unique;
                equal.push(*index);
            }
        };
        fn conditions<'e>(ex: &'e Ex, out: &mut Vec<&'e Node>) {
            out.extend(prop(ex, "Index Cond").into_iter().chain(&ex.filter));
            ex.children.iter().for_each(|c| conditions(c, out));
        }
        let mut all: Vec<&Node> = clauses.to_vec();
        conditions(inner, &mut all);
        for (l, r) in all.into_iter().filter_map(equality) {
            side(l, r);
            side(r, l);
        }
        let Some((t, base)) = self.tables[rel] else { return unique };
        let covers = |c: &[usize]| !c.is_empty() && c.iter().all(|c| equal.contains(&(base + c)));
        unique || covers(t.pk_columns().unwrap_or(&[])) || t.indexes.iter().any(|i| i.unique && i.plain() && covers(&i.columns))
    }

    fn join(&mut self, ex: &mut Ex, target: &[Node], need: &[Node]) -> Rels {
        let join = ex.join.unwrap_or("Inner");
        let mut wants = need.to_vec();
        params(&ex.children[1], &mut wants);
        let given = |x: &Ex, w: &[Node]| -> Vec<Node> { w.iter().filter(|n| matches!(n, Node::Var { .. }) || x.output.iter().any(|o| norm(o) == **n)).cloned().collect() };
        let (l, r) = ex.children.split_at_mut(1);
        let (l, r) = (&mut l[0], &mut r[0]);
        let (wants, need) = (given(l, &wants), given(r, need));
        let lrels = self.visit(l, Some(&wants), 0.0, None);
        let by_index = r.looked_up;
        let memo = r.sname == "Memoize";
        // get_loop_count(): of the relations whose values it takes
        let lfull = l.full;
        let mut loops = lfull;
        if by_index {
            let scan = if memo { &r.children[0] } else { &*r };
            let conds = if scan.sname == "Bitmap Heap Scan" { prop(&scan.children[0], "Index Cond") } else { prop(scan, "Index Cond") };
            let from: BTreeSet<usize> = conds.into_iter().flat_map(|c| self.est.relids(&norm(c))).filter(|i| lrels.contains(i)).collect();
            let rows = |i: usize| self.unified.iter().filter(|u| u.0.contains(&i)).map(|u| u.1).fold(self.est.rels[i].rows, f64::min);
            loops = from.iter().map(|i| rows(*i)).fold(f64::INFINITY, f64::min);
            if !loops.is_finite() {
                loops = lfull;
            }
            loops = scan.loops.unwrap_or(loops);
        }
        let outer = by_index.then(|| Outer { loops, calls: l.cost.rows, vars: self.est.cols.iter().filter(|c| lrels.contains(&c.1.rel)).map(|c| *c.0).collect(), rels: lrels.clone() });
        // (columns that a condition of the join reads are there above the
        // scan, though the index has checked it)
        let mut need = need;
        if let Some(o) = &outer {
            let r = if memo { &r.children[0] } else { &*r };
            let conds = if r.sname == "Bitmap Heap Scan" { prop(&r.children[0], "Index Cond") } else { prop(r, "Index Cond") };
            let conds: Vec<&Node> = if r.given.is_empty() { conds.into_iter().chain(&r.filter).collect() } else { r.given.iter().collect() };
            for c in conds {
                let mut vars = Vec::new();
                norm(c).map(&mut |x| {
                    if let Node::Var { .. } = x {
                        vars.push(x.clone());
                    }
                    None
                });
                let theirs = |v: &Node| matches!(v, Node::Var { index, .. } if o.vars.contains(index));
                if vars.iter().any(theirs) {
                    vars.retain(|v| !theirs(v) && !need.contains(v));
                    need.extend(vars);
                }
            }
        }
        let rrels = self.visit(r, Some(&need), 0.0, outer.as_ref());
        let (lc, rc) = (l.cost, r.cost);
        // the conditions of the join, wherever they are checked
        let mut inner_rows = r.full;
        let mut clauses: Vec<Node> = Vec::new();
        let mut unindexed = false;
        if let Some(o) = outer.as_ref().filter(|_| !r.lateral) {
            inner_rows = self.est.rels[*rrels.first().expect("a table")].rows;
            let r = if memo { &r.children[0] } else { &*r };
            let conds = if r.sname == "Bitmap Heap Scan" { prop(&r.children[0], "Index Cond") } else { prop(r, "Index Cond") };
            // (of an Append: the conditions of the join itself)
            let n = if r.given.is_empty() { conds.len() } else { 0 };
            if !r.given.is_empty() {
                inner_rows = r.given_rows;
                rrels.iter().for_each(|i| self.est.rels[*i].rows = inner_rows);
            }
            let conds: Vec<&Node> = if r.given.is_empty() { conds.into_iter().chain(&r.filter).collect() } else { r.given.iter().collect() };
            for (i, c) in conds.into_iter().enumerate() {
                let c = norm(c);
                if !self.est.relids(&c).is_disjoint(&o.rels) {
                    unindexed |= i >= n;
                    clauses.push(c);
                }
            }
        }
        let (mut hash, rest) = (prop(ex, "Hash Cond"), prop(ex, "Join Filter"));
        if ex.sname == "Merge Join" {
            hash = prop(ex, "Merge Cond");
        }
        unindexed |= !rest.is_empty();
        // (the sort keys that a merge join reads: the clause has them itself)
        let bare = |n: &Node| match n.clone() {
            Node::OpExpr { opno, ret, args } => Node::OpExpr { opno, ret, args: args.iter().map(|a| strip_below(a).clone()).collect() },
            n => n,
        };
        let merged: Vec<Node> = if ex.sname == "Merge Join" { hash.iter().map(|n| bare(n)).collect() } else { vec![] };
        if !merged.is_empty() {
            hash = merged.iter().collect();
        }
        clauses.extend(hash.iter().chain(&rest).map(|n| norm(n)));
        let all: Vec<&Node> = clauses.iter().collect();
        // (the rows of the side of a semi-join before their duplicates go)
        let before = |x: &Ex| {
            let mut x = x;
            while matches!(x.sname, "Hash" | "Sort" | "Materialize") {
                x = &x.children[0];
            }
            if !x.unified {
                return None;
            }
            x = &x.children[0];
            while x.sname == "Sort" {
                x = &x.children[0];
            }
            Some(x.cost.rows)
        };
        let unified = (before(&ex.children[0]), before(&ex.children[1]));
        // (outer, inner) as PostgreSQL calls them, and what is inside
        let est = &self.est;
        let (rows, semi) = match (join, unified) {
            ("Semi" | "Anti", _) => (est.join_rows(&self.tables, join, lfull, inner_rows, &lrels, &rrels, &all, &ex.filter), Some((&rrels, inner_rows))),
            ("Right Semi" | "Right Anti", _) => (est.join_rows(&self.tables, &join[6..], inner_rows, lfull, &rrels, &lrels, &all, &ex.filter), Some((&lrels, lfull))),
            ("Inner", (_, Some(n))) => (est.join_rows(&self.tables, "Semi", lfull, n, &lrels, &rrels, &all, &[]), Some((&rrels, n))),
            ("Inner", (Some(n), _)) => (est.join_rows(&self.tables, "Semi", inner_rows, n, &rrels, &lrels, &all, &[]), Some((&lrels, n))),
            _ => (est.join_rows(&self.tables, join, lfull, inner_rows, &lrels, &rrels, &all, &ex.filter), None),
        };
        let full = rows;
        let workers = ex.children[0].workers;
        let rows = self.conf.part(rows, workers);
        let once = match join {
            "Full" => false,
            "Semi" | "Anti" => true,
            _ => unified.1.is_some() || self.inner_unique(&ex.children[1], &rrels, &all),
        };
        let matched = once.then(|| self.est.semi_factors(&all, semi, inner_rows));
        let filter = self.exprs(rest.iter().copied()) + self.exprs(&ex.filter);
        let mut kept = None;
        let c = if ex.sname == "Hash Join" {
            let conf = if ex.parallel > 0 { self.conf.hashed(ex.parallel) } else { self.conf.clone() };
            let (buckets, batches) = conf.hash_table(rc.rows, rc.width);
            let (mut bucket, mut common, mut pass) = (1.0f64, 1.0f64, 1.0);
            // (RELATION_WAS_MADE_UNIQUE())
            let made = unified.1.map(|_| (1.0 / (buckets * batches), 1.0 / rc.rows.max(1.0)));
            let sides: Vec<Node> = hash.iter().filter_map(|h| equality(&norm(h)).map(|(a, b)| if self.est.relids(a).is_subset(&rrels) { a.clone() } else { b.clone() })).collect();
            let (together, rest) = if sides.len() == hash.len() { self.est.bucket_size_together(&sides.iter().collect::<Vec<_>>()) } else { (1.0, (0..hash.len()).collect()) };
            bucket = bucket.min(together);
            for (i, h) in hash.iter().enumerate() {
                let h = norm(h);
                pass *= self.est.clause(&h, Some(JoinSel::Inner));
                let Some((a, b)) = equality(&h).filter(|_| rest.contains(&i)) else { continue };
                let key = if self.est.relids(a).is_subset(&rrels) { a } else { b };
                let (f, s) = self.est.bucket_stats(key, buckets * batches);
                bucket = bucket.min(s);
                if f > 0.0 {
                    common = common.min(f);
                }
            }
            (bucket, common) = made.unwrap_or((bucket, common));
            let pairs = clamp_row_est(pass * lc.rows * rc.rows);
            // (the Hash node has its input's costs, all of them at its start)
            let inner = Cost { startup: ex.children[1].children.first().map_or(rc.startup, |c| c.cost.startup), ..rc };
            let (c, batches) = conf.hash_join(lc, inner, hash.len(), self.exprs(hash), filter, bucket, common, pairs, matched, join == "Anti", rows);
            ex.batches = batches;
            c
        } else if ex.sname == "Merge Join" {
            let mq = self.exprs(hash.iter().copied());
            let pass: f64 = hash.iter().map(|h| self.est.clause(&norm(h), Some(JoinSel::Inner))).product();
            let pairs = clamp_row_est(pass * lc.rows * rc.rows);
            let range = match hash.first().map(|h| norm(h)) {
                Some(h) if join != "Full" => {
                    let left = equality(&h).is_some_and(|(l, _)| self.est.relids(l).is_subset(&lrels));
                    self.est.merge_range(&h, left, ex.desc, matches!(join, "Left" | "Anti"), matches!(join, "Right" | "Right Anti"))
                }
                _ => [0.0, 1.0, 0.0, 1.0],
            };
            let r = &ex.children[1];
            let keep = r.sname == "Materialize";
            let raw = if keep { r.children[0].cost } else { rc };
            if keep {
                // (create_mergejoin_plan() adds this and no more)
                kept = Some(Cost { total: raw.total + self.conf.cpu_operator * raw.rows, ..raw });
            }
            self.conf.merge_join(lc, raw, range, mq, filter, pairs, matched.is_some() && all.len() == hash.len(), true, false, true, Some(keep), rows).0
        } else {
            let r = &ex.children[1];
            let again = match r.sname {
                "Function Scan" => (0.0, rc.total - rc.startup),
                "Hash Join" if r.batches <= 1.0 => (0.0, rc.total - rc.startup),
                "CTE Scan" | "WorkTable Scan" => self.conf.reread(rc, self.conf.cpu_tuple),
                "Memoize" => r.memo.again,
                "Materialize" | "Sort" => self.conf.reread(rc, self.conf.cpu_operator),
                _ => (rc.startup, rc.total),
            };
            self.conf.nest_loop(lc, rc, again, filter, matched, by_index && !memo && !unindexed, rows)
        };
        if let Some(c) = kept {
            ex.children[1].cost = c;
        }
        ex.full = full;
        ex.cost = self.project(c, target);
        lrels.union(&rrels).copied().collect()
    }
}

/// preprocess_limit(): (OFFSET, LIMIT), 0 none, -1 not known
fn limits(l: &(Option<Node>, Option<Node>)) -> (f64, f64) {
    let value = |n: &Option<Node>| match n.as_ref().map(strip) {
        None | Some(Node::Const { value: Datum::Null, .. }) => None,
        Some(Node::Const { value, .. }) => Some(value.as_f64().unwrap_or(-1.0)),
        Some(_) => Some(f64::NAN),
    };
    let offset = value(&l.1).map_or(0.0, |v| if v.is_nan() { -1.0 } else { v.max(0.0) });
    (offset, value(&l.0).map_or(0.0, |v| if v.is_nan() { -1.0 } else { v.max(1.0) }))
}
