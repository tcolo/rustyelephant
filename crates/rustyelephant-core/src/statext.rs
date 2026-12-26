//! Extended statistics: a port of src/backend/commands/statscmds.c and of
//! src/backend/statistics/extended_stats.c, mvdistinct.c, dependencies.c and
//! mcv.c (PostgreSQL 19.0): CREATE, ALTER and DROP STATISTICS, and what
//! ANALYZE finds out about several columns or expressions together. How the
//! planner uses that is in statext_sel.rs.
//!
//! What was found is kept with the statistics of the table, under names
//! that no column has. There the columns and expressions of an object go by
//! their place in it: attribute numbers can change.
//!
//! Portions Copyright (c) 1996-2026, PostgreSQL Global Development Group
//! Portions Copyright (c) 1994, Regents of the University of California

use crate::acl::{self, CLASS_REL, CLASS_STATEXT, Kind, not_owner};
use crate::analyze::{Binder, SessionInfo, errpos};
use crate::ast::{AlterOpObject, CreateStatsStmt, Expr, StatsAction};
use crate::catalog::{Catalog, EXPR, Index, IndexMore, Row, Table};
use crate::engine::{Database, ExecResult};
use crate::error::{PgError, PgResult, code};
use crate::names;
use crate::pg_err;
use crate::pgcat::quote_identifier;
use crate::pgtype::{pack, unpack};
use crate::plan::BExpr;
use crate::statistics::{ColumnStats, Slot};
use crate::storage::{CATALOG_TREE, Storage, Txn, WriteMode, codec};
use crate::types::{DataType, Datum, compare_datums};
use std::cmp::Ordering;
use std::collections::HashMap;
use std::sync::Arc;

const MAX_DIMENSIONS: usize = 8;
const MAX_TARGET: i32 = 10000;

/// A row of pg_statistic_ext
#[derive(Debug, Clone, PartialEq)]
pub struct Statext {
    pub oid: u32,
    /// the table
    pub rel: u32,
    pub key: String,
    /// in the order of the table
    pub columns: Vec<String>,
    /// of stxkind: 'd' ndistinct, 'f' dependencies, 'm' most common values,
    /// 'e' expressions
    pub kinds: String,
    pub target: Option<i32>,
    pub comment: Option<String>,
    more: Option<Arc<IndexMore>>,
}

/// Those of a table, the oldest first
pub fn of(cat: &Catalog, rel: u32) -> impl Iterator<Item = &Statext> {
    cat.statexts.iter().filter(move |s| s.rel == rel)
}

pub fn by_oid(cat: &Catalog, oid: u32) -> Option<&Statext> {
    cat.statexts.iter().find(|s| s.oid == oid)
}

impl Statext {
    pub fn exprs(&self) -> &[Expr] {
        self.more.as_ref().map_or(&[], |m| &m.exprs)
    }

    fn set_exprs(&mut self, exprs: Vec<Expr>) {
        self.more = (!exprs.is_empty()).then(|| Arc::new(IndexMore { exprs, ..Default::default() }));
    }

    /// The columns and expressions as an index would have them, which
    /// computes them. None: a column is not there
    pub fn as_index(&self, t: &Table) -> Option<Index> {
        let mut columns = self.columns.iter().map(|c| t.column_index(c)).collect::<Option<Vec<_>>>()?;
        columns.extend(self.exprs().iter().map(|_| EXPR));
        Some(Index { name: names::bare(&self.key).into(), oid: self.oid, columns, unique: false, constraint: false, parent: 0, valid: true, more: self.more.clone() })
    }

    /// The attribute number of one of the columns or expressions, by its
    /// place
    fn attribute(&self, t: &Table, at: usize) -> i64 {
        match self.columns.get(at) {
            Some(c) => t.column_index(c).map_or(0, |i| i as i64 + 1),
            None => self.columns.len() as i64 - at as i64 - 1,
        }
    }

    pub fn uses_column(&self, t: &Table, column: &str) -> bool {
        self.columns.iter().any(|c| c == column) || self.exprs().iter().any(|e| crate::ri::check_columns(t, e).iter().any(|c| c == column))
    }

    /// Without columns of the table (it depends on the table then)
    pub fn used(&self, t: &Table) -> Vec<usize> {
        (0..t.columns.len()).filter(|&i| self.uses_column(t, &t.columns[i].name)).collect()
    }

    pub fn describe(&self) -> String {
        format!("statistics object {}", self.shown())
    }

    fn shown(&self) -> String {
        if visible(&self.key) { quote_identifier(names::bare(&self.key)) } else { names::full(&self.key) }
    }

    fn sql(e: &Expr, t: &Table, flags: u32) -> (String, bool) {
        let cols: Vec<(String, DataType)> = t.columns.iter().map(|c| (c.name.clone(), c.ty.clone())).collect();
        match crate::parse_expr::cook_value(e, &t.name, &cols) {
            Ok(n) => {
                let names: Vec<String> = cols.into_iter().map(|c| c.0).collect();
                (crate::ruleutils::deparse_expression_cols(&n, flags, false, &names), crate::ruleutils::looks_like_function(&n))
            }
            Err(_) => (e.to_sql(), false),
        }
    }

    /// pg_get_statisticsobjdef_expressions()
    pub fn expressions(&self, cat: &Catalog) -> Option<Vec<String>> {
        let t = cat.table_by_oid(self.rel)?;
        (!self.exprs().is_empty()).then(|| self.exprs().iter().map(|e| Self::sql(e, t, crate::ruleutils::PRETTYFLAG_INDENT).0).collect())
    }

