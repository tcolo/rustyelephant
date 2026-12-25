//! Port of src/backend/utils/adt/array_typanalyze.c and array_selfuncs.c
//! (PostgreSQL 19.0): what ANALYZE finds out about the elements of arrays,
//! and how many rows &&, @>, <@ and = ANY find. The same about the words of
//! tsvector: src/backend/tsearch/ts_typanalyze.c and ts_selfuncs.c.
//!
//! Portions Copyright (c) 1996-2026, PostgreSQL Global Development Group
//! Portions Copyright (c) 1994, Regents of the University of California

use crate::adt::tsquery::{Item, TsQuery};
use crate::engine::KeyVec;
use crate::statistics::{ColumnStats, KIND_DISTINCT_COUNTS, KIND_ELEMENTS, Slot, var_size};
use crate::types::{Datum, compare_datums};
use std::cmp::Ordering;
use std::collections::BTreeMap;

const DEFAULT_CONTAIN_SEL: f32 = 0.005;

/// DEFAULT_SEL()
pub fn default(op: &str) -> f64 {
    if op == "&&" { 0.01 } else { 0.005 }
}

struct Track {
    frequency: i64,
    delta: i64,
    last: usize,
}

/// compute_array_stats(): the slots with the most common elements and the
/// histogram of how many different ones the arrays have (lossy counting).
/// `eq`: the "=" of the elements
pub fn slots<'v>(arrays: impl Iterator<Item = &'v Datum>, eq: u32, target: usize) -> Vec<Slot> {
    let mut wanted = target * 10;
    let bucket = (wanted * 1000 / 7).max(1) as i64;
    let mut seen: BTreeMap<KeyVec, Track> = BTreeMap::new();
    let mut counts: BTreeMap<usize, i64> = BTreeMap::new();
    let (mut batch, mut n, mut with_null, mut rows) = (1i64, 0i64, 0usize, 0usize);
    for (at, v) in arrays.enumerate() {
        let Datum::Array(a) = v else { continue };
        if var_size(v) > 0x10000 {
            continue;
        }
        rows += 1;
        let (before, mut null) = (n, false);
        for e in &a.items {
            if e.is_null() {
                null = true;
                continue;
            }
            match seen.entry(KeyVec(vec![e.clone()])) {
                std::collections::btree_map::Entry::Occupied(mut t) => {
                    let t = t.get_mut();
                    // (each only once for an array)
                    if t.last == at {
                        continue;
                    }
                    t.frequency += 1;
                    t.last = at;
                }
                std::collections::btree_map::Entry::Vacant(t) => {
                    t.insert(Track { frequency: 1, delta: batch - 1, last: at });
                }
            }
            n += 1;
            if n % bucket == 0 {
                seen.retain(|_, t| t.frequency + t.delta > batch);
                batch += 1;
            }
        }
        with_null += usize::from(null);
        *counts.entry((n - before) as usize).or_default() += 1;
    }
    if rows == 0 {
        return vec![];
    }
    let cutoff = 9 * n / bucket;
    let mut found: Vec<(Datum, i64)> = seen.into_iter().filter(|t| t.1.frequency > cutoff).map(|(mut k, t)| (k.0.remove(0), t.frequency)).collect();
    let mut most = found.iter().map(|f| f.1).max().unwrap_or(0);
    let least;
    if wanted < found.len() {
        found.sort_by_key(|f| std::cmp::Reverse(f.1));
        found.truncate(wanted);
        least = found.last().map_or(0, |f| f.1);
        found.sort_by(|a, b| compare_datums(&a.0, &b.0));
    } else {
        wanted = found.len();
        least = cutoff + 1;
        if wanted == 0 {
            most = least;
        }
    }
    let share = |n: i64| (n as f64 / rows as f64) as f32;
    let numbers = found.iter().map(|f| f.1).chain([least, most, with_null as i64]).map(share).collect();
    let elements = Slot { kind: KIND_ELEMENTS, op: eq, numbers, values: found.into_iter().map(|f| f.0).collect() };
    // evenly spaced over the arrays, by the number of elements
    let bins = target.max(2) as i64;
    let counts: Vec<(usize, i64)> = counts.into_iter().collect();
    let mut hist = Vec::with_capacity(bins as usize + 1);
    let (mut at, mut left) = (0, counts[0].1 * (bins - 1));
    for _ in 0..bins {
        while left <= 0 {
            at += 1;
            left += counts[at].1 * (bins - 1);
        }
        hist.push(counts[at].0 as f32);
        left -= rows as i64 - 1;
    }
    hist.push(share(n));
    vec![elements, Slot { kind: KIND_DISTINCT_COUNTS, op: eq, numbers: hist, values: vec![] }]
}

/// The words of texts: the longer one is the greater (lexeme_compare())
fn cmp_words(a: &str, b: &str) -> Ordering {
    a.len().cmp(&b.len()).then_with(|| a.cmp(b))
}

