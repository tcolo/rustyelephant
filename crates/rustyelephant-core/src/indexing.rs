//! Indexes on expressions, and partial ones: the parts of
//! commands/indexcmds.c (DefineIndex(), ComputeIndexAttrs(),
//! CheckPredicate()), parser/parse_utilcmd.c transformIndexStmt(),
//! catalog/index.c FormIndexDatum(), executor/execIndexing.c and
//! access/index/genam.c BuildIndexValueDescription() that are about them.
//!
//! An index keeps its expressions as written (with the names resolved);
//! `Rules` has them bound, once for each catalog.
//!
//! Portions Copyright (c) 1996-2026, PostgreSQL Global Development Group
//! Portions Copyright (c) 1994, Regents of the University of California

use crate::analyze::{Binder, SessionInfo, errpos};
use crate::ast::{CreateIndexStmt, ExclOp, Expr};
use crate::catalog::{Catalog, EXPR, Index, IndexMore, IndexOption, Row, Table};
use crate::error::{PgError, PgResult, code};
use crate::exec::{ExecCtx, eval};
use crate::names;
use crate::plan::BExpr;
use crate::storage::{Storage, Txn};
use crate::types::{DataType, Datum};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

pub const SYSTEM: [&str; 6] = ["tableoid", "ctid", "xmin", "xmax", "cmin", "cmax"];

/// Who maintains an index: for calls of functions in its expressions
pub type By<'a> = (&'a Catalog, &'a SessionInfo);

/// An index over the rows of its table
#[derive(Debug, Clone)]
pub struct Rule {
    more: Option<Arc<IndexMore>>,
    width: usize,
    pub keys: Vec<BExpr>,
    pub types: Vec<DataType>,
    pred: Option<BExpr>,
    /// the keys and the parts of the predicate as conditions of a query
    /// look after planning
    pub planned: Vec<BExpr>,
    pub implied: Vec<BExpr>,
}

/// What was made of the indexes that have expressions, by oid
#[derive(Debug, Clone, Default)]
pub struct Rules(Arc<Mutex<HashMap<u32, Arc<Rule>>>>);

impl Rules {
    pub fn get(&self, cat: &Catalog, t: &Table, i: &Index) -> PgResult<Arc<Rule>> {
        let known = self.0.lock().unwrap_or_else(|e| e.into_inner()).get(&i.oid).cloned();
        if let Some(r) = known
            && r.width == t.columns.len()
            && match (&r.more, &i.more) {
                (Some(a), Some(b)) => Arc::ptr_eq(a, b),
                (None, None) => true,
                _ => false,
            }
        {
            return Ok(r);
        }
        let r = Arc::new(Rule::new(cat, t, &i.columns, i.more.as_ref())?);
        if i.oid != 0 {
            self.0.lock().unwrap_or_else(|e| e.into_inner()).insert(i.oid, r.clone());
        }
        Ok(r)
    }
}

