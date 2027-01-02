//! INSERT ... ON CONFLICT: transformOnConflictClause() and
//! transformOnConflictArbiter() of the parser, infer_arbiter_indexes() of
//! plancat.c, and the conflict handling of ExecInsert(),
//! ExecOnConflictUpdate() and ExecOnConflictSelect() in nodeModifyTable.c.
//!
//! PostgreSQL inserts row by row, and its expressions see the database as
//! it was before the statement. Here the statement first decides what to
//! do with each row, remembering the keys it will have written, and then
//! writes: nothing evaluated along the way can see its changes.
//!
//! Portions Copyright (c) 1996-2026, PostgreSQL Global Development Group
//! Portions Copyright (c) 1994, Regents of the University of California

use crate::analyze::{Binder, SessionInfo, errpos};
use crate::ast::*;
use crate::catalog::{EXPR, Catalog, Index, Row, Table, UniqueConstraint};
use crate::engine::{KeyVec, TxnRows, eval_default, no_column};
use crate::error::{PgError, PgResult, code};
use crate::exec::{ExecCtx, eval};
use crate::pg_err;
use crate::plan::BExpr;
use crate::rewrite::{Target, TargetRel};
use crate::storage::codec::KeyRange;
use crate::storage::{RowLock, Storage, Txn, serialization_failure};
use crate::types::{DataType, Datum};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

/// What a SET item assigns
#[derive(Clone)]
pub(crate) enum SetTo {
    Default,
    Expr(BExpr),
}

/// The assignments of a set_clause_list, by column of `rel`, bound in the
/// current scope
pub(crate) fn bind_set(b: &mut Binder, rel: &TargetRel, u: &UpdateStmt) -> PgResult<Vec<(usize, SetTo)>> {
    b.modifies(crate::acl::UPDATE, u.assignments.iter().filter_map(|a| rel.column_index(&a.0)).map(|c| rel.column(c).0));
    b.set_expr_kind("UPDATE");
    for (n, exists) in &u.multi {
        if let (BExpr::SubLink { plan, .. }, _) = b.bind_scalar(exists)?
            && plan.columns.len() != *n
        {
            return Err(errpos(PgError::new(code::SYNTAX_ERROR, "number of columns does not match number of values"), exists.location()));
        }
    }
    let mut assigns: Vec<(usize, SetTo)> = Vec::new();
    let mut subscripted = Vec::new();
    for (k, (c, e)) in u.assignments.iter().enumerate() {
        let subs = &u.subscripts[k];
        let ci = rel.column_index(c).ok_or_else(|| errpos(no_column(c, rel.name()), u.target_locs[k].get()))?;
        let (_, want) = rel.column(ci);
        if !subs.is_empty() {
            // several elements of one column may be assigned: each
            // assignment applies to the result of the one before
            let at = assigns.iter().position(|(x, _)| *x == ci);
            if at.is_none() || subscripted.contains(&ci) {
                let prev = at.and_then(|i| match assigns.remove(i).1 {
                    SetTo::Expr(e) => Some(e),
                    SetTo::Default => None,
                });
                assigns.push((ci, SetTo::Expr(b.bind_subscript_assign(ci, c, want, subs, e, prev)?)));
                subscripted.push(ci);
                continue;
            }
        }
        if assigns.iter().any(|(x, _)| *x == ci) {
            return pg_err!(code::SYNTAX_ERROR, "multiple assignments to same column \"{c}\"");
        }
        if matches!(e, Expr::Default) {
            // a view's own default, which may be missing (NULL)
            assigns.push((ci, match rel {
                TargetRel::Table(_) => SetTo::Default,
                TargetRel::View(v) => SetTo::Expr(crate::rewrite::view_default(b.catalog, b.session, v, ci)?.unwrap_or(BExpr::Const(Datum::Null))),
            }));
            continue;
        }
        let (x, ty) = b.bind_scalar(e)?;
        assigns.push((ci, SetTo::Expr(b.coerce_assign(x, &ty, c, want).map_err(|er| crate::analyze::assign_errpos(er, e))?)));
    }
    Ok(assigns)
}

