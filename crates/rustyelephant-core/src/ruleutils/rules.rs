//! Printing of rules: make_ruledef(), get_insert_query_def(),
//! get_update_query_def(), get_delete_query_def() and
//! get_returning_clause() of ruleutils.c (PostgreSQL 19.0).
//!
//! Portions Copyright (c) 1996-2026, PostgreSQL Global Development Group
//! Portions Copyright (c) 1994, Regents of the University of California

use super::{Ctx, PRETTYFLAG_INDENT, PRETTYFLAG_SCHEMA, PRETTYINDENT_STD, pretty_flags};
use crate::ast::{ConflictAction, CreateRuleStmt, MatchKind, Sub};
use crate::names;
use crate::nodes::Node;
use crate::pgcat::quote_identifier;
use crate::viewdef::rules::{DChange, DCol, DKind, DPart, DSet, DSource};
use crate::viewdef::DQuery;

/// make_ruledef(). `vars`: the columns of OLD and NEW
pub fn ruledef(r: &CreateRuleStmt, table: &str, vars: Vec<(String, String)>, qual: Option<&Node>, actions: &[DQuery], subs: Vec<DQuery>, pretty: bool) -> String {
    let flags = pretty_flags(pretty);
    let mut c = Ctx {
        levels: vec![vars],
        used: vec![vec!["old".into(), "new".into()]],
        windows: vec![vec![]],
        flags,
        varprefix: true,
        subs: std::rc::Rc::new(subs),
        ..Default::default()
    };
    c.buf = format!("CREATE RULE {} AS", quote_identifier(&r.name));
    c.buf.push_str(if flags & PRETTYFLAG_INDENT != 0 { "\n    ON " } else { " ON " });
    c.buf.push_str(&format!("{} TO {}", r.event.name(), names::deparsed(table, flags & PRETTYFLAG_SCHEMA != 0)));
    if let Some(q) = qual {
        c.buf.push_str(if flags & PRETTYFLAG_INDENT != 0 { "\n   WHERE " } else { " WHERE " });
        c.indent = PRETTYINDENT_STD;
        // (the names in the first action's range table are taken)
        let taken = first_names(r);
        let own = c.used[0].len();
        c.used[0].extend(taken);
        c.rule_expr(q, false);
        c.used[0].truncate(own);
        c.indent = 0;
    }
    c.buf.push_str(if r.instead { " DO INSTEAD " } else { " DO " });
    let action = |c: &mut Ctx, a: &DQuery| match &a.notify {
        Some(n) => c.context_keyword(n, 0, 0, 1),
        None => c.query_def(a, true, None),
    };
    match actions {
        [] => c.buf.push_str("NOTHING;"),
        [a] => {
            action(&mut c, a);
            c.buf.push(';');
        }
        l => {
            c.buf.push('(');
            for a in l {
                action(&mut c, a);
                c.buf.push_str(if flags != 0 { ";\n" } else { "; " });
            }
            c.buf.push_str(");");
        }
    }
    c.buf
}

/// The names in the range table of the first action (getInsertSelectQuery())
fn first_names(r: &CreateRuleStmt) -> Vec<String> {
    use crate::ast::{FromItem, InsertSource, InsertStmt, Statement as S};
    let mut out: std::collections::HashSet<String> = Default::default();
    let mut of = |own: Option<(&String, &Option<String>)>, from: &[FromItem]| {
        out.extend(own.map(|(t, a)| a.clone().unwrap_or_else(|| names::bare(t).to_string())));
        from.iter().for_each(|f| crate::resolve::called(f, &mut out));
    };
    match r.actions.first() {
        Some(S::Select(q)) => of(None, &q.from),
        Some(S::Insert(InsertStmt { source: InsertSource::Select(q), .. })) => of(None, &q.from),
        Some(S::Insert(i)) => of(Some((&i.table, &i.alias)), &[]),
        Some(S::Update(u)) => of(Some((&u.table, &u.alias)), &u.from),
        Some(S::Delete(d)) => of(Some((&d.table, &d.alias)), &d.using),
        _ => {}
    }
    out.into_iter().collect()
}

