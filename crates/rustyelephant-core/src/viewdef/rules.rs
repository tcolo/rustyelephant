//! Rules, analyzed for ruleutils.rs: INSERT, UPDATE and DELETE in the shape
//! of PostgreSQL's Query tree.
//!
//! Portions Copyright (c) 1996-2026, PostgreSQL Global Development Group
//! Portions Copyright (c) 1994, Regents of the University of California

use super::{Analyzer, DQuery, Level, unsupported};
use crate::analyze::SessionInfo;
use crate::ast::{self, ConflictAction, Expr, InsertSource, Loc, Returning, SelectItem, SelectStmt, Statement, UpdateStmt, WithClause};
use crate::catalog::Catalog;
use crate::error::PgResult;
use crate::nodes::{CoercionForm, Node, expr_type};
use crate::parse_expr::Transformer;
use crate::pgcat::parse_coerce::CoercionContext;
use crate::types::DataType;

/// What a Query that changes data has besides that of a SELECT; its FROM,
/// WHERE and RETURNING list (as the target list) are where a SELECT has
/// its own
#[derive(Debug, Clone)]
pub struct DChange {
    pub table: String,
    pub only: bool,
    pub alias: Option<String>,
    pub kind: DKind,
    /// of RETURNING WITH (OLD AS a, NEW AS b)
    pub aliases: Vec<(bool, String)>,
}

#[derive(Debug, Clone)]
pub enum DKind {
    Insert { columns: Vec<DCol>, overriding: Option<bool>, source: DSource, conflict: Option<Box<DConflict>> },
    Update(Vec<DSet>),
    Delete,
    /// what is in FROM is behind USING
    Merge { on: Node, when: Vec<DWhen> },
    Nothing,
}

/// MergeAction
#[derive(Debug, Clone)]
pub struct DWhen {
    pub kind: ast::MatchKind,
    pub quals: Option<Node>,
    pub action: DKind,
}

/// A column that gets a value, or a part of it (processIndirection())
#[derive(Debug, Clone)]
pub struct DCol {
    pub name: String,
    pub path: Vec<DPart>,
}

#[derive(Debug, Clone)]
pub enum DPart {
    Sub(ast::Sub<Node>),
    Field(String),
}

#[derive(Debug, Clone)]
pub enum DSource {
    Default,
    /// one row; None: DEFAULT
    Row(Vec<Option<Node>>),
    Rows(Vec<Vec<Option<Node>>>),
    Query(Box<DQuery>),
}

/// SET columns = value (None: DEFAULT), or a subquery's columns
#[derive(Debug, Clone)]
pub struct DSet {
    pub columns: Vec<DCol>,
    pub value: Option<Node>,
    pub query: Option<Box<DQuery>>,
}

#[derive(Debug, Clone)]
pub struct DConflict {
    /// with collation and operator class
    pub elems: Vec<(Node, Option<String>, Option<String>)>,
    pub arbiter_where: Option<Node>,
    pub constraint: Option<String>,
    pub set: Vec<DSet>,
    pub quals: Option<Node>,
    pub action: ConflictAction,
    pub lock: Option<ast::LockStrength>,
}

type Cols = Vec<(String, String, DataType)>;

/// The columns of OLD and NEW, and the names under which these are printed
fn old_new(a: &mut Analyzer, table: &str) -> PgResult<Vec<(String, String)>> {
    let columns = a.relation_columns(table)?;
    let cols: Cols = ["old", "new"].iter().flat_map(|r| columns.iter().map(|(n, t)| (r.to_string(), n.clone(), t.clone()))).collect();
    let vars = cols.iter().map(|c| (c.0.clone(), c.1.clone())).collect();
    let row = a.cat.tables.get(table).map(|t| t.oid).or_else(|| a.cat.views.get(table).map(|v| v.oid)).map(crate::pgtype::row_type);
    // (they are only there by their full names)
    let hidden = (0..cols.len()).collect();
    let row_types = row.into_iter().flat_map(|t| [("old".to_string(), t), ("new".to_string(), t)]).collect();
    a.levels.push(Level { cols, row_types, hidden, ..Default::default() });
    a.depth = 1;
    Ok(vars)
}

