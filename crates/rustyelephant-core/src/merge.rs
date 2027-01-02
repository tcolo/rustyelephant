//! MERGE: transformMergeStmt() of parse_merge.c, transform_MERGE_to_join()
//! of prepjointree.c, and ExecMerge() of nodeModifyTable.c.
//!
//! PostgreSQL acts on each row of the join in turn; nothing evaluated along
//! the way sees these changes. Here the statement first decides what to do
//! with each row, and then deletes, updates and inserts, so that only the
//! result as a whole has to be unique.
//!
//! Portions Copyright (c) 1996-2026, PostgreSQL Global Development Group
//! Portions Copyright (c) 1994, Regents of the University of California

use crate::analyze::{Binder, SessionInfo, assign_errpos, errpos};
use crate::ast::*;
use crate::catalog::{Catalog, Row, Table};
use crate::conflict::{SetTo, bind_set, check_identity};
use crate::engine::{self, ExecResult, KeyVec, TxnRows, eval_default};
use crate::error::{PgError, PgResult, code};
use crate::exec::{ExecCtx, eval, exec_query};
use crate::optimizer::{self, Settings};
use crate::pg_err;
use crate::plan::{BExpr, JoinType, OutputColumn, Plan, Query};
use crate::rewrite::{Access, Command, InsertItem, Target, TargetRel, resolve};
use crate::ri::Event;
use crate::trigger::{Firing, Op};
use crate::storage::{Storage, Txn};
use crate::types::{DataType, Datum};
use std::collections::BTreeSet;

/// The statement after parse analysis, over the target's row and the
/// source's
pub(crate) struct Analyzed<'c> {
    rel: TargetRel<'c>,
    source: Plan,
    /// how many columns that has
    width: usize,
    on: BExpr,
    returning: Option<(Vec<BExpr>, Vec<OutputColumn>)>,
    when: Vec<(Option<BExpr>, Bound)>,
}

impl Analyzed<'_> {
    pub(crate) fn columns(self) -> Option<Vec<OutputColumn>> {
        self.returning.map(|r| r.1)
    }
}

/// An action, by columns of the named relation
enum Bound {
    /// the columns, and their values (None: DEFAULT)
    Insert(Vec<usize>, Vec<Option<BExpr>>),
    Update(Vec<(usize, SetTo)>),
    Delete,
    Nothing,
}

/// transformMergeStmt(); the WITH clause is known to the binder
pub(crate) fn analyze<'c>(b: &mut Binder, cat: &'c Catalog, m: &MergeStmt) -> PgResult<Analyzed<'c>> {
    let mut terminal = Vec::new();
    for w in &m.when {
        if terminal.contains(&w.kind) {
            return pg_err!(code::SYNTAX_ERROR, "unreachable WHEN clause specified after unconditional WHEN clause");
        }
        if w.condition.is_none() {
            terminal.push(w.kind);
        }
    }
    let rel = TargetRel::open(cat, &m.table).map_err(|e| errpos(e, m.table_loc.get()))?;
    if matches!(rel, TargetRel::Table(t) if t.matview.is_some()) {
        return Err(PgError::new(code::WRONG_OBJECT_TYPE, format!("cannot execute MERGE on relation \"{}\"", rel.name())).with_detail("This operation is not supported for materialized views."));
    }
    rel.push_scope(b, m.alias.as_deref());
    let mode = m.when.iter().fold(0, |p, w| {
        p | match w.action {
            MergeAction::Insert(_) => crate::acl::INSERT,
            MergeAction::Update(_) => crate::acl::UPDATE,
            MergeAction::Delete => crate::acl::DELETE,
            MergeAction::Nothing => crate::acl::SELECT,
        }
    });
    b.need_target(&rel, mode);
    let r = analyze_parts(b, rel, m);
    b.pop_scope();
    let r = r?;
    b.need_below(&rel)?;
    Ok(r)
}

