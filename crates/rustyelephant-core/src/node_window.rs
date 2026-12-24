//! Window functions: a port of executor/nodeWindowAgg.c (partitions, peer
//! groups, ROWS/RANGE/GROUPS frames with exclusion, aggregates over the
//! frame) and utils/adt/windowfuncs.c (row_number, rank, dense_rank,
//! percent_rank, cume_dist, ntile, lag, lead, first_value, last_value,
//! nth_value, with RESPECT/IGNORE NULLS), plus the btree in_range support
//! functions that RANGE offset frames compare with.
//!
//! Each window clause is processed in turn over the whole input: the rows
//! are sorted (stably) by its partition and order keys, as the Sort below
//! each WindowAgg node does, and the window's functions are computed per
//! partition. The output keeps the order of the last sort; each row is
//! followed by the window function results in reverse order (so that
//! `BExpr::WindowRef(k)` is `row[len - 1 - k]`).

use crate::ast::{FrameExclude, FrameMode};
use crate::catalog::Row;
use crate::error::{PgError, PgResult, code};
use crate::exec::{ExecCtx, Outer, eval, sort_cmp};
use crate::node_agg as na;
use crate::plan::{FrameBoundSpec, WinFunc, WinKind, WindowClause};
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

pub fn exec_window_agg(rows: Vec<Row>, windows: &[WindowClause], funcs: &[WinFunc], ctx: &ExecCtx, outer: Option<&Outer>) -> PgResult<Vec<Row>> {
    let n = rows.len();
    let mut results: Vec<Vec<Datum>> = vec![vec![Datum::Null; funcs.len()]; n];
    let mut order: Vec<usize> = (0..n).collect();
    for (wi, w) in windows.iter().enumerate() {
        let wfuncs: Vec<usize> = (0..funcs.len()).filter(|&f| funcs[f].winref == wi).collect();
        if wfuncs.is_empty() {
            continue;
        }
        // the Sort below this WindowAgg: partition keys, then order keys
        let mut pkeys = Vec::with_capacity(n);
        let mut okeys = Vec::with_capacity(n);
        for r in &rows {
            let mut p = Vec::with_capacity(w.partition.len());
            for e in &w.partition {
                p.push(eval(e, r, ctx, outer)?);
            }
            let mut o = Vec::with_capacity(w.order.len());
            for k in &w.order {
                o.push(eval(&k.expr, r, ctx, outer)?);
            }
            pkeys.push(p);
            okeys.push(o);
        }
        if !w.partition.is_empty() || !w.order.is_empty() {
            order.sort_by(|&a, &b| {
                for (x, y) in pkeys[a].iter().zip(&pkeys[b]) {
                    let c = sort_cmp(x, y, false, false);
                    if c != Ordering::Equal {
                        return c;
                    }
                }
                for (i, k) in w.order.iter().enumerate() {
                    let c = sort_cmp(&okeys[a][i], &okeys[b][i], k.desc, k.nulls_first);
                    if c != Ordering::Equal {
                        return c;
                    }
                }
                Ordering::Equal
            });
        }
        // the functions' arguments, evaluated once per row
        let mut args: Vec<Vec<Vec<Datum>>> = Vec::with_capacity(wfuncs.len());
        let mut filters: Vec<Vec<bool>> = Vec::with_capacity(wfuncs.len());
        for &f in &wfuncs {
            let mut fa = Vec::with_capacity(n);
            let mut ff = Vec::with_capacity(n);
            for r in &rows {
                let mut v = Vec::with_capacity(funcs[f].args.len());
                for a in &funcs[f].args {
                    v.push(eval(a, r, ctx, outer)?);
                }
                fa.push(v);
                ff.push(match &funcs[f].filter {
                    Some(e) => eval(e, r, ctx, outer)? == Datum::Bool(true),
                    None => true,
                });
            }
            args.push(fa);
            filters.push(ff);
        }
        let mut offsets: Option<(Option<Datum>, Option<Datum>)> = None;
        let mut start = 0;
        while start < n {
            let mut end = start + 1;
            while end < n && same_all(&pkeys[order[start]], &pkeys[order[end]]) {
                end += 1;
            }
            let part: Vec<usize> = order[start..end].to_vec();
            if offsets.is_none() {
                // begin_partition(): the frame offsets, once per scan
                offsets = Some(frame_offsets(w, ctx, outer)?);
            }
            let (so, eo) = offsets.as_ref().unwrap();
            let p = Partition::new(&part, &okeys, w);
            for (j, &f) in wfuncs.iter().enumerate() {
                let vals = compute(&funcs[f], &p, w, so.as_ref(), eo.as_ref(), &args[j], &filters[j], ctx)?;
                for (pos, v) in vals.into_iter().enumerate() {
                    results[part[pos]][f] = v;
                }
            }
            start = end;
        }
    }
    let mut out = Vec::with_capacity(n);
    let mut rows: Vec<Option<Row>> = rows.into_iter().map(Some).collect();
    for i in order {
        let mut r = rows[i].take().unwrap();
        r.extend(results[i].iter().rev().cloned());
        out.push(r);
    }
    Ok(out)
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

/// One partition in window order: positions 0..n, their order keys and
/// peer groups.
struct Partition<'a> {
    rows: &'a [usize],
    okeys: &'a [Vec<Datum>],
    /// peer group number of each position
    group: Vec<usize>,
    /// (first, last + 1) position of each peer group
    groups: Vec<(usize, usize)>,
}