    /// pg_get_statisticsobj_worker()
    pub fn definition(&self, cat: &Catalog, columns_only: bool) -> Option<String> {
        let t = cat.table_by_oid(self.rel)?;
        let mut all: Vec<String> = self.columns.iter().map(|c| quote_identifier(c)).collect();
        all.extend(self.exprs().iter().map(|e| {
            let (s, call) = Self::sql(e, t, crate::ruleutils::PRETTYFLAG_PAREN);
            if call { s } else { format!("({s})") }
        }));
        let list = all.join(", ");
        if columns_only {
            return Some(list);
        }
        let kinds: Vec<&str> = [('d', "ndistinct"), ('f', "dependencies"), ('m', "mcv")].into_iter().filter(|k| self.kinds.contains(k.0)).map(|k| k.1).collect();
        let kinds = if kinds.len() < 3 && all.len() > 1 { format!(" ({})", kinds.join(", ")) } else { String::new() };
        let schema = names::or_temp(names::schema_of(&self.key));
        Some(format!("CREATE STATISTICS {}.{}{kinds} ON {list} FROM {}", quote_identifier(schema), quote_identifier(names::bare(&self.key)), names::deparsed(&t.name, true)))
    }
}

// ----------------------------------------------------------------------
// How they are stored
// ----------------------------------------------------------------------

fn catalog_key(oid: u32) -> String {
    format!("\u{1}statext {oid}")
}

fn store(storage: &Storage, txn: &Txn, s: &Statext) -> PgResult<()> {
    let exprs: Vec<String> = s.exprs().iter().map(Expr::to_sql).collect();
    if exprs.iter().any(|e| parsed(e).is_none()) {
        return pg_err!(code::FEATURE_NOT_SUPPORTED, "the definition of statistics object \"{}\" cannot be stored", names::bare(&s.key));
    }
    let mut v = vec![s.rel.to_string(), s.key.clone(), pack(&s.columns), pack(&exprs), s.kinds.clone(), s.target.map_or(String::new(), |t| t.to_string())];
    v.extend(s.comment.clone());
    crate::engine::catalog_insert(storage, txn, &catalog_key(s.oid), s.oid, &pack(&v), "statext")
}

fn remove(storage: &Storage, txn: &Txn, oid: u32) -> PgResult<()> {
    storage.write(txn, CATALOG_TREE, vec![Datum::Text(catalog_key(oid))], WriteMode::Delete, None)?;
    Ok(())
}

fn parsed(sql: &str) -> Option<Expr> {
    match crate::parser::parse(&format!("SELECT {sql}")).ok()?.into_iter().next() {
        Some(crate::ast::Statement::Select(q)) => match q.targets.into_iter().next() {
            Some(crate::ast::SelectItem::Expr { expr, .. }) => Some(expr),
            _ => None,
        },
        _ => None,
    }
}

pub fn load(oid: u32, text: &str) -> Option<Statext> {
    let v = unpack(text)?;
    let [rel, key, columns, exprs, kinds, target, rest @ ..] = v.as_slice() else { return None };
    let mut s = Statext {
        oid,
        rel: rel.parse().ok()?,
        key: key.clone(),
        columns: unpack(columns)?,
        kinds: kinds.clone(),
        target: if target.is_empty() { None } else { Some(target.parse().ok()?) },
        comment: rest.first().cloned(),
        more: None,
    };
    s.set_exprs(unpack(exprs)?.iter().map(|e| parsed(e)).collect::<Option<_>>()?);
    Some(s)
}

fn replace(storage: &Storage, txn: &Txn, new: &Statext) -> PgResult<()> {
    remove(storage, txn, new.oid)?;
    store(storage, txn, new)
}

/// RemoveStatisticsById(): with what ANALYZE has found
pub fn delete(storage: &Storage, txn: &Txn, s: &Statext) -> PgResult<()> {
    remove(storage, txn, s.oid)?;
    crate::roles::remove_rights(storage, txn, CLASS_STATEXT, s.oid)?;
    forget(storage, txn, s)
}

fn forget(storage: &Storage, txn: &Txn, s: &Statext) -> PgResult<()> {
    crate::statistics::forget(storage, txn, s.rel, &|n| object_of(n) == Some(s.oid))
}

/// The table is dropped
pub fn relation_dropped(storage: &Storage, txn: &Txn, cat: &Catalog, rel: u32) -> PgResult<()> {
    of(cat, rel).try_for_each(|s| delete(storage, txn, s))
}

/// A column is dropped: what uses it goes, too
pub fn column_dropped(storage: &Storage, txn: &Txn, cat: &Catalog, t: &Table, column: &str) -> PgResult<()> {
    of(cat, t.oid).filter(|s| s.uses_column(t, column)).try_for_each(|s| delete(storage, txn, s))
}

/// RememberStatisticsForRebuilding(): a column gets another type
pub fn column_retyped(storage: &Storage, txn: &Txn, cat: &Catalog, t: &Table, column: &str) -> PgResult<()> {
    of(cat, t.oid).filter(|s| s.uses_column(t, column)).try_for_each(|s| forget(storage, txn, s))
}

pub fn column_renamed(storage: &Storage, txn: &Txn, cat: &Catalog, t: &Table, from: &str, to: &str) -> PgResult<()> {
    for s in of(cat, t.oid).filter(|s| s.uses_column(t, from)) {
        let mut new = s.clone();
        new.columns.iter_mut().filter(|c| *c == from).for_each(|c| *c = to.to_string());
        let mut exprs = s.exprs().to_vec();
        exprs.iter_mut().for_each(|e| crate::engine::rename_column_refs(e, from, to));
        new.set_exprs(exprs);
        replace(storage, txn, &new)?;
    }
    Ok(())
}

/// Something that expressions name has another name
pub fn renamed(storage: &Storage, txn: &Txn, cat: &Catalog, change: &dyn Fn(&mut Expr) -> bool) -> PgResult<()> {
    for s in cat.statexts.iter().filter(|s| !s.exprs().is_empty()) {
        let mut exprs = s.exprs().to_vec();
        if exprs.iter_mut().map(change).fold(false, |a, b| a | b) {
            let mut new = s.clone();
            new.set_exprs(exprs);
            replace(storage, txn, &new)?;
        }
    }
    Ok(())
}

