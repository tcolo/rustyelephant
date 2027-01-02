//! INSERT, UPDATE and DELETE through views: the automatically updatable
//! views of src/backend/rewrite/rewriteHandler.c (rewriteTargetView,
//! view_query_is_auto_updatable, relation_is_updatable) with their WITH
//! CHECK OPTIONs and column defaults.
//!
//! The statement is analyzed against the view's columns. Then each column
//! is replaced by its expression over the base table's row, so that the
//! executor only ever sees the base table.
//!
//! Portions Copyright (c) 1996-2026, PostgreSQL Global Development Group
//! Portions Copyright (c) 1994, Regents of the University of California

use crate::analyze::{Binder, SessionInfo, contains_agg, contains_window};
use crate::ast::{Expr, FromItem, SelectItem};
use crate::catalog::{Catalog, Table, View};
use crate::error::{PgError, PgResult, code};
use crate::plan::*;
use crate::policy::{self, Check};
use crate::types::{DataType, Datum};
use std::sync::Arc;

#[derive(Clone, Copy, PartialEq)]
pub enum Command {
    Insert,
    Update,
    Delete,
}

/// What a statement names as its target
#[derive(Clone, Copy)]
pub enum TargetRel<'c> {
    Table(&'c Table),
    View(&'c View),
}

impl<'c> TargetRel<'c> {
    pub fn open(cat: &'c Catalog, name: &str) -> PgResult<TargetRel<'c>> {
        if crate::names::elsewhere(name) {
            return Err(crate::names::of_another(name));
        }
        match (cat.tables.get(name), cat.views.get(name)) {
            (Some(t), _) => Ok(TargetRel::Table(t)),
            (_, Some(v)) => Ok(TargetRel::View(v)),
            _ => Err(cat.missing(name)),
        }
    }
    pub fn name(&self) -> &'c str {
        match self {
            TargetRel::Table(t) => crate::names::bare(&t.name),
            TargetRel::View(v) => crate::names::bare(&v.name),
        }
    }
    pub fn width(&self) -> usize {
        match self {
            TargetRel::Table(t) => t.columns.len(),
            TargetRel::View(v) => v.columns.len(),
        }
    }
    pub fn column(&self, i: usize) -> (&'c str, &'c DataType) {
        match self {
            TargetRel::Table(t) => (&t.columns[i].name, &t.columns[i].ty),
            TargetRel::View(v) => (&v.columns[i].0, &v.columns[i].1),
        }
    }
    pub fn column_index(&self, name: &str) -> Option<usize> {
        (0..self.width()).find(|&i| self.column(i).0 == name)
    }
    /// Its columns as the names of a statement's expressions
    pub fn push_scope(&self, b: &mut Binder, alias: Option<&str>) {
        match self {
            TargetRel::Table(t) => b.push_table_scope(t, alias),
            TargetRel::View(v) => b.push_view_scope(v, alias),
        }
    }
}

/// The base table a statement changes, seen through the views above it
pub struct Target<'c> {
    pub table: &'c Table,
    /// the table's name in the innermost view
    pub alias: String,
    /// the named view's columns over the table's row (None: the table itself)
    columns: Option<Vec<BExpr>>,
    /// the conditions of the views, over the table's row
    pub quals: Vec<BExpr>,
    /// WITH CHECK OPTION: what new rows must satisfy, and for which view
    pub checks: Vec<(String, BExpr)>,
    /// ON CONFLICT: what the existing row must satisfy to be in each view
    pub visible: Vec<(String, BExpr)>,
    /// row-level security: what new rows must satisfy
    pub policies: Vec<Check>,
    /// what the rows that are there must: the one that ON CONFLICT finds, or
    /// that MERGE changes
    pub guards: Vec<Check>,
    /// ON CONFLICT DO UPDATE: what the changed row must satisfy
    pub conflict_policies: Vec<Check>,
    /// whose policies these are: the owner of the view above the table (None:
    /// the current role)
    reader: Option<u32>,
    /// `table` is a view with INSTEAD OF triggers for the command
    pub instead: bool,
    /// its rows then, with numbers as their keys
    pub rows: Option<Vec<(Vec<Datum>, crate::catalog::Row)>>,
    /// the statement names a view
    view: bool,
    /// the view reads ONLY the table
    pub only: bool,
    /// the scan of the table with its partitions, or those that inherit from
    /// it
    pub family: Option<Append>,
}