impl<'a> Partition<'a> {
    fn new(rows: &'a [usize], okeys: &'a [Vec<Datum>], w: &WindowClause) -> Self {
        let n = rows.len();
        let mut group = Vec::with_capacity(n);
        let mut groups: Vec<(usize, usize)> = Vec::new();
        for i in 0..n {
            // without ORDER BY all rows of the partition are peers
            let new = i == 0 || (!w.order.is_empty() && !same_all(&okeys[rows[i - 1]], &okeys[rows[i]]));
            if new {
                if let Some(g) = groups.last_mut() {
                    g.1 = i;
                }
                groups.push((i, n));
            }
            group.push(groups.len() - 1);
        }
        Partition { rows, okeys, group, groups }
    }
    fn len(&self) -> usize {
        self.rows.len()
    }
    fn key(&self, pos: usize) -> &Datum {
        &self.okeys[self.rows[pos]][0]
    }
}

/// The frame of each position: [head, tail) and the exclusion
struct Frames {
    bounds: Vec<(usize, usize)>,
}

fn frames(p: &Partition, w: &WindowClause, so: Option<&Datum>, eo: Option<&Datum>) -> PgResult<Frames> {
    let n = p.len();
    let f = &w.frame;
    let int = |d: Option<&Datum>| match d {
        Some(Datum::Int8(v)) => *v,
        _ => 0,
    };
    let mut bounds = Vec::with_capacity(n);
    // RANGE offset frames advance monotonically, as nodeWindowAgg.c does
    let mut head_pos = 0usize;
    let mut tail_pos = 0usize;
    let asc = w.order.first().map(|k| !k.desc).unwrap_or(true);
    let nulls_first = w.order.first().map(|k| k.nulls_first).unwrap_or(false);
    for i in 0..n {
        let g = p.group[i];
        let head = match &f.start {
            FrameBoundSpec::UnboundedPreceding => 0,
            FrameBoundSpec::CurrentRow => match f.mode {
                FrameMode::Rows => i,
                _ => p.groups[g].0,
            },
            FrameBoundSpec::Preceding(_) | FrameBoundSpec::Following(_) => {
                let preceding = matches!(f.start, FrameBoundSpec::Preceding(_));
                match f.mode {
                    FrameMode::Rows => {
                        let off = int(so);
                        let h = if preceding { (i as i64).saturating_sub(off) } else { (i as i64).saturating_add(off) };
                        h.clamp(0, n as i64) as usize
                    }
                    FrameMode::Groups => {
                        let off = int(so);
                        let mg = if preceding { (g as i64).saturating_sub(off) } else { (g as i64).saturating_add(off) };
                        if mg < 0 {
                            0
                        } else if mg as usize >= p.groups.len() {
                            n
                        } else {
                            p.groups[mg as usize].0
                        }
                    }
                    FrameMode::Range => {
                        let mut sub = preceding;
                        let mut less = false;
                        if !asc {
                            sub = !sub;
                            less = true;
                        }
                        let curr = p.key(i);
                        while head_pos < n {
                            let hv = p.key(head_pos);
                            if hv.is_null() || curr.is_null() {
                                if nulls_first {
                                    if !hv.is_null() || curr.is_null() {
                                        break;
                                    }
                                } else if hv.is_null() || !curr.is_null() {
                                    break;
                                }
                            } else if in_range(hv, curr, so.unwrap(), sub, less)? {
                                break;
                            }
                            head_pos += 1;
                        }
                        head_pos
                    }
                }
            }
            FrameBoundSpec::UnboundedFollowing => n,
        };
        let tail = match &f.end {
            FrameBoundSpec::UnboundedFollowing => n,
            FrameBoundSpec::CurrentRow => match f.mode {
                FrameMode::Rows => i + 1,
                _ => p.groups[g].1,
            },
            FrameBoundSpec::Preceding(_) | FrameBoundSpec::Following(_) => {
                let preceding = matches!(f.end, FrameBoundSpec::Preceding(_));
                match f.mode {
                    FrameMode::Rows => {
                        let off = int(eo);
                        let t = if preceding { (i as i64).saturating_sub(off) } else { (i as i64).saturating_add(off) };
                        t.saturating_add(1).clamp(0, n as i64) as usize
                    }
                    FrameMode::Groups => {
                        let off = int(eo);
                        let mg = if preceding { (g as i64).saturating_sub(off) } else { (g as i64).saturating_add(off) };
                        if mg < 0 {
                            0
                        } else if mg as usize >= p.groups.len() {
                            n
                        } else {
                            p.groups[mg as usize].1
                        }
                    }
                    FrameMode::Range => {
                        let mut sub = preceding;
                        let mut less = true;
                        if !asc {
                            sub = !sub;
                            less = false;
                        }
                        let curr = p.key(i);
                        while tail_pos < n {
                            let tv = p.key(tail_pos);
                            if tv.is_null() || curr.is_null() {
                                if nulls_first {
                                    if !tv.is_null() {
                                        break;
                                    }
                                } else if !curr.is_null() {
                                    break;
                                }
                            } else if !in_range(tv, curr, eo.unwrap(), sub, less)? {
                                break;
                            }
                            tail_pos += 1;
                        }
                        tail_pos
                    }
                }
            }
            FrameBoundSpec::UnboundedPreceding => 0,
        };
        bounds.push((head, tail));
    }
    Ok(Frames { bounds })
}