impl Rule {
    /// The expressions are immutable, and constants in them do not depend on
    /// settings: they mean the same in every session
    pub fn new(cat: &Catalog, t: &Table, columns: &[usize], more: Option<&Arc<IndexMore>>) -> PgResult<Rule> {
        let info = SessionInfo::default();
        let none = IndexMore::default();
        let m = more.map_or(&none, |m| m);
        let mut exprs = m.exprs.iter();
        let (mut keys, mut types) = (vec![], vec![]);
        for &c in columns {
            if c != EXPR {
                keys.push(BExpr::Column(c));
                types.push(t.columns[c].ty.clone());
                continue;
            }
            let mut b = Binder::plain(cat, &info);
            b.push_table_scope(t, None);
            let (x, ty) = b.bind_scalar(exprs.next().expect("an expression for each"))?;
            keys.push(in_table(&x, t.oid));
            types.push(ty);
        }
        let pred = match &m.pred {
            Some(p) => {
                let mut b = Binder::plain(cat, &info);
                b.push_table_scope(t, None);
                Some(in_table(&b.bind_bool(p, "WHERE")?, t.oid))
            }
            None => None,
        };
        let s = crate::optimizer::Settings::default();
        // (a key with a collation of its own is not that of a query's operators)
        // nor are the operators of a user's class, unless it has the same
        let class = |o: &IndexOption| o.opclass.as_deref().and_then(crate::opclasscmds::referenced).and_then(crate::opclasscmds::class);
        let own = |k: usize| m.options.get(k).is_some_and(|o| o.collation.is_some() || o.own() && class(o).is_none_or(|c| !crate::opclasscmds::like_default(&c).2));
        let planned = keys.iter().enumerate().map(|(i, k)| if own(i) { BExpr::WindowRef(usize::MAX) } else { crate::optimizer::expr(k.clone(), cat, &s) }).collect();
        let implied = pred.iter().flat_map(|p| crate::optimizer::conjuncts(&crate::optimizer::scan_qual(p.clone(), cat, &s)).into_iter().cloned().collect::<Vec<_>>()).collect();
        Ok(Rule { more: more.cloned(), width: t.columns.len(), keys, types, pred, planned, implied })
    }

    /// The operator classes of a GIN or BRIN index
    pub fn classes(&self, i: &Index) -> Vec<crate::gin::Class> {
        if i.method() == crate::brin::BRIN {
            return self.types.iter().enumerate().map(|(k, t)| crate::gin::Class::Brin(crate::brin::kind_of(i.more.as_deref(), k, t))).collect();
        }
        self.types.iter().enumerate().map(|(k, t)| crate::gin::class_of(i.more.as_deref(), k, t)).collect()
    }

    /// FormIndexDatum(): the values of a row; None if it is not in the index
    pub fn values(&self, row: &Row, ctx: &ExecCtx) -> PgResult<Option<Vec<Datum>>> {
        if let Some(p) = &self.pred
            && eval(p, row, ctx, None)? != Datum::Bool(true)
        {
            return Ok(None);
        }
        self.keys
            .iter()
            .map(|k| match k {
                BExpr::Column(c) => Ok(row[*c].clone()),
                k => eval(k, row, ctx, None),
            })
            .collect::<PgResult<Vec<_>>>()
            .map(Some)
    }
}

fn in_table(e: &BExpr, oid: u32) -> BExpr {
    e.transform(&mut |x| matches!(x, BExpr::TableOid).then_some(BExpr::Const(Datum::Oid(oid))))
}

/// The values of the columns that an index includes
pub fn included(i: &Index, row: &Row) -> Row {
    i.include().iter().map(|&c| row[c].clone()).collect()
}

/// The columns of the key, then those that are included
pub fn all_columns(columns: &[usize], more: Option<&IndexMore>) -> Vec<usize> {
    columns.iter().chain(more.iter().flat_map(|m| &m.include)).copied().collect()
}

/// The index of a partition for one of its parent: the columns by name
pub fn for_child(more: &Option<Arc<IndexMore>>, p: &Table, c: &Table) -> Option<Arc<IndexMore>> {
    let mut m = (**more.as_ref()?).clone();
    m.include = m.include.iter().filter_map(|&k| c.column_index(&p.columns[k].name)).collect();
    (m.replident, m.clustered) = (false, false);
    m.settled()
}

