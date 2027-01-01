//! Rules: CREATE, ALTER and DROP RULE (rewriteDefine.c, rewriteRemove.c,
//! transformRuleStmt() of parse_utilcmd.c), and what they make of a
//! statement that changes data (rewriteHandler.c, PostgreSQL 19.0).
//!
//! PostgreSQL rewrites the parse tree: the original statement's range table
//! and conditions go into the rule's action, and the expressions that the
//! statement assigns take the places of the columns of NEW. Here that
//! happens to the statement as it was parsed: the rows that the original
//! statement is about are a subquery in the action's FROM, whose columns
//! are those of OLD and NEW that the action uses. So an action sees what
//! the statements before it have changed, and volatile expressions are
//! evaluated again, as in PostgreSQL.
//!
//! Portions Copyright (c) 1996-2026, PostgreSQL Global Development Group
//! Portions Copyright (c) 1994, Regents of the University of California

use crate::analyze::{Binder, SessionInfo, figure_colname};
use crate::ast::*;
use crate::catalog::Catalog;
use crate::engine::ExecResult;
use crate::error::{PgError, PgResult, code};
use crate::names;
use crate::pg_err;
use crate::rewrite::TargetRel;
use crate::storage::{CATALOG_TREE, Storage, Txn, WriteMode};
use crate::types::{DataType, Datum};
use std::collections::BTreeSet;

/// The subquery with the rows of OLD and NEW
pub const ROWS: &str = "*RULE*";
const VIEW_RULE: &str = "_RETURN";

#[derive(Debug, Clone, PartialEq)]
pub struct Rule {
    pub oid: u32,
    /// the table or view
    pub rel: u32,
    /// ev_enabled: O, D, R or A
    pub enabled: char,
    pub comment: Option<String>,
    pub def: CreateRuleStmt,
}

impl RuleEvent {
    pub fn name(self) -> &'static str {
        match self {
            RuleEvent::Select => "SELECT",
            RuleEvent::Update => "UPDATE",
            RuleEvent::Insert => "INSERT",
            RuleEvent::Delete => "DELETE",
        }
    }
    /// pg_rewrite.ev_type
    pub fn number(self) -> char {
        match self {
            RuleEvent::Select => '1',
            RuleEvent::Update => '2',
            RuleEvent::Insert => '3',
            RuleEvent::Delete => '4',
        }
    }
}

fn key(rel: u32, name: &str) -> String {
    format!("\u{1}rule {rel} {name}")
}

impl Rule {
    fn store(&self, storage: &Storage, txn: &Txn) -> PgResult<()> {
        let mut row = vec![
            Datum::Text(key(self.rel, &self.def.name)),
            Datum::Int8(self.oid as i64),
            Datum::Text(self.def.sql.clone()),
            Datum::Text("rule".into()),
            // (the name is not always the one in the text)
            Datum::Text(format!("{} {} {}", self.rel, self.enabled, self.def.name)),
        ];
        row.extend(self.comment.clone().map(Datum::Text));
        storage.write(txn, CATALOG_TREE, vec![row[0].clone()], WriteMode::Insert, Some(row))?;
        Ok(())
    }

    pub fn remove(&self, storage: &Storage, txn: &Txn) -> PgResult<()> {
        storage.write(txn, CATALOG_TREE, vec![Datum::Text(key(self.rel, &self.def.name))], WriteMode::Delete, None)?;
        Ok(())
    }

    fn replace(&self, storage: &Storage, txn: &Txn, new: &Rule) -> PgResult<()> {
        self.remove(storage, txn)?;
        new.store(storage, txn)
    }

    /// Read a stored one
    pub fn load(row: &[Datum]) -> Option<Rule> {
        let text = |i: usize| match row.get(i) {
            Some(Datum::Text(t)) => Some(t.as_str()),
            _ => None,
        };
        let Some(Datum::Int8(oid)) = row.get(1) else { return None };
        let mut def = parsed(text(2)?)?;
        let mut refs = text(4)?.splitn(3, ' ');
        let (rel, enabled) = (refs.next()?.parse().ok()?, refs.next()?.chars().next()?);
        def.name = refs.next()?.to_string();
        Some(Rule { oid: *oid as u32, rel, enabled, comment: text(5).map(String::from), def })
    }

    /// "rule x on table y"
    pub fn describe(&self, cat: &Catalog) -> String {
        let name = relation_name(cat, self.rel).unwrap_or_default();
        format!("rule {} on {}", self.def.name, crate::views::described(cat, name))
    }

    /// The same with another text
    pub fn with_sql(&self, sql: String) -> Option<Rule> {
        let mut def = parsed(&sql)?;
        def.name = self.def.name.clone();
        Some(Rule { def, ..self.clone() })
    }

    pub fn set_sql(&self, storage: &Storage, txn: &Txn, sql: String) -> PgResult<()> {
        match self.with_sql(sql) {
            Some(new) => self.replace(storage, txn, &new),
            None => pg_err!(code::INTERNAL_ERROR, "a rule cannot be read"),
        }
    }
}

fn parsed(sql: &str) -> Option<CreateRuleStmt> {
    match crate::parser::parse(sql).ok()?.into_iter().next() {
        Some(Statement::CreateRule(r)) => Some(CreateRuleStmt { sql: sql.to_string(), ..*r }),
        _ => None,
    }
}

pub fn relation_name(cat: &Catalog, oid: u32) -> Option<&str> {
    cat.table_by_oid(oid).map(|t| t.name.as_str()).or_else(|| cat.views.values().find(|v| v.oid == oid).map(|v| v.name.as_str()))
}

fn relation_oid(cat: &Catalog, name: &str) -> Option<u32> {
    cat.tables.get(name).map(|t| t.oid).or_else(|| cat.views.get(name).map(|v| v.oid))
}

/// The rules of a relation, by name
pub fn of(cat: &Catalog, rel: u32) -> &[Rule] {
    cat.rewrites.get(&rel).map_or(&[], |v| v.as_slice())
}

pub fn all(cat: &Catalog) -> impl Iterator<Item = &Rule> {
    cat.rewrites.values().flat_map(|l| l.iter())
}

/// The key of an index?
pub fn is_index(cat: &Catalog, key: &str) -> bool {
    // (the search for a relation passes over them)
    let lost = names::explicit(key) == Some(names::NOWHERE);
    relation_oid(cat, key).is_none() && (cat.index_owner(key).is_some() || lost && cat.tables.values().any(|t| t.indexes.iter().any(|i| i.name == names::bare(key))))
}

fn find<'c>(cat: &'c Catalog, table: &str, name: &str) -> PgResult<&'c Rule> {
    let rel = relation_oid(cat, table).unwrap_or(0);
    match of(cat, rel).iter().find(|r| r.def.name == name) {
        Some(r) => Ok(r),
        None => pg_err!(code::UNDEFINED_OBJECT, "rule \"{name}\" for relation \"{}\" does not exist", names::bare(table)),
    }
}

/// The rules of other relations that read or change this one, with the names
/// of theirs
pub fn reading<'c>(cat: &'c Catalog, name: &str) -> Vec<(&'c str, &'c Rule)> {
    let mut v: Vec<_> = all(cat).filter(|r| reads(r, name)).filter_map(|r| Some((relation_name(cat, r.rel)?, r))).filter(|r| r.0 != name).collect();
    v.sort_by_key(|r| r.1.oid);
    v
}

/// The functions of users that it calls
pub fn calls(cat: &Catalog, info: &SessionInfo, r: &Rule) -> BTreeSet<u32> {
    if cat.functions.is_empty() && cat.operators.is_empty() {
        return BTreeSet::new();
    }
    crate::functions::calls(cat, info, |b| analyze(cat, b, &r.def))
}

/// The relations that an action reads or changes
pub fn reads(r: &Rule, name: &str) -> bool {
    r.def.actions.iter().any(|a| target(a).is_some_and(|t| t == name) || crate::parse_cte::statement_references(a).iter().any(|n| n == name))
        || r.def.qual.as_ref().is_some_and(|q| {
            let s = SelectStmt { targets: vec![SelectItem::Expr { expr: q.clone(), alias: None }], ..Default::default() };
            crate::parse_cte::statement_references(&Statement::Select(Box::new(s))).iter().any(|n| n == name)
        })
}

pub fn target(s: &Statement) -> Option<&str> {
    Some(match s {
        Statement::Insert(i) => &i.table,
        Statement::Update(u) => &u.table,
        Statement::Delete(d) => &d.table,
        _ => return None,
    })
}

// ----------------------------------------------------------------------
// The commands
// ----------------------------------------------------------------------

/// DefineRule(), DefineQueryRewrite()
pub fn create(storage: &Storage, txn: &Txn, cat: &Catalog, info: &SessionInfo, s: &CreateRuleStmt) -> PgResult<ExecResult> {
    let bare = names::bare(&s.table);
    let unsupported = |m: &str| PgError::new(code::FEATURE_NOT_SUPPORTED, m);
    if crate::syscat::lookup(&s.table).is_some() {
        return pg_err!("42501", "permission denied: \"{bare}\" is a system catalog");
    }
    if cat.sequences.contains_key(&s.table) {
        return Err(PgError::new(code::WRONG_OBJECT_TYPE, format!("relation \"{bare}\" cannot have rules")).with_detail("This operation is not supported for sequences."));
    }
    if cat.is_matview(&s.table) {
        return Err(unsupported("rules on materialized views are not supported"));
    }
    if is_index(cat, &s.table) {
        return Err(PgError::new(code::WRONG_OBJECT_TYPE, format!("cannot open relation \"{bare}\"")).with_detail("This operation is not supported for indexes."));
    }
    let view = cat.views.get(&s.table);
    let Some(rel) = relation_oid(cat, &s.table) else { return pg_err!(code::UNDEFINED_TABLE, "relation \"{}\" does not exist", names::dotted(&s.table)) };
    check(cat, info, s)?;
    if s.event == RuleEvent::Select {
        let Some(view) = view else {
            let what = if cat.tables[&s.table].partitioned() { "partitioned tables" } else { "tables" };
            return Err(PgError::new(code::WRONG_OBJECT_TYPE, format!("relation \"{bare}\" cannot have ON SELECT rules")).with_detail(format!("This operation is not supported for {what}.")));
        };
        return view_rule(storage, txn, cat, info, s, view);
    }
    let mut returning = false;
    for a in &s.actions {
        let items = match a {
            Statement::Insert(i) => &i.returning,
            Statement::Update(u) => &u.returning,
            Statement::Delete(d) => &d.returning,
            _ => continue,
        };
        if items.is_empty() {
            continue;
        }
        if std::mem::replace(&mut returning, true) {
            return Err(unsupported("cannot have multiple RETURNING lists in a rule"));
        }
        if s.qual.is_some() {
            return Err(unsupported("RETURNING lists are not supported in conditional rules"));
        }
        if !s.instead {
            return Err(unsupported("RETURNING lists are not supported in non-INSTEAD rules"));
        }
        check_result_list(cat, info, s, a)?;
    }
    if s.name == VIEW_RULE {
        return pg_err!("42P17", "non-view rule for \"{bare}\" must not be named \"{VIEW_RULE}\"");
    }
    storage.mark_ddl(txn, rel)?;
    let old = of(cat, rel).iter().find(|r| r.def.name == s.name);
    let mut new = Rule { oid: 0, rel, enabled: 'O', comment: None, def: qualified(cat, info, s)? };
    match old {
        Some(_) if !s.or_replace => return pg_err!(code::DUPLICATE_OBJECT, "rule \"{}\" for relation \"{bare}\" already exists", s.name),
        Some(o) => {
            (new.oid, new.enabled, new.comment) = (o.oid, o.enabled, o.comment.clone());
            o.replace(storage, txn, &new)?;
        }
        None => {
            new.oid = storage.alloc_oid();
            new.store(storage, txn)?;
        }
    }
    Ok(ExecResult::command("CREATE RULE"))
}

