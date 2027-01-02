//! EXPLAIN: a port of the output of src/backend/commands/explain.c,
//! explain_state.c (options) and explain_format.c (text, JSON, XML, YAML)
//! for the plans of this executor.
//!
//! The tree shown is the plan that runs. Plan nodes that only pass rows on
//! (a filter, a projection, a simple subquery) are shown as part of the
//! node below them, as PostgreSQL's planner arranges them; joins that the
//! executor hashes are shown as hash joins, and so on. The costs and
//! numbers of rows are estimates of this tree (explain_cost.rs); the plan
//! was not chosen by them.
//!
//! Executor expressions have no names or operator OIDs. While a statement
//! is bound for EXPLAIN, the binder records the parse-analysis node of each
//! expression it builds ([`Registry`]); here an expression is found again
//! by its shape, and the node is printed by ruleutils.rs with the columns
//! the plan really reads.
//!
//! Portions Copyright (c) 1996-2026, PostgreSQL Global Development Group
//! Portions Copyright (c) 1994, Regents of the University of California

#[path = "explain_cost.rs"]
mod cost;

use crate::observe::Seen;
use crate::ast::SetOp;
use crate::catalog::Catalog;
use crate::error::{PgError, PgResult, code};
use crate::nodes::{BoolOp, BoolTestType, CoercionForm, Node, expr_type};
use crate::pgcat::{self, quote_identifier};
use crate::plan::*;
use crate::types::{ArrayVal, DataType, Datum};
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

// ----------------------------------------------------------------------
// Options (ParseExplainOptionList)
// ----------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Format {
    Text,
    Json,
    Xml,
    Yaml,
}

#[derive(Clone, Copy, Debug)]
pub struct Options {
    pub analyze: bool,
    pub verbose: bool,
    pub timing: bool,
    pub summary: bool,
    pub costs: bool,
    pub format: Format,
}

pub fn def_boolean(name: &str, v: &Option<String>) -> PgResult<bool> {
    match v.as_deref().map(str::to_lowercase).as_deref() {
        None | Some("true" | "on" | "1") => Ok(true),
        Some("false" | "off" | "0") => Ok(false),
        _ => Err(PgError::new(code::SYNTAX_ERROR, format!("{name} requires a Boolean value"))),
    }
}

pub fn options(list: &[crate::ast::ExplainOption]) -> PgResult<Options> {
    let mut o = Options { analyze: false, verbose: false, timing: false, summary: false, costs: true, format: Format::Text };
    let (mut timing, mut summary) = (None, None);
    let (mut wal, mut io, mut generic, mut serialize) = (false, false, false, false);
    for (name, value, loc) in list {
        let bad_value = |v: &str| {
            let e = PgError::new(code::INVALID_PARAMETER_VALUE, format!("unrecognized value for EXPLAIN option \"{name}\": \"{v}\""));
            crate::analyze::errpos(e, loc.get())
        };
        let on = || def_boolean(name, value);
        match name.as_str() {
            "analyze" => o.analyze = on()?,
            "verbose" => o.verbose = on()?,
            "timing" => timing = Some(on()?),
            "summary" => summary = Some(on()?),
 "costs" => o.costs = on()?,
            // nothing here has buffer counts or non-default settings to
            // show: the options are checked and change nothing
            "buffers" | "settings" | "memory" => drop(on()?),
            "wal" => wal = on()?,
            "io" => io = on()?,
            "generic_plan" => generic = on()?,
            "serialize" => match value.as_deref() {
                None | Some("text" | "binary") => serialize = true,
                Some("none" | "off") => serialize = false,
                Some(v) => return Err(bad_value(v)),
            },
            "format" => {
                o.format = match value.as_deref() {
                    Some("text") => Format::Text,
                    Some("json") => Format::Json,
                    Some("xml") => Format::Xml,
                    Some("yaml") => Format::Yaml,
                    Some(v) => return Err(bad_value(v)),
                    None => return Err(PgError::new(code::SYNTAX_ERROR, "format requires a parameter")),
                }
            }
            _ => return Err(crate::analyze::errpos(PgError::new(code::SYNTAX_ERROR, format!("unrecognized EXPLAIN option \"{name}\"")), loc.get())),
        }
    }
    let needs = |on: bool, what: &str| {
        if on && !o.analyze { Err(PgError::new(code::INVALID_PARAMETER_VALUE, format!("EXPLAIN option {what} requires ANALYZE"))) } else { Ok(()) }
    };
    needs(wal, "WAL")?;
    needs(timing == Some(true), "TIMING")?;
    needs(io, "IO")?;
    needs(serialize, "SERIALIZE")?;
    if generic && o.analyze {
        return Err(PgError::new(code::INVALID_PARAMETER_VALUE, "EXPLAIN options ANALYZE and GENERIC_PLAN cannot be used together"));
    }
    o.timing = timing.unwrap_or(o.analyze);
    o.summary = summary.unwrap_or(o.analyze);
    Ok(o)
}

// ----------------------------------------------------------------------
// Instrumentation (instrument.c)
// ----------------------------------------------------------------------

/// TuplesortInstrumentation, IncrementalSortGroupInfo
#[derive(Clone, Copy, Default, Debug)]
pub struct SortInfo {
    pub groups: u64,
    /// 1: top-N heapsort, 2: quicksort, 8: external merge
    pub methods: u8,
    /// in kB, of all groups and of the largest one
    pub total: u64,
    pub peak: u64,
    /// the same on disk
    pub disk: u64,
    pub disk_peak: u64,
}

impl SortInfo {
    pub fn add(&mut self, o: SortInfo) {
        self.groups += o.groups;
        self.methods |= o.methods;
        self.total += o.total;
        self.peak = self.peak.max(o.peak);
        self.disk += o.disk;
        self.disk_peak = self.disk_peak.max(o.disk_peak);
    }

    fn names(&self) -> Vec<String> {
        [(1, "top-N heapsort"), (2, "quicksort"), (8, "external merge")].iter().filter(|m| self.methods & m.0 != 0).map(|m| m.1.to_string()).collect()
    }
}

#[derive(Clone, Copy, Default, Debug)]
pub struct Instr {
    pub loops: u64,
    pub rows: u64,
    /// rows the inner side of an index join read (before its filter)
    pub fetched: u64,
    /// how often an index was searched, and rows of an index-only scan that
    /// were read in the table
    pub searches: u64,
    pub heap: u64,
    /// Memoize: hits, misses, evictions, overflows, and the most bytes
    pub cache: [u64; 5],
    /// Sort; or the full and the presorted groups of an incremental sort
    pub sort: [SortInfo; 2],
    /// a hash join: batches, bytes and buckets; HashAggregate: batches,
    /// bytes, and kB on disk
    pub hash: [u64; 3],
    /// time until the first row, and in all (without the consumers' time)
    pub startup: Duration,
    pub total: Duration,
}

/// What EXPLAIN ANALYZE counts, by the address of the plan node. An index
/// join's inner scan, which is no plan node, has the address plus one.
pub struct Instrumentation {
    pub timing: bool,
    pub nodes: RefCell<HashMap<usize, Instr>>,
    /// what each worker has counted, by its number
    pub workers: RefCell<HashMap<usize, Vec<(u32, Instr)>>>,
}

impl Instrumentation {
    pub fn new(timing: bool) -> Instrumentation {
        Instrumentation { timing, nodes: Default::default(), workers: Default::default() }
    }

    /// ExecParallelRetrieveInstrumentation(): what a worker has counted. How
    /// it has sorted and hashed stays apart, but for a hash table that they
    /// share or have alike
    pub fn worker(&self, n: u32, nodes: HashMap<usize, Instr>) {
        for (key, i) in nodes {
            let hash = if key % 8 == 3 { i.hash } else { [0; 3] };
            self.add(key, Instr { sort: Default::default(), cache: [0; 5], hash, ..i });
            let mut all = self.workers.borrow_mut();
            let all = all.entry(key).or_default();
            match all.iter_mut().find(|w| w.0 == n) {
                Some((_, w)) => w.add(i),
                None => all.push((n, i)),
            }
        }
    }

    pub fn now(&self) -> Option<Instant> {
        self.timing.then(Instant::now)
    }
    pub fn add(&self, key: usize, i: Instr) {
        self.nodes.borrow_mut().entry(key).or_default().add(i);
    }
}

impl Instr {
    fn add(&mut self, i: Instr) {
        let e = self;
        e.loops += i.loops;
        e.rows += i.rows;
        e.fetched += i.fetched;
        e.searches += i.searches;
        e.heap += i.heap;
        (0..4).for_each(|k| e.cache[k] += i.cache[k]);
        e.cache[4] = e.cache[4].max(i.cache[4]);
        (0..2).for_each(|k| e.sort[k].add(i.sort[k]));
        (0..3).for_each(|k| e.hash[k] = e.hash[k].max(i.hash[k]));
        e.startup += i.startup;
        e.total += i.total;
    }
}

/// Where the ModifyTable over a plan counts
fn modify_key(p: &Plan) -> usize {
    node_key(p) + 4
}

pub fn node_key(p: &Plan) -> usize {
    p as *const Plan as usize
}

// ----------------------------------------------------------------------
// The binder's record of where expressions came from
// ----------------------------------------------------------------------

/// An expression with its columns and subqueries taken out: what is left,
/// and those parts in order.
#[derive(Clone)]
struct Shape {
    expr: BExpr,
    /// (levels up, column)
    refs: Vec<(usize, usize)>,
    subs: Vec<BExpr>,
}

/// Is it JSON_TABLE()?
fn is_table_function(args: &[BExpr]) -> bool {
    matches!(args, [BExpr::SqlJson { op, .. }] if matches!(**op, crate::sqljson::JsonOp::Table(_)))
}

fn shape(e: &BExpr) -> Shape {
    let (mut refs, mut subs) = (Vec::new(), Vec::new());
    let expr = e.transform(&mut |x| match x {
        BExpr::Column(i) => {
            refs.push((0, *i));
            Some(BExpr::Column(0))
        }
        BExpr::OuterColumn { levels_up, index } => {
            refs.push((*levels_up, *index));
            Some(BExpr::Column(0))
        }
        BExpr::SubLink { .. } => {
            subs.push(x.clone());
            Some(BExpr::Param(usize::MAX))
        }
        _ => None,
    });
    Shape { expr, refs, subs }
}

#[derive(Default, Clone)]
pub struct Registry {
    /// by the text of the shape's expression
    exprs: HashMap<String, Vec<(Shape, Node)>>,
    aggs: Vec<(AggSpec, Node)>,
    wins: Vec<(WinFunc, Node)>,
    /// the shapes of virtual generated columns, which can be anywhere in an
    /// expression where the statement has a column
    virt: std::collections::HashSet<String>,
}

impl Registry {
    /// What another binder saw: the expressions of virtual columns
    pub fn add_virtual(&mut self, other: Registry, exprs: &[BExpr]) {
        for (k, v) in other.exprs {
            self.exprs.entry(k).or_default().extend(v);
        }
        self.virt.extend(exprs.iter().filter(|e| !matches!(e, BExpr::Column(_) | BExpr::Const(_))).map(|e| format!("{:?}", shape(e).expr)));
    }
    /// `n` became `e`. Of the nodes inside `n`, aggregates and window
    /// functions became columns, and others constants: `became` has them.
    pub fn record(&mut self, e: &BExpr, n: Node, became: &[(Node, Node)]) {
        // (it says nothing about itself)
        if matches!(&n, Node::Bound { expr, .. } if expr == e) {
            return;
        }
        if matches!(e, BExpr::Column(_) | BExpr::OuterColumn { .. } | BExpr::WindowRef(_) | BExpr::SubValue(_) | BExpr::Param(_)) {
            return;
        }
        let n = if became.is_empty() { n } else { n.map(&mut |x| became.iter().find(|(c, _)| c == x).map(|(_, b)| b.clone())) };
        // the sets inside are columns where the expression is computed
        let mut top = true;
        let mut sets: Vec<BExpr> = Vec::new();
        let over = e.transform(&mut |x| {
            if std::mem::take(&mut top) || !x.returns_set() {
                return None;
            }
            let at = sets.iter().position(|s| s == x).unwrap_or(sets.len());
            if at == sets.len() {
                sets.push(x.clone());
            }
            Some(BExpr::OuterColumn { levels_up: usize::MAX, index: at })
        });
        if !sets.is_empty() {
            let n = n.clone().map(&mut |x| match x {
                Node::Bound { expr, ty } => sets.iter().position(|s| s == expr).map(|index| Node::Bound { expr: BExpr::OuterColumn { levels_up: usize::MAX, index }, ty: ty.clone() }),
                _ => None,
            });
            let s = shape(&over);
            self.exprs.entry(format!("{:?}", s.expr)).or_default().push((s, n));
        }
        let s = shape(e);
        let v = self.exprs.entry(format!("{:?}", s.expr)).or_default();
        // (a form of SQL/JSON can be nothing but its argument)
        if matches!(n, Node::Json(_)) { v.insert(0, (s, n)) } else { v.push((s, n)) }
    }
    fn find(&self, e: &BExpr) -> &[(Shape, Node)] {
        self.exprs.get(&format!("{e:?}")).map(Vec::as_slice).unwrap_or(&[])
    }
    pub fn record_agg(&mut self, a: &AggSpec, n: Node) {
        self.aggs.push((a.clone(), n));
    }
    pub fn record_window(&mut self, w: &WinFunc, n: Node) {
        self.wins.push((w.clone(), n));
    }
}

// ----------------------------------------------------------------------
// The tree to print
// ----------------------------------------------------------------------

/// ExplainTargetRel()
struct Target {
    tag: Option<&'static str>,
    name: Option<String>,
    schema: Option<String>,
    alias: String,
}

