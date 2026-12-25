//! Window functions: a port of executor/nodeWindowAgg.c (partitions, peer
//! groups, ROWS/RANGE/GROUPS frames with exclusion, aggregates over the
//! frame) and utils/adt/windowfuncs.c (row_number, rank, dense_rank,
//! percent_rank, cume_dist, ntile, lag, lead, first_value, last_value,
//! nth_value, with RESPECT/IGNORE NULLS), plus the btree in_range support
//! functions that RANGE offset frames compare with.
//!
//! The windows work one after the other: each sorts its rows (stably) by its
//! partition and order keys, as the Sort below each WindowAgg node does,
//! keeps one partition at a time, in memory or on disk (spill.rs), and goes
//! through it row by row. The output keeps the order of the last sort; each
//! row is followed by the results of all window functions in reverse order
//! (so that `BExpr::WindowRef(k)` is `row[len - 1 - k]`).
//!
//! Portions Copyright (c) 1996-2026, PostgreSQL Global Development Group
//! Portions Copyright (c) 1994, Regents of the University of California

use crate::ast::{FrameExclude, FrameMode};
use crate::catalog::Row;
use crate::error::{PgError, PgResult, code};
use crate::exec::{ExecCtx, Outer, eval};
use crate::node_agg as na;
use crate::plan::{FrameBoundSpec, WinFunc, WinKind, WindowClause};
use crate::spill::{RowSort, SortColumn, Store};
use crate::types::{Datum, compare_datums};
use std::cmp::Ordering;

fn same(a: &Datum, b: &Datum) -> bool {
    match (a.is_null(), b.is_null()) {
        (true, true) => true,
        (false, false) => compare_datums(a, b) == Ordering::Equal,
        _ => false,
    }
}

fn same_all(a: &[Datum], b: &[Datum]) -> bool {
    a.iter().zip(b).all(|(x, y)| same(x, y))
}

/// The windows of a WindowAgg, to which its input goes row by row
pub struct Windows<'a> {
    windows: Vec<Window<'a>>,
    /// how many results follow each row
    results: usize,
    env: Env<'a>,
}

#[derive(Clone, Copy)]
struct Env<'a> {
    ctx: &'a ExecCtx<'a>,
    outer: Option<&'a Outer<'a>>,
}

type Sink<'s> = dyn FnMut(Row) -> PgResult<bool> + 's;

/// One window clause, with the functions that use it. The rows that it keeps
/// have more values after the results: those of the partition's and the
/// order's keys, and then the arguments of each function and its filter
struct Window<'a> {
    clause: &'a WindowClause,
    funcs: Vec<Func<'a>>,
    /// the length of a row with its results
    width: Option<usize>,
    /// the input comes in the order of the keys
    sorted: bool,
    sort: Option<RowSort>,
    part: Store,
    /// the values of the partition's keys
    key: Vec<Datum>,
    offsets: Option<(Option<Datum>, Option<Datum>)>,
}

struct Func<'a> {
    f: &'a WinFunc,
    /// which function it is: its result is so far from the end of a row
    number: usize,
    /// where its arguments are, after the keys, and behind them the filter
    args: std::ops::Range<usize>,
}

