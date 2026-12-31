//! Generated columns: GENERATED ALWAYS AS (expression) STORED | VIRTUAL.
//! catalog/heap.c cookDefault() with check_nested_generated() and
//! check_virtual_generated_security(), nodeModifyTable.c
//! ExecComputeStoredGenerated(), execMain.c ExecRelGenVirtualNotNull(),
//! prepjointree.c expand_virtual_generated_columns().
//!
//! The expression is the column's `default`. A stored column is computed
//! whenever a row is written, after the BEFORE ROW triggers. A virtual one
//! is NULL in the stored row: queries read its expression instead.
//!
//! Portions Copyright (c) 1996-2026, PostgreSQL Global Development Group
//! Portions Copyright (c) 1994, Regents of the University of California

use crate::analyze::{Binder, SessionInfo, errpos};
use crate::ast::Expr;
use crate::catalog::{Catalog, Row, Table};
use crate::error::{PgError, PgResult, code};
use crate::pg_err;
use crate::exec::{ExecCtx, eval};
use crate::names;
use crate::plan::*;
use crate::rewrite::substitute;
use crate::types::{DataType, Datum};
use std::sync::Arc;

pub const STORED: char = 's';
pub const VIRTUAL: char = 'v';
pub const KIND: &str = "column generation expressions";

const SYSTEM: [&str; 5] = ["ctid", "xmin", "xmax", "cmin", "cmax"];

/// The virtual columns of a relation that is scanned, over its row
pub type Virtual = Option<Arc<Vec<(usize, BExpr)>>>;

/// What the rows of a table have to satisfy, and what is computed for them
#[derive(Debug, Clone, Default)]
pub struct RowRules {
    /// the enforced CHECK constraints
    pub checks: Vec<(String, BExpr)>,
    pub stored: Vec<(usize, BExpr)>,
    pub virt: Vec<(usize, BExpr)>,
}

/// The expression of a generated column, over the table's row
pub fn bind(cat: &Catalog, info: &SessionInfo, t: &Table, i: usize) -> PgResult<BExpr> {
    bind_with(&mut Binder::plain(cat, info), t, i)
}

pub fn bind_with(b: &mut Binder, t: &Table, i: usize) -> PgResult<BExpr> {
    let c = &t.columns[i];
    let e = c.default.as_ref().expect("a generated column has an expression");
    b.push_table_scope(t, None);
    b.set_expr_kind(KIND);
    let (x, ty) = b.bind_scalar(e)?;
    let x = b.coerce_assign(x, &ty, &c.name, &c.ty)?;
    b.check_calls()?;
    b.pop_scope();
    Ok(x)
}

fn bind_all(cat: &Catalog, info: &SessionInfo, t: &Table, kind: char) -> PgResult<Vec<(usize, BExpr)>> {
    (0..t.columns.len()).filter(|&i| t.columns[i].generated == Some(kind)).map(|i| bind(cat, info, t, i).map(|e| (i, e)).map_err(|e| PgError { position: None, ..e })).collect()
}

/// tableoid, for a row that is known to be in the table
pub fn in_table(e: &BExpr, oid: u32) -> BExpr {
    e.transform(&mut |x| matches!(x, BExpr::TableOid).then_some(BExpr::Const(Datum::Oid(oid))))
}

/// The table's row, with the expressions of virtual columns in their places
fn row_map(width: usize, virt: &[(usize, BExpr)]) -> Vec<BExpr> {
    let mut map: Vec<BExpr> = (0..width).map(BExpr::Column).collect();
    for (i, e) in virt {
        map[*i] = e.clone();
    }
    map
}

/// The same, if there are any
pub fn target_map(cat: &Catalog, info: &SessionInfo, t: &Table) -> PgResult<Option<Vec<BExpr>>> {
    let v = bind_all(cat, info, t, VIRTUAL)?;
    Ok((!v.is_empty()).then(|| row_map(t.columns.len(), &v)))
}

pub fn has(t: &Table, kind: char) -> bool {
    t.columns.iter().any(|c| c.generated == Some(kind))
}

/// For the scan of a table (with those that inherit from it, `family`): the
/// oid of each row's table follows its columns then
pub fn of_scan(cat: &Catalog, info: &SessionInfo, t: &Table, family: bool) -> PgResult<Virtual> {
    if !has(t, VIRTUAL) {
        return Ok(None);
    }
    let v = bind_all(cat, info, t, VIRTUAL)?;
    let n = t.columns.len();
    Ok(Some(Arc::new(v.into_iter().map(|(i, e)| (i, if family { crate::family::table_oid_column(&e, n) } else { in_table(&e, t.oid) })).collect())))
}

