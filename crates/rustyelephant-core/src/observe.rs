//! EXPLAIN ANALYZE of statements that change data, or make a table of a
//! query: the statement runs as it always does, and what its plans counted
//! goes to the same nodes of the plans that EXPLAIN shows. (It makes its own
//! ones, with the names of everything; both have the same nodes.)
//!
//! With that come the numbers of show_modifytable_info() and
//! report_triggers() in src/backend/commands/explain.c, PostgreSQL 19.0.
//!
//! Portions Copyright (c) 1996-2026, PostgreSQL Global Development Group
//! Portions Copyright (c) 1994, Regents of the University of California

use crate::exec::{ExecCtx, eval};
use crate::explain::{Instr, Instrumentation, node_key};
use crate::plan::{BExpr, Bitmap, Plan, Query};
use std::borrow::Cow;
use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::time::{Duration, Instant};

/// What one INSERT, UPDATE, DELETE or MERGE did, or a query
#[derive(Default)]
pub struct Seen {
    /// None: the statement itself, or the name of its WITH query
    pub name: Option<String>,
    /// by the place of the nodes in the plan
    counts: Vec<Option<Instr>>,
    /// what MERGE did with its rows, and how many it had
    pub inserted: u64,
    pub updated: u64,
    pub deleted: u64,
    pub total: u64,
    /// rows that ON CONFLICT did something else with
    pub conflicts: u64,
    /// those that its WHERE took out
    pub filtered: u64,
    /// rows of RETURNING
    pub returned: u64,
    pub took: Duration,
}

impl Seen {
    /// The rows that the plan gave
    pub fn sourced(&self) -> u64 {
        self.counts.first().copied().flatten().map_or(0, |i| i.rows)
    }

    /// A plan of one node that gave so many rows
    pub fn one_node(&mut self, rows: u64) {
        self.counts = vec![Some(Instr { loops: 1, rows, ..Default::default() })];
    }
}

/// A trigger that has fired
pub struct Fired {
    pub rel: String,
    pub name: String,
    pub constraint: Option<String>,
    pub calls: u64,
    pub took: Duration,
}

struct Running {
    seen: Seen,
    instr: Rc<Instrumentation>,
    start: Instant,
}

#[derive(Default)]
struct State {
    timing: bool,
    /// the next statement is the one (or its WITH query of that name)
    next: Option<Option<String>>,
    /// statements inside each other. None: one of a function, which does not
    /// count
    stack: Vec<Option<Running>>,
    done: Vec<Seen>,
    triggers: Vec<Fired>,
}

thread_local! {
    static ON: Cell<bool> = const { Cell::new(false) };
    static HIDDEN: Cell<u32> = const { Cell::new(0) };
    static STATE: RefCell<State> = RefCell::default();
    static ESTIMATES: RefCell<Vec<(String, f64)>> = const { RefCell::new(vec![]) };
}

/// How many rows the data-modifying WITH queries of an EXPLAIN may have, for
/// the plan of what reads them. (It is the same when that runs)
pub struct Estimates(Vec<(String, f64)>);

pub fn estimates() -> Estimates {
    Estimates(ESTIMATES.take())
}

impl Estimates {
    pub fn add(&self, name: &str, rows: f64) {
        ESTIMATES.with_borrow_mut(|e| e.push((name.into(), rows)));
    }
}

impl Drop for Estimates {
    fn drop(&mut self) {
        ESTIMATES.set(std::mem::take(&mut self.0));
    }
}

pub fn estimate(name: &str) -> Option<f64> {
    ESTIMATES.with_borrow(|e| e.iter().rev().find(|e| e.0 == name).map(|e| e.1))
}

/// Is an EXPLAIN ANALYZE of this kind running in this thread?
pub fn on() -> bool {
    ON.get()
}

fn state<T>(f: impl FnOnce(&mut State) -> T) -> Option<T> {
    on().then(|| STATE.with_borrow_mut(f))
}

/// Watch what `f` runs
pub fn watch<T>(timing: bool, f: impl FnOnce() -> T) -> (T, Vec<Seen>, Vec<Fired>) {
    // (one in a function that another one calls)
    let before = STATE.replace(State { timing, next: Some(None), ..Default::default() });
    let (was, hidden) = (ON.replace(true), HIDDEN.replace(0));
    struct Back(bool, u32, Option<State>);
    impl Drop for Back {
        fn drop(&mut self) {
            ON.set(self.0);
            HIDDEN.set(self.1);
            STATE.replace(self.2.take().unwrap_or_default());
        }
    }
    let _back = Back(was, hidden, Some(before));
    let r = f();
    let s = STATE.take();
    (r, s.done, s.triggers)
}

/// Is the next statement the one? It is not any more
pub fn is_next() -> bool {
    state(|s| s.next.take()).flatten().is_some()
}

pub fn next(name: Option<&str>) {
    state(|s| s.next = Some(name.map(String::from)));
}

/// A statement runs, until this is dropped
pub struct Begun(());

