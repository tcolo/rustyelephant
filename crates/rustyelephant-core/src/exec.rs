//! Executor: evaluates plans (src/backend/executor/node*.c) and expressions
//! (execExprInterp.c). Rows are pushed: a node calls its consumer's sink for
//! each row it produces, and the sink's answer says whether it wants more.
//! So LIMIT, EXISTS and scalar subqueries read only as much as they need,
//! and only nodes that must (Sort, WindowAgg, the inner side of a join, ...)
//! hold their input in memory.
//!
//! Portions Copyright (c) 1996-2026, PostgreSQL Global Development Group
//! Portions Copyright (c) 1994, Regents of the University of California

use crate::analyze::{SessionInfo, is_correlated};
use crate::ast::{SetOp, WaitPolicy};
use crate::catalog::{Catalog, Row};
use crate::error::{PgError, PgResult, code};
use crate::hashing::{self, Map, Set};
use crate::explain::{Instr, Instrumentation, SortInfo, node_key};
use crate::spill::{Narrow, RowFile, RowReader, RowSort, SortColumn, Store, StoreReader, sorted_len, tuple_len};
use crate::pg_err;
use crate::plan::*;
use crate::storage::{KeyRange, RowLock, Storage, Txn};
use crate::types::{DataType, Datum, cast_datum, compare_datums};
use std::borrow::Cow;
use std::cell::RefCell;
use std::cmp::Ordering;
use std::collections::{BTreeMap, HashMap};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed};
use std::sync::{Arc, Condvar, Mutex};

/// Where scans get their rows: the storage engine under a transaction snapshot.
pub trait RowSource {
    fn scan(&self, table: &str) -> PgResult<Vec<Row>>;
    /// the first rows of a table, and where to go on with `scan_after`
    fn scan_first(&self, table: &str, _n: usize, _keep: Option<&[bool]>) -> PgResult<(Vec<Row>, Option<Vec<Datum>>)> {
        Ok((self.scan(table)?, None))
    }
    fn scan_after(&self, _table: &str, _key: Vec<Datum>) -> PgResult<Vec<Row>> {
        Ok(vec![])
    }
    /// rows found through an index (primary key or secondary) whose key
    /// falls in the range, in index order
    /// some of the rows after `key`, and the key to go on from
    fn scan_next(&self, table: &str, key: Vec<Datum>, _n: usize, _keep: Option<&[bool]>) -> PgResult<(Vec<Row>, Option<Vec<Datum>>)> {
        Ok((self.scan_after(table, key)?, None))
    }
    /// (of the columns `keep`, if given; others can be NULL)
    fn index_scan(&self, table: &str, index: &str, range: &KeyRange, keep: Option<&[bool]>) -> PgResult<Vec<Row>>;
    /// the rows of several ranges, each once: by a secondary index in the
    /// table's order (a bitmap scan)
    fn index_scan_all(&self, table: &str, index: &str, ranges: &[KeyRange], keep: Option<&[bool]>) -> PgResult<Vec<Row>> {
        let mut out = Vec::new();
        for r in ranges {
            out.extend(self.index_scan(table, index, r, keep)?);
        }
        Ok(out)
    }
    /// the rows that a bitmap has, in the table's order, and how many each of
    /// its indexes has found
    fn bitmap(&self, table: &str, _b: &Found, _keep: Option<&[bool]>) -> PgResult<(Vec<Row>, Vec<u64>)> {
        // (the plan checks the conditions once more)
        Ok((self.scan(table)?, vec![]))
    }
    /// some of the rows of a range in the order of the index, or from its
    /// end, and the range that is left
    fn index_some(&self, table: &str, index: &str, range: &KeyRange, back: bool, _n: usize, keep: Option<&[bool]>) -> PgResult<(Vec<Row>, Option<KeyRange>)> {
        let mut rows = self.index_scan(table, index, range, keep)?;
        if back {
            rows.reverse();
        }
        Ok((rows, None))
    }
    /// the same from the entries of the index: the columns that are not in it
    /// are NULL. Also says if the rows were read in the table all the same
    fn index_only(&self, table: &str, index: &str, range: &KeyRange, back: bool, n: usize) -> PgResult<(Vec<Row>, Option<KeyRange>, bool)> {
        self.index_some(table, index, range, back, n, None).map(|(r, k)| (r, k, true))
    }
    /// a statement of a volatile function starts and ends (see
    /// Storage::enter_statement)
    fn enter(&self) -> Option<crate::storage::Caller> {
        None
    }
    fn leave(&self, _c: crate::storage::Caller) {}
    /// for a scan that several threads share: the key where a piece of a
    /// range ends that has about so many pages
    fn piece(&self, _table: &str, _index: Option<&str>, _range: &KeyRange, _back: bool, _leaves: usize) -> PgResult<Option<Vec<Datum>>> {
        Ok(None)
    }
    /// the rows of a part of a table, and the key to go on after
    fn scan_piece(&self, table: &str, _range: &KeyRange, n: usize, keep: Option<&[bool]>) -> PgResult<(Vec<Row>, Option<Vec<Datum>>)> {
        self.scan_first(table, n, keep)
    }
    /// what a bitmap has, in the table's order, and how many each of its
    /// indexes has found; and the rows with these keys
    fn bitmap_keys(&self, _table: &str, _b: &Found) -> PgResult<(Vec<Vec<Datum>>, Vec<u64>)> {
        Ok((vec![], vec![]))
    }
    fn rows_by_keys(&self, _table: &str, _keys: &[Vec<Datum>], _keep: Option<&[bool]>) -> PgResult<Vec<Row>> {
        Ok(vec![])
    }
    /// the same source for another thread, if it can have one
    fn reader(&self) -> Option<crate::parallel::Reader<'_>> {
        None
    }
    /// a thread takes part in a scan of the table
    fn started(&self, _table: &str) {}
    /// take the lock that a scan of the table takes
    fn lock_to_read(&self, _table: &str) -> PgResult<()> {
        Ok(())
    }
    /// the storage and transaction the rows come from
    fn transaction(&self) -> Option<(&crate::storage::Storage, &crate::storage::Txn)> {
        None
    }
    /// run INSERT, UPDATE, DELETE or MERGE for a function
    fn execute(&self, _stmt: &crate::ast::Statement, _params: &[Datum], _types: &[Option<DataType>], _info: &SessionInfo) -> PgResult<crate::engine::ExecResult> {
        pg_err!(code::FEATURE_NOT_SUPPORTED, "a function that changes data cannot be called here")
    }
    /// the sessions that the given session waits for
    fn safe_snapshot_blockers(&self, _pid: i32) -> Vec<i32> {
        vec![]
    }

    fn blocking_pids(&self, _pid: i32) -> Vec<i32> {
        vec![]
    }
}

/// A source with no tables (DEFAULT expressions and the like).
pub struct NoRows;
impl RowSource for NoRows {
    fn scan(&self, table: &str) -> PgResult<Vec<Row>> {
        Err(PgError::new(code::UNDEFINED_TABLE, format!("relation \"{table}\" does not exist")))
    }
    fn index_scan(&self, table: &str, _: &str, _: &KeyRange, _: Option<&[bool]>) -> PgResult<Vec<Row>> {
        self.scan(table)
    }
}

/// A bitmap whose values are known: the ranges of each index
pub enum Found {
    Index(String, Vec<KeyRange>),
    And(Vec<Found>),
    Or(Vec<Found>),
}

pub fn eval_bitmap(b: &Bitmap, ctx: &ExecCtx, outer: Option<&Outer>) -> PgResult<Found> {
    let all = |v: &[Bitmap]| v.iter().map(|p| eval_bitmap(p, ctx, outer)).collect::<PgResult<Vec<Found>>>();
    Ok(match b {
        Bitmap::Index(i) => {
            let mut ranges = Vec::new();
            for r in &i.ranges {
                ranges.extend(eval_range(r, ctx, outer)?);
            }
            Found::Index(i.index.clone(), ranges)
        }
        Bitmap::And { parts, .. } => Found::And(all(parts)?),
        Bitmap::Or { parts, .. } => Found::Or(all(parts)?),
    })
}

/// Evaluate a key range for one execution; None if a bound is NULL
/// (a comparison with NULL matches nothing).
pub fn eval_range(r: &KeyRangeExpr, ctx: &ExecCtx, outer: Option<&Outer>) -> PgResult<Option<KeyRange>> {
    let empty = vec![];
    let mut prefix = Vec::with_capacity(r.prefix.len());
    for (i, e) in r.prefix.iter().enumerate() {
        if r.nulls >> i & 1 == 1 {
            prefix.push(Datum::Null);
            continue;
        }
        let d = eval(e, &empty, ctx, outer)?;
        if d.is_null() {
            return Ok(None);
        }
        prefix.push(d);
    }
    let bound = |b: &Option<(BExpr, bool)>| -> PgResult<Result<Option<(Vec<Datum>, bool)>, ()>> {
        match b {
            None => Ok(Ok(if prefix.is_empty() { None } else { Some((prefix.clone(), true)) })),
            Some((e, incl)) => {
                let d = eval(e, &empty, ctx, outer)?;
                if d.is_null() {
                    return Ok(Err(()));
                }
                let mut k = prefix.clone();
                k.push(d);
                Ok(Ok(Some((k, *incl))))
            }
        }
    };
    let (Ok(lo), Ok(mut hi)) = (bound(&r.lower)?, bound(&r.upper)?) else { return Ok(None) };
    if r.not_null && r.upper.is_none() {
        // (NULLs come last)
        let mut k = prefix.clone();
        k.push(Datum::Null);
        hi = Some((k, false));
    }
    let Some(search) = searches(&r.search, &empty, ctx, outer)? else { return Ok(None) };
    let mut checks = Vec::with_capacity(r.checks.len());
    for c in &r.checks {
        let mut values = Vec::with_capacity(c.values.len());
        for v in &c.values {
            let d = eval(v, &empty, ctx, outer)?;
            // (the operators are strict)
            if !d.is_null() {
                values.push(d);
            }
        }
        if values.is_empty() && matches!(c.test, crate::storage::codec::Test::Cmp(_)) {
            return Ok(None);
        }
        checks.push(crate::storage::codec::Check { column: c.column, test: c.test, values });
    }
    Ok(Some(KeyRange { lo, hi, checks, search, after: None }))
}

/// What to look for in an index that is no btree (None: nothing matches)
fn searches(all: &[crate::gist::SearchExpr], row: &Row, ctx: &ExecCtx, outer: Option<&Outer>) -> PgResult<Option<Vec<crate::gist::Search>>> {
    let mut search = Vec::with_capacity(all.len());
    for s in all {
        let null = matches!(s.strategy, crate::gist::Strategy::Null | crate::gist::Strategy::NotNull);
        let value = if null { Datum::Null } else { eval(&s.value, row, ctx, outer)? };
        // (the operators are strict)
        if value.is_null() && !null && !matches!(s.strategy, crate::gist::Strategy::Near(_)) {
            return Ok(None);
        }
        search.push(crate::gist::Search { column: s.column, strategy: s.strategy, value });
    }
    Ok(Some(search))
}

/// Subquery results by the address of the plan. An entry holds on to its
/// plan: an expression may be freed while the context lives (the rows of
/// INSERT ... VALUES are bound one by one), and its address used again.
type SubplanCache<T> = HashMap<usize, (Arc<Query>, Rc<T>)>;

pub struct ExecCtx<'a> {
    pub catalog: &'a Catalog,
    pub rows: &'a dyn RowSource,
    pub params: &'a [Datum],
    pub session: &'a SessionInfo,
    /// results of uncorrelated subqueries (InitPlans)
    cache: RefCell<SubplanCache<Vec<Row>>>,
    /// hashed subplans: the rows without NULLs, and those with one
    hashed: RefCell<SubplanCache<(Set, Set)>>,
    /// the rows that the running tests of SubLinks look at
    subvalues: RefCell<Vec<Row>>,
    /// a sort of which only so many rows are read: its node, and how many
    pub(crate) bound: std::cell::Cell<Option<(usize, usize)>>,
    /// work_mem and what hash tables may use, in bytes
    memory: std::cell::OnceCell<(f64, f64)>,
    /// the work tables of running recursive unions
    worktables: RefCell<HashMap<usize, Rc<RefCell<Store>>>>,
    /// the queries of WITH clauses that run once
    ctes: RefCell<HashMap<usize, Rc<Cte>>>,
    /// EXPLAIN ANALYZE counts what each node does
    pub instr: Option<&'a Instrumentation>,
    /// the table of the row that a statement changes (BExpr::TableOid)
    pub tableoid: std::cell::Cell<u32>,
    /// its key, if that is not in the row
    pub ctid: RefCell<Datum>,
    /// of a cursor: where its row is from is wanted, and where that is
    pub noting: std::cell::Cell<bool>,
    pub place: RefCell<Row>,
    /// below a Gather: what its processes share
    shared: RefCell<Option<Arc<crate::parallel::Shared>>>,
}

impl<'a> ExecCtx<'a> {
    pub fn new(catalog: &'a Catalog, rows: &'a dyn RowSource, params: &'a [Datum], session: &'a SessionInfo) -> Self {
        ExecCtx { catalog, rows, params, session, cache: RefCell::new(HashMap::new()), hashed: RefCell::new(HashMap::new()), subvalues: Default::default(), worktables: RefCell::new(HashMap::new()), ctes: Default::default(), bound: Default::default(), memory: Default::default(), instr: None, tableoid: Default::default(), ctid: RefCell::new(Datum::Null), noting: Default::default(), place: Default::default(), shared: Default::default() }
    }

    /// What the processes below a Gather share, if there are several
    fn shared(&self) -> Option<Arc<crate::parallel::Shared>> {
        self.shared.borrow().clone()
    }

    /// Run below a Gather, or (None) not any more
    pub(crate) fn share(&self, s: Option<Arc<crate::parallel::Shared>>) -> Option<Arc<crate::parallel::Shared>> {
        self.shared.replace(s)
    }

    /// The results of InitPlans, for a worker (SerializeParamExecParams())
    pub(crate) fn known(&self) -> Vec<(Arc<Query>, Vec<Row>)> {
        self.cache.borrow().values().map(|(q, r)| (q.clone(), (**r).clone())).collect()
    }

    pub(crate) fn know(&self, all: &[(Arc<Query>, Vec<Row>)]) {
        self.cache.borrow_mut().extend(all.iter().map(|(q, r)| (Arc::as_ptr(q) as usize, (q.clone(), Rc::new(r.clone())))));
    }

    pub(crate) fn memory(&self) -> (f64, f64) {
        *self.memory.get_or_init(|| {
            let changed = !self.session.set_config.lock().unwrap_or_else(|e| e.into_inner()).is_empty();
            let c = if changed { crate::costsize::Config::new(&|k| self.session.setting(k)) } else { crate::engine::planner_settings(&self.session.settings).config };
            let limit = self.session.setting("temp_file_limit").and_then(|v| crate::costsize::memory_setting(&v, 1024.0)).filter(|b| *b >= 0.0);
            crate::spill::set_limit(limit.map(|b| (b / 1024.0) as u64));
            crate::spill::set_session(&self.session.temp_files);
            (c.work_mem, c.hash_mem)
        })
    }
}

/// CteScanState of the leader: a WITH query, and what it has given so far
struct Cte {
    query: crate::plan::WithQuery,
    /// the rows of the queries around the WITH clause, from the inside
    outer: Vec<Row>,
    rows: RefCell<Store>,
    done: std::cell::Cell<bool>,
}

/// Stack of enclosing rows for correlated subqueries.
pub struct Outer<'o> {
    row: &'o Row,
    parent: Option<&'o Outer<'o>>,
    /// not a query level, but what the FROM items of the innermost one see
    /// of those before them (see Plan::Lateral)
    lateral: bool,
}

/// The enclosing query levels, and the row for lateral references
fn levels<'o>(outer: Option<&'o Outer<'o>>) -> (Option<&'o Outer<'o>>, Option<&'o Row>) {
    match outer {
        Some(o) if o.lateral => (o.parent, Some(o.row)),
        o => (o, None),
    }
}

/// Row wrapper with SQL ordering (NULLs equal to each other), used for
/// grouping, DISTINCT and set operations.
#[derive(Clone, Debug)]
struct Key(Vec<Datum>);
impl PartialEq for Key {
    fn eq(&self, o: &Self) -> bool {
        self.cmp(o) == Ordering::Equal
    }
}
impl Eq for Key {}
impl PartialOrd for Key {
    fn partial_cmp(&self, o: &Self) -> Option<Ordering> {
        Some(self.cmp(o))
    }
}
impl Ord for Key {
    fn cmp(&self, o: &Self) -> Ordering {
        for (a, b) in self.0.iter().zip(&o.0) {
            let c = compare_datums(a, b);
            if c != Ordering::Equal {
                return c;
            }
        }
        self.0.len().cmp(&o.0.len())
    }
}

/// What EXPLAIN ANALYZE says of a sort: how tuplesort.c does it in
/// memory, and in which groups nodeIncrementalSort.c does
struct SortCount {
    incremental: bool,
    bound: Option<usize>,
    /// full groups, and those with one value of the first keys
    out: [SortInfo; 2],
    /// what is in the sort now: (rows, bytes) for each value of the first keys
    now: Vec<(usize, usize)>,
    /// reading one large group
    prefix: bool,
    done: usize,
}

impl SortCount {
    fn new(incremental: bool, bound: Option<usize>) -> SortCount {
        SortCount { incremental, bound, out: Default::default(), now: vec![], prefix: false, done: 0 }
    }

    fn left(&self) -> usize {
        self.bound.map_or(usize::MAX, |b| b.saturating_sub(self.done))
    }

    fn rows(&self) -> usize {
        self.now.iter().map(|n| n.0).sum()
    }

    /// (`new`: the first keys have another value than in the row before)
    fn row(&mut self, r: &Row, new: bool) {
        const MIN: usize = 32;
        const MAX: usize = 64;
        let bytes = sorted_len(r, self.bound.is_some());
        if new && (self.prefix || self.rows() >= self.left().min(MIN)) {
            let rows = self.rows();
            self.sorted();
            self.done += rows;
            self.now.clear();
            self.prefix = false;
        }
        if new || self.now.is_empty() {
            self.now.push((0, 0));
        }
        let last = self.now.last_mut().expect("just made");
        last.0 += 1;
        last.1 += bytes;
        if self.incremental && !self.prefix && self.rows() > MAX {
            // switchToPresortedPrefixMode(): each value gets a sort of its own
            let heap = self.sorted();
            let mut left = if heap { self.left() } else { usize::MAX };
            let groups = std::mem::take(&mut self.now);
            self.prefix = true;
            for (k, g) in groups.iter().enumerate() {
                self.now = vec![(g.0.min(left), g.1)];
                left -= g.0.min(left);
                if k + 1 == groups.len() || left == 0 {
                    break;
                }
                self.sorted();
                self.done += g.0;
            }
        }
    }

    /// tuplesort_performsort(): was a heap of the first rows enough?
    fn sorted(&mut self) -> bool {
        let (rows, bytes) = self.now.iter().fold((0, 0), |a, n| (a.0 + n.0, a.1 + n.1));
        let bound = self.bound.map(|_| self.left()).filter(|b| !self.incremental || self.prefix || *b < 32);
        let heap = bound.is_some_and(|b| rows > 2 * b);
        let kept = if heap { bound.unwrap_or(1).max(1) } else { rows };
        let slots = if heap { 2 * kept + 1 } else { rows };
        let bytes = (24 * slots.next_power_of_two().max(1024) + bytes / rows.max(1) * kept) as u64;
        self.out[usize::from(self.prefix)].add(SortInfo { groups: 1, methods: if heap { 1 } else { 2 }, total: bytes.div_ceil(1024), peak: bytes.div_ceil(1024), ..Default::default() });
        heap
    }

    /// The sort was done on disk after all (in kB)
    fn on_disk(&mut self, kb: u64) {
        let i = &mut self.out[usize::from(self.prefix)];
        (i.groups, i.methods, i.disk, i.disk_peak) = (i.groups + 1, i.methods | 8, i.disk + kb, i.disk_peak.max(kb));
        self.now.clear();
    }

    /// `more`: the rows left will be sorted, too
    fn done(mut self, more: bool) -> [SortInfo; 2] {
        if more && (!self.now.is_empty() || !self.incremental) {
            self.sorted();
        }
        self.out
    }
}

/// The memory of a hash table of `n` groups: as nodeAgg.c counts it, with
/// `tuples` bytes for their keys and states, or what they take beyond the
/// usual `each` here (states can grow)
fn charged(used: isize, n: usize, each: usize, tuples: usize) -> f64 {
    let buckets = (n.max(1) * 10 / 9 + 1).next_power_of_two();
    ((24 * buckets + tuples) as f64).max(used as f64 - (each * n) as f64)
}

/// About how many bytes a value takes
pub(crate) fn bytes_of(d: &Datum) -> usize {
    match d {
        Datum::Null => 0,
        Datum::Bool(_) => 1,
        Datum::Int2(_) => 2,
        Datum::Int4(_) | Datum::Float4(_) | Datum::Date(_) | Datum::Oid(_) => 4,
        Datum::Int8(_) | Datum::Float8(_) | Datum::Timestamp(_) | Datum::TimestampTz(_) => 8,
        Datum::Text(s) => s.len() + if s.len() < 127 { 1 } else { 4 },
        Datum::Bytea(b) => b.len() + 4,
        d => d.to_text().map_or(16, |t| t.len() + 16),
    }
}

/// The rows that were there already, by their first `width` columns, for
/// DISTINCT and UNION: in memory as long as it is enough. The other new ones
/// are sorted then (nodeAgg.c would divide them by their hash values)
struct Seen {
    width: usize,
    limit: f64,
    rows: Set,
    tuples: usize,
    used: isize,
    more: Option<RowSort>,
    disk: u64,
}

impl Seen {
    fn new(width: usize, limit: f64) -> Seen {
        Seen { width, limit, rows: Set::default(), tuples: 0, used: 0, more: None, disk: 0 }
    }

    fn charged(&self) -> f64 {
        charged(self.used, self.rows.len(), 120 + self.width * size_of::<Datum>(), self.tuples)
    }

    fn row(&mut self, r: Row, sink: &mut Sink) -> PgResult<bool> {
        let before = crate::memory::used();
        let key = &r[..self.width];
        if let Some(s) = &mut self.more {
            if !self.rows.contains(key) {
                s.push(r)?;
            }
            return Ok(true);
        }
        if !self.rows.insert(key) {
            return Ok(true);
        }
        self.used += crate::memory::used() - before;
        self.tuples += tuple_len(key).next_multiple_of(8);
        if self.charged() > self.limit {
            let by = (0..self.width).map(|column| SortColumn { column, desc: false, nulls_first: false }).collect();
            self.more = Some(RowSort::new(by, self.limit, None));
        }
        sink(r)
    }

    /// show_hashagg_info()
    fn count(&mut self, p: &Plan, ctx: &ExecCtx) {
        self.disk = self.more.as_ref().and_then(RowSort::disk).unwrap_or(0);
        if let Some(i) = ctx.instr {
            let batches = 1 + u64::from(self.more.as_ref().is_some_and(|s| !s.is_empty()));
            i.add(node_key(p), Instr { hash: [batches, 24576 + self.charged() as u64, self.disk], ..Default::default() });
        }
    }