/// rewriteTargetListIU() for UPDATE: GENERATED ALWAYS identity columns
/// only take DEFAULT. The columns are the table's
pub(crate) fn check_identity(t: &Table, sets: &[(usize, SetTo)]) -> PgResult<()> {
    for (c, to) in sets {
        let col = &t.columns[*c];
        if col.identity == Some('a') && !matches!(to, SetTo::Default) {
            return Err(PgError::new(code::GENERATED_ALWAYS, format!("column \"{}\" can only be updated to DEFAULT", col.name))
                .with_detail(format!("Column \"{}\" is an identity column defined as GENERATED ALWAYS.", col.name)));
        }
        if col.generated.is_some() && !matches!(to, SetTo::Default) {
            return Err(PgError::new(code::GENERATED_ALWAYS, format!("column \"{}\" can only be updated to DEFAULT", col.name)).with_detail(crate::generated::detail(&col.name)));
        }
    }
    Ok(())
}

/// An InferenceElem: with the operator class (Some(None): the default one)
/// and the collation, where given (after it, the one that the expression has)
struct Elem {
    expr: BExpr,
    opclass: Option<Option<String>>,
    collation: Option<(u32, u32)>,
}

/// The clause after parse analysis, over the target's row and the one of
/// `excluded`
pub(crate) struct Analyzed {
    /// the elements of the inference clause
    elems: Option<Vec<Elem>>,
    /// its WHERE clause
    pred: Option<BExpr>,
    sets: Vec<(usize, SetTo)>,
    qual: Option<BExpr>,
}

/// transformOnConflictClause(). The target's scope is the innermost one
pub(crate) fn analyze(b: &mut Binder, rel: &TargetRel, c: &OnConflict, returning: bool) -> PgResult<Analyzed> {
    let at = |code, m: String| errpos(PgError::new(code, m), c.loc.get());
    if c.action == ConflictAction::Select && !returning {
        return Err(at(code::SYNTAX_ERROR, "ON CONFLICT DO SELECT requires a RETURNING clause".into()));
    }
    // transformOnConflictArbiter()
    if c.action != ConflictAction::Nothing && c.infer.is_none() {
        let what = if c.action == ConflictAction::Update { "UPDATE" } else { "SELECT" };
        return Err(at(code::SYNTAX_ERROR, format!("ON CONFLICT DO {what} requires inference specification or constraint name"))
            .with_hint("For example, ON CONFLICT (column_name)."));
    }
    if c.action != ConflictAction::Nothing {
        b.mention_excluded();
    }
    let (mut elems, mut pred) = (None, None);
    if let Some(n) = c.infer.as_ref().and_then(|i| i.constraint.as_ref())
        && let TargetRel::Table(t) = rel
    {
        // the columns of the constraint are read
        let cols = t.unique.iter().find(|u| u.name == *n).map(|u| u.columns.clone()).unwrap_or_default();
        b.reads(cols.iter().map(|&c| rel.column(c).0));
    }
    if let Some(infer) = &c.infer {
        if infer.constraint.is_none() {
            // resolve_unique_index_expr()
            let mut out = Vec::new();
            for e in &infer.elems {
                for (given, what) in [(e.ordering, "ASC/DESC"), (e.nulls, "NULLS FIRST/LAST")] {
                    if given {
                        return Err(errpos(PgError::new("42P10", format!("{what} is not allowed in ON CONFLICT clause")), e.loc.get()));
                    }
                }
                if let Some(loc) = crate::ri::first_sublink(&e.expr) {
                    return Err(errpos(PgError::new(code::FEATURE_NOT_SUPPORTED, "cannot use subquery in index expression"), loc));
                }
                b.set_expr_kind("index expressions");
                let (x, ty) = b.bind_scalar(&e.expr)?;
                let natural = crate::collate::last().of(&ty);
                let opclass = e.opclass.as_ref().map(|o| crate::syscat::check_opclass(o, &ty).map_err(|er| errpos(er, None))).transpose()?;
                out.push(Elem { expr: x, opclass, collation: e.collation.as_ref().map(|c| Ok::<_, PgError>((crate::collate::existing(c)?, natural))).transpose()? });
            }
            elems = Some(out);
        }
        if let Some(w) = &infer.where_clause {
            if let Some(loc) = crate::ri::first_sublink(w) {
                return Err(errpos(PgError::new(code::FEATURE_NOT_SUPPORTED, "cannot use subquery in index predicate"), loc));
            }
            b.set_expr_kind("index predicates");
            // (no type is asked for: one that is not boolean implies nothing)
            pred = Some(b.bind_scalar(w)?.0);
        }
    }
    let (mut sets, mut qual) = (Vec::new(), None);
    if c.action != ConflictAction::Nothing {
        b.push_excluded();
        // (DO SELECT changes nothing)
        if c.action == ConflictAction::Update || c.lock.is_some() {
            sets = bind_set(b, rel, &c.update)?;
        }
        if let Some(w) = &c.update.where_clause {
            b.set_expr_kind("WHERE");
            qual = Some(b.bind_bool(w, "WHERE")?);
        }
        b.pop_excluded();
    }
    Ok(Analyzed { elems, pred, sets, qual })
}

