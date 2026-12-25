//! GROUPING SETS, ROLLUP and CUBE (parse_clause.c transformGroupClause(),
//! parse_agg.c expand_grouping_sets()).
//!
//! The parser gives a grouping set in GROUP BY as a call of a function that
//! no one can name ([`ROLLUP`] and the others), and so does GROUPING().
//!
//! Portions Copyright (c) 1996-2026, PostgreSQL Global Development Group
//! Portions Copyright (c) 1994, Regents of the University of California

use crate::ast::Expr;
use crate::error::{PgError, PgResult};

pub const GROUPING: &str = "\0grouping";
pub const EMPTY: &str = "\0()";
pub const ROLLUP: &str = "\0rollup";
pub const CUBE: &str = "\0cube";
pub const SETS: &str = "\0sets";

/// A GroupingSet node, over expressions or their places in the group clause
#[derive(Debug, Clone, PartialEq)]
pub enum Set<T> {
    Empty,
    Simple(Vec<T>),
    Rollup(Vec<Set<T>>),
    Cube(Vec<Set<T>>),
    Sets(Vec<Set<T>>),
}

fn set_name(e: &Expr) -> Option<(&str, &[Expr], Option<usize>)> {
    match e {
        Expr::Func { name, args, loc, .. } if matches!(name.as_str(), EMPTY | ROLLUP | CUBE | SETS) => Some((name, args, loc.get())),
        _ => None,
    }
}

/// The expressions of (a, b), which in GROUP BY is a list and no row
fn leaves(e: &Expr, out: &mut Vec<Expr>) {
    match e {
        Expr::Row { items, explicit: false, .. } => items.iter().for_each(|i| leaves(i, out)),
        e => out.push(e.clone()),
    }
}

/// flatten_grouping_sets(), below the top level
fn nested(e: &Expr) -> PgResult<Set<Expr>> {
    crate::stack::check_stack_depth()?;
    let Some((name, args, loc)) = set_name(e) else {
        let mut out = Vec::new();
        leaves(e, &mut out);
        return Ok(Set::Simple(out));
    };
    let mut content = Vec::new();
    for a in args {
        match nested(a)? {
            // sets in sets are more of them
            Set::Sets(more) => content.extend(more),
            s => content.push(s),
        }
    }
    Ok(match name {
        EMPTY => Set::Empty,
        ROLLUP => Set::Rollup(content),
        CUBE if content.len() > 12 => return Err(crate::analyze::errpos(PgError::new("54011", "CUBE is limited to 12 elements"), loc)),
        CUBE => Set::Cube(content),
        _ => Set::Sets(content),
    })
}

/// The items of GROUP BY, and whether there are grouping sets among them
pub fn flatten(items: &[Expr]) -> PgResult<(Vec<Set<Expr>>, bool)> {
    let mut out = Vec::new();
    let mut sets = false;
    for e in items {
        if set_name(e).is_some() {
            sets = true;
            // (there is no need for an empty one next to others)
            match nested(e)? {
                Set::Empty => {}
                s => out.push(s),
            }
        } else {
            let mut each = Vec::new();
            leaves(e, &mut each);
            out.extend(each.into_iter().map(|e| Set::Simple(vec![e])));
        }
    }
    if out.is_empty() && sets {
        out.push(Set::Empty);
    }
    Ok((out, sets))
}

impl<T> Set<T> {
    /// The same sets of something else; an expression twice in one list of
    /// them counts once
    pub fn map<U: PartialEq>(&self, f: &mut dyn FnMut(&T) -> PgResult<U>) -> PgResult<Set<U>> {
        let mut all = |v: &[Set<T>]| v.iter().map(|s| s.map(f)).collect::<PgResult<Vec<_>>>();
        Ok(match self {
            Set::Empty => Set::Empty,
            Set::Rollup(v) => Set::Rollup(all(v)?),
            Set::Cube(v) => Set::Cube(all(v)?),
            Set::Sets(v) => Set::Sets(all(v)?),
            Set::Simple(v) => {
                let mut out = Vec::new();
                for x in v {
                    let x = f(x)?;
                    if !out.contains(&x) {
                        out.push(x);
                    }
                }
                Set::Simple(out)
            }
        })
    }
}

/// expand_groupingset_node()
fn expand_one(s: &Set<usize>) -> Vec<Vec<usize>> {
    let simple = |s: &Set<usize>| if let Set::Simple(v) = s { v.clone() } else { vec![] };
    match s {
        Set::Empty => vec![vec![]],
        Set::Simple(v) => vec![v.clone()],
        Set::Rollup(v) => (0..=v.len()).rev().map(|n| v[..n].iter().flat_map(simple).collect()).collect(),
        Set::Cube(v) => (0..1usize << v.len()).map(|mask| v.iter().enumerate().filter(|(i, _)| mask >> i & 1 == 1).flat_map(|(_, s)| simple(s)).collect()).collect(),
        Set::Sets(v) => v.iter().flat_map(expand_one).collect(),
    }
}

/// expand_grouping_sets(): each set as the places of its expressions
pub fn expand(sets: &[Set<usize>], distinct: bool) -> PgResult<Vec<Vec<usize>>> {
    let mut result: Vec<Vec<usize>> = vec![vec![]];
    for s in sets {
        let one = expand_one(s);
        if result.len() * one.len() > 4096 {
            return Err(PgError::new("54001", "too many grouping sets present (maximum 4096)"));
        }
        let mut next = Vec::with_capacity(result.len() * one.len());
        for q in &result {
            for p in &one {
                let mut both: Vec<usize> = Vec::with_capacity(q.len() + p.len());
                for x in q.iter().chain(p) {
                    if !both.contains(x) {
                        both.push(*x);
                    }
                }
                next.push(both);
            }
        }
        result = next;
    }
    if distinct && result.len() > 1 {
        result.iter_mut().for_each(|s| s.sort());
        result.sort_by(|a, b| a.len().cmp(&b.len()).then_with(|| a.cmp(b)));
        result.dedup();
    } else {
        result.sort_by_key(Vec::len);
    }
    Ok(result)
}