    fn finish(&mut self, sink: &mut Sink) -> PgResult<bool> {
        self.rows = Set::default();
        let Some(mut s) = self.more.take() else { return Ok(true) };
        let mut last: Option<Row> = None;
        let n = self.width;
        s.finish(&mut |r| {
            if last.as_ref().is_some_and(|l| l[..n].iter().zip(&r).all(|(a, b)| compare_datums(a, b) == Ordering::Equal)) {
                return Ok(true);
            }
            last = Some(r[..n].to_vec());
            sink(r)
        })
    }
}

/// The table of a Memoize node: what was found for each key, of which the
/// ones not used for the longest time go if there are too many
struct Cache {
    found: BTreeMap<Key, (Rc<Vec<Row>>, u64, f64)>,
    /// the keys by when they were used last
    used: BTreeMap<u64, Key>,
    clock: u64,
    bytes: f64,
    limit: f64,
    /// hits, misses, evictions, overflows since they were asked for, and
    /// the most bytes
    counts: [u64; 5],
}

impl Cache {
    fn new(limit: f64) -> Cache {
        Cache { found: BTreeMap::new(), used: BTreeMap::new(), clock: 0, bytes: 0.0, limit, counts: [0; 5] }
    }

    fn get(&mut self, key: &Key) -> Option<Rc<Vec<Row>>> {
        let Some((rows, at, _)) = self.found.get_mut(key) else {
            self.counts[1] += 1;
            return None;
        };
        self.counts[0] += 1;
        self.clock += 1;
        if let Some(k) = self.used.remove(at) {
            self.used.insert(self.clock, k);
        }
        *at = self.clock;
        Some(rows.clone())
    }

    fn put(&mut self, key: Key, rows: Rc<Vec<Row>>) {
        let size = |r: &[Datum]| r.iter().map(bytes_of).sum::<usize>() as f64;
        let bytes = 64.0 + size(&key.0) + rows.iter().map(|r| 40.0 + size(r)).sum::<f64>();
        if bytes > self.limit {
            self.counts[3] += 1;
            return;
        }
        self.clock += 1;
        self.bytes += bytes;
        self.used.insert(self.clock, key.clone());
        self.found.insert(key, (rows, self.clock, bytes));
        self.counts[4] = self.counts[4].max(self.bytes as u64);
        while self.bytes > self.limit
            && let Some((_, k)) = self.used.pop_first()
        {
            self.bytes -= self.found.remove(&k).map_or(0.0, |f| f.2);
            self.counts[2] += 1;
        }
    }

    fn counted(&mut self) -> [u64; 5] {
        let c = self.counts;
        self.counts = [0, 0, 0, 0, c[4]];
        c
    }
}

/// The first row of a query, which then stops
pub fn first_row(q: &Query, ctx: &ExecCtx) -> PgResult<Option<Row>> {
    let mut first = None;
    run(&q.plan, ctx, None, &mut |r| {
        first = Some(r);
        Ok(false)
    })?;
    Ok(first)
}

pub fn exec_query(q: &Query, ctx: &ExecCtx, outer: Option<&Outer>) -> PgResult<Vec<Row>> {
    exec_plan(&q.plan, ctx, outer)
}

pub fn exec_plan(p: &Plan, ctx: &ExecCtx, outer: Option<&Outer>) -> PgResult<Vec<Row>> {
    match p {
        // no row by row copy for the rows of a whole table
        Plan::SeqScan { table, rel } if ctx.instr.is_none() && rel.parallel == 0 => return ctx.rows.scan(table),
        Plan::Values { rows, .. } if ctx.instr.is_none() => return Ok(rows.clone()),
        _ => {}
    }
    let mut out = Vec::new();
    run(p, ctx, outer, &mut |r| {
        out.push(r);
        Ok(true)
    })?;
    Ok(out)
}

/// The rows of a plan, to read them more than once
pub(crate) fn stored(p: &Plan, ctx: &ExecCtx, outer: Option<&Outer>) -> PgResult<Store> {
    let mut out = Store::new(ctx.memory().0);
    run(p, ctx, outer, &mut |r| {
        out.push(r)?;
        Ok(true)
    })?;
    Ok(out)
}

/// The rows of a query, one by one
pub fn for_each_row(q: &Query, ctx: &ExecCtx, f: &mut dyn FnMut(Row) -> PgResult<()>) -> PgResult<()> {
    ctx.memory();
    run(&q.plan, ctx, None, &mut |r| f(r).map(|()| true)).map(|_| ())
}

/// Run a query for what EXPLAIN ANALYZE counts, not for its rows
pub fn run_discard(q: &Query, ctx: &ExecCtx) -> PgResult<()> {
    run(&q.plan, ctx, None, &mut |_| Ok(true)).map(|_| ())
}

/// Where a node's rows go. The answer is whether more rows are wanted.
pub(crate) type Sink<'s> = dyn FnMut(Row) -> PgResult<bool> + 's;

fn push_all(rows: impl IntoIterator<Item = Row>, sink: &mut Sink) -> PgResult<bool> {
    for r in rows {
        if !sink(r)? {
            return Ok(false);
        }
    }
    Ok(true)
}

/// ExecQual(): is a condition true? Its parts are checked one after the
/// other until one is not, be it false or NULL. (AND as an expression looks at
/// the right side if the left one is NULL. Here that would be a condition of
/// the query on a row that row-level security hides, and an error in it would
/// tell of the row.)
pub fn holds(q: &BExpr, row: &Row, ctx: &ExecCtx, outer: Option<&Outer>) -> PgResult<bool> {
    match q {
        BExpr::And(a, b) => Ok(holds(a, row, ctx, outer)? && holds(b, row, ctx, outer)?),
        BExpr::Secure { expr, .. } => holds(expr, row, ctx, outer),
        q => Ok(eval(q, row, ctx, outer)? == Datum::Bool(true)),
    }
}

fn is_true(qual: Option<&BExpr>, row: &Row, ctx: &ExecCtx, outer: Option<&Outer>) -> PgResult<bool> {
    match qual {
        None => Ok(true),
        Some(q) => holds(q, row, ctx, outer),
    }
}

/// Take the columns away that nobody reads: the row will be kept
fn only(row: &mut [Datum], keep: &Kept) {
    let Some(keep) = keep else { return };
    let mut next = 0;
    for i in 0..row.len() {
        if keep.get(next) == Some(&i) {
            next += 1;
        } else {
            row[i] = Datum::Null;
        }
    }
}

/// `row` with `n` NULLs after it (an outer join's row without a match)
fn null_extend(mut row: Row, n: usize) -> Row {
    row.extend(std::iter::repeat_n(Datum::Null, n));
    row
}

/// ExecRecursiveUnion(). The rows go out as they are found.
fn recursive_union(id: usize, all: bool, nonrec: &Plan, rec: &Plan, ctx: &ExecCtx, outer: Option<&Outer>, sink: &mut Sink) -> PgResult<bool> {
    let mut seen = Set::default();
    let work_mem = ctx.memory().0;
    let mut work = Store::new(work_mem);
    let mut term = nonrec;
    loop {
        let more = run(term, ctx, outer, &mut |r| {
            crate::interrupt::check_for_interrupts()?;
            if all || seen.insert(&r) {
                work.push(r.clone())?;
                return sink(r);
            }
            Ok(true)
        })?;
        if !more {
            return Ok(false);
        }
        if work.is_empty() {
            return Ok(true);
        }
        ctx.worktables.borrow_mut().insert(id, Rc::new(RefCell::new(std::mem::replace(&mut work, Store::new(work_mem)))));
        term = rec;
    }
}

/// Run a WITH query, in the place where its clause is
fn run_cte(c: &Cte, ctx: &ExecCtx, sink: &mut Sink) -> PgResult<bool> {
    fn within(rows: &[Row], parent: Option<&Outer>, f: &mut dyn FnMut(Option<&Outer>) -> PgResult<bool>) -> PgResult<bool> {
        match rows.split_last() {
            None => f(parent),
            Some((row, rest)) => within(rest, Some(&Outer { row, parent, lateral: false }), f),
        }
    }
    let none: Row = vec![];
    within(&c.outer, None, &mut |parent| run(&c.query.query.plan, ctx, Some(&Outer { row: &none, parent, lateral: false }), sink))
}

/// CteScanNext(). The rows are the same for all who read them: what one has
/// got is kept for the others, and only the rest is made
fn scan_cte(c: &Cte, ctx: &ExecCtx, sink: &mut Sink) -> PgResult<bool> {
    if !c.query.keep {
        return run_cte(c, ctx, sink);
    }
    let mut next = 0;
    if c.query.whole && !c.done.get() {
        run_cte(c, ctx, &mut |r| {
            crate::interrupt::check_for_interrupts()?;
            c.rows.borrow_mut().push(r)?;
            Ok(true)
        })?;
        c.done.set(true);
    }
    loop {
        while next < c.rows.borrow().len() {
            let row = c.rows.borrow_mut().get(next)?.clone();
            next += 1;
            if !sink(row)? {
                return Ok(false);
            }
        }
        if c.done.get() {
            return Ok(true);
        }
        let mut at = 0;
        let more = run_cte(c, ctx, &mut |r| {
            at += 1;
            if at <= next {
                return Ok(true);
            }
            next = at;
            // (someone else may have got to it meanwhile)
            let there = at <= c.rows.borrow().len();
            let row = if there {
                c.rows.borrow_mut().get(at - 1)?.clone()
            } else {
                c.rows.borrow_mut().push(r.clone())?;
                r
            };
            sink(row)
        })?;
        if !more {
            return Ok(false);
        }
        c.done.set(true);
    }
}

/// A LIMIT or OFFSET value (recompute_limits); None for NULL
fn limit_value(e: &Option<BExpr>, state: &'static str, what: &str, ctx: &ExecCtx, outer: Option<&Outer>) -> PgResult<Option<usize>> {
    let Some(e) = e else { return Ok(None) };
    match eval(e, &vec![], ctx, outer)? {
        Datum::Null => Ok(None),
        d => match d.as_i64().unwrap_or(0) {
            v if v < 0 => Err(PgError::new(state, format!("{what} must not be negative"))),
            v => Ok(Some(v as usize)),
        },
    }
}

/// Run a plan, sending its rows to `sink`. False if the sink wanted no more.
pub(crate) fn run(p: &Plan, ctx: &ExecCtx, outer: Option<&Outer>, sink: &mut Sink) -> PgResult<bool> {
    let Some(instr) = ctx.instr else { return run_node(p, ctx, outer, sink) };
    let mut seen = Instr { loops: 1, ..Default::default() };
    // the time the consumers take is not the node's
    let mut elsewhere = std::time::Duration::ZERO;
    let start = instr.now();
    let r = run_node(p, ctx, outer, &mut |row| {
        let at = instr.now();
        if let (Some(s), Some(a), 0) = (start, at, seen.rows) {
            seen.startup = a - s;
        }
        seen.rows += 1;
        let r = sink(row);
        elsewhere += at.map(|a| a.elapsed()).unwrap_or_default();
        r
    });
    seen.total = start.map(|s| s.elapsed().saturating_sub(elsewhere)).unwrap_or_default();
    if seen.rows == 0 {
        seen.startup = seen.total;
    }
    instr.add(node_key(p), seen);
    r
}