/// make_ruledef(). None: something in it cannot be analyzed
fn deparsed(cat: &Catalog, sess: &SessionInfo, r: &crate::rules::Rule, table: &str, pretty: bool) -> PgResult<String> {
    let mut a = Analyzer::new(cat, sess);
    let vars = old_new(&mut a, table)?;
    let qual = r.def.qual.as_ref().map(|q| a.transform(q)).transpose()?;
    a.rule_top = 2;
    let actions = r.def.actions.iter().map(|s| a.action(s)).collect::<PgResult<Vec<_>>>()?;
    Ok(crate::ruleutils::ruledef(&r.def, table, vars, qual.as_ref(), &actions, std::mem::take(&mut a.subs), pretty))
}

pub fn ruledef(cat: &Catalog, sess: &SessionInfo, r: &crate::rules::Rule, table: &str, pretty: bool) -> Option<String> {
    match deparsed(cat, sess, r, table, pretty) {
        Ok(s) => Some(s),
        Err(e) => {
            if std::env::var_os("RE_DEBUG_VIEWDEF").is_some() {
                eprintln!("ruledef {}: {:?}", r.def.name, e);
            }
            Some(format!("{};", r.def.sql))
        }
    }
}

impl Analyzer<'_> {
    pub(super) fn action(&mut self, s: &Statement) -> PgResult<DQuery> {
        if let Statement::Select(q) = s {
            return self.query(q, None);
        }
        // get_utility_query_def()
        if let Statement::Notify { channel, payload } = s {
            let more = payload.as_ref().map_or(String::new(), |p| format!(", {}", crate::syscat::quote_literal(p)));
            return Ok(DQuery { notify: Some(format!("NOTIFY {}{more}", crate::pgcat::quote_identifier(channel))), ..Default::default() });
        }
        let outer = self.ctes.len();
        self.levels.push(Level::default());
        self.depth += 1;
        let r = self.with_queries(s.with()).and_then(|with| Ok((with, self.change(s)?)));
        self.depth -= 1;
        self.levels.pop();
        self.ctes.truncate(outer);
        let (ctes, mut q) = r?;
        q.recursive = s.with().is_some_and(|w: &WithClause| w.recursive);
        q.ctes = ctes;
        Ok(q)
    }

    /// transformInsertStmt(), transformUpdateStmt(), transformDeleteStmt()
    fn change(&mut self, s: &Statement) -> PgResult<DQuery> {
        let (table, alias, only, returning) = match s {
            Statement::Insert(i) => (&i.table, &i.alias, false, &i.returning),
            Statement::Update(u) => (&u.table, &u.alias, u.only, &u.returning),
            Statement::Delete(d) => (&d.table, &d.alias, d.only, &d.returning),
            Statement::Merge(m) => (&m.table, &m.alias, m.only, &m.returning),
            _ => return Err(unsupported("this action of a rule")),
        };
        let own = self.relation_columns(table)?;
        let name = alias.clone().unwrap_or_else(|| crate::names::bare(table).to_string());
        let mut cols: Cols = own.iter().map(|(n, t)| (name.clone(), n.clone(), t.clone())).collect();
        if let Some(oid) = self.cat.tables.get(table).map(|t| t.oid).or_else(|| self.cat.views.get(table).map(|v| v.oid)) {
            self.levels.last_mut().unwrap().row_types.push((name.clone(), crate::pgtype::row_type(oid)));
        }
        let mut q = DQuery { varprefix: true, ..Default::default() };
        let kind = match s {
            Statement::Insert(i) => {
                let (columns, source) = self.source(i, &own)?;
                let mut conflict = None;
                if let Some(c) = &i.on_conflict {
                    self.levels.last_mut().unwrap().cols = cols.clone();
                    let (mut elems, mut arbiter_where, mut constraint) = (Vec::new(), None, None);
                    if let Some(f) = &c.infer {
                        for e in &f.elems {
                            elems.push((self.transform(&e.expr)?, e.collation.clone(), e.opclass.clone()));
                        }
                        arbiter_where = f.where_clause.as_ref().map(|w| self.transform(w)).transpose()?;
                        constraint = f.constraint.clone();
                    }
                    let first = cols.len();
                    cols.extend(own.iter().map(|(n, t)| ("excluded".to_string(), n.clone(), t.clone())));
                    let l = self.levels.last_mut().unwrap();
                    l.cols = cols.clone();
                    l.hidden.extend(first..cols.len());
                    let set = self.set_list(&c.update, &own)?;
                    let quals = c.update.where_clause.as_ref().map(|w| self.transform(w)).transpose()?;
                    conflict = Some(Box::new(DConflict { elems, arbiter_where, constraint, set, quals, action: c.action, lock: c.lock }));
                }
                DKind::Insert { columns, overriding: i.overriding, source, conflict }
            }
            Statement::Update(u) => {
                self.other_tables(&u.from, &mut cols, &mut q)?;
                let set = self.set_list(u, &own)?;
                q.quals = u.where_clause.as_ref().map(|w| self.transform(w)).transpose()?;
                DKind::Update(set)
            }
            Statement::Delete(d) => {
                self.other_tables(&d.using, &mut cols, &mut q)?;
                q.quals = d.where_clause.as_ref().map(|w| self.transform(w)).transpose()?;
                DKind::Delete
            }
            Statement::Merge(m) => {
                self.other_tables(std::slice::from_ref(&m.source), &mut cols, &mut q)?;
                let on = self.transform(&m.on)?;
                let mut when = Vec::new();
                for w in &m.when {
                    let quals = w.condition.as_ref().map(|c| self.transform(c)).transpose()?;
                    let action = match &w.action {
                        ast::MergeAction::Insert(i) => {
                            self.in_merge = true;
                            let r = self.source(i, &own);
                            self.in_merge = false;
                            let (columns, source) = r?;
                            DKind::Insert { columns, overriding: i.overriding, source, conflict: None }
                        }
                        ast::MergeAction::Update(u) => DKind::Update(self.set_list(u, &own)?),
                        ast::MergeAction::Delete => DKind::Delete,
                        ast::MergeAction::Nothing => DKind::Nothing,
                    };
                    when.push(DWhen { kind: w.kind, quals, action });
                }
                DKind::Merge { on, when }
            }
            _ => return Err(unsupported("this action of a rule")),
        };
        if matches!(kind, DKind::Merge { .. }) {
            self.levels.last_mut().unwrap().hidden.insert(cols.len());
            cols.push((crate::analyze::MERGE.into(), "merge_action".into(), DataType::Text));
        }
        let aliases = self.returning(returning, &own, &mut cols, &mut q)?;
        let l = self.levels.last_mut().unwrap();
        q.windows = std::mem::take(&mut l.windows);
        q.names = cols.iter().map(|c| (c.0.trim_matches(['\0', '\u{1}']).to_string(), c.1.clone())).collect();
        q.item_of = (0..cols.len()).map(|i| l.item_of.get(&i).copied()).collect();
        q.change = Some(Box::new(DChange { table: table.clone(), only, alias: alias.clone(), kind, aliases }));
        Ok(q)
    }

    fn other_tables(&mut self, from: &[ast::FromItem], cols: &mut Cols, q: &mut DQuery) -> PgResult<()> {
        let mut n = 0;
        for f in from {
            let d = self.from_item(f, cols, &mut n)?;
            q.from.push(d);
        }
        self.levels.last_mut().unwrap().cols = cols.clone();
        Ok(())
    }

    /// transformAssignedExpr(); None: DEFAULT
    fn assigned(&mut self, e: &Expr, ty: &DataType) -> PgResult<Option<Node>> {
        if matches!(e, Expr::Default) {
            return Ok(None);
        }
        let n = self.transform(e)?;
        self.to_column(n, ty).map(Some)
    }

    fn to_column(&mut self, n: Node, ty: &DataType) -> PgResult<Node> {
        let from = expr_type(&n);
        if from == ty.oid() {
            return Ok(n);
        }
        Transformer { ps: self }.coerce_type(n, from, ty.oid(), -1, CoercionContext::Assignment, CoercionForm::ImplicitCast)
    }

    /// A column that gets a value, and the type for that
    fn target(&mut self, name: &str, path: &[Expr], own: &[(String, DataType)]) -> PgResult<(DCol, DataType)> {
        let mut ty = own.iter().find(|x| x.0 == *name).map(|x| x.1.clone()).ok_or_else(|| unsupported("a column that is not there"))?;
        let mut out = Vec::new();
        for p in path {
            let of = crate::pgtype::base_type(&ty);
            if let (Expr::Field { name, .. }, DataType::Composite(t)) = (p, &of) {
                ty = crate::pgtype::row_desc(*t).and_then(|d| d.iter().find(|c| c.0 == *name).map(|c| c.1.clone())).ok_or_else(|| unsupported("this field"))?;
                out.push(DPart::Field(name.clone()));
                continue;
            }
            let (Expr::Subscript { subs, .. }, DataType::Array(elem)) = (p, &of) else { return Err(unsupported("this part of a column")) };
            let slice = subs.iter().any(|s| s.slice);
            if !slice {
                ty = (**elem).clone();
            }
            for s in subs {
                let mut each = |e: &Option<Expr>| -> PgResult<Option<Node>> {
                    let Some(e) = e else { return Ok(None) };
                    let n = self.transform(e)?;
                    self.to_column(n, &DataType::Int4).map(Some)
                };
                out.push(DPart::Sub(ast::Sub { slice: s.slice, lower: each(&s.lower)?, upper: each(&s.upper)? }));
            }
        }
        Ok((DCol { name: name.to_string(), path: out }, ty))
    }

    fn source(&mut self, i: &ast::InsertStmt, own: &[(String, DataType)]) -> PgResult<(Vec<DCol>, DSource)> {
        let mut given = |n: usize| -> PgResult<Vec<(DCol, DataType)>> {
            if i.columns.is_empty() {
                return own.iter().take(n).map(|c| self.target(&c.0, &[], own)).collect();
            }
            i.columns.iter().enumerate().map(|(k, c)| self.target(c, i.indirection.get(k).map_or(&[], Vec::as_slice), own)).collect()
        };
        let targets = given(own.len())?;
        let names = |n: usize| targets.iter().take(n).map(|t| t.0.clone()).collect::<Vec<DCol>>();
        Ok(match &i.source {
            InsertSource::DefaultValues => (vec![], DSource::Default),
            InsertSource::Values(rows) => {
                let mut out = Vec::new();
                let mut n = 0;
                for r in rows {
                    let row = self.without_stars(r)?;
                    n = row.len();
                    if !i.columns.is_empty() && n != targets.len() || n > targets.len() {
                        return Err(unsupported("INSERT with other columns than values"));
                    }
                    let row = row.iter().zip(&targets).map(|(e, c)| self.assigned(e, &c.1)).collect::<PgResult<Vec<_>>>()?;
                    out.push(row);
                }
                // (what is DEFAULT in one row is not there, but for MERGE)
                match out.len() {
                    1 => {
                        let row = out.remove(0);
                        let keep: Vec<bool> = row.iter().map(|e| self.in_merge || e.is_some()).collect();
                        let columns = names(n).into_iter().zip(&keep).filter(|c| *c.1).map(|c| c.0).collect::<Vec<_>>();
                        let row: Vec<_> = row.into_iter().zip(&keep).filter(|c| *c.1).map(|c| c.0).collect();
                        if row.is_empty() { (vec![], DSource::Default) } else { (columns, DSource::Row(row)) }
                    }
                    _ => (names(n), DSource::Rows(out)),
                }
            }
            InsertSource::Select(s) => {
                self.keep_unknown = true;
                let top = if self.rule_top > 0 { std::mem::replace(&mut self.rule_top, 3) } else { 0 };
                let q = self.query(s, None);
                self.rule_top = top;
                let q = q?;
                (names(q.targets.len()), DSource::Query(Box::new(q)))
            }
        })
    }

    /// ExpandColumnRefStar() in a list of values
    pub(super) fn without_stars(&self, r: &[Expr]) -> PgResult<Vec<Expr>> {
        let mut row = Vec::new();
        for e in r {
            match e {
                Expr::ColumnRef(p, _) if p.len() == 2 && p[1] == "*" => {
                    let level = self.levels.iter().rev().find(|l| l.cols.iter().any(|c| c.0 == p[0])).ok_or_else(|| unsupported("this row"))?;
                    row.extend(level.cols.iter().filter(|c| c.0 == p[0]).map(|c| Expr::ColumnRef(vec![p[0].clone(), c.1.clone()], Loc::NONE)));
                }
                Expr::Field { name, .. } if name == "*" => return Err(unsupported("the fields of a row in VALUES")),
                e => row.push(e.clone()),
            }
        }
        Ok(row)
    }

    /// transformUpdateTargetList()
    fn set_list(&mut self, u: &UpdateStmt, own: &[(String, DataType)]) -> PgResult<Vec<DSet>> {
        let mut out = Vec::new();
        let mut skip = 0;
        for (k, (c, e)) in u.assignments.iter().enumerate() {
            if skip > 0 {
                skip -= 1;
                continue;
            }
            let path = |k: usize| u.subscripts.get(k).map_or(&[][..], Vec::as_slice);
            // SET (a, b) = (SELECT ...)
            if let Expr::ScalarSubquery(q, _) = e
                && let [ast::FromItem::Subquery { query, alias, col_aliases, .. }] = q.from.as_slice()
                && alias == "multi"
                && !u.multi.is_empty()
            {
                let columns = (k..k + col_aliases.len()).map(|k| Ok(self.target(&u.assignments[k].0, path(k), own)?.0)).collect::<PgResult<Vec<_>>>()?;
                skip = columns.len() - 1;
                let query = self.query(query, None)?;
                out.push(DSet { columns, value: None, query: Some(Box::new(query)) });
                continue;
            }
            let (column, ty) = self.target(c, path(k), own)?;
            out.push(DSet { columns: vec![column], value: self.assigned(e, &ty)?, query: None });
        }
        Ok(out)
    }

    /// transformReturningClause(): the list is that of a query
    fn returning(&mut self, r: &Returning, own: &[(String, DataType)], cols: &mut Cols, q: &mut DQuery) -> PgResult<Vec<(bool, String)>> {
        if r.is_empty() {
            return Ok(vec![]);
        }
        let mut aliases = Vec::new();
        let first = cols.len();
        for o in &r.options {
            aliases.push((o.new, o.alias.clone()));
            cols.extend(own.iter().map(|(n, t)| (o.alias.clone(), n.clone(), t.clone())));
        }
        let l = self.levels.last_mut().unwrap();
        l.hidden.extend(first..cols.len());
        l.cols = cols.clone();
        let list = SelectStmt { targets: r.items.clone(), ..Default::default() };
        for t in &list.targets {
            match t {
                SelectItem::Star(of, _) => {
                    let had = q.targets.len();
                    self.star_columns(t, cols, q);
                    // (the source of MERGE comes before its target)
                    if of.is_none() && cols.iter().any(|c| c.0 == crate::analyze::MERGE) {
                        q.targets[had..].sort_by_key(|t| matches!(t.0, Node::Var { index, .. } if index < own.len()));
                    }
                }
                SelectItem::Expr { expr, alias } => {
                    let n = self.transform(expr)?;
                    q.targets.push((n, alias.clone().unwrap_or_else(|| crate::analyze::figure_colname(expr))));
                }
            }
        }
        Ok(aliases)
    }
}