/// The rule of a view: its query
fn view_rule(storage: &Storage, txn: &Txn, cat: &Catalog, info: &SessionInfo, s: &CreateRuleStmt, v: &crate::catalog::View) -> PgResult<ExecResult> {
    let unsupported = |m: &str| Err(PgError::new(code::FEATURE_NOT_SUPPORTED, m));
    let q = match s.actions.as_slice() {
        [Statement::Select(q)] if s.instead => q,
        [] | [_] => return unsupported("rules on SELECT must have action INSTEAD SELECT"),
        _ => return unsupported("multiple actions for rules on SELECT are not implemented"),
    };
    if s.qual.is_some() {
        return unsupported("event qualifications are not implemented for rules on SELECT");
    }
    compare(&crate::views::query_columns(cat, info, q)?, &v.columns, true)?;
    if !s.or_replace {
        return pg_err!(code::OBJECT_NOT_IN_PREREQUISITE_STATE, "\"{}\" is already a view", names::bare(&v.name));
    }
    if s.name != VIEW_RULE {
        return pg_err!("42P17", "view rule for \"{}\" must be named \"{VIEW_RULE}\"", names::bare(&v.name));
    }
    // (what is behind DO INSTEAD)
    let text = s.sql.to_ascii_lowercase().find(" instead").map(|i| s.sql[i + " instead".len()..].trim().to_string()).unwrap_or_default();
    let text = match text.strip_prefix('(') {
        Some(t) if matches!(crate::parser::parse(&text).ok().as_deref(), None | Some([])) => t.trim_end().trim_end_matches(')').trim_end().trim_end_matches(';').to_string(),
        _ => text,
    };
    crate::views::set_query(storage, txn, cat, &v.name, text)?;
    Ok(ExecResult::command("CREATE RULE"))
}

/// checkRuleResultList()
fn compare(list: &[(String, DataType)], columns: &[(String, DataType)], select: bool) -> PgResult<()> {
    let invalid = |m: String| PgError::new("42P17", m);
    for (i, (name, ty)) in list.iter().enumerate() {
        let Some((cname, cty)) = columns.get(i) else {
            return Err(invalid(if select { "SELECT rule's target list has too many entries".into() } else { "RETURNING list has too many entries".into() }));
        };
        let what = |how: &str| match select {
            true => format!("SELECT rule's target entry {} has different {how} from column \"{cname}\"", i + 1),
            false => format!("RETURNING list's entry {} has different {how} from column \"{cname}\"", i + 1),
        };
        let entry = if select { "SELECT target entry" } else { "RETURNING list entry" };
        if select && name != cname {
            return Err(invalid(format!("SELECT rule's target entry {} has different column name from column \"{cname}\"", i + 1)).with_detail(format!("SELECT target entry is named \"{name}\".")));
        }
        if ty.oid() != cty.oid() {
            return Err(invalid(what("type")).with_detail(format!("{entry} has type {}, but column has type {}.", crate::pgcat::format_type_be(ty.oid()), crate::pgcat::format_type_be(cty.oid()))));
        }
        let (a, b) = (crate::syscat::typmod_of(ty), crate::syscat::typmod_of(cty));
        if a != b && a != -1 && b != -1 {
            let f = |t: &DataType, m: i32| crate::syscat::format_type(t.oid(), Some(m));
            return Err(invalid(what("size")).with_detail(format!("{entry} has type {}, but column has type {}.", f(ty, a), f(cty, b))));
        }
    }
    if list.len() < columns.len() {
        return Err(invalid(if select { "SELECT rule's target list has too few entries".into() } else { "RETURNING list has too few entries".into() }));
    }
    Ok(())
}

fn check_result_list(cat: &Catalog, info: &SessionInfo, s: &CreateRuleStmt, a: &Statement) -> PgResult<()> {
    let rel = TargetRel::open(cat, &s.table)?;
    let mut b = Binder::plain(cat, info);
    b.push_rule_scope(&rel, true, true, false);
    (b.modifying_with, b.no_below) = (true, true);
    let list: Vec<(String, DataType)> = crate::engine::describe_statement(&mut b, a)?.into_iter().flatten().map(|c| (c.name, if c.ty == DataType::Unknown { DataType::Text } else { c.ty })).collect();
    compare(&list, &(0..rel.width()).map(|i| (rel.column(i).0.to_string(), rel.column(i).1.clone())).collect::<Vec<_>>(), false)
}

/// transformRuleStmt(): is everything there, and may it refer to it?
fn check(cat: &Catalog, info: &SessionInfo, s: &CreateRuleStmt) -> PgResult<()> {
    let mut b = Binder::plain(cat, info);
    if s.qual.is_some() && s.actions.iter().any(|a| matches!(a, Statement::Notify { .. })) {
        return pg_err!("42P17", "rules with WHERE conditions can only have SELECT, INSERT, UPDATE, or DELETE actions");
    }
    analyze(cat, &mut b, s)?;
    check_grouping(cat, info, s)?;
    let bad = |m: &str| Err(PgError::new("42P17", m));
    for a in &s.actions {
        let (mut old, mut new) = (false, false);
        let mut a = a.clone();
        let mut note = |is_new: bool, _: Option<&str>| {
            *(if is_new { &mut new } else { &mut old }) = true;
            None
        };
        let mut seen = Subst::new(&[], &mut note);
        seen.statement(&mut a);
        let mut q = s.qual.clone();
        q.iter_mut().for_each(|q| seen.expr(q));
        match s.event {
            RuleEvent::Select if old => return bad("ON SELECT rule cannot use OLD"),
            RuleEvent::Select if new => return bad("ON SELECT rule cannot use NEW"),
            RuleEvent::Insert if old => return bad("ON INSERT rule cannot use OLD"),
            RuleEvent::Delete if new => return bad("ON DELETE rule cannot use NEW"),
            _ => {}
        }
        let mut in_with = [false; 2];
        if let Some(w) = a.with_mut().and_then(|w| w.as_mut()) {
            let mut note = |is_new: bool, _: Option<&str>| {
                in_with[is_new as usize] = true;
                None
            };
            let mut seen = Subst::new(&[], &mut note);
            w.ctes.iter_mut().for_each(|c| seen.select(&mut c.query));
        }
        if let Some(k) = in_with.iter().position(|x| *x) {
            return pg_err!(code::FEATURE_NOT_SUPPORTED, "cannot refer to {} within WITH query", ["OLD", "NEW"][k]);
        }
        let united = match &a {
            Statement::Select(q) => q.set_op.is_some(),
            Statement::Insert(InsertStmt { source: InsertSource::Select(q), .. }) => q.set_op.is_some(),
            _ => false,
        };
        if united {
            // transformSetOperationTree()
            let mut none = |_: bool, _: Option<&str>| None;
            let mut seen = Subst::new(&[], &mut none);
            seen.statement(&mut a);
            if let Some(at) = seen.refs.first() {
                let e = PgError::new(code::INVALID_COLUMN_REFERENCE, "UNION/INTERSECT/EXCEPT member statement cannot refer to other relations of same query level");
                return Err(crate::analyze::errpos(e, Some(*at)));
            }
        }
        if united && s.qual.is_some() {
            return pg_err!(code::FEATURE_NOT_SUPPORTED, "conditional UNION/INTERSECT/EXCEPT statements are not implemented");
        }
    }
    Ok(())
}

/// OLD and NEW are relations of the action itself: may their columns be
/// where they are, next to its aggregates?
fn check_grouping(cat: &Catalog, info: &SessionInfo, s: &CreateRuleStmt) -> PgResult<()> {
    let none = Statement::Select(Box::default());
    let cols = columns(cat, &s.table);
    let m = Maker { cat, info, param_types: &[], s: &none, table: &s.table, names: cols.iter().map(|c| c.name.clone()).collect(), cols, targets: vec![], via: None };
    for a in s.actions.iter().filter(|a| !matches!(a, Statement::Notify { .. })) {
        let (mut a, mut used) = (a.clone(), BTreeSet::new());
        m.put(&mut used, &mut |x| x.statement(&mut a))?;
        let a = m.join(a, None, m.rows(&used, true)?);
        let mut b = Binder::plain(cat, info);
        (b.modifying_with, b.no_below) = (true, true);
        if let Err(mut e) = crate::engine::describe_statement(&mut b, &a)
            && e.sqlstate == code::GROUPING_ERROR
        {
            e.message = e.message.replace("\"old ", "\"old.").replace("\"new ", "\"new.");
            return Err(e);
        }
    }
    Ok(())
}