/// A unique index that decides what is a conflict
pub(crate) enum Arbiter<'t> {
    /// the table's own tree
    Primary(&'t UniqueConstraint),
    Index(&'t Index, Arc<crate::indexing::Rule>),
    /// a constraint of a catalog written before there were indexes
    Legacy(&'t UniqueConstraint),
}

impl Arbiter<'_> {
    pub(crate) fn name(&self) -> &str {
        match self {
            Arbiter::Primary(u) | Arbiter::Legacy(u) => &u.name,
            Arbiter::Index(i, _) => &i.name,
        }
    }
    /// The rest of an exclusion constraint's index
    fn excludes(&self) -> Option<&crate::catalog::IndexMore> {
        let more = match self {
            Arbiter::Primary(u) | Arbiter::Legacy(u) => u.more.as_deref(),
            Arbiter::Index(i, _) => i.more.as_deref(),
        };
        more.filter(|m| m.excludes())
    }

    fn columns(&self) -> &[usize] {
        match self {
            Arbiter::Primary(u) | Arbiter::Legacy(u) => &u.columns,
            Arbiter::Index(i, _) => &i.columns,
        }
    }
    /// The key of a row, unless it is not in the index or has a null, which
    /// is never a conflict
    fn key(&self, r: &Row, ctx: &ExecCtx) -> PgResult<Option<Vec<Datum>>> {
        let k: Vec<Datum> = match self {
            Arbiter::Index(i, rule) if !i.plain() => match rule.values(r, ctx)? {
                Some(k) => k,
                None => return Ok(None),
            },
            _ => self.columns().iter().map(|&c| r[c].clone()).collect(),
        };
        let may = match self {
            Arbiter::Index(i, _) => i.may_repeat(&k),
            _ => !k.iter().any(Datum::is_null),
        };
        Ok(may.then_some(k))
    }

    /// infer_arbiter_indexes(): is it the index that the clause means?
    fn inferred(&self, given: &[Elem], pred: &[&BExpr]) -> bool {
        // (only the name can mean an exclusion constraint)
        if self.excludes().is_some() {
            return false;
        }
        let elems: Vec<&BExpr> = given.iter().map(|e| &e.expr).collect();
        let columns: BTreeSet<usize> = elems.iter().filter_map(|e| if let BExpr::Column(c) = e { Some(*c) } else { None }).collect();
        if columns != self.columns().iter().copied().filter(|c| *c != EXPR).collect() {
            return false;
        }
        // infer_collation_opclass_match(): some column of the index has them
        let more = if let Arbiter::Index(i, _) = self { i.more.as_deref() } else { None };
        let keys: Vec<BExpr> = match self {
            Arbiter::Index(_, rule) => rule.keys.clone(),
            _ => self.columns().iter().map(|c| BExpr::Column(*c)).collect(),
        };
        let family = |c: Option<&str>| {
            c.and_then(|c| match crate::opclasscmds::referenced(c) {
                Some(oid) => crate::opclasscmds::class(oid).map(|c| c.family).filter(|f| *f >= crate::pgcat::FIRST_NORMAL_OID),
                None => c.ends_with("_pattern_ops").then_some((c == "bpchar_pattern_ops") as u32),
            })
        };
        let fits = |e: &Elem| {
            keys.iter().enumerate().any(|(k, key)| {
                let o = more.and_then(|m| m.options.get(k)).cloned().unwrap_or_default();
                *key == e.expr
                    && e.opclass.as_ref().is_none_or(|c| family(c.as_deref()) == family(o.opclass.as_deref()))
                    && e.collation.is_none_or(|(c, natural)| c == o.collation.as_deref().map_or(natural, crate::collate::oid_of))
            })
        };
        if !given.iter().filter(|e| e.opclass.is_some() || e.collation.is_some()).all(fits) {
            return false;
        }
        let mut exprs = elems.iter().filter(|e| !matches!(e, BExpr::Column(_)));
        match self {
            Arbiter::Index(_, rule) => {
                let own: Vec<&BExpr> = rule.keys.iter().filter(|e| !matches!(e, BExpr::Column(_))).collect();
                exprs.clone().all(|e| own.contains(e)) && own.iter().all(|k| elems.contains(k)) && crate::predtest::implied_by(&rule.implied, pred)
            }
            _ => exprs.next().is_none(),
        }
    }
}

/// The unique indexes of a table
fn unique_indexes<'t>(cat: &Catalog, t: &'t Table) -> PgResult<Vec<Arbiter<'t>>> {
    let index = |i: &'t Index| Ok(Arbiter::Index(i, cat.index_rules.get(cat, t, i)?));
    let mut out: Vec<Arbiter> = t
        .unique
        .iter()
        .map(|u| match t.constraint_index(u) {
            _ if u.primary => Ok(Arbiter::Primary(u)),
            Some(i) => index(i),
            None => Ok(Arbiter::Legacy(u)),
        })
        .collect::<PgResult<_>>()?;
    out.sort_by_key(|a| !matches!(a, Arbiter::Primary(_)));
    for i in t.indexes.iter().filter(|i| i.unique && !i.constraint) {
        out.push(index(i)?);
    }
    Ok(out)
}

