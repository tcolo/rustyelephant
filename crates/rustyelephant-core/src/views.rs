//! Views: commands/view.c (DefineView, checkViewColumns), the view parts
//! of tablecmds.c and dependency.c (DROP VIEW, the dependencies of views
//! on the relations and columns they read), and the expansion of a view
//! in FROM that the rewriter (rewriteHandler.c ApplyRetrieveRule) does.
//!
//! A view is stored as its query's SQL text plus its column names and
//! types; every query that reads it binds that text as a subquery.
//!
//! Portions Copyright (c) 1996-2026, PostgreSQL Global Development Group
//! Portions Copyright (c) 1994, Regents of the University of California

use std::collections::{BTreeMap, BTreeSet};

use crate::analyze::{Binder, SessionInfo};
use crate::ast::{CreateViewStmt, Expr, FromItem, SelectStmt, Statement};
use crate::catalog::{Catalog, CommentTarget, View};
use crate::engine::ExecResult;
use crate::error::{code, PgError, PgResult};
use crate::pg_err;
use crate::storage::{Storage, Txn, WriteMode, CATALOG_TREE};
use crate::types::{DataType, Datum};

fn quote_ident(s: &str) -> String {
    crate::names::stored(s)
}

/// The catalog row of a view
fn view_sql(v: &View) -> String {
    let cols: Vec<String> = v.columns.iter().enumerate().map(|(i, (n, t))| format!("{} {}{}", quote_ident(n), t.stored(), crate::collate::clause(v.collations.get(i).copied().unwrap_or(0)))).collect();
    let mut s = format!("CREATE VIEW {} ({})", quote_ident(&v.name), cols.join(", "));
    if !v.defaults.is_empty() {
        let items: Vec<String> = v.defaults.iter().map(|(c, e)| format!("{} {}", quote_ident(c), e.to_sql())).collect();
        s.push_str(&format!(" DEFAULTS ({})", items.join(", ")));
    }
    let comments: Vec<String> = v
        .comments
        .iter()
        .filter_map(|(k, c)| {
            let c = crate::sequence::quote_literal(c);
            match k {
                CommentTarget::Table => Some(format!("TABLE {c}")),
                CommentTarget::Column(n) if v.columns.iter().any(|x| &x.0 == n) => Some(format!("COLUMN {} {c}", quote_ident(n))),
                _ => None,
            }
        })
        .collect();
    if !comments.is_empty() {
        s.push_str(&format!(" COMMENTS ({})", comments.join(", ")));
    }
    let options = [("security_invoker", &v.invoker), ("security_barrier", &v.barrier)];
    let options: Vec<String> = options.iter().filter_map(|(n, o)| o.as_ref().map(|k| format!("{n} = {}", crate::sequence::quote_literal(k)))).collect();
    if !options.is_empty() {
        s.push_str(&format!(" WITH ({})", options.join(", ")));
    }
    s.push_str(&format!(" AS {}", v.query_sql));
    if let Some(k) = &v.check_option {
        s.push_str(&format!(" WITH {} CHECK OPTION", k.to_uppercase()));
    }
    s
}

/// Write a view's catalog row, which must read back as the same view: a
/// row that does not would lose it
pub(crate) fn store(storage: &Storage, txn: &Txn, v: &View) -> PgResult<()> {
    let sql = view_sql(v);
    let back = load(&v.name, v.oid, &sql).map_err(|e| PgError::new(code::FEATURE_NOT_SUPPORTED, format!("the definition of view \"{}\" cannot be stored: {}", v.name, e.message)))?;
    if back.columns != v.columns || back.query_sql != v.query_sql || back.check_option != v.check_option || back.invoker != v.invoker || back.barrier != v.barrier || back.defaults.len() != v.defaults.len() {
        return pg_err!(code::FEATURE_NOT_SUPPORTED, "the definition of view \"{}\" cannot be stored", v.name);
    }
    crate::engine::catalog_insert(storage, txn, &v.name, v.oid, &sql, "view")
}