impl Target<'_> {
    /// An expression over the view's row as one over the table's
    pub fn on_table(&self, e: BExpr) -> BExpr {
        match &self.columns {
            Some(c) => substitute(&e, c),
            None => e,
        }
    }

    /// An expression over the view's row and those of UPDATE's FROM or
    /// DELETE's USING, over the table's row, `key` columns, and theirs
    pub fn on_join(&self, e: BExpr, key: usize, from: usize) -> BExpr {
        let n = self.table.columns.len();
        let own: Vec<BExpr> = match &self.columns {
            Some(c) => c.clone(),
            None => (0..n).map(BExpr::Column).collect(),
        };
        let map: Vec<BExpr> = own.into_iter().chain((0..from).map(|i| BExpr::Column(n + key + i))).collect();
        substitute(&e, &map)
    }

    /// An expression of a RETURNING list (see Binder::bind_returning) with
    /// `from` columns between the target's row and the old one
    pub fn on_returning(&self, e: BExpr, from: usize) -> BExpr {
        let n = self.table.columns.len();
        let own: Vec<BExpr> = match &self.columns {
            Some(c) => c.clone(),
            None => (0..n).map(BExpr::Column).collect(),
        };
        let mut map: Vec<BExpr> = own.iter().cloned().chain((0..from).map(|i| BExpr::Column(n + i))).collect();
        for at in [n + from, n + from + n + 1] {
            let shift: Vec<BExpr> = (0..n).map(|i| BExpr::Column(at + i)).collect();
            map.extend(own.iter().map(|x| match substitute(x, &shift) {
                c @ BExpr::Column(_) => c,
                // ReturningExpr: NULL without a row, whatever the view says
                x => BExpr::Case { whens: vec![(BExpr::Column(at + n), x)], else_expr: None },
            }));
            map.push(BExpr::Column(at + n));
        }
        substitute(&e, &map)
    }

    /// An expression over the view's row and the one of `excluded`, over
    /// both rows of the table
    pub fn on_conflict(&self, e: BExpr) -> BExpr {
        let Some(c) = &self.columns else { return e };
        let n = self.table.columns.len();
        let shift: Vec<BExpr> = (0..n).map(|i| BExpr::Column(n + i)).collect();
        let map: Vec<BExpr> = c.iter().cloned().chain(c.iter().map(|x| substitute(x, &shift))).collect();
        substitute(&e, &map)
    }

    /// WCO_VIEW_CONFLICT_CHECK
    pub fn check_visible(&self, row: &crate::catalog::Row, ctx: &crate::exec::ExecCtx) -> PgResult<()> {
        for (view, qual) in &self.visible {
            if !crate::exec::holds(qual, row, ctx, None)? {
                return Err(PgError::new("55000", format!("conflicting row is not visible through view \"{view}\"")));
            }
        }
        Ok(())
    }

    /// Do the policies of the table hold for this statement?
    pub fn secured(&self, cat: &Catalog, info: &SessionInfo) -> PgResult<bool> {
        Ok(!self.instead && !cat.policies.is_empty() && policy::enabled(cat, info, self.reader, self.table, false)?)
    }

    /// get_row_security_policies() for the target of a statement. `mode`:
    /// the privileges that it needs on the table
    pub fn secure(&mut self, b: &mut Binder, mode: crate::acl::AclMode, access: Access) -> PgResult<()> {
        use crate::ast::ConflictAction;
        use policy::{DELETE, INSERT, Kind, SELECT, UPDATE};
        let (t, role) = (self.table, self.reader);
        let reads = mode & crate::acl::SELECT != 0;
        let mut quals: Vec<char> = Vec::new();
        let (mut new, mut guards, mut changed) = (Vec::new(), Vec::new(), Vec::new());
        match access {
            Access::Insert(action) => {
                policy::checks(b, t, role, Kind::New, INSERT, false, &mut new)?;
                if reads {
                    policy::checks(b, t, role, Kind::New, SELECT, true, &mut new)?;
                }
                if matches!(action, Some(ConflictAction::Update | ConflictAction::Select)) {
                    let update = action == Some(ConflictAction::Update);
                    if mode & crate::acl::UPDATE != 0 {
                        policy::checks(b, t, role, Kind::Conflict, UPDATE, true, &mut guards)?;
                    }
                    if reads {
                        policy::checks(b, t, role, Kind::Conflict, SELECT, true, &mut guards)?;
                    }
                    if update {
                        policy::checks(b, t, role, Kind::New, UPDATE, false, &mut changed)?;
                        if reads {
                            policy::checks(b, t, role, Kind::New, SELECT, true, &mut changed)?;
                        }
                    }
                }
            }
            Access::Update => {
                quals.push(UPDATE);
                policy::checks(b, t, role, Kind::New, UPDATE, false, &mut new)?;
                if reads {
                    policy::checks(b, t, role, Kind::New, SELECT, true, &mut new)?;
                }
            }
            Access::Delete => quals.push(DELETE),
            Access::Merge => {}
            Access::MergeInsert { returning } => {
                policy::checks(b, t, role, Kind::New, INSERT, false, &mut new)?;
                if reads && returning {
                    policy::checks(b, t, role, Kind::New, SELECT, true, &mut new)?;
                }
            }
            Access::MergeUpdate => {
                policy::checks(b, t, role, Kind::Merge, UPDATE, true, &mut guards)?;
                policy::checks(b, t, role, Kind::New, UPDATE, false, &mut new)?;
                if reads {
                    policy::checks(b, t, role, Kind::New, SELECT, true, &mut new)?;
                }
            }
            Access::MergeDelete => policy::checks(b, t, role, Kind::Merge, DELETE, true, &mut guards)?,
        }
        if reads && matches!(access, Access::Update | Access::Delete | Access::Merge) {
            quals.push(SELECT);
        }
        let mut quals = policy::quals(b, t, role, &quals)?;
        // virtual columns are not in the rows
        let map = crate::generated::target_map(b.catalog, b.session, t)?;
        let family = crate::analyze::has_children(b.catalog, t);
        let fix = |e: &mut BExpr| {
            if let Some(m) = &map {
                *e = substitute(e, m);
            }
            if !family {
                *e = crate::generated::in_table(e, t.oid);
            }
        };
        quals.iter_mut().chain([&mut new, &mut guards, &mut changed].into_iter().flatten().map(|c| &mut c.qual)).for_each(fix);
        // before the conditions of the views
        let n = quals.len() as u32;
        let deeper = |q: &BExpr| q.transform(&mut |x| if let BExpr::Secure { level, expr } = x { Some(BExpr::Secure { level: level + n, expr: expr.clone() }) } else { None });
        quals.extend(self.quals.iter().map(deeper));
        self.quals = quals;
        self.policies = new;
        self.guards = guards;
        self.conflict_policies = changed;
        Ok(())
    }

    /// The constraints of a table on a new row (`t`: a partition, maybe, and
    /// `seen` its row as one of the target's table), after the policies
    pub fn complete(&self, policies: &[Check], rules: &crate::generated::RowRules, t: &Table, row: &mut crate::catalog::Row, seen: &dyn Fn(&crate::catalog::Row) -> crate::catalog::Row, ctx: &crate::exec::ExecCtx) -> PgResult<()> {
        if !policies.is_empty() {
            rules.compute(row, ctx)?;
            policy::run_checks(policies, self.table, &seen(row), ctx)?;
        }
        rules.complete(t, row, ctx)
    }

    /// The policies on a row that is there already
    pub fn check_guards(&self, row: &crate::catalog::Row, ctx: &crate::exec::ExecCtx) -> PgResult<()> {
        policy::run_checks(&self.guards, self.table, row, ctx)
    }

    /// ExecWithCheckOptions()
    pub fn check_new_row(&self, row: &crate::catalog::Row, ctx: &crate::exec::ExecCtx) -> PgResult<()> {
        for (view, qual) in &self.checks {
            if !crate::exec::holds(qual, row, ctx, None)? {
                return Err(PgError::new("44000", format!("new row violates check option for view \"{view}\""))
                    .with_row(self.table.oid, row));
            }
        }
        Ok(())
    }
}

/// What a statement does with its target, for row-level security
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Access {
    Insert(Option<crate::ast::ConflictAction>),
    Update,
    Delete,
    /// MERGE: the rows of the target that it finds, and its actions
    Merge,
    MergeInsert { returning: bool },
    MergeUpdate,
    MergeDelete,
}

/// What a statement says for a column it names
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Given {
    Value,
    /// DEFAULT in each of several VALUES rows
    Defaults,
    /// DEFAULT in the only row: the column is named, and so has to be
    /// updatable, but gets no value unless a view has a default for it
    Name,
}

/// A column given a value by INSERT: the statement's `source`-th one, a
/// view's default, or both (the default where a row says DEFAULT)
pub struct InsertItem {
    pub given: Given,
    pub source: Option<usize>,
    pub default: Option<BExpr>,
    pub column: usize,
}

impl InsertItem {
    /// is there a target list entry for it
    fn has_value(&self) -> bool {
        self.given != Given::Name || self.default.is_some()
    }

    /// is it more than the column's own default
    pub fn overrides_default(&self) -> bool {
        self.given == Given::Value || self.default.is_some()
    }
}

const NOT_SIMPLE: &str = "Views that do not select from a single table or view are not automatically updatable.";