/// The condition can name the columns of OLD and NEW alone: the rule is
/// kept with their full names, and with all columns for a *
fn qualified(cat: &Catalog, info: &SessionInfo, s: &CreateRuleStmt) -> PgResult<CreateRuleStmt> {
    let unread = || PgError::new(code::INTERNAL_ERROR, "a rule cannot be read");
    let mut def = parsed(&s.sql).ok_or_else(unread)?;
    let mut b = Binder::plain(cat, info);
    (b.trace, b.stars) = (Some(Default::default()), Some(vec![]));
    analyze(cat, &mut b, &def)?;
    let mut edits: Vec<(usize, usize, String)> = b.stars.take().unwrap_or_default();
    let mut none = |_: bool, _: Option<&str>| None;
    let mut seen = Subst::new(&[], &mut none);
    def.actions.iter_mut().for_each(|a| seen.statement(a));
    let refs = b.trace.take().unwrap_or_default().refs;
    let mut at: Vec<usize> = refs.iter().filter(|r| !r.qualified && r.what == crate::colrefs::What::Column && old_or_new(&r.alias).is_some()).filter_map(|r| r.loc).collect();
    at.sort_unstable();
    at.dedup();
    let mut text: Vec<char> = s.sql.chars().collect();
    let q = crate::pgcat::quote_identifier;
    let names: Vec<String> = columns(cat, &s.table).iter().map(|c| q(&c.name)).collect();
    for (loc, new) in &seen.stars {
        let end = loc + text[*loc..].iter().position(|c| *c == '*').map_or(0, |n| n + 1);
        edits.retain(|e| e.0 != *loc);
        edits.push((*loc, end, names.iter().map(|c| format!("{}.{c}", if *new { "new" } else { "old" })).collect::<Vec<_>>().join(", ")));
    }
    for loc in at {
        let alias = refs.iter().find(|r| r.loc == Some(loc)).map_or("new", |r| r.alias.as_str());
        edits.push((loc, loc, format!("{alias}.")));
    }
    edits.sort();
    for (from, to, new) in edits.into_iter().rev() {
        text.splice(from..to, new.chars());
    }
    def = parsed(&text.into_iter().collect::<String>()).ok_or_else(unread)?;
    Ok(def)
}

/// The analysis of all parts of a rule; what they refer to is in the
/// binder's trace
pub fn analyze(cat: &Catalog, b: &mut Binder, s: &CreateRuleStmt) -> PgResult<()> {
    b.no_below = true;
    let rel = TargetRel::open(cat, &s.table)?;
    if let Some(q) = &s.qual {
        b.push_rule_scope(&rel, s.event != RuleEvent::Insert, matches!(s.event, RuleEvent::Insert | RuleEvent::Update), true);
        b.set_expr_kind("WHERE");
        b.bind_bool(q, "WHERE")?;
        b.pop_scope();
    }
    for a in s.actions.iter().filter(|a| !matches!(a, Statement::Notify { .. })) {
        b.push_rule_scope(&rel, true, true, false);
        b.modifying_with = a.with().is_some_and(|w| w.modifying().is_some());
        crate::engine::describe_statement(b, a)?;
        b.pop_scope();
    }
    Ok(())
}

/// RemoveRewriteRuleById()
pub fn drop(storage: &Storage, txn: &Txn, cat: &Catalog, name: &str, table: &str, if_exists: bool) -> PgResult<ExecResult> {
    let done = ExecResult::command("DROP RULE");
    if relation_oid(cat, table).is_none() && !is_index(cat, table) && !cat.sequences.contains_key(table) {
        if !if_exists {
            return Err(cat.missing(table));
        }
        return Ok(done.with_notice(format!("relation \"{}\" does not exist, skipping", names::dotted(table))));
    }
    if name == VIEW_RULE && cat.views.contains_key(table) {
        let v = crate::views::described(cat, table);
        return Err(PgError::new(code::DEPENDENT_OBJECTS_STILL_EXIST, format!("cannot drop rule {VIEW_RULE} on {v} because {v} requires it")).with_hint(format!("You can drop {v} instead.")));
    }
    match find(cat, table, name) {
        Ok(r) => {
            storage.mark_ddl(txn, r.rel)?;
            r.remove(storage, txn)?;
            Ok(done)
        }
        Err(_) if if_exists => Ok(done.with_notice(format!("rule \"{name}\" for relation \"{}\" does not exist, skipping", names::bare(table)))),
        Err(e) => Err(e),
    }
}

/// RenameRewriteRule()
pub fn rename(storage: &Storage, txn: &Txn, cat: &Catalog, name: &str, table: &str, to: &str) -> PgResult<ExecResult> {
    let bare = names::bare(table);
    if relation_oid(cat, table).is_none() && !is_index(cat, table) && !cat.sequences.contains_key(table) {
        return Err(PgError { position: None, ..cat.missing(table) });
    }
    if cat.is_matview(table) || cat.sequences.contains_key(table) || is_index(cat, table) {
        let what = if cat.is_matview(table) { "materialized views" } else if is_index(cat, table) { "indexes" } else { "sequences" };
        return Err(PgError::new(code::WRONG_OBJECT_TYPE, format!("relation \"{bare}\" cannot have rules")).with_detail(format!("This operation is not supported for {what}.")));
    }
    let of_view = |n: &str| n == VIEW_RULE && cat.views.contains_key(table);
    let r = if of_view(name) { None } else { Some(find(cat, table, name)?) };
    if of_view(to) || of(cat, relation_oid(cat, table).unwrap_or(0)).iter().any(|r| r.def.name == to) {
        return pg_err!(code::DUPLICATE_OBJECT, "rule \"{to}\" for relation \"{bare}\" already exists");
    }
    let Some(r) = r else { return pg_err!("42P17", "renaming an ON SELECT rule is not allowed") };
    if to == VIEW_RULE {
        return pg_err!("42P17", "non-view rule for \"{bare}\" must not be named \"{VIEW_RULE}\"");
    }
    let mut new = r.clone();
    new.def.name = to.to_string();
    new.def.sql = named(&r.def.sql, to);
    storage.mark_ddl(txn, r.rel)?;
    r.replace(storage, txn, &new)?;
    Ok(ExecResult::command("ALTER RULE"))
}

/// The text of CREATE RULE with another name
fn named(sql: &str, to: &str) -> String {
    let t: Vec<char> = sql.chars().collect();
    let word = |w: &str, i: usize| t[i..].iter().take(w.len()).collect::<String>().eq_ignore_ascii_case(w);
    let Some(at) = (0..t.len()).find(|&i| word("rule", i)) else { return sql.to_string() };
    let from = at + 4 + t[at + 4..].iter().take_while(|c| c.is_whitespace()).count();
    let end = crate::resolve::end_of_name(&t, from);
    t[..from].iter().collect::<String>() + &crate::pgcat::quote_identifier(to) + &t[end..].iter().collect::<String>()
}

/// EnableDisableRule()
pub fn enable(storage: &Storage, txn: &Txn, cat: &Catalog, table: &str, name: &str, state: char) -> PgResult<()> {
    let r = find(cat, table, name)?;
    if r.enabled != state {
        r.replace(storage, txn, &Rule { enabled: state, ..r.clone() })?;
    }
    Ok(())
}

pub fn comment(storage: &Storage, txn: &Txn, cat: &Catalog, name: &str, table: &str, text: Option<&str>) -> PgResult<ExecResult> {
    let r = find(cat, table, name)?;
    r.replace(storage, txn, &Rule { comment: text.map(String::from), ..r.clone() })?;
    Ok(ExecResult::command("COMMENT"))
}

/// The rules of a relation that is dropped go with it
pub fn relation_dropped(storage: &Storage, txn: &Txn, cat: &Catalog, rel: u32) -> PgResult<()> {
    of(cat, rel).iter().try_for_each(|r| r.remove(storage, txn))
}

// ----------------------------------------------------------------------
// OLD and NEW in a rule's action
// ----------------------------------------------------------------------

type Replace<'a> = dyn FnMut(bool, Option<&str>) -> Option<Expr> + 'a;

/// Puts something else in the places of the columns of OLD and NEW
struct Subst<'a> {
    columns: &'a [String],
    /// is it NEW, and the column (None: the row)
    to: &'a mut Replace<'a>,
    /// where OLD and NEW are
    refs: Vec<usize>,
    /// and the places of old.* and new.*, which stand for all columns
    stars: Vec<(usize, bool)>,
}

fn old_or_new(s: &str) -> Option<bool> {
    match s {
        "old" => Some(false),
        "new" => Some(true),
        _ => None,
    }
}

impl<'a> Subst<'a> {
    fn new(columns: &'a [String], to: &'a mut Replace<'a>) -> Self {
        Subst { columns, to, refs: vec![], stars: vec![] }
    }

    fn statement(&mut self, s: &mut Statement) {
        if let Some(w) = s.with_mut().and_then(|w| w.as_mut()) {
            self.with(w);
        }
        match s {
            Statement::Select(q) => self.select(q),
            Statement::Insert(i) => {
                match &mut i.source {
                    InsertSource::Values(rows) => rows.iter_mut().for_each(|r| self.list(r)),
                    InsertSource::Select(q) => self.select(q),
                    InsertSource::DefaultValues => {}
                }
                if let Some(c) = &mut i.on_conflict {
                    self.set_list(&mut c.update);
                }
                self.items(&mut i.returning.items);
            }
            Statement::Update(u) => self.set_list(u),
            Statement::Delete(d) => {
                d.using.iter_mut().for_each(|f| self.from(f));
                d.where_clause.iter_mut().for_each(|e| self.expr(e));
                self.items(&mut d.returning.items);
            }
            _ => {}
        }
    }

    fn set_list(&mut self, u: &mut UpdateStmt) {
        u.from.iter_mut().for_each(|f| self.from(f));
        u.assignments.iter_mut().for_each(|a| self.expr(&mut a.1));
        u.subscripts.iter_mut().flatten().for_each(|e| self.expr(e));
        u.multi.iter_mut().for_each(|m| self.expr(&mut m.1));
        u.where_clause.iter_mut().for_each(|e| self.expr(e));
        self.items(&mut u.returning.items);
    }

    fn with(&mut self, w: &mut WithClause) {
        for c in &mut w.ctes {
            self.select(&mut c.query);
            if let Some(d) = &mut c.dml {
                self.statement(d);
            }
        }
    }

    fn select(&mut self, q: &mut SelectStmt) {
        if let Some(w) = &mut q.with {
            self.with(w);
        }
        self.items(&mut q.targets);
        q.values.iter_mut().for_each(|r| self.list(r));
        q.from.iter_mut().for_each(|f| self.from(f));
        let exprs = q.where_clause.iter_mut().chain(&mut q.having).chain(&mut q.limit).chain(&mut q.offset).chain(&mut q.group_by).chain(&mut q.distinct_on);
        exprs.for_each(|e| self.expr(e));
        q.order_by.iter_mut().for_each(|o| self.expr(&mut o.expr));
        for w in &mut q.window {
            w.partition_by.iter_mut().for_each(|e| self.expr(e));
            w.order_by.iter_mut().for_each(|o| self.expr(&mut o.expr));
        }
        if let Some((_, _, r)) = &mut q.set_op {
            self.select(r);
        }
    }

