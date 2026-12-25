//! CREATE POLICY and ALTER POLICY (gram.y)
//!
//! Portions Copyright (c) 1996-2026, PostgreSQL Global Development Group
//! Portions Copyright (c) 1994, Regents of the University of California

use super::*;
use crate::policy::Clause;

impl Parser<'_> {
    /// '(' a_expr ')'
    fn policy_clause(&mut self) -> PgResult<Option<Clause>> {
        self.expect(&Token::LParen)?;
        let from = self.i;
        let expr = self.expr()?;
        let sql = self.sql[self.toks[from].pos..self.toks[self.i - 1].end].to_string();
        self.expect(&Token::RParen)?;
        Ok(Some(Clause { expr, sql, called: String::new() }))
    }

    /// RowSecurityOptionalExpr and RowSecurityOptionalWithCheck
    fn policy_clauses(&mut self) -> PgResult<(Option<Clause>, Option<Clause>)> {
        let using = if self.eat_kw("using") { self.policy_clause()? } else { None };
        let check = if self.eat_kw("with") {
            self.expect_kw("check")?;
            self.policy_clause()?
        } else {
            None
        };
        Ok((using, check))
    }

    pub(super) fn create_policy(&mut self) -> PgResult<Statement> {
        let name = self.ident()?;
        self.expect_kw("on")?;
        let table = self.qualified_name()?;
        let mut permissive = true;
        if self.eat_kw("as") {
            let loc = self.loc();
            // (an IDENT: no keyword)
            if matches!(self.peek(), Token::Word(w) if crate::pgcat::kwlist::KEYWORDS.iter().any(|k| k.0 == *w)) {
                return Err(self.syntax_error());
            }
            let word = self.ident()?;
            permissive = match word.as_str() {
                "permissive" => true,
                "restrictive" => false,
                _ => {
                    let e = PgError::new(code::SYNTAX_ERROR, format!("unrecognized row security option \"{word}\"")).with_hint("Only PERMISSIVE or RESTRICTIVE policies are supported currently.");
                    return Err(crate::analyze::errpos(e, loc.get()));
                }
            };
        }
        let mut command = crate::policy::ALL;
        if self.eat_kw("for") {
            command = if self.eat_kw("all") {
                crate::policy::ALL
            } else if self.eat_kw("select") {
                crate::policy::SELECT
            } else if self.eat_kw("insert") {
                crate::policy::INSERT
            } else if self.eat_kw("update") {
                crate::policy::UPDATE
            } else if self.eat_kw("delete") {
                crate::policy::DELETE
            } else {
                return Err(self.syntax_error());
            };
        }
        let roles = if self.eat_kw("to") { self.role_list()? } else { vec![] };
        let (using, check) = self.policy_clauses()?;
        Ok(Statement::Policy(Box::new(PolicyStmt { name, table, cmd: PolicyCmd::Create { permissive, command, roles, using, check } })))
    }

    pub(super) fn alter_policy(&mut self) -> PgResult<Statement> {
        let if_exists = self.is_kw("if") && self.is_kw_at(1, "exists");
        if if_exists {
            self.next();
            self.next();
        }
        let name = self.ident()?;
        self.expect_kw("on")?;
        let table = self.qualified_name()?;
        if self.eat_kw("rename") {
            self.expect_kw("to")?;
            return Ok(Statement::Policy(Box::new(PolicyStmt { name, table, cmd: PolicyCmd::Rename { to: self.ident()? } })));
        }
        if if_exists {
            return Err(self.syntax_error());
        }
        let roles = if self.eat_kw("to") { Some(self.role_list()?) } else { None };
        let (using, check) = self.policy_clauses()?;
        Ok(Statement::Policy(Box::new(PolicyStmt { name, table, cmd: PolicyCmd::Alter { roles, using, check } })))
    }
}