/// One view, as something to update
pub(crate) struct Level {
    pub base: String,
    /// FROM ONLY
    only: bool,
    alias: String,
    /// its columns over the base relation's row, and why one is not updatable
    pub columns: Vec<(BExpr, Option<&'static str>)>,
    qual: Option<BExpr>,
    /// what its query needs, the base relation first
    pub needs: Vec<crate::acl::Need>,
}

/// view_query_is_auto_updatable(): the view's parts, or why it is not
fn analyze(cat: &Catalog, info: &SessionInfo, v: &View) -> PgResult<Result<Level, &'static str>> {
    let q = &v.query;
    let exprs = || q.targets.iter().filter_map(|t| if let SelectItem::Expr { expr, .. } = t { Some(expr) } else { None });
    let reason = if q.distinct || !q.distinct_on.is_empty() {
        "Views containing DISTINCT are not automatically updatable."
    } else if !q.group_by.is_empty() {
        "Views containing GROUP BY are not automatically updatable."
    } else if q.having.is_some() {
        "Views containing HAVING are not automatically updatable."
    } else if q.set_op.is_some() {
        "Views containing UNION, INTERSECT, or EXCEPT are not automatically updatable."
    } else if q.with.is_some() {
        "Views containing WITH are not automatically updatable."
    } else if q.limit.is_some() || q.offset.is_some() {
        "Views containing LIMIT or OFFSET are not automatically updatable."
    } else if exprs().any(contains_agg) {
        "Views that return aggregate functions are not automatically updatable."
    } else if exprs().any(contains_window) {
        "Views that return window functions are not automatically updatable."
    } else {
        ""
    };
    if !reason.is_empty() {
        return Ok(Err(reason));
    }
    let mut b = Binder::plain(cat, info);
    b.secure = true;
    b.reads_as(v.reads_as(&cat.sec));
    b.keep_virtual = true;
    let bound = b.bind_select(q).map_err(|mut e| {
        e.position = None;
        e
    })?;
    let needs = std::mem::take(&mut b.needs);
    let mut p = bound.plan;
    let (input, mut columns) = loop {
        match p {
            Plan::Trim { input, .. } | Plan::Sort { input, .. } | Plan::LockRows { input, .. } => p = *input,
            Plan::Project { input, exprs } => break (*input, exprs),
            _ => return Ok(Err(NOT_SIMPLE)),
        }
    };
    columns.truncate(v.columns.len());
    if columns.iter().any(crate::optimizer::has_set) {
        return Ok(Err("Views that return set-returning functions are not automatically updatable."));
    }
    let [FromItem::Table { name, alias, only, .. }] = q.from.as_slice() else { return Ok(Err(NOT_SIMPLE)) };
    let name = crate::names::settle(name);
    // tables come after system catalogs on the search path
    if crate::syscat::lookup(name).is_some() || cat.is_matview(name) || !(cat.tables.contains_key(name) || cat.views.contains_key(name)) {
        return Ok(Err(NOT_SIMPLE));
    }
    let qual = match input {
        Plan::Filter { qual, .. } => Some(qual),
        _ => None,
    };
    // a * stands for several columns, all of them plain
    let written: Vec<Option<&Expr>> = if q.targets.len() == columns.len() { q.targets.iter().map(|t| if let SelectItem::Expr { expr, .. } = t { Some(expr) } else { None }).collect() } else { vec![None; columns.len()] };
    let columns = columns
        .into_iter()
        .zip(written)
        .map(|(e, w)| {
            let why = match (&e, w) {
                (BExpr::Column(_), _) => None,
                (_, Some(Expr::ColumnRef(parts, _))) if parts.last().is_some_and(|c| ["tableoid", "ctid", "xmin", "xmax", "cmin", "cmax"].contains(&c.as_str())) => {
                    Some("View columns that refer to system columns are not updatable.")
                }
                (BExpr::Row(..), Some(Expr::ColumnRef(..))) => Some("View columns that return whole-row references are not updatable."),
                _ => Some("View columns that are not columns of their base relation are not updatable."),
            };
            (e, why)
        })
        .collect();
    Ok(Ok(Level { base: name.to_string(), only: *only, alias: alias.clone().unwrap_or_else(|| crate::names::bare(name).to_string()), columns, qual, needs }))
}

/// Can UPDATE set these columns of a view?
pub fn settable<'n>(cat: &Catalog, info: &SessionInfo, v: &View, mut names: impl Iterator<Item = &'n str>) -> PgResult<()> {
    let Some(name) = names.next() else { return Ok(()) };
    let why = match analyze(cat, info, v)? {
        Ok(l) => v.columns.iter().position(|c| c.0 == name).and_then(|i| l.columns.get(i)?.1).unwrap_or_default(),
        Err(why) => why,
    };
    Err(PgError::new(code::FEATURE_NOT_SUPPORTED, format!("cannot update column \"{name}\" of view \"{}\"", crate::names::bare(&v.name))).with_detail(why))
}

/// Why WITH CHECK OPTION cannot be used for a view, if so
pub fn not_updatable(cat: &Catalog, info: &SessionInfo, v: &View) -> PgResult<Option<&'static str>> {
    Ok(match analyze(cat, info, v)? {
        Err(why) => Some(why),
        Ok(l) if l.columns.iter().all(|c| c.1.is_some()) => Some("Views that have no updatable columns are not automatically updatable."),
        Ok(_) => None,
    })
}

/// error_view_not_updatable()
fn not_updatable_error(v: &View, cmd: Command, why: &str) -> PgError {
    let (what, doing, event) = match cmd {
        Command::Insert => ("insert into", "inserting into", "INSERT"),
        Command::Update => ("update", "updating", "UPDATE"),
        Command::Delete => ("delete from", "deleting from", "DELETE"),
    };
    PgError::new("55000", format!("cannot {what} view \"{}\"", v.name)).with_detail(why).with_hint(format!(
        "To enable {doing} the view, provide an INSTEAD OF {event} trigger or an unconditional ON {event} DO INSTEAD rule."
    ))
}

/// One view as the target of a command, for its privileges. None: its
/// triggers do what the command says
pub(crate) fn level(cat: &Catalog, info: &SessionInfo, v: &View, cmd: Command) -> PgResult<Option<Level>> {
    if instead_trigger(cat, v, cmd) {
        return Ok(None);
    }
    analyze(cat, info, v)?.map(Some).map_err(|why| not_updatable_error(v, cmd, why))
}

fn instead_trigger(cat: &Catalog, v: &View, cmd: Command) -> bool {
    let op = match cmd {
        Command::Insert => crate::trigger::Op::Insert,
        Command::Update => crate::trigger::Op::Update,
        Command::Delete => crate::trigger::Op::Delete,
    };
    crate::trigger::of(cat, v.oid).iter().any(|t| t.def.timing == crate::ast::TriggerTiming::InsteadOf && t.on(op))
}

/// The default of a view's column (ALTER VIEW ... SET DEFAULT)
pub fn view_default(cat: &Catalog, info: &SessionInfo, v: &View, i: usize) -> PgResult<Option<BExpr>> {
    let (name, ty) = &v.columns[i];
    let Some(d) = v.defaults.get(name) else { return Ok(None) };
    let mut b = Binder::plain(cat, info);
    b.push_empty_scope("DEFAULT expressions");
    let r = b.bind_scalar(d).and_then(|(e, t)| b.coerce_assign(e, &t, name, ty));
    r.map(Some).map_err(|mut e| {
        e.position = None;
        e
    })
}