pub(crate) fn run_node(p: &Plan, ctx: &ExecCtx, outer: Option<&Outer>, sink: &mut Sink) -> PgResult<bool> {
    crate::stack::check_stack_depth()?;
    if ctx.noting.get()
        && let Some(r) = crate::cursors::noting(p, ctx, outer, sink)
    {
        return r;
    }
    match p {
        Plan::Result => sink(vec![]),
        Plan::Values { rows, .. } => push_all(rows.iter().cloned(), sink),
        Plan::ValuesScan { rows } => {
            let none: Row = vec![];
            for r in rows {
                let row = r.iter().map(|e| eval(e, &none, ctx, outer)).collect::<PgResult<Row>>()?;
                if !sink(row)? {
                    return Ok(false);
                }
            }
            Ok(true)
        }
        Plan::WorkTableScan { id, .. } => {
            let Some(rows) = ctx.worktables.borrow().get(id).cloned() else { return Ok(true) };
            let n = rows.borrow().len();
            for i in 0..n {
                let row = rows.borrow_mut().get(i)?.clone();
                if !sink(row)? {
                    return Ok(false);
                }
            }
            Ok(true)
        }
        Plan::With { ctes, input } => {
            let mut saved = Vec::new();
            for c in ctes {
                if !c.correlated && ctx.ctes.borrow().contains_key(&c.id) {
                    continue;
                }
                let (mut rows, mut o) = (Vec::new(), if c.correlated { levels(outer).0 } else { None });
                while let Some(x) = o {
                    rows.push(x.row.clone());
                    o = levels(x.parent).0;
                }
                let new = Cte { query: c.clone(), outer: rows, rows: RefCell::new(Store::new(ctx.memory().0)), done: Default::default() };
                let old = ctx.ctes.borrow_mut().insert(c.id, Rc::new(new));
                if c.correlated {
                    saved.push((c.id, old));
                }
            }
            let r = run(input, ctx, outer, sink);
            // (it may be running further up, for another row)
            let mut all = ctx.ctes.borrow_mut();
            for (id, old) in saved {
                match old {
                    Some(c) => all.insert(id, c),
                    None => all.remove(&id),
                };
            }
            r
        }
        Plan::CteScan { id, rel, .. } => {
            let Some(c) = ctx.ctes.borrow().get(id).cloned() else { return pg_err!(code::INTERNAL_ERROR, "WITH query \"{}\" is not there", rel.name) };
            scan_cte(&c, ctx, sink)
        }
        Plan::RecursiveUnion { id, all, nonrec, rec } => {
            // the same WITH query may be running further up, waiting for
            // the consumer of its row: leave its work table as it was
            let saved = ctx.worktables.borrow_mut().remove(id);
            let r = recursive_union(*id, *all, nonrec, rec, ctx, outer, sink);
            let mut w = ctx.worktables.borrow_mut();
            match saved {
                Some(s) => w.insert(*id, s),
                None => w.remove(id),
            };
            r
        }
        Plan::FunctionScan { func, args, ordinality, .. } => {
            let none: Row = vec![];
            let empty = levels(outer).1.unwrap_or(&none);
            if *func == crate::syscat::Srf::RowsFrom {
                let rows = rows_from(args, empty, ctx, outer)?;
                return push_all(rows.into_iter().enumerate().map(|(i, r)| with_ordinality(r, *ordinality, i)), sink);
            }
            if let [BExpr::UserFn { call, args }] = args.as_slice() {
                let rows = user_rows(call, args, empty, ctx, outer)?;
                return push_all(rows.into_iter().enumerate().map(|(i, r)| with_ordinality(r, *ordinality, i)), sink);
            }
            let mut vals = Vec::with_capacity(args.len());
            for a in args {
                vals.push(eval(a, empty, ctx, outer)?);
            }
            if matches!(func, crate::syscat::Srf::GenerateSeries | crate::syscat::Srf::GenerateSeriesTs) {
                // (however long it is, nothing of it is kept)
                let (mut i, mut more) = (0, true);
                crate::syscat::series(*func, &vals, &series_type(*func, &vals), &mut |d| {
                    i += 1;
                    more = sink(with_ordinality(vec![d], *ordinality, i - 1))?;
                    Ok(more)
                })?;
                return Ok(more);
            }
            let out = srf_eval(*func, &vals, ctx)?;
            push_all(
                out.into_iter().enumerate().map(|(i, d)| {
                    let mut row = srf_row(*func, d);
                    if *ordinality {
                        row.push(Datum::Int8(i as i64 + 1));
                    }
                    row
                }),
                sink,
            )
        }
        Plan::LateralFunction { left, func, args, ordinality, qual, outer: left_join, width, .. } => run(left, ctx, outer, &mut |lr| {
            let mut matched = false;
            let found: Vec<Row> = if *func == crate::syscat::Srf::RowsFrom {
                rows_from(args, &lr, ctx, outer)?
            } else if let [BExpr::UserFn { call, args }] = args.as_slice() {
                user_rows(call, args, &lr, ctx, outer)?
            } else {
                let mut vals = Vec::with_capacity(args.len());
                for a in args {
                    vals.push(eval(a, &lr, ctx, outer)?);
                }
                srf_eval(*func, &vals, ctx)?.into_iter().map(|d| srf_row(*func, d)).collect()
            };
            if let Some(instr) = ctx.instr {
                let n = found.len() as u64;
                instr.add(node_key(p) + 1, Instr { loops: 1, rows: n, fetched: n, ..Default::default() });
            }
            for (i, d) in found.into_iter().enumerate() {
                crate::interrupt::check_for_interrupts()?;
                let mut row = lr.clone();
                row.extend(with_ordinality(d, *ordinality, i));
                if is_true(qual.as_ref(), &row, ctx, outer)? {
                    matched = true;
                    if !sink(row)? {
                        return Ok(false);
                    }
                }
            }
            if *left_join && !matched { sink(null_extend(lr, *width)) } else { Ok(true) }
        }),
        Plan::Append(a) => {
            // ExecInitAppend(): the parts that the values known by now leave
            let gone = crate::optimizer::prune_now(a, &|e| eval(e, &vec![], ctx, outer).ok());
            let width = a.rel.cols.len();
            let row = |part: &AppendPart, mut r: Row| {
                let key = (a.tag == Tag::Key).then(|| crate::types::RecordVal::of_type(part.key.iter().map(|&k| r[k].clone()).collect(), 0));
                // (an Append itself, whose rows have the oid)
                let whole = part.oid == 0 && a.joined.is_none();
                match &part.map {
                    None if whole => {}
                    None => r.truncate(width),
                    Some(m) => r = m.iter().map(|&i| r[i].clone()).collect(),
                }
                if a.joined.is_none() && !whole {
                    r.push(Datum::Oid(part.oid));
                }
                r.extend(key);
                r
            };
            let parts: Vec<&AppendPart> = a.parts.iter().filter(|p| !gone.contains(&p.oid)).collect();
            if a.merge && parts.len() > 1 {
                return merge_append(&a.order, &parts, &row, ctx, outer, sink);
            }
            if a.parallel > 0
                && let Some(shared) = ctx.shared()
            {
                // choose_next_subplan_for_worker()
                let state = shared.parts(node_key(p), a.parts.len());
                let mut done = vec![false; a.parts.len()];
                while let Some(i) = state.next(&done, a.alone, |i| gone.contains(&a.parts[i].oid) && a.parts[i].oid != 0) {
                    let part = &a.parts[i];
                    if !run(&part.plan, ctx, outer, &mut |r| sink(row(part, r)))? {
                        return Ok(false);
                    }
                    done[i] = true;
                    state.finish(i);
                }
                return Ok(true);
            }
            for part in parts {
                let more = run(&part.plan, ctx, outer, &mut |r| sink(row(part, r)))?;
                if !more {
                    return Ok(false);
                }
            }
            Ok(true)
        }
        Plan::SeqScan { table, rel } => {
            let keep = rel.keep.as_deref();
            if rel.parallel > 0
                && let Some(shared) = ctx.shared()
            {
                // table_parallelscan_nextpage()
                let state = shared.scan(node_key(p), || vec![KeyRange::default()]);
                let mut first = true;
                while let Some(r) = state.next(|r, n| ctx.rows.piece(table, None, r, false, n), false)? {
                    let mut left = Some(r);
                    while let Some(r) = left {
                        let (rows, next) = ctx.rows.scan_piece(table, &r, 1000, keep)?;
                        left = next.map(|k| KeyRange { lo: Some((k, false)), ..r });
                        if std::mem::take(&mut first) {
                            ctx.rows.started(table);
                        }
                        if !push_all(rows, sink)? {
                            return Ok(false);
                        }
                    }
                }
                return Ok(true);
            }
            // a few rows first: often enough for LIMIT or EXISTS
            let (mut rows, mut next) = ctx.rows.scan_first(table, 100, keep)?;
            loop {
                if !push_all(rows, sink)? {
                    return Ok(false);
                }
                let Some(k) = next else { return Ok(true) };
                (rows, next) = ctx.rows.scan_next(table, k, 500, keep)?;
            }
        }
        Plan::IndexScan { table, rel, tree: Some(tree), .. } => {
            if rel.parallel > 0
                && let Some(shared) = ctx.shared()
            {
                // (one of them finds the keys)
                let state = shared.keys(node_key(p), || {
                    let found = eval_bitmap(&tree.root, ctx, outer)?;
                    let (keys, counts) = ctx.rows.bitmap_keys(table, &found)?;
                    if let Some(instr) = ctx.instr {
                        bitmap_counts(&tree.root, &found, &mut counts.into_iter(), instr);
                    }
                    Ok(keys)
                })?;
                while let Some(keys) = state.next() {
                    if !push_all(ctx.rows.rows_by_keys(table, keys, rel.keep.as_deref())?, sink)? {
                        return Ok(false);
                    }
                }
                return Ok(true);
            }
            let found = eval_bitmap(&tree.root, ctx, outer)?;
            let (rows, counts) = ctx.rows.bitmap(table, &found, rel.keep.as_deref())?;
            if let Some(instr) = ctx.instr {
                // (an AND stops with the first empty part)
                let mut counts = counts.into_iter();
                bitmap_counts(&tree.root, &found, &mut counts, instr);
            }
            push_all(rows, sink)
        }
        Plan::IndexScan { table, index, ranges, order, only, rel, tree: None } => {
            let keep = rel.keep.as_deref();
            let mut evaluated = found_ranges(ranges, ctx, outer)?;
            let count = |i: Instr| {
                if let Some(instr) = ctx.instr {
                    instr.add(node_key(p), i);
                }
            };
            if rel.parallel > 0
                && *order == ScanOrder::Table
                && let Some(shared) = ctx.shared()
            {
                let state = shared.keys(node_key(p), || {
                    count(Instr { searches: evaluated.len() as u64, ..Default::default() });
                    Ok(ctx.rows.bitmap_keys(table, &Found::Index(index.clone(), std::mem::take(&mut evaluated)))?.0)
                })?;
                while let Some(keys) = state.next() {
                    if !push_all(ctx.rows.rows_by_keys(table, keys, keep)?, sink)? {
                        return Ok(false);
                    }
                }
                return Ok(true);
            }
            count(Instr { searches: evaluated.len() as u64, ..Default::default() });
            if *order != ScanOrder::Table {
                let back = *order == ScanOrder::Backward;
                if back {
                    evaluated.reverse();
                }
                if rel.parallel > 0
                    && let Some(shared) = ctx.shared()
                {
                    // _bt_parallel_seize()
                    let state = shared.scan(node_key(p), || evaluated);
                    while let Some(r) = state.next(|r, n| ctx.rows.piece(table, Some(index), r, back, n), back)? {
                        let mut left = Some(r);
                        while let Some(r) = left {
                            let rows;
                            (rows, left) = if *only {
                                let (rows, next, there) = ctx.rows.index_only(table, index, &r, back, 1000)?;
                                if there {
                                    count(Instr { heap: rows.len() as u64, ..Default::default() });
                                }
                                (rows, next)
                            } else {
                                ctx.rows.index_some(table, index, &r, back, 1000, keep)?
                            };
                            if !push_all(rows, sink)? {
                                return Ok(false);
                            }
                        }
                    }
                    return Ok(true);
                }
                // a few rows first: often enough for LIMIT
                let mut n = 10;
                for r in evaluated {
                    let mut left = Some(r);
                    while let Some(r) = left {
                        let (rows, next) = if *only {
                            let (rows, next, there) = ctx.rows.index_only(table, index, &r, back, n)?;
                            if there {
                                count(Instr { heap: rows.len() as u64, ..Default::default() });
                            }
                            (rows, next)
                        } else {
                            ctx.rows.index_some(table, index, &r, back, n, keep)?
                        };
                        if *only && !rows.is_empty() && ranges.iter().flat_map(|r| &r.search).any(|s| matches!(s.strategy, crate::gist::Strategy::Near(op) if crate::gist::lossy(op))) {
                            return pg_err!(code::FEATURE_NOT_SUPPORTED, "lossy distance functions are not supported in index-only scans");
                        }
                        if !push_all(rows, sink)? {
                            return Ok(false);
                        }
                        left = next;
                        // (each part of a search by distance starts at the root)
                        n = if *order == ScanOrder::Near { n * 4 } else { (n * 4).min(1000) };
                    }
                }
                return Ok(true);
            }
            if evaluated.len() > 1 {
                return push_all(ctx.rows.index_scan_all(table, index, &evaluated, keep)?, sink);
            }
            match evaluated.first() {
                Some(kr) => push_all(ctx.rows.index_scan(table, index, kr, keep)?, sink),
                None => Ok(true),
            }
        }
        Plan::IndexNestLoop { join, left, table, index, keys, lower, upper, search, own, memo, qual, right_width, only, rel, .. } => {
            let mut cache = memo.as_ref().map(|m| Cache::new(m.limit));
            let count = |seen: Instr| {
                if let Some(instr) = ctx.instr {
                    instr.add(node_key(p) + 1, seen);
                }
            };
            run(left, ctx, outer, &mut |lr| {
                // the ranges of the index to look at
                let ranges = || -> PgResult<Vec<KeyRange>> {
                    let bound = |b: &Option<(BExpr, bool)>| -> PgResult<Option<(Datum, bool)>> { b.as_ref().map(|(e, incl)| Ok((eval(e, &lr, ctx, outer)?, *incl))).transpose() };
                    let (lo, hi) = (bound(lower)?, bound(upper)?);
                    if lo.iter().chain(&hi).any(|b| b.0.is_null()) {
                        return Ok(vec![]);
                    }
                    if !search.is_empty() {
                        let search = searches(search, &lr, ctx, outer)?.map(|search| KeyRange { search, ..Default::default() });
                        return Ok(search.into_iter().collect());
                    }
                    let mut lookups: Vec<Key> = Vec::with_capacity(keys.len());
                    'alternatives: for alt in keys {
                        let mut key = Vec::with_capacity(alt.len());
                        for k in alt {
                            let d = eval(k, &lr, ctx, outer)?;
                            if d.is_null() {
                                continue 'alternatives;
                            }
                            key.push(d);
                        }
                        let key = Key(key);
                        if !lookups.contains(&key) {
                            lookups.push(key);
                        }
                    }
                    // (_bt_preprocess_array_keys())
                    lookups.sort();
                    let end = |key: &Vec<Datum>, b: &Option<(Datum, bool)>| match b {
                        Some((d, incl)) => Some((key.iter().cloned().chain([d.clone()]).collect(), *incl)),
                        None if key.is_empty() => None,
                        None => Some((key.clone(), true)),
                    };
                    Ok(lookups.into_iter().map(|Key(key)| KeyRange { lo: end(&key, &lo), hi: end(&key, &hi), ..Default::default() }).collect())
                };
                let mut seen = Instr { loops: 1, ..Default::default() };
                let start = ctx.instr.and_then(|i| i.now());
                let find = |range: &KeyRange, seen: &mut Instr| -> PgResult<Vec<Row>> {
                    let found = if *only {
                        let (mut all, mut left) = (Vec::new(), Some(range.clone()));
                        while let Some(r) = left {
                            let (rows, next, there) = ctx.rows.index_only(table, index, &r, false, 1000)?;
                            seen.heap += if there { rows.len() as u64 } else { 0 };
                            all.extend(rows);
                            left = next;
                        }
                        all
                    } else {
                        ctx.rows.index_scan(table, index, range, rel.keep.as_deref())?
                    };
                    seen.searches += 1;
                    seen.fetched += found.len() as u64;
                    seen.total = start.map(|s| s.elapsed()).unwrap_or_default();
                    Ok(found)
                };
                let mut matched = false;
                let once = matches!(join, JoinType::Semi | JoinType::Anti);
                // (true: no more rows for this one)
                let mut give = |rr: Row, checked: bool, seen: &mut Instr, sink: &mut Sink| -> PgResult<Option<bool>> {
                    let mut row = Vec::with_capacity(lr.len() + rr.len());
                    row.extend_from_slice(&lr);
                    row.extend(rr);
                    if !checked {
                        if !is_true(own.as_ref(), &row, ctx, outer)? {
                            return Ok(None);
                        }
                        seen.rows += 1;
                    }
                    if !is_true(qual.as_ref(), &row, ctx, outer)? {
                        return Ok(None);
                    }
                    matched = true;
                    match join {
                        JoinType::Semi => sink(row).map(Some),
                        JoinType::Anti => Ok(Some(true)),
                        _ => Ok(if sink(row)? { None } else { Some(false) }),
                    }
                };
                if let (Some(cache), Some(m)) = (&mut cache, memo) {
                    let key = Key(m.keys.iter().map(|k| eval(k, &lr, ctx, outer)).collect::<PgResult<_>>()?);
                    let rows = match cache.get(&key) {
                        Some(rows) => rows,
                        None => {
                            let mut kept = Vec::new();
                            for r in ranges()? {
                                for rr in find(&r, &mut seen)? {
                                    let mut row = lr.clone();
                                    row.extend(rr);
                                    if is_true(own.as_ref(), &row, ctx, outer)? {
                                        kept.push(row.split_off(lr.len()));
                                    }
                                }
                            }
                            seen.rows = kept.len() as u64;
                            count(seen);
                            let kept = Rc::new(kept);
                            cache.put(key, kept.clone());
                            kept
                        }
                    };
                    if let Some(instr) = ctx.instr {
                        instr.add(node_key(p) + 2, Instr { loops: 1, rows: rows.len() as u64, total: start.map(|s| s.elapsed()).unwrap_or_default(), cache: cache.counted(), ..Default::default() });
                    }
                    for rr in rows.iter() {
                        if let Some(more) = give(rr.clone(), true, &mut seen, sink)? {
                            return Ok(more);
                        }
                    }
                } else {
                    for r in ranges()? {
                        for rr in find(&r, &mut seen)? {
                            if let Some(more) = give(rr, false, &mut seen, sink)? {
                                if once {
                                    count(seen);
                                    return Ok(more);
                                }
                                count(seen);
                                return Ok(false);
                            }
                        }
                    }
                    count(seen);
                }
                if !matched && matches!(join, JoinType::Left | JoinType::Anti) { sink(null_extend(lr, *right_width)) } else { Ok(true) }
            })
        }
        Plan::PartNestLoop(j) => {
            let mut cache = j.memo.as_ref().map(|m| Cache::new(m.limit));
            let once = j.unique || matches!(j.join, JoinType::Semi | JoinType::Anti);
            let (parent, _) = levels(outer);
            run(&j.left, ctx, outer, &mut |lr| {
                let inside = Outer { row: &lr, parent, lateral: false };
                let mut matched = false;
                // (Some(false): no more rows are wanted at all)
                let mut done = None;
                let mut give = |rr: Row| -> PgResult<bool> {
                    crate::interrupt::check_for_interrupts()?;
                    let mut row = Vec::with_capacity(lr.len() + rr.len());
                    row.extend_from_slice(&lr);
                    row.extend(rr);
                    if !is_true(j.qual.as_ref(), &row, ctx, outer)? {
                        return Ok(true);
                    }
                    matched = true;
                    if j.join == JoinType::Anti {
                        done = Some(true);
                    } else if !sink(row)? {
                        done = Some(false);
                    } else if once {
                        done = Some(true);
                    }
                    Ok(done.is_none())
                };
                if let (Some(cache), Some(m)) = (&mut cache, &j.memo) {
                    let start = ctx.instr.and_then(|i| i.now());
                    let key = Key(m.keys.iter().map(|k| eval(k, &lr, ctx, outer)).collect::<PgResult<_>>()?);
                    let rows = match cache.get(&key) {
                        Some(rows) => rows,
                        None => {
                            let mut kept = Vec::new();
                            run(&j.right.plan, ctx, Some(&inside), &mut |r| {
                                kept.push(r);
                                Ok(true)
                            })?;
                            let kept = Rc::new(kept);
                            cache.put(key, kept.clone());
                            kept
                        }
                    };
                    if let Some(instr) = ctx.instr {
                        instr.add(node_key(p) + 2, Instr { loops: 1, rows: rows.len() as u64, total: start.map(|s| s.elapsed()).unwrap_or_default(), cache: cache.counted(), ..Default::default() });
                    }
                    for r in rows.iter() {
                        if !give(r.clone())? {
                            break;
                        }
                    }
                } else {
                    run(&j.right.plan, ctx, Some(&inside), &mut give)?;
                }
                match done {
                    Some(more) => Ok(more),
                    None if !matched && matches!(j.join, JoinType::Left | JoinType::Anti) => sink(null_extend(lr, j.right_width)),
                    None => Ok(true),
                }
            })
        }
        Plan::Gather(g) => crate::parallel::gather(p, g, ctx, outer, sink),
        Plan::SubqueryScan { query, .. } => {
            // the enclosing query is a level of its own for references
            // further out; of its columns, those of LATERAL are visible
            let none: Row = vec![];
            let (parent, row) = levels(outer);
            run(&query.plan, ctx, Some(&Outer { row: row.unwrap_or(&none), parent, lateral: false }), sink)
        }
        Plan::Filter { input, qual } => run(input, ctx, outer, &mut |r| if is_true(Some(qual), &r, ctx, outer)? { sink(r) } else { Ok(true) }),
        Plan::OneTimeFilter { input, qual } => {
            if is_true(Some(qual), &vec![], ctx, outer)? { run(input, ctx, outer, sink) } else { Ok(true) }
        }
        Plan::Lateral { join, left, right, qual, base, right_width, .. } => run(left, ctx, outer, &mut |lr| {
            let (parent, above) = levels(outer);
            let mut seen = above.cloned().unwrap_or_default();
            seen.resize(*base, Datum::Null);
            seen.extend(lr.iter().cloned());
            let mut matched = false;
            let more = run(right, ctx, Some(&Outer { row: &seen, parent, lateral: true }), &mut |rr| {
                crate::interrupt::check_for_interrupts()?;
                let mut row = Vec::with_capacity(lr.len() + rr.len());
                row.extend_from_slice(&lr);
                row.extend(rr);
                if is_true(qual.as_ref(), &row, ctx, outer)? {
                    matched = true;
                    return sink(row);
                }
                Ok(true)
            })?;
            if !more {
                return Ok(false);
            }
            if !matched && *join == JoinType::Left { sink(null_extend(lr, *right_width)) } else { Ok(true) }
        }),
        Plan::NestLoop { join, left, right, qual, left_width, right_width, method } => {
            if let Method::Merge(m) = method {
                return merge_join(*join, left, right, qual.as_ref(), &m.keys, *left_width, *right_width, ctx, outer, sink);
            }
            if !matches!(method, Method::Loop { .. })
                && let Some(q) = qual
                && let Some(keys) = hash_keys(q, *left_width)
            {
                let plan = if let Method::Hash(h) = method { Some(&**h) } else { None };
                return hash_join(p, *join, left, right, q, &keys, plan, *left_width, *right_width, ctx, outer, sink);
            }
            // the right side runs when the left one has a row. Its rows are
            // kept as they come: it may have no end, and LIMIT stop it
            let work_mem = ctx.memory().0;
            if let JoinType::Semi | JoinType::Anti = join {
                let mut inner: Option<Store> = None;
                return run(left, ctx, outer, &mut |lr| {
                    if inner.is_none() {
                        inner = Some(stored(right, ctx, outer)?);
                    }
                    let mut found: Option<Row> = None;
                    inner.as_mut().expect("just loaded").each(&mut |_, rr| {
                        crate::interrupt::check_for_interrupts()?;
                        let mut row = Vec::with_capacity(lr.len() + rr.len());
                        row.extend_from_slice(&lr);
                        row.extend_from_slice(rr);
                        if is_true(qual.as_ref(), &row, ctx, outer)? {
                            found = Some(row);
                        }
                        Ok(found.is_none())
                    })?;
                    match (found, join) {
                        (Some(row), JoinType::Semi) => sink(row),
                        (None, JoinType::Anti) => sink(null_extend(lr, *right_width)),
                        _ => Ok(true),
                    }
                });
            }
            let mut inner: Option<(Store, Vec<bool>)> = None;
            let fill_left = matches!(join, JoinType::Left | JoinType::Full);
            let more = run(left, ctx, outer, &mut |lr| {
                let mut matched = false;
                if inner.is_none() {
                    let (mut rows, mut joined) = (Store::new(work_mem), Vec::new());
                    let more = run(right, ctx, outer, &mut |rr| {
                        let mut row = Vec::with_capacity(lr.len() + rr.len());
                        row.extend_from_slice(&lr);
                        row.extend_from_slice(&rr);
                        rows.push(rr)?;
                        let hit = is_true(qual.as_ref(), &row, ctx, outer)?;
                        joined.push(hit);
                        matched |= hit;
                        if hit { sink(row) } else { Ok(true) }
                    })?;
                    if !more {
                        return Ok(false);
                    }
                    inner = Some((rows, joined));
                    return if !matched && fill_left { sink(null_extend(lr, *right_width)) } else { Ok(true) };
                }
                let (r, right_matched) = inner.as_mut().expect("just loaded");
                let more = r.each(&mut |ri, rr| {
                    crate::interrupt::check_for_interrupts()?;
                    let mut row = Vec::with_capacity(lr.len() + rr.len());
                    row.extend_from_slice(&lr);
                    row.extend_from_slice(rr);
                    if is_true(qual.as_ref(), &row, ctx, outer)? {
                        matched = true;
                        right_matched[ri] = true;
                        return sink(row);
                    }
                    Ok(true)
                })?;
                if !more {
                    return Ok(false);
                }
                if !matched && fill_left { sink(null_extend(lr, *right_width)) } else { Ok(true) }
            })?;
            if !more {
                return Ok(false);
            }
            if matches!(join, JoinType::Right | JoinType::Full) {
                let (r, right_matched) = match inner {
                    Some(i) => i,
                    None => {
                        let r = stored(right, ctx, outer)?;
                        let n = r.len();
                        (r, vec![false; n])
                    }
                };
                let mut rows = r.into_reader()?;
                for m in right_matched {
                    let rr = rows.next()?.expect("as many as before");
                    if m {
                        continue;
                    }
                    let mut row = vec![Datum::Null; *left_width];
                    row.extend(rr);
                    if !sink(row)? {
                        return Ok(false);
                    }
                }
            }
            Ok(true)
        }
        Plan::Agg { input, group_keys, sets, aggs, how } => exec_agg(p, input, group_keys, sets, aggs, how.sorted, ctx, outer, sink),
        Plan::WindowAgg { input, windows, funcs, sorted } => {
            let mut w = crate::node_window::Windows::new(windows, funcs, *sorted, ctx, outer);
            // the run conditions
            let quals: Vec<&BExpr> = windows.iter().flat_map(|w| &w.run).collect();
            let mut wanted = |r: Row| {
                for q in &quals {
                    if !holds(q, &r, ctx, outer)? {
                        return Ok(true);
                    }
                }
                sink(r)
            };
            let sink: &mut Sink = &mut wanted;
            // one partition after the other, if all windows have the same
            let parts = *sorted && windows.len() > 1 && !windows[0].partition.is_empty() && windows.iter().all(|w| w.partition == windows[0].partition);
            let mut key: Vec<Datum> = Vec::new();
            let more = run(input, ctx, outer, &mut |r| {
                if parts {
                    let k = windows[0].partition.iter().map(|e| eval(e, &r, ctx, outer)).collect::<PgResult<Vec<_>>>()?;
                    if k.iter().zip(&key).any(|(a, b)| compare_datums(a, b) != Ordering::Equal) && !w.end(sink)? {
                        return Ok(false);
                    }
                    key = k;
                }
                w.push(r, sink)
            })?;
            Ok(more && w.end(sink)?)
        }
        Plan::Project { input, exprs } if exprs.iter().any(BExpr::returns_set) => run(input, ctx, outer, &mut |r| {
            // ProjectSet: set-returning functions run in lockstep; shorter
            // results are padded with NULLs
            let mut cols: Vec<Result<Option<Datum>, Vec<Datum>>> = Vec::with_capacity(exprs.len());
            for e in exprs {
                cols.push(match e {
                    BExpr::SrfCall { args, .. } if let [BExpr::UserFn { call, args }] = args.as_slice() => {
                        let vals = args.iter().map(|a| eval(a, &r, ctx, outer)).collect::<PgResult<Vec<_>>>()?;
                        Err(crate::functions::call_set(call, &vals, ctx)?)
                    }
                    BExpr::SrfCall { func, args } => {
                        let mut vals = Vec::with_capacity(args.len());
                        for a in args {
                            vals.push(eval(a, &r, ctx, outer)?);
                        }
                        Err(srf_eval(*func, &vals, ctx)?)
                    }
                    other if crate::optimizer::has_volatile(other) => Ok(None),
                    other => Ok(Some(eval(other, &r, ctx, outer)?)),
                });
            }
            let n = cols.iter().filter_map(|c| c.as_ref().err().map(|v| v.len())).max().unwrap_or(0);
            for i in 0..n {
                let mut out = Vec::with_capacity(cols.len());
                for (c, e) in cols.iter().zip(exprs) {
                    out.push(match c {
                        Ok(Some(d)) => d.clone(),
                        // evaluated for each row
                        Ok(None) => eval(e, &r, ctx, outer)?,
                        Err(v) => v.get(i).cloned().unwrap_or(Datum::Null),
                    });
                }
                if !sink(out)? {
                    return Ok(false);
                }
            }
            Ok(true)
        }),
        // only columns: they move, but for those that are there twice
        Plan::Project { input, exprs } => {
            /// A column that is not read again moves
            enum Way {
                Take(usize),
                Copy(usize),
                /// nobody reads it (narrow.rs)
                Null,
                Compute,
            }
            let way = |(i, e): (usize, &BExpr)| match e {
                BExpr::Column(c) if exprs[i + 1..].iter().any(|x| *x == BExpr::Column(*c)) => Way::Copy(*c),
                BExpr::Column(c) => Way::Take(*c),
                BExpr::Const(Datum::Null) => Way::Null,
                BExpr::Cast { expr, from, to, .. } if from == to && matches!(**expr, BExpr::Const(Datum::Null)) && !matches!(to, DataType::Domain(..)) => Way::Null,
                _ => Way::Compute,
            };
            let ways: Vec<Way> = exprs.iter().enumerate().map(way).collect();
            let computed: Vec<usize> = (0..ways.len()).filter(|i| matches!(ways[*i], Way::Compute)).collect();
            run(input, ctx, outer, &mut |mut r| {
                let mut o = Vec::with_capacity(exprs.len());
                if computed.is_empty() {
                    o.extend(ways.iter().map(|w| match w {
                        Way::Take(c) => std::mem::replace(&mut r[*c], Datum::Null),
                        Way::Copy(c) => r[*c].clone(),
                        Way::Null | Way::Compute => Datum::Null,
                    }));
                    return sink(o);
                }
                // (first what reads the row)
                o.resize(exprs.len(), Datum::Null);
                for &i in &computed {
                    o[i] = eval(&exprs[i], &r, ctx, outer)?;
                }
                for (d, w) in o.iter_mut().zip(&ways) {
                    match w {
                        Way::Take(c) => *d = std::mem::replace(&mut r[*c], Datum::Null),
                        Way::Copy(c) => d.clone_from(&r[*c]),
                        Way::Null | Way::Compute => {}
                    }
                }
                sink(o)
            })
        }
        Plan::DistinctOn { input, keys, sorted: true } => {
            let mut last: Option<Vec<Datum>> = None;
            run(input, ctx, outer, &mut |r| {
                if last.as_ref().is_some_and(|l| keys.iter().zip(l).all(|(k, l)| compare_datums(&r[*k], l) == Ordering::Equal)) {
                    return Ok(true);
                }
                last = Some(keys.iter().map(|k| r[*k].clone()).collect());
                sink(r)
            })
        }
        Plan::DistinctOn { input, keys, .. } => {
            let mut seen = Set::default();
            run(input, ctx, outer, &mut |r| {
                let k: Vec<Datum> = keys.iter().map(|&k| r[k].clone()).collect();
                if seen.insert(&k) { sink(r) } else { Ok(true) }
            })
        }
        Plan::Unique { input, width } => {
            let mut seen = Seen::new(*width, ctx.memory().1);
            let more = run(input, ctx, outer, &mut |r| seen.row(r, sink))?;
            seen.count(p, ctx);
            Ok(more && seen.finish(sink)?)
        }
        Plan::Sort { input, keys, presorted, keep } => {
            let bound = ctx.bound.take().filter(|b| b.0 == node_key(p)).map(|b| b.1);
            let mut width = None;
            // keys that are no columns come after the row
            let by: Vec<Option<usize>> = keys.iter().map(|k| if let BExpr::Column(c) = k.expr { Some(c) } else { None }).collect();
            let work_mem = ctx.memory().0;
            let start = |narrow: Narrow, width: usize, done: usize| {
                let mut next = width;
                let columns = keys.iter().zip(&by).map(|(k, c)| {
                    let column = c.unwrap_or_else(|| {
                        next += 1;
                        next - 1
                    });
                    SortColumn { column, desc: k.desc, nulls_first: k.nulls_first }
                });
                let columns: Vec<SortColumn> = columns.collect();
                RowSort::narrow(columns, work_mem, bound.map(|n| n.saturating_sub(done).max(1)), narrow)
            };
            // (the rows of joins are wide)
            let extra = by.iter().filter(|c| c.is_none()).count();
            let slim = |n: usize| {
                let own = by.iter().flatten().copied().chain(n..n + extra);
                Narrow::new(n + extra, keep.as_ref().map(|k| &k[..]), own)
            };
            let mut sort: Option<RowSort> = None;
            let mut count = ctx.instr.map(|_| SortCount::new(*presorted > 0, bound));
            // the rows with the same first keys come together, and are
            // sorted on their own (nodeIncrementalSort.c)
            let mut group: Vec<Datum> = Vec::new();
            let (mut done, mut rows) = (0, 0);
            let more = run(input, ctx, outer, &mut |mut r| {
                let n = *width.get_or_insert(r.len());
                for (key, c) in keys.iter().zip(&by) {
                    if c.is_none() {
                        r.push(eval(&key.expr, &r, ctx, outer)?);
                    }
                }
                only(&mut r[..n], keep);
                let mut new = false;
                if *presorted > 0 {
                    let mut next = n;
                    let first = by[..*presorted].iter().map(|c| {
                        r[c.unwrap_or_else(|| {
                            next += 1;
                            next - 1
                        })]
                        .clone()
                    });
                    let first: Vec<Datum> = first.collect();
                    new = rows > 0 && first.iter().zip(&group).any(|(a, b)| compare_datums(a, b) != Ordering::Equal);
                    if new || rows == 0 {
                        group = first;
                    }
                }
                if new {
                    let s = sort.as_mut().expect("there are rows");
                    if let (Some(c), Some(kb)) = (&mut count, s.disk()) {
                        c.on_disk(kb);
                    }
                    done += rows;
                    rows = 0;
                    if let Some(c) = &mut count {
                        c.row(&r, true);
                    }
                    if !s.finish(&mut |mut r| {
                        r.truncate(n);
                        sink(r)
                    })? {
                        return Ok(false);
                    }
                    sort = None;
                } else if let Some(c) = &mut count {
                    c.row(&r, false);
                }
                rows += 1;
                sort.get_or_insert_with(|| start(slim(n), n, done)).push(r)?;
                Ok(true)
            })?;
            if let (Some(mut c), Some(instr)) = (count, ctx.instr) {
                if let Some(kb) = sort.as_ref().filter(|_| more).and_then(RowSort::disk) {
                    c.on_disk(kb);
                    c.incremental = true;
                }
                instr.add(node_key(p), Instr { sort: c.done(more), ..Default::default() });
            }
            if !more {
                return Ok(false);
            }
            let n = width.unwrap_or(0);
            match &mut sort {
                None => Ok(true),
                Some(s) => s.finish(&mut |mut r| {
                    r.truncate(n);
                    sink(r)
                }),
            }
        }
        Plan::Limit { input, limit, offset } => {
            let mut skip = limit_value(offset, "2201X", "OFFSET", ctx, outer)?.unwrap_or(0);
            let mut left = limit_value(limit, code::INVALID_ROW_COUNT, "LIMIT", ctx, outer)?;
            if left == Some(0) {
                return Ok(true);
            }
            let mut stopped = false;
            if let Some(n) = left {
                let mut below = &**input;
                loop {
                    let input = match below {
                        Plan::Trim { input, .. } | Plan::Project { input, .. } => input,
                        Plan::Gather(g) if g.merge.is_some() => &g.input,
                        _ => break,
                    };
                    if matches!(below, Plan::Project { exprs, .. } if exprs.iter().any(BExpr::returns_set)) {
                        break;
                    }
                    below = input;
                }
                if matches!(below, Plan::Sort { .. }) {
                    ctx.bound.set(Some((node_key(below), skip.saturating_add(n))));
                }
            }
            run(input, ctx, outer, &mut |r| {
                if skip > 0 {
                    skip -= 1;
                    return Ok(true);
                }
                stopped = !sink(r)?;
                if let Some(n) = &mut left {
                    *n -= 1;
                }
                Ok(!stopped && left != Some(0))
            })?;
            Ok(!stopped)
        }
        Plan::LockRows { input, marks, .. } => {
            let Some((storage, txn)) = ctx.rows.transaction() else {
                return pg_err!(code::FEATURE_NOT_SUPPORTED, "rows cannot be locked here");
            };
            if ctx.session.calls.is_read_only()
                && let Some(m) = marks.first()
            {
                return pg_err!("25006", "cannot execute SELECT {} in a read-only transaction", m.strength.name());
            }
            run(input, ctx, outer, &mut |r| match lock_rows(input, marks, r, storage, txn, ctx, outer)? {
                Some(r) => sink(r),
                None => Ok(true),
            })
        }
        Plan::Trim { input, width } => run(input, ctx, outer, &mut |mut r| {
            r.truncate(*width);
            sink(r)
        }),
        Plan::SetOp { op: SetOp::Union, all, left, right, .. } => {
            let mut seen: Option<Seen> = None;
            for side in [left, right] {
                let more = run(side, ctx, outer, &mut |r| match all {
                    true => sink(r),
                    false => seen.get_or_insert_with(|| Seen::new(r.len(), ctx.memory().1)).row(r, sink),
                })?;
                if !more {
                    return Ok(false);
                }
            }
            match seen {
                Some(mut s) => {
                    s.count(p, ctx);
                    s.finish(sink)
                }
                None => Ok(true),
            }
        }
        // (in the order of the left side)
        Plan::SetOp { op, all, left, right, .. } => {
            set_op(*op, *all, left, right, ctx, outer, sink)
        }
    }
}