    fn from(&mut self, f: &mut FromItem) {
        match f {
            FromItem::Table { .. } => {}
            FromItem::Subquery { query, .. } => self.select(query),
            FromItem::Function { args, more, .. } => {
                self.list(args);
                more.iter_mut().for_each(|f| self.list(&mut f.args));
            }
            FromItem::JsonTable(t) => t.for_each_expr_mut(&mut |e| self.expr(e)),
            FromItem::Join { left, right, on, .. } => {
                self.from(left);
                self.from(right);
                on.iter_mut().for_each(|e| self.expr(e));
            }
        }
    }

    /// new.* as all its columns
    fn all(&mut self, new: bool) -> Option<Vec<(Expr, String)>> {
        let columns = self.columns;
        if columns.is_empty() {
            (self.to)(new, None);
            return None;
        }
        columns.iter().map(|c| Some(((self.to)(new, Some(c))?, c.clone()))).collect()
    }

    fn items(&mut self, list: &mut Vec<SelectItem>) {
        let mut out = Vec::with_capacity(list.len());
        for mut i in std::mem::take(list) {
            match &mut i {
                SelectItem::Star(Some(r), at) if old_or_new(r).is_some() => {
                    self.refs.extend(at.0.get());
                    self.stars.extend(at.0.get().map(|l| (l, old_or_new(r) == Some(true))));
                    if let Some(v) = self.all(old_or_new(r) == Some(true)) {
                        out.extend(v.into_iter().map(|(expr, n)| SelectItem::Expr { expr, alias: Some(n) }));
                        continue;
                    }
                }
                SelectItem::Star(..) => {}
                SelectItem::Expr { expr, alias } => {
                    let name = figure_colname(expr);
                    self.expr(expr);
                    if alias.is_none() && name != "?column?" {
                        *alias = Some(name);
                    }
                }
            }
            out.push(i);
        }
        *list = out;
    }

    /// A list in which new.* is all its columns
    fn list(&mut self, v: &mut Vec<Expr>) {
        let mut out = Vec::with_capacity(v.len());
        for mut e in std::mem::take(v) {
            if let Expr::ColumnRef(p, loc) = &e
                && let [r, star] = p.as_slice()
                && star == "*"
                && let Some(new) = old_or_new(r)
            {
                self.stars.extend(loc.get().map(|l| (l, new)));
                if let Some(all) = self.all(new) {
                    out.extend(all.into_iter().map(|x| x.0));
                    continue;
                }
            }
            self.expr(&mut e);
            out.push(e);
        }
        *v = out;
    }

    fn expr(&mut self, e: &mut Expr) {
        match e {
            Expr::ColumnRef(p, loc) => {
                let at = *loc;
                if p.first().is_some_and(|r| old_or_new(r).is_some()) {
                    self.refs.extend(at.get());
                }
                let to = match p.as_slice() {
                    [r] if old_or_new(r).is_some() => (self.to)(old_or_new(r) == Some(true), None),
                    [r, c, ..] if old_or_new(r).is_some() => (self.to)(old_or_new(r) == Some(true), Some(c).filter(|c| *c != "*").map(|c| c.as_str())),
                    _ => None,
                };
                if let Some(mut x) = to {
                    if let Expr::ColumnRef(_, loc) = &mut x {
                        *loc = at;
                    }
                    *e = x;
                }
                return;
            }
            Expr::Row { items, .. } => return self.list(items),
            Expr::Exists { query, .. } | Expr::ScalarSubquery(query, _) | Expr::ArraySubquery(query, _) | Expr::InSubquery { query, .. } | Expr::AnyAllSubquery { query, .. } => self.select(query),
            _ => {}
        }
        e.for_each_child_mut(&mut |c| self.expr(c));
    }
}

// ----------------------------------------------------------------------
// Rewriting
// ----------------------------------------------------------------------

/// QuerySource
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Source {
    Original,
    /// INSTEAD
    Instead,
    /// INSTEAD with a condition
    Conditional,
    /// ALSO
    Also,
}

/// A statement to run, and the role that wrote it, with a statement whose
/// privileges are checked for it
pub struct Product {
    pub stmt: Statement,
    pub source: Source,
    pub check: Vec<(u32, Statement)>,
}

/// A column of the relation with rules
#[derive(Clone)]
struct Col {
    name: String,
    ty: DataType,
    default: Option<Expr>,
    generated: Option<Expr>,
}

fn columns(cat: &Catalog, table: &str) -> Vec<Col> {
    if let Some(v) = cat.views.get(table) {
        return v.columns.iter().map(|(n, t)| Col { name: n.clone(), ty: t.clone(), default: v.defaults.get(n).cloned(), generated: None }).collect();
    }
    let Some(t) = cat.tables.get(table) else { return vec![] };
    let one = |c: &crate::catalog::Column| Col {
        name: c.name.clone(),
        ty: c.ty.clone(),
        default: match &c.seq {
            Some(s) if c.serial || c.identity.is_some() => {
                let arg = Expr::Literal(Literal::String(names::full(&s.name)), Loc::NONE);
                Some(Expr::Func { name: "pg_catalog.nextval".into(), args: vec![arg], star: false, distinct: false, filter: None, order_by: vec![], sql_syntax: false, within: false, loc: Loc::NONE })
            }
            _ if c.generated.is_some() => None,
            _ => c.default.clone(),
        },
        generated: c.generated.and(c.default.clone()),
    };
    t.columns.iter().map(one).collect()
}

fn column(parts: &[&str]) -> Expr {
    Expr::ColumnRef(parts.iter().map(|p| p.to_string()).collect(), Loc::NONE)
}

/// The column of the rows' subquery
fn row_column(new: bool, name: &str) -> String {
    format!("{} {name}", if new { "new" } else { "old" })
}

fn event_of(s: &Statement) -> Option<(RuleEvent, &str)> {
    let e = match s {
        Statement::Insert(_) => RuleEvent::Insert,
        Statement::Update(_) => RuleEvent::Update,
        Statement::Delete(_) => RuleEvent::Delete,
        _ => return None,
    };
    Some((e, target(s)?))
}

/// The rules that fire, by name (matchLocks())
fn firing<'c>(cat: &'c Catalog, info: &SessionInfo, rel: u32) -> impl Iterator<Item = &'c Rule> {
    let replica = info.settings.get("session_replication_role").is_some_and(|v| v == "replica");
    of(cat, rel).iter().filter(move |r| !(r.enabled == 'D' || r.enabled == if replica { 'O' } else { 'R' }))
}

/// Can a rule have to do with the statement? The locks it needs are those
/// of these statements too
pub fn actions<'c>(cat: &'c Catalog, s: &Statement) -> Vec<&'c Statement> {
    let Some((event, table)) = event_of(s) else { return vec![] };
    let Some(rel) = relation_oid(cat, table) else { return vec![] };
    of(cat, rel).iter().filter(|r| r.def.event == event).flat_map(|r| &r.def.actions).collect()
}

/// The relation with rules for the event that a view, which has none that
/// replace it, changes
fn rule_below<'c>(cat: &'c Catalog, info: &SessionInfo, event: RuleEvent, mut table: &'c str) -> Option<&'c str> {
    let instead = |v: &crate::catalog::View| crate::trigger::of(cat, v.oid).iter().any(|t| t.def.timing == TriggerTiming::InsteadOf);
    while let Some(v) = cat.views.get(table).filter(|v| !instead(v)) {
        let [FromItem::Table { name, col_aliases, .. }] = v.query.from.as_slice() else { return None };
        // (such views are not updatable, and a WITH query can have the name of
        // the view itself)
        if !col_aliases.is_empty() || v.query.set_op.is_some() || v.query.with.is_some() {
            return None;
        }
        if !matches!(crate::rewrite::not_updatable(cat, info, v), Ok(None)) {
            return None;
        }
        table = names::settle(name);
        if firing(cat, info, relation_oid(cat, table)?).any(|r| r.def.event == event) {
            return Some(table);
        }
    }
    None
}

/// Does a rule run something else instead, whatever the row is?
pub fn replaced(cat: &Catalog, info: &SessionInfo, table: &str, mode: crate::acl::AclMode) -> bool {
    let event = match mode {
        crate::acl::INSERT => RuleEvent::Insert,
        crate::acl::UPDATE => RuleEvent::Update,
        _ => RuleEvent::Delete,
    };
    relation_oid(cat, table).is_some_and(|rel| firing(cat, info, rel).any(|r| r.def.event == event && r.def.instead && r.def.qual.is_none()))
}

/// Is the relation that the statement names one with rules for it?
pub fn has_own(cat: &Catalog, info: &SessionInfo, s: &Statement) -> bool {
    event_of(s).and_then(|(e, t)| Some((e, relation_oid(cat, t)?))).is_some_and(|(e, rel)| firing(cat, info, rel).any(|r| r.def.event == e))
}

/// RewriteQuery(): the statements to run instead. None: no rule fires
pub fn rewrite(cat: &Catalog, info: &SessionInfo, s: &Statement, param_types: &[Option<DataType>]) -> PgResult<Option<Vec<Product>>> {
    if cat.rewrites.is_empty() {
        return Ok(None);
    }
    let any = |table: &str, events: &[RuleEvent]| -> Option<String> {
        let own = relation_oid(cat, table).is_some_and(|rel| firing(cat, info, rel).any(|r| events.contains(&r.def.event)));
        if own { Some(table.to_string()) } else { events.iter().find_map(|e| rule_below(cat, info, *e, table)).map(String::from) }
    };
    if let Statement::Merge(m) = s {
        if let Some(on) = any(&m.table, &[RuleEvent::Insert, RuleEvent::Update, RuleEvent::Delete]) {
            return Err(PgError::new(code::FEATURE_NOT_SUPPORTED, format!("cannot execute MERGE on relation \"{}\"", names::bare(&on))).with_detail("MERGE is not supported for relations with rules."));
        }
        return Ok(None);
    }
    let Some((event, table)) = event_of(s) else { return Ok(None) };
    let Some(rel) = relation_oid(cat, table) else { return Ok(None) };
    if let Statement::Insert(InsertStmt { on_conflict: Some(_), .. }) = s
        && (of(cat, rel).iter().any(|r| matches!(r.def.event, RuleEvent::Insert | RuleEvent::Update)) || any(table, &[RuleEvent::Insert, RuleEvent::Update]).is_some())
    {
        return pg_err!(code::FEATURE_NOT_SUPPORTED, "INSERT with ON CONFLICT clause cannot be used with table that has INSERT or UPDATE rules");
    }
    if !firing(cat, info, rel).any(|r| r.def.event == event) && rule_below(cat, info, event, table).is_none() {
        return Ok(None);
    }
    // (what is wrong with the statement itself comes first)
    let mut b = Binder::new(cat, info, param_types);
    b.modifying_with = true;
    b.no_below = true;
    crate::engine::describe_statement(&mut b, s)?;
    let mut stack = Vec::new();
    let v = products(cat, info, s, param_types, &mut stack)?;
    if s.with().is_some() && v.len() > 1 {
        // (rewriteTargetView() has looked at the views by then)
        for (event, table) in v.iter().filter_map(|p| event_of(&p.stmt)) {
            let cmd = match event {
                RuleEvent::Insert => crate::rewrite::Command::Insert,
                RuleEvent::Update => crate::rewrite::Command::Update,
                _ => crate::rewrite::Command::Delete,
            };
            if let Some(view) = cat.views.get(table) {
                crate::rewrite::level(cat, info, view, cmd)?;
            }
        }
        return pg_err!(code::FEATURE_NOT_SUPPORTED, "WITH cannot be used in a query that is rewritten by rules into multiple queries");
    }
    Ok(Some(v))
}