fn analyze_parts<'c>(b: &mut Binder, rel: TargetRel<'c>, m: &MergeStmt) -> PgResult<Analyzed<'c>> {
    let name = m.alias.as_deref().unwrap_or(rel.name());
    let source_name = match &m.source {
        FromItem::Table { name, alias, .. } => Some(alias.as_deref().unwrap_or(crate::names::bare(name))),
        FromItem::Function { name, alias, .. } => Some(alias.as_deref().unwrap_or(crate::names::of_call(name).1)),
        FromItem::JsonTable(t) => Some(t.refname()),
        FromItem::Subquery { alias, .. } => Some(alias.as_str()),
        FromItem::Join { .. } => None,
    };
    let same_name = source_name.is_some_and(|n| n == name);
    let (source, width) = b.bind_dml_from(std::slice::from_ref(&m.source)).map_err(|e| {
        if same_name && e.sqlstate == "42712" {
            PgError::new("42712", format!("name \"{name}\" specified more than once")).with_detail("The name is used both as MERGE target table and data source.")
        } else {
            e
        }
    })?;
    b.set_expr_kind("JOIN conditions");
    let on = b.bind_bool(&m.on, "JOIN/ON")?;
    let returning = if m.returning.is_empty() { None } else { Some(b.bind_returning(&m.returning, true)?) };
    let mut when = Vec::new();
    for w in &m.when {
        let (target, source) = match w.kind {
            MatchKind::Matched => (true, true),
            MatchKind::NotMatchedBySource => (true, false),
            MatchKind::NotMatchedByTarget => (false, true),
        };
        when.push(b.with_visible(target, source, |b| {
            b.set_expr_kind("MERGE WHEN conditions");
            let cond = w.condition.as_ref().map(|c| b.bind_bool(c, "WHEN")).transpose()?;
            Ok((cond, match &w.action {
                MergeAction::Insert(i) => insert_action(b, &rel, i)?,
                MergeAction::Update(u) => Bound::Update(bind_set(b, &rel, u)?),
                MergeAction::Delete => Bound::Delete,
                MergeAction::Nothing => Bound::Nothing,
            }))
        })?);
    }
    Ok(Analyzed { rel, source, width, on, returning, when })
}

fn insert_action(b: &mut Binder, rel: &TargetRel, i: &InsertStmt) -> PgResult<Bound> {
    let i = &*engine::expand_values(b, i)?;
    let i = &*engine::assemble_targets(rel, i)?;
    let targets = engine::insert_targets(rel, i)?;
    let InsertSource::Values(rows) = &i.source else { return Ok(Bound::Insert(targets, vec![])) };
    b.modifies(crate::acl::INSERT, targets.iter().take(rows[0].len()).map(|&c| rel.column(c).0));
    b.set_expr_kind("VALUES");
    let row = &rows[0];
    // transformInsertRow(), after the values themselves
    let bound = row.iter().map(|e| if matches!(e, Expr::Default) { Ok(None) } else { b.bind_scalar(e).map(Some) }).collect::<PgResult<Vec<_>>>()?;
    if row.len() > targets.len() {
        return Err(engine::too_many_expressions(&row[targets.len()]));
    }
    if !i.columns.is_empty() && row.len() < targets.len() {
        return Err(errpos(PgError::new(code::SYNTAX_ERROR, "INSERT has more target columns than expressions"), i.column_locs[row.len()].get()));
    }
    let mut vals = Vec::new();
    for ((x, e), &ci) in bound.into_iter().zip(row).zip(&targets) {
        let (name, want) = rel.column(ci);
        vals.push(match x {
            Some((x, ty)) => Some(b.coerce_assign(x, &ty, name, want).map_err(|er| assign_errpos(er, e))?),
            None => None,
        });
    }
    Ok(Bound::Insert(targets, vals))
}