impl RowRules {
    pub fn new(cat: &Catalog, info: &SessionInfo, t: &Table, checks: Vec<(String, BExpr)>) -> PgResult<RowRules> {
        let own = |v: Vec<(usize, BExpr)>| v.into_iter().map(|(i, e)| (i, in_table(&e, t.oid))).collect::<Vec<_>>();
        let virt = own(bind_all(cat, info, t, VIRTUAL)?);
        let stored = own(bind_all(cat, info, t, STORED)?);
        let checks = if virt.is_empty() {
            checks
        } else {
            let map = row_map(t.columns.len(), &virt);
            checks.into_iter().map(|(n, e)| (n, substitute(&e, &map))).collect()
        };
        Ok(RowRules { checks, stored, virt })
    }

    /// ExecComputeStoredGenerated()
    pub fn compute(&self, row: &mut Row, ctx: &ExecCtx) -> PgResult<()> {
        if self.stored.is_empty() && self.virt.is_empty() {
            return Ok(());
        }
        // what a trigger may have put there
        for (i, _) in self.stored.iter().chain(&self.virt) {
            row[*i] = Datum::Null;
        }
        let values = self.stored.iter().map(|(i, e)| Ok((*i, eval(e, row, ctx, None)?))).collect::<PgResult<Vec<_>>>()?;
        for (i, d) in values {
            row[i] = d;
        }
        Ok(())
    }

    /// The first NOT NULL virtual column whose value is null
    pub fn null_virtual(&self, t: &Table, row: &Row, ctx: &ExecCtx) -> PgResult<Option<usize>> {
        for (i, e) in self.virt.iter().filter(|(i, _)| t.columns[*i].not_null) {
            if eval(e, row, ctx, None)?.is_null() {
                return Ok(Some(*i));
            }
        }
        Ok(None)
    }

    /// Compute the row's stored columns, then ExecConstraints()
    pub fn complete(&self, t: &Table, row: &mut Row, ctx: &ExecCtx) -> PgResult<()> {
        self.compute(row, ctx)?;
        crate::engine::check_not_null(t, row)?;
        if let Some(i) = self.null_virtual(t, row, ctx)? {
            return Err(crate::engine::null_value(t, i, row));
        }
        crate::ri::check_row(t, &self.checks, row, ctx)
    }
}

/// A row as an error shows it (ExecBuildSlotValueDescription())
pub fn shown(t: &Table, row: &Row) -> Row {
    let mut r = row.clone();
    for (d, c) in r.iter_mut().zip(&t.columns) {
        if c.generated == Some(VIRTUAL) {
            *d = Datum::Text("virtual".into());
        }
    }
    r
}

/// The columns that change with others (ExecGetAllUpdatedCols)
pub fn dependents(t: &Table, updated: &[usize]) -> Vec<usize> {
    let names: Vec<&str> = updated.iter().map(|&i| t.columns[i].name.as_str()).collect();
    (0..t.columns.len()).filter(|&i| uses_any(t, i, &names)).collect()
}

/// Does the expression of a generated column use one of these?
pub fn uses_any(t: &Table, i: usize, names: &[&str]) -> bool {
    let c = &t.columns[i];
    c.generated.is_some() && c.default.as_ref().is_some_and(|e| crate::ri::check_columns(t, e).iter().any(|n| names.contains(&n.as_str())))
}

/// The first generated column (or, `whole`, reference to the row as a whole)
/// in an expression over the table: its name and place
pub fn reference(t: &Table, e: &Expr, kinds: &str, whole: bool) -> Option<(Option<String>, Option<usize>)> {
    let mut found = None;
    let bare = names::bare(&t.name);
    crate::analyze::walk_expr(e, &mut |x| {
        let Expr::ColumnRef(p, loc) = x else { return };
        if found.is_some() {
            return;
        }
        let Some(last) = p.last() else { return };
        match t.columns.iter().find(|c| &c.name == last) {
            Some(c) => {
                if c.generated.is_some_and(|k| kinds.contains(k)) {
                    found = Some((Some(last.clone()), loc.get()));
                }
            }
            None if whole && (last == "*" || last == bare) => found = Some((None, loc.get())),
            None => {}
        }
    });
    found
}