/// compute_tsvector_stats(): the slot with the most common words
pub fn word_slot<'v>(vectors: impl Iterator<Item = &'v Datum>, target: usize) -> Option<Slot> {
    let mut wanted = target * 10;
    let bucket = ((wanted + 10) * 1000 / 7) as i64;
    let mut seen: std::collections::HashMap<&str, (i64, i64)> = std::collections::HashMap::new();
    let (mut batch, mut n, mut rows) = (1i64, 0i64, 0usize);
    for v in vectors.filter_map(crate::tsearch::vector_of) {
        rows += 1;
        for (w, _) in v.iter() {
            seen.entry(w).or_insert((0, batch - 1)).0 += 1;
            n += 1;
            if n % bucket == 0 {
                seen.retain(|_, t| t.0 + t.1 > batch);
                batch += 1;
            }
        }
    }
    if rows == 0 {
        return None;
    }
    let cutoff = 9 * n / bucket;
    let mut found: Vec<(&str, i64)> = seen.into_iter().filter(|t| t.1.0 > cutoff).map(|(w, t)| (w, t.0)).collect();
    let mut most = found.iter().map(|f| f.1).max().unwrap_or(0);
    let mut least = cutoff + 1;
    if wanted < found.len() {
        found.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| cmp_words(a.0, b.0)));
        least = found[wanted - 1].1;
        found.truncate(wanted);
    } else {
        wanted = found.len();
        if wanted == 0 {
            most = least;
        }
    }
    found.sort_by(|a, b| cmp_words(a.0, b.0));
    let share = |n: i64| (n as f64 / rows as f64) as f32;
    let numbers = found.iter().map(|f| f.1).chain([least, most]).map(share).collect();
    Some(Slot { kind: KIND_ELEMENTS, op: 98, numbers, values: found.into_iter().map(|f| Datum::Text(f.0.to_string())).collect() })
}

const DEFAULT_TS_MATCH_SEL: f64 = 0.001;

/// tsquerysel(): how many of the vectors match
pub fn text_restriction(stats: Option<&ColumnStats>, q: &TsQuery) -> f64 {
    if q.items.is_empty() {
        return 0.0;
    }
    // (there are two more numbers than values)
    let slot = stats.and_then(|s| s.slot(KIND_ELEMENTS)).filter(|s| s.numbers.len() == s.values.len() + 2);
    (words_match(q, 0, slot) * (1.0 - stats.map_or(0.0, |s| s.null_frac as f64))).clamp(0.0, 1.0)
}

/// tsquery_opr_selec()
fn words_match(q: &TsQuery, at: usize, slot: Option<&Slot>) -> f64 {
    let text = |d: &Datum| if let Datum::Text(s) = d { s.clone() } else { String::new() };
    let s = match &q.items[at] {
        Item::Val(v) => {
            let Some(slot) = slot.filter(|s| !v.prefix || s.values.len() >= 100) else { return DEFAULT_TS_MATCH_SEL * if v.prefix { 4.0 } else { 1.0 } };
            let least = f64::min(DEFAULT_TS_MATCH_SEL, (slot.numbers[slot.values.len()] / 2.0) as f64);
            if v.prefix {
                let (mut matched, mut all, mut n) = (0.0f64, 0.0f64, 0);
                for (w, f) in slot.values.iter().zip(&slot.numbers) {
                    let f = *f as f64;
                    if matches!(w, Datum::Text(w) if w.starts_with(&v.word)) {
                        matched += f - matched * f;
                        n += 1;
                    }
                    all += f - all * f;
                }
                let (matched, all) = (matched.clamp(0.0, 1.0), all.clamp(0.0, 1.0));
                least.max(matched + (1.0 - all) * (n as f64 / slot.values.len() as f64))
            } else {
                slot.values.binary_search_by(|x| cmp_words(&text(x), &v.word)).map_or(least, |i| slot.numbers[i] as f64)
            }
        }
        Item::Op { oper, left, .. } => {
            let right = words_match(q, at + 1, slot);
            if *oper == Item::NOT {
                return 1.0 - right;
            }
            let left = words_match(q, at + *left as usize, slot);
            if *oper == Item::OR { right + left - right * left } else { right * left }
        }
        Item::Stop => 0.0,
    };
    s.clamp(0.0, 1.0)
}

/// calc_arraycontsel(): the column on the left, and the elements of the
/// constant
pub fn restriction(op: &str, stats: Option<&ColumnStats>, items: &[Datum]) -> f64 {
    let slot = stats.and_then(|s| s.slot(KIND_ELEMENTS));
    let hist = stats.and_then(|s| s.slot(KIND_DISTINCT_COUNTS)).filter(|_| slot.is_some()).map_or(&[][..], |s| &s.numbers);
    // (there are three more numbers than values)
    let slot = slot.filter(|s| s.numbers.len() == s.values.len() + 3);
    if op == "@>" && items.iter().any(Datum::is_null) {
        return 0.0;
    }
    let mut items: Vec<&Datum> = items.iter().filter(|d| !d.is_null()).collect();
    items.sort_by(|a, b| compare_datums(a, b));
    items.dedup_by(|a, b| compare_datums(a, b) == Ordering::Equal);
    let s = if op == "<@" { contained(slot, &items, hist) } else { contain_overlap(op, slot, &items) };
    (s * (1.0 - stats.map_or(0.0, |s| s.null_frac as f64))).clamp(0.0, 1.0)
}