impl<'a> Windows<'a> {
    /// `sorted`: the input is in the order that the first window wants
    pub fn new(windows: &'a [WindowClause], funcs: &'a [WinFunc], sorted: bool, ctx: &'a ExecCtx<'a>, outer: Option<&'a Outer<'a>>) -> Windows<'a> {
        let work_mem = ctx.memory().0;
        let mut of = Vec::new();
        for (i, clause) in windows.iter().enumerate() {
            let mut at = clause.partition.len() + clause.order.len();
            let own = funcs.iter().enumerate().filter(|(_, f)| f.winref == i).map(|(number, f)| {
                let args = at..at + f.args.len();
                at = args.end + 1;
                Func { f, number, args }
            });
            let own: Vec<Func> = own.collect();
            if !own.is_empty() {
                let sorted = i == 0 && sorted || clause.partition.is_empty() && clause.order.is_empty();
                of.push(Window { clause, funcs: own, width: None, sorted, sort: None, part: Store::new(work_mem), key: vec![], offsets: None });
            }
        }
        Windows { windows: of, results: funcs.len(), env: Env { ctx, outer } }
    }

    /// Another row
    pub fn push(&mut self, mut row: Row, sink: &mut Sink) -> PgResult<bool> {
        row.extend(std::iter::repeat_n(Datum::Null, self.results));
        push(&mut self.windows, row, self.env, sink)
    }

    /// There are no more rows, or none that have anything to do with those
    /// so far
    pub fn end(&mut self, sink: &mut Sink) -> PgResult<bool> {
        end(&mut self.windows, self.env, sink)
    }
}

/// A row for the first of some windows; the last one's go out
fn push(windows: &mut [Window], mut row: Row, env: Env, sink: &mut Sink) -> PgResult<bool> {
    let Some((w, rest)) = windows.split_first_mut() else { return sink(row) };
    let Env { ctx, outer } = env;
    let width = *w.width.get_or_insert(row.len());
    // each expression is evaluated once per row
    row.reserve_exact(w.funcs.last().map_or(0, |f| f.args.end + 1));
    for e in w.clause.partition.iter().chain(w.clause.order.iter().map(|k| &k.expr)) {
        row.push(eval(e, &row, ctx, outer)?);
    }
    for f in &w.funcs {
        for e in &f.f.args {
            row.push(eval(e, &row, ctx, outer)?);
        }
        row.push(match &f.f.filter {
            Some(e) => Datum::Bool(eval(e, &row, ctx, outer)? == Datum::Bool(true)),
            None => Datum::Bool(true),
        });
    }
    if w.sorted {
        return w.add(row, rest, env, sink);
    }
    let clause = w.clause;
    let sort = w.sort.get_or_insert_with(|| {
        let keys = clause.partition.iter().map(|_| (false, false)).chain(clause.order.iter().map(|k| (k.desc, k.nulls_first)));
        let by = keys.enumerate().map(|(i, (desc, nulls_first))| SortColumn { column: width + i, desc, nulls_first });
        RowSort::new(by.collect(), ctx.memory().0, None)
    });
    sort.push(row)?;
    Ok(true)
}

fn end(windows: &mut [Window], env: Env, sink: &mut Sink) -> PgResult<bool> {
    let Some((w, rest)) = windows.split_first_mut() else { return Ok(true) };
    if let Some(mut s) = w.sort.take()
        && !s.finish(&mut |r| w.add(r, rest, env, sink))?
    {
        return Ok(false);
    }
    Ok(w.partition(rest, env, sink)? && end(rest, env, sink)?)
}

