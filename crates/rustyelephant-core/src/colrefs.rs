//! What the names in stored queries refer to, and how the queries follow
//! ALTER TABLE.
//!
//! PostgreSQL stores a view as a tree in which a column is a number
//! (Var.varattno), so that renaming, adding and dropping columns leaves its
//! meaning alone; ruleutils.c finds names for the columns when it prints the
//! view (set_relation_column_names()). Here a view is text. When the columns
//! of a relation change, each query that reads it is analyzed before and
//! after: where a name would mean something else, or nothing, the text gets
//! other names until everything in it refers to what it did.
//!
//! Portions Copyright (c) 1996-2026, PostgreSQL Global Development Group
//! Portions Copyright (c) 1994, Regents of the University of California

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashSet};

use crate::analyze::{Binder, SessionInfo, figure_colname};
use crate::ast::{AlterAction, Expr, FromItem, InsertStmt, JoinKind, Loc, SelectItem, Statement, UpdateStmt};
use crate::catalog::{Catalog, View};
use crate::error::{PgError, PgResult, code};
use crate::functions::{Body, Function};
use crate::names;
use crate::pg_err;
use crate::storage::{Storage, Txn};
use crate::types::DataType;

/// What a name was found to be
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum What {
    Column,
    /// the relation's whole row
    Row,
    /// JOIN ... USING, or NATURAL: a column of one side
    Join,
    /// a field of a composite value
    Field,
}

/// A name, and what it refers to
#[derive(Debug, Clone)]
pub struct Ref {
    pub what: What,
    /// levels up, and the place in the range table there
    pub at: (usize, usize),
    /// the relation, or that of the row type
    pub rel: Option<u32>,
    pub column: usize,
    /// what the query calls the relation; empty for a merged column
    pub alias: String,
    pub name: String,
    pub qualified: bool,
    pub loc: Option<usize>,
    /// a column of a join's alias: its place in Trace::joins
    pub join: Option<usize>,
}

/// What a column of a join's alias is
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Origin {
    /// of an item in the join, by its place there. (A merged column has no
    /// relation)
    Column(usize, Option<u32>, usize),
    /// of the alias of a join in it
    Join(usize, usize),
}

/// (a JOIN b ...) AS x
#[derive(Debug, Clone)]
pub struct JoinAlias {
    /// where the alias is
    pub loc: Option<usize>,
    pub names: Vec<String>,
    pub from: Vec<Origin>,
}

/// Binder::trace
#[derive(Debug, Clone, Default)]
pub struct Trace {
    /// the reference that is being looked up, as written
    pub at: Option<(Loc, Vec<String>)>,
    pub refs: Vec<Ref>,
    pub joins: Vec<JoinAlias>,
}

/// The places in a query's text that its tree does not have (see parser.rs)
#[derive(Debug, Default)]
pub struct Places {
    /// select list items without an alias, and where the next token is
    pub items: Vec<(usize, Expr)>,
    /// tables in FROM, and where the next token after all of each is
    pub tables: Vec<(usize, FromItem)>,
    /// NATURAL joins: the word, and the token after the right side
    pub naturals: Vec<(usize, usize, JoinKind)>,
    /// aliases of joins, and the next token after all of each
    pub joins: Vec<(usize, usize)>,
}

type Columns = Vec<(String, DataType)>;

/// An analyzed query
#[derive(Debug, Clone)]
struct Seen {
    refs: Vec<Ref>,
    joins: Vec<JoinAlias>,
    columns: Columns,
}

impl Seen {
    /// The relation's column that a name is in the end
    fn base(&self, r: &Ref) -> Option<(u32, usize)> {
        let (mut k, mut column) = match r.join {
            Some(k) => (k, r.column),
            None => return matches!(r.what, What::Column | What::Join).then_some((r.rel?, r.column)),
        };
        loop {
            match self.joins.get(k)?.from.get(column)? {
                Origin::Column(_, rel, c) => return Some(((*rel)?, *c)),
                Origin::Join(j, c) => (k, column) = (*j, *c),
            }
        }
    }
}

/// Who has the query
#[derive(Debug, Clone)]
enum Holder {
    View(String),
    /// a function, and which of its statements
    Function(u32, usize),
    /// a policy, and is it the WITH CHECK clause?
    Policy(u32, bool),
    Rule(u32),
}

/// The queries that read relations whose columns are about to change
pub struct Before {
    queries: Vec<(Holder, String, Seen)>,
    /// of each such relation, its columns
    rels: BTreeMap<u32, Vec<String>>,
    /// the renamed and the dropped ones
    renamed: Vec<(String, String)>,
    dropped: Vec<String>,
}