impl Target<'_> {
    /// The statement is not about the table alone (without ONLY)
    pub fn with_family(&mut self, cat: &Catalog, info: &SessionInfo, only: bool) -> PgResult<()> {
        let only = if self.view { self.only } else { only };
        if only && !self.table.partitioned() || self.instead || !crate::analyze::has_children(cat, self.table) {
            return Ok(());
        }
        let t = self.table;
        let rel = Arc::new(Rel { alias: self.alias.clone(), name: t.name.clone(), system: false, cte: false, cols: crate::conflict::columns(t), barrier: false, pulled: 0, virt: None, keep: None, tlist: None, rule: false, parallel: 0, current: None });
        if only {
            // a partitioned table alone has no rows
            self.family = Some(Append { parts: vec![], rel, tag: Tag::Key, steps: vec![], removed: 0, joined: None, order: vec![], merge: false, within: false, arms: false, parallel: 0, alone: 0, places: vec![] });
            return Ok(());
        }
        if let Plan::Append(a) = crate::analyze::expand(cat, info, t, &rel, Tag::Key)? {
            self.family = Some(*a);
        }
        Ok(())
    }
}

/// rewriteTargetView(), down to the base table. `items` are the columns
/// the statement sets, as columns of `rel`; they come back as columns of
/// the table
pub fn resolve<'c>(cat: &'c Catalog, info: &SessionInfo, rel: TargetRel<'c>, cmd: Command, items: &mut Vec<InsertItem>) -> PgResult<Target<'c>> {
    let mut v = match rel {
        TargetRel::Table(table) => {
            // CheckValidResultRel()
            if table.matview.is_some() && !crate::matview::is_filled(table.oid) {
                return crate::pg_err!(code::WRONG_OBJECT_TYPE, "cannot change materialized view \"{}\"", crate::names::bare(&table.name));
            }
            let columns = crate::generated::target_map(cat, info, table)?;
            return Ok(Target { table, alias: crate::names::bare(&table.name).to_string(), columns, quals: vec![], checks: vec![], visible: vec![], policies: vec![], guards: vec![], conflict_policies: vec![], reader: None, instead: false, rows: None, view: false, only: false, family: None });
        }
        TargetRel::View(v) => v,
    };
    // the named view's columns, and conditions, over the row reached so far
    let mut columns: Vec<BExpr> = (0..v.columns.len()).map(BExpr::Column).collect();
    let mut quals: Vec<BExpr> = Vec::new();
    // those of views with security_barrier, the innermost last
    let mut barriers: Vec<BExpr> = Vec::new();
    let mut checks: Vec<(String, Option<BExpr>)> = Vec::new();
    let mut visible: Vec<(String, BExpr)> = Vec::new();
    let mut cascaded = false;
    loop {
        // view_has_instead_trigger()
        if let Some(table) = &v.target
            && instead_trigger(cat, v, cmd)
        {
            let checks = if cmd == Command::Delete { vec![] } else { checks.into_iter().filter_map(|(n, q)| q.map(|q| (n, q))).collect() };
            let barriers = barriers.into_iter().rev().enumerate().map(|(i, q)| policy::secure(i as u32, q));
            let quals = if cmd == Command::Insert { vec![] } else { barriers.chain(quals).collect() };
            return Ok(Target { table, alias: crate::names::bare(&v.name).to_string(), columns: Some(columns), quals, checks, visible, policies: vec![], guards: vec![], conflict_policies: vec![], reader: None, instead: true, rows: None, view: true, only: false, family: None });
        }
        let level = analyze(cat, info, v)?.map_err(|why| not_updatable_error(v, cmd, why))?;
        if cmd != Command::Delete && level.columns.iter().all(|c| c.1.is_some()) {
            return Err(not_updatable_error(v, cmd, "Views that have no updatable columns are not automatically updatable."));
        }
        if cmd == Command::Insert {
            // rewriteTargetListIU(): this view's defaults
            for (i, (name, _)) in v.columns.iter().enumerate() {
                if !v.defaults.contains_key(name) {
                    continue;
                }
                match items.iter_mut().find(|x| x.column == i) {
                    Some(x) if x.default.is_some() => {}
                    Some(x) => x.default = view_default(cat, info, v, i)?,
                    None => items.push(InsertItem { given: Given::Value, source: None, default: view_default(cat, info, v, i)?, column: i }),
                }
            }
        }
        // view_cols_are_auto_updatable(): in the view's column order
        if let Some((i, why)) = level.columns.iter().enumerate().find_map(|(i, c)| c.1.filter(|_| items.iter().any(|x| x.column == i)).map(|w| (i, w))) {
            let what = if cmd == Command::Insert { "insert into" } else { "update" };
            return Err(PgError::new(code::FEATURE_NOT_SUPPORTED, format!("cannot {what} column \"{}\" of view \"{}\"", v.columns[i].0, v.name)).with_detail(why));
        }
        let map: Vec<BExpr> = level.columns.into_iter().map(|c| c.0).collect();
        for x in items.iter_mut() {
            if let BExpr::Column(c) = &map[x.column] {
                x.column = *c;
            }
        }
        let below = |e: BExpr| substitute(&e, &map);
        columns = columns.into_iter().map(below).collect();
        quals = quals.into_iter().map(below).collect();
        barriers = barriers.into_iter().map(below).collect();
        checks = checks.into_iter().map(|(n, q)| (n, q.map(below))).collect();
        visible = visible.into_iter().map(|(n, q)| (n, below(q))).collect();
        // a cascaded check option covers the views below
        let own = v.check_option.as_deref();
        if own.is_some() || cascaded {
            cascaded |= own.is_some_and(|c| !c.eq_ignore_ascii_case("local"));
            checks.insert(0, (v.name.clone(), level.qual.clone()));
        }
        if let Some(q) = level.qual {
            visible.insert(0, (v.name.clone(), q.clone()));
            if v.is_barrier() { &mut barriers } else { &mut quals }.push(q);
        }
        match TargetRel::open(cat, &level.base)? {
            TargetRel::View(next) => v = next,
            TargetRel::Table(table) => {
                // two columns of the view may be the same one of the table
                for (i, x) in items.iter().enumerate() {
                    if x.has_value() && items[..i].iter().any(|y| y.has_value() && y.column == x.column) {
                        return Err(PgError::new(code::SYNTAX_ERROR, format!("multiple assignments to same column \"{}\"", table.columns[x.column].name)));
                    }
                }
                let mut checks: Vec<(String, BExpr)> = if cmd == Command::Delete { vec![] } else { checks.into_iter().filter_map(|(n, q)| q.map(|q| (n, q))).collect() };
                let barriers = barriers.into_iter().rev().enumerate().map(|(i, q)| policy::secure(i as u32, q));
                let mut quals: Vec<BExpr> = if cmd == Command::Insert { vec![] } else { barriers.chain(quals).collect() };
                // (the ctid that a view shows comes after the columns)
                let n = table.columns.len();
                columns.iter_mut().chain(&mut quals).chain(checks.iter_mut().map(|c| &mut c.1)).chain(visible.iter_mut().map(|c| &mut c.1)).for_each(|e| *e = e.transform(&mut |x| matches!(x, BExpr::Column(c) if *c >= n).then_some(BExpr::Ctid)));
                if let Some(map) = crate::generated::target_map(cat, info, table)? {
                    columns.iter_mut().chain(&mut quals).chain(checks.iter_mut().map(|c| &mut c.1)).chain(visible.iter_mut().map(|c| &mut c.1)).for_each(|e| *e = substitute(e, &map));
                }
                return Ok(Target { table, alias: level.alias, columns: Some(columns), quals, checks, visible, policies: vec![], guards: vec![], conflict_policies: vec![], reader: v.reads_as(&cat.sec), instead: false, rows: None, view: true, only: level.only, family: None });
            }
        }
    }
}

