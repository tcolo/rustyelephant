//! What the names in a statement mean along the search path
//! (RangeVarGetRelid() and its callers, src/backend/catalog/namespace.c),
//! and the same in the texts that definitions are stored as.
//!
//! The client's statements name relations as they like. `statement()` puts
//! the catalog's keys in their place, so that everything after it needs no
//! search path. In a stored definition a name without a schema is one of
//! public, always: it does not depend on who reads it.
//!
//! Portions Copyright (c) 1996-2026, PostgreSQL Global Development Group
//! Portions Copyright (c) 1994, Regents of the University of California

use crate::analyze::SessionInfo;
use crate::ast::*;
use crate::catalog::Catalog;
use crate::error::{PgError, PgResult, code};
use crate::names::{self, Path};
use crate::pgcat;
use crate::pgtype;

/// What is done to the names in a statement
pub trait Names {
    /// a relation in FROM or as the target; `shadowed`: a WITH query has
    /// this name
    fn relation(&mut self, name: &mut String, shadowed: bool);
    fn function(&mut self, name: &mut String);
    fn operator(&mut self, _name: &mut String) {}
    /// a literal that names a relation: 'name'::regclass
    fn regclass(&mut self, _text: &mut String) {}
    fn type_name(&mut self, _name: &mut TypeName) {}
    fn collation(&mut self, _name: &mut String) {}
    /// where the next name is
    fn at(&mut self, _loc: Loc) {}
}

/// Goes through the names of a statement
pub struct Walk<'n> {
    names: &'n mut dyn Names,
    ctes: Vec<String>,
    /// what to change in the text, by character
    edits: Option<Vec<(usize, Edit)>>,
    /// what the FROM items of each query level are called, and what those
    /// become that get another name
    scopes: Vec<Vec<(String, Option<Renamed>)>>,
    /// what those of the FROM list that is being looked at are called
    beside: std::collections::HashSet<String>,
    /// the names of column references without a relation: one of them may be
    /// the row of a relation
    singles: Vec<String>,
    /// a column of the table that a policy is on gets another name
    own: Option<OwnColumn>,
}

struct OwnColumn {
    table: String,
    from: String,
    to: String,
    /// its name alone means it in subqueries, too
    plain: bool,
}

/// A relation without an alias that gets another name
#[derive(Debug, Clone)]
struct Renamed {
    schema: String,
    to: String,
}

#[derive(Debug)]
enum Edit {
    /// a name at that place, another alias behind it
    Name(String, Option<String>),
    Literal(String),
    /// OPERATOR(schema.op) for an operator, or another one for that
    Operator(String),
}

/// The names of the FROM items
pub(crate) fn called(f: &FromItem, out: &mut std::collections::HashSet<String>) {
    match f {
        FromItem::Table { name, alias, .. } => {
            out.insert(alias.clone().unwrap_or_else(|| names::bare(name).to_string()));
        }
        FromItem::Subquery { alias, .. } => {
            out.insert(alias.clone());
        }
        FromItem::JsonTable(t) => {
            out.insert(t.refname().to_string());
        }
        FromItem::Function { name, alias, .. } => {
            out.insert(alias.clone().unwrap_or_else(|| names::of_call(name).1.to_string()));
        }
        FromItem::Join { left, right, alias, .. } => {
            out.extend(alias.iter().map(|a| a.0.clone()));
            called(left, out);
            called(right, out);
        }
    }
}

impl<'n> Walk<'n> {
    pub fn new(names: &'n mut dyn Names) -> Self {
        Walk { names, ctes: vec![], edits: None, scopes: vec![], beside: Default::default(), singles: vec![], own: None }
    }

    /// `alias`: the relation's, and the word before one that has to be added
    fn relation(&mut self, name: &mut String, loc: Loc, alias: Option<(&mut Option<String>, &str)>) {
        self.names.at(loc);
        let old = name.clone();
        let shadowed = self.ctes.contains(name) || names::explicit(name) == Some(names::PUBLIC) && self.ctes.iter().any(|c| c == names::bare(name));
        self.names.relation(name, shadowed);
        // (a WITH query may have the new name)
        if *name != old && names::explicit(name).is_none() && self.ctes.contains(name) {
            *name = names::qualified(names::PUBLIC, name);
        }
        let (was, is) = (names::bare(&old), names::bare(name));
        let called = alias.as_ref().and_then(|a| a.0.clone());
        let renamed = Renamed { schema: names::schema_of(&old).to_string(), to: is.to_string() };
        let mut behind = None;
        if was != is && called.is_none() && (self.singles.iter().any(|s| s == was) || self.beside.contains(is)) {
            // it stays known as what it was
            if let Some((a, word)) = alias {
                behind = Some(format!(" {word}{}", pgcat::quote_identifier(was)));
                *a = Some(was.to_string());
            }
        }
        if let Some(s) = self.scopes.last_mut() {
            let same = *name == old || called.is_some() || behind.is_some();
            s.push((called.unwrap_or_else(|| was.to_string()), (!same).then_some(renamed)));
        }
        if *name == old {
            return;
        }
        if let (Some(e), Some(at)) = (&mut self.edits, loc.get()) {
            e.push((at, Edit::Name(names::quoted(name), behind)));
        }
    }

    /// A column reference: its relation may have another name now
    fn column(&mut self, parts: &mut Vec<String>, loc: Loc) {
        let n = parts.len();
        if let Some(o) = &self.own {
            let hidden = self.scopes.iter().skip(1).flatten().any(|s| s.0 == o.table);
            let hit = parts[n - 1] == o.from && if n < 2 { o.plain || self.scopes.len() < 2 } else { parts[n - 2] == o.table && !hidden };
            if hit {
                parts[n - 1] = o.to.clone();
                let text = parts.iter().map(|p| pgcat::quote_identifier(p)).collect::<Vec<_>>().join(".");
                if let (Some(e), Some(at)) = (&mut self.edits, loc.get()) {
                    e.push((at, Edit::Name(text, None)));
                }
            }
            return;
        }
        if n < 2 {
            self.singles.extend(parts.first().cloned());
            return;
        }
        let Some(r) = self.renamed(&parts[n - 2], (n > 2).then(|| parts[n - 3].as_str())) else { return };
        let column = parts[n - 1].clone();
        let q = pgcat::quote_identifier;
        *parts = vec![r.to.clone(), column.clone()];
        if let (Some(e), Some(at)) = (&mut self.edits, loc.get()) {
            e.push((at, Edit::Name(format!("{}.{}", q(&r.to), if column == "*" { String::new() } else { q(&column) }), None)));
        }
    }

    fn renamed(&self, name: &str, schema: Option<&str>) -> Option<Renamed> {
        let (_, r) = self.scopes.iter().rev().flat_map(|s| s.iter()).find(|(n, r)| n == name && schema.is_none_or(|s| r.as_ref().is_none_or(|r| r.schema == s)))?;
        r.clone().filter(|r| r.to != name || schema.is_some())
    }