/// ComputeIndexAttrs() for the columns of INCLUDE
fn include(t: &Table, ci: &CreateIndexStmt) -> PgResult<Vec<usize>> {
    let mut out = Vec::new();
    for e in &ci.tail.include {
        let bad = |m: &str| Err(errpos(PgError::new("42P17", m), e.loc.get()));
        let Some(n) = &e.name else {
            return Err(errpos(PgError::new(code::FEATURE_NOT_SUPPORTED, "expressions are not supported in included columns"), e.loc.get()));
        };
        let Some(c) = t.column_index(n) else {
            if SYSTEM.contains(&n.as_str()) {
                return Err(PgError::new(code::FEATURE_NOT_SUPPORTED, "index creation on system columns is not supported"));
            }
            if ci.elems.iter().any(|e| e.excl.is_some()) {
                return Err(PgError::new(code::UNDEFINED_COLUMN, format!("column \"{n}\" named in key does not exist")));
            }
            return Err(errpos(PgError::new(code::UNDEFINED_COLUMN, format!("column \"{n}\" does not exist")), e.loc.get()));
        };
        if e.collation.is_some() {
            return bad("including column does not support a collation");
        }
        if e.opclass.is_some() {
            return bad("including column does not support an operator class");
        }
        if e.desc {
            return bad("including column does not support ASC/DESC options");
        }
        if e.nulls_first.is_some() {
            return bad("including column does not support NULLS FIRST/LAST options");
        }
        out.push(c);
    }
    Ok(out)
}

/// The values of a row in an index of its table
pub fn values(storage: &Storage, txn: &Txn, by: By, t: &Table, i: &Index, row: &Row) -> PgResult<Option<Vec<Datum>>> {
    if i.more.is_none() {
        return Ok(Some(i.columns.iter().map(|&c| row[c].clone()).collect()));
    }
    let rule = by.0.index_rules.get(by.0, t, i)?;
    let src = crate::engine::TxnRows::new(storage, txn, by.0);
    rule.values(row, &ExecCtx::new(by.0, &src, &[], by.1))
}

// ----------------------------------------------------------------------
// CREATE INDEX
// ----------------------------------------------------------------------

/// A definition's columns, expressions and predicate, as it was stored
pub fn stored(t: &Table, ci: &CreateIndexStmt) -> Option<(Vec<usize>, Option<Arc<IndexMore>>)> {
    let mut columns = Vec::new();
    let method = crate::opclasscmds::index_method(&ci.method).ok()?;
    let mut more = IndexMore { pred: ci.pred.clone(), method: if method == crate::opclasscmds::BTREE { 0 } else { method }, period: ci.period, ..Default::default() };
    for e in &ci.tail.include {
        more.include.push(t.column_index(e.name.as_ref()?)?);
    }
    (more.nulls_not_distinct, more.with, more.replident, more.clustered) = (ci.tail.nulls_not_distinct, ci.tail.with.clone(), ci.tail.replident, ci.tail.clustered);
    more.tablespace = crate::tablespace::of_token(&ci.tail.tablespace);
    for e in &ci.elems {
        match (&e.name, &e.expr) {
            (Some(n), _) => columns.push(t.column_index(n)?),
            (None, Some(x)) => {
                columns.push(EXPR);
                more.exprs.push(x.clone());
            }
            _ => return None,
        }
        more.options.push(IndexOption { desc: e.desc, nulls_first: e.nulls_first.unwrap_or(e.desc), collation: e.collation.clone(), opclass: e.opclass.clone(), params: e.params.clone(), excl: if let Some(ExclOp::Oid(o)) = e.excl { Some(o) } else { None }, target: e.target });
    }
    Some((columns, more.settled()))
}

