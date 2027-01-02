//! Parallel query: Gather and GatherMerge (nodeGather.c, nodeGatherMerge.c)
//! start threads that run the same plan as the statement's own thread, and
//! take their rows. What execParallel.c puts into dynamic shared memory for
//! the nodes below, so that they divide their work, is in [`Shared`].
//!
//! Portions Copyright (c) 1996-2026, PostgreSQL Global Development Group
//! Portions Copyright (c) 1994, Regents of the University of California

use crate::catalog::{Catalog, Row};
use crate::error::{PgError, PgResult};
use crate::exec::{ExecCtx, Outer, Sink, bytes_of, run, sort_cmp};
use crate::explain::{Instr, Instrumentation, node_key};
use crate::interrupt::{Interrupt, check_for_interrupts};
use crate::plan::{BExpr, Gather, Plan, Query, SortKey, SubLinkKind};
use crate::storage::codec::cmp_prefix;
use crate::storage::{KeyRange, Storage, Txn};
use crate::types::Datum;
use std::any::Any;
use std::cmp::Ordering;
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst};
use std::sync::mpsc::{Receiver, RecvTimeoutError, SyncSender, TryRecvError, sync_channel};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::Duration;

/// So many leaf pages are a piece of a scan
const PAGES: usize = 16;
/// Rows go to the leader in batches of so many, or so many bytes
const ROWS: usize = 256;
const BYTES: usize = 64 << 10;
/// and so many batches can wait there
const QUEUE: usize = 8;

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

// ----------------------------------------------------------------------
// What the processes share
// ----------------------------------------------------------------------

/// The state of the nodes below a Gather that know of each other, by the
/// address of the node
#[derive(Default)]
pub struct Shared {
    nodes: Mutex<HashMap<usize, Arc<dyn Any + Send + Sync>>>,
    /// one of them has failed, or no more rows are wanted
    stop: AtomicBool,
}

/// What waits for another process that will not come gives this up
const STOPPED: &str = "stopped";

impl Shared {
    pub fn node<T: Any + Send + Sync>(&self, key: usize, make: impl FnOnce() -> T) -> Arc<T> {
        let n = lock(&self.nodes).entry(key).or_insert_with(|| Arc::new(make())).clone();
        n.downcast().unwrap_or_else(|_| unreachable!("a node has one kind of state"))
    }

    pub fn scan(&self, key: usize, ranges: impl FnOnce() -> Vec<KeyRange>) -> Arc<Scan> {
        self.node(key, || Scan(Mutex::new(ranges().into())))
    }

    /// The keys of a bitmap, which the first process finds for all
    pub fn keys(&self, key: usize, find: impl FnOnce() -> PgResult<Vec<Vec<Datum>>>) -> PgResult<Arc<Keys>> {
        let slot = self.node(key, || Mutex::new(None::<Arc<Keys>>));
        let mut slot = lock(&slot);
        if let Some(k) = &*slot {
            return Ok(k.clone());
        }
        let k = Arc::new(Keys { keys: find()?, next: AtomicUsize::new(0) });
        *slot = Some(k.clone());
        Ok(k)
    }

    pub fn parts(&self, key: usize, n: usize) -> Arc<Parts> {
        self.node(key, || Parts(Mutex::new(vec![(0, false); n])))
    }

    /// Wait until `ready` finds something in the state, which the others
    /// change. They must not wait for this process meanwhile: nobody waits
    /// here after he has given rows away
    pub fn wait<'m, T, R>(&self, state: &'m Mutex<T>, cv: &Condvar, mut ready: impl FnMut(&mut T) -> Option<R>) -> PgResult<(MutexGuard<'m, T>, R)> {
        let mut g = lock(state);
        loop {
            if let Some(r) = ready(&mut g) {
                return Ok((g, r));
            }
            if self.stop.load(SeqCst) {
                return Err(PgError::new(STOPPED, "another process of the parallel query has stopped"));
            }
            g = cv.wait_timeout(g, Duration::from_millis(20)).unwrap_or_else(|e| e.into_inner()).0;
            crate::interrupt::check_for_interrupts_locked()?;
        }
    }
}