    fn function(&mut self, name: &mut String, loc: Loc) {
        self.names.at(loc);
        let old = name.clone();
        self.names.function(name);
        if *name != old
            && let (Some(e), Some(at)) = (&mut self.edits, loc.get())
        {
            let (schema, n) = names::of_call(name);
            let text = match schema {
                Some(s) if s != names::NOWHERE => format!("{}.{}", pgcat::quote_identifier(s), pgcat::quote_identifier(n)),
                _ => pgcat::quote_identifier(n),
            };
            e.push((at, Edit::Name(text, None)));
        }
    }

    fn operator(&mut self, name: &mut String, loc: Loc) {
        if matches!(name.as_str(), "and" | "or" | "not") {
            return;
        }
        self.names.at(loc);
        let old = name.clone();
        self.names.operator(name);
        if *name != old
            && let (Some(e), Some(at)) = (&mut self.edits, loc.get())
        {
            e.push((at, Edit::Operator(operator_sql(name))));
        }
    }

    fn regclass(&mut self, e: &mut Expr) {
        if let Expr::Literal(Literal::String(s), loc) = e {
            let old = s.clone();
            self.names.regclass(s);
            if *s != old
                && let (Some(e), Some(at)) = (&mut self.edits, loc.get())
            {
                e.push((at, Edit::Literal(crate::sequence::quote_literal(s))));
            }
        }
    }

    fn with_clause(&mut self, w: &mut Option<WithClause>) {
        let Some(w) = w else { return };
        if w.recursive {
            self.ctes.extend(w.ctes.iter().map(|c| c.name.clone()));
        }
        for c in &mut w.ctes {
            self.select(&mut c.query);
            if let Some(d) = &mut c.dml {
                self.statement(d);
            }
            if !w.recursive {
                self.ctes.push(c.name.clone());
            }
        }
    }

    pub fn select(&mut self, q: &mut SelectStmt) {
        let n = self.ctes.len();
        self.with_clause(&mut q.with);
        self.scopes.push(vec![]);
        let mut names = Default::default();
        q.from.iter().for_each(|f| called(f, &mut names));
        let outer = std::mem::replace(&mut self.beside, names);
        q.from.iter_mut().for_each(|f| self.from(f));
        self.beside = outer;
        self.items(&mut q.targets);
        q.distinct_on.iter_mut().for_each(|e| self.expr(e));
        q.values.iter_mut().flatten().for_each(|e| self.expr(e));
        q.where_clause.iter_mut().chain(&mut q.group_by).chain(&mut q.having).for_each(|e| self.expr(e));
        q.limit.iter_mut().chain(&mut q.offset).for_each(|e| self.expr(e));
        self.order(&mut q.order_by);
        q.window.iter_mut().for_each(|w| self.window(w));
        self.scopes.pop();
        if let Some((_, _, r)) = &mut q.set_op {
            self.select(r);
        }
        self.ctes.truncate(n);
    }

    fn window(&mut self, w: &mut WindowSpec) {
        w.partition_by.iter_mut().for_each(|e| self.expr(e));
        self.order(&mut w.order_by);
    }

    fn order(&mut self, o: &mut [OrderItem]) {
        o.iter_mut().for_each(|o| self.expr(&mut o.expr));
    }

    fn items(&mut self, items: &mut [SelectItem]) {
        for t in items {
            match t {
                SelectItem::Expr { expr, .. } => self.expr(expr),
                SelectItem::Star(Some(t), (loc, _)) => {
                    let mut parts: Vec<String> = names::explicit(t).map(String::from).into_iter().chain([names::bare(t).to_string(), "*".into()]).collect();
                    let old = parts.clone();
                    self.column(&mut parts, *loc);
                    if parts != old {
                        *t = parts[0].clone();
                    }
                }
                SelectItem::Star(None, _) => {}
            }
        }
    }

    fn from(&mut self, f: &mut FromItem) {
        match f {
            FromItem::Table { name, alias, loc, .. } => self.relation(name, *loc, Some((alias, ""))),
            FromItem::Subquery { query, alias, .. } => {
                self.select(query);
                if let Some(s) = self.scopes.last_mut() {
                    s.push((alias.clone(), None));
                }
            }
            FromItem::Join { left, right, on, alias, .. } => {
                self.from(left);
                self.from(right);
                on.iter_mut().for_each(|e| self.expr(e));
                if let (Some((name, ..)), Some(s)) = (alias, self.scopes.last_mut()) {
                    s.push((name.clone(), None));
                }
            }
            FromItem::JsonTable(t) => {
                t.for_each_expr_mut(&mut |e| self.expr(e));
                t.for_each_type_mut(&mut |y| self.type_name(y));
                if let Some(s) = self.scopes.last_mut() {
                    s.push((t.refname().to_string(), None));
                }
            }
            FromItem::Function { name, args, alias, loc, col_defs, more, .. } => {
                for f in more {
                    f.col_defs.iter_mut().for_each(|c| self.type_name(&mut c.1));
                    f.args.iter_mut().for_each(|e| self.expr(e));
                    self.function(&mut f.name, f.loc);
                }
                let old = name.clone();
                col_defs.iter_mut().for_each(|c| self.type_name(&mut c.1));
                args.iter_mut().for_each(|e| self.expr(e));
                self.function(name, *loc);
                let (was, is) = (names::of_call(&old).1, names::of_call(name).1);
                if was != is && alias.is_none() {
                    *alias = Some(was.to_string());
                }
                if let Some(s) = self.scopes.last_mut() {
                    s.push((alias.clone().unwrap_or_else(|| was.to_string()), None));
                }
            }
        }
    }

    fn type_name(&mut self, t: &mut TypeName) {
        let old = t.name.clone();
        self.names.type_name(t);
        if t.name != old
            && let (Some(e), Some(at)) = (&mut self.edits, t.loc.get())
        {
            let name = t.name.strip_suffix("[]").unwrap_or(&t.name);
            e.push((at, Edit::Name(format!("\"{name}\""), None)));
        }
    }