impl Window<'_> {
    /// The next row in the order of the keys
    fn add(&mut self, row: Row, rest: &mut [Window], env: Env, sink: &mut Sink) -> PgResult<bool> {
        let n = self.clause.partition.len();
        if n > 0 {
            let key = &row[self.width.expect("it had a row")..][..n];
            if self.part.is_empty() || !same_all(&self.key, key) {
                self.key = key.to_vec();
                if !self.partition(rest, env, sink)? {
                    return Ok(false);
                }
            }
        }
        self.part.push(row)?;
        Ok(true)
    }

    /// All rows of a partition are there: ExecWindowAgg() for each
    fn partition(&mut self, rest: &mut [Window], env: Env, sink: &mut Sink) -> PgResult<bool> {
        let part = std::mem::replace(&mut self.part, Store::new(env.ctx.memory().0));
        if part.is_empty() {
            return Ok(true);
        }
        let width = self.width.expect("it had a row");
        if self.offsets.is_none() {
            // begin_partition(): the frame offsets, once per scan
            self.offsets = Some(frame_offsets(self.clause, env.ctx, env.outer)?);
        }
        let (so, eo) = self.offsets.as_ref().expect("just made");
        let n = part.len();
        let mut p = Partition { part, n, w: self.clause, keys: width + self.clause.partition.len(), group: Group { number: 0, start: 0, end: 0 } };
        let frame = &self.clause.frame;
        let framed = |f: &Func| matches!(f.f.kind, WinKind::FirstValue | WinKind::LastValue | WinKind::NthValue | WinKind::Agg(_));
        let ranked = |f: &Func| matches!(f.f.kind, WinKind::Rank | WinKind::DenseRank | WinKind::PercentRank | WinKind::CumeDist);
        let frames = self.funcs.iter().any(framed);
        let groups = self.funcs.iter().any(ranked) || frames && (frame.mode != FrameMode::Rows || matches!(frame.exclude, FrameExclude::Group | FrameExclude::Ties));
        let mut states = self.funcs.iter().map(|f| State::new(f, self.clause)).collect::<PgResult<Vec<_>>>()?;
        let (mut head, mut tail) = (Edge::default(), Edge::default());
        let mut results = Vec::with_capacity(self.funcs.len());
        for i in 0..n {
            crate::interrupt::check_for_interrupts()?;
            if groups && i == p.group.end {
                p.group = Group { number: if i == 0 { 0 } else { p.group.number + 1 }, start: i, end: p.peers(i)? };
            }
            let bounds = if frames { (p.head(i, so.as_ref(), &mut head)?, p.tail(i, eo.as_ref(), &mut tail)?) } else { (0, 0) };
            for (f, s) in self.funcs.iter().zip(&mut states) {
                let args = width + f.args.start..width + f.args.end;
                results.push(compute(f.f, s, &mut p, i, bounds, args, env.ctx)?);
            }
            let mut row = p.part.take(i, width)?;
            for (f, v) in self.funcs.iter().zip(results.drain(..)) {
                row[width - 1 - f.number] = v;
            }
            if !push(rest, row, env, sink)? {
                return Ok(false);
            }
        }
        Ok(true)
    }
}

/// update_frameheadpos()/update_frametailpos() inputs: the evaluated
/// offsets, checked
fn frame_offsets(w: &WindowClause, ctx: &ExecCtx, outer: Option<&Outer>) -> PgResult<(Option<Datum>, Option<Datum>)> {
    let ev = |b: &FrameBoundSpec, which: &str| -> PgResult<Option<Datum>> {
        let e = match b {
            FrameBoundSpec::Preceding(e) | FrameBoundSpec::Following(e) => e,
            _ => return Ok(None),
        };
        let v = eval(e, &Vec::new(), ctx, outer)?;
        if v.is_null() {
            return Err(PgError::new("22004", format!("frame {which} offset must not be null")));
        }
        if w.frame.mode != FrameMode::Range
            && let Datum::Int8(x) = v
            && x < 0 {
                return Err(PgError::new("22013", format!("frame {which} offset must not be negative")));
            }
        Ok(Some(v))
    };
    Ok((ev(&w.frame.start, "starting")?, ev(&w.frame.end, "ending")?))
}

/// One partition in window order: positions 0..n
struct Partition<'a> {
    part: Store,
    n: usize,
    w: &'a WindowClause,
    /// where the order's keys start in a row
    keys: usize,
    /// the peers of the current row
    group: Group,
}

/// A peer group: which one it is, its first row and the one after its last
#[derive(Clone, Copy, Default)]
struct Group {
    number: i64,
    start: usize,
    end: usize,
}

/// Where a frame starts or ends, for frames that need to be searched: both
/// only move forward (framehead_ptr and grouptail_ptr)
#[derive(Default)]
struct Edge {
    pos: usize,
    group: Option<Group>,
}