/// ParallelTableScanDesc, BTParallelScanDesc: the ranges that nobody has
/// taken yet
pub struct Scan(Mutex<VecDeque<KeyRange>>);

impl Scan {
    /// The next piece; `end` finds where it ends (RowSource::piece())
    pub fn next(&self, end: impl FnOnce(&KeyRange, usize) -> PgResult<Option<Vec<Datum>>>, back: bool) -> PgResult<Option<KeyRange>> {
        let mut all = lock(&self.0);
        let Some(r) = all.front() else { return Ok(None) };
        let edge = if back { &r.lo } else { &r.hi };
        let Some(k) = end(r, PAGES)?.filter(|k| {
            edge.as_ref().is_none_or(|(e, incl)| match cmp_prefix(k, e) {
                Ordering::Equal => *incl,
                c => (c == Ordering::Greater) == back,
            })
        }) else {
            return Ok(all.pop_front());
        };
        let (before, from) = (KeyRange { hi: Some((k.clone(), false)), ..r.clone() }, KeyRange { lo: Some((k, true)), ..r.clone() });
        let (piece, rest) = if back { (from, before) } else { (before, from) };
        all[0] = rest;
        Ok(Some(piece))
    }
}

/// ParallelBitmapHeapState
pub struct Keys {
    keys: Vec<Vec<Datum>>,
    next: AtomicUsize,
}

impl Keys {
    pub fn next(&self) -> Option<&[Vec<Datum>]> {
        let at = self.next.fetch_add(ROWS, SeqCst);
        (at < self.keys.len()).then(|| &self.keys[at..self.keys.len().min(at + ROWS)])
    }
}

/// ParallelAppendState: how many processes run each part, and whether it
/// has no more rows
pub struct Parts(Mutex<Vec<(u32, bool)>>);

impl Parts {
    /// choose_next_subplan_for_worker(): first the parts that only one
    /// process can run
    pub fn next(&self, done: &[bool], alone: usize, gone: impl Fn(usize) -> bool) -> Option<usize> {
        let mut all = lock(&self.0);
        let free = |i: &usize| !gone(*i);
        let one = (0..alone).filter(free).find(|i| all[*i].0 == 0);
        let i = one.or_else(|| (alone..all.len()).filter(free).filter(|i| !all[*i].1 && !done[*i]).min_by_key(|i| all[*i].0))?;
        all[i].0 += 1;
        Some(i)
    }

    pub fn finish(&self, i: usize) {
        lock(&self.0)[i].1 = true;
    }
}

// ----------------------------------------------------------------------
// Workers
// ----------------------------------------------------------------------

/// Where the rows of another thread's scans come from
pub struct Reader<'a> {
    pub storage: &'a Storage,
    pub txn: Txn,
    pub catalog: &'a Catalog,
}

/// What the running statement has set up on its thread, for another one
/// (InitializeParallelDSM())
struct Here {
    names: crate::names::Saved,
    catalog: Option<Arc<Catalog>>,
    types: Arc<crate::pgtype::Types>,
    procs: Arc<Vec<crate::pgcat::UserProc>>,
    opers: Arc<Vec<crate::pgcat::UserOper>>,
    casts: Arc<Vec<crate::pgcat::UserCast>>,
    classes: Arc<crate::opclasscmds::Classes>,
    tsearch: Arc<Vec<crate::tsearch::objects::Object>>,
    clock: crate::datetime::Ctx,
    escape: bool,
    spill: crate::spill::Limits,
}

impl Here {
    fn new() -> Here {
        Here {
            names: crate::names::save(),
            catalog: crate::syscat::current_catalog(),
            types: crate::pgtype::current(),
            procs: crate::pgcat::user_procs(),
            opers: crate::pgcat::user_opers(),
            casts: crate::pgcat::user_casts(),
            classes: crate::opclasscmds::user_classes(),
            tsearch: crate::tsearch::objects::user_objects(),
            clock: crate::datetime::ctx(),
            escape: crate::adt::bytea::output_escape(),
            spill: crate::spill::limits(),
        }
    }