/// cookDefault() for a generated column, and CheckAttributeType()'s rules
/// for the type of a virtual one
pub fn check(cat: &Catalog, info: &SessionInfo, t: &Table, i: usize) -> PgResult<()> {
    let c = &t.columns[i];
    let Some(kind) = c.generated else { return Ok(()) };
    let e = c.default.as_ref().expect("a generated column has an expression");
    let not_yet = |m: String| PgError::new(code::FEATURE_NOT_SUPPORTED, m);
    if kind == VIRTUAL {
        if matches!(c.ty, DataType::Domain(_)) {
            return Err(not_yet(format!("virtual generated column \"{}\" cannot have a domain type", c.name)));
        }
        if c.ty.oid() >= crate::pgcat::FIRST_NORMAL_OID {
            return Err(not_yet(format!("virtual generated column \"{}\" cannot have a user-defined type", c.name)).with_detail("Virtual generated columns that make use of user-defined types are not yet supported."));
        }
    }
    if let Some(loc) = crate::ri::first_sublink(e) {
        return Err(errpos(not_yet("cannot use subquery in column generation expression".into()), loc));
    }
    let mut system = None;
    crate::analyze::walk_expr(e, &mut |x| {
        if let Expr::ColumnRef(p, loc) = x
            && let Some(n) = p.last().filter(|n| SYSTEM.contains(&n.as_str()))
        {
            system.get_or_insert((n.clone(), loc.get()));
        }
    });
    if let Some((n, loc)) = system {
        return Err(errpos(PgError::new("42P10", format!("cannot use system column \"{n}\" in column generation expression")), loc));
    }
    let mut b = Binder::plain(cat, info);
    b.push_table_scope(t, None);
    b.set_expr_kind(KIND);
    let (x, ty) = b.bind_scalar(e)?;
    let bad = |m: String| PgError::new("42P17", m);
    match reference(t, e, "sv", true) {
        Some((Some(n), loc)) => return Err(errpos(bad(format!("cannot use generated column \"{n}\" in column generation expression")).with_detail("A generated column cannot reference another generated column."), loc)),
        Some((None, loc)) => return Err(errpos(bad("cannot use whole-row variable in column generation expression".into()).with_detail("This would cause the generated column to depend on its own value."), loc)),
        None => {}
    }
    if crate::partition::mutable(t, e) || crate::optimizer::has_volatile(&x) || b.called.iter().any(|f| cat.functions.get(f).is_some_and(|f| f.volatile != 'i')) {
        return Err(bad("generation expression is not immutable".into()));
    }
    if kind == VIRTUAL {
        if !b.called.is_empty() {
            let mut at = None;
            crate::analyze::walk_expr(e, &mut |x| {
                if let Expr::Func { name, loc, .. } = x
                    && at.is_none()
                    && cat.functions.values().any(|f| b.called.contains(&f.oid) && names::bare(&f.name) == names::bare(name))
                {
                    at = loc.get();
                }
            });
            return Err(errpos(not_yet("generation expression uses user-defined function".into()).with_detail("Virtual generated columns that make use of user-defined functions are not yet supported."), at.or(e.location())));
        }
        let mut typed = None;
        crate::analyze::walk_expr(e, &mut |x| {
            if let Expr::ColumnRef(p, loc) = x
                && t.columns.iter().any(|c| Some(&c.name) == p.last() && c.ty.oid() >= crate::pgcat::FIRST_NORMAL_OID)
            {
                typed.get_or_insert(loc.get());
            }
        });
        if ty.oid() >= crate::pgcat::FIRST_NORMAL_OID {
            typed = Some(e.location());
        }
        if let Some(loc) = typed {
            return Err(errpos(not_yet("generation expression uses user-defined type".into()).with_detail("Virtual generated columns that make use of user-defined types are not yet supported."), loc));
        }
    }
    // length and precision are checked for each row, not here
    b.coerce_assign(x, &ty, &c.name, &crate::engine::without_typmod(&c.ty)).map_err(|er| PgError { message: er.message.replace(" but expression is of type ", " but default expression is of type "), position: None, ..er })?;
    Ok(())
}

/// The restrictions on keys and indexes of virtual columns (DefineIndex)
pub fn check_index(t: &Table, columns: &[usize], what: &str) -> PgResult<()> {
    if columns.iter().any(|&c| t.columns.get(c).is_some_and(|c| c.generated == Some(VIRTUAL))) {
        return pg_err!(code::FEATURE_NOT_SUPPORTED, "{what} on virtual generated columns are not supported");
    }
    Ok(())
}