/// A view from its catalog row
pub fn load(name: &str, oid: u32, sql: &str) -> PgResult<View> {
    let stmts = match crate::parser::parse(sql) {
        Ok(s) => s,
        Err(e) => parse_trailing_comments(sql).ok_or(e)?,
    };
    let Some(Statement::CreateView(c)) = stmts.into_iter().next() else {
        return pg_err!("XX001", "not a CREATE VIEW statement");
    };
    let mut columns = Vec::new();
    for (n, t) in c.columns.iter().zip(&c.col_types) {
        // whole rows; no type name in SQL stands for them
        let ty = match t.name.as_str() {
            "record" => DataType::Record,
            "record[]" => DataType::Array(Box::new(DataType::Record)),
            _ => t.resolve()?,
        };
        columns.push((n.clone(), ty));
    }
    let collations = c.col_collations.iter().map(|n| n.as_deref().map_or(0, crate::collate::oid_of)).collect();
    Ok(View { name: name.to_string(), oid, columns, collations, query: c.query, query_sql: c.query_sql, check_option: c.check_option, invoker: c.invoker, barrier: c.barrier, defaults: c.defaults.into_iter().collect(), target: None, comments: c.comments.into_iter().collect() })
}

/// Definitions used to end in COMMENTS (...), which does not parse where
/// the query ends in a table without an alias: ... FROM t COMMENTS (...)
fn parse_trailing_comments(sql: &str) -> Option<Vec<Statement>> {
    for (at, _) in sql.match_indices(" COMMENTS (") {
        let Ok(mut stmts) = crate::parser::parse(&sql[..at]) else { continue };
        let Ok(c) = crate::parser::parse(&format!("CREATE VIEW c{} AS SELECT 1", &sql[at..])) else { continue };
        if let (Some(Statement::CreateView(v)), Some(Statement::CreateView(c))) = (stmts.first_mut(), c.into_iter().next()) {
            v.comments = c.comments;
            return Some(stmts);
        }
    }
    None
}

/// The relations a query names (tables, views, sequences), outside its
/// own WITH queries
pub fn query_relations(q: &SelectStmt, out: &mut BTreeSet<String>) {
    fn walk_select(q: &SelectStmt, ctes: &mut Vec<String>, out: &mut BTreeSet<String>) {
        let n = ctes.len();
        if let Some(w) = &q.with {
            for c in &w.ctes {
                ctes.push(c.name.clone());
                walk_select(&c.query, ctes, out);
            }
        }
        for f in &q.from {
            walk_from(f, ctes, out);
        }
        let mut exprs: Vec<&Expr> = Vec::new();
        for t in &q.targets {
            if let crate::ast::SelectItem::Expr { expr, .. } = t {
                exprs.push(expr);
            }
        }
        exprs.extend(q.values.iter().flatten());
        exprs.extend(q.where_clause.iter());
        exprs.extend(q.group_by.iter());
        exprs.extend(q.having.iter());
        exprs.extend(q.order_by.iter().map(|o| &o.expr));
        exprs.extend(q.distinct_on.iter());
        for e in exprs {
            walk_expr(e, ctes, out);
        }
        if let Some((_, _, r)) = &q.set_op {
            walk_select(r, ctes, out);
        }
        ctes.truncate(n);
    }
    fn walk_from(f: &FromItem, ctes: &mut Vec<String>, out: &mut BTreeSet<String>) {
        match f {
            FromItem::Table { name, .. } => {
                if !ctes.contains(name) {
                    out.insert(crate::names::settle(name).to_string());
                }
            }
            FromItem::Subquery { query, .. } => walk_select(query, ctes, out),
            FromItem::Join { left, right, on, .. } => {
                walk_from(left, ctes, out);
                walk_from(right, ctes, out);
                if let Some(e) = on {
                    walk_expr(e, ctes, out);
                }
            }
            FromItem::JsonTable(t) => t.for_each_expr(&mut |e| walk_expr(e, ctes, out)),
            FromItem::Function { args, more, .. } => {
                for a in args.iter().chain(more.iter().flat_map(|f| &f.args)) {
                    walk_expr(a, ctes, out);
                }
            }
        }
    }
    fn walk_expr(e: &Expr, ctes: &mut Vec<String>, out: &mut BTreeSet<String>) {
        match e {
            Expr::Exists { query, .. } | Expr::ScalarSubquery(query, _) | Expr::ArraySubquery(query, _) => walk_select(query, ctes, out),
            Expr::InSubquery { expr, query, .. } => {
                walk_expr(expr, ctes, out);
                walk_select(query, ctes, out);
            }
            Expr::AnyAllSubquery { left, query, .. } => {
                walk_expr(left, ctes, out);
                walk_select(query, ctes, out);
            }
            _ => {
                let mut e = e.clone();
                e.for_each_child_mut(&mut |c| walk_expr(c, ctes, out));
            }
        }
    }
    walk_select(q, &mut Vec::new(), out);
}