/// ALTER SCHEMA ... RENAME
pub fn schema_renamed(storage: &Storage, txn: &Txn, cat: &Catalog, from: &str, to: &str) -> PgResult<()> {
    for s in cat.statexts.iter().filter(|s| names::schema_of(&s.key) == from) {
        replace(storage, txn, &Statext { key: names::key(to, names::bare(&s.key)), ..s.clone() })?;
    }
    Ok(())
}

// ----------------------------------------------------------------------
// The commands
// ----------------------------------------------------------------------

/// get_statistics_object_oid()
fn find<'c>(cat: &'c Catalog, name: &str) -> PgResult<Option<&'c Statext>> {
    let path = names::path();
    let within = |s: &str| cat.statexts.iter().find(|x| names::bare(&x.key) == names::bare(name) && names::schema_of(&x.key) == s);
    match names::explicit(name) {
        Some(names::TEMP) => Ok(within(&path.temp)),
        Some(s) if !names::schema_exists(s) => Err(names::no_schema(s)),
        Some(s) => Ok(within(s)),
        None => Ok(path.schemas.iter().filter(|s| path.temp.is_empty() || **s != path.temp).find_map(|s| within(s))),
    }
}

fn named<'c>(cat: &'c Catalog, name: &str) -> PgResult<&'c Statext> {
    find(cat, name)?.ok_or_else(|| PgError::new(code::UNDEFINED_OBJECT, format!("statistics object \"{}\" does not exist", names::dotted(name))))
}

/// StatisticsObjIsVisible()
pub fn is_visible(cat: &Catalog, oid: u32) -> Option<bool> {
    let s = by_oid(cat, oid)?;
    Some(find(cat, names::bare(&s.key)).ok().flatten().is_some_and(|x| x.oid == oid))
}

fn visible(key: &str) -> bool {
    let path = names::path();
    path.schemas.iter().any(|s| s == names::schema_of(key))
}

/// `name`: what the error calls it
fn owned(cat: &Catalog, info: &SessionInfo, s: &Statext, name: &str) -> PgResult<()> {
    if cat.sec.owns(info.me.role, CLASS_STATEXT, s.oid) { Ok(()) } else { Err(not_owner(Kind::Statistics, name)) }
}

