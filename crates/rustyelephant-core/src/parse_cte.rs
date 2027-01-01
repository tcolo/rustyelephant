//! Checks of WITH RECURSIVE before its queries are analyzed: a port of
//! makeDependencyGraph(), TopologicalSort() and checkWellFormedRecursion()
//! in src/backend/parser/parse_cte.c.
//!
//! Portions Copyright (c) 1996-2026, PostgreSQL Global Development Group
//! Portions Copyright (c) 1994, Regents of the University of California

use crate::analyze::{errpos, first_agg_location, walk_expr};
use crate::ast::*;
use crate::names;
use crate::error::{PgError, PgResult, code};

/// RecursionContext: where the walker is
#[derive(Clone, Copy, PartialEq)]
enum Context {
    Ok,
    NonRecursiveTerm,
    SubLink,
    OuterJoin,
    Intersect,
    Except,
}

impl Context {
    fn place(self) -> &'static str {
        match self {
            Context::Ok => "",
            Context::NonRecursiveTerm => "its non-recursive term",
            Context::SubLink => "a subquery",
            Context::OuterJoin => "an outer join",
            Context::Intersect => "INTERSECT",
            Context::Except => "EXCEPT",
        }
    }
}

type OnRef<'a> = dyn FnMut(&str, Loc, Context) -> PgResult<()> + 'a;

/// Calls `on_ref` for each table name that no WITH clause inside the
/// walked query captures.
struct Walker<'a> {
    context: Context,
    /// names of the WITH clauses inside the query, innermost last
    inner: Vec<String>,
    /// the query whose direct use together with an aggregate is an error
    recursive: Option<&'a str>,
    on_ref: &'a mut OnRef<'a>,
}