/// Does the query use column `col` of relation `rel` (by name, or through
/// a `*`)? An approximation of the per-column dependencies PostgreSQL
/// records: any column reference with that name counts.
pub fn query_uses_column(q: &SelectStmt, col: &str) -> bool {
    fn sel(q: &SelectStmt, col: &str) -> bool {
        let mut exprs: Vec<&Expr> = Vec::new();
        for t in &q.targets {
            match t {
                crate::ast::SelectItem::Star(..) => return true,
                crate::ast::SelectItem::Expr { expr, .. } => exprs.push(expr),
            }
        }
        exprs.extend(q.values.iter().flatten());
        exprs.extend(q.where_clause.iter());
        exprs.extend(q.group_by.iter());
        exprs.extend(q.having.iter());
        exprs.extend(q.order_by.iter().map(|o| &o.expr));
        exprs.extend(q.distinct_on.iter());
        if exprs.into_iter().any(|e| expr(e, col)) || q.from.iter().any(|f| from(f, col)) {
            return true;
        }
        if let Some(w) = &q.with
            && w.ctes.iter().any(|c| sel(&c.query, col))
        {
            return true;
        }
        q.set_op.as_ref().is_some_and(|(_, _, r)| sel(r, col))
    }
    fn from(f: &FromItem, col: &str) -> bool {
        match f {
            FromItem::Table { .. } => false,
            FromItem::Subquery { query, .. } => sel(query, col),
            FromItem::Join { left, right, on, using, natural, .. } => {
                natural.is_some() || using.iter().any(|u| u == col) || from(left, col) || from(right, col) || on.as_ref().is_some_and(|e| expr(e, col))
            }
            FromItem::Function { args, more, .. } => args.iter().chain(more.iter().flat_map(|f| &f.args)).any(|a| expr(a, col)),
            FromItem::JsonTable(t) => {
                let mut hit = false;
                t.for_each_expr(&mut |e| hit |= expr(e, col));
                hit
            }
        }
    }
    fn expr(e: &Expr, col: &str) -> bool {
        match e {
            Expr::ColumnRef(parts, _) => parts.last().is_some_and(|p| p == col),
            Expr::Exists { query, .. } | Expr::ScalarSubquery(query, _) | Expr::ArraySubquery(query, _) => sel(query, col),
            Expr::InSubquery { expr: x, query, .. } => expr(x, col) || sel(query, col),
            Expr::AnyAllSubquery { left, query, .. } => expr(left, col) || sel(query, col),
            _ => {
                let mut hit = false;
                let mut e = e.clone();
                e.for_each_child_mut(&mut |c| hit |= expr(c, col));
                hit
            }
        }
    }
    sel(q, col)
}

/// The views that read relation `rel`
pub fn dependent_views(cat: &Catalog, rel: &str) -> Vec<String> {
    let mut v: Vec<&View> = cat
        .rules()
        .filter(|v| {
            let mut s = BTreeSet::new();
            query_relations(&v.query, &mut s);
            s.contains(rel)
        })
        .collect();
    // in creation (oid) order, as pg_depend returns them
    v.sort_by_key(|v| v.oid);
    v.into_iter().map(|v| v.name.clone()).collect()
}

/// getRelationDescription()
pub fn described(cat: &Catalog, key: &str) -> String {
    let kind = if cat.views.contains_key(key) || cat.broken.get(key).is_some_and(|b| b.view) {
        "view"
    } else if cat.sequences.contains_key(key) {
        "sequence"
    } else if cat.is_matview(key) {
        "materialized view"
    } else if cat.tables.get(key).is_some_and(|t| t.foreign.is_some()) {
        "foreign table"
    } else {
        "table"
    };
    format!("{kind} {}", crate::names::shown(key))
}

/// findDependentObjects() for views: every view depending on `rel`,
/// directly or through other views, depth first, each with the object it
/// depends on
pub fn dependency_tree(cat: &Catalog, rel: &str) -> Vec<(String, String)> {
    // a view that also reads `rel` itself comes in rel's own order
    fn walk(cat: &Catalog, rel: &str, what: &str, direct: &[String], top: bool, out: &mut Vec<(String, String)>) {
        for v in dependent_views(cat, rel) {
            if out.iter().any(|o| o.0 == v) || (!top && direct.contains(&v)) {
                continue;
            }
            out.push((v.clone(), what.to_string()));
            walk(cat, &v, &described(cat, &v), direct, false, out);
        }
    }
    let what = described(cat, rel);
    let mut out = Vec::new();
    let direct = dependent_views(cat, rel);
    walk(cat, rel, &what, &direct, true, &mut out);
    out
}