pub const EVENT_UPDATE: i32 = 1 << 2;
pub const EVENT_INSERT: i32 = 1 << 3;
pub const EVENT_DELETE: i32 = 1 << 4;
const ALL_EVENTS: i32 = EVENT_UPDATE | EVENT_INSERT | EVENT_DELETE;

/// relation_is_updatable(): the events a relation supports, with only
/// these of its columns if given
pub fn updatable_events(cat: &Catalog, info: &SessionInfo, oid: u32, triggers: bool, only: Option<&[usize]>) -> i32 {
    // unconditional DO INSTEAD rules
    let mut own = 0;
    for r in crate::rules::of(cat, oid).iter().filter(|r| r.def.instead && r.def.qual.is_none()) {
        own |= match r.def.event {
            crate::ast::RuleEvent::Insert => EVENT_INSERT,
            crate::ast::RuleEvent::Update => EVENT_UPDATE,
            _ => EVENT_DELETE,
        };
    }
    if let Some(t) = cat.table_by_oid(oid) {
        return if t.matview.is_some() { 0 } else { ALL_EVENTS };
    }
    let Some(v) = cat.views.values().find(|v| v.oid == oid) else { return 0 };
    // INSTEAD OF triggers for all of them, or none of this
    for (cmd, bit) in [(Command::Insert, EVENT_INSERT), (Command::Update, EVENT_UPDATE), (Command::Delete, EVENT_DELETE)] {
        if triggers && instead_trigger(cat, v, cmd) {
            own |= bit;
        }
    }
    if own == ALL_EVENTS {
        return own;
    }
    let Ok(Ok(level)) = analyze(cat, info, v) else { return own };
    let base: Vec<usize> = level
        .columns
        .iter()
        .enumerate()
        .filter(|(i, _)| only.is_none_or(|o| o.contains(i)))
        .filter_map(|(_, (e, why))| match e {
            BExpr::Column(c) if why.is_none() => Some(*c),
            _ => None,
        })
        .collect();
    let events = if base.is_empty() { EVENT_DELETE } else { ALL_EVENTS };
    match cat.views.get(&level.base) {
        Some(b) => own | (events & updatable_events(cat, info, b.oid, triggers, Some(&base))),
        None => own | events,
    }
}

/// pg_column_is_updatable()
pub fn column_is_updatable(cat: &Catalog, info: &SessionInfo, oid: u32, attnum: i64, triggers: bool) -> bool {
    let need = EVENT_UPDATE | EVENT_DELETE;
    attnum > 0 && updatable_events(cat, info, oid, triggers, Some(&[attnum as usize - 1])) & need == need
}

// ----------------------------------------------------------------------
// Substitution (ReplaceVarsFromTargetList)
// ----------------------------------------------------------------------

/// What takes the place of a column reference or other leaf, given the
/// number of query levels between it and the expression's own row
type Leaf<'f> = dyn Fn(&BExpr, usize) -> Option<BExpr> + 'f;

/// Replace the columns of the row `e` is evaluated on by `map`, also in
/// the subqueries inside it
pub fn substitute(e: &BExpr, map: &[BExpr]) -> BExpr {
    rewrite_row(e, &|x, depth| match x {
        BExpr::Column(i) if depth == 0 => Some(map[*i].clone()),
        BExpr::OuterColumn { levels_up, index } if depth > 0 && *levels_up == depth => Some(sink(&map[*index], depth)),
        _ => None,
    })
}

/// The columns of the row renumbered, also in the subqueries that read them
pub fn move_columns(e: &BExpr, m: &dyn Fn(usize) -> usize) -> BExpr {
    rewrite_row(e, &|x, depth| match x {
        BExpr::Column(i) if depth == 0 => Some(BExpr::Column(m(*i))),
        BExpr::OuterColumn { levels_up, index } if depth > 0 && *levels_up == depth => Some(BExpr::OuterColumn { levels_up: *levels_up, index: m(*index) }),
        _ => None,
    })
}

/// rewrite() for what the row alone matters to: subqueries that do not read
/// it stay the same ones
fn rewrite_row(e: &BExpr, leaf: &Leaf) -> BExpr {
    e.transform(&mut |x| match x {
        BExpr::SubLink { kind, plan, test, negated } if !crate::analyze::is_correlated(plan) => Some(BExpr::SubLink { kind: *kind, plan: plan.clone(), test: test.as_ref().map(|t| Box::new(rewrite_row(t, leaf))), negated: *negated }),
        x @ BExpr::SubLink { .. } => Some(rewrite(x, 0, leaf)),
        x => leaf(x, 0),
    })
}

/// The columns of the row that an expression reads, itself or in the
/// subqueries inside it
pub fn row_columns(e: &BExpr) -> std::collections::BTreeSet<usize> {
    let seen = std::cell::RefCell::new(std::collections::BTreeSet::new());
    rewrite_row(e, &|x, depth| {
        match x {
            BExpr::Column(i) if depth == 0 => drop(seen.borrow_mut().insert(*i)),
            BExpr::OuterColumn { levels_up, index } if depth > 0 && *levels_up == depth => drop(seen.borrow_mut().insert(*index)),
            _ => {}
        }
        None
    });
    seen.into_inner()
}

/// An expression of a subquery as one of the query around it: `row` has the
/// places of the subquery's columns there
pub fn lift(e: &BExpr, row: &[BExpr]) -> BExpr {
    rewrite(e, 0, &|x, depth| match x {
        BExpr::Column(i) if depth == 0 => Some(row[*i].clone()),
        BExpr::OuterColumn { levels_up: 1, index } if depth == 0 => Some(BExpr::Column(*index)),
        BExpr::OuterColumn { levels_up, index } if depth > 0 && *levels_up == depth => Some(sink(&row[*index], depth)),
        BExpr::OuterColumn { levels_up, index } if *levels_up > depth => Some(BExpr::OuterColumn { levels_up: levels_up - 1, index: *index }),
        _ => None,
    })
}