/// RewriteQuery() for the data-modifying WITH queries: the statement with
/// what their rules make of them
pub fn rewrite_with(cat: &Catalog, info: &SessionInfo, s: &Statement, param_types: &[Option<DataType>]) -> PgResult<Option<Statement>> {
    if cat.rewrites.is_empty() || s.with().is_none_or(|w| w.modifying().is_none()) {
        return Ok(None);
    }
    let mut new: Option<Statement> = None;
    let n = s.with().map_or(0, |w| w.ctes.len());
    for k in 0..n {
        let Some(d) = s.with().and_then(|w| w.ctes[k].dml.as_ref()) else { continue };
        let Some(to) = single(cat, info, d, param_types, "data-modifying statements in WITH")? else { continue };
        if let Some(Some(w)) = new.get_or_insert_with(|| s.clone()).with_mut() {
            match to {
                Statement::Select(q) => (w.ctes[k].query, w.ctes[k].dml) = (q, None),
                to => w.ctes[k].dml = Some(Box::new(to)),
            }
        }
    }
    Ok(new)
}

fn products(cat: &Catalog, info: &SessionInfo, s: &Statement, param_types: &[Option<DataType>], stack: &mut Vec<(u32, RuleEvent)>) -> PgResult<Vec<Product>> {
    let own = |stmt: Statement| Product { stmt, source: Source::Original, check: vec![] };
    let Some((event, table)) = event_of(s) else { return Ok(vec![own(s.clone())]) };
    let Some(rel) = relation_oid(cat, table) else { return Ok(vec![own(s.clone())]) };
    if firing(cat, info, rel).any(|r| r.def.event == event) {
        return fire(cat, info, s, event, table, param_types, stack);
    }
    match rule_below(cat, info, event, table) {
        Some(below) => fire(cat, info, s, event, below, param_types, stack),
        None => Ok(vec![own(s.clone())]),
    }
}

/// fireRules(), and the original statement with what they make of it. The
/// rules are those of `table`, which the statement may change through a view
fn fire(cat: &Catalog, info: &SessionInfo, s: &Statement, event: RuleEvent, table: &str, param_types: &[Option<DataType>], stack: &mut Vec<(u32, RuleEvent)>) -> PgResult<Vec<Product>> {
    let rel = relation_oid(cat, table).unwrap_or(0);
    let rules: Vec<&Rule> = firing(cat, info, rel).filter(|r| r.def.event == event).collect();
    if stack.contains(&(rel, event)) {
        return pg_err!("42P17", "infinite recursion detected in rules for relation \"{}\"", names::bare(table));
    }
    let m = Maker::new(cat, info, s, table, param_types)?;
    let owner = cat.sec.owner(crate::acl::CLASS_REL, rel);
    let (mut out, mut original) = (Vec::new(), Some(s.clone()));
    let mut returned = false;
    for r in &rules {
        if r.def.instead {
            match (&r.def.qual, &original) {
                (None, _) => original = None,
                (Some(q), Some(o)) => original = Some(m.without(o, q)?),
                _ => {}
            }
        }
        for a in &r.def.actions {
            if let Statement::Notify { .. } = a {
                let source = if r.def.instead { Source::Instead } else { Source::Also };
                out.push(Product { stmt: a.clone(), source, check: vec![] });
                continue;
            }
            let (stmt, probe) = m.action(a, r.def.qual.as_ref(), &mut returned)?;
            let source = match (r.def.instead, &r.def.qual) {
                (true, None) => Source::Instead,
                (true, Some(_)) => Source::Conditional,
                _ => Source::Also,
            };
            stack.push((rel, event));
            let made = products(cat, info, &stmt, param_types, stack)?;
            stack.pop();
            for mut p in made {
                p.check.insert(0, (owner, probe.clone()));
                if p.source == Source::Original {
                    p.source = source;
                }
                out.push(p);
            }
        }
    }
    let bare = names::bare(table);
    // a view cannot be written to when only some rows are
    if original.is_some()
        && let Some(v) = cat.views.get(table)
        && rules.iter().any(|r| r.def.instead)
        && v.target.is_none()
    {
        let (verb, does) = match event {
            RuleEvent::Insert => ("insert into", "inserting into"),
            RuleEvent::Update => ("update", "updating"),
            _ => ("delete from", "deleting from"),
        };
        return Err(PgError::new(code::OBJECT_NOT_IN_PREREQUISITE_STATE, format!("cannot {verb} view \"{bare}\""))
            .with_detail("Views with conditional DO INSTEAD rules are not automatically updatable.")
            .with_hint(format!("To enable {does} the view, provide an INSTEAD OF {0} trigger or an unconditional ON {0} DO INSTEAD rule.", event.name())));
    }
    if rules.iter().any(|r| r.def.instead) && !returned && returning(s).is_some_and(|r| !r.is_empty()) {
        let (e, e2) = (event.name(), event.name());
        return Err(PgError::new(code::FEATURE_NOT_SUPPORTED, format!("cannot perform {e} RETURNING on relation \"{bare}\"")).with_hint(format!("You need an unconditional ON {e2} DO INSTEAD rule with a RETURNING clause.")));
    }
    if let Some(o) = original {
        let made = match rule_below(cat, info, event, table) {
            Some(below) => fire(cat, info, &o, event, below, param_types, stack)?,
            None => vec![Product { stmt: o, source: Source::Original, check: vec![] }],
        };
        let at = if event == RuleEvent::Insert { 0 } else { out.len() };
        out.splice(at..at, made);
    }
    Ok(out)
}

/// The one statement that rules make of one in a WITH clause or COPY, `which`;
/// they must not make another number
pub fn single(cat: &Catalog, info: &SessionInfo, s: &Statement, param_types: &[Option<DataType>], which: &str) -> PgResult<Option<Statement>> {
    let Some(mut v) = rewrite(cat, info, s, param_types)? else { return Ok(None) };
    let no = |what: &str| Err(PgError::new(code::FEATURE_NOT_SUPPORTED, format!("{what} rules are not supported for {which}")));
    match v.len() {
        0 => no("DO INSTEAD NOTHING"),
        1 => Ok(Some(v.remove(0).stmt)),
        _ => match v.iter().map(|p| p.source).find(|s| matches!(s, Source::Conditional | Source::Also)) {
            Some(Source::Conditional) => no("conditional DO INSTEAD"),
            Some(_) => no("DO ALSO"),
            None => no("multi-statement DO INSTEAD"),
        },
    }
}

pub fn returning(s: &Statement) -> Option<&Returning> {
    match s {
        Statement::Insert(i) => Some(&i.returning),
        Statement::Update(u) => Some(&u.returning),
        Statement::Delete(d) => Some(&d.returning),
        _ => None,
    }
}

fn returning_mut(s: &mut Statement) -> Option<&mut Returning> {
    match s {
        Statement::Insert(i) => Some(&mut i.returning),
        Statement::Update(u) => Some(&mut u.returning),
        Statement::Delete(d) => Some(&mut d.returning),
        _ => None,
    }
}

fn select(targets: Vec<SelectItem>, from: Vec<FromItem>, where_clause: Option<Expr>) -> SelectStmt {
    SelectStmt { targets, from, where_clause, ..Default::default() }
}

fn both(a: Option<Expr>, b: Option<Expr>) -> Option<Expr> {
    match (a, b) {
        (Some(a), Some(b)) => Some(Expr::BinaryOp { op: "and".into(), left: Box::new(a), right: Box::new(b), loc: Loc::NONE }),
        (a, b) => a.or(b),
    }
}

/// qual IS NOT TRUE (AddInvertedQual())
fn inverted(q: Expr) -> Expr {
    Expr::IsBool { expr: Box::new(q), value: Some(true), negated: true, loc: Loc::NONE }
}

/// The rows of an outer rule come before the target that its action adds
fn rows_first(from: &mut [FromItem]) {
    if let [_, FromItem::Subquery { alias, .. }, ..] = from
        && alias == ROWS
    {
        from.swap(0, 1);
    }
}

/// Makes the statements for one original statement
struct Maker<'a> {
    cat: &'a Catalog,
    info: &'a SessionInfo,
    param_types: &'a [Option<DataType>],
    s: &'a Statement,
    table: &'a str,
    cols: Vec<Col>,
    names: Vec<String>,
    /// of an INSERT, the columns that get values
    targets: Vec<usize>,
    /// the statement names a view above the table
    via: Option<Via>,
}

/// A view that a statement changes a table through
#[derive(Clone)]
struct Via {
    /// its columns, over those of the table (as BASE.column)
    columns: Vec<(String, Expr)>,
}

const BASE: &str = "*BASE*";

/// The column of a view's rows that is one of the table below
fn base_column(name: &str) -> String {
    format!("*b {name}")
}

impl Via {
    fn new(cat: &Catalog, view: &str, base: &str) -> Via {
        fn columns_of(cat: &Catalog, name: &str, base: &str) -> Vec<(String, Expr)> {
            let Some(v) = cat.views.get(name).filter(|_| name != base) else {
                return columns(cat, name).into_iter().map(|c| (c.name.clone(), column(&[BASE, &c.name]))).collect();
            };
            let below = match v.query.from.as_slice() {
                [FromItem::Table { name, .. }] => columns_of(cat, names::settle(name), base),
                _ => vec![],
            };
            fn put(e: &mut Expr, below: &[(String, Expr)]) {
                match e {
                    Expr::ColumnRef(p, _) => {
                        if let Some(x) = p.last().and_then(|n| below.iter().find(|b| b.0 == *n)) {
                            *e = x.1.clone();
                        }
                    }
                    e => e.for_each_child_mut(&mut |x| put(x, below)),
                }
            }
            let mut out = Vec::new();
            for t in &v.query.targets {
                match t {
                    SelectItem::Star(..) => out.extend(below.iter().map(|b| b.1.clone())),
                    SelectItem::Expr { expr, .. } => {
                        let mut e = expr.clone();
                        put(&mut e, &below);
                        out.push(e);
                    }
                }
            }
            v.columns.iter().map(|c| c.0.clone()).zip(out).collect()
        }
        Via { columns: columns_of(cat, view, base) }
    }