/// transformIndexStmt(), CheckPredicate() and ComputeIndexAttrs()
pub fn define(cat: &Catalog, info: &SessionInfo, t: &Table, ci: &CreateIndexStmt) -> PgResult<(Vec<usize>, Option<Arc<IndexMore>>)> {
    // a COLLATE clause around the expression is the column's
    let mut ci = ci.clone();
    for e in &mut ci.elems {
        while let Some(Expr::Collate { expr, collation, loc, .. }) = &e.expr {
            let (x, c) = ((**expr).clone(), collation.clone());
            e.loc = *loc;
            e.collation.get_or_insert(c);
            e.expr = Some(x);
        }
    }
    let ci = &ci;
    let not_yet = |m: &str| PgError::new(code::FEATURE_NOT_SUPPORTED, m);
    let bad = |m: &str| PgError::new("42P17", m);
    let no_system = |e: &Expr| {
        let mut found = false;
        crate::analyze::walk_expr(e, &mut |x| found |= matches!(x, Expr::ColumnRef(p, _) if p.last().is_some_and(|c| SYSTEM.contains(&c.as_str()) && t.column_index(c).is_none())));
        found
    };
    // DefineIndex()
    use crate::opclasscmds::{BTREE, HASH, SPGIST};
    if ci.method == "rtree" {
        let mut notices = info.calls.notices.lock().unwrap_or_else(|e| e.into_inner());
        notices.push(("NOTICE", "substituting access method \"gist\" for obsolete method \"rtree\"".into()));
    }
    let method = crate::opclasscmds::index_method(&ci.method)?;
    let cannot = |what: &str| Err(not_yet(&format!("access method \"{}\" does not support {what}", crate::opclasscmds::method_name(method))));
    if ci.unique && method != BTREE {
        return cannot("unique indexes");
    }
    if !ci.tail.include.is_empty() && !matches!(method, BTREE | crate::opclasscmds::GIST | SPGIST) {
        return cannot("included columns");
    }
    if ci.elems.len() > 1 && matches!(method, HASH | SPGIST) {
        return cannot("multicolumn indexes");
    }
    if crate::opclasscmds::only_bitmaps(method) && ci.elems.iter().any(|e| e.excl.is_some()) {
        return cannot("exclusion constraints");
    }
    let system = || not_yet("index creation on system columns is not supported");
    let subquery = |e: &Expr, what: &str| crate::ri::first_sublink(e).map_or(Ok(()), |loc| Err(errpos(not_yet(&format!("cannot use subquery in index {what}")), loc)));
    let mut b = Binder::plain(cat, info);
    b.push_table_scope(t, None);
    let mut sys = false;
    let mut pred = None;
    if let Some(w) = &ci.pred {
        subquery(w, "predicate")?;
        if no_system(w) {
            return Err(system());
        }
        b.set_expr_kind("index predicates");
        let x = b.bind_bool(w, "WHERE")?;
        pred = Some((w, x));
    }
    let mut bound: Vec<Option<(BExpr, DataType)>> = Vec::new();
    for e in &ci.elems {
        let Some(x) = &e.expr else {
            bound.push(None);
            continue;
        };
        subquery(x, "expression")?;
        sys |= no_system(x);
        if sys {
            return Err(system());
        }
        b.set_expr_kind("index expressions");
        let (bx, ty) = b.bind_scalar(x)?;
        bound.push(Some((bx, ty)));
    }
    b.check_calls()?;
    let mutable = |e: &Expr, x: &BExpr| {
        let mut called = Binder::plain(cat, info);
        called.push_table_scope(t, None);
        let _ = called.bind_scalar(e);
        crate::partition::mutable(t, e) || crate::optimizer::has_volatile(x) || called.called.iter().any(|f| cat.functions.get(f).is_some_and(|f| f.volatile != 'i'))
    };
    if let Some((w, x)) = &pred
        && mutable(w, x)
    {
        return Err(bad("functions in index predicate must be marked IMMUTABLE"));
    }
    let mut columns = Vec::new();
    let mut more = IndexMore { pred: pred.map(|(w, _)| settled(cat, info, t, w, true)), method: if method == BTREE { 0 } else { method }, ..Default::default() };
    for (e, bound) in ci.elems.iter().zip(bound) {
        let at = e.loc.get();
        let ty = match (&e.name, bound) {
            (Some(n), _) => {
                let Some(c) = t.column_index(n) else {
                    if SYSTEM.contains(&n.as_str()) {
                        return Err(system());
                    }
                    if e.excl.is_some() {
                        return Err(PgError::new(code::UNDEFINED_COLUMN, format!("column \"{n}\" named in key does not exist")));
                    }
                    return Err(errpos(PgError::new(code::UNDEFINED_COLUMN, format!("column \"{n}\" does not exist")), at));
                };
                columns.push(c);
                t.columns[c].ty.clone()
            }
            // "(column)"
            (_, Some((BExpr::Column(c), ty))) => {
                columns.push(c);
                ty
            }
            (_, Some((x, ty))) => {
                let ex = e.expr.as_ref().expect("it was bound");
                if mutable(ex, &x) {
                    return Err(errpos(bad("functions in index expression must be marked IMMUTABLE"), at));
                }
                columns.push(EXPR);
                more.exprs.push(settled(cat, info, t, ex, false));
                ty
            }
            _ => unreachable!("a column or an expression"),
        };
        let natural = match columns.last() {
            Some(c) if *c != EXPR => t.columns[*c].collation(),
            _ => more.exprs.last().map_or(0, |x| crate::parse_expr::collation_of(x, t)),
        };
        let collatable = crate::collate::of_type(ty.oid()) != 0;
        let mut collation = None;
        if let Some(c) = &e.collation {
            if !collatable {
                return Err(errpos(PgError::new(code::DATATYPE_MISMATCH, format!("collations are not supported by type {}", ty.name())), at));
            }
            let oid = crate::collate::existing(c)?;
            crate::collate::ctype(oid)?;
            collation = (oid != natural).then(|| crate::collate::stored(oid));
        } else if collatable && natural == 0 {
            return Err(errpos(PgError::new("42P22", "could not determine which collation to use for index expression").with_hint("Use the COLLATE clause to set the collation explicitly."), at));
        }
        let class = crate::opclasscmds::resolve(method, e.opclass.as_deref(), ty.oid())?;
        let mut opclass = crate::opclasscmds::kept(&class);
        // (the default class of char(n), for another type)
        if opclass.is_none() && names::bare(&class.key) == "bpchar_ops" && !matches!(crate::pgtype::base_type(&ty), DataType::Char(_)) {
            opclass = Some("bpchar_ops".into());
        }
        if !e.params.is_empty() {
            crate::reloptions::check_class_options(method, names::bare(&class.key), &e.params)?;
            opclass.get_or_insert_with(|| names::bare(&class.key).to_string());
        }
        if method != BTREE {
            // ComputeIndexAttrs(): the columns have no order (amcanorder)
            let am = crate::opclasscmds::method_name(method);
            if e.desc {
                return Err(errpos(not_yet(&format!("access method \"{am}\" does not support ASC/DESC options")), at));
            }
            if e.nulls_first.is_some() {
                return Err(errpos(not_yet(&format!("access method \"{am}\" does not support NULLS FIRST/LAST options")), at));
            }
            crate::opclasscmds::usable(&class)?;
            // initGinState()
            if method == crate::opclasscmds::GIN
                && let Some(elem) = crate::pgtype::base_type(&ty).elem_type()
                && !crate::analyze::has_order(&elem)
            {
                return Err(PgError::new(code::UNDEFINED_FUNCTION, format!("could not identify a comparison function for type {}", elem.name())));
            }
        } else if class.oid >= crate::pgcat::FIRST_NORMAL_OID {
            crate::opclasscmds::sorts(&class, &ty)?;
        }
        if ci.unique && !crate::opclasscmds::like_default(&class).1 {
            return Err(not_yet("unique indexes whose operator class has an equality operator of its own are not implemented yet"));
        }
        if columns.last() == Some(&EXPR) && matches!(ty, DataType::Unknown | DataType::Record | DataType::Void) {
            let name = column_names(t, &columns, Some(&more)).pop().unwrap_or_default();
            return Err(PgError::new("42P16", format!("column \"{name}\" has pseudo-type {}", ty.name())));
        }
        let excl = e.excl.as_ref().map(|op| crate::exclusion::operator(op, &ty, &class)).transpose().map_err(|e| if e.sqlstate == code::WRONG_OBJECT_TYPE { errpos(e, at) } else { e })?;
        more.options.push(IndexOption { desc: e.desc, nulls_first: e.nulls_first.unwrap_or(e.desc), collation, opclass, params: e.params.clone(), excl, target: e.target });
    }
    more.include = include(t, ci)?;
    more.nulls_not_distinct = ci.tail.nulls_not_distinct && ci.unique;
    crate::reloptions::check_index_options(method, &ci.tail.with)?;
    more.with = ci.tail.with.clone();
    more.tablespace = crate::tablespace::of_token(&ci.tail.tablespace);
    crate::generated::check_index(t, &all_columns(&columns, Some(&more)), "indexes")?;
    if more.exprs.iter().chain(&more.pred).any(|e| crate::generated::reference(t, e, "v", crate::generated::has(t, crate::generated::VIRTUAL)).is_some()) {
        return Err(not_yet("indexes on virtual generated columns are not supported"));
    }
    let more = more.settled();
    // it means the same in every session, or it is an error now
    Rule::new(cat, t, &columns, more.as_ref()).map_err(|e| PgError { position: None, ..e })?;
    Ok((columns, more))
}