    pub fn expr(&mut self, e: &mut Expr) {
        match e {
            Expr::ColumnRef(parts, loc) => self.column(parts, *loc),
            Expr::Exists { query, .. } | Expr::ScalarSubquery(query, _) | Expr::ArraySubquery(query, _) | Expr::InSubquery { query, .. } | Expr::AnyAllSubquery { query, .. } => self.select(query),
            Expr::Func { name, args, loc, sql_syntax: false, .. } => {
                let bare = names::of_call(name).1;
                if matches!(bare, "nextval" | "currval" | "setval") {
                    if let Some(a) = args.first_mut() {
                        self.regclass(a);
                    }
                } else {
                    self.function(name, *loc);
                }
            }
            Expr::BinaryOp { op, loc, .. } | Expr::UnaryOp { op, loc, .. } | Expr::AnyAll { op, loc, .. } => self.operator(op, *loc),
            Expr::Cast { type_name, .. } if !matches!(type_name.name.as_str(), "regclass" | "pg_catalog.regclass") => self.type_name(type_name),
            Expr::Cast { expr, type_name, .. } if matches!(type_name.name.as_str(), "regclass" | "pg_catalog.regclass") => self.regclass(expr),
            Expr::Collate { collation, name_loc, .. } => {
                let old = collation.clone();
                self.names.collation(collation);
                if *collation != old
                    && let (Some(e), Some(at)) = (&mut self.edits, name_loc.get())
                {
                    e.push((at, Edit::Name(names::stored(collation), None)));
                }
            }
            Expr::Json(j, _) => {
                j.for_each_type_mut(&mut |y| self.type_name(y));
                if let crate::sqljson::JsonExpr::ArrayQuery { query, .. } = &mut **j {
                    self.select(query);
                }
            }
            _ => {}
        }
        e.for_each_child_mut(&mut |c| self.expr(c));
    }

    fn insert(&mut self, i: &mut InsertStmt) {
        match &mut i.source {
            InsertSource::Values(rows) => rows.iter_mut().flatten().for_each(|e| self.expr(e)),
            InsertSource::Select(q) => self.select(q),
            InsertSource::DefaultValues => {}
        }
        if let Some(c) = &mut i.on_conflict {
            self.set_list(&mut c.update);
        }
        self.items(&mut i.returning.items);
    }

    /// An UPDATE but for its target
    fn set_list(&mut self, u: &mut UpdateStmt) {
        u.from.iter_mut().for_each(|f| self.from(f));
        u.assignments.iter_mut().for_each(|a| self.expr(&mut a.1));
        u.subscripts.iter_mut().flatten().for_each(|e| self.expr(e));
        u.multi.iter_mut().for_each(|m| self.expr(&mut m.1));
        u.where_clause.iter_mut().for_each(|e| self.expr(e));
        self.items(&mut u.returning.items);
    }

    /// SELECT, INSERT, UPDATE, DELETE and MERGE
    pub fn statement(&mut self, s: &mut Statement) {
        let n = self.ctes.len();
        self.scopes.push(vec![]);
        match s {
            Statement::Select(q) => self.select(q),
            Statement::Insert(i) => {
                // (the target is never a WITH query)
                let ctes = std::mem::take(&mut self.ctes);
                self.relation(&mut i.table, i.table_loc, Some((&mut i.alias, "AS ")));
                self.ctes = ctes;
                self.with_clause(&mut i.with);
                self.insert(i);
                if let Some(c) = &mut i.on_conflict
                    && !c.update.table.is_empty()
                {
                    c.update.table = i.table.clone();
                }
            }
            Statement::Update(u) => {
                self.target(&mut u.table, u.table_loc, &mut u.alias);
                self.with_clause(&mut u.with);
                self.set_list(u);
            }
            Statement::Delete(d) => {
                self.target(&mut d.table, d.table_loc, &mut d.alias);
                self.with_clause(&mut d.with);
                d.using.iter_mut().for_each(|f| self.from(f));
                d.where_clause.iter_mut().for_each(|e| self.expr(e));
                self.items(&mut d.returning.items);
            }
            Statement::Merge(m) => {
                self.target(&mut m.table, m.table_loc, &mut m.alias);
                self.with_clause(&mut m.with);
                self.from(&mut m.source);
                self.expr(&mut m.on);
                for w in &mut m.when {
                    w.condition.iter_mut().for_each(|e| self.expr(e));
                    match &mut w.action {
                        MergeAction::Insert(i) => {
                            self.insert(i);
                            if !i.table.is_empty() {
                                i.table = m.table.clone();
                            }
                        }
                        MergeAction::Update(u) => {
                            self.set_list(u);
                            if !u.table.is_empty() {
                                u.table = m.table.clone();
                            }
                        }
                        MergeAction::Delete | MergeAction::Nothing => {}
                    }
                }
                self.items(&mut m.returning.items);
            }
            Statement::Call(e) => self.expr(e),
            Statement::CreateRule(r) => {
                self.relation(&mut r.table, r.table_loc, None);
                self.scopes.last_mut().into_iter().for_each(Vec::clear);
                r.qual.iter_mut().for_each(|e| self.expr(e));
                r.actions.iter_mut().for_each(|a| self.statement(a));
            }
            _ => {}
        }
        self.scopes.pop();
        self.ctes.truncate(n);
    }

    fn target(&mut self, name: &mut String, loc: Loc, alias: &mut Option<String>) {
        let ctes = std::mem::take(&mut self.ctes);
        self.relation(name, loc, Some((alias, "")));
        self.ctes = ctes;
    }
}

/// find_temp_object(): what a query uses that ends with the session,
/// the newest first
pub fn temp_object(cat: &Catalog, q: &SelectStmt) -> Option<String> {
    struct Temporary<'a>(&'a Catalog, Vec<(u32, String)>);
    impl Names for Temporary<'_> {
        fn relation(&mut self, name: &mut String, shadowed: bool) {
            if shadowed || !names::in_temp(name) {
                return;
            }
            let (cat, k) = (self.0, name.as_str());
            let found = (cat.tables.get(k).map(|t| (t.oid, if t.matview.is_some() { "materialized view" } else { "table" })).or_else(|| cat.views.get(k).map(|v| (v.oid, "view")))).or_else(|| cat.sequences.get(k).map(|s| (s.oid, "sequence")));
            if let Some((oid, what)) = found {
                self.1.push((oid, format!("{what} {}", names::shown(k))));
            }
        }
        fn function(&mut self, _: &mut String) {}
        /// a regclass constant is a dependency too
        fn regclass(&mut self, text: &mut String) {
            if let Ok(n) = names::from_text(text) {
                self.relation(&mut names::own(&names::path(), &n), false);
            }
        }
    }
    let mut t = Temporary(cat, vec![]);
    Walk::new(&mut t).select(&mut q.clone());
    t.1.into_iter().max().map(|x| x.1)
}

/// Where the name that starts at `at` ends: its parts and the dots
pub(crate) fn end_of_name(t: &[char], at: usize) -> usize {
    let part = |mut i: usize| {
        if t.get(i) == Some(&'"') {
            i += 1;
            while i < t.len() && (t[i] != '"' || t.get(i + 1) == Some(&'"')) {
                i += if t[i] == '"' { 2 } else { 1 };
            }
            i + 1
        } else {
            while t.get(i).is_some_and(|c| c.is_alphanumeric() || matches!(c, '_' | '$')) {
                i += 1;
            }
            i
        }
    };
    let blank = |mut i: usize| {
        while t.get(i).is_some_and(|c| c.is_whitespace()) {
            i += 1;
        }
        i
    };
    let mut end = part(at);
    while t.get(blank(end)) == Some(&'.') {
        end = part(blank(blank(end) + 1));
    }
    end.min(t.len())
}