/// CreateStatistics(). `rights`: check them (not for LIKE)
pub fn create(storage: &Storage, txn: &Txn, cat: &Catalog, info: &SessionInfo, c: &CreateStatsStmt, rights: bool) -> PgResult<ExecResult> {
    let mut r = ExecResult::command("CREATE STATISTICS");
    let unsupported = |m: &str| PgError::new(code::FEATURE_NOT_SUPPORTED, m);
    let Some(rel) = &c.table else {
        return Err(unsupported(if c.tables == 1 { "CREATE STATISTICS only supports relation names in the FROM clause" } else { "only a single relation is allowed in CREATE STATISTICS" }));
    };
    let Some(t) = cat.tables.get(rel) else {
        let what = if cat.views.contains_key(rel) {
            "views"
        } else if cat.sequences.contains_key(rel) {
            "sequences"
        } else if let Some(d) = crate::syscat::lookup(rel) {
            if d.kind != 'v' {
                return pg_err!(code::INSUFFICIENT_PRIVILEGE, "permission denied: \"{}\" is a system catalog", names::bare(rel));
            }
            "views"
        } else if cat.index_owner(rel).is_some() || cat.relation_exists(rel) {
            "indexes"
        } else {
            return Err(cat.missing(rel));
        };
        return Err(PgError::new(code::WRONG_OBJECT_TYPE, format!("cannot define statistics for relation \"{}\"", names::bare(rel))).with_detail(format!("This operation is not supported for {what}.")));
    };
    // transformStatsStmt()
    let mut b = Binder::plain(cat, info);
    b.push_table_scope(t, None);
    b.set_expr_kind("statistics expressions");
    let mut bound: Vec<Option<(BExpr, DataType)>> = Vec::new();
    for e in &c.elems {
        bound.push(match &e.expr {
            Some(x) => {
                if let Some(loc) = crate::ri::first_sublink(x) {
                    return Err(errpos(unsupported("cannot use subquery in statistics expression"), loc));
                }
                let system = |x: &Expr| {
                    let mut found = false;
                    crate::analyze::walk_expr(x, &mut |x| found |= matches!(x, Expr::ColumnRef(p, _) if p.last().is_some_and(|c| crate::indexing::SYSTEM.contains(&c.as_str()) && t.column_index(c).is_none())));
                    found
                };
                if system(x) {
                    return Err(unsupported("statistics creation on system columns is not supported"));
                }
                Some(b.bind_scalar(x)?)
            }
            None => None,
        });
    }
    b.check_calls()?;
    let me = info.me.role;
    if rights && !cat.sec.owns(me, CLASS_REL, t.oid) {
        return Err(not_owner(crate::acl::table_kind(t), names::bare(rel)));
    }
    let key = match &c.name {
        Some(n) => n.clone(),
        None => {
            // ChooseExtendedStatisticName()
            let mut add = String::new();
            for e in &c.elems {
                if !add.is_empty() {
                    add.push('_');
                }
                add.push_str(e.name.as_deref().unwrap_or("expr"));
                if add.len() >= 64 {
                    break;
                }
            }
            let taken = |n: &str| cat.statexts.iter().any(|s| s.key == names::beside(&t.name, n));
            let name = (0..).map(|k| crate::engine::make_object_name(names::bare(&t.name), Some(&add), &if k == 0 { "stat".to_string() } else { format!("stat{k}") })).find(|n| !taken(n)).expect("a free name");
            names::beside(&t.name, &name)
        }
    };
    if rights {
        acl::check_create(cat, info, &key)?;
    }
    let shown = names::bare(&key).to_string();
    if cat.statexts.iter().any(|s| s.key == key) {
        if c.if_not_exists {
            r.notices.push(("NOTICE", format!("statistics object \"{shown}\" already exists, skipping")));
            return Ok(r);
        }
        return pg_err!(code::DUPLICATE_OBJECT, "statistics object \"{shown}\" already exists");
    }
    let n = c.elems.len();
    if n > MAX_DIMENSIONS {
        return pg_err!("54011", "cannot have more than {MAX_DIMENSIONS} columns in statistics");
    }
    let (mut columns, mut exprs): (Vec<usize>, Vec<(BExpr, Expr)>) = (vec![], vec![]);
    for (e, x) in c.elems.iter().zip(bound) {
        let (column, ty) = match (&e.name, x) {
            (Some(name), _) => match t.column_index(name) {
                Some(i) => (Some(i), t.columns[i].ty.clone()),
                None if crate::indexing::SYSTEM.contains(&name.as_str()) => return Err(unsupported("statistics creation on system columns is not supported")),
                None => return pg_err!(code::UNDEFINED_COLUMN, "column \"{name}\" does not exist"),
            },
            (None, Some((BExpr::Column(i), ty))) => (Some(i), ty),
            (None, Some((x, ty))) => {
                let e = crate::indexing::settled(cat, info, t, e.expr.as_ref().expect("it was bound"), false);
                exprs.push((x, e));
                (None, ty)
            }
            (None, None) => unreachable!("a column or an expression"),
        };
        if n > 1 && (!crate::analyze::has_order(&ty) || crate::opclasscmds::default_class(crate::opclasscmds::BTREE, ty.oid())?.is_none()) {
            let on = column.map_or("this expression".to_string(), |i| format!("column \"{}\"", t.columns[i].name));
            return Err(unsupported(&format!("cannot create multivariate statistics on {on}")).with_detail(format!("The type {} has no default btree operator class.", crate::pgcat::format_type_be(ty.oid()))));
        }
        columns.extend(column);
    }
    if n < 2 && exprs.len() != 1 && columns.iter().all(|&i| t.columns[i].generated != Some(crate::generated::VIRTUAL)) {
        return Err(PgError::new("42P17", "cannot create extended statistics on a single non-virtual column").with_detail("Univariate statistics are already built for each individual non-virtual table column."));
    }
    if n == 1 && !c.kinds.is_empty() {
        return Err(unsupported("cannot specify statistics kinds when building univariate statistics"));
    }
    let mut kinds = String::new();
    for (k, name) in [('d', "ndistinct"), ('f', "dependencies"), ('m', "mcv")] {
        if c.kinds.is_empty() && n > 1 || c.kinds.iter().any(|x| x == name) {
            kinds.push(k);
        }
    }
    if let Some(k) = c.kinds.iter().find(|k| !["ndistinct", "dependencies", "mcv"].contains(&k.as_str())) {
        return pg_err!(code::SYNTAX_ERROR, "unrecognized statistics kind \"{k}\"");
    }
    columns.sort_unstable();
    if columns.windows(2).any(|w| w[0] == w[1]) {
        return pg_err!(code::DUPLICATE_COLUMN, "duplicate column name in statistics definition");
    }
    if (0..exprs.len()).any(|i| exprs[..i].iter().any(|e| e.0 == exprs[i].0)) {
        return pg_err!(code::DUPLICATE_COLUMN, "duplicate expression in statistics definition");
    }
    let made = |i: usize| crate::generated::has(t, crate::generated::VIRTUAL) && t.columns[i].generated == Some(crate::generated::VIRTUAL);
    if columns.iter().any(|&i| made(i)) || crate::generated::has(t, crate::generated::VIRTUAL) && exprs.iter().any(|e| crate::ri::check_columns(t, &e.1).iter().any(|c| t.column_index(c).is_some_and(made))) {
        return Err(unsupported("statistics on virtual generated columns are not implemented yet"));
    }
    if !exprs.is_empty() {
        kinds.push('e');
    }
    let oid = storage.alloc_oid();
    let mut s = Statext { oid, rel: t.oid, key, columns: columns.iter().map(|&i| t.columns[i].name.clone()).collect(), kinds, target: None, comment: c.comment.clone(), more: None };
    s.set_exprs(exprs.into_iter().map(|e| e.1).collect());
    // it means the same in every session, or it is an error now
    if let Some(i) = s.as_index(t) {
        crate::indexing::Rule::new(cat, t, &i.columns, i.more.as_ref()).map_err(|e| PgError { position: None, ..e })?;
    }
    store(storage, txn, &s)?;
    if me != acl::BOOTSTRAP {
        crate::roles::own(storage, txn, cat, CLASS_STATEXT, oid, me)?;
    }
    Ok(r)
}

/// generateClonedExtStatsStmt()
pub fn cloned(cat: &Catalog, t: &Table, table: &str, comments: bool) -> Vec<CreateStatsStmt> {
    of(cat, t.oid)
        .map(|s| {
            let kinds = if s.columns.len() + s.exprs().len() < 2 { vec![] } else { [('d', "ndistinct"), ('f', "dependencies"), ('m', "mcv")].into_iter().filter(|k| s.kinds.contains(k.0)).map(|k| k.1.to_string()).collect() };
            let columns = s.columns.iter().map(|c| crate::ast::IndexElem { name: Some(c.clone()), ..Default::default() });
            let elems = columns.chain(s.exprs().iter().map(|e| crate::ast::IndexElem { expr: Some(e.clone()), ..Default::default() })).collect();
            CreateStatsStmt { name: None, if_not_exists: false, kinds, elems, table: Some(table.to_string()), tables: 1, comment: s.comment.clone().filter(|_| comments) }
        })
        .collect()
}