/// mcelem_array_contain_overlap_selec()
fn contain_overlap(op: &str, slot: Option<&Slot>, items: &[&Datum]) -> f64 {
    let least = slot.map_or(2.0 * DEFAULT_CONTAIN_SEL, |s| s.numbers[s.values.len()]);
    items.iter().fold(if op == "@>" { 1.0 } else { 0.0 }, |s, d| {
        let one = slot
            .and_then(|s| s.values.binary_search_by(|v| compare_datums(v, d)).ok().map(|i| s.numbers[i] as f64))
            .unwrap_or_else(|| f64::min(0.005, (least / 2.0) as f64));
        (if op == "@>" { s * one } else { s + one - s * one }).clamp(0.0, 1.0)
    })
}

/// mcelem_array_contained_selec()
fn contained(slot: Option<&Slot>, items: &[&Datum], hist: &[f32]) -> f64 {
    let Some(slot) = slot.filter(|_| hist.len() >= 3) else { return DEFAULT_CONTAIN_SEL as f64 };
    let common = slot.values.len();
    let least = slot.numbers[common];
    // the frequencies of all elements that are not in the list
    let mut rest = hist[hist.len() - 1];
    // how probable it is that none of the common ones that the constant does
    // not have is there
    let mut mult = 1f32;
    let mut one: Vec<f32> = Vec::with_capacity(items.len());
    let mut at = 0;
    let mut skip = |at: &mut usize, rest: &mut f32| {
        mult *= 1.0 - slot.numbers[*at];
        *rest -= slot.numbers[*at];
        *at += 1;
    };
    for d in items {
        while at < common && compare_datums(&slot.values[at], d) == Ordering::Less {
            skip(&mut at, &mut rest);
        }
        if at < common && compare_datums(&slot.values[at], d) == Ordering::Equal {
            one.push(slot.numbers[at]);
            rest -= slot.numbers[at];
            at += 1;
        } else {
            one.push(DEFAULT_CONTAIN_SEL.min(least / 2.0));
        }
    }
    while at < common {
        skip(&mut at, &mut rest);
    }
    mult *= (-rest as f64).exp() as f32;
    const EFFORT: usize = 100;
    if common + one.len() > 0 && one.len() > EFFORT * common / (common + one.len()) {
        let b = common as f64;
        one.sort_by(|a, b| b.total_cmp(a));
        one.truncate((((b * b + 4.0 * EFFORT as f64 * b).sqrt() - b) / 2.0) as usize);
    }
    let n = one.len();
    let dist = distribution(&one, n, 0.0);
    let all = distribution(&slot.numbers[..common], n, rest);
    let part = histogram(&hist[..hist.len() - 1], n);
    let mut s = 0f32;
    for i in 0..=n {
        if all[i] > 0.0 {
            s += part[i] * mult * dist[i] / all[i];
        }
    }
    // (an array with a NULL is never contained)
    s *= 1.0 - slot.numbers[common + 2];
    s.clamp(0.0, 1.0) as f64
}

/// calc_hist(): how probable 0..n different elements are
fn histogram(hist: &[f32], n: usize) -> Vec<f32> {
    let frac = 1.0 / (hist.len() - 1) as f32;
    let (mut i, mut before) = (0, 0f32);
    (0..=n)
        .map(|k| {
            let start = i;
            while i < hist.len() && hist[i] <= k as f32 {
                i += 1;
            }
            if i > start {
                let next = if i < hist.len() { hist[i] - hist[i - 1] } else { 0.0 };
                let mut v = (i - start - 1) as f32;
                if next > 0.0 {
                    v += 0.5 / next;
                }
                if before > 0.0 {
                    v += 0.5 / before;
                }
                before = next;
                frac * v
            } else if before > 0.0 {
                frac / before
            } else {
                0.0
            }
        })
        .collect()
}

/// calc_distr(): how probable it is that 0..m of independent events with
/// the probabilities `p` occur
fn distribution(p: &[f32], m: usize, rest: f32) -> Vec<f32> {
    let mut row = vec![0f32; m + 1];
    row[0] = 1.0;
    for (i, t) in p.iter().enumerate() {
        let before = row.clone();
        for j in 0..=(i + 1).min(m) {
            let mut v = 0.0;
            if j < i + 1 {
                v += before[j] * (1.0 - t);
            }
            if j > 0 {
                v += before[j - 1] * t;
            }
            row[j] = v;
        }
    }
    // the rare ones all together: a Poisson distribution
    if rest > DEFAULT_CONTAIN_SEL {
        let before = std::mem::replace(&mut row, vec![0f32; m + 1]);
        let mut t = (-rest as f64).exp() as f32;
        for i in 0..=m {
            for j in 0..=m - i {
                row[j + i] += before[j] * t;
            }
            t *= rest / (i + 1) as f32;
        }
    }
    row
}
