//! CREATE, ALTER and DROP SUBSCRIPTION (gram.y)
//!
//! Portions Copyright (c) 1996-2026, PostgreSQL Global Development Group
//! Portions Copyright (c) 1994, Regents of the University of California

use super::*;
use crate::ast::{SubSource, SubscriptionCmd, SubscriptionStmt};

impl Parser<'_> {
    fn publication_names(&mut self) -> PgResult<Vec<String>> {
        let mut v = vec![self.ident()?];
        while self.eat(&Token::Comma) {
            v.push(self.ident()?);
        }
        Ok(v)
    }

    fn sub_source(&mut self) -> PgResult<SubSource> {
        if self.eat_kw("connection") {
            return Ok(SubSource::Connection(self.sconst()?));
        }
        self.expect_kw("server")?;
        Ok(SubSource::Server(self.ident()?))
    }

    /// behind CREATE SUBSCRIPTION
    pub(super) fn create_subscription(&mut self) -> PgResult<Statement> {
        let name = self.ident()?;
        let source = self.sub_source()?;
        self.expect_kw("publication")?;
        let publications = self.publication_names()?;
        let options = self.with_definition()?;
        Ok(Statement::Subscription(Box::new(SubscriptionStmt { name, cmd: SubscriptionCmd::Create { source, publications, options } })))
    }

    /// behind ALTER SUBSCRIPTION
    pub(super) fn alter_subscription(&mut self) -> PgResult<Statement> {
        let name = self.ident()?;
        let change = |p: &mut Self, add: Option<bool>| {
            p.next();
            let publications = p.publication_names()?;
            Ok(SubscriptionCmd::Publications { add, publications, options: p.with_definition()? })
        };
        let cmd = if self.eat_kw("rename") {
            self.expect_kw("to")?;
            SubscriptionCmd::Rename(self.ident()?)
        } else if self.eat_kw("owner") {
            self.expect_kw("to")?;
            SubscriptionCmd::Owner(self.role_spec()?)
        } else if self.eat_kw("enable") {
            SubscriptionCmd::Enable(true)
        } else if self.eat_kw("disable") {
            SubscriptionCmd::Enable(false)
        } else if self.eat_kw("skip") {
            SubscriptionCmd::Skip(self.placed_definition()?)
        } else if self.eat_kw("refresh") {
            if self.eat_kw("sequences") {
                SubscriptionCmd::RefreshSequences
            } else {
                self.expect_kw("publication")?;
                SubscriptionCmd::Refresh(self.with_definition()?)
            }
        } else if self.is_kw("connection") || self.is_kw("server") {
            SubscriptionCmd::Source(self.sub_source()?)
        } else {
            let add = if self.eat_kw("add") {
                Some(true)
            } else if self.eat_kw("drop") {
                Some(false)
            } else {
                self.expect_kw("set")?;
                None
            };
            if self.is_kw("publication") {
                change(self, add)?
            } else if add.is_none() {
                SubscriptionCmd::Options(self.placed_definition()?)
            } else {
                return Err(self.syntax_error());
            }
        };
        Ok(Statement::Subscription(Box::new(SubscriptionStmt { name, cmd })))
    }

    /// behind DROP SUBSCRIPTION
    pub(super) fn drop_subscription(&mut self) -> PgResult<Statement> {
        let if_exists = self.eat_kw("if");
        if if_exists {
            self.expect_kw("exists")?;
        }
        let name = self.ident()?;
        self.drop_behavior();
        Ok(Statement::Subscription(Box::new(SubscriptionStmt { name, cmd: SubscriptionCmd::Drop { if_exists } })))
    }
}