/// The text of a query or statement with its names changed; None if none
/// is. `written`: by the user, not in a stored definition
pub fn rewrite(sql: &str, written: bool, n: &mut dyn Names) -> PgResult<Option<String>> {
    let mut stmts = if written { crate::parser::parse_written(sql)? } else { crate::parser::parse(sql)? };
    struct Nothing;
    impl Names for Nothing {
        fn relation(&mut self, _: &mut String, _: bool) {}
        fn function(&mut self, _: &mut String) {}
    }
    let mut nothing = Nothing;
    let mut look = Walk::new(&mut nothing);
    stmts.iter_mut().for_each(|s| look.statement(s));
    let singles = look.singles;
    let mut w = Walk { edits: Some(vec![]), singles, ..Walk::new(n) };
    stmts.iter_mut().for_each(|s| w.statement(s));
    Ok(edited(sql, w.edits.take().unwrap_or_default()))
}

/// The query with another name for a column of the table that a policy is on
pub fn rename_column(sql: &str, table: &str, from: &str, to: &str, plain: bool) -> PgResult<Option<String>> {
    struct Same;
    impl Names for Same {
        fn relation(&mut self, _: &mut String, _: bool) {}
        fn function(&mut self, _: &mut String) {}
    }
    let mut same = Same;
    let own = OwnColumn { table: table.into(), from: from.into(), to: to.into(), plain };
    let mut w = Walk { edits: Some(vec![]), own: Some(own), ..Walk::new(&mut same) };
    crate::parser::parse(sql)?.iter_mut().for_each(|s| w.statement(s));
    Ok(edited(sql, w.edits.take().unwrap_or_default()))
}

fn edited(sql: &str, mut edits: Vec<(usize, Edit)>) -> Option<String> {
    if edits.is_empty() {
        return None;
    }
    edits.sort_by_key(|e| std::cmp::Reverse(e.0));
    edits.dedup_by_key(|e| e.0);
    let mut text: Vec<char> = sql.chars().collect();
    for (at, e) in edits {
        match e {
            Edit::Name(new, behind) => {
                let end = end_of_name(&text, at);
                text.splice(at..end, new.chars().chain(behind.unwrap_or_default().chars()));
            }
            Edit::Literal(new) if text.get(at) == Some(&'\'') => {
                let mut end = at + 1;
                while end < text.len() && (text[end] != '\'' || text.get(end + 1) == Some(&'\'')) {
                    end += if text[end] == '\'' { 2 } else { 1 };
                }
                text.splice(at..(end + 1).min(text.len()), new.chars());
            }
            Edit::Literal(_) => {}
            Edit::Operator(new) if text.get(at).is_some_and(|c| c.is_alphabetic()) => {
                let end = text[at..].iter().position(|c| *c == ')').map_or(text.len(), |n| at + n + 1);
                text.splice(at..end, new.chars());
            }
            Edit::Operator(new) => {
                let end = text[at..].iter().position(|c| !"~!@#^&|`?+-*/%<>=".contains(*c)).map_or(text.len(), |n| at + n);
                // (a word now: there may be no space around the operator)
                text.splice(at..end, format!(" {new} ").chars());
            }
        }
    }
    Some(text.into_iter().collect())
}

/// Finds the names along the search path
struct Finder<'a> {
    cat: &'a Catalog,
    path: &'a Path,
    transitions: &'a [crate::trigger::Transition],
    /// the text will be stored: what it means must not depend on the path
    stored: bool,
}

impl Names for Finder<'_> {
    fn relation(&mut self, name: &mut String, shadowed: bool) {
        let transition = |n: &str| self.transitions.iter().any(|t| t.name == n);
        match names::explicit(name) {
            // the binder tells it from the WITH query
            Some(names::PUBLIC) if shadowed || transition(names::bare(name)) => {}
            Some(_) => *name = names::own(self.path, name),
            None if shadowed || self.path.plain() || transition(name) => {}
            None => *name = names::find(self.cat, self.path, name),
        }
    }

    fn function(&mut self, name: &mut String) {
        if self.stored && let (Some(names::TEMP), n) = names::of_call(name) {
            *name = format!("{}.{n}", self.path.temp);
            return;
        }
        if self.path.plain() || (self.cat.functions.is_empty() && !self.cat.types.has_ranges()) || names::explicit(name).is_some() {
            return;
        }
        let (None, n) = names::of_call(name) else { return };
        let mut homes: Vec<&str> = self.cat.functions.values().filter(|f| names::bare(&f.name) == n).map(|f| names::schema_of(&f.name)).collect();
        // the constructors of range types
        homes.extend(self.cat.types.ranges().filter(|k| names::bare(k) == n).map(names::schema_of));
        if homes.is_empty() || (homes.iter().all(|h| *h == names::PUBLIC) && self.path.for_functions().any(|s| s == names::PUBLIC)) {
            return;
        }
        let built_in = !pgcat::builtins_named(n).is_empty();
        if self.stored {
            if let Some(s) = self.path.for_functions().find(|s| homes.contains(&s.as_str())).filter(|_| !built_in) {
                *name = names::call_name(&names::key(s, n));
            }
        } else if !built_in || self.path.for_functions().any(|s| s != names::PUBLIC && homes.contains(&s.as_str())) {
            *name = names::qualified(names::NOWHERE, n);
        }
    }

    fn operator(&mut self, name: &mut String) {
        if !self.stored || self.cat.operators.is_empty() {
            return;
        }
        match names::explicit(name) {
            Some(names::TEMP) => *name = names::qualified(&self.path.temp, names::bare(name)),
            Some(_) => {}
            None => {
                // which one it is depends on the types: it is found among
                // those that the path has now
                let mut places: Vec<&str> = self.path.for_functions().map(String::as_str).filter(|s| self.cat.operators.iter().any(|o| o.row.name == *name && names::schema_of(&o.key) == *s)).collect();
                if places.is_empty() {
                    return;
                }
                if !pgcat::builtin_operators_named(name).is_empty() {
                    let before = self.path.schemas[..self.path.system.min(self.path.schemas.len())].iter().filter(|s| places.contains(&s.as_str())).count();
                    places.insert(before, "pg_catalog");
                }
                *name = names::qualified(&places.join(&pgcat::namespace::EITHER.to_string()), name);
            }
        }
    }

    fn type_name(&mut self, t: &mut TypeName) {
        type_name(self.cat, self.path, t);
    }

    fn collation(&mut self, name: &mut String) {
        collation(self.cat, name);
    }

    fn regclass(&mut self, text: &mut String) {
        if !self.stored || text.trim().bytes().all(|b| b.is_ascii_digit()) {
            return;
        }
        if let Ok(n) = names::from_text(text) {
            let k = names::find(self.cat, self.path, &n);
            // one that is not there is an error later; the value is looked
            // up along the path that is in effect then
            if names::explicit(&n).is_none() && names::relation_there(self.cat, &k) {
                *text = names::full(&k);
            }
        }
    }
}

