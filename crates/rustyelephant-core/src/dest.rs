//! Where the rows of a statement go (tcop/dest.c, printtup.c), and which
//! queries can send them as they are made.
//!
//! PostgreSQL waits for a lock in the middle of a query and goes on. Here a
//! statement that has to wait is undone and runs again (engine.rs), which
//! must not happen once the client has some of its rows. So only queries
//! that cannot come to wait send theirs at once: those that lock no rows
//! and call no functions that could, after they have locked their tables.
//! The rows of others are kept until the statement is over, in memory or on
//! disk.
//!
//! Portions Copyright (c) 1996-2026, PostgreSQL Global Development Group
//! Portions Copyright (c) 1994, Regents of the University of California

use crate::ExecResult;
use crate::catalog::Row;
use crate::error::PgResult;
use crate::plan::*;
use crate::types::DataType;

pub type Notices = Vec<(&'static str, String)>;

/// DestReceiver: the client's side of a connection
pub trait DestReceiver: Send {
    /// A result with these columns begins; the notices come before it
    fn startup(&mut self, columns: &[OutputColumn], notices: Notices);
    fn receive(&mut self, row: Row) -> PgResult<()>;
    /// One of several results of a statement that rules rewrote begins, if
    /// the client can have more than one (in the simple protocol)
    fn another(&mut self, columns: &[OutputColumn]) -> PgResult<bool>;
    /// COPY TO STDOUT: the data begins, line by line
    fn copy_startup(&mut self, columns: usize, notices: Notices);
    fn copy_line(&mut self, line: Vec<u8>) -> PgResult<()>;
    /// Is some of the result on its way to the client?
    fn sent(&self) -> bool;
    /// The statement's work is done, and committed if it is alone: a cancel
    /// comes too late for the rows that follow
    fn over(&mut self);
    /// The statement runs again: forget its rows
    fn discard(&mut self);
    /// The statement is over. (Its rows were received before)
    fn complete(&mut self, r: PgResult<ExecResult>);
}

/// SendRowDescriptionMessage(): the columns as the client is told of them (a
/// domain is its base type), and which ones have values that change before
/// they go out (settle())
pub fn described(columns: &[OutputColumn]) -> (Vec<OutputColumn>, Vec<usize>) {
    let unsettled = columns.iter().enumerate().filter(|(_, c)| crate::pgtype::unsettled_type(&c.ty)).map(|c| c.0).collect();
    let mut columns = columns.to_vec();
    columns.iter_mut().filter(|c| matches!(c.ty, DataType::Domain(_))).for_each(|c| c.ty = crate::pgtype::base_type(&c.ty));
    (columns, unsettled)
}

/// The tables that a query reads, if it never comes to wait for anything
/// else than their locks
pub fn only_reads(q: &Query) -> Option<Vec<String>> {
    let mut found = Found { tables: vec![], waits: false };
    found.plan(&q.plan);
    (!found.waits).then_some(found.tables)
}

/// The tables that it reads
pub fn tables(q: &Query) -> Vec<String> {
    let mut found = Found { tables: vec![], waits: false };
    found.plan(&q.plan);
    found.tables
}

struct Found {
    tables: Vec<String>,
    waits: bool,
}

impl Found {
    fn table(&mut self, name: &str) {
        if !self.tables.iter().any(|t| t == name) {
            self.tables.push(name.to_string());
        }
    }

    fn exprs<'e>(&mut self, exprs: impl IntoIterator<Item = &'e BExpr>) {
        for e in exprs {
            e.transform(&mut |x| {
                match x {
                    // (functions of the user's, and those that look at the
                    // system: advisory locks, sequences ...)
                    BExpr::UserFn { .. } | BExpr::Cat { .. } => self.waits = true,
                    BExpr::SubLink { plan, .. } => self.plan(&plan.plan),
                    _ => {}
                }
                None
            });
        }
    }

    fn plan(&mut self, p: &Plan) {
        match p {
            Plan::Result | Plan::Values { .. } | Plan::WorkTableScan { .. } | Plan::CteScan { .. } => {}
            Plan::With { ctes, input } => {
                ctes.iter().for_each(|c| self.plan(&c.query.plan));
                self.plan(input);
            }
            Plan::SeqScan { table, .. } => self.table(table),
            Plan::IndexScan { table, ranges, .. } => {
                self.table(table);
                for r in ranges {
                    self.exprs(r.prefix.iter().chain(r.lower.iter().chain(&r.upper).map(|b| &b.0)).chain(r.search.iter().map(|s| &s.value)).chain(r.checks.iter().flat_map(|c| &c.values)));
                }
            }
            Plan::IndexNestLoop { left, table, keys, lower, upper, search, own, memo, qual, .. } => {
                self.plan(left);
                self.table(table);
                self.exprs(keys.iter().flatten().chain(lower.iter().chain(upper).map(|b| &b.0)).chain(search.iter().map(|s| &s.value)).chain(own).chain(qual).chain(memo.iter().flat_map(|m| &m.keys)));
            }
            Plan::PartNestLoop(j) => {
                self.plan(&j.left);
                self.plan(&j.right.plan);
                self.exprs(j.qual.iter().chain(j.memo.iter().flat_map(|m| &m.keys)));
            }
            Plan::Append(a) => {
                a.parts.iter().for_each(|p| self.plan(&p.plan));
                self.exprs(a.steps.iter().flat_map(|s| &s.quals));
            }
            Plan::ValuesScan { rows } => self.exprs(rows.iter().flatten()),
            Plan::FunctionScan { args, .. } => self.exprs(args),
            Plan::LateralFunction { left, args, qual, .. } => {
                self.plan(left);
                self.exprs(args.iter().chain(qual));
            }
            Plan::SubqueryScan { query, .. } => self.plan(&query.plan),
            Plan::NestLoop { left, right, qual, method, .. } => {
                self.plan(left);
                self.plan(right);
                self.exprs(qual);
                if let Method::Merge(m) = method {
                    self.exprs(m.keys.iter().flat_map(|k| [&k.left, &k.right]));
                }
            }
            Plan::Lateral { left, right, qual, .. } => {
                self.plan(left);
                self.plan(right);
                self.exprs(qual);
            }
            Plan::SetOp { left, right, .. } => {
                self.plan(left);
                self.plan(right);
            }
            Plan::RecursiveUnion { nonrec, rec, .. } => {
                self.plan(nonrec);
                self.plan(rec);
            }
            Plan::Filter { input, qual } | Plan::OneTimeFilter { input, qual } => {
                self.plan(input);
                self.exprs([qual]);
            }
            Plan::Agg { input, group_keys, aggs, .. } => {
                self.plan(input);
                self.waits |= aggs.iter().any(|a| a.def.calls.is_some());
                self.exprs(group_keys.iter().chain(aggs.iter().flat_map(|a| a.direct.iter().chain(&a.args).chain(&a.filter).chain(a.order.iter().map(|k| &k.expr)))));
            }
            Plan::Project { input, exprs } => {
                self.plan(input);
                self.exprs(exprs);
            }
            Plan::WindowAgg { input, windows, funcs, .. } => {
                self.plan(input);
                for w in windows {
                    self.exprs(w.partition.iter().chain(&w.run).chain(w.order.iter().map(|k| &k.expr)));
                    for b in [&w.frame.start, &w.frame.end] {
                        if let FrameBoundSpec::Preceding(e) | FrameBoundSpec::Following(e) = b {
                            self.exprs([e]);
                        }
                    }
                }
                self.waits |= funcs.iter().any(|f| matches!(&f.kind, WinKind::Agg(a) if a.def.calls.is_some()));
                self.exprs(funcs.iter().flat_map(|f| f.args.iter().chain(&f.filter)));
            }
            Plan::Unique { input, .. } | Plan::DistinctOn { input, .. } | Plan::Trim { input, .. } => self.plan(input),
            Plan::Sort { input, keys, .. } => {
                self.plan(input);
                self.exprs(keys.iter().map(|k| &k.expr));
            }
            Plan::Limit { input, limit, offset } => {
                self.plan(input);
                self.exprs(limit.iter().chain(offset));
            }
            Plan::LockRows { .. } => self.waits = true,
        }
    }
}