/// ATAddForeignKeyConstraint()'s rules for generated columns
pub fn check_fkey(t: &Table, f: &crate::catalog::ForeignKey) -> PgResult<()> {
    use crate::ast::FkAction::*;
    let kind = |k: char| f.columns.iter().any(|&c| t.columns[c].generated == Some(k));
    if kind(STORED) || kind(VIRTUAL) {
        for (a, what, bad) in [(f.on_update, "ON UPDATE", vec![SetNull, SetDefault, Cascade]), (f.on_delete, "ON DELETE", vec![SetNull, SetDefault])] {
            if bad.contains(&a) {
                return pg_err!(code::SYNTAX_ERROR, "invalid {what} action for foreign key constraint containing generated column");
            }
        }
    }
    if kind(VIRTUAL) {
        return pg_err!(code::FEATURE_NOT_SUPPORTED, "foreign key constraints on virtual generated columns are not supported");
    }
    Ok(())
}

/// MergeChildAttribute(): is a column generated in the way of its parent's?
pub fn check_child(parent: Option<char>, child: Option<char>, default: bool, identity: bool, name: &str) -> PgResult<()> {
    let bad = |m: String| PgError::new("42611", m);
    let word = |k: char| if k == STORED { "STORED" } else { "VIRTUAL" };
    match (parent, child) {
        (Some(_), None) if default => Err(bad(format!("column \"{name}\" inherits from generated column but specifies default"))),
        (Some(_), _) if identity => Err(bad(format!("column \"{name}\" inherits from generated column but specifies identity"))),
        (None, Some(_)) => Err(bad(format!("child column \"{name}\" specifies generation expression")).with_hint("A child table column cannot be generated unless its parent column is.")),
        (Some(p), Some(c)) if p != c => Err(bad(format!("column \"{name}\" inherits from generated column of different kind")).with_detail(format!("Parent column is {}, child column is {}.", word(p), word(c)))),
        _ => Ok(()),
    }
}

/// MergeAttributesIntoExisting(): the same for a table that is there
pub fn check_existing(parent: Option<char>, child: Option<char>, name: &str) -> PgResult<()> {
    let bad = |m: String| Err(PgError::new(code::DATATYPE_MISMATCH, m));
    match (parent, child) {
        (Some(_), None) => bad(format!("column \"{name}\" in child table must be a generated column")),
        (None, Some(_)) => bad(format!("column \"{name}\" in child table must not be a generated column")),
        (Some(_), Some(_)) => check_child(parent, child, false, false, name).map_err(|e| PgError { sqlstate: code::DATATYPE_MISMATCH.into(), ..e }),
        _ => Ok(()),
    }
}

/// "generated always as (...)": who gives such a column a value gets this
pub fn detail(name: &str) -> String {
    format!("Column \"{name}\" is a generated column.")
}

// ----------------------------------------------------------------------
// Queries
// ----------------------------------------------------------------------

/// What takes the place of each column of a plan's rows (None: nothing does)
type Map = Option<Vec<BExpr>>;

/// expand_virtual_generated_columns(), for one query level: the virtual
/// columns of the tables it scans give way to their expressions, also in the
/// subqueries of its expressions
pub fn expand(p: Plan) -> Plan {
    if any(&p) { walk(p).0 } else { p }
}

/// The same for a plan whose rows are used as they are
pub fn materialize(p: Plan) -> Plan {
    if !any(&p) {
        return p;
    }
    match walk(p) {
        (p, Some(m)) => Plan::Project { input: Box::new(p), exprs: m },
        (p, None) => p,
    }
}

fn any(p: &Plan) -> bool {
    match p {
        Plan::SeqScan { rel, .. } | Plan::IndexScan { rel, .. } => rel.virt.is_some(),
        Plan::Append(a) => a.rel.virt.is_some(),
        Plan::NestLoop { left, right, .. } | Plan::Lateral { left, right, .. } | Plan::SetOp { left, right, .. } => any(left) || any(right),
        Plan::RecursiveUnion { nonrec, rec, .. } => any(nonrec) || any(rec),
        // (its queries have been expanded on their own)
        Plan::With { input, .. } => any(input),
        Plan::Filter { input, .. }
        | Plan::OneTimeFilter { input, .. }
        | Plan::Agg { input, .. }
        | Plan::WindowAgg { input, .. }
        | Plan::Project { input, .. }
        | Plan::Unique { input, .. }
        | Plan::DistinctOn { input, .. }
        | Plan::Sort { input, .. }
        | Plan::Limit { input, .. }
        | Plan::LockRows { input, .. }
        | Plan::Trim { input, .. } => any(input),
        Plan::LateralFunction { left, .. } | Plan::IndexNestLoop { left, .. } => any(left),
        Plan::PartNestLoop(j) => any(&j.left) || any(&j.right.plan),
        _ => false,
    }
}