    /// The table's column that one of the view is
    fn base(&self, name: &str) -> Option<&String> {
        match self.columns.iter().find(|c| c.0 == name) {
            Some((_, Expr::ColumnRef(p, _))) if p[0] == BASE => p.last(),
            _ => None,
        }
    }

    /// The column of the view that is one of the table
    fn above(&self, base: &str) -> Option<&String> {
        self.columns.iter().find(|c| self.base(&c.0).is_some_and(|b| b == base)).map(|c| &c.0)
    }
}

/// The rows of a view with all columns of the table below next to them
fn opened(cat: &Catalog, name: &str, base: &str, alias: String, only: bool) -> FromItem {
    let (Some(v), true) = (cat.views.get(name), name != base) else {
        return FromItem::Table { name: name.to_string(), alias: Some(alias), col_aliases: vec![], loc: Loc::NONE, only };
    };
    let mut query = SelectStmt { targets: v.query.targets.clone(), where_clause: v.query.where_clause.clone(), ..Default::default() };
    let mut col_aliases: Vec<String> = v.columns.iter().map(|c| c.0.clone()).collect();
    if let [FromItem::Table { name: n, alias: a, only, .. }] = v.query.from.as_slice() {
        let n = names::settle(n);
        let a = a.clone().unwrap_or_else(|| names::bare(n).to_string());
        for c in columns(cat, base) {
            let hidden = base_column(&c.name);
            query.targets.push(SelectItem::Expr { expr: column(&[&a, if n == base { &c.name } else { &hidden }]), alias: None });
            col_aliases.push(hidden);
        }
        query.from = vec![opened(cat, n, base, a, *only)];
    }
    FromItem::Subquery { query: Box::new(query), alias, col_aliases, lateral: false }
}