    fn enter(&self) {
        crate::names::restore(&self.names);
        if let Some(c) = &self.catalog {
            crate::syscat::enter(c);
        }
        crate::pgtype::enter(self.types.clone());
        crate::pgcat::set_user_procs(self.procs.clone());
        crate::pgcat::set_user_opers(self.opers.clone());
        crate::pgcat::set_user_casts(self.casts.clone());
        crate::opclasscmds::set_user_classes(self.classes.clone());
        crate::tsearch::objects::set_user_objects(self.tsearch.clone());
        crate::datetime::set_ctx(self.clock.clone());
        crate::adt::bytea::set_output_escape(self.escape);
        crate::spill::set_limits(&self.spill);
    }
}

/// The workers that run in the whole server (max_parallel_workers)
static RUNNING: AtomicUsize = AtomicUsize::new(0);

struct Slots(usize);

impl Slots {
    fn take(want: usize, most: usize) -> Slots {
        let mut got = 0;
        let _ = RUNNING.fetch_update(SeqCst, SeqCst, |n| {
            got = want.min(most.saturating_sub(n));
            Some(n + got)
        });
        Slots(got)
    }
}

impl Drop for Slots {
    fn drop(&mut self) {
        RUNNING.fetch_sub(self.0, SeqCst);
    }
}

type Batch = PgResult<(Vec<Row>, isize)>;

/// Rows on the way to the leader
struct Outbox {
    rows: Vec<Row>,
    bytes: isize,
    to: SyncSender<Batch>,
}

impl Outbox {
    fn push(&mut self, r: Row) -> bool {
        self.bytes += (size_of::<Row>() + r.capacity() * size_of::<Datum>() + r.iter().map(bytes_of).sum::<usize>()) as isize;
        self.rows.push(r);
        if self.rows.len() < ROWS && self.bytes < BYTES as isize { true } else { self.send() }
    }

    /// (the leader frees their memory)
    fn send(&mut self) -> bool {
        let n = std::mem::take(&mut self.bytes);
        crate::memory::give_away(n);
        self.to.send(Ok((std::mem::take(&mut self.rows), n))).is_ok()
    }
}

/// The others do not wait for one that has failed inside
struct Failing<'a>(&'a Shared, &'a [Interrupt]);

impl Drop for Failing<'_> {
    fn drop(&mut self) {
        if std::thread::panicking() {
            self.0.stop.store(true, SeqCst);
            self.1.iter().for_each(Interrupt::cancel);
        }
    }
}

/// What a worker leaves behind
struct Left {
    nodes: HashMap<usize, Instr>,
    counted: crate::stats::Pending,
}

#[allow(clippy::too_many_arguments)]
fn worker(g: &Gather, r: Reader, here: &Here, known: &[(Arc<Query>, Vec<Row>)], ctx: (&[Datum], &crate::analyze::SessionInfo, Option<bool>, Option<(usize, usize)>), outer: Option<&Outer>, shared: &Arc<Shared>, interrupt: &Interrupt, to: SyncSender<Batch>) -> Left {
    crate::stack::set_stack_base();
    let _failing = Failing(shared, &[]);
    interrupt.enter();
    here.enter();
    let _memory = crate::memory::begin_statement();
    let Reader { storage, txn, catalog } = r;
    let rows = crate::engine::TxnRows::new(storage, &txn, catalog);
    let instr = ctx.2.map(Instrumentation::new);
    let mut out = Outbox { rows: vec![], bytes: 0, to };
    let done = {
        let bound = ctx.3;
        let mut ctx = ExecCtx::new(catalog, &rows, ctx.0, ctx.1);
        ctx.bound.set(bound);
        ctx.instr = instr.as_ref();
        ctx.know(known);
        ctx.share(Some(shared.clone()));
        run(&g.input, &ctx, outer, &mut |r| Ok(out.push(r)))
    };
    match done {
        Ok(more) => {
            if more && !out.rows.is_empty() {
                out.send();
            }
        }
        Err(e) => {
            shared.stop.store(true, SeqCst);
            if e.sqlstate != STOPPED {
                let _ = out.to.send(Err(e.with_context("parallel worker")));
            }
        }
    }
    let counted = crate::stats::counted_here();
    crate::syscat::leave();
    Left { nodes: instr.map(|i| i.nodes.take()).unwrap_or_default(), counted }
}