/// INTERSECT and EXCEPT
/// ExecLockRows() for one row: None if it is left out
fn lock_rows(input: &Plan, marks: &[RowMark], row: Row, storage: &Storage, txn: &Txn, ctx: &ExecCtx, outer: Option<&Outer>) -> PgResult<Option<Row>> {
    let mut row = row;
    for m in marks {
        let mut key: Vec<Datum> = m.key.iter().map(|&k| row[k].clone()).collect();
        let (mut oid, mut unique) = (m.oid, None);
        if let (0, [Datum::Oid(o), Datum::Record(k)]) = (m.oid, key.as_slice()) {
            oid = *o;
            unique = ctx.catalog.table_by_oid(oid).map(|t| t.key_columns());
            key = k.vals.clone();
        }
        // no row of this table
        if key.iter().any(|d| d.is_null()) {
            continue;
        }
        loop {
            match storage.lock_row(txn, oid, &key, m.strength, unique.as_ref().unwrap_or(&m.unique))? {
                RowLock::Done => break,
                RowLock::Gone | RowLock::Own => return Ok(None),
                RowLock::Busy => match m.wait {
                    WaitPolicy::Block => storage.wait(txn)?,
                    WaitPolicy::Skip => return Ok(None),
                    WaitPolicy::Error => {
                        let name = m.table.trim_start_matches(crate::catalog::KEYED);
                        return pg_err!("55P03", "could not obtain lock on row in relation \"{name}\"");
                    }
                },
                RowLock::Changed(latest) => {
                    // EvalPlanQual(): does the latest version still belong
                    // to the result? With several tables, the statement
                    // runs again
                    if !reads_only(input, &m.table) {
                        return Err(crate::storage::serialization_failure());
                    }
                    let mut latest = latest;
                    if m.table.starts_with(crate::catalog::KEYED) {
                        latest.extend(key);
                    }
                    let rows = OneRow { table: &m.table, row: latest, others: ctx.rows };
                    let again = ExecCtx::new(ctx.catalog, &rows, ctx.params, ctx.session);
                    match exec_plan(input, &again, outer)?.pop() {
                        Some(r) => row = r,
                        None => return Ok(None),
                    }
                    break;
                }
            }
        }
    }
    Ok(Some(row))
}

/// Does a query read only this table, once, but for subqueries in its
/// expressions that do not read it?
fn reads_only(p: &Plan, table: &str) -> bool {
    let plain = |e: &BExpr| {
        let mut ok = true;
        e.transform(&mut |x| {
            ok &= !matches!(x, BExpr::SubLink { .. } | BExpr::UserFn { .. });
            None
        });
        ok
    };
    match p {
        Plan::SeqScan { table: t, .. } | Plan::IndexScan { table: t, .. } => t == table,
        Plan::SubqueryScan { query, .. } => reads_only(&query.plan, table),
        Plan::Filter { input, qual } | Plan::OneTimeFilter { input, qual } => plain(qual) && reads_only(input, table),
        Plan::Project { input, exprs } => exprs.iter().all(plain) && reads_only(input, table),
        Plan::Sort { input, .. } | Plan::Trim { input, .. } => reads_only(input, table),
        _ => false,
    }
}

/// A table of which only one row, in its latest version, is there
struct OneRow<'a> {
    table: &'a str,
    row: Row,
    others: &'a dyn RowSource,
}

impl RowSource for OneRow<'_> {
    fn scan(&self, table: &str) -> PgResult<Vec<Row>> {
        if table == self.table { Ok(vec![self.row.clone()]) } else { self.others.scan(table) }
    }
    // the plan checks the index's conditions once more
    fn index_scan(&self, table: &str, index: &str, range: &KeyRange, keep: Option<&[bool]>) -> PgResult<Vec<Row>> {
        if table == self.table { Ok(vec![self.row.clone()]) } else { self.others.index_scan(table, index, range, keep) }
    }
    fn index_scan_all(&self, table: &str, index: &str, ranges: &[KeyRange], keep: Option<&[bool]>) -> PgResult<Vec<Row>> {
        if table == self.table { Ok(vec![self.row.clone()]) } else { self.others.index_scan_all(table, index, ranges, keep) }
    }
    fn bitmap(&self, table: &str, b: &Found, keep: Option<&[bool]>) -> PgResult<(Vec<Row>, Vec<u64>)> {
        if table == self.table { Ok((vec![self.row.clone()], vec![])) } else { self.others.bitmap(table, b, keep) }
    }
    fn index_some(&self, table: &str, index: &str, range: &KeyRange, back: bool, n: usize, keep: Option<&[bool]>) -> PgResult<(Vec<Row>, Option<KeyRange>)> {
        if table == self.table { Ok((vec![self.row.clone()], None)) } else { self.others.index_some(table, index, range, back, n, keep) }
    }
    fn index_only(&self, table: &str, index: &str, range: &KeyRange, back: bool, n: usize) -> PgResult<(Vec<Row>, Option<KeyRange>, bool)> {
        if table == self.table { Ok((vec![self.row.clone()], None, true)) } else { self.others.index_only(table, index, range, back, n) }
    }
    fn transaction(&self) -> Option<(&Storage, &Txn)> {
        self.others.transaction()
    }
}

/// INTERSECT and EXCEPT (nodeSetOp.c): the rows of the right side are counted
/// in a hash table, for those of the left one to look them up. If they are
/// too many, both sides are sorted together
fn set_op(op: SetOp, all: bool, left: &Plan, right: &Plan, ctx: &ExecCtx, outer: Option<&Outer>, sink: &mut Sink) -> PgResult<bool> {
    let limit = ctx.memory().1;
    let intersect = op == SetOp::Intersect;
    let mut counts: Map<usize> = Map::default();
    let mut bytes = 0;
    let mut sort: Option<RowSort> = None;
    run(right, ctx, outer, &mut |mut r| {
        if let Some(s) = &mut sort {
            r.push(Datum::Bool(true));
            s.push(r)?;
            return Ok(true);
        }
        let h = hashing::hash(&r);
        if let Some(i) = counts.find(h, &r) {
            counts.items[i].1 += 1;
            return Ok(true);
        }
        let width = r.len();
        bytes += tuple_len(&r).next_multiple_of(8) + 8;
        counts.insert(h, r, 1);
        if charged(0, counts.len(), 0, bytes) > limit {
            let by = (0..=width).map(|column| SortColumn { column, desc: false, nulls_first: false }).collect();
            let s = sort.insert(RowSort::new(by, limit, None));
            for (mut r, n) in std::mem::take(&mut counts).items {
                r.push(Datum::Bool(true));
                for _ in 1..n {
                    s.push(r.clone())?;
                }
                s.push(r)?;
            }
        }
        Ok(true)
    })?;
    let Some(mut sort) = sort else {
        let mut seen: Option<Seen> = None;
        let more = run(left, ctx, outer, &mut |r| {
            let there = counts.find(hashing::hash(&r), &r).map(|i| &mut counts.items[i].1).filter(|n| **n > 0);
            if there.is_some() != intersect {
                if let (Some(n), true) = (there, all) {
                    *n -= 1;
                }
                return Ok(true);
            }
            if all {
                there.into_iter().for_each(|n| *n -= 1);
                return sink(r);
            }
            seen.get_or_insert_with(|| Seen::new(r.len(), limit)).row(r, sink)
        })?;
        return Ok(more && seen.map_or(Ok(true), |mut s| s.finish(sink))?);
    };
    run(left, ctx, outer, &mut |mut r| {
        r.push(Datum::Bool(false));
        sort.push(r)?;
        Ok(true)
    })?;
    // setop_retrieve_sorted(): the rows that are the same, those of the left
    // side first
    let mut now: Option<(Row, [usize; 2])> = None;
    let out = |(row, [l, r]): (Row, [usize; 2]), sink: &mut Sink| -> PgResult<bool> {
        let n = match (all, intersect) {
            (true, true) => l.min(r),
            (true, false) => l.saturating_sub(r),
            (false, _) => usize::from(l > 0 && (r > 0) == intersect),
        };
        for _ in 0..n {
            if !sink(row.clone())? {
                return Ok(false);
            }
        }
        Ok(true)
    };
    let more = sort.finish(&mut |mut r| {
        let side = usize::from(r.pop() == Some(Datum::Bool(true)));
        if let Some((row, n)) = &mut now
            && row.iter().zip(&r).all(|(a, b)| hashing::same(a, b))
        {
            n[side] += 1;
            return Ok(true);
        }
        let mut n = [0; 2];
        n[side] = 1;
        now.replace((r, n)).map_or(Ok(true), |g| out(g, sink))
    })?;
    match now {
        Some(g) if more => out(g, sink),
        _ => Ok(more),
    }
}

pub fn sort_cmp(a: &Datum, b: &Datum, desc: bool, nulls_first: bool) -> Ordering {
    match (a.is_null(), b.is_null()) {
        (true, true) => Ordering::Equal,
        (true, false) => if nulls_first { Ordering::Less } else { Ordering::Greater },
        (false, true) => if nulls_first { Ordering::Greater } else { Ordering::Less },
        _ => {
            let c = compare_datums(a, b);
            if desc { c.reverse() } else { c }
        }
    }
}

// ----------------------------------------------------------------------
// Aggregation (nodeAgg.c)
// ----------------------------------------------------------------------

/// A pathkey of the presorted-aggregate choice: expression and direction
#[derive(Clone, Copy)]
pub struct PathKey<'a> {
    pub expr: &'a BExpr,
    pub desc: bool,
    pub nulls_first: bool,
}

impl PartialEq for PathKey<'_> {
    fn eq(&self, o: &Self) -> bool {
        self.expr == o.expr && self.desc == o.desc && self.nulls_first == o.nulls_first
    }
}

/// make_pathkeys_for_sortclauses() / append_pathkeys(): constants and
/// repeated expressions are redundant
/// What each node of a bitmap has found, for EXPLAIN ANALYZE
fn bitmap_counts(b: &Bitmap, f: &Found, counts: &mut dyn Iterator<Item = u64>, instr: &Instrumentation) {
    match (b, f) {
        (Bitmap::Index(i), Found::Index(_, ranges)) => {
            if let Some(n) = counts.next() {
                instr.add(i as *const BitmapIndex as usize, Instr { loops: 1, rows: n, searches: ranges.len() as u64, ..Default::default() });
            }
        }
        (Bitmap::And { parts, .. }, Found::And(found)) | (Bitmap::Or { parts, .. }, Found::Or(found)) => {
            instr.add(b as *const Bitmap as usize, Instr { loops: 1, ..Default::default() });
            for (p, f) in parts.iter().zip(found) {
                bitmap_counts(p, f, counts, instr);
            }
        }
        _ => {}
    }
}

/// An ordered index scan, with conditions and a select list over it, that
/// gives its rows one at a time: a merge join stops in the middle of it
struct Steps<'p> {
    /// from the scan outwards
    nodes: Vec<&'p Plan>,
    ranges: std::vec::IntoIter<KeyRange>,
    now: Option<KeyRange>,
    rows: std::vec::IntoIter<Row>,
    batch: usize,
    /// how many rows each node has given
    counts: Vec<u64>,
    searches: u64,
    heap: u64,
}

impl<'p> Steps<'p> {
    /// None: it is something else
    fn new(p: &'p Plan, ctx: &ExecCtx, outer: Option<&Outer>) -> PgResult<Option<Steps<'p>>> {
        let (mut nodes, mut below) = (vec![p], p);
        let ranges = loop {
            match below {
                Plan::Filter { input, .. } => below = input,
                Plan::Project { input, exprs } if !exprs.iter().any(BExpr::returns_set) => below = input,
                Plan::IndexScan { ranges, order: ScanOrder::Forward | ScanOrder::Backward, tree: None, .. } => break ranges,
                _ => return Ok(None),
            }
            nodes.push(below);
        };
        nodes.reverse();
        let mut found = found_ranges(ranges, ctx, outer)?;
        let searches = found.len() as u64;
        if matches!(below, Plan::IndexScan { order: ScanOrder::Backward, .. }) {
            found.reverse();
        }
        let counts = vec![0; nodes.len()];
        Ok(Some(Steps { nodes, ranges: found.into_iter(), now: None, rows: vec![].into_iter(), batch: 10, counts, searches, heap: 0 }))
    }

    fn next(&mut self, ctx: &ExecCtx, outer: Option<&Outer>) -> PgResult<Option<Row>> {
        let Plan::IndexScan { table, index, order, only, rel, .. } = self.nodes[0] else { unreachable!("an index scan") };
        'rows: loop {
            let Some(mut row) = self.rows.next() else {
                let Some(r) = self.now.take().or_else(|| self.ranges.next()) else { return Ok(None) };
                crate::interrupt::check_for_interrupts()?;
                let back = *order == ScanOrder::Backward;
                let rows;
                (rows, self.now) = if *only {
                    let (rows, next, there) = ctx.rows.index_only(table, index, &r, back, self.batch)?;
                    self.heap += if there { rows.len() as u64 } else { 0 };
                    (rows, next)
                } else {
                    ctx.rows.index_some(table, index, &r, back, self.batch, rel.keep.as_deref())?
                };
                self.rows = rows.into_iter();
                self.batch = (self.batch * 4).min(1000);
                continue;
            };
            self.counts[0] += 1;
            for (k, node) in self.nodes.iter().enumerate().skip(1) {
                match node {
                    Plan::Filter { qual, .. } => {
                        if !is_true(Some(qual), &row, ctx, outer)? {
                            continue 'rows;
                        }
                    }
                    Plan::Project { exprs, .. } => row = exprs.iter().map(|e| eval(e, &row, ctx, outer)).collect::<PgResult<_>>()?,
                    _ => unreachable!("as in new()"),
                }
                self.counts[k] += 1;
            }
            return Ok(Some(row));
        }
    }

    /// (for EXPLAIN ANALYZE)
    fn count(&self, ctx: &ExecCtx, total: std::time::Duration) {
        let Some(instr) = ctx.instr else { return };
        for (k, node) in self.nodes.iter().enumerate() {
            let (searches, heap) = if k == 0 { (self.searches, self.heap) } else { (0, 0) };
            instr.add(node_key(node), Instr { loops: 1, rows: self.counts[k], total, searches, heap, ..Default::default() });
        }
    }
}

/// The ranges of an index scan, each once and in their order
fn found_ranges(ranges: &[KeyRangeExpr], ctx: &ExecCtx, outer: Option<&Outer>) -> PgResult<Vec<KeyRange>> {
    let mut found = Vec::new();
    for r in ranges {
        found.extend(eval_range(r, ctx, outer)?);
    }
    if found.len() > 1 {
        // IN (1, 1, 2): scan each distinct key once, in key order
        found.sort_by(|a, b| match (&a.lo, &b.lo) {
            (Some((x, _)), Some((y, _))) => Key(x.clone()).cmp(&Key(y.clone())),
            _ => Ordering::Equal,
        });
        found.dedup();
    }
    Ok(found)
}

/// Do the first rows of it come early, and are they the same if it runs
/// again?
fn starts_early(p: &Plan) -> bool {
    let same = |e: &BExpr| !crate::optimizer::has_volatile(e) && !crate::optimizer::has_sublink(e);
    match p {
        Plan::IndexScan { .. } => true,
        Plan::Filter { input, qual } => same(qual) && starts_early(input),
        Plan::Project { input, exprs } => exprs.iter().all(same) && starts_early(input),
        Plan::IndexNestLoop { left, qual, own, .. } => qual.iter().chain(own).all(same) && starts_early(left),
        Plan::PartNestLoop(j) => j.qual.iter().chain(&j.given).all(same) && starts_early(&j.left),
        Plan::Append(a) => !a.order.is_empty() && a.parts.iter().all(|p| starts_early(&p.plan)),
        _ => false,
    }
}

/// nodeMergeAppend.c. A part runs once for its first rows, if these come
/// early, and once more for all others if these are wanted, too
fn merge_append(order: &[SortKey], parts: &[&AppendPart], row: &dyn Fn(&AppendPart, Row) -> Row, ctx: &ExecCtx, outer: Option<&Outer>, sink: &mut dyn FnMut(Row) -> PgResult<bool>) -> PgResult<bool> {
    const FIRST: usize = 100;
    struct Part {
        rows: crate::spill::StoreReader,
        /// how many it gave already, if there may be more
        more: Option<usize>,
    }
    let mut state: Vec<Part> = Vec::new();
    let mut heads: Vec<Option<(Vec<Datum>, Row)>> = Vec::new();
    let read = |k: usize, skip: usize, first: bool| -> PgResult<Part> {
        let mut store = crate::spill::Store::new(ctx.memory().0);
        let mut n = 0;
        let early = first && ctx.instr.is_none() && starts_early(&parts[k].plan);
        let all = run(&parts[k].plan, ctx, outer, &mut |r| {
            n += 1;
            if n > skip {
                store.push(row(parts[k], r))?;
            }
            Ok(!early || n < FIRST)
        })?;
        Ok(Part { rows: store.into_reader()?, more: (!all).then_some(n) })
    };
    let head = |k: usize, p: &mut Part| -> PgResult<Option<(Vec<Datum>, Row)>> {
        let mut r = p.rows.next()?;
        if r.is_none()
            && let Some(n) = p.more
        {
            *p = read(k, n, false)?;
            r = p.rows.next()?;
        }
        let Some(r) = r else { return Ok(None) };
        let keys = order.iter().map(|o| eval(&o.expr, &r, ctx, outer)).collect::<PgResult<_>>()?;
        Ok(Some((keys, r)))
    };
    for k in 0..parts.len() {
        let mut p = read(k, 0, true)?;
        heads.push(head(k, &mut p)?);
        state.push(p);
    }
    let before = |a: &[Datum], b: &[Datum]| {
        for ((x, y), o) in a.iter().zip(b).zip(order) {
            let c = sort_cmp(x, y, o.desc, o.nulls_first);
            if c != Ordering::Equal {
                return c == Ordering::Less;
            }
        }
        false
    };
    loop {
        crate::interrupt::check_for_interrupts()?;
        let mut best: Option<usize> = None;
        for (k, h) in heads.iter().enumerate() {
            if let Some(h) = h
                && best.is_none_or(|b| heads[b].as_ref().is_some_and(|b| before(&h.0, &b.0)))
            {
                best = Some(k);
            }
        }
        let Some(k) = best else { return Ok(true) };
        let (_, r) = heads[k].take().expect("there is one");
        if !sink(r)? {
            return Ok(false);
        }
        heads[k] = head(k, &mut state[k])?;
    }
}

fn append_pathkeys<'a>(mut target: Vec<PathKey<'a>>, source: impl IntoIterator<Item = PathKey<'a>>) -> Vec<PathKey<'a>> {
    for k in source {
        if matches!(k.expr, BExpr::Const(_)) || target.iter().any(|t| t.expr == k.expr) {
            continue;
        }
        target.push(k);
    }
    target
}