/// An expression as it is stored: columns without the table's name (the
/// partitions have others), and dates and times as they are understood now
pub(crate) fn settled(cat: &Catalog, info: &SessionInfo, t: &Table, e: &Expr, pred: bool) -> Expr {
    let mut e = e.clone();
    fn bare(e: &mut Expr, t: &Table) {
        if let Expr::ColumnRef(p, _) = e {
            if p.len() > 1 && p.last().is_some_and(|n| t.column_index(n).is_some()) {
                p.drain(..p.len() - 1);
            }
            return;
        }
        e.for_each_child_mut(&mut |c| bare(c, t));
    }
    bare(&mut e, t);
    let sql = if pred { crate::syscat::check_expr_sql(t, &e, false) } else { crate::partition::key_expr_sql(t, &e, false).0 };
    if ["::timestamp", "::date", "::time", "::interval"].iter().any(|n| sql.contains(n))
        && let Some(x) = again(cat, info, t, &sql)
    {
        return x;
    }
    e
}

/// The text of an expression read again, if it can be
pub(crate) fn again(cat: &Catalog, info: &SessionInfo, t: &Table, sql: &str) -> Option<Expr> {
    let mut e = crate::parser::parse_expr(sql).ok()?;
    crate::resolve::kept(cat, info, |w| w.expr(&mut e));
    let mut b = Binder::plain(cat, info);
    b.push_table_scope(t, None);
    b.bind_scalar(&e).ok().map(|_| e)
}