/// `joins`: gets the aliases of joins, also those before an error
fn analyzed(cat: &Catalog, info: &SessionInfo, joins: &RefCell<Vec<JoinAlias>>, f: impl FnOnce(&mut Binder) -> PgResult<Columns>) -> PgResult<Seen> {
    let mut b = Binder::plain(cat, info);
    b.no_inline = true;
    b.trace = Some(Trace::default());
    let columns = f(&mut b);
    let t = b.trace.take().unwrap_or_default();
    joins.replace(t.joins.clone());
    Ok(Seen { refs: t.refs, joins: t.joins, columns: columns? })
}

/// The query of a view
fn view_seen(cat: &Catalog, info: &SessionInfo, joins: &RefCell<Vec<JoinAlias>>, q: &crate::ast::SelectStmt) -> PgResult<Seen> {
    analyzed(cat, info, joins, |b| {
        b.modifying_with = crate::ast::modifying(&q.with).is_some();
        Ok(b.bind_select(q)?.columns.into_iter().map(|c| (c.name, c.ty)).collect())
    })
}

/// The columns that a view's query depends on, by relation and number from
/// 0; None: its row or no particular one
/// (find_expr_references_walker())
pub fn used(cat: &Catalog, info: &SessionInfo, v: &View) -> Option<BTreeSet<(u32, usize)>> {
    let seen = view_seen(cat, info, &Default::default(), &v.query).ok()?;
    Some(seen.refs.iter().filter_map(|r| seen.base(r)).collect())
}

/// The functions whose bodies use a column of a relation, by age
pub fn functions_using(cat: &Catalog, info: &SessionInfo, rel: &str, col: &str) -> Vec<std::sync::Arc<Function>> {
    let Some((oid, place)) = cat.tables.get(rel).and_then(|t| Some((t.oid, t.column_index(col)?))) else { return vec![] };
    let uses = |f: &&std::sync::Arc<Function>| {
        let texts: Vec<String> = match &f.body {
            Body::Text(_) => return false,
            Body::Return(_, sql) => vec![format!("SELECT {sql}")],
            Body::Atomic(l) => l.iter().map(|s| s.1.clone()).collect(),
        };
        crate::functions::body_relations(f).contains(rel) && texts.iter().enumerate().any(|(i, sql)| text_seen(cat, info, &Holder::Function(f.oid, i), sql).is_ok_and(|s| s.refs.iter().any(|r| s.base(r) == Some((oid, place)))))
    };
    let mut v: Vec<_> = cat.functions.values().filter(uses).cloned().collect();
    v.sort_by_key(|f| f.oid);
    v
}

fn text_seen(cat: &Catalog, info: &SessionInfo, h: &Holder, sql: &str) -> PgResult<Seen> {
    text_traced(cat, info, h, sql, &Default::default())
}

fn text_traced(cat: &Catalog, info: &SessionInfo, h: &Holder, sql: &str, joins: &RefCell<Vec<JoinAlias>>) -> PgResult<Seen> {
    let broken = || PgError::new(code::INTERNAL_ERROR, "a stored query cannot be read");
    let stmt = crate::parser::parse(sql)?.into_iter().next().ok_or_else(broken)?;
    match h {
        Holder::View(_) => match &stmt {
            Statement::Select(q) => view_seen(cat, info, joins, q),
            _ => Err(broken()),
        },
        Holder::Function(oid, _) => {
            let f = cat.functions.get(oid).ok_or_else(broken)?;
            crate::functions::in_body(cat, info, f, |cat, info, args| {
                analyzed(cat, info, joins, |b| {
                    b.no_vars = false;
                    b.params_from(args);
                    b.modifying_with = stmt.with().is_some_and(|w| w.modifying().is_some());
                    Ok(crate::engine::describe_statement(b, &stmt)?.into_iter().flatten().map(|c| (c.name, c.ty)).collect())
                })
            })
        }
        Holder::Rule(_) => {
            let Statement::CreateRule(r) = &stmt else { return Err(broken()) };
            analyzed(cat, info, joins, |b| {
                crate::rules::analyze(cat, b, r)?;
                Ok(vec![])
            })
        }
        Holder::Policy(oid, check) => {
            let p = crate::policy::all(cat).find(|p| p.oid == *oid).ok_or_else(broken)?;
            let t = cat.table_by_oid(p.rel).ok_or_else(broken)?;
            let c = p.clause(*check).ok_or_else(broken)?;
            let expr = crate::policy::parse_clause(&sql["SELECT ".len()..]).ok_or_else(broken)?;
            analyzed(cat, info, joins, |b| {
                b.bind_policy(t, &c.called, &expr, None)?;
                Ok(vec![])
            })
        }
    }
}