/// The sort an ordered or DISTINCT aggregate wants of its input: its ORDER
/// BY, then with DISTINCT the other arguments (transformDistinctClause())
fn agg_pathkeys(a: &AggSpec) -> Vec<PathKey<'_>> {
    let order = append_pathkeys(vec![], a.order.iter().map(|k| PathKey { expr: &k.expr, desc: k.desc, nulls_first: k.nulls_first }));
    if a.distinct { append_pathkeys(order, a.args.iter().map(|e| PathKey { expr: e, desc: false, nulls_first: false })) } else { order }
}

#[derive(PartialEq)]
enum PathkeysCmp {
    Equal,
    Better1,
    Better2,
    Different,
}

/// compare_pathkeys()
fn compare_pathkeys(a: &[PathKey], b: &[PathKey]) -> PathkeysCmp {
    for (x, y) in a.iter().zip(b) {
        if x != y {
            return PathkeysCmp::Different;
        }
    }
    match a.len().cmp(&b.len()) {
        Ordering::Equal => PathkeysCmp::Equal,
        Ordering::Greater => PathkeysCmp::Better1,
        Ordering::Less => PathkeysCmp::Better2,
    }
}

/// planner.c adjust_group_pathkeys_for_groupagg(): the input sort that
/// serves the most ordered/DISTINCT aggregates, and which aggregates it
/// presorts
pub fn presorted_aggregates<'a>(keys: &'a [BExpr], aggs: &'a [AggSpec]) -> (Vec<PathKey<'a>>, Vec<bool>) {
    let group: Vec<PathKey> = append_pathkeys(vec![], keys.iter().map(|e| PathKey { expr: e, desc: false, nulls_first: false }));
    let mut unprocessed: Vec<usize> = aggs
        .iter()
        .enumerate()
        .filter(|(_, a)| a.sorts())
        // a FILTER is only allowed when the arguments are plain columns or
        // constants
        .filter(|(_, a)| a.filter.is_none() || a.args.iter().all(|e| matches!(e, BExpr::Column(_) | BExpr::Const(_))))
        .map(|(i, _)| i)
        .collect();
    let mut best: Vec<PathKey> = vec![];
    let mut best_aggs: Vec<usize> = vec![];
    while unprocessed.len() > best_aggs.len() {
        let mut curr: Option<Vec<PathKey>> = None;
        let mut indexes = vec![];
        for &i in &unprocessed {
            let pk = append_pathkeys(group.clone(), agg_pathkeys(&aggs[i]));
            match &curr {
                None => {
                    curr = Some(pk);
                    indexes.push(i);
                }
                Some(c) => match compare_pathkeys(c, &pk) {
                    PathkeysCmp::Better2 => {
                        curr = Some(pk);
                        indexes.push(i);
                    }
                    PathkeysCmp::Better1 | PathkeysCmp::Equal => indexes.push(i),
                    PathkeysCmp::Different => {}
                },
            }
        }
        unprocessed.retain(|i| !indexes.contains(i));
        if indexes.len() > best_aggs.len() {
            best_aggs = indexes;
            best = curr.unwrap_or_default();
        }
    }
    let presorted = (0..aggs.len()).map(|i| best_aggs.contains(&i)).collect();
    (best, presorted)
}

/// `in_order`: the input is sorted by the keys, and by what
/// presorted_aggregates() asks for after them: the groups come one after the
/// other
#[allow(clippy::too_many_arguments)]
fn exec_agg(p: &Plan, input: &Plan, keys: &[BExpr], sets: &[Vec<usize>], aggs: &[AggSpec], in_order: bool, ctx: &ExecCtx, outer: Option<&Outer>, sink: &mut Sink) -> PgResult<bool> {
    use crate::node_agg as na;
    /// The states of a group's aggregates; that of a single one needs no
    /// memory of its own
    enum States {
        One([na::PerGroup; 1]),
        Many(Vec<na::PerGroup>),
    }
    impl std::ops::Deref for States {
        type Target = [na::PerGroup];
        fn deref(&self) -> &[na::PerGroup] {
            match self {
                States::One(s) => s,
                States::Many(s) => s,
            }
        }
    }
    impl std::ops::DerefMut for States {
        fn deref_mut(&mut self) -> &mut [na::PerGroup] {
            match self {
                States::One(s) => s,
                States::Many(s) => s,
            }
        }
    }
    /// For aggregates with DISTINCT or ORDER BY
    #[derive(Default)]
    struct Extra {
        /// presorted DISTINCT aggregates: the previous input
        last: Vec<Option<Vec<Datum>>>,
        /// inputs of aggregates that sort for themselves: (sort values,
        /// arguments)
        pending: Vec<Vec<(Vec<Datum>, Vec<Datum>)>>,
        /// the rows of ordered-set aggregates
        sets: Vec<Option<crate::orderedset::Rows>>,
    }
    // find_compatible_agg(): aggregates that do the same with their input
    // share the state
    let owner: Vec<usize> = (0..aggs.len())
        .map(|i| {
            let a = &aggs[i];
            let same = |b: &AggSpec| {
                let (x, y) = (&a.def, &b.def);
                let calls = match (&x.calls, &y.calls) {
                    (None, None) => x.transfn == y.transfn && x.json == y.json,
                    (Some(c), Some(d)) => c.trans == d.trans && !c.writes && !d.writes,
                    _ => false,
                };
                calls && (a.split == Split::Final) == (b.split == Split::Final) && x.transfn_strict == y.transfn_strict && x.trans_type == y.trans_type && x.init == y.init && a.args == b.args && a.distinct == b.distinct && a.filter == b.filter && a.order == b.order && a.within == b.within && a.arg_type == b.arg_type
            };
            aggs[..i].iter().position(same).filter(|_| !a.args.iter().any(crate::optimizer::has_volatile)).unwrap_or(i)
        })
        .collect();
    // (Agg of the states that partial aggregates made)
    let advance_one = |a: &AggSpec, g: &mut na::PerGroup, args: &[Datum]| match a.split {
        Split::Final => na::combine(&a.def, g, &args[0], &a.arg_type, ctx),
        _ => na::advance(&a.def, g, args, &a.arg_type, ctx),
    };
    struct Group {
        states: States,
        extra: Option<Box<Extra>>,
    }
    // (each grouping set would need an order of its own)
    let (sort, presorted) = if sets.is_empty() { presorted_aggregates(keys, aggs) } else { (vec![], vec![false; aggs.len()]) };
    let keys = if sets.is_empty() { keys } else { &keys[..keys.len() - 1] };
    let whole = [(0..keys.len()).collect::<Vec<usize>>()];
    let each: &[Vec<usize>] = if sets.is_empty() { &whole } else { sets };
    let mut sorted: Option<(usize, RowSort)> = None;
    let sort = if in_order { vec![] } else { sort };
    if !sort.is_empty() {
        // the Sort below the Agg node
        run(input, ctx, outer, &mut |mut r| {
            let n = r.len();
            for p in &sort {
                r.push(eval(p.expr, &r, ctx, outer)?);
            }
            let (_, s) = sorted.get_or_insert_with(|| {
                let by = sort.iter().enumerate().map(|(i, p)| SortColumn { column: n + i, desc: p.desc, nulls_first: p.nulls_first });
                (n, RowSort::new(by.collect(), ctx.memory().0, None))
            });
            s.push(r)?;
            Ok(true)
        })?;
    }
    let extras = aggs.iter().any(|a| a.sorts() || a.def.set.is_some());
    // (DESC, NULLS FIRST) of the arguments of ordered-set aggregates
    let set_order: Vec<Vec<(bool, bool)>> = aggs.iter().map(|a| if a.def.set.is_some() { a.order.iter().map(|k| (k.desc, k.nulls_first)).collect() } else { vec![] }).collect();
    let new_group = || Group {
        states: match aggs {
            [a] => States::One([na::initialize(&a.def)]),
            aggs => States::Many(aggs.iter().map(|a| na::initialize(&a.def)).collect()),
        },
        extra: extras.then(|| Box::new(Extra { last: vec![None; aggs.len()], pending: vec![Vec::new(); aggs.len()], sets: aggs.iter().map(|_| None).collect() })),
    };
    let same = |a: &[Datum], b: &[Datum]| a.iter().zip(b).all(|(x, y)| (x.is_null() && y.is_null()) || (!x.is_null() && !y.is_null() && compare_datums(x, y) == Ordering::Equal));
    let finish = |n: usize, k: Key, mut g: Group| -> PgResult<Row> {
        for (i, a) in aggs.iter().enumerate() {
            let mut inputs = g.extra.as_mut().map_or_else(Vec::new, |e| std::mem::take(&mut e.pending[i]));
            if inputs.is_empty() {
                continue;
            }
            let dirs: Vec<(bool, bool)> = agg_pathkeys(a).iter().map(|k| (k.desc, k.nulls_first)).collect();
            inputs.sort_by(|x, y| {
                for (n, (desc, nf)) in dirs.iter().enumerate() {
                    let c = sort_cmp(&x.0[n], &y.0[n], *desc, *nf);
                    if c != Ordering::Equal {
                        return c;
                    }
                }
                Ordering::Equal
            });
            let mut prev: Option<Vec<Datum>> = None;
            for (_, args) in inputs {
                if a.distinct {
                    if prev.as_ref().is_some_and(|p| same(p, &args)) {
                        continue;
                    }
                    prev = Some(args.clone());
                }
                advance_one(a, &mut g.states[i], &args)?;
            }
        }
        let mut row = k.0;
        if !sets.is_empty() {
            let mut all = vec![Datum::Null; keys.len()];
            for (&i, d) in each[n].iter().zip(row) {
                all[i] = d;
            }
            all.push(Datum::Int4(n as i32));
            row = all;
        }
        // (direct arguments are over the GROUP BY columns, and those that
        // depend on them, which ANY_VALUE() has)
        let first = row.len();
        row.resize(first + aggs.len(), Datum::Null);
        for (i, a) in aggs.iter().enumerate() {
            if a.def.set.is_none() {
                let direct = a.direct.iter().map(|e| eval(e, &row, ctx, outer)).collect::<PgResult<_>>()?;
                if a.split == Split::Partial {
                    row[first + i] = na::partial(&g.states[owner[i]]);
                    continue;
                }
                row[first + i] = na::finalize(&a.def, &g.states[owner[i]], direct, &a.arg_type, ctx)?;
            }
        }
        for (i, a) in aggs.iter().enumerate().filter(|(i, a)| a.def.set.is_some() && owner[*i] == *i) {
            let (mut finals, mut places) = (vec![], vec![]);
            for (j, b) in aggs.iter().enumerate().filter(|(j, _)| owner[*j] == i) {
                if let Some(f) = b.def.set {
                    finals.push((f, b.direct.iter().map(|e| eval(e, &row, ctx, outer)).collect::<PgResult<_>>()?));
                    places.push(first + j);
                }
            }
            let rows = g.extra.as_mut().and_then(|e| e.sets[i].take());
            for (place, d) in places.into_iter().zip(crate::orderedset::finish(rows, &finals, &set_order[i], &a.arg_type)?) {
                row[place] = d;
            }
        }
        Ok(row)
    };
    let mut groups: Vec<Map<Group>> = each.iter().map(|_| Map::default()).collect();
    // if the groups take too much memory, the rows of new ones are sorted
    // on disk and grouped later (agg_refill_hash_table() reads them back in
    // partitions). They have the grouping set and its keys at their end
    let hash_mem = if in_order || keys.is_empty() { f64::INFINITY } else { ctx.memory().1 };
    let (mut used, mut tuples) = (0isize, 0usize);
    let own = 2 * size_of::<(Vec<Datum>, Group)>() + 40 + (keys.len() + aggs.len()) * size_of::<Datum>() + if aggs.len() > 1 { aggs.len() * size_of::<na::PerGroup>() } else { 0 };
    let width = std::cell::Cell::new(0);
    let mut later: Option<RowSort> = None;
    let mut reads: std::collections::BTreeSet<usize> = Default::default();
    for a in aggs {
        reads.extend(a.args.iter().chain(&a.filter).chain(a.order.iter().map(|k| &k.expr)).flat_map(crate::rewrite::row_columns));
    }
    let reads: Kept = Some(Arc::new(reads.into_iter().collect()));
    // what each aggregate gets of the row: its arguments, and what it sorts
    // them by (process_ordered_aggregate_*(): by themselves for DISTINCT)
    let input_of = |i: usize, r: &Row| -> PgResult<Option<(Vec<Datum>, Vec<Datum>)>> {
        let a = &aggs[i];
        if owner[i] != i {
            return Ok(None);
        }
        if let Some(f) = &a.filter
            && !holds(f, r, ctx, outer)?
        {
            return Ok(None);
        }
        let mut args = Vec::with_capacity(a.args.len());
        for e in &a.args {
            args.push(eval(e, r, ctx, outer)?);
        }
        let sort_vals = if presorted[i] || !a.sorts() {
            vec![]
        } else {
            agg_pathkeys(a).iter().map(|k| eval(k.expr, r, ctx, outer)).collect::<PgResult<_>>()?
        };
        Ok(Some((sort_vals, args)))
    };
    let add = |g: &mut Group, i: usize, sort_vals: Vec<Datum>, args: Vec<Datum>| -> PgResult<()> {
        let a = &aggs[i];
        if a.def.set.is_some() {
            // ordered_set_transition(): without the NULLs, but
            // ordered_set_transition_multi() has them
            if a.def.transfn == "ordered_set_transition" && args[0].is_null() {
                return Ok(());
            }
            let rows = &mut g.extra.as_mut().expect("it keeps its rows").sets[i];
            return rows.get_or_insert_with(|| crate::orderedset::Rows::new(&set_order[i], ctx.memory().0)).push(args);
        }
        if presorted[i] || !a.sorts() {
            if a.distinct {
                // presorted: duplicates are adjacent
                let last = &mut g.extra.as_mut().expect("it has a DISTINCT").last[i];
                if last.as_ref().is_some_and(|p| same(p, &args)) {
                    return Ok(());
                }
                *last = Some(args.clone());
            }
            return advance_one(a, &mut g.states[i], &args);
        }
        // sorted at the end, without the duplicates
        g.extra.as_mut().expect("it sorts its inputs").pending[i].push((sort_vals, args));
        Ok(())
    };
    // a row for one group
    let feed = |g: &mut Group, r: &Row| -> PgResult<()> {
        for (i, a) in aggs.iter().enumerate() {
            if owner[i] != i {
                continue;
            }
            if let ([BExpr::Column(c)], false, true, None) = (a.args.as_slice(), a.distinct, presorted[i] || a.order.is_empty(), &a.filter) {
                advance_one(a, &mut g.states[i], std::slice::from_ref(&r[*c]))?;
            } else if let Some((sort_vals, args)) = input_of(i, r)? {
                add(g, i, sort_vals, args)?;
            }
        }
        Ok(())
    };
    // keys that are columns stay where they are
    let columns: Option<Vec<usize>> = keys.iter().map(|k| if let BExpr::Column(c) = k { Some(*c) } else { None }).collect();
    let mut values: Vec<Datum> = Vec::new();
    // one group at a time: the rows come sorted, or all are of one
    let single = in_order || sets.is_empty() && keys.is_empty();
    let mut now: Option<(Vec<Datum>, Group)> = None;
    let slim: std::cell::OnceCell<Narrow> = Default::default();
    // a row, of one grouping set if there are several, for later
    let put_off = |later: &mut RowSort, r: &Row, n: usize, all: &mut dyn Iterator<Item = Datum>| {
        let slim = slim.get_or_init(|| Narrow::new(r.len(), reads.as_ref().map(|k| &k[..]), std::iter::empty()));
        let mut row = Vec::with_capacity(r.len() + 1 + keys.len());
        row.extend_from_slice(r);
        only(&mut row, &reads);
        let mut row = slim.pack(row);
        row.reserve_exact(1 + keys.len());
        row.push(Datum::Int4(n as i32));
        row.extend(all);
        later.push(row)
    };
    let mut advance = |r: Row| -> PgResult<bool> {
        let before = if hash_mem.is_finite() { crate::memory::used() } else { 0 };
        width.set(r.len());
        if sets.is_empty() {
            if columns.is_none() {
                values.clear();
                for e in keys {
                    values.push(eval(e, &r, ctx, outer)?);
                }
            }
            let key = |i: usize| columns.as_ref().map_or_else(|| &values[i], |c| &r[c[i]]);
            let is_key = |k: &[Datum]| k.iter().enumerate().all(|(i, d)| hashing::same(d, key(i)));
            if single {
                if !now.as_ref().is_some_and(|(k, _)| is_key(k)) {
                    if let Some((k, g)) = now.take()
                        && !sink(finish(0, Key(k), g)?)?
                    {
                        return Ok(false);
                    }
                    now = Some(((0..keys.len()).map(|i| key(i).clone()).collect(), new_group()));
                }
                feed(&mut now.as_mut().expect("just made").1, &r)?;
                return Ok(true);
            }
            let groups = &mut groups[0];
            let h = hashing::finish((0..keys.len()).fold(hashing::SEED, |h, i| hashing::add(h, key(i))));
            let place = match groups.place(h, is_key) {
                Some(p) => p,
                None => {
                    if let Some(later) = &mut later {
                        put_off(later, &r, 0, &mut (0..keys.len()).map(|i| key(i).clone()))?;
                        return Ok(true);
                    }
                    // (the results will come after them)
                    let mut k = Vec::with_capacity(keys.len() + aggs.len());
                    k.extend((0..keys.len()).map(|i| key(i).clone()));
                    tuples += tuple_len(&k).next_multiple_of(8) + 16 * aggs.len();
                    groups.insert(h, k, new_group())
                }
            };
            feed(&mut groups.items[place].1, &r)?;
        } else {
            let mut k = Vec::with_capacity(keys.len());
            for e in keys {
                k.push(eval(e, &r, ctx, outer)?);
            }
            let inputs = (0..aggs.len()).map(|i| input_of(i, &r)).collect::<PgResult<Vec<_>>>()?;
            for (n, (set, groups)) in each.iter().zip(groups.iter_mut()).enumerate() {
                let key: Vec<Datum> = set.iter().map(|&i| k[i].clone()).collect();
                let h = hashing::hash(&key);
                let place = match (groups.find(h, &key), &mut later) {
                    (Some(p), _) => p,
                    (None, Some(later)) => {
                        let mut all = vec![Datum::Null; keys.len()];
                        set.iter().zip(key).for_each(|(&i, d)| all[i] = d);
                        put_off(later, &r, n, &mut all.into_iter())?;
                        continue;
                    }
                    (None, None) => {
                        tuples += tuple_len(&key).next_multiple_of(8) + 16 * aggs.len();
                        groups.insert(h, key, new_group())
                    }
                };
                let g = &mut groups.items[place].1;
                for (i, input) in inputs.iter().enumerate() {
                    if let Some((sort_vals, args)) = input {
                        add(g, i, sort_vals.clone(), args.clone())?;
                    }
                }
            }
        }
        if hash_mem.is_finite() && later.is_none() {
            used += crate::memory::used() - before;
            if charged(used, groups.iter().map(Map::len).sum(), own, tuples) > hash_mem {
                let width = slim.get_or_init(|| Narrow::new(width.get(), reads.as_ref().map(|k| &k[..]), std::iter::empty())).len();
                let by = (width..=width + keys.len()).map(|column| SortColumn { column, desc: false, nulls_first: false }).collect();
                later = Some(RowSort::new(by, hash_mem, None));
            }
        }
        Ok(true)
    };
    let more = if sort.is_empty() {
        run(input, ctx, outer, &mut advance)?
    } else if let Some((n, mut s)) = sorted {
        s.finish(&mut |mut r| {
            r.truncate(n);
            advance(r)
        })?
    } else {
        true
    };
    if !more {
        return Ok(false);
    }
    // plain aggregation over an empty input still yields one row
    // (and so does an empty grouping set)
    for (set, groups) in each.iter().zip(groups.iter_mut()) {
        if set.is_empty() && groups.len() == 0 && now.is_none() {
            groups.insert(0, vec![], new_group());
        }
    }
    if let Some((k, g)) = now {
        return sink(finish(0, Key(k), g)?);
    }
    let mut later = later;
    if let (Some(instr), false) = (ctx.instr, in_order || keys.is_empty()) {
        let batches = 1 + u64::from(later.as_ref().is_some_and(|l| !l.is_empty()));
        instr.add(node_key(p), Instr { hash: [batches, 24576 + charged(used, groups.iter().map(Map::len).sum(), own, tuples) as u64, later.as_ref().and_then(RowSort::disk).unwrap_or(0)], ..Default::default() });
    }
    // the empty ones first, then those with the most keys, as MixedAggregate
    // has them
    let mut order: Vec<(usize, Map<Group>)> = groups.into_iter().enumerate().collect();
    order.sort_by_key(|(n, _)| if each[*n].is_empty() { 0 } else { usize::MAX - each[*n].len() });
    for (n, groups) in order {
        let mut items = groups.items;
        // (no order is promised, but a few groups are easier to read in one)
        if items.len() <= 10000 {
            items.sort_by(|a, b| a.0.iter().zip(&b.0).map(|(x, y)| compare_datums(x, y)).find(|c| *c != Ordering::Equal).unwrap_or(Ordering::Equal));
        }
        for (k, g) in items {
            if !sink(finish(n, Key(k), g)?)? {
                return Ok(false);
            }
        }
    }
    let Some(mut later) = later.take() else { return Ok(true) };
    // the others, one after the other
    let slim = slim.get_or_init(|| Narrow::new(width.get(), None, std::iter::empty()));
    let width = slim.len();
    let mut now: Option<(Vec<Datum>, Group)> = None;
    let key_of = |k: Vec<Datum>| -> (usize, Key) {
        let n = k[0].as_i64().unwrap_or(0) as usize;
        (n, if sets.is_empty() { Key(k[1..].to_vec()) } else { Key(each[n].iter().map(|&i| k[i + 1].clone()).collect()) })
    };
    let more = later.finish(&mut |mut r| {
        let k = r.split_off(width);
        let r = slim.unpack(r);
        if now.as_ref().is_some_and(|(have, _)| have.iter().zip(&k).any(|(a, b)| compare_datums(a, b) != Ordering::Equal)) {
            let (k, g) = now.take().expect("tested");
            let (n, k) = key_of(k);
            if !sink(finish(n, k, g)?)? {
                return Ok(false);
            }
        }
        feed(&mut now.get_or_insert_with(|| (k, new_group())).1, &r)?;
        Ok(true)
    })?;
    match now {
        Some((k, g)) if more => {
            let (n, k) = key_of(k);
            sink(finish(n, k, g)?)
        }
        _ => Ok(more),
    }
}

// ----------------------------------------------------------------------
// Expression evaluation
// ----------------------------------------------------------------------

/// The same without a copy, if the value is there already
#[inline]
fn eval_ref<'a>(e: &'a BExpr, row: &'a Row, ctx: &ExecCtx, outer: Option<&Outer>) -> PgResult<Cow<'a, Datum>> {
    match e {
        BExpr::Column(i) => Ok(Cow::Borrowed(&row[*i])),
        BExpr::Const(d) => Ok(Cow::Borrowed(d)),
        e => eval(e, row, ctx, outer).map(Cow::Owned),
    }
}

