//! Port of src/backend/utils/adt/orderedsetaggs.c (PostgreSQL 19.0): the
//! ordered-set aggregates (percentile_disc, percentile_cont, mode) and the
//! hypothetical-set ones (rank, dense_rank, percent_rank, cume_dist).
//!
//! The transition functions put the rows into a sort ([`Rows`], as
//! OSAPerGroupState with its tuplesort, which goes to disk beyond work_mem).
//! In PostgreSQL each final function that shares the state reads the sorted
//! rows by itself, and a hypothetical row is sorted among the others. Here
//! the rows are read once, by all the final functions together, and the
//! place of the hypothetical row is found by comparing.
//!
//! Portions Copyright (c) 1996-2026, PostgreSQL Global Development Group
//! Portions Copyright (c) 1994, Regents of the University of California

use crate::datetime::{interval_add, interval_mul, interval_neg};
use crate::error::PgResult;
use crate::exec::sort_cmp;
use crate::pg_err;
use crate::spill::{RowSort, SortColumn};
use crate::types::{ArrayVal, DataType, Datum, compare_datums};
use std::cmp::Ordering;
use std::collections::BTreeMap;

/// The final functions
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Final {
    PercentileDisc,
    /// percentile_cont, with float8_lerp() or interval_lerp()
    PercentileCont,
    PercentileDiscMulti,
    PercentileContMulti,
    Mode,
    Rank,
    PercentRank,
    CumeDist,
    DenseRank,
}

/// ordered_set_transition(), ordered_set_transition_multi()
pub fn is_transition(src: &str) -> bool {
    matches!(src, "ordered_set_transition" | "ordered_set_transition_multi")
}

impl Final {
    pub fn from_src(src: &str) -> Option<Final> {
        Some(match src {
            "percentile_disc_final" => Final::PercentileDisc,
            "percentile_cont_float8_final" | "percentile_cont_interval_final" => Final::PercentileCont,
            "percentile_disc_multi_final" => Final::PercentileDiscMulti,
            "percentile_cont_float8_multi_final" | "percentile_cont_interval_multi_final" => Final::PercentileContMulti,
            "mode_final" => Final::Mode,
            "hypothetical_rank_final" => Final::Rank,
            "hypothetical_percent_rank_final" => Final::PercentRank,
            "hypothetical_cume_dist_final" => Final::CumeDist,
            "hypothetical_dense_rank_final" => Final::DenseRank,
            _ => return None,
        })
    }
}

/// OSAPerGroupState: the rows of a group
pub struct Rows {
    sort: RowSort,
    number_of_rows: i64,
}

impl Rows {
    /// ordered_set_startup(). `order`: (DESC, NULLS FIRST) of each column
    pub fn new(order: &[(bool, bool)], work_mem: f64) -> Rows {
        let by = order.iter().enumerate().map(|(column, &(desc, nulls_first))| SortColumn { column, desc, nulls_first }).collect();
        Rows { sort: RowSort::new(by, work_mem, None), number_of_rows: 0 }
    }

    pub fn push(&mut self, row: Vec<Datum>) -> PgResult<()> {
        self.number_of_rows += 1;
        self.sort.push(row)
    }
}

/// struct pct_info
struct PctInfo {
    /// rows are counted from 1; 0 for a NULL percentile
    first_row: i64,
    second_row: i64,
    proportion: f64,
}

fn check_percentile(p: f64) -> PgResult<f64> {
    if (0.0..=1.0).contains(&p) {
        return Ok(p);
    }
    let shown = if p.is_nan() { "NaN".into() } else if p.is_infinite() { format!("{}Infinity", if p < 0.0 { "-" } else { "" }) } else { crate::funcs::fmt_g(p) };
    pg_err!("22003", "percentile value {shown} is not between 0 and 1")
}

/// setup_pct_info(), for one
fn pct_info(p: &Datum, rowcount: i64, continuous: bool) -> PgResult<PctInfo> {
    let Datum::Float8(p) = p else { return Ok(PctInfo { first_row: 0, second_row: 0, proportion: 0.0 }) };
    let p = check_percentile(*p)?;
    if continuous {
        let at = p * (rowcount - 1) as f64;
        return Ok(PctInfo { first_row: 1 + at.floor() as i64, second_row: 1 + at.ceil() as i64, proportion: at - at.floor() });
    }
    let row = ((p * rowcount as f64).ceil() as i64).max(1);
    Ok(PctInfo { first_row: row, second_row: row, proportion: 0.0 })
}