/// row_is_in_frame()'s exclusion test
fn excluded(p: &Partition, w: &WindowClause, cur: usize, j: usize) -> bool {
    match w.frame.exclude {
        FrameExclude::NoOthers => false,
        FrameExclude::CurrentRow => j == cur,
        FrameExclude::Group => p.group[j] == p.group[cur],
        FrameExclude::Ties => j != cur && p.group[j] == p.group[cur],
    }
}

fn frame_rows(p: &Partition, w: &WindowClause, fr: &Frames, cur: usize) -> Vec<usize> {
    let (h, t) = fr.bounds[cur];
    (h..t.max(h)).filter(|&j| !excluded(p, w, cur, j)).collect()
}

fn no_null_treatment(f: &WinFunc, name: &str) -> PgResult<()> {
    if f.ignore_nulls.is_some() {
        return Err(PgError::new(code::FEATURE_NOT_SUPPORTED, format!("function {name} does not allow RESPECT/IGNORE NULLS")));
    }
    Ok(())
}

fn compute(f: &WinFunc, p: &Partition, w: &WindowClause, so: Option<&Datum>, eo: Option<&Datum>, args: &[Vec<Datum>], filter: &[bool], ctx: &ExecCtx) -> PgResult<Vec<Datum>> {
    let n = p.len();
    let arg = |pos: usize, k: usize| -> &Datum { &args[p.rows[pos]][k] };
    let ignore = f.ignore_nulls == Some(true);
    let mut out = Vec::with_capacity(n);
    match &f.kind {
        WinKind::RowNumber => {
            no_null_treatment(f, "row_number")?;
            for i in 0..n {
                out.push(Datum::Int8(i as i64 + 1));
            }
        }
        WinKind::Rank => {
            no_null_treatment(f, "rank")?;
            for i in 0..n {
                out.push(Datum::Int8(p.groups[p.group[i]].0 as i64 + 1));
            }
        }
        WinKind::DenseRank => {
            no_null_treatment(f, "dense_rank")?;
            for i in 0..n {
                out.push(Datum::Int8(p.group[i] as i64 + 1));
            }
        }
        WinKind::PercentRank => {
            no_null_treatment(f, "percent_rank")?;
            for i in 0..n {
                let r = p.groups[p.group[i]].0 as f64;
                out.push(Datum::Float8(if n > 1 { r / (n as f64 - 1.0) } else { 0.0 }));
            }
        }
        WinKind::CumeDist => {
            no_null_treatment(f, "cume_dist")?;
            for i in 0..n {
                out.push(Datum::Float8(p.groups[p.group[i]].1 as f64 / n as f64));
            }
        }
        WinKind::Ntile => {
            no_null_treatment(f, "ntile")?;
            // window_ntile(): the bucket count is read until it is not null
            let (mut ntile, mut rows_per_bucket, mut boundary, mut remainder) = (0i64, 0i64, 0i64, 0i64);
            for i in 0..n {
                if ntile == 0 {
                    let nb = match arg(i, 0) {
                        Datum::Null => {
                            out.push(Datum::Null);
                            continue;
                        }
                        Datum::Int4(v) => *v as i64,
                        d => d.as_i64().unwrap_or(0),
                    };
                    if nb <= 0 {
                        return Err(PgError::new("22014", "argument of ntile must be greater than zero"));
                    }
                    ntile = 1;
                    rows_per_bucket = 0;
                    boundary = n as i64 / nb;
                    if boundary <= 0 {
                        boundary = 1;
                    } else {
                        remainder = n as i64 % nb;
                        if remainder != 0 {
                            boundary += 1;
                        }
                    }
                }
                rows_per_bucket += 1;
                if boundary < rows_per_bucket {
                    if remainder != 0 && ntile == remainder {
                        remainder = 0;
                        boundary -= 1;
                    }
                    ntile += 1;
                    rows_per_bucket = 1;
                }
                out.push(Datum::Int4(ntile as i32));
            }
        }
        WinKind::Lag | WinKind::Lead => {
            let forward = matches!(f.kind, WinKind::Lead);
            let nargs = f.args.len();
            for i in 0..n {
                let off = if nargs >= 2 {
                    match arg(i, 1) {
                        Datum::Null => {
                            out.push(Datum::Null);
                            continue;
                        }
                        d => d.as_i64().unwrap_or(0),
                    }
                } else {
                    1
                };
                let rel = if forward { off } else { -off };
                let target: Option<usize> = if !ignore || rel == 0 {
                    let t = i as i64 + rel;
                    if t >= 0 && (t as usize) < n { Some(t as usize) } else { None }
                } else {
                    // IGNORE NULLS: the |rel|-th row with a non-null value
                    let step: i64 = if rel > 0 { 1 } else { -1 };
                    let want = rel.unsigned_abs();
                    let mut seen = 0u64;
                    let mut pos = i as i64;
                    let mut found = None;
                    loop {
                        pos += step;
                        if pos < 0 || pos as usize >= n {
                            break;
                        }
                        if !arg(pos as usize, 0).is_null() {
                            seen += 1;
                            if seen >= want {
                                found = Some(pos as usize);
                                break;
                            }
                        }
                    }
                    found
                };
                out.push(match target {
                    Some(t) => arg(t, 0).clone(),
                    None if nargs >= 3 => arg(i, 2).clone(),
                    None => Datum::Null,
                });
            }
        }
        WinKind::FirstValue | WinKind::LastValue | WinKind::NthValue => {
            let fr = frames(p, w, so, eo)?;
            for i in 0..n {
                let nth: usize = match f.kind {
                    WinKind::NthValue => match arg(i, 1) {
                        Datum::Null => {
                            out.push(Datum::Null);
                            continue;
                        }
                        d => {
                            let v = d.as_i64().unwrap_or(0);
                            if v <= 0 {
                                return Err(PgError::new("22016", "argument of nth_value must be greater than zero"));
                            }
                            v as usize - 1
                        }
                    },
                    _ => 0,
                };
                let mut rows = frame_rows(p, w, &fr, i);
                if matches!(f.kind, WinKind::LastValue) {
                    rows.reverse();
                }
                if ignore {
                    rows.retain(|&j| !arg(j, 0).is_null());
                }
                out.push(rows.get(nth).map(|&j| arg(j, 0).clone()).unwrap_or(Datum::Null));
            }
        }
        WinKind::Agg(spec) => {
            let fr = frames(p, w, so, eo)?;
            // eval_windowaggregates(): restart the aggregate unless the frame
            // only grew at its end
            // initialize_peragg(): with an inverse transition function if the
            // start of the frame can move
            let moving = spec.def.calls.as_ref().and_then(|c| c.moving.as_ref()).filter(|_| !matches!(w.frame.start, FrameBoundSpec::UnboundedPreceding) && w.frame.exclude == FrameExclude::NoOthers);
            if let Some((def, inverse)) = moving {
                let (mut state, mut count, mut base, mut upto) = (na::initialize(def), 0, 0, 0);
                for i in 0..n {
                    crate::interrupt::check_for_interrupts()?;
                    let (h, t) = fr.bounds[i];
                    let t = t.max(h);
                    let mut restart = i == 0 || upto <= h;
                    while !restart && base < h {
                        restart = filter[p.rows[base]] && !na::retreat(def, inverse, &mut state, &mut count, arg_row(args, p, base), ctx)?;
                        base += 1;
                    }
                    if restart {
                        (state, count, base, upto) = (na::initialize(def), 0, h, h);
                    }
                    while upto < t {
                        if filter[p.rows[upto]] {
                            na::advance_moving(def, &mut state, &mut count, arg_row(args, p, upto), &spec.arg_type, ctx)?;
                        }
                        upto += 1;
                    }
                    out.push(na::finalize(def, &state, &spec.arg_type, ctx)?);
                }
                return Ok(out);
            }
            let mut state = na::initialize(&spec.def);
            let mut cur: Option<(usize, usize)> = None;
            let mut last: Option<Datum> = None;
            for i in 0..n {
                crate::interrupt::check_for_interrupts()?;
                let (h, t) = fr.bounds[i];
                let t = t.max(h);
                if w.frame.exclude == FrameExclude::NoOthers {
                    match cur {
                        Some((ch, ct)) if ch == h && t >= ct => {
                            if t == ct
                                && let Some(v) = &last {
                                    out.push(v.clone());
                                    continue;
                                }
                            for j in ct..t {
                                if filter[p.rows[j]] {
                                    na::advance(&spec.def, &mut state, arg_row(args, p, j), &spec.arg_type, ctx)?;
                                }
                            }
                        }
                        _ => {
                            state = na::initialize(&spec.def);
                            for j in h..t {
                                if filter[p.rows[j]] {
                                    na::advance(&spec.def, &mut state, arg_row(args, p, j), &spec.arg_type, ctx)?;
                                }
                            }
                        }
                    }
                    cur = Some((h, t));
                    let v = na::finalize(&spec.def, &state, &spec.arg_type, ctx)?;
                    last = Some(v.clone());
                    out.push(v);
                } else {
                    let mut st = na::initialize(&spec.def);
                    for j in frame_rows(p, w, &fr, i) {
                        if filter[p.rows[j]] {
                            na::advance(&spec.def, &mut st, arg_row(args, p, j), &spec.arg_type, ctx)?;
                        }
                    }
                    out.push(na::finalize(&spec.def, &st, &spec.arg_type, ctx)?);
                }
            }
        }
    }
    Ok(out)
}

fn arg_row<'x>(args: &'x [Vec<Datum>], p: &Partition, pos: usize) -> &'x [Datum] {
    &args[p.rows[pos]]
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