/// An action, by columns of the table, over the rows of the join
enum Act<'c> {
    Insert(Target<'c>, Vec<InsertItem>, Vec<Option<BExpr>>),
    Update(Target<'c>, Vec<(usize, SetTo)>),
    Delete(Target<'c>),
    Nothing,
}

/// The join of target and source, and what to do with its rows. Such a row
/// has the target's columns, its key if that is not among them, those of
/// the source and, if the target's side is the outer one, a column that is
/// not null where there is a source row
pub(crate) struct Planned<'c> {
    pub target: Target<'c>,
    pub query: Query,
    key: usize,
    marked: bool,
    width: usize,
    when: Vec<(MatchKind, Option<BExpr>, Act<'c>)>,
    returning: Option<(Vec<BExpr>, Vec<OutputColumn>)>,
}

/// The rewriter's part, and transform_MERGE_to_join()
pub(crate) fn plan<'c>(b: &mut Binder, cat: &'c Catalog, info: &SessionInfo, m: &MergeStmt, a: Analyzed<'c>, ps: &Settings) -> PgResult<Planned<'c>> {
    let Analyzed { rel, source, width, on, returning, when } = a;
    // the policies of the table
    let secured = |b: &mut Binder, mut t: Target<'c>, access: Access| -> PgResult<Target<'c>> {
        if t.secured(cat, info)? {
            let mode = b.target_mode(t.table.oid);
            t.secure(b, mode, access)?;
        }
        Ok(t)
    };
    let mut acts = Vec::new();
    for ((cond, act), w) in when.into_iter().zip(&m.when) {
        let act = match (act, &w.action) {
            (Bound::Insert(targets, vals), MergeAction::Insert(i)) => {
                // (row.* is several values)
                let given = vals.iter().map(|v| if v.is_some() { crate::ast::Expr::Literal(crate::ast::Literal::Null, crate::ast::Loc::NONE) } else { crate::ast::Expr::Default }).collect();
                let given = if matches!(i.source, InsertSource::Values(_)) { &InsertSource::Values(vec![given]) } else { &i.source };
                let mut items = engine::insert_items(&targets, given, targets.len());
                let target = resolve(cat, info, rel, Command::Insert, &mut items).map_err(view_error)?;
                let target = secured(b, target, Access::MergeInsert { returning: !m.returning.is_empty() })?;
                engine::check_overriding(target.table, &mut items, i.overriding)?;
                Act::Insert(target, items, vals)
            }
            (Bound::Update(sets), MergeAction::Update(u)) => {
                let mut items = engine::update_items(&rel, u)?;
                let set: Vec<usize> = items.iter().map(|x| x.column).collect();
                let target = resolve(cat, info, rel, Command::Update, &mut items).map_err(view_error)?;
                let target = secured(b, target, Access::MergeUpdate)?;
                let sets: Vec<(usize, SetTo)> = sets.into_iter().map(|(ci, to)| (items[set.iter().position(|&x| x == ci).expect("listed above")].column, to)).collect();
                check_identity(target.table, &sets)?;
                Act::Update(target, sets)
            }
            (Bound::Delete, _) => {
                let target = resolve(cat, info, rel, Command::Delete, &mut vec![]).map_err(view_error)?;
                Act::Delete(secured(b, target, Access::MergeDelete)?)
            }
            _ => Act::Nothing,
        };
        acts.push((w.kind, cond, act));
    }
    let target = resolve(cat, info, rel, Command::Delete, &mut vec![]).map_err(view_error)?;
    let mut target = secured(b, target, Access::Merge)?;
    target.with_family(cat, info, m.only)?;
    if target.instead || acts.iter().any(|a| matches!(&a.2, Act::Insert(t, ..) | Act::Update(t, _) if t.instead)) {
        return pg_err!(code::FEATURE_NOT_SUPPORTED, "MERGE into a view with INSTEAD OF triggers is not implemented yet");
    }
    let alias = match rel {
        TargetRel::Table(t) => m.alias.clone().unwrap_or(crate::names::bare(&t.name).to_string()),
        TargetRel::View(_) => target.alias.clone(),
    };
    let (scan, key) = engine::keyed_scan(&target, alias);
    let quals = target.quals.iter().cloned().reduce(|a, b| BExpr::And(Box::new(a), Box::new(b)));
    let acts_on = |k: MatchKind| m.when.iter().any(|w| w.kind == k && w.action != MergeAction::Nothing);
    let marked = acts_on(MatchKind::NotMatchedBySource);
    let join = match (marked, acts_on(MatchKind::NotMatchedByTarget)) {
        (true, true) => JoinType::Full,
        (true, false) => JoinType::Left,
        (false, true) => JoinType::Right,
        (false, false) => JoinType::Inner,
    };
    let row = |e: BExpr| {
        let e = target.on_join(e, key, width);
        if target.family.is_some() { crate::family::table_oid_column(&e, target.table.columns.len()) } else { engine::key_column(&e, target.table.columns.len()) }
    };
    let optimize = |plan: Plan| optimizer::optimize_query(Query { plan, columns: vec![] }, cat, &optimizer::no_self_joins(ps));
    let target_width = target.table.columns.len() + key;
    let left = match quals {
        Some(qual) => Plan::Filter { input: Box::new(scan), qual },
        None => scan,
    };
    let right = if marked {
        let exprs = (0..width).map(BExpr::Column).chain([BExpr::Const(Datum::Bool(true))]).collect();
        Plan::Project { input: Box::new(source), exprs }
    } else {
        source
    };
    let query = optimize(Plan::NestLoop { join, left: Box::new(left), right: Box::new(right), qual: Some(row(on)), left_width: target_width, right_width: width + marked as usize, method: Default::default() });
    let when = acts
        .into_iter()
        .map(|(kind, cond, act)| {
            (kind, cond.map(row), match act {
                Act::Insert(t, items, vals) => Act::Insert(t, items, vals.into_iter().map(|v| v.map(row)).collect()),
                Act::Update(t, sets) => Act::Update(t, sets.into_iter().map(|(c, to)| (c, match to {
                    SetTo::Expr(e) => SetTo::Expr(row(e)),
                    d => d,
                })).collect()),
                a => a,
            })
        })
        .collect();
    let returning = returning.map(|(exprs, cols)| (exprs.into_iter().map(|e| target.on_returning(e, width + 1)).collect(), cols));
    Ok(Planned { query, key, marked, width, when, returning, target })
}

/// error_view_not_updatable() and rewriteTargetView() word their errors
/// differently for MERGE, which does not support rules
fn view_error(mut e: PgError) -> PgError {
    for what in ["insert into", "update"] {
        if let Some(rest) = e.message.strip_prefix(&format!("cannot {what} column ")) {
            e.message = format!("cannot merge into column {rest}");
        }
    }
    e.hint = e.hint.map(|h| match (h.split_once(", provide "), h.split_once(" or an unconditional ON ")) {
        (Some((to, _)), Some((all, _))) => format!("{to} using MERGE{}.", &all[to.len()..]),
        _ => h,
    });
    e
}

/// ExecMerge()
#[allow(clippy::too_many_arguments)]
pub(crate) fn merge(storage: &Storage, txn: &Txn, cat: &Catalog, info: &SessionInfo, m: &MergeStmt, params: &[Datum], param_types: &[Option<DataType>], ps: &Settings, ri: &mut crate::ri::RiState) -> PgResult<ExecResult> {
    let mut b = engine::dml_binder(cat, info, param_types, &m.with)?;
    let a = analyze(&mut b, cat, m)?;
    // only DO NOTHING: that works on any view
    if matches!(a.rel, TargetRel::View(_)) && m.when.iter().all(|w| w.action == MergeAction::Nothing) {
        return Ok(ExecResult { columns: a.columns(), ..ExecResult::command("MERGE 0") });
    }
    let p = plan(&mut b, cat, info, m, a, ps)?;
    if p.target.secured(cat, info)? {
        // (what the policies read)
        b.check_rights()?;
    }
    let t = p.target.table;
    let mut updated: Vec<usize> = vec![];
    let has = |f: &dyn Fn(&Act) -> bool| p.when.iter().any(|w| f(&w.2));
    let (ins, upd, del) = (has(&|a| matches!(a, Act::Insert(..))), has(&|a| matches!(a, Act::Update(..))), has(&|a| matches!(a, Act::Delete(_))));
    for (_, _, a) in &p.when {
        if let Act::Update(_, sets) = a {
            updated.extend(sets.iter().map(|s| s.0));
        }
    }
    let ops: Vec<Op> = [(ins, Op::Insert), (upd, Op::Update), (del, Op::Delete)].into_iter().filter(|o| o.0).map(|o| o.1).collect();
    for (there, update) in [(upd, true), (del, false)] {
        if there && !p.target.instead && p.target.family.is_none() {
            crate::publication::check_identity(cat, t, update)?;
        }
    }
    let fire = Firing::new(storage, txn, cat, info, t, &updated);
    let hidden = engine::before_statement(storage, txn, cat, info, &fire, &ops, param_types, &m.with, || Statement::Merge(Box::new(m.clone())))?;
    let before = |op: Op, old: Option<&Row>, new: Option<&Row>| match &fire {
        Some(f) => f.row(TriggerTiming::Before, op, old, new),
        None => Ok(new.or(old).cloned()),
    };
    if p.target.family.is_some() {
        return merge_family(storage, txn, cat, info, m, params, p, ops, updated, hidden, ri);
    }
    let n = t.columns.len();
    let checks = crate::ri::compile_checks(cat, info, t)?;
    let mut todo = Todo::default();
    let both = engine::uses_old_new(&m.returning);
    // (see engine's Returning)
    let each = p.returning.as_ref().is_some_and(|r| engine::calls_functions(&r.0));
    if each {
        storage.hide_from_here(txn);
    }
    let (mut events, mut at_once) = (vec![], vec![]);
    let either = |e: PgError| match e.sqlstate {
        "27000" => PgError { message: e.message.replace("to be updated was", "to be updated or deleted was").replace("to be deleted was", "to be updated or deleted was"), ..e },
        _ => e,
    };
    {
        let src = TxnRows::new(storage, txn, cat);
        let instr = crate::observe::instr();
        let mut ctx = ExecCtx::new(cat, &src, params, info);
        ctx.instr = instr.as_deref();
        let q = crate::observe::plan(&p.query, &ctx);
        let rows = exec_query(&q, &ctx, None)?;
        crate::observe::ran(&q.plan);
        for row in rows {
            crate::observe::note(|s| s.total += 1);
            crate::interrupt::check_for_interrupts()?;
            let key: Vec<Datum> = match t.pk_columns() {
                Some(cols) => cols.iter().map(|&i| row[i].clone()).collect(),
                None => vec![row[n].clone()],
            };
            let kind = if key[0].is_null() {
                MatchKind::NotMatchedByTarget
            } else if p.marked && row[n + p.key + p.width].is_null() {
                MatchKind::NotMatchedBySource
            } else {
                MatchKind::Matched
            };
            let mut act = None;
            for (k, cond, a) in &p.when {
                if *k == kind && cond.as_ref().map_or(Ok(true), |c| crate::exec::holds(c, &row, &ctx, None))? {
                    act = Some(a);
                    break;
                }
            }
            let source = &row[n + p.key..n + p.key + p.width];
            let once = |todo: &mut Todo| {
                if storage.hidden_change(txn, t.oid, &key)?.is_some() || !todo.changed.insert(KeyVec(key.clone())) {
                    return Err(PgError::new("21000", "MERGE command cannot affect row a second time")
                        .with_hint("Ensure that not more than one source row matches any one target row."));
                }
                Ok(())
            };
            let returned = match act {
                None | Some(Act::Nothing) => continue,
                Some(Act::Delete(target)) => {
                    target.check_guards(&row[..n].to_vec(), &ctx)?;
                    once(&mut todo)?;
                    let old = row[..n].to_vec();
                    if before(Op::Delete, Some(&old), None)?.is_none() {
                        continue;
                    }
                    todo.deletes.push((key, old.clone()));
                    (Do::Delete(todo.deletes.len() - 1), old.clone(), Some(old), None, "DELETE")
                }
                Some(Act::Update(target, sets)) => {
                    let old = row[..n].to_vec();
                    target.check_guards(&old, &ctx)?;
                    let mut new = old.clone();
                    for (ci, to) in sets {
                        new[*ci] = match to {
                            SetTo::Expr(e) => eval(e, &row, &ctx, None)?,
                            SetTo::Default => eval_default(ctx.rows, cat, t, *ci, info)?,
                        };
                    }
                    if fire.is_some() {
                        once(&mut todo)?;
                        match before(Op::Update, Some(&old), Some(&new))? {
                            Some(r) => new = r,
                            None => continue,
                        }
                    }
                    target.complete(&target.policies, &checks, t, &mut new, &|r| r.clone(), &ctx)?;
                    target.check_new_row(&new, &ctx)?;
                    if fire.is_none() {
                        once(&mut todo)?;
                    }
                    todo.updates.push((key, old.clone(), new.clone()));
                    (Do::Update(todo.updates.len() - 1), new.clone(), Some(old), Some(new), "UPDATE")
                }
                Some(Act::Insert(target, items, vals)) => {
                    let vals = vals.iter().map(|v| v.as_ref().map(|e| eval(e, &row, &ctx, None)).transpose()).collect::<PgResult<Vec<_>>>()?;
                    let new = engine::fill_row(cat, info, t, items, vals, &ctx)?;
                    let Some(mut new) = before(Op::Insert, None, Some(&new))? else { continue };
                    target.complete(&target.policies, &checks, t, &mut new, &|r| r.clone(), &ctx)?;
                    target.check_new_row(&new, &ctx)?;
                    todo.inserts.push(new.clone());
                    (Do::Insert, new.clone(), None, Some(new), "INSERT")
                }
            };
            let (what, mut out, old, new, action) = returned;
            counted(action);
            if p.returning.is_some() {
                out.extend(source.iter().cloned());
                out.push(Datum::Text(action.into()));
                if both {
                    out = engine::with_old_new(out, (old.as_ref(), new.as_ref()), n);
                }
                if each {
                    let (_, now) = write(storage, txn, t, &mut todo, cat, info).map_err(either)?;
                    if !now.is_empty() {
                        let (exprs, _) = p.returning.as_ref().expect("there is one");
                        at_once.push(exprs.iter().map(|e| eval(e, &out, &ctx, None)).collect::<PgResult<Row>>()?);
                    }
                    events.extend(now);
                } else {
                    todo.returned.push((what, out));
                }
            }
        }
    }
    // an error here is for after the writes, as with INSERT
    let returned = returning_rows(storage, txn, cat, info, &p, &todo, params);
    let ops = ops.into_iter().rev().collect();
    let (done, rest) = write(storage, txn, t, &mut todo, cat, info).map_err(either)?;
    events.extend(rest);
    let count = events.len();
    crate::ri::after_statement(&mut crate::ri::RiCtx::new(storage, txn, cat, info, ri), t, crate::ri::Batch { table: t.name.clone(), events, ops, updated, statement: false })?;
    storage.hide_as_before(txn, hidden);
    let mut rows = returned?.into_iter();
    let mut out = ExecResult::command(format!("MERGE {count}"));
    if let Some((_, cols)) = p.returning {
        out.columns = Some(cols);
        // without rows that others had deleted by the time of the write
        out.rows = todo
            .returned
            .iter()
            .filter_map(|(what, _)| {
                let row = rows.next()?;
                let kept = match what {
                    Do::Delete(i) => done.0[*i],
                    Do::Update(i) => done.1[*i],
                    Do::Insert => true,
                };
                kept.then_some(row)
            })
            .chain(at_once)
            .collect();
    }
    Ok(out)
}

type Gone<'c> = (std::rc::Rc<crate::family::Leaf<'c>>, Vec<Datum>, Row);
type New<'c> = (std::rc::Rc<crate::family::Leaf<'c>>, Row);