impl Ctx {
    /// What a query that changes data is, after its WITH clause
    pub(super) fn change(&mut self, q: &DQuery, d: &DChange, names_visible: bool) {
        if self.pretty_indent() {
            self.indent += PRETTYINDENT_STD;
            self.buf.push(' ');
        }
        let verb = match &d.kind {
            DKind::Insert { .. } => "INSERT INTO",
            DKind::Update(_) => "UPDATE",
            DKind::Merge { .. } => "MERGE INTO",
            _ => "DELETE FROM",
        };
        self.buf.push_str(&format!("{verb} {}{}", if d.only { "ONLY " } else { "" }, names::deparsed(&d.table, true)));
        if let Some(a) = &d.alias {
            self.buf.push_str(&format!(" AS {}", quote_identifier(a)));
        }
        match &d.kind {
            DKind::Insert { columns, overriding, source, conflict } => {
                self.buf.push(' ');
                if !columns.is_empty() {
                    self.buf.push('(');
                    self.columns(columns);
                    self.buf.push_str(") ");
                }
                self.buf.push_str(match overriding {
                    Some(true) => "OVERRIDING SYSTEM VALUE ",
                    Some(false) => "OVERRIDING USER VALUE ",
                    None => "",
                });
                match source {
                    DSource::Default => self.buf.push_str("DEFAULT VALUES"),
                    DSource::Query(s) => self.query_def(s, false, None),
                    DSource::Rows(rows) => {
                        // get_values_def()
                        self.buf.push_str("VALUES ");
                        for (i, r) in rows.iter().enumerate() {
                            self.buf.push_str(if i > 0 { ", (" } else { "(" });
                            for (k, n) in r.iter().enumerate() {
                                self.buf.push_str(if k > 0 { "," } else { "" });
                                self.value(n.as_ref());
                            }
                            self.buf.push(')');
                        }
                    }
                    DSource::Row(row) => {
                        self.context_keyword("VALUES (", -PRETTYINDENT_STD, PRETTYINDENT_STD, 2);
                        for (i, n) in row.iter().enumerate() {
                            self.buf.push_str(if i > 0 { ", " } else { "" });
                            self.value(n.as_ref());
                        }
                        self.buf.push(')');
                    }
                }
                if let Some(c) = conflict {
                    self.buf.push_str(" ON CONFLICT");
                    if !c.elems.is_empty() {
                        self.buf.push('(');
                        let saved = std::mem::take(&mut self.varprefix);
                        for (i, (n, collation, opclass)) in c.elems.iter().enumerate() {
                            self.buf.push_str(if i > 0 { ", " } else { "" });
                            // InferenceElem
                            let parens = !matches!(n, Node::Var { .. }) && !super::looks_like_function(n);
                            self.buf.push_str(if parens { "(" } else { "" });
                            self.rule_expr(n, false);
                            self.buf.push_str(if parens { ")" } else { "" });
                            if let Some(c) = collation {
                                self.buf.push_str(&format!(" COLLATE {}", quote_identifier(names::bare(c))));
                            }
                            if let Some(c) = opclass {
                                self.buf.push_str(&format!(" {}", quote_identifier(names::bare(c))));
                            }
                        }
                        self.varprefix = saved;
                        self.buf.push(')');
                        if let Some(w) = &c.arbiter_where {
                            let saved = std::mem::take(&mut self.varprefix);
                            self.context_keyword(" WHERE ", -PRETTYINDENT_STD, PRETTYINDENT_STD, 1);
                            self.rule_expr(w, false);
                            self.varprefix = saved;
                        }
                    } else if let Some(n) = &c.constraint {
                        self.buf.push_str(&format!(" ON CONSTRAINT {}", quote_identifier(n)));
                    }
                    match c.action {
                        ConflictAction::Nothing => self.buf.push_str(" DO NOTHING"),
                        ConflictAction::Update => {
                            self.buf.push_str(" DO UPDATE SET ");
                            self.set_list(&c.set);
                        }
                        ConflictAction::Select => {
                            self.buf.push_str(" DO SELECT");
                            if let Some(l) = c.lock {
                                self.buf.push_str(&format!(" {}", l.name()));
                            }
                        }
                    }
                    self.where_clause(c.quals.as_ref());
                }
            }
            DKind::Update(set) => {
                self.buf.push_str(" SET ");
                self.set_list(set);
                self.from_clause(&q.from, " FROM ");
                self.where_clause(q.quals.as_ref());
            }
            DKind::Merge { on, when } => {
                self.from_clause(&q.from, " USING ");
                self.context_keyword(" ON ", -PRETTYINDENT_STD, PRETTYINDENT_STD, 2);
                self.rule_expr(on, false);
                let by_source = when.iter().any(|w| w.kind == MatchKind::NotMatchedBySource);
                for w in when {
                    self.context_keyword(" WHEN ", -PRETTYINDENT_STD, PRETTYINDENT_STD, 2);
                    self.buf.push_str(match w.kind {
                        MatchKind::Matched => "MATCHED",
                        MatchKind::NotMatchedBySource => "NOT MATCHED BY SOURCE",
                        MatchKind::NotMatchedByTarget if by_source => "NOT MATCHED BY TARGET",
                        MatchKind::NotMatchedByTarget => "NOT MATCHED",
                    });
                    if let Some(c) = &w.quals {
                        self.context_keyword(" AND ", -PRETTYINDENT_STD, PRETTYINDENT_STD, 3);
                        self.rule_expr(c, false);
                    }
                    self.context_keyword(" THEN ", -PRETTYINDENT_STD, PRETTYINDENT_STD, 3);
                    match &w.action {
                        DKind::Insert { columns, overriding, source, .. } => {
                            self.buf.push_str("INSERT");
                            if !columns.is_empty() {
                                self.buf.push_str(" (");
                                self.columns(columns);
                                self.buf.push(')');
                            }
                            self.buf.push_str(match overriding {
                                Some(true) => " OVERRIDING SYSTEM VALUE",
                                Some(false) => " OVERRIDING USER VALUE",
                                None => "",
                            });
                            match source {
                                DSource::Row(row) => {
                                    self.context_keyword(" VALUES (", -PRETTYINDENT_STD, PRETTYINDENT_STD, 4);
                                    for (i, n) in row.iter().enumerate() {
                                        self.buf.push_str(if i > 0 { ", " } else { "" });
                                        self.value(n.as_ref());
                                    }
                                    self.buf.push(')');
                                }
                                _ => self.buf.push_str(" DEFAULT VALUES"),
                            }
                        }
                        DKind::Update(set) => {
                            self.buf.push_str("UPDATE SET ");
                            self.set_list(set);
                        }
                        DKind::Delete => self.buf.push_str("DELETE"),
                        _ => self.buf.push_str("DO NOTHING"),
                    }
                }
            }
            _ => {
                self.from_clause(&q.from, " USING ");
                self.where_clause(q.quals.as_ref());
            }
        }
        // get_returning_clause()
        if !q.targets.is_empty() {
            self.context_keyword(" RETURNING", -PRETTYINDENT_STD, PRETTYINDENT_STD, 1);
            let l: Vec<String> = d.aliases.iter().map(|(new, a)| format!("{} AS {}", if *new { "NEW" } else { "OLD" }, quote_identifier(a))).collect();
            if !l.is_empty() {
                self.buf.push_str(&format!(" WITH ({})", l.join(", ")));
            }
            self.target_list(&q.targets, names_visible, None);
        }
    }