/// What a rule uses: relations, with their columns by number (0: the
/// relation alone), for pg_depend
pub fn rule_relations(cat: &Catalog, info: &SessionInfo, r: &crate::rules::Rule) -> BTreeMap<u32, BTreeSet<usize>> {
    let mut out: BTreeMap<u32, BTreeSet<usize>> = BTreeMap::new();
    if let Ok(s) = text_seen(cat, info, &Holder::Rule(r.oid), &r.def.sql) {
        s.refs.iter().filter_map(|x| s.base(x)).for_each(|(rel, c)| {
            out.entry(rel).or_default().insert(c + 1);
        });
    }
    let names = r.def.actions.iter().flat_map(|a| crate::parse_cte::statement_references(a).into_iter().chain(crate::rules::target(a).map(String::from)));
    for n in names {
        if let Some(oid) = cat.tables.get(&n).map(|t| t.oid).or_else(|| cat.views.get(&n).map(|v| v.oid)) {
            out.entry(oid).or_insert_with(|| BTreeSet::from([0]));
        }
    }
    out
}

/// The rules that use a column of a relation, with their relations
pub fn rules_using<'c>(cat: &'c Catalog, info: &SessionInfo, rel: &str, col: &str) -> Vec<(&'c str, &'c crate::rules::Rule)> {
    let Some((oid, place)) = cat.tables.get(rel).and_then(|t| Some((t.oid, t.column_index(col)?))) else { return vec![] };
    // (a column that INSERT or UPDATE has a value for)
    let sets = |s: &Statement| match s {
        Statement::Insert(i) if i.table == rel => match &i.source {
            _ if !i.columns.is_empty() => i.columns.iter().any(|c| c == col),
            crate::ast::InsertSource::Values(rows) if !rows[0].iter().any(crate::analyze::is_star) => place < rows[0].len(),
            s => *s != crate::ast::InsertSource::DefaultValues,
        },
        Statement::Update(u) if u.table == rel => u.assignments.iter().any(|a| a.0 == col),
        _ => false,
    };
    let uses = |r: &&crate::rules::Rule| {
        (r.rel == oid || crate::rules::reads(r, rel)) && (r.def.actions.iter().any(sets) || text_seen(cat, info, &Holder::Rule(r.oid), &r.def.sql).is_ok_and(|s| s.refs.iter().any(|x| s.base(x) == Some((oid, place)))))
    };
    let mut v: Vec<_> = crate::rules::all(cat).filter(uses).filter_map(|r| Some((crate::rules::relation_name(cat, r.rel)?, r))).collect();
    v.sort_by_key(|r| r.1.oid);
    v
}

/// The columns of a relation by its oid
fn columns_of(cat: &Catalog, oid: u32) -> Option<Vec<String>> {
    match cat.table_by_oid(oid) {
        Some(t) => Some(t.columns.iter().map(|c| c.name.clone()).collect()),
        None => cat.views.values().find(|v| v.oid == oid).map(|v| v.columns.iter().map(|c| c.0.clone()).collect()),
    }
}