/// The names of a query, an expression or a statement of the user's, to
/// be run now
pub fn written(cat: &Catalog, info: &SessionInfo, walk: impl FnOnce(&mut Walk)) {
    let path = names::enter(cat, info);
    walk(&mut Walk::new(&mut Finder { cat, path: &path, transitions: &info.transitions, stored: false }));
}

/// The names of the query of a system view, along the path that is in
/// effect: they mean the same in every catalog
pub fn system(cat: &Catalog, q: &mut SelectStmt) {
    let path = names::path();
    Walk::new(&mut Finder { cat, path: &path, transitions: &[], stored: false }).select(q);
}

/// The names of an expression that is to be stored
pub fn kept(cat: &Catalog, info: &SessionInfo, walk: impl FnOnce(&mut Walk)) {
    let path = names::enter(cat, info);
    walk(&mut Walk::new(&mut Finder { cat, path: &path, transitions: &[], stored: true }));
}

/// LookupCollation(): one that somebody made gets the oid for a name. (One
/// that is not there stays, for the error when it is used)
pub fn collation(cat: &Catalog, name: &mut String) {
    if pgtype::token_oid(name).is_none()
        && let Ok(Some(o)) = crate::tsearch::objects::named(cat, crate::tsearch::objects::Class::Collation, name)
    {
        *name = crate::collate::stored(o.oid);
    }
}

fn collate(cat: &Catalog, c: &mut Option<crate::ast::Collate>) {
    if let Some(c) = c {
        collation(cat, &mut c.name);
    }
}

/// LookupTypeName(): a type that somebody made gets the oid for a name
pub fn type_name(cat: &Catalog, path: &Path, t: &mut TypeName) {
    if let Some((rel, col)) = t.name.strip_suffix("%TYPE").and_then(|n| n.rsplit_once('.')) {
        t.name = format!("{}.{col}%TYPE", names::find(cat, path, rel));
        return;
    }
    let (base, suffix) = match t.name.strip_suffix("[]") {
        Some(b) => (b, "[]"),
        None => (t.name.as_str(), ""),
    };
    let found = match names::explicit(base) {
        Some("pg_catalog") => {
            t.name = format!("{}{suffix}", names::bare(base));
            return;
        }
        Some(_) => cat.types.named(&names::own(path, base)),
        // (SQL has names of its own for some)
        None if t.resolve().is_ok() && pgcat::type_named(base).is_none() => None,
        None => pgtype::find(&cat.types, path, base).filter(|o| *o >= pgcat::FIRST_NORMAL_OID),
    };
    if let Some(oid) = found {
        t.name = format!("{}{suffix}", pgtype::token(oid));
    } else if names::explicit(base).is_some() {
        t.name = format!("{}{suffix}", names::own(path, base));
    }
}

fn sequence_options(cat: &Catalog, path: &Path, opts: &mut [SeqOption]) {
    let whole = |parts: &[String]| match parts {
        [n] => Some(n.clone()),
        [s, n] => Some(names::qualified(s, n)),
        _ => None,
    };
    for o in opts {
        match &mut o.kind {
            // OWNED BY table.column
            SeqOpt::OwnedBy(p) if p.len() > 1 => {
                if let Some(t) = whole(&p[..p.len() - 1]) {
                    *p = vec![names::find(cat, path, &t), p[p.len() - 1].clone()];
                }
            }
            SeqOpt::SequenceName(p) => {
                if let Some(n) = whole(p) {
                    *p = vec![if names::explicit(&n).is_some() { names::own(path, &n) } else { n }];
                }
            }
            _ => {}
        }
    }
}

/// LookupExplicitNamespace(): the schema a name has may be used
pub fn usage(cat: &Catalog, info: &SessionInfo, name: &str) -> PgResult<()> {
    let Some(s) = names::explicit(name).or_else(|| names::of_call(name).0) else { return Ok(()) };
    match cat.schemas.get(s) {
        Some(x) if !cat.sec.schema_allows(s, x.oid, info.me.role, crate::acl::USAGE) => Err(crate::acl::denied(crate::acl::Kind::Schema, s)),
        _ => Ok(()),
    }
}

/// Checks the schemas of the names in a query
struct Usage<'a> {
    cat: &'a Catalog,
    info: &'a SessionInfo,
    loc: Loc,
    found: Option<crate::error::PgError>,
}

impl Usage<'_> {
    fn check(&mut self, name: &str) {
        if self.found.is_none()
            && let Err(e) = usage(self.cat, self.info, name)
        {
            self.found = Some(crate::analyze::errpos(e, self.loc.get()));
        }
    }
}

impl Names for Usage<'_> {
    fn relation(&mut self, name: &mut String, shadowed: bool) {
        if !shadowed {
            self.check(name);
        }
    }
    fn function(&mut self, name: &mut String) {
        self.check(name);
    }
    fn type_name(&mut self, t: &mut TypeName) {
        self.loc = t.loc;
        self.check(&t.name);
    }
    fn at(&mut self, loc: Loc) {
        self.loc = loc;
    }
}