/// The views that need the primary key of a table for their GROUP BY, and
/// those that read them, each with what it depends on
pub fn keyed_views(cat: &Catalog, info: &SessionInfo, table: u32, what: &str) -> Vec<(String, String)> {
    let mut direct: Vec<&View> = cat.rules().filter(|v| crate::functions::view_keys(cat, info, v).contains(&table)).collect();
    direct.sort_by_key(|v| v.oid);
    let mut out: Vec<(String, String)> = Vec::new();
    for v in direct {
        for d in std::iter::once((v.name.clone(), what.to_string())).chain(dependency_tree(cat, &v.name)) {
            if !out.iter().any(|o| o.0 == d.0) {
                out.push(d);
            }
        }
    }
    out
}

/// Does a view need this column? A view whose query cannot be analyzed does
/// if it has the name
fn uses_column(cat: &Catalog, info: &SessionInfo, v: &View, rel: &str, col: &str) -> bool {
    let place = match (cat.tables.get(rel), cat.views.get(rel)) {
        (Some(t), _) => t.column_index(col).map(|i| (t.oid, i)),
        (_, Some(w)) => w.columns.iter().position(|c| c.0 == col).map(|i| (w.oid, i)),
        _ => None,
    };
    match (place, crate::colrefs::used(cat, info, v)) {
        (Some(p), Some(used)) => used.contains(&p),
        _ => query_uses_column(&v.query, col),
    }
}

/// Another query for a view or materialized view, which gives the same
pub(crate) fn set_query(storage: &Storage, txn: &Txn, cat: &Catalog, name: &str, sql: String) -> PgResult<()> {
    let Some(Statement::Select(q)) = crate::parser::parse(&sql)?.into_iter().next() else {
        return pg_err!(code::INTERNAL_ERROR, "the query of view \"{name}\" cannot be read");
    };
    if let Some(v) = cat.views.get(name) {
        storage.mark_ddl(txn, v.oid)?;
        return write_view(storage, txn, &View { query: *q, query_sql: sql, ..v.clone() });
    }
    if let Some(old) = cat.tables.get(name)
        && let Some(m) = &old.matview
    {
        let mut m = (**m).clone();
        (m.view.query, m.view.query_sql) = (*q, sql);
        storage.mark_ddl(txn, old.oid)?;
        crate::schema::rewrite_table(storage, txn, old, &crate::catalog::Table { matview: Some(std::sync::Arc::new(m)), ..old.clone() })?;
    }
    Ok(())
}

/// The views that use column `col` of table `rel`
pub fn views_using_column(cat: &Catalog, info: &SessionInfo, rel: &str, col: &str) -> Vec<String> {
    dependent_views(cat, rel).into_iter().filter(|v| cat.rule(v).is_some_and(|v| uses_column(cat, info, v, rel, col))).collect()
}

/// Every view that depends on `rel`, directly or through other views, in
/// the order they can be dropped
pub fn dependent_views_deep(cat: &Catalog, rel: &str) -> Vec<String> {
    dependency_tree(cat, rel).into_iter().map(|d| d.0).collect()
}

/// The output columns of a view's query (unknown literals become text)
pub fn query_columns(cat: &Catalog, info: &SessionInfo, q: &SelectStmt) -> PgResult<Vec<(String, DataType)>> {
    let mut b = Binder::plain(cat, info);
    b.modifying_with = crate::ast::modifying(&q.with).is_some();
    let bq = b.bind_select(q)?;
    Ok(bq.columns.into_iter().map(|c| (c.name, if c.ty == DataType::Unknown { DataType::Text } else { c.ty })).collect())
}

/// The collations of a view's columns
pub fn query_collations(cat: &Catalog, info: &SessionInfo, q: &SelectStmt) -> PgResult<Vec<u32>> {
    let mut b = Binder::plain(cat, info);
    b.modifying_with = crate::ast::modifying(&q.with).is_some();
    b.bind_select(q)?
        .columns
        .iter()
        .map(|c| crate::collate::kept(c).ok_or_else(|| PgError::new("42P22", format!("could not determine which collation to use for view column \"{}\"", c.name)).with_hint("Use the COLLATE clause to set the collation explicitly.")))
        .collect()
}