/// float8_lerp(), interval_lerp()
fn lerp(lo: &Datum, hi: &Datum, pct: f64) -> PgResult<Datum> {
    Ok(match (lo, hi) {
        (Datum::Float8(lo), Datum::Float8(hi)) => Datum::Float8(lo + pct * (hi - lo)),
        (Datum::Interval(lo), Datum::Interval(hi)) => Datum::Interval(interval_add(&interval_mul(&interval_add(hi, &interval_neg(lo)?)?, pct)?, lo)?),
        _ => return pg_err!("XX000", "missing row in percentile_cont"),
    })
}

/// A final function while it reads the rows
enum Work<'a> {
    Done(Datum),
    Percentiles {
        info: Vec<PctInfo>,
        /// the rows it wants, as they come
        rows: BTreeMap<i64, Datum>,
        /// of the array of percentiles
        shape: Option<&'a ArrayVal>,
    },
    Mode {
        mode: Datum,
        mode_freq: i64,
        last: Datum,
        last_freq: i64,
    },
    /// how many rows sort before the hypothetical one
    Rank {
        kind: Final,
        row: &'a [Datum],
        rank: i64,
        duplicates: i64,
        last: Option<Vec<Datum>>,
        over: bool,
    },
}

impl<'a> Work<'a> {
    fn new(kind: Final, direct: &'a [Datum], elem: &DataType, n: i64) -> PgResult<Work<'a>> {
        let of = |ps: &[Datum], shape, continuous| -> PgResult<Work<'a>> {
            let info = ps.iter().map(|p| pct_info(p, n, continuous)).collect::<PgResult<Vec<_>>>()?;
            let rows = info.iter().flat_map(|i| [i.first_row, i.second_row]).filter(|r| *r > 0).map(|r| (r, Datum::Null)).collect();
            Ok(Work::Percentiles { info, rows, shape })
        };
        Ok(match kind {
            Final::PercentileDisc | Final::PercentileCont => {
                let Some(p @ Datum::Float8(v)) = direct.first() else { return Ok(Work::Done(Datum::Null)) };
                check_percentile(*v)?;
                if n == 0 { Work::Done(Datum::Null) } else { of(std::slice::from_ref(p), None, kind == Final::PercentileCont)? }
            }
            Final::PercentileDiscMulti | Final::PercentileContMulti => match direct.first() {
                Some(Datum::Array(a)) if n > 0 => {
                    if a.items.is_empty() {
                        return Ok(Work::Done(ArrayVal::new(vec![], elem)));
                    }
                    of(&a.items, Some(a), kind == Final::PercentileContMulti)?
                }
                _ => Work::Done(Datum::Null),
            },
            Final::Mode => Work::Mode { mode: Datum::Null, mode_freq: 0, last: Datum::Null, last_freq: 0 },
            Final::Rank | Final::PercentRank | Final::CumeDist | Final::DenseRank => Work::Rank { kind, row: direct, rank: 1, duplicates: 0, last: None, over: false },
        })
    }

    /// False: it needs no more rows
    fn row(&mut self, at: i64, r: &[Datum], order: &[(bool, bool)]) -> bool {
        match self {
            Work::Done(_) => false,
            Work::Percentiles { rows, .. } => {
                if let Some(d) = rows.get_mut(&at) {
                    *d = r[0].clone();
                }
                rows.last_key_value().is_some_and(|(last, _)| at < *last)
            }
            // mode_final()
            Work::Mode { mode, mode_freq, last, last_freq } => {
                let v = &r[0];
                if v.is_null() {
                    return true;
                }
                if *last_freq > 0 && compare_datums(last, v) == Ordering::Equal {
                    *last_freq += 1;
                } else {
                    *last = v.clone();
                    *last_freq = 1;
                }
                if *last_freq > *mode_freq {
                    if *last_freq == 1 || compare_datums(mode, last) != Ordering::Equal {
                        *mode = last.clone();
                    }
                    *mode_freq = *last_freq;
                }
                true
            }
            // hypothetical_rank_common(), hypothetical_dense_rank_final()
            Work::Rank { kind, row, rank, duplicates, last, over } => {
                if *over {
                    return false;
                }
                let c = r.iter().zip(*row).zip(order).map(|((a, b), &(desc, nf))| sort_cmp(a, b, desc, nf)).find(|c| *c != Ordering::Equal).unwrap_or(Ordering::Equal);
                // its flag is -1 or, for cume_dist(), 1
                *over = match c {
                    Ordering::Less => false,
                    Ordering::Equal => *kind != Final::CumeDist,
                    Ordering::Greater => true,
                };
                if *over {
                    return false;
                }
                *rank += 1;
                if *kind == Final::DenseRank {
                    let equal = |a: &Datum, b: &Datum| (a.is_null() && b.is_null()) || (!a.is_null() && !b.is_null() && compare_datums(a, b) == Ordering::Equal);
                    if last.as_ref().is_some_and(|l| l.iter().zip(r).all(|(a, b)| equal(a, b))) {
                        *duplicates += 1;
                    } else {
                        *last = Some(r.to_vec());
                    }
                }
                true
            }
        }
    }