/// AlterStatistics(), and what other objects have, too
pub fn alter(storage: &Storage, txn: &Txn, cat: &Catalog, info: &SessionInfo, name: &str, if_exists: bool, action: &StatsAction) -> PgResult<ExecResult> {
    let mut r = ExecResult::command("ALTER STATISTICS");
    let mut target = None;
    if let StatsAction::Target(n) = action {
        target = n.filter(|n| *n != -1);
        match target {
            Some(n) if n < 0 => return pg_err!(code::INVALID_PARAMETER_VALUE, "statistics target {n} is too low"),
            Some(n) if n > MAX_TARGET => {
                target = Some(MAX_TARGET);
                r.notices.push(("WARNING", format!("lowering statistics target to {MAX_TARGET}")));
            }
            _ => {}
        }
    }
    if if_exists && find(cat, name)?.is_none() {
        r.notices.push(("NOTICE", format!("statistics object \"{}\" does not exist, skipping", names::dotted(name))));
        return Ok(r);
    }
    let s = named(cat, name)?;
    owned(cat, info, s, &if matches!(action, StatsAction::Target(_)) { names::dotted(name) } else { names::bare(&s.key).into() })?;
    let action = match action {
        StatsAction::Target(_) => {
            replace(storage, txn, &Statext { target, ..s.clone() })?;
            return Ok(r);
        }
        StatsAction::Object(a) => a,
    };
    let new = match action {
        AlterOpObject::Owner(to) => {
            let to = crate::roles::role_oid(cat, info, to)?;
            if to != cat.sec.owner(CLASS_STATEXT, s.oid) && !cat.sec.is_superuser(info.me.role) {
                cat.sec.check_can_set_role(info.me.role, to)?;
                acl::check_create(cat, &SessionInfo { me: acl::Me { role: to, ..info.me }, ..info.clone() }, &s.key)?;
            }
            crate::roles::own(storage, txn, cat, CLASS_STATEXT, s.oid, to)?;
            return Ok(r);
        }
        AlterOpObject::Rename(n) => {
            acl::check_create(cat, info, &s.key)?;
            names::beside(&s.key, n)
        }
        AlterOpObject::Schema(to) => {
            if !cat.schemas.contains_key(to) {
                return Err(names::no_schema(to));
            }
            crate::schema::check_move(names::schema_of(&s.key), to)?;
            let new = names::key(to, names::bare(&s.key));
            acl::check_create(cat, info, &new)?;
            if new == s.key {
                return Ok(r);
            }
            new
        }
    };
    if cat.statexts.iter().any(|x| x.key == new) {
        return pg_err!(code::DUPLICATE_OBJECT, "statistics object \"{}\" already exists in schema \"{}\"", names::bare(&new), names::schema_of(&new));
    }
    replace(storage, txn, &Statext { key: new, ..s.clone() })?;
    Ok(r)
}

pub fn comment(storage: &Storage, txn: &Txn, cat: &Catalog, info: &SessionInfo, name: &str, text: Option<String>) -> PgResult<ExecResult> {
    let s = named(cat, name)?;
    owned(cat, info, s, &names::dotted(name))?;
    replace(storage, txn, &Statext { comment: text, ..s.clone() })?;
    Ok(ExecResult::command("COMMENT"))
}

/// RemoveObjects() for DROP STATISTICS
#[allow(clippy::too_many_arguments)]
pub fn drop(db: &Database, txn: &Txn, cat: &Catalog, info: &SessionInfo, list: &[String], if_exists: bool, cascade: bool, ri: &mut crate::ri::RiState) -> PgResult<ExecResult> {
    let mut r = ExecResult::command("DROP STATISTICS");
    let mut roots = Vec::new();
    for n in list {
        let s = match find(cat, n) {
            Ok(Some(s)) => s,
            Err(_) if if_exists => {
                r.notices.push(("NOTICE", format!("schema \"{}\" does not exist, skipping", names::explicit(n).unwrap_or_default())));
                continue;
            }
            Ok(None) if if_exists => {
                r.notices.push(("NOTICE", format!("statistics object \"{}\" does not exist, skipping", names::dotted(n))));
                continue;
            }
            _ => named(cat, n)?,
        };
        let of_schema = cat.schemas.get(names::schema_of(&s.key)).is_some_and(|x| cat.sec.owns(info.me.role, acl::CLASS_SCHEMA, x.oid));
        if !of_schema {
            owned(cat, info, s, &names::dotted(n))?;
        }
        let o = crate::schema::Object::Statistics(s.oid);
        if !roots.contains(&o) {
            roots.push(o);
        }
    }
    if !roots.is_empty() {
        crate::schema::drop_objects(db, txn, cat, info, &roots, cascade, ri, &mut r.notices)?;
    }
    Ok(r)
}

// ----------------------------------------------------------------------
// What ANALYZE finds
// ----------------------------------------------------------------------

/// MCVItem: the values, their frequency, and that which they would have if
/// the columns were independent
#[derive(Debug, Clone, PartialEq)]
pub struct Item {
    pub values: Vec<Datum>,
    pub frequency: f64,
    pub base: f64,
}

/// A row of pg_statistic_ext_data, without the expressions'
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Data {
    pub ndistinct: Option<Vec<(Vec<usize>, f64)>>,
    /// the last one depends on the others
    pub dependencies: Option<Vec<(Vec<usize>, f64)>>,
    pub mcv: Option<Vec<Item>>,
    pub types: Vec<u32>,
}

const KIND_NDISTINCT: i16 = 101;
const KIND_DEPENDENCIES: i16 = 102;
const KIND_ITEMS: i16 = 103;

/// The name that this has among the statistics of the table
fn data_name(oid: u32) -> String {
    format!("\u{1}{oid}")
}

