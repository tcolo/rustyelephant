//! CREATE RULE (gram.y RuleStmt, PostgreSQL 19.0): see rules.rs.
//!
//! Portions Copyright (c) 1996-2026, PostgreSQL Global Development Group
//! Portions Copyright (c) 1994, Regents of the University of California

use super::{Parser, Token};
use crate::ast::{CreateRuleStmt, RuleEvent, Statement};
use crate::error::PgResult;

impl Parser<'_> {
    /// After CREATE [OR REPLACE], which is at `start` of the text
    pub(super) fn create_rule(&mut self, or_replace: bool, start: usize) -> PgResult<Statement> {
        self.expect_kw("rule")?;
        let name = self.ident()?;
        self.expect_kw("as")?;
        self.expect_kw("on")?;
        let event = match self.peek() {
            Token::Word(w) if w == "select" => RuleEvent::Select,
            Token::Word(w) if w == "insert" => RuleEvent::Insert,
            Token::Word(w) if w == "update" => RuleEvent::Update,
            Token::Word(w) if w == "delete" => RuleEvent::Delete,
            _ => return Err(self.syntax_error()),
        };
        self.next();
        self.expect_kw("to")?;
        let table_loc = self.loc();
        let table = self.qualified_name()?;
        let qual = if self.eat_kw("where") { Some(self.expr()?) } else { None };
        self.expect_kw("do")?;
        let instead = self.eat_kw("instead");
        if !instead {
            self.eat_kw("also");
        }
        let mut actions = Vec::new();
        if self.eat_kw("nothing") {
        } else if self.eat(&Token::LParen) {
            loop {
                // (there may be empty ones)
                if !matches!(self.peek(), Token::Semicolon | Token::RParen) {
                    actions.push(self.rule_action()?);
                }
                if !self.eat(&Token::Semicolon) {
                    break;
                }
            }
            self.expect(&Token::RParen)?;
        } else {
            actions.push(self.rule_action()?);
        }
        let sql = self.sql[start..self.toks[self.i].pos].trim().to_string();
        Ok(Statement::CreateRule(Box::new(CreateRuleStmt { or_replace, name, event, table, table_loc, qual, instead, actions, sql })))
    }

    /// NotifyStmt
    pub(super) fn notify_stmt(&mut self) -> PgResult<Statement> {
        self.next();
        let channel = self.ident()?;
        let payload = if self.eat(&Token::Comma) { Some(self.sconst()?) } else { None };
        Ok(Statement::Notify { channel, payload })
    }

    /// RuleActionStmt
    fn rule_action(&mut self) -> PgResult<Statement> {
        let begins = match self.peek() {
            Token::Word(w) => match w.as_str() {
                "select" | "values" | "table" | "with" | "insert" | "update" | "delete" => true,
                "notify" => return self.notify_stmt(),
                _ => false,
            },
            Token::LParen => true,
            _ => false,
        };
        if !begins {
            return Err(self.syntax_error());
        }
        let at = self.i;
        match self.statement()? {
            Statement::Merge(_) => {
                self.i = at + self.toks[at..].iter().position(|t| matches!(&t.tok, Token::Word(w) if w == "merge")).unwrap_or(0);
                Err(self.syntax_error())
            }
            s => Ok(s),
        }
    }
}