/// The writes that have come together
fn write_family<'c>(fam: &crate::family::Family<'c>, deletes: &mut Vec<Gone<'c>>, updates: &mut Vec<crate::family::Change<'c>>, inserts: &mut Vec<New<'c>>, done: &mut crate::family::Done) -> PgResult<()> {
    let (storage, txn, by) = (fam.storage, fam.txn, (fam.cat, fam.info));
    for (leaf, key, old) in deletes.drain(..) {
        for gone in engine::write_delete(storage, txn, by, leaf.t, vec![(key, old)], &mut vec![])? {
            done.add(leaf.t.oid, Event::Delete(gone));
        }
    }
    fam.write_updates(&std::mem::take(updates), done)?;
    for (leaf, new) in inserts.drain(..) {
        engine::write_insert(storage, txn, by, leaf.t, std::slice::from_ref(&new))?;
        done.add(leaf.t.oid, Event::Insert(new));
    }
    Ok(())
}

/// ExecMerge() on a table with partitions, or that others inherit from
#[allow(clippy::too_many_arguments)]
fn merge_family(storage: &Storage, txn: &Txn, cat: &Catalog, info: &SessionInfo, m: &MergeStmt, params: &[Datum], p: Planned, ops: Vec<Op>, updated: Vec<usize>, hidden: u64, ri: &mut crate::ri::RiState) -> PgResult<ExecResult> {
    use crate::family::{Change, Done, Family};
    let t = p.target.table;
    let n = t.columns.len();
    let fam = Family::new(storage, txn, cat, info, t, updated);
    let src = TxnRows::new(storage, txn, cat);
    let instr = crate::observe::instr();
    let mut ctx = ExecCtx::new(cat, &src, params, info);
    ctx.instr = instr.as_deref();
    if !cat.publications.is_empty() {
        let has = |op: Op| ops.contains(&op);
        let tables = crate::explain::target_tables(&p.query.plan, m.alias.as_deref().unwrap_or(&t.name), &|e| crate::exec::eval(e, &vec![], &ctx, None).ok());
        for t in tables.into_iter().filter_map(|o| cat.table_by_oid(o)) {
            for (there, update) in [(has(Op::Update), true), (has(Op::Delete), false)] {
                if there {
                    crate::publication::check_identity(cat, t, update)?;
                }
            }
        }
    }
    let both = engine::uses_old_new(&m.returning);
    let mut done = Done::default();
    let mut changed: BTreeSet<(u32, KeyVec)> = BTreeSet::new();
    let mut returned: Vec<(u32, Row)> = Vec::new();
    let each = p.returning.as_ref().is_some_and(|r| engine::calls_functions(&r.0));
    if each {
        storage.hide_from_here(txn);
    }
    let mut at_once: Vec<Row> = Vec::new();
    // written at the end, unless RETURNING calls functions
    let mut deletes = Vec::new();
    let mut updates: Vec<Change> = Vec::new();
    let mut inserts = Vec::new();
    let mut count = 0;
    let q = crate::observe::plan(&p.query, &ctx);
    let rows = exec_query(&q, &ctx, None)?;
    crate::observe::ran(&q.plan);
    for row in rows {
        crate::observe::note(|s| s.total += 1);
        crate::interrupt::check_for_interrupts()?;
        let place = crate::family::place(&row[n], &row[n + 1]);
        let kind = if place.is_none() {
            MatchKind::NotMatchedByTarget
        } else if p.marked && row[n + p.key + p.width].is_null() {
            MatchKind::NotMatchedBySource
        } else {
            MatchKind::Matched
        };
        let mut act = None;
        for (k, cond, a) in &p.when {
            if *k == kind && cond.as_ref().map_or(Ok(true), |c| crate::exec::holds(c, &row, &ctx, None))? {
                act = Some(a);
                break;
            }
        }
        let source = &row[n + p.key..n + p.key + p.width];
        let seen = row[..n].to_vec();
        if let (Some(at), Some(Act::Delete(_) | Act::Update(..))) = (&place, act)
            && (storage.hidden_change(txn, at.oid, &at.key)?.is_some() || !changed.insert((at.oid, KeyVec(at.key.clone()))))
        {
            return Err(PgError::new("21000", "MERGE command cannot affect row a second time").with_hint("Ensure that not more than one source row matches any one target row."));
        }
        let (oid, shown, old, new, action) = match act {
            None | Some(Act::Nothing) => continue,
            Some(Act::Delete(target)) => {
                target.check_guards(&seen, &ctx)?;
                let at = place.expect("matched");
                let leaf = fam.leaf(at.oid)?;
                let old = fam.stored(&leaf, &at.key, &seen)?;
                if let Some(f) = &leaf.fire
                    && f.row(TriggerTiming::Before, Op::Delete, Some(&old), None)?.is_none()
                {
                    continue;
                }
                deletes.push((leaf, at.key, old));
                (at.oid, seen.clone(), Some(seen), None, "DELETE")
            }
            Some(Act::Update(target, sets)) => {
                target.check_guards(&seen, &ctx)?;
                let at = place.expect("matched");
                let leaf = fam.leaf(at.oid)?;
                let old = fam.stored(&leaf, &at.key, &seen)?;
                let mut new = old.clone();
                for (ci, to) in sets {
                    new[leaf.map.as_ref().map_or(*ci, |m| m[*ci])] = match to {
                        SetTo::Expr(e) => eval(e, &row, &ctx, None)?,
                        SetTo::Default => eval_default(ctx.rows, cat, t, *ci, info)?,
                    };
                }
                let c = fam.before_update(leaf, at.key, old, new, target, &ctx)?;
                let Some((oid, _, new)) = c.as_root() else { continue };
                updates.push(c);
                (oid, new.clone(), Some(seen), Some(new), "UPDATE")
            }
            Some(Act::Insert(target, items, vals)) => {
                let vals = vals.iter().map(|v| v.as_ref().map(|e| eval(e, &row, &ctx, None)).transpose()).collect::<PgResult<Vec<_>>>()?;
                let new = engine::fill_row(cat, info, t, items, vals, &ctx)?;
                let (leaf, new) = if t.partitioned() { fam.route(&new, &ctx)? } else { (fam.leaf(t.oid)?, new) };
                let Some(new) = fam.before_insert(&leaf, new, target, true, &ctx)? else { continue };
                let shown = leaf.to_root(&new);
                let oid = leaf.t.oid;
                inserts.push((leaf, new));
                (oid, shown.clone(), None, Some(shown), "INSERT")
            }
        };
        count += 1;
        counted(action);
        if p.returning.is_some() {
            let mut out = shown;
            out.extend(source.iter().cloned());
            out.push(Datum::Text(action.into()));
            if both {
                out = engine::with_old_new(out, (old.as_ref(), new.as_ref()), n);
            }
            returned.push((oid, out));
        }
        if each {
            write_family(&fam, &mut deletes, &mut updates, &mut inserts, &mut done)?;
            let (exprs, _) = p.returning.as_ref().expect("there is one");
            for (oid, r) in returned.drain(..) {
                ctx.tableoid.set(oid);
                at_once.push(exprs.iter().map(|e| eval(e, &r, &ctx, None)).collect::<PgResult<Row>>()?);
            }
        }
    }
    let rows = match &p.returning {
        None => Ok(vec![]),
        Some((exprs, _)) => returned
            .iter()
            .map(|(oid, r)| {
                ctx.tableoid.set(*oid);
                exprs.iter().map(|e| eval(e, r, &ctx, None)).collect::<PgResult<Row>>()
            })
            .collect::<PgResult<Vec<Row>>>(),
    };
    write_family(&fam, &mut deletes, &mut updates, &mut inserts, &mut done)?;
    fam.after(ri, done, ops.into_iter().rev().collect())?;
    storage.hide_as_before(txn, hidden);
    let mut out = ExecResult::command(format!("MERGE {count}"));
    if let Some((_, cols)) = p.returning {
        out.columns = Some(cols);
        out.rows = rows?.into_iter().chain(at_once).collect();
    }
    Ok(out)
}