/// The object that statistics of a table are of, by their name
pub fn object_of(name: &str) -> Option<u32> {
    name.strip_prefix('\u{1}')?.split('/').next()?.parse().ok()
}

impl Data {
    fn write(&self, oid: u32, inherited: bool) -> ColumnStats {
        let sets = |kind: i16, l: &[(Vec<usize>, f64)]| {
            let values = l.iter().flat_map(|(at, n)| std::iter::once(at.len()).chain(at.iter().copied()).map(|n| Datum::Int4(n as i32)).chain([Datum::Float8(*n)])).collect();
            Slot { kind, op: 0, numbers: vec![], values }
        };
        let mut slots = Vec::new();
        slots.extend(self.ndistinct.as_ref().map(|l| sets(KIND_NDISTINCT, l)));
        slots.extend(self.dependencies.as_ref().map(|l| sets(KIND_DEPENDENCIES, l)));
        slots.extend(self.mcv.as_ref().map(|l| {
            let mut values: Vec<Datum> = std::iter::once(Datum::Int4(self.types.len() as i32)).chain(self.types.iter().map(|t| Datum::Oid(*t))).collect();
            values.extend(l.iter().flat_map(|i| i.values.iter().cloned().chain([Datum::Float8(i.frequency), Datum::Float8(i.base)])));
            Slot { kind: KIND_ITEMS, op: 0, numbers: vec![], values }
        }));
        ColumnStats { name: data_name(oid), typ: 0, inherited, null_frac: 0.0, width: 0, distinct: 0.0, slots }
    }

    fn read(c: &ColumnStats) -> Option<Data> {
        let sets = |s: &Slot| {
            let mut v = s.values.iter();
            let mut out = Vec::new();
            while let Some(n) = v.next() {
                let at = (0..n.as_i64()?).map(|_| v.next()?.as_i64().map(|n| n as usize)).collect::<Option<Vec<_>>>()?;
                out.push((at, v.next()?.as_f64()?));
            }
            Some(out)
        };
        let mut d = Data::default();
        for s in &c.slots {
            match s.kind {
                KIND_NDISTINCT => d.ndistinct = Some(sets(s)?),
                KIND_DEPENDENCIES => d.dependencies = Some(sets(s)?),
                _ => (d.types, d.mcv) = items(&s.values).map(|(t, i)| (t, Some(i)))?,
            }
        }
        Some(d)
    }
}

fn items(v: &[Datum]) -> Option<(Vec<u32>, Vec<Item>)> {
    let n = v.first()?.as_i64()? as usize;
    let types = v.get(1..n + 1)?.iter().map(Datum::as_oid).collect::<Option<Vec<_>>>()?;
    let items = v[n + 1..].chunks(n + 2).map(|c| Some(Item { values: c.get(..n)?.to_vec(), frequency: c.get(n)?.as_f64()?, base: c.get(n + 1)?.as_f64()? })).collect::<Option<_>>()?;
    Some((types, items))
}

/// All of a table's, by object and whether they are inherited
pub type Found = HashMap<(u32, bool), Arc<Data>>;

pub fn read_all(columns: &[ColumnStats]) -> Found {
    columns.iter().filter(|c| c.typ == 0 && c.name.starts_with('\u{1}')).filter_map(|c| Some(((object_of(&c.name)?, c.inherited), Arc::new(Data::read(c)?)))).collect()
}

/// statext_compute_stattarget()
fn target_of(s: &Statext, target: usize) -> usize {
    s.target.map_or(target, |t| t as usize)
}

/// ComputeExtStatisticsRows(): the largest target of the table's objects
pub fn largest_target(cat: &Catalog, rel: u32, target: usize) -> usize {
    of(cat, rel).map(|s| target_of(s, target)).max().unwrap_or(0)
}

/// StatsBuildData: the values of the sampled rows as numbers in their order,
/// so that rows are compared by these
struct Build {
    /// by column or expression, then by row; NULL is the last
    ranks: Vec<Vec<u32>>,
    /// rows with a value that is too wide, by column or expression
    wide: Vec<Vec<bool>>,
    rows: usize,
}

const NULL: u32 = u32::MAX;

impl Build {
    fn new(values: &[Vec<&Datum>], types: &[DataType]) -> Build {
        let rows = values.first().map_or(0, Vec::len);
        let (mut ranks, mut wide) = (Vec::new(), Vec::new());
        for (v, ty) in values.iter().zip(types) {
            let varlena = crate::pgcat::type_row(crate::pgtype::base_type(ty).oid()).is_some_and(|r| r.len == -1);
            wide.push(if varlena { v.iter().map(|d| !d.is_null() && crate::statistics::var_size(d) > crate::statistics::WIDTH_THRESHOLD).collect() } else { vec![] });
            let mut order: Vec<usize> = (0..rows).filter(|&i| !v[i].is_null()).collect();
            order.sort_by(|&a, &b| compare_datums(v[a], v[b]));
            let mut r = vec![NULL; rows];
            let mut n = 0;
            for (k, &i) in order.iter().enumerate() {
                if k > 0 && compare_datums(v[order[k - 1]], v[i]) != Ordering::Equal {
                    n += 1;
                }
                r[i] = n;
            }
            ranks.push(r);
        }
        Build { ranks, wide, rows }
    }

    fn compare(&self, at: &[usize], a: usize, b: usize) -> Ordering {
        at.iter().map(|&k| self.ranks[k][a].cmp(&self.ranks[k][b])).find(|o| o.is_ne()).unwrap_or(Ordering::Equal)
    }

    /// The rows in the order of these columns
    fn sorted(&self, at: &[usize], wide: bool) -> Vec<usize> {
        let mut v: Vec<usize> = (0..self.rows).filter(|&i| wide || !at.iter().any(|&k| self.wide[k].get(i) == Some(&true))).collect();
        v.sort_by(|&a, &b| self.compare(at, a, b));
        v
    }