/// An expression moved `by` query levels down
fn sink(e: &BExpr, by: usize) -> BExpr {
    rewrite(e, 0, &|x, depth| match x {
        BExpr::Column(i) if depth == 0 => Some(BExpr::OuterColumn { levels_up: by, index: *i }),
        BExpr::OuterColumn { levels_up, index } if *levels_up >= depth.max(1) => Some(BExpr::OuterColumn { levels_up: levels_up + by, index: *index }),
        _ => None,
    })
}

/// An expression one query level further down: `f` says what its columns are
/// there
pub(crate) fn below(e: &BExpr, f: &dyn Fn(usize) -> BExpr) -> BExpr {
    rewrite(e, 0, &|x, depth| match x {
        BExpr::Column(i) if depth == 0 => Some(f(*i)),
        BExpr::OuterColumn { levels_up, index } if *levels_up > depth => Some(BExpr::OuterColumn { levels_up: levels_up + 1, index: *index }),
        _ => None,
    })
}

fn rewrite(e: &BExpr, depth: usize, leaf: &Leaf) -> BExpr {
    rewrite_all(e, depth, leaf, &|_, _| None)
}

/// What takes the place of a plan node (None: it stays), given the depth of
/// its query
type Node<'f> = dyn Fn(&Plan, usize) -> Option<Plan> + 'f;

fn rewrite_all(e: &BExpr, depth: usize, leaf: &Leaf, node: &Node) -> BExpr {
    e.transform(&mut |x| match x {
        BExpr::SubLink { kind, plan, test, negated } => Some(BExpr::SubLink {
            kind: *kind,
            plan: Arc::new(Query { plan: rewrite_plans(&plan.plan, depth + 1, leaf, node), columns: plan.columns.clone() }),
            test: test.as_ref().map(|t| Box::new(rewrite_all(t, depth, leaf, node))),
            negated: *negated,
        }),
        x => leaf(x, depth),
    })
}

/// The plan of an analyzed (not yet optimized) subquery
pub(crate) fn rewrite_plan(p: &Plan, depth: usize, leaf: &Leaf) -> Plan {
    rewrite_plans(p, depth, leaf, &|_, _| None)
}

pub(crate) fn rewrite_plans(p: &Plan, depth: usize, leaf: &Leaf, node: &Node) -> Plan {
    if let Some(new) = node(p, depth) {
        return new;
    }
    let e = |x: &BExpr| rewrite_all(x, depth, leaf, node);
    let es = |v: &[BExpr]| v.iter().map(e).collect::<Vec<BExpr>>();
    let b = |p: &Plan| Box::new(rewrite_plans(p, depth, leaf, node));
    let keys = |k: &[SortKey]| k.iter().map(|k| SortKey { expr: e(&k.expr), ..k.clone() }).collect::<Vec<_>>();
    let method = |m: &Method| match m {
        Method::Merge(m) => Method::Merge(std::sync::Arc::new(Merge { keys: m.keys.iter().map(|k| MergeKey { left: e(&k.left), right: e(&k.right), desc: k.desc }).collect(), keep: m.keep, unique: m.unique, tlist: m.tlist.clone() })),
        m => m.clone(),
    };
    let bound = |b: &Option<(BExpr, bool)>| b.as_ref().map(|(x, inclusive)| (e(x), *inclusive));
    match p {
        Plan::Result | Plan::SeqScan { .. } | Plan::Values { .. } | Plan::WorkTableScan { .. } | Plan::CteScan { .. } => p.clone(),
        Plan::With { ctes, input } => Plan::With { ctes: ctes.iter().map(|c| WithQuery { query: Arc::new(Query { plan: rewrite_plans(&c.query.plan, depth + 1, leaf, node), columns: c.query.columns.clone() }), ..c.clone() }).collect(), input: b(input) },
        Plan::Append(a) => {
            let mut a = a.clone();
            a.parts.iter_mut().for_each(|p| p.plan = rewrite_plans(&p.plan, depth, leaf, node));
            a.steps.iter_mut().for_each(|s| s.quals = es(&s.quals));
            a.order.iter_mut().for_each(|k| k.expr = e(&k.expr));
            Plan::Append(a)
        }
        Plan::SubqueryScan { query, rel } => {
            Plan::SubqueryScan { query: Box::new(Query { plan: rewrite_plans(&query.plan, depth + 1, leaf, node), columns: query.columns.clone() }), rel: rel.clone() }
        }
        Plan::NestLoop { join, left, right, qual, left_width, right_width, method: m } => {
            Plan::NestLoop { join: *join, left: b(left), right: b(right), qual: qual.as_ref().map(e), left_width: *left_width, right_width: *right_width, method: method(m) }
        }
        Plan::Lateral { join, left, right, qual, base, left_width, right_width } => {
            Plan::Lateral { join: *join, left: b(left), right: b(right), qual: qual.as_ref().map(e), base: *base, left_width: *left_width, right_width: *right_width }
        }
        Plan::Filter { input, qual } => Plan::Filter { input: b(input), qual: e(qual) },
        Plan::OneTimeFilter { input, qual } => Plan::OneTimeFilter { input: b(input), qual: e(qual) },
        Plan::Agg { input, group_keys, sets, aggs, how } => Plan::Agg {
            how: how.clone(),
            sets: sets.clone(),
            input: b(input),
            group_keys: es(group_keys),
            aggs: aggs.iter().map(|a| AggSpec { direct: es(&a.direct), args: es(&a.args), filter: a.filter.as_ref().map(e), order: keys(&a.order), ..a.clone() }).collect(),
        },
        Plan::WindowAgg { input, windows, funcs, sorted } => {
            let bound = |f: &FrameBoundSpec| match f {
                FrameBoundSpec::Preceding(x) => FrameBoundSpec::Preceding(e(x)),
                FrameBoundSpec::Following(x) => FrameBoundSpec::Following(e(x)),
                f => f.clone(),
            };
            Plan::WindowAgg {
                sorted: *sorted,
                input: b(input),
                windows: windows
                    .iter()
                    .map(|w| WindowClause {
                        name: w.name.clone(),
                        partition: es(&w.partition),
                        order: keys(&w.order),
                        run: es(&w.run),
                        frame: WindowFrame { start: bound(&w.frame.start), end: bound(&w.frame.end), ..w.frame.clone() },
                    })
                    .collect(),
                funcs: funcs.iter().map(|f| WinFunc { args: es(&f.args), filter: f.filter.as_ref().map(e), ..f.clone() }).collect(),
            }
        }
        Plan::Project { input, exprs } => Plan::Project { input: b(input), exprs: es(exprs) },
        Plan::Unique { input, width } => Plan::Unique { input: b(input), width: *width },
        Plan::DistinctOn { input, keys, sorted } => Plan::DistinctOn { input: b(input), keys: keys.clone(), sorted: *sorted },
        Plan::Sort { input, keys: k, presorted, keep } => Plan::Sort { input: b(input), keys: keys(k), presorted: *presorted, keep: keep.clone() },
        Plan::Limit { input, limit, offset } => Plan::Limit { input: b(input), limit: limit.as_ref().map(e), offset: offset.as_ref().map(e) },
        Plan::SetOp { op, all, left, right, by } => Plan::SetOp { op: *op, all: *all, left: b(left), right: b(right), by: *by },
        Plan::ValuesScan { rows } => Plan::ValuesScan { rows: rows.iter().map(|r| es(r)).collect() },
        Plan::FunctionScan { func, args, ordinality, rel } => Plan::FunctionScan { func: *func, args: es(args), ordinality: *ordinality, rel: rel.clone() },
        Plan::LateralFunction { left, func, args, ordinality, qual, outer, width, rel } => Plan::LateralFunction {
            left: b(left),
            func: *func,
            args: es(args),
            ordinality: *ordinality,
            qual: qual.as_ref().map(e),
            outer: *outer,
            width: *width,
            rel: rel.clone(),
        },
        Plan::Trim { input, width } => Plan::Trim { input: b(input), width: *width },
        Plan::LockRows { input, marks, alone } => Plan::LockRows { input: b(input), marks: marks.clone(), alone: *alone },
        Plan::RecursiveUnion { id, all, nonrec, rec } => Plan::RecursiveUnion { id: *id, all: *all, nonrec: b(nonrec), rec: b(rec) },
        Plan::IndexScan { table, index, ranges, rel, order, only, tree } => {
            let ranges = ranges.iter().map(|r| r.map(&e)).collect();
            Plan::IndexScan { table: table.clone(), index: index.clone(), ranges, rel: rel.clone(), order: *order, only: *only, tree: tree.as_ref().map(|t| Arc::new(t.map(&e))) }
        }
        Plan::Gather(g) => Plan::Gather(Box::new(crate::plan::Gather { input: rewrite_plans(&g.input, depth, leaf, node), merge: g.merge.as_ref().map(|k| k.iter().map(|k| SortKey { expr: e(&k.expr), ..k.clone() }).collect()), ..(**g).clone() })),
        Plan::PartNestLoop(j) => Plan::PartNestLoop(Box::new(crate::plan::PartNestLoop {
            left: rewrite_plans(&j.left, depth, leaf, node),
            right: Query { plan: rewrite_plans(&j.right.plan, depth + 1, leaf, node), columns: j.right.columns.clone() },
            memo: j.memo.as_ref().map(|m| Arc::new(Memo { keys: es(&m.keys), ..(**m).clone() })),
            given: j.given.as_ref().map(e),
            qual: j.qual.as_ref().map(e),
            tlist: j.tlist.clone(),
            loops: j.loops.clone(),
            ..**j
        })),
        Plan::IndexNestLoop { join, left, table, index, keys, lower, upper, search, own, memo, qual, left_width, right_width, rel, bitmap, unique, tlist, only, loops } => Plan::IndexNestLoop {
            join: *join,
            left: b(left),
            table: table.clone(),
            index: index.clone(),
            keys: keys.iter().map(|k| es(k)).collect(),
            lower: bound(lower),
            upper: bound(upper),
            search: search.iter().map(|s| crate::gist::SearchExpr { value: e(&s.value), ..s.clone() }).collect(),
            own: own.as_ref().map(e),
            memo: memo.as_ref().map(|m| std::sync::Arc::new(Memo { keys: es(&m.keys), ..(**m).clone() })),
            qual: qual.as_ref().map(e),
            left_width: *left_width,
            right_width: *right_width,
            rel: rel.clone(),
            bitmap: *bitmap,
            unique: *unique,
            tlist: tlist.clone(),
            only: *only,
            loops: *loops,
        },
    }
}