pub fn begin() -> Option<Begun> {
    state(|s| {
        let run = s.next.take().map(|name| Running { seen: Seen { name, ..Default::default() }, instr: Rc::new(Instrumentation::new(s.timing)), start: Instant::now() });
        s.stack.push(run);
        Begun(())
    })
}

impl Drop for Begun {
    fn drop(&mut self) {
        state(|s| {
            if let Some(Some(mut r)) = s.stack.pop() {
                r.seen.took = r.start.elapsed();
                s.done.push(r.seen);
            }
        });
    }
}

/// Note something of the statement that runs, if it is watched
pub fn note(f: impl FnOnce(&mut Seen)) {
    state(|s| {
        if let Some(Some(r)) = s.stack.last_mut() {
            f(&mut r.seen);
        }
    });
}

/// What the plan of the statement counts with
pub fn instr() -> Option<Rc<Instrumentation>> {
    state(|s| Some(s.stack.last()?.as_ref()?.instr.clone())).flatten()
}

/// The plan as EXPLAIN shows it: without what the start of the executor
/// takes away
pub fn plan<'q>(q: &'q Query, ctx: &ExecCtx) -> Cow<'q, Query> {
    if ctx.instr.is_none() {
        return Cow::Borrowed(q);
    }
    let mut q = q.clone();
    crate::optimizer::prune_at_start(&mut q.plan, false, &|e| eval(e, &vec![], ctx, None).ok());
    Cow::Owned(q)
}

/// The plan has run: keep what it counted
pub fn ran(p: &Plan) {
    let Some(i) = instr() else { return };
    let mut nodes = i.nodes.borrow_mut();
    let counts = keys(p).into_iter().map(|k| nodes.remove(&k)).collect();
    note(|s| s.counts = counts);
}

/// What was counted, for the same plan of EXPLAIN
pub fn fill(i: &Instrumentation, p: &Plan, seen: &Seen) {
    for (k, c) in keys(p).into_iter().zip(&seen.counts) {
        c.iter().for_each(|c| i.add(k, *c));
    }
}

/// All addresses that the nodes of a plan count with (see Instrumentation)
fn keys(p: &Plan) -> Vec<usize> {
    fn bitmap(b: &Bitmap, out: &mut Vec<usize>) {
        out.push(b as *const Bitmap as usize);
        match b {
            Bitmap::Index(i) => out.push(i as *const crate::plan::BitmapIndex as usize),
            Bitmap::And { parts, .. } | Bitmap::Or { parts, .. } => parts.iter().for_each(|p| bitmap(p, out)),
        }
    }
    fn expr(e: &BExpr, out: &mut Vec<usize>) {
        e.visit(&mut |x| {
            if let BExpr::SubLink { plan, .. } = x {
                walk(&plan.plan, out);
            }
        });
    }
    fn walk(p: &Plan, out: &mut Vec<usize>) {
        out.extend((0..4).map(|k| node_key(p) + k));
        if let Plan::IndexScan { tree: Some(t), .. } = p {
            bitmap(&t.root, out);
        }
        p.exprs().into_iter().for_each(|e| expr(e, out));
        p.inputs().into_iter().for_each(|p| walk(p, out));
    }
    let mut out = vec![];
    walk(p, &mut out);
    out
}

// ----------------------------------------------------------------------
// Triggers
// ----------------------------------------------------------------------

/// Do triggers that fire now belong to the statement?
fn counts(s: &State) -> bool {
    HIDDEN.get() == 0 && s.stack.last().is_none_or(Option::is_some)
}

/// Triggers of a relation that fire, until this is dropped
pub struct Firing {
    at: usize,
    start: Instant,
}

/// `name`: of a trigger that is one of a constraint, as RI_... of a foreign
/// key, with `constraint`
pub fn fire(rel: &str, name: &str, constraint: Option<&str>, calls: usize) -> Option<Firing> {
    state(|s| {
        if !counts(s) {
            return None;
        }
        let at = s.triggers.iter().position(|t| t.rel == rel && t.name == name && t.constraint.as_deref() == constraint).unwrap_or_else(|| {
            s.triggers.push(Fired { rel: rel.into(), name: name.into(), constraint: constraint.map(String::from), calls: 0, took: Duration::ZERO });
            s.triggers.len() - 1
        });
        s.triggers[at].calls += calls as u64;
        Some(Firing { at, start: Instant::now() })
    })
    .flatten()
}

impl Drop for Firing {
    fn drop(&mut self) {
        state(|s| s.triggers.get_mut(self.at).iter_mut().for_each(|t| t.took += self.start.elapsed()));
    }
}

/// Triggers fire that PostgreSQL does not tell of: those of a statement
/// inside a foreign key's action
pub struct Hide(());

pub fn hide() -> Hide {
    HIDDEN.set(HIDDEN.get() + 1);
    Hide(())
}

impl Drop for Hide {
    fn drop(&mut self) {
        HIDDEN.set(HIDDEN.get() - 1);
    }
}