/// The InitPlans below a Gather run before its workers start
/// (ExecParallelCreate())
fn init_plans(p: &Plan, ctx: &ExecCtx, outer: Option<&Outer>) -> PgResult<()> {
    let mut found = Vec::new();
    find_init_plans(p, &mut found);
    found.iter().try_for_each(|e| crate::exec::eval(e, &vec![], ctx, outer).map(drop))
}

fn find_init_plans(p: &Plan, out: &mut Vec<BExpr>) {
    for e in p.exprs() {
        e.transform(&mut |x| {
            if let BExpr::SubLink { kind: SubLinkKind::Exists | SubLinkKind::Scalar | SubLinkKind::MinMax | SubLinkKind::Array, plan, .. } = x
                && !crate::analyze::is_correlated(plan)
            {
                out.push(x.clone());
                return Some(BExpr::Const(Datum::Null));
            }
            None
        });
    }
    p.inputs().into_iter().for_each(|p| find_init_plans(p, out));
}

/// Is there a subquery that runs once, before the plan?
pub fn has_init_plans(p: &Plan) -> bool {
    let mut found = Vec::new();
    find_init_plans(p, &mut found);
    !found.is_empty()
}

/// ExecGather(), ExecGatherMerge()
pub(crate) fn gather(p: &Plan, g: &Gather, ctx: &ExecCtx, outer: Option<&Outer>, sink: &mut Sink) -> PgResult<bool> {
    let setting = |n: &str| ctx.session.setting(n);
    let most = setting("max_parallel_workers").and_then(|v| v.parse().ok()).unwrap_or(8);
    let bound = ctx.bound.take();
    let slots = Slots::take(if cfg!(target_family = "wasm") { 0 } else { g.workers as usize }, most);
    let mut readers = Vec::new();
    if slots.0 > 0 {
        lock_tables(&g.input, ctx)?;
        init_plans(&g.input, ctx, outer)?;
        ctx.memory();
        readers.extend((0..slots.0).map_while(|_| ctx.rows.reader()));
    }
    if readers.is_empty() {
        let before = ctx.share(None);
        ctx.bound.set(bound);
        let r = run(&g.input, ctx, outer, sink);
        ctx.share(before);
        return r;
    }
    let launched = readers.len();
    let (here, known, shared) = (Here::new(), ctx.known(), Arc::new(Shared::default()));
    let stops: Vec<Interrupt> = readers.iter().map(|_| Interrupt::default()).collect();
    let with = (ctx.params, ctx.session, ctx.instr.map(|i| i.timing), bound);
    let leads = !g.single && setting("parallel_leader_participation").is_none_or(|v| v != "off");
    std::thread::scope(|s| {
        let mut from = Vec::new();
        let mut threads = Vec::new();
        let one = g.merge.is_none().then(|| sync_channel::<Batch>(QUEUE * launched));
        for (r, stop) in readers.into_iter().zip(&stops) {
            let to = match &one {
                Some((to, _)) => to.clone(),
                None => {
                    let (to, rx) = sync_channel(QUEUE);
                    from.push(rx);
                    to
                }
            };
            let (here, known, shared) = (&here, &known, &shared);
            let t = std::thread::Builder::new().name("parallel worker".into()).stack_size(crate::stack::SESSION_STACK);
            match t.spawn_scoped(s, move || worker(g, r, here, known, with, outer, shared, stop, to)) {
                Ok(t) => threads.push(t),
                Err(e) => return Err(PgError::new("53000", format!("could not start a parallel worker: {e}"))),
            }
        }
        if let Some((to, rx)) = one {
            drop(to);
            from.push(rx);
        }
        let _failing = Failing(&shared, &stops);
        let before = ctx.share(Some(shared.clone()));
        ctx.bound.set(bound);
        let mut all = Inbox { from, heads: vec![] };
        let r = match &g.merge {
            None => take(g, leads, &all, ctx, outer, sink),
            Some(keys) => merge(g, keys, leads, &mut all, ctx, outer, sink),
        };
        ctx.share(before);
        // what they still do is not wanted
        let over = !matches!(r, Ok(true));
        if over {
            shared.stop.store(true, SeqCst);
            stops.iter().for_each(Interrupt::cancel);
        }
        // the reason why others have stopped
        let r = match r {
            Err(e) if e.sqlstate == STOPPED => Err(all.error().unwrap_or(e)),
            r => r,
        };
        drop(all);
        for (i, t) in threads.into_iter().enumerate() {
            match t.join() {
                Ok(left) => {
                    if let Some(instr) = ctx.instr {
                        instr.worker(i as u32, left.nodes);
                    }
                    crate::stats::add_worker(left.counted);
                }
                Err(e) => std::panic::resume_unwind(e),
            }
        }
        stops.iter().for_each(Interrupt::reset);
        if let Some(instr) = ctx.instr {
            instr.add(node_key(p), Instr { hash: [launched as u64, 0, 0], ..Default::default() });
        }
        r
    })
}