/// The names in a statement that is about to run, as the catalog has them
pub fn statement(cat: &Catalog, info: &SessionInfo, s: &mut Statement) -> PgResult<()> {
    let path = &*names::enter(cat, info);
    if !cat.sec.is_superuser(info.me.role) {
        let mut u = Usage { cat, info, loc: Loc::NONE, found: None };
        let mut w = Walk::new(&mut u);
        match s.clone() {
            Statement::DeclareCursor { mut query, .. } | Statement::CreateTableAs { mut query, .. } => w.select(&mut query),
            Statement::CreateView(mut c) => w.select(&mut c.query),
            Statement::CreateMatView(mut c) => w.select(&mut c.query),
            Statement::Copy(mut c) => {
                c.query.iter_mut().for_each(|q| w.select(q));
                c.dml.iter_mut().for_each(|s| w.statement(s));
            }
            mut s @ (Statement::Select(_) | Statement::Insert(_) | Statement::Update(_) | Statement::Delete(_) | Statement::Merge(_) | Statement::Call(_)) => w.statement(&mut s),
            _ => {}
        }
        if let Some(e) = u.found {
            return Err(e);
        }
    }
    let find = |n: &mut String| *n = names::find(cat, path, n);
    // of a command: the schema has to be there
    let existing = |n: &mut String, missing_ok: bool| {
        if !missing_ok
            && let Some(s) = names::explicit(n).and_then(|_| names::missing_schema(cat, n))
        {
            return Err(names::no_schema(s));
        }
        usage(cat, info, n)?;
        *n = names::find(cat, path, n);
        Ok(())
    };
    let live = || Finder { cat, path, transitions: &info.transitions, stored: false };
    let mut kept = Finder { cat, path, transitions: &[], stored: true };
    match s {
        Statement::Select(_) | Statement::Insert(_) | Statement::Update(_) | Statement::Delete(_) | Statement::Merge(_) | Statement::Call(_) => Walk::new(&mut live()).statement(s),
        Statement::Explain { stmt, .. } => return statement(cat, info, stmt),
        Statement::DeclareCursor { query, .. } => Walk::new(&mut live()).select(query),
        Statement::Copy(c) => {
            c.table.iter_mut().for_each(find);
            let mut n = live();
            let mut w = Walk::new(&mut n);
            c.query.iter_mut().for_each(|q| w.select(q));
            c.dml.iter_mut().for_each(|s| w.statement(s));
            c.where_clause.iter_mut().for_each(|e| w.expr(e));
        }
        Statement::CreateTableAs { name, query, .. } => {
            Walk::new(&mut live()).select(query);
            *name = names::to_create(cat, path, name)?;
        }
        Statement::CreateTable(c) => {
            let written = c.name.clone();
            c.name = names::to_create(cat, path, &c.name).map_err(|e| if e.message.starts_with("permission denied") { e } else { crate::analyze::errpos(e, c.loc.get()) })?;
            let new = c.name.clone();
            let itself = |n: &str| if names::explicit(n).is_some() { names::own(path, n) == new } else { n == names::bare(&new) };
            let mut reference = |tc: &mut TableConstraint| {
                if let Some(e) = &mut tc.check {
                    Walk::new(&mut kept).expr(e);
                }
                if let Some(f) = &mut tc.fk {
                    f.ref_table = if itself(&f.ref_table) { new.clone() } else { names::find(cat, path, &f.ref_table) };
                }
            };
            c.columns.iter_mut().flat_map(|c| &mut c.constraints).chain(&mut c.constraints).for_each(&mut reference);
            for k in c.partition_by.iter_mut().flat_map(|p| &mut p.keys).filter_map(|k| k.collation.as_mut()) {
                collation(cat, k);
            }
            for col in &mut c.columns {
                type_name(cat, path, &mut col.type_name);
                collate(cat, &mut col.collate);
                col.default.iter_mut().for_each(|d| Walk::new(&mut kept).expr(d));
                if let Some(i) = &mut col.identity {
                    sequence_options(cat, path, &mut i.options);
                }
            }
            for (n, _) in c.inherits.iter_mut().chain(&mut c.of) {
                existing(n, false)?;
            }
            if let Some(t) = &mut c.of_type {
                type_name(cat, path, t);
            }
            for l in &mut c.likes {
                let written = l.table.clone();
                existing(&mut l.table, false)?;
                // a composite type is a relation too
                if !cat.relation_exists(&l.table) {
                    let oid = match names::explicit(&written) {
                        Some(_) => cat.types.named(&written),
                        None => crate::pgtype::find(&cat.types, path, &written),
                    };
                    if let Some(t) = oid.and_then(|o| cat.types.get(o)).filter(|t| t.composite().is_some_and(|c| c.alone)) {
                        l.table = t.key.clone();
                    }
                }
            }
            if let Some(p) = &mut c.partition_by {
                p.keys.iter_mut().filter_map(|k| k.expr.as_mut()).for_each(|e| Walk::new(&mut kept).expr(e));
            }
            // the text would be read as if public was the path
            let made = |t: &TypeName| t.name.contains(pgtype::MARK);
            let used = c.columns.iter().any(|c| made(&c.type_name) || c.default.as_ref().is_some_and(|d| d.to_sql().contains(pgtype::MARK)))
                || c.columns.iter().flat_map(|c| &c.constraints).chain(&c.constraints).any(|t| t.check.as_ref().is_some_and(|e| e.to_sql().contains(pgtype::MARK)));
            if !path.plain() || names::explicit(&written).is_some() || used {
                c.source.clear();
            }
        }
        Statement::CreateView(c) => {
            let written = c.name.clone();
            if let Some(sql) = rewrite(&c.query_sql, true, &mut kept)? {
                c.query_sql = sql;
            }
            Walk::new(&mut kept).select(&mut c.query);
            // query_uses_temp_object()
            let temporary = names::explicit(&written) == Some(names::TEMP);
            c.temp_on = if temporary { None } else { temp_object(cat, &c.query) };
            c.name = match (&c.temp_on, names::explicit(&written)) {
                (Some(_), None) => names::to_create(cat, path, &names::qualified(names::TEMP, &written))?,
                (Some(_), Some(s)) if s != path.temp => {
                    names::to_create(cat, path, &written)?;
                    let mut e = PgError::new("42P16", "cannot create temporary relation in non-temporary schema");
                    let what = c.temp_on.take().unwrap_or_default();
                    e.extra().notices.push(("NOTICE", names::clean(crate::views::temporary_notice(&written, &what))));
                    return Err(e);
                }
                _ => names::to_create(cat, path, &written)?,
            };
        }
        Statement::CreateMatView(c) => {
            if let Some(sql) = rewrite(&c.query_sql, true, &mut kept)? {
                c.query_sql = sql;
            }
            Walk::new(&mut kept).select(&mut c.query);
            // transformCreateTableAsStmt()
            let unsupported = |m: &str| PgError::new(code::FEATURE_NOT_SUPPORTED, m);
            if crate::ast::modifying(&c.query.with).is_some() {
                return Err(unsupported("materialized views must not use data-modifying statements in WITH"));
            }
            if let Some(what) = temp_object(cat, &c.query) {
                return Err(unsupported("materialized views must not use temporary objects").with_detail(format!("This view depends on temporary {what}.")));
            }
            if c.unlogged {
                return Err(unsupported("materialized views cannot be unlogged"));
            }
            c.name = names::to_create(cat, path, &c.name)?;
        }
        Statement::RefreshMatView { name, .. } => existing(name, false)?,
        Statement::CreateFunction(c) => {
            c.name = names::to_create(cat, path, &c.name)?;
            for p in &mut c.params {
                type_name(cat, path, &mut p.ty);
                p.default.iter_mut().for_each(|d| Walk::new(&mut kept).expr(d));
            }
            if let Some((t, _)) = &mut c.returns {
                type_name(cat, path, t);
            }
            match &mut c.body {
                Some(crate::functions::Body::Return(e, sql)) => {
                    Walk::new(&mut kept).expr(e);
                    if let Some(new) = rewrite(&format!("SELECT {sql}"), true, &mut kept)? {
                        *sql = new["SELECT ".len()..].to_string();
                    }
                }
                Some(crate::functions::Body::Atomic(list)) => {
                    for (s, sql) in list {
                        if let Some(new) = rewrite(sql, true, &mut kept)? {
                            *sql = new;
                        }
                        Walk::new(&mut kept).statement(s);
                    }
                }
                _ => {}
            }
        }
        Statement::AlterFunction { name, action, .. } => {
            routine(cat, path, name, false)?;
            if let AlterFunctionAction::Rename(to) = action {
                *to = names::beside(&name.name, to);
            }
        }
        Statement::DropFunction { names, if_exists, .. } => {
            for n in names {
                routine(cat, path, n, *if_exists)?;
            }
        }
        Statement::CreateTrigger(c) => {
            existing(&mut c.table, false)?;
            c.from.iter_mut().for_each(find);
            c.when.iter_mut().for_each(|e| Walk::new(&mut kept).expr(e));
            c.func = function(cat, path, &c.func);
        }
        Statement::EventTrigger(e) => {
            if let crate::ast::EventTriggerCmd::Create { func, .. } = &mut e.cmd {
                *func = function(cat, path, func);
            }
        }
        Statement::DropTrigger { table, if_exists, .. } | Statement::DropRule { table, if_exists, .. } => existing(table, *if_exists)?,
        Statement::RenameTrigger { table, .. } | Statement::RenameRule { table, .. } => existing(table, false)?,
        Statement::CreateRule(r) => {
            existing(&mut r.table.clone(), false)?;
            if let Some(sql) = rewrite(&r.sql, true, &mut kept)? {
                r.sql = sql;
            }
            Walk::new(&mut kept).statement(s);
        }
        Statement::Publication(p) => {
            use crate::ast::{PubObject, PublicationCmd};
            if let PublicationCmd::Create { objects, .. } | PublicationCmd::Objects(_, objects) = &mut p.cmd {
                for o in &mut objects.objects {
                    if let PubObject::Table(t) = o {
                        // (what is not there is told later)
                        existing(&mut t.name, true)?;
                        t.filter.iter_mut().for_each(|e| Walk::new(&mut kept).expr(e));
                    }
                }
            }
        }
        Statement::Policy(p) => {
            existing(&mut p.table, matches!(p.cmd, PolicyCmd::Drop { if_exists: true }))?;
            if let PolicyCmd::Create { using, check, .. } | PolicyCmd::Alter { using, check, .. } = &mut p.cmd {
                for c in using.iter_mut().chain(check) {
                    if let Some(new) = rewrite(&format!("SELECT {}", c.sql), true, &mut kept)? {
                        c.sql = new["SELECT ".len()..].to_string();
                    }
                    Walk::new(&mut kept).expr(&mut c.expr);
                }
            }
        }
        Statement::CreateIndex(c) => {
            existing(&mut c.table, false)?;
            c.elems.iter_mut().filter_map(|e| e.expr.as_mut()).chain(&mut c.pred).for_each(|e| Walk::new(&mut kept).expr(e));
        }
        Statement::CreateStats(c) => {
            c.table.iter_mut().try_for_each(|t| existing(t, false))?;
            if let Some(n) = &mut c.name {
                *n = names::to_create(cat, path, n)?;
            }
            c.elems.iter_mut().filter_map(|e| e.expr.as_mut()).for_each(|e| Walk::new(&mut kept).expr(e));
        }
        Statement::DropTable { names, if_exists, .. } | Statement::DropView { names, if_exists, .. } | Statement::DropMatView { names, if_exists, .. } | Statement::DropSequence { names, if_exists, .. } | Statement::DropIndex { names, if_exists } => {
            for n in names {
                existing(n, *if_exists)?;
            }
        }
        Statement::Truncate { names, only, .. } => {
            for n in names {
                existing(n, false)?;
            }
            only.iter_mut().for_each(find);
        }
        Statement::Lock { names, only, .. } => {
            for (n, _) in names {
                existing(n, false)?;
            }
            only.iter_mut().for_each(find);
        }
        Statement::AttachIndex { index, partition, .. } => {
            existing(index, false)?;
            existing(partition, false)?;
        }
        Statement::Grant(g) => match &mut g.target {
            crate::ast::GrantTarget::Relations(l) => {
                for (n, _) in l {
                    existing(n, false)?;
                }
            }
            crate::ast::GrantTarget::Functions(l) => {
                for f in l {
                    routine(cat, path, f, false)?;
                }
            }
            crate::ast::GrantTarget::Types(l) => {
                for t in l {
                    if let Some(s) = names::missing_schema(cat, &t.name) {
                        return Err(names::no_schema(s));
                    }
                    type_name(cat, path, t);
                }
            }
            _ => {}
        },
        Statement::Reindex(r) => {
            if matches!(r.kind, crate::ast::ReindexKind::Index | crate::ast::ReindexKind::Table)
                && let Some(n) = &mut r.name
            {
                existing(n, false)?;
            }
        }
        Statement::Cluster(c) => {
            if let Some(n) = &mut c.table {
                existing(n, false)?;
            }
        }
        Statement::Vacuum { rels, only, .. } => {
            for (n, _, _) in rels {
                existing(n, false)?;
            }
            for n in only {
                existing(n, false)?;
            }
        }
        Statement::SetConstraints { names: Some(list), .. } => {
            for n in list {
                if let Some(s) = names::explicit(n).and_then(|_| names::missing_schema(cat, n)) {
                    return Err(names::no_schema(s));
                }
                // of the first schema of the path that has it
                let has = |s: &str| crate::engine::schema_constraint_names(cat, s).contains(names::bare(n)) || crate::trigger::constraint_there(cat, s, names::bare(n));
                if names::explicit(n).is_none()
                    && let Some(s) = path.schemas.iter().find(|s| has(s))
                {
                    *n = names::key(s, n);
                }
            }
        }
        Statement::CreateSequence { name, options, .. } => {
            *name = names::to_create(cat, path, name)?;
            sequence_options(cat, path, options);
        }
        Statement::AlterSequence { name, if_exists, action } => {
            existing(name, *if_exists)?;
            match action {
                AlterSeqAction::Rename(to) => *to = names::beside(name, to),
                AlterSeqAction::Options(o) => sequence_options(cat, path, o),
                _ => {}
            }
        }
        Statement::AlterIndexOptions { name, if_exists, .. } => existing(name, *if_exists)?,
        Statement::AlterIndexRename { name, to, if_exists } => {
            existing(name, *if_exists)?;
            *to = names::beside(name, to);
        }
        Statement::AlterTable(a) => {
            existing(&mut a.table, a.if_exists)?;
            for act in &mut a.actions {
                match act {
                    AlterAction::RenameTable { to } => *to = names::beside(&a.table, to),
                    AlterAction::AddColumn { col, .. } => {
                        type_name(cat, path, &mut col.type_name);
                        collate(cat, &mut col.collate);
                        col.default.iter_mut().for_each(|d| Walk::new(&mut kept).expr(d));
                        for tc in &mut col.constraints {
                            constraint(cat, path, tc);
                        }
                        if let Some(i) = &mut col.identity {
                            sequence_options(cat, path, &mut i.options);
                        }
                    }
                    AlterAction::AddConstraint(tc) => constraint(cat, path, tc),
                    AlterAction::SetDefault { default: Some(d), .. } | AlterAction::SetExpression { expr: d, .. } => Walk::new(&mut kept).expr(d),
                    AlterAction::AlterType { type_name: t, collate: c, using, .. } => {
                        type_name(cat, path, t);
                        collate(cat, c);
                        using.iter_mut().for_each(|e| Walk::new(&mut live()).expr(e));
                    }
                    AlterAction::OfType(t) => type_name(cat, path, t),
                    AlterAction::Inherit { parent: n, .. } | AlterAction::AttachPartition { table: n, .. } | AlterAction::DetachPartition { table: n, .. } => existing(n, false)?,
                    AlterAction::AddIdentity { options, .. } | AlterAction::SetIdentity { options, .. } => sequence_options(cat, path, options),
                    _ => {}
                }
            }
        }
        Statement::CreateType { name, def } => {
            *name = names::to_create(cat, path, name)?;
            match def {
                TypeDef::Range(attrs) => {
                    for a in attrs {
                        match (a.name.as_str(), &mut a.value) {
                            ("subtype", Some(t)) => type_name(cat, path, t),
                            ("multirange_type_name", Some(t)) => t.name = names::to_create(cat, path, &t.name)?,
                            _ => {}
                        }
                    }
                }
                TypeDef::Composite(attrs) => attrs.iter_mut().for_each(|a| {
                    type_name(cat, path, &mut a.ty);
                    collate(cat, &mut a.collate);
                }),
                TypeDef::Domain { ty, constraints, .. } => {
                    type_name(cat, path, ty);
                    for c in constraints {
                        if let DomainConstraintKind::Default(e) | DomainConstraintKind::Check { expr: e, .. } = &mut c.kind {
                            Walk::new(&mut kept).expr(e);
                        }
                    }
                }
                _ => {}
            }
        }
        Statement::AlterType { name, action, .. } => {
            if let Some(s) = names::missing_schema(cat, &name.name) {
                return Err(names::no_schema(s));
            }
            type_name(cat, path, name);
            match action {
                AlterTypeAction::SetDefault(Some(e)) | AlterTypeAction::AddConstraint(DomainConstraint { kind: DomainConstraintKind::Check { expr: e, .. }, .. }) => Walk::new(&mut kept).expr(e),
                AlterTypeAction::Attributes(cmds) => {
                    for c in cmds {
                        if let AttrCmd::Add { attr, .. } | AttrCmd::Alter { attr, .. } = c {
                            type_name(cat, path, &mut attr.ty);
                            collate(cat, &mut attr.collate);
                        }
                    }
                }
                _ => {}
            }
        }
        Statement::DropType { names, if_exists, .. } => {
            for n in names {
                if let Some(s) = names::missing_schema(cat, &n.name).filter(|_| !*if_exists) {
                    return Err(names::no_schema(s));
                }
                type_name(cat, path, n);
            }
        }
        Statement::Prepare { types, .. } => types.iter_mut().for_each(|t| type_name(cat, path, t)),
        Statement::Comment { on, .. } => match on {
            CommentOn::Table(n) | CommentOn::Column(n, _) | CommentOn::Index(n) | CommentOn::Sequence(n) | CommentOn::View(n) | CommentOn::MatView(n) | CommentOn::ForeignTable(n) | CommentOn::Constraint(_, n) | CommentOn::Trigger(_, n) | CommentOn::Rule(_, n) | CommentOn::Policy(_, n) => existing(n, false)?,
            CommentOn::Function(_, f) => routine(cat, path, f, false)?,
            CommentOn::Operator(_) | CommentOn::OpObject { .. } | CommentOn::Statistics(_) | CommentOn::Publication(_) | CommentOn::Subscription(_) | CommentOn::TextSearch(..) => {}
            CommentOn::Cast(a, b) => [a, b].into_iter().for_each(|t| type_name(cat, path, t)),
            CommentOn::Type(t) | CommentOn::Domain(t) | CommentOn::DomainConstraint(_, t) => type_name(cat, path, t),
            CommentOn::Schema(_) | CommentOn::Role(_) | CommentOn::LargeObject(_) => {}
        },
        _ => {}
    }
    Ok(())
}