pub fn eval(e: &BExpr, row: &Row, ctx: &ExecCtx, outer: Option<&Outer>) -> PgResult<Datum> {
    // every loop over rows comes through here
    crate::interrupt::check_for_interrupts()?;
    match e {
        BExpr::Const(d) => Ok(d.clone()),
        BExpr::Ctid => match ctx.ctid.borrow().clone() {
            Datum::Null => pg_err!(code::FEATURE_NOT_SUPPORTED, "ctid is not implemented here yet"),
            d => Ok(d),
        },
        BExpr::TableOid => Ok(Datum::Oid(ctx.tableoid.get())),
        BExpr::Column(i) => Ok(row[*i].clone()),
        BExpr::WindowRef(k) => Ok(crate::node_window::window_ref(row, *k)),
        BExpr::Grouping { set, masks, .. } => match eval(set, row, ctx, outer)? {
            Datum::Int4(n) => Ok(Datum::Int4(masks[n as usize])),
            _ => Ok(Datum::Null),
        },
        BExpr::SubValue(k) => Ok(ctx.subvalues.borrow().last().map_or(Datum::Null, |r| r[*k].clone())),
        BExpr::OuterColumn { levels_up, index } => {
            let mut o = levels(outer).0;
            for _ in 1..*levels_up {
                o = levels(o.and_then(|x| x.parent)).0;
            }
            Ok(o.map(|x| x.row[*index].clone()).unwrap_or(Datum::Null))
        }
        BExpr::Param(i) => ctx
            .params
            .get(*i)
            .cloned()
            .ok_or_else(|| PgError::new(code::UNDEFINED_PARAMETER, format!("there is no parameter ${}", i + 1))),
        BExpr::Arith { op, ty, left, right } => {
            let l = eval_ref(left, row, ctx, outer)?;
            let r = eval_ref(right, row, ctx, outer)?;
            if l.is_null() || r.is_null() {
                return Ok(Datum::Null);
            }
            arith(*op, ty, &l, &r)
        }
        BExpr::Collated { expr, ctype: crate::collate::Ctype::Unknown, what } => match eval(expr, row, ctx, outer)? {
            Datum::Null => Ok(Datum::Null),
            _ => Err(crate::collate::undetermined(what)),
        },
        BExpr::Collated { expr, ctype, .. } => crate::collate::with_ctype(*ctype, || eval(expr, row, ctx, outer)),
        BExpr::Neg { ty, expr } => {
            let v = eval(expr, row, ctx, outer)?;
            if v.is_null() {
                return Ok(v);
            }
            if ty.is_integer() {
                let i = v.as_i64().unwrap();
                make_int(i.checked_neg().ok_or_else(|| int_range(ty))?, ty)
            } else if ty.is_decimal() {
                Ok(Datum::Numeric(v.as_numeric().unwrap().neg()))
            } else {
                Ok(make_float(-v.as_f64().unwrap(), ty))
            }
        }
        BExpr::Cmp { op, left, right } => {
            let l = eval_ref(left, row, ctx, outer)?;
            let r = eval_ref(right, row, ctx, outer)?;
            if l.is_null() || r.is_null() {
                return Ok(Datum::Null);
            }
            let c = match (&*l, &*r) {
                (Datum::Record(a), Datum::Record(b)) => crate::adt::rowtypes::compare(a, b)?,
                _ => compare_datums(&l, &r),
            };
            Ok(Datum::Bool(match op {
                CmpOp::Eq => c == Ordering::Equal,
                CmpOp::Ne => c != Ordering::Equal,
                CmpOp::Lt => c == Ordering::Less,
                CmpOp::Le => c != Ordering::Greater,
                CmpOp::Gt => c == Ordering::Greater,
                CmpOp::Ge => c != Ordering::Less,
            }))
        }
        BExpr::Concat(l, r) => {
            let l = eval(l, row, ctx, outer)?;
            let r = eval(r, row, ctx, outer)?;
            match (l.to_text(), r.to_text()) {
                (Some(a), Some(b)) => {
                    crate::memory::check_alloc_size(a.len() + b.len())?;
                    Ok(Datum::Text(a + &b))
                }
                _ => Ok(Datum::Null),
            }
        }
        BExpr::And(l, r) => {
            let a = eval(l, row, ctx, outer)?;
            if a == Datum::Bool(false) {
                return Ok(a);
            }
            let b = eval(r, row, ctx, outer)?;
            Ok(match (a, b) {
                (_, Datum::Bool(false)) => Datum::Bool(false),
                (Datum::Bool(true), Datum::Bool(true)) => Datum::Bool(true),
                _ => Datum::Null,
            })
        }
        BExpr::Or(l, r) => {
            let a = eval(l, row, ctx, outer)?;
            if a == Datum::Bool(true) {
                return Ok(a);
            }
            let b = eval(r, row, ctx, outer)?;
            Ok(match (a, b) {
                (_, Datum::Bool(true)) => Datum::Bool(true),
                (Datum::Bool(false), Datum::Bool(false)) => Datum::Bool(false),
                _ => Datum::Null,
            })
        }
        BExpr::Not(x) => Ok(match eval(x, row, ctx, outer)? {
            Datum::Bool(b) => Datum::Bool(!b),
            _ => Datum::Null,
        }),
        BExpr::IsNull { expr, negated } => Ok(Datum::Bool(eval_ref(expr, row, ctx, outer)?.is_null() != *negated)),
        BExpr::IsBool { expr, value, negated } => {
            let v = eval(expr, row, ctx, outer)?;
            let r = match (value, &v) {
                (None, Datum::Null) => true,
                (Some(b), Datum::Bool(x)) => b == x,
                _ => false,
            };
            Ok(Datum::Bool(r != *negated))
        }
        BExpr::IsDistinct { left, right, negated } => {
            let l = eval_ref(left, row, ctx, outer)?;
            let r = eval_ref(right, row, ctx, outer)?;
            let distinct = match (l.is_null(), r.is_null()) {
                (true, true) => false,
                (true, false) | (false, true) => true,
                _ => compare_datums(&l, &r) != Ordering::Equal,
            };
            Ok(Datum::Bool(distinct != *negated))
        }
        BExpr::InList { expr, list, negated } => {
            let v = eval_ref(expr, row, ctx, outer)?;
            if v.is_null() {
                return Ok(Datum::Null);
            }
            let mut saw_null = false;
            for x in list {
                let d = eval_ref(x, row, ctx, outer)?;
                if d.is_null() {
                    saw_null = true;
                } else if compare_datums(&v, &d) == Ordering::Equal {
                    return Ok(Datum::Bool(!*negated));
                }
            }
            Ok(if saw_null { Datum::Null } else { Datum::Bool(*negated) })
        }
        BExpr::Like { expr, pattern, case_insensitive, negated } => {
            let v = eval_ref(expr, row, ctx, outer)?;
            let p = eval_ref(pattern, row, ctx, outer)?;
            let (Some(v), Some(p)) = (v.to_text(), p.to_text()) else { return Ok(Datum::Null) };
            let m = crate::adt::like::like(&v, &p, *case_insensitive)?;
            Ok(Datum::Bool(m != *negated))
        }
        BExpr::Case { whens, else_expr } => {
            for (c, r) in whens {
                if eval(c, row, ctx, outer)? == Datum::Bool(true) {
                    return eval(r, row, ctx, outer);
                }
            }
            match else_expr {
                Some(e) => eval(e, row, ctx, outer),
                None => Ok(Datum::Null),
            }
        }
        BExpr::Secure { expr, .. } => eval(expr, row, ctx, outer),
        BExpr::Domain { expr, checks } => {
            let v = eval(expr, row, ctx, outer)?;
            checks.run(&v, ctx)?;
            Ok(v)
        }
        BExpr::Cast { expr, from, to, explicit } => {
            let v = eval(expr, row, ctx, outer)?;
            // int48() and int28()
            if let (Datum::Int4(_) | Datum::Int2(_), DataType::Int8) = (&v, to) {
                return Ok(Datum::Int8(v.as_i64().expect("a number")));
            }
            if matches!(to, DataType::Reg(_)) && !v.is_null() && (from.is_string() || *from == DataType::Unknown) {
                return crate::syscat::datum_in(ctx.catalog, ctx.session, &v.to_text().unwrap_or_default(), to);
            }
            cast_datum(v, from, to, *explicit)
        }
        BExpr::ArrayCons { items, elem } => {
            let mut vals = Vec::with_capacity(items.len());
            for x in items {
                vals.push(eval(x, row, ctx, outer)?);
            }
            Ok(crate::types::ArrayVal::new(vals, elem))
        }
        BExpr::Subscript { expr, index } => {
            let a = eval(expr, row, ctx, outer)?;
            let i = eval(index, row, ctx, outer)?;
            match (a, i.as_i64()) {
                (Datum::Array(a), Some(i)) => Ok(a.get(i)),
                (Datum::Geo(g), Some(i)) => Ok(crate::adt::geo::element(&g, i)),
                // name[i]: its bytes, from 0 to NAMEDATALEN - 1
                (Datum::Text(s), Some(i)) if (0..64).contains(&i) => {
                    Ok(Datum::Text(s.as_bytes().get(i as usize).map(|b| (*b as char).to_string()).unwrap_or_default()))
                }
                _ => Ok(Datum::Null),
            }
        }
        BExpr::ScalarArrayOp { op, left, right, all } => {
            let l = eval(left, row, ctx, outer)?;
            let r = eval(right, row, ctx, outer)?;
            let Datum::Array(a) = r else { return Ok(Datum::Null) };
            if a.items.is_empty() {
                return Ok(Datum::Bool(*all));
            }
            if l.is_null() {
                return Ok(Datum::Null);
            }
            let mut saw_null = false;
            for d in &a.items {
                if d.is_null() {
                    saw_null = true;
                    continue;
                }
                let c = compare_datums(&l, d);
                let m = match op {
                    CmpOp::Eq => c == Ordering::Equal,
                    CmpOp::Ne => c != Ordering::Equal,
                    CmpOp::Lt => c == Ordering::Less,
                    CmpOp::Le => c != Ordering::Greater,
                    CmpOp::Gt => c == Ordering::Greater,
                    CmpOp::Ge => c != Ordering::Less,
                };
                if m != *all {
                    return Ok(Datum::Bool(m));
                }
            }
            Ok(if saw_null { Datum::Null } else { Datum::Bool(*all) })
        }
        // ExecEvalScalarArrayOp()
        BExpr::ArrayTest { left, right, test, all } => {
            let l = eval(left, row, ctx, outer)?;
            let Datum::Array(a) = eval(right, row, ctx, outer)? else { return Ok(Datum::Null) };
            let mut pair = vec![l, Datum::Null];
            let mut saw_null = false;
            for d in &a.items {
                pair[1] = d.clone();
                match eval(test, &pair, ctx, outer)? {
                    Datum::Bool(m) if m != *all => return Ok(Datum::Bool(m)),
                    Datum::Bool(_) => {}
                    _ => saw_null = true,
                }
            }
            Ok(if saw_null { Datum::Null } else { Datum::Bool(*all) })
        }
        BExpr::Regex { expr, pattern, case_insensitive, negated } => {
            let v = eval(expr, row, ctx, outer)?;
            let p = eval(pattern, row, ctx, outer)?;
            let (Some(v), Some(p)) = (v.to_text(), p.to_text()) else { return Ok(Datum::Null) };
            let m = regex_match(&v, &p, *case_insensitive)?;
            Ok(Datum::Bool(m != *negated))
        }
        BExpr::UserFn { call, args } => {
            let vals = args.iter().map(|a| eval(a, row, ctx, outer)).collect::<PgResult<Vec<_>>>()?;
            crate::functions::call_scalar(call, &vals, ctx)
        }
        BExpr::Context { expr, context } => eval(expr, row, ctx, outer).map_err(|e| e.with_context(context.clone())),
        BExpr::Row(items, info) => {
            let mut vals = Vec::with_capacity(items.len());
            for i in items {
                vals.push(eval(i, row, ctx, outer)?);
            }
            if info.nullable && vals.iter().all(|v| v.is_null()) {
                return Ok(Datum::Null);
            }
            Ok(match info.typ {
                0 => crate::types::RecordVal::datum(vals, info.desc.clone()),
                t => crate::types::RecordVal::of_type(vals, t),
            })
        }
        BExpr::Field { expr, index } => Ok(match eval(expr, row, ctx, outer)? {
            Datum::Record(r) => r.vals.get(*index).cloned().unwrap_or(Datum::Null),
            _ => Datum::Null,
        }),
        BExpr::FieldStore { expr, index, value, typ } => {
            let mut vals = match eval(expr, row, ctx, outer)? {
                Datum::Record(r) => r.vals.clone(),
                _ => vec![Datum::Null; crate::pgtype::row_desc(*typ).map_or(0, |d| d.len())],
            };
            let v = eval(value, row, ctx, outer)?;
            if let Some(x) = vals.get_mut(*index) {
                *x = v;
            }
            Ok(crate::types::RecordVal::of_type(vals, *typ))
        }
        BExpr::ElementStore { expr, index, value, elem_oid } => {
            let old = eval(expr, row, ctx, outer)?;
            let i = eval(index, row, ctx, outer)?.as_i64();
            let v = eval(value, row, ctx, outer)?;
            let Some(i) = i else {
                return pg_err!(code::NULL_VALUE_NOT_ALLOWED, "array subscript in assignment must not be null");
            };
            // array_set_element(): a value of fixed length stays as it is if
            // it or the new part is NULL
            if *elem_oid == 0 {
                return match &old {
                    Datum::Geo(g) if !v.is_null() => crate::adt::geo::with_element(g, i, &v),
                    _ => Ok(old),
                };
            }
            let mut a = match old {
                Datum::Array(a) => a,
                _ => std::sync::Arc::new(crate::types::ArrayVal { lower: i as i32, items: vec![], elem_oid: *elem_oid, vector: false, dims: None }),
            };
            crate::adt::arrays::set_element(&mut a, &[i as i32], v)?;
            Ok(Datum::Array(a))
        }
        // ExecEvalRowNullInt()
        BExpr::RowIsNull { expr, not } => Ok(Datum::Bool(match eval(expr, row, ctx, outer)? {
            Datum::Record(r) => r.vals.iter().all(|v| v.is_null() != *not),
            v => v.is_null() != *not,
        })),
        BExpr::JsonConv { conv, args, ty } => {
            let mut vals = Vec::with_capacity(args.len());
            for a in args {
                vals.push(eval(a, row, ctx, outer)?);
            }
            crate::adt::json::convert(*conv, &vals, ty)
        }
        BExpr::SqlJson { op, args, .. } => {
            let arg = |i: usize| eval(&args[i], row, ctx, outer);
            // a column of JSON_TABLE(), of the row's item
            let column = |i: usize, item: &Datum| match &args[i] {
                BExpr::SqlJson { op, args, .. } if matches!(**op, crate::sqljson::JsonOp::Func(_)) => {
                    let crate::sqljson::JsonOp::Func(f) = &**op else { unreachable!() };
                    crate::sqljson::func(f, Some(item), &|i| eval(&args[i], row, ctx, outer), ctx)
                }
                e => eval(e, row, ctx, outer),
            };
            crate::sqljson::eval(op, &arg, &column, ctx, args.len())
        }
        BExpr::RowCompare { eqs, ops, or_equal } => {
            for (eq, op) in eqs.iter().zip(ops) {
                match eval(eq, row, ctx, outer)? {
                    Datum::Bool(true) => continue,
                    Datum::Null => return Ok(Datum::Null),
                    _ => return eval(op, row, ctx, outer),
                }
            }
            Ok(Datum::Bool(*or_equal))
        }
        BExpr::SrfCall { func, args } if !e.returns_set() => {
            let vals = args.iter().map(|a| eval(a, row, ctx, outer)).collect::<PgResult<Vec<_>>>()?;
            Ok(srf_eval(*func, &vals, ctx)?.pop().unwrap_or(Datum::Null))
        }
        BExpr::SrfCall { .. } => pg_err!(code::FEATURE_NOT_SUPPORTED, "set-valued function called in context that cannot accept a set"),
        BExpr::Cat { func, args, ty } => {
            let mut vals = Vec::with_capacity(args.len());
            for a in args {
                vals.push(eval(a, row, ctx, outer)?);
            }
            crate::syscat::call(*func, vals, ty, ctx)
        }
        // the arguments behind the first value are not looked at
        BExpr::Func { func: ScalarFunc::Coalesce, args, .. } => {
            for a in args {
                let v = eval(a, row, ctx, outer)?;
                if !v.is_null() {
                    return Ok(v);
                }
            }
            Ok(Datum::Null)
        }
        BExpr::Func { func, args, ty } => {
            let mut vals = Vec::with_capacity(args.len());
            for a in args {
                vals.push(eval(a, row, ctx, outer)?);
            }
            crate::funcs::call(*func, vals, ty, ctx.session)
        }
        BExpr::SubLink { kind: SubLinkKind::HashExists, plan, test, negated } => {
            let Some(BExpr::Row(keys, _)) = test.as_deref() else { unreachable!("hashed EXISTS without keys") };
            let mut k = Vec::with_capacity(keys.len());
            for e in keys {
                k.push(eval(e, row, ctx, outer)?);
            }
            let found = !k.iter().any(|d| d.is_null()) && hashed_sublink(plan, row, ctx, outer)?.0.contains(&k);
            Ok(Datum::Bool(found != *negated))
        }
        BExpr::SubLink { kind: SubLinkKind::Any, plan, test, negated } if !is_correlated(plan) => {
            let v = operands(test.as_ref().expect("IN has an operand"), row, plan, ctx, outer)?;
            let h = hashed_sublink(plan, row, ctx, outer)?;
            // ExecHashSubPlan(): a NULL on either side makes it unknown,
            // unless other columns differ
            let nulls = v.iter().any(|d| d.is_null());
            Ok(if !nulls && h.0.contains(&v) {
                Datum::Bool(!*negated)
            } else if h.1.iter().any(|r| rows_match(&v, r) != Some(false)) || nulls && h.0.iter().any(|r| rows_match(&v, r) != Some(false)) {
                Datum::Null
            } else {
                Datum::Bool(*negated)
            })
        }
        BExpr::SubLink { kind, plan, test, negated } => {
            // EXISTS needs one row, a scalar subquery two to know it is wrong
            let need = match kind {
                SubLinkKind::Exists => 1,
                SubLinkKind::Scalar | SubLinkKind::RowCompare | SubLinkKind::MinMax => 2,
                _ => usize::MAX,
            };
            let rows = run_sublink(plan, need, row, ctx, outer)?;
            match kind {
                SubLinkKind::Exists => Ok(Datum::Bool(!rows.is_empty() != *negated)),
                SubLinkKind::HashExists => unreachable!("handled above"),
                SubLinkKind::Array => {
                    let elem = plan.columns[0].ty.clone();
                    if let DataType::Array(e) = &elem {
                        // initArrayResultAny(), of arrays
                        let mut all = vec![];
                        for r in rows.iter() {
                            crate::adt::arrays::check_accumulated(&all, &r[0])?;
                            all.push(r[0].clone());
                        }
                        return crate::adt::arrays::accumulated(&all, e.oid());
                    }
                    Ok(crate::types::ArrayVal::new(rows.iter().map(|r| r[0].clone()).collect(), &elem))
                }
                SubLinkKind::Scalar | SubLinkKind::MinMax => {
                    if rows.len() > 1 {
                        return pg_err!(code::CARDINALITY_VIOLATION, "more than one row returned by a subquery used as an expression");
                    }
                    Ok(rows.first().map(|r| r[0].clone()).unwrap_or(Datum::Null))
                }
                SubLinkKind::Any => {
                    let v = operands(test.as_ref().expect("IN has an operand"), row, plan, ctx, outer)?;
                    let mut saw_null = false;
                    for r in rows.iter() {
                        match rows_match(&v, r) {
                            Some(true) => return Ok(Datum::Bool(!*negated)),
                            Some(false) => {}
                            None => saw_null = true,
                        }
                    }
                    Ok(if saw_null { Datum::Null } else { Datum::Bool(*negated) })
                }
                // ExecScanSubPlan()
                SubLinkKind::AnyTest | SubLinkKind::AllTest | SubLinkKind::RowCompare => {
                    if *kind == SubLinkKind::RowCompare && rows.len() > 1 {
                        return pg_err!(code::CARDINALITY_VIOLATION, "more than one row returned by a subquery used as an expression");
                    }
                    let test = test.as_ref().expect("a test on the rows");
                    // no row decides it, unless one does
                    let mut result = match kind {
                        SubLinkKind::AnyTest => Datum::Bool(false),
                        SubLinkKind::AllTest => Datum::Bool(true),
                        _ => Datum::Null,
                    };
                    for r in rows.iter() {
                        ctx.subvalues.borrow_mut().push(r.clone());
                        let d = eval(test, row, ctx, outer);
                        ctx.subvalues.borrow_mut().pop();
                        let d = d?;
                        if *kind == SubLinkKind::RowCompare || d == Datum::Bool(*kind == SubLinkKind::AnyTest) {
                            result = d;
                            break;
                        }
                        if d.is_null() {
                            result = d;
                        }
                    }
                    Ok(match result {
                        Datum::Bool(b) => Datum::Bool(b != *negated),
                        d => d,
                    })
                }
            }
        }
    }
}

/// The left side of IN: the fields of a row, if the subquery has several
/// columns
fn operands(test: &BExpr, row: &Row, plan: &Query, ctx: &ExecCtx, outer: Option<&Outer>) -> PgResult<Row> {
    match test {
        BExpr::Row(items, _) if plan.columns.len() > 1 => items.iter().map(|e| eval(e, row, ctx, outer)).collect(),
        e => Ok(vec![eval(e, row, ctx, outer)?]),
    }
}

/// Are the values equal, field by field? (NULL: unknown)
fn rows_match(a: &[Datum], b: &[Datum]) -> Option<bool> {
    let mut result = Some(true);
    for (x, y) in a.iter().zip(b) {
        if x.is_null() || y.is_null() {
            result = None;
        } else if compare_datums(x, y) != Ordering::Equal {
            return Some(false);
        }
    }
    result
}

/// buildSubPlanHash(): the rows of an uncorrelated subquery as a set
fn hashed_sublink(q: &Arc<Query>, row: &Row, ctx: &ExecCtx, outer: Option<&Outer>) -> PgResult<Rc<(Set, Set)>> {
    let key = Arc::as_ptr(q) as usize;
    if let Some((_, h)) = ctx.hashed.borrow().get(&key) {
        return Ok(h.clone());
    }
    let (mut set, mut null) = (Set::default(), Set::default());
    run(&q.plan, ctx, Some(&Outer { row, parent: outer, lateral: false }), &mut |r| {
        if r.iter().any(|d| d.is_null()) {
            null.insert(&r);
        } else {
            set.insert(&r);
        }
        Ok(true)
    })?;
    let h = Rc::new((set, null));
    ctx.hashed.borrow_mut().insert(key, (q.clone(), h.clone()));
    Ok(h)
}