/// Before a command that changes the columns of relations: the queries that
/// read them. None if it does not, or if there are none
pub fn before(cat: &Catalog, info: &SessionInfo, stmt: &Statement) -> Option<Before> {
    let (key, mut renamed, mut dropped) = match stmt {
        Statement::AlterTable(a) => (&a.table, vec![], vec![]),
        Statement::CreateView(c) if c.or_replace => (&c.name, vec![], vec![]),
        _ => return None,
    };
    if let Statement::AlterTable(a) = stmt {
        let mut adds = false;
        for x in &a.actions {
            match x {
                AlterAction::RenameColumn { from, to } => renamed.push((from.clone(), to.clone())),
                AlterAction::DropColumn { name, .. } => dropped.push(name.clone()),
                AlterAction::AddColumn { .. } => adds = true,
                _ => {}
            }
        }
        if renamed.is_empty() && dropped.is_empty() && !adds {
            return None;
        }
    }
    let rels: Vec<(u32, String)> = match (cat.tables.get(key), cat.views.get(key)) {
        (Some(t), _) => cat.inheritors(t).into_iter().map(|t| (t.oid, t.name.clone())).collect(),
        (_, Some(v)) => vec![(v.oid, v.name.clone())],
        _ => return None,
    };
    let mut found: Vec<(Holder, String)> = Vec::new();
    let mut views: Vec<String> = Vec::new();
    for (_, name) in &rels {
        views.extend(crate::views::dependent_views(cat, name).into_iter().filter(|v| !views.contains(v)).collect::<Vec<_>>());
    }
    found.extend(views.iter().filter_map(|v| Some((Holder::View(v.clone()), cat.rule(v)?.query_sql.clone()))));
    for f in cat.functions.values() {
        let reads = |f: &Function| {
            let all = crate::functions::body_relations(f);
            rels.iter().any(|r| all.contains(&r.1))
        };
        match &f.body {
            Body::Text(_) => {}
            Body::Return(_, sql) if reads(f) => found.push((Holder::Function(f.oid, 0), format!("SELECT {sql}"))),
            Body::Atomic(l) if reads(f) => found.extend(l.iter().enumerate().map(|(i, s)| (Holder::Function(f.oid, i), s.1.clone()))),
            _ => {}
        }
    }
    for p in crate::policy::all(cat).filter(|p| rels.iter().any(|r| r.0 == p.rel || p.reads(&r.1))) {
        for check in [false, true] {
            found.extend(p.clause(check).map(|c| (Holder::Policy(p.oid, check), format!("SELECT {}", c.sql))));
        }
    }
    found.extend(crate::rules::all(cat).filter(|r| rels.iter().any(|x| x.0 == r.rel || crate::rules::reads(r, &x.1))).map(|r| (Holder::Rule(r.oid), r.def.sql.clone())));
    // (one that cannot be analyzed now is not worse afterwards)
    let queries: Vec<_> = found.into_iter().filter_map(|(h, sql)| text_seen(cat, info, &h, &sql).ok().map(|s| (h, sql, s))).collect();
    if queries.is_empty() {
        return None;
    }
    let rels = rels.into_iter().filter_map(|r| Some((r.0, columns_of(cat, r.0)?))).collect();
    Some(Before { queries, rels, renamed, dropped })
}

/// Where the columns of a relation are now (None: gone), and all their names
struct Moved {
    old: Vec<String>,
    to: Vec<Option<usize>>,
    new: Vec<String>,
}

struct Change<'a> {
    /// with the queries that have been rewritten so far
    cat: Catalog,
    info: &'a SessionInfo,
    rels: BTreeMap<u32, Moved>,
}

/// A place in the text, and what goes there instead
type Edit = (usize, usize, String);

/// How far a rewrite goes
struct Plan {
    /// all columns get the name of their relation
    qualify: bool,
    /// the FROM items that keep the old names, by a list of column aliases
    keep: Vec<usize>,
}

/// After the command, in the catalog it left: write the queries that mean
/// something else now
pub fn after(storage: &Storage, txn: &Txn, cat: &Catalog, info: &SessionInfo, b: Before) -> PgResult<()> {
    let mut rels = BTreeMap::new();
    for (oid, old) in b.rels {
        let Some(new) = columns_of(cat, oid) else { continue };
        let now = |name: &String| {
            if b.dropped.contains(name) {
                return None;
            }
            let name = b.renamed.iter().find(|r| r.0 == *name).map_or(name, |r| &r.1);
            new.iter().position(|n| n == name)
        };
        let to = old.iter().map(now).collect();
        rels.insert(oid, Moved { old, to, new });
    }
    // (CREATE OR REPLACE VIEW, mostly. The view can now be one that reads
    // itself, which cannot be analyzed)
    if rels.values().all(|m| m.old == m.new) {
        return Ok(());
    }
    let mut c = Change { cat: cat.clone(), info, rels };
    let mut views: BTreeMap<String, String> = BTreeMap::new();
    let mut functions: BTreeMap<u32, Vec<(usize, String)>> = BTreeMap::new();
    let mut policies: BTreeMap<u32, Vec<(bool, String)>> = BTreeMap::new();
    // a query can be analyzed when the views it reads are right again
    let mut todo: Vec<&(Holder, String, Seen)> = b.queries.iter().collect();
    while !todo.is_empty() {
        let mut later = Vec::new();
        for q @ (h, sql, seen) in &todo {
            // (it may have been dropped by CASCADE)
            let there = match h {
                Holder::View(v) => cat.rule(v).is_some(),
                Holder::Function(oid, _) => cat.functions.contains_key(oid),
                Holder::Policy(oid, _) => crate::policy::all(cat).any(|p| p.oid == *oid),
                Holder::Rule(oid) => crate::rules::all(cat).any(|r| r.oid == *oid),
            };
            if !there {
                continue;
            }
            let new = match c.follow(h, sql, seen)? {
                Followed::As(new) => new,
                Followed::Same => continue,
                Followed::Not => {
                    later.push(*q);
                    continue;
                }
            };
            match h {
                Holder::View(v) => {
                    c.set_view(v, &new)?;
                    views.insert(v.clone(), new);
                }
                Holder::Function(oid, i) => functions.entry(*oid).or_default().push((*i, new)),
                Holder::Rule(oid) => {
                    if let Some(r) = crate::rules::all(cat).find(|r| r.oid == *oid) {
                        r.set_sql(storage, txn, new)?;
                    }
                }
                Holder::Policy(oid, check) => policies.entry(*oid).or_default().push((*check, new)),
            }
        }
        if later.len() == todo.len() {
            return pg_err!(code::FEATURE_NOT_SUPPORTED, "changing the columns that {} uses is not implemented yet in this case", c.describe(&later[0].0));
        }
        todo = later;
    }
    for (name, sql) in views {
        crate::views::set_query(storage, txn, cat, &name, sql)?;
    }
    for (oid, list) in functions {
        let old = &cat.functions[&oid];
        let mut f = (**old).clone();
        for (i, sql) in list {
            let Some(stmt) = crate::parser::parse(&sql)?.into_iter().next() else { continue };
            match &mut f.body {
                Body::Text(_) => {}
                Body::Return(e, text) => {
                    if let Statement::Select(q) = stmt
                        && let Some(SelectItem::Expr { expr, .. }) = q.targets.into_iter().next()
                    {
                        (**e, *text) = (expr, sql["SELECT ".len()..].to_string());
                    }
                }
                Body::Atomic(l) => l[i] = (stmt, sql),
            }
        }
        crate::functions::replace(storage, txn, old, f)?;
    }
    for (oid, list) in policies {
        if let Some(p) = crate::policy::all(cat).find(|p| p.oid == oid) {
            let mut new = p.clone();
            for (check, sql) in list {
                new.set_clause(check, &sql["SELECT ".len()..]);
            }
            p.replace(storage, txn, &new)?;
        }
    }
    Ok(())
}