/// A query `by` levels further down
pub(crate) fn deeper(q: &Query, by: usize) -> Query {
    if by == 0 {
        return q.clone();
    }
    let leaf = |x: &BExpr, depth: usize| match x {
        BExpr::OuterColumn { levels_up, index } if *levels_up > depth => Some(BExpr::OuterColumn { levels_up: levels_up + by, index: *index }),
        _ => None,
    };
    let node = |p: &Plan, depth: usize| match p {
        Plan::CteScan { id, up, correlated, rows, rel } if *up > depth => Some(Plan::CteScan { id: *id, up: up + by, correlated: *correlated, rows: *rows, rel: rel.clone() }),
        _ => None,
    };
    Query { plan: rewrite_plans(&q.plan, 0, &leaf, &node), columns: q.columns.clone() }
}

/// The plan with something else for the scans of a WITH query: `f` gets
/// each one's `up` and relation
pub(crate) fn replace_scans(p: &Plan, of: usize, f: &dyn Fn(usize, &Arc<crate::plan::Rel>) -> Plan) -> Plan {
    rewrite_plans(p, 0, &|_, _| None, &|p, _| match p {
        Plan::CteScan { id, up, rel, .. } if *id == of => Some(f(*up, rel)),
        _ => None,
    })
}

/// The lateral references of the plan of a FROM item to the first `limit`
/// columns of the row they see: `f` says what takes their places, over that
/// row
pub fn map_lateral(p: &Plan, limit: usize, f: &dyn Fn(usize) -> BExpr) -> Plan {
    let on = |p: &Plan| Box::new(map_lateral(p, limit, f));
    match p {
        Plan::SubqueryScan { query, rel } => {
            let plan = rewrite_plan(&query.plan, 1, &|x, depth| match x {
                BExpr::OuterColumn { levels_up, index } if *levels_up == depth && *index < limit => Some(sink(&f(*index), depth)),
                _ => None,
            });
            Plan::SubqueryScan { query: Box::new(Query { plan, columns: query.columns.clone() }), rel: rel.clone() }
        }
        Plan::FunctionScan { func, args, ordinality, rel } => {
            let args = args
                .iter()
                .map(|e| {
                    rewrite(e, 0, &|x, depth| match x {
                        BExpr::Column(i) if depth == 0 && *i < limit => Some(f(*i)),
                        BExpr::OuterColumn { levels_up, index } if depth > 0 && *levels_up == depth && *index < limit => Some(sink(&f(*index), depth)),
                        _ => None,
                    })
                })
                .collect();
            Plan::FunctionScan { func: *func, args, ordinality: *ordinality, rel: rel.clone() }
        }
        Plan::Lateral { join, left, right, qual, base, left_width, right_width } => Plan::Lateral {
            join: *join,
            left: on(left),
            right: Box::new(map_lateral(right, limit.min(*base), f)),
            qual: qual.clone(),
            base: *base,
            left_width: *left_width,
            right_width: *right_width,
        },
        Plan::LateralFunction { left, func, args, ordinality, qual, outer, width, rel } => {
            Plan::LateralFunction { left: on(left), func: *func, args: args.clone(), ordinality: *ordinality, qual: qual.clone(), outer: *outer, width: *width, rel: rel.clone() }
        }
        Plan::NestLoop { join, left, right, qual, left_width, right_width, method } => {
            Plan::NestLoop { join: *join, left: on(left), right: on(right), qual: qual.clone(), left_width: *left_width, right_width: *right_width, method: method.clone() }
        }
        Plan::Filter { input, qual } => Plan::Filter { input: on(input), qual: qual.clone() },
        Plan::Project { input, exprs } => Plan::Project { input: on(input), exprs: exprs.clone() },
        p => p.clone(),
    }
}