pub(crate) fn delete_row(storage: &Storage, txn: &Txn, name: &str) -> PgResult<()> {
    storage.write(txn, CATALOG_TREE, vec![Datum::Text(name.to_string())], WriteMode::Delete, None)?;
    Ok(())
}

/// A view goes, with its triggers, or a materialized view
pub(crate) fn drop_row(storage: &Storage, txn: &Txn, cat: &Catalog, name: &str) -> PgResult<()> {
    if let Some(t) = cat.tables.get(name) {
        return crate::engine::remove_table(storage, txn, cat, t);
    }
    if let Some(v) = cat.views.get(name) {
        storage.mark_ddl(txn, v.oid)?;
        crate::trigger::relation_dropped(storage, txn, cat, v.oid)?;
        crate::rules::relation_dropped(storage, txn, cat, v.oid)?;
    }
    delete_row(storage, txn, name)
}

/// WITH CHECK OPTION needs a view that can be updated
fn check_check_option(cat: &Catalog, info: &SessionInfo, v: &View) -> PgResult<()> {
    if v.check_option.is_some()
        && let Some(why) = crate::rewrite::not_updatable(cat, info, v)?
    {
        return Err(PgError::new(code::FEATURE_NOT_SUPPORTED, "WITH CHECK OPTION is supported only on automatically updatable views").with_hint(why));
    }
    Ok(())
}

/// `*` stands for the columns there are when the view is created, not for
/// those its relations get later: write them into the stored query
pub(crate) fn expand_stars(cat: &Catalog, info: &SessionInfo, c: &CreateViewStmt) -> PgResult<CreateViewStmt> {
    let mut c = c.clone();
    let parse = |sql: &str| match crate::parser::parse(sql).ok().and_then(|v| v.into_iter().next()) {
        Some(Statement::Select(q)) => Some(q),
        _ => None,
    };
    let Some(q) = parse(&c.query_sql) else { return Ok(c) };
    let mut b = Binder::plain(cat, info);
    b.stars = Some(Vec::new());
    b.bind_select(&q)?;
    let mut stars = b.stars.take().unwrap_or_default();
    stars.sort_by_key(|s| std::cmp::Reverse(s.0));
    stars.dedup_by_key(|s| s.0);
    let mut text: Vec<char> = c.query_sql.chars().collect();
    for (start, end, columns) in stars {
        let table = text[start..end].iter().collect::<String>().eq_ignore_ascii_case("table");
        let new = if table { format!("SELECT {columns} FROM") } else { columns };
        text.splice(start..end, new.chars());
    }
    let sql: String = text.into_iter().collect();
    if let Some(q) = parse(&sql) {
        c.query = *q;
        c.query_sql = sql;
    }
    Ok(c)
}