impl Partition<'_> {
    /// Behind the last of the rows that are the same to ORDER BY as `i`,
    /// which is the first of them
    fn peers(&mut self, i: usize) -> PgResult<usize> {
        // without ORDER BY all rows of the partition are peers
        let k = self.w.order.len();
        if k == 0 || i >= self.n {
            return Ok(self.n);
        }
        let key = self.part.get(i)?[self.keys..self.keys + k].to_vec();
        let mut j = i + 1;
        while j < self.n && same_all(&self.part.get(j)?[self.keys..self.keys + k], &key) {
            j += 1;
        }
        Ok(j)
    }

    fn key(&mut self, pos: usize) -> PgResult<&Datum> {
        let k = self.keys;
        Ok(&self.part.get(pos)?[k])
    }

    /// The peer group with this number (its start is `n` if there is none)
    fn group(&mut self, number: i64, e: &mut Edge) -> PgResult<Group> {
        let mut g = match e.group {
            Some(g) => g,
            None => Group { number: 0, start: 0, end: self.peers(0)? },
        };
        while g.number < number && g.start < self.n {
            g = Group { number: g.number + 1, start: g.end, end: self.peers(g.end)? };
        }
        e.group = Some(g);
        Ok(g)
    }

    /// update_frameheadpos()
    fn head(&mut self, i: usize, offset: Option<&Datum>, e: &mut Edge) -> PgResult<usize> {
        let f = &self.w.frame;
        let preceding = match f.start {
            FrameBoundSpec::UnboundedPreceding => return Ok(0),
            FrameBoundSpec::UnboundedFollowing => return Ok(self.n),
            FrameBoundSpec::CurrentRow => return Ok(if f.mode == FrameMode::Rows { i } else { self.group.start }),
            FrameBoundSpec::Preceding(_) => true,
            FrameBoundSpec::Following(_) => false,
        };
        match f.mode {
            FrameMode::Rows => Ok(moved(i as i64, preceding, offset).clamp(0, self.n as i64) as usize),
            FrameMode::Groups => match moved(self.group.number, preceding, offset) {
                g if g < 0 => Ok(0),
                g => Ok(self.group(g, e)?.start),
            },
            FrameMode::Range => {
                let (asc, nulls_first) = self.direction();
                let (sub, less) = (preceding == asc, !asc);
                let curr = self.key(i)?.clone();
                while e.pos < self.n {
                    let hv = self.key(e.pos)?;
                    if hv.is_null() || curr.is_null() {
                        if nulls_first {
                            if !hv.is_null() || curr.is_null() {
                                break;
                            }
                        } else if hv.is_null() || !curr.is_null() {
                            break;
                        }
                    } else if in_range(hv, &curr, offset.expect("the frame has an offset"), sub, less)? {
                        break;
                    }
                    e.pos += 1;
                }
                Ok(e.pos)
            }
        }
    }

    /// update_frametailpos()
    fn tail(&mut self, i: usize, offset: Option<&Datum>, e: &mut Edge) -> PgResult<usize> {
        let f = &self.w.frame;
        let preceding = match f.end {
            FrameBoundSpec::UnboundedPreceding => return Ok(0),
            FrameBoundSpec::UnboundedFollowing => return Ok(self.n),
            FrameBoundSpec::CurrentRow => return Ok(if f.mode == FrameMode::Rows { i + 1 } else { self.group.end }),
            FrameBoundSpec::Preceding(_) => true,
            FrameBoundSpec::Following(_) => false,
        };
        match f.mode {
            FrameMode::Rows => Ok(moved(i as i64, preceding, offset).saturating_add(1).clamp(0, self.n as i64) as usize),
            FrameMode::Groups => match moved(self.group.number, preceding, offset) {
                g if g < 0 => Ok(0),
                g => Ok(self.group(g, e)?.end),
            },
            FrameMode::Range => {
                let (asc, nulls_first) = self.direction();
                let (sub, less) = (preceding == asc, asc);
                let curr = self.key(i)?.clone();
                while e.pos < self.n {
                    let tv = self.key(e.pos)?;
                    if tv.is_null() || curr.is_null() {
                        if nulls_first {
                            if !tv.is_null() {
                                break;
                            }
                        } else if !curr.is_null() {
                            break;
                        }
                    } else if !in_range(tv, &curr, offset.expect("the frame has an offset"), sub, less)? {
                        break;
                    }
                    e.pos += 1;
                }
                Ok(e.pos)
            }
        }
    }

    /// Ascending? NULLs first?
    fn direction(&self) -> (bool, bool) {
        self.w.order.first().map_or((true, false), |k| (!k.desc, k.nulls_first))
    }

    /// row_is_in_frame()'s exclusion test
    fn excluded(&self, cur: usize, j: usize) -> bool {
        let peer = (self.group.start..self.group.end).contains(&j);
        match self.w.frame.exclude {
            FrameExclude::NoOthers => false,
            FrameExclude::CurrentRow => j == cur,
            FrameExclude::Group => peer,
            FrameExclude::Ties => j != cur && peer,
        }
    }
}

