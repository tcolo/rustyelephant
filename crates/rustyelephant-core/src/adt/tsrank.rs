//! ts_rank() and ts_rank_cd(): a port of src/backend/utils/adt/tsrank.c
//! (PostgreSQL 19.0).
//!
//! Portions Copyright (c) 1996-2026, PostgreSQL Global Development Group
//! Portions Copyright (c) 1994, Regents of the University of California

use crate::adt::tsquery::{Item, Operand, TsQuery};
use crate::adt::tsvector::{MAXENTRYPOS, Match, Pos, TsVector, compare, execute, make_pos, pos_of, weight_of};
use crate::error::{PgError, PgResult};
use crate::types::Datum;
use std::cmp::Ordering;

pub type Weights = [f32; 4];
const DEFAULT: Weights = [0.1, 0.2, 0.4, 1.0];

const LOGLENGTH: i32 = 1;
const LENGTH: i32 = 2;
const EXTDIST: i32 = 4;
const UNIQ: i32 = 8;
const LOGUNIQ: i32 = 16;
const RDIVRPLUS1: i32 = 32;

fn out_of_range() -> PgError {
    PgError::new("22023", "weight out of range")
}

/// getWeights()
pub fn weights(d: &Datum) -> PgResult<Weights> {
    let Datum::Array(a) = d else { return Ok(DEFAULT) };
    if a.ndim() != 1 {
        return Err(PgError::new("2202E", "array of weight must be one-dimensional"));
    }
    if a.items.len() < 4 {
        return Err(PgError::new("2202E", "array of weight is too short"));
    }
    if a.items.iter().any(Datum::is_null) {
        return Err(PgError::new("22004", "array of weight must not contain nulls"));
    }
    let mut out = DEFAULT;
    for (o, d) in out.iter_mut().zip(&a.items) {
        let v = if let Datum::Float4(v) = d { *v } else { 0.0 };
        if v >= 0.0 {
            *o = v;
        }
        if *o > 1.0 {
            return Err(out_of_range());
        }
    }
    Ok(out)
}

pub fn rank(w: Option<Weights>, v: &TsVector, q: &TsQuery, method: i32, cover: bool) -> PgResult<f32> {
    let w = w.unwrap_or(DEFAULT);
    if cover { calc_rank_cd(&w, v, q, method) } else { Ok(calc_rank(&w, v, q, method)) }
}

fn word_distance(d: i32) -> f32 {
    if d > 100 {
        return 1e-30;
    }
    (1.0 / (1.005 + 0.05 * (d as f32 as f64 / 1.5 - 2.0).exp())) as f32
}

fn cnt_length(v: &TsVector) -> i32 {
    v.iter().map(|(_, p)| p.len().max(1) as i32).sum()
}

/// find_wordentry(): the lexemes that an operand matches
fn find(v: &TsVector, o: &Operand) -> std::ops::Range<usize> {
    let (mut lo, mut hi) = (0, v.len());
    let mut found = false;
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        match compare(&o.word, v.word(mid), false) {
            Ordering::Equal => {
                hi = mid;
                found = true;
                break;
            }
            Ordering::Greater => lo = mid + 1,
            Ordering::Less => hi = mid,
        }
    }
    if o.prefix {
        let n = (hi..v.len()).take_while(|i| compare(&o.word, v.word(*i), true).is_eq()).count();
        return hi..hi + n;
    }
    hi..hi + usize::from(found)
}

/// SortAndUniqItems()
fn operands(q: &TsQuery) -> Vec<&Operand> {
    let mut v: Vec<&Operand> = q.items.iter().filter_map(|i| if let Item::Val(o) = i { Some(o) } else { None }).collect();
    v.sort_by(|a, b| a.word.as_bytes().cmp(b.word.as_bytes()));
    v.dedup_by(|a, b| a.word == b.word);
    v
}