/// The clause over the rows of the table
pub(crate) struct Conflict<'t> {
    pub action: ConflictAction,
    /// DO SELECT FOR ...
    lock: Option<LockStrength>,
    /// has the clause a target; without one, every unique index arbitrates
    pub named: bool,
    pub arbiters: Vec<Arbiter<'t>>,
    sets: Vec<(usize, SetTo)>,
    pub qual: Option<BExpr>,
}

/// infer_arbiter_indexes(), and the clause's expressions on the table.
/// `column` gives the table's column for one of `rel` that is assigned
pub(crate) fn plan<'t>(cat: &Catalog, rel: &TargetRel, target: &Target<'t>, c: &OnConflict, a: Analyzed, column: impl Fn(usize) -> usize) -> PgResult<Conflict<'t>> {
    let t = target.table;
    let mut arbiters = unique_indexes(cat, t)?;
    let infer = c.infer.as_ref();
    if let Some(name) = infer.and_then(|i| i.constraint.as_ref()) {
        // get_relation_constraint_attnos(), on the relation named
        let own = matches!(rel, TargetRel::Table(_));
        let known = own && (t.unique.iter().any(|u| &u.name == name) || t.checks.iter().any(|k| &k.name == name) || t.fkeys.iter().any(|k| &k.name == name) || t.columns.iter().any(|c| c.not_null && &crate::syscat::not_null_name(t, c) == name));
        if !known {
            return pg_err!(code::UNDEFINED_OBJECT, "constraint \"{name}\" for table \"{}\" does not exist", rel.name());
        }
        arbiters.retain(|x| x.name() == name && !matches!(x, Arbiter::Index(i, _) if !i.constraint));
        if arbiters.is_empty() {
            return pg_err!(code::WRONG_OBJECT_TYPE, "constraint in ON CONFLICT clause has no associated index");
        }
        if c.action != ConflictAction::Nothing && arbiters.iter().any(|a| a.excludes().is_some()) {
            return pg_err!(code::WRONG_OBJECT_TYPE, "ON CONFLICT DO {} not supported with exclusion constraints", if c.action == ConflictAction::Update { "UPDATE" } else { "SELECT" });
        }
    } else if let Some(elems) = a.elems {
        let elems: Vec<Elem> = elems.into_iter().map(|e| Elem { expr: target.on_table(e.expr), ..e }).collect();
        let pred = a.pred.map(|p| crate::optimizer::scan_qual(target.on_table(p), cat, &Default::default()));
        let pred = pred.as_ref().map_or(vec![], crate::optimizer::conjuncts);
        arbiters.retain(|x| x.inferred(&elems, &pred));
        if arbiters.is_empty() {
            return pg_err!("42P10", "there is no unique or exclusion constraint matching the ON CONFLICT specification");
        }
    }
    let sets: Vec<(usize, SetTo)> = a
        .sets
        .into_iter()
        .map(|(ci, to)| {
            (column(ci), match to {
                SetTo::Expr(e) => SetTo::Expr(target.on_conflict(e)),
                d => d,
            })
        })
        .collect();
    for (i, (x, _)) in sets.iter().enumerate() {
        // two columns of a view that are the same one of the table
        if sets[..i].iter().any(|(y, _)| x == y) {
            return pg_err!(code::SYNTAX_ERROR, "multiple assignments to same column \"{}\"", t.columns[*x].name);
        }
    }
    check_identity(t, &sets)?;
    Ok(Conflict { action: c.action, lock: c.lock, named: infer.is_some(), arbiters, sets, qual: a.qual.map(|q| target.on_conflict(q)) })
}