fn run_sublink(q: &Arc<Query>, need: usize, row: &Row, ctx: &ExecCtx, outer: Option<&Outer>) -> PgResult<Rc<Vec<Row>>> {
    let key = Arc::as_ptr(q) as usize;
    if let Some((_, r)) = ctx.cache.borrow().get(&key) {
        return Ok(r.clone());
    }
    let o = Outer { row, parent: outer, lateral: false };
    let mut rows = Vec::new();
    run(&q.plan, ctx, Some(&o), &mut |r| {
        rows.push(r);
        Ok(rows.len() < need)
    })?;
    let rows = Rc::new(rows);
    if !is_correlated(q) {
        ctx.cache.borrow_mut().insert(key, (q.clone(), rows.clone()));
    }
    Ok(rows)
}

/// Rows of a set-returning function; the result type follows the arguments.
/// A function result as FROM columns: a record's fields, or the value
fn srf_row(func: crate::syscat::Srf, d: Datum) -> Row {
    if let crate::syscat::Srf::UnnestRows(n) = func {
        return match d {
            Datum::Record(r) => r.vals.clone(),
            _ => vec![Datum::Null; n],
        };
    }
    match (crate::syscat::srf_columns(func), d) {
        (Some(_), Datum::Record(r)) => r.vals.clone(),
        (None, Datum::Record(r)) if func.returns_record() => r.vals.clone(),
        (Some(cs), _) => vec![Datum::Null; cs.len()],
        (None, d) => vec![d],
    }
}

fn with_ordinality(mut r: Row, ordinality: bool, i: usize) -> Row {
    if ordinality {
        r.push(Datum::Int8(i as i64 + 1));
    }
    r
}

/// FunctionNext(): the rows of several functions side by side, with NULLs
/// where one has no more
fn rows_from(args: &[BExpr], row: &Row, ctx: &ExecCtx, outer: Option<&Outer>) -> PgResult<Vec<Row>> {
    let mut all: Vec<(usize, std::vec::IntoIter<Row>)> = Vec::new();
    for f in args.chunks(2) {
        let [BExpr::Const(Datum::Int4(width)), call] = f else { return pg_err!(code::INTERNAL_ERROR, "no function of ROWS FROM") };
        let rows = match call {
            BExpr::UserFn { call, args } => user_rows(call, args, row, ctx, outer)?,
            BExpr::SrfCall { func, args } => {
                let vals = args.iter().map(|a| eval(a, row, ctx, outer)).collect::<PgResult<Vec<_>>>()?;
                srf_eval(*func, &vals, ctx)?.into_iter().map(|d| srf_row(*func, d)).collect()
            }
            e => vec![vec![eval(e, row, ctx, outer)?]],
        };
        all.push((*width as usize, rows.into_iter()));
    }
    let n = all.iter().map(|f| f.1.len()).max().unwrap_or(0);
    Ok((0..n)
        .map(|_| {
            let mut out = Vec::new();
            for (width, rows) in &mut all {
                let to = out.len() + *width;
                out.extend(rows.next().unwrap_or_default());
                out.resize(to, Datum::Null);
            }
            out
        })
        .collect())
}

/// The rows of a user's function in FROM
fn user_rows(call: &crate::functions::Call, args: &[BExpr], row: &Row, ctx: &ExecCtx, outer: Option<&Outer>) -> PgResult<Vec<Row>> {
    let vals = args.iter().map(|a| eval(a, row, ctx, outer)).collect::<PgResult<Vec<_>>>()?;
    crate::functions::call_rows(call, &vals, ctx)
}

/// The type of a series, which follows its first argument
fn series_type(func: crate::syscat::Srf, vals: &[Datum]) -> DataType {
    match func {
        crate::syscat::Srf::GenerateSeries => match vals.first() {
            Some(Datum::Int8(_)) => DataType::Int8,
            Some(Datum::Numeric(_)) => DataType::Numeric(None),
            _ => DataType::Int4,
        },
        crate::syscat::Srf::GenerateSeriesTs => match vals.first() {
            Some(Datum::TimestampTz(_)) => DataType::TimestampTz(None),
            _ => DataType::Timestamp(None),
        },
        _ => DataType::Unknown,
    }
}

fn srf_eval(func: crate::syscat::Srf, vals: &[Datum], ctx: &ExecCtx) -> PgResult<Vec<Datum>> {
    // populate_record_worker(), get_record_type_from_argument()
    if let (crate::syscat::Srf::Json(crate::adt::json::JsonSrf::Record { .. }), Some(Datum::Record(r))) = (func, vals.first())
        && r.desc().is_empty()
    {
        return Err(PgError::new(code::FEATURE_NOT_SUPPORTED, format!("could not determine row type for result of {}", func.name()))
            .with_hint("Provide a non-null record argument, or call the function in the FROM clause using a column definition list."));
    }
    if func == crate::syscat::Srf::PgGetSequenceData {
        // pg_get_sequence_data(): NULLs for a relation that is not a sequence
        let s = vals.first().and_then(|d| d.as_oid()).and_then(|o| ctx.catalog.sequence_by_oid(o));
        let data = match (s, &ctx.session.seq) {
            (Some(s), Some(ss)) => {
                let v = crate::sequence::read_state(&ss.db.storage, s);
                vec![Datum::Int8(v.last), Datum::Bool(v.called)]
            }
            _ => vec![Datum::Null, Datum::Null],
        };
        let desc = crate::syscat::srf_desc(func);
        return Ok(vec![crate::types::RecordVal::datum(data, desc)]);
    }
    crate::syscat::srf_rows(func, vals, &series_type(func, vals), ctx)
}

/// Equality conjuncts of a join qual with one side reading only the left
/// input and the other only the right: (left expr, right expr over the
/// right row alone).
pub fn hash_keys(q: &BExpr, lw: usize) -> Option<Vec<(BExpr, BExpr)>> {
    fn conj<'a>(e: &'a BExpr, v: &mut Vec<&'a BExpr>) {
        match e {
            BExpr::And(a, b) => {
                conj(a, v);
                conj(b, v);
            }
            other => v.push(other),
        }
    }
    let mut cs = Vec::new();
    conj(q, &mut cs);
    let side = |e: &BExpr| -> Option<bool> {
        let cols = e.columns_used().unwrap_or_else(|| crate::rewrite::row_columns(e).into_iter().collect());
        if cols.is_empty() {
            None
        } else if cols.iter().all(|&i| i < lw) {
            Some(true)
        } else if cols.iter().all(|&i| i >= lw) {
            Some(false)
        } else {
            None
        }
    };
    let mut keys = Vec::new();
    for c in cs {
        if let BExpr::Cmp { op: CmpOp::Eq, left, right } = c {
            match (side(left), side(right)) {
                (Some(true), Some(false)) => keys.push(((**left).clone(), right.map_columns(&|i| i - lw))),
                (Some(false), Some(true)) => keys.push(((**right).clone(), left.map_columns(&|i| i - lw))),
                _ => {}
            }
        }
    }
    if keys.is_empty() { None } else { Some(keys) }
}

/// ExecMergeJoin(): both sides come in the order of the keys. The right one
/// is kept, as far as rows of the left one can meet it again
#[allow(clippy::too_many_arguments)]
fn merge_join(
    join: JoinType,
    left: &Plan,
    right: &Plan,
    qual: Option<&BExpr>,
    keys: &[MergeKey],
    left_width: usize,
    right_width: usize,
    ctx: &ExecCtx,
    outer: Option<&Outer>,
    sink: &mut Sink,
) -> PgResult<bool> {
    let (fill_left, fill_right) = (matches!(join, JoinType::Left | JoinType::Full | JoinType::Anti), matches!(join, JoinType::Right | JoinType::Full | JoinType::RightAnti));
    // (None: a NULL among them, which joins with nothing)
    let key = |row: &Row, right: bool| -> PgResult<Option<Vec<Datum>>> {
        let mut k = Vec::with_capacity(keys.len());
        for m in keys {
            let v = eval(if right { &m.right } else { &m.left }, row, ctx, outer)?;
            if v.is_null() {
                return Ok(None);
            }
            k.push(v);
        }
        Ok(Some(k))
    };
    let order = |a: &[Datum], b: &[Datum]| keys.iter().zip(a.iter().zip(b)).map(|(m, (x, y))| sort_cmp(x, y, m.desc, m.desc)).find(|c| *c != Ordering::Equal).unwrap_or(Ordering::Equal);
    let alone = |r: Row| {
        let mut row = vec![Datum::Null; left_width];
        row.extend(r);
        row
    };
    /// The right side: the rows with the key that is looked at, which rows
    /// of the left side may meet again, and the ones after them
    struct Inner {
        key: Vec<Datum>,
        group: Option<(Store, Vec<bool>)>,
        /// (without a key if there is a NULL in it: it joins with nothing)
        next: Option<(Option<Vec<Datum>>, Row)>,
        rest: StoreReader,
    }
    // (read as far as it is needed, if that is possible)
    let started = ctx.instr.and_then(|i| i.now());
    let steps = std::cell::RefCell::new(Steps::new(right, ctx, outer)?);
    let lazy = steps.borrow().is_some();
    // (the rows without a match, once the left side is past them)
    let leave = |g: Option<(Store, Vec<bool>)>, sink: &mut Sink| -> PgResult<bool> {
        let (Some((rows, joined)), true) = (g, fill_right) else { return Ok(true) };
        let mut rows = rows.into_reader()?;
        for m in joined {
            let r = rows.next()?.expect("as many as before");
            if !m && !sink(alone(r))? {
                return Ok(false);
            }
        }
        Ok(true)
    };
    let advance = |i: &mut Inner| -> PgResult<()> {
        crate::interrupt::check_for_interrupts()?;
        let next = match &mut *steps.borrow_mut() {
            Some(s) => s.next(ctx, outer)?,
            None => i.rest.next()?,
        };
        i.next = match next {
            Some(r) => Some((key(&r, true)?, r)),
            None => None,
        };
        Ok(())
    };
    let work_mem = ctx.memory().0;
    // `last`: no row of the left side has a greater key
    let load = |last: Option<&[Datum]>| -> PgResult<Inner> {
        let rows = match last {
            _ if lazy => Store::new(work_mem),
            None => stored(right, ctx, outer)?,
            Some(last) => {
                let mut rows = Store::new(work_mem);
                run(right, ctx, outer, &mut |r| {
                    if key(&r, true)?.is_some_and(|k| order(&k, last) == Ordering::Greater) {
                        return Ok(false);
                    }
                    rows.push(r)?;
                    Ok(true)
                })?;
                rows
            }
        };
        let mut i = Inner { key: vec![], group: None, next: None, rest: rows.into_reader()? };
        advance(&mut i)?;
        Ok(i)
    };
    // the right side is over, and the left side is of no use without it
    let ended = std::cell::Cell::new(false);
    let step = |i: &mut Inner, lr: Row, sink: &mut Sink| -> PgResult<bool> {
        let mut matched = false;
        if let Some(k) = key(&lr, false)? {
            if i.group.is_none() || order(&i.key, &k) != Ordering::Equal {
                if !leave(i.group.take(), sink)? {
                    return Ok(false);
                }
                // up to the rows with this key, and all of them
                while let Some((r, _)) = &i.next {
                    let c = match r {
                        Some(r) => order(r, &k),
                        // (after the rows of the group, if there are any)
                        None if i.group.is_some() => break,
                        None => Ordering::Less,
                    };
                    if c == Ordering::Greater {
                        break;
                    }
                    let (_, row) = i.next.take().expect("tested");
                    if c == Ordering::Equal {
                        let g = i.group.get_or_insert_with(|| (Store::new(work_mem), vec![]));
                        g.0.push(row)?;
                        g.1.push(false);
                    } else if fill_right && !sink(alone(row))? {
                        return Ok(false);
                    }
                    advance(i)?;
                }
                i.key.clone_from(&k);
                if i.group.is_none() && i.next.is_none() && !fill_left {
                    ended.set(true);
                    return Ok(false);
                }
            }
            if let Some((rows, joined)) = &mut i.group {
                let mut first = None;
                let more = rows.each(&mut |n, row| {
                    crate::interrupt::check_for_interrupts()?;
                    let mut both = Vec::with_capacity(left_width + right_width);
                    both.extend_from_slice(&lr);
                    both.extend_from_slice(row);
                    if !is_true(qual, &both, ctx, outer)? {
                        return Ok(true);
                    }
                    matched = true;
                    joined[n] = true;
                    match join {
                        JoinType::Semi | JoinType::Anti => {
                            first = Some(both);
                            Ok(false)
                        }
                        JoinType::RightAnti => Ok(true),
                        _ => sink(both),
                    }
                })?;
                match (first, join) {
                    (Some(row), JoinType::Semi) => return sink(row),
                    (Some(_), _) => {}
                    (None, _) if !more => return Ok(false),
                    _ => {}
                }
            }
        }
        if !matched && fill_left { sink(null_extend(lr, right_width)) } else { Ok(true) }
    };
    let done = (|| -> PgResult<bool> {
        let mut inner: Option<Inner> = None;
        // the first rows of the left side: if there are no more, the right one is
        // only read up to their last key
        const FEW: usize = 1000;
        let mut first: Vec<Row> = Vec::new();
        let mut more = run(left, ctx, outer, &mut |lr| {
            if let Some(i) = &mut inner {
                return step(i, lr, sink);
            }
            first.push(lr);
            if first.len() < FEW && !fill_right && !lazy {
                return Ok(true);
            }
            let i = inner.insert(load(None)?);
            for lr in first.drain(..) {
                if !step(i, lr, sink)? {
                    return Ok(false);
                }
            }
            Ok(true)
        })?;
        if inner.is_none() && !first.is_empty() {
            let mut last = None;
            for lr in first.iter().rev() {
                last = key(lr, false)?;
                if last.is_some() {
                    break;
                }
            }
            let i = inner.insert(match &last {
                Some(last) => load(Some(last))?,
                // (nothing joins with NULLs)
                None => Inner { key: vec![], group: None, next: None, rest: Store::new(work_mem).into_reader()? },
            });
            for lr in first {
                more = step(i, lr, sink)?;
                if !more {
                    break;
                }
            }
        }
        more |= ended.get();
        if !more || !fill_right {
            return Ok(more);
        }
        let mut i = match inner {
            Some(i) => i,
            None => load(None)?,
        };
        if !leave(i.group.take(), sink)? {
            return Ok(false);
        }
        while let Some((_, row)) = i.next.take() {
            if !sink(alone(row))? {
                return Ok(false);
            }
            advance(&mut i)?;
        }
        Ok(true)
    })()?;
    if let Some(s) = &*steps.borrow() {
        s.count(ctx, started.map(|t| t.elapsed()).unwrap_or_default());
    }
    Ok(done)
}

/// The right side of a hash join: the rows of one batch, and files with
/// those of the later ones (nodeHash.c)
struct Hashed {
    /// the rows, one after the other, each of so many values
    cells: Vec<Datum>,
    width: usize,
    /// the hash values of their keys
    hashes: Vec<u64>,
    /// for the rows of a batch when all are there: the first one of each
    /// bucket, and the next one of each row, plus one
    /// (0: none). Rows with the same key come in the order they were read
    heads: Vec<u32>,
    /// with the lower half of the hash value
    links: Vec<(u32, u32)>,
    /// right and full joins: which rows have been joined
    matched: Vec<AtomicBool>,
    batch: usize,
    batches: usize,
    /// false: more batches would not help
    grow: bool,
    /// as nodeHash.c counts them, and the most there were
    bytes: usize,
    peak: usize,
    buckets: usize,
    limit: usize,
    /// all rows of the right side
    total: usize,
    /// the rows of both sides for each batch, and how many batches there
    /// were when the first ones of the right side were written
    inner: Vec<Option<(RowFile, usize)>>,
    outer: Vec<Option<RowFile>>,
}

impl Hashed {
    fn new(plan: Option<&HashPlan>, limit: f64, width: usize) -> Hashed {
        let (buckets, batches) = plan.map_or((1024, 1), |p| (p.buckets as usize, p.batches.max(1) as usize));
        Hashed {
            cells: vec![],
            width,
            hashes: vec![],
            heads: vec![],
            links: vec![],
            matched: vec![],
            batch: 0,
            batches,
            grow: true,
            bytes: 0,
            peak: 0,
            buckets,
            limit: limit as usize,
            total: 0,
            inner: (0..batches).map(|_| None).collect(),
            outer: (0..batches).map(|_| None).collect(),
        }
    }

    fn batch_of(&self, h: u64) -> usize {
        h as usize & (self.batches - 1)
    }

    fn len(&self) -> usize {
        self.hashes.len()
    }

    #[inline]
    fn row(&self, i: usize) -> &[Datum] {
        &self.cells[i * self.width..(i + 1) * self.width]
    }

    /// The rows, taken out
    fn rows(&mut self) -> impl Iterator<Item = Row> + use<> {
        let (mut cells, width) = (std::mem::take(&mut self.cells).into_iter(), self.width);
        (0..self.hashes.len()).map(move |_| cells.by_ref().take(width).collect())
    }

    /// All rows of the batch are there
    fn index(&mut self) {
        let n = self.len();
        self.heads = vec![0; (n * 4 / 3 + 1).next_power_of_two()];
        self.links = vec![(0, 0); n];
        let mask = self.heads.len() - 1;
        for (i, h) in self.hashes.iter().enumerate().rev() {
            let head = &mut self.heads[(h >> 32) as usize & mask];
            self.links[i] = (std::mem::replace(head, u32::try_from(i + 1).expect("fewer than 4 billion rows")), *h as u32);
        }
    }

    /// From `i` on, the first row that may have this hash value
    #[inline]
    fn find(&self, h: u64, mut i: u32) -> u32 {
        while i != 0 {
            let (next, low) = self.links[i as usize - 1];
            if low == h as u32 {
                break;
            }
            i = next;
        }
        i
    }

    #[inline]
    fn first(&self, h: u64) -> u32 {
        self.find(h, self.heads[(h >> 32) as usize & (self.heads.len() - 1)])
    }

    fn later(&mut self, batch: usize, row: &Row) -> PgResult<()> {
        let n = self.batches;
        if self.inner[batch].is_none() {
            self.inner[batch] = Some((RowFile::create()?, n));
        }
        self.inner[batch].as_mut().expect("just made").0.push(row)
    }

    /// ExecHashTableInsert()
    fn insert(&mut self, h: u64, row: Row) -> PgResult<()> {
        let b = self.batch_of(h);
        if b != self.batch {
            return self.later(b, &row);
        }
        self.bytes += 16 + tuple_len(&row);
        self.hashes.push(h);
        self.cells.extend(row);
        if self.batches == 1 {
            while self.len() > self.buckets && self.buckets * 16 < self.limit {
                self.buckets *= 2;
            }
        }
        self.peak = self.peak.max(self.bytes + 8 * self.buckets);
        if self.bytes + 8 * self.buckets > self.limit && self.grow {
            self.split()?;
        }
        Ok(())
    }

    /// ExecHashIncreaseNumBatches()
    fn split(&mut self) -> PgResult<()> {
        if self.batches > 1 << 20 {
            self.grow = false;
            return Ok(());
        }
        self.batches *= 2;
        self.inner.resize_with(self.batches, || None);
        self.outer.resize_with(self.batches, || None);
        let (rows, before) = (self.rows(), self.bytes);
        let hashes = std::mem::take(&mut self.hashes);
        for (row, h) in rows.into_iter().zip(hashes) {
            let b = self.batch_of(h);
            if b == self.batch {
                self.hashes.push(h);
                self.cells.extend(row);
            } else {
                self.bytes -= 16 + tuple_len(&row);
                self.later(b, &row)?;
            }
        }
        if self.bytes == before || self.hashes.is_empty() {
            self.grow = false;
        }
        Ok(())
    }

    /// ExecHashJoinNewBatch(): on to a batch, without rows yet
    fn next(&mut self, batch: usize) {
        self.batch = batch;
        self.cells = Vec::new();
        self.hashes = Vec::new();
        self.matched = Vec::new();
        self.bytes = 0;
    }
}

/// A hash join, without its rows. If its condition says more than that the
/// keys are equal, all of it is checked for the rows that have the same ones
struct HashJoin<'a> {
    join: JoinType,
    qual: &'a BExpr,
    keys: &'a [(BExpr, BExpr)],
    left_width: usize,
    right_width: usize,
    ctx: &'a ExecCtx<'a>,
    outer: Option<&'a Outer<'a>>,
    /// the columns that are read, of each side
    keep_l: Kept,
    keep_r: Kept,
    /// is there more to the condition than the keys?
    more_to_it: bool,
    /// the keys of the right side are columns
    columns: bool,
}

impl HashJoin<'_> {
    /// Rows of the right side without a match are wanted, too
    fn keep_right(&self) -> bool {
        matches!(self.join, JoinType::Right | JoinType::Full | JoinType::RightAnti)
    }

    fn marks(&self) -> bool {
        self.keep_right() || self.join == JoinType::RightSemi
    }

    fn fill_left(&self) -> bool {
        matches!(self.join, JoinType::Left | JoinType::Full | JoinType::Anti)
    }

    /// (a NULL key joins with nothing)
    fn key(&self, row: &Row, right: bool) -> PgResult<Option<u64>> {
        let mut h = hashing::SEED;
        for (le, re) in self.keys {
            let v = eval_ref(if right { re } else { le }, row, self.ctx, self.outer)?;
            if v.is_null() {
                return Ok(None);
            }
            h = hashing::add(h, &v);
        }
        Ok(Some(hashing::finish(h)))
    }

    /// Are the keys equal? None: the comparison is not that simple
    fn equal(&self, l: &Row, r: &[Datum]) -> PgResult<Option<bool>> {
        let row = if self.columns { vec![] } else { r.to_vec() };
        for (le, re) in self.keys {
            let a = eval_ref(le, l, self.ctx, self.outer)?;
            let b = match re {
                BExpr::Column(c) => Cow::Borrowed(&r[*c]),
                re => eval_ref(re, &row, self.ctx, self.outer)?,
            };
            if matches!(*a, Datum::Record(_)) {
                return Ok(None);
            }
            if !hashing::same(&a, &b) {
                return Ok(Some(false));
            }
        }
        Ok(Some(true))
    }

    /// The rows for one of the left side
    fn probe(&self, table: &Hashed, h: u64, mut lr: Row, sink: &mut Sink) -> PgResult<bool> {
        let (join, marks) = (self.join, self.marks());
        let (mut matched, mut slim) = (false, false);
        let mut next = table.first(h);
        while next != 0 {
            let i = next as usize - 1;
            next = table.find(h, table.links[i].0);
            if matches!(join, JoinType::RightSemi | JoinType::RightAnti) && table.matched[i].load(Relaxed) {
                continue;
            }
            let sure = match self.equal(&lr, table.row(i))? {
                Some(false) => continue,
                Some(true) => !self.more_to_it,
                None => false,
            };
            // (others get a copy: not of what nobody reads)
            if next != 0 && !slim {
                only(&mut lr, &self.keep_l);
                slim = true;
            }
            // (the last one can have the row itself)
            let mut row = if sure && next == 0 { std::mem::take(&mut lr) } else { vec![] };
            row.reserve_exact(self.left_width + self.right_width - row.len());
            if row.is_empty() {
                row.extend_from_slice(&lr);
            }
            row.extend_from_slice(table.row(i));
            if !sure && !is_true(Some(self.qual), &row, self.ctx, self.outer)? {
                continue;
            }
            matched = true;
            if marks {
                table.matched[i].store(true, Relaxed);
            }
            match join {
                JoinType::Semi => return sink(row),
                JoinType::Anti => break,
                JoinType::RightAnti => continue,
                _ => {}
            }
            if !sink(row)? {
                return Ok(false);
            }
        }
        if !matched && self.fill_left() { sink(null_extend(lr, self.right_width)) } else { Ok(true) }
    }

    /// A row of the right side by itself
    fn alone(&self, rr: Row) -> Row {
        let mut row = vec![Datum::Null; self.left_width];
        row.extend(rr);
        row
    }

    /// The rows of the right side that no other joined with
    fn leave(&self, table: &mut Hashed, sink: &mut Sink) -> PgResult<bool> {
        if self.keep_right() {
            for (rr, _) in table.rows().zip(&table.matched).filter(|(_, m)| !m.load(Relaxed)) {
                if !sink(self.alone(rr))? {
                    return Ok(false);
                }
            }
        }
        Ok(true)
    }

    fn indexed(&self, table: &mut Hashed) {
        if self.marks() {
            table.matched = std::iter::repeat_with(AtomicBool::default).take(table.len()).collect();
        }
        table.index();
    }
}