fn calc_rank_and(w: &Weights, v: &TsVector, q: &TsQuery) -> f32 {
    let items = operands(q);
    if items.len() < 2 {
        return calc_rank_or(w, v, q);
    }
    let null: [Pos; 1] = [make_pos(MAXENTRYPOS - 1, 0)];
    let mut res = -1f32;
    // the positions of each, and has it none?
    let mut pos: Vec<Option<(&[Pos], bool)>> = vec![None; items.len()];
    for i in 0..items.len() {
        for e in find(v, items[i]) {
            let p = v.positions(e);
            let own = if p.is_empty() { (&null[..], true) } else { (p, false) };
            pos[i] = Some(own);
            for other in pos[..i].iter().flatten() {
                for &a in own.0 {
                    for &b in other.0 {
                        let mut dist = (pos_of(a) - pos_of(b)).abs();
                        if dist != 0 || own.1 || other.1 {
                            if dist == 0 {
                                dist = MAXENTRYPOS;
                            }
                            let cur = ((w[weight_of(a)] * w[weight_of(b)] * word_distance(dist)) as f64).sqrt() as f32;
                            res = if res < 0.0 { cur } else { (1.0 - (1.0 - res as f64) * (1.0 - cur as f64)) as f32 };
                        }
                    }
                }
            }
        }
    }
    res
}

fn calc_rank_or(w: &Weights, v: &TsVector, q: &TsQuery) -> f32 {
    let items = operands(q);
    let mut res = 0f32;
    for o in &items {
        for e in find(v, o) {
            let p = v.positions(e);
            let p = if p.is_empty() { &[0][..] } else { p };
            let (mut resj, mut wjm, mut jm) = (0f32, -1f32, 0i32);
            for (j, &x) in p.iter().enumerate() {
                let j = j as i32;
                let one = w[weight_of(x)];
                resj += one / ((j + 1) * (j + 1)) as f32;
                if one > wjm {
                    wjm = one;
                    jm = j;
                }
            }
            res = (res as f64 + (resj - wjm / ((jm + 1) * (jm + 1)) as f32 + wjm) as f64 / 1.64493406685) as f32;
        }
    }
    if items.is_empty() { res } else { res / items.len() as f32 }
}

fn calc_rank(w: &Weights, v: &TsVector, q: &TsQuery, method: i32) -> f32 {
    if v.is_empty() || q.items.is_empty() {
        return 0.0;
    }
    let mut res = if matches!(&q.items[0], Item::Op { oper: Item::AND | Item::PHRASE, .. }) { calc_rank_and(w, v, q) } else { calc_rank_or(w, v, q) };
    if res < 0.0 {
        res = 1e-20;
    }
    let ln2 = 2f64.ln();
    if method & LOGLENGTH != 0 {
        res = (res as f64 / (((cnt_length(v) + 1) as f64).ln() / ln2)) as f32;
    }
    if method & LENGTH != 0 {
        res /= cnt_length(v) as f32;
    }
    if method & UNIQ != 0 {
        res /= v.len() as f32;
    }
    if method & LOGUNIQ != 0 {
        res = (res as f64 / (((v.len() + 1) as f64).ln() / ln2)) as f32;
    }
    if method & RDIVRPLUS1 != 0 {
        res /= res + 1.0;
    }
    res
}

// ----------------------------------------------------------------------
// Cover density
// ----------------------------------------------------------------------

/// DocRepresentation: a place of the document, and which operands are there
struct Place {
    pos: Pos,
    items: Vec<usize>,
}

/// QueryRepresentationOperand, for each item of the query
struct Seen {
    pos: Vec<Vec<Pos>>,
    reverse: bool,
}

impl Seen {
    fn reset(&mut self, reverse: bool) {
        self.pos.iter_mut().for_each(Vec::clear);
        self.reverse = reverse;
    }
    fn add(&mut self, p: &Place) {
        for &i in &p.items {
            if self.pos[i].last().is_none_or(|l| pos_of(*l) != pos_of(p.pos)) {
                self.pos[i].push(p.pos);
            }
        }
    }
    fn matches(&self, q: &TsQuery) -> PgResult<bool> {
        let r = execute(&q.items, 0, 0, &mut |i, _, data| {
            if self.pos[i].is_empty() {
                return Match::No;
            }
            if let Some(d) = data {
                d.pos = self.pos[i].clone();
                if self.reverse {
                    d.pos.reverse();
                }
            }
            Match::Yes
        })?;
        Ok(r != Match::No)
    }
}

struct Extent {
    at: usize,
    p: i32,
    q: i32,
    begin: usize,
    end: usize,
}