/// What becomes of a row proposed for insertion
#[derive(Clone)]
pub(crate) enum Action {
    Insert(Row),
    Update { key: Vec<Datum>, old: Row, new: Row },
    Select(Row),
}

impl Action {
    /// the rows before and after it
    pub(crate) fn old_new(&self) -> crate::engine::OldNew<'_> {
        match self {
            Action::Insert(r) => (None, Some(r)),
            Action::Update { old, new, .. } => (Some(old), Some(new)),
            Action::Select(r) => (Some(r), Some(r)),
        }
    }

    /// the row RETURNING shows
    pub(crate) fn row(&self) -> &Row {
        match self {
            Action::Insert(r) | Action::Update { new: r, .. } | Action::Select(r) => r,
        }
    }
}

enum Hit {
    /// another part of the statement (a WITH query) has written it
    New(Row),
    /// a row that this statement writes
    Own(usize),
    Stored(Vec<Datum>, Row),
}

/// Decides, row by row; the writes come after
pub(crate) struct Decider<'a> {
    fire: Option<&'a crate::trigger::Firing<'a>>,
    pub storage: &'a Storage,
    pub cat: &'a Catalog,
    pub info: &'a SessionInfo,
    pub params: &'a [Datum],
    pub target: &'a Target<'a>,
    pub conflict: &'a Conflict<'a>,
    pub checks: &'a crate::generated::RowRules,
    pub actions: Vec<Action>,
    /// no WITH query runs before the conflict is found, only for the SET
    /// list or later: a row that one has changed stays as it is
    /// (TM_SelfModified)
    pub with_later: bool,
    /// a partition instead of the target's table: it, and where the columns
    /// of the latter are there
    part: Option<(&'a Table, Option<&'a Vec<usize>>)>,
    /// the keys the statement takes (by the action), or frees, by arbiter
    keys: BTreeMap<(usize, KeyVec), Option<usize>>,
}

impl<'a> Decider<'a> {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(storage: &'a Storage, cat: &'a Catalog, info: &'a SessionInfo, params: &'a [Datum], target: &'a Target<'a>, conflict: &'a Conflict<'a>, checks: &'a crate::generated::RowRules, fire: Option<&'a crate::trigger::Firing<'a>>) -> Self {
        Decider { fire, storage, cat, info, params, target, conflict, checks, actions: vec![], with_later: false, part: None, keys: BTreeMap::new() }
    }

    /// For the rows of a partition
    pub(crate) fn on(self, t: &'a Table, map: Option<&'a Vec<usize>>) -> Self {
        Decider { part: Some((t, map)), ..self }
    }