/// The leader takes the locks that the workers need
fn lock_tables(p: &Plan, ctx: &ExecCtx) -> PgResult<()> {
    if let Plan::SeqScan { table, .. } | Plan::IndexScan { table, .. } | Plan::IndexNestLoop { table, .. } = p {
        ctx.rows.lock_to_read(table)?;
    }
    for e in p.exprs() {
        let mut r = Ok(());
        e.transform(&mut |x| {
            if let BExpr::SubLink { plan, .. } = x
                && r.is_ok()
            {
                r = lock_tables(&plan.plan, ctx);
            }
            None
        });
        r?;
    }
    p.inputs().into_iter().try_for_each(|p| lock_tables(p, ctx))
}

/// The queues from the workers; of GatherMerge, the rows that have come and
/// not been used yet, the next one last
struct Inbox {
    from: Vec<Receiver<Batch>>,
    heads: Vec<Vec<Row>>,
}

fn received((rows, bytes): (Vec<Row>, isize)) -> Vec<Row> {
    crate::memory::give_away(-bytes);
    rows
}

/// The next rows of a worker, when they come; None: it has no more
fn wait(rx: &Receiver<Batch>) -> PgResult<Option<Vec<Row>>> {
    loop {
        match rx.recv_timeout(Duration::from_millis(20)) {
            Ok(b) => return b.map(|b| Some(received(b))),
            Err(RecvTimeoutError::Disconnected) => return Ok(None),
            Err(RecvTimeoutError::Timeout) => check_for_interrupts()?,
        }
    }
}

impl Inbox {
    /// Why has a worker stopped?
    fn error(&self) -> Option<PgError> {
        self.from.iter().find_map(|rx| {
            loop {
                match rx.recv_timeout(Duration::from_secs(5)) {
                    Ok(Err(e)) => return Some(e),
                    Ok(Ok(b)) => drop(received(b)),
                    Err(_) => return None,
                }
            }
        })
    }

    /// Is there a row of this worker? (It waits for it)
    fn fill(&mut self, i: usize) -> PgResult<bool> {
        while self.heads[i].is_empty() {
            let Some(mut rows) = wait(&self.from[i])? else { return Ok(false) };
            rows.reverse();
            self.heads[i] = rows;
        }
        Ok(true)
    }
}