/// A row or group so many places before or after another one
fn moved(from: i64, preceding: bool, offset: Option<&Datum>) -> i64 {
    let off = if let Some(Datum::Int8(v)) = offset { *v } else { 0 };
    if preceding { from.saturating_sub(off) } else { from.saturating_add(off) }
}

/// What a function knows from one row of a partition to the next
enum State {
    Nothing,
    /// window_ntile()'s: ntile, rows_per_bucket, boundary, remainder
    Ntile([i64; 4]),
    /// the transition value of an aggregate, the frame it is of, and the
    /// result
    Agg { state: na::PerGroup, frame: Option<(usize, usize)>, last: Option<Datum> },
    /// one with an inverse transition function: how many values are in it,
    /// and of which rows
    Moving { state: na::PerGroup, count: i64, base: usize, upto: usize },
}

impl State {
    fn new(f: &Func, w: &WindowClause) -> PgResult<State> {
        let name = match f.f.kind {
            WinKind::RowNumber => "row_number",
            WinKind::Rank => "rank",
            WinKind::DenseRank => "dense_rank",
            WinKind::PercentRank => "percent_rank",
            WinKind::CumeDist => "cume_dist",
            WinKind::Ntile => "ntile",
            _ => "",
        };
        if !name.is_empty() && f.f.ignore_nulls.is_some() {
            return Err(PgError::new(code::FEATURE_NOT_SUPPORTED, format!("function {name} does not allow RESPECT/IGNORE NULLS")));
        }
        Ok(match &f.f.kind {
            WinKind::Ntile => State::Ntile([0; 4]),
            WinKind::Agg(spec) if let Some((def, _)) = moving(spec, w) => State::Moving { state: na::initialize(def), count: 0, base: 0, upto: 0 },
            WinKind::Agg(spec) => State::Agg { state: na::initialize(&spec.def), frame: None, last: None },
            _ => State::Nothing,
        })
    }
}

/// initialize_peragg(): the moving-aggregate implementation, with an inverse
/// transition function, if the start of the frame can move
fn moving<'a>(spec: &'a crate::plan::AggSpec, w: &WindowClause) -> Option<&'a (Box<na::AggDef>, crate::plan::BExpr)> {
    let can_move = !matches!(w.frame.start, FrameBoundSpec::UnboundedPreceding) && w.frame.exclude == FrameExclude::NoOthers;
    spec.def.calls.as_ref()?.moving.as_ref().filter(|_| can_move)
}