    fn table(&self) -> &'a Table {
        self.part.map_or(self.target.table, |p| p.0)
    }

    /// The row as one of the target's table
    fn seen(&self, r: &Row) -> Row {
        match self.part {
            Some((_, Some(m))) => m.iter().map(|&i| r[i].clone()).collect(),
            _ => r.clone(),
        }
    }

    /// ExecCheckIndexConstraints(): the first row in the way
    fn find(&self, txn: &Txn, row: &Row) -> PgResult<Option<Hit>> {
        let src = TxnRows::new(self.storage, txn, self.cat);
        let ctx = ExecCtx::new(self.cat, &src, &[], self.info);
        for (n, a) in self.conflict.arbiters.iter().enumerate() {
            let t = self.table();
            if t.unique.iter().any(|u| u.deferrable && u.name == a.name()) {
                return Err(PgError::new("55000", "ON CONFLICT does not support deferrable unique constraints/exclusion constraints as arbiters").with_constraint(&t.name, a.name()));
            }
            if let Some(m) = a.excludes() {
                // (an empty period is an error first)
                let vals: Vec<Datum> = a.columns().iter().filter(|c| **c != EXPR).map(|&c| row[c].clone()).collect();
                crate::exclusion::not_empty(t, a.columns(), Some(m), &vals)?;
                let Some(range) = a.key(row, &ctx)?.and_then(|k| crate::exclusion::conflicts(m, &k)) else { continue };
                let own = self.keys.iter().filter(|(k, i)| k.0 == n && i.is_some()).find(|(k, _)| crate::gist::matches(&k.1.0, &range.search));
                if let Some((_, Some(i))) = own {
                    return Ok(Some(Hit::Own(*i)));
                }
                if let Some(hit) = excluded(self.storage, txn, t, a, &range)? {
                    return Ok(Some(hit));
                }
                continue;
            }
            let Some(key) = a.key(row, &ctx)? else { continue };
            match self.keys.get(&(n, KeyVec(key.clone()))) {
                Some(Some(i)) => return Ok(Some(Hit::Own(*i))),
                Some(None) => continue,
                None => {}
            }
            if let Some(hit) = stored(self.storage, txn, self.table(), a, key, &ctx)? {
                return Ok(Some(hit));
            }
        }
        Ok(None)
    }

    fn take_keys(&mut self, old: Option<&Row>, new: &Row, ctx: &ExecCtx) -> PgResult<()> {
        let i = self.actions.len();
        for (n, a) in self.conflict.arbiters.iter().enumerate() {
            if let Some(k) = old.map(|r| a.key(r, ctx)).transpose()?.flatten() {
                self.keys.insert((n, KeyVec(k)), None);
            }
            if let Some(k) = a.key(new, ctx)? {
                self.keys.insert((n, KeyVec(k)), Some(i));
            }
        }
        Ok(())
    }

    /// ExecOnConflictLockRow(), for a row that DO UPDATE does not change
    /// (writing locks the others)
    fn lock_existing(&self, txn: &Txn, key: &Vec<Datum>) -> PgResult<()> {
        let t = self.table();
        let keys = t.key_columns();
        // ExecUpdateLockMode()
        let strength = if self.conflict.sets.iter().any(|(c, _)| keys.contains(c)) { LockStrength::Update } else { LockStrength::NoKeyUpdate };
        match self.storage.lock_row(txn, t.oid, key, strength, &keys)? {
            RowLock::Done | RowLock::Own => Ok(()),
            RowLock::Busy => Err(PgError::new(crate::storage::WAIT_SQLSTATE, "row is locked by another transaction")),
            RowLock::Gone | RowLock::Changed(_) => Err(serialization_failure()),
        }
    }

    /// A row that passed its table's constraints
    pub(crate) fn row(&mut self, txn: &Txn, row: Row) -> PgResult<()> {
        let hit = self.find(txn, &row)?;
        if hit.is_some() {
            crate::observe::note(|s| s.conflicts += 1);
        }
        let c = self.conflict;
        let t = self.table();
        let src = TxnRows::new(self.storage, txn, self.cat);
        let ctx = ExecCtx::new(self.cat, &src, self.params, self.info);
        let (key, old) = match hit {
            None => {
                self.target.check_new_row(&self.seen(&row), &ctx)?;
                self.take_keys(None, &row, &ctx)?;
                self.actions.push(Action::Insert(row));
                return Ok(());
            }
            Some(_) if c.action == ConflictAction::Nothing => return Ok(()),
            Some(Hit::New(_)) if self.with_later && c.action == ConflictAction::Update => return Ok(()),
            Some(Hit::Own(_) | Hit::New(_)) if c.action == ConflictAction::Update => {
                return Err(PgError::new("21000", "ON CONFLICT DO UPDATE command cannot affect row a second time")
                    .with_hint("Ensure that no rows proposed for insertion within the same command have duplicate constrained values."));
            }
            Some(Hit::Own(_) | Hit::New(_)) if c.lock.is_some() => {
                return Err(PgError::new("21000", "ON CONFLICT DO SELECT command cannot affect row a second time")
                    .with_hint("Ensure that no rows proposed for insertion within the same command have duplicate constrained values."));
            }
            Some(Hit::Own(i)) => (vec![], self.actions[i].row().clone()),
            Some(Hit::New(r)) => (vec![], r),
            Some(Hit::Stored(k, r)) => (k, r),
        };
        // ExecOnConflictLockRow(), for DO SELECT
        if let Some(strength) = c.lock {
            match self.storage.lock_row(txn, t.oid, &key, strength, &t.key_columns())? {
                RowLock::Done | RowLock::Own => {}
                RowLock::Busy => return Err(PgError::new(crate::storage::WAIT_SQLSTATE, "row is locked by another transaction")),
                RowLock::Gone | RowLock::Changed(_) => return Err(serialization_failure()),
            }
        }
        ctx.tableoid.set(t.oid);
        self.target.check_guards(&self.seen(&old), &ctx)?;
        self.target.check_visible(&self.seen(&old), &ctx)?;
        // the existing row, then excluded's
        let mut both = self.seen(&old);
        both.extend(self.seen(&row));
        if let Some(q) = &c.qual
            && !crate::exec::holds(q, &both, &ctx, None)?
        {
            crate::observe::note(|s| s.filtered += 1);
            // (a row that is left as it is stays locked nevertheless)
            return if c.action == ConflictAction::Update { self.lock_existing(txn, &key) } else { Ok(()) };
        }
        if c.action == ConflictAction::Select {
            self.actions.push(Action::Select(old));
            return Ok(());
        }
        let mut new = old.clone();
        for (ci, to) in &c.sets {
            let at = self.part.and_then(|p| p.1).map_or(*ci, |m| m[*ci]);
            new[at] = match to {
                SetTo::Expr(e) => eval(e, &both, &ctx, None)?,
                SetTo::Default => eval_default(ctx.rows, self.cat, self.target.table, *ci, self.info)?,
            };
        }
        if let Some(f) = self.fire {
            match f.row(TriggerTiming::Before, crate::trigger::Op::Update, Some(&old), Some(&new))? {
                Some(r) => new = r,
                None => return self.lock_existing(txn, &key),
            }
        }
        if self.part.is_some() && !crate::partition::fits(self.cat, self.info, t, &new, &ctx)? {
            return Err(PgError::new(code::FEATURE_NOT_SUPPORTED, "invalid ON UPDATE specification").with_detail("The result tuple would appear in a different partition than the original tuple."));
        }
        self.target.complete(&self.target.conflict_policies, self.checks, t, &mut new, &|r| self.seen(r), &ctx)?;
        self.target.check_new_row(&self.seen(&new), &ctx)?;
        self.take_keys(Some(&old), &new, &ctx)?;
        self.actions.push(Action::Update { key, old, new });
        Ok(())
    }
}