/// The rows of all in any order
fn take(g: &Gather, leads: bool, all: &Inbox, ctx: &ExecCtx, outer: Option<&Outer>, sink: &mut Sink) -> PgResult<bool> {
    let rx = &all.from[0];
    if leads {
        let mut n = 0;
        let more = run(&g.input, ctx, outer, &mut |r| {
            n += 1;
            if n % 32 == 0 {
                loop {
                    match rx.try_recv() {
                        Ok(b) => {
                            for r in received(b?) {
                                if !sink(r)? {
                                    return Ok(false);
                                }
                            }
                        }
                        Err(TryRecvError::Empty | TryRecvError::Disconnected) => break,
                    }
                }
            }
            sink(r)
        })?;
        if !more {
            return Ok(false);
        }
    }
    while let Some(rows) = wait(rx)? {
        for r in rows {
            if !sink(r)? {
                return Ok(false);
            }
        }
    }
    Ok(true)
}

/// The rows of each are in order: merge them
fn merge(g: &Gather, keys: &[SortKey], leads: bool, all: &mut Inbox, ctx: &ExecCtx, outer: Option<&Outer>, sink: &mut Sink) -> PgResult<bool> {
    let n = all.from.len();
    all.heads = vec![vec![]; n];
    // (the values that are compared, of the next row of each)
    let value = |r: &Row| keys.iter().map(|k| crate::exec::eval(&k.expr, r, ctx, outer)).collect::<PgResult<Vec<Datum>>>();
    let cmp = |a: &[Datum], b: &[Datum]| keys.iter().zip(a.iter().zip(b)).map(|(k, (x, y))| sort_cmp(x, y, k.desc, k.nulls_first)).find(|c| c.is_ne()).unwrap_or(Ordering::Equal);
    let mut next: Option<Vec<Option<Vec<Datum>>>> = None;
    // give the rows of the workers that come before this one (None: all)
    let mut others = |upto: Option<&[Datum]>, sink: &mut Sink| -> PgResult<bool> {
        if next.is_none() {
            next = Some((0..n).map(|i| if all.fill(i)? { all.heads[i].last().map(&value).transpose() } else { Ok(None) }).collect::<PgResult<_>>()?);
        }
        let next = next.as_mut().expect("just made");
        loop {
            let first = (0..n).filter(|i| next[*i].is_some()).min_by(|a, b| cmp(next[*a].as_ref().expect("it is"), next[*b].as_ref().expect("it is")));
            let Some(i) = first else { return Ok(true) };
            if upto.is_some_and(|u| cmp(next[i].as_ref().expect("it is"), u).is_ge()) {
                return Ok(true);
            }
            check_for_interrupts()?;
            let r = all.heads[i].pop().expect("a row");
            if !sink(r)? {
                return Ok(false);
            }
            next[i] = if all.fill(i)? { all.heads[i].last().map(&value).transpose()? } else { None };
        }
    };
    if leads {
        let more = run(&g.input, ctx, outer, &mut |r| {
            let v = value(&r)?;
            Ok(others(Some(&v), sink)? && sink(r)?)
        })?;
        if !more {
            return Ok(false);
        }
    }
    others(None, sink)
}

// ----------------------------------------------------------------------
// What can run in a worker (clauses.c: max_parallel_hazard())
// ----------------------------------------------------------------------

/// PROPARALLEL_SAFE, _RESTRICTED and _UNSAFE
#[derive(Clone, Copy, PartialEq, PartialOrd)]
enum Hazard {
    Safe,
    Restricted,
    Unsafe,
}

fn one(e: &BExpr) -> Hazard {
    use crate::plan::ScalarFunc;
    use crate::syscat::CatFunc;
    use Hazard::*;
    match e {
        BExpr::UserFn { call, .. } => match call.func.parallel {
            's' => Safe,
            'r' => Restricted,
            _ => Unsafe,
        },
        BExpr::Func { func: ScalarFunc::Random(_), .. } => Restricted,
        // (most of them are safe, but for those that change something)
        BExpr::Cat { func, .. } => match func {
            CatFunc::FormatType
            | CatFunc::TableIsVisible
            | CatFunc::TypeIsVisible
            | CatFunc::FunctionIsVisible
            | CatFunc::OperatorIsVisible
            | CatFunc::GetUserById
            | CatFunc::InputIsValid
            | CatFunc::TextSearch(_)
            | CatFunc::EnumRange(_)
            | CatFunc::GetExpr
            | CatFunc::GetIndexDef
            | CatFunc::GetConstraintDef
            | CatFunc::RecordImage(_)
            | CatFunc::FloatCombine(_)
            | CatFunc::RowTid
            | CatFunc::HasPrivilege(_) => Safe,
            _ => Unsafe,
        },
        BExpr::OuterColumn { .. } | BExpr::SrfCall { .. } | BExpr::TableOid | BExpr::Ctid => Restricted,
        BExpr::Domain { .. } => Restricted,
        // (an InitPlan runs before the workers start)
        BExpr::SubLink { kind, plan, .. } => {
            if crate::analyze::is_correlated(plan) {
                Restricted
            } else if matches!(kind, SubLinkKind::Exists | SubLinkKind::Scalar | SubLinkKind::MinMax | SubLinkKind::Array) || safe_plan(&plan.plan) {
                Safe
            } else {
                Restricted
            }
        }
        _ => Safe,
    }
}