    /// ndistinct_for_combination() and estimate_ndistinct()
    fn ndistinct(&self, at: &[usize], total: f64) -> f64 {
        let v = self.sorted(at, true);
        let (mut once, mut count, mut d) = (0, 1, 1);
        for w in v.windows(2) {
            if self.compare(at, w[0], w[1]).is_ne() {
                once += usize::from(count == 1);
                d += 1;
                count = 0;
            }
            count += 1;
        }
        once += usize::from(count == 1);
        let (n, d, f1) = (self.rows as f64, d as f64, once as f64);
        let estimate = n * d / ((n - f1) + f1 * n / total);
        (estimate.max(d).min(total) + 0.5).floor()
    }

    /// dependency_degree(): the share of the rows whose last value depends
    /// on the others
    fn degree(&self, at: &[usize]) -> f64 {
        let v = self.sorted(at, false);
        let (last, first) = at.split_last().expect("two or more");
        let (mut supporting, mut start, mut violated) = (0, 0, false);
        for i in 1..=v.len() {
            if i == v.len() || self.compare(first, v[i - 1], v[i]).is_ne() {
                if !violated {
                    supporting += i - start;
                }
                (start, violated) = (i, false);
            } else if self.ranks[*last][v[i - 1]] != self.ranks[*last][v[i]] {
                violated = true;
            }
        }
        supporting as f64 / self.rows as f64
    }

    /// statext_mcv_build()
    fn mcv(&self, values: &[Vec<&Datum>], total: f64, target: usize) -> Option<Vec<Item>> {
        let all: Vec<usize> = (0..self.ranks.len()).collect();
        let v = self.sorted(&all, false);
        // build_distinct_groups(): a row of each, and how many there are
        let mut groups: Vec<(usize, usize)> = Vec::new();
        for &i in &v {
            match groups.last_mut() {
                Some(g) if self.compare(&all, g.0, i).is_eq() => g.1 += 1,
                _ => groups.push((i, 1)),
            }
        }
        // build_column_frequencies()
        let mut counts: Vec<HashMap<u32, usize>> = vec![HashMap::new(); all.len()];
        for g in &groups {
            all.iter().for_each(|&k| *counts[k].entry(self.ranks[k][g.0]).or_default() += g.1);
        }
        groups.sort_by_key(|g| std::cmp::Reverse(g.1));
        // get_mincount_for_mcv_list()
        let n = self.rows as f64;
        let denom = total - n + 0.04 * n * (total - 1.0);
        let least = if denom == 0.0 { 0.0 } else { n * (total - n) / denom };
        let kept: Vec<Item> = groups
            .iter()
            .take(target)
            .take_while(|g| g.1 as f64 >= least)
            .map(|g| Item {
                values: values.iter().map(|v| v[g.0].clone()).collect(),
                frequency: g.1 as f64 / n,
                base: all.iter().map(|&k| counts[k][&self.ranks[k][g.0]] as f64 / n).product(),
            })
            .collect();
        (!kept.is_empty()).then_some(kept)
    }
}

/// generate_combinations(): the ways to choose k of n
fn combinations(n: usize, k: usize) -> Vec<Vec<usize>> {
    fn more(n: usize, k: usize, from: usize, now: &mut Vec<usize>, out: &mut Vec<Vec<usize>>) {
        if now.len() == k {
            return out.push(now.clone());
        }
        for i in from..n {
            now.push(i);
            more(n, k, i + 1, now, out);
            now.pop();
        }
    }
    let mut out = Vec::new();
    more(n, k, 0, &mut Vec::new(), &mut out);
    out
}

/// BuildRelationExtStatistics(): of the sampled rows. `only`: ANALYZE is for
/// these columns
#[allow(clippy::too_many_arguments)]
pub fn build(storage: &Storage, txn: &Txn, cat: &Catalog, info: &SessionInfo, t: &Table, only: &[String], rows: &[Row], total: f64, target: usize, inherited: bool) -> PgResult<Vec<ColumnStats>> {
    let mut out = Vec::new();
    if rows.is_empty() {
        return Ok(out);
    }
    for s in of(cat, t.oid) {
        let rule = s.as_index(t).and_then(|i| Some((cat.index_rules.get(cat, t, &i).ok()?, i)));
        let Some((rule, index)) = rule.filter(|_| s.columns.iter().all(|c| (only.is_empty() || only.contains(c)) && !t.columns.iter().any(|x| x.name == *c && x.tuning.target == Some(0)))) else {
            // report_ext_stats_not_computed()
            let m = format!("statistics object \"{}.{}\" could not be computed for relation \"{}.{}\"", names::schema_of(&s.key), names::bare(&s.key), names::schema_of(&t.name), names::bare(&t.name));
            info.calls.notices.lock().unwrap_or_else(|e| e.into_inner()).push(("WARNING", m));
            continue;
        };
        let target = target_of(s, target);
        if target == 0 {
            continue;
        }
        crate::interrupt::check_for_interrupts()?;
        // make_build_data()
        let mut made: Vec<Row> = Vec::new();
        if !s.exprs().is_empty() {
            for r in rows {
                made.extend(crate::indexing::values(storage, txn, (cat, info), t, &index, r)?);
            }
        }
        let values: Vec<Vec<&Datum>> = index.columns.iter().enumerate().map(|(k, &c)| if c == EXPR { made.iter().map(|r| &r[k]).collect() } else { rows.iter().map(|r| r.get(c).unwrap_or(&Datum::Null)).collect() }).collect();
        let mut d = Data { types: rule.types.iter().map(DataType::oid).collect(), ..Data::default() };
        if s.kinds.contains(['d', 'f', 'm']) {
            let b = Build::new(&values, &rule.types);
            let n = values.len();
            if s.kinds.contains('d') {
                let mut l = Vec::new();
                for at in (2..=n).flat_map(|k| combinations(n, k)) {
                    crate::interrupt::check_for_interrupts()?;
                    let found = b.ndistinct(&at, total);
                    l.push((at, found));
                }
                d.ndistinct = Some(l);
            }
            if s.kinds.contains('f') {
                let mut l = Vec::new();
                for first in (2..=n).flat_map(|k| combinations(n, k - 1)) {
                    for last in (0..n).filter(|i| !first.contains(i)) {
                        crate::interrupt::check_for_interrupts()?;
                        let at: Vec<usize> = first.iter().copied().chain([last]).collect();
                        let degree = b.degree(&at);
                        if degree != 0.0 {
                            l.push((at, degree));
                        }
                    }
                }
                d.dependencies = Some(l).filter(|l| !l.is_empty());
            }
            if s.kinds.contains('m') {
                d.mcv = b.mcv(&values, total, target);
            }
        }
        out.push(d.write(s.oid, inherited));
        // compute_expr_stats()
        for (k, v) in values.iter().enumerate().filter(|(k, _)| index.columns[*k] == EXPR) {
            out.extend(crate::statistics::column(&crate::statistics::index_column(s.oid, k), &rule.types[k], v.iter().copied(), v.len(), total, target, inherited, true));
        }
    }
    Ok(out)
}