/// ATPostAlterTypeParse(): the expressions as they are shown, with the types
/// that the table had
pub fn retype(cat: &Catalog, info: &SessionInfo, old: &Table, i: &mut Index) {
    let Some(m) = &mut i.more else { return };
    let m = Arc::make_mut(m);
    for e in &mut m.exprs {
        if let Some(x) = again(cat, info, old, &crate::partition::key_expr_sql(old, e, false).0) {
            *e = x;
        }
    }
    if let Some(p) = &mut m.pred
        && let Some(x) = again(cat, info, old, &crate::syscat::check_expr_sql(old, p, false))
    {
        *p = x;
    }
}

// ----------------------------------------------------------------------
// Names and texts
// ----------------------------------------------------------------------

/// ChooseIndexColumnNames(): each one once
pub fn column_names(t: &Table, columns: &[usize], more: Option<&IndexMore>) -> Vec<String> {
    let mut exprs = more.map_or(&[][..], |m| &m.exprs).iter();
    let mut out: Vec<String> = Vec::new();
    for &c in columns {
        let base = if c == EXPR {
            let n = exprs.next().map(crate::analyze::figure_colname).unwrap_or_default();
            if n == "?column?" { "expr".to_string() } else { n }
        } else {
            t.columns[c].name.clone()
        };
        let cut = |n: usize| base.chars().take(63 - n).collect::<String>();
        let name = if out.contains(&base) { (1..).map(|k: u32| format!("{}{k}", cut(k.to_string().len()))).find(|n| !out.contains(n)).expect("there is one") } else { base.clone() };
        out.push(name);
    }
    out
}