/// DefineView()
pub fn create_view(storage: &Storage, txn: &Txn, cat: &Catalog, info: &SessionInfo, c: &CreateViewStmt) -> PgResult<ExecResult> {
    if c.query.into.is_some() {
        return pg_err!(code::FEATURE_NOT_SUPPORTED, "views must not contain SELECT INTO");
    }
    let mut columns = query_columns(cat, info, &c.query)?;
    let collations = query_collations(cat, info, &c.query)?;
    // row constructors; a table's whole row has a type
    let row = |name: &str| {
        c.query.targets.iter().any(|t| matches!(t, crate::ast::SelectItem::Expr { expr: Expr::Row { .. }, alias } if alias.as_deref().unwrap_or("row") == name))
    };
    let rows: Vec<usize> = (0..columns.len()).filter(|i| columns[*i].1 == DataType::Record && row(&columns[*i].0)).collect();
    if crate::ast::modifying(&c.query.with).is_some() {
        return pg_err!(code::FEATURE_NOT_SUPPORTED, "views must not contain data-modifying statements in WITH");
    }
    let c = &expand_stars(cat, info, c)?;
    if c.columns.len() > columns.len() {
        return pg_err!(code::SYNTAX_ERROR, "CREATE VIEW specifies more column names than columns");
    }
    for (i, n) in c.columns.iter().enumerate() {
        columns[i].0 = n.clone();
    }
    for (i, (n, _)) in columns.iter().enumerate() {
        if columns[..i].iter().any(|x| &x.0 == n) {
            return pg_err!(code::DUPLICATE_COLUMN, "column \"{n}\" specified more than once");
        }
    }
    // (SEARCH BREADTH FIRST makes rows without a type)
    let search = |n: &str| c.query.with.iter().flat_map(|w| &w.ctes).filter_map(|x| x.search.as_ref()).any(|s| s.breadth && s.seq == n);
    let pseudo = |t: &DataType| *t == DataType::Void || matches!(t, DataType::Array(x) if **x == DataType::Record);
    if let Some((_, (n, t))) = columns.iter().enumerate().find(|(i, c)| pseudo(&c.1) || rows.contains(i) || c.1 == DataType::Record && search(&c.0)) {
        return pg_err!(code::INVALID_TABLE_DEFINITION, "column \"{n}\" has pseudo-type {}", t.name());
    }
    let existing = cat.views.get(&c.name);
    if existing.is_none() && crate::sequence::relation_taken(cat, &c.name) {
        if c.or_replace && (cat.tables.contains_key(&c.name) || cat.sequences.contains_key(&c.name)) {
            return pg_err!(code::WRONG_OBJECT_TYPE, "\"{}\" is not a view", c.name);
        }
        return pg_err!(code::DUPLICATE_TABLE, "relation \"{}\" already exists", c.name);
    }
    if let Some(old) = existing {
        if !c.or_replace {
            return pg_err!(code::DUPLICATE_TABLE, "relation \"{}\" already exists", c.name);
        }
        // checkViewColumns()
        if columns.len() < old.columns.len() {
            return pg_err!(code::INVALID_TABLE_DEFINITION, "cannot drop columns from view");
        }
        for ((on, ot), (nn, nt)) in old.columns.iter().zip(&columns) {
            if on != nn {
                return Err(PgError::new(code::INVALID_TABLE_DEFINITION, format!("cannot change name of view column \"{on}\" to \"{nn}\""))
                    .with_hint("Use ALTER VIEW ... RENAME COLUMN ... to change name of view column instead."));
            }
            if ot != nt {
                return pg_err!(code::INVALID_TABLE_DEFINITION, "cannot change data type of view column \"{on}\" from {} to {}", ot.name(), nt.name());
            }
        }
        for (i, (n, ty)) in old.columns.iter().enumerate() {
            let of = |v: &[u32]| crate::collate::effective(ty, v.get(i).copied().unwrap_or(0));
            let (a, b) = (of(&old.collations), of(&collations));
            if a != b {
                return pg_err!(code::INVALID_TABLE_DEFINITION, "cannot change collation of view column \"{n}\" from \"{}\" to \"{}\"", crate::collate::name(a), crate::collate::name(b));
            }
        }
    }
    if crate::names::bare(&c.name).len() > 63 {
        return pg_err!(code::SYNTAX_ERROR, "identifier too long");
    }
    let oid = existing.map(|v| v.oid).unwrap_or_else(|| storage.alloc_oid());
    let comments = existing.map(|v| v.comments.clone()).unwrap_or_default();
    let defaults = existing.map(|v| v.defaults.clone()).unwrap_or_default();
    let v = View { name: c.name.clone(), oid, columns, collations, query: c.query.clone(), query_sql: c.query_sql.clone(), check_option: c.check_option.clone(), invoker: c.invoker.clone(), barrier: c.barrier.clone(), defaults, target: None, comments };
    check_check_option(cat, info, &v)?;
    if existing.is_some() {
        storage.mark_ddl(txn, oid)?;
        delete_row(storage, txn, &c.name)?;
    }
    store(storage, txn, &v)?;
    let r = ExecResult::command("CREATE VIEW");
    Ok(match &c.temp_on {
        Some(what) => r.with_notice(temporary_notice(&c.name, what)),
        None => r,
    })
}

pub fn temporary_notice(view: &str, what: &str) -> String {
    format!("view \"{view}\" will be a temporary view\u{1}It depends on temporary {what}.")
}

/// Replace a view's stored definition
pub fn write_view(storage: &Storage, txn: &Txn, v: &View) -> PgResult<()> {
    delete_row(storage, txn, &v.name)?;
    store(storage, txn, v)
}