enum Prop {
    /// a condition: qualified column names only in VERBOSE (a scan's) or
    /// whenever there are several relations
    Scan(Vec<Node>),
    Upper(Vec<Node>),
    /// keys, each with its sort options
    Keys(Vec<(Node, String)>),
    Window { name: String, partition: Vec<(Node, String)>, order: Vec<(Node, String)>, frame: Vec<Frag> },
    /// the keys of each grouping set
    Sets(Vec<(&'static str, Vec<Node>)>),
    Text(String),
    Number(u64),
    List(Vec<String>),
    /// the partitions that a statement changes
    Targets(&'static str, Vec<Target>),
}

/// a frame clause's text and offset expressions
enum Frag {
    Text(&'static str),
    Expr(Node),
}

#[derive(Default)]
struct Ex {
    /// the name in text format, and "Node Type"
    pname: String,
    sname: &'static str,
    strategy: Option<&'static str>,
    operation: Option<&'static str>,
    index: Option<String>,
    target: Option<Target>,
    join: Option<&'static str>,
    command: Option<&'static str>,
    props: Vec<(&'static str, Prop)>,
    filter: Vec<Node>,
    is_scan: bool,
    /// (rows in, rows out) of the plan nodes that filter
    removed: Vec<(usize, usize)>,
    /// whose counts are shown
    key: usize,
    /// counts taken from elsewhere: (key of the rows, key of the loops)
    derived: Option<(usize, usize)>,
    output: Vec<Node>,
    no_output: bool,
    /// reltarget: which of these columns are read above the node (None: not
    /// known)
    tlist: Option<Vec<usize>>,
    /// make_group_input_target(): the columns that an aggregation reads
    wants: Option<Vec<usize>>,
    /// which columns are shown (None: all)
    seen: Option<Vec<usize>>,
    /// can compute expressions of its own
    projects: bool,
    /// (relationship, name, plan)
    before: Vec<(&'static str, String, Ex)>,
    children: Vec<Ex>,
    members: bool,
    /// INTERSECT: the other side has fewer groups
    swap: bool,
    after: Vec<(&'static str, String, Ex)>,
    // what the costs come from (explain_cost.rs)
    cost: crate::costsize::Cost,
    /// the columns of the relation: the first Var, and how many
    vars: Option<(usize, usize)>,
    types: Vec<DataType>,
    /// the table that is scanned, or whose parts are
    table: Option<String>,
    /// the table whose only part this is
    above: Option<String>,
    /// rows that are known
    count: Option<f64>,
    /// the calls of a function scan; the columns of DISTINCT ON
    call: Vec<Node>,
    /// LIMIT, OFFSET
    limit: Option<(Option<Node>, Option<Node>)>,
    /// Append of tables: the columns of each, as in AppendPart::map
    maps: Option<Vec<Option<Vec<usize>>>>,
    /// Append of joins: each table, its first column among `vars`, and how
    /// many rows were expected in it, before and after its conditions
    tables: Vec<(String, usize, f64, f64)>,
    /// Append below a set operation other than UNION ALL
    set_op: bool,
    /// the plan that a CTE Scan reads
    cte: Option<String>,
    /// an index scan for each row of the outer side
    looked_up: bool,
    /// a LATERAL item, or Memoize over one
    lateral: bool,
    /// an Append of joins of partitions, or of their groups
    of_joins: bool,
    /// a partial aggregation, or one that finishes it
    split: Split,
    /// a bitmap of several indexes: what it costs, which share of the table
    /// it has and how many pages the indexes have
    tree: Option<(f64, f64, f64)>,
    /// all conditions of such a scan
    whole: Vec<Node>,
    /// for so many, if that is known (Plan::IndexNestLoop)
    loops: Option<f64>,
    /// what the parts of an Append check that is looked up: conditions of
    /// the join, and how many rows there are without them
    given: Vec<Node>,
    given_rows: f64,
    /// Append of partitions, and the expressions that the scans of these
    /// compute for what is above (apply_scanjoin_target_to_paths())
    partitioned: bool,
    computed: Vec<Node>,
    /// Append whose rows are in an order
    ordered: bool,
    /// Memoize: the values it keeps rows for, and does it compare their
    /// bytes?
    cached: Vec<Node>,
    binary: bool,
    memo: crate::costsize::Memoized,
    lookups: f64,
    /// of a hash join
    batches: f64,
    /// Hash: whose counts are its own, and what was planned: buckets, batches
    table_key: usize,
    table_size: (u32, u32),
    /// a system catalog: its oid column comes first, and is unique
    has_oid: bool,
    /// the plan node of an index scan
    scan_key: usize,
    /// the expressions in the table's indexes: (index, key)
    keys: Vec<(Node, u32, usize)>,
    /// a side of an inner join that is there without its duplicates, for a
    /// semi-join
    unified: bool,
    /// Subquery Scan: the subquery has columns that are not seen here
    hidden: bool,
    /// the predicate of the index, as far as the conditions do not say it
    implied: Vec<Node>,
    /// of a merge join: the first key is descending
    desc: bool,
    backward: bool,
    /// ModifyTable: Modify::extra
    extra: Vec<DataType>,
    /// what it computes for the node above, but EXPLAIN does not say
    more: Vec<Node>,
    /// ModifyTable: the types of the columns for which it has values, and
    /// does it return rows?
    into: Vec<DataType>,
    returning: bool,
    /// a Sort for the aggregates above it
    for_aggregates: bool,
    /// the whole of a subquery in FROM
    subquery: bool,
    /// HashAggregate: the parts that it expects to spill
    partitions: Option<u32>,
    /// the width of the columns that only find the rows to change
    junk: i32,
    /// so many workers are planned: for this node, if it divides the work
    /// among them, and for the rows that it gives (0: one process gives all)
    parallel: u32,
    workers: u32,
    /// and how many rows all of them give
    full: f64,
    /// Parallel Append: how many parts are each run by one process
    alone: usize,
}

impl Ex {
    /// The target lists that createplan.c gives: a scan has all columns of
    /// its table (use_physical_tlist()), unless its rows are kept (`small`:
    /// CP_SMALL_TLIST), and a join those that are read above it.
    /// `exact`: which columns the node above wants
    /// `part`: below an Append of joins, whose tables are partitions
    fn show_columns(&mut self, exact: Option<&[usize]>, small: bool, part: bool) {
        // (create_gather_plan(): CP_EXACT_TLIST)
        let gather = matches!(self.sname, "Gather" | "Gather Merge");
        let kept = gather || matches!(self.sname, "Hash" | "Sort" | "Incremental Sort" | "Materialize" | "Memoize");
        let passes = kept || matches!(self.sname, "Limit" | "LockRows");
        if passes && self.children.len() == 1 && self.children[0].output.len() == self.output.len() {
            self.children[0].show_columns(exact, small || kept, part);
            self.seen = self.children[0].seen.clone();
        } else {
            let scan = self.is_scan && self.sname != "Subquery Scan";
            let small = small || (scan && part);
            let part = part && self.sname != "Subquery Scan" || self.of_joins;
            self.seen = match exact {
                Some(e) if !scan || small => Some(e.to_vec()),
                _ if scan && !small => None,
                _ => self.tlist.clone(),
            };
            let wants = self.wants.take();
            for c in &mut self.children {
                let joins = matches!(self.sname, "Hash Join" | "Merge Join" | "Nested Loop");
                // (create_append_plan(): CP_EXACT_TLIST)
                let exact = gather || (matches!(self.sname, "Append" | "Merge Append") && c.tlist.is_some());
                c.show_columns(if joins || exact { None } else { wants.as_deref() }, exact, part);
            }
        }
        for (_, _, x) in self.before.iter_mut().chain(&mut self.after) {
            x.show_columns(None, false, false);
        }
    }

    fn new(name: &'static str, p: &Plan) -> Ex {
        Ex { pname: name.into(), sname: name, key: node_key(p), projects: true, ..Default::default() }
    }

    /// The columns of the relation it scans
    fn columns(&mut self, out: &[Node]) {
        if let Some(Node::Var { index, .. }) = out.first() {
            self.vars = Some((*index, out.len()));
        }
        self.types = out.iter().map(|n| if let Node::Var { ty, .. } = n { ty.clone() } else { DataType::Text }).collect();
    }
}

/// A plan as shown, and its output columns in its own terms
struct Shown {
    ex: Ex,
    out: Vec<Node>,
    /// a subquery whose Subquery Scan is only shown if it does something
    pending: Option<(Arc<Rel>, usize)>,
    /// columns were dropped from the node's output
    trimmed: bool,
}

type Env = Vec<Rc<Vec<Node>>>;

struct Explainer<'a> {
    cat: &'a Catalog,
    /// only the costs are wanted
    estimating: bool,
    reg: &'a Registry,
    params: &'a [Datum],
    param_types: &'a [Option<DataType>],
    verbose: bool,
    /// all columns: (reference name, column name)
    vars: Vec<(String, String)>,
    names: HashSet<String>,
    /// the relations of Append nodes' parts, to be named after the others
    parts: Vec<Arc<Rel>>,
    /// the names of relations given in advance, by address
    named: HashMap<usize, String>,
    /// name only the relations of the statement that a rule changed
    of_rules: bool,
    /// the Append of what the statement changes, and its name
    family: Option<(usize, String)>,
    /// the names of the parts of Append nodes
    part_names: HashSet<String>,
    /// the sorts whose keys are in no target list
    unlisted: HashSet<usize>,
    /// what the FROM items on the right side of a lateral join see
    lateral: Vec<Node>,
    /// the columns of the subqueries whose tests are being shown
    subvalues: Vec<Vec<Node>>,
    /// subqueries of expressions and recursive WITH queries, in the order
    /// they are planned
    planned: Vec<Arc<Query>>,
    rtable: usize,
    /// subquery names by address, and how many there are of each kind
    subnames: HashMap<usize, (usize, String)>,
    counts: HashMap<&'static str, usize>,
    shown_subs: HashSet<usize>,
    /// SubPlans of the node being shown, and InitPlans of the query
    subs: Vec<(&'static str, String, Ex)>,
    inits: Vec<(usize, (&'static str, String, Ex))>,
    /// the WITH queries that run once: choose_plan_name()
    ctes: HashMap<usize, String>,
    windows: usize,
    /// enable_incremental_sort
    incsort: bool,
}

/// The typmod of the NULL in the place of a column that is not needed
/// (narrow.rs), which is never in parentheses
const UNNEEDED: i32 = -2;

/// A column of the node below, as an upper node prints it: an expression
/// is computed there, and is put in parentheses
fn below(n: Node) -> Node {
    match n {
        Node::Var { .. } | Node::Below(_) | Node::Const { typmod: UNNEEDED, .. } => n,
        n => Node::Below(Box::new(n)),
    }
}

/// A value from an outer query or the other side of a join: its columns
/// are always qualified
fn param(n: &Node) -> Node {
    let n = match n {
        Node::Below(x) if matches!(**x, Node::Aggref { .. }) => &**x,
        n => n,
    };
    let forced = n.clone().map(&mut |x| match x {
        Node::Var { index, ty, .. } => Some(Node::Var { index: *index, levels_up: 1, ty: ty.clone() }),
        _ => None,
    });
    if matches!(forced, Node::Aggref { .. }) { forced } else { below(forced) }
}

fn conjuncts(e: &BExpr) -> Vec<&BExpr> {
    match e {
        BExpr::And(a, b) => {
            let mut v = conjuncts(a);
            v.extend(conjuncts(b));
            v
        }
        BExpr::Secure { expr, .. } => conjuncts(expr),
        other => vec![other],
    }
}

fn identity(exprs: &[BExpr], width: usize) -> bool {
    exprs.len() == width && exprs.iter().enumerate().all(|(i, e)| *e == BExpr::Column(i))
}

/// show_sortorder_options()
fn sort_options(collation: crate::plan::SortCollation, desc: bool, nulls_first: bool) -> String {
    let own = if collation.0 == 0 { String::new() } else { format!(" COLLATE {}", crate::collate::shown(collation.0)) };
    own + match (desc, nulls_first) {
        (false, false) => "",
        (false, true) => " NULLS FIRST",
        (true, true) => " DESC",
        (true, false) => " DESC NULLS LAST",
    }
    .into()
}

/// is_simple_subquery(): only scans, joins and conditions, which the
/// planner merges into the query above. Here its rows pass straight through
pub(crate) fn is_simple(p: &Plan) -> bool {
    fn flat(p: &Plan) -> bool {
        match p {
            Plan::Filter { input, .. } | Plan::OneTimeFilter { input, .. } => flat(input),
            Plan::Project { input, exprs } => !exprs.iter().any(BExpr::returns_set) && flat(input),
            Plan::Append(a) => !a.joined.as_ref().is_some_and(|j| j.set),
            Plan::Result
            | Plan::ValuesScan { .. }
            | Plan::SeqScan { .. }
            | Plan::IndexScan { .. }
            | Plan::Values { .. }
            | Plan::FunctionScan { .. }
            | Plan::LateralFunction { .. }
            | Plan::NestLoop { .. }
            | Plan::Lateral { .. }
            | Plan::IndexNestLoop { .. }
            | Plan::PartNestLoop(_)
            | Plan::WorkTableScan { .. }
            | Plan::CteScan { .. }
            | Plan::SubqueryScan { .. } => true,
            _ => false,
        }
    }
    flat(p)
}

/// The relation that a part of an Append scans
/// The Append that finds the rows an UPDATE, DELETE or MERGE changes
fn target_append<'p>(p: &'p Plan, alias: &str) -> Option<&'p crate::plan::Append> {
    match p {
        Plan::Append(a) => (a.tag == crate::plan::Tag::Key && a.rel.alias == alias).then_some(a),
        Plan::NestLoop { left, right, .. } | Plan::Lateral { left, right, .. } => target_append(left, alias).or_else(|| target_append(right, alias)),
        Plan::IndexNestLoop { left, .. } | Plan::LateralFunction { left, .. } => target_append(left, alias),
        Plan::PartNestLoop(j) => target_append(&j.left, alias),
        Plan::OneTimeFilter { qual: BExpr::Const(_), .. } => None,
        Plan::Filter { input, .. } | Plan::OneTimeFilter { input, .. } | Plan::Project { input, .. } | Plan::Sort { input, .. } | Plan::Trim { input, .. } | Plan::LockRows { input, .. } => target_append(input, alias),
        _ => None,
    }
}

/// The tables of a family that the plan of an UPDATE, DELETE or MERGE can
/// change rows of
pub(crate) fn target_tables(p: &Plan, alias: &str, value: &dyn Fn(&BExpr) -> Option<Datum>) -> Vec<u32> {
    let Some(a) = target_append(p, alias) else { return vec![] };
    let gone = crate::optimizer::prune_now(a, value);
    a.parts.iter().map(|x| x.oid).filter(|o| !gone.contains(o)).collect()
}

/// (SELECT ... UNION ALL SELECT ...) as an arm of another UNION: its arms are
/// those of the one above (flatten_simple_union_all())
fn nested_union(p: &Plan) -> Option<&Plan> {
    match p {
        Plan::SubqueryScan { query, rel } if !rel.barrier => match &query.plan {
            u @ Plan::SetOp { op: SetOp::Union, all: true, .. } => Some(u),
            p => nested_union(p),
        },
        Plan::Project { input, exprs } if identity(exprs, exprs.len()) => nested_union(input),
        _ => None,
    }
}

/// Does an Append of partitions (not of tables that inherit) make the rows?
/// Those compute the expressions of the target list themselves
/// (apply_scanjoin_target_to_paths()).
fn partitions(p: &Plan) -> bool {
    matches!(p, Plan::Append(a) if !a.steps.is_empty() || a.joined.as_ref().is_some_and(|j| !j.set))
}

fn append_name(a: &crate::plan::Append) -> &'static str {
    if a.merge { "Merge Append" } else { "Append" }
}

fn part_rel(p: &Plan) -> Option<&Arc<Rel>> {
    match p {
        Plan::Sort { input, .. } => part_rel(input),
        Plan::SeqScan { rel, .. } | Plan::IndexScan { rel, .. } => Some(rel),
        Plan::Filter { input, .. } | Plan::OneTimeFilter { input, .. } => part_rel(input),
        _ => None,
    }
}

impl<'a> Explainer<'a> {
    fn new(cat: &'a Catalog, reg: &'a Registry, params: &'a [Datum], param_types: &'a [Option<DataType>], verbose: bool) -> Explainer<'a> {
        Explainer {
            estimating: false, cat,
            reg,
            params,
            param_types,
            verbose,
            vars: vec![],
            names: HashSet::new(),
            parts: vec![],
            named: HashMap::new(),
            of_rules: false,
            family: None,
            part_names: HashSet::new(),
            unlisted: HashSet::new(),
            lateral: vec![],
            subvalues: vec![],
            planned: vec![],
            rtable: 0,
            subnames: HashMap::new(),
            counts: HashMap::new(),
            shown_subs: HashSet::new(),
            incsort: true,
            subs: vec![],
            inits: vec![],
            ctes: Default::default(),
            windows: 0,
        }
    }
}

impl Explainer<'_> {
    // ------------------------------------------------------------------
    // Expressions
    // ------------------------------------------------------------------

    fn const_node(&self, d: &Datum, ty: Option<&DataType>) -> Node {
        let ty = match (ty, d) {
            (Some(t), _) => t.clone(),
            (None, Datum::Bool(_)) => DataType::Bool,
            (None, Datum::Int2(_)) => DataType::Int2,
            (None, Datum::Int4(_)) => DataType::Int4,
            (None, Datum::Int8(_)) => DataType::Int8,
            (None, Datum::Numeric(_)) => DataType::Numeric(None),
            (None, Datum::Float8(_)) => DataType::Float8,
            (None, Datum::Basic(b)) => DataType::Basic(crate::adt::basic::type_of(b)),
            (None, Datum::Array(a)) => DataType::Array(Box::new(DataType::from_oid(a.elem_oid).unwrap_or(DataType::Text))),
            _ => DataType::Text,
        };
        Node::Const { ty: ty.oid(), typmod: -1, value: if self.estimating { crate::planner::looked_at(d) } else { d.clone() } }
    }

    /// The node an expression came from, over the columns `cols`
    fn expr(&mut self, e: &BExpr, cols: &[Node], env: &Env) -> Node {
        let reg = self.reg;
        match e {
            BExpr::Column(i) => return cols.get(*i).cloned().unwrap_or(Node::Raw(format!("?column{}?", i + 1), DataType::Text)),
            BExpr::WindowRef(k) => return cols[cols.len() - 1 - k].clone(),
            BExpr::SubValue(k) => return self.subvalues.last().and_then(|v| v.get(*k)).cloned().unwrap_or(Node::Raw("?".into(), DataType::Text)),
            BExpr::OuterColumn { levels_up, index } => {
                return env.get(levels_up - 1).and_then(|c| c.get(*index)).map(param).unwrap_or(Node::Raw("?".into(), DataType::Text));
            }
            BExpr::Param(i) => {
                let ty = self.param_types.get(*i).cloned().flatten().unwrap_or(DataType::Text);
                return match self.params.get(*i) {
                    // a custom plan: the values are in it
                    Some(d) => self.const_node(d, Some(&ty)),
                    None => Node::Param { index: *i, ty },
                };
            }
            BExpr::SubLink { kind, plan, test, negated } => {
                let n = self.sublink(*kind, plan, test.as_deref(), cols, env);
                return if *negated { Node::BoolExpr { op: BoolOp::Not, args: vec![n] } } else { n };
            }
            BExpr::Const(d) => {
                let found = reg.find(e).iter().find(|(_, n)| matches!(n, Node::Const { .. }));
                return match found {
                    // an unknown literal that stayed one is text
                    Some((_, Node::Const { ty: 705, value, .. })) => Node::Const { ty: 25, typmod: -1, value: value.clone() },
                    Some((_, n)) => n.clone(),
                    None => self.const_node(d, None),
                };
            }
            BExpr::And(..) | BExpr::Or(..) => {
                fn arms<'e>(e: &'e BExpr, and: bool, out: &mut Vec<&'e BExpr>) {
                    match e {
                        BExpr::And(a, b) if and => [a, b].iter().for_each(|x| arms(x, and, out)),
                        BExpr::Or(a, b) if !and => [a, b].iter().for_each(|x| arms(x, and, out)),
                        other => out.push(other),
                    }
                }
                let and = matches!(e, BExpr::And(..));
                let mut v = Vec::new();
                arms(e, and, &mut v);
                let args = v.into_iter().map(|x| self.expr(x, cols, env)).collect();
                return Node::BoolExpr { op: if and { BoolOp::And } else { BoolOp::Or }, args };
            }
            _ => {}
        }
        // the expressions of virtual columns become columns again, which the
        // analyzer saw in their places
        if !reg.virt.is_empty() && !reg.virt.contains(&format!("{:?}", shape(e).expr)) {
            let mut nodes: Vec<Node> = Vec::new();
            let mut parts = Vec::new();
            let short = e.transform(&mut |x| {
                if matches!(x, BExpr::Column(_) | BExpr::Const(_) | BExpr::OuterColumn { .. } | BExpr::Param(_)) || !reg.virt.contains(&format!("{:?}", shape(x).expr)) {
                    return None;
                }
                parts.push(x.clone());
                Some(BExpr::Column(cols.len() + parts.len() - 1))
            });
            if !parts.is_empty() {
                nodes.extend(cols.iter().cloned());
                nodes.extend(parts.iter().map(|p| self.expr(p, cols, env)));
                return self.expr(&short, &nodes, env);
            }
        }
        let s = shape(e);
        // columns of the types the analyzer saw, if there is a choice
        let type_of = |cols: &[Node], env: &Env, (up, i): (usize, usize)| -> Option<u32> {
            if up == 0 { cols.get(i).map(expr_type) } else { env.get(up - 1).and_then(|c| c.get(i)).map(expr_type) }
        };
        let candidates: Vec<&(Shape, Node)> = reg.find(&s.expr).iter().filter(|(r, _)| r.refs.len() == s.refs.len() && r.subs.len() == s.subs.len()).collect();
        let fits = |c: &(Shape, Node)| {
            let mut ok = true;
            c.1.clone().map(&mut |x| {
                if let Node::Var { index, levels_up, ty } = x
                    && let Some(k) = c.0.refs.iter().position(|r| *r == (*levels_up, *index))
                {
                    ok &= type_of(cols, env, s.refs[k]) == Some(ty.oid());
                }
                None
            });
            ok
        };
        let found = candidates.iter().find(|c| c.0.refs == s.refs && fits(c)).or_else(|| candidates.iter().find(|c| fits(c))).or(candidates.first());
        if let Some((r, n)) = found {
            let at = |this: &mut Self, up: usize, i: usize| -> Option<Node> {
                let k = r.refs.iter().position(|x| *x == (up, i))?;
                let (u, j) = s.refs[k];
                let e = if u == 0 { BExpr::Column(j) } else { BExpr::OuterColumn { levels_up: u, index: j } };
                Some(this.expr(&e, cols, env))
            };
            let mut subs = s.subs.iter();
            return n.clone().map(&mut |x| match x {
                Node::Var { index, levels_up, .. } => at(self, *levels_up, *index),
                Node::Bound { expr: BExpr::Column(i), .. } => at(self, 0, *i),
                Node::Bound { expr: BExpr::OuterColumn { levels_up, index }, .. } => at(self, *levels_up, *index),
                Node::Bound { expr: b @ BExpr::WindowRef(_), .. } => Some(self.expr(b, cols, env)),
                // bound by itself: its columns are among these
                Node::Bound { expr: b, .. } => {
                    let b = b.transform(&mut |e| {
                        let (up, i) = match e {
                            BExpr::Column(i) => (0, *i),
                            BExpr::OuterColumn { levels_up, index } => (*levels_up, *index),
                            _ => return None,
                        };
                        let (u, j) = r.refs.iter().position(|x| *x == (up, i)).map(|k| s.refs[k])?;
                        Some(if u == 0 { BExpr::Column(j) } else { BExpr::OuterColumn { levels_up: u, index: j } })
                    });
                    Some(self.expr(&b, cols, env))
                }
                Node::Param { index, .. } => Some(self.expr(&BExpr::Param(*index), cols, env)),
                Node::SubValue { index, .. } => Some(self.expr(&BExpr::SubValue(*index), cols, env)),
                Node::SubLink { .. } => subs.next().map(|q| self.expr(q, cols, env)),
                // eval_const_expressions(): a constant array of another type
                Node::ArrayCoerceExpr { arg, ty, typmod: -1, .. } => {
                    let from = DataType::from_oid(expr_type(arg))?;
                    let value = match &**arg {
                        Node::Const { value: value @ Datum::Array(_), .. } | Node::Bound { expr: BExpr::Const(value @ Datum::Array(_)), .. } => value.clone(),
                        Node::ArrayExpr { elem_ty, elements, .. } if !elements.is_empty() => {
                            let vals = elements.iter().map(|a| if let Node::Const { value, .. } = a { Some(value.clone()) } else { None }).collect::<Option<_>>()?;
                            ArrayVal::new(vals, &DataType::from_oid(*elem_ty)?)
                        }
                        _ => return None,
                    };
                    match crate::optimizer::constant(&BExpr::Cast { expr: Box::new(BExpr::Const(value)), from, to: DataType::from_oid(*ty)?, explicit: false }) {
                        BExpr::Const(value) => Some(Node::Const { ty: *ty, typmod: -1, value }),
                        _ => None,
                    }
                }
                // an array of constants is one
                Node::ArrayExpr { array_ty, elem_ty, elements, .. } if !elements.is_empty() && elements.iter().all(|a| matches!(a, Node::Const { .. })) => {
                    let vals = elements.iter().map(|a| if let Node::Const { value, .. } = a { value.clone() } else { Datum::Null }).collect();
                    Some(Node::Const { ty: *array_ty, typmod: -1, value: ArrayVal::new(vals, &DataType::from_oid(*elem_ty)?) })
                }
                _ => None,
            });
        }
        // (for the estimates, what it is made of is enough)
        if self.estimating
            && matches!(e, BExpr::Func { .. } | BExpr::Cat { .. } | BExpr::JsonConv { .. } | BExpr::SqlJson { .. } | BExpr::UserFn { .. } | BExpr::Arith { .. } | BExpr::Neg { .. } | BExpr::Concat(..) | BExpr::ArrayCons { .. } | BExpr::Case { .. } | BExpr::Domain { .. } | BExpr::Field { .. } | BExpr::RowIsNull { .. })
        {
            let n = crate::planner::to_node(e, &|i| cols.get(i).and_then(|c| DataType::from_oid(expr_type(c))).unwrap_or(DataType::Text));
            return n.map(&mut |x| if let Node::Var { index, levels_up: 0, .. } = x { cols.get(*index).cloned() } else { None });
        }
        // built by the binder or the optimizer itself
        let mut sub = |x: &BExpr| self.expr(x, cols, env);
        match e {
            BExpr::Grouping { args, .. } => Node::GroupingFunc { args: args.iter().map(&mut sub).collect(), set: None, masks: vec![] },
            BExpr::Not(a) => Node::BoolExpr { op: BoolOp::Not, args: vec![sub(a)] },
            BExpr::Cat { func: crate::syscat::CatFunc::RowTid, args, ty } => match sub(&args[0]) {
                // (the key's own name is that of a column)
                Node::Var { index, levels_up: 0, .. } => {
                    let alias = self.vars.get(index).map_or(String::new(), |v| v.0.clone());
                    let at = self.vars.iter().position(|v| v.0 == alias && v.1 == "ctid").unwrap_or_else(|| {
                        self.vars.push((alias, "ctid".into()));
                        self.vars.len() - 1
                    });
                    Node::Var { index: at, levels_up: 0, ty: ty.clone() }
                }
                _ => Node::Raw("ctid".into(), ty.clone()),
            },
            BExpr::IsNull { expr, negated } => Node::NullTest { arg: Box::new(sub(expr)), is_null: !negated, flat: true },
            BExpr::IsBool { expr, value, negated } => {
                let kind = match (value, negated) {
                    (Some(true), false) => BoolTestType::IsTrue,
                    (Some(true), true) => BoolTestType::IsNotTrue,
                    (Some(false), false) => BoolTestType::IsFalse,
                    (Some(false), true) => BoolTestType::IsNotFalse,
                    (None, false) => BoolTestType::IsUnknown,
                    (None, true) => BoolTestType::IsNotUnknown,
                };
                Node::BooleanTest { arg: Box::new(sub(expr)), kind }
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
                // the operator on the operands' own types
                let strip = |x: &BExpr| match x {
                    BExpr::Cast { expr, explicit: false, .. } => (**expr).clone(),
                    x => x.clone(),
                };
                let (l, r) = (sub(&strip(left)), sub(&strip(right)));
                match pgcat::parse_oper::oper(name, expr_type(&l), expr_type(&r)) {
                    Ok(o) => Node::OpExpr { opno: o.oid, ret: pgcat::BOOLOID, args: vec![l, r] },
                    Err(_) => Node::Raw("?".into(), DataType::Bool),
                }
            }
            BExpr::IsDistinct { left, right, negated } => {
                let (l, r) = (sub(left), sub(right));
                match pgcat::parse_oper::oper("=", expr_type(&l), expr_type(&r)) {
                    Ok(o) if *negated => Node::BoolExpr { op: BoolOp::Not, args: vec![Node::DistinctExpr { opno: o.oid, args: vec![l, r] }] },
                    Ok(o) => Node::DistinctExpr { opno: o.oid, args: vec![l, r] },
                    Err(_) => Node::Raw("?".into(), DataType::Bool),
                }
            }
            // (narrow.rs: a column that is not needed)
            BExpr::Cast { expr, from, to, .. } if from == to && matches!(**expr, BExpr::Const(Datum::Null)) => Node::Const { ty: to.oid(), typmod: UNNEEDED, value: Datum::Null },
            // (a constant array of another type)
            BExpr::Cast { expr, to: to @ DataType::Array(_), .. } if matches!(**expr, BExpr::Const(Datum::Array(_))) && matches!(crate::optimizer::constant(e), BExpr::Const(_)) => {
                let BExpr::Const(value) = crate::optimizer::constant(e) else { unreachable!("just seen") };
                Node::Const { ty: to.oid(), typmod: -1, value }
            }
            BExpr::Cast { expr, to, explicit, .. } => Node::RelabelType {
                arg: Box::new(sub(expr)),
                ty: to.oid(),
                typmod: -1,
                format: if *explicit { CoercionForm::ExplicitCast } else { CoercionForm::ImplicitCast },
            },
            BExpr::InList { expr, list, negated } => {
                let l = sub(expr);
                let elements: Vec<Node> = list.iter().map(&mut sub).collect();
                let elem_ty = elements.first().map(expr_type).unwrap_or(expr_type(&l));
                let elem = DataType::from_oid(elem_ty).unwrap_or(DataType::Text);
                let array_ty = DataType::Array(Box::new(elem.clone())).oid();
                let array = if elements.iter().all(|a| matches!(a, Node::Const { .. })) {
                    let vals = elements.iter().map(|a| if let Node::Const { value, .. } = a { value.clone() } else { Datum::Null }).collect();
                    Node::Const { ty: array_ty, typmod: -1, value: ArrayVal::new(vals, &elem) }
                } else {
                    Node::ArrayExpr { array_ty, elem_ty, elements, multidims: false }
                };
                match pgcat::parse_oper::oper(if *negated { "<>" } else { "=" }, expr_type(&l), elem_ty) {
                    Ok(o) => Node::ScalarArrayOpExpr { opno: o.oid, use_or: !negated, args: vec![l, array] },
                    Err(_) => Node::Raw("?".into(), DataType::Bool),
                }
            }
            BExpr::Like { expr, pattern, case_insensitive, negated } => {
                let (l, r) = (sub(expr), sub(pattern));
                let name = match (case_insensitive, negated) {
                    (false, false) => "~~",
                    (false, true) => "!~~",
                    (true, false) => "~~*",
                    (true, true) => "!~~*",
                };
                match pgcat::parse_oper::oper(name, expr_type(&l), expr_type(&r)) {
                    Ok(o) => Node::OpExpr { opno: o.oid, ret: pgcat::BOOLOID, args: vec![l, r] },
                    Err(_) => Node::Raw("?".into(), DataType::Bool),
                }
            }
            BExpr::Func { func: ScalarFunc::Coalesce, args, ty } => Node::CoalesceExpr { ty: ty.oid(), args: args.iter().map(sub).collect() },
            BExpr::Context { expr, .. } => sub(expr),
            BExpr::And(a, b) => Node::BoolExpr { op: BoolOp::And, args: vec![sub(a), sub(b)] },
            BExpr::Or(..) => Node::BoolExpr { op: BoolOp::Or, args: crate::optimizer::disjuncts(e).into_iter().map(sub).collect() },
            BExpr::RowCompare { eqs, ops, or_equal } => {
                let op = match (&ops[0], or_equal) {
                    (BExpr::Cmp { op: CmpOp::Lt | CmpOp::Le, .. }, false) => "<",
                    (BExpr::Cmp { op: CmpOp::Lt | CmpOp::Le, .. }, true) => "<=",
                    (_, false) => ">",
                    (_, true) => ">=",
                };
                Node::RowCompare { op: op.into(), eqs: eqs.iter().map(&mut sub).collect(), ops: ops.iter().map(&mut sub).collect() }
            }
            BExpr::Arith { op, left, right, .. } => {
                use crate::plan::ArithOp;
                let name = match op {
                    ArithOp::Add => "+",
                    ArithOp::Sub => "-",
                    ArithOp::Mul => "*",
                    ArithOp::Div => "/",
                    ArithOp::Mod => "%",
                    ArithOp::Pow => "^",
                };
                // (the operator on the operands' own types)
                let strip = |x: &BExpr| if let BExpr::Cast { expr, explicit: false, .. } = x { (**expr).clone() } else { x.clone() };
                let (l, r) = (sub(&strip(left)), sub(&strip(right)));
                match pgcat::parse_oper::oper(name, expr_type(&l), expr_type(&r)) {
                    Ok(o) => Node::OpExpr { opno: o.oid, ret: o.result, args: vec![l, r] },
                    Err(_) => Node::Raw("?".into(), DataType::Text),
                }
            }
            BExpr::Concat(a, b) => {
                let (l, r) = (sub(a), sub(b));
                match pgcat::parse_oper::oper("||", expr_type(&l), expr_type(&r)) {
                    Ok(o) => Node::OpExpr { opno: o.oid, ret: o.result, args: vec![l, r] },
                    Err(_) => Node::Raw("?".into(), DataType::Text),
                }
            }
            _ => Node::Raw("?".into(), DataType::Text),
        }
    }

    /// Conditions joined by AND, each on its own
    fn quals(&mut self, e: &BExpr, cols: &[Node], env: &Env) -> Vec<Node> {
        conjuncts(e).into_iter().map(|c| self.expr(c, cols, env)).collect()
    }

    /// A subquery in an expression: shown once, named where it is used
    fn sublink(&mut self, kind: SubLinkKind, plan: &Arc<Query>, test: Option<&BExpr>, cols: &[Node], env: &Env) -> Node {
        let key = Arc::as_ptr(plan) as usize;
        let (order, name) = self.subnames.get(&key).cloned().unwrap_or_else(|| (0, "expr".into()));
        let correlated = crate::analyze::is_correlated(plan);
        // (min() and max() are looked up once each time their query runs)
        let init = kind == SubLinkKind::MinMax || !correlated && matches!(kind, SubLinkKind::Scalar | SubLinkKind::Exists | SubLinkKind::Array | SubLinkKind::RowCompare);
        let what = if init { "InitPlan" } else { "SubPlan" };
        if self.shown_subs.insert(key) {
            let mut inner: Env = vec![Rc::new(cols.to_vec())];
            inner.extend(env.iter().cloned());
            let saved = std::mem::take(&mut self.subs);
            let q = self.query(plan, &inner);
            let mut ex = q.ex;
            // EXISTS wants no columns
            ex.output = if kind == SubLinkKind::Exists { vec![] } else { q.out };
            self.subs = saved;
            if matches!(kind, SubLinkKind::AnyTest | SubLinkKind::AllTest) && !correlated && !matches!(ex.sname, "Sort" | "Function Scan" | "CTE Scan") {
                let output = ex.output.iter().cloned().map(below).collect();
                ex = Ex { children: vec![ex], output, projects: false, ..Ex::new("Materialize", &plan.plan) };
            }
            let item = (what, format!("{what} {name}"), ex);
            if init { self.inits.push((order + 1, item)) } else { self.subs.push(item) }
        }
        let ty = plan.columns.first().map(|c| c.ty.clone()).unwrap_or(DataType::Bool);
        let column = |hashed: bool, k: usize, ty: DataType| Node::Raw(format!("({}{what} {name}).col{}", if hashed { "hashed " } else { "" }, k + 1), ty);
        let equal = |l: Node, r: Node| match pgcat::parse_oper::oper("=", expr_type(&l), expr_type(&l)) {
            Ok(o) => Node::OpExpr { opno: o.oid, ret: pgcat::BOOLOID, args: vec![l, r] },
            Err(_) => Node::Raw("?".into(), DataType::Bool),
        };
        match kind {
            SubLinkKind::Any | SubLinkKind::HashExists => {
                let keys: Vec<&BExpr> = match test {
                    Some(BExpr::Row(keys, _)) if kind == SubLinkKind::HashExists || plan.columns.len() > 1 => keys.iter().collect(),
                    t => t.into_iter().collect(),
                };
                let mut args = Vec::new();
                for (k, t) in keys.into_iter().enumerate() {
                    // (there are operators for integers of different sizes)
                    let l = match t {
                        BExpr::Cast { expr, from, to, explicit: false, .. } if from.is_integer() && to.is_integer() => self.expr(expr, cols, env),
                        t => self.expr(t, cols, env),
                    };
                    let lt = DataType::from_oid(expr_type(&l)).unwrap_or(DataType::Text);
                    args.push(equal(l, column(!correlated, k, lt)));
                }
                Node::Any("ANY ", Box::new(if args.len() == 1 { args.pop().unwrap() } else { Node::BoolExpr { op: BoolOp::And, args } }))
            }
            SubLinkKind::AnyTest | SubLinkKind::AllTest | SubLinkKind::RowCompare => {
                let values = plan.columns.iter().enumerate().map(|(k, c)| column(false, k, c.ty.clone())).collect();
                self.subvalues.push(values);
                let n = test.map(|t| self.expr(t, cols, env)).unwrap_or(Node::Raw("?".into(), DataType::Bool));
                self.subvalues.pop();
                match kind {
                    _ if init => n,
                    SubLinkKind::AnyTest => Node::Any("ANY ", Box::new(n)),
                    SubLinkKind::AllTest => Node::Any("ALL ", Box::new(n)),
                    _ => Node::Any("", Box::new(n)),
                }
            }
            SubLinkKind::Exists if init => column(false, 0, DataType::Bool),
            _ if init => column(false, 0, if kind == SubLinkKind::Array { DataType::Array(Box::new(ty)) } else { ty }),
            SubLinkKind::Exists => Node::Raw(format!("EXISTS(SubPlan {name})"), DataType::Bool),
            SubLinkKind::Array => Node::Raw(format!("ARRAY(SubPlan {name})"), DataType::Array(Box::new(ty))),
            _ => Node::Raw(format!("(SubPlan {name})"), ty),
        }
    }

    // ------------------------------------------------------------------
    // Names
    // ------------------------------------------------------------------

    /// set_rtable_names(): a reference name used before gets _1, _2, ...
    fn unique_name(&mut self, alias: &str) -> String {
        let mut name = alias.to_string();
        let mut n = 0;
        while !self.names.insert(name.clone()) {
            n += 1;
            let suffix = format!("_{n}");
            // within NAMEDATALEN
            let mut end = alias.len().min(63 - suffix.len());
            while !alias.is_char_boundary(end) {
                end -= 1;
            }
            name = format!("{}{suffix}", &alias[..end]);
        }
        name
    }

    /// The columns of a relation in FROM, under a name of its own
    fn relation(&mut self, rel: &Rel) -> (String, Vec<Node>) {
        let name = match self.named.get(&(rel as *const Rel as usize)) {
            Some(n) => n.clone(),
            None => self.unique_name(&rel.alias),
        };
        let base = self.vars.len();
        self.vars.extend(rel.cols.iter().map(|(c, _)| (name.clone(), c.clone())));
        (name, rel.cols.iter().enumerate().map(|(i, (_, ty))| Node::Var { index: base + i, levels_up: 0, ty: ty.clone() }).collect())
    }

    /// Is it the only part of an Append, which takes its place?
    fn names_one_part(&self, p: &Plan, name: &str) -> bool {
        match p {
            Plan::Append(a) if a.parts.len() == 1 => part_rel(&a.parts[0].plan).and_then(|r| self.named.get(&(Arc::as_ptr(r) as usize))).is_some_and(|n| n == name),
            Plan::NestLoop { left, right, .. } | Plan::Lateral { left, right, .. } => self.names_one_part(left, name) || self.names_one_part(right, name),
            Plan::PartNestLoop(j) => self.names_one_part(&j.left, name) || self.names_one_part(&j.right.plan, name),
            Plan::Filter { input, .. } | Plan::Project { input, .. } | Plan::Trim { input, .. } => self.names_one_part(input, name),
            _ => false,
        }
    }

    /// Name the relations in the order of PostgreSQL's range table: those
    /// of a query, then those of the subqueries in FROM that it keeps
    fn name_relations(&mut self, p: &Plan) {
        let mut kept = Vec::new();
        self.name_level(p, &mut kept);
        // the parts of Append nodes are at the end of the range table
        for rel in std::mem::take(&mut self.parts) {
            if self.of_rules {
                continue;
            }
            let n = self.unique_name(&rel.alias);
            self.part_names.insert(n.clone());
            self.named.insert(Arc::as_ptr(&rel) as usize, n);
        }
        for q in kept {
            self.name_relations(q);
        }
    }

    fn name_level<'p>(&mut self, p: &'p Plan, kept: &mut Vec<&'p Plan>) {
        let name = |this: &mut Self, rel: &Arc<Rel>| {
            if this.of_rules && !rel.rule || this.named.contains_key(&(Arc::as_ptr(rel) as usize)) {
                return;
            }
            let n = this.unique_name(&rel.alias);
            this.named.insert(Arc::as_ptr(rel) as usize, n);
        };
        match p {
            Plan::SeqScan { rel, .. } | Plan::IndexScan { rel, .. } | Plan::Values { rel, .. } | Plan::FunctionScan { rel, .. } | Plan::WorkTableScan { rel, .. } | Plan::CteScan { rel, .. } => name(self, rel),
            Plan::With { ctes, input } => {
                kept.extend(ctes.iter().map(|c| &c.query.plan));
                self.name_level(input, kept);
            }
            // (the partitions of one table come after those of another)
            Plan::Append(a) if a.joined.as_ref().is_some_and(|j| j.set) => {
                for p in &a.parts {
                    self.name_level(nested_union(&p.plan).unwrap_or(&p.plan), kept);
                }
            }
            Plan::Append(a) if let Some(j) = &a.joined && j.groups => {
                let mut all = Vec::new();
                a.parts.iter().for_each(|p| crate::planner::scans(&p.plan, &mut all));
                let rank = |r: &Rel| j.tables.iter().position(|t| t.0.alias == r.alias).unwrap_or(usize::MAX);
                all.sort_by_key(|r| rank(r));
                self.parts.extend(all.into_iter().cloned());
            }
            Plan::Append(a) if let Some(j) = &a.joined => {
                j.tables.iter().for_each(|t| name(self, &t.0));
                let mut all = Vec::new();
                a.parts.iter().for_each(|p| crate::planner::scans(&p.plan, &mut all));
                self.parts.extend(j.order.iter().filter_map(|i| all.get(*i).copied().cloned()));
            }
            // (what reads all of them is shown with the names of the first)
            Plan::Append(a) if a.arms => {
                for (i, p) in a.parts.iter().enumerate() {
                    if let Some(r) = part_rel(&p.plan) {
                        name(self, r);
                        if i == 0 {
                            let first = self.named.get(&(Arc::as_ptr(r) as usize)).cloned().unwrap_or_default();
                            self.named.insert(Arc::as_ptr(&a.rel) as usize, first);
                        }
                    }
                }
            }
            Plan::Append(a) => {
                match &self.family {
                    Some((r, alias)) if *r == Arc::as_ptr(&a.rel) as usize => {
                        let alias = alias.clone();
                        self.named.insert(Arc::as_ptr(&a.rel) as usize, alias);
                    }
                    _ if a.parts.len() != 1 || a.removed > 0 => name(self, &a.rel),
                    _ => {}
                }
                // (an Append in descending order reads them backward)
                let place = |oid: u32| a.steps.first().and_then(|s| s.below.iter().flatten().position(|o| *o == oid));
                let mut parts: Vec<&crate::plan::AppendPart> = a.parts.iter().collect();
                if !a.order.is_empty() {
                    parts.sort_by_key(|p| place(p.oid));
                }
                if !a.places.is_empty() {
                    parts.sort_by_key(|p| a.places.iter().position(|o| *o == p.oid));
                }
                for p in parts {
                    if let Some(r) = part_rel(&p.plan) {
                        self.parts.push(r.clone());
                    }
                }
            }
            Plan::SubqueryScan { query, rel } => match &query.plan {
                p @ Plan::RecursiveUnion { .. } => {
                    name(self, rel);
                    kept.push(p);
                }
                p if is_simple(p) && !rel.barrier => self.name_level(p, kept),
                p => kept.push(p),
            },
            Plan::SetOp { op: SetOp::Union, left, right, .. } => {
                for p in [left, right] {
                    self.name_level(nested_union(p).unwrap_or(p), kept);
                }
            }
            Plan::NestLoop { left, right, .. } | Plan::Lateral { left, right, .. } | Plan::SetOp { left, right, .. } => {
                self.name_level(left, kept);
                self.name_level(right, kept);
            }
            Plan::PartNestLoop(j) => {
                self.name_level(&j.left, kept);
                self.name_level(&j.right.plan, kept);
            }
            Plan::RecursiveUnion { nonrec, rec, .. } => {
                self.name_level(nonrec, kept);
                self.name_level(rec, kept);
            }
            Plan::IndexNestLoop { left, rel, .. } | Plan::LateralFunction { left, rel, .. } => {
                self.name_level(left, kept);
                name(self, rel);
            }
            Plan::Gather(g) => self.name_level(&g.input, kept),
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
            | Plan::Trim { input, .. } => self.name_level(input, kept),
            Plan::Result | Plan::ValuesScan { .. } => {}
        }
    }

    /// Number the subqueries in the order PostgreSQL plans them: a query's
    /// select list, then its conditions
    fn number(&mut self, p: &Plan) {
        let mut exprs: Vec<&BExpr> = Vec::new();
        let mut below: Vec<&Plan> = Vec::new();
        match p {
            Plan::Project { input, exprs: e } => {
                exprs.extend(e);
                below.push(input);
            }
            Plan::Filter { input, qual } | Plan::OneTimeFilter { input, qual } => {
                exprs.push(qual);
                below.push(input);
            }
            Plan::Agg { input, group_keys, aggs, .. } => {
                exprs.extend(aggs.iter().flat_map(|a| a.args.iter().chain(&a.filter)).chain(group_keys));
                below.push(input);
            }
            Plan::NestLoop { left, right, qual, .. } | Plan::Lateral { left, right, qual, .. } => {
                exprs.extend(qual);
                below.extend([&**left, &**right]);
            }
            Plan::IndexNestLoop { left, qual, .. } | Plan::LateralFunction { left, qual, .. } => {
                exprs.extend(qual);
                below.push(left);
            }
            Plan::PartNestLoop(j) => {
                exprs.extend(&j.qual);
                below.extend([&j.left, &j.right.plan]);
            }
            Plan::Gather(g) => below.push(&g.input),
            Plan::ValuesScan { rows } => exprs.extend(rows.iter().flatten()),
            Plan::SubqueryScan { query, .. } => below.push(&query.plan),
            Plan::WindowAgg { input, .. } | Plan::Unique { input, .. } | Plan::DistinctOn { input, .. } | Plan::Sort { input, .. } | Plan::Limit { input, .. } | Plan::LockRows { input, .. } | Plan::Trim { input, .. } => below.push(input),
            Plan::SetOp { left, right, .. } => below.extend([&**left, &**right]),
            Plan::Append(a) => below.extend(a.parts.iter().map(|p| &p.plan)),
            Plan::RecursiveUnion { nonrec, rec, .. } => below.extend([&**nonrec, &**rec]),
            Plan::With { ctes, input } => {
                below.extend(ctes.iter().map(|c| &c.query.plan));
                below.push(input);
            }
            _ => {}
        }
        for e in exprs {
            let mut found = Vec::new();
            e.transform(&mut |x| {
                if let BExpr::SubLink { kind, plan, .. } = x {
                    found.push((*kind, plan.clone()));
                }
                None
            });
            for (kind, q) in found {
                let key = Arc::as_ptr(&q) as usize;
                if self.subnames.contains_key(&key) {
                    continue;
                }
                let what = match kind {
                    SubLinkKind::Exists => "exists",
                    // (make_subplan() has planned it as "exists" before)
                    SubLinkKind::HashExists => {
                        *self.counts.entry("exists").or_default() += 1;
                        "exists_to_any"
                    }
                    SubLinkKind::Any | SubLinkKind::AnyTest => "any",
                    SubLinkKind::AllTest => "all",
                    SubLinkKind::RowCompare => "rowcompare",
                    SubLinkKind::Array => "array",
                    SubLinkKind::MinMax => "minmax",
                    _ => "expr",
                };
                let n = self.counts.entry(what).or_default();
                *n += 1;
                let name = format!("{what}_{n}");
                self.subnames.insert(key, (self.subnames.len(), name));
                self.planned.push(q.clone());
                self.number(&q.plan);
            }
        }
        for b in below {
            self.number(b);
        }
    }

    // ------------------------------------------------------------------
    // Plans
    // ------------------------------------------------------------------

    /// A query of its own: its InitPlans belong to its top node
    fn query(&mut self, q: &Query, env: &Env) -> Shown {
        let saved = std::mem::take(&mut self.inits);
        let mut s = self.plan(&q.plan, env);
        s = self.settle(s);
        let mut mine = std::mem::replace(&mut self.inits, saved);
        mine.sort_by_key(|i| i.0);
        s.ex.before.splice(0..0, mine.into_iter().map(|i| i.1));
        s
    }

    /// What INSERT, UPDATE or DELETE changes
    fn target(&mut self, m: &Modify, q: &Query) -> Target {
        // an INSERT's target is a relation of its own; the others' is the
        // first one scanned
        let alias = if m.operation == "Insert" {
            self.rtable += 1;
            self.unique_name(&m.alias)
        } else {
            let family = if m.family { target_append(&q.plan, &m.alias) } else { None };
            let names = self.names.clone();
            let alias = self.unique_name(&m.alias);
            match family {
                Some(a) => self.family = Some((Arc::as_ptr(&a.rel) as usize, alias.clone())),
                None => self.names = names,
            }
            alias
        };
        Target { tag: Some("Relation Name"), name: Some(crate::names::bare(&m.table).into()), schema: self.verbose.then(|| crate::names::or_temp(crate::names::schema_of(&m.table)).into()), alias }
    }

    /// ModifyTable over the plan that finds its rows
    fn modify(&mut self, m: &Modify, target: Target, mut child: Ex, q: &Query, seen: Option<&Seen>, text: bool) -> Ex {
        let mut props = Vec::new();
        if m.computed && matches!(&q.plan, Plan::Append(a) if a.parts.len() > 1) && !partitions(&q.plan) {
            child = Ex { children: vec![child], ..Ex::new("Result", &q.plan) };
        }
        if let Some(a) = Some(m).filter(|m| m.family).and_then(|m| target_append(&q.plan, &m.alias)) {
            let mut list = vec![];
            for p in &a.parts {
                let Some(r) = part_rel(&p.plan) else { continue };
                let alias = self.relation(r).0;
                list.push(Target { tag: Some("Relation Name"), name: Some(crate::names::bare(&r.name).into()), schema: self.verbose.then(|| crate::names::or_temp(crate::names::schema_of(&r.name)).into()), alias });
            }
            if !list.is_empty() {
                props.push(("Target Tables", Prop::Targets(m.operation, list)));
            }
        }
        if let Some(c) = &m.conflict {
            props.push(("Conflict Resolution", Prop::Text(c.resolution.into())));
            if !c.arbiters.is_empty() {
                props.push(("Conflict Arbiter Indexes", Prop::List(c.arbiters.clone())));
            }
            if let Some(cols) = &c.columns {
                self.rtable += 1;
                let excluded = self.unique_name("excluded");
                let mut nodes = Vec::new();
                for name in [&target.alias, &excluded] {
                    let base = self.vars.len();
                    self.vars.extend(cols.iter().map(|(c, _)| (name.clone(), c.clone())));
                    nodes.extend(cols.iter().enumerate().map(|(i, (_, ty))| Node::Var { index: base + i, levels_up: 0, ty: ty.clone() }));
                }
                if let Some(f) = &c.filter {
                    let quals = self.quals(f, &nodes, &vec![]);
                    props.push(("Conflict Filter", Prop::Upper(quals)));
                    if let Some(s) = seen.filter(|s| s.filtered > 0 || !text) {
                        props.push(("Rows Removed by Conflict Filter", Prop::Number(s.filtered)));
                    }
                }
            }
            if let Some(s) = seen {
                props.push(("Tuples Inserted", Prop::Number(s.sourced().saturating_sub(s.conflicts))));
                props.push(("Conflicting Tuples", Prop::Number(s.conflicts)));
            }
        }
        if let Some(s) = seen.filter(|_| m.operation == "Merge") {
            let counts = [("inserted", "Tuples Inserted", s.inserted), ("updated", "Tuples Updated", s.updated), ("deleted", "Tuples Deleted", s.deleted), ("skipped", "Tuples Skipped", s.total - s.inserted - s.updated - s.deleted)];
            if !text {
                props.extend(counts.map(|c| (c.1, Prop::Number(c.2))));
            } else if s.total > 0 {
                props.push(("Tuples", Prop::Text(counts.iter().filter(|c| c.2 > 0).map(|c| format!("{}={}", c.0, c.2)).collect::<Vec<_>>().join(" "))));
            }
        }
        let subqueries = |e: &BExpr| {
            let mut found = false;
            e.transform(&mut |x| {
                found |= matches!(x, BExpr::SubLink { .. });
                None
            });
            found
        };
        let mut extra = m.extra.clone();
        if !m.sets.is_empty() && m.sets.len() == m.into.len() && child.projects && child.vars.is_some() && !m.sets.iter().any(subqueries) {
            let cols = child.output.clone();
            child.more = m.sets.iter().map(|e| self.expr(e, &cols, &vec![])).collect();
            extra.clear();
        }
        // SS_attach_initplans(): all of them are with the topmost node. (A
        // query of INSERT can be one of its own)
        let before = if m.operation != "Insert" || child.sname == "Result" { std::mem::take(&mut child.before) } else { vec![] };
        let mut ex = Ex { before, props, pname: m.operation.into(), sname: "ModifyTable", operation: Some(m.operation), target: Some(target), children: vec![child], extra, into: m.into.clone(), returning: m.returning, key: modify_key(&q.plan), ..Default::default() };
        self.take_subs(&mut ex);
        ex
    }

    /// Give the node the subqueries its expressions used
    fn take_subs(&mut self, ex: &mut Ex) {
        // (ExecInitAgg(): those in the arguments of the aggregates come last)
        let at = if ex.sname == "Aggregate" { 0 } else { ex.after.len() };
        ex.after.splice(at..at, self.subs.drain(..));
    }

    /// A subquery that nothing was done to needs no Subquery Scan
    fn settle(&mut self, mut s: Shown) -> Shown {
        if s.trimmed && s.pending.is_some() {
            return self.subquery_scan(s);
        }
        s.ex.subquery |= s.pending.is_some();
        s.pending = None;
        s
    }

    /// Show the Subquery Scan of a pending subquery
    fn subquery_scan(&mut self, s: Shown) -> Shown {
        let Some((rel, key)) = s.pending else { return s };
        let (alias, out) = self.relation(&rel);
        let mut inner = s.ex;
        inner.output = s.out;
        let mut ex = Ex {
            pname: "Subquery Scan".into(),
            sname: "Subquery Scan",
            key,
            is_scan: true,
            projects: true,
            target: Some(Target { tag: None, name: None, schema: None, alias }),
            children: vec![inner],
            hidden: s.trimmed,
            ..Default::default()
        };
        ex.columns(&out);
        Shown { ex, out, pending: None, trimmed: false }
    }

    /// The plan below a node, and its columns as that node sees them
    fn child(&mut self, p: &Plan, env: &Env) -> (Ex, Vec<Node>) {
        let s = self.plan(p, env);
        let mut s = self.settle(s);
        // (a value from further out is computed there, too)
        let given = |n: Node| if matches!(n, Node::Var { levels_up: 1.., .. }) { Node::Below(Box::new(n)) } else { below(n) };
        let out = s.out.iter().cloned().map(given).collect();
        s.ex.output = s.out;
        (s.ex, out)
    }

    fn add_filter(&mut self, s: Shown, p: &Plan, input: &Plan, quals: Vec<Node>) -> Shown {
        let mut s = s;
        if !s.ex.projects {
            // nothing below can filter
            let mut inner = s.ex;
            let out: Vec<Node> = s.out.iter().cloned().map(below).collect();
            inner.output = s.out;
            s = Shown { ex: Ex { children: vec![inner], ..Ex::new("Result", p) }, out, pending: None, trimmed: false };
        }
        s.ex.filter.extend(quals);
        s.ex.removed.push((node_key(input), node_key(p)));
        s.ex.key = node_key(p);
        self.take_subs(&mut s.ex);
        s
    }

    fn scan(&mut self, p: &Plan, name: &'static str, tag: &'static str, rel: &Rel) -> Shown {
        self.rtable += 1 + rel.pulled;
        let (alias, mut out) = self.relation(rel);
        // (the key of a KEYED scan)
        if matches!(p, Plan::SeqScan { table, .. } | Plan::IndexScan { table, .. } if table.starts_with(crate::catalog::KEYED)) && !rel.cols.last().is_some_and(|c| c.0 == "ctid") {
            self.vars.push((alias.clone(), "ctid".into()));
            out.push(Node::Var { index: self.vars.len() - 1, levels_up: 0, ty: DataType::Int8 });
        }
        let schema = match tag {
            "CTE Name" => None,
            "Function Name" => Some("pg_catalog"),
            _ if rel.system => Some("pg_catalog"),
            _ => Some(crate::names::or_temp(crate::names::schema_of(&rel.name))),
        };
        let target = Target { tag: Some(tag), name: Some(crate::names::bare(&rel.name).into()), schema: schema.filter(|_| self.verbose).map(String::from), alias };
        let mut ex = Ex { target: Some(target), is_scan: true, ..Ex::new(name, p) };
        ex.columns(&out);
        ex.tlist = rel.tlist.as_ref().map(|t| t.to_vec());
        ex.parallel = rel.parallel;
        ex.has_oid = rel.system && rel.cols.first().is_some_and(|c| c.0 == "oid");
        if tag == "Relation Name" && !rel.system && self.cat.scanned(&rel.name).is_some() {
            ex.table = Some(rel.name.clone());
            let t = self.cat.scanned(&rel.name).expect("tested");
            for x in t.indexes.iter().filter(|x| x.more.is_some()) {
                let Ok(rule) = self.cat.index_rules.get(self.cat, t, x) else { continue };
                for (k, e) in rule.planned.iter().enumerate().filter(|(_, e)| !matches!(e, BExpr::Column(_) | BExpr::WindowRef(_))) {
                    let n = self.expr(e, &out, &vec![]);
                    ex.keys.push((n, x.oid, k));
                }
            }
            for s in crate::statext::of(self.cat, t.oid).filter(|s| !s.exprs().is_empty()) {
                let Some(rule) = s.as_index(t).and_then(|i| self.cat.index_rules.get(self.cat, t, &i).ok()) else { continue };
                for (k, e) in rule.planned.iter().enumerate().skip(s.columns.len()) {
                    ex.keys.push((self.expr(e, &out, &vec![]), s.oid, k));
                }
            }
        }
        if let Plan::Values { rows, .. } = p {
            ex.count = Some(crate::observe::estimate(&rel.name).filter(|_| rel.cte).unwrap_or(rows.len() as f64));
        }
        Shown { ex, out, pending: None, trimmed: false }
    }

    /// Put an index's column on the left of its condition
    fn commute(n: Node, column_left: bool) -> Node {
        match n {
            Node::OpExpr { opno, ret, mut args } if !column_left && args.len() == 2 => match pgcat::oper_row(opno).map(|o| o.com) {
                Some(com) if com != 0 => {
                    args.reverse();
                    Node::OpExpr { opno: com, ret, args }
                }
                _ => Node::OpExpr { opno, ret, args },
            },
            n => n,
        }
    }

    /// An index scan: `conds` found the rows, `rest` is checked on them.
    /// `original`: `conds` as the query has them, whatever side the key is
    /// on. `plain`: not a bitmap scan; and does it only read the index?
    fn index_scan(&mut self, p: &Plan, index: &str, s: Shown, conds: Vec<Node>, original: Vec<Node>, pred: Vec<Node>, rest: Vec<Node>, plain: Option<bool>, env: &Env) -> Shown {
        let mut ex = s.ex;
        ex.implied = pred.clone();
        ex.scan_key = node_key(p);
        if let Some(only) = plain {
            ex.sname = if only { "Index Only Scan" } else { "Index Scan" };
            ex.pname = ex.sname.into();
            ex.index = Some(index.to_string());
            // (an expression that is a column of the index)
            let stored = |n: Node| match n {
                Node::OpExpr { opno, ret, mut args } if only && args.len() == 2 => {
                    args[0] = below(args[0].clone());
                    Node::OpExpr { opno, ret, args }
                }
                n => n,
            };
            ex.props.push(("Index Cond", Prop::Scan(conds.into_iter().map(stored).collect())));
            let near: Vec<Node> = self.distances(p, &s.out, env).into_iter().map(stored).collect();
            if !near.is_empty() {
                ex.props.push(("Order By", Prop::Scan(near)));
            }
        } else {
            ex.pname = "Bitmap Heap Scan".into();
            ex.sname = "Bitmap Heap Scan";
            ex.props.push(("Recheck Cond", Prop::Scan(original.into_iter().chain(pred).collect())));
            let inner = Ex { index: Some(index.to_string()), props: vec![("Index Cond", Prop::Scan(conds))], is_scan: true, no_output: true, scan_key: node_key(p), ..Ex::new("Bitmap Index Scan", p) };
            ex.children.push(inner);
        }
        ex.filter = rest;
        Shown { ex, out: s.out, pending: None, trimmed: false }
    }

    /// What an index gives its entries in the order of
    fn distances(&mut self, p: &Plan, out: &[Node], env: &Env) -> Vec<Node> {
        let p = if let Plan::Filter { input, .. } = p { input } else { p };
        let Plan::IndexScan { table, index, ranges, .. } = p else { return vec![] };
        let Some(t) = self.cat.scanned(table) else { return vec![] };
        let (cols, _) = crate::optimizer::index_keys(self.cat, t, index);
        let mut found = vec![];
        for s in ranges.iter().flat_map(|r| &r.search) {
            if let crate::gist::Strategy::Near(op) = s.strategy {
                let args = vec![self.expr(&cols[s.column], out, env), self.expr(&s.value, out, env)];
                found.push(Node::OpExpr { opno: crate::planner::geo_operator(op, 2), ret: DataType::Float8.oid(), args });
            }
        }
        found
    }

    /// Filter(IndexScan): the conditions the index served, and the others
    fn filtered_index_scan(&mut self, p: &Plan, input: &Plan, qual: &BExpr, env: &Env) -> Shown {
        let Plan::IndexScan { index, rel, order, only, tree, .. } = input else { unreachable!() };
        let s = self.scan(input, "Index Scan", "Relation Name", rel);
        if let Some(tree) = tree {
            return self.bitmap_scan(p, input, qual, tree, s, env);
        }
        let (conds, original, pred, rest) = self.index_conds(input, qual, &s.out, env);
        let mut s = self.index_scan(input, index, s, conds, original, pred, rest, (*order != ScanOrder::Table).then_some(*only), env);
        s.ex.backward = *order == ScanOrder::Backward;
        s.ex.key = node_key(p);
        s.ex.removed.push((node_key(input), node_key(p)));
        self.take_subs(&mut s.ex);
        s
    }

    /// A bitmap heap scan by several indexes
    fn bitmap_scan(&mut self, p: &Plan, input: &Plan, qual: &BExpr, tree: &BitmapTree, s: Shown, env: &Env) -> Shown {
        let mut ex = s.ex;
        ex.pname = "Bitmap Heap Scan".into();
        ex.sname = "Bitmap Heap Scan";
        let lossy: Vec<Node> = tree.root.lossy().into_iter().map(|q| self.expr(q, &s.out, env)).collect();
        let mut recheck = self.rechecks(&tree.root, &s.out, env);
        recheck.retain(|n| !lossy.contains(n));
        ex.whole = conjuncts(qual).into_iter().map(|q| self.expr(q, &s.out, env)).collect();
        ex.props.push(("Recheck Cond", Prop::Scan(recheck)));
        // (the conditions that these do not imply)
        let known: Vec<&BExpr> = tree.recheck.iter().collect();
        let by_cost = crate::optimizer::order_quals(qual.clone(), false, false);
        let mut rest: Vec<&BExpr> = conjuncts(qual).into_iter().filter(|q| !known.contains(q) && !(!crate::optimizer::has_volatile(q) && crate::predtest::implied_by(std::slice::from_ref(q), &known))).collect();
        rest.sort_by_key(|q| conjuncts(&by_cost).iter().position(|x| x == q));
        ex.filter = rest.into_iter().map(|q| self.expr(q, &s.out, env)).collect();
        let child = self.bitmap(input, &tree.root, &s.out, env);
        ex.children.push(child);
        let (cost, share) = tree.root.cost();
        ex.tree = Some((cost, share, tree.pages));
        ex.key = node_key(p);
        ex.removed.push((node_key(input), node_key(p)));
        self.take_subs(&mut ex);
        Shown { ex, out: s.out, pending: None, trimmed: false }
    }

    /// create_bitmap_subplan(): what is true of the rows of a bitmap
    fn rechecks(&mut self, b: &Bitmap, out: &[Node], env: &Env) -> Vec<Node> {
        match b {
            Bitmap::Index(i) => i.conds.iter().chain(&i.pred).map(|q| self.expr(q, out, env)).collect(),
            Bitmap::And { parts, .. } => {
                let mut v: Vec<Node> = Vec::new();
                for p in parts {
                    for n in self.rechecks(p, out, env) {
                        if !v.contains(&n) {
                            v.push(n);
                        }
                    }
                }
                v
            }
            Bitmap::Or { parts, .. } => {
                let mut arms = Vec::new();
                for p in parts {
                    let mut all = self.rechecks(p, out, env);
                    match all.len() {
                        0 => return vec![],
                        1 => arms.push(all.remove(0)),
                        _ => arms.push(Node::BoolExpr { op: crate::nodes::BoolOp::And, args: all }),
                    }
                }
                vec![Node::BoolExpr { op: crate::nodes::BoolOp::Or, args: arms }]
            }
        }
    }

    fn bitmap(&mut self, input: &Plan, b: &Bitmap, out: &[Node], env: &Env) -> Ex {
        let Plan::IndexScan { table, rel, .. } = input else { unreachable!() };
        let (cost, share) = b.cost();
        match b {
            Bitmap::Index(i) => {
                let one = Plan::IndexScan { table: table.clone(), index: i.index.clone(), ranges: i.ranges.clone(), rel: rel.clone(), order: ScanOrder::Table, only: false, tree: None };
                let conds = match i.conds.iter().cloned().reduce(|a, b| BExpr::And(Box::new(a), Box::new(b))) {
                    Some(q) => self.index_conds(&one, &q, out, env).0,
                    None => vec![],
                };
                let key = i as *const BitmapIndex as usize;
                Ex { index: Some(i.index.clone()), props: vec![("Index Cond", Prop::Scan(conds))], is_scan: true, no_output: true, scan_key: key, key, tree: Some((i.cost, share, 0.0)), ..Ex::new("Bitmap Index Scan", input) }
            }
            Bitmap::And { parts, .. } | Bitmap::Or { parts, .. } => {
                let children = parts.iter().map(|p| self.bitmap(input, p, out, env)).collect();
                let name = if matches!(b, Bitmap::And { .. }) { "BitmapAnd" } else { "BitmapOr" };
                Ex { children, no_output: true, projects: false, members: true, key: b as *const Bitmap as usize, tree: Some((cost, share, -1.0)), ..Ex::new(name, input) }
            }
        }
    }

    /// The conditions of an index scan: those that the index served, the same
    /// as the query has them, what its predicate adds, and the others
    #[allow(clippy::type_complexity)]
    fn index_conds(&mut self, input: &Plan, qual: &BExpr, out: &[Node], env: &Env) -> (Vec<Node>, Vec<Node>, Vec<Node>, Vec<Node>) {
        let Plan::IndexScan { table, index, ranges, order, .. } = input else { unreachable!() };
        let t = self.cat.scanned(table).expect("a table");
        let (cols, pred) = crate::optimizer::index_keys(self.cat, t, index);
        let method = t.index_method(index);
        let r0 = &ranges[0];
        let list = ranges.len() > 1 || (r0.prefix.len() == 1 && ranges.len() == 1);
        // (position in the key, is the column on the left)
        let served = |c: &BExpr| -> Option<(usize, bool)> {
            if method == crate::opclasscmds::BTREE {
                let (k, _) = crate::optimizer::btree_clause(c, &cols, &crate::optimizer::is_steady)?;
                return Some((k, crate::optimizer::key_condition(c.bare(), &cols[k]).is_none_or(|c| c.2)));
            }
            if !r0.search.is_empty() {
                if method == crate::brin::BRIN && matches!(c, BExpr::InList { .. }) {
                    let (k, l) = crate::optimizer::brin_list(c, &cols)?;
                    let equal = |s: &crate::gist::SearchExpr, v: &BExpr| s.column == k && s.strategy == crate::gist::Strategy::Cmp(CmpOp::Eq) && s.value == *v;
                    return (l.len() == ranges.len() && ranges.iter().zip(&l).all(|(r, v)| r.search.iter().any(|s| equal(s, v)))).then_some((k, true));
                }
                return cols.iter().enumerate().find_map(|(k, key)| {
                    let (strategy, v, left) = crate::gist::clause_of(method, c, key, &crate::optimizer::is_steady)?;
                    r0.search.iter().any(|s| s.column == k && s.strategy == strategy && s.value == *v).then_some((k, left))
                });
            }
            if let BExpr::InList { expr, list: l, negated: false } = c {
                let k = cols.iter().position(|k| crate::optimizer::is_key(expr, k))?;
                let hit = list && l.len() == ranges.len() && ranges.iter().zip(l).all(|(r, v)| r.prefix.get(k) == Some(v));
                return hit.then_some((k, true));
            }
            if let BExpr::IsNull { expr, negated: true } = c.bare() {
                let k = cols.iter().position(|k| crate::optimizer::is_key(expr, k))?;
                return (r0.not_null && k == r0.prefix.len()).then_some((k, true));
            }
            let (k, (_, v, left)) = cols.iter().enumerate().find_map(|(k, key)| Some((k, crate::optimizer::key_condition(c, key)?)))?;
            let hit = r0.prefix.get(k) == Some(v) || (k == r0.prefix.len() && [&r0.lower, &r0.upper].into_iter().flatten().any(|(b, _)| b == v));
            hit.then_some((k, left))
        };
        let (mut conds, mut rest) = (Vec::new(), Vec::new());
        // (order_qual_clauses(): the others are in the order of their costs)
        let by_cost = crate::optimizer::order_quals(qual.clone(), false, false);
        let rank = |c: &BExpr| conjuncts(&by_cost).iter().position(|x| *x == c).unwrap_or(0);
        for c in conjuncts(qual) {
            let list = if matches!(c.bare(), BExpr::Or(..)) { crate::optimizer::or_list(c.bare()).filter(|l| served(l).is_some()) } else { None };
            // (with the row of the index on the left)
            let written = c;
            let list = list.or_else(|| crate::optimizer::row_condition(c.bare(), &cols, &crate::optimizer::is_steady).filter(|_| method == crate::opclasscmds::BTREE).map(|r| r.1));
            let c = list.as_ref().unwrap_or(c);
            let hit = served(c);
            // a boolean key: "key = true"
            let equal = match c {
                BExpr::Not(x) => Some((&**x, false)),
                BExpr::IsBool { expr, value: Some(v), .. } => Some((&**expr, *v)),
                BExpr::Cmp { .. } if !cols.iter().any(|k| crate::optimizer::is_key(c, k)) => None,
                BExpr::InList { .. } | BExpr::IsNull { .. } | BExpr::ScalarArrayOp { .. } | BExpr::RowCompare { .. } => None,
                c => Some((c, true)),
            };
            if let (Some((k, _)), Some((x, v)), true) = (hit, equal, r0.search.is_empty()) {
                let args = vec![self.expr(x, out, env), Node::Const { ty: crate::pgcat::BOOLOID, typmod: -1, value: Datum::Bool(v) }];
                let o = pgcat::parse_oper::oper("=", crate::pgcat::BOOLOID, crate::pgcat::BOOLOID);
                let n = Node::OpExpr { opno: o.map_or(0, |o| o.oid), ret: crate::pgcat::BOOLOID, args };
                conds.push((k, n.clone(), Some(n)));
                continue;
            }
            // (what the predicate says needs no check)
            if hit.is_none() && !pred.is_empty() && crate::predtest::implied_by(std::slice::from_ref(c), &pred.iter().collect::<Vec<_>>()) {
                continue;
            }
            let n = self.expr(c, out, env);
            match hit {
                // (a bitmap scan checks the row as the query has it)
                Some((k, _)) if *order == ScanOrder::Table && matches!(written.bare(), BExpr::RowCompare { .. }) && c != written.bare() => {
                    conds.push((k, n, None));
                    rest.push((rank(written), self.expr(written, out, env)));
                }
                Some((k, left)) => {
                    let original = if matches!(written.bare(), BExpr::Or(..)) { self.expr(written, out, env) } else { n.clone() };
                    conds.push((k, Self::commute(n, left), Some(original)));
                }
                None => {
                    for (k, key) in cols.iter().enumerate().filter(|_| method == crate::opclasscmds::BTREE) {
                        for m in crate::optimizer::derived(t, index, c, k, key).iter().filter(|m| served(m).is_some()) {
                            conds.push((k, self.expr(m, out, env), None));
                        }
                    }
                    rest.push((rank(written), n));
                }
            }
        }
        if !conjuncts(qual).iter().any(|c| matches!(c, BExpr::Secure { .. })) {
            rest.sort_by_key(|r| r.0);
        }
        let rest = rest.into_iter().map(|r| r.1).collect();
        conds.sort_by_key(|c| c.0);
        let original = conds.iter().filter_map(|c| c.2.clone()).collect();
        let conds = conds.into_iter().map(|c| c.1).collect();
        // (what the conditions say already is not checked twice)
        let found: Vec<&BExpr> = conjuncts(qual).into_iter().filter(|c| served(c).is_some()).collect();
        let pred = pred.iter().filter(|p| !crate::predtest::implied_by(std::slice::from_ref(p), &found)).map(|p| self.expr(p, out, env)).collect();
        (conds, original, pred, rest)
    }

    fn join_name(ex: &mut Ex, kind: &str, join: JoinType) {
        let (text, name) = match join {
            JoinType::Inner => ("", "Inner"),
            JoinType::Left => (" Left Join", "Left"),
            JoinType::Right => (" Right Join", "Right"),
            JoinType::Full => (" Full Join", "Full"),
            JoinType::Semi => (" Semi Join", "Semi"),
            JoinType::Anti => (" Anti Join", "Anti"),
            JoinType::RightSemi => (" Right Semi Join", "Right Semi"),
            JoinType::RightAnti => (" Right Anti Join", "Right Anti"),
        };
        ex.pname = if text.is_empty() && kind != "Nested Loop" { format!("{kind} Join") } else { format!("{kind}{text}") };
        ex.join = Some(name);
    }

    /// show_merge_append_keys()
    fn append_order(&mut self, a: &crate::plan::Append, ex: &mut Ex, out: &[Node], env: &Env) {
        ex.ordered = !a.order.is_empty();
        if a.merge {
            let keys = a.order.iter().map(|k| (self.expr(&k.expr, out, env), sort_options(k.collation, k.desc, k.nulls_first))).collect();
            ex.props.push(("Sort Key", Prop::Keys(keys)));
        }
    }

    /// The arms of a chain of UNION ALL
    fn append(&mut self, p: &Plan, env: &Env, out: &mut Vec<(Ex, Vec<Node>)>) {
        match p {
            Plan::SetOp { op: SetOp::Union, all: true, left, right, .. } => {
                self.append(left, env, out);
                self.append(right, env, out);
            }
            p if nested_union(p).is_some() => {
                let mut inner: Env = vec![Rc::new(vec![])];
                inner.extend(env.iter().cloned());
                self.append(nested_union(p).expect("tested"), &inner, out);
            }
            p => {
                self.rtable += 1;
                let c = self.child(p, env);
                out.push(c);
            }
        }
    }

    fn plan(&mut self, p: &Plan, env: &Env) -> Shown {
        let shown = |ex: Ex, out: Vec<Node>| Shown { ex, out, pending: None, trimmed: false };
        match p {
            Plan::NestLoop { left, right, method: Method::Merge(_), .. } => self.unlisted.extend([node_key(left), node_key(right)]),
            Plan::Append(a) if !a.order.is_empty() => self.unlisted.extend(a.parts.iter().map(|p| node_key(&p.plan))),
            _ => {}
        }
        match p {
            Plan::Result => shown(Ex::new("Result", p), vec![]),
            Plan::Values { rel, .. } if rel.cte => self.scan(p, "CTE Scan", "CTE Name", rel),
            Plan::Values { rel, .. } => self.scan(p, "Seq Scan", "Relation Name", rel),
            // an Append of one table is just that table (setrefs.c)
            Plan::Append(a) if a.parts.len() == 1 && a.removed == 0 => {
                let c = &a.parts[0];
                let mut s = self.plan(&c.plan, env);
                if c.map.is_none() && s.ex.table.is_some() {
                    s.ex.above = Some(a.rel.name.clone());
                }
                let own = std::mem::take(&mut s.out);
                s.out = (0..a.rel.cols.len()).map(|i| own[c.map.as_ref().map_or(i, |m| m[i])].clone()).collect();
                s.out.push(self.const_node(&Datum::Oid(c.oid), None));
                s
            }
            // (its columns are called as in the first part)
            Plan::Append(a) if a.joined.as_ref().is_some_and(|j| j.set) => {
                let (mut children, mut out) = (Vec::new(), Vec::new());
                for c in &a.parts {
                    self.rtable += 1;
                    let (ex, o) = self.child(&c.plan, env);
                    children.push(ex);
                    if out.is_empty() {
                        out = o;
                    }
                }
                let mut ex = Ex { children, members: true, no_output: true, projects: false, parallel: a.parallel, alone: a.alone, ..Ex::new(append_name(a), p) };
                self.append_order(a, &mut ex, &out, env);
                shown(ex, out)
            }
            Plan::Append(a) if a.joined.as_ref().is_some_and(|j| j.groups) => {
                let (mut children, mut out) = (Vec::new(), Vec::new());
                for c in &a.parts {
                    let (ex, o) = self.child(&c.plan, env);
                    children.push(ex);
                    if out.is_empty() {
                        out = o;
                    }
                }
                let mut ex = Ex { children, members: true, projects: false, no_output: true, of_joins: true, parallel: a.parallel, alone: a.alone, ..Ex::new(append_name(a), p) };
                self.append_order(a, &mut ex, &out, env);
                shown(ex, out)
            }
            Plan::Append(a) if let Some(j) = &a.joined => {
                let mut children = Vec::new();
                for c in &a.parts {
                    let (ex, _) = self.child(&c.plan, env);
                    children.push(ex);
                }
                let first = self.vars.len();
                let mut tables = Vec::new();
                for (rel, tuples, rows) in &j.tables {
                    tables.push((rel.name.clone(), self.vars.len(), *tuples, *rows));
                    self.relation(rel);
                    self.vars.push((String::new(), "tableoid".into()));
                }
                let places: Vec<usize> = j.columns.iter().map(|(t, c)| tables[*t].1 + c).collect();
                let out: Vec<Node> = places.iter().zip(&a.rel.cols).map(|(at, c)| Node::Var { index: *at, levels_up: 0, ty: c.1.clone() }).collect();
                let map = |p: &crate::plan::AppendPart| {
                    let mut m = vec![usize::MAX; self.vars.len() - first];
                    places.iter().enumerate().for_each(|(i, at)| m[at - first] = p.map.as_ref().map_or(i, |x| x[i]));
                    Some(m)
                };
                let maps = Some(a.parts.iter().map(map).collect());
                let vars = Some((first, self.vars.len() - first));
                let mut ex = Ex { children, projects: false, maps, vars, tables, of_joins: true, parallel: a.parallel, alone: a.alone, ..Ex::new(append_name(a), p) };
                self.append_order(a, &mut ex, &out, env);
                shown(ex, out)
            }
            Plan::Append(a) => {
                let mut parts = Vec::new();
                for c in &a.parts {
                    let (ex, _) = self.child(&c.plan, env);
                    parts.push(ex);
                }
                let (_, mut out) = self.relation(&a.rel);
                // (what reads a partition that has partitions itself is
                // shown with the first of these)
                if a.within
                    && let Some(r) = a.parts.first().and_then(|p| part_rel(&p.plan))
                {
                    let name = self.named.get(&(Arc::as_ptr(r) as usize)).cloned().unwrap_or_default();
                    let n = self.vars.len();
                    self.vars[n - out.len()..].iter_mut().for_each(|v| v.0 = name.clone());
                }
                let columns = out.clone();
                let base = self.vars.len();
                self.vars.push((String::new(), "tableoid".into()));
                out.push(Node::Var { index: base, levels_up: 0, ty: DataType::Oid });
                // (the rows of a statement that changes them have their keys)
                if a.tag == crate::plan::Tag::Key {
                    self.vars.push((String::new(), "ctid".into()));
                    out.push(Node::Var { index: base + 1, levels_up: 0, ty: DataType::Int8 });
                }
                let mut ex = Ex { children: parts, projects: false, parallel: a.parallel, alone: a.alone, ..Ex::new(append_name(a), p) };
                ex.columns(&columns);
                ex.table = Some(a.rel.name.clone());
                ex.partitioned = !a.steps.is_empty();
                ex.maps = Some(a.parts.iter().map(|c| c.map.clone()).collect());
                self.append_order(a, &mut ex, &out, env);
                if a.removed > 0 {
                    ex.props.push(("Subplans Removed", Prop::Text(a.removed.to_string())));
                }
                shown(ex, out)
            }
            Plan::SeqScan { rel, .. } if rel.current.is_some() => {
                let mut s = self.scan(p, "Tid Scan", "Relation Name", rel);
                s.ex.props.push(("TID Cond", Prop::Text(format!("CURRENT OF {}", crate::pgcat::quote_identifier(rel.current.as_deref().unwrap_or_default())))));
                s
            }
            Plan::SeqScan { rel, .. } => self.scan(p, "Seq Scan", "Relation Name", rel),
            Plan::Gather(g) => {
                let (c, out) = self.child(&g.input, env);
                let mut ex = Ex { children: vec![c], workers: g.workers, ..Ex::new(if g.merge.is_some() { "Gather Merge" } else { "Gather" }, p) };
                ex.props.push(("Workers Planned", Prop::Text(g.workers.to_string())));
                if g.single {
                    ex.props.push(("Single Copy", Prop::Text("true".into())));
                }
                shown(ex, out)
            }
            Plan::IndexScan { rel, index, order, only, .. } => {
                let s = self.scan(p, "Index Scan", "Relation Name", rel);
                let mut s = self.index_scan(p, index, s, vec![], vec![], vec![], vec![], (*order != ScanOrder::Table).then_some(*only), env);
                s.ex.backward = *order == ScanOrder::Backward;
                s
            }
            Plan::ValuesScan { rows } if rows.len() == 1 => {
                self.rtable += 1;
                let mut ex = Ex::new("Result", p);
                let out = rows[0].iter().map(|e| self.expr(e, &[], env)).collect();
                if matches!(rows[0].first(), Some(BExpr::SubLink { kind: SubLinkKind::MinMax, .. })) {
                    ex.props.push(("Replaces", Prop::Text("MinMaxAggregate".into())));
                }
                if rows[0].is_empty() {
                    ex.props.push(("Replaces", Prop::Text("Aggregate".into())));
                }
                self.take_subs(&mut ex);
                shown(ex, out)
            }
            Plan::ValuesScan { rows } => {
                let cols = rows[0]
                    .iter()
                    .enumerate()
                    .map(|(i, e)| {
                        let n = self.expr(e, &[], env);
                        (format!("column{}", i + 1), DataType::from_oid(expr_type(&n)).unwrap_or(DataType::Text))
                    })
                    .collect();
                for r in &rows[1..] {
                    r.iter().for_each(|e| drop(self.expr(e, &[], env)));
                }
                self.rtable += 1;
                let (alias, out) = self.relation(&Rel { alias: "*VALUES*".into(), name: String::new(), system: false, cte: false, cols, barrier: false, pulled: 0, virt: None, keep: None, tlist: None, rule: false, parallel: 0, current: None });
                let mut ex = Ex { target: Some(Target { tag: None, name: None, schema: None, alias }), is_scan: true, count: Some(rows.len() as f64), ..Ex::new("Values Scan", p) };
                ex.columns(&out);
                self.take_subs(&mut ex);
                shown(ex, out)
            }
            Plan::FunctionScan { func, args, rel, .. } => {
                let table = is_table_function(args);
                let mut s = if table { self.table_function_scan(p, rel) } else { self.scan(p, "Function Scan", "Function Name", rel) };
                let seen = self.lateral.clone();
                self.function_call(&mut s.ex, *func, args, &seen, env);
                s
            }
            Plan::LateralFunction { left, func, args, qual, outer, rel, .. } => {
                let (l, lout) = self.child(left, env);
                let table = is_table_function(args);
                let mut inner = if table { self.table_function_scan(p, rel) } else { self.scan(p, "Function Scan", "Function Name", rel) };
                let outer_cols: Vec<Node> = lout.iter().map(param).collect();
                self.function_call(&mut inner.ex, *func, args, &outer_cols, env);
                inner.ex.key = node_key(p) + 1;
                inner.ex.output = inner.out.clone();
                self.rtable += 1;
                let mut ex = Ex::new("Nested Loop", p);
                Self::join_name(&mut ex, "Nested Loop", if *outer { JoinType::Left } else { JoinType::Inner });
                let mut out = lout;
                out.extend(inner.out);
                if let Some(q) = qual {
                    ex.props.push(("Join Filter", Prop::Upper(self.quals(q, &out, env))));
                    self.take_subs(&mut ex);
                }
                ex.children = vec![l, inner.ex];
                shown(ex, out)
            }
            Plan::WorkTableScan { rel, .. } => self.scan(p, "WorkTable Scan", "CTE Name", rel),
            Plan::CteScan { id, rows, rel, .. } => {
                let mut s = self.scan(p, "CTE Scan", "CTE Name", rel);
                s.ex.cte = self.ctes.get(id).map(|n| format!("CTE {n}"));
                s.ex.count = *rows;
                s
            }
            Plan::With { ctes, input } => {
                for c in ctes {
                    let mut name = c.name.clone();
                    let mut k = 0;
                    while self.ctes.values().any(|n| *n == name) {
                        k += 1;
                        name = format!("{}_{k}", c.name);
                    }
                    self.ctes.insert(c.id, name.clone());
                    let mut inner: Env = vec![Rc::new(vec![])];
                    inner.extend(env.iter().cloned());
                    let q = self.query(&c.query, &inner);
                    let mut ex = q.ex;
                    ex.output = q.out;
                    self.inits.push((0, ("InitPlan", format!("CTE {name}"), ex)));
                }
                self.plan(input, env)
            }
            Plan::RecursiveUnion { nonrec, rec, .. } => {
                let (a, out) = self.child(nonrec, env);
                let (b, _) = self.child(rec, env);
                shown(Ex { children: vec![a, b], no_output: true, projects: false, ..Ex::new("Recursive Union", p) }, out)
            }
            Plan::SubqueryScan { query, rel } => {
                let mut inner: Env = vec![Rc::new(self.lateral.clone())];
                inner.extend(env.iter().cloned());
                if matches!(query.plan, Plan::RecursiveUnion { .. }) {
                    let mut s = self.scan(p, "CTE Scan", "CTE Name", rel);
                    let q = self.query(query, &inner);
                    let mut ex = q.ex;
                    ex.output = q.out;
                    s.ex.cte = Some(format!("CTE {}", rel.name));
                    self.inits.push((0, ("InitPlan", format!("CTE {}", rel.name), ex)));
                    return s;
                }
                self.rtable += 1;
                if is_simple(&query.plan) && !rel.barrier {
                    return self.plan(&query.plan, &inner);
                }
                let s = self.query(query, &inner);
                Shown { pending: Some((rel.clone(), node_key(p))), ..s }
            }
            Plan::Filter { input, qual } => {
                if matches!(**input, Plan::IndexScan { .. }) {
                    return self.filtered_index_scan(p, input, qual, env);
                }
                let s = self.plan(input, env);
                let s = self.subquery_scan(s);
                let quals = self.quals(qual, &s.out, env);
                self.add_filter(s, p, input, quals)
            }
            Plan::OneTimeFilter { input, qual } => {
                let mut ex = Ex::new("Result", p);
                if *qual == BExpr::Const(Datum::Bool(false)) {
                    // show_result_replacement_info(): the input never runs
                    let first = self.vars.len();
                    let s = self.plan(input, env);
                    let mut rels: Vec<String> = Vec::new();
                    for (r, _) in &self.vars[first..] {
                        if !r.is_empty() && !rels.contains(r) && (!self.part_names.contains(r) || self.names_one_part(input, r)) {
                            rels.push(r.clone());
                        }
                    }
                    let what = match &**input {
                        Plan::Agg { .. } => "Aggregate",
                        _ if rels.len() > 1 => "Join",
                        _ => "Scan",
                    };
                    if !rels.is_empty() {
                        ex.props.push(("Replaces", Prop::Text(format!("{what} on {}", rels.join(", ")))));
                    }
                    ex.props.push(("One-Time Filter", Prop::Upper(vec![self.const_node(&Datum::Bool(false), None)])));
                    return shown(ex, s.out);
                }
                let (c, out) = self.child(input, env);
                let quals = self.quals(qual, &[], env);
                ex.props.push(("One-Time Filter", Prop::Upper(quals)));
                if !matches!(**input, Plan::Result) {
                    ex.children.push(c);
                }
                self.take_subs(&mut ex);
                shown(ex, out)
            }
            Plan::Lateral { join, left, right, qual, base, .. } => {
                let (l, lout) = self.child(left, env);
                let mut seen: Vec<Node> = self.lateral.iter().take(*base).cloned().collect();
                seen.resize(*base, Node::Raw("?".into(), DataType::Text));
                seen.extend(lout.iter().map(param));
                let above = std::mem::replace(&mut self.lateral, seen);
                let (r, rout) = self.child(right, env);
                self.lateral = above;
                self.rtable += 1;
                let mut out = lout;
                out.extend(rout);
                let mut ex = Ex::new("Nested Loop", p);
                Self::join_name(&mut ex, "Nested Loop", *join);
                // (ON true)
                if let Some(q) = qual.as_ref().filter(|q| **q != BExpr::Const(Datum::Bool(true))) {
                    ex.props.push(("Join Filter", Prop::Upper(self.quals(q, &out, env))));
                    self.take_subs(&mut ex);
                }
                ex.children = vec![l, r];
                shown(ex, out)
            }
            Plan::NestLoop { join, left, right, qual, method, .. } => {
                let (mut l, lout) = self.child(left, env);
                let (mut r, rout) = self.child(right, env);
                // (a DISTINCT of the query itself is in a Subquery Scan)
                for (plan, ex) in [(left, &mut l), (right, &mut r)] {
                    let (mut plan, mut ex) = (&**plan, ex);
                    while let Plan::Sort { input, .. } = plan {
                        (plan, ex) = (&**input, &mut ex.children[0]);
                    }
                    ex.unified = *join == JoinType::Inner && matches!(plan, Plan::Unique { .. } | Plan::DistinctOn { .. });
                }
                self.rtable += 1;
                let lw = lout.len();
                let mut out = lout;
                out.extend(rout);
                // the equalities that the method uses
                let hashes = |c: &BExpr| match method {
                    Method::Loop { .. } => false,
                    Method::Auto | Method::Hash(_) => crate::exec::hash_keys(c, lw).is_some(),
                    Method::Merge(m) => crate::exec::hash_keys(c, lw).is_some_and(|k| m.keys.iter().any(|x| k.iter().any(|(a, b)| *a == x.left && *b == x.right))),
                };
                let (hash, rest): (Vec<&BExpr>, Vec<&BExpr>) = qual.iter().flat_map(conjuncts).partition(|c| hashes(c));
                let mut ex = Ex::new("Nested Loop", p);
                if self.verbose && method.unique() {
                    ex.props.push(("Inner Unique", Prop::Text("true".into())));
                }
                let rkey = node_key(right);
                let inner = if let Method::Merge(m) = method {
                    ex.sname = "Merge Join";
                    ex.desc = m.keys.first().is_some_and(|k| k.desc);
                    Self::join_name(&mut ex, "Merge", *join);
                    // in the order of the keys
                    let mut hash = hash;
                    hash.sort_by_key(|c| {
                        let k = crate::exec::hash_keys(c, lw).unwrap_or_default();
                        m.keys.iter().position(|x| k.iter().any(|(a, b)| *a == x.left && *b == x.right))
                    });
                    let conds = hash
                        .into_iter()
                        .map(|c| {
                            let n = self.expr(c, &out, env);
                            let BExpr::Cmp { left: a, .. } = c else { return n };
                            let mut n = Self::commute(n, a.columns_used().is_some_and(|v| v.iter().all(|&i| i < lw)));
                            // (computed below, for the sort)
                            let sorted = |p: &Plan, e: &BExpr| matches!(p, Plan::Sort { keys, .. } if !matches!(e, BExpr::Column(_)) && keys.iter().any(|k| k.expr == *e));
                            let k = crate::exec::hash_keys(c, lw).unwrap_or_default();
                            if let (Node::OpExpr { args, .. }, [(a, b)]) = (&mut n, &k[..]) {
                                for (i, (p, e)) in [(&**left, a), (&**right, b)].into_iter().enumerate() {
                                    if sorted(p, e)
                                        && let Some(x) = args.get_mut(i)
                                    {
                                        *x = below(x.clone());
                                    }
                                }
                            }
                            n
                        })
                        .collect();
                    ex.props.push(("Merge Cond", Prop::Upper(conds)));
                    if m.keep {
                        let output = r.output.iter().cloned().map(below).collect();
                        Ex { children: vec![r], output, derived: Some((rkey, rkey)), ..Ex::new("Materialize", p) }
                    } else {
                        r
                    }
                } else if hash.is_empty() {
                    // (without conditions, a merge join is the same)
                    if *join == JoinType::Full && rest.is_empty() && matches!(method, Method::Loop { .. }) {
                        ex.sname = "Merge Join";
                        Self::join_name(&mut ex, "Merge", *join);
                    } else {
                        Self::join_name(&mut ex, "Nested Loop", *join);
                    }
                    // kept in memory; the rows of these are already
                    let keep = match method {
                        // (ExecSupportsMarkRestore(): an index is read again)
                        Method::Loop { keep, .. } => *keep && !(ex.sname == "Merge Join" && matches!(r.sname, "Index Scan" | "Index Only Scan" | "Sort")),
                        _ => !matches!(r.sname, "Result" | "Function Scan" | "Values Scan"),
                    };
                    if !keep {
                        r
                    } else {
                        let output = r.output.iter().cloned().map(below).collect();
                        Ex { children: vec![r], output, derived: Some((rkey, node_key(left))), ..Ex::new("Materialize", p) }
                    }
                } else {
                    ex.sname = "Hash Join";
                    ex.parallel = if let Method::Hash(h) = method { h.parallel } else { 0 };
                    let parallel = ex.parallel;
                    Self::join_name(&mut ex, "Hash", *join);
                    let conds = hash
                        .into_iter()
                        .map(|c| {
                            let n = self.expr(c, &out, env);
                            let BExpr::Cmp { left: a, .. } = c else { return n };
                            Self::commute(n, a.columns_used().is_some_and(|v| v.iter().all(|&i| i < lw)))
                        })
                        .collect();
                    ex.props.push(("Hash Cond", Prop::Upper(conds)));
                    let output = r.output.iter().cloned().map(below).collect();
                    let table_size = if let Method::Hash(h) = method { (h.buckets, h.batches) } else { (1024, 1) };
                    Ex { children: vec![r], output, derived: Some((node_key(p) + 3, node_key(p) + 3)), table_key: node_key(p) + 3, table_size, parallel, ..Ex::new("Hash", p) }
                };
                if !rest.is_empty() {
                    let quals = rest.into_iter().map(|c| self.expr(c, &out, env)).collect();
                    ex.props.push(("Join Filter", Prop::Upper(quals)));
                }
                self.take_subs(&mut ex);
                ex.children = vec![l, inner];
                ex.tlist = method.tlist().as_ref().map(|t| t.to_vec());
                shown(ex, out)
            }
            Plan::IndexNestLoop { join, left, table, index, keys, lower, upper, search, own, memo, qual, rel, bitmap, unique, tlist, only, loops, .. } => {
                let (mut l, lout) = self.child(left, env);
                let (mut below_sort, mut lx) = (&**left, &mut l);
                while let Plan::Sort { input, .. } = below_sort {
                    (below_sort, lx) = (&**input, &mut lx.children[0]);
                }
                lx.unified = *join == JoinType::Inner && matches!(below_sort, Plan::Unique { .. } | Plan::DistinctOn { .. });
                let lw = lout.len();
                let s = self.scan(p, "Index Scan", "Relation Name", rel);
                self.rtable += 1;
                let mut out = lout.clone();
                out.extend(s.out.iter().cloned());
                // the inner scan sees the outer row's values as parameters
                let mut seen: Vec<Node> = lout.iter().map(param).collect();
                seen.extend(s.out.iter().cloned());
                let t = self.cat.scanned(table).expect("a table");
                let (cols, pred) = crate::optimizer::index_keys(self.cat, t, index);
                let shift = |e: &BExpr| e.map_columns(&|i| i + lw);
                let cols: Vec<BExpr> = cols.iter().map(shift).collect();
                let pred: Vec<BExpr> = pred.iter().map(shift).collect();
                let (mut conds, mut rest) = (Vec::new(), Vec::new());
                let next = keys[0].len();
                let method = t.index_method(index);
                for c in own.iter().flat_map(conjuncts) {
                    // (the alternatives are one condition below)
                    if keys.len() > 1 && !bitmap && crate::optimizer::all_equal(c) {
                        continue;
                    }
                    let side = |x: &BExpr| cols.iter().position(|k| crate::optimizer::is_key(x, k));
                    let hit = match c {
                        c if !search.is_empty() => cols.iter().enumerate().find_map(|(k, key)| {
                            let (strategy, v, left) = crate::gist::clause_of(method, c, key, &|_| true)?;
                            search.iter().any(|s| s.column == k && s.strategy == strategy && s.value == *v).then_some((k, left))
                        }),
                        BExpr::Cmp { op: CmpOp::Eq, left: a, right: b } if keys.len() == 1 => match (side(a), side(b)) {
                            (_, Some(k)) if keys[0].get(k) == Some(&**a) => Some((k, false)),
                            (Some(k), _) if keys[0].get(k) == Some(&**b) => Some((k, true)),
                            _ => None,
                        },
                        BExpr::Cmp { op, left: a, right: b } => {
                            let is = |op: CmpOp, k: &BExpr, v: &BExpr| {
                                let (b, incl) = match op {
                                    CmpOp::Gt => (lower, false),
                                    CmpOp::Ge => (lower, true),
                                    CmpOp::Lt => (upper, false),
                                    CmpOp::Le => (upper, true),
                                    _ => return false,
                                };
                                side(k) == Some(next) && b.as_ref().is_some_and(|b| b.0 == *v && b.1 == incl)
                            };
                            if is(*op, a, b) {
                                Some((next, true))
                            } else {
                                is(crate::optimizer::flipped(*op), b, a).then_some((next, false))
                            }
                        }
                        _ => None,
                    };
                    // (what is not needed to find the first entry, too)
                    let theirs = |e: &BExpr| !crate::optimizer::has_sublink(e) && !crate::optimizer::has_volatile(e) && crate::rewrite::row_columns(e).iter().all(|c| *c < lw);
                    let made;
                    let mut c = c;
                    let mut hit = hit;
                    if hit.is_none() && keys.len() == 1 && method == crate::opclasscmds::BTREE {
                        hit = crate::optimizer::btree_clause(c, &cols, &theirs).map(|(k, _)| (k, crate::optimizer::key_condition_with(c, &cols[k], &theirs).is_none_or(|c| c.2)));
                        if let Some((_, r)) = crate::optimizer::row_condition(c, &cols, &theirs) {
                            made = r;
                            c = &made;
                        } else if let Some(l) = crate::optimizer::or_list(c).filter(|_| hit.is_some()) {
                            made = l;
                            c = &made;
                        }
                    }
                    let n = self.expr(c, &seen, env);
                    match hit {
                        Some((k, left)) => conds.push((k, Self::commute(n.clone(), left), n)),
                        None => rest.push(n),
                    }
                }
                conds.sort_by_key(|c| c.0);
                let mut original: Vec<Node> = conds.iter().map(|c| c.2.clone()).collect();
                let mut conds: Vec<Node> = conds.into_iter().map(|c| c.1).collect();
                if keys.len() > 1 {
                    // one lookup for each alternative of an OR
                    let col = self.expr(&cols[0], &seen, env);
                    let elements: Vec<Node> = keys.iter().map(|k| self.expr(&k[0], &seen, env)).collect();
                    let (ct, et) = (expr_type(&col), expr_type(&elements[0]));
                    if let Ok(o) = pgcat::parse_oper::oper("=", ct, et) {
                        let array_ty = DataType::from_oid(et).map(|t| DataType::Array(Box::new(t)).oid()).unwrap_or(0);
                        conds.push(Node::ScalarArrayOpExpr { opno: o.oid, use_or: true, args: vec![col, Node::ArrayExpr { array_ty, elem_ty: et, elements, multidims: false }] });
                        original.extend(conds.last().cloned());
                    }
                }
                let inner_key = node_key(p) + 1;
                let pred = pred.iter().map(|p| self.expr(p, &seen, env)).collect();
                let mut inner = self.index_scan(p, index, s, conds, original, pred, rest, (!bitmap).then_some(*only), env);
                inner.ex.key = inner_key;
                inner.ex.scan_key = inner_key;
                inner.ex.children.iter_mut().for_each(|c| c.scan_key = inner_key);
                inner.ex.looked_up = true;
                inner.ex.loops = *loops;
                inner.ex.children.iter_mut().for_each(|c| c.key = inner_key);
                self.take_subs(&mut inner.ex);
                inner.ex.output = inner.out;
                let mut inner = inner.ex;
                if let Some(m) = memo {
                    let output = inner.output.iter().cloned().map(below).collect();
                    let cached = m.keys.iter().map(|k| self.expr(k, &seen, env)).collect();
                    inner.looked_up = false;
                    inner = Ex { children: vec![inner], output, projects: false, looked_up: true, cached, binary: m.binary, key: node_key(p) + 2, ..Ex::new("Memoize", p) };
                }
                let mut ex = Ex::new("Nested Loop", p);
                Self::join_name(&mut ex, "Nested Loop", *join);
                if self.verbose && *unique {
                    ex.props.push(("Inner Unique", Prop::Text("true".into())));
                }
                if let Some(q) = qual {
                    let quals = conjuncts(q).into_iter().map(|c| self.expr(c, &out, env)).collect();
                    ex.props.push(("Join Filter", Prop::Upper(quals)));
                    self.take_subs(&mut ex);
                }
                ex.tlist = tlist.as_ref().map(|t| t.to_vec());
                ex.children = vec![l, inner];
                shown(ex, out)
            }
            Plan::PartNestLoop(j) => {
                let (mut l, lout) = self.child(&j.left, env);
                let (mut below_sort, mut lx) = (&j.left, &mut l);
                while let Plan::Sort { input, .. } = below_sort {
                    (below_sort, lx) = (&**input, &mut lx.children[0]);
                }
                lx.unified = j.join == JoinType::Inner && matches!(below_sort, Plan::Unique { .. } | Plan::DistinctOn { .. });
                let mut inside: Env = vec![Rc::new(lout.iter().map(param).collect())];
                inside.extend(env.iter().cloned());
                let (mut inner, rout) = self.child(&j.right.plan, &inside);
                self.rtable += 1;
                let mut out = lout;
                out.extend(rout);
                let bare: Vec<Node> = out.iter().map(|n| if let Node::Below(x) = n { (**x).clone() } else { n.clone() }).collect();
                inner.given = j.given.iter().flat_map(conjuncts).map(|c| self.expr(c, &bare, env)).collect();
                inner.given_rows = j.rows;
                let lateral = j.given.is_none() && j.loops.is_empty();
                inner.looked_up = !lateral;
                if j.loops.len() == 1 {
                    inner.loops = Some(j.loops[0]);
                }
                inner.children.iter_mut().zip(&j.loops).for_each(|(c, n)| c.loops = Some(*n));
                if let Some(m) = &j.memo {
                    let output = inner.output.iter().cloned().map(below).collect();
                    let cached = m.keys.iter().map(|k| self.expr(k, &inside[0], env)).collect();
                    inner.looked_up = false;
                    inner = Ex { children: vec![inner], output, projects: false, looked_up: true, lateral, cached, binary: m.binary, key: node_key(p) + 2, ..Ex::new("Memoize", p) };
                }
                let mut ex = Ex::new("Nested Loop", p);
                Self::join_name(&mut ex, "Nested Loop", j.join);
                if self.verbose && j.unique {
                    ex.props.push(("Inner Unique", Prop::Text("true".into())));
                }
                if let Some(q) = &j.qual {
                    let quals = conjuncts(q).into_iter().map(|c| self.expr(c, &out, env)).collect();
                    ex.props.push(("Join Filter", Prop::Upper(quals)));
                    self.take_subs(&mut ex);
                }
                ex.tlist = j.tlist.as_ref().map(|t| t.to_vec());
                ex.children = vec![l, inner];
                shown(ex, out)
            }
            Plan::Agg { input, group_keys, sets, aggs, how } => {
                let (mut c, cols) = self.child(input, env);
                let group_keys = if sets.is_empty() { &group_keys[..] } else { &group_keys[..group_keys.len() - 1] };
                let sort = if sets.is_empty() { crate::exec::presorted_aggregates(group_keys, aggs).0 } else { vec![] };
                // (planned: the sort is a node of its own)
                let ordered = !sort.is_empty();
                let sort = if how.sorted { vec![] } else { sort };
                c.for_aggregates = ordered && matches!(c.sname, "Sort" | "Incremental Sort");
                if how.sorted {
                    // (make_group_input_target(): the scan computes the keys)
                    Self::computed_below(&mut c);
                }
                let own = c.output.clone();
                let mut ex = Ex::new("Aggregate", p);
                let there = c.partitioned && c.sname == "Append" && sets.is_empty();
                let keys: Vec<Node> = group_keys.iter().map(|k| self.expr(k, &own, env)).map(|k| if there && !matches!(k, Node::Var { .. } | Node::Below(_)) { below(k) } else { k }).collect();
                if !sort.is_empty() {
                    let ks = sort.iter().map(|k| (below(self.expr(k.expr, &own, env)), sort_options(Default::default(), k.desc, k.nulls_first))).collect();
                    let output = c.output.iter().cloned().map(below).collect();
                    let rows = node_key(input);
                    c = Ex { children: vec![c], output, projects: false, derived: Some((rows, rows)), props: vec![("Sort Key", Prop::Keys(ks))], for_aggregates: true, ..Ex::new("Sort", p) };
                }
                (ex.pname, ex.strategy) = match (group_keys.is_empty(), sort.is_empty()) {
                    (true, _) => ("Aggregate".into(), Some("Plain")),
                    (false, true) if how.sorted && aggs.is_empty() => {
                        ex.sname = "Group";
                        ("Group".into(), None)
                    }
                    (false, true) if !how.sorted => ("HashAggregate".into(), Some("Hashed")),
                    (false, _) => ("GroupAggregate".into(), Some("Sorted")),
                };
                // show_grouping_sets(): those that are hashed, and the empty ones
                if !sets.is_empty() {
                    let empty = sets.iter().filter(|s| s.is_empty()).count();
                    (ex.pname, ex.strategy) = match empty {
                        0 => ("HashAggregate".into(), Some("Hashed")),
                        n if n == sets.len() => ("Aggregate".into(), Some("Plain")),
                        _ => ("MixedAggregate".into(), Some("Mixed")),
                    };
                    let mut full: Vec<&Vec<usize>> = sets.iter().filter(|s| !s.is_empty()).collect();
                    full.sort_by_key(|s| std::cmp::Reverse(s.len()));
                    let mut list: Vec<(&'static str, Vec<Node>)> = full.into_iter().map(|s| ("Hash Key", s.iter().map(|&i| keys[i].clone()).collect())).collect();
                    list.extend((0..empty).map(|_| ("Group Key", vec![])));
                    ex.props.push(("Grouping Sets", Prop::Sets(list)));
                } else if !keys.is_empty() {
                    let by = how.by.clone().unwrap_or_else(|| (0..keys.len()).collect());
                    let ks: Vec<(Node, String)> = by.iter().map(|k| keys[*k].clone()).map(|k| (if sort.is_empty() && !matches!(c.sname, "Sort" | "Incremental Sort") { k } else { below(k) }, String::new())).collect();
                    if !ks.is_empty() {
                        ex.props.push(("Group Key", Prop::Keys(ks)));
                    }
                }
                // the columns below, if there are no expressions
                let read = group_keys.iter().enumerate().filter(|(k, _)| how.by.as_ref().is_none_or(|b| b.contains(k))).map(|k| k.1).chain(aggs.iter().flat_map(|a| a.args.iter().chain(a.order.iter().map(|k| &k.expr)).chain(&a.filter)));
                let read: Option<Vec<usize>> = read.map(|e| if let BExpr::Column(c) = e { Some(*c) } else { None }).collect();
                // (create_rel_agg_info(): in the order of the relation)
                let read = read.filter(|_| !(how.by.is_none() && aggs.iter().any(|a| a.split == Split::Partial)));
                ex.wants = read.map(|v| {
                    v.into_iter().fold(vec![], |mut v: Vec<usize>, c| {
                        if !v.contains(&c) {
                            v.push(c);
                        }
                        v
                    })
                });
                ex.split = aggs.iter().map(|a| a.split).find(|s| *s != Split::Column).unwrap_or(how.split);
                let first = match ex.split {
                    _ if ex.pname == "Group" => "",
                    Split::Partial => "Partial ",
                    Split::Final => "Finalize ",
                    _ => "",
                };
                ex.pname.insert_str(0, first);
                let mut out: Vec<Node> = keys.into_iter().map(below).collect();
                if !sets.is_empty() {
                    out.push(Node::Raw("?".into(), DataType::Int4));
                }
                for a in aggs {
                    let n = self.aggregate(a, &cols, &out, env);
                    out.push(n);
                }
                self.take_subs(&mut ex);
                ex.children.push(c);
                shown(ex, out)
            }
            Plan::WindowAgg { input, windows, funcs, sorted } => self.window_agg(p, input, windows, funcs, *sorted, env),
            Plan::Project { input, exprs } if exprs.iter().any(BExpr::returns_set) => {
                let (c, cols) = self.child(input, env);
                let mut ex = Ex { projects: false, ..Ex::new("ProjectSet", p) };
                let out = exprs
                    .iter()
                    .map(|e| match e {
                        BExpr::SrfCall { func, args } if self.reg.find(&shape(e).expr).is_empty() => {
                            let args = args.iter().map(|a| self.expr(a, &cols, env)).collect();
                            Node::call(func.name(), args)
                        }
                        e => self.expr(e, &cols, env),
                    })
                    .collect();
                self.take_subs(&mut ex);
                ex.children.push(c);
                shown(ex, out)
            }
            Plan::Project { input, exprs } => {
                let s = self.plan(input, env);
                if identity(exprs, s.out.len()) {
                    return s;
                }
                let mut s = self.subquery_scan(s);
                if !s.ex.projects && !exprs.iter().all(|e| matches!(e, BExpr::Column(_))) && !partitions(input) {
                    let mut c = s.ex;
                    let out = s.out.iter().cloned().map(below).collect();
                    c.output = s.out;
                    s = shown(Ex { children: vec![c], ..Ex::new("Result", p) }, out);
                }
                let out = exprs.iter().map(|e| self.expr(e, &s.out, env)).collect();
                self.take_subs(&mut s.ex);
                s.ex.tlist = None;
                // (what the windows look at is one of the subquery's columns)
                let hidden = match &**input {
                    Plan::WindowAgg { windows, .. } => windows.iter().flat_map(|w| w.partition.iter().chain(w.order.iter().map(|k| &k.expr))).any(|e| !exprs.contains(e)),
                    _ => false,
                };
                Shown { trimmed: hidden, ..shown(s.ex, out) }
            }
            Plan::Unique { input, width } => {
                let (c, out) = self.child(input, env);
                let keys = c.output[..*width].iter().cloned().map(|k| (k, String::new())).collect();
                let ex = Ex { pname: "HashAggregate".into(), strategy: Some("Hashed"), props: vec![("Group Key", Prop::Keys(keys))], children: vec![c], ..Ex::new("Aggregate", p) };
                shown(ex, out)
            }
            Plan::DistinctOn { input, keys, .. } => {
                let (c, out) = self.child(input, env);
                let call = keys.iter().filter_map(|k| out.get(*k).cloned()).collect();
                shown(Ex { call, children: vec![c], projects: false, ..Ex::new("Unique", p) }, out)
            }
            Plan::Sort { input, keys, presorted, .. } => {
                let (c, out) = self.child(input, env);
                // (the keys of a merge join or Merge Append that are no columns
                // are computed below, but no target list has them)
                let computed = self.unlisted.contains(&node_key(p)) && keys.iter().any(|k| !matches!(k.expr, BExpr::Column(_)));
                let one = |this: &mut Self, k: &SortKey| {
                    let n = this.expr(&k.expr, &out, env);
                    if computed && !matches!(k.expr, BExpr::Column(_)) { below(n) } else { n }
                };
                let ks: Vec<(Node, String)> = keys.iter().map(|k| (one(self, k), sort_options(k.collation, k.desc, k.nulls_first))).collect();
                // (without their directions)
                let first = ks[..*presorted].iter().map(|k| (k.0.clone(), String::new())).collect();
                let mut ex = Ex { children: vec![c], projects: false, for_aggregates: computed, props: vec![("Sort Key", Prop::Keys(ks))], ..Ex::new(if *presorted > 0 { "Incremental Sort" } else { "Sort" }, p) };
                if *presorted > 0 {
                    ex.props.push(("Presorted Key", Prop::Keys(first)));
                }
                self.take_subs(&mut ex);
                shown(ex, out)
            }
            Plan::Limit { input, limit, offset } => {
                let (c, out) = self.child(input, env);
                let mut ex = Ex { children: vec![c], projects: false, ..Ex::new("Limit", p) };
                let mut value = |e: &Option<BExpr>| e.as_ref().map(|e| self.expr(e, &[], env));
                ex.limit = Some((value(limit), value(offset)));
                self.take_subs(&mut ex);
                shown(ex, out)
            }
            Plan::LockRows { input, .. } => {
                let (c, out) = self.child(input, env);
                shown(Ex { children: vec![c], projects: false, ..Ex::new("LockRows", p) }, out)
            }
            Plan::Trim { input, width } => {
                let s = self.plan(input, env);
                let mut out = s.out;
                out.truncate(*width);
                Shown { out, trimmed: true, ..s }
            }
            Plan::SetOp { op: SetOp::Union, all, left, right, .. } => {
                let mut arms = Vec::new();
                if *all {
                    self.append(p, env, &mut arms);
                } else {
                    for side in [left, right] {
                        self.append(side, env, &mut arms);
                    }
                }
                let out = arms[0].1.clone();
                let children = arms.into_iter().map(|a| a.0).collect();
                let append = Ex { children, members: true, set_op: !*all, no_output: true, projects: false, ..Ex::new("Append", p) };
                if *all {
                    return shown(append, out);
                }
                let keys = out.iter().cloned().map(|k| (k, String::new())).collect();
                let rows = [node_key(left), node_key(right)];
                let append = Ex { removed: vec![(rows[0], rows[1])], derived: Some((0, 0)), ..append };
                let ex = Ex { pname: "HashAggregate".into(), strategy: Some("Hashed"), props: vec![("Group Key", Prop::Keys(keys))], children: vec![append], ..Ex::new("Aggregate", p) };
                shown(ex, out)
            }
            Plan::SetOp { op, all, left, right, by } => {
                self.rtable += 2;
                let (l, out) = self.child(left, env);
                let (r, _) = self.child(right, env);
                let command = match (op, all) {
                    (SetOp::Intersect, false) => "Intersect",
                    (SetOp::Intersect, true) => "Intersect All",
                    (_, false) => "Except",
                    (_, true) => "Except All",
                };
                let (pname, strategy) = if by.sorted { ("SetOp", "Sorted") } else { ("HashSetOp", "Hashed") };
                let ex = Ex { pname: pname.into(), strategy: Some(strategy), command: Some(command), children: vec![l, r], projects: false, ..Ex::new("SetOp", p) };
                shown(ex, out)
            }
        }
    }

    fn table_function_scan(&mut self, p: &Plan, rel: &Rel) -> Shown {
        let mut s = self.scan(p, "Table Function Scan", "Table Function Name", rel);
        if let Some(t) = &mut s.ex.target {
            t.schema = None;
        }
        s
    }

    fn function_call(&mut self, ex: &mut Ex, func: crate::syscat::Srf, args: &[BExpr], cols: &[Node], env: &Env) {
        if let [BExpr::UserFn { call, .. }] = args
            && let Some(t) = &mut ex.target
            && t.schema.is_some()
        {
            t.schema = Some(crate::pgcat::proc_schema(call.func.oid));
        }
        if func == crate::syscat::Srf::RowsFrom {
            let one = |this: &mut Self, e: &BExpr| match e {
                BExpr::SrfCall { func: crate::syscat::Srf::Scalar(_), args } => this.expr(&args[0], cols, env),
                BExpr::SrfCall { func, args } => {
                    let args = args.iter().map(|a| this.expr(a, cols, env)).collect();
                    Node::call(func.name(), args)
                }
                e => this.expr(e, cols, env),
            };
            ex.call = args.iter().skip(1).step_by(2).map(|e| one(self, e)).collect();
            if self.verbose {
                ex.props.push(("Function Call", Prop::Scan(ex.call.clone())));
            }
            return self.take_subs(ex);
        }
        let args: Vec<Node> = args.iter().map(|a| self.expr(a, cols, env)).collect();
        // (the argument of one that returns no set is the call)
        if let [Node::Json(_)] = args.as_slice() {
            ex.call = args.clone();
            if self.verbose {
                ex.props.push(("Table Function Call", Prop::Scan(args)));
            }
            return self.take_subs(ex);
        }
        let call = match (func, args) {
            (crate::syscat::Srf::Scalar(_), mut a) if a.len() == 1 => a.remove(0),
            (crate::syscat::Srf::User, mut a) if a.len() == 1 => a.remove(0),
            (_, args) => Node::call(func.name(), args),
        };
        ex.call = vec![call.clone()];
        if self.verbose {
            ex.props.push(("Function Call", Prop::Scan(vec![call])));
        }
        self.take_subs(ex);
    }

    /// An aggregate call over the Agg node's input
    fn aggregate(&mut self, a: &AggSpec, cols: &[Node], keys: &[Node], env: &Env) -> Node {
        // (that of a partial one below)
        if a.split == Split::Final
            && let [BExpr::Column(c)] = &a.args[..]
            && let Some(Node::Partial(x, _)) = cols.get(*c).map(crate::selfuncs::strip)
        {
            return (**x).clone();
        }
        let n = self.aggregate_call(a, cols, keys, env);
        if a.split == Split::Partial { Node::Partial(Box::new(n), crate::node_agg::state_type(&a.def)) } else { n }
    }

    fn aggregate_call(&mut self, a: &AggSpec, cols: &[Node], keys: &[Node], env: &Env) -> Node {
        let reg = self.reg;
        let same = |x: &AggSpec| x.def == a.def && x.distinct == a.distinct && x.args.len() == a.args.len() && x.order.len() == a.order.len() && x.filter.is_some() == a.filter.is_some();
        let found = reg.aggs.iter().find(|(x, _)| x == a).or_else(|| {
            reg.aggs.iter().find(|(x, _)| same(x) && x.args.iter().zip(&a.args).chain(x.filter.iter().zip(&a.filter)).all(|(p, q)| shape(p).expr == shape(q).expr))
        });
        // (a column that depends on the GROUP BY keys)
        if a.split == Split::Column && let [x @ BExpr::Column(_)] = &a.args[..] {
            return self.expr(x, cols, env);
        }
        // (count(x) of what is never NULL)
        if found.is_none() && a.def.aggfnoid == 2803 {
            let filter = a.filter.as_ref().map(|f| Box::new(self.expr(f, cols, env)));
            return Node::Aggref { aggfnoid: 2803, name: "count".into(), direct: None, args: vec![], order: vec![], distinct: false, filter, declared: vec![], ret: 20 };
        }
        let Some((_, Node::Aggref { aggfnoid, name, direct, order, distinct, declared, ret, args, .. })) = found else {
            // (only the costs are wanted, and nothing is known of the names)
            let id = a.def.aggfnoid;
            let name = pgcat::proc_row(id).map_or(String::new(), |p| p.name.to_string());
            let args = a.args.iter().map(|x| self.expr(x, cols, env)).collect();
            let filter = a.filter.as_ref().map(|f| Box::new(self.expr(f, cols, env)));
            return Node::Aggref { aggfnoid: id, name, direct: None, args, order: vec![], distinct: a.distinct, filter, declared: vec![], ret: a.result_type.oid() };
        };
        // the arguments as the call has them, without the casts to the
        // transition function's types
        let args = a
            .args
            .iter()
            .zip(args)
            .map(|(x, n)| {
                let bare = match (x, n) {
                    (_, Node::RelabelType { .. } | Node::CoerceViaIO { .. } | Node::FuncExpr { .. }) => x,
                    (BExpr::Cast { expr, explicit: false, .. }, _) => expr,
                    (x, _) => x,
                };
                self.expr(bare, cols, env)
            })
            .collect();
        let args: Vec<Node> = args;
        let order = match direct {
            None => a.order.iter().zip(order).map(|(k, o)| (self.expr(&k.expr, cols, env), o.1, o.2)).collect(),
            Some(_) => a.args.iter().zip(order).map(|(x, o)| (self.expr(x, cols, env), o.1, o.2)).collect(),
        };
        // (they are over the GROUP BY columns)
        let direct = direct.as_ref().map(|_| a.direct.iter().map(|d| self.expr(d, keys, env)).collect());
        let filter = a.filter.as_ref().map(|f| Box::new(self.expr(f, cols, env)));
        Node::Aggref { aggfnoid: *aggfnoid, name: name.clone(), direct, args, order, distinct: *distinct, filter, declared: declared.clone(), ret: *ret }
    }

    /// One WindowAgg for each window, over a Sort by its keys
    fn window_agg(&mut self, p: &Plan, input: &Plan, windows: &[WindowClause], funcs: &[WinFunc], there: bool, env: &Env) -> Shown {
        let (mut c, mut cols) = self.child(input, env);
        let ncols = cols.len();
        let rows = node_key(input);
        let base = self.windows;
        self.windows += windows.len();
        if there {
            Self::computed_below(&mut c);
        }
        let mut results: Vec<Node> = vec![Node::Raw("?".into(), DataType::Text); funcs.len()];
        // what the rows are sorted by so far
        let mut have: Vec<(Node, String)> = Vec::new();
        for (wi, w) in windows.iter().enumerate() {
            let own: Vec<Node> = c.output.clone();
            // name_active_windows()
            let name = w.name.clone().unwrap_or_else(|| {
                let taken = |n: &String| windows.iter().any(|x| x.name.as_ref() == Some(n));
                let unnamed = windows[..wi].iter().filter(|x| x.name.is_none()).count();
                (1..).map(|k| format!("w{k}")).filter(|n| !taken(n)).nth(base + unnamed).expect("a free name")
            });
            let keys = |this: &mut Self, own: &[Node]| -> (Vec<(Node, String)>, Vec<(Node, String)>) {
                let part = w.partition.iter().map(|e| (this.expr(e, own, env), String::new())).collect();
                let ord = w.order.iter().map(|k| (this.expr(&k.expr, own, env), sort_options(k.collation, k.desc, k.nulls_first))).collect();
                (part, ord)
            };
            let sorted = !w.partition.is_empty() || !w.order.is_empty();
            let (mut part, mut ord) = keys(self, &own);
            if sorted {
                // (a scan has them in its own output)
                if !(wi == 0 && there && c.is_scan) {
                    part.iter_mut().chain(ord.iter_mut()).for_each(|(n, _)| *n = below(n.clone()));
                }
                let mut ks: Vec<(Node, String)> = Vec::new();
                for k in part.iter().chain(&ord) {
                    if !ks.iter().any(|x| x.0 == k.0) {
                        ks.push(k.clone());
                    }
                }
                let common = ks.iter().zip(&have).take_while(|(a, b)| a == b).count();
                if (wi > 0 || !there) && common < ks.len() {
                    let output = c.output.iter().cloned().map(below).collect();
                    let common = if self.incsort { common } else { 0 };
                    let mut props = vec![("Sort Key", Prop::Keys(ks.clone()))];
                    if common > 0 {
                        props.push(("Presorted Key", Prop::Keys(ks[..common].iter().map(|k| (k.0.clone(), String::new())).collect())));
                    }
                    c = Ex { children: vec![c], output, projects: false, derived: Some((rows, rows)), props, ..Ex::new(if common > 0 { "Incremental Sort" } else { "Sort" }, p) };
                    have = ks;
                } else if wi == 0 {
                    have = ks;
                }
            }
            for (i, f) in funcs.iter().enumerate().filter(|(_, f)| f.winref == wi) {
                results[i] = self.window_func(f, &name, &cols, env);
            }
            // PostgreSQL shows no direction here
            let bare = |v: Vec<(Node, String)>| v.into_iter().map(|(n, _)| (n, String::new())).collect();
            let frame = self.frame(&w.frame, env);
            let last = wi + 1 == windows.len();
            // the values of the functions, as this node has them
            let row = |results: &[Node], own: usize| -> Vec<Node> {
                let of = |i: usize| if funcs[i].winref == own { results[i].clone() } else { below(results[i].clone()) };
                cols[..ncols].iter().cloned().chain((0..funcs.len()).rev().map(of)).collect()
            };
            let run: Vec<Node> = w.run.iter().map(|q| self.expr(q, &row(&results, wi), env)).collect();
            let mut filter: Vec<Node> = Vec::new();
            for q in windows[..wi].iter().filter(|_| last).flat_map(|w| &w.run) {
                filter.push(self.expr(q, &row(&results, wi), env));
            }
            let mut ex = Ex::new("WindowAgg", p);
            ex.props.push(("Window", Prop::Window { name, partition: bare(part), order: bare(ord), frame }));
            if !run.is_empty() {
                ex.props.push(("Run Condition", Prop::Upper(run)));
            }
            ex.filter = filter;
            if !last {
                ex.derived = Some((rows, rows));
            }
            self.take_subs(&mut ex);
            ex.children.push(c);
            ex.output = cols[..ncols].iter().cloned().chain(funcs.iter().enumerate().filter(|(_, f)| f.winref <= wi).map(|(i, f)| if f.winref < wi { below(results[i].clone()) } else { results[i].clone() })).collect();
            c = ex;
        }
        for (f, r) in funcs.iter().zip(results).rev() {
            cols.push(if f.winref + 1 == windows.len() { r } else { below(r) });
        }
        Shown { ex: c, out: cols, pending: None, trimmed: false }
    }

    /// The keys of a sort, as the node below it has computed them
    fn computed_below(c: &mut Ex) {
        if matches!(c.sname, "Sort" | "Incremental Sort") {
            for (_, p) in &mut c.props {
                if let Prop::Keys(ks) = p {
                    ks.iter_mut().for_each(|k| k.0 = below(k.0.clone()));
                }
            }
        }
    }

    fn window_func(&mut self, f: &WinFunc, window: &str, cols: &[Node], env: &Env) -> Node {
        let reg = self.reg;
        let found = reg.wins.iter().find(|(x, _)| x.kind == f.kind && x.args.len() == f.args.len() && x.args.iter().zip(&f.args).all(|(a, b)| shape(a).expr == shape(b).expr));
        let Some((_, Node::WindowFunc { name, args, .. })) = found else { return Node::Raw("?".into(), f.ty.clone()) };
        let mut out = Vec::new();
        for (x, n) in f.args.iter().zip(args) {
            let bare = match (x, n) {
                (_, Node::RelabelType { .. } | Node::CoerceViaIO { .. } | Node::FuncExpr { .. }) => x,
                (BExpr::Cast { expr, explicit: false, .. }, _) => expr,
                (x, _) => x,
            };
            out.push(self.expr(bare, cols, env));
        }
        let filter = f.filter.as_ref().map(|e| Box::new(self.expr(e, cols, env)));
        Node::Over { name: name.clone(), args: out, filter, window: window.to_string(), ty: f.ty.clone() }
    }

    /// get_window_frame_options(), for a frame other than the default
    fn frame(&mut self, f: &WindowFrame, env: &Env) -> Vec<Frag> {
        use crate::ast::{FrameExclude as X, FrameMode as M};
        let mut v = Vec::new();
        let default = f.mode == M::Range && f.start == FrameBoundSpec::UnboundedPreceding && f.end == FrameBoundSpec::CurrentRow && f.exclude == X::NoOthers;
        if default {
            return v;
        }
        v.push(Frag::Text(match f.mode {
            M::Range => "RANGE ",
            M::Rows => "ROWS ",
            M::Groups => "GROUPS ",
        }));
        let between = f.end != FrameBoundSpec::CurrentRow || f.start == FrameBoundSpec::CurrentRow || f.exclude != X::NoOthers;
        if between {
            v.push(Frag::Text("BETWEEN "));
        }
        for (i, b) in [&f.start, &f.end].into_iter().enumerate().take(1 + between as usize) {
            if i == 1 {
                v.push(Frag::Text("AND "));
            }
            match b {
                FrameBoundSpec::UnboundedPreceding => v.push(Frag::Text("UNBOUNDED PRECEDING ")),
                FrameBoundSpec::UnboundedFollowing => v.push(Frag::Text("UNBOUNDED FOLLOWING ")),
                FrameBoundSpec::CurrentRow => v.push(Frag::Text("CURRENT ROW ")),
                FrameBoundSpec::Preceding(e) | FrameBoundSpec::Following(e) => {
                    // the offsets of ROWS and GROUPS are bigint
                    let whole = e;
                    let e = if let BExpr::Cast { expr, .. } = e { &**expr } else { e };
                    v.push(Frag::Expr(match e {
                        BExpr::Const(d) if f.mode == M::Range && let BExpr::Const(c @ Datum::Int8(_)) = crate::optimizer::constant(whole) => {
                            let _ = d;
                            self.const_node(&c, None)
                        }
                        BExpr::Const(d) if f.mode != M::Range && d.as_i64().is_some() => self.const_node(&Datum::Int8(d.as_i64().expect("tested")), None),
                        e => self.expr(e, &[], env),
                    }));
                    v.push(Frag::Text(if matches!(b, FrameBoundSpec::Preceding(_)) { " PRECEDING " } else { " FOLLOWING " }));
                }
            }
        }
        match f.exclude {
            X::CurrentRow => v.push(Frag::Text("EXCLUDE CURRENT ROW ")),
            X::Group => v.push(Frag::Text("EXCLUDE GROUP ")),
            X::Ties => v.push(Frag::Text("EXCLUDE TIES ")),
            X::NoOthers => {}
        }
        v
    }
}

// ----------------------------------------------------------------------
// Output (explain_format.c)
// ----------------------------------------------------------------------

struct Writer {
    format: Format,
    buf: String,
    indent: usize,
    /// JSON and YAML: whether each open group has had an item
    groups: Vec<bool>,
}

impl Writer {
    fn spaces(&mut self) {
        self.buf.extend(std::iter::repeat_n(' ', 2 * self.indent));
    }

    /// ExplainJSONLineEnding() and ExplainYAMLLineStarting()
    fn item(&mut self) {
        let first = !std::mem::replace(self.groups.last_mut().expect("an open group"), true);
        match self.format {
            Format::Json => {
                if !first {
                    self.buf.push(',');
                }
                self.buf.push('\n');
                self.spaces();
            }
            Format::Yaml if !first => {
                self.buf.push('\n');
                self.spaces();
            }
            _ => {}
        }
    }

    fn open(&mut self, kind: &str, label: Option<&str>, labeled: bool) {
        match self.format {
            Format::Text => return,
            Format::Xml => {
                self.spaces();
                self.buf.push_str(&format!("<{}>\n", kind.replace(' ', "-")));
            }
            Format::Json => {
                self.item();
                if let Some(l) = label {
                    self.buf.push_str(&format!("{}: ", json_string(l)));
                }
                self.buf.push(if labeled { '{' } else { '[' });
                self.groups.push(false);
            }
            Format::Yaml => {
                self.item();
                match label {
                    Some(l) => self.buf.push_str(&format!("{l}: ")),
                    None => self.buf.push_str("- "),
                }
                self.groups.push(label.is_some());
            }
        }
        self.indent += 1;
    }

    fn close(&mut self, kind: &str, labeled: bool) {
        match self.format {
            Format::Text => return,
            Format::Xml => {
                self.indent -= 1;
                self.spaces();
                self.buf.push_str(&format!("</{}>\n", kind.replace(' ', "-")));
                return;
            }
            Format::Json => {
                self.indent -= 1;
                self.buf.push('\n');
                self.spaces();
                self.buf.push(if labeled { '}' } else { ']' });
            }
            Format::Yaml => self.indent -= 1,
        }
        self.groups.pop();
    }

    /// ExplainProperty(): `raw` values are numbers and booleans
    fn property(&mut self, label: &str, value: &str, unit: &str, raw: bool) {
        match self.format {
            Format::Text => {
                self.spaces();
                let sep = if unit.is_empty() { "" } else { " " };
                self.buf.push_str(&format!("{label}: {value}{sep}{unit}\n"));
            }
            Format::Xml => {
                self.spaces();
                let tag = label.replace(' ', "-");
                self.buf.push_str(&format!("<{tag}>{}</{tag}>\n", xml_text(value)));
            }
            Format::Json | Format::Yaml => {
                self.item();
                let v = if raw { value.to_string() } else { json_string(value) };
                let l = if self.format == Format::Json { json_string(label) } else { label.to_string() };
                self.buf.push_str(&format!("{l}: {v}"));
            }
        }
    }
    fn text(&mut self, label: &str, value: &str) {
        self.property(label, value, "", false);
    }
    fn raw(&mut self, label: &str, value: &str) {
        self.property(label, value, "", true);
    }

    /// ExplainPropertyListNested()
    fn nested_list(&mut self, items: &[String]) {
        self.item();
        let v: Vec<String> = items.iter().map(|i| json_string(i)).collect();
        let open = if self.format == Format::Yaml { "- [" } else { "[" };
        self.buf.push_str(&format!("{open}{}]", v.join(", ")));
    }

    fn list(&mut self, label: &str, items: &[String]) {
        match self.format {
            Format::Text => self.text(label, &items.join(", ")),
            Format::Xml => {
                let tag = label.replace(' ', "-");
                self.spaces();
                self.buf.push_str(&format!("<{tag}>\n"));
                for i in items {
                    self.spaces();
                    self.buf.push_str(&format!("  <Item>{}</Item>\n", xml_text(i)));
                }
                self.spaces();
                self.buf.push_str(&format!("</{tag}>\n"));
            }
            Format::Json => {
                self.item();
                let v: Vec<String> = items.iter().map(|i| json_string(i)).collect();
                self.buf.push_str(&format!("{}: [{}]", json_string(label), v.join(", ")));
            }
            Format::Yaml => {
                self.item();
                self.buf.push_str(&format!("{label}: "));
                for i in items {
                    self.buf.push('\n');
                    self.spaces();
                    self.buf.push_str(&format!("  - {}", json_string(i)));
                }
            }
        }
    }
}

fn json_string(s: &str) -> String {
    let mut b = String::new();
    crate::adt::json::escape_json(&mut b, s);
    b
}

/// escape_xml()
fn xml_text(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('\r', "&#x0d;")
}

struct Printer<'a> {
    w: Writer,
    o: Options,
    vars: &'a [(String, String)],
    several: bool,
    enable: crate::optimizer::Enable,
    instr: Option<&'a Instrumentation>,
}

impl Printer<'_> {
    /// ExplainTargetRel()
    fn target(&mut self, t: &Target) {
        if self.o.format == Format::Text {
            self.w.buf.push_str(" on");
            if let Some(n) = &t.name {
                let schema = t.schema.as_ref().map(|s| format!("{}.", quote_identifier(s))).unwrap_or_default();
                self.w.buf.push_str(&format!(" {schema}{}", quote_identifier(n)));
            }
            if t.name.as_ref() != Some(&t.alias) {
                self.w.buf.push_str(&format!(" {}", quote_identifier(&t.alias)));
            }
            return;
        }
        if let (Some(tag), Some(n)) = (t.tag, &t.name) {
            self.w.text(tag, n);
        }
        if let Some(s) = &t.schema {
            self.w.text("Schema", s);
        }
        self.w.text("Alias", &t.alias);
    }

    fn expr(&self, n: &Node, qualify: bool) -> String {
        crate::ruleutils::deparse_for_explain(n, self.vars, qualify)
    }

    /// Conditions as one expression (make_ands_explicit)
    fn quals(&self, q: &[Node], qualify: bool) -> String {
        match q {
            [one] => self.expr(one, qualify),
            many => self.expr(&Node::BoolExpr { op: BoolOp::And, args: many.to_vec() }, qualify),
        }
    }

    fn keys(&self, ks: &[(Node, String)]) -> Vec<String> {
        ks.iter().map(|(n, o)| format!("{}{o}", self.expr(n, self.several || self.o.verbose))).collect()
    }

    /// What each worker has counted of a node
    fn worker_counts(&self, key: usize) -> Vec<(u32, Instr)> {
        let mut all = self.instr.and_then(|i| i.workers.borrow().get(&key).cloned()).unwrap_or_default();
        all.sort_by_key(|w| w.0);
        all
    }

    /// What the node did: loops, rows a loop, times, rows filtered out
    fn counts(&self, ex: &Ex) -> Option<(f64, f64, Duration, Duration, f64)> {
        let m = self.instr?.nodes.borrow();
        let get = |k: usize| m.get(&k).copied().unwrap_or_default();
        if let Some((rows, loops)) = ex.derived {
            if rows == 0 {
                // an Append below a UNION
                let (a, b) = (get(ex.removed[0].0), get(ex.removed[0].1));
                return (a.loops > 0).then(|| (a.loops as f64, (a.rows + b.rows) as f64 / a.loops as f64, a.startup, a.total + b.total, 0.0));
            }
            let r = get(rows);
            let n = if rows == loops { r.loops } else { get(loops).rows };
            if n == 0 || r.loops == 0 {
                return None;
            }
            let per = if rows == loops { r.rows as f64 / n as f64 } else { r.rows as f64 };
            return Some((n as f64, per, r.total, r.total, 0.0));
        }
        let i = get(ex.key);
        if i.loops == 0 {
            return None;
        }
        let mut removed: u64 = ex.removed.iter().map(|(a, b)| get(*a).rows.saturating_sub(get(*b).rows)).sum();
        removed += i.fetched.saturating_sub(i.rows);
        let n = i.loops as f64;
        Some((n, i.rows as f64 / n, i.startup / i.loops as u32, i.total / i.loops as u32, removed as f64 / n))
    }

    /// ExplainNode()
    fn node(&mut self, ex: &Ex, relationship: Option<&str>, name: Option<&str>) {
        let text = self.o.format == Format::Text;
        let saved = self.w.indent;
        self.w.open("Plan", if relationship.is_some() { None } else { Some("Plan") }, true);
        if text {
            if let Some(n) = name {
                self.w.spaces();
                self.w.buf.push_str(&format!("{n}\n"));
                self.w.indent += 1;
            }
            if self.w.indent > 0 {
                self.w.spaces();
                self.w.buf.push_str("->  ");
                self.w.indent += 2;
            }
            if ex.parallel > 0 {
                self.w.buf.push_str("Parallel ");
            }
            self.w.buf.push_str(&ex.pname);
            self.w.indent += 1;
        } else {
            self.w.text("Node Type", ex.sname);
            if let Some(s) = ex.strategy {
                self.w.text("Strategy", s);
            }
            if ex.sname == "Aggregate" {
                self.w.text("Partial Mode", match ex.split {
                    Split::Partial => "Partial",
                    Split::Final => "Finalize",
                    _ => "Simple",
                });
            }
            if let Some(o) = ex.operation {
                self.w.text("Operation", o);
            }
            if let Some(r) = relationship {
                self.w.text("Parent Relationship", r);
            }
            if let Some(n) = name {
                self.w.text("Subplan Name", n);
            }
            self.w.raw("Parallel Aware", if ex.parallel > 0 { "true" } else { "false" });
            self.w.raw("Async Capable", "false");
        }
        if let Some(i) = &ex.index {
            let bitmap = ex.sname == "Bitmap Index Scan";
            if text {
                self.w.buf.push_str(&format!("{} {} {}", if ex.backward { " Backward" } else { "" }, if bitmap { "on" } else { "using" }, quote_identifier(i)));
            } else {
                if !bitmap {
                    self.w.text("Scan Direction", if ex.backward { "Backward" } else { "Forward" });
                }
                self.w.text("Index Name", i);
            }
        }
        if let Some(t) = &ex.target {
            self.target(t);
        }
        if let (Some(j), false) = (ex.join, text) {
            self.w.text("Join Type", j);
        }
        if let Some(c) = ex.command {
            if text { self.w.buf.push_str(&format!(" {c}")) } else { self.w.text("Command", c) }
        }
        if self.o.costs {
            let c = ex.cost;
            if text {
                self.w.buf.push_str(&format!("  (cost={:.2}..{:.2} rows={:.0} width={})", c.startup, c.total, c.rows, c.width));
            } else {
                self.w.raw("Startup Cost", &format!("{:.2}", c.startup));
                self.w.raw("Total Cost", &format!("{:.2}", c.total));
                self.w.raw("Plan Rows", &format!("{:.0}", c.rows));
                self.w.raw("Plan Width", &c.width.to_string());
            }
        }
        let counts = self.counts(ex);
        if self.o.analyze {
            let ms = |d: Duration| format!("{:.3}", d.as_secs_f64() * 1000.0);
            match (counts, text) {
                (Some((loops, rows, startup, total, _)), true) => {
                    let time = if self.o.timing { format!("time={}..{} ", ms(startup), ms(total)) } else { String::new() };
                    self.w.buf.push_str(&format!(" (actual {time}rows={rows:.2} loops={loops:.0})"));
                }
                (None, true) => self.w.buf.push_str(" (never executed)"),
                (c, false) => {
                    let (loops, rows, startup, total, _) = c.unwrap_or_default();
                    if self.o.timing {
                        self.w.raw("Actual Startup Time", &ms(startup));
                        self.w.raw("Actual Total Time", &ms(total));
                    }
                    self.w.raw("Actual Rows", &if c.is_some() { format!("{rows:.2}") } else { "0".into() });
                    self.w.raw("Actual Loops", &format!("{loops:.0}"));
                }
            }
        }
        if text { self.w.buf.push('\n') }
        let on = &self.enable;
        let disabled = match ex.sname {
            "Seq Scan" => !on.seqscan,
            "Index Scan" | "Index Only Scan" => !on.indexscan,
            "Bitmap Heap Scan" => !on.bitmapscan,
            "Nested Loop" => !on.nestloop,
            "Hash Join" => !on.hashjoin,
            "Merge Join" => !on.mergejoin,
            "Sort" => !on.sort,
            "Gather Merge" => !on.gathermerge,
            _ => false,
        };
        if !text || disabled {
            self.w.raw("Disabled", if disabled { "true" } else { "false" });
        }
        let upper = self.several || self.o.verbose;
        if self.o.verbose && !ex.no_output && !matches!(ex.sname, "Append" | "Merge Append") && !ex.output.is_empty() {
            let items: Vec<String> = match &ex.seen {
                Some(s) => s.iter().filter_map(|i| ex.output.get(*i)).map(|n| self.expr(n, self.several)).collect(),
                None => ex.output.iter().map(|n| self.expr(n, self.several)).collect(),
            };
            if !items.is_empty() {
                self.w.list("Output", &items);
            }
        }
        let removed = counts.map(|c| c.4).unwrap_or(0.0);
        let say_removed = |p: &mut Self, what: &str| {
            if p.o.analyze && (removed > 0.0 || !text) {
                p.w.raw(&format!("Rows Removed by {what}"), &format!("{removed:.0}"));
            }
        };
        for (label, prop) in &ex.props {
            match prop {
                Prop::Scan(q) | Prop::Upper(q) if q.is_empty() => {}
                Prop::Scan(q) => {
                    let s = self.quals(q, self.o.verbose);
                    self.w.text(label, &s);
                    // (with a filter too, it is not known which removed them)
                    if *label == "Recheck Cond" && ex.filter.is_empty() {
                        say_removed(self, "Index Recheck");
                    }
                }
                Prop::Upper(q) => {
                    let s = self.quals(q, upper);
                    self.w.text(label, &s);
                }
                Prop::Keys(ks) => {
                    let ks = self.keys(ks);
                    self.w.list(label, &ks);
                }
                // show_grouping_sets()
                Prop::Sets(sets) => {
                    self.w.open("Grouping Sets", Some("Grouping Sets"), false);
                    for run in sets.chunk_by(|a, b| a.0 == b.0) {
                        self.w.open("Grouping Set", None, true);
                        let all = if run[0].0 == "Hash Key" { "Hash Keys" } else { "Group Keys" };
                        self.w.open(all, Some(all), false);
                        for (what, keys) in run {
                            let keys: Vec<String> = keys.iter().map(|k| self.expr(k, upper)).collect();
                            match self.o.format {
                                Format::Text if keys.is_empty() => self.w.text(what, "()"),
                                Format::Json | Format::Yaml => self.w.nested_list(&keys),
                                _ => self.w.list(what, &keys),
                            }
                        }
                        self.w.close(all, false);
                        self.w.close("Grouping Set", true);
                    }
                    self.w.close("Grouping Sets", false);
                }
                Prop::Text(s) if *label == "Workers Planned" => {
                    self.w.raw(label, s);
                    if self.o.analyze {
                        let n = self.instr.and_then(|i| i.nodes.borrow().get(&ex.key).map(|i| i.hash[0])).unwrap_or(0);
                        self.w.raw("Workers Launched", &n.to_string());
                    }
                    if !text && !ex.props.iter().any(|p| p.0 == "Single Copy") {
                        self.w.raw("Single Copy", "false");
                    }
                }
                Prop::Text(s) if *label == "Single Copy" => self.w.raw(label, s),
                Prop::Text(s) => self.w.text(label, s),
                Prop::Number(n) => self.w.raw(label, &n.to_string()),
                Prop::List(l) => self.w.list(label, l),
                Prop::Targets(what, l) => {
                    let text = self.o.format == Format::Text;
                    self.w.open("Target Tables", Some("Target Tables"), false);
                    for t in l {
                        self.w.open("Target Table", None, true);
                        if text {
                            let pad = "  ".repeat(self.w.indent);
                            self.w.buf.push_str(&format!("{pad}{what}"));
                        }
                        self.target(t);
                        if text {
                            self.w.buf.push('\n');
                        }
                        self.w.close("Target Table", true);
                    }
                    self.w.close("Target Tables", false);
                }
                Prop::Window { name, partition, order, frame } => {
                    let mut parts = Vec::new();
                    if !partition.is_empty() {
                        parts.push(format!("PARTITION BY {}", self.keys(partition).join(", ")));
                    }
                    if !order.is_empty() {
                        parts.push(format!("ORDER BY {}", self.keys(order).join(", ")));
                    }
                    if !frame.is_empty() {
                        let f: String = frame
                            .iter()
                            .map(|x| match x {
                                Frag::Text(t) => t.to_string(),
                                Frag::Expr(n) => self.expr(n, upper),
                            })
                            .collect();
                        parts.push(f.trim_end().to_string());
                    }
                    let s = format!("{} AS ({})", quote_identifier(name), parts.join(" "));
                    self.w.text(label, &s);
                }
            }
        }
        // show_sort_info(), show_incremental_sort_info()
        if self.o.analyze && matches!(ex.sname, "Sort" | "Incremental Sort") {
            let sort = self.instr.and_then(|i| i.nodes.borrow().get(&ex.key).map(|i| i.sort)).unwrap_or_default();
            if ex.sname == "Sort" && sort[0].groups > 0 {
                let (method, disk) = (sort[0].names().join(", "), sort[0].disk_peak > 0);
                let (used, space) = if disk { (sort[0].disk_peak, "Disk") } else { (sort[0].peak, "Memory") };
                if text {
                    self.w.spaces();
                    self.w.buf.push_str(&format!("Sort Method: {method}  {space}: {used}kB\n"));
                } else {
                    self.w.text("Sort Method", &method);
                    self.w.raw("Sort Space Used", &used.to_string());
                    self.w.text("Sort Space Type", space);
                }
            }
            if ex.sname == "Sort" {
                for (n, i) in self.worker_counts(ex.key).into_iter().filter(|w| text && w.1.sort[0].groups > 0) {
                    let i = i.sort[0];
                    let (used, space) = if i.disk_peak > 0 { (i.disk_peak, "Disk") } else { (i.peak, "Memory") };
                    self.w.spaces();
                    self.w.buf.push_str(&format!("Worker {n}:  Sort Method: {}  {space}: {used}kB\n", i.names().join(", ")));
                }
            } else if ex.sname == "Incremental Sort" {
                for (i, label) in sort.iter().zip(["Full-sort", "Pre-sorted"]).filter(|i| i.0.groups > 0) {
                    let names = i.names();
                    let spaces = [("Memory", i.total, i.peak), ("Disk", i.disk, i.disk_peak)].into_iter().filter(|s| s.2 > 0);
                    if text {
                        self.w.spaces();
                        let s = if names.len() > 1 { "s" } else { "" };
                        self.w.buf.push_str(&format!("{label} Groups: {}  Sort Method{s}: {}", i.groups, names.join(", ")));
                        for (space, total, peak) in spaces {
                            self.w.buf.push_str(&format!("  Average {space}: {}kB  Peak {space}: {peak}kB", total / i.groups));
                        }
                        self.w.buf.push('\n');
                        continue;
                    }
                    let name = format!("{label} Groups");
                    self.w.open("Incremental Sort Groups", Some(&name), true);
                    self.w.raw("Group Count", &i.groups.to_string());
                    self.w.list("Sort Methods Used", &names);
                    for (space, total, peak) in spaces {
                        self.w.open("Sort Space", Some(&format!("Sort Space {space}")), true);
                        self.w.raw("Average Sort Space Used", &(total / i.groups).to_string());
                        self.w.raw("Peak Sort Space Used", &peak.to_string());
                        self.w.close("Sort Space", true);
                    }
                    self.w.close("Incremental Sort Groups", true);
                }
            }
        }
        // show_hash_info()
        if self.o.analyze && ex.sname == "Hash" {
            let [batches, bytes, buckets] = self.instr.and_then(|i| i.nodes.borrow().get(&ex.table_key).map(|i| i.hash)).unwrap_or_default();
            let ((b, n), kb) = (ex.table_size, bytes.div_ceil(1024));
            if batches > 0 && text {
                self.w.spaces();
                let same = buckets == b as u64 && batches == n as u64;
                let (b, n) = if same { (String::new(), String::new()) } else { (format!(" (originally {b})"), format!(" (originally {n})")) };
                self.w.buf.push_str(&format!("Buckets: {buckets}{b}  Batches: {batches}{n}  Memory Usage: {kb}kB\n"));
            } else if batches > 0 {
                for (name, v) in [("Hash Buckets", buckets), ("Original Hash Buckets", b as u64), ("Hash Batches", batches), ("Original Hash Batches", n as u64), ("Peak Memory Usage", kb)] {
                    self.w.raw(name, &v.to_string());
                }
            }
        }
        // show_memoize_info()
        if ex.sname == "Memoize" {
            let keys: Vec<String> = ex.cached.iter().map(|n| self.expr(n, upper)).collect();
            self.w.text("Cache Key", &keys.join(", "));
            self.w.text("Cache Mode", if ex.binary { "binary" } else { "logical" });
            let m = &ex.memo;
            if self.o.costs && text {
                self.w.spaces();
                self.w.buf.push_str(&format!("Estimates: capacity={:.0} distinct keys={:.0} lookups={:.0} hit percent={:.2}%\n", m.capacity, m.distinct, ex.lookups, m.hit * 100.0));
            } else if self.o.costs {
                self.w.raw("Estimated Capacity", &format!("{:.0}", m.capacity));
                self.w.raw("Estimated Distinct Lookup Keys", &format!("{:.0}", m.distinct));
                self.w.raw("Estimated Lookups", &format!("{:.0}", ex.lookups));
                self.w.raw("Estimated Hit Percent", &format!("{:.2}", m.hit * 100.0));
            }
            let [hits, misses, evictions, overflows, bytes] = self.instr.and_then(|i| i.nodes.borrow().get(&ex.key).map(|i| i.cache)).unwrap_or_default();
            if self.o.analyze && misses > 0 {
                let kb = bytes.div_ceil(1024);
                if text {
                    self.w.spaces();
                    self.w.buf.push_str(&format!("Hits: {hits}  Misses: {misses}  Evictions: {evictions}  Overflows: {overflows}  Memory Usage: {kb}kB\n"));
                } else {
                    for (name, n) in [("Cache Hits", hits), ("Cache Misses", misses), ("Cache Evictions", evictions), ("Cache Overflows", overflows), ("Peak Memory Usage", kb)] {
                        self.w.raw(name, &n.to_string());
                    }
                }
            }
        }
        if !ex.filter.is_empty() {
            let s = self.quals(&ex.filter, if ex.is_scan { self.o.verbose || ex.pname == "Subquery Scan" } else { upper });
            self.w.text("Filter", &s);
        }
        // show_hashagg_info()
        let mut hashed: Vec<(&str, String, &str)> = Vec::new();
        if let Some(n) = ex.partitions.filter(|n| self.o.costs && (*n > 0 || !text)) {
            hashed.push(("Planned Partitions", n.to_string(), ""));
        }
        let [batches, bytes, disk] = self.instr.filter(|_| self.o.analyze && matches!(ex.strategy, Some("Hashed" | "Mixed"))).and_then(|i| i.nodes.borrow().get(&ex.key).map(|i| i.hash)).unwrap_or_default();
        if batches > 0 {
            hashed.push((if text { "Batches" } else { "HashAgg Batches" }, batches.to_string(), ""));
            hashed.push((if text { "Memory Usage" } else { "Peak Memory Usage" }, bytes.div_ceil(1024).to_string(), "kB"));
            if batches > 1 || !text {
                hashed.push(("Disk Usage", disk.to_string(), "kB"));
            }
        }
        if text && !hashed.is_empty() {
            self.w.spaces();
            let all: Vec<String> = hashed.iter().map(|(n, v, unit)| format!("{n}: {v}{unit}")).collect();
            self.w.buf.push_str(&format!("{}\n", all.join("  ")));
        }
        if text && self.o.analyze && matches!(ex.strategy, Some("Hashed" | "Mixed")) {
            for (n, i) in self.worker_counts(ex.key).into_iter().filter(|w| w.1.hash[0] > 0) {
                let [batches, bytes, disk] = i.hash;
                self.w.spaces();
                let more = if batches > 1 { format!("  Disk Usage: {disk}kB") } else { String::new() };
                self.w.buf.push_str(&format!("Worker {n}:  Batches: {batches}  Memory Usage: {}kB{more}\n", bytes.div_ceil(1024)));
            }
        }
        if !text {
            hashed.iter().for_each(|(n, v, _)| self.w.raw(n, v));
        }
        if !ex.filter.is_empty() {
            say_removed(self, "Filter");
        }
        if self.o.analyze && ex.index.is_some() && ex.scan_key != 0 {
            let i = self.instr.and_then(|i| i.nodes.borrow().get(&ex.scan_key).copied()).unwrap_or_default();
            if ex.sname == "Index Only Scan" {
                self.w.raw("Heap Fetches", &(i.heap / i.loops.max(1)).to_string());
            }
            // show_indexsearches_info()
            self.w.raw("Index Searches", &i.searches.to_string());
        }
        // ExplainMissingMembers()
        let parts = matches!(ex.sname, "Append" | "Merge Append");
        if parts && !text && !ex.props.iter().any(|p| p.0 == "Subplans Removed") {
            self.w.raw("Subplans Removed", "0");
        }
        if !ex.before.is_empty() || !ex.children.is_empty() || !ex.after.is_empty() {
            self.w.open("Plans", Some("Plans"), false);
            for (rel, name, x) in &ex.before {
                self.node(x, Some(rel), Some(name));
            }
            for (i, x) in ex.children.iter().enumerate() {
                let rel = match i {
                    _ if ex.members || parts || matches!(ex.sname, "BitmapAnd" | "BitmapOr") => "Member",
                    _ if ex.sname == "Subquery Scan" => "Subquery",
                    0 => "Outer",
                    _ => "Inner",
                };
                self.node(x, Some(rel), None);
            }
            for (rel, name, x) in &ex.after {
                self.node(x, Some(rel), Some(name));
            }
            self.w.close("Plans", false);
        }
        self.w.close("Plan", true);
        if text {
            self.w.indent = saved;
        }
    }
}

/// The target of INSERT, UPDATE or DELETE
pub struct Modify {
    pub operation: &'static str,
    pub table: String,
    pub alias: String,
    /// has it partitions or tables that inherit from it?
    pub family: bool,
    /// does it set anything to more than another column?
    pub computed: bool,
    pub conflict: Option<Conflict>,
    /// the columns that its rows have besides those of the query: the ones
    /// that UPDATE sets, or that INSERT does not name
    pub extra: Vec<DataType>,
    /// what UPDATE computes, over the columns of its table
    pub sets: Vec<BExpr>,
    /// the types of the columns that get the values of `sets`, or of the
    /// query of INSERT
    pub into: Vec<DataType>,
    pub returning: bool,
}

/// ON CONFLICT, as show_modifytable_info() prints it
pub struct Conflict {
    pub resolution: &'static str,
    pub arbiters: Vec<String>,
    /// DO UPDATE and DO SELECT: the target's columns, and the condition
    /// over them and those of `excluded`
    pub columns: Option<Vec<(String, DataType)>>,
    pub filter: Option<BExpr>,
}

pub struct Statement<'a> {
    pub query: &'a Query,
    pub modify: Option<Modify>,
    /// the data-modifying WITH queries, by name
    pub ctes: &'a [(String, Query, Modify)],
    pub params: &'a [Datum],
    pub param_types: &'a [Option<DataType>],
    pub planning: Duration,
    /// ANALYZE: the counts and the time it took
    pub run: Option<(&'a Instrumentation, Duration)>,
    pub settings: &'a crate::optimizer::Settings,
    /// what the statements did that change something, and the triggers
    pub seen: &'a [Seen],
    pub triggers: &'a [crate::observe::Fired],
}

/// What a plan of a query's FROM list would cost, and what is known of its
/// columns
pub fn estimate(cat: &Catalog, s: &crate::optimizer::Settings, p: &Plan, width: usize) -> (crate::costsize::Cost, Vec<(crate::selfuncs::ColInfo, DataType)>) {
    let (ex, cols) = estimated(cat, s, p, width);
        (ex.cost, cols)
}

/// Does the right side of an INTERSECT have fewer groups than the left one?
pub fn set_op_swaps(cat: &Catalog, s: &crate::optimizer::Settings, p: &Plan) -> bool {
    estimated(cat, s, p, 0).0.swap
}

fn estimated(cat: &Catalog, s: &crate::optimizer::Settings, p: &Plan, width: usize) -> (Ex, Vec<(crate::selfuncs::ColInfo, DataType)>) {
    let reg = Registry::default();
    let mut e = Explainer::new(cat, &reg, &[], &[], false);
    e.estimating = true;
    e.incsort = s.enable.incsort;
    e.number(p);
    e.name_relations(p);
    let q = Query { plan: p.clone(), columns: vec![] };
    // (what a query around it has for the outer references)
    let mut top = e.query(&q, &vec![]);
    top.ex.output = top.out;
    let mut c = cost::Coster::new(cat, s);
    c.node(&mut top.ex, None, 0.0);
    let cols = top.ex.output.iter().take(width).map(|n| (c.column_info(n), DataType::from_oid(expr_type(n)).unwrap_or(DataType::Text))).collect();
    (top.ex, cols)
}

/// ExplainOnePlan(): the rows of the result
pub fn explain(cat: &Catalog, reg: &Registry, o: Options, st: &Statement) -> Vec<String> {
    let mut e = Explainer::new(cat, reg, st.params, st.param_types, o.verbose);
    e.incsort = st.settings.enable.incsort;
    // the WITH queries are planned first, but come later in the range table
    let mut subqueries = Vec::new();
    for (_, q, _) in st.ctes {
        e.number(&q.plan);
        subqueries.push(std::mem::take(&mut e.planned));
    }
    // (the original's range table comes first)
    e.of_rules = true;
    e.name_relations(&st.query.plan);
    e.of_rules = false;
    let target = st.modify.as_ref().map(|m| e.target(m, st.query));
    e.number(&st.query.plan);
    e.name_relations(&st.query.plan);
    let own = std::mem::take(&mut e.planned);
    let mut targets = Vec::new();
    for ((_, q, m), sub) in st.ctes.iter().zip(&subqueries) {
        sub.iter().for_each(|q| e.name_relations(&q.plan));
        targets.push(e.target(m, q));
        e.name_relations(&q.plan);
    }
    for q in own {
        e.name_relations(&q.plan);
    }
    let mut top = e.query(st.query, &vec![]);
    top.ex.output = top.out;
    let mut ex = top.ex;
    // (the counts of the ModifyTable nodes)
    let ran = |name: Option<&str>, q: &Query| {
        let s = st.seen.iter().find(|s| s.name.as_deref() == name)?;
        st.run.iter().for_each(|r| r.0.add(modify_key(&q.plan), Instr { loops: 1, rows: s.returned, startup: s.took, total: s.took, ..Default::default() }));
        Some(s)
    };
    if let (Some(m), Some(target)) = (&st.modify, target) {
        ex = e.modify(m, target, ex, st.query, ran(None, st.query), o.format == Format::Text);
    }
    let mut before = Vec::new();
    for ((name, q, m), target) in st.ctes.iter().zip(targets) {
        let mut s = e.query(q, &vec![]);
        s.ex.output = s.out;
        before.push(("InitPlan", format!("CTE {name}"), e.modify(m, target, s.ex, q, ran(Some(name), q), o.format == Format::Text)));
    }
    ex.before.splice(0..0, before);
    if o.costs {
        cost::Coster::new(cat, st.settings).node(&mut ex, None, 0.0);
    }
    if o.verbose {
        ex.show_columns(None, false, false);
    }
    let several = e.rtable > 1;
    let w = Writer { format: o.format, buf: String::new(), indent: 0, groups: vec![false] };
    let mut p = Printer { w, o, vars: &e.vars, several, enable: st.settings.enable, instr: st.run.map(|r| r.0) };
    match o.format {
        Format::Text => {}
        Format::Json => {
            p.w.buf.push('[');
            p.w.indent = 1;
        }
        Format::Xml => {
            p.w.buf.push_str("<explain xmlns=\"http://www.postgresql.org/2009/explain\">\n");
            p.w.indent = 1;
        }
        Format::Yaml => {}
    }
    p.w.open("Query", None, true);
    p.node(&ex, None, None);
    let ms = |d: Duration| format!("{:.3}", d.as_secs_f64() * 1000.0);
    if o.summary {
        p.w.property("Planning Time", &ms(st.planning), "ms", true);
    }
    if let Some((_, took)) = st.run {
        // ExplainPrintTriggers()
        p.w.open("Triggers", Some("Triggers"), false);
        let several = !st.ctes.is_empty() || st.triggers.iter().any(|t| st.modify.as_ref().is_none_or(|m| crate::names::bare(&m.table) != t.rel)) || st.modify.as_ref().is_some_and(|m| m.family || cat.tables.get(&m.table).is_some_and(|t| t.partitioned()));
        let mut triggers: Vec<(usize, &crate::observe::Fired)> = st.triggers.iter().map(|t| (st.triggers.iter().position(|x| x.rel == t.rel).unwrap_or(0), t)).collect();
        triggers.sort_by(|a, b| (a.0, &a.1.name).cmp(&(b.0, &b.1.name)));
        for (_, t) in triggers {
            p.w.open("Trigger", None, true);
            if o.format == Format::Text {
                let name = if o.verbose || t.constraint.is_none() { format!(" {}", t.name) } else { String::new() };
                let constraint = t.constraint.as_ref().map_or(String::new(), |c| format!(" for constraint {c}"));
                let on = if several { format!(" on {}", t.rel) } else { String::new() };
                let time = if o.timing { format!("time={} ", ms(t.took)) } else { String::new() };
                p.w.buf.push_str(&format!("Trigger{name}{constraint}{on}: {time}calls={}\n", t.calls));
            } else {
                p.w.text("Trigger Name", &t.name);
                t.constraint.iter().for_each(|c| p.w.text("Constraint Name", c));
                p.w.text("Relation", &t.rel);
                if o.timing {
                    p.w.property("Time", &ms(t.took), "ms", true);
                }
                p.w.raw("Calls", &t.calls.to_string());
            }
            p.w.close("Trigger", true);
        }
        p.w.close("Triggers", false);
        if o.summary {
            p.w.property("Execution Time", &ms(took), "ms", true);
        }
    }
    p.w.close("Query", true);
    let buf = match o.format {
        Format::Text => return p.w.buf.lines().map(String::from).collect(),
        Format::Json => format!("{}\n]", p.w.buf),
        Format::Xml => format!("{}</explain>", p.w.buf),
        Format::Yaml => p.w.buf,
    };
    vec![buf]
}