/// Where the columns that LATERAL items read are numbered from, in a plan
/// that the join planner has not found a place for yet. Such a reference is
/// one to the query above, as it will be when the item runs below a join
/// (in WebAssembly usize has 32 bits: room for 16 million columns, and for 255
/// planners within each other)
const MARK: usize = 1 << if usize::BITS == 64 { 40 } else { 24 };

/// The column that a reference is marked with. (Those of a planner further
/// out have a higher number, see hide_marks())
fn mark_of(index: usize) -> Option<usize> {
    index.checked_sub(MARK).filter(|c| *c < MARK)
}

/// The plan of an item for the planner of its own subqueries, to which these
/// references are like others to the queries around it; and back
pub(crate) fn hide_marks(p: &Plan, hide: bool) -> Plan {
    rewrite_plan(p, 0, &|x, _| match x {
        BExpr::OuterColumn { levels_up, index } if hide && *index >= MARK => Some(BExpr::OuterColumn { levels_up: *levels_up, index: index + MARK }),
        BExpr::OuterColumn { levels_up, index } if !hide && *index >= 2 * MARK => Some(BExpr::OuterColumn { levels_up: *levels_up, index: index - MARK }),
        _ => None,
    })
}

/// An expression over the columns of the join planner, for the plan of an
/// item that reads them
pub(crate) fn mark(e: &BExpr) -> BExpr {
    rewrite_row(e, &|x, depth| match x {
        BExpr::Column(i) if depth == 0 => Some(marked(*i)),
        BExpr::OuterColumn { levels_up, index } if depth > 0 && *levels_up == depth => Some(BExpr::OuterColumn { levels_up: depth + 1, index: MARK + index }),
        _ => None,
    })
}

pub(crate) fn marked(column: usize) -> BExpr {
    BExpr::OuterColumn { levels_up: 1, index: MARK + column }
}

/// The opposite, for an expression that became one of the joins
pub(crate) fn unmark(e: &BExpr) -> BExpr {
    rewrite_row(e, &|x, depth| match x {
        BExpr::OuterColumn { levels_up, index } if mark_of(*index).is_some() && *levels_up == depth + 1 => Some(match depth {
            0 => BExpr::Column(index - MARK),
            _ => BExpr::OuterColumn { levels_up: depth, index: index - MARK },
        }),
        _ => None,
    })
}

/// The plan of a LATERAL subquery that becomes a part of the query around
/// it: `row` is what it sees
pub(crate) fn raise(p: &Plan, row: &[BExpr]) -> Plan {
    rewrite_plan(p, 0, &|x, depth| match x {
        BExpr::OuterColumn { levels_up, index } if *levels_up == depth + 1 && *index < MARK => Some(row.get(*index).map_or(BExpr::Const(Datum::Null), |e| sink(&mark(e), depth))),
        BExpr::OuterColumn { levels_up, index } if *levels_up > depth => Some(BExpr::OuterColumn { levels_up: levels_up - 1, index: *index }),
        _ => None,
    })
}

/// The plan of a subquery in a condition over the columns of the join
/// planner, for a scan of it that reads them
pub(crate) fn mark_query(p: &Plan) -> Plan {
    rewrite_plan(p, 1, &|x, depth| match x {
        BExpr::OuterColumn { levels_up, index } if *levels_up == depth && *index < MARK => Some(BExpr::OuterColumn { levels_up: depth + 1, index: MARK + index }),
        _ => None,
    })
}

/// The columns that an item reads, in the order that it names them
pub(crate) fn marks(p: &Plan) -> Vec<usize> {
    let seen = std::cell::RefCell::new(Vec::new());
    rewrite_plan(p, 0, &|x, depth| {
        if let BExpr::OuterColumn { levels_up, index } = x
            && mark_of(*index).is_some()
            && *levels_up == depth + 1
            && !seen.borrow().contains(&(index - MARK))
        {
            seen.borrow_mut().push(index - MARK);
        }
        None
    });
    seen.into_inner()
}

/// The columns of the query above that a query reads
pub(crate) fn outer_refs(p: &Plan) -> std::collections::BTreeSet<usize> {
    let seen = std::cell::RefCell::new(std::collections::BTreeSet::new());
    rewrite_plan(p, 0, &|x, depth| {
        if let BExpr::OuterColumn { levels_up, index } = x
            && *levels_up == depth + 1
        {
            seen.borrow_mut().insert(*index);
        }
        None
    });
    seen.into_inner()
}

/// The same item where those columns are other expressions
pub(crate) fn move_marks(p: &Plan, f: &dyn Fn(usize) -> BExpr) -> Plan {
    rewrite_plan(p, 0, &|x, depth| match x {
        BExpr::OuterColumn { levels_up, index } if mark_of(*index).is_some() && *levels_up == depth + 1 => Some(sink(&mark(&f(index - MARK)), depth)),
        _ => None,
    })
}

/// The inner side of a join, as a query below it: the columns of the outer
/// side that it reads are found there. Those of joins further out stay
/// marked
pub(crate) fn under(p: &Plan, left: &[usize]) -> Plan {
    let leaf = |x: &BExpr, depth: usize| match x {
        BExpr::OuterColumn { levels_up, index } if *levels_up > depth => Some(match mark_of(*index).and_then(|c| left.iter().position(|l| *l == c)) {
            Some(i) => BExpr::OuterColumn { levels_up: depth + 1, index: i },
            None => BExpr::OuterColumn { levels_up: levels_up + 1, index: *index },
        }),
        _ => None,
    };
    let node = |p: &Plan, depth: usize| match p {
        Plan::CteScan { id, up, correlated, rows, rel } if *up > depth => Some(Plan::CteScan { id: *id, up: up + 1, correlated: *correlated, rows: *rows, rel: rel.clone() }),
        _ => None,
    };
    rewrite_plans(p, 0, &leaf, &node)
}

/// Does a plan read a WITH query from further out?
pub(crate) fn reads_with(p: &Plan) -> bool {
    let found = std::cell::Cell::new(false);
    rewrite_plans(p, 0, &|_, _| None, &|p, depth| {
        found.set(found.get() || matches!(p, Plan::CteScan { up, .. } if *up > depth) || matches!(p, Plan::WorkTableScan { .. }));
        None
    });
    found.get()
}

/// The columns that the lateral references of a FROM item's plan are to
pub fn lateral_columns(p: &Plan) -> std::collections::BTreeSet<usize> {
    let seen = std::cell::RefCell::new(std::collections::BTreeSet::new());
    map_lateral(p, usize::MAX, &|i| {
        seen.borrow_mut().insert(i);
        BExpr::Column(i)
    });
    seen.into_inner()
}