/// The value of a function for row `i`, whose frame is `h..t`. `args`: where
/// the arguments are in a row
fn compute(f: &WinFunc, state: &mut State, p: &mut Partition, i: usize, (h, t): (usize, usize), args: std::ops::Range<usize>, ctx: &ExecCtx) -> PgResult<Datum> {
    let n = p.n;
    let at = args.start;
    let ignore = f.ignore_nulls == Some(true);
    Ok(match &f.kind {
        WinKind::RowNumber => Datum::Int8(i as i64 + 1),
        WinKind::Rank => Datum::Int8(p.group.start as i64 + 1),
        WinKind::DenseRank => Datum::Int8(p.group.number + 1),
        WinKind::PercentRank => Datum::Float8(if n > 1 { p.group.start as f64 / (n as f64 - 1.0) } else { 0.0 }),
        WinKind::CumeDist => Datum::Float8(p.group.end as f64 / n as f64),
        WinKind::Ntile => {
            let State::Ntile([ntile, rows_per_bucket, boundary, remainder]) = state else { unreachable!("made for ntile") };
            // window_ntile(): the bucket count is read until it is not null
            if *ntile == 0 {
                let nb = match &p.part.get(i)?[at] {
                    Datum::Null => return Ok(Datum::Null),
                    d => d.as_i64().unwrap_or(0),
                };
                if nb <= 0 {
                    return Err(PgError::new("22014", "argument of ntile must be greater than zero"));
                }
                *ntile = 1;
                *boundary = n as i64 / nb;
                if *boundary <= 0 {
                    *boundary = 1;
                } else {
                    *remainder = n as i64 % nb;
                    if *remainder != 0 {
                        *boundary += 1;
                    }
                }
            }
            *rows_per_bucket += 1;
            if *boundary < *rows_per_bucket {
                if *remainder != 0 && *ntile == *remainder {
                    *remainder = 0;
                    *boundary -= 1;
                }
                *ntile += 1;
                *rows_per_bucket = 1;
            }
            Datum::Int4(*ntile as i32)
        }
        WinKind::Lag | WinKind::Lead => {
            let off = if f.args.len() >= 2 {
                match &p.part.get(i)?[at + 1] {
                    Datum::Null => return Ok(Datum::Null),
                    d => d.as_i64().unwrap_or(0),
                }
            } else {
                1
            };
            let rel = if matches!(f.kind, WinKind::Lead) { off } else { -off };
            let there = |pos: i64| (0..n as i64).contains(&pos).then_some(pos as usize);
            let target = if !ignore || rel == 0 {
                there((i as i64).saturating_add(rel))
            } else {
                // IGNORE NULLS: the |rel|-th row with a non-null value
                let (mut pos, mut left) = (i as i64, rel.unsigned_abs());
                loop {
                    pos += rel.signum();
                    let Some(j) = there(pos) else { break None };
                    if !p.part.get(j)?[at].is_null() {
                        left -= 1;
                        if left == 0 {
                            break Some(j);
                        }
                    }
                }
            };
            match target {
                Some(j) => p.part.get(j)?[at].clone(),
                None if f.args.len() >= 3 => p.part.get(i)?[at + 2].clone(),
                None => Datum::Null,
            }
        }
        WinKind::FirstValue | WinKind::LastValue | WinKind::NthValue => {
            let mut nth = 0;
            if matches!(f.kind, WinKind::NthValue) {
                match &p.part.get(i)?[at + 1] {
                    Datum::Null => return Ok(Datum::Null),
                    d => nth = d.as_i64().unwrap_or(0) - 1,
                }
                if nth < 0 {
                    return Err(PgError::new("22016", "argument of nth_value must be greater than zero"));
                }
            }
            let last = matches!(f.kind, WinKind::LastValue);
            let len = t.saturating_sub(h);
            let place = |k: usize| if last { t - 1 - k } else { h + k };
            if !ignore && p.w.frame.exclude == FrameExclude::NoOthers {
                return Ok(if (nth as usize) < len { p.part.get(place(nth as usize))?[at].clone() } else { Datum::Null });
            }
            for j in (0..len).map(place) {
                if p.excluded(i, j) {
                    continue;
                }
                let v = &p.part.get(j)?[at];
                if ignore && v.is_null() {
                    continue;
                }
                if nth == 0 {
                    return Ok(v.clone());
                }
                nth -= 1;
            }
            Datum::Null
        }
        WinKind::Agg(spec) if let Some((def, inverse)) = moving(spec, p.w) => {
            let State::Moving { state, count, base, upto } = state else { unreachable!("made for a moving aggregate") };
            let t = t.max(h);
            // the rows that the frame has left go out again, one by one
            let mut restart = i == 0 || *upto <= h;
            while !restart && *base < h {
                let row = p.part.get(*base)?;
                restart = row[args.end] == Datum::Bool(true) && !na::retreat(def, inverse, state, count, &row[args.clone()], ctx)?;
                *base += 1;
            }
            if restart {
                (*state, *count, *base, *upto) = (na::initialize(def), 0, h, h);
            }
            while *upto < t {
                crate::interrupt::check_for_interrupts()?;
                let row = p.part.get(*upto)?;
                if row[args.end] == Datum::Bool(true) {
                    na::advance_moving(def, state, count, &row[args.clone()], &spec.arg_type, ctx)?;
                }
                *upto += 1;
            }
            na::finalize(def, state, vec![], &spec.arg_type, ctx)?
        }
        WinKind::Agg(spec) => {
            let State::Agg { state, frame, last } = state else { unreachable!("made for an aggregate") };
            let t = t.max(h);
            // eval_windowaggregates(): restart the aggregate unless the frame
            // only grew at its end
            let whole = p.w.frame.exclude == FrameExclude::NoOthers;
            let from = match *frame {
                Some((ch, ct)) if whole && ch == h && t >= ct => ct,
                _ => {
                    *state = na::initialize(&spec.def);
                    *last = None;
                    h
                }
            };
            if from == t
                && let Some(v) = last
            {
                return Ok(v.clone());
            }
            for j in from..t {
                crate::interrupt::check_for_interrupts()?;
                if !whole && p.excluded(i, j) {
                    continue;
                }
                let row = p.part.get(j)?;
                if row[args.end] == Datum::Bool(true) {
                    na::advance(&spec.def, state, &row[args.clone()], &spec.arg_type, ctx)?;
                }
            }
            *frame = Some((h, t));
            let v = na::finalize(&spec.def, state, vec![], &spec.arg_type, ctx)?;
            *last = Some(v.clone());
            v
        }
    })
}