enum Followed {
    Same,
    As(String),
    /// nothing helps, or not yet
    Not,
}

impl Change<'_> {
    fn set_view(&mut self, name: &str, sql: &str) -> PgResult<()> {
        let Some(Statement::Select(q)) = crate::parser::parse(sql)?.into_iter().next() else { return Ok(()) };
        if let Some(v) = self.cat.views.get_mut(name) {
            (v.query, v.query_sql) = (*q, sql.to_string());
        }
        Ok(())
    }

    /// Does it refer to the same things as before?
    fn same(&self, was: &Seen, now: &Seen) -> bool {
        let place = |r: &Ref| match r.rel.and_then(|o| self.rels.get(&o)) {
            Some(m) if r.what != What::Row => m.to.get(r.column).copied().flatten(),
            _ => Some(r.column),
        };
        let column = |a: &Ref| match a.join {
            Some(k) => self.now_at(&was.joins, &now.joins, k, a.column),
            None => place(a),
        };
        was.columns == now.columns && was.refs.len() == now.refs.len() && was.refs.iter().zip(&now.refs).all(|(a, b)| a.what == b.what && a.at == b.at && a.rel == b.rel && a.join == b.join && column(a) == Some(b.column))
    }

    /// Where a column of a join's alias is now
    fn now_at(&self, was: &[JoinAlias], now: &[JoinAlias], k: usize, column: usize) -> Option<usize> {
        let to = match was.get(k)?.from.get(column)? {
            Origin::Column(place, Some(oid), c) if self.rels.contains_key(oid) => Origin::Column(*place, Some(*oid), (*self.rels[oid].to.get(*c)?)?),
            Origin::Join(j, c) => Origin::Join(*j, self.now_at(was, now, *j, *c)?),
            o => o.clone(),
        };
        now.get(k)?.from.iter().position(|o| *o == to)
    }

    /// The first of the joins whose columns are others now, or are called
    /// something else, with the names that its alias has to give them
    fn join_names(&self, was: &[JoinAlias], now: &[JoinAlias], taken: &mut HashSet<String>, done: &BTreeMap<usize, Vec<String>>) -> Option<(usize, Vec<String>)> {
        for (k, (old, new)) in was.iter().zip(now).enumerate() {
            if done.contains_key(&k) || old.names == new.names {
                continue;
            }
            // (a dropped column that nothing uses has no place)
            let at: Vec<Option<usize>> = (0..old.names.len()).map(|c| self.now_at(was, now, k, c)).collect();
            taken.extend(old.names.iter().cloned());
            let names = (0..new.names.len()).map(|i| match at.iter().position(|a| *a == Some(i)) {
                Some(c) => old.names[c].clone(),
                None => {
                    let name = free_name(&new.names[i], taken);
                    taken.insert(name.clone());
                    name
                }
            });
            return Some((k, names.collect()));
        }
        None
    }

    fn describe(&self, h: &Holder) -> String {
        match h {
            Holder::View(v) => crate::views::described(&self.cat, v),
            Holder::Function(oid, _) => self.cat.functions.get(oid).map_or(String::new(), |f| format!("function {}", f.signature())),
            Holder::Policy(oid, _) => crate::policy::all(&self.cat).find(|p| p.oid == *oid).map_or(String::new(), |p| p.describe(&self.cat)),
            Holder::Rule(oid) => crate::rules::all(&self.cat).find(|r| r.oid == *oid).map_or(String::new(), |r| r.describe(&self.cat)),
        }
    }

    /// The query's new text, if it needs one
    fn follow(&self, h: &Holder, sql: &str, was: &Seen) -> PgResult<Followed> {
        // (a column that something still needs)
        for r in was.refs.iter().filter(|r| r.what != What::Row) {
            let of = was.base(r).or_else(|| Some((r.rel?, r.column)));
            if let Some((oid, column, m)) = of.and_then(|(o, c)| Some((o, c, self.rels.get(&o)?)))
                && m.to.get(column) == Some(&None)
            {
                let table = crate::views::described(&self.cat, self.cat.table_by_oid(oid).map_or("", |t| &t.name));
                let column = format!("column {} of {table}", crate::pgcat::quote_identifier(&m.old[column]));
                return Err(PgError::new(code::DEPENDENT_OBJECTS_STILL_EXIST, format!("cannot drop {column} because other objects depend on it"))
                    .with_detail(format!("{} depends on {column}", self.describe(h)))
                    .with_hint("Use DROP ... CASCADE to drop the dependent objects too."));
            }
        }
        match text_seen(&self.cat, self.info, h, sql) {
            Ok(now) if self.same(was, &now) => return Ok(Followed::Same),
            // a value of the row type that is written as text, '(1,2)', does
            // not fit any more: no other names help. It says so when used
            Err(e) if e.sqlstate.starts_with("22") => return Ok(Followed::Same),
            _ => {}
        }
        let places = crate::parser::places(sql)?;
        let affected: Vec<usize> = (0..places.tables.len()).filter(|&i| self.table(&places.tables[i].1).is_some()).collect();
        let joined = |i: &usize| {
            let (alias, oid) = self.called(&places.tables[*i].1);
            was.refs.iter().any(|r| r.what == What::Join && r.alias == alias && r.rel == oid && self.renamed(r))
        };
        let joined: Vec<usize> = affected.iter().copied().filter(joined).collect();
        let mut plans = Vec::new();
        for qualify in [false, true] {
            plans.push(Plan { qualify, keep: vec![] });
            if !joined.is_empty() {
                plans.push(Plan { qualify, keep: joined.clone() });
            }
        }
        plans.extend(affected.iter().map(|&i| Plan { qualify: true, keep: vec![i] }));
        plans.push(Plan { qualify: false, keep: affected.clone() });
        plans.push(Plan { qualify: true, keep: affected });
        // where every relation keeps its names, those in a function's or
        // policy's own table cannot
        for p in &plans {
            // the aliases of joins get lists of names, from the inside out
            let mut lists: BTreeMap<usize, Vec<String>> = BTreeMap::new();
            let mut taken = self.names_in(sql, &places);
            loop {
                let new = self.rewrite(sql, was, &places, p, &lists)?;
                let joins = Default::default();
                let now = text_traced(&self.cat, self.info, h, &new, &joins);
                if now.is_ok_and(|now| self.same(was, &now)) {
                    return Ok(Followed::As(new));
                }
                let Some((k, names)) = self.join_names(&was.joins, &joins.borrow(), &mut taken, &lists) else { break };
                lists.insert(k, names);
            }
        }
        Ok(Followed::Not)
    }

    /// What a FROM item's columns can be called by, and its relation
    fn called(&self, f: &FromItem) -> (String, Option<u32>) {
        let FromItem::Table { name, alias, .. } = f else { return (String::new(), None) };
        let key = names::settle(name);
        let oid = self.cat.tables.get(key).map(|t| t.oid).or_else(|| self.cat.views.get(key).map(|v| v.oid));
        (alias.clone().unwrap_or_else(|| names::bare(name).to_string()), oid)
    }

    fn table(&self, f: &FromItem) -> Option<&Moved> {
        self.rels.get(&self.called(f).1?)
    }

    /// Does it have the relation's own name for a column, which is another
    /// one now?
    fn renamed(&self, r: &Ref) -> bool {
        self.new_name(r).is_some()
    }

    fn new_name(&self, r: &Ref) -> Option<&String> {
        let m = self.rels.get(&r.rel?)?;
        let new = &m.new[(*m.to.get(r.column)?)?];
        (m.old[r.column] == r.name && *new != r.name).then_some(new)
    }

    fn rewrite(&self, sql: &str, was: &Seen, places: &Places, plan: &Plan, lists: &BTreeMap<usize, Vec<String>>) -> PgResult<String> {
        let text: Vec<char> = sql.chars().collect();
        let mut edits: Vec<Edit> = Vec::new();
        let kept: Vec<(String, Option<u32>)> = plan.keep.iter().map(|&i| self.called(&places.tables[i].1)).collect();
        // the columns that get another name, by where that is
        let mut names_at: BTreeMap<usize, Vec<String>> = BTreeMap::new();
        for r in &was.refs {
            let Some(loc) = r.loc else { continue };
            let to = self.new_name(r).filter(|_| r.what == What::Field || !kept.iter().any(|k| k.0 == r.alias && k.1 == r.rel));
            let parts = match r.what {
                What::Field => match to {
                    Some(n) => vec![n.clone()],
                    None => continue,
                },
                What::Column => {
                    let nameless = r.alias.is_empty() || r.alias.starts_with(['*', '\0']);
                    if to.is_none() && (r.qualified || nameless || !plan.qualify) {
                        continue;
                    }
                    let name = to.unwrap_or(&r.name).clone();
                    if nameless || !(r.qualified || plan.qualify) { vec![name] } else { vec![r.alias.clone(), name] }
                }
                What::Row | What::Join => continue,
            };
            names_at.insert(loc, parts);
        }
        for (loc, parts) in &names_at {
            let new: Vec<String> = parts.iter().map(|p| crate::pgcat::quote_identifier(p)).collect();
            edits.push((*loc, crate::resolve::end_of_name(&text, *loc), new.join(".")));
        }
        // the columns of the result keep their names
        for (next, e) in &places.items {
            let old = figure_colname(e);
            let mut new = e.clone();
            follow(&mut new, &names_at);
            if figure_colname(&new) != old {
                edits.push((end_before(&text, *next), end_before(&text, *next), format!(" AS {}", crate::pgcat::quote_identifier(&old))));
            }
        }
        for &i in &plan.keep {
            let (next, f) = &places.tables[i];
            let (FromItem::Table { col_aliases, loc, .. }, Some(m), Some(at)) = (f, self.table(f), item_loc(f)) else { continue };
            let _ = loc;
            let mut list: Vec<String> = Vec::new();
            let mut taken: HashSet<String> = self.names_in(sql, places);
            for (k, new) in m.new.iter().enumerate() {
                let name = match m.to.iter().position(|t| *t == Some(k)) {
                    Some(o) => col_aliases.get(o).unwrap_or(&m.old[o]).clone(),
                    // a new column stays out of the way
                    None => free_name(new, &taken),
                };
                taken.insert(name.clone());
                list.push(crate::pgcat::quote_identifier(&name));
            }
            let alias = crate::pgcat::quote_identifier(&self.called(f).0);
            edits.push((crate::resolve::end_of_name(&text, at), end_before(&text, *next), format!(" {alias}({})", list.join(", "))));
        }
        for (k, names) in lists {
            let Some(&(at, next)) = places.joins.iter().find(|j| Some(j.0) == was.joins[*k].loc) else { continue };
            let list: Vec<String> = names.iter().map(|n| crate::pgcat::quote_identifier(n)).collect();
            edits.push((crate::resolve::end_of_name(&text, at), end_before(&text, next), format!("({})", list.join(", "))));
        }
        // transformFromClauseItem(): NATURAL is a list of the columns that
        // both sides had
        for (at, next, kind) in &places.naturals {
            let mut using: Vec<String> = Vec::new();
            for r in was.refs.iter().filter(|r| r.what == What::Join && r.loc == Some(*at)) {
                if !using.contains(&r.name) {
                    using.push(r.name.clone());
                }
            }
            let end = crate::resolve::end_of_name(&text, *at);
            let behind = end + text[end..].iter().take_while(|c| c.is_whitespace()).count();
            let list: Vec<String> = using.iter().map(|c| crate::pgcat::quote_identifier(c)).collect();
            let plain = text[behind..].iter().take(4).collect::<String>().eq_ignore_ascii_case("join");
            if list.is_empty() && *kind == JoinKind::Inner && plain {
                edits.push((*at, end, "CROSS".into()));
                continue;
            }
            edits.push((*at, behind, String::new()));
            let after = end_before(&text, *next);
            edits.push((after, after, if list.is_empty() { " ON true".into() } else { format!(" USING ({})", list.join(", ")) }));
        }
        for f in crate::parser::parse(sql)? {
            self.targets(&f, &text, &mut edits);
        }
        // the same name can be found several times. What is written at one
        // place stays in order: an alias list, then USING of the join
        let mut done: HashSet<(usize, usize, String)> = HashSet::new();
        edits.retain(|e| done.insert(e.clone()));
        edits.sort_by_key(|e| (e.1, e.0));
        let mut out: Vec<char> = Vec::with_capacity(text.len());
        let mut at = 0;
        for (from, to, new) in edits {
            if from < at || to > text.len() {
                continue;
            }
            out.extend(&text[at..from]);
            out.extend(new.chars());
            at = to;
        }
        out.extend(&text[at..]);
        Ok(out.into_iter().collect())
    }

    /// The names that a new one must not be: those in the text, and all
    /// columns of the relations it reads
    fn names_in(&self, sql: &str, places: &Places) -> HashSet<String> {
        let mut out: HashSet<String> = crate::parser::words(sql).into_iter().collect();
        for (_, f) in &places.tables {
            let old = self.table(f).map(|m| m.old.clone());
            out.extend(old.or_else(|| columns_of(&self.cat, self.called(f).1?)).unwrap_or_default());
        }
        out
    }

    /// The columns that INSERT and UPDATE in a function's body name
    fn targets(&self, s: &Statement, text: &[char], edits: &mut Vec<Edit>) {
        let mut each = |table: &str, name: &str, loc: &Loc| {
            let oid = self.cat.tables.get(table).map(|t| t.oid).or_else(|| self.cat.views.get(table).map(|v| v.oid));
            if let (Some(m), Some(at)) = (oid.and_then(|o| self.rels.get(&o)), loc.get())
                && let Some(i) = m.old.iter().position(|c| c == name)
                && let Some(new) = m.to[i].map(|k| &m.new[k]).filter(|n| *n != name)
            {
                edits.push((at, crate::resolve::end_of_name(text, at), crate::pgcat::quote_identifier(new)));
            }
        };
        match s {
            Statement::Insert(InsertStmt { table, columns, column_locs, .. }) => columns.iter().zip(column_locs).for_each(|(c, l)| each(table, c, l)),
            Statement::Update(UpdateStmt { table, assignments, target_locs, .. }) => assignments.iter().zip(target_locs).for_each(|(a, l)| each(table, &a.0, l)),
            Statement::CreateRule(r) => r.actions.iter().for_each(|a| self.targets(a, text, edits)),
            _ => {}
        }
        for d in s.with().into_iter().flat_map(|w| &w.ctes).filter_map(|c| c.dml.as_ref()) {
            self.targets(d, text, edits);
        }
    }
}