/// The columns as pg_get_indexdef() has them, without their options
pub fn column_defs(t: &Table, columns: &[usize], more: Option<&IndexMore>, pretty: bool) -> Vec<String> {
    let mut exprs = more.map_or(&[][..], |m| &m.exprs).iter();
    columns
        .iter()
        .map(|&c| {
            if c != EXPR {
                return crate::syscat::quote_ident(&t.columns[c].name);
            }
            let (s, call) = crate::partition::key_expr_sql(t, exprs.next().expect("an expression for each"), pretty);
            if call { s } else { format!("({s})") }
        })
        .collect()
}

/// What a definition has after the columns of the key, before WHERE
pub fn tail_sql(t: &Table, more: Option<&IndexMore>, stored: bool) -> String {
    let Some(m) = more else { return String::new() };
    let mut s = String::new();
    if !m.include.is_empty() {
        let q = if stored { crate::syscat::quote_ident } else { |s: &str| crate::pgcat::quote_identifier(s) };
        s.push_str(&format!(" INCLUDE ({})", m.include.iter().map(|&c| q(&t.columns[c].name)).collect::<Vec<_>>().join(", ")));
    }
    if m.nulls_not_distinct {
        s.push_str(" NULLS NOT DISTINCT");
    }
    if stored {
        s.push_str(&crate::reloptions::stored(&m.with));
        s.push_str(&crate::tablespace::clause(m.tablespace));
    } else if !m.with.is_empty() {
        s.push_str(&format!(" WITH ({})", crate::reloptions::flat(&m.with)));
    }
    s
}

/// "(a, lower(b))" of the messages about a key
pub fn key_names(t: &Table, i: &Index) -> String {
    column_defs(t, &i.columns, i.more.as_deref(), true).join(", ")
}

pub fn pred_sql(t: &Table, more: Option<&IndexMore>, pretty: bool) -> Option<String> {
    more?.pred.as_ref().map(|p| crate::syscat::check_expr_sql(t, p, pretty))
}

/// COLLATE, the operator class, ASC and DESC, NULLS FIRST and LAST, where
/// they are not the default
pub fn option_sql(o: &IndexOption, stored: bool) -> String {
    let mut s = o.collation.as_ref().map_or(String::new(), |c| if stored { format!(" COLLATE {}", names::stored(c)) } else { format!(" COLLATE {}", crate::collate::shown(crate::collate::oid_of(c))) });
    let class = o.opclass.as_deref();
    let shown = |c: &str| crate::opclasscmds::shown(c).or_else(|| (!o.params.is_empty()).then(|| crate::pgcat::quote_identifier(c)));
    if let Some(c) = if stored { class.map(crate::pgcat::quote_identifier) } else { class.and_then(shown) } {
        s.push(' ');
        s.push_str(&c);
        if !o.params.is_empty() {
            s.push_str(&format!(" ({})", crate::reloptions::flat(&o.params)));
        }
    }
    s.push_str(match (o.desc, o.nulls_first) {
        (false, false) => "",
        (false, true) => " NULLS FIRST",
        (true, true) => " DESC",
        (true, false) => " DESC NULLS LAST",
    });
    if let Some(op) = o.excl.filter(|_| stored) {
        s.push_str(&format!(" WITH {op}"));
    }
    if let Some(n) = o.target.filter(|_| stored) {
        s.push_str(&format!(" STATISTICS {n}"));
    }
    s
}