impl Walker<'_> {
    /// Walk something in another context.
    fn within(&mut self, c: Context, f: impl FnOnce(&mut Self) -> PgResult<()>) -> PgResult<()> {
        let saved = std::mem::replace(&mut self.context, c);
        let r = f(self);
        self.context = saved;
        r
    }

    fn select(&mut self, s: &SelectStmt) -> PgResult<()> {
        crate::stack::check_stack_depth()?;
        let n = self.inner.len();
        self.with(&s.with)?;
        let r = self.select_body(s);
        self.inner.truncate(n);
        r
    }

    /// The queries of a WITH clause; their names stay in `inner`
    fn with(&mut self, w: &Option<WithClause>) -> PgResult<()> {
        let Some(w) = w else { return Ok(()) };
        if w.recursive {
            // every name is visible to every query of the list
            self.inner.extend(w.ctes.iter().map(|c| c.name.clone()));
            w.ctes.iter().try_for_each(|c| self.cte(c))
        } else {
            // names are visible to the queries after them
            for c in &w.ctes {
                self.cte(c)?;
                self.inner.push(c.name.clone());
            }
            Ok(())
        }
    }

    fn cte(&mut self, c: &Cte) -> PgResult<()> {
        match &c.dml {
            Some(s) => self.statement(s),
            None => self.select(&c.query),
        }
    }

    /// A query, or INSERT, UPDATE, DELETE or MERGE
    fn statement(&mut self, s: &Statement) -> PgResult<()> {
        if let Statement::Select(s) = s {
            return self.select(s);
        }
        crate::stack::check_stack_depth()?;
        let n = self.inner.len();
        self.with(&s.with().cloned())?;
        let r = match s {
            Statement::Insert(i) => {
                match &i.source {
                    InsertSource::Values(rows) => rows.iter().flatten().try_for_each(|e| self.expr(e))?,
                    InsertSource::Select(q) => self.select(q)?,
                    InsertSource::DefaultValues => {}
                }
                if let Some(c) = &i.on_conflict {
                    self.update(&c.update)?;
                }
                self.targets(&i.returning)
            }
            Statement::Update(u) => self.update(u),
            Statement::Merge(m) => {
                self.from(&m.source)?;
                self.expr(&m.on)?;
                for w in &m.when {
                    w.condition.iter().try_for_each(|e| self.expr(e))?;
                    match &w.action {
                        MergeAction::Insert(InsertStmt { source: InsertSource::Values(rows), .. }) => rows.iter().flatten().try_for_each(|e| self.expr(e))?,
                        MergeAction::Update(u) => self.update(u)?,
                        _ => {}
                    }
                }
                self.targets(&m.returning)
            }
            Statement::Delete(d) => {
                d.using.iter().try_for_each(|f| self.from(f))?;
                d.where_clause.iter().try_for_each(|e| self.expr(e))?;
                self.targets(&d.returning)
            }
            _ => Ok(()),
        };
        self.inner.truncate(n);
        r
    }

    fn update(&mut self, u: &UpdateStmt) -> PgResult<()> {
        u.from.iter().try_for_each(|f| self.from(f))?;
        let set = u.assignments.iter().map(|(_, e)| e);
        set.chain(u.subscripts.iter().flatten()).chain(&u.where_clause).try_for_each(|e| self.expr(e))?;
        self.targets(&u.returning)
    }

    fn targets(&mut self, t: &[SelectItem]) -> PgResult<()> {
        t.iter().try_for_each(|t| match t {
            SelectItem::Expr { expr, .. } => self.expr(expr),
            SelectItem::Star(..) => Ok(()),
        })
    }

    /// checkWellFormedSelectStmt()
    fn select_body(&mut self, s: &SelectStmt) -> PgResult<()> {
        let outer = self.context;
        let (mut larg, mut rarg) = (outer, outer);
        if outer == Context::Ok {
            match &s.set_op {
                Some((SetOp::Intersect, true, _)) => (larg, rarg) = (Context::Intersect, Context::Intersect),
                Some((SetOp::Except, all, _)) => {
                    rarg = Context::Except;
                    if *all {
                        larg = Context::Except;
                    }
                }
                _ => {}
            }
        }
        self.within(larg, |w| w.arm(s))?;
        if let Some((_, _, r)) = &s.set_op {
            self.within(rarg, |w| w.select(r))?;
        }
        s.order_by.iter().map(|o| &o.expr).chain(&s.offset).chain(&s.limit).try_for_each(|e| self.expr(e))
    }

    /// The SELECT itself, or the left operand of its set operation
    fn arm(&mut self, s: &SelectStmt) -> PgResult<()> {
        self.targets(&s.targets)?;
        s.from.iter().try_for_each(|f| self.from(f))?;
        s.where_clause.iter().chain(&s.group_by).chain(&s.having).chain(s.values.iter().flatten()).try_for_each(|e| self.expr(e))?;
        // parseCheckAggregates()
        if let Some(name) = self.recursive
            && self.context == Context::Ok
            && !self.inner.iter().any(|i| i == name)
            && s.from.iter().any(|f| reads(f, name))
        {
            let targets = s.targets.iter().filter_map(|t| match t {
                SelectItem::Expr { expr, .. } => Some(expr),
                SelectItem::Star(..) => None,
            });
            if let Some(at) = targets.chain(&s.having).find_map(first_agg_location) {
                let e = PgError::new(code::INVALID_RECURSION, "aggregate functions are not allowed in a recursive query's recursive term");
                return Err(errpos(e, Some(at)));
            }
        }
        Ok(())
    }

    fn from(&mut self, f: &FromItem) -> PgResult<()> {
        match f {
            FromItem::Table { name, loc, .. } => {
                if self.inner.iter().any(|i| i == name) { Ok(()) } else { (self.on_ref)(name, *loc, self.context) }
            }
            FromItem::Subquery { query, .. } => self.select(query),
            FromItem::Function { args, more, .. } => args.iter().chain(more.iter().flat_map(|f| &f.args)).try_for_each(|a| self.expr(a)),
            FromItem::JsonTable(t) => {
                let mut all = Vec::new();
                t.for_each_expr(&mut |e| all.push(e));
                all.into_iter().try_for_each(|a| self.expr(a))
            }
            FromItem::Join { kind, left, right, on, .. } => {
                let nullable = if self.context == Context::Ok { Context::OuterJoin } else { self.context };
                let (l, r) = match kind {
                    JoinKind::Inner | JoinKind::Cross => (self.context, self.context),
                    JoinKind::Left => (self.context, nullable),
                    JoinKind::Right => (nullable, self.context),
                    JoinKind::Full => (nullable, nullable),
                };
                self.within(l, |w| w.from(left))?;
                self.within(r, |w| w.from(right))?;
                on.iter().try_for_each(|e| self.expr(e))
            }
        }
    }

    fn expr(&mut self, e: &Expr) -> PgResult<()> {
        let mut subqueries = Vec::new();
        walk_expr(e, &mut |x| match x {
            Expr::Exists { query, .. }
            | Expr::ScalarSubquery(query, _)
            | Expr::ArraySubquery(query, _)
            | Expr::InSubquery { query, .. }
            | Expr::AnyAllSubquery { query, .. } => subqueries.push(query.clone()),
            _ => {}
        });
        subqueries.iter().try_for_each(|q| self.within(Context::SubLink, |w| w.select(q)))
    }
}

/// Is `name` in this FROM item, not counting subqueries?
fn reads(f: &FromItem, name: &str) -> bool {
    match f {
        FromItem::Table { name: n, .. } => n == name,
        FromItem::Join { left, right, .. } => reads(left, name) || reads(right, name),
        _ => false,
    }
}