fn free_name(name: &str, taken: &HashSet<String>) -> String {
    if !taken.contains(name) {
        return name.to_string();
    }
    (1..).map(|i| format!("{name}_{i}")).find(|n| !taken.contains(n)).expect("a free number")
}

fn item_loc(f: &FromItem) -> Option<usize> {
    if let FromItem::Table { loc, .. } = f { loc.get() } else { None }
}

/// The end of what is before the token at `next`. (After a comment it is
/// the token itself)
fn end_before(text: &[char], next: usize) -> usize {
    let mut end = next.min(text.len());
    while end > 0 && text[end - 1].is_whitespace() {
        end -= 1;
    }
    let line = text[..end].iter().rposition(|c| *c == '\n').map_or(0, |i| i + 1);
    if text[line..end].windows(2).any(|w| w == ['-', '-']) || text[..end].ends_with(&['*', '/']) { next.min(text.len()) } else { end }
}

/// An expression with the new names
fn follow(e: &mut Expr, names_at: &BTreeMap<usize, Vec<String>>) {
    match e {
        Expr::ColumnRef(parts, loc) => {
            if let Some(new) = loc.get().and_then(|l| names_at.get(&l)) {
                *parts = new.clone();
            }
        }
        Expr::Field { name, loc, .. } => {
            if let Some([new]) = loc.get().and_then(|l| names_at.get(&l)).map(Vec::as_slice) {
                *name = new.clone();
            }
        }
        _ => {}
    }
    e.for_each_child_mut(&mut |c| follow(c, names_at));
}