    /// printSubscripts()
    pub(super) fn subscripts(&mut self, subs: &[Sub<Node>]) {
        for s in subs {
            self.buf.push('[');
            if let Some(e) = &s.lower {
                self.rule_expr(e, false);
            }
            if s.slice {
                self.buf.push(':');
            }
            if let Some(e) = &s.upper {
                self.rule_expr(e, false);
            }
            self.buf.push(']');
        }
    }

    fn columns(&mut self, l: &[DCol]) {
        for (i, c) in l.iter().enumerate() {
            self.buf.push_str(if i > 0 { ", " } else { "" });
            self.buf.push_str(&quote_identifier(&c.name));
            for p in &c.path {
                match p {
                    DPart::Sub(s) => self.subscripts(std::slice::from_ref(s)),
                    DPart::Field(f) => self.buf.push_str(&format!(".{}", quote_identifier(f))),
                }
            }
        }
    }

    fn where_clause(&mut self, w: Option<&Node>) {
        if let Some(w) = w {
            self.context_keyword(" WHERE ", -PRETTYINDENT_STD, PRETTYINDENT_STD, 1);
            self.rule_expr(w, false);
        }
    }

    fn value(&mut self, n: Option<&Node>) {
        match n {
            Some(n) => self.rule_expr(n, false),
            None => self.buf.push_str("DEFAULT"),
        }
    }

    /// get_update_query_targetlist_def()
    fn set_list(&mut self, set: &[DSet]) {
        for (i, s) in set.iter().enumerate() {
            self.buf.push_str(if i > 0 { ", " } else { "" });
            match &s.query {
                Some(q) => {
                    self.buf.push('(');
                    self.columns(&s.columns);
                    self.buf.push_str(") = (");
                    self.query_def(q, false, None);
                    self.buf.push(')');
                }
                None => {
                    self.columns(&s.columns);
                    self.buf.push_str(" = ");
                    self.value(s.value.as_ref());
                }
            }
        }
    }
}
