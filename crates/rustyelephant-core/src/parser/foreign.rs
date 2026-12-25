//! Foreign data wrappers, servers, user mappings and foreign tables
//! (gram.y)
//!
//! Portions Copyright (c) 1996-2026, PostgreSQL Global Development Group
//! Portions Copyright (c) 1994, Regents of the University of California

use super::*;
use crate::ast::{ForeignClause, ForeignCmd, ForeignStmt, GenericOption, OptionAction, RoleRef, RoleSpec};

impl Parser<'_> {
    /// generic_option_elem
    fn generic_option(&mut self, action: OptionAction) -> PgResult<GenericOption> {
        let name = self.label()?;
        Ok(GenericOption { action, name, value: self.sconst()? })
    }

    /// create_generic_options
    pub(super) fn generic_options(&mut self) -> PgResult<Vec<GenericOption>> {
        if !self.eat_kw("options") {
            return Ok(vec![]);
        }
        self.expect(&Token::LParen)?;
        let mut v = vec![self.generic_option(OptionAction::Unspecified)?];
        while self.eat(&Token::Comma) {
            v.push(self.generic_option(OptionAction::Unspecified)?);
        }
        self.expect(&Token::RParen)?;
        Ok(v)
    }

    /// alter_generic_options, behind OPTIONS
    pub(super) fn changed_options(&mut self) -> PgResult<Vec<GenericOption>> {
        self.expect(&Token::LParen)?;
        let mut v = Vec::new();
        loop {
            // (these words can be names of options)
            let named = !matches!(self.peek_at(1), Token::String(_));
            v.push(if named && self.eat_kw("set") {
                self.generic_option(OptionAction::Set)?
            } else if named && self.eat_kw("add") {
                self.generic_option(OptionAction::Add)?
            } else if named && self.eat_kw("drop") {
                GenericOption { action: OptionAction::Drop, name: self.label()?, value: String::new() }
            } else {
                self.generic_option(OptionAction::Unspecified)?
            });
            if !self.eat(&Token::Comma) {
                break;
            }
        }
        self.expect(&Token::RParen)?;
        Ok(v)
    }

    /// opt_fdw_options: which function, and its name (None: NO ...)
    fn fdw_options(&mut self) -> PgResult<Vec<(String, Option<String>, Loc)>> {
        let mut v = Vec::new();
        loop {
            let loc = self.loc();
            let no = self.is_kw("no") && ["handler", "validator", "connection"].iter().any(|w| self.is_kw_at(1, w));
            if no {
                self.next();
            }
            let Some(w) = ["handler", "validator", "connection"].into_iter().find(|w| self.is_kw(w)) else { return Ok(v) };
            self.next();
            v.push((w.to_string(), if no { None } else { Some(self.qualified_name()?) }, loc));
        }
    }

    /// auth_ident
    fn auth_ident(&mut self) -> PgResult<RoleSpec> {
        let loc = self.loc();
        if self.eat_kw("user") {
            return Ok(RoleSpec { role: RoleRef::Current, shown: "USER", loc });
        }
        self.role_spec()
    }

    fn if_not_exists(&mut self) -> PgResult<bool> {
        if !self.eat_kw("if") {
            return Ok(false);
        }
        self.expect_kw("not")?;
        self.expect_kw("exists")?;
        Ok(true)
    }

    fn if_exists(&mut self) -> PgResult<bool> {
        if !self.eat_kw("if") {
            return Ok(false);
        }
        self.expect_kw("exists")?;
        Ok(true)
    }

    /// FOR auth_ident SERVER name
    fn mapping(&mut self) -> PgResult<(RoleSpec, String)> {
        self.expect_kw("for")?;
        let user = self.auth_ident()?;
        self.expect_kw("server")?;
        Ok((user, self.ident()?))
    }

    fn data_wrapper(&mut self) -> bool {
        let is = self.is_kw("foreign") && self.is_kw_at(1, "data") && self.is_kw_at(2, "wrapper");
        if is {
            (0..3).for_each(|_| {
                self.next();
            });
        }
        is
    }

    fn user_mapping(&mut self) -> bool {
        let is = self.is_kw("user") && self.is_kw_at(1, "mapping");
        if is {
            self.next();
            self.next();
        }
        is
    }

    /// behind CREATE
    pub(super) fn create_foreign(&mut self) -> PgResult<Option<Statement>> {
        let cmd = if self.data_wrapper() {
            let name = self.ident()?;
            ForeignCmd::CreateWrapper { name, functions: self.fdw_options()?, options: self.generic_options()? }
        } else if self.eat_kw("server") {
            let if_not_exists = self.if_not_exists()?;
            let name = self.ident()?;
            let ty = if self.eat_kw("type") { Some(self.sconst()?) } else { None };
            let version = if self.eat_kw("version") && !self.eat_kw("null") { Some(self.sconst()?) } else { None };
            if !self.data_wrapper() {
                return Err(self.syntax_error());
            }
            ForeignCmd::CreateServer { name, if_not_exists, ty, version, wrapper: self.ident()?, options: self.generic_options()? }
        } else if self.user_mapping() {
            let if_not_exists = self.if_not_exists()?;
            let (user, server) = self.mapping()?;
            ForeignCmd::CreateMapping { user, server, if_not_exists, options: self.generic_options()? }
        } else {
            return Ok(None);
        };
        Ok(Some(Statement::Foreign(Box::new(ForeignStmt { cmd }))))
    }

    /// behind the columns of CREATE FOREIGN TABLE
    pub(super) fn foreign_clause(&mut self) -> PgResult<Box<ForeignClause>> {
        self.expect_kw("server")?;
        Ok(Box::new(ForeignClause { server: self.ident()?, options: self.generic_options()?, columns: std::mem::take(&mut self.column_options), stored: None }))
    }

    fn rename_or_owner(&mut self, wrapper: bool, name: &str) -> PgResult<Option<ForeignCmd>> {
        if self.eat_kw("rename") {
            self.expect_kw("to")?;
            return Ok(Some(ForeignCmd::Rename { wrapper, name: name.to_string(), to: self.ident()? }));
        }
        if self.is_kw("owner") {
            self.next();
            self.expect_kw("to")?;
            return Ok(Some(ForeignCmd::Owner { wrapper, name: name.to_string(), to: self.role_spec()? }));
        }
        Ok(None)
    }

    /// behind ALTER
    pub(super) fn alter_foreign(&mut self) -> PgResult<Option<Statement>> {
        let cmd = if self.data_wrapper() {
            let name = self.ident()?;
            match self.rename_or_owner(true, &name)? {
                Some(c) => c,
                None => {
                    let functions = self.fdw_options()?;
                    let options = if self.eat_kw("options") { self.changed_options()? } else { vec![] };
                    if functions.is_empty() && options.is_empty() {
                        return Err(self.syntax_error());
                    }
                    ForeignCmd::AlterWrapper { name, functions, options }
                }
            }
        } else if self.eat_kw("server") {
            let name = self.ident()?;
            match self.rename_or_owner(false, &name)? {
                Some(c) => c,
                None => {
                    let version = if self.eat_kw("version") { Some(if self.eat_kw("null") { None } else { Some(self.sconst()?) }) } else { None };
                    let options = if self.eat_kw("options") { self.changed_options()? } else { vec![] };
                    if version.is_none() && options.is_empty() {
                        return Err(self.syntax_error());
                    }
                    ForeignCmd::AlterServer { name, version, options }
                }
            }
        } else if self.user_mapping() {
            let (user, server) = self.mapping()?;
            self.expect_kw("options")?;
            ForeignCmd::AlterMapping { user, server, options: self.changed_options()? }
        } else {
            return Ok(None);
        };
        Ok(Some(Statement::Foreign(Box::new(ForeignStmt { cmd }))))
    }

    /// behind DROP
    pub(super) fn drop_foreign(&mut self) -> PgResult<Option<Statement>> {
        let wrapper = self.data_wrapper();
        let cmd = if wrapper || self.eat_kw("server") {
            let if_exists = self.if_exists()?;
            let mut names = vec![self.ident()?];
            while self.eat(&Token::Comma) {
                names.push(self.ident()?);
            }
            ForeignCmd::Drop { wrapper, names, if_exists, cascade: self.drop_behavior() }
        } else if self.user_mapping() {
            let if_exists = self.if_exists()?;
            let (user, server) = self.mapping()?;
            ForeignCmd::DropMapping { user, server, if_exists }
        } else {
            return Ok(None);
        };
        Ok(Some(Statement::Foreign(Box::new(ForeignStmt { cmd }))))
    }

    /// IMPORT FOREIGN SCHEMA
    pub(super) fn import_foreign(&mut self) -> PgResult<Statement> {
        self.next();
        self.expect_kw("foreign")?;
        self.expect_kw("schema")?;
        self.ident()?;
        let limit = self.eat_kw("limit");
        if limit {
            self.expect_kw("to")?;
        }
        if limit || self.eat_kw("except") {
            self.expect(&Token::LParen)?;
            self.relation_expr()?;
            while self.eat(&Token::Comma) {
                self.relation_expr()?;
            }
            self.expect(&Token::RParen)?;
        }
        self.expect_kw("from")?;
        self.expect_kw("server")?;
        let server = self.ident()?;
        self.expect_kw("into")?;
        let schema = self.ident()?;
        self.generic_options()?;
        Ok(Statement::Foreign(Box::new(ForeignStmt { cmd: ForeignCmd::Import { server, schema } })))
    }
}