/// The stored row with a key, as of the latest commit. It has to be the
/// one the snapshot shows (ExecCheckTupleVisible); a running transaction
/// that holds the key is waited for
fn stored(storage: &Storage, txn: &Txn, t: &Table, a: &Arbiter, key: Vec<Datum>, ctx: &ExecCtx) -> PgResult<Option<Hit>> {
    let same = |r: &Row| a.key(r, ctx).ok().flatten().is_some_and(|k| KeyVec(k) == KeyVec(key.clone()));
    let (tree, n) = match a {
        Arbiter::Primary(_) => (t.oid, 0),
        Arbiter::Index(i, _) => (i.oid, i.columns.len()),
        Arbiter::Legacy(_) => return Ok(storage.scan(txn, t.oid)?.into_iter().find(|(_, r)| same(r)).map(|(k, r)| Hit::Stored(k, r))),
    };
    let range = KeyRange { lo: Some((key.clone(), true)), hi: Some((key.clone(), true)), ..Default::default() };
    let Some((mut entry, holder)) = storage.scan_latest_range(txn, tree, &range)?.into_iter().next() else { return Ok(None) };
    if let Some(h) = holder {
        return Err(storage.wait_error(txn, h));
    }
    let row_key = entry.split_off(n);
    if let Some(Some(r)) = storage.hidden_change(txn, t.oid, &row_key)? {
        return Ok(Some(Hit::New(r)));
    }
    // (not as an older version either)
    if storage.newer_than_seen(txn, t.oid, &row_key)? {
        return Err(serialization_failure());
    }
    match storage.get(txn, t.oid, &row_key)? {
        Some(r) if same(&r) => Ok(Some(Hit::Stored(row_key, r))),
        _ => Err(serialization_failure()),
    }
}