fn hazard(e: &BExpr) -> Hazard {
    let mut worst = Hazard::Safe;
    e.visit(&mut |x| {
        let h = one(x);
        if h > worst {
            worst = h;
        }
    });
    worst
}

/// is_parallel_safe()
pub fn is_safe(e: &BExpr) -> bool {
    hazard(e) == Hazard::Safe
}

/// Can a worker run all of this plan by itself?
pub fn safe_plan(p: &Plan) -> bool {
    let own = match p {
        Plan::Gather(_) | Plan::CteScan { .. } | Plan::WorkTableScan { .. } | Plan::With { .. } | Plan::RecursiveUnion { .. } | Plan::LockRows { .. } | Plan::Limit { .. } | Plan::LateralFunction { .. } | Plan::Lateral { .. } => false,
        Plan::SeqScan { table, rel } | Plan::IndexScan { table, rel, .. } | Plan::IndexNestLoop { table, rel, .. } => rel.parallel == 0 && !crate::names::in_temp(table),
        Plan::Append(a) => a.parallel == 0,
        Plan::Values { rel, .. } => !rel.cte,
        Plan::FunctionScan { func, .. } => matches!(func, crate::syscat::Srf::GenerateSeries | crate::syscat::Srf::GenerateSeriesTs | crate::syscat::Srf::Unnest),
        Plan::Agg { aggs, .. } => aggs.iter().all(|a| a.def.calls.is_none()),
        Plan::WindowAgg { .. } => false,
        _ => true,
    };
    own && p.exprs().into_iter().all(is_safe) && p.inputs().into_iter().all(safe_plan)
}

/// standard_planner(): can any part of the query run in parallel?
/// (Nothing in it may change what others see)
pub fn is_allowed(p: &Plan) -> bool {
    let own = match p {
        Plan::LockRows { .. } => false,
        Plan::Values { rel, .. } => !rel.cte,
        Plan::Agg { aggs, .. } => aggs.iter().all(|a| a.def.calls.is_none()),
        Plan::FunctionScan { func, .. } | Plan::LateralFunction { func, .. } => !matches!(func, crate::syscat::Srf::User),
        _ => true,
    };
    own && p.inputs().into_iter().all(is_allowed)
        && p.exprs().into_iter().all(|e| {
            let mut ok = true;
            e.visit(&mut |x| {
                ok &= match x {
                    BExpr::SubLink { plan, .. } => is_allowed(&plan.plan),
                    x => one(x) != Hazard::Unsafe,
                };
            });
            ok
        })
}

/// The workers that are planned for a partial plan (path->parallel_workers;
/// 0: it is none)
pub fn planned(p: &Plan) -> u32 {
    match p {
        Plan::Gather(_) => 0,
        Plan::SeqScan { rel, .. } | Plan::IndexScan { rel, .. } => rel.parallel,
        Plan::Append(a) if a.parallel > 0 => a.parallel,
        Plan::Append(a) => a.parts.iter().map(|p| planned(&p.plan)).max().unwrap_or(0),
        // (the left side is what is divided)
        p => p.inputs().first().map_or(0, |p| planned(p)),
    }
}