impl<'a> Maker<'a> {
    fn new(cat: &'a Catalog, info: &'a SessionInfo, s: &'a Statement, table: &'a str, param_types: &'a [Option<DataType>]) -> PgResult<Maker<'a>> {
        let named = target(s).expect("a statement that changes data");
        let mut cols = columns(cat, table);
        let via = (named != table).then(|| Via::new(cat, named, table));
        if let (Some(via), Some(v)) = (&via, cat.views.get(named)) {
            for (name, d) in &v.defaults {
                if let Some(c) = via.base(name).and_then(|b| cols.iter_mut().find(|c| c.name == *b)) {
                    c.default = Some(d.clone());
                }
            }
        }
        let mut targets = Vec::new();
        if let Statement::Insert(i) = s {
            targets = crate::engine::insert_targets(&TargetRel::open(cat, named)?, i)?;
            if let Some(via) = &via {
                let place = |t: &usize| via.base(&via.columns[*t].0).and_then(|b| cols.iter().position(|c| c.name == *b));
                // (those that nothing can be put in are an error later)
                targets = targets.iter().map_while(place).collect();
            }
            let n = match &i.source {
                InsertSource::DefaultValues => 0,
                InsertSource::Values(rows) => rows.first().map_or(0, Vec::len),
                InsertSource::Select(q) => {
                    let mut b = Binder::new(cat, info, param_types);
                    if let Some(w) = &i.with {
                        b.modifying_with = true;
                        b.push_with(w)?;
                    }
                    b.bind_select(q)?.columns.len()
                }
            };
            if n > targets.len() {
                return pg_err!(code::SYNTAX_ERROR, "INSERT has more expressions than target columns");
            }
            if n < targets.len() && !i.columns.is_empty() && !matches!(i.source, InsertSource::DefaultValues) {
                return pg_err!(code::SYNTAX_ERROR, "INSERT has more target columns than expressions");
            }
            targets.truncate(n);
        }
        let names = cols.iter().map(|c| c.name.clone()).collect();
        Ok(Maker { cat, info, param_types, s, table, cols, names, targets, via })
    }

    /// The table's column in the rows of what the statement names
    fn old(&self, alias: &str, c: usize) -> Expr {
        match &self.via {
            Some(_) => column(&[alias, &base_column(&self.names[c])]),
            None => column(&[alias, &self.names[c]]),
        }
    }

    /// The name that the statement has for a column of the table
    fn named(&self, c: usize) -> Option<&String> {
        match &self.via {
            Some(v) => v.above(&self.names[c]),
            None => Some(&self.names[c]),
        }
    }

    /// What UPDATE puts in a column, if it does. `old`: what is there
    fn set(&self, u: &UpdateStmt, c: usize, old: Expr) -> Option<Expr> {
        let name = self.named(c)?;
        let mut all = u.assignments.iter().enumerate().filter(|(_, a)| a.0 == *name).peekable();
        all.peek()?;
        let path = |k: usize| u.subscripts.get(k).cloned().unwrap_or_default();
        let parts: Vec<(Vec<Expr>, Expr)> = all.map(|(k, a)| (path(k), a.1.clone())).collect();
        if let [(p, e)] = parts.as_slice()
            && p.is_empty()
        {
            return Some(e.clone());
        }
        let ty = crate::parser::parse_type_name(&self.cols[c].ty.stored()).ok()?;
        Some(Expr::Assembled { ty, column: self.names[c].clone(), parts: std::iter::once((vec![], old)).chain(parts).collect() })
    }

    fn place(&self, name: &str) -> PgResult<usize> {
        self.cols.iter().position(|c| c.name == name).ok_or_else(|| PgError::new(code::UNDEFINED_COLUMN, format!("column \"{name}\" does not exist")))
    }

    /// An expression as the value of a column (coerce_to_target_type())
    fn assigned(&self, c: usize, e: Expr) -> Expr {
        Expr::Assigned { expr: Box::new(e), ty: self.cols[c].ty.clone(), column: self.cols[c].name.clone() }
    }

    /// The value of a column of NEW, given those that the statement sets
    fn value(&self, c: usize, given: &dyn Fn(usize) -> Option<Expr>) -> Expr {
        let col = &self.cols[c];
        if let Some(g) = &col.generated {
            let mut e = g.clone();
            fn put(m: &Maker, e: &mut Expr, given: &dyn Fn(usize) -> Option<Expr>) {
                if let Expr::ColumnRef(p, _) = e {
                    if let Some(c) = p.last().and_then(|n| m.place(n).ok()) {
                        *e = m.value(c, given);
                    }
                    return;
                }
                e.for_each_child_mut(&mut |x| put(m, x, given));
            }
            put(self, &mut e, given);
            return e;
        }
        let e = match given(c) {
            Some(Expr::Default) | None => col.default.clone(),
            e => e,
        };
        self.assigned(c, e.unwrap_or(Expr::Literal(Literal::Null, Loc::NONE)))
    }

    /// Does the WHERE clause of UPDATE or DELETE say something of the rows
    /// that are changed? If not, and if the rule does not either, its action
    /// runs once (keeporig in rewriteRuleAction())
    fn asks_for_rows(&self) -> bool {
        if self.via.is_some() {
            return true;
        }
        let (alias, only, from, w) = match self.s {
            Statement::Update(u) => (&u.alias, u.only, &u.from, &u.where_clause),
            Statement::Delete(d) => (&d.alias, d.only, &d.using, &d.where_clause),
            _ => return true,
        };
        let Some(w) = w else { return false };
        let name = alias.clone().unwrap_or_else(|| names::bare(self.table).to_string());
        let mut all = vec![FromItem::Table { name: self.table.to_string(), alias: alias.clone(), col_aliases: vec![], loc: Loc::NONE, only }];
        all.extend(from.iter().cloned());
        let q = SelectStmt { with: self.s.with().cloned(), ..select(vec![], all, Some(w.clone())) };
        let mut b = Binder::new(self.cat, self.info, self.param_types);
        b.modifying_with = true;
        b.trace = Some(Default::default());
        let bound = b.bind_select(&q).is_ok();
        let rel = relation_oid(self.cat, self.table);
        !bound || b.trace.is_some_and(|t| t.refs.iter().any(|r| r.alias == name && r.rel == rel))
    }

    /// The rows that the statement is about: the columns `used` of OLD and
    /// NEW. `probe`: of any rows, for the check of privileges
    fn rows(&self, used: &BTreeSet<(bool, usize)>, probe: bool) -> PgResult<FromItem> {
        let col_aliases: Vec<String> = used.iter().map(|(n, c)| row_column(*n, &self.cols[*c].name)).collect();
        let query = self.rows_query(used, probe)?;
        Ok(FromItem::Subquery { query: Box::new(query), alias: ROWS.into(), col_aliases, lateral: false })
    }

    fn rows_query(&self, used: &BTreeSet<(bool, usize)>, probe: bool) -> PgResult<SelectStmt> {
        let item = |expr: Expr| SelectItem::Expr { expr, alias: None };
        let all = |f: &dyn Fn(bool, usize) -> Expr| used.iter().map(|(n, c)| item(f(*n, *c))).collect::<Vec<_>>();
        let of_table = |alias: Option<String>, only: bool| FromItem::Table { name: self.table.to_string(), alias, col_aliases: vec![], loc: Loc::NONE, only };
        let rows_of = |name: &str, alias: Option<String>, only: bool| match &self.via {
            Some(_) => opened(self.cat, name, self.table, alias.unwrap_or_else(|| names::bare(name).to_string()), only),
            None => of_table(alias, only),
        };
        let alone = used.is_empty() && !probe && !self.asks_for_rows();
        if probe {
            return Ok(select(all(&|_, c| column(&["t", &self.names[c]])), vec![of_table(Some("t".into()), false)], None));
        }
        match self.s {
            Statement::Insert(i) => {
                let q = match &i.source {
                    InsertSource::Values(rows) if rows.len() != 1 => {
                        let mut out = Vec::new();
                        for r in rows {
                            if r.len() != self.targets.len() {
                                return pg_err!(code::SYNTAX_ERROR, "VALUES lists must all be the same length");
                            }
                            // (a row without columns is one all the same)
                            let mut v: Vec<Expr> = used.iter().map(|(_, c)| self.value(*c, &|c| self.targets.iter().position(|t| *t == c).map(|k| r[k].clone()))).collect();
                            v.push(Expr::Literal(Literal::Null, Loc::NONE));
                            out.push(v);
                        }
                        let first = out[0].iter().map(|e| item(e.clone())).collect();
                        let mut names: Vec<String> = (0..used.len()).map(|i| format!("c{i}")).collect();
                        names.push("none".into());
                        let from = FromItem::Subquery { query: Box::new(SelectStmt { values: out, ..select(first, vec![], None) }), alias: "v".into(), col_aliases: names.clone(), lateral: false };
                        names.pop();
                        select(names.iter().map(|n| item(column(&["v", n]))).collect(), vec![from], None)
                    }
                    InsertSource::Values(rows) => {
                        let r = rows.first().cloned().unwrap_or_default();
                        select(all(&|_, c| self.value(c, &|c| self.targets.iter().position(|t| *t == c).and_then(|k| r.get(k).cloned()))), vec![], None)
                    }
                    InsertSource::DefaultValues => select(all(&|_, c| self.value(c, &|_| None)), vec![], None),
                    InsertSource::Select(q) => {
                        let names: Vec<String> = (0..self.targets.len()).map(|i| format!("c{i}")).collect();
                        let given = |c: usize| self.targets.iter().position(|t| *t == c).map(|k| column(&["s", &names[k]]));
                        // (a bare constant gets the type of its column)
                        let mut q = q.clone();
                        if q.set_op.is_none() && q.values.is_empty() && !q.targets.iter().any(|t| matches!(t, SelectItem::Star(..))) {
                            for (t, c) in q.targets.iter_mut().zip(&self.targets) {
                                if let SelectItem::Expr { expr, .. } = t
                                    && matches!(expr, Expr::Literal(Literal::Null | Literal::String(_), _))
                                {
                                    *expr = self.assigned(*c, expr.clone());
                                }
                            }
                        }
                        let from = FromItem::Subquery { query: q, alias: "s".into(), col_aliases: names.clone(), lateral: false };
                        select(all(&|_, c| self.value(c, &given)), vec![from], None)
                    }
                };
                Ok(q)
            }
            Statement::Update(u) => {
                let alias = u.alias.clone().unwrap_or_else(|| names::bare(&u.table).to_string());
                let given = |c: usize| Some(self.set(u, c, self.old(&alias, c)).unwrap_or_else(|| self.old(&alias, c)));
                let rel = TargetRel::open(self.cat, &u.table)?;
                if let Some(a) = u.assignments.iter().find(|a| rel.column_index(&a.0).is_none()) {
                    return pg_err!(code::UNDEFINED_COLUMN, "column \"{}\" of relation \"{}\" does not exist", a.0, names::bare(&u.table));
                }
                let mut from = if alone { vec![] } else { vec![rows_of(&u.table, u.alias.clone(), u.only)] };
                from.extend(u.from.iter().cloned());
                rows_first(&mut from);
                if let (Some(via), Some(v)) = (&self.via, self.cat.views.get(&u.table)) {
                    crate::rewrite::settable(self.cat, self.info, v, u.assignments.iter().map(|a| a.0.as_str()).filter(|c| via.base(c).is_none()))?;
                }
                let targets = all(&|new, c| if new { self.value(c, &given) } else { self.old(&alias, c) });
                Ok(select(targets, from, u.where_clause.clone()))
            }
            Statement::Delete(d) => {
                let alias = d.alias.clone().unwrap_or_else(|| names::bare(&d.table).to_string());
                let mut from = if alone { vec![] } else { vec![rows_of(&d.table, d.alias.clone(), d.only)] };
                from.extend(d.using.iter().cloned());
                rows_first(&mut from);
                Ok(select(all(&|_, c| self.old(&alias, c)), from, d.where_clause.clone()))
            }
            _ => unreachable!("a statement that changes data"),
        }
    }

    /// With the columns of OLD and NEW as those of the rows, which are noted
    fn put(&self, used: &mut BTreeSet<(bool, usize)>, f: &mut dyn FnMut(&mut Subst)) -> PgResult<()> {
        let mut wrong = None;
        let mut to = |new: bool, name: Option<&str>| -> Option<Expr> {
            let one = |c: usize, used: &mut BTreeSet<(bool, usize)>| {
                used.insert((new, c));
                column(&[ROWS, &row_column(new, &self.names[c])])
            };
            match name {
                Some(n) => match self.place(n) {
                    Ok(c) => Some(one(c, used)),
                    Err(e) => {
                        wrong = Some(e);
                        None
                    }
                },
                None => {
                    let items = (0..self.cols.len()).map(|c| one(c, used)).collect();
                    let ty = crate::pgtype::token(crate::pgtype::row_type(relation_oid(self.cat, self.table)?));
                    let type_name = TypeName { name: ty, typmod: None, scale: None, loc: Loc::NONE };
                    Some(Expr::Cast { expr: Box::new(Expr::Row { items, explicit: true, loc: Loc::NONE }), type_name, loc: Loc::NONE })
                }
            }
        };
        f(&mut Subst::new(&self.names, &mut to));
        match wrong {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }

    /// rewriteRuleAction(): the action, for the rows of the statement, and
    /// the same for the check of privileges
    fn action(&self, a: &Statement, qual: Option<&Expr>, returned: &mut bool) -> PgResult<(Statement, Statement)> {
        if let Statement::Insert(InsertStmt { source: InsertSource::Select(_), .. }) = a
            && self.s.with().is_some_and(|w| w.modifying().is_some())
        {
            return pg_err!(code::FEATURE_NOT_SUPPORTED, "INSERT ... SELECT rule actions are not supported for queries having data-modifying statements in WITH");
        }
        let mut used = BTreeSet::new();
        let (mut a, mut qual) = (a.clone(), qual.cloned());
        self.put(&mut used, &mut |s| {
            s.statement(&mut a);
            qual.iter_mut().for_each(|q| s.expr(q));
        })?;
        // RETURNING
        let wanted = returning(self.s).filter(|r| !r.is_empty());
        if let Statement::Insert(InsertStmt { on_conflict: Some(c), .. }) = &a
            && c.action == ConflictAction::Select
            && wanted.is_none()
        {
            return Err(PgError::new(code::FEATURE_NOT_SUPPORTED, "ON CONFLICT DO SELECT requires a RETURNING clause").with_detail("A rule action is INSERT ... ON CONFLICT DO SELECT, which requires a RETURNING clause."));
        }
        if let Some(r) = returning_mut(&mut a) {
            if wanted.is_none() || r.is_empty() {
                *r = Returning::default();
            }
        }
        if let (Some(w), Some(has)) = (wanted, returning(&a).filter(|r| !r.is_empty())) {
            if std::mem::replace(returned, true) {
                return pg_err!(code::FEATURE_NOT_SUPPORTED, "cannot have RETURNING lists in multiple rules");
            }
            let items = self.returned(w, &a, &self.expand(&a, has))?;
            if let Some(r) = returning_mut(&mut a) {
                *r = Returning { options: vec![], items };
            }
        }
        let mut made = self.join(a.clone(), qual.clone(), self.rows(&used, false)?);
        if let (Some(w), Some(to)) = (self.s.with(), made.with_mut()) {
            match to {
                None => *to = Some(w.clone()),
                Some(own) => {
                    if let Some(c) = w.ctes.iter().find(|c| own.ctes.iter().any(|o| o.name == c.name)) {
                        return pg_err!(code::SYNTAX_ERROR, "WITH query name \"{}\" appears in both a rule action and the query being rewritten", c.name);
                    }
                    own.recursive |= w.recursive;
                    own.ctes.splice(0..0, w.ctes.iter().cloned());
                }
            }
        }
        let probe = self.join(a, qual, self.rows(&used, true)?);
        Ok((made, probe))
    }

    /// The RETURNING list of an action, with * as its columns
    fn expand(&self, a: &Statement, list: &Returning) -> Vec<Expr> {
        let table = target(a).unwrap_or_default();
        let alias = match a {
            Statement::Insert(i) => &i.alias,
            Statement::Update(u) => &u.alias,
            Statement::Delete(d) => &d.alias,
            _ => &None,
        };
        let name = alias.as_deref().unwrap_or(names::bare(table));
        let mut out = Vec::new();
        for i in &list.items {
            match i {
                SelectItem::Star(..) => out.extend(columns(self.cat, table).iter().map(|c| column(&[name, &c.name]))),
                SelectItem::Expr { expr, .. } => out.push(expr.clone()),
            }
        }
        out
    }

    /// The statement's RETURNING list, with what the action `a` returns in
    /// the places of the relation's columns
    fn returned(&self, w: &Returning, a: &Statement, has: &[Expr]) -> PgResult<Vec<SelectItem>> {
        let alias_of = |s: &Statement| -> String {
            let alias = match s {
                Statement::Insert(i) => &i.alias,
                Statement::Update(u) => &u.alias,
                Statement::Delete(d) => &d.alias,
                _ => &None,
            };
            alias.clone().unwrap_or_else(|| names::bare(target(s).unwrap_or_default()).to_string())
        };
        // the columns of what the statement names
        let own: Vec<(String, Expr)> = match &self.via {
            None => self.names.iter().cloned().zip(has.iter().cloned()).collect(),
            Some(v) => {
                let place = |e: &mut Expr| {
                    fn put(m: &Maker, e: &mut Expr, has: &[Expr]) {
                        match e {
                            Expr::ColumnRef(p, _) if p[0] == BASE => {
                                if let Some(x) = m.place(&p[1]).ok().and_then(|c| has.get(c)) {
                                    *e = x.clone();
                                }
                            }
                            e => e.for_each_child_mut(&mut |x| put(m, x, has)),
                        }
                    }
                    put(self, e, has)
                };
                v.columns
                    .iter()
                    .map(|(n, e)| {
                        let mut e = e.clone();
                        place(&mut e);
                        (n.clone(), e)
                    })
                    .collect()
            }
        };
        // of the action's old or new row
        let (theirs, target_columns) = (alias_of(a), columns(self.cat, target(a).unwrap_or_default()));
        let version = |e: &Expr, which: &str| {
            fn put(e: &mut Expr, theirs: &str, cols: &[Col], which: &str) {
                match e {
                    Expr::ColumnRef(p, _) => {
                        let hit = match p.as_slice() {
                            [c] => cols.iter().any(|x| x.name == *c),
                            [r, _] => r == theirs,
                            _ => false,
                        };
                        if hit {
                            *p = vec![which.to_string(), p.last().cloned().unwrap_or_default()];
                        }
                    }
                    e => e.for_each_child_mut(&mut |x| put(x, theirs, cols, which)),
                }
            }
            let mut e = e.clone();
            put(&mut e, &theirs, &target_columns, which);
            e
        };
        let name = alias_of(self.s);
        let called = |new: bool| w.options.iter().find(|o| o.new == new).map_or(if new { "new" } else { "old" }, |o| o.alias.as_str());
        // None: not a relation that is known here; Some(None): the row
        let which = |r: &str| match r {
            r if r == called(false) => Some(Some("old")),
            r if r == called(true) => Some(Some("new")),
            r if r == name => Some(None),
            _ => None,
        };
        fn put(e: &mut Expr, find: &dyn Fn(&[String]) -> Option<Expr>) {
            if let Expr::ColumnRef(p, _) = e {
                if let Some(x) = find(p) {
                    *e = x;
                }
                return;
            }
            e.for_each_child_mut(&mut |x| put(x, find));
        }
        let find = |p: &[String]| {
            let (of, c) = match p {
                [c] => (None, c),
                [r, c] | [_, r, c] => (which(r)?, c),
                _ => return None,
            };
            let x = &own.iter().find(|o| o.0 == *c)?.1;
            Some(of.map_or_else(|| x.clone(), |w| version(x, w)))
        };
        let mut out = Vec::new();
        for i in &w.items {
            match i {
                SelectItem::Star(r, _) => {
                    let Some(of) = r.as_deref().map_or(Some(None), which) else {
                        out.push(i.clone());
                        continue;
                    };
                    out.extend(own.iter().map(|(n, e)| SelectItem::Expr { expr: of.map_or_else(|| e.clone(), |w| version(e, w)), alias: Some(n.clone()) }));
                }
                SelectItem::Expr { expr, alias } => {
                    let alias = alias.clone().unwrap_or_else(|| figure_colname(expr));
                    let mut expr = expr.clone();
                    put(&mut expr, &find);
                    out.push(SelectItem::Expr { expr, alias: Some(alias) });
                }
            }
        }
        Ok(out)
    }

    /// The action joined with the rows
    fn join(&self, a: Statement, qual: Option<Expr>, rows: FromItem) -> Statement {
        match a {
            Statement::Insert(mut i) => {
                i.source = InsertSource::Select(Box::new(match i.source {
                    InsertSource::DefaultValues => select(vec![], vec![rows], qual),
                    InsertSource::Values(mut list) if list.len() == 1 => {
                        let row = list.remove(0);
                        if i.columns.is_empty() {
                            // (DEFAULT is a column that is not there)
                            i.columns = columns(self.cat, &i.table).into_iter().take(row.len()).map(|c| c.name).collect();
                            i.column_locs = vec![Loc::NONE; i.columns.len()];
                            i.indirection = vec![vec![]; i.columns.len()];
                        }
                        let given: Vec<bool> = row.iter().map(|e| !matches!(e, Expr::Default)).collect();
                        fn keep<T>(v: &mut Vec<T>, given: &[bool]) {
                            let mut k = 0;
                            v.retain(|_| {
                                k += 1;
                                given.get(k - 1).copied().unwrap_or(true)
                            });
                        }
                        keep(&mut i.columns, &given);
                        keep(&mut i.column_locs, &given);
                        keep(&mut i.indirection, &given);
                        let of = columns(self.cat, &i.table);
                        let mut k = 0;
                        let targets = row
                            .into_iter()
                            .filter(|e| !matches!(e, Expr::Default))
                            .map(|e| {
                                k += 1;
                                // (a literal has the type of the column)
                                let c = i.columns.get(k - 1).and_then(|n| of.iter().find(|c| c.name == *n)).filter(|_| i.indirection.get(k - 1).is_none_or(Vec::is_empty));
                                let expr = match c {
                                    Some(c) => Expr::Assigned { expr: Box::new(e), ty: c.ty.clone(), column: c.name.clone() },
                                    None => e,
                                };
                                SelectItem::Expr { expr, alias: None }
                            })
                            .collect();
                        select(targets, vec![rows], qual)
                    }
                    InsertSource::Values(mut list) => {
                        // rewriteValuesRTE()
                        let of = columns(self.cat, &i.table);
                        for row in &mut list {
                            for (k, e) in row.iter_mut().enumerate().filter(|(_, e)| matches!(e, Expr::Default)) {
                                let c = if i.columns.is_empty() { of.get(k) } else { of.iter().find(|c| c.name == i.columns[k]) };
                                let d = c.and_then(|c| c.default.clone()).unwrap_or(Expr::Literal(Literal::Null, Loc::NONE));
                                *e = match c {
                                    Some(c) => Expr::Assigned { expr: Box::new(d), ty: c.ty.clone(), column: c.name.clone() },
                                    None => d,
                                };
                            }
                        }
                        let first = list.first().into_iter().flatten().map(|e| SelectItem::Expr { expr: e.clone(), alias: None }).collect();
                        wrapped(SelectStmt { values: list, ..select(first, vec![], None) }, rows, qual)
                    }
                    InsertSource::Select(q) => with_rows(*q, rows, qual),
                }));
                Statement::Insert(i)
            }
            Statement::Update(mut u) => {
                u.from.insert(0, rows);
                u.where_clause = both(qual, u.where_clause.take());
                lateral(&mut u.from);
                Statement::Update(u)
            }
            Statement::Delete(mut d) => {
                d.using.insert(0, rows);
                d.where_clause = both(qual, d.where_clause.take());
                lateral(&mut d.using);
                Statement::Delete(d)
            }
            Statement::Select(q) => Statement::Select(Box::new(with_rows(*q, rows, qual))),
            a => a,
        }
    }

    /// CopyAndAddInvertedQual(): the original statement, for the rows that
    /// the rule leaves to it
    fn without(&self, o: &Statement, qual: &Expr) -> PgResult<Statement> {
        let mut o = o.clone();
        let mut q = qual.clone();
        let mut lost = false;
        let table = target(self.s).unwrap_or(self.table);
        let alias = |a: &Option<String>| a.clone().unwrap_or_else(|| names::bare(table).to_string());
        match &mut o {
            Statement::Insert(i) => {
                let mut used: BTreeSet<(bool, usize)> = self.targets.iter().map(|c| (true, *c)).collect();
                self.put(&mut used, &mut |s| s.expr(&mut q))?;
                // (several of these rules: the rows are what is left so far)
                let s = Statement::Insert(i.clone());
                let rows = Maker { cat: self.cat, info: self.info, param_types: self.param_types, s: &s, table: self.table, cols: self.cols.clone(), names: self.names.clone(), targets: self.targets.clone(), via: self.via.clone() }.rows(&used, false)?;
                let targets = self.targets.iter().map(|c| SelectItem::Expr { expr: column(&[ROWS, &row_column(true, &self.names[*c])]), alias: None }).collect();
                i.columns = self.targets.iter().filter_map(|c| self.named(*c).cloned()).collect();
                i.column_locs = vec![Loc::NONE; i.columns.len()];
                i.indirection = vec![vec![]; i.columns.len()];
                i.source = InsertSource::Select(Box::new(select(targets, vec![rows], Some(inverted(q)))));
            }
            Statement::Update(u) => {
                let name = alias(&u.alias);
                let old = |c: usize| self.named(c).map(|n| column(&[&name, n]));
                let given = |c: usize| self.set(u, c, old(c)?).or_else(|| old(c));
                let mut to = |new: bool, n: Option<&str>| {
                    let c = self.place(n?).ok()?;
                    lost |= old(c).is_none();
                    if new { Some(self.value(c, &given)) } else { old(c) }
                };
                Subst::new(&self.names, &mut to).expr(&mut q);
                u.where_clause = both(u.where_clause.take(), Some(inverted(q)));
            }
            Statement::Delete(d) => {
                let name = alias(&d.alias);
                let mut to = |_: bool, n: Option<&str>| {
                    let old = self.named(self.place(n?).ok()?).map(|n| column(&[&name, n]));
                    lost |= old.is_none();
                    old
                };
                Subst::new(&self.names, &mut to).expr(&mut q);
                d.where_clause = both(d.where_clause.take(), Some(inverted(q)));
            }
            _ => {}
        }
        if lost {
            return pg_err!(code::FEATURE_NOT_SUPPORTED, "a condition of a rule on \"{}\" with a column that the view \"{}\" does not have is not implemented yet", names::bare(self.table), names::bare(table));
        }
        Ok(o)
    }
}

/// The subqueries behind the rows may refer to them
fn lateral(from: &mut [FromItem]) {
    fn each(f: &mut FromItem) {
        match f {
            FromItem::Subquery { lateral, .. } => *lateral = true,
            FromItem::Join { left, right, .. } => {
                each(left);
                each(right);
            }
            _ => {}
        }
    }
    from.iter_mut().skip(1).for_each(each);
}

/// A query as a whole for each of the rows
fn wrapped(q: SelectStmt, rows: FromItem, qual: Option<Expr>) -> SelectStmt {
    let q = FromItem::Subquery { query: Box::new(q), alias: "q".into(), col_aliases: vec![], lateral: true };
    select(vec![SelectItem::Star(Some("q".into()), (Loc::NONE, Loc::NONE))], vec![rows, q], qual)
}

/// A query of the action with the rows in its FROM
fn with_rows(mut q: SelectStmt, rows: FromItem, qual: Option<Expr>) -> SelectStmt {
    if q.set_op.is_some() || !q.values.is_empty() || q.one_row {
        return wrapped(q, rows, qual);
    }
    // * is not the rows
    if q.targets.iter().any(|t| matches!(t, SelectItem::Star(None, _))) {
        let mut names = Vec::new();
        fn each(f: &FromItem, out: &mut Vec<String>) {
            match f {
                FromItem::Table { name, alias, .. } => out.push(alias.clone().unwrap_or_else(|| names::bare(name).to_string())),
                FromItem::Subquery { alias, .. } => out.push(if alias.is_empty() { "unnamed_subquery".into() } else { alias.clone() }),
                FromItem::Function { name, alias, .. } => out.push(alias.clone().unwrap_or_else(|| names::of_call(name).1.to_string())),
                FromItem::JsonTable(t) => out.push(t.refname().to_string()),
                FromItem::Join { alias: Some(a), .. } => out.push(a.0.clone()),
                FromItem::Join { left, right, .. } => {
                    each(left, out);
                    each(right, out);
                }
            }
        }
        q.from.iter().for_each(|f| each(f, &mut names));
        let targets = std::mem::take(&mut q.targets);
        q.targets = targets
            .into_iter()
            .flat_map(|t| match t {
                SelectItem::Star(None, at) => names.iter().map(|n| SelectItem::Star(Some(n.clone()), at)).collect(),
                t => vec![t],
            })
            .collect();
    }
    q.from.insert(0, rows);
    q.where_clause = both(qual, q.where_clause.take());
    lateral(&mut q.from);
    q
}

/// The definition of a rule (make_ruledef())
pub fn definition(cat: &Catalog, sess: &SessionInfo, r: &Rule, pretty: bool) -> Option<String> {
    crate::viewdef::ruledef(cat, sess, r, relation_name(cat, r.rel)?, pretty)
}