fn constraint(cat: &Catalog, path: &Path, tc: &mut TableConstraint) {
    if let Some(e) = &mut tc.check {
        Walk::new(&mut Finder { cat, path, transitions: &[], stored: true }).expr(e);
    }
    if let Some(f) = &mut tc.fk {
        f.ref_table = names::find(cat, path, &f.ref_table);
    }
}

/// The key of a function named without its arguments
fn function(cat: &Catalog, path: &Path, name: &str) -> String {
    match names::explicit(name) {
        Some(_) => names::own(path, name),
        None if path.plain() => name.to_string(),
        None => {
            let home = path.for_functions().find(|s| cat.functions.values().any(|f| names::bare(&f.name) == name && names::schema_of(&f.name) == *s));
            home.map_or_else(|| names::qualified(names::NOWHERE, name), |s| names::key(s, name))
        }
    }
}

/// A function of a command, with the types of its arguments
fn routine(cat: &Catalog, path: &Path, f: &mut FunctionRef, missing_ok: bool) -> PgResult<()> {
    if !missing_ok
        && let Some(s) = names::explicit(&f.name).and_then(|_| names::missing_schema(cat, &f.name))
    {
        return Err(names::no_schema(s));
    }
    f.args.iter_mut().flatten().for_each(|a| type_name(cat, path, &mut a.1));
    if f.args.is_some() && names::explicit(&f.name).is_none() && !path.plain() {
        // the first along the path that has these arguments
        let there = |s: &String| {
            let k = names::key(s, &f.name);
            let it = FunctionRef { name: k.clone(), args: f.args.clone() };
            crate::functions::lookup(cat, RoutineKind::Routine, &it, true).is_ok_and(|x| x.is_some()).then_some(k)
        };
        f.name = path.for_functions().find_map(there).unwrap_or_else(|| names::qualified(names::NOWHERE, &f.name));
        return Ok(());
    }
    f.name = function(cat, path, &f.name);
    Ok(())
}

/// A statement of the client, ready to run
pub fn ready(cat: &Catalog, info: &SessionInfo, s: &Statement) -> PgResult<Statement> {
    let mut s = s.clone();
    statement(cat, info, &mut s)?;
    Ok(s)
}

/// The types that were to be found
pub fn missing_type(name: &str) -> PgError {
    match names::explicit(name) {
        Some(s) if !names::schema_exists(s) && s != names::NOWHERE => names::no_schema(s),
        _ => PgError::new(code::UNDEFINED_OBJECT, format!("type \"{}\" does not exist", names::dotted(name))),
    }
}