/// The unqualified table names a statement reads that are not its own
/// WITH queries
fn references(walk: impl FnOnce(&mut Walker) -> PgResult<()>) -> Vec<String> {
    let mut out = Vec::new();
    let mut on_ref = |n: &str, _: Loc, _: Context| {
        out.push(n.to_string());
        Ok(())
    };
    // the only error is a too deep statement, which analysis reports
    let _ = walk(&mut Walker { context: Context::Ok, inner: vec![], recursive: None, on_ref: &mut on_ref });
    out
}

/// What a WITH query reads
pub fn cte_references(c: &Cte) -> Vec<String> {
    references(|w| w.cte(c))
}

/// What a statement reads, its WITH queries aside; their names are among it
pub fn body_references(s: &Statement) -> Vec<String> {
    let mut s = s.clone();
    if let Some(w) = s.with_mut() {
        *w = None;
    }
    references(|w| w.statement(&s))
}

/// The same with its WITH queries, whose names are not
pub fn statement_references(s: &Statement) -> Vec<String> {
    references(|w| w.statement(s)).into_iter().map(|n| names::settle(&n).to_string()).collect()
}

/// Does the query read `name`, unless captured by a WITH inside it?
pub fn is_self_reference(s: &SelectStmt, name: &str) -> bool {
    references(|w| w.select(s)).iter().any(|n| n == name)
}

/// Check the queries of a WITH RECURSIVE clause.
pub fn check_recursion(w: &WithClause) -> PgResult<()> {
    let (order, refs) = sorted(w)?;
    order.into_iter().filter(|&k| refs[k].contains(&w.ctes[k].name)).try_for_each(|k| check_well_formed(&w.ctes[k]))
}

/// TopologicalSort(): each query of WITH RECURSIVE after those it depends
/// on; and what each refers to
pub fn sorted(w: &WithClause) -> PgResult<(Vec<usize>, Vec<Vec<String>>)> {
    let refs: Vec<Vec<String>> = w.ctes.iter().map(cte_references).collect();
    let mut order: Vec<usize> = (0..w.ctes.len()).collect();
    for i in 0..order.len() {
        let waits = |k: usize| order[i..].iter().any(|&d| d != k && refs[k].contains(&w.ctes[d].name));
        match (i..order.len()).find(|&j| !waits(order[j])) {
            Some(j) => order.swap(i, j),
            None => {
                let e = PgError::new(code::FEATURE_NOT_SUPPORTED, "mutual recursion between WITH items is not implemented");
                return Err(errpos(e, w.ctes[order[i]].loc.get()));
            }
        }
    }
    Ok((order, refs))
}

/// checkWellFormedRecursion(), for one self-referencing query
fn check_well_formed(cte: &Cte) -> PgResult<()> {
    let (name, q) = (cte.name.as_str(), &*cte.query);
    if cte.dml.is_some() {
        let e = PgError::new(code::INVALID_RECURSION, format!("recursive query \"{name}\" must not contain data-modifying statements"));
        return Err(errpos(e, cte.loc.get()));
    }
    let Some((SetOp::Union, _, rarg)) = &q.set_op else {
        let e = PgError::new(code::INVALID_RECURSION, format!("recursive query \"{name}\" does not have the form non-recursive-term UNION [ALL] recursive-term"));
        return Err(errpos(e, cte.loc.get()));
    };
    let mut count = 0;
    let mut on_ref = |n: &str, loc: Loc, context: Context| {
        if n != name {
            return Ok(());
        }
        count += 1;
        let what = match context {
            Context::Ok if count == 1 => return Ok(()),
            Context::Ok => "more than once".to_string(),
            c => format!("within {}", c.place()),
        };
        Err(errpos(PgError::new(code::INVALID_RECURSION, format!("recursive reference to query \"{name}\" must not appear {what}")), loc.get()))
    };
    let mut w = Walker { context: Context::SubLink, inner: vec![], recursive: Some(name), on_ref: &mut on_ref };
    if let Some(with) = &q.with {
        with.ctes.iter().try_for_each(|c| w.cte(c))?;
    }
    for (what, e) in [("ORDER BY", q.order_by.first().map(|o| &o.expr)), ("OFFSET", q.offset.as_ref()), ("LIMIT", q.limit.as_ref())] {
        if let Some(e) = e {
            return Err(errpos(PgError::new(code::FEATURE_NOT_SUPPORTED, format!("{what} in a recursive query is not implemented")), e.location()));
        }
    }
    if !q.locking.is_empty() {
        return Err(PgError::new(code::FEATURE_NOT_SUPPORTED, "FOR UPDATE/SHARE in a recursive query is not implemented"));
    }
    w.within(Context::NonRecursiveTerm, |w| w.arm(q))?;
    w.within(Context::Ok, |w| w.select(rarg))
}