    fn finish(self, elem: &DataType, n: i64) -> PgResult<Datum> {
        Ok(match self {
            Work::Done(d) => d,
            Work::Percentiles { info, rows, shape } => {
                let value = |i: &PctInfo| match i.first_row {
                    0 => Ok(Datum::Null),
                    // a NULL can only be there for a user's aggregate
                    f if i.second_row > f && !rows[&f].is_null() && !rows[&i.second_row].is_null() => lerp(&rows[&f], &rows[&i.second_row], i.proportion),
                    f => Ok(rows[&f].clone()),
                };
                match shape {
                    None => value(&info[0])?,
                    Some(a) => Datum::Array(std::sync::Arc::new(ArrayVal { lower: a.lower, items: info.iter().map(value).collect::<PgResult<_>>()?, elem_oid: elem.oid(), vector: false, dims: a.dims.clone() })),
                }
            }
            Work::Mode { mode, .. } => mode,
            Work::Rank { kind, rank, duplicates, .. } => match kind {
                Final::PercentRank if n == 0 => Datum::Float8(0.0),
                Final::PercentRank => Datum::Float8((rank - 1) as f64 / n as f64),
                Final::CumeDist => Datum::Float8(rank as f64 / (n + 1) as f64),
                _ => Datum::Int8(rank - duplicates),
            },
        })
    }
}

/// The results of the final functions `finals` (with their direct
/// arguments) that share the state `rows` of a group
pub fn finish(rows: Option<Rows>, finals: &[(Final, Vec<Datum>)], order: &[(bool, bool)], elem: &DataType) -> PgResult<Vec<Datum>> {
    let n = rows.as_ref().map_or(0, |r| r.number_of_rows);
    let mut work = finals.iter().map(|(f, direct)| Work::new(*f, direct, elem, n)).collect::<PgResult<Vec<_>>>()?;
    if let Some(mut rows) = rows
        && work.iter().any(|w| !matches!(w, Work::Done(_)))
    {
        let mut at = 0;
        rows.sort.finish(&mut |r| {
            at += 1;
            Ok(work.iter_mut().fold(false, |more, w| w.row(at, &r, order) | more))
        })?;
    }
    work.into_iter().map(|w| w.finish(elem, n)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rows(v: &[f64]) -> Rows {
        let mut r = Rows::new(&[(false, false)], 1e6);
        v.iter().for_each(|x| r.push(vec![Datum::Float8(*x)]).unwrap());
        r
    }

    fn one(v: &[f64], f: Final, direct: Datum) -> Datum {
        finish(Some(rows(v)), &[(f, vec![direct])], &[(false, false)], &DataType::Float8).unwrap().remove(0)
    }

    #[test]
    fn percentiles_and_ranks() {
        let v = [4.0, 1.0, 3.0, 2.0, 2.0];
        let p = |x| Datum::Float8(x);
        assert_eq!(one(&v, Final::PercentileCont, p(0.625)), p(2.5));
        assert_eq!(one(&v, Final::PercentileDisc, p(0.0)), p(1.0));
        assert_eq!(one(&v, Final::PercentileDisc, p(0.81)), p(4.0));
        assert_eq!(one(&v, Final::Mode, Datum::Null), p(2.0));
        assert_eq!(one(&v, Final::Rank, p(3.0)), Datum::Int8(4));
        assert_eq!(one(&v, Final::DenseRank, p(3.0)), Datum::Int8(3));
        assert_eq!(one(&v, Final::CumeDist, p(2.0)), p(4.0 / 6.0));
        assert_eq!(one(&v, Final::PercentRank, p(2.0)), p(0.2));
        assert!(finish(None, &[(Final::PercentileCont, vec![p(1.5)])], &[(false, false)], &DataType::Float8).is_err());
        assert_eq!(finish(None, &[(Final::Rank, vec![p(1.5)])], &[(false, false)], &DataType::Float8).unwrap(), [Datum::Int8(1)]);
    }
}