fn bad_size() -> PgError {
    PgError::new("22013", "invalid preceding or following size in window function")
}

/// The btree in_range support functions (BTINRANGE_PROC): is `val` within
/// `offset` of `base` (`sub`: base - offset, `less`: val <= sum, else
/// val >= sum)?
pub fn in_range(val: &Datum, base: &Datum, offset: &Datum, sub: bool, less: bool) -> PgResult<bool> {
    use crate::datetime::{Interval, interval_add, interval_neg, timestamp_add, timestamptz_add};
    let cmp = |o: Ordering| if less { o != Ordering::Greater } else { o != Ordering::Less };
    let int = |d: &Datum| -> Option<i64> {
        match d {
            Datum::Int2(v) => Some(*v as i64),
            Datum::Int4(v) => Some(*v as i64),
            Datum::Int8(v) => Some(*v),
            _ => None,
        }
    };
    if let (Some(v), Some(b), Some(o)) = (int(val), int(base), int(offset)) {
        if o < 0 {
            return Err(bad_size());
        }
        let o = if sub { -o } else { o };
        return Ok(match b.checked_add(o) {
            None => {
                if sub {
                    !less
                } else {
                    less
                }
            }
            Some(sum) => cmp(v.cmp(&sum)),
        });
    }
    let fl = |d: &Datum| -> Option<f64> {
        match d {
            Datum::Float4(v) => Some(*v as f64),
            Datum::Float8(v) => Some(*v),
            _ => None,
        }
    };
    if let (Some(v), Some(b), Some(o)) = (fl(val), fl(base), fl(offset)) {
        if o.is_nan() || o < 0.0 {
            return Err(bad_size());
        }
        if v.is_nan() {
            return Ok(if b.is_nan() { true } else { !less });
        }
        if b.is_nan() {
            return Ok(less);
        }
        if o.is_infinite() && b.is_infinite() && (if sub { b > 0.0 } else { b < 0.0 }) {
            return Ok(true);
        }
        // float4 keys compare as float4 sums
        let sum = if sub { b - o } else { b + o };
        let sum = if matches!(base, Datum::Float4(_)) { sum as f32 as f64 } else { sum };
        let v = if matches!(val, Datum::Float4(_)) { v as f32 as f64 } else { v };
        return Ok(if less { v <= sum } else { v >= sum });
    }
    if let (Datum::Numeric(v), Datum::Numeric(b), Datum::Numeric(o)) = (val, base, offset) {
        if o.is_nan() || o.is_negative() {
            return Err(bad_size());
        }
        if v.is_nan() {
            return Ok(if b.is_nan() { true } else { !less });
        }
        if b.is_nan() {
            return Ok(less);
        }
        if !o.is_finite() && !b.is_finite() && (if sub { !b.is_negative() } else { b.is_negative() }) {
            return Ok(true);
        }
        let sum = if sub { b.sub(o)? } else { b.add(o)? };
        return Ok(cmp(v.cmp(&sum)));
    }
    if let Datum::Interval(o) = offset {
        let zero = Interval { months: 0, days: 0, micros: 0 };
        let neg = compare_datums(offset, &Datum::Interval(zero)) == Ordering::Less;
        let noend = o.months == i32::MAX && o.days == i32::MAX && o.micros == i64::MAX;
        let signed = if sub { interval_neg(o)? } else { *o };
        match (val, base) {
            (Datum::Time(v), Datum::Time(b)) => {
                if o.micros < 0 {
                    return Err(bad_size());
                }
                let sum = if sub {
                    b - o.micros
                } else {
                    match b.checked_add(o.micros) {
                        Some(s) => s,
                        None => return Ok(less),
                    }
                };
                return Ok(cmp(v.cmp(&sum)));
            }
            (Datum::Interval(v), Datum::Interval(b)) => {
                if neg {
                    return Err(bad_size());
                }
                let b_noend = b.months == i32::MAX && b.days == i32::MAX && b.micros == i64::MAX;
                let b_nobegin = b.months == i32::MIN && b.days == i32::MIN && b.micros == i64::MIN;
                if noend && (if sub { b_noend } else { b_nobegin }) {
                    return Ok(true);
                }
                let sum = interval_add(b, &signed)?;
                return Ok(cmp(compare_datums(&Datum::Interval(*v), &Datum::Interval(sum))));
            }
            _ => {}
        }
        let ts = |d: &Datum| -> Option<(i64, bool)> {
            match d {
                Datum::Date(x) => Some((date_to_ts(*x), false)),
                Datum::Timestamp(x) => Some((*x, false)),
                Datum::TimestampTz(x) => Some((*x, true)),
                _ => None,
            }
        };
        if let (Some((v, _)), Some((b, tz))) = (ts(val), ts(base)) {
            if neg {
                return Err(bad_size());
            }
            if noend && (if sub { b == i64::MAX } else { b == i64::MIN }) {
                return Ok(true);
            }
            let sum = if tz { timestamptz_add(b, &signed)? } else { timestamp_add(b, &signed)? };
            return Ok(cmp(v.cmp(&sum)));
        }
    }
    Err(PgError::new(code::FEATURE_NOT_SUPPORTED, "RANGE with offset PRECEDING/FOLLOWING is not supported for these types"))
}

/// date2timestamp_no_overflow(): infinite dates become infinite timestamps
fn date_to_ts(d: i32) -> i64 {
    match d {
        i32::MIN => i64::MIN,
        i32::MAX => i64::MAX,
        d => d as i64 * 86_400_000_000,
    }
}

/// `BExpr::WindowRef(k)`: the k-th window function result of a row
pub fn window_ref(row: &Row, k: usize) -> Datum {
    row[row.len() - 1 - k].clone()
}