/// Cover()
fn cover(doc: &[Place], seen: &mut Seen, q: &TsQuery, ext: &mut Extent) -> PgResult<bool> {
    loop {
        crate::interrupt::check_for_interrupts()?;
        seen.reset(false);
        (ext.p, ext.q) = (i32::MAX, 0);
        let mut last = None;
        for (i, p) in doc.iter().enumerate().skip(ext.at) {
            seen.add(p);
            if seen.matches(q)? {
                if pos_of(p.pos) > ext.q {
                    ext.q = pos_of(p.pos);
                    ext.end = i;
                    last = Some(i);
                }
                break;
            }
        }
        let Some(last) = last else { return Ok(false) };
        seen.reset(true);
        let mut at = ext.at as isize - 1;
        for i in (ext.at..=last).rev() {
            seen.add(&doc[i]);
            if seen.matches(q)? {
                if pos_of(doc[i].pos) < ext.p {
                    ext.begin = i;
                    ext.p = pos_of(doc[i].pos);
                }
                at = i as isize;
                break;
            }
        }
        if ext.p <= ext.q {
            ext.at = (at + 1) as usize;
            return Ok(true);
        }
        ext.at += 1;
    }
}

/// get_docrep()
fn places(v: &TsVector, q: &TsQuery) -> Vec<Place> {
    let mut all: Vec<(Pos, usize, usize)> = Vec::new();
    for (i, item) in q.items.iter().enumerate() {
        let Item::Val(o) = item else { continue };
        for e in find(v, o) {
            all.extend(v.positions(e).iter().filter(|p| o.weight == 0 || o.weight & 1 << weight_of(**p) != 0).map(|p| (*p, e, i)));
        }
    }
    all.sort_by_key(|(p, e, i)| (pos_of(*p), weight_of(*p), *e, *i));
    let mut out: Vec<Place> = Vec::new();
    let mut before = None;
    for (pos, e, i) in all {
        if before == Some((pos, e)) {
            out.last_mut().expect("the one before").items.push(i);
        } else {
            out.push(Place { pos, items: vec![i] });
        }
        before = Some((pos, e));
    }
    out
}

fn calc_rank_cd(w: &Weights, v: &TsVector, q: &TsQuery, method: i32) -> PgResult<f32> {
    let inv = w.map(|w| 1.0 / w as f64);
    let doc = places(v, q);
    if doc.is_empty() {
        return Ok(0.0);
    }
    let mut seen = Seen { pos: vec![vec![]; q.items.len()], reverse: false };
    let mut ext = Extent { at: 0, p: 0, q: 0, begin: 0, end: 0 };
    let (mut wdoc, mut sum, mut before, mut n) = (0f64, 0f64, 0f64, 0);
    while cover(&doc, &mut seen, q, &mut ext)? {
        let inv_sum: f64 = doc.get(ext.begin..=ext.end).unwrap_or(&[]).iter().fold(0.0, |s, p| s + inv[weight_of(p.pos)]);
        let len = ext.end as i32 - ext.begin as i32;
        let cpos = (len + 1) as f64 / inv_sum;
        let mut noise = (ext.q - ext.p) - len;
        if noise < 0 {
            noise = len / 2;
        }
        wdoc += cpos / (1 + noise) as f64;
        let cur = (ext.q + ext.p) as f64 / 2.0;
        if n > 0 && cur > before {
            sum += 1.0 / (cur - before);
        }
        before = cur;
        n += 1;
    }
    if method & LOGLENGTH != 0 && !v.is_empty() {
        wdoc /= ((cnt_length(v) + 1) as f64).ln();
    }
    if method & LENGTH != 0 && cnt_length(v) > 0 {
        wdoc /= cnt_length(v) as f64;
    }
    if method & EXTDIST != 0 && n > 0 && sum > 0.0 {
        wdoc /= n as f64 / sum;
    }
    if method & UNIQ != 0 && !v.is_empty() {
        wdoc /= v.len() as f64;
    }
    if method & LOGUNIQ != 0 && !v.is_empty() {
        wdoc /= ((v.len() + 1) as f64).ln() / 2f64.ln();
    }
    if method & RDIVRPLUS1 != 0 {
        wdoc /= wdoc + 1.0;
    }
    Ok(wdoc as f32)
}