// ----------------------------------------------------------------------
// What the catalogs show
// ----------------------------------------------------------------------

/// pg_ndistinct_out()
pub fn ndistinct_text(s: &Statext, t: &Table, l: &[(Vec<usize>, f64)]) -> String {
    let one = |(at, n): &(Vec<usize>, f64)| format!("{{\"attributes\": [{}], \"ndistinct\": {}}}", at.iter().map(|&i| s.attribute(t, i).to_string()).collect::<Vec<_>>().join(", "), *n as i32);
    format!("[{}]", l.iter().map(one).collect::<Vec<_>>().join(", "))
}

/// pg_dependencies_out()
pub fn dependencies_text(s: &Statext, t: &Table, l: &[(Vec<usize>, f64)]) -> String {
    let one = |(at, n): &(Vec<usize>, f64)| {
        let a: Vec<String> = at.iter().map(|&i| s.attribute(t, i).to_string()).collect();
        let (last, first) = a.split_last().expect("two or more");
        format!("{{\"attributes\": [{}], \"dependency\": {last}, \"degree\": {n:.6}}}", first.join(", "))
    };
    format!("[{}]", l.iter().map(one).collect::<Vec<_>>().join(", "))
}

/// The value of stxdmcv
pub fn mcv_datum(d: &Data) -> Datum {
    let Some(m) = &d.mcv else { return Datum::Null };
    let c = Data { mcv: Some(m.clone()), types: d.types.clone(), ..Data::default() }.write(0, false);
    let mut b = Vec::new();
    codec::encode_row(&mut b, &c.slots[0].values);
    Datum::Bytea(b.into())
}

/// pg_stats_ext_mcvlist_items()
pub fn mcv_items(d: &Datum) -> PgResult<Vec<Row>> {
    let list = if let Datum::Bytea(b) = d { codec::decode_row(&mut codec::Reader::new(b)).and_then(|v| items(&v)) } else { None };
    let Some((_, list)) = list else { return pg_err!(code::INTERNAL_ERROR, "invalid MCV list") };
    let array = |v: Vec<Datum>, ty: DataType| crate::types::ArrayVal::new(v, &ty);
    Ok(list
        .into_iter()
        .enumerate()
        .map(|(i, x)| {
            let nulls = array(x.values.iter().map(|v| Datum::Bool(v.is_null())).collect(), DataType::Bool);
            vec![Datum::Int4(i as i32), array(x.values.iter().map(|v| v.to_text().map_or(Datum::Null, Datum::Text)).collect(), DataType::Text), nulls, Datum::Float8(x.frequency), Datum::Float8(x.base)]
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(n: usize, f: impl Fn(usize) -> Vec<Datum>) -> Vec<Row> {
        (0..n).map(f).collect()
    }

    fn built(rows: &[Row]) -> (Build, Vec<Vec<&Datum>>) {
        let values: Vec<Vec<&Datum>> = (0..rows[0].len()).map(|k| rows.iter().map(|r| &r[k]).collect()).collect();
        let types = vec![DataType::Int4; values.len()];
        (Build::new(&values, &types), values)
    }

    #[test]
    fn numbers_of_known_rows() {
        let int = |n: usize| Datum::Int4(n as i32);
        // the second column depends on the first one, and not the other way
        let rows = sample(1000, |i| vec![int(i % 100), int(i % 100 / 10), if i % 4 == 0 { Datum::Null } else { int(i % 2) }]);
        let (b, values) = built(&rows);
        assert_eq!(b.ndistinct(&[0, 1], 1000.0), 100.0);
        assert_eq!(b.degree(&[0, 1]), 1.0);
        assert_eq!(b.degree(&[1, 0]), 0.0);
        let m = b.mcv(&values, 1000.0, 5).unwrap();
        assert_eq!(m.len(), 5);
        assert!((m[0].frequency - 0.01).abs() < 1e-9 && (m[0].base - 0.01 * 0.1 * 0.25).abs() < 1e-9 || (m[0].base - 0.01 * 0.1 * 0.5).abs() < 1e-9);
        let d = Data { ndistinct: Some(vec![(vec![0, 2], 7.0)]), dependencies: Some(vec![(vec![2, 0, 1], 0.5)]), mcv: Some(m), types: vec![23; 3] };
        assert_eq!(Data::read(&d.write(5, true)).unwrap(), d);
    }

    #[test]
    fn combinations_in_order() {
        assert_eq!(combinations(3, 2), [vec![0, 1], vec![0, 2], vec![1, 2]]);
        assert_eq!(combinations(8, 4).len(), 70);
    }
}