/// mt_merge_inserted and its relatives
fn counted(action: &str) {
    crate::observe::note(|s| match action {
        "INSERT" => s.inserted += 1,
        "UPDATE" => s.updated += 1,
        _ => s.deleted += 1,
    });
}

/// An entry of `Todo`
enum Do {
    Delete(usize),
    Update(usize),
    Insert,
}

/// What the statement will do
#[derive(Default)]
struct Todo {
    changed: BTreeSet<KeyVec>,
    deletes: Vec<(Vec<Datum>, Row)>,
    updates: Vec<(Vec<Datum>, Row, Row)>,
    inserts: Vec<Row>,
    /// the rows RETURNING is evaluated on, in the order of the join
    returned: Vec<(Do, Row)>,
}

fn returning_rows(storage: &Storage, txn: &Txn, cat: &Catalog, info: &SessionInfo, p: &Planned, todo: &Todo, params: &[Datum]) -> PgResult<Vec<Row>> {
    let Some((exprs, _)) = &p.returning else { return Ok(vec![]) };
    let src = TxnRows::new(storage, txn, cat);
    let ctx = ExecCtx::new(cat, &src, params, info);
    todo.returned.iter().map(|(_, r)| exprs.iter().map(|e| eval(e, r, &ctx, None)).collect()).collect()
}

/// Which deletes and updates were done, and all changes
type Done = ((Vec<bool>, Vec<bool>), Vec<Event>);

#[allow(clippy::too_many_arguments)]
fn write(storage: &Storage, txn: &Txn, t: &Table, todo: &mut Todo, cat: &Catalog, info: &SessionInfo) -> PgResult<Done> {
    let (mut deleted, mut updated) = (Vec::new(), Vec::new());
    let mut events: Vec<Event> = Vec::new();
    events.extend(engine::write_delete(storage, txn, (cat, info), t, std::mem::take(&mut todo.deletes), &mut deleted)?.into_iter().map(Event::Delete));
    if !todo.updates.is_empty() {
        events.extend(engine::write_update(storage, txn, (cat, info), t, &std::mem::take(&mut todo.updates), &mut updated)?.into_iter().map(|(o, n)| Event::Update(o, n)));
    }
    engine::write_insert(storage, txn, (cat, info), t, &todo.inserts)?;
    events.extend(std::mem::take(&mut todo.inserts).into_iter().map(Event::Insert));
    Ok(((deleted, updated), events))
}