/// The DETAIL lines and notices of views depending on `what`
pub(crate) fn dependency_error(cat: &Catalog, what: &str, verb: &str, deps: &[(String, String)]) -> PgError {
    let lines: Vec<String> = deps.iter().map(|(v, on)| format!("{} depends on {on}", described(cat, v))).collect();
    PgError::new(code::DEPENDENT_OBJECTS_STILL_EXIST, format!("cannot {verb} {what} because other objects depend on it"))
        .with_detail(lines.join("\n"))
        .with_hint("Use DROP ... CASCADE to drop the dependent objects too.")
}

/// DROP VIEW and DROP MATERIALIZED VIEW
pub fn drop_views(storage: &Storage, txn: &Txn, cat: &Catalog, names: &[String], materialized: bool, if_exists: bool, cascade: bool) -> PgResult<ExecResult> {
    let mut notices = Vec::new();
    let mut found = Vec::new();
    let kind = if materialized { "materialized view" } else { "view" };
    for n in names {
        if if materialized { cat.is_matview(n) } else { cat.views.contains_key(n) } {
            found.push(n.clone());
        } else if let Some(b) = cat.broken.get(n).filter(|b| b.view && !materialized) {
            storage.mark_ddl(txn, b.oid)?;
            delete_row(storage, txn, n)?;
        } else if cat.tables.contains_key(n) || cat.views.contains_key(n) || cat.sequences.contains_key(n) {
            return Err(PgError::new(code::WRONG_OBJECT_TYPE, format!("\"{n}\" is not a {kind}")).with_hint(crate::engine::drop_hint(cat, n)));
        } else if if_exists {
            notices.push(("NOTICE", crate::engine::skipping(cat, kind, n)));
        } else {
            return pg_err!(code::UNDEFINED_TABLE, "{kind} \"{n}\" does not exist");
        }
    }
    // (the notice has what depends on the last of them first)
    let mut extra: Vec<Vec<String>> = Vec::new();
    for n in &found {
        let tree: Vec<(String, String)> = dependency_tree(cat, n).into_iter().filter(|d| !found.contains(&d.0)).collect();
        if tree.is_empty() {
            continue;
        }
        if !cascade {
            return Err(dependency_error(cat, &described(cat, n), "drop", &tree));
        }
        let new = tree.into_iter().map(|d| d.0).filter(|d| !extra.iter().any(|e| e.contains(d))).collect();
        extra.push(new);
    }
    let extra: Vec<String> = extra.into_iter().rev().flatten().collect();
    if !extra.is_empty() {
        notices.push(("NOTICE", crate::engine::cascade_notice(&extra.iter().map(|v| described(cat, v)).collect::<Vec<_>>())));
    }
    let gone: Vec<String> = found.iter().chain(&extra).cloned().collect();
    crate::engine::drop_policies(storage, txn, cat, kind, &gone, cascade, &mut notices)?;
    for n in found.iter().chain(&extra) {
        drop_row(storage, txn, cat, n)?;
    }
    let mut r = ExecResult::command(if materialized { "DROP MATERIALIZED VIEW" } else { "DROP VIEW" });
    r.notices = notices;
    Ok(r)
}