/// A row that an exclusion constraint does not allow next to another
fn excluded(storage: &Storage, txn: &Txn, t: &Table, a: &Arbiter, range: &KeyRange) -> PgResult<Option<Hit>> {
    let (tree, n) = match a {
        Arbiter::Index(i, _) => (i.oid, i.columns.len()),
        _ => (t.oid, 0),
    };
    let Some((mut entry, holder)) = storage.scan_latest_range(txn, tree, range)?.into_iter().next() else { return Ok(None) };
    if let Some(h) = holder {
        return Err(storage.wait_error(txn, h));
    }
    let key = entry.split_off(n);
    match storage.get(txn, t.oid, &key)? {
        Some(r) => Ok(Some(Hit::Stored(key, r))),
        None => match storage.hidden_change(txn, t.oid, &key)? {
            Some(Some(r)) => Ok(Some(Hit::New(r))),
            _ => Err(serialization_failure()),
        },
    }
}

impl Conflict<'_> {
    /// The clause for a partition: its indexes that belong to the arbiters
    pub(crate) fn for_partition<'t>(&self, cat: &Catalog, root: &Table, t: &'t Table) -> PgResult<Conflict<'t>> {
        let mut arbiters = Vec::new();
        for a in unique_indexes(cat, t)? {
            // (a partition's own ones too, without a target)
            let there = |c: &usize| if *c == EXPR { Some(EXPR) } else { t.column_index(&root.columns[*c].name) };
            let same = self.arbiters.iter().any(|r| {
                let mut x: Vec<Option<usize>> = r.columns().iter().map(there).collect();
                let mut y: Vec<Option<usize>> = a.columns().iter().map(|c| Some(*c)).collect();
                x.sort();
                y.sort();
                let later = |t: &Table, a: &Arbiter| t.unique.iter().any(|u| u.deferrable && u.name == a.name());
                let more = |a: &Arbiter| if let Arbiter::Index(i, _) = a { i.exprs().cloned().collect() } else { vec![] };
                x == y && later(root, r) == later(t, &a) && more(r) == more(&a) && r.excludes().map(|m| m.options.iter().map(|o| o.excl).collect::<Vec<_>>()) == a.excludes().map(|m| m.options.iter().map(|o| o.excl).collect::<Vec<_>>())
            });
            if same || !self.named {
                arbiters.push(a);
            }
        }
        Ok(Conflict { action: self.action, lock: self.lock, named: self.named, arbiters, sets: self.sets.clone(), qual: self.qual.clone() })
    }

    /// Is the index with this name one of the arbiters? A row that shows up
    /// there between the decision and the write is not a duplicate key, but
    /// a reason to decide again
    pub(crate) fn arbitrates(&self, name: &str) -> bool {
        self.arbiters.iter().any(|a| a.name() == name)
    }

    /// An error of writing to an arbiter: the statement runs again, or the
    /// transaction's snapshot is too old
    pub(crate) fn late(&self, e: PgError, index: &str) -> PgError {
        if (e.sqlstate == code::UNIQUE_VIOLATION || e.sqlstate == crate::exclusion::EXCLUSION_VIOLATION) && self.arbitrates(index) { serialization_failure() } else { e }
    }

    /// The arbiters as EXPLAIN shows them: none if any index will do
    pub(crate) fn names(&self) -> Vec<String> {
        // (in the order in which they were made)
        let mut all: Vec<&Arbiter> = self.arbiters.iter().filter(|_| self.named).collect();
        all.sort_by_key(|a| if let Arbiter::Index(i, _) = a { i.oid } else { 0 });
        all.into_iter().map(|a| a.name().to_string()).collect()
    }

    pub(crate) fn resolution(&self) -> &'static str {
        match self.action {
            ConflictAction::Nothing => "NOTHING",
            ConflictAction::Update => "UPDATE",
            ConflictAction::Select => match self.lock {
                None => "SELECT",
                Some(LockStrength::KeyShare) => "SELECT FOR KEY SHARE",
                Some(LockStrength::Share) => "SELECT FOR SHARE",
                Some(LockStrength::NoKeyUpdate) => "SELECT FOR NO KEY UPDATE",
                Some(LockStrength::Update) => "SELECT FOR UPDATE",
            },
        }
    }
}

/// The columns of a table, for EXPLAIN
pub(crate) fn columns(t: &Table) -> Vec<(String, DataType)> {
    t.columns.iter().map(|c| (c.name.clone(), c.ty.clone())).collect()
}