/// Hash join: the rows of the right side are found by the hash values of
/// their keys. If they need too much memory, both
/// sides are divided into batches by the hash values of their keys
#[allow(clippy::too_many_arguments)]
fn hash_join(
    p: &Plan,
    join: JoinType,
    left: &Plan,
    right: &Plan,
    qual: &BExpr,
    keys: &[(BExpr, BExpr)],
    plan: Option<&HashPlan>,
    left_width: usize,
    right_width: usize,
    ctx: &ExecCtx,
    outer: Option<&Outer>,
    sink: &mut Sink,
) -> PgResult<bool> {
    let side = |right: bool| -> Kept {
        let c = plan?.keep.as_ref()?;
        Some(Arc::new(c.iter().filter(|c| (**c >= left_width) == right).map(|c| if right { c - left_width } else { *c }).collect()))
    };
    fn parts(q: &BExpr) -> usize {
        if let BExpr::And(a, b) = q { parts(a) + parts(b) } else { 1 }
    }
    let j = &HashJoin {
        join,
        qual,
        keys,
        left_width,
        right_width,
        ctx,
        outer,
        keep_l: side(false),
        keep_r: side(true),
        more_to_it: parts(qual) != keys.len(),
        columns: keys.iter().all(|k| matches!(k.1, BExpr::Column(_))),
    };
    if let Some(h) = plan
        && h.parallel > 0
        && let Some(shared) = ctx.shared()
    {
        return parallel_hash_join(p, j, left, right, h, &shared, sink);
    }
    let (keep_right, fill_left) = (j.keep_right(), j.fill_left());
    let (work_mem, hash_mem) = ctx.memory();
    // rows of the right side with a NULL key, if they are wanted
    let mut nulls = Store::new(work_mem);
    let mut load = || -> PgResult<Hashed> {
        let mut table = Hashed::new(plan, hash_mem, right_width);
        run(right, ctx, outer, &mut |mut rr| {
            match j.key(&rr, true)? {
                Some(k) => {
                    only(&mut rr, &j.keep_r);
                    table.total += 1;
                    table.insert(k, rr)?;
                }
                None if keep_right => nulls.push(rr)?,
                None => {}
            }
            Ok(true)
        })?;
        j.indexed(&mut table);
        Ok(table)
    };
    let mut table = None;
    let mut more = run(left, ctx, outer, &mut |mut lr| {
        if table.is_none() {
            table = Some(load()?);
        }
        let table = table.as_mut().expect("just loaded");
        let Some(k) = j.key(&lr, false)? else {
            return if fill_left { sink(null_extend(lr, right_width)) } else { Ok(true) };
        };
        let b = table.batch_of(k);
        if b == 0 {
            return j.probe(table, k, lr, sink);
        }
        only(&mut lr, &j.keep_l);
        if table.outer[b].is_none() {
            table.outer[b] = Some(RowFile::create()?);
        }
        table.outer[b].as_mut().expect("just made").push(&lr)?;
        Ok(true)
    })?;
    if table.is_none() && keep_right {
        table = Some(load()?);
    }
    let Some(mut table) = table else { return Ok(more) };
    more = more && j.leave(&mut table, sink)?;
    let mut batch = 1;
    while more && batch < table.batches {
        let (inner, rows) = (table.inner[batch].take(), table.outer[batch].take());
        // (rows that were written when there were fewer batches may belong
        // to later ones)
        let skip = match (&inner, &rows) {
            (None, _) => !fill_left || rows.is_none(),
            (Some((_, n)), None) => !keep_right && *n == table.batches,
            _ => false,
        };
        table.next(batch);
        if !skip {
            if let Some((f, _)) = inner {
                let mut f = RowReader::new(f)?;
                while let Some(rr) = f.next()? {
                    if let Some(k) = j.key(&rr, true)? {
                        table.insert(k, rr)?;
                    }
                }
            }
            j.indexed(&mut table);
            if let Some(f) = rows {
                let mut f = RowReader::new(f)?;
                while let Some(lr) = f.next()? {
                    let k = j.key(&lr, false)?.expect("it had one");
                    let b = table.batch_of(k);
                    if b != batch {
                        if table.outer[b].is_none() {
                            table.outer[b] = Some(RowFile::create()?);
                        }
                        table.outer[b].as_mut().expect("just made").push(&lr)?;
                    } else if !j.probe(&table, k, lr, sink)? {
                        more = false;
                        break;
                    }
                }
            }
            more = more && j.leave(&mut table, sink)?;
        }
        batch += 1;
    }
    if let Some(instr) = ctx.instr {
        instr.add(node_key(p) + 3, Instr { hash: [table.batches as u64, table.peak as u64, table.buckets as u64], loops: 1, rows: table.total as u64 + nulls.len() as u64, ..Default::default() });
    }
    drop(table);
    let mut nulls = nulls.into_reader()?;
    while more && let Some(rr) = nulls.next()? {
        more = sink(j.alone(rr))?;
    }
    Ok(more)
}

// ----------------------------------------------------------------------
// Parallel hash join: all processes make one table of the right side, and
// look up their rows of the left side in it
// ----------------------------------------------------------------------

/// The rows of a table in memory are divided into so many parts, by the
/// upper bits of the lower half of the hash value
const PARTS: usize = 32;

fn part_of(h: u64) -> usize {
    (h as u32 >> 27) as usize
}

/// Rows of the right side that one process has read: those of the first
/// batch by part, and files with the others
struct Mine {
    cells: Vec<Vec<Datum>>,
    hashes: Vec<Vec<u64>>,
    /// one for each batch, when there are several
    files: Vec<Option<RowFile>>,
    /// the number of batches it knows of
    batches: usize,
    bytes: usize,
}

impl Mine {
    fn new() -> Mine {
        Mine { cells: (0..PARTS).map(|_| vec![]).collect(), hashes: (0..PARTS).map(|_| vec![]).collect(), files: vec![None], batches: 1, bytes: 0 }
    }

    fn file(&mut self, b: usize, row: &[Datum]) -> PgResult<()> {
        if self.files[b].is_none() {
            self.files[b] = Some(RowFile::create()?);
        }
        self.files[b].as_mut().expect("just made").push(row)
    }

    /// Divide them into more batches
    fn split(&mut self, batches: usize, width: usize, key: &dyn Fn(&Row) -> PgResult<Option<u64>>) -> PgResult<()> {
        if batches == self.batches {
            return Ok(());
        }
        let old = std::mem::take(&mut self.files);
        self.batches = batches;
        self.files = (0..batches).map(|_| None).collect();
        for f in old.into_iter().flatten() {
            let mut f = RowReader::new(f)?;
            while let Some(r) = f.next()? {
                let h = key(&r)?.expect("it had one");
                self.file(h as usize & (batches - 1), &r)?;
            }
        }
        for p in 0..PARTS {
            let mut cells = std::mem::take(&mut self.cells[p]).into_iter();
            for h in std::mem::take(&mut self.hashes[p]) {
                let row: Row = cells.by_ref().take(width).collect();
                let b = h as usize & (batches - 1);
                if b == 0 {
                    self.cells[p].extend(row);
                    self.hashes[p].push(h);
                } else {
                    self.bytes -= 16 + tuple_len(&row);
                    self.file(b, &row)?;
                }
            }
        }
        Ok(())
    }
}

#[derive(Default)]
struct HashState {
    /// 0: reading the right side, 1: making the table of its parts, 2: the
    /// table is there, 3: the left side is divided into batches, too
    phase: u8,
    /// how many processes are at work on that now
    active: usize,
    /// what those have left that are done
    done: Vec<Mine>,
    /// the parts that are not made yet, by their number, and those that are
    todo: Vec<(usize, Vec<(Vec<Datum>, Vec<u64>)>)>,
    made: Vec<(usize, Hashed)>,
    table: Option<Arc<Vec<Hashed>>>,
    /// rows of the right side with a NULL key
    nulls: Vec<Row>,
    /// the rows without a match were given
    left: bool,
    /// by batch: the files of both sides
    inner: Vec<Vec<RowFile>>,
    outer: Vec<Vec<RowFile>>,
    next: usize,
    /// who still has to divide what he has, since there are more batches
    behind: usize,
    grow: bool,
    total: usize,
    peak: usize,
    /// the bytes before the last time
    before: usize,
}

struct SharedHash {
    state: Mutex<HashState>,
    cv: Condvar,
    batches: AtomicUsize,
    bytes: AtomicUsize,
}

fn parallel_hash_join(p: &Plan, j: &HashJoin, left: &Plan, right: &Plan, plan: &HashPlan, shared: &crate::parallel::Shared, sink: &mut Sink) -> PgResult<bool> {
    let (ctx, outer, width) = (j.ctx, j.outer, j.right_width);
    let start = plan.batches.max(1) as usize;
    let sh = shared.node(node_key(p), || SharedHash {
        state: Mutex::new(HashState { grow: true, ..Default::default() }),
        cv: Condvar::new(),
        batches: AtomicUsize::new(start),
        bytes: AtomicUsize::new(0),
    });
    let lock = || sh.state.lock().unwrap_or_else(|e| e.into_inner());
    // ExecChooseHashTableSize() with try_combined_hash_mem
    let hash_mem = ctx.memory().1;
    let limit = (if start == 1 { hash_mem * (plan.parallel as f64 + 1.0) } else { hash_mem }) as usize;
    let key = |r: &Row| j.key(r, true);
    // MultiExecParallelHash(): read a part of the right side
    let builds = {
        let mut s = lock();
        let now = s.phase == 0;
        s.active += usize::from(now);
        now
    };
    if builds {
        let (mut mine, mut nulls, mut new, mut total) = (Mine::new(), vec![], 0, 0);
        mine.split(start, width, &key)?;
        let adapt = |mine: &mut Mine| -> PgResult<()> {
            let n = sh.batches.load(Relaxed);
            if n != mine.batches {
                let before = mine.bytes;
                mine.split(n, width, &key)?;
                sh.bytes.fetch_sub(before - mine.bytes, Relaxed);
                lock().behind -= 1;
            }
            Ok(())
        };
        run(right, ctx, outer, &mut |mut rr| {
            match j.key(&rr, true)? {
                Some(h) => {
                    only(&mut rr, &j.keep_r);
                    total += 1;
                    let b = h as usize & (mine.batches - 1);
                    if b != 0 {
                        mine.file(b, &rr)?;
                    } else {
                        let size = 16 + tuple_len(&rr);
                        mine.bytes += size;
                        new += size;
                        mine.hashes[part_of(h)].push(h);
                        mine.cells[part_of(h)].extend(rr);
                    }
                }
                None if j.keep_right() => nulls.push(rr),
                None => {}
            }
            if new > 32 << 10 {
                let all = sh.bytes.fetch_add(std::mem::take(&mut new), Relaxed);
                adapt(&mut mine)?;
                if all > limit {
                    // ExecParallelHashIncreaseNumBatches()
                    let mut s = lock();
                    let s = &mut *s;
                    let n = sh.batches.load(Relaxed);
                    if s.behind == 0 && s.grow && s.phase == 0 && n == mine.batches && n < 1 << 16 {
                        let now = sh.bytes.load(Relaxed);
                        s.peak = s.peak.max(now);
                        if s.before > 0 && now >= s.before {
                            s.grow = false;
                        } else if now > limit {
                            s.before = now;
                            s.behind = s.active;
                            for m in &mut s.done {
                                let before = m.bytes;
                                m.split(n * 2, width, &key)?;
                                sh.bytes.fetch_sub(before - m.bytes, Relaxed);
                            }
                            sh.batches.store(n * 2, Relaxed);
                        }
                    }
                }
            }
            Ok(true)
        })?;
        sh.bytes.fetch_add(new, Relaxed);
        adapt(&mut mine)?;
        let mut s = lock();
        // (there may be more since then)
        let n = sh.batches.load(Relaxed);
        if n != mine.batches {
            let before = mine.bytes;
            mine.split(n, width, &key)?;
            sh.bytes.fetch_sub(before - mine.bytes, Relaxed);
            s.behind -= 1;
        }
        s.done.push(mine);
        s.nulls.append(&mut nulls);
        s.total += total;
        s.active -= 1;
        if s.active == 0 {
            // all of the right side is read
            s.peak = s.peak.max(sh.bytes.load(Relaxed));
            s.inner = (0..n).map(|_| vec![]).collect();
            s.outer = (0..n).map(|_| vec![]).collect();
            let mut parts: Vec<(usize, Vec<_>)> = (0..PARTS).map(|i| (i, vec![])).collect();
            for m in std::mem::take(&mut s.done) {
                for (i, c) in m.cells.into_iter().zip(m.hashes).enumerate() {
                    parts[i].1.push(c);
                }
                for (b, f) in m.files.into_iter().enumerate() {
                    s.inner[b].extend(f);
                }
            }
            s.todo = parts;
            s.phase = 1;
        }
        drop(s);
        sh.cv.notify_all();
    }
    // the parts of the table, each by one process
    let (mut s, _) = shared.wait(&sh.state, &sh.cv, |s| (s.phase > 0).then_some(()))?;
    while let Some((i, rows)) = s.todo.pop() {
        drop(s);
        let mut t = Hashed::new(None, 0.0, width);
        t.cells.reserve_exact(rows.iter().map(|r| r.0.len()).sum());
        for (mut c, mut h) in rows {
            t.cells.append(&mut c);
            t.hashes.append(&mut h);
        }
        j.indexed(&mut t);
        s = lock();
        s.made.push((i, t));
        if s.made.len() == PARTS {
            let mut all = std::mem::take(&mut s.made);
            all.sort_by_key(|p| p.0);
            s.table = Some(Arc::new(all.into_iter().map(|p| p.1).collect()));
            s.phase = 2;
            sh.cv.notify_all();
        }
    }
    drop(s);
    let (mut s, _) = shared.wait(&sh.state, &sh.cv, |s| (s.phase > 1).then_some(()))?;
    let n = sh.batches.load(Relaxed);
    if let Some(instr) = ctx.instr {
        let rows = if builds { s.total + s.nulls.len() } else { 0 };
        let buckets = ((s.total / n).max(1)).next_power_of_two().max(plan.buckets as usize);
        // (every process has read a part of them)
        let share = if rows == 0 { 0 } else { std::mem::take(&mut s.total) as u64 };
        instr.add(node_key(p) + 3, Instr { hash: [n as u64, s.peak as u64, buckets as u64], loops: 1, rows: share, ..Default::default() });
    }
    if s.left {
        return Ok(true);
    }
    if n == 1 {
        // (the last one that is done gives the rows without a match)
        s.active += 1;
        let table = s.table.clone().expect("it is made");
        drop(s);
        let more = run(left, ctx, outer, &mut |lr| match j.key(&lr, false)? {
            Some(h) => j.probe(&table[part_of(h)], h, lr, sink),
            None if j.fill_left() => sink(null_extend(lr, width)),
            None => Ok(true),
        })?;
        drop(table);
        let mut s = lock();
        s.active -= 1;
        if !more || s.active > 0 || s.left || !j.keep_right() {
            return Ok(more);
        }
        s.left = true;
        let (table, nulls) = (s.table.take().expect("it is made"), std::mem::take(&mut s.nulls));
        drop(s);
        // (nobody else has it any more)
        for mut t in Arc::into_inner(table).expect("the last one") {
            if !j.leave(&mut t, sink)? {
                return Ok(false);
            }
        }
        for r in nulls {
            if !sink(j.alone(r))? {
                return Ok(false);
            }
        }
        return Ok(true);
    }
    // ExecParallelHashJoinPartitionOuter(): first all of the left side goes
    // into files. Nobody may give rows away before, as the others wait
    let mut lonely = Store::new(ctx.memory().0);
    if s.phase == 2 {
        s.active += 1;
        drop(s);
        let mut files: Vec<Option<RowFile>> = (0..n).map(|_| None).collect();
        run(left, ctx, outer, &mut |mut lr| {
            match j.key(&lr, false)? {
                Some(h) => {
                    let b = h as usize & (n - 1);
                    only(&mut lr, &j.keep_l);
                    if files[b].is_none() {
                        files[b] = Some(RowFile::create()?);
                    }
                    files[b].as_mut().expect("just made").push(&lr)?;
                }
                None if j.fill_left() => lonely.push(lr)?,
                None => {}
            }
            Ok(true)
        })?;
        s = lock();
        files.into_iter().enumerate().for_each(|(b, f)| s.outer[b].extend(f));
        s.active -= 1;
        if s.active == 0 {
            s.phase = 3;
            sh.cv.notify_all();
        }
    }
    drop(s);
    drop(shared.wait(&sh.state, &sh.cv, |s| (s.phase > 2).then_some(()))?);
    let mut lonely = lonely.into_reader()?;
    while let Some(lr) = lonely.next()? {
        if !sink(null_extend(lr, width))? {
            return Ok(false);
        }
    }
    // each batch by one process
    loop {
        let mut s = lock();
        let b = s.next;
        if b > n {
            return Ok(true);
        }
        s.next += 1;
        if b == n {
            let nulls = std::mem::take(&mut s.nulls);
            drop(s);
            for r in nulls {
                if !sink(j.alone(r))? {
                    return Ok(false);
                }
            }
            return Ok(true);
        }
        let (inner, rows) = (std::mem::take(&mut s.inner[b]), std::mem::take(&mut s.outer[b]));
        let mut table = if b == 0 { s.table.take() } else { None };
        drop(s);
        if rows.is_empty() && !j.keep_right() {
            continue;
        }
        let mut made = match table.take() {
            Some(t) => Arc::into_inner(t).expect("nobody else has it"),
            None => {
                let mut t = Hashed::new(None, f64::MAX, width);
                for f in inner {
                    let mut f = RowReader::new(f)?;
                    while let Some(rr) = f.next()? {
                        t.hashes.push(j.key(&rr, true)?.expect("it had one"));
                        t.cells.extend(rr);
                    }
                }
                j.indexed(&mut t);
                vec![t]
            }
        };
        for f in rows {
            let mut f = RowReader::new(f)?;
            while let Some(lr) = f.next()? {
                let h = j.key(&lr, false)?.expect("it had one");
                let t = if made.len() == 1 { &made[0] } else { &made[part_of(h)] };
                if !j.probe(t, h, lr, sink)? {
                    return Ok(false);
                }
            }
        }
        for t in &mut made {
            if !j.leave(t, sink)? {
                return Ok(false);
            }
        }
    }
}

/// textregexeq / texticregexeq (adt::regexp)
pub fn regex_match(s: &str, pattern: &str, case_insensitive: bool) -> PgResult<bool> {
    let flags = crate::adt::regexp::REG_ADVANCED | if case_insensitive { crate::adt::regexp::REG_ICASE } else { 0 };
    crate::adt::regexp::re_match(s, pattern, flags)
}

pub fn int_range(ty: &DataType) -> PgError {
    let n = match ty {
        DataType::Int2 => "smallint",
        DataType::Int8 => "bigint",
        _ => "integer",
    };
    PgError::new(code::NUMERIC_VALUE_OUT_OF_RANGE, format!("{n} out of range"))
}

pub fn make_int(v: i64, ty: &DataType) -> PgResult<Datum> {
    Ok(match ty {
        DataType::Int2 => Datum::Int2(i16::try_from(v).map_err(|_| int_range(ty))?),
        DataType::Int4 => Datum::Int4(i32::try_from(v).map_err(|_| int_range(ty))?),
        _ => Datum::Int8(v),
    })
}

fn make_float(v: f64, ty: &DataType) -> Datum {
    if *ty == DataType::Float4 { Datum::Float4(v as f32) } else { Datum::Float8(v) }
}

fn arith(op: ArithOp, ty: &DataType, l: &Datum, r: &Datum) -> PgResult<Datum> {
    let div0 = || PgError::new(code::DIVISION_BY_ZERO, "division by zero");
    if ty.is_decimal() {
        let (a, b) = (l.as_numeric().unwrap(), r.as_numeric().unwrap());
        return Ok(Datum::Numeric(match op {
            ArithOp::Add => a.add(&b)?,
            ArithOp::Sub => a.sub(&b)?,
            ArithOp::Mul => a.mul(&b)?,
            ArithOp::Div => a.div(&b)?,
            ArithOp::Mod => a.rem(&b)?,
            ArithOp::Pow => a.power(&b)?,
        }
        .check_format()?));
    }
    if ty.is_integer() {
        let (a, b) = (l.as_i64().unwrap(), r.as_i64().unwrap());
        let v = match op {
            ArithOp::Add => a.checked_add(b),
            ArithOp::Sub => a.checked_sub(b),
            ArithOp::Mul => a.checked_mul(b),
            ArithOp::Div => {
                if b == 0 {
                    return Err(div0());
                }
                a.checked_div(b)
            }
            ArithOp::Mod => {
                if b == 0 {
                    return Err(div0());
                }
                Some(a.checked_rem(b).unwrap_or(0))
            }
            ArithOp::Pow => unreachable!("no integer ^ operator"),
        };
        return make_int(v.ok_or_else(|| int_range(ty))?, ty);
    }
    // float.h: float4_pl ... float8_div with their overflow, underflow
    // and division checks; ^ is dpow()
    use crate::adt::float::{ArithKind, FloatOp, float4_arith, float8_arith};
    let (a, b) = (l.as_f64().unwrap(), r.as_f64().unwrap());
    let kind = match op {
        ArithOp::Add => ArithKind::Add,
        ArithOp::Sub => ArithKind::Sub,
        ArithOp::Mul => ArithKind::Mul,
        ArithOp::Div => ArithKind::Div,
        ArithOp::Mod => unreachable!("no float %"),
        ArithOp::Pow => return Ok(make_float(crate::adt::float::call(FloatOp::Pow, &[a, b], 0)?, ty)),
    };
    if *ty == DataType::Float4 {
        return Ok(Datum::Float4(float4_arith(kind, a as f32, b as f32)?));
    }
    Ok(make_float(float8_arith(kind, a, b)?, ty))
}