/// Views that block dropping `rel` (DROP TABLE); with CASCADE they are
/// dropped and named in a notice
pub fn drop_dependents(storage: &Storage, txn: &Txn, cat: &Catalog, rels: &[String], cascade: bool, notices: &mut Vec<(&'static str, String)>) -> PgResult<()> {
    let mut all: Vec<Vec<String>> = Vec::new();
    for r in rels {
        let deep: Vec<String> = dependent_views_deep(cat, r);
        if deep.is_empty() {
            continue;
        }
        if !cascade {
            return Err(dependency_error(cat, &described(cat, r), "drop", &dependency_tree(cat, r)));
        }
        let new = deep.into_iter().filter(|v| !all.iter().any(|e| e.contains(v))).collect();
        all.push(new);
    }
    let all: Vec<String> = all.into_iter().rev().flatten().collect();
    if all.is_empty() {
        return Ok(());
    }
    notices.push(("NOTICE", crate::engine::cascade_notice(&all.iter().map(|v| described(cat, v)).collect::<Vec<_>>())));
    for v in &all {
        drop_row(storage, txn, cat, v)?;
    }
    Ok(())
}

/// ALTER TABLE on a view: RENAME TO, RENAME COLUMN, OWNER TO
pub fn alter_view(storage: &Storage, txn: &Txn, cat: &Catalog, info: &SessionInfo, v: &View, actions: &[crate::ast::AlterAction], as_view: bool) -> PgResult<ExecResult> {
    use crate::ast::AlterAction as A;
    let mut nv = v.clone();
    for a in actions {
        match a {
            A::OwnerTo { .. } => {}
            A::RenameTable { to } => {
                crate::schema::rename_relation(storage, txn, cat, &v.name, to)?;
                return Ok(ExecResult::command(if as_view { "ALTER VIEW" } else { "ALTER TABLE" }));
            }
            A::SetSchema { schema } => {
                crate::schema::move_relation(storage, txn, cat, &v.name, schema)?;
                return Ok(ExecResult::command(if as_view { "ALTER VIEW" } else { "ALTER TABLE" }));
            }
            A::RenameColumn { from, to } => {
                let Some(i) = nv.columns.iter().position(|c| &c.0 == from) else {
                    return pg_err!(code::UNDEFINED_COLUMN, "column \"{from}\" does not exist");
                };
                if nv.columns.iter().any(|c| &c.0 == to) {
                    return pg_err!(code::DUPLICATE_COLUMN, "column \"{to}\" of relation \"{}\" already exists", v.name);
                }
                nv.columns[i].0 = to.clone();
                if let Some(d) = nv.defaults.remove(from) {
                    nv.defaults.insert(to.clone(), d);
                }
                if let Some(c) = nv.comments.remove(&CommentTarget::Column(from.clone())) {
                    nv.comments.insert(CommentTarget::Column(to.clone()), c);
                }
            }
            A::SetViewOptions { options } => {
                for (n, o) in options {
                    *(match n.as_str() {
                        "check_option" => &mut nv.check_option,
                        "security_barrier" => &mut nv.barrier,
                        _ => &mut nv.invoker,
                    }) = o.clone();
                }
                check_check_option(cat, info, &nv)?;
            }
            A::SetDefault { column, default } => {
                let Some((_, ty)) = nv.columns.iter().find(|c| &c.0 == column) else {
                    return pg_err!(code::UNDEFINED_COLUMN, "column \"{column}\" of relation \"{}\" does not exist", v.name);
                };
                match default {
                    Some(d) => {
                        crate::engine::check_default(cat, info, d, column, ty)?;
                        nv.defaults.insert(column.clone(), d.clone());
                    }
                    None => drop(nv.defaults.remove(column)),
                }
            }
            x => {
                return match crate::engine::alter_action_name(x) {
                    Some(what) => Err(PgError::new(code::WRONG_OBJECT_TYPE, format!("ALTER action {what} cannot be performed on relation \"{}\"", crate::names::bare(&v.name))).with_detail("This operation is not supported for views.")),
                    None => pg_err!(code::WRONG_OBJECT_TYPE, "\"{}\" is not a table", v.name),
                };
            }
        }
    }
    storage.mark_ddl(txn, v.oid)?;
    delete_row(storage, txn, &v.name)?;
    store(storage, txn, &nv)?;
    Ok(ExecResult::command(if as_view { "ALTER VIEW" } else { "ALTER TABLE" }))
}

/// For the catalogs: the view's columns by attribute number
pub fn columns_of(v: &View) -> BTreeMap<usize, (String, DataType)> {
    v.columns.iter().cloned().enumerate().map(|(i, c)| (i + 1, c)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Definitions as versions before DEFAULTS wrote them
    #[test]
    fn trailing_comments() {
        let v = load("v", 1, r#"CREATE VIEW "v" ("a" integer) AS SELECT a FROM t COMMENTS (TABLE 'x COMMENTS (y', COLUMN "a" 'it''s')"#).unwrap();
        assert_eq!(v.query_sql, "SELECT a FROM t");
        assert_eq!(v.comments.get(&CommentTarget::Table).unwrap(), "x COMMENTS (y");
        assert_eq!(v.comments.get(&CommentTarget::Column("a".into())).unwrap(), "it's");
        let v = load("v", 1, r#"CREATE VIEW "v" ("a" integer) AS SELECT a FROM t WHERE a > 0 WITH LOCAL CHECK OPTION COMMENTS (TABLE 'x')"#).unwrap();
        assert_eq!((v.check_option.as_deref(), v.comments.len()), (Some("local"), 1));
        // written anew, it reads back
        assert_eq!(load("v", 1, &view_sql(&v)).unwrap().comments, v.comments);
        assert!(load("v", 1, "CREATE VIEW v (a nope) AS SELECT 1").is_err());
    }
}
