//! CREATE, ALTER and DROP PUBLICATION (gram.y)
//!
//! Portions Copyright (c) 1996-2026, PostgreSQL Global Development Group
//! Portions Copyright (c) 1994, Regents of the University of California

use super::*;
use crate::ast::{PubAction, PubObject, PubTable, PublicationCmd, PublicationObjects, PublicationStmt};

/// A PublicationObjSpec before preprocess_pubobj_list(): what it was written
/// as, and its place
struct Spec {
    kind: Written,
    loc: Option<usize>,
}

enum Written {
    /// TABLE ...
    Table(PubTable),
    /// TABLES IN SCHEMA name (None: CURRENT_SCHEMA)
    Schema(Option<String>),
    /// without a keyword: a name that can be a schema's or a table's
    Name(String),
    CurrentSchema,
    /// one that can only be a table's
    Relation(PubTable),
}

impl Parser<'_> {
    /// '(' name [= value], ... ')', with their places
    pub(super) fn placed_definition(&mut self) -> PgResult<Vec<(DefElem, Loc)>> {
        self.expect(&Token::LParen)?;
        let mut out = Vec::new();
        loop {
            let loc = self.loc();
            let name = self.label()?;
            let arg = if self.eat_op("=") { Some(self.def_arg()?) } else { None };
            out.push((DefElem { name, arg }, loc));
            if !self.eat(&Token::Comma) {
                break;
            }
        }
        self.expect(&Token::RParen)?;
        Ok(out)
    }

    /// opt_definition
    pub(super) fn with_definition(&mut self) -> PgResult<Vec<(DefElem, Loc)>> {
        if self.eat_kw("with") { self.placed_definition() } else { Ok(vec![]) }
    }

    /// opt_column_list and OptWhereClause behind a table
    fn pub_table(&mut self, name: String, only: bool) -> PgResult<PubTable> {
        let columns = if self.peek() == &Token::LParen { Some(self.paren_ident_list()?) } else { None };
        let filter = if self.eat_kw("where") {
            self.expect(&Token::LParen)?;
            let e = self.expr()?;
            self.expect(&Token::RParen)?;
            Some(e)
        } else {
            None
        };
        Ok(PubTable { name, only, columns, filter, except: false })
    }

    /// PublicationObjSpec
    fn pub_object(&mut self) -> PgResult<Spec> {
        let loc = self.loc().get();
        if self.eat_kw("table") {
            if self.is_kw("current_schema") {
                return Err(self.syntax_error());
            }
            let (name, only, _) = self.relation_expr()?;
            return Ok(Spec { kind: Written::Table(self.pub_table(name, only)?), loc });
        }
        if self.is_kw("tables") && self.is_kw_at(1, "in") {
            self.next();
            self.next();
            self.expect_kw("schema")?;
            let loc = self.loc().get();
            let name = if self.eat_kw("current_schema") { None } else { Some(self.ident()?) };
            return Ok(Spec { kind: Written::Schema(name), loc });
        }
        if self.eat_kw("current_schema") {
            return Ok(Spec { kind: Written::CurrentSchema, loc });
        }
        // a ColId, unless there is more that only a table can have
        let one = !self.is_kw("only") && self.peek_at(1) != &Token::Dot && !matches!(self.peek_at(1), Token::Op(o) if o == "*");
        if one && !(self.peek_at(1) == &Token::LParen || self.is_kw_at(1, "where")) {
            
            return Ok(Spec { kind: Written::Name(self.ident()?), loc });
        }
        let (name, only, _) = self.relation_expr()?;
        Ok(Spec { kind: Written::Relation(self.pub_table(name, only)?), loc })
    }

    /// pub_obj_list, and preprocess_pubobj_list()
    fn pub_objects(&mut self) -> PgResult<PublicationObjects> {
        let mut specs = vec![self.pub_object()?];
        while self.eat(&Token::Comma) {
            specs.push(self.pub_object()?);
        }
        let bad = |m: &str, loc: Option<usize>| crate::analyze::errpos(PgError::new(code::SYNTAX_ERROR, m), loc);
        if !matches!(specs[0].kind, Written::Table(_) | Written::Schema(_)) {
            let e = bad("invalid publication object list", specs[0].loc);
            return Err(e.with_detail("One of TABLE or TABLES IN SCHEMA must be specified before a standalone table or schema name."));
        }
        let mut tables = true;
        let mut objects = Vec::new();
        for Spec { kind, loc } in specs {
            objects.push(match kind {
                Written::Table(t) => {
                    tables = true;
                    PubObject::Table(t)
                }
                Written::Schema(s) => {
                    tables = false;
                    s.map_or(PubObject::CurrentSchema, PubObject::Schema)
                }
                Written::Relation(t) if tables => PubObject::Table(t),
                Written::Name(n) if tables => PubObject::Table(PubTable { name: n, only: false, columns: None, filter: None, except: false }),
                Written::CurrentSchema if tables => return Err(bad("invalid table name", loc)),
                Written::Relation(t) if t.filter.is_some() => return Err(bad("WHERE clause not allowed for schema", loc)),
                Written::Relation(t) if t.columns.is_some() => return Err(bad("column specification not allowed for schema", loc)),
                // (the grammar notes no place for ONLY and * here)
                Written::Relation(_) => return Err(bad("invalid schema name", loc)),
                Written::Name(n) => PubObject::Schema(n),
                Written::CurrentSchema => PubObject::CurrentSchema,
            });
        }
        Ok(PublicationObjects { objects, all_tables: false, all_sequences: false })
    }

    /// pub_all_obj_type_list, and preprocess_pub_all_objtype_list()
    fn pub_all_objects(&mut self) -> PgResult<PublicationObjects> {
        let mut out = PublicationObjects::default();
        loop {
            let loc = self.loc().get();
            self.expect_kw("all")?;
            let twice = |what: &str| {
                let e = PgError::new(code::SYNTAX_ERROR, "invalid publication object list").with_detail(format!("ALL {what} can be specified only once."));
                Err(crate::analyze::errpos(e, loc))
            };
            if self.eat_kw("tables") {
                if self.eat_kw("except") {
                    self.expect(&Token::LParen)?;
                    self.expect_kw("table")?;
                    loop {
                        let (name, only, _) = self.relation_expr()?;
                        out.objects.push(PubObject::Table(PubTable { name, only, columns: None, filter: None, except: true }));
                        if !self.eat(&Token::Comma) {
                            break;
                        }
                        self.eat_kw("table");
                    }
                    self.expect(&Token::RParen)?;
                }
                if std::mem::replace(&mut out.all_tables, true) {
                    return twice("TABLES");
                }
            } else if self.eat_kw("sequences") {
                if std::mem::replace(&mut out.all_sequences, true) {
                    return twice("SEQUENCES");
                }
            } else {
                return Err(self.syntax_error());
            }
            if !self.eat(&Token::Comma) {
                return Ok(out);
            }
        }
    }

    /// behind CREATE PUBLICATION
    pub(super) fn create_publication(&mut self) -> PgResult<Statement> {
        let name = self.ident()?;
        let objects = match self.eat_kw("for") {
            true if self.is_kw("all") => self.pub_all_objects()?,
            true => self.pub_objects()?,
            false => PublicationObjects::default(),
        };
        let options = self.with_definition()?;
        Ok(Statement::Publication(Box::new(PublicationStmt { name, cmd: PublicationCmd::Create { objects, options } })))
    }

    /// behind ALTER PUBLICATION
    pub(super) fn alter_publication(&mut self) -> PgResult<Statement> {
        let name = self.ident()?;
        let cmd = if self.eat_kw("rename") {
            self.expect_kw("to")?;
            PublicationCmd::Rename(self.ident()?)
        } else if self.eat_kw("owner") {
            self.expect_kw("to")?;
            PublicationCmd::Owner(self.role_spec()?)
        } else if self.eat_kw("add") {
            PublicationCmd::Objects(PubAction::Add, self.pub_objects()?)
        } else if self.eat_kw("drop") {
            PublicationCmd::Objects(PubAction::Drop, self.pub_objects()?)
        } else {
            self.expect_kw("set")?;
            if self.peek() == &Token::LParen {
                PublicationCmd::Options(self.placed_definition()?)
            } else if self.is_kw("all") {
                PublicationCmd::Objects(PubAction::Set, self.pub_all_objects()?)
            } else {
                PublicationCmd::Objects(PubAction::Set, self.pub_objects()?)
            }
        };
        Ok(Statement::Publication(Box::new(PublicationStmt { name, cmd })))
    }

    /// behind DROP PUBLICATION
    pub(super) fn drop_publication(&mut self) -> PgResult<Statement> {
        let if_exists = self.eat_kw("if");
        if if_exists {
            self.expect_kw("exists")?;
        }
        let mut names = vec![self.ident()?];
        while self.eat(&Token::Comma) {
            names.push(self.ident()?);
        }
        self.drop_behavior();
        Ok(Statement::DropPublication { names, if_exists })
    }
}