/// Is it NULL whenever the columns it uses are?
fn strict(e: &BExpr) -> bool {
    match e {
        BExpr::Column(_) => true,
        BExpr::Arith { left, right, .. } => strict(left) || strict(right),
        BExpr::Cmp { left, right, .. } => strict(left) || strict(right),
        BExpr::Concat(a, b) => strict(a) || strict(b),
        BExpr::Neg { expr, .. } | BExpr::Cast { expr, .. } | BExpr::Not(expr) => strict(expr),
        _ => false,
    }
}

fn project(p: Plan, m: Vec<BExpr>) -> Plan {
    Plan::Project { input: Box::new(p), exprs: m }
}

/// The input of a node that knows its columns by number
fn plain(p: Plan) -> Plan {
    match walk(p) {
        (p, Some(m)) => project(p, m),
        (p, None) => p,
    }
}

fn scan_map(rel: &mut Arc<Rel>, width: usize) -> Map {
    let v = rel.virt.clone()?;
    *rel = Arc::new(Rel { virt: None, ..(**rel).clone() });
    Some(row_map(width, &v))
}

fn walk(p: Plan) -> (Plan, Map) {
    let on = |m: &Map, e: BExpr| match m {
        Some(m) => substitute(&e, m),
        None => e,
    };
    let all = |m: &Map, v: Vec<BExpr>| v.into_iter().map(|e| on(m, e)).collect::<Vec<_>>();
    let keys = |m: &Map, v: Vec<SortKey>| v.into_iter().map(|k| SortKey { expr: on(m, k.expr), ..k }).collect::<Vec<_>>();
    match p {
        Plan::SeqScan { table, mut rel } => {
            // (the key of a KEYED scan comes after the columns)
            let n = rel.cols.len() + table.starts_with(crate::catalog::KEYED) as usize;
            let m = scan_map(&mut rel, n);
            (Plan::SeqScan { table, rel }, m)
        }
        Plan::Append(mut a) => {
            let n = a.rel.cols.len() + if a.tag == Tag::Key { 2 } else { 1 };
            let m = scan_map(&mut a.rel, n);
            (Plan::Append(a), m)
        }
        p @ (Plan::NestLoop { .. } | Plan::Lateral { .. }) => {
            let (join, left, right, qual, left_width, right_width, base) = match p {
                Plan::NestLoop { join, left, right, qual, left_width, right_width, .. } => (join, left, right, qual, left_width, right_width, None),
                Plan::Lateral { join, left, right, qual, base, left_width, right_width } => (join, left, right, qual, left_width, right_width, Some(base)),
                _ => unreachable!(),
            };
            // on the side that may have no row, an expression that is not
            // NULL then is computed below the join (a PlaceHolderVar)
            let side = |p: Plan, nullable: bool| match walk(p) {
                (p, Some(m)) if nullable && m.iter().any(|e| !strict(e)) => {
                    let column = |i: usize| BExpr::Column(i);
                    let below = m.iter().enumerate().map(|(i, e)| if strict(e) { column(i) } else { e.clone() }).collect();
                    let above = m.iter().enumerate().map(|(i, e)| if strict(e) { e.clone() } else { column(i) }).collect();
                    (project(p, below), Some(above))
                }
                r => r,
            };
            let (left, l) = side(*left, matches!(join, JoinType::Right | JoinType::Full));
            // what the right side reads of the left one
            let right = match (&l, base) {
                (Some(l), Some(b)) => {
                    let row: Vec<BExpr> = (0..l.len()).map(|i| BExpr::Column(b + i)).collect();
                    let l: Vec<BExpr> = l.iter().map(|e| substitute(e, &row)).collect();
                    Box::new(crate::rewrite::map_lateral(&right, usize::MAX, &|i| if i < b { BExpr::Column(i) } else { l[i - b].clone() }))
                }
                _ => right,
            };
            let (right, r) = side(*right, matches!(join, JoinType::Left | JoinType::Full));
            let m = if l.is_none() && r.is_none() {
                None
            } else {
                let mut m = l.unwrap_or_else(|| (0..left_width).map(BExpr::Column).collect());
                let shift: Vec<BExpr> = (0..right_width).map(|i| BExpr::Column(left_width + i)).collect();
                match r {
                    Some(r) => m.extend(r.iter().map(|e| substitute(e, &shift))),
                    None => m.extend(shift),
                }
                Some(m)
            };
            let qual = qual.map(|q| on(&m, q));
            let (left, right) = (Box::new(left), Box::new(right));
            match base {
                None => (Plan::NestLoop { join, left, right, qual, left_width, right_width, method: Default::default() }, m),
                Some(base) => (Plan::Lateral { join, left, right, qual, base, left_width, right_width }, m),
            }
        }
        Plan::LateralFunction { left, func, args, ordinality, qual, outer, width, rel } => {
            let (left, m) = walk(*left);
            let args = all(&m, args);
            let m = m.map(|mut m| {
                let n = m.len();
                m.extend((0..width).map(|i| BExpr::Column(n + i)));
                m
            });
            let qual = qual.map(|q| on(&m, q));
            (Plan::LateralFunction { left: Box::new(left), func, args, ordinality, qual, outer, width, rel }, m)
        }
        Plan::Filter { input, qual } => {
            let (p, m) = walk(*input);
            (Plan::Filter { input: Box::new(p), qual: on(&m, qual) }, m)
        }
        Plan::OneTimeFilter { input, qual } => {
            let (p, m) = walk(*input);
            (Plan::OneTimeFilter { input: Box::new(p), qual: on(&m, qual) }, m)
        }
        Plan::Sort { input, keys: k, presorted, .. } => {
            let (p, m) = walk(*input);
            (Plan::Sort { input: Box::new(p), keys: keys(&m, k), presorted, keep: None }, m)
        }
        Plan::LockRows { input, marks, alone } => {
            let (p, m) = walk(*input);
            (Plan::LockRows { input: Box::new(p), marks, alone }, m)
        }
        Plan::Limit { input, limit, offset } => {
            let (p, m) = walk(*input);
            (Plan::Limit { input: Box::new(p), limit, offset }, m)
        }
        Plan::Project { input, exprs } => {
            let (p, m) = walk(*input);
            (Plan::Project { input: Box::new(p), exprs: all(&m, exprs) }, None)
        }
        Plan::Agg { input, group_keys, sets, aggs, how } => {
            let (p, m) = walk(*input);
            let aggs = aggs.into_iter().map(|a| AggSpec { args: all(&m, a.args.clone()), filter: a.filter.clone().map(|f| on(&m, f)), order: keys(&m, a.order.clone()), ..a }).collect();
            (Plan::Agg { input: Box::new(p), group_keys: all(&m, group_keys), sets, aggs, how }, None)
        }
        // (the results of the window functions come after the input's columns)
        Plan::WindowAgg { input, windows, funcs, sorted } => {
            // (the results of the functions come after the input's columns,
            // and are counted from the end)
            let (p, m) = walk(*input);
            let windows = windows.into_iter().map(|w| WindowClause { partition: all(&m, w.partition.clone()), order: keys(&m, w.order.clone()), ..w }).collect();
            let funcs = funcs.into_iter().map(|f| WinFunc { args: all(&m, f.args.clone()), filter: f.filter.clone().map(|x| on(&m, x)), ..f }).collect();
            (Plan::WindowAgg { input: Box::new(p), windows, funcs, sorted }, m)
        }
        Plan::Unique { input, width } => (Plan::Unique { input: Box::new(plain(*input)), width }, None),
        Plan::DistinctOn { input, keys, sorted } => (Plan::DistinctOn { input: Box::new(plain(*input)), keys, sorted }, None),
        Plan::Trim { input, width } => (Plan::Trim { input: Box::new(plain(*input)), width }, None),
        Plan::SetOp { op, all, left, right, by } => (Plan::SetOp { op, all, left: Box::new(plain(*left)), right: Box::new(plain(*right)), by }, None),
        Plan::With { ctes, input } => (Plan::With { ctes, input: Box::new(plain(*input)) }, None),
        Plan::RecursiveUnion { id, all, nonrec, rec } => (Plan::RecursiveUnion { id, all, nonrec: Box::new(plain(*nonrec)), rec: Box::new(plain(*rec)) }, None),
        p => (p, None),
    }
}
