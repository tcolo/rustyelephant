//! gram.y: CreateRoleStmt, AlterRoleStmt, DropRoleStmt, GrantRoleStmt,
//! GrantStmt, AlterDefaultPrivilegesStmt, ReassignOwnedStmt, DropOwnedStmt
//! and RoleSpec (a part of the parser)
//!
//! Portions Copyright (c) 1996-2026, PostgreSQL Global Development Group
//! Portions Copyright (c) 1994, Regents of the University of California

use super::*;
use crate::acl::Kind;

impl Parser<'_> {
    /// RoleSpec
    pub(super) fn role_spec(&mut self) -> PgResult<RoleSpec> {
        let loc = self.loc();
        let special = match self.peek() {
            Token::Word(w) => match w.as_str() {
                "current_role" => Some((RoleRef::Current, "CURRENT_ROLE")),
                "current_user" => Some((RoleRef::Current, "CURRENT_USER")),
                "session_user" => Some((RoleRef::Session, "SESSION_USER")),
                _ => None,
            },
            _ => None,
        };
        if let Some((r, shown)) = special {
            self.next();
            return Ok(RoleSpec { role: r, shown, loc });
        }
        let name = self.non_reserved_word()?;
        Ok(match name.as_str() {
            "public" => RoleSpec { role: RoleRef::Public, shown: "public", loc },
            "none" => return Err(crate::analyze::errpos(PgError::new(code::RESERVED_NAME, "role name \"none\" is reserved"), loc.get())),
            _ => RoleSpec { role: RoleRef::Name(name), shown: "", loc },
        })
    }

    /// NonReservedWord
    fn non_reserved_word(&mut self) -> PgResult<String> {
        match self.peek() {
            Token::Word(w) if is_reserved_keyword(w) && w != "authorization" => Err(self.syntax_error()),
            _ => self.label(),
        }
    }

    /// RoleId: a role that cannot be PUBLIC and so on
    pub(super) fn role_id(&mut self) -> PgResult<String> {
        let r = self.role_spec()?;
        let e = |m: String| Err(crate::analyze::errpos(PgError::new(code::RESERVED_NAME, m), r.loc.get()));
        match r.role {
            RoleRef::Name(n) => Ok(n),
            RoleRef::Public => e("role name \"public\" is reserved".into()),
            _ => e(format!("{} cannot be used as a role name here", r.shown)),
        }
    }

    pub(super) fn role_list(&mut self) -> PgResult<Vec<RoleSpec>> {
        let mut v = vec![self.role_spec()?];
        while self.eat(&Token::Comma) {
            v.push(self.role_spec()?);
        }
        Ok(v)
    }

    fn name_list(&mut self) -> PgResult<Vec<String>> {
        let mut v = vec![self.ident()?];
        while self.eat(&Token::Comma) {
            v.push(self.ident()?);
        }
        Ok(v)
    }

    /// [CASCADE | RESTRICT]
    fn behavior(&mut self) -> bool {
        let cascade = self.eat_kw("cascade");
        if !cascade {
            self.eat_kw("restrict");
        }
        cascade
    }

    fn signed(&mut self) -> PgResult<i64> {
        let minus = self.eat_op("-");
        if !minus {
            self.eat_op("+");
        }
        match self.peek().clone() {
            Token::Integer(n) => {
                let v: i64 = n.parse().map_err(|_| self.syntax_error())?;
                if v > i32::MAX as i64 {
                    return Err(self.syntax_error());
                }
                self.next();
                Ok(if minus { -v } else { v })
            }
            _ => Err(self.syntax_error()),
        }
    }

    /// CreateOptRoleElem, AlterOptRoleElem
    fn role_option(&mut self, create: bool) -> PgResult<Option<(RoleOption, Loc)>> {
        let loc = self.loc();
        let w = match self.peek() {
            Token::Word(w) => w.clone(),
            // (a quoted one is an identifier as well)
            Token::QuotedIdent(w) => w.clone(),
            _ => return Ok(None),
        };
        let flag = |a, on| RoleOption::Flag(a, on);
        use RoleFlag as F;
        let o = match w.as_str() {
            "password" => {
                self.next();
                if self.eat_kw("null") { RoleOption::Password(None) } else { RoleOption::Password(Some(self.sconst()?)) }
            }
            "encrypted" => {
                self.next();
                self.expect_kw("password")?;
                RoleOption::Password(Some(self.sconst()?))
            }
            "unencrypted" => {
                self.next();
                self.expect_kw("password")?;
                self.sconst()?;
                return Err(crate::analyze::errpos(
                    PgError::new(code::FEATURE_NOT_SUPPORTED, "UNENCRYPTED PASSWORD is no longer supported").with_hint("Remove UNENCRYPTED to store the password in encrypted form instead."),
                    loc.get(),
                ));
            }
            "inherit" => {
                self.next();
                flag(F::Inherit, true)
            }
            "connection" => {
                self.next();
                self.expect_kw("limit")?;
                RoleOption::Limit(self.signed()?)
            }
            "valid" => {
                self.next();
                self.expect_kw("until")?;
                RoleOption::ValidUntil(self.sconst()?)
            }
            // the word that ALTER ROLE has too, for compatibility
            "user" => {
                self.next();
                RoleOption::Members(self.role_list()?)
            }
            "sysid" if create => {
                self.next();
                self.signed()?;
                RoleOption::Sysid
            }
            "admin" if create => {
                self.next();
                RoleOption::Admins(self.role_list()?)
            }
            "role" if create => {
                self.next();
                RoleOption::Members(self.role_list()?)
            }
            "in" if create => {
                self.next();
                if !self.eat_kw("role") {
                    self.expect_kw("group")?;
                }
                RoleOption::InRoles(self.role_list()?)
            }
            w => {
                let known = [("superuser", F::Superuser), ("createrole", F::CreateRole), ("createdb", F::CreateDb), ("login", F::Login), ("replication", F::Replication), ("bypassrls", F::BypassRls)];
                let hit = known.iter().find_map(|(n, f)| if *n == w { Some((*f, true)) } else if w.strip_prefix("no") == Some(n) { Some((*f, false)) } else { None });
                let hit = hit.or((w == "noinherit").then_some((F::Inherit, false)));
                let Some((f, on)) = hit else {
                    if matches!(self.peek(), Token::Word(w) if is_reserved_keyword(w)) {
                        return Ok(None);
                    }
                    return Err(crate::analyze::errpos(PgError::new(code::SYNTAX_ERROR, format!("unrecognized role option \"{w}\"")), loc.get()));
                };
                self.next();
                flag(f, on)
            }
        };
        Ok(Some((o, loc)))
    }

    fn role_options(&mut self, create: bool) -> PgResult<Vec<(RoleOption, Loc)>> {
        self.eat_kw("with");
        let mut v = Vec::new();
        while !matches!(self.peek(), Token::Eof | Token::Semicolon) {
            match self.role_option(create)? {
                Some(o) => v.push(o),
                None => return Err(self.syntax_error()),
            }
        }
        Ok(v)
    }

    /// After CREATE: ROLE, USER or GROUP
    pub(super) fn create_role(&mut self) -> PgResult<Option<Statement>> {
        let user = self.is_kw("user");
        if !user && !self.is_kw("role") && !self.is_kw("group") || self.is_kw_at(1, "mapping") {
            return Ok(None);
        }
        self.next();
        let name = self.role_id()?;
        let options = self.role_options(true)?;
        Ok(Some(Statement::CreateRole { user, name, options }))
    }

    /// After DROP
    pub(super) fn drop_role(&mut self) -> PgResult<Option<Statement>> {
        if self.is_kw("owned") {
            self.next();
            self.expect_kw("by")?;
            let roles = self.role_list()?;
            return Ok(Some(Statement::DropOwned { roles, cascade: self.behavior() }));
        }
        if !["role", "user", "group"].iter().any(|w| self.is_kw(w)) || self.is_kw_at(1, "mapping") {
            return Ok(None);
        }
        self.next();
        let if_exists = self.is_kw("if") && self.is_kw_at(1, "exists");
        if if_exists {
            self.next();
            self.next();
        }
        Ok(Some(Statement::DropRole { roles: self.role_list()?, if_exists }))
    }

    /// SetResetClause
    fn set_reset(&mut self) -> PgResult<Option<RoleSetting>> {
        if self.eat_kw("reset") {
            if self.eat_kw("all") {
                return Ok(Some(RoleSetting::ResetAll));
            }
            let mut name = self.label()?;
            while self.eat(&Token::Dot) {
                name = format!("{name}.{}", self.label()?);
            }
            return Ok(Some(RoleSetting::Reset(name)));
        }
        if !self.eat_kw("set") {
            return Ok(None);
        }
        Ok(Some(match self.set_rest()? {
            Statement::Set { name, value } if value == "default" => RoleSetting::Reset(name),
            Statement::Set { name, value } => RoleSetting::Set(name, value),
            _ => return Err(self.syntax_error()),
        }))
    }

    /// After ALTER: ROLE, USER, GROUP, DATABASE, DEFAULT PRIVILEGES
    pub(super) fn alter_role(&mut self) -> PgResult<Option<Statement>> {
        if self.is_kw("default") && self.is_kw_at(1, "privileges") {
            self.next();
            self.next();
            return self.default_privileges().map(Some);
        }
        if self.is_kw("large") && self.is_kw_at(1, "object") {
            self.next();
            self.next();
            let oid = self.large_object()?;
            self.expect_kw("owner")?;
            self.expect_kw("to")?;
            return Ok(Some(Statement::AlterLargeObject { oid, owner: self.role_spec()? }));
        }
        if self.is_kw("database") {
            self.next();
            let database = self.ident()?;
            if self.eat_kw("owner") {
                self.expect_kw("to")?;
                return Ok(Some(Statement::AlterDatabaseOwner { database, owner: self.role_spec()? }));
            }
            return match self.set_reset()? {
                Some(setting) => Ok(Some(Statement::AlterRoleSet { role: None, database: Some(database), setting })),
                None => Err(PgError::new(code::FEATURE_NOT_SUPPORTED, "this form of ALTER DATABASE is not implemented yet")),
            };
        }
        let group = self.is_kw("group");
        if !group && !self.is_kw("role") && !self.is_kw("user") || self.is_kw_at(1, "mapping") {
            return Ok(None);
        }
        self.next();
        // ALTER ROLE ALL ...
        if !group && self.eat_kw("all") {
            let database = self.in_database()?;
            return match self.set_reset()? {
                Some(setting) => Ok(Some(Statement::AlterRoleSet { role: None, database, setting })),
                None => Err(self.syntax_error()),
            };
        }
        let start = self.i;
        let role = self.role_spec()?;
        if self.eat_kw("rename") {
            self.expect_kw("to")?;
            let end = self.i;
            self.i = start;
            let from = self.role_id()?;
            self.i = end;
            return Ok(Some(Statement::RenameRole { from, to: self.role_id()? }));
        }
        if group {
            let add = self.eat_kw("add");
            if !add {
                self.expect_kw("drop")?;
            }
            let loc = self.loc();
            self.expect_kw("user")?;
            let members = self.role_list()?;
            return Ok(Some(Statement::AlterRole { role, options: vec![(RoleOption::Members(members), loc)], add: Some(add) }));
        }
        let database = self.in_database()?;
        if let Some(setting) = self.set_reset()? {
            return Ok(Some(Statement::AlterRoleSet { role: Some(role), database, setting }));
        }
        if database.is_some() {
            return Err(self.syntax_error());
        }
        Ok(Some(Statement::AlterRole { role, options: self.role_options(false)?, add: None }))
    }

    fn in_database(&mut self) -> PgResult<Option<String>> {
        if !self.is_kw("in") {
            return Ok(None);
        }
        self.next();
        self.expect_kw("database")?;
        Ok(Some(self.ident()?))
    }

    /// REASSIGN OWNED BY roles TO role
    pub(super) fn reassign_owned(&mut self) -> PgResult<Statement> {
        self.expect_kw("reassign")?;
        self.expect_kw("owned")?;
        self.expect_kw("by")?;
        let roles = self.role_list()?;
        self.expect_kw("to")?;
        Ok(Statement::ReassignOwned { roles, to: self.role_spec()? })
    }

    /// privileges. None: ALL
    fn privilege_list(&mut self) -> PgResult<Option<Vec<AccessPriv>>> {
        let columns = |p: &mut Self| -> PgResult<Vec<String>> {
            if !p.eat(&Token::LParen) {
                return Ok(vec![]);
            }
            let v = p.name_list()?;
            p.expect(&Token::RParen)?;
            Ok(v)
        };
        if self.eat_kw("all") {
            self.eat_kw("privileges");
            let c = columns(self)?;
            return Ok(if c.is_empty() { None } else { Some(vec![AccessPriv { name: None, columns: c }]) });
        }
        let mut v = Vec::new();
        loop {
            let name = if self.is_kw("alter") && self.is_kw_at(1, "system") {
                self.next();
                self.next();
                v.push(AccessPriv { name: Some("alter system".into()), columns: vec![] });
                if self.eat(&Token::Comma) {
                    continue;
                }
                break;
            } else if ["select", "references", "create"].iter().any(|w| self.is_kw(w)) {
                self.label()?
            } else {
                self.ident()?
            };
            v.push(AccessPriv { name: Some(name), columns: columns(self)? });
            if !self.eat(&Token::Comma) {
                break;
            }
        }
        Ok(Some(v))
    }

    /// GRANT and REVOKE
    pub(super) fn grant(&mut self) -> PgResult<Statement> {
        let grant = self.is_kw("grant");
        self.next();
        // REVOKE GRANT OPTION FOR ..., REVOKE ADMIN OPTION FOR ...
        let mut option = None;
        if !grant && self.is_kw_at(1, "option") && self.is_kw_at(2, "for") {
            let loc = self.loc();
            option = Some((self.label()?, loc));
            self.next();
            self.next();
        }
        let privileges = self.privilege_list()?;
        let to = if grant { "to" } else { "from" };
        let by = |p: &mut Self| -> PgResult<Option<RoleSpec>> {
            if p.is_kw("granted") && p.is_kw_at(1, "by") {
                p.next();
                p.next();
                return Ok(Some(p.role_spec()?));
            }
            Ok(None)
        };
        if self.is_kw(to) && let Some(roles) = &privileges {
            // GrantRoleStmt
            let roles = roles.clone();
            self.next();
            let grantees = self.role_list()?;
            let mut options = Vec::new();
            if let Some((o, loc)) = option {
                options.push((o, "false".to_string(), loc));
            }
            if grant && self.eat_kw("with") {
                loop {
                    let loc = self.loc();
                    let name = self.label()?;
                    let value = if self.eat_kw("option") {
                        "true".into()
                    } else {
                        match self.peek().clone() {
                            Token::Word(w) if matches!(w.as_str(), "true" | "false") => {
                                self.next();
                                w
                            }
                            _ => return Err(self.syntax_error()),
                        }
                    };
                    options.push((name, value, loc));
                    if !self.eat(&Token::Comma) {
                        break;
                    }
                }
            }
            let grantor = by(self)?;
            let cascade = !grant && self.behavior();
            return Ok(Statement::GrantRole { grant, roles, grantees, options, grantor, cascade });
        }
        if option.as_ref().is_some_and(|o| o.0 != "grant") {
            return Err(self.syntax_error());
        }
        self.expect_kw("on")?;
        let (kind, target) = self.privilege_target()?;
        self.expect_kw(to)?;
        let grantees = self.grantee_list()?;
        let mut g = GrantStmt { grant, privileges, kind, target, grantees, grant_option: option.is_some(), grantor: None, cascade: false };
        if grant && self.eat_kw("with") {
            self.expect_kw("grant")?;
            self.expect_kw("option")?;
            g.grant_option = true;
        }
        g.grantor = by(self)?;
        g.cascade = !grant && self.behavior();
        Ok(Statement::Grant(g))
    }

    /// grantee_list: [GROUP] RoleSpec, ...
    fn grantee_list(&mut self) -> PgResult<Vec<RoleSpec>> {
        let mut v = Vec::new();
        loop {
            self.eat_kw("group");
            v.push(self.role_spec()?);
            if !self.eat(&Token::Comma) {
                return Ok(v);
            }
        }
    }

    fn relation_list(&mut self) -> PgResult<GrantTarget> {
        let mut v = Vec::new();
        loop {
            v.push((self.qualified_name()?, self.loc()));
            if !self.eat(&Token::Comma) {
                return Ok(GrantTarget::Relations(v));
            }
        }
    }

    /// privilege_target
    fn privilege_target(&mut self) -> PgResult<(Kind, GrantTarget)> {
        if self.is_kw("all") {
            self.next();
            let kind = match self.peek() {
                Token::Word(w) => match w.as_str() {
                    "tables" => Kind::Table,
                    "sequences" => Kind::Sequence,
                    "functions" => Kind::Function,
                    "procedures" => Kind::Procedure,
                    "routines" => Kind::Routine,
                    _ => return Err(self.syntax_error()),
                },
                _ => return Err(self.syntax_error()),
            };
            self.next();
            self.expect_kw("in")?;
            self.expect_kw("schema")?;
            return Ok((kind, GrantTarget::AllIn(self.name_list()?)));
        }
        // (these words can be names of tables)
        let word = match (self.peek(), self.peek_at(1)) {
            (Token::Word(w), Token::Word(_) | Token::QuotedIdent(_) | Token::Integer(_)) if !self.is_kw_at(1, "to") && !self.is_kw_at(1, "from") => w.clone(),
            _ => return Ok((Kind::Table, self.relation_list()?)),
        };
        let kind = match word.as_str() {
            "table" => {
                self.next();
                return Ok((Kind::Table, self.relation_list()?));
            }
            "sequence" => {
                self.next();
                return Ok((Kind::Sequence, self.relation_list()?));
            }
            "function" | "procedure" | "routine" => {
                self.next();
                let mut v = vec![self.function_with_argtypes(crate::ast::RoutineKind::Function)?];
                while self.eat(&Token::Comma) {
                    v.push(self.function_with_argtypes(crate::ast::RoutineKind::Function)?);
                }
                let kind = match word.as_str() {
                    "function" => Kind::Function,
                    "procedure" => Kind::Procedure,
                    _ => Kind::Routine,
                };
                return Ok((kind, GrantTarget::Functions(v)));
            }
            "type" | "domain" => {
                self.next();
                let mut v = vec![self.any_type_name()?];
                while self.eat(&Token::Comma) {
                    v.push(self.any_type_name()?);
                }
                return Ok((if word == "type" { Kind::Type } else { Kind::Domain }, GrantTarget::Types(v)));
            }
            "database" => Kind::Database,
            "schema" => Kind::Schema,
            "language" => Kind::Language,
            "tablespace" => Kind::Tablespace,
            "parameter" => {
                self.next();
                let mut v = Vec::new();
                loop {
                    let mut name = self.label()?;
                    while self.eat(&Token::Dot) {
                        name = format!("{name}.{}", self.label()?);
                    }
                    v.push(name);
                    if !self.eat(&Token::Comma) {
                        return Ok((Kind::Parameter, GrantTarget::Names(v)));
                    }
                }
            }
            "foreign" if self.is_kw_at(1, "server") => {
                self.next();
                Kind::ForeignServer
            }
            "foreign" if self.is_kw_at(1, "data") && self.is_kw_at(2, "wrapper") => {
                self.next();
                self.next();
                Kind::ForeignDataWrapper
            }
            "large" if self.is_kw_at(1, "object") => {
                self.next();
                self.next();
                // NumericOnly_list
                let mut l = vec![self.numeric_only()?];
                while self.eat(&Token::Comma) {
                    l.push(self.numeric_only()?);
                }
                return Ok((Kind::LargeObject, GrantTarget::Names(l)));
            }
            _ => return Ok((Kind::Table, self.relation_list()?)),
        };
        self.next();
        Ok((kind, GrantTarget::Names(self.name_list()?)))
    }

    /// The number of a large object (oidparse())
    pub(super) fn large_object(&mut self) -> PgResult<u32> {
        let n = self.numeric_only()?;
        crate::adt::basic::oidin(&n)
    }

    /// AlterDefaultPrivilegesStmt, behind these words
    fn default_privileges(&mut self) -> PgResult<Statement> {
        let (mut roles, mut schemas): (Option<Vec<RoleSpec>>, Option<Vec<String>>) = (None, None);
        loop {
            let loc = self.loc();
            let conflict = || crate::analyze::errpos(PgError::new(code::SYNTAX_ERROR, "conflicting or redundant options"), loc.get());
            if self.eat_kw("for") {
                if !self.eat_kw("role") {
                    self.expect_kw("user")?;
                }
                if roles.is_some() {
                    return Err(conflict());
                }
                roles = Some(self.role_list()?);
            } else if self.is_kw("in") {
                self.next();
                self.expect_kw("schema")?;
                if schemas.is_some() {
                    return Err(conflict());
                }
                schemas = Some(self.name_list()?);
            } else {
                break;
            }
        }
        let grant = self.is_kw("grant");
        if !grant && !self.is_kw("revoke") {
            return Err(self.syntax_error());
        }
        self.next();
        let mut option = false;
        if !grant && self.is_kw("grant") {
            self.next();
            self.expect_kw("option")?;
            self.expect_kw("for")?;
            option = true;
        }
        let privileges = self.privilege_list()?;
        self.expect_kw("on")?;
        let kind = match self.peek() {
            Token::Word(w) => match w.as_str() {
                "tables" => Kind::Table,
                "functions" | "routines" => Kind::Function,
                "sequences" => Kind::Sequence,
                "types" => Kind::Type,
                "schemas" => Kind::Schema,
                "large" => Kind::LargeObject,
                _ => return Err(self.syntax_error()),
            },
            _ => return Err(self.syntax_error()),
        };
        self.next();
        if kind == Kind::LargeObject {
            self.expect_kw("objects")?;
        }
        self.expect_kw(if grant { "to" } else { "from" })?;
        let grantees = self.grantee_list()?;
        if grant && self.eat_kw("with") {
            self.expect_kw("grant")?;
            self.expect_kw("option")?;
            option = true;
        }
        let cascade = !grant && self.behavior();
        let action = GrantStmt { grant, privileges, kind, target: GrantTarget::Names(vec![]), grantees, grant_option: option, grantor: None, cascade };
        Ok(Statement::DefaultPrivileges { roles: roles.unwrap_or_default(), schemas: schemas.unwrap_or_default(), action })
    }
}
