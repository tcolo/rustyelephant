//! Recursive-descent parser for the grammar in src/backend/parser/gram.y.
//! Operator precedence follows the %left/%right table in gram.y:
//!   OR < AND < NOT < IS < comparison < BETWEEN/IN/LIKE < Op (||) < + - < * / % < ^ < unary - < ::
//!
//! Portions Copyright (c) 1996-2026, PostgreSQL Global Development Group
//! Portions Copyright (c) 1994, Regents of the University of California

mod foreign;
mod publication;
mod subscription;
mod rules;
mod sqljson;

use crate::tsearch::objects::Class as TsClass;
use crate::ast::*;
use crate::error::{PgError, PgResult, code};
use crate::storage::LockMode;
use crate::scan::{Scanned, Spanned, Token, tokenize};

/// Reserved keywords (gram.y "reserved_keyword" plus a few col_name ones
/// that would make bare aliases ambiguous).
const RESERVED: &[&str] = &[
    "all", "and", "any", "as", "asc", "between", "both", "case", "cast", "check", "collate", "column",
    "constraint", "create", "cross", "current_date", "default", "desc", "distinct", "do", "else", "end",
    "except", "exists", "false", "fetch", "for", "foreign", "from", "full", "grant", "group", "having", "ilike",
    "in", "inner", "intersect", "into", "is", "isnull", "join", "leading", "left", "like", "limit", "natural",
    "not", "notnull", "null", "offset", "on", "only", "or", "order", "outer", "primary", "references",
    "returning", "right", "select", "some", "table", "then", "to", "trailing", "true", "union", "unique",
    "using", "when", "where", "window", "with", "values", "set",
];

/// A stored definition, in which names without a schema are public's
pub fn parse(sql: &str) -> PgResult<Vec<Statement>> {
    statements(Parser::new(tokenize(sql), sql))
}

/// What the user wrote: names keep the schema public (see names.rs), until
/// resolve.rs looks for the others along the search path
pub fn parse_written(sql: &str) -> PgResult<Vec<Statement>> {
    let mut p = Parser::new(tokenize(sql), sql);
    p.written = true;
    statements(p)
}

/// Where the select list items and the tables of a query are
pub fn places(sql: &str) -> PgResult<crate::colrefs::Places> {
    let mut p = Parser::new(tokenize(sql), sql);
    p.places = Some(Default::default());
    all_statements(&mut p)?;
    Ok(p.places.take().unwrap_or_default())
}

/// The words and quoted names in a text
pub fn words(sql: &str) -> Vec<String> {
    tokenize(sql).toks.into_iter().filter_map(|t| if let Token::Word(w) | Token::QuotedIdent(w) = t.tok { Some(w) } else { None }).collect()
}

fn statements(mut p: Parser) -> PgResult<Vec<Statement>> {
    all_statements(&mut p)
}

fn all_statements(p: &mut Parser) -> PgResult<Vec<Statement>> {
    let mut stmts = Vec::new();
    loop {
        while p.eat(&Token::Semicolon) {}
        if p.peek() == &Token::Eof {
            // a lexical error surfaces when the grammar reads its token
            if let Some(e) = p.lex_err.take() {
                return Err(e);
            }
            break;
        }
        stmts.push(p.statement()?);
        if !p.eat(&Token::Semicolon) && p.peek() != &Token::Eof {
            return Err(p.syntax_error());
        }
    }
    Ok(stmts)
}

/// Parse a single expression (the body of a SQL-language built-in).
pub fn parse_expr(s: &str) -> PgResult<Expr> {
    let mut p = Parser::new(tokenize(s), s);
    let e = p.expr()?;
    if p.peek() != &Token::Eof || p.lex_err.is_some() {
        return Err(p.syntax_error());
    }
    Ok(e)
}

/// Parse a type name written as text, as regtypein / to_regtype do.
pub fn parse_type_name(s: &str) -> PgResult<TypeName> {
    let mut p = Parser::new(tokenize(s), s);
    let t = p.type_name()?;
    if p.peek() != &Token::Eof || p.lex_err.is_some() {
        return Err(p.syntax_error());
    }
    Ok(t)
}

/// A column without constraints, whose type is still to be set
pub fn plain_column(name: &str) -> PgResult<ColumnDef> {
    let sql = format!("\"{}\"", name.replace('"', "\"\""));
    Parser::new(tokenize(&sql), &sql).column("", true)
}

pub fn is_reserved_keyword(w: &str) -> bool {
    RESERVED.contains(&w)
}

/// What a join counts for in Parser::nesting: the passes over join trees
/// need more stack per level than those over expressions
const JOIN_LEVELS: usize = 10;

// ConstraintAttributeSpec
const CAS_NOT_DEFERRABLE: u32 = 1;
const CAS_DEFERRABLE: u32 = 2;
const CAS_INITIALLY_IMMEDIATE: u32 = 4;
const CAS_INITIALLY_DEFERRED: u32 = 8;
const CAS_NOT_VALID: u32 = 16;
const CAS_NO_INHERIT: u32 = 32;
const CAS_NOT_ENFORCED: u32 = 64;
const CAS_ENFORCED: u32 = 128;
/// what ALTER CONSTRAINT is about, which can be any kind of constraint
const ALTERED: &str = "FOREIGN KEY";


#[path = "parse_policy.rs"]
mod parse_policy;
#[path = "parse_role.rs"]
mod parse_role;

struct Parser<'a> {
    toks: Vec<Spanned>,
    i: usize,
    sql: &'a str,
    /// 0-based character offset of each token (scanbuf locations)
    cpos: Vec<i32>,
    /// the scanner's error, raised when the parser reaches the final token
    lex_err: Option<PgError>,
    /// depth of the deepest tree built so far within the current rule
    nesting: usize,
    /// names keep the schema public (parse_written())
    written: bool,
    /// the first qualified name since this was reset
    first_name: Option<Loc>,
    places: Option<crate::colrefs::Places>,
    /// for `places`: the names of the WITH queries in scope
    with_names: Vec<String>,
    /// OPTIONS (...) behind the types of columns, until the command takes
    /// them
    column_options: Vec<(String, Vec<crate::ast::GenericOption>)>,
    /// the first PRIMARY KEY or UNIQUE of a column
    column_key: Option<(&'static str, Loc)>,
}

impl<'a> Parser<'a> {
    /// Run a recursive rule: its tree is one level deeper than the deepest
    /// one built inside it.
    fn nested<T>(&mut self, rule: impl FnOnce(&mut Self) -> PgResult<T>) -> PgResult<T> {
        crate::stack::check_stack_depth()?;
        let outer = std::mem::take(&mut self.nesting);
        let r = rule(self)?;
        self.deeper(1)?;
        self.nesting = self.nesting.max(outer);
        Ok(r)
    }

    /// The tree at hand became the child of a new node (a loop that builds a
    /// left-deep chain).
    fn deeper(&mut self, levels: usize) -> PgResult<()> {
        self.nesting += levels;
        if self.nesting > crate::stack::max_nesting() { Err(crate::stack::too_deep()) } else { Ok(()) }
    }

    fn new(scanned: Scanned, sql: &'a str) -> Self {
        let Scanned { toks, err: lex_err } = scanned;
        let mut cpos = Vec::with_capacity(toks.len());
        let (mut byte, mut chars) = (0usize, 0i32);
        for t in &toks {
            let to = t.pos.min(sql.len());
            if to >= byte {
                chars += sql[byte..to].chars().count() as i32;
                byte = to;
            }
            cpos.push(chars);
        }
        Parser { toks, i: 0, sql, cpos, lex_err, nesting: 0, written: false, first_name: None, places: None, with_names: Vec::new(), column_options: Vec::new(), column_key: None }
    }

    /// the location of the current token
    fn loc(&self) -> Loc {
        Loc(self.cpos.get(self.i).copied().unwrap_or(-1))
    }

    /// the location of the token `back` tokens before the current one
    fn loc_back(&self, back: usize) -> Loc {
        Loc(self.i.checked_sub(back).and_then(|i| self.cpos.get(i)).copied().unwrap_or(-1))
    }

    fn peek(&self) -> &Token {
        &self.toks[self.i].tok
    }
    fn peek_at(&self, n: usize) -> &Token {
        &self.toks[(self.i + n).min(self.toks.len() - 1)].tok
    }
    fn next(&mut self) -> Token {
        let t = self.toks[self.i].tok.clone();
        if self.i < self.toks.len() - 1 {
            self.i += 1;
        }
        t
    }
    fn eat(&mut self, t: &Token) -> bool {
        if self.peek() == t {
            self.next();
            true
        } else {
            false
        }
    }
    fn is_kw(&self, kw: &str) -> bool {
        matches!(self.peek(), Token::Word(w) if w == kw)
    }
    fn is_kw_at(&self, n: usize, kw: &str) -> bool {
        matches!(self.peek_at(n), Token::Word(w) if w == kw)
    }
    fn eat_kw(&mut self, kw: &str) -> bool {
        if self.is_kw(kw) {
            self.next();
            true
        } else {
            false
        }
    }
    fn expect_kw(&mut self, kw: &str) -> PgResult<()> {
        if self.eat_kw(kw) { Ok(()) } else { Err(self.syntax_error()) }
    }
    fn expect(&mut self, t: &Token) -> PgResult<()> {
        if self.eat(t) { Ok(()) } else { Err(self.syntax_error()) }
    }
    fn is_op(&self, op: &str) -> bool {
        matches!(self.peek(), Token::Op(o) if o == op)
    }
    fn eat_op(&mut self, op: &str) -> bool {
        if self.is_op(op) {
            self.next();
            true
        } else {
            false
        }
    }

    /// "syntax error at or near "X"" / "at end of input", like the bison error.
    fn syntax_error(&self) -> PgError {
        let sp = &self.toks[self.i];
        if sp.tok == Token::Eof
            && let Some(e) = &self.lex_err
        {
            return e.clone();
        }
        let charpos = crate::scan::char_position(self.sql, sp.pos);
        if sp.tok == Token::Eof {
            return PgError::new(code::SYNTAX_ERROR, "syntax error at end of input").with_position(charpos);
        }
        // base_yyerror(): the text of the token
        let text = &self.sql[sp.pos..sp.end];
        PgError::new(code::SYNTAX_ERROR, format!("syntax error at or near \"{text}\"")).with_position(charpos)
    }

    /// ColId: identifier or non-reserved keyword.
    fn ident(&mut self) -> PgResult<String> {
        match self.peek().clone() {
            Token::Word(w) if !RESERVED.contains(&w.as_str()) => {
                self.next();
                Ok(w)
            }
            Token::QuotedIdent(s) => {
                self.next();
                Ok(s)
            }
            _ => Err(self.syntax_error()),
        }
    }

    /// ColLabel: any word including reserved ones (used after AS).
    fn label(&mut self) -> PgResult<String> {
        match self.peek().clone() {
            Token::Word(w) => {
                self.next();
                Ok(w)
            }
            Token::QuotedIdent(s) => {
                self.next();
                Ok(s)
            }
            _ => Err(self.syntax_error()),
        }
    }

    fn at_ident(&self) -> bool {
        match self.peek() {
            Token::Word(w) => !RESERVED.contains(&w.as_str()),
            Token::QuotedIdent(_) => true,
            _ => false,
        }
    }

    /// A name with its schema, as names.rs has it
    fn marked(&self, schema: &str, name: &str) -> String {
        if self.written { crate::names::qualified(schema, name) } else { crate::names::key(schema, name) }
    }

    /// qualified_name: [schema.]name
    /// Is there a WITH query of that name? The schema public of a table is
    /// kept then, or it would be read as the query
    fn with_query(&self, name: &str) -> bool {
        let word = |i: usize, w: &str| matches!(&self.toks[i].tok, Token::Word(x) if x == w);
        let named = |t: &Token| matches!(t, Token::Word(x) | Token::QuotedIdent(x) if x == name);
        (1..self.toks.len().saturating_sub(1)).any(|i| {
            named(&self.toks[i].tok) && (word(i - 1, "with") || word(i - 1, "recursive") || self.toks[i - 1].tok == Token::Comma) && (word(i + 1, "as") || self.toks[i + 1].tok == Token::LParen)
        })
    }

    /// A relation_expr in FROM
    fn relation_in_from(&mut self) -> PgResult<(String, bool, Loc)> {
        let start = self.i;
        let (name, only, loc) = self.relation_expr()?;
        let public = |t: &Spanned| matches!(&t.tok, Token::Word(x) | Token::QuotedIdent(x) if x == crate::names::PUBLIC);
        let marked = crate::names::explicit(&name).is_none() && (start..self.i).any(|i| public(&self.toks[i]) && self.toks.get(i + 1).is_some_and(|t| t.tok == Token::Dot)) && self.with_query(&name);
        Ok((if marked { crate::names::qualified(crate::names::PUBLIC, &name) } else { name }, only, loc))
    }

    fn qualified_name(&mut self) -> PgResult<String> {
        self.first_name = self.first_name.or(Some(self.loc()));
        let first = self.ident()?;
        if !self.eat(&Token::Dot) {
            return Ok(first);
        }
        let second = self.label()?;
        if self.peek() == &Token::Dot && self.is_name_at(1) {
            // makeRangeVarFromQualifiedName(): with the database
            self.next();
            let third = self.label()?;
            if self.peek() == &Token::Dot {
                return Err(PgError::new(code::SYNTAX_ERROR, format!("improper qualified name (too many dotted names): {first}.{second}.{third}")));
            }
            return Ok(self.marked(&second, &third));
        }
        Ok(self.marked(&first, &second))
    }

    fn is_name_at(&self, n: usize) -> bool {
        matches!(self.peek_at(n), Token::Word(_) | Token::QuotedIdent(_))
    }

    // ------------------------------------------------------------------
    // Statements
    // ------------------------------------------------------------------

    fn statement(&mut self) -> PgResult<Statement> {
        match self.peek() {
            Token::Word(w) => match w.as_str() {
                "select" | "values" | "table" => {
                    let mut s = self.select_stmt()?;
                    // SELECT ... INTO name: CREATE TABLE AS
                    if let Some((name, _)) = s.into.take() {
                        return Ok(Statement::CreateTableAs { name, if_not_exists: false, columns: vec![], query: Box::new(s), with_data: true, select_into: true, on_commit: OnCommit::None, options: vec![], tablespace: None });
                    }
                    Ok(Statement::Select(Box::new(s)))
                }
                "with" => {
                    let start = self.i;
                    let with = self.with_clause()?;
                    // INSERT, UPDATE or DELETE with WITH queries
                    let mut s = if self.is_kw("insert") {
                        self.insert()?
                    } else if self.is_kw("update") {
                        self.update()?
                    } else if self.is_kw("delete") {
                        self.delete()?
                    } else if self.is_kw("merge") {
                        if with.recursive {
                            return Err(PgError::new(code::SYNTAX_ERROR, "WITH RECURSIVE is not supported for MERGE statement"));
                        }
                        self.merge()?
                    } else {
                        self.i = start;
                        return Ok(Statement::Select(Box::new(self.select_stmt()?)));
                    };
                    match &mut s {
                        Statement::Insert(i) => i.with = Some(with),
                        Statement::Update(u) => u.with = Some(with),
                        Statement::Delete(d) => d.with = Some(with),
                        Statement::Merge(m) => m.with = Some(with),
                        _ => unreachable!(),
                    }
                    Ok(s)
                }
                "insert" => self.insert(),
                "do" => {
                    self.next();
                    let (mut language, mut body, mut at) = (None, None, None);
                    loop {
                        if self.eat_kw("language") {
                            match self.next() {
                                Token::Word(s) | Token::QuotedIdent(s) | Token::String(s) if language.is_none() => language = Some(s),
                                _ => return Err(PgError::new(code::SYNTAX_ERROR, "conflicting or redundant options")),
                            }
                        } else if matches!(self.peek(), Token::String(_)) && body.is_none() {
                            at = self.body_start(self.i);
                            body = Some(self.sconst()?);
                        } else {
                            break;
                        }
                    }
                    let Some(body) = body else { return Err(PgError::new(code::SYNTAX_ERROR, "no inline code specified")) };
                    Ok(Statement::Do { language: language.unwrap_or_else(|| "plpgsql".into()), body, at })
                }
                "call" => {
                    self.next();
                    let at = self.loc();
                    let name = crate::names::call_name(&self.function_name()?);
                    match self.func_call(name, at)? {
                        f @ Expr::Func { .. } => Ok(Statement::Call(Box::new(f))),
                        _ => Err(self.syntax_error()),
                    }
                }
                "update" => self.update(),
                "delete" => self.delete(),
                "merge" => self.merge(),
                "create" => self.create(),
                "alter" => self.alter(),
                "drop" => self.drop(),
                "grant" | "revoke" => self.grant(),
                "reassign" => self.reassign_owned(),
                "copy" => self.copy(),
                "truncate" => {
                    self.next();
                    self.eat_kw("table");
                    // relation_expr_list: [ONLY] name [*], ...
                    let (mut names, mut only_these) = (Vec::new(), Vec::new());
                    loop {
                        let (name, only, _) = self.relation_expr()?;
                        if only {
                            only_these.push(name.clone());
                        }
                        names.push(name);
                        if !self.eat(&Token::Comma) {
                            break;
                        }
                    }
                    // opt_restart_seqs, opt_drop_behavior
                    let mut restart_identity = false;
                    if self.is_kw("continue") || self.is_kw("restart") {
                        restart_identity = self.is_kw("restart");
                        self.next();
                        self.expect_kw("identity")?;
                    }
                    let cascade = self.eat_kw("cascade");
                    if !cascade {
                        self.eat_kw("restrict");
                    }
                    Ok(Statement::Truncate { names, only: only_these, cascade, restart_identity })
                }
                word @ ("begin" | "start") => {
                    let start = word == "start";
                    self.next();
                    if !self.eat_kw("transaction") {
                        self.eat_kw("work");
                    }
                    Ok(Statement::Begin { modes: self.transaction_modes()?, start })
                }
                "commit" | "end" => {
                    self.next();
                    let _ = self.eat_kw("transaction") || self.eat_kw("work");
                    Ok(Statement::Commit { chain: self.opt_transaction_chain()? })
                }
                "rollback" | "abort" => {
                    let is_rollback = w == "rollback";
                    self.next();
                    let _ = self.eat_kw("transaction") || self.eat_kw("work");
                    if is_rollback && self.eat_kw("to") {
                        self.eat_kw("savepoint");
                        let name = self.ident()?;
                        return Ok(Statement::RollbackTo { name });
                    }
                    Ok(Statement::Rollback { chain: self.opt_transaction_chain()? })
                }
                "savepoint" => {
                    self.next();
                    let name = self.ident()?;
                    Ok(Statement::Savepoint { name })
                }
                "release" => {
                    self.next();
                    self.eat_kw("savepoint");
                    let name = self.ident()?;
                    Ok(Statement::Release { name })
                }
                "set" => self.set(),
                "reset" => {
                    // VariableResetStmt: RESET var_name | RESET ALL (and the
                    // multi-word names SET accepts)
                    self.next();
                    if self.eat_kw("all") {
                        return Ok(Statement::Reset { name: None });
                    }
                    if self.is_kw("time") && self.is_kw_at(1, "zone") {
                        self.next();
                        self.next();
                        return Ok(Statement::Reset { name: Some("timezone".into()) });
                    }
                    if self.is_kw("session") && self.is_kw_at(1, "authorization") {
                        self.next();
                        self.next();
                        return Ok(Statement::Reset { name: Some("session_authorization".into()) });
                    }
                    let mut name = self.label()?;
                    while self.eat(&Token::Dot) {
                        name.push('.');
                        name.push_str(&self.label()?);
                    }
                    Ok(Statement::Reset { name: Some(name) })
                }
                "deallocate" => {
                    self.next();
                    self.eat_kw("prepare");
                    let name = if self.eat_kw("all") { None } else { Some(self.ident()?) };
                    Ok(Statement::Deallocate { name })
                }
                "prepare" => {
                    self.next();
                    let name = self.ident()?;
                    let mut types = Vec::new();
                    if self.eat(&Token::LParen) {
                        loop {
                            types.push(self.type_name()?);
                            if !self.eat(&Token::Comma) {
                                break;
                            }
                        }
                        self.expect(&Token::RParen)?;
                    }
                    self.expect_kw("as")?;
                    // PreparableStmt
                    let begins = match self.peek() {
                        Token::Word(w) => ["select", "values", "table", "with", "insert", "update", "delete", "merge"].contains(&w.as_str()),
                        t => *t == Token::LParen,
                    };
                    if !begins {
                        return Err(self.syntax_error());
                    }
                    let stmt = self.statement()?;
                    Ok(Statement::Prepare { name, types, stmt: Box::new(stmt) })
                }
                "execute" => {
                    self.next();
                    let name = self.ident()?;
                    let mut args = Vec::new();
                    if self.eat(&Token::LParen) {
                        args = self.expr_list()?;
                        self.expect(&Token::RParen)?;
                    }
                    Ok(Statement::Execute { name, args })
                }
                "comment" => {
                    self.next();
                    self.expect_kw("on")?;
                    let on = if self.eat_kw("table") {
                        CommentOn::Table(self.qualified_name()?)
                    } else if self.eat_kw("column") {
                        let mut parts = self.any_name()?;
                        if parts.len() == 1 {
                            return Err(PgError::new(code::SYNTAX_ERROR, "column name must be qualified"));
                        }
                        let col = parts.pop().unwrap();
                        let rel = match parts.as_slice() {
                            [t] => t.clone(),
                            [s, t] => self.marked(s, t),
                            _ => return Err(PgError::new(code::SYNTAX_ERROR, format!("improper relation name (too many dotted names): {}", parts.join(".")))),
                        };
                        CommentOn::Column(rel, col)
                    } else if self.eat_kw("index") {
                        CommentOn::Index(self.qualified_name()?)
                    } else if self.eat_kw("sequence") {
                        CommentOn::Sequence(self.qualified_name()?)
                    } else if self.is_kw("foreign") && self.is_kw_at(1, "table") {
                        self.next();
                        self.next();
                        CommentOn::ForeignTable(self.qualified_name()?)
                    } else if (self.is_kw("foreign") && self.is_kw_at(1, "data") && self.is_kw_at(2, "wrapper")) || self.is_kw("server") {
                        let wrapper = self.is_kw("foreign");
                        (0..if wrapper { 3 } else { 1 }).for_each(|_| {
                            self.next();
                        });
                        let name = self.ident()?;
                        self.expect_kw("is")?;
                        let text = if self.eat_kw("null") { None } else { Some(self.sconst()?) };
                        return Ok(Statement::Foreign(Box::new(crate::ast::ForeignStmt { cmd: crate::ast::ForeignCmd::Comment { wrapper, name, text } })));
                    } else if self.eat_kw("view") {
                        CommentOn::View(self.qualified_name()?)
                    } else if self.is_kw("materialized") && self.is_kw_at(1, "view") {
                        self.next();
                        self.next();
                        CommentOn::MatView(self.qualified_name()?)
                    } else if self.eat_kw("constraint") {
                        let name = self.ident()?;
                        self.expect_kw("on")?;
                        if self.eat_kw("domain") {
                            CommentOn::DomainConstraint(name, self.any_type_name()?)
                        } else {
                            CommentOn::Constraint(name, self.qualified_name()?)
                        }
                    } else if self.eat_kw("cast") {
                        let (s, t) = self.cast_types()?;
                        CommentOn::Cast(s, t)
                    } else if self.eat_kw("type") {
                        CommentOn::Type(self.type_name()?)
                    } else if self.eat_kw("domain") {
                        CommentOn::Domain(self.type_name()?)
                    } else if self.eat_kw("tablespace") {
                        let name = self.ident()?;
                        self.expect_kw("is")?;
                        let text = if self.eat_kw("null") { None } else { Some(self.sconst()?) };
                        return Ok(Statement::Tablespace(Box::new(crate::ast::TablespaceStmt { name, cmd: crate::ast::TablespaceCmd::Comment(text) })));
                    } else if self.is_kw("event") && self.is_kw_at(1, "trigger") {
                        self.next();
                        self.next();
                        let name = self.ident()?;
                        self.expect_kw("is")?;
                        let text = if self.eat_kw("null") { None } else { Some(self.sconst()?) };
                        return Ok(Statement::EventTrigger(Box::new(crate::ast::EventTriggerStmt { name, cmd: crate::ast::EventTriggerCmd::Comment(text) })));
                    } else if self.eat_kw("trigger") {
                        let name = self.ident()?;
                        self.expect_kw("on")?;
                        CommentOn::Trigger(name, self.qualified_name()?)
                    } else if self.eat_kw("rule") {
                        let name = self.ident()?;
                        self.expect_kw("on")?;
                        CommentOn::Rule(name, self.qualified_name()?)
                    } else if self.eat_kw("policy") {
                        let name = self.ident()?;
                        self.expect_kw("on")?;
                        CommentOn::Policy(name, self.qualified_name()?)
                    } else if self.eat_kw("statistics") {
                        CommentOn::Statistics(self.qualified_name()?)
                    } else if self.eat_kw("publication") {
                        CommentOn::Publication(self.ident()?)
                    } else if self.eat_kw("subscription") {
                        CommentOn::Subscription(self.ident()?)
                    } else if self.eat_kw("role") {
                        CommentOn::Role(self.role_id()?)
                    } else if self.eat_kw("schema") {
                        CommentOn::Schema(self.ident()?)
                    } else if self.is_kw("large") && self.is_kw_at(1, "object") {
                        self.next();
                        self.next();
                        CommentOn::LargeObject(self.large_object()?)
                    } else if let Some(class) = self.text_search()? {
                        CommentOn::TextSearch(class, self.qualified_name()?)
                    } else if let Some(class) = self.op_object() {
                        let (name, method) = self.op_object_name()?;
                        CommentOn::OpObject { class, name, method }
                    } else if self.is_kw("operator") && !matches!(self.peek_at(1), Token::Word(w) if matches!(w.as_str(), "class" | "family") && self.peek_at(2) != &Token::Dot) {
                        self.next();
                        CommentOn::Operator(self.operator_with_argtypes()?)
                    } else if let Some(kind) = self.routine_kind() {
                        CommentOn::Function(kind, self.function_with_argtypes(kind)?)
                    } else {
                        let what = match self.peek() {
                            Token::Word(w) => w.to_uppercase(),
                            _ => return Err(self.syntax_error()),
                        };
                        return Err(PgError::new(code::FEATURE_NOT_SUPPORTED, format!("COMMENT ON {what} is not implemented yet")));
                    };
                    self.expect_kw("is")?;
                    let text = if self.eat_kw("null") { None } else { Some(self.sconst()?) };
                    Ok(Statement::Comment { on, text })
                }
                "declare" => {
                    self.next();
                    let name = self.ident()?;
                    let (mut scroll, mut binary, mut insensitive) = (None, false, false);
                    // cursor_options
                    loop {
                        if self.eat_kw("asensitive") {
                            continue;
                        }
                        if self.eat_kw("binary") {
                            binary = true;
                            continue;
                        }
                        if self.eat_kw("scroll") {
                            scroll = Some(true);
                            continue;
                        }
                        if self.eat_kw("insensitive") {
                            insensitive = true;
                            continue;
                        }
                        if self.is_kw("no") && self.is_kw_at(1, "scroll") {
                            self.next();
                            self.next();
                            scroll = Some(false);
                            continue;
                        }
                        if self.is_kw("sensitive") {
                            return Err(PgError::new(code::FEATURE_NOT_SUPPORTED, "cursor \"".to_string() + &name + "\" cannot be declared SENSITIVE"));
                        }
                        break;
                    }
                    self.expect_kw("cursor")?;
                    let mut hold = false;
                    if self.eat_kw("with") {
                        self.expect_kw("hold")?;
                        hold = true;
                    } else if self.eat_kw("without") {
                        self.expect_kw("hold")?;
                    }
                    self.expect_kw("for")?;
                    let query = self.select_stmt()?;
                    Ok(Statement::DeclareCursor { name, hold, scroll, binary, insensitive, query: Box::new(query) })
                }
                "fetch" | "move" => {
                    let move_only = self.is_kw("move");
                    self.next();
                    let signed = |p: &mut Self| -> PgResult<Option<i64>> {
                        let neg = p.eat_op("-");
                        if !neg {
                            p.eat_op("+");
                        }
                        match p.peek().clone() {
                            Token::Integer(s) => {
                                p.next();
                                let v: i64 = s.parse().unwrap_or(0);
                                Ok(Some(if neg { -v } else { v }))
                            }
                            _ if neg => Err(p.syntax_error()),
                            _ => Ok(None),
                        }
                    };
                    let dir = if self.eat_kw("next") {
                        FetchDir::Forward(Some(1))
                    } else if self.eat_kw("prior") {
                        FetchDir::Backward(Some(1))
                    } else if self.eat_kw("first") {
                        FetchDir::Absolute(1)
                    } else if self.eat_kw("last") {
                        FetchDir::Absolute(-1)
                    } else if self.eat_kw("absolute") {
                        FetchDir::Absolute(signed(self)?.ok_or_else(|| self.syntax_error())?)
                    } else if self.eat_kw("relative") {
                        FetchDir::Relative(signed(self)?.ok_or_else(|| self.syntax_error())?)
                    } else if self.eat_kw("all") {
                        FetchDir::Forward(None)
                    } else if self.eat_kw("forward") {
                        if self.eat_kw("all") { FetchDir::Forward(None) } else { FetchDir::Forward(Some(signed(self)?.unwrap_or(1))) }
                    } else if self.eat_kw("backward") {
                        if self.eat_kw("all") { FetchDir::Backward(None) } else { FetchDir::Backward(Some(signed(self)?.unwrap_or(1))) }
                    } else if let Some(n) = signed(self)? {
                        if n < 0 { FetchDir::Backward(Some(-n)) } else { FetchDir::Forward(Some(n)) }
                    } else {
                        FetchDir::Forward(Some(1))
                    };
                    let _ = self.eat_kw("from") || self.eat_kw("in");
                    let name = self.ident()?;
                    Ok(Statement::Fetch { name, dir, move_only })
                }
                "close" => {
                    self.next();
                    let name = if self.eat_kw("all") { None } else { Some(self.ident()?) };
                    Ok(Statement::CloseCursor { name })
                }
                "lock" => {
                    self.next();
                    self.eat_kw("table");
                    let (mut names, mut only_these) = (vec![], vec![]);
                    loop {
                        let (name, only, loc) = self.relation_expr()?;
                        if only {
                            only_these.push(name.clone());
                        }
                        names.push((name, loc));
                        if !self.eat(&Token::Comma) {
                            break;
                        }
                    }
                    let mode = if self.eat_kw("in") { self.lock_mode()? } else { LockMode::AccessExclusive };
                    let nowait = self.eat_kw("nowait");
                    Ok(Statement::Lock { names, only: only_these, mode, nowait })
                }
                "notify" => self.notify_stmt(),
                "listen" => {
                    self.next();
                    Ok(Statement::Listen { channel: self.ident()? })
                }
                "unlisten" => {
                    self.next();
                    let channel = if self.eat_op("*") { None } else { Some(self.ident()?) };
                    Ok(Statement::Unlisten { channel })
                }
                "discard" => {
                    self.next();
                    let what = self.label()?;
                    if !["all", "plans", "sequences", "temp", "temporary"].contains(&what.as_str()) {
                        return Err(self.syntax_error());
                    }
                    Ok(Statement::Utility { tag: format!("DISCARD {}", what.to_uppercase()) })
                }
                "explain" => {
                    self.next();
                    let mut options = Vec::new();
                    // EXPLAIN (SELECT ...) has no options
                    let query = self.peek() == &Token::LParen && (["select", "values", "with", "table"].iter().any(|k| self.is_kw_at(1, k)) || self.peek_at(1) == &Token::LParen);
                    if !query && self.eat(&Token::LParen) {
                        // utility_option_list
                        loop {
                            let loc = self.loc();
                            let name = self.label()?.to_lowercase();
                            let name = if name == "analyse" { "analyze".to_string() } else { name };
                            let value = match self.peek().clone() {
                                Token::Comma | Token::RParen => None,
                                Token::Word(s) | Token::QuotedIdent(s) | Token::String(s) | Token::Integer(s) | Token::Float(s) => {
                                    self.next();
                                    Some(s)
                                }
                                _ => return Err(self.syntax_error()),
                            };
                            options.push((name, value, loc));
                            if !self.eat(&Token::Comma) {
                                break;
                            }
                        }
                        self.expect(&Token::RParen)?;
                    } else {
                        let loc = self.loc();
                        if self.eat_kw("analyze") || self.eat_kw("analyse") {
                            options.push(("analyze".into(), None, loc));
                        }
                        let loc = self.loc();
                        if self.eat_kw("verbose") {
                            options.push(("verbose".into(), None, loc));
                        }
                    }
                    Ok(Statement::Explain { options, stmt: Box::new(self.statement()?) })
                }
                "import" => self.import_foreign(),
                "cluster" | "repack" => {
                    let repack = self.is_kw("repack");
                    let what = if repack { "REPACK" } else { "CLUSTER" };
                    self.next();
                    if self.eat(&Token::LParen) {
                        // utility_option_list
                        loop {
                            let loc = self.loc();
                            let name = self.label()?;
                            match name.as_str() {
                                "verbose" => {}
                                "analyze" | "analyse" | "concurrently" if repack => return Err(PgError::new(code::FEATURE_NOT_SUPPORTED, format!("REPACK ({}) is not implemented yet", name.to_uppercase()))),
                                "analyze" | "analyse" | "concurrently" => {
                                    return Err(errpos_loc(PgError::new(code::SYNTAX_ERROR, format!("{} option not supported for {what}", if name == "concurrently" { "CONCURRENTLY" } else { "ANALYZE" })), loc));
                                }
                                _ => return Err(errpos_loc(PgError::new(code::SYNTAX_ERROR, format!("unrecognized {what} option \"{name}\"")), loc)),
                            }
                            if !matches!(self.peek(), Token::Comma | Token::RParen) {
                                self.next();
                            }
                            if !self.eat(&Token::Comma) {
                                break;
                            }
                        }
                        self.expect(&Token::RParen)?;
                    } else if !repack {
                        self.eat_kw("verbose");
                    }
                    let (mut table, mut index, mut using) = (None, None, !repack);
                    if !matches!(self.peek(), Token::Semicolon | Token::Eof) && !self.is_kw("using") {
                        let name = self.qualified_name()?;
                        if !repack && self.eat_kw("on") {
                            index = Some(crate::names::bare(&name).to_string());
                            table = Some(self.qualified_name()?);
                        } else {
                            table = Some(name);
                        }
                    }
                    if index.is_none() && self.eat_kw("using") {
                        using = true;
                        let by = repack && { self.expect_kw("index")?; true };
                        if !by || table.is_some() && !matches!(self.peek(), Token::Semicolon | Token::Eof) {
                            index = Some(self.ident()?);
                        }
                    }
                    Ok(Statement::Cluster(crate::ast::ClusterStmt { repack, table, index, using }))
                }
                "vacuum" | "analyze" | "analyse" => {
                    let vacuum = self.is_kw("vacuum");
                    let mut analyze = !vacuum;
                    let (mut skip_locked, mut full) = (false, false);
                    let what = if vacuum { "VACUUM" } else { "ANALYZE" };
                    self.next();
                    if self.eat(&Token::LParen) {
                        // utility_option_list
                        let known: &[&str] = if vacuum {
                            &["full", "freeze", "verbose", "analyze", "analyse", "disable_page_skipping", "skip_locked", "index_cleanup", "process_main", "process_toast", "truncate", "parallel", "skip_database_stats", "only_database_stats", "buffer_usage_limit"]
                        } else {
                            &["verbose", "skip_locked", "buffer_usage_limit"]
                        };
                        loop {
                            let loc = self.loc();
                            let name = self.label()?;
                            if !known.contains(&name.as_str()) {
                                return Err(crate::analyze::errpos(PgError::new(code::SYNTAX_ERROR, format!("unrecognized {what} option \"{name}\"")), loc.get()));
                            }
                            let mut on = true;
                            if !matches!(self.peek(), Token::Comma | Token::RParen) {
                                on = !matches!(self.next(), Token::Word(w) | Token::Integer(w) if matches!(w.as_str(), "false" | "off" | "0"));
                            }
                            if matches!(name.as_str(), "analyze" | "analyse") {
                                analyze = on;
                            }
                            if name == "full" {
                                full = on;
                            }
                            if name == "skip_locked" {
                                skip_locked = on;
                            }
                            if !self.eat(&Token::Comma) {
                                break;
                            }
                        }
                        self.expect(&Token::RParen)?;
                    } else if vacuum {
                        for k in ["full", "freeze", "verbose", "analyze"] {
                            if self.eat_kw(k) {
                                analyze |= k == "analyze";
                                full |= k == "full";
                            }
                        }
                        analyze |= self.eat_kw("analyse");
                    } else {
                        self.eat_kw("verbose");
                    }
                    let (mut rels, mut alone) = (Vec::new(), Vec::new());
                    while !matches!(self.peek(), Token::Semicolon | Token::Eof) {
                        let (name, only, loc) = self.relation_expr()?;
                        if only {
                            alone.push(name.clone());
                        }
                        let cols = if self.peek() == &Token::LParen { self.paren_ident_list()? } else { vec![] };
                        rels.push((name, cols, loc));
                        if !self.eat(&Token::Comma) {
                            break;
                        }
                    }
                    Ok(Statement::Vacuum { vacuum, full, analyze, skip_locked, rels, only: alone })
                }
                "refresh" => {
                    self.next();
                    self.expect_kw("materialized")?;
                    self.expect_kw("view")?;
                    let concurrently = self.eat_kw("concurrently");
                    let name = self.qualified_name()?;
                    Ok(Statement::RefreshMatView { name, concurrently, with_data: self.with_data()? })
                }
                "reindex" => {
                    // ReindexStmt
                    use crate::ast::{ReindexKind as K, ReindexStmt};
                    self.next();
                    let mut s = ReindexStmt { kind: K::Index, name: None, verbose: false, concurrently: false, tablespace: None };
                    if self.eat(&Token::LParen) {
                        loop {
                            let loc = self.loc();
                            let name = self.label()?;
                            let value = match self.peek() {
                                Token::Comma | Token::RParen => None,
                                Token::Word(_) | Token::Integer(_) | Token::QuotedIdent(_) | Token::String(_) => match self.next() {
                                    Token::Word(w) | Token::Integer(w) | Token::QuotedIdent(w) | Token::String(w) => Some(w),
                                    _ => None,
                                },
                                _ => return Err(self.syntax_error()),
                            };
                            match name.as_str() {
                                "verbose" => s.verbose = crate::explain::def_boolean(&name, &value)?,
                                "concurrently" => s.concurrently = crate::explain::def_boolean(&name, &value)?,
                                "tablespace" => {
                                    let Some(v) = value else { return Err(PgError::new(code::SYNTAX_ERROR, "tablespace requires a parameter")) };
                                    s.tablespace = Some(v);
                                }
                                _ => return Err(crate::analyze::errpos(PgError::new(code::SYNTAX_ERROR, format!("unrecognized REINDEX option \"{name}\"")), loc.get())),
                            }
                            if !self.eat(&Token::Comma) {
                                break;
                            }
                        }
                        self.expect(&Token::RParen)?;
                    }
                    s.kind = if self.eat_kw("index") {
                        K::Index
                    } else if self.eat_kw("table") {
                        K::Table
                    } else if self.eat_kw("schema") {
                        K::Schema
                    } else if self.eat_kw("system") {
                        K::System
                    } else if self.eat_kw("database") {
                        K::Database
                    } else {
                        return Err(self.syntax_error());
                    };
                    s.concurrently |= self.eat_kw("concurrently");
                    s.name = match s.kind {
                        K::Index | K::Table => Some(self.qualified_name()?),
                        K::Schema => Some(self.ident()?),
                        _ if matches!(self.peek(), Token::Semicolon | Token::Eof) => None,
                        _ => Some(self.ident()?),
                    };
                    Ok(Statement::Reindex(s))
                }
                "checkpoint" => {
                    self.next();
                    Ok(Statement::Checkpoint)
                }
                "show" => {
                    self.next();
                    // multi-word forms of SHOW (gram.y VariableShowStmt)
                    if self.is_kw("transaction") && self.is_kw_at(1, "isolation") && self.is_kw_at(2, "level") {
                        self.next();
                        self.next();
                        self.next();
                        return Ok(Statement::Show { name: "transaction_isolation".into() });
                    }
                    if self.is_kw("time") && self.is_kw_at(1, "zone") {
                        self.next();
                        self.next();
                        return Ok(Statement::Show { name: "timezone".into() });
                    }
                    if self.is_kw("session") && self.is_kw_at(1, "authorization") {
                        self.next();
                        self.next();
                        return Ok(Statement::Show { name: "session_authorization".into() });
                    }
                    let mut name = self.label()?;
                    while self.eat(&Token::Dot) {
                        name.push('.');
                        name.push_str(&self.label()?);
                    }
                    Ok(Statement::Show { name })
                }
                _ => Err(self.syntax_error()),
            },
            Token::LParen => Ok(Statement::Select(Box::new(self.select_stmt()?))),
            _ => Err(self.syntax_error()),
        }
    }

    /// opt_transaction_chain: AND CHAIN | AND NO CHAIN | (nothing)
    fn opt_transaction_chain(&mut self) -> PgResult<bool> {
        if !self.eat_kw("and") {
            return Ok(false);
        }
        let no = self.eat_kw("no");
        self.expect_kw("chain")?;
        Ok(!no)
    }

    /// transaction_mode_list_or_empty
    fn transaction_modes(&mut self) -> PgResult<Vec<TxnMode>> {
        let mut modes = Vec::new();
        while !matches!(self.peek(), Token::Semicolon | Token::Eof) {
            if !modes.is_empty() {
                self.eat(&Token::Comma);
            }
            modes.push(if self.eat_kw("isolation") {
                self.expect_kw("level")?;
                TxnMode::Isolation(if self.eat_kw("serializable") {
                    IsoLevel::Serializable
                } else if self.eat_kw("repeatable") {
                    self.expect_kw("read")?;
                    IsoLevel::RepeatableRead
                } else {
                    self.expect_kw("read")?;
                    if self.eat_kw("uncommitted") {
                        IsoLevel::ReadUncommitted
                    } else {
                        self.expect_kw("committed")?;
                        IsoLevel::ReadCommitted
                    }
                })
            } else if self.eat_kw("read") {
                TxnMode::ReadOnly(if self.eat_kw("write") {
                    false
                } else {
                    self.expect_kw("only")?;
                    true
                })
            } else if self.eat_kw("not") {
                self.expect_kw("deferrable")?;
                TxnMode::Deferrable(false)
            } else {
                self.expect_kw("deferrable")?;
                TxnMode::Deferrable(true)
            });
        }
        Ok(modes)
    }

    fn set(&mut self) -> PgResult<Statement> {
        self.expect_kw("set")?;
        // ConstraintsSetStmt
        if self.eat_kw("constraints") {
            let names = if self.eat_kw("all") {
                None
            } else {
                let mut v = vec![self.qualified_name()?];
                while self.eat(&Token::Comma) {
                    v.push(self.qualified_name()?);
                }
                Some(v)
            };
            let deferred = if self.eat_kw("deferred") {
                true
            } else {
                self.expect_kw("immediate")?;
                false
            };
            return Ok(Statement::SetConstraints { names, deferred });
        }
        // SET TRANSACTION ... / SET SESSION CHARACTERISTICS AS TRANSACTION ...
        if self.is_kw("transaction") && self.is_kw_at(1, "snapshot") {
            self.next();
            self.next();
            return Ok(Statement::SetTransactionSnapshot { id: self.sconst()? });
        }
        if self.is_kw("transaction") || (self.is_kw("session") && self.is_kw_at(1, "characteristics")) {
            let session = self.eat_kw("session");
            if session {
                self.next();
                self.expect_kw("as")?;
            }
            self.expect_kw("transaction")?;
            let modes = self.transaction_modes()?;
            if modes.is_empty() {
                return Err(self.syntax_error());
            }
            return Ok(Statement::SetTransaction { session, modes });
        }
        let authorization = |p: &Self, i| p.is_kw_at(i, "session") && p.is_kw_at(i + 1, "authorization");
        if !authorization(self, 0) && !self.eat_kw("session") && self.eat_kw("local") {
            return Ok(match self.set_rest()? {
                Statement::Set { name, value } => Statement::SetLocal { name, value },
                s => s,
            });
        }
        self.set_rest()
    }

    /// set_rest, generic and special
    fn set_rest(&mut self) -> PgResult<Statement> {
        let authorization = |p: &Self, i| p.is_kw_at(i, "session") && p.is_kw_at(i + 1, "authorization");
        let role = self.is_kw("role") && matches!(self.toks[self.i + 1].tok, Token::Word(_) | Token::QuotedIdent(_) | Token::String(_)) && !self.is_kw_at(1, "to");
        if authorization(self, 0) || role {
            self.next();
            if !role {
                self.next();
            }
            let value = match self.next() {
                Token::Word(w) => w,
                Token::QuotedIdent(s) | Token::String(s) => s,
                _ => {
                    self.i -= 1;
                    return Err(self.syntax_error());
                }
            };
            return Ok(Statement::Set { name: if role { "role" } else { "session_authorization" }.into(), value });
        }
        if self.is_kw("time") && self.is_kw_at(1, "zone") {
            self.next();
            self.next();
            // SET TIME ZONE: a bare number is an ISO offset (hours east)
            let neg = self.eat_op("-");
            let value = match self.next() {
                Token::Integer(n) | Token::Float(n) => {
                    let h: f64 = n.parse().unwrap_or(0.0);
                    let h = if neg { -h } else { h };
                    let secs = (h * 3600.0).round() as i64;
                    let fmt = |s: i64| {
                        let a = s.abs();
                        let (hh, mm) = (a / 3600, a % 3600 / 60);
                        if mm == 0 { format!("{hh:02}") } else { format!("{hh:02}:{mm:02}") }
                    };
                    let east = if secs < 0 { format!("-{}", fmt(secs)) } else { format!("+{}", fmt(secs)) };
                    let west = if secs > 0 { format!("-{}", fmt(secs)) } else { format!("+{}", fmt(secs)) };
                    format!("<{east}>{west}")
                }
                Token::String(s) | Token::Word(s) | Token::QuotedIdent(s) => s,
                _ => return Err(self.syntax_error()),
            };
            return Ok(Statement::Set { name: "timezone".into(), value });
        }
        // SET NAMES ['name' | DEFAULT]
        if self.is_kw("names") && !matches!(self.peek_at(1), Token::Op(o) if o == "=") && !matches!(self.peek_at(1), Token::Dot) && !self.is_kw_at(1, "to") {
            self.next();
            if matches!(self.peek(), Token::String(_)) {
                return Ok(Statement::Set { name: "client_encoding".into(), value: self.sconst()? });
            }
            self.eat_kw("default");
            return Ok(Statement::Reset { name: Some("client_encoding".into()) });
        }
        // SET SCHEMA 'name'
        if self.is_kw("schema") && matches!(self.peek_at(1), Token::String(_)) {
            self.next();
            return Ok(Statement::Set { name: "search_path".into(), value: crate::pgcat::quote_identifier(&self.sconst()?) });
        }
        let mut name = self.label()?;
        while self.eat(&Token::Dot) {
            name.push('.');
            name.push_str(&self.label()?);
        }
        if !self.eat_kw("to") && !self.eat_op("=") {
            return Err(self.syntax_error());
        }
        let mut parts = Vec::new();
        loop {
            match self.peek().clone() {
                Token::Word(w) => parts.push(w),
                // flatten_set_variable_args(): a list of names
                Token::QuotedIdent(s) | Token::String(s) if ["search_path", "temp_tablespaces"].iter().any(|n| name.eq_ignore_ascii_case(n)) => parts.push(crate::pgcat::quote_identifier(&s)),
                Token::QuotedIdent(s) | Token::String(s) => parts.push(s),
                Token::Integer(s) | Token::Float(s) => parts.push(s),
                // NumericOnly
                _ if (self.is_op("-") || self.is_op("+")) && matches!(self.peek_at(1), Token::Integer(_) | Token::Float(_)) => {
                    let minus = self.is_op("-");
                    self.next();
                    if let Token::Integer(s) | Token::Float(s) = self.peek().clone() {
                        parts.push(if minus { format!("-{s}") } else { s });
                    }
                }
                _ => return Err(self.syntax_error()),
            }
            self.next();
            if !self.eat(&Token::Comma) {
                break;
            }
        }
        Ok(Statement::Set { name, value: parts.join(", ") })
    }

    /// CreateSchemaStmt
    fn create_schema(&mut self) -> PgResult<Statement> {
        let mut if_not_exists = false;
        if self.is_kw("if") && self.is_kw_at(1, "not") {
            self.next();
            self.next();
            self.expect_kw("exists")?;
            if_not_exists = true;
        }
        let name = if self.is_kw("authorization") { None } else { Some(self.ident()?) };
        let owner = if self.eat_kw("authorization") { Some(self.role_spec()?) } else { None };
        let mut elements = Vec::new();
        while self.is_kw("create") || self.is_kw("grant") {
            let loc = self.loc();
            if if_not_exists {
                return Err(crate::analyze::errpos(PgError::new(code::FEATURE_NOT_SUPPORTED, "CREATE SCHEMA IF NOT EXISTS cannot include schema elements"), loc.get()));
            }
            let start = self.toks[self.i].pos;
            self.first_name = None;
            let s = if self.is_kw("grant") { self.grant()? } else { self.create()? };
            // schema_stmt
            if !matches!(s, Statement::Grant(_) | Statement::CreateTable(_) | Statement::CreateView(_) | Statement::CreateIndex(_) | Statement::CreateSequence { .. } | Statement::CreateTrigger(_)) {
                self.i = self.toks.iter().position(|t| t.pos == start).map_or(self.i, |i| i + 1);
                return Err(self.syntax_error());
            }
            elements.push((s, self.first_name.unwrap_or(Loc::NONE)));
        }
        Ok(Statement::CreateSchema { name, owner, if_not_exists, elements })
    }

    /// TEMPORARY | TEMP | LOCAL ... | GLOBAL ...: OptTemp
    fn opt_temp(&mut self) -> bool {
        let temp = |p: &Self, i| p.is_kw_at(i, "temp") || p.is_kw_at(i, "temporary");
        if (self.is_kw("local") || self.is_kw("global")) && temp(self, 1) {
            self.next();
        }
        temp(self, 0) && { self.next(); true }
    }

    /// The name of something temporary: in pg_temp
    fn temp_name(name: &mut String, loc: Option<Loc>) -> PgResult<()> {
        match crate::names::explicit(name) {
            None => *name = crate::names::qualified(crate::names::TEMP, name),
            Some(s) if s == crate::names::TEMP || crate::names::is_temp(s) => {}
            Some(_) => return Err(crate::analyze::errpos(PgError::new("42P16", "cannot create temporary relation in non-temporary schema"), loc.and_then(|l| l.get()))),
        }
        Ok(())
    }

    fn create(&mut self) -> PgResult<Statement> {
        let k = self.i;
        self.expect_kw("create")?;
        let or_replace = self.is_kw("or") && self.is_kw_at(1, "replace");
        if or_replace {
            self.next();
            self.next();
        }
        let temp = self.opt_temp();
        let unlogged = self.eat_kw("unlogged");
        if temp && !(["view", "table", "sequence", "recursive"].iter().any(|w| self.is_kw(w)) && (!or_replace || self.is_kw("view") || self.is_kw("recursive"))) {
            return Err(self.syntax_error());
        }
        let after = self.i;
        self.i = k;
        self.first_name = None;
        let mut s = self.create_what(after)?;
        match &mut s {
            Statement::CreateMatView(c) => c.unlogged = unlogged,
            Statement::CreateTable(c) => c.unlogged = unlogged,
            _ => {}
        }
        if unlogged && matches!(&s, Statement::CreateTable(c) if c.partition_by.is_some()) {
            return Err(PgError::new(code::FEATURE_NOT_SUPPORTED, "partitioned tables cannot be unlogged"));
        }
        if temp {
            match &mut s {
                Statement::CreateTable(c) => Self::temp_name(&mut c.name, self.first_name)?,
                Statement::CreateView(c) => Self::temp_name(&mut c.name, self.first_name)?,
                Statement::CreateTableAs { name, .. } | Statement::CreateSequence { name, .. } => Self::temp_name(name, self.first_name)?,
                _ => {}
            }
        }
        Ok(s)
    }

    /// OnCommitOption
    fn on_commit(&mut self) -> PgResult<OnCommit> {
        if !(self.is_kw("on") && self.is_kw_at(1, "commit")) {
            return Ok(OnCommit::None);
        }
        self.next();
        self.next();
        if self.eat_kw("drop") {
            return Ok(OnCommit::Drop);
        }
        let o = if self.eat_kw("delete") { OnCommit::Delete } else { self.expect_kw("preserve")?; OnCommit::Preserve };
        self.expect_kw("rows")?;
        Ok(o)
    }

    /// The statement; what it makes starts at token `after`
    fn create_what(&mut self, after: usize) -> PgResult<Statement> {
        let start = self.toks[self.i].pos;
        let at = self.loc();
        self.expect_kw("create")?;
        let or_replace = if self.is_kw("or") && self.is_kw_at(1, "replace") {
            self.next();
            self.next();
            true
        } else {
            false
        };
        self.i = after;
        if self.is_kw("recursive") && self.is_kw_at(1, "view") {
            self.next();
            self.next();
            return self.create_view(or_replace, true);
        }
        if self.eat_kw("recursive") {
            return Err(self.syntax_error());
        }
        if self.eat_kw("view") {
            return self.create_view(or_replace, false);
        }
        if !or_replace && self.is_kw("materialized") && self.is_kw_at(1, "view") {
            self.next();
            self.next();
            return self.create_matview();
        }
        if self.is_kw("function") || self.is_kw("procedure") {
            return self.create_function(or_replace);
        }
        if self.is_kw("aggregate") {
            return self.create_aggregate(or_replace);
        }
        if self.is_kw("trigger") || (self.is_kw("constraint") && self.is_kw_at(1, "trigger")) {
            return self.create_trigger(or_replace, at);
        }
        if self.is_kw("tablespace") {
            return self.create_tablespace();
        }
        if self.is_kw("event") && self.is_kw_at(1, "trigger") {
            return self.create_event_trigger();
        }
        if self.is_kw("rule") {
            return self.create_rule(or_replace, start);
        }
        if or_replace {
            return Err(self.statement_not_implemented("CREATE OR REPLACE"));
        }
        if let Some(class) = self.op_object() {
            return self.create_op_object(class);
        }
        // CreateConversionStmt
        if self.is_kw("conversion") || (self.is_kw("default") && self.is_kw_at(1, "conversion")) {
            let default = self.eat_kw("default");
            self.next();
            let name = self.qualified_name()?;
            self.expect_kw("for")?;
            let from = self.sconst()?;
            self.expect_kw("to")?;
            let to = self.sconst()?;
            self.expect_kw("from")?;
            return Ok(Statement::CreateConversion { name, default, from, to, func: self.function_name()? });
        }
        if self.eat_kw("collation") {
            let if_not_exists = self.eat_kw("if");
            if if_not_exists {
                self.expect_kw("not")?;
                self.expect_kw("exists")?;
            }
            let name = self.qualified_name()?;
            let (mut defs, mut locs) = (vec![], vec![]);
            if self.eat_kw("from") {
                defs.push(DefElem { name: "from".into(), arg: Some(DefArg::String(self.qualified_name()?)) });
            } else {
                self.expect(&Token::LParen)?;
                loop {
                    locs.push(self.loc());
                    let name = self.label()?;
                    let arg = if self.eat_op("=") { Some(self.def_arg()?) } else { None };
                    defs.push(DefElem { name, arg });
                    if !self.eat(&Token::Comma) {
                        break;
                    }
                }
                self.expect(&Token::RParen)?;
            }
            return Ok(Statement::CreateCollation { name, defs, locs, if_not_exists });
        }
        if let Some(class) = self.text_search()? {
            return Ok(Statement::CreateTsObject { class, name: self.qualified_name()?, defs: self.definition()? });
        }
        if self.is_kw("operator") && !matches!(self.peek_at(1), Token::Word(w) if matches!(w.as_str(), "class" | "family") && self.peek_at(2) != &Token::Dot) {
            self.next();
            let name = self.any_operator()?;
            return Ok(Statement::CreateOperator { name, defs: self.definition()? });
        }
        if self.is_kw("cast") && self.peek_at(1) == &Token::LParen {
            self.next();
            let (source, target) = self.cast_types()?;
            let (mut func, mut inout) = (None, false);
            if self.eat_kw("without") {
                self.expect_kw("function")?;
            } else {
                self.expect_kw("with")?;
                inout = self.eat_kw("inout");
                if !inout {
                    self.expect_kw("function")?;
                    func = Some(self.function_with_argtypes(RoutineKind::Function)?);
                }
            }
            let context = if !self.eat_kw("as") {
                'e'
            } else if self.eat_kw("implicit") {
                'i'
            } else {
                self.expect_kw("assignment")?;
                'a'
            };
            return Ok(Statement::CreateCast(Box::new(CastStmt { source, target, func, inout, context })));
        }
        if self.eat_kw("policy") {
            return self.create_policy();
        }
        if self.eat_kw("publication") {
            return self.create_publication();
        }
        if self.eat_kw("subscription") {
            return self.create_subscription();
        }
        if self.eat_kw("statistics") {
            return self.create_statistics();
        }
        if let Some(s) = self.create_role()? {
            return Ok(s);
        }
        if self.eat_kw("schema") {
            return self.create_schema();
        }
        if self.eat_kw("type") {
            return self.create_type();
        }
        if self.eat_kw("domain") {
            return self.create_domain();
        }
        let unique = self.eat_kw("unique");
        if self.eat_kw("index") {
            return self.create_index(unique);
        }
        if !unique && self.eat_kw("sequence") {
            let mut if_not_exists = false;
            if self.is_kw("if") && self.is_kw_at(1, "not") {
                self.next();
                self.next();
                self.expect_kw("exists")?;
                if_not_exists = true;
            }
            let name = self.qualified_name()?;
            let mut options = Vec::new();
            while let Some(o) = self.seq_opt_elem()? {
                options.push(o);
            }
            // rustyelephant extension, in stored definitions: the comment
            let comment = if self.eat_kw("comment") { Some(self.sconst()?) } else { None };
            return Ok(Statement::CreateSequence { name, if_not_exists, options, comment });
        }
        if !unique && let Some(s) = self.create_foreign()? {
            return Ok(s);
        }
        let foreign = !unique && self.is_kw("foreign") && self.is_kw_at(1, "table");
        if foreign {
            self.next();
        }
        (self.column_options, self.column_key) = (vec![], None);
        if unique || !self.eat_kw("table") {
            return Err(self.statement_not_implemented(if unique { "CREATE UNIQUE" } else { "CREATE" }));
        }
        let mut if_not_exists = false;
        if self.is_kw("if") {
            self.next();
            self.expect_kw("not")?;
            self.expect_kw("exists")?;
            if_not_exists = true;
        }
        let name_loc = self.loc();
        let name = self.qualified_name()?;
        if self.is_kw("with") || self.is_kw("without") {
            // (of CREATE TABLE AS: a table without columns has parentheses)
            let options = self.table_options()?;
            return self.create_table_as(name, if_not_exists, vec![], options);
        }
        if self.is_kw("as") || self.is_kw("tablespace") || (self.is_kw("on") && self.is_kw_at(1, "commit")) {
            return self.create_table_as(name, if_not_exists, vec![], vec![]);
        }
        // create_as_target: name (col, ...) AS ... -- a list of bare names
        // is a CREATE TABLE AS column list, not column definitions
        {
            let mut k = 1;
            while matches!(self.peek_at(k), Token::Word(_) | Token::QuotedIdent(_)) && matches!(self.peek_at(k + 1), Token::Comma | Token::RParen) {
                k += 2;
                if self.peek_at(k - 1) == &Token::RParen {
                    if self.peek() == &Token::LParen {
                        let columns = self.paren_ident_list()?;
                        let options = self.table_options()?;
                        if self.is_kw("as") || self.is_kw("on") || self.is_kw("tablespace") {
                            return self.create_table_as(name, if_not_exists, columns, options);
                        }
                        return Err(self.syntax_error());
                    }
                    break;
                }
            }
        }
        let mut of = None;
        if self.is_kw("partition") && self.is_kw_at(1, "of") {
            self.next();
            self.next();
            let loc = self.loc();
            of = Some((self.qualified_name()?, loc));
        }
        let mut of_type = None;
        if of.is_none() && self.eat_kw("of") {
            let loc = self.loc();
            of_type = Some(TypeName { name: self.qualified_name()?, typmod: None, scale: None, loc });
        }
        let typeless = of.is_some() || of_type.is_some();
        let list = !typeless || self.peek() == &Token::LParen;
        if list {
            self.expect(&Token::LParen)?;
        }
        let mut columns = Vec::new();
        let mut constraints = Vec::new();
        let mut likes = Vec::new();
        // OptTableElementList may be empty
        if typeless && list && self.peek() == &Token::RParen {
            return Err(self.syntax_error());
        }
        while list && self.peek() != &Token::RParen {
            if self.is_kw("constraint") || self.is_kw("primary") || self.is_kw("unique") || self.is_kw("check") || self.is_kw("foreign") || self.is_kw("not") || self.at_exclude() {
                constraints.push(self.table_constraint()?);
            } else if !typeless && self.is_kw("like") {
                likes.push(self.like_clause(columns.len())?);
            } else if typeless {
                columns.push(self.column_options(&name)?);
            } else {
                columns.push(self.column_def(&name)?);
            }
            if !self.eat(&Token::Comma) {
                break;
            }
            if self.peek() == &Token::RParen {
                return Err(self.syntax_error());
            }
        }
        if list {
            self.expect(&Token::RParen)?;
        }
        let end = self.toks[self.i].pos;
        let source = self.sql[start..end].trim().to_string();
        let mut inherits = Vec::new();
        if !typeless && self.eat_kw("inherits") {
            self.expect(&Token::LParen)?;
            loop {
                let loc = self.loc();
                inherits.push((self.qualified_name()?, loc));
                if !self.eat(&Token::Comma) {
                    break;
                }
            }
            self.expect(&Token::RParen)?;
        }
        // rustyelephant extension, in stored definitions
        let mut parents = Vec::new();
        if self.is_kw("parents") && self.peek_at(1) == &Token::LParen {
            self.next();
            self.next();
            loop {
                parents.push(self.oid()?);
                if !self.eat(&Token::Comma) {
                    break;
                }
            }
            self.expect(&Token::RParen)?;
        }
        let typed = if self.eat_kw("typed") { self.oid()? } else { 0 };
        let bound = if of.is_some() || (!parents.is_empty() && (self.is_kw("for") || self.is_kw("default"))) { Some(self.partition_bound()?) } else { None };
        let mut foreign = if foreign {
            let f = self.foreign_clause()?;
            if let Some((what, loc)) = &self.column_key {
                return Err(errpos_loc(PgError::new(code::FEATURE_NOT_SUPPORTED, format!("{what} constraints are not supported on foreign tables")), *loc));
            }
            Some(f)
        } else {
            None
        };
        let partition_by = if self.is_kw("partition") && self.is_kw_at(1, "by") { Some(self.partition_spec()?) } else { None };
        self.access_method()?;
        // rustyelephant extension, in stored definitions: COMMENTS (TABLE
        // 'x', COLUMN "c" 'y', CONSTRAINT "n" 'z', INDEX "i" 'w')
        let mut comments = Vec::new();
        if self.eat_kw("comments") {
            use crate::catalog::CommentTarget as T;
            self.expect(&Token::LParen)?;
            loop {
                let target = if self.eat_kw("table") {
                    T::Table
                } else if self.eat_kw("column") {
                    T::Column(self.ident()?)
                } else if self.eat_kw("constraint") {
                    T::Constraint(self.ident()?)
                } else {
                    self.expect_kw("index")?;
                    T::Index(self.ident()?)
                };
                comments.push((target, self.sconst()?));
                if !self.eat(&Token::Comma) {
                    break;
                }
            }
            self.expect(&Token::RParen)?;
        }
        if partition_by.is_some() && self.is_kw("with") && self.peek_at(1) == &Token::LParen && self.peek_at(2) != &Token::RParen {
            self.table_options()?;
            return Err(PgError::new(code::WRONG_OBJECT_TYPE, "cannot specify storage parameters for a partitioned table").with_hint("Specify storage parameters for its leaf partitions instead."));
        }
        let options = self.table_options()?;
        // rustyelephant extension, in stored definitions
        let replident = if self.is_replica_identity() {
            Some(match self.next() {
                Token::Word(w) if w == "full" => 'f',
                Token::Word(w) if w == "nothing" => 'n',
                _ => 'i',
            })
        } else {
            None
        };
        if self.eat_kw("foreign") {
            let stored = crate::foreign::ForeignTable::read(&self.sconst()?);
            foreign = Some(Box::new(crate::ast::ForeignClause { server: String::new(), options: vec![], columns: vec![], stored }));
        }
        let on_commit = self.on_commit()?;
        let tablespace = self.opt_tablespace()?;
        // the last of them: the query of a materialized view
        let matview = if self.eat_kw("materialized") {
            let empty = self.eat_kw("empty");
            self.expect_kw("as")?;
            let (q, sql) = self.query_with_text()?;
            Some(Box::new((q, sql, !empty)))
        } else {
            None
        };
        Ok(Statement::CreateTable(CreateTableStmt { name, loc: name_loc, on_commit, unlogged: false, foreign, if_not_exists, columns, constraints, source, comments, likes, inherits, of, of_type, typed, bound, partition_by, parents, options, tablespace, replident, matview }))
    }

    /// ColId or DEFAULT
    fn word_or_default(&mut self) -> PgResult<String> {
        if self.eat_kw("default") { Ok("default".into()) } else { self.ident() }
    }

    /// TableLikeClause
    fn like_clause(&mut self, at: usize) -> PgResult<LikeClause> {
        self.next();
        let loc = self.loc();
        let table = self.qualified_name()?;
        let mut options = 0;
        while self.is_kw("including") || self.is_kw("excluding") {
            let on = self.eat_kw("including");
            if !on {
                self.next();
            }
            use crate::like::*;
            let o = [("comments", COMMENTS), ("compression", COMPRESSION), ("constraints", CONSTRAINTS), ("defaults", DEFAULTS), ("generated", GENERATED), ("identity", IDENTITY), ("indexes", INDEXES), ("statistics", STATISTICS), ("storage", STORAGE), ("all", ALL)];
            let Some((_, o)) = o.iter().find(|(k, _)| self.is_kw(k)) else { return Err(self.syntax_error()) };
            self.next();
            if on { options |= o } else { options &= !o }
        }
        Ok(LikeClause { at, table, loc, options })
    }

    fn oid(&mut self) -> PgResult<u32> {
        match self.next() {
            Token::Integer(s) | Token::Float(s) => s.parse::<u32>().map_err(|_| self.syntax_error()),
            _ => Err(self.syntax_error()),
        }
    }

    /// PartitionSpec: PARTITION BY strategy (part_params)
    fn partition_spec(&mut self) -> PgResult<PartitionSpec> {
        let loc = self.loc();
        self.expect_kw("partition")?;
        self.expect_kw("by")?;
        let strategy_loc = self.loc();
        let strategy = self.ident()?;
        // parsePartitionStrategy()
        let strategy = match strategy.to_lowercase().as_str() {
            "list" => 'l',
            "range" => 'r',
            "hash" => 'h',
            _ => return Err(errpos_loc(PgError::new(code::INVALID_PARAMETER_VALUE, format!("unrecognized partitioning strategy \"{strategy}\"")), strategy_loc)),
        };
        self.expect(&Token::LParen)?;
        let mut keys = Vec::new();
        loop {
            let loc = self.loc();
            let (mut name, mut expr) = (None, None);
            if self.peek() == &Token::LParen {
                self.next();
                expr = Some(self.expr()?);
                self.expect(&Token::RParen)?;
            } else {
                // a ColId, or func_expr_windowless
                let at = self.i;
                let column = self.ident();
                if column.is_ok() && !matches!(self.peek(), Token::LParen | Token::Dot) {
                    name = column.ok();
                } else {
                    self.i = at;
                    let e = self.expr()?;
                    if !matches!(e, Expr::Func { .. }) && !matches!(self.toks[at].tok, Token::Word(_)) {
                        self.i = at;
                        return Err(self.syntax_error());
                    }
                    expr = Some(e);
                }
            }
            let collation = self.collate()?.map(|c| c.name);
            let opclass = if matches!(self.peek(), Token::Comma | Token::RParen) { None } else { Some(self.qualified_name()?) };
            keys.push(PartElem { name, expr, collation, opclass, loc });
            if !self.eat(&Token::Comma) {
                break;
            }
        }
        self.expect(&Token::RParen)?;
        Ok(PartitionSpec { strategy, keys, loc })
    }

    /// PartitionBoundSpec
    fn partition_bound(&mut self) -> PgResult<BoundSpec> {
        let loc = self.loc();
        if self.eat_kw("default") {
            return Ok(BoundSpec { kind: BoundKind::Default, loc });
        }
        self.expect_kw("for")?;
        self.expect_kw("values")?;
        let loc = self.loc();
        let list = |p: &mut Self| -> PgResult<Vec<Expr>> {
            p.expect(&Token::LParen)?;
            let l = p.expr_list()?;
            p.expect(&Token::RParen)?;
            Ok(l)
        };
        if self.eat_kw("in") {
            return Ok(BoundSpec { kind: BoundKind::List(list(self)?), loc });
        }
        if self.eat_kw("from") {
            let lower = list(self)?;
            self.expect_kw("to")?;
            return Ok(BoundSpec { kind: BoundKind::Range(lower, list(self)?), loc });
        }
        self.expect_kw("with")?;
        self.expect(&Token::LParen)?;
        let (mut modulus, mut remainder) = (None, None);
        loop {
            let at = self.loc();
            let name = self.label()?;
            let v = match self.next() {
                Token::Integer(s) => s.parse::<i32>().map_err(|_| self.syntax_error())?,
                _ => {
                    self.i -= 1;
                    return Err(self.syntax_error());
                }
            };
            let slot = match name.as_str() {
                "modulus" => &mut modulus,
                "remainder" => &mut remainder,
                _ => return Err(errpos_loc(PgError::new(code::SYNTAX_ERROR, format!("unrecognized hash partition bound specification \"{name}\"")), at)),
            };
            if slot.replace(v).is_some() {
                return Err(errpos_loc(PgError::new("42710", format!("{name} for hash partition provided more than once")), at));
            }
            if !self.eat(&Token::Comma) {
                break;
            }
        }
        self.expect(&Token::RParen)?;
        let need = |v: Option<i32>, what: &str| v.ok_or_else(|| errpos_loc(PgError::new(code::SYNTAX_ERROR, format!("{what} for hash partition must be specified")), loc));
        let modulus = need(modulus, "modulus")?;
        Ok(BoundSpec { kind: BoundKind::Hash { modulus, remainder: need(remainder, "remainder")? }, loc })
    }

    /// rustyelephant extension, in stored definitions: INHERITED n [NOT LOCAL]
    fn inherited(&mut self) -> PgResult<Inherited> {
        if !self.is_kw("inherited") || !matches!(self.peek_at(1), Token::Integer(_)) {
            return Ok(Inherited::default());
        }
        self.next();
        let count = self.oid()? as u16;
        let local = !(self.is_kw("not") && self.is_kw_at(1, "local"));
        if !local {
            self.next();
            self.next();
        }
        Ok(Inherited { count, local })
    }

    /// OptWith: WITH reloptions, or WITHOUT OIDS
    fn table_options(&mut self) -> PgResult<Vec<crate::reloptions::RelOption>> {
        if self.is_kw("without") && self.is_kw_at(1, "oids") {
            self.next();
            self.next();
            return Ok(vec![]);
        }
        if !self.is_kw("with") || self.peek_at(1) != &Token::LParen {
            return Ok(vec![]);
        }
        self.next();
        let options = self.rel_options()?;
        crate::reloptions::check_table_options(&options)?;
        Ok(options)
    }

    /// COLLATE any_name, if that comes next
    fn collate(&mut self) -> PgResult<Option<Collate>> {
        let loc = self.loc();
        Ok(if self.eat_kw("collate") { Some(Collate { name: self.qualified_name()?, loc }) } else { None })
    }

    /// What follows SET STATISTICS (None: DEFAULT)
    fn index_action(&mut self) -> PgResult<Option<AlterIndexAction>> {
        if (self.is_kw("set") || self.is_kw("reset")) && self.peek_at(1) == &Token::LParen {
            let reset = self.is_kw("reset");
            self.next();
            return Ok(Some(AlterIndexAction::Options { options: self.rel_options()?, reset }));
        }
        if self.is_kw("set") && self.is_kw_at(1, "tablespace") {
            self.next();
            self.next();
            return Ok(Some(AlterIndexAction::Tablespace(self.ident()?)));
        }
        if !self.eat_kw("alter") {
            return Ok(None);
        }
        self.eat_kw("column");
        let column = if matches!(self.peek(), Token::Integer(_)) { Ok(self.column_number()?) } else { Err(self.ident()?) };
        self.expect_kw("set")?;
        self.expect_kw("statistics")?;
        Ok(Some(AlterIndexAction::Statistics { column, target: self.statistics_target()? }))
    }

    /// The column of an index, by its number
    fn column_number(&mut self) -> PgResult<i64> {
        let loc = self.loc();
        let Token::Integer(n) = self.next() else {
            self.i -= 1;
            return Err(self.syntax_error());
        };
        let column: i64 = n.parse().unwrap_or(0);
        if !(1..=32767).contains(&column) {
            return Err(crate::analyze::errpos(PgError::new(code::INVALID_PARAMETER_VALUE, "column number must be in range from 1 to 32767"), loc.get()));
        }
        Ok(column)
    }

    fn statistics_target(&mut self) -> PgResult<Option<i64>> {
        if self.eat_kw("default") {
            return Ok(None);
        }
        let minus = self.eat_op("-");
        let Token::Integer(n) = self.next() else {
            self.i -= 1;
            return Err(self.syntax_error());
        };
        let n: i64 = n.parse().map_err(|_| self.syntax_error())?;
        Ok(Some(if minus { -n } else { n }))
    }

    /// reloptions: '(' reloption_list ')'
    fn rel_options(&mut self) -> PgResult<Vec<crate::reloptions::RelOption>> {
        self.expect(&Token::LParen)?;
        let mut options = Vec::new();
        loop {
            let (mut namespace, mut name) = (None, self.label()?);
            if self.eat(&Token::Dot) {
                namespace = Some(std::mem::replace(&mut name, self.label()?));
            }
            let value = if self.eat_op("=") {
                let sign = if self.eat_op("-") { "-" } else { "" };
                match self.next() {
                    Token::Word(s) | Token::QuotedIdent(s) | Token::String(s) if sign.is_empty() => Some(s),
                    Token::Integer(s) | Token::Float(s) => Some(format!("{sign}{s}")),
                    _ => return Err(self.syntax_error()),
                }
            } else {
                None
            };
            options.push(crate::reloptions::RelOption { namespace, name, value });
            if !self.eat(&Token::Comma) {
                break;
            }
        }
        self.expect(&Token::RParen)?;
        Ok(options)
    }

    /// opt_unique_null_treatment
    fn null_treatment(&mut self) -> PgResult<bool> {
        if !self.is_kw("nulls") || !(self.is_kw_at(1, "distinct") || self.is_kw_at(1, "not")) {
            return Ok(false);
        }
        self.next();
        let not = self.eat_kw("not");
        self.expect_kw("distinct")?;
        Ok(not)
    }

    /// opt_definition and opt_reloptions of an index
    fn index_options(&mut self) -> PgResult<Vec<crate::reloptions::RelOption>> {
        if self.is_kw("with") && self.peek_at(1) == &Token::LParen {
            self.next();
            return self.rel_options();
        }
        Ok(vec![])
    }

    /// opt_c_include and opt_definition of a key constraint
    fn key_tail(&mut self, nulls_not_distinct: bool) -> PgResult<IndexTail> {
        let mut include = Vec::new();
        if self.eat_kw("include") {
            include = self.paren_ident_list()?.into_iter().map(|n| IndexElem { name: Some(n), ..Default::default() }).collect();
        }
        Ok(IndexTail { include, nulls_not_distinct, with: self.index_options()?, tablespace: self.index_tablespace()?, replident: false, clustered: false })
    }

    /// OptTableSpace
    fn opt_tablespace(&mut self) -> PgResult<Option<String>> {
        if self.eat_kw("tablespace") { self.ident().map(Some) } else { Ok(None) }
    }

    /// OptConsTableSpace: USING INDEX TABLESPACE name (in stored definitions
    /// without the first two words)
    fn index_tablespace(&mut self) -> PgResult<Option<String>> {
        if self.is_kw("using") && self.is_kw_at(1, "index") && self.is_kw_at(2, "tablespace") {
            self.next();
            self.next();
            return self.opt_tablespace();
        }
        let stored = matches!(self.peek_at(1), Token::QuotedIdent(n) if crate::pgtype::token_oid(n).is_some());
        if self.is_kw("tablespace") && stored { self.opt_tablespace() } else { Ok(None) }
    }

    /// rustyelephant extension, in stored definitions
    fn is_replica_identity(&mut self) -> bool {
        let is = self.is_kw("replica") && self.is_kw_at(1, "identity");
        if is {
            self.next();
            self.next();
        }
        is
    }

    /// ExistingIndex
    fn existing_index(&mut self) -> PgResult<Option<String>> {
        if !self.is_kw("using") || !self.is_kw_at(1, "index") {
            return Ok(None);
        }
        self.next();
        self.next();
        self.ident().map(Some)
    }

    /// [CONSTRAINT name] PRIMARY KEY (cols) | UNIQUE (cols)
    fn table_constraint(&mut self) -> PgResult<TableConstraint> {
        let loc = self.loc();
        let name = if self.eat_kw("constraint") { Some(self.ident()?) } else { None };
        if self.eat_kw("primary") {
            self.expect_kw("key")?;
            if let Some(i) = self.existing_index()? {
                let mut tc = TableConstraint { name, loc, primary: true, using_index: Some(i), ..Default::default() };
                self.constraint_attrs(&mut tc, "PRIMARY KEY constraints", true)?;
                return Ok(tc);
            }
            let (columns, period) = self.key_columns()?;
            let mut tail = self.key_tail(false)?;
            let parent = self.parent_index()?;
            let invalid = self.eat_kw("invalid");
            tail.replident = self.is_replica_identity();
            tail.clustered = self.eat_kw("clustered");
            let mut tc = TableConstraint { name, loc, primary: true, columns, period, parent, invalid, tail, ..Default::default() };
            self.constraint_attrs(&mut tc, "PRIMARY KEY constraints", true)?;
            return Ok(tc);
        }
        if self.eat_kw("unique") {
            if let Some(i) = self.existing_index()? {
                let mut tc = TableConstraint { name, loc, using_index: Some(i), ..Default::default() };
                self.constraint_attrs(&mut tc, "UNIQUE constraints", true)?;
                return Ok(tc);
            }
            let nulls = self.null_treatment()?;
            let (columns, period) = self.key_columns()?;
            let tail = self.key_tail(nulls)?;
            let mut tc = TableConstraint { name, loc, columns, period, tail, parent: self.parent_index()?, ..Default::default() };
            self.constraint_attrs(&mut tc, "UNIQUE constraints", true)?;
            return Ok(tc);
        }
        if self.is_kw("not") && self.is_kw_at(1, "null") {
            self.next();
            self.next();
            let loc = self.loc();
            let mut tc = TableConstraint { name, not_null: true, columns: vec![self.ident()?], ..Default::default() };
            self.constraint_attrs(&mut tc, "not-null constraints", false)?;
            tc.loc = loc;
            return Ok(tc);
        }
        if self.is_kw("check") {
            let loc = self.loc();
            self.next();
            let mut tc = TableConstraint { name, loc, check: Some(self.paren_expr()?), ..Default::default() };
            let (what, fk) = if tc.fk.is_some() { ("FOREIGN KEY constraints", true) } else { ("CHECK constraints", false) };
            self.constraint_attrs(&mut tc, what, fk)?;
            tc.inherited = self.inherited()?;
            return Ok(tc);
        }
        if self.is_kw("foreign") {
            let loc = self.loc();
            self.next();
            self.expect_kw("key")?;
            let (columns, period) = self.period_columns()?;
            self.expect_kw("references")?;
            let fk = self.references_tail(true)?;
            let mut tc = TableConstraint { name, loc, columns, period, fk: Some(fk), ..Default::default() };
            let (what, fk) = if tc.fk.is_some() { ("FOREIGN KEY constraints", true) } else { ("CHECK constraints", false) };
            self.constraint_attrs(&mut tc, what, fk)?;
            return Ok(tc);
        }
        if self.eat_kw("exclude") {
            let mut tc = TableConstraint { name, loc, ..Default::default() };
            // rustyelephant extension, in stored definitions
            if self.is_kw("columns") && self.peek_at(1) == &Token::LParen {
                self.next();
                self.next();
                while !self.eat(&Token::RParen) {
                    tc.columns.push(self.ident()?);
                    self.eat(&Token::Comma);
                }
                tc.excluded = true;
                tc.parent = self.parent_index()?;
            } else {
                let method = if self.eat_kw("using") { self.ident()? } else { String::new() };
                let elems = self.index_elems(true)?;
                let tail = self.key_tail(false)?;
                let pred = if self.eat_kw("where") { Some(self.paren_expr()?) } else { None };
                tc.exclude = Some(Box::new(CreateIndexStmt { name: None, table: String::new(), method, elems, pred, unique: false, if_not_exists: false, only: false, parent: 0, invalid: false, period: false, tail }));
            }
            self.constraint_attrs(&mut tc, "EXCLUDE constraints", true)?;
            return Ok(tc);
        }
        Err(self.syntax_error())
    }

    /// An EXCLUDE constraint, not a column of this name
    fn at_exclude(&self) -> bool {
        self.is_kw("exclude") && (self.peek_at(1) == &Token::LParen || self.is_kw_at(1, "using") || (self.is_kw_at(1, "columns") && self.peek_at(2) == &Token::LParen))
    }

    /// '(' columnList opt_without_overlaps ')'
    fn key_columns(&mut self) -> PgResult<(Vec<String>, bool)> {
        self.expect(&Token::LParen)?;
        let mut v = vec![self.ident()?];
        while self.eat(&Token::Comma) {
            v.push(self.ident()?);
        }
        let period = self.eat_kw("without");
        if period {
            self.expect_kw("overlaps")?;
        }
        self.expect(&Token::RParen)?;
        Ok((v, period))
    }

    /// '(' columnList optionalPeriodName ')'
    fn period_columns(&mut self) -> PgResult<(Vec<String>, bool)> {
        self.expect(&Token::LParen)?;
        let mut v = vec![self.ident()?];
        let mut period = false;
        while !period && self.eat(&Token::Comma) {
            period = self.is_kw("period") && !matches!(self.peek_at(1), Token::Comma | Token::RParen);
            if period {
                self.next();
            }
            v.push(self.ident()?);
        }
        self.expect(&Token::RParen)?;
        Ok((v, period))
    }

    /// rustyelephant extension, in stored definitions: PARENT oid
    fn parent_index(&mut self) -> PgResult<u32> {
        if !self.is_kw("parent") || !matches!(self.peek_at(1), Token::Integer(_)) {
            return Ok(0);
        }
        self.next();
        self.oid()
    }

    fn paren_expr(&mut self) -> PgResult<Expr> {
        self.expect(&Token::LParen)?;
        let e = self.expr()?;
        self.expect(&Token::RParen)?;
        Ok(e)
    }

    /// REFERENCES qualified_name opt_column_list key_match key_actions
    /// (after REFERENCES)
    fn references_tail(&mut self, table: bool) -> PgResult<ForeignKeyDef> {
        let ref_table = self.qualified_name()?;
        let (ref_columns, period) = match self.peek() {
            Token::LParen if table => self.period_columns()?,
            Token::LParen => (self.paren_ident_list()?, false),
            _ => (vec![], false),
        };
        let mut fk = ForeignKeyDef { ref_table, ref_columns, period, match_full: false, on_delete: FkAction::NoAction, on_update: FkAction::NoAction, del_set_cols: None };
        let match_at = self.loc();
        if self.eat_kw("match") {
            if self.eat_kw("full") {
                fk.match_full = true;
            } else if self.is_kw("partial") {
                return Err(errpos_loc(PgError::new(code::FEATURE_NOT_SUPPORTED, "MATCH PARTIAL not yet implemented"), match_at));
            } else {
                self.expect_kw("simple")?;
            }
        }
        let mut seen_del = false;
        let mut seen_upd = false;
        while self.is_kw("on") && (self.is_kw_at(1, "delete") || self.is_kw_at(1, "update")) {
            let on_at = self.loc();
            self.next();
            let del = self.eat_kw("delete");
            if !del {
                self.next();
            }
            if (del && seen_del) || (!del && seen_upd) {
                return Err(self.syntax_error());
            }
            let at = on_at;
            let action = if self.eat_kw("no") {
                self.expect_kw("action")?;
                FkAction::NoAction
            } else if self.eat_kw("restrict") {
                FkAction::Restrict
            } else if self.eat_kw("cascade") {
                FkAction::Cascade
            } else {
                self.expect_kw("set")?;
                let a = if self.eat_kw("null") {
                    FkAction::SetNull
                } else {
                    self.expect_kw("default")?;
                    FkAction::SetDefault
                };
                if self.peek() == &Token::LParen {
                    let cols = self.paren_ident_list()?;
                    if !del {
                        let what = if a == FkAction::SetNull { "SET NULL" } else { "SET DEFAULT" };
                        return Err(errpos_loc(PgError::new(code::FEATURE_NOT_SUPPORTED, format!("a column list with {what} is only supported for ON DELETE actions")), at));
                    }
                    fk.del_set_cols = Some(cols);
                }
                a
            };
            if del {
                fk.on_delete = action;
                seen_del = true;
            } else {
                fk.on_update = action;
                seen_upd = true;
            }
        }
        Ok(fk)
    }

    /// ConstraintAttributeSpec and processCASbits(): [NOT] DEFERRABLE,
    /// INITIALLY DEFERRED | IMMEDIATE, NOT VALID, NO INHERIT, [NOT] ENFORCED
    /// `what` has them; can it be deferrable? Which there were
    fn constraint_attrs(&mut self, tc: &mut TableConstraint, what: &str, can_defer: bool) -> PgResult<u32> {
        let start = self.loc();
        let mut bits = 0u32;
        loop {
            let at = self.loc();
            let b = if self.is_kw("not") && self.is_kw_at(1, "deferrable") {
                CAS_NOT_DEFERRABLE
            } else if self.is_kw("deferrable") {
                CAS_DEFERRABLE
            } else if self.is_kw("initially") && self.is_kw_at(1, "immediate") {
                CAS_INITIALLY_IMMEDIATE
            } else if self.is_kw("initially") && self.is_kw_at(1, "deferred") {
                CAS_INITIALLY_DEFERRED
            } else if self.is_kw("not") && self.is_kw_at(1, "valid") {
                CAS_NOT_VALID
            } else if self.is_kw("no") && self.is_kw_at(1, "inherit") {
                CAS_NO_INHERIT
            } else if self.is_kw("not") && self.is_kw_at(1, "enforced") {
                CAS_NOT_ENFORCED
            } else if self.is_kw("enforced") {
                CAS_ENFORCED
            } else {
                break;
            };
            self.next();
            if b != CAS_DEFERRABLE && b != CAS_ENFORCED {
                self.next();
            }
            let n = bits | b;
            if n & (CAS_NOT_DEFERRABLE | CAS_INITIALLY_DEFERRED) == (CAS_NOT_DEFERRABLE | CAS_INITIALLY_DEFERRED) {
                return Err(errpos_loc(PgError::new(code::SYNTAX_ERROR, "constraint declared INITIALLY DEFERRED must be DEFERRABLE"), at));
            }
            if n & (CAS_NOT_DEFERRABLE | CAS_DEFERRABLE) == (CAS_NOT_DEFERRABLE | CAS_DEFERRABLE) || n & (CAS_INITIALLY_IMMEDIATE | CAS_INITIALLY_DEFERRED) == (CAS_INITIALLY_IMMEDIATE | CAS_INITIALLY_DEFERRED) || n & (CAS_NOT_ENFORCED | CAS_ENFORCED) == (CAS_NOT_ENFORCED | CAS_ENFORCED) {
                return Err(errpos_loc(PgError::new(code::SYNTAX_ERROR, "conflicting constraint properties"), at));
            }
            bits = n;
        }
        let trigger = what == "constraint triggers" || ["PRIMARY KEY constraints", "UNIQUE constraints", "EXCLUDE constraints"].contains(&what);
        let bad = |how: &str| Err(errpos_loc(PgError::new(code::FEATURE_NOT_SUPPORTED, format!("{what} cannot be marked {how}")), start));
        if bits & (CAS_DEFERRABLE | CAS_INITIALLY_DEFERRED) != 0 {
            if !can_defer {
                return bad("DEFERRABLE");
            }
            tc.deferrable = true;
        }
        if bits & CAS_INITIALLY_DEFERRED != 0 {
            tc.initially_deferred = true;
        }
        if bits & CAS_NOT_VALID != 0 {
            if trigger {
                return bad("NOT VALID");
            }
            tc.not_valid = true;
        }
        if bits & CAS_NO_INHERIT != 0 {
            if can_defer && what != ALTERED {
                return bad("NO INHERIT");
            }
            tc.no_inherit = true;
        }
        if bits & CAS_NOT_ENFORCED != 0 && trigger {
            return bad("NOT ENFORCED");
        }
        if bits & CAS_NOT_ENFORCED != 0 {
            tc.enforced = false;
            tc.not_valid = true;
        }
        Ok(bits)
    }

    /// CreateTrigStmt, after CREATE [OR REPLACE]
    /// CreateEventTrigStmt, behind CREATE
    fn create_event_trigger(&mut self) -> PgResult<Statement> {
        self.expect_kw("event")?;
        self.expect_kw("trigger")?;
        let name = self.ident()?;
        self.expect_kw("on")?;
        let event = self.label()?;
        let mut when = vec![];
        if self.eat_kw("when") {
            loop {
                let var = self.ident()?;
                self.expect_kw("in")?;
                self.expect(&Token::LParen)?;
                let mut list = vec![self.sconst()?];
                while self.eat(&Token::Comma) {
                    list.push(self.sconst()?);
                }
                self.expect(&Token::RParen)?;
                when.push((var, list));
                if !self.eat_kw("and") {
                    break;
                }
            }
        }
        self.expect_kw("execute")?;
        if !self.eat_kw("function") {
            self.expect_kw("procedure")?;
        }
        let func = self.qualified_name()?;
        self.expect(&Token::LParen)?;
        self.expect(&Token::RParen)?;
        Ok(Statement::EventTrigger(Box::new(crate::ast::EventTriggerStmt { name, cmd: crate::ast::EventTriggerCmd::Create { event, when, func } })))
    }

    /// CreateTableSpaceStmt
    fn create_tablespace(&mut self) -> PgResult<Statement> {
        self.next();
        let name = self.ident()?;
        let owner = if self.eat_kw("owner") { Some(self.role_spec()?) } else { None };
        self.expect_kw("location")?;
        let location = self.sconst()?;
        let options = if self.eat_kw("with") { self.rel_options()? } else { vec![] };
        Ok(Statement::Tablespace(Box::new(crate::ast::TablespaceStmt { name, cmd: crate::ast::TablespaceCmd::Create { owner, location, options } })))
    }

    /// AlterTableSpaceOptionsStmt and what else is behind ALTER TABLESPACE
    fn alter_tablespace(&mut self) -> PgResult<Statement> {
        use crate::ast::TablespaceCmd as T;
        self.next();
        let name = self.ident()?;
        let cmd = if self.eat_kw("rename") {
            self.expect_kw("to")?;
            T::Rename(self.ident()?)
        } else if self.eat_kw("owner") {
            self.expect_kw("to")?;
            T::Owner(self.role_spec()?)
        } else {
            let reset = self.eat_kw("reset");
            if !reset {
                self.expect_kw("set")?;
            }
            T::Options { options: self.rel_options()?, reset }
        };
        Ok(Statement::Tablespace(Box::new(crate::ast::TablespaceStmt { name, cmd })))
    }

    /// AlterTableStmt: ALL IN TABLESPACE name [OWNED BY roles] SET TABLESPACE
    /// name [NOWAIT]
    fn move_all(&mut self, kind: char) -> PgResult<Statement> {
        self.next();
        self.next();
        self.next();
        let from = self.ident()?;
        let mut roles = vec![];
        if self.eat_kw("owned") {
            self.expect_kw("by")?;
            roles.push(self.role_spec()?);
            while self.eat(&Token::Comma) {
                roles.push(self.role_spec()?);
            }
        }
        self.expect_kw("set")?;
        self.expect_kw("tablespace")?;
        let to = self.ident()?;
        Ok(Statement::MoveAll { kind, from, roles, to, nowait: self.eat_kw("nowait") })
    }

    /// AlterEventTrigStmt and what else is behind ALTER EVENT TRIGGER
    fn alter_event_trigger(&mut self) -> PgResult<Statement> {
        use crate::ast::EventTriggerCmd as E;
        self.next();
        self.next();
        let name = self.ident()?;
        let cmd = if self.eat_kw("enable") {
            E::Enable(if self.eat_kw("replica") { 'R' } else if self.eat_kw("always") { 'A' } else { 'O' })
        } else if self.eat_kw("disable") {
            E::Enable('D')
        } else if self.eat_kw("rename") {
            self.expect_kw("to")?;
            E::Rename(self.ident()?)
        } else {
            self.expect_kw("owner")?;
            self.expect_kw("to")?;
            E::Owner(self.role_spec()?)
        };
        Ok(Statement::EventTrigger(Box::new(crate::ast::EventTriggerStmt { name, cmd })))
    }

    /// DROP EVENT TRIGGER
    fn drop_event_trigger(&mut self) -> PgResult<Statement> {
        self.next();
        self.next();
        let if_exists = self.eat_kw("if");
        if if_exists {
            self.expect_kw("exists")?;
        }
        let name = self.ident()?;
        let mut more = vec![];
        while self.eat(&Token::Comma) {
            more.push(self.ident()?);
        }
        if !self.eat_kw("cascade") {
            self.eat_kw("restrict");
        }
        Ok(Statement::EventTrigger(Box::new(crate::ast::EventTriggerStmt { name, cmd: crate::ast::EventTriggerCmd::Drop { more, if_exists } })))
    }

    fn create_trigger(&mut self, or_replace: bool, start: Loc) -> PgResult<Statement> {
        let constraint = self.eat_kw("constraint");
        self.expect_kw("trigger")?;
        let name = self.ident()?;
        let timing = if !constraint && self.eat_kw("before") {
            TriggerTiming::Before
        } else if !constraint && self.eat_kw("instead") {
            self.expect_kw("of")?;
            TriggerTiming::InsteadOf
        } else {
            self.expect_kw("after")?;
            TriggerTiming::After
        };
        let mut s = CreateTriggerStmt {
            or_replace,
            constraint,
            name,
            timing,
            insert: false,
            update: false,
            delete: false,
            truncate: false,
            columns: vec![],
            table: String::new(),
            from: None,
            deferrable: false,
            deferred: false,
            referencing: vec![],
            row: false,
            when: None,
            func: String::new(),
            args: vec![],
        };
        loop {
            let at = self.i;
            let event = if self.eat_kw("insert") {
                &mut s.insert
            } else if self.eat_kw("delete") {
                &mut s.delete
            } else if self.eat_kw("truncate") {
                &mut s.truncate
            } else {
                self.expect_kw("update")?;
                if self.eat_kw("of") {
                    s.columns.push(self.ident()?);
                    while self.eat(&Token::Comma) {
                        s.columns.push(self.ident()?);
                    }
                }
                &mut s.update
            };
            if std::mem::replace(event, true) {
                // UPDATE needs a look at the next token: OF may follow
                if self.toks[at].tok != Token::Word("update".into()) {
                    self.i = at;
                }
                let e = self.syntax_error();
                return Err(PgError { message: e.message.replacen("syntax error", "duplicate trigger events specified", 1), ..e });
            }
            if !self.eat_kw("or") {
                break;
            }
        }
        self.expect_kw("on")?;
        s.table = self.qualified_name()?;
        if constraint {
            if self.eat_kw("from") {
                s.from = Some(self.qualified_name()?);
            }
            (s.deferrable, s.deferred) = {
                let mut tc = TableConstraint::default();
                self.constraint_attrs(&mut tc, "constraint triggers", true)?;
                (tc.deferrable, tc.initially_deferred)
            };
            self.expect_kw("for")?;
            self.expect_kw("each")?;
            self.expect_kw("row")?;
            s.row = true;
        } else {
            if self.eat_kw("referencing") {
                loop {
                    let new = self.eat_kw("new");
                    if !new {
                        self.expect_kw("old")?;
                    }
                    let table = self.eat_kw("table");
                    if !table {
                        self.expect_kw("row")?;
                    }
                    self.eat_kw("as");
                    s.referencing.push((new, table, self.ident()?));
                    if !self.is_kw("new") && !self.is_kw("old") {
                        break;
                    }
                }
            }
            if self.eat_kw("for") {
                self.eat_kw("each");
                s.row = self.eat_kw("row");
                if !s.row {
                    self.expect_kw("statement")?;
                }
            }
        }
        if self.eat_kw("when") {
            self.expect(&Token::LParen)?;
            s.when = Some(self.expr()?);
            self.expect(&Token::RParen)?;
        }
        self.expect_kw("execute")?;
        if !self.eat_kw("function") {
            self.expect_kw("procedure")?;
        }
        s.func = self.qualified_name()?;
        self.expect(&Token::LParen)?;
        if self.peek() != &Token::RParen {
            loop {
                match self.next() {
                    Token::Integer(v) | Token::Float(v) | Token::String(v) | Token::Word(v) | Token::QuotedIdent(v) => s.args.push(v),
                    _ => {
                        self.i -= 1;
                        return Err(self.syntax_error());
                    }
                }
                if !self.eat(&Token::Comma) {
                    break;
                }
            }
        }
        self.expect(&Token::RParen)?;
        if constraint && or_replace {
            return Err(errpos_loc(PgError::new(code::FEATURE_NOT_SUPPORTED, "CREATE OR REPLACE CONSTRAINT TRIGGER is not supported"), start));
        }
        Ok(Statement::CreateTrigger(Box::new(s)))
    }

    /// ALTER TABLE / ALTER INDEX (gram.y AlterTableStmt, RenameStmt)
    fn alter(&mut self) -> PgResult<Statement> {
        self.expect_kw("alter")?;
        if self.is_kw("tablespace") {
            return self.alter_tablespace();
        }
        if self.is_kw("event") && self.is_kw_at(1, "trigger") {
            return self.alter_event_trigger();
        }
        if let Some(s) = self.alter_role()? {
            return Ok(s);
        }
        if let Some(class) = self.text_search()? {
            return self.alter_text_search(class);
        }
        if let Some(class) = self.op_object() {
            let (name, method) = self.op_object_name()?;
            let action = if self.eat_kw("rename") {
                self.expect_kw("to")?;
                AlterOpObject::Rename(self.ident()?)
            } else if self.eat_kw("owner") {
                self.expect_kw("to")?;
                AlterOpObject::Owner(self.role_spec()?)
            } else if self.is_kw("set") {
                self.next();
                self.expect_kw("schema")?;
                AlterOpObject::Schema(self.ident()?)
            } else if !class && (self.is_kw("add") || self.is_kw("drop")) {
                let drop = self.is_kw("drop");
                self.next();
                let mut items = vec![self.opclass_item(drop)?];
                while self.eat(&Token::Comma) {
                    items.push(self.opclass_item(drop)?);
                }
                return Ok(Statement::AlterOpFamily { name, method, drop, items });
            } else {
                return Err(self.syntax_error());
            };
            return Ok(Statement::AlterOpObject { class, name, method, action });
        }
        if self.is_kw("operator") && !matches!(self.peek_at(1), Token::Word(w) if matches!(w.as_str(), "class" | "family") && self.peek_at(2) != &Token::Dot) {
            self.next();
            let op = self.operator_with_argtypes()?;
            let action = if self.eat_kw("owner") {
                self.expect_kw("to")?;
                AlterOperatorAction::Owner(self.role_spec()?)
            } else {
                self.expect_kw("set")?;
                if self.eat_kw("schema") { AlterOperatorAction::Schema(self.ident()?) } else { AlterOperatorAction::Set(self.definition()?) }
            };
            return Ok(Statement::AlterOperator { op, action });
        }
        if let Some(kind) = self.routine_kind() {
            let name = self.function_with_argtypes(kind)?;
            let action = if self.eat_kw("rename") {
                self.expect_kw("to")?;
                AlterFunctionAction::Rename(self.ident()?)
            } else if self.eat_kw("owner") {
                self.expect_kw("to")?;
                AlterFunctionAction::Owner(self.role_spec()?)
            } else if self.is_kw("set") && self.is_kw_at(1, "schema") {
                self.next();
                self.next();
                AlterFunctionAction::Schema(self.ident()?)
            } else {
                let mut options = Vec::new();
                while let Some(o) = self.function_option(true)? {
                    options.push(o);
                }
                if options.is_empty() {
                    return Err(self.syntax_error());
                }
                self.eat_kw("restrict");
                AlterFunctionAction::Options(options)
            };
            return Ok(Statement::AlterFunction { kind, name, action });
        }
        if self.is_kw("type") || self.is_kw("domain") {
            let domain = self.is_kw("domain");
            self.next();
            return self.alter_type(domain);
        }
        if self.eat_kw("policy") {
            return self.alter_policy();
        }
        if self.eat_kw("publication") {
            return self.alter_publication();
        }
        if self.eat_kw("subscription") {
            return self.alter_subscription();
        }
        if self.eat_kw("statistics") {
            return self.alter_statistics();
        }
        if self.eat_kw("rule") {
            let name = self.ident()?;
            self.expect_kw("on")?;
            let table = self.qualified_name()?;
            self.expect_kw("rename")?;
            self.expect_kw("to")?;
            return Ok(Statement::RenameRule { name, table, to: self.ident()? });
        }
        if self.eat_kw("trigger") {
            let name = self.ident()?;
            self.expect_kw("on")?;
            let table = self.qualified_name()?;
            if self.eat_kw("rename") {
                self.expect_kw("to")?;
                return Ok(Statement::RenameTrigger { name, table, to: self.ident()? });
            }
            return Err(PgError::new(code::FEATURE_NOT_SUPPORTED, "ALTER TRIGGER ... DEPENDS ON EXTENSION is not implemented yet"));
        }
        if self.eat_kw("sequence") {
            let mut if_exists = false;
            if self.is_kw("if") && self.is_kw_at(1, "exists") {
                self.next();
                self.next();
                if_exists = true;
            }
            let name = self.qualified_name()?;
            let action = if self.eat_kw("rename") {
                self.expect_kw("to")?;
                AlterSeqAction::Rename(self.ident()?)
            } else if self.eat_kw("owner") {
                self.expect_kw("to")?;
                AlterSeqAction::OwnerTo(self.role_spec()?)
            } else if self.is_kw("set") && self.is_kw_at(1, "schema") {
                self.next();
                self.next();
                AlterSeqAction::Schema(self.ident()?)
            } else {
                let mut options = Vec::new();
                while let Some(o) = self.seq_opt_elem()? {
                    options.push(o);
                }
                if options.is_empty() {
                    return Err(self.syntax_error());
                }
                AlterSeqAction::Options(options)
            };
            return Ok(Statement::AlterSequence { name, if_exists, action });
        }
        if self.eat_kw("schema") {
            let name = self.ident()?;
            let (mut rename, mut owner) = (None, None);
            if self.eat_kw("rename") {
                self.expect_kw("to")?;
                rename = Some(self.ident()?);
            } else {
                self.expect_kw("owner")?;
                self.expect_kw("to")?;
                owner = Some(self.role_spec()?);
            }
            return Ok(Statement::AlterSchema { name, rename, owner });
        }
        if let Some(s) = self.alter_foreign()? {
            return Ok(s);
        }
        let foreign = self.is_kw("foreign") && self.is_kw_at(1, "table");
        if foreign {
            self.next();
        }
        (self.column_options, self.column_key) = (vec![], None);
        let is_index = !foreign && self.eat_kw("index");
        let view = !is_index && self.eat_kw("view");
        let matview = self.is_kw("materialized") && self.is_kw_at(1, "view");
        if matview {
            self.next();
            self.next();
        }
        if !is_index && !view && !matview && !self.eat_kw("table") {
            return Err(self.statement_not_implemented("ALTER"));
        }
        let mut if_exists = false;
        if self.is_kw("if") && self.is_kw_at(1, "exists") {
            self.next();
            self.next();
            if_exists = true;
        }
        if !view && !foreign && self.is_kw("all") && self.is_kw_at(1, "in") && self.is_kw_at(2, "tablespace") {
            return self.move_all(if is_index { 'i' } else if matview { 'm' } else { 'r' });
        }
        let (table, only, _) = self.relation_expr()?;
        if is_index {
            if self.is_kw("attach") && self.is_kw_at(1, "partition") {
                self.next();
                self.next();
                let loc = self.loc();
                return Ok(Statement::AttachIndex { index: table, partition: self.qualified_name()?, loc });
            }
            if self.eat_kw("rename") && self.eat_kw("to") {
                let to = self.ident()?;
                return Ok(Statement::AlterIndexRename { name: table, to, if_exists });
            }
            let mut actions = Vec::new();
            while let Some(action) = self.index_action()? {
                actions.push(action);
                if !self.eat(&Token::Comma) {
                    return Ok(Statement::AlterIndexOptions { name: table, if_exists, actions });
                }
            }
            return Err(PgError::new(code::FEATURE_NOT_SUPPORTED, "only RENAME TO, SET (...), RESET (...), SET TABLESPACE, ALTER COLUMN n SET STATISTICS and ATTACH PARTITION of ALTER INDEX are implemented yet"));
        }
        if self.eat_kw("rename") {
            let action = if self.eat_kw("to") {
                AlterAction::RenameTable { to: self.ident()? }
            } else if self.eat_kw("constraint") {
                let from = self.ident()?;
                self.expect_kw("to")?;
                AlterAction::RenameConstraint { from, to: self.ident()? }
            } else {
                self.eat_kw("column");
                let from = self.ident()?;
                self.expect_kw("to")?;
                AlterAction::RenameColumn { from, to: self.ident()? }
            };
            return Ok(Statement::AlterTable(AlterTableStmt { view, foreign, matview, only, table, if_exists, actions: vec![action] }));
        }
        if view && (self.is_kw("set") || self.is_kw("reset")) && self.peek_at(1) == &Token::LParen {
            let set = self.is_kw("set");
            self.next();
            let options = self.view_options(set)?;
            return Ok(Statement::AlterTable(AlterTableStmt { view, foreign, matview, only, table, if_exists, actions: vec![AlterAction::SetViewOptions { options }] }));
        }
        let mut actions = Vec::new();
        loop {
            actions.push(self.alter_action(&table)?);
            for (column, options) in std::mem::take(&mut self.column_options) {
                actions.push(AlterAction::ForeignOptions { column: Some(column), options });
            }
            if !self.eat(&Token::Comma) {
                break;
            }
        }
        Ok(Statement::AlterTable(AlterTableStmt { view, foreign, matview, only, table, if_exists, actions }))
    }

    fn alter_action(&mut self, table: &str) -> PgResult<AlterAction> {
        let not_impl = |what: &str| Err(PgError::new(code::FEATURE_NOT_SUPPORTED, format!("ALTER TABLE ... {what} is not implemented yet")));
        if self.is_kw("options") && self.peek_at(1) == &Token::LParen {
            self.next();
            return Ok(AlterAction::ForeignOptions { column: None, options: self.changed_options()? });
        }
        if self.eat_kw("add") {
            if self.is_kw("constraint") || self.is_kw("primary") || self.is_kw("unique") || self.is_kw("check") || self.is_kw("foreign") || self.at_exclude() || (self.is_kw("not") && self.is_kw_at(1, "null")) {
                return Ok(AlterAction::AddConstraint(self.table_constraint()?));
            }
            self.eat_kw("column");
            let mut if_not_exists = false;
            if self.is_kw("if") && self.is_kw_at(1, "not") {
                self.next();
                self.next();
                self.expect_kw("exists")?;
                if_not_exists = true;
            }
            return Ok(AlterAction::AddColumn { col: self.column_def(table)?, if_not_exists });
        }
        if self.eat_kw("drop") {
            let constraint = self.eat_kw("constraint");
            if !constraint {
                self.eat_kw("column");
            }
            let mut if_exists = false;
            if self.is_kw("if") && self.is_kw_at(1, "exists") {
                self.next();
                self.next();
                if_exists = true;
            }
            let name = self.ident()?;
            let cascade = self.eat_kw("cascade");
            if !cascade {
                self.eat_kw("restrict");
            }
            return Ok(if constraint { AlterAction::DropConstraint { name, if_exists, cascade } } else { AlterAction::DropColumn { name, if_exists, cascade } });
        }
        if self.is_kw("owner") && self.is_kw_at(1, "to") {
            self.next();
            self.next();
            return Ok(AlterAction::OwnerTo { role: self.role_spec()? });
        }
        if self.is_kw("cluster") && self.is_kw_at(1, "on") {
            self.next();
            self.next();
            return Ok(AlterAction::Cluster { index: Some(self.ident()?), mark: true, rewrite: false });
        }
        if self.is_kw("set") && self.is_kw_at(1, "without") && self.is_kw_at(2, "cluster") {
            (0..3).for_each(|_| {
                self.next();
            });
            return Ok(AlterAction::Cluster { index: None, mark: true, rewrite: false });
        }
        if self.eat_kw("of") {
            let loc = self.loc();
            return Ok(AlterAction::OfType(TypeName { name: self.qualified_name()?, typmod: None, scale: None, loc }));
        }
        if self.is_kw("not") && self.is_kw_at(1, "of") {
            self.next();
            self.next();
            return Ok(AlterAction::Typed(0));
        }
        if self.is_kw("inherit") || (self.is_kw("no") && self.is_kw_at(1, "inherit")) {
            let on = !self.eat_kw("no");
            self.next();
            let loc = self.loc();
            return Ok(AlterAction::Inherit { parent: self.qualified_name()?, loc, on });
        }
        if (self.is_kw("attach") || self.is_kw("detach")) && self.is_kw_at(1, "partition") {
            let attach = self.is_kw("attach");
            self.next();
            self.next();
            let loc = self.loc();
            let table = self.qualified_name()?;
            if attach {
                return Ok(AlterAction::AttachPartition { table, loc, bound: self.partition_bound()? });
            }
            let concurrently = self.eat_kw("concurrently");
            let finalize = !concurrently && self.eat_kw("finalize");
            return Ok(AlterAction::DetachPartition { table, loc, concurrently, finalize });
        }
        if self.is_kw("alter") && self.is_kw_at(1, "constraint") {
            self.next();
            self.next();
            let name = self.ident()?;
            if self.is_kw("inherit") || (self.is_kw("no") && self.is_kw_at(1, "inherit")) {
                let no_inherit = self.eat_kw("no");
                self.next();
                if self.is_kw_at(0, "enforced") || self.is_kw("deferrable") || self.is_kw("initially") {
                    return Err(self.syntax_error());
                }
                return Ok(AlterAction::AlterConstraint { name, enforced: None, deferrable: None, no_inherit: Some(no_inherit) });
            }
            let at = self.loc();
            let mut tc = TableConstraint::default();
            let bits = self.constraint_attrs(&mut tc, ALTERED, true)?;
            if bits & CAS_NOT_VALID != 0 {
                return Err(errpos_loc(PgError::new(code::FEATURE_NOT_SUPPORTED, "constraints cannot be altered to be NOT VALID"), at));
            }
            return Ok(AlterAction::AlterConstraint {
                name,
                enforced: (bits & (CAS_ENFORCED | CAS_NOT_ENFORCED) != 0).then_some(tc.enforced),
                deferrable: (bits & (CAS_DEFERRABLE | CAS_NOT_DEFERRABLE | CAS_INITIALLY_DEFERRED | CAS_INITIALLY_IMMEDIATE) != 0).then_some((tc.deferrable, tc.initially_deferred)),
                no_inherit: (bits & CAS_NO_INHERIT != 0).then_some(true),
            });
        }
        if self.is_kw("set") && self.is_kw_at(1, "schema") {
            self.next();
            self.next();
            return Ok(AlterAction::SetSchema { schema: self.ident()? });
        }
        for (words, what, enabled, forced) in [
            (&["enable"][..], "ENABLE", Some(true), None),
            (&["disable"], "DISABLE", Some(false), None),
            (&["force"], "FORCE", None, Some(true)),
            (&["no", "force"], "NO FORCE", None, Some(false)),
        ] {
            let n = words.len();
            if words.iter().enumerate().all(|(i, w)| self.is_kw_at(i, w)) && self.is_kw_at(n, "row") {
                (0..=n).for_each(|_| drop(self.next()));
                self.expect_kw("level")?;
                self.expect_kw("security")?;
                return Ok(AlterAction::RowSecurity { what, enabled, forced });
            }
        }
        for (verb, state) in [("enable", 'O'), ("disable", 'D')] {
            let mut state = state;
            if !self.is_kw(verb) {
                continue;
            }
            let k = if verb == "enable" && self.is_kw_at(1, "replica") {
                state = 'R';
                2
            } else if verb == "enable" && self.is_kw_at(1, "always") {
                state = 'A';
                2
            } else {
                1
            };
            let rule = self.is_kw_at(k, "rule");
            if !rule && !self.is_kw_at(k, "trigger") {
                continue;
            }
            (0..=k).for_each(|_| drop(self.next()));
            if rule {
                return Ok(AlterAction::EnableRule { name: self.ident()?, state });
            }
            let which = if self.is_kw("all") {
                self.next();
                TriggerSet::All
            } else if self.is_kw("user") {
                self.next();
                TriggerSet::User
            } else {
                TriggerSet::Named(self.ident()?)
            };
            return Ok(AlterAction::EnableTrigger { which, state });
        }
        if (self.is_kw("set") || self.is_kw("reset")) && self.peek_at(1) == &Token::LParen {
            let reset = self.is_kw("reset");
            self.next();
            return Ok(AlterAction::SetRelOptions { options: self.rel_options()?, reset });
        }
        if self.is_kw("set") && self.is_kw_at(1, "tablespace") {
            self.next();
            self.next();
            return Ok(AlterAction::SetTablespace(self.ident()?));
        }
        if self.is_kw("set") && (self.is_kw_at(1, "logged") || self.is_kw_at(1, "unlogged")) {
            self.next();
            return Ok(AlterAction::SetLogged(self.next() == Token::Word("logged".into())));
        }
        if self.is_kw("replica") && self.is_kw_at(1, "identity") {
            self.next();
            self.next();
            // replica_identity
            let kind = match self.next() {
                Token::Word(w) if w == "nothing" => 'n',
                Token::Word(w) if w == "full" => 'f',
                Token::Word(w) if w == "default" => 'd',
                Token::Word(w) if w == "using" => {
                    self.expect_kw("index")?;
                    return Ok(AlterAction::ReplicaIdentity { kind: 'i', index: Some(self.ident()?) });
                }
                _ => {
                    self.i -= 1;
                    return Err(self.syntax_error());
                }
            };
            return Ok(AlterAction::ReplicaIdentity { kind, index: None });
        }
        if self.eat_kw("validate") {
            self.expect_kw("constraint")?;
            return Ok(AlterAction::ValidateConstraint { name: self.ident()? });
        }
        if self.eat_kw("alter") {
            self.eat_kw("column");
            let loc = self.loc();
            if matches!(self.peek(), Token::Integer(_)) && self.is_kw_at(1, "set") && self.is_kw_at(2, "statistics") {
                let column = format!("\u{1}{}", self.column_number()?);
                self.next();
                self.next();
                return Ok(AlterAction::SetStatistics { column, target: self.statistics_target()? });
            }
            let column = self.ident()?;
            if self.eat_kw("options") {
                return Ok(AlterAction::ForeignOptions { column: Some(column), options: self.changed_options()? });
            }
            let set_data = self.is_kw("set") && self.is_kw_at(1, "data");
            if set_data {
                self.next();
                self.next();
            }
            if set_data || self.is_kw("type") {
                self.expect_kw("type")?;
                let type_name = self.type_name()?;
                let collate = self.collate()?;
                let using = if self.eat_kw("using") { Some(self.expr()?) } else { None };
                return Ok(AlterAction::AlterType { column, type_name, collate, using, loc });
            }
            // ADD GENERATED { ALWAYS | BY DEFAULT } AS IDENTITY [ ( options ) ]
            if self.is_kw("add") && self.is_kw_at(1, "generated") {
                self.next();
                let spec = self.identity_spec()?;
                return Ok(AlterAction::AddIdentity { column, always: spec.always, options: spec.options });
            }
            // alter_generic: SET EXPRESSION AS (expr), DROP EXPRESSION
            if self.is_kw("set") && self.is_kw_at(1, "expression") {
                self.next();
                self.next();
                self.expect_kw("as")?;
                self.expect(&Token::LParen)?;
                let expr = self.expr()?;
                self.expect(&Token::RParen)?;
                return Ok(AlterAction::SetExpression { column, expr });
            }
            if self.is_kw("drop") && self.is_kw_at(1, "expression") {
                self.next();
                self.next();
                let if_exists = self.is_kw("if") && self.is_kw_at(1, "exists");
                if if_exists {
                    self.next();
                    self.next();
                }
                return Ok(AlterAction::DropExpression { column, if_exists });
            }
            for what in ["storage", "compression"] {
                if self.is_kw("set") && self.is_kw_at(1, what) {
                    self.next();
                    self.next();
                    let v = self.word_or_default()?;
                    return Ok(if what == "storage" { AlterAction::SetStorage { column, storage: v } } else { AlterAction::SetCompression { column, method: v } });
                }
            }
            if self.is_kw("set") && self.is_kw_at(1, "statistics") {
                self.next();
                self.next();
                return Ok(AlterAction::SetStatistics { column, target: self.statistics_target()? });
            }
            if (self.is_kw("set") || self.is_kw("reset")) && self.peek_at(1) == &Token::LParen {
                let reset = self.is_kw("reset");
                self.next();
                return Ok(AlterAction::SetColumnOptions { column, options: self.rel_options()?, reset });
            }
            // alter_identity_column_option_list
            if self.is_kw("restart") || (self.is_kw("set") && !self.is_kw_at(1, "default") && !self.is_kw_at(1, "not") && !self.is_kw_at(1, "data")) {
                let mut always = None;
                let mut options = Vec::new();
                loop {
                    if self.is_kw("restart") {
                        options.push(self.seq_opt_elem()?.unwrap());
                    } else if self.is_kw("set") && self.is_kw_at(1, "generated") {
                        self.next();
                        self.next();
                        always = Some(self.generated_when()?);
                    } else if self.is_kw("set") {
                        self.next();
                        match self.seq_opt_elem()? {
                            Some(o) => options.push(o),
                            None => return Err(self.syntax_error()),
                        }
                    } else {
                        break;
                    }
                }
                return Ok(AlterAction::SetIdentity { column, always, options });
            }
            if self.eat_kw("set") {
                if self.eat_kw("default") {
                    return Ok(AlterAction::SetDefault { column, default: Some(self.expr()?) });
                }
                if self.eat_kw("not") {
                    self.expect_kw("null")?;
                    return Ok(AlterAction::SetNotNull { column, not_null: true });
                }
                return not_impl("ALTER COLUMN SET");
            }
            if self.eat_kw("drop") {
                if self.eat_kw("default") {
                    return Ok(AlterAction::SetDefault { column, default: None });
                }
                if self.eat_kw("identity") {
                    let mut if_exists = false;
                    if self.is_kw("if") && self.is_kw_at(1, "exists") {
                        self.next();
                        self.next();
                        if_exists = true;
                    }
                    return Ok(AlterAction::DropIdentity { column, if_exists });
                }
                if self.eat_kw("not") {
                    self.expect_kw("null")?;
                    return Ok(AlterAction::SetNotNull { column, not_null: false });
                }
                return not_impl("ALTER COLUMN DROP");
            }
            return Err(self.syntax_error());
        }
        match self.peek() {
            Token::Word(w) => not_impl(&w.to_uppercase()),
            _ => Err(self.syntax_error()),
        }
    }

    /// relation_expr: the name, and was it written with ONLY
    fn relation_expr(&mut self) -> PgResult<(String, bool, Loc)> {
        let only = self.eat_kw("only");
        let paren = only && self.eat(&Token::LParen);
        let loc = self.loc();
        let name = self.qualified_name()?;
        if paren {
            self.expect(&Token::RParen)?;
        } else if !only {
            self.eat_op("*");
        }
        Ok((name, only, loc))
    }

    fn paren_ident_list(&mut self) -> PgResult<Vec<String>> {
        self.expect(&Token::LParen)?;
        let mut v = vec![self.ident()?];
        while self.eat(&Token::Comma) {
            v.push(self.ident()?);
        }
        self.expect(&Token::RParen)?;
        Ok(v)
    }

    /// columnOptions: a column of the parent, and constraints for it
    fn column_options(&mut self, table: &str) -> PgResult<ColumnDef> {
        self.column(table, true)
    }

    fn column_def(&mut self, table: &str) -> PgResult<ColumnDef> {
        self.column(table, false)
    }

    fn column(&mut self, table: &str, typeless: bool) -> PgResult<ColumnDef> {
        let loc = self.loc();
        let name = self.ident()?;
        let mut type_name = if typeless { TypeName { name: "text".into(), typmod: None, scale: None, loc } } else { self.type_name()? };
        if typeless && self.eat_kw("with") {
            self.expect_kw("options")?;
        }
        let mut serial = false;
        match type_name.name.as_str() {
            "serial" | "serial4" => {
                type_name.name = "int4".into();
                serial = true;
            }
            "bigserial" | "serial8" => {
                type_name.name = "int8".into();
                serial = true;
            }
            "smallserial" | "serial2" => {
                type_name.name = "int2".into();
                serial = true;
            }
            _ => {}
        }
        // opt_column_storage, opt_column_compression
        let storage = if self.eat_kw("storage") { Some(self.word_or_default()?) } else { None };
        let compression = if self.eat_kw("compression") { Some(self.word_or_default()?) } else { None };
        if self.is_kw("options") && self.peek_at(1) == &Token::LParen {
            let o = self.generic_options()?;
            self.column_options.push((name.clone(), o));
        }
        // rustyelephant extension, in stored definitions: SET STATISTICS and
        // SET (...)
        let mut tuning = crate::catalog::Tuning::default();
        if self.eat_kw("tuned") {
            let f = crate::pgtype::unpack(&self.sconst()?).unwrap_or_default();
            tuning.target = f.first().and_then(|t| t.parse().ok());
            tuning.options = f.get(1..).unwrap_or(&[]).chunks(2).map(|c| crate::reloptions::RelOption { namespace: None, name: c[0].clone(), value: c.get(1).cloned() }).collect();
        }
        let mut col = ColumnDef { collate: None, tuning, storage, compression, name, type_name, not_null: serial, primary_key: false, unique: false, default: None, serial, pk_name: None, unique_name: None, key_defer: Default::default(), key_tail: Default::default(), seq_name: None, generated: None, identity: None, owned_seq: None, owned_seq_comment: None, not_null_name: None, constraints: vec![], typeless, loc, inherited: self.inherited()?, not_null_inherited: Default::default(), not_null_no_inherit: false, not_null_not_valid: false };
        // rustyelephant extension, used in stored definitions: the name of a
        // serial column's sequence after a rename
        if serial && self.is_kw("sequence") && self.is_kw_at(1, "name") {
            self.next();
            self.next();
            col.seq_name = Some(self.ident()?);
        }
        // rustyelephant extension, used in stored definitions: the
        // sequence the column owns
        if self.is_kw("owned") && self.is_kw_at(1, "sequence") {
            self.next();
            self.next();
            let sname = self.qualified_name()?;
            let oid = if self.eat_kw("oid") {
                match self.next() {
                    Token::Integer(s) | Token::Float(s) => Some(s.parse::<u32>().map_err(|_| self.syntax_error())?),
                    _ => return Err(self.syntax_error()),
                }
            } else {
                None
            };
            self.expect(&Token::LParen)?;
            let mut opts = Vec::new();
            while let Some(o) = self.seq_opt_elem()? {
                opts.push(o);
            }
            self.expect(&Token::RParen)?;
            if self.eat_kw("comment") {
                col.owned_seq_comment = Some(self.sconst()?);
            }
            col.owned_seq = Some((sname, oid, opts));
        }
        // transformColumnDefinition()'s checks of the constraint list
        let mut saw_nullable = false;
        let mut saw_default = false;
        let cerr = |what: &str, at: Option<Loc>| {
            let e = PgError::new(code::SYNTAX_ERROR, format!("{what} for column \"{}\" of table \"{table}\"", col.name));
            match at {
                Some(l) => errpos_loc(e, l),
                None => e,
            }
        };
        let mut conflict: Option<PgError> = None;
        // the constraint before an attribute: 1 FOREIGN KEY, 2 CHECK, 3 other
        // the attributes of PRIMARY KEY and UNIQUE
        let mut keys = [TableConstraint::default(), TableConstraint::default()];
        let mut last_con = 0u8;
        let (mut saw_def, mut saw_init, mut saw_enf) = (false, false, false);
        // the first NOT NULL constraint: its name, is it NO INHERIT?
        let mut not_null: Option<bool> = None;
        loop {
            if let Some(c) = self.collate()? {
                if col.collate.is_some() {
                    return Err(crate::analyze::errpos(PgError::new(code::SYNTAX_ERROR, "multiple COLLATE clauses not allowed"), c.loc.get()));
                }
                col.collate = Some(c);
                continue;
            }
            let cname = if self.eat_kw("constraint") { Some(self.ident()?) } else { None };
            if cname.is_some() && self.is_kw("primary") {
                col.pk_name = cname.clone();
            }
            if cname.is_some() && self.is_kw("unique") {
                col.unique_name = cname.clone();
            }
            if self.is_kw("generated") {
                let at = self.loc();
                if let Some((e, kind)) = self.generated_column()? {
                    if conflict.is_none() {
                        if col.generated.is_some() {
                            conflict = Some(cerr("multiple generation clauses specified", Some(at)));
                        } else if saw_default || serial {
                            conflict = Some(cerr("both default and generation expression specified", Some(at)));
                        } else if col.identity.is_some() {
                            conflict = Some(cerr("both identity and generation expression specified", Some(at)));
                        }
                    }
                    col.generated = Some(kind);
                    col.default = Some(e);
                    last_con = 3;
                    saw_def = false;
                    saw_init = false;
                    saw_enf = false;
                    continue;
                }
                let spec = self.identity_spec()?;
                if conflict.is_none() && col.generated.is_some() {
                    conflict = Some(cerr("both identity and generation expression specified", Some(spec.loc)));
                }
                if conflict.is_none() {
                    if col.identity.is_some() {
                        conflict = Some(cerr("multiple identity specifications", Some(spec.loc)));
                    } else if saw_nullable && !col.not_null {
                        conflict = Some(cerr("conflicting NULL/NOT NULL declarations", Some(spec.loc)));
                    } else if saw_default {
                        conflict = Some(cerr("both default and identity specified", Some(spec.loc)));
                    }
                }
                col.not_null = true;
                col.identity = Some(spec);
                last_con = 3;
                saw_def = false;
                saw_init = false;
                saw_enf = false;
                continue;
            }
            if self.is_kw("check") || self.is_kw("references") {
                let loc = self.loc();
                let mut tc = TableConstraint { name: cname.clone(), loc, ..Default::default() };
                if self.eat_kw("check") {
                    tc.check = Some(self.paren_expr()?);
                    if self.is_kw("no") && self.is_kw_at(1, "inherit") {
                        self.next();
                        self.next();
                        tc.no_inherit = true;
                    }
                } else {
                    self.next();
                    tc.columns = vec![col.name.clone()];
                    tc.fk = Some(self.references_tail(false)?);
                }
                last_con = if tc.fk.is_some() { 1 } else { 2 };
                saw_def = false;
                saw_init = false;
                saw_enf = false;
                col.constraints.push(tc);
                continue;
            }
            // ConstraintAttr after a column constraint (transformConstraintAttrs)
            let attr = if self.is_kw("deferrable") {
                Some(("DEFERRABLE", 1))
            } else if self.is_kw("not") && self.is_kw_at(1, "deferrable") {
                Some(("NOT DEFERRABLE", 2))
            } else if self.is_kw("initially") && self.is_kw_at(1, "deferred") {
                Some(("INITIALLY DEFERRED", 2))
            } else if self.is_kw("initially") && self.is_kw_at(1, "immediate") {
                Some(("INITIALLY IMMEDIATE", 2))
            } else if self.is_kw("enforced") {
                Some(("ENFORCED", 1))
            } else if self.is_kw("not") && self.is_kw_at(1, "enforced") {
                Some(("NOT ENFORCED", 2))
            } else {
                None
            };
            if let Some((what, ntok)) = attr {
                let at = self.loc();
                for _ in 0..ntok {
                    self.next();
                }
                let err = |m: String| Err(errpos_loc(PgError::new(code::SYNTAX_ERROR, m), at));
                let enforce = what.ends_with("ENFORCED");
                let target = match (last_con, col.constraints.last_mut()) {
                    (4 | 5, _) if !enforce => &mut keys[last_con as usize - 4],
                    (1, Some(tc)) => tc,
                    (2, Some(tc)) if enforce => tc,
                    _ => return err(format!("misplaced {what} clause")),
                };
                match what {
                    "DEFERRABLE" | "NOT DEFERRABLE" => {
                        if saw_def {
                            return err("multiple DEFERRABLE/NOT DEFERRABLE clauses not allowed".into());
                        }
                        saw_def = true;
                        target.deferrable = what == "DEFERRABLE";
                        if !target.deferrable && saw_init && target.initially_deferred {
                            return err("constraint declared INITIALLY DEFERRED must be DEFERRABLE".into());
                        }
                    }
                    "INITIALLY DEFERRED" | "INITIALLY IMMEDIATE" => {
                        if saw_init {
                            return err("multiple INITIALLY IMMEDIATE/DEFERRED clauses not allowed".into());
                        }
                        saw_init = true;
                        target.initially_deferred = what == "INITIALLY DEFERRED";
                        if target.initially_deferred {
                            if !saw_def {
                                target.deferrable = true;
                            } else if !target.deferrable {
                                return err("constraint declared INITIALLY DEFERRED must be DEFERRABLE".into());
                            }
                        }
                    }
                    _ => {
                        if saw_enf {
                            return err("multiple ENFORCED/NOT ENFORCED clauses not allowed".into());
                        }
                        saw_enf = true;
                        target.enforced = what == "ENFORCED";
                        if !target.enforced {
                            target.not_valid = true;
                        }
                    }
                }
                continue;
            }
            // any other constraint starts a new primary constraint
            saw_def = false;
            saw_init = false;
            saw_enf = false;
            last_con = 3;
            // base_yylex() turns NOT before BETWEEN/IN/LIKE/ILIKE/SIMILAR
            // into NOT_LA, which cannot start NOT NULL
            let not_la = ["between", "in", "like", "ilike", "similar"].iter().any(|k| self.is_kw_at(1, k));
            let at = self.loc();
            if self.is_kw("not") && !not_la {
                self.next();
                self.expect_kw("null")?;
                if conflict.is_none() && saw_nullable && !col.not_null {
                    conflict = Some(cerr("conflicting NULL/NOT NULL declarations", Some(at)));
                }
                col.not_null = true;
                saw_nullable = true;
                let no_inherit = self.is_kw("no") && self.is_kw_at(1, "inherit");
                if no_inherit {
                    self.next();
                    self.next();
                }
                match (&col.not_null_name, &cname) {
                    (Some(a), Some(b)) if a != b && conflict.is_none() => conflict = Some(PgError::new(code::SYNTAX_ERROR, format!("conflicting not-null constraint names \"{a}\" and \"{b}\""))),
                    (None, Some(b)) => col.not_null_name = Some(b.clone()),
                    _ => {}
                }
                if not_null.is_some_and(|n| n != no_inherit) && conflict.is_none() {
                    conflict = Some(PgError::new(code::SYNTAX_ERROR, format!("conflicting NO INHERIT declarations for not-null constraints on column \"{}\"", col.name)));
                }
                not_null.get_or_insert(no_inherit);
                col.not_null_no_inherit |= no_inherit;
                col.not_null_inherited = self.inherited()?;
                col.not_null_not_valid = self.eat_kw("unvalidated");
            } else if self.eat_kw("null") {
                if conflict.is_none() && ((saw_nullable && col.not_null) || col.identity.is_some()) {
                    conflict = Some(cerr("conflicting NULL/NOT NULL declarations", Some(at)));
                }
                col.not_null = false;
                saw_nullable = true;
            } else if self.is_kw("primary") {
                self.column_key.get_or_insert(("primary key", self.loc()));
                self.next();
                self.expect_kw("key")?;
                col.primary_key = true;
                col.not_null = true;
                last_con = 4;
                col.key_tail[0].with = self.index_options()?;
                col.key_tail[0].tablespace = self.index_tablespace()?;
            } else if self.is_kw("unique") {
                self.column_key.get_or_insert(("unique", self.loc()));
                self.next();
                col.unique = true;
                col.key_tail[1].nulls_not_distinct = self.null_treatment()?;
                col.key_tail[1].with = self.index_options()?;
                col.key_tail[1].tablespace = self.index_tablespace()?;
                last_con = 5;
            } else if self.eat_kw("default") {
                if conflict.is_none() {
                    if col.generated.is_some() {
                        conflict = Some(cerr("both default and generation expression specified", Some(at)));
                    } else if saw_default {
                        conflict = Some(cerr("multiple default values specified", Some(at)));
                    } else if col.identity.is_some() {
                        conflict = Some(cerr("both default and identity specified", Some(at)));
                    }
                }
                saw_default = true;
                col.default = Some(self.b_expr()?);
            } else {
                break;
            }
        }
        col.key_defer = [0, 1].map(|k: usize| (keys[k].deferrable, keys[k].initially_deferred));
        // those that must be inherited
        if conflict.is_none() && not_null == Some(true) && (serial || col.identity.is_some() || col.primary_key) {
            conflict = Some(PgError::new(code::SYNTAX_ERROR, format!("conflicting NO INHERIT declarations for not-null constraints on column \"{}\"", col.name)));
        }
        if let Some(e) = conflict {
            return Err(e);
        }
        // serial's default comes after the column's own constraints
        if serial && col.identity.is_some() {
            return Err(cerr("both default and identity specified", None));
        }
        Ok(col)
    }

    /// Typename, incl. multi-word names and (n) modifiers.
    fn type_name(&mut self) -> PgResult<TypeName> {
        let at = self.loc();
        let quoted_char = matches!(self.peek(), Token::QuotedIdent(q) if q == "char");
        // "bit" quoted is the type name, without BIT's default length
        let quoted_bit = matches!(self.peek(), Token::QuotedIdent(q) if q == "bit");
        let mut first = self.label()?;
        if quoted_char {
            first = "\"char\"".into();
        }
        if quoted_bit {
            first = "\"bit\"".into();
        }
        if first == "pg_catalog" && self.eat(&Token::Dot) {
            let quoted_char = matches!(self.peek(), Token::QuotedIdent(q) if q == "char");
            first = self.label()?;
            if quoted_char {
                first = "\"char\"".into();
            }
        } else if self.peek() == &Token::Dot && self.is_name_at(1) {
            self.next();
            let second = self.label()?;
            first = self.marked(&first, &second);
        }
        let name: String = match first.as_str() {
            "double" => {
                self.expect_kw("precision")?;
                "double precision".to_string()
            }
            "character" | "char" if self.is_kw("varying") => {
                self.next();
                "varchar".to_string()
            }
            "bit" if !quoted_bit && self.is_kw("varying") => {
                self.next();
                "varbit".to_string()
            }
            _ => first,
        };
        let mut typmod = None;
        let mut scale = None;
        if self.eat(&Token::LParen) {
            match self.next() {
                Token::Integer(n) => typmod = Some(n.parse().map_err(|_| self.syntax_error())?),
                _ => return Err(self.syntax_error()),
            }
            if self.eat(&Token::Comma) {
                let neg = self.eat_op("-");
                match self.next() {
                    Token::Integer(n) => {
                        let v: i32 = n.parse().map_err(|_| self.syntax_error())?;
                        scale = Some(if neg { -v } else { v });
                    }
                    _ => return Err(self.syntax_error()),
                }
            }
            self.expect(&Token::RParen)?;
        }
        let mut name = name;
        if (name == "timestamp" || name == "time") && (self.is_kw("without") || (self.is_kw("with") && self.is_kw_at(1, "time"))) {
            let with = self.eat_kw("with");
            if !with {
                self.expect_kw("without")?;
            }
            self.expect_kw("time")?;
            self.expect_kw("zone")?;
            if with {
                name = if name == "timestamp" { "timestamptz".into() } else { "timetz".into() };
            }
        }
        if name == "interval" {
            // field qualifiers on a type name are accepted and ignored here
            self.interval_qualifier();
        }
        let mut dims = 0;
        while self.eat(&Token::LBracket) {
            if let Token::Integer(_) = self.peek() {
                self.next();
            }
            self.expect(&Token::RBracket)?;
            dims += 1;
        }
        if self.eat_kw("array") {
            dims += 1;
            if self.eat(&Token::LBracket) {
                if !matches!(self.peek(), Token::Integer(_)) {
                    return Err(self.syntax_error());
                }
                self.next();
                self.expect(&Token::RBracket)?;
            }
        }
        // (the number of dimensions says nothing about the type)
        if dims > 0 {
            name.push_str("[]");
        }
        Ok(TypeName { name, typmod, scale, loc: at })
    }

    /// opt_drop_behavior: is it CASCADE?
    fn drop_behavior(&mut self) -> bool {
        let cascade = self.eat_kw("cascade");
        if !cascade {
            self.eat_kw("restrict");
        }
        cascade
    }

    /// any_name, of a type
    fn any_type_name(&mut self) -> PgResult<TypeName> {
        let loc = self.loc();
        Ok(TypeName { name: self.qualified_name()?, typmod: None, scale: None, loc })
    }

    /// CREATE TYPE any_name ...
    fn create_type(&mut self) -> PgResult<Statement> {
        let name = self.qualified_name()?;
        if self.eat_kw("as") {
            if self.eat_kw("enum") {
                self.expect(&Token::LParen)?;
                let mut labels = Vec::new();
                while self.peek() != &Token::RParen {
                    labels.push(self.sconst()?);
                    if !self.eat(&Token::Comma) {
                        break;
                    }
                }
                self.expect(&Token::RParen)?;
                return Ok(Statement::CreateType { name, def: TypeDef::Enum(labels) });
            }
            if self.eat_kw("range") {
                // definition
                self.expect(&Token::LParen)?;
                let mut attrs = Vec::new();
                loop {
                    let loc = self.loc();
                    let name = self.label()?;
                    let value = if self.eat_op("=") {
                        let loc = self.loc();
                        Some(match self.peek().clone() {
                            Token::String(s) => {
                                self.next();
                                TypeName { name: s, typmod: None, scale: None, loc }
                            }
                            Token::Integer(n) | Token::Float(n) => {
                                self.next();
                                TypeName { name: n, typmod: None, scale: None, loc }
                            }
                            _ if name == "subtype" => self.type_name()?,
                            _ => self.any_type_name()?,
                        })
                    } else {
                        None
                    };
                    attrs.push(crate::ast::RangeAttr { name, value, loc });
                    if !self.eat(&Token::Comma) {
                        break;
                    }
                }
                self.expect(&Token::RParen)?;
                return Ok(Statement::CreateType { name, def: TypeDef::Range(attrs) });
            }
            self.expect(&Token::LParen)?;
            let mut attrs = Vec::new();
            while self.peek() != &Token::RParen {
                attrs.push(self.type_attr()?);
                if !self.eat(&Token::Comma) {
                    break;
                }
            }
            self.expect(&Token::RParen)?;
            return Ok(Statement::CreateType { name, def: TypeDef::Composite(attrs) });
        }
        if self.peek() == &Token::LParen {
            return Ok(Statement::CreateType { name, def: TypeDef::Base(self.definition()?) });
        }
        Ok(Statement::CreateType { name, def: TypeDef::Shell })
    }

    /// TableFuncElement
    fn type_attr(&mut self) -> PgResult<TypeAttr> {
        let loc = self.loc();
        let name = self.ident()?;
        let ty = self.type_name()?;
        Ok(TypeAttr { name, ty, collate: self.collate()?, loc })
    }

    fn create_domain(&mut self) -> PgResult<Statement> {
        let name = self.qualified_name()?;
        self.eat_kw("as");
        let ty = self.type_name()?;
        let mut collate = None;
        let mut constraints = Vec::new();
        loop {
            if let Some(c) = self.collate()? {
                if collate.replace(c).is_some() {
                    return Err(PgError::new(code::SYNTAX_ERROR, "multiple COLLATE clauses not allowed"));
                }
                continue;
            }
            let Some(c) = self.domain_constraint(false)? else { break };
            constraints.push(c);
        }
        Ok(Statement::CreateType { name, def: TypeDef::Domain { ty, collate, constraints } })
    }

    /// ColConstraint of a domain, or DomainConstraint (`added`: of ALTER
    /// DOMAIN ... ADD)
    fn domain_constraint(&mut self, added: bool) -> PgResult<Option<DomainConstraint>> {
        use DomainConstraintKind as K;
        let loc = self.loc();
        let name = if self.eat_kw("constraint") { Some(self.ident()?) } else { None };
        let refused = |state, m: &str| K::Refused(state, m.to_string());
        let kind = if self.eat_kw("check") {
            let mut tc = TableConstraint { check: Some(self.paren_expr()?), ..Default::default() };
            if added {
                self.constraint_attrs(&mut tc, "CHECK constraints", false)?;
            } else if self.is_kw("no") && self.is_kw_at(1, "inherit") {
                self.next();
                self.next();
                tc.no_inherit = true;
            }
            K::Check { expr: tc.check.expect("just parsed"), not_valid: tc.not_valid, no_inherit: tc.no_inherit }
        } else if self.is_kw("not") && self.is_kw_at(1, "null") {
            self.next();
            self.next();
            let mut tc = TableConstraint::default();
            if added {
                self.constraint_attrs(&mut tc, "NOT NULL constraints", false)?;
            } else if self.is_kw("no") && self.is_kw_at(1, "inherit") {
                self.next();
                self.next();
                tc.no_inherit = true;
            }
            K::NotNull { no_inherit: tc.no_inherit }
        } else if added {
            return Err(self.syntax_error());
        } else if self.eat_kw("null") {
            K::Null
        } else if self.eat_kw("default") {
            K::Default(self.b_expr()?)
        } else if self.eat_kw("unique") {
            refused("42601", "unique constraints not possible for domains")
        } else if self.eat_kw("primary") {
            self.expect_kw("key")?;
            refused("42601", "primary key constraints not possible for domains")
        } else if self.eat_kw("references") {
            self.references_tail(false)?;
            refused("42601", "foreign key constraints not possible for domains")
        } else if self.is_kw("generated") {
            self.next();
            if !self.eat_kw("always") {
                self.expect_kw("by")?;
                self.expect_kw("default")?;
            }
            self.expect_kw("as")?;
            if self.eat_kw("identity") {
                if self.eat(&Token::LParen) {
                    while self.seq_opt_elem()?.is_some() {}
                    self.expect(&Token::RParen)?;
                }
            } else {
                self.paren_expr()?;
                let _ = self.eat_kw("stored") || self.eat_kw("virtual");
            }
            refused("0A000", "specifying GENERATED not supported for domains")
        } else if self.is_kw("deferrable") || self.is_kw("initially") || (self.is_kw("not") && self.is_kw_at(1, "deferrable")) {
            if !self.eat_kw("deferrable") {
                self.next();
                self.next();
            }
            refused("0A000", "specifying constraint deferrability not supported for domains")
        } else if self.is_kw("enforced") || (self.is_kw("not") && self.is_kw_at(1, "enforced")) {
            if !self.eat_kw("enforced") {
                self.next();
                self.next();
            }
            refused("42P16", "specifying constraint enforceability not supported for domains")
        } else if name.is_some() {
            return Err(self.syntax_error());
        } else {
            return Ok(None);
        };
        Ok(Some(DomainConstraint { name, kind, loc }))
    }

    /// AlterTypeStmt, AlterEnumStmt, AlterDomainStmt and their like
    fn alter_type(&mut self, domain: bool) -> PgResult<Statement> {
        use AlterTypeAction as A;
        let name = self.any_type_name()?;
        let done = |action| Ok(Statement::AlterType { domain, name, action });
        if self.eat_kw("rename") {
            if self.eat_kw("to") {
                return done(A::Rename(self.ident()?));
            }
            if domain {
                self.expect_kw("constraint")?;
                let from = self.ident()?;
                self.expect_kw("to")?;
                return done(A::RenameConstraint { from, to: self.ident()? });
            }
            if self.eat_kw("value") {
                let from = self.sconst()?;
                self.expect_kw("to")?;
                return done(A::RenameValue { from, to: self.sconst()? });
            }
            self.expect_kw("attribute")?;
            let from = self.ident()?;
            self.expect_kw("to")?;
            let to = self.ident()?;
            let cascade = self.drop_behavior();
            return done(A::RenameAttribute { from, to, cascade });
        }
        if self.eat_kw("owner") {
            self.expect_kw("to")?;
            return done(A::Owner(self.role_spec()?));
        }
        if self.is_kw("set") && self.is_kw_at(1, "schema") {
            self.next();
            self.next();
            return done(A::Schema(self.ident()?));
        }
        if domain {
            let action = if self.eat_kw("set") {
                if self.eat_kw("default") {
                    A::SetDefault(Some(self.expr()?))
                } else {
                    self.expect_kw("not")?;
                    self.expect_kw("null")?;
                    A::SetNotNull(true)
                }
            } else if self.eat_kw("add") {
                A::AddConstraint(self.domain_constraint(true)?.expect("one is there"))
            } else if self.eat_kw("validate") {
                self.expect_kw("constraint")?;
                A::ValidateConstraint(self.ident()?)
            } else {
                self.expect_kw("drop")?;
                if self.eat_kw("default") {
                    A::SetDefault(None)
                } else if self.eat_kw("not") {
                    self.expect_kw("null")?;
                    A::SetNotNull(false)
                } else {
                    self.expect_kw("constraint")?;
                    let if_exists = self.eat_kw("if");
                    if if_exists {
                        self.expect_kw("exists")?;
                    }
                    A::DropConstraint { name: self.ident()?, if_exists, cascade: self.drop_behavior() }
                }
            };
            return done(action);
        }
        if self.is_kw("add") && self.is_kw_at(1, "value") {
            self.next();
            self.next();
            let if_not_exists = self.eat_kw("if");
            if if_not_exists {
                self.expect_kw("not")?;
                self.expect_kw("exists")?;
            }
            let label = self.sconst()?;
            let after = self.eat_kw("after");
            let neighbor = if after || self.eat_kw("before") { Some(self.sconst()?) } else { None };
            return done(A::AddValue { label, if_not_exists, neighbor, after });
        }
        if self.is_kw("set") && self.peek_at(1) == &Token::LParen {
            return Err(PgError::new(code::FEATURE_NOT_SUPPORTED, "ALTER TYPE ... SET (...) is not implemented yet"));
        }
        let mut cmds = Vec::new();
        loop {
            let cmd = if self.eat_kw("add") {
                self.expect_kw("attribute")?;
                AttrCmd::Add { attr: self.type_attr()?, cascade: self.drop_behavior() }
            } else if self.eat_kw("drop") {
                self.expect_kw("attribute")?;
                let if_exists = self.eat_kw("if");
                if if_exists {
                    self.expect_kw("exists")?;
                }
                AttrCmd::Drop { name: self.ident()?, if_exists, cascade: self.drop_behavior() }
            } else {
                self.expect_kw("alter")?;
                self.expect_kw("attribute")?;
                let loc = self.loc();
                let name = self.ident()?;
                if self.eat_kw("set") {
                    self.expect_kw("data")?;
                }
                self.expect_kw("type")?;
                let ty = self.type_name()?;
                let collate = self.collate()?;
                AttrCmd::Alter { attr: TypeAttr { name, ty, collate, loc }, cascade: self.drop_behavior() }
            };
            cmds.push(cmd);
            if !self.eat(&Token::Comma) {
                break;
            }
        }
        done(A::Attributes(cmds))
    }

    fn routine_kind(&mut self) -> Option<RoutineKind> {
        if self.eat_kw("function") {
            Some(RoutineKind::Function)
        } else if self.eat_kw("procedure") {
            Some(RoutineKind::Procedure)
        } else if self.eat_kw("routine") {
            Some(RoutineKind::Routine)
        } else if self.eat_kw("aggregate") {
            Some(RoutineKind::Aggregate)
        } else {
            None
        }
    }

    /// func_name, in the schemas there are
    fn function_name(&mut self) -> PgResult<String> {
        let parts = self.any_name()?;
        match parts.as_slice() {
            [n] => Ok(n.clone()),
            [s, n] => Ok(self.marked(s, n)),
            _ => Err(PgError::new(code::SYNTAX_ERROR, format!("improper qualified name (too many dotted names): {}", parts.join(".")))),
        }
    }

    /// OPERATOR CLASS (true) or FAMILY, if that comes next
    fn op_object(&mut self) -> Option<bool> {
        let class = self.is_kw_at(1, "class");
        if !self.is_kw("operator") || !(class || self.is_kw_at(1, "family")) || self.peek_at(2) == &Token::Dot {
            return None;
        }
        self.next();
        self.next();
        Some(class)
    }

    /// any_name USING name
    fn op_object_name(&mut self) -> PgResult<(String, String)> {
        let name = self.function_name()?;
        self.expect_kw("using")?;
        Ok((name, self.ident()?))
    }

    /// TEXT SEARCH and the class of object, if that comes next
    fn text_search(&mut self) -> PgResult<Option<TsClass>> {
        if self.eat_kw("collation") {
            return Ok(Some(TsClass::Collation));
        }
        if self.eat_kw("conversion") {
            return Ok(Some(TsClass::Conversion));
        }
        if !self.is_kw("text") || !self.is_kw_at(1, "search") {
            return Ok(None);
        }
        self.next();
        self.next();
        for (word, class) in [("parser", TsClass::Parser), ("dictionary", TsClass::Dictionary), ("template", TsClass::Template), ("configuration", TsClass::Config)] {
            if self.eat_kw(word) {
                return Ok(Some(class));
            }
        }
        Err(self.syntax_error())
    }

    /// any_name_list
    fn any_name_list(&mut self) -> PgResult<Vec<String>> {
        let mut names = vec![self.qualified_name()?];
        while self.eat(&Token::Comma) {
            names.push(self.qualified_name()?);
        }
        Ok(names)
    }

    /// AlterTSDictionaryStmt, AlterTSConfigurationStmt, and what of
    /// RenameStmt, AlterObjectSchemaStmt and AlterOwnerStmt is about them
    fn alter_text_search(&mut self, class: TsClass) -> PgResult<Statement> {
        let name = self.qualified_name()?;
        if class == TsClass::Collation && self.eat_kw("refresh") {
            self.expect_kw("version")?;
            return Ok(Statement::RefreshCollation { name });
        }
        if class == TsClass::Dictionary && self.peek() == &Token::LParen {
            return Ok(Statement::AlterTsDictionary { name, defs: self.definition()? });
        }
        let action = if self.eat_kw("rename") {
            self.expect_kw("to")?;
            AlterOpObject::Rename(self.ident()?)
        } else if self.is_kw("owner") && class.owned() {
            self.next();
            self.expect_kw("to")?;
            AlterOpObject::Owner(self.role_spec()?)
        } else if self.eat_kw("set") {
            self.expect_kw("schema")?;
            AlterOpObject::Schema(self.ident()?)
        } else if class == TsClass::Config && (self.is_kw("add") || self.is_kw("alter") || self.is_kw("drop")) {
            let what = if self.eat_kw("add") { 'a' } else if self.eat_kw("alter") { 'u' } else { self.next(); 'd' };
            self.expect_kw("mapping")?;
            let if_exists = what == 'd' && self.eat_kw("if");
            if if_exists {
                self.expect_kw("exists")?;
            }
            let mut tokens = vec![];
            if what != 'u' || self.is_kw("for") {
                self.expect_kw("for")?;
                tokens.push(self.ident()?);
                while self.eat(&Token::Comma) {
                    tokens.push(self.ident()?);
                }
            }
            let action = if what == 'd' {
                TsMapping::Drop { if_exists }
            } else if what == 'u' && (tokens.is_empty() || self.is_kw("replace")) {
                self.expect_kw("replace")?;
                let old = self.qualified_name()?;
                self.expect_kw("with")?;
                TsMapping::Replace { old, new: self.qualified_name()? }
            } else {
                self.expect_kw("with")?;
                TsMapping::With { dictionaries: self.any_name_list()?, over: what == 'u' }
            };
            return Ok(Statement::AlterTsConfig(Box::new(AlterTsConfigStmt { name, tokens, action })));
        } else {
            return Err(self.syntax_error());
        };
        Ok(Statement::AlterTsObject { class, name, action })
    }

    /// CreateOpClassStmt and CreateOpFamilyStmt
    fn create_op_object(&mut self, class: bool) -> PgResult<Statement> {
        if !class {
            let (name, method) = self.op_object_name()?;
            return Ok(Statement::CreateOpFamily { name, method });
        }
        let name = self.function_name()?;
        let default = self.eat_kw("default");
        self.expect_kw("for")?;
        self.expect_kw("type")?;
        let ty = self.func_type()?;
        self.expect_kw("using")?;
        let method = self.ident()?;
        let family = if self.eat_kw("family") { Some(self.function_name()?) } else { None };
        self.expect_kw("as")?;
        let mut items = vec![self.opclass_item(false)?];
        while self.eat(&Token::Comma) {
            items.push(self.opclass_item(false)?);
        }
        Ok(Statement::CreateOpClass(Box::new(CreateOpClassStmt { name, default, ty, method, family, items })))
    }

    fn type_list(&mut self) -> PgResult<Vec<TypeName>> {
        self.expect(&Token::LParen)?;
        let mut v = vec![self.func_type()?];
        while self.eat(&Token::Comma) {
            v.push(self.func_type()?);
        }
        self.expect(&Token::RParen)?;
        Ok(v)
    }

    /// opclass_item, or opclass_drop
    fn opclass_item(&mut self, drop: bool) -> PgResult<OpItem> {
        if !drop && self.eat_kw("storage") {
            return Ok(OpItem::Storage(self.func_type()?));
        }
        let func = self.is_kw("function");
        if !func && !self.is_kw("operator") {
            return Err(self.syntax_error());
        }
        self.next();
        let Token::Integer(n) = self.peek().clone() else { return Err(self.syntax_error()) };
        let number: i32 = n.parse().map_err(|_| self.syntax_error())?;
        self.next();
        if func {
            let types = if drop || self.peek() == &Token::LParen { self.type_list()? } else { vec![] };
            let func = if drop { None } else { Some(self.function_with_argtypes(RoutineKind::Function)?) };
            return Ok(OpItem::Function { number, func, types });
        }
        if drop {
            let mut types = self.type_list()?.into_iter();
            let (left, right) = (types.next(), types.next());
            if types.next().is_some() {
                return Err(PgError::new(code::SYNTAX_ERROR, "one or two argument types must be specified"));
            }
            return Ok(OpItem::Operator { number, op: OperatorRef { name: String::new(), left, right }, typed: true, sort: None });
        }
        let start = self.i;
        let name = self.any_operator()?;
        let typed = self.peek() == &Token::LParen;
        let op = if typed {
            self.i = start;
            self.operator_with_argtypes()?
        } else {
            OperatorRef { name, left: None, right: None }
        };
        let mut sort = None;
        if self.eat_kw("for") {
            if self.eat_kw("order") {
                self.expect_kw("by")?;
                sort = Some(self.function_name()?);
            } else {
                self.expect_kw("search")?;
            }
        }
        Ok(OpItem::Operator { number, op, typed, sort })
    }

    /// OPERATOR ( any_operator )
    fn qualified_operator(&mut self) -> PgResult<String> {
        self.next();
        self.expect(&Token::LParen)?;
        let op = self.any_operator()?;
        self.expect(&Token::RParen)?;
        // (nothing comes before pg_catalog, unless the path says so)
        Ok(match crate::names::explicit(&op) {
            Some("pg_catalog") if !crate::names::path().explicit_system => crate::names::bare(&op).to_string(),
            _ => op,
        })
    }

    /// any_operator: [schema .] operator
    fn any_operator(&mut self) -> PgResult<String> {
        let mut parts = Vec::new();
        while !matches!(self.peek(), Token::Op(_)) {
            parts.push(self.ident()?);
            self.expect(&Token::Dot)?;
        }
        match self.peek().clone() {
            Token::Op(o) if !matches!(o.as_str(), "=>" | ":=" | "::" | ":" | "..") => {
                self.next();
                match parts.as_slice() {
                    [] => Ok(o),
                    // (marked with public too: without a schema, one is
                    // looked for along the path)
                    [s] | [_, s] => Ok(crate::names::qualified(s, &o)),
                    _ => Err(PgError::new(code::SYNTAX_ERROR, format!("improper qualified name (too many dotted names): {}.{o}", parts.join(".")))),
                }
            }
            _ => Err(self.syntax_error()),
        }
    }

    /// operator_with_argtypes
    fn operator_with_argtypes(&mut self) -> PgResult<OperatorRef> {
        let name = self.any_operator()?;
        self.expect(&Token::LParen)?;
        let arg = |p: &mut Self| Ok::<_, PgError>(if p.eat_kw("none") { None } else { Some(p.func_type()?) });
        let left = arg(self)?;
        if left.is_some() && self.peek() == &Token::RParen {
            let e = PgError::new(code::SYNTAX_ERROR, "missing argument").with_hint("Use NONE to denote the missing argument of a unary operator.");
            return Err(crate::analyze::errpos(e, self.loc().get()));
        }
        self.expect(&Token::Comma)?;
        let right = if left.is_none() { Some(self.func_type()?) } else { arg(self)? };
        self.expect(&Token::RParen)?;
        Ok(OperatorRef { name, left, right })
    }

    /// definition: ( name [= value], ... )
    fn definition(&mut self) -> PgResult<Vec<DefElem>> {
        self.expect(&Token::LParen)?;
        let mut out = Vec::new();
        loop {
            let name = self.label()?;
            let arg = if self.eat_op("=") { Some(self.def_arg()?) } else { None };
            out.push(DefElem { name, arg });
            if !self.eat(&Token::Comma) {
                break;
            }
        }
        self.expect(&Token::RParen)?;
        Ok(out)
    }

    /// def_arg
    fn def_arg(&mut self) -> PgResult<DefArg> {
        let end = |t: &Token| matches!(t, Token::Comma | Token::RParen);
        match self.peek().clone() {
            Token::String(s) => {
                self.next();
                return Ok(DefArg::String(s));
            }
            Token::Integer(n) | Token::Float(n) => {
                self.next();
                return Ok(DefArg::Number(n));
            }
            Token::Op(o) if matches!(o.as_str(), "+" | "-") && matches!(self.peek_at(1), Token::Integer(_) | Token::Float(_)) => {
                self.next();
                let (Token::Integer(n) | Token::Float(n)) = self.next() else { unreachable!() };
                return Ok(DefArg::Number(if o == "-" { format!("-{n}") } else { n }));
            }
            Token::Op(_) => return Ok(DefArg::Operator(self.any_operator()?)),
            Token::Word(w) if end(self.peek_at(1)) && (w == "none" || !self.at_ident()) => {
                self.next();
                return Ok(DefArg::Word(w));
            }
            Token::Word(w) if w == "operator" && self.peek_at(1) == &Token::LParen => {
                self.next();
                self.next();
                let o = self.any_operator()?;
                self.expect(&Token::RParen)?;
                return Ok(DefArg::Operator(o));
            }
            _ => {}
        }
        // a name with nothing behind it
        let start = self.i;
        let mut names = None;
        if self.at_name()
            && let Ok(n) = self.function_name()
        {
            if end(self.peek()) {
                names = Some(n);
            } else if self.peek() == &Token::LParen && matches!(self.peek_at(1), Token::Word(_) | Token::QuotedIdent(_)) {
                // (as GenericType takes them, which means nothing here)
                let mut depth = 0;
                loop {
                    match self.next() {
                        Token::LParen => depth += 1,
                        Token::RParen => depth -= 1,
                        Token::Eof => return Err(self.syntax_error()),
                        _ => {}
                    }
                    if depth == 0 {
                        break;
                    }
                }
                if end(self.peek()) {
                    return Ok(DefArg::Type { names: Some(n.clone()), ty: TypeName { name: n, typmod: None, scale: None, loc: Loc::NONE }, setof: false });
                }
            }
        }
        self.i = start;
        let setof = self.eat_kw("setof");
        let ty = match self.func_type() {
            Ok(t) => t,
            // (what is only the name of a function)
            Err(_) if let Some(n) = &names => {
                self.i = start;
                self.function_name()?;
                TypeName { name: n.clone(), typmod: None, scale: None, loc: Loc::NONE }
            }
            Err(e) => return Err(e),
        };
        Ok(DefArg::Type { names, ty, setof })
    }

    /// function_with_argtypes
    fn function_with_argtypes(&mut self, kind: RoutineKind) -> PgResult<FunctionRef> {
        let name = self.function_name()?;
        if kind == RoutineKind::Aggregate {
            // aggregate_with_argtypes
            let args = self.aggr_args()?.0;
            return Ok(FunctionRef { name, args: Some(args.into_iter().map(|p| (p.mode, p.ty)).collect()) });
        }
        if self.peek() != &Token::LParen {
            return Ok(FunctionRef { name, args: None });
        }
        self.next();
        let mut args = Vec::new();
        while self.peek() != &Token::RParen {
            let p = self.func_arg()?;
            args.push((p.mode, p.ty));
            if !self.eat(&Token::Comma) {
                break;
            }
        }
        self.expect(&Token::RParen)?;
        Ok(FunctionRef { name, args: Some(args) })
    }

    /// arg_class, if there is one
    fn arg_class(&mut self) -> Option<char> {
        // a mode is followed by more than the end of the argument
        if matches!(self.peek_at(1), Token::Comma | Token::RParen) {
            return None;
        }
        if self.eat_kw("in") {
            return Some(if self.eat_kw("out") { 'b' } else { 'i' });
        }
        for (kw, m) in [("out", 'o'), ("inout", 'b'), ("variadic", 'v')] {
            if self.eat_kw(kw) {
                return Some(m);
            }
        }
        None
    }

    /// func_type without SETOF: a type, or column%TYPE
    fn func_type(&mut self) -> PgResult<TypeName> {
        let (loc, start) = (self.loc(), self.i);
        if self.at_name() && self.peek_at(1) == &Token::Dot && !self.is_kw("pg_catalog") {
            let mut parts = vec![self.label()?];
            while self.eat(&Token::Dot) {
                parts.push(self.label()?);
            }
            if self.eat_op("%") {
                self.expect_kw("type")?;
                let n = parts.len();
                let rel = if n > 2 { self.marked(&parts[n - 3], &parts[n - 2]) } else { parts[n - 2].clone() };
                return Ok(TypeName { name: format!("{rel}.{}%TYPE", parts[n - 1]), typmod: None, scale: None, loc });
            }
            if parts.len() > 2 {
                return Err(crate::analyze::errpos(PgError::new(code::UNDEFINED_OBJECT, format!("type \"{}\" does not exist", parts.join("."))), loc.get()));
            }
            self.i = start;
        }
        self.type_name()
    }

    /// DefineStmt for an aggregate
    fn create_aggregate(&mut self, or_replace: bool) -> PgResult<Statement> {
        self.next();
        let name = self.function_name()?;
        // old_aggr_definition: the first word has a value
        let old = self.peek() == &Token::LParen && matches!(self.peek_at(1), Token::Word(_) | Token::QuotedIdent(_)) && self.peek_at(2) == &Token::Op("=".into());
        let (args, direct) = if old {
            (None, -1)
        } else {
            let (a, d) = self.aggr_args()?;
            (Some(a), d)
        };
        let defs = self.definition()?;
        Ok(Statement::CreateAggregate(Box::new(CreateAggregateStmt { or_replace, name, args, direct, defs })))
    }

    /// aggr_args, and the number of direct arguments (-1 without ORDER BY)
    fn aggr_args(&mut self) -> PgResult<(Vec<FunctionParam>, i32)> {
        self.expect(&Token::LParen)?;
        if self.eat_op("*") {
            self.expect(&Token::RParen)?;
            return Ok((vec![], -1));
        }
        let list = |p: &mut Self| {
            let mut v = vec![p.func_arg()?];
            while p.eat(&Token::Comma) {
                v.push(p.func_arg()?);
            }
            Ok::<_, PgError>(v)
        };
        let mut args = if self.is_kw("order") && self.is_kw_at(1, "by") { vec![] } else { list(self)? };
        let mut direct = -1;
        if self.eat_kw("order") {
            self.expect_kw("by")?;
            direct = args.len() as i32;
            let at = self.loc();
            let ordered = list(self)?;
            // makeOrderedSetArgs(): a VARIADIC argument is given twice
            match args.last() {
                Some(last) if last.mode == 'v' => {
                    if !matches!(ordered.as_slice(), [o] if o.mode == 'v' && o.ty.name == last.ty.name) {
                        let e = PgError::new(code::FEATURE_NOT_SUPPORTED, "an ordered-set aggregate with a VARIADIC direct argument must have one VARIADIC aggregated argument of the same data type");
                        return Err(crate::analyze::errpos(e, at.get()));
                    }
                }
                _ => args.extend(ordered),
            }
        }
        self.expect(&Token::RParen)?;
        Ok((args, direct))
    }

    /// func_arg: [mode] [name] [mode] type
    fn func_arg(&mut self) -> PgResult<FunctionParam> {
        let loc = self.loc();
        let mut mode = self.arg_class();
        let start = self.i;
        // without a name the type ends the argument
        if !self.is_kw("setof") {
            let ty = self.func_type();
            let ends = matches!(self.peek(), Token::Comma | Token::RParen) || self.is_kw("default") || self.is_op("=") || self.is_op(":=") || self.is_kw("order");
            if let Ok(ty) = ty
                && ends
            {
                return Ok(FunctionParam { name: String::new(), mode: mode.unwrap_or('i'), ty, setof: false, default: None, loc });
            }
            self.i = start;
        }
        let name = if self.is_kw("setof") { String::new() } else { self.label()? };
        if mode.is_none() {
            mode = self.arg_class();
        }
        let setof = self.eat_kw("setof");
        let ty = self.func_type()?;
        Ok(FunctionParam { name, mode: mode.unwrap_or('i'), ty, setof, default: None, loc })
    }

    fn numeric_value(&mut self) -> PgResult<f64> {
        self.numeric_only()?.parse::<f64>().map_err(|_| self.syntax_error())
    }

    /// common_func_opt_item (ALTER), createfunc_opt_item
    fn function_option(&mut self, alter: bool) -> PgResult<Option<(FnOption, Loc)>> {
        let loc = self.loc();
        let o = if self.eat_kw("called") {
            for kw in ["on", "null", "input"] {
                self.expect_kw(kw)?;
            }
            FnOption::Strict(false)
        } else if self.is_kw("returns") && self.is_kw_at(1, "null") {
            for kw in ["returns", "null", "on", "null", "input"] {
                self.expect_kw(kw)?;
            }
            FnOption::Strict(true)
        } else if self.is_kw("aggregate") && matches!(self.peek_at(1), Token::String(_)) && !alter {
            self.next();
            FnOption::Aggregate(self.sconst()?)
        } else if self.eat_kw("strict") {
            FnOption::Strict(true)
        } else if self.eat_kw("immutable") {
            FnOption::Volatility('i')
        } else if self.eat_kw("stable") {
            FnOption::Volatility('s')
        } else if self.eat_kw("volatile") {
            FnOption::Volatility('v')
        } else if self.is_kw("external") || self.is_kw("security") {
            self.eat_kw("external");
            self.expect_kw("security")?;
            let definer = self.eat_kw("definer");
            if !definer {
                self.expect_kw("invoker")?;
            }
            FnOption::Security(definer)
        } else if self.eat_kw("leakproof") {
            FnOption::Leakproof(true)
        } else if self.is_kw("not") {
            self.next();
            self.expect_kw("leakproof")?;
            FnOption::Leakproof(false)
        } else if self.eat_kw("cost") {
            FnOption::Cost(self.numeric_value()?)
        } else if self.eat_kw("rows") {
            FnOption::Rows(self.numeric_value()?)
        } else if self.eat_kw("support") {
            self.any_name()?;
            FnOption::Support
        } else if self.eat_kw("parallel") {
            FnOption::Parallel(self.label()?)
        } else if self.eat_kw("reset") {
            if self.eat_kw("all") { FnOption::Reset(None) } else { FnOption::Reset(Some(self.any_name()?.join("."))) }
        } else if self.eat_kw("set") {
            let name = self.any_name()?.join(".").to_lowercase();
            if self.eat_kw("from") {
                self.expect_kw("current")?;
                FnOption::Set(name, None)
            } else {
                if !self.eat_op("=") {
                    self.expect_kw("to")?;
                }
                if self.eat_kw("default") {
                    FnOption::Reset(Some(name))
                } else {
                    let mut items = Vec::new();
                    loop {
                        items.push(match self.next() {
                            Token::Word(s) | Token::QuotedIdent(s) | Token::String(s) | Token::Integer(s) | Token::Float(s) => s,
                            _ => return Err(self.syntax_error()),
                        });
                        if !self.eat(&Token::Comma) {
                            break;
                        }
                    }
                    FnOption::Set(name, Some(items.join(", ")))
                }
            }
        } else if alter {
            return Ok(None);
        } else if self.eat_kw("language") {
            match self.next() {
                Token::Word(s) | Token::QuotedIdent(s) | Token::String(s) => FnOption::Language(s),
                _ => return Err(self.syntax_error()),
            }
        } else if self.eat_kw("window") {
            FnOption::Window
        } else if self.eat_kw("as") {
            let body = self.sconst()?;
            let second = if self.eat(&Token::Comma) { Some(self.sconst()?) } else { None };
            FnOption::As(body, second)
        } else {
            return Ok(None);
        };
        Ok(Some((o, loc)))
    }

    /// Where the text of a string token starts, and whether quotes in it
    /// are doubled; None if it is written in another way
    fn body_start(&self, tok: usize) -> Option<(usize, bool)> {
        let t = &self.toks[tok];
        let raw = &self.sql[t.pos..t.end];
        let start = if let Some(rest) = raw.strip_prefix('$') { rest.find('$').map(|n| (n + 2, false)) } else { raw.starts_with('\'').then_some((1, true)) };
        start.map(|(n, escaped)| (self.sql[..t.pos + n].chars().count(), escaped))
    }

    /// CreateFunctionStmt
    fn create_function(&mut self, or_replace: bool) -> PgResult<Statement> {
        let procedure = self.routine_kind() == Some(RoutineKind::Procedure);
        let name = self.function_name()?;
        let mut params = Vec::new();
        self.expect(&Token::LParen)?;
        while self.peek() != &Token::RParen {
            // rustyelephant extension, in stored definitions: a column of
            // RETURNS TABLE
            let table = self.is_kw("table") && self.at_name() && !matches!(self.peek_at(1), Token::Comma | Token::RParen);
            if table {
                self.next();
            }
            let mut p = self.func_arg()?;
            if table {
                p.mode = 't';
            }
            if self.eat_kw("default") || self.eat_op("=") || self.eat_op(":=") {
                p.default = Some(self.expr()?);
            }
            params.push(p);
            if !self.eat(&Token::Comma) {
                break;
            }
        }
        self.expect(&Token::RParen)?;
        let (mut returns, mut table) = (None, false);
        if !procedure && self.is_kw("returns") && !self.is_kw_at(1, "null") {
            self.next();
            if self.is_kw("table") && self.peek_at(1) == &Token::LParen {
                self.next();
                self.next();
                table = true;
                loop {
                    let loc = self.loc();
                    let name = self.label()?;
                    let ty = self.func_type()?;
                    params.push(FunctionParam { name, mode: 't', ty, setof: false, default: None, loc });
                    if !self.eat(&Token::Comma) {
                        break;
                    }
                }
                self.expect(&Token::RParen)?;
                // mergeTableFuncParameters()
                if let Some(p) = params.iter().find(|p| matches!(p.mode, 'o' | 'b')) {
                    return Err(crate::analyze::errpos(PgError::new(code::SYNTAX_ERROR, "OUT and INOUT arguments aren't allowed in TABLE functions"), p.loc.get()));
                }
            } else {
                let setof = self.eat_kw("setof");
                returns = Some((self.func_type()?, setof));
            }
        }
        let mut options = Vec::new();
        let (mut body_at, mut comment) = (None, None);
        loop {
            if self.is_kw("as") && matches!(self.peek_at(1), Token::String(_)) {
                body_at = self.body_start(self.i + 1);
            }
            // rustyelephant extension, in stored definitions
            if self.is_kw("comment") && matches!(self.peek_at(1), Token::String(_)) {
                self.next();
                comment = Some(self.sconst()?);
                continue;
            }
            match self.function_option(false)? {
                Some(o) => options.push(o),
                None => break,
            }
        }
        // opt_routine_body
        let text = |p: &Self, from: usize, to: usize| p.sql[p.toks[from].pos..p.toks[to - 1].end].to_string();
        let body = if self.eat_kw("return") {
            let from = self.i;
            let e = self.expr()?;
            Some(crate::functions::Body::Return(Box::new(e), text(self, from, self.i)))
        } else if self.is_kw("begin") && self.is_kw_at(1, "atomic") {
            self.next();
            self.next();
            let mut stmts = Vec::new();
            loop {
                while self.eat(&Token::Semicolon) {}
                if self.eat_kw("end") {
                    break;
                }
                let from = self.i;
                let stmt = if self.eat_kw("return") {
                    let expr = self.expr()?;
                    Statement::Select(Box::new(SelectStmt { targets: vec![SelectItem::Expr { expr, alias: None }], ..Default::default() }))
                } else {
                    self.statement()?
                };
                let sql = text(self, from, self.i);
                self.expect(&Token::Semicolon)?;
                stmts.push((stmt, sql));
            }
            Some(crate::functions::Body::Atomic(stmts))
        } else {
            None
        };
        Ok(Statement::CreateFunction(Box::new(CreateFunctionStmt { procedure, or_replace, name, params, returns, table, options, body, body_at, comment })))
    }

    /// index_params, or ExclusionConstraintList
    fn index_elems(&mut self, exclude: bool) -> PgResult<Vec<IndexElem>> {
        self.expect(&Token::LParen)?;
        let mut elems = Vec::new();
        loop {
            // index_elem
            let loc = self.loc();
            let (mut name, mut expr) = (None, None);
            if self.eat(&Token::LParen) {
                expr = Some(self.expr()?);
                self.expect(&Token::RParen)?;
            } else if matches!(self.peek_at(1), Token::LParen | Token::Dot) {
                // func_expr_windowless
                let at = self.i;
                let e = match self.peek().clone() {
                    Token::Word(w) if sqljson::is_function(&w) && self.peek_at(1) == &Token::LParen => self.json_function(&w)?,
                    _ => self.column_or_func()?,
                };
                if matches!(e, Expr::ColumnRef(..)) {
                    self.i = at + 1;
                    return Err(self.syntax_error());
                }
                expr = Some(e);
            } else {
                name = Some(self.ident()?);
            }
            let collation = self.collate()?.map(|c| c.name);
            // opt_qualified_name: the operator class
            let opclass = if matches!(self.peek(), Token::Comma | Token::RParen) || ["asc", "desc", "nulls", "with"].iter().any(|k| self.is_kw(k)) || self.is_kw("statistics") && matches!(self.peek_at(1), Token::Integer(_)) { None } else { Some(self.qualified_name()?) };
            let params = if opclass.is_some() && self.peek() == &Token::LParen { self.rel_options()? } else { vec![] };
            let desc = !self.eat_kw("asc") && self.eat_kw("desc");
            let mut nulls_first = None;
            if self.eat_kw("nulls") {
                nulls_first = Some(self.eat_kw("first"));
                if nulls_first == Some(false) {
                    self.expect_kw("last")?;
                }
            }
            // (in stored definitions, the oid)
            let excl = match self.is_kw("with") && (exclude || matches!(self.peek_at(1), Token::Integer(_))) {
                true => {
                    self.next();
                    Some(match self.peek().clone() {
                        Token::Integer(_) => ExclOp::Oid(self.oid()?),
                        _ if self.is_kw("operator") && self.peek_at(1) == &Token::LParen => {
                            self.next();
                            self.next();
                            let op = self.any_operator()?;
                            self.expect(&Token::RParen)?;
                            ExclOp::Name(op)
                        }
                        _ => ExclOp::Name(self.any_operator()?),
                    })
                }
                false if exclude => return Err(self.syntax_error()),
                false => None,
            };
            let target = match (self.is_kw("statistics"), self.peek_at(1).clone()) {
                (true, Token::Integer(n)) => {
                    self.next();
                    self.next();
                    n.parse().ok()
                }
                _ => None,
            };
            elems.push(IndexElem { name, expr, collation, opclass, params, desc, nulls_first, excl, loc, target });
            if !self.eat(&Token::Comma) {
                break;
            }
        }
        self.expect(&Token::RParen)?;
        Ok(elems)
    }

    /// CreateStatsStmt
    fn create_statistics(&mut self) -> PgResult<Statement> {
        let if_not_exists = self.eat_kw("if");
        if if_not_exists {
            self.expect_kw("not")?;
            self.expect_kw("exists")?;
        }
        let named = if_not_exists || !(self.is_kw("on") || self.peek() == &Token::LParen);
        let name = if named { Some(self.qualified_name()?) } else { None };
        // opt_name_list
        let kinds = if self.peek() == &Token::LParen { self.paren_ident_list()? } else { vec![] };
        self.expect_kw("on")?;
        let mut elems = Vec::new();
        loop {
            // stats_param
            let loc = self.loc();
            let (mut name, mut expr) = (None, None);
            if self.eat(&Token::LParen) {
                expr = Some(self.expr()?);
                self.expect(&Token::RParen)?;
            } else if matches!(self.peek(), Token::Word(_) | Token::QuotedIdent(_)) && (matches!(self.peek_at(1), Token::Comma) || self.is_kw_at(1, "from")) {
                name = Some(self.ident()?);
            } else {
                // func_expr_windowless
                let at = self.i;
                let e = match self.peek().clone() {
                    Token::Word(w) if sqljson::is_function(&w) && self.peek_at(1) == &Token::LParen => self.json_function(&w)?,
                    _ => self.column_or_func()?,
                };
                if matches!(e, Expr::ColumnRef(..)) {
                    self.i = at + 1;
                    return Err(self.syntax_error());
                }
                expr = Some(e);
            }
            elems.push(IndexElem { name, expr, loc, ..Default::default() });
            if !self.eat(&Token::Comma) {
                break;
            }
        }
        self.expect_kw("from")?;
        let from = self.from_list()?;
        let table = match &from[..] {
            [FromItem::Table { name, .. }] => Some(name.clone()),
            _ => None,
        };
        Ok(Statement::CreateStats(Box::new(CreateStatsStmt { name, if_not_exists, kinds, elems, table, tables: from.len(), comment: None })))
    }

    /// AlterStatsStmt, and RENAME, OWNER and SCHEMA
    fn alter_statistics(&mut self) -> PgResult<Statement> {
        let if_exists = self.eat_kw("if");
        if if_exists {
            self.expect_kw("exists")?;
        }
        let name = self.qualified_name()?;
        let action = if !if_exists && self.eat_kw("rename") {
            self.expect_kw("to")?;
            StatsAction::Object(AlterOpObject::Rename(self.ident()?))
        } else if !if_exists && self.eat_kw("owner") {
            self.expect_kw("to")?;
            StatsAction::Object(AlterOpObject::Owner(self.role_spec()?))
        } else {
            self.expect_kw("set")?;
            if !if_exists && self.eat_kw("schema") {
                StatsAction::Object(AlterOpObject::Schema(self.ident()?))
            } else {
                self.expect_kw("statistics")?;
                // set_statistics_value
                if self.eat_kw("default") {
                    StatsAction::Target(None)
                } else {
                    let minus = self.eat_op("-");
                    if !minus {
                        self.eat_op("+");
                    }
                    match self.next() {
                        Token::Integer(n) => match n.parse::<i32>() {
                            Ok(n) => StatsAction::Target(Some(if minus { -n } else { n })),
                            Err(_) => {
                                self.i -= 1;
                                return Err(self.syntax_error());
                            }
                        },
                        _ => {
                            self.i -= 1;
                            return Err(self.syntax_error());
                        }
                    }
                }
            }
        };
        Ok(Statement::AlterStats { name, if_exists, action })
    }

    /// CREATE [UNIQUE] INDEX [CONCURRENTLY] [IF NOT EXISTS] [name] ON table [USING btree] (col [ASC|DESC] [NULLS ...], ...)
    fn create_index(&mut self, unique: bool) -> PgResult<Statement> {
        if self.eat_kw("concurrently") {
            // a normal build is already safe against concurrent writers (they retry)
        }
        let mut if_not_exists = false;
        if self.is_kw("if") {
            self.next();
            self.expect_kw("not")?;
            self.expect_kw("exists")?;
            if_not_exists = true;
        }
        let name = if self.is_kw("on") && !if_not_exists { None } else { Some(self.ident()?) };
        self.expect_kw("on")?;
        let (table, only, _) = self.relation_expr()?;
        let method = if self.eat_kw("using") { self.ident()? } else { String::new() };
        let elems = self.index_elems(false)?;
        let include = if self.eat_kw("include") { self.index_elems(false)? } else { vec![] };
        let nulls_not_distinct = self.null_treatment()?;
        let with = self.index_options()?;
        let tablespace = self.opt_tablespace()?;
        let pred = if self.eat_kw("where") { Some(self.expr()?) } else { None };
        let parent = self.parent_index()?;
        // rustyelephant extension, in stored definitions
        let invalid = self.eat_kw("invalid");
        let period = self.is_kw("without") && self.is_kw_at(1, "overlaps");
        if period {
            self.next();
            self.next();
        }
        let tail = IndexTail { include, nulls_not_distinct, with, tablespace, replident: self.is_replica_identity(), clustered: self.eat_kw("clustered") };
        Ok(Statement::CreateIndex(CreateIndexStmt { name, table, method, elems, pred, unique, if_not_exists, only, parent, invalid, period, tail }))
    }

    /// interval field qualifier: YEAR | MONTH | DAY | HOUR | MINUTE | SECOND [TO ...]
    /// opt_interval: the fields of the typmod, and the precision
    fn interval_qualifier(&mut self) -> Option<(u32, Option<u32>)> {
        use crate::adt::datetime as dt;
        const FIELDS: [(&str, u32); 6] =
            [("year", dt::INTERVAL_YEAR), ("month", dt::INTERVAL_MONTH), ("day", dt::INTERVAL_DAY), ("hour", dt::INTERVAL_HOUR), ("minute", dt::INTERVAL_MINUTE), ("second", dt::INTERVAL_SECOND)];
        let find = |t: &Token| if let Token::Word(w) = t { FIELDS.iter().position(|f| f.0 == w) } else { None };
        let first = find(self.peek())?;
        self.next();
        let mut last = first;
        if self.is_kw("to")
            && let Some(l) = find(self.peek_at(1)).filter(|l| *l > first && (first == 0) == (*l == 1))
        {
            self.next();
            self.next();
            last = l;
        }
        let mut precision = None;
        if last == 5 && self.eat(&Token::LParen) {
            if let Token::Integer(n) = self.next() {
                precision = n.parse().ok();
            }
            let _ = self.expect(&Token::RParen);
        }
        Some((FIELDS[first..=last].iter().fold(0, |m, f| m | f.1), precision))
    }

    /// INTERVAL 'x' fields: what interval_in() with that typmod gives, in
    /// a form that every IntervalStyle reads
    fn apply_interval_qualifier(&mut self, lit: String) -> PgResult<String> {
        let Some((range, precision)) = self.interval_qualifier() else { return Ok(lit) };
        let v = crate::datetime::adjust_interval(crate::datetime::interval_in_range(&lit, range)?, range, precision);
        if !v.is_finite() {
            return Ok(lit);
        }
        Ok(crate::adt::datetime::encode_interval(v.months, v.days, v.micros, Default::default()))
    }

    /// ViewStmt, after CREATE [OR REPLACE] [TEMP] VIEW
    /// "CREATE FUNCTION is not implemented yet": the statement's next
    /// word names what is missing
    fn statement_not_implemented(&self, verb: &str) -> PgError {
        match self.peek() {
            Token::Word(w) => PgError::new(code::FEATURE_NOT_SUPPORTED, format!("{verb} {} is not implemented yet", w.to_uppercase())),
            _ => self.syntax_error(),
        }
    }

    /// ( TABLE 'text', COLUMN name 'text', ... ) in stored definitions
    fn view_comments(&mut self) -> PgResult<Vec<(crate::catalog::CommentTarget, String)>> {
        use crate::catalog::CommentTarget as T;
        let mut comments = Vec::new();
        self.expect(&Token::LParen)?;
        loop {
            let target = if self.eat_kw("table") {
                T::Table
            } else {
                self.expect_kw("column")?;
                T::Column(self.ident()?)
            };
            comments.push((target, self.sconst()?));
            if !self.eat(&Token::Comma) {
                break;
            }
        }
        self.expect(&Token::RParen)?;
        Ok(comments)
    }

    /// ViewStmt. `recursive`: CREATE RECURSIVE VIEW
    fn create_view(&mut self, or_replace: bool, recursive: bool) -> PgResult<Statement> {
        let name = self.qualified_name()?;
        let mut columns = Vec::new();
        let mut col_types = Vec::new();
        let mut col_collations = Vec::new();
        if recursive && self.peek() != &Token::LParen {
            return Err(self.syntax_error());
        }
        if self.eat(&Token::LParen) {
            loop {
                columns.push(self.ident()?);
                // rustyelephant extension, in stored definitions: the type
                if !matches!(self.peek(), Token::Comma | Token::RParen) {
                    col_types.push(self.type_name()?);
                    col_collations.push(self.collate()?.map(|c| c.name));
                }
                if !self.eat(&Token::Comma) {
                    break;
                }
            }
            self.expect(&Token::RParen)?;
        }
        // more of them. They come before AS: after the query, their names
        // could be read as the alias of its last table.
        let mut defaults = Vec::new();
        if self.eat_kw("defaults") {
            self.expect(&Token::LParen)?;
            loop {
                let c = self.ident()?;
                defaults.push((c, self.expr()?));
                if !self.eat(&Token::Comma) {
                    break;
                }
            }
            self.expect(&Token::RParen)?;
        }
        let mut comments = if self.eat_kw("comments") { self.view_comments()? } else { vec![] };
        let (mut check_option, mut invoker, mut barrier) = (None, None, None);
        if self.eat_kw("with") {
            for (n, v) in self.view_options(true)? {
                *(match n.as_str() {
                    "check_option" => &mut check_option,
                    "security_barrier" => &mut barrier,
                    _ => &mut invoker,
                }) = v;
            }
        }
        self.expect_kw("as")?;
        let start = self.toks[self.i].pos;
        let mut query = self.select_stmt()?;
        let end = self.toks[self.i].pos;
        let mut query_sql = self.sql[start..end].trim().to_string();
        if recursive {
            // makeRecursiveViewSelect(). (A comment may end the text)
            let bare = crate::names::bare(&name).to_string();
            let list: Vec<String> = columns.iter().map(|c| crate::pgcat::quote_identifier(c)).collect();
            let (list, of) = (list.join(", "), crate::pgcat::quote_identifier(&bare));
            query_sql = format!("WITH RECURSIVE {of}({list}) AS ({query_sql}\n) SELECT {list} FROM {of}");
            let cte = Cte { name: bare.clone(), columns: columns.clone(), materialized: None, query: Box::new(query), dml: None, result: None, search: None, cycle: None, loc: Loc::NONE };
            query = empty_select();
            query.with = Some(WithClause { recursive: true, ctes: vec![cte], outer: None });
            query.targets = columns.iter().map(|c| SelectItem::Expr { expr: Expr::ColumnRef(vec![c.clone()], Loc::NONE), alias: None }).collect();
            query.from = vec![FromItem::Table { name: bare, alias: None, col_aliases: vec![], loc: Loc::NONE, only: false }];
        }
        let check_at = self.loc();
        if self.is_kw("with") && (self.is_kw_at(1, "check") || self.is_kw_at(1, "cascaded") || self.is_kw_at(1, "local")) {
            self.next();
            let kind = if self.eat_kw("local") {
                "local"
            } else {
                self.eat_kw("cascaded");
                "cascaded"
            };
            self.expect_kw("check")?;
            self.expect_kw("option")?;
            if recursive {
                let e = PgError::new(code::FEATURE_NOT_SUPPORTED, "WITH CHECK OPTION not supported on recursive views");
                return Err(crate::analyze::errpos(e, check_at.get()));
            }
            if check_option.is_some() {
                return Err(PgError::new(code::SYNTAX_ERROR, "parameter \"check_option\" specified more than once"));
            }
            check_option = Some(kind.to_string());
        }
        // where definitions stored before DEFAULTS existed have them
        if self.eat_kw("comments") {
            comments = self.view_comments()?;
        }
        Ok(Statement::CreateView(Box::new(CreateViewStmt { name, temp_on: None, or_replace, columns, col_types, col_collations, query, query_sql, check_option, invoker, barrier, defaults, comments })))
    }

    /// CreateMatViewStmt, after CREATE [UNLOGGED] MATERIALIZED VIEW
    fn create_matview(&mut self) -> PgResult<Statement> {
        let mut if_not_exists = false;
        if self.is_kw("if") && self.is_kw_at(1, "not") {
            self.next();
            self.next();
            self.expect_kw("exists")?;
            if_not_exists = true;
        }
        let name = self.qualified_name()?;
        let columns = if self.peek() == &Token::LParen { self.paren_ident_list()? } else { vec![] };
        self.access_method()?;
        let options = self.table_options()?;
        let tablespace = self.opt_tablespace()?;
        self.expect_kw("as")?;
        if !(self.is_kw("select") || self.is_kw("values") || self.is_kw("with") || self.is_kw("table") || self.peek() == &Token::LParen) {
            return Err(self.syntax_error());
        }
        let (query, query_sql) = self.query_with_text()?;
        let with_data = self.with_data()?;
        Ok(Statement::CreateMatView(Box::new(CreateMatViewStmt { name, if_not_exists, unlogged: false, columns, query, query_sql, with_data, options, tablespace })))
    }

    fn query_with_text(&mut self) -> PgResult<(SelectStmt, String)> {
        let start = self.toks[self.i].pos;
        let query = self.select_stmt()?;
        Ok((query, self.sql[start..self.toks[self.i].pos].trim().to_string()))
    }

    /// opt_with_data
    fn with_data(&mut self) -> PgResult<bool> {
        if !(self.is_kw("with") && (self.is_kw_at(1, "data") || (self.is_kw_at(1, "no") && self.is_kw_at(2, "data")))) {
            return Ok(true);
        }
        self.next();
        let data = !self.eat_kw("no");
        self.expect_kw("data")?;
        Ok(data)
    }

    /// table_access_method_clause
    fn access_method(&mut self) -> PgResult<()> {
        if self.eat_kw("using") {
            let m = self.label()?;
            if m != "heap" {
                return Err(PgError::new(code::UNDEFINED_OBJECT, format!("access method \"{m}\" does not exist")));
            }
        }
        Ok(())
    }

    /// reloptions of a view: (check_option = local | cascaded), or just
    /// their names for RESET
    fn view_options(&mut self, values: bool) -> PgResult<Vec<(String, Option<String>)>> {
        self.expect(&Token::LParen)?;
        let mut found: Vec<(String, Option<String>)> = Vec::new();
        loop {
            let name = self.label()?;
            let value = if self.eat_op("=") {
                match self.next() {
                    Token::Word(s) | Token::QuotedIdent(s) | Token::String(s) | Token::Integer(s) | Token::Float(s) => Some(s),
                    _ => return Err(self.syntax_error()),
                }
            } else {
                None
            };
            match name.as_str() {
                "check_option" if values => {
                    let v = value.unwrap_or_else(|| "true".into());
                    if v != "local" && v != "cascaded" {
                        return Err(PgError::new(code::INVALID_PARAMETER_VALUE, format!("invalid value for enum option \"check_option\": {v}"))
                            .with_detail("Valid values are \"local\" and \"cascaded\"."));
                    }
                    found.push((name, Some(v)));
                }
                "security_invoker" | "security_barrier" if values => {
                    let v = value.unwrap_or_else(|| "true".into());
                    if crate::roles::parse_bool(&v).is_none() {
                        return Err(PgError::new(code::INVALID_PARAMETER_VALUE, format!("invalid value for boolean option \"{name}\": {v}")));
                    }
                    found.push((name, Some(v)));
                }
                "check_option" | "security_invoker" | "security_barrier" => found.push((name, None)),
                _ => return Err(PgError::new(code::INVALID_PARAMETER_VALUE, format!("unrecognized parameter \"{name}\""))),
            }
            if !self.eat(&Token::Comma) {
                break;
            }
        }
        self.expect(&Token::RParen)?;
        Ok(found)
    }

    /// '(' Typename AS Typename ')'
    fn cast_types(&mut self) -> PgResult<(TypeName, TypeName)> {
        self.expect(&Token::LParen)?;
        let source = self.type_name()?;
        self.expect_kw("as")?;
        let target = self.type_name()?;
        self.expect(&Token::RParen)?;
        Ok((source, target))
    }

    fn drop(&mut self) -> PgResult<Statement> {
        self.expect_kw("drop")?;
        if self.eat_kw("tablespace") {
            let if_exists = self.eat_kw("if");
            if if_exists {
                self.expect_kw("exists")?;
            }
            return Ok(Statement::Tablespace(Box::new(crate::ast::TablespaceStmt { name: self.ident()?, cmd: crate::ast::TablespaceCmd::Drop { if_exists } })));
        }
        if self.is_kw("event") && self.is_kw_at(1, "trigger") {
            return self.drop_event_trigger();
        }
        if self.eat_kw("cast") {
            let if_exists = self.eat_kw("if");
            if if_exists {
                self.expect_kw("exists")?;
            }
            let (source, target) = self.cast_types()?;
            let cascade = self.eat_kw("cascade");
            if !cascade {
                self.eat_kw("restrict");
            }
            return Ok(Statement::DropCast { source, target, if_exists, cascade });
        }
        if let Some(s) = self.drop_role()? {
            return Ok(s);
        }
        if let Some(class) = self.text_search()? {
            let if_exists = self.eat_kw("if");
            if if_exists {
                self.expect_kw("exists")?;
            }
            let names = self.any_name_list()?;
            let cascade = self.eat_kw("cascade");
            if !cascade {
                self.eat_kw("restrict");
            }
            return Ok(Statement::DropTsObject { class, names, if_exists, cascade });
        }
        if let Some(class) = self.op_object() {
            let if_exists = self.eat_kw("if");
            if if_exists {
                self.expect_kw("exists")?;
            }
            let (name, method) = self.op_object_name()?;
            let cascade = self.eat_kw("cascade");
            if !cascade {
                self.eat_kw("restrict");
            }
            return Ok(Statement::DropOpObject { class, name, method, if_exists, cascade });
        }
        if self.is_kw("operator") && !matches!(self.peek_at(1), Token::Word(w) if matches!(w.as_str(), "class" | "family") && self.peek_at(2) != &Token::Dot) {
            self.next();
            let if_exists = self.eat_kw("if");
            if if_exists {
                self.expect_kw("exists")?;
            }
            let mut list = vec![self.operator_with_argtypes()?];
            while self.eat(&Token::Comma) {
                list.push(self.operator_with_argtypes()?);
            }
            let cascade = self.eat_kw("cascade");
            if !cascade {
                self.eat_kw("restrict");
            }
            return Ok(Statement::DropOperator { list, if_exists, cascade });
        }
        if let Some(kind) = self.routine_kind() {
            let if_exists = self.eat_kw("if");
            if if_exists {
                self.expect_kw("exists")?;
            }
            let mut names = vec![self.function_with_argtypes(kind)?];
            while self.eat(&Token::Comma) {
                names.push(self.function_with_argtypes(kind)?);
            }
            let cascade = self.eat_kw("cascade");
            if !cascade {
                self.eat_kw("restrict");
            }
            return Ok(Statement::DropFunction { kind, names, if_exists, cascade });
        }
        if self.is_kw("type") || self.is_kw("domain") {
            let domain = self.is_kw("domain");
            self.next();
            let if_exists = self.eat_kw("if");
            if if_exists {
                self.expect_kw("exists")?;
            }
            let mut names = vec![self.type_name()?];
            while self.eat(&Token::Comma) {
                names.push(self.type_name()?);
            }
            let cascade = self.drop_behavior();
            return Ok(Statement::DropType { domain, names, if_exists, cascade });
        }
        if self.is_kw("trigger") || self.is_kw("rule") {
            let rule = self.is_kw("rule");
            self.next();
            let if_exists = self.eat_kw("if");
            if if_exists {
                self.expect_kw("exists")?;
            }
            let name = self.ident()?;
            self.expect_kw("on")?;
            let table = self.qualified_name()?;
            let _ = self.eat_kw("cascade") || self.eat_kw("restrict");
            return Ok(if rule { Statement::DropRule { name, table, if_exists } } else { Statement::DropTrigger { name, table, if_exists } });
        }
        if self.eat_kw("statistics") {
            let if_exists = self.eat_kw("if");
            if if_exists {
                self.expect_kw("exists")?;
            }
            let mut names = vec![self.qualified_name()?];
            while self.eat(&Token::Comma) {
                names.push(self.qualified_name()?);
            }
            let cascade = self.eat_kw("cascade");
            if !cascade {
                self.eat_kw("restrict");
            }
            return Ok(Statement::DropStats { names, if_exists, cascade });
        }
        if self.eat_kw("publication") {
            return self.drop_publication();
        }
        if self.eat_kw("subscription") {
            return self.drop_subscription();
        }
        if self.eat_kw("policy") {
            let if_exists = self.eat_kw("if");
            if if_exists {
                self.expect_kw("exists")?;
            }
            let name = self.ident()?;
            self.expect_kw("on")?;
            let table = self.qualified_name()?;
            let _ = self.eat_kw("cascade") || self.eat_kw("restrict");
            return Ok(Statement::Policy(Box::new(PolicyStmt { name, table, cmd: PolicyCmd::Drop { if_exists } })));
        }
        let matview = self.is_kw("materialized") && self.is_kw_at(1, "view");
        if matview {
            self.next();
        }
        if self.eat_kw("view") {
            let mut if_exists = false;
            if self.eat_kw("if") {
                self.expect_kw("exists")?;
                if_exists = true;
            }
            let mut names = vec![self.qualified_name()?];
            while self.eat(&Token::Comma) {
                names.push(self.qualified_name()?);
            }
            let cascade = self.eat_kw("cascade");
            if !cascade {
                self.eat_kw("restrict");
            }
            return Ok(if matview { Statement::DropMatView { names, if_exists, cascade } } else { Statement::DropView { names, if_exists, cascade } });
        }
        if self.eat_kw("index") {
            self.eat_kw("concurrently");
            let mut if_exists = false;
            if self.eat_kw("if") {
                self.expect_kw("exists")?;
                if_exists = true;
            }
            let mut names = vec![self.qualified_name()?];
            while self.eat(&Token::Comma) {
                names.push(self.qualified_name()?);
            }
            let _ = self.eat_kw("cascade") || self.eat_kw("restrict");
            return Ok(Statement::DropIndex { names, if_exists });
        }
        if let Some(s) = self.drop_foreign()? {
            return Ok(s);
        }
        let foreign = self.is_kw("foreign") && self.is_kw_at(1, "table");
        if foreign {
            self.next();
        }
        let sequence = !foreign && self.eat_kw("sequence");
        let schema = !foreign && !sequence && self.eat_kw("schema");
        if !sequence && !schema && !self.eat_kw("table") {
            return Err(self.statement_not_implemented("DROP"));
        }
        let mut if_exists = false;
        if self.eat_kw("if") {
            self.expect_kw("exists")?;
            if_exists = true;
        }
        let one = |p: &mut Self| if schema { p.ident() } else { p.qualified_name() };
        let mut names = vec![one(self)?];
        while self.eat(&Token::Comma) {
            names.push(one(self)?);
        }
        let cascade = self.eat_kw("cascade");
        if !cascade {
            self.eat_kw("restrict");
        }
        if schema {
            return Ok(Statement::DropSchema { names, if_exists, cascade });
        }
        if sequence {
            return Ok(Statement::DropSequence { names, if_exists, cascade });
        }
        Ok(Statement::DropTable { names, if_exists, cascade, foreign })
    }

    /// SeqOptElem, or None when the next token does not start one
    fn seq_opt_elem(&mut self) -> PgResult<Option<SeqOption>> {
        let loc = self.loc();
        let no = |p: &Self, w: &str| p.is_kw("no") && p.is_kw_at(1, w);
        let kind = if self.eat_kw("as") {
            SeqOpt::As(self.type_name()?)
        } else if self.eat_kw("cache") {
            SeqOpt::Cache(self.numeric_only()?)
        } else if self.eat_kw("cycle") {
            SeqOpt::Cycle(true)
        } else if no(self, "cycle") || no(self, "maxvalue") || no(self, "minvalue") {
            self.next();
            match self.next() {
                Token::Word(w) if w == "cycle" => SeqOpt::Cycle(false),
                Token::Word(w) if w == "maxvalue" => SeqOpt::MaxValue(None),
                _ => SeqOpt::MinValue(None),
            }
        } else if self.eat_kw("increment") {
            self.eat_kw("by");
            SeqOpt::Increment(self.numeric_only()?)
        } else if self.eat_kw("logged") {
            SeqOpt::Logged
        } else if self.eat_kw("unlogged") {
            SeqOpt::Unlogged
        } else if self.eat_kw("maxvalue") {
            SeqOpt::MaxValue(Some(self.numeric_only()?))
        } else if self.eat_kw("minvalue") {
            SeqOpt::MinValue(Some(self.numeric_only()?))
        } else if self.is_kw("owned") && self.is_kw_at(1, "by") {
            self.next();
            self.next();
            SeqOpt::OwnedBy(self.any_name()?)
        } else if self.is_kw("sequence") && self.is_kw_at(1, "name") {
            self.next();
            self.next();
            SeqOpt::SequenceName(self.any_name()?)
        } else if self.eat_kw("start") {
            self.eat_kw("with");
            SeqOpt::Start(self.numeric_only()?)
        } else if self.eat_kw("restart") {
            if self.eat_kw("with") || matches!(self.peek(), Token::Integer(_) | Token::Float(_)) || self.is_op("+") || self.is_op("-") {
                SeqOpt::Restart(Some(self.numeric_only()?))
            } else {
                SeqOpt::Restart(None)
            }
        } else {
            return Ok(None);
        };
        Ok(Some(SeqOption { kind, loc }))
    }

    /// NumericOnly: [+|-] ICONST | FCONST, as written
    fn numeric_only(&mut self) -> PgResult<String> {
        let neg = if self.eat_op("-") {
            true
        } else {
            self.eat_op("+");
            false
        };
        match self.next() {
            Token::Integer(s) | Token::Float(s) => Ok(if neg { format!("-{s}") } else { s }),
            _ => {
                self.i -= 1;
                Err(self.syntax_error())
            }
        }
    }

    /// any_name: name { . name }
    fn any_name(&mut self) -> PgResult<Vec<String>> {
        let mut v = vec![self.ident()?];
        while self.eat(&Token::Dot) {
            v.push(self.label()?);
        }
        Ok(v)
    }

    /// generated_when: ALWAYS | BY DEFAULT
    fn generated_when(&mut self) -> PgResult<bool> {
        if self.eat_kw("always") {
            return Ok(true);
        }
        self.expect_kw("by")?;
        self.expect_kw("default")?;
        Ok(false)
    }

    /// GENERATED generated_when AS ( a_expr ) [STORED | VIRTUAL], if it is
    /// that and not an identity column
    fn generated_column(&mut self) -> PgResult<Option<(Expr, char)>> {
        let n = if self.is_kw_at(1, "always") { 2 } else { 3 };
        if !self.is_kw_at(n, "as") || self.is_kw_at(n + 1, "identity") {
            return Ok(None);
        }
        self.next();
        let at = self.loc();
        let always = self.generated_when()?;
        self.expect_kw("as")?;
        self.expect(&Token::LParen)?;
        let e = self.expr()?;
        self.expect(&Token::RParen)?;
        let kind = if self.eat_kw("stored") {
            crate::generated::STORED
        } else {
            self.eat_kw("virtual");
            crate::generated::VIRTUAL
        };
        if !always {
            return Err(errpos_loc(PgError::new(code::SYNTAX_ERROR, "for a generated column, GENERATED ALWAYS must be specified"), at));
        }
        Ok(Some((e, kind)))
    }

    /// GENERATED generated_when AS IDENTITY [ ( SeqOptList ) ]
    fn identity_spec(&mut self) -> PgResult<IdentitySpec> {
        let loc = self.loc();
        self.expect_kw("generated")?;
        let always = self.generated_when()?;
        self.expect_kw("as")?;
        self.expect_kw("identity")?;
        let mut options = Vec::new();
        if self.eat(&Token::LParen) {
            loop {
                match self.seq_opt_elem()? {
                    Some(o) => options.push(o),
                    None => return Err(self.syntax_error()),
                }
                if self.eat(&Token::RParen) {
                    break;
                }
            }
        }
        Ok(IdentitySpec { always, options, loc })
    }

    fn insert(&mut self) -> PgResult<Statement> {
        self.expect_kw("insert")?;
        self.expect_kw("into")?;
        let table_loc = self.loc();
        let table = self.qualified_name()?;
        let alias = if self.eat_kw("as") { Some(self.ident()?) } else { None };
        let (columns, column_locs, indirection) = if self.peek() == &Token::LParen && !self.is_kw_at(1, "select") && !self.is_kw_at(1, "values") { self.insert_column_list()? } else { (vec![], vec![], vec![]) };
        let overriding = self.overriding()?;
        let source = if self.eat_kw("default") {
            self.expect_kw("values")?;
            InsertSource::DefaultValues
        } else if self.is_kw("values") && !self.looks_like_set_op_after_values() {
            self.next();
            let mut rows: Vec<Vec<Expr>> = Vec::new();
            loop {
                let row = self.insert_row()?;
                // transformValuesClause(): at exprLocation() of the sublist
                // (row.* counts when it is known what it is)
                if let Some(first) = rows.first()
                    && row.len() != first.len()
                    && !row.iter().chain(first).any(crate::analyze::is_star)
                {
                    let at = row[0].location().map(|l| l + 1);
                    let mut e = PgError::new(code::SYNTAX_ERROR, "VALUES lists must all be the same length");
                    e.position = at;
                    return Err(e);
                }
                rows.push(row);
                if !self.eat(&Token::Comma) {
                    break;
                }
            }
            InsertSource::Values(rows)
        } else {
            InsertSource::Select(Box::new(self.select_stmt()?))
        };
        let on_conflict = if self.is_kw("on") { Some(Box::new(self.on_conflict(&table)?)) } else { None };
        let returning = self.returning()?;
        Ok(Statement::Insert(InsertStmt { with: None, table, table_loc, alias, columns, column_locs, indirection, source, on_conflict, returning, overriding, fills: false }))
    }

    /// '(' insert_column_list ')'
    #[allow(clippy::type_complexity)]
    fn insert_column_list(&mut self) -> PgResult<(Vec<String>, Vec<Loc>, Vec<Vec<Expr>>)> {
        let (mut columns, mut locs, mut behind) = (Vec::new(), Vec::new(), Vec::new());
        self.expect(&Token::LParen)?;
        loop {
            locs.push(self.loc());
            columns.push(self.ident()?);
            behind.push(self.target_indirection()?);
            if !self.eat(&Token::Comma) {
                break;
            }
        }
        self.expect(&Token::RParen)?;
        Ok((columns, locs, behind))
    }

    /// opt_indirection of a column that is assigned to
    fn target_indirection(&mut self) -> PgResult<Vec<Expr>> {
        // errors point at the target, which is one token before
        let loc = self.loc_back(1);
        let mut subs = Vec::new();
        loop {
            if self.eat(&Token::LBracket) {
                let sub = self.subscript()?;
                match subs.last_mut() {
                    Some(Expr::Subscript { subs, .. }) => subs.push(sub),
                    _ => subs.push(Expr::Subscript { expr: Box::new(Expr::Array(vec![], loc.clone())), subs: vec![sub] }),
                }
            } else if self.eat(&Token::Dot) {
                subs.push(Expr::Field { expr: Box::new(Expr::Default), name: self.label()?, loc: loc.clone() });
            } else {
                return Ok(subs);
            }
        }
    }

    /// [OVERRIDING override_kind VALUE]: SYSTEM (true) or USER
    fn overriding(&mut self) -> PgResult<Option<bool>> {
        if !self.eat_kw("overriding") {
            return Ok(None);
        }
        let system = self.eat_kw("system");
        if !system {
            self.expect_kw("user")?;
        }
        self.expect_kw("value")?;
        Ok(Some(system))
    }

    /// One row of VALUES
    fn insert_row(&mut self) -> PgResult<Vec<Expr>> {
        self.expect(&Token::LParen)?;
        let mut row = vec![self.insert_value()?];
        while self.eat(&Token::Comma) {
            row.push(self.insert_value()?);
        }
        self.expect(&Token::RParen)?;
        Ok(row)
    }

    /// opt_on_conflict
    fn on_conflict(&mut self, table: &str) -> PgResult<OnConflict> {
        let loc = self.loc();
        self.expect_kw("on")?;
        self.expect_kw("conflict")?;
        let infer = if self.is_kw("on") {
            self.next();
            self.expect_kw("constraint")?;
            Some(InferClause { elems: vec![], where_clause: None, constraint: Some(self.ident()?) })
        } else if self.peek() == &Token::LParen {
            // a plain column is reported at the parenthesis
            let at = self.loc();
            self.next();
            let mut elems = Vec::new();
            loop {
                elems.push(self.infer_elem(at)?);
                if !self.eat(&Token::Comma) {
                    break;
                }
            }
            self.expect(&Token::RParen)?;
            let where_clause = if self.eat_kw("where") { Some(self.expr()?) } else { None };
            Some(InferClause { elems, where_clause, constraint: None })
        } else {
            None
        };
        self.expect_kw("do")?;
        let mut update = UpdateStmt { with: None, only: false, multi: vec![], from: vec![], table: table.to_string(), table_loc: Loc::NONE, alias: None, assignments: vec![], target_locs: vec![], subscripts: vec![], where_clause: None, returning: Returning::default() };
        let mut lock = None;
        let action = if self.eat_kw("nothing") {
            return Ok(OnConflict { action: ConflictAction::Nothing, infer, update, loc, lock });
        } else if self.eat_kw("select") {
            lock = if self.is_kw("for") { Some(self.for_locking_strength()?) } else { None };
            ConflictAction::Select
        } else {
            self.expect_kw("update")?;
            self.expect_kw("set")?;
            (update.assignments, update.target_locs, update.subscripts, update.multi) = self.set_clause_list()?;
            ConflictAction::Update
        };
        if self.eat_kw("where") {
            update.where_clause = Some(self.expr()?);
        }
        Ok(OnConflict { action, infer, update, loc, lock })
    }

    /// index_elem of an inference clause
    fn infer_elem(&mut self, clause: Loc) -> PgResult<InferElem> {
        let loc = self.loc();
        let expr = if self.eat(&Token::LParen) {
            let e = self.expr()?;
            self.expect(&Token::RParen)?;
            e
        } else if self.peek_at(1) == &Token::LParen {
            self.column_or_func()?
        } else {
            Expr::ColumnRef(vec![self.ident()?], clause)
        };
        let collation = if self.eat_kw("collate") { Some(self.qualified_name()?) } else { None };
        let opclass = if matches!(self.peek(), Token::Comma | Token::RParen) || ["asc", "desc", "nulls"].iter().any(|k| self.is_kw(k)) {
            None
        } else {
            Some(self.qualified_name()?)
        };
        let ordering = self.eat_kw("asc") || self.eat_kw("desc");
        let nulls = self.eat_kw("nulls");
        if nulls && !self.eat_kw("first") {
            self.expect_kw("last")?;
        }
        Ok(InferElem { expr, collation, opclass, ordering, nulls, loc })
    }

    /// set_clause_list: the assignments, the locations of their columns,
    /// and their subscripts
    #[allow(clippy::type_complexity)]
    fn set_clause_list(&mut self) -> PgResult<(Vec<(String, Expr)>, Vec<Loc>, Vec<Vec<Expr>>, Vec<(usize, Expr)>)> {
        let mut assignments = Vec::new();
        let mut target_locs = Vec::new();
        let mut subscripts = Vec::new();
        let mut multi = Vec::new();
        loop {
            if self.eat(&Token::LParen) {
                // (a, b) = ROW(x, y) or (x, y)
                let mut cols = Vec::new();
                loop {
                    target_locs.push(self.loc());
                    cols.push(self.ident()?);
                    subscripts.push(self.target_indirection()?);
                    if !self.eat(&Token::Comma) {
                        break;
                    }
                }
                self.expect(&Token::RParen)?;
                if !self.eat_op("=") {
                    return Err(self.syntax_error());
                }
                let at = self.loc();
                let vals = if self.peek() == &Token::LParen && (self.is_kw_at(1, "select") || self.is_kw_at(1, "with") || self.is_kw_at(1, "values")) {
                    self.next();
                    let q = self.select_stmt()?;
                    self.expect(&Token::RParen)?;
                    self.multi_subquery(q, cols.len(), at, &mut multi)
                } else {
                    let vals = self.multi_values()?;
                    let star = |e: &Expr| matches!(e, Expr::ColumnRef(p, _) if p.len() > 1 && p.last().is_some_and(|x| x == "*"));
                    if vals.iter().any(star) && !vals.contains(&Expr::Default) {
                        // ROW(t.*, ...): as many values as t has columns
                        let item = |e: Expr| match e {
                            Expr::ColumnRef(p, l) if p.len() > 1 && p.last().is_some_and(|x| x == "*") => SelectItem::Star(Some(p[p.len() - 2].clone()), (l, l)),
                            expr => SelectItem::Expr { expr, alias: None },
                        };
                        let q = SelectStmt { targets: vals.into_iter().map(item).collect(), ..Default::default() };
                        self.multi_subquery(q, cols.len(), at, &mut multi)
                    } else {
                        vals
                    }
                };
                let cerr = |m: &str| errpos_loc(PgError::new(code::SYNTAX_ERROR, m), at);
                if vals.len() != cols.len() {
                    return Err(cerr("number of columns does not match number of values"));
                }
                for (c, e) in cols.into_iter().zip(vals) {
                    assignments.push((c, e));
                }
                if !self.eat(&Token::Comma) {
                    break;
                }
                continue;
            }
            target_locs.push(self.loc());
            let col = self.ident()?;
            subscripts.push(self.target_indirection()?);
            if !self.eat_op("=") {
                return Err(self.syntax_error());
            }
            let e = if self.eat_kw("default") { Expr::Default } else { self.expr()? };
            assignments.push((col, e));
            if !self.eat(&Token::Comma) {
                break;
            }
        }
        Ok((assignments, target_locs, subscripts, multi))
    }

    /// SET (a, b) = (SELECT ...)
    fn multi_subquery(&self, q: SelectStmt, n: usize, at: Loc, multi: &mut Vec<(usize, Expr)>) -> Vec<Expr> {
        // one subquery for each column
        let names: Vec<String> = (1..=n).map(|i| format!("column{i}")).collect();
        let vals = names
            .iter()
            .enumerate()
            .map(|(i, n)| {
                // errors of the assignment are the output column's
                let at = match q.targets.get(i) {
                    Some(SelectItem::Expr { expr, .. }) => expr.location().map_or(at, |l| Loc(l as i32)),
                    _ => at,
                };
                let one = SelectStmt {
                    targets: vec![SelectItem::Expr { expr: Expr::ColumnRef(vec![n.clone()], Loc::NONE), alias: None }],
                    from: vec![FromItem::Subquery { query: Box::new(q.clone()), alias: "multi".into(), col_aliases: names.clone(), lateral: false }],
                    ..Default::default()
                };
                Expr::ScalarSubquery(Box::new(one), at)
            })
            .collect();
        multi.push((n, Expr::Exists { query: Box::new(q), negated: false, loc: at }));
        vals
    }

    /// The right side of (a, b) = ...: a row's fields, each an expression
    /// or DEFAULT
    fn multi_values(&mut self) -> PgResult<Vec<Expr>> {
        let at = self.loc();
        let row = self.is_kw("row") && self.peek_at(1) == &Token::LParen;
        let not_row = |at: Loc| errpos_loc(PgError::new(code::FEATURE_NOT_SUPPORTED, "source for a multiple-column UPDATE item must be a sub-SELECT or ROW() expression"), at);
        if row {
            self.next();
        } else if self.peek() != &Token::LParen {
            self.expr()?;
            return Err(not_row(at));
        }
        self.expect(&Token::LParen)?;
        let mut vals = Vec::new();
        if row && self.eat(&Token::RParen) {
            return Ok(vals);
        }
        loop {
            vals.push(self.insert_value()?);
            if !self.eat(&Token::Comma) {
                break;
            }
        }
        self.expect(&Token::RParen)?;
        if vals.len() == 1 && !row {
            return Err(not_row(vals[0].location().map_or(at, |l| Loc(l as i32))));
        }
        Ok(vals)
    }

    fn looks_like_set_op_after_values(&self) -> bool {
        false
    }

    fn insert_value(&mut self) -> PgResult<Expr> {
        if self.eat_kw("default") { Ok(Expr::Default) } else { self.expr() }
    }

    /// returning_clause
    fn returning(&mut self) -> PgResult<Returning> {
        let mut r = Returning::default();
        if !self.eat_kw("returning") {
            return Ok(r);
        }
        if self.eat_kw("with") {
            self.expect(&Token::LParen)?;
            loop {
                let loc = self.loc();
                let new = self.eat_kw("new");
                if !new {
                    self.expect_kw("old")?;
                }
                self.expect_kw("as")?;
                r.options.push(ReturningOption { new, alias: self.ident()?, loc });
                if !self.eat(&Token::Comma) {
                    break;
                }
            }
            self.expect(&Token::RParen)?;
        }
        r.items = self.target_list()?;
        Ok(r)
    }

    /// where_or_current_clause
    fn where_or_current(&mut self) -> PgResult<Option<Expr>> {
        if !self.eat_kw("where") {
            return Ok(None);
        }
        if self.is_kw("current") && self.is_kw_at(1, "of") {
            self.expect_kw("current")?;
            self.expect_kw("of")?;
            return Ok(Some(Expr::CurrentOf(self.ident()?)));
        }
        Ok(Some(self.expr()?))
    }

    fn update(&mut self) -> PgResult<Statement> {
        self.expect_kw("update")?;
        let (table, only, table_loc) = self.relation_expr()?;
        let alias = self.opt_alias()?;
        self.expect_kw("set")?;
        let (assignments, target_locs, subscripts, multi) = self.set_clause_list()?;
        let from = if self.eat_kw("from") { self.from_list()? } else { vec![] };
        let where_clause = self.where_or_current()?;
        let returning = self.returning()?;
        Ok(Statement::Update(UpdateStmt { with: None, only, table, table_loc, alias, assignments, target_locs, subscripts, multi, from, where_clause, returning }))
    }

    /// MergeStmt
    fn merge(&mut self) -> PgResult<Statement> {
        self.expect_kw("merge")?;
        self.expect_kw("into")?;
        let (table, only, table_loc) = self.relation_expr()?;
        let alias = self.opt_alias()?;
        self.expect_kw("using")?;
        let source = self.from_item()?;
        self.expect_kw("on")?;
        let on = self.expr()?;
        let mut when = vec![self.merge_when(&table, table_loc)?];
        while self.is_kw("when") {
            when.push(self.merge_when(&table, table_loc)?);
        }
        let returning = self.returning()?;
        Ok(Statement::Merge(Box::new(MergeStmt { with: None, only, table, table_loc, alias, source, on, when, returning })))
    }

    /// merge_when_clause
    fn merge_when(&mut self, table: &str, table_loc: Loc) -> PgResult<MergeWhen> {
        self.expect_kw("when")?;
        let mut kind = MatchKind::Matched;
        if self.eat_kw("not") {
            self.expect_kw("matched")?;
            kind = MatchKind::NotMatchedByTarget;
            if self.eat_kw("by") {
                if self.eat_kw("source") {
                    kind = MatchKind::NotMatchedBySource;
                } else {
                    self.expect_kw("target")?;
                }
            }
        } else {
            self.expect_kw("matched")?;
        }
        let condition = if self.eat_kw("and") { Some(self.expr()?) } else { None };
        self.expect_kw("then")?;
        let table = table.to_string();
        let on_target = kind != MatchKind::NotMatchedByTarget;
        let action = if self.eat_kw("do") {
            self.expect_kw("nothing")?;
            MergeAction::Nothing
        } else if on_target && self.eat_kw("delete") {
            MergeAction::Delete
        } else if on_target && self.eat_kw("update") {
            self.expect_kw("set")?;
            let (assignments, target_locs, subscripts, multi) = self.set_clause_list()?;
            MergeAction::Update(UpdateStmt { with: None, only: false, table, table_loc, alias: None, assignments, target_locs, subscripts, multi, from: vec![], where_clause: None, returning: Returning::default() })
        } else if !on_target && self.eat_kw("insert") {
            // merge_insert
            let (columns, column_locs, indirection) = if self.peek() == &Token::LParen { self.insert_column_list()? } else { (vec![], vec![], vec![]) };
            let overriding = self.overriding()?;
            let source = if columns.is_empty() && overriding.is_none() && self.eat_kw("default") {
                self.expect_kw("values")?;
                InsertSource::DefaultValues
            } else {
                self.expect_kw("values")?;
                InsertSource::Values(vec![self.insert_row()?])
            };
            MergeAction::Insert(InsertStmt { with: None, table, table_loc, alias: None, columns, column_locs, indirection, source, on_conflict: None, returning: Returning::default(), overriding, fills: false })
        } else {
            return Err(self.syntax_error());
        };
        Ok(MergeWhen { kind, condition, action })
    }

    fn delete(&mut self) -> PgResult<Statement> {
        self.expect_kw("delete")?;
        self.expect_kw("from")?;
        let (table, only, table_loc) = self.relation_expr()?;
        let alias = self.opt_alias()?;
        let using = if self.eat_kw("using") { self.from_list()? } else { vec![] };
        let where_clause = self.where_or_current()?;
        let returning = self.returning()?;
        Ok(Statement::Delete(DeleteStmt { with: None, only, table, table_loc, alias, using, where_clause, returning }))
    }

    // ------------------------------------------------------------------
    // SELECT
    // ------------------------------------------------------------------

    /// select_stmt with set operations. UNION/EXCEPT bind looser than INTERSECT.
    fn select_stmt(&mut self) -> PgResult<SelectStmt> {
        let outer = self.with_names.len();
        let with = if self.is_kw("with") { Some(self.with_clause()?) } else { None };
        let mut s = self.select_body()?;
        self.with_names.truncate(outer);
        if with.is_some() {
            if s.with.is_some() {
                return Err(PgError::new(code::SYNTAX_ERROR, "multiple WITH clauses not allowed"));
            }
            s.with = with;
        }
        Ok(s)
    }

    /// CreateAsStmt: ... AS SelectStmt [WITH [NO] DATA]
    fn create_table_as(&mut self, name: String, if_not_exists: bool, columns: Vec<String>, options: Vec<crate::reloptions::RelOption>) -> PgResult<Statement> {
        let on_commit = self.on_commit()?;
        let tablespace = self.opt_tablespace()?;
        self.expect_kw("as")?;
        if self.is_kw("execute") {
            let stmt = self.statement()?;
            let into = Statement::CreateTableAs { name, if_not_exists, columns, query: Default::default(), with_data: self.with_data()?, select_into: false, on_commit, options, tablespace };
            return Ok(Statement::CreateAsExecute { into: Box::new(into), stmt: Box::new(stmt) });
        }
        if !(self.is_kw("select") || self.is_kw("values") || self.is_kw("with") || self.is_kw("table") || self.peek() == &Token::LParen) {
            return Err(self.syntax_error());
        }
        let query = self.select_stmt()?;
        let with_data = self.with_data()?;
        Ok(Statement::CreateTableAs { name, if_not_exists, columns, query: Box::new(query), with_data, select_into: false, on_commit, options, tablespace })
    }

    /// PreparableStmt, in a WITH clause
    fn preparable_stmt(&mut self) -> PgResult<Statement> {
        if self.is_kw("with") || self.is_kw("insert") || self.is_kw("update") || self.is_kw("delete") || self.is_kw("merge") {
            self.statement()
        } else {
            Ok(Statement::Select(Box::new(self.select_stmt()?)))
        }
    }

    /// with_clause: WITH [RECURSIVE] cte_list
    fn with_clause(&mut self) -> PgResult<WithClause> {
        self.expect_kw("with")?;
        let recursive = self.eat_kw("recursive");
        let mut ctes = Vec::new();
        loop {
            let loc = self.loc();
            let name = self.ident()?;
            let columns = if self.peek() == &Token::LParen { self.paren_ident_list()? } else { vec![] };
            if recursive {
                self.with_names.push(name.clone());
            }
            self.expect_kw("as")?;
            // opt_materialized: kept for pg_get_viewdef(); rustyelephant
            // evaluates each reference on its own
            let materialized = if self.eat_kw("not") {
                self.expect_kw("materialized")?;
                Some(false)
            } else {
                self.eat_kw("materialized").then_some(true)
            };
            self.expect(&Token::LParen)?;
            let (mut query, mut dml) = (SelectStmt::default(), None);
            match self.preparable_stmt()? {
                Statement::Select(s) => query = *s,
                s => dml = Some(Box::new(s)),
            }
            self.expect(&Token::RParen)?;
            let search = self.search_clause()?;
            let cycle = self.cycle_clause()?;
            if !recursive {
                self.with_names.push(name.clone());
            }
            ctes.push(Cte { name, columns, materialized, query: Box::new(query), dml, result: None, search, cycle, loc });
            if !self.eat(&Token::Comma) {
                break;
            }
        }
        Ok(WithClause { recursive, ctes, outer: None })
    }

    /// columnList
    fn column_list(&mut self) -> PgResult<Vec<String>> {
        let mut v = vec![self.ident()?];
        while self.eat(&Token::Comma) {
            v.push(self.ident()?);
        }
        Ok(v)
    }

    fn search_clause(&mut self) -> PgResult<Option<SearchClause>> {
        let loc = self.loc();
        if !self.eat_kw("search") {
            return Ok(None);
        }
        let breadth = self.eat_kw("breadth");
        if !breadth {
            self.expect_kw("depth")?;
        }
        self.expect_kw("first")?;
        self.expect_kw("by")?;
        let columns = self.column_list()?;
        self.expect_kw("set")?;
        Ok(Some(SearchClause { breadth, columns, seq: self.ident()?, loc }))
    }

    fn cycle_clause(&mut self) -> PgResult<Option<CycleClause>> {
        let loc = self.loc();
        if !self.eat_kw("cycle") {
            return Ok(None);
        }
        let columns = self.column_list()?;
        self.expect_kw("set")?;
        let mark = self.ident()?;
        let (mut value, mut default) = (Expr::Literal(Literal::Bool(true), Loc::NONE), Expr::Literal(Literal::Bool(false), Loc::NONE));
        if self.eat_kw("to") {
            value = self.aexpr_const()?;
            self.expect_kw("default")?;
            default = self.aexpr_const()?;
        }
        self.expect_kw("using")?;
        Ok(Some(CycleClause { columns, mark, value, default, path: self.ident()?, loc }))
    }

    /// AexprConst: a literal, also with a type before it. Or behind it, as
    /// pg_get_viewdef() has it: PostgreSQL does not take that back, so its
    /// own dumps of such a view fail there
    fn aexpr_const(&mut self) -> PgResult<Expr> {
        let start = self.i;
        let e = self.unary()?;
        let literal = |e: &Expr| matches!(e, Expr::Literal(..));
        if literal(&e) && !matches!(self.toks[start].tok, Token::Op(_)) || matches!(&e, Expr::Cast { expr, .. } if literal(expr) && !matches!(&self.toks[start].tok, Token::Word(w) if w == "cast")) {
            return Ok(e);
        }
        self.i = start;
        Err(self.syntax_error())
    }

    fn select_body(&mut self) -> PgResult<SelectStmt> {
        self.nested(Self::select_body_rule)
    }

    fn select_body_rule(&mut self) -> PgResult<SelectStmt> {
        let mut left = self.select_intersect()?;
        loop {
            let op = if self.eat_kw("union") {
                SetOp::Union
            } else if self.eat_kw("except") {
                SetOp::Except
            } else {
                break;
            };
            let all = self.eat_kw("all");
            if !all {
                self.eat_kw("distinct");
            }
            let right = self.select_intersect()?;
            left = chain_set_op(left, op, all, right);
            self.deeper(1)?;
        }
        self.select_tail(&mut left)?;
        Ok(left)
    }

    fn select_intersect(&mut self) -> PgResult<SelectStmt> {
        let mut left = self.select_primary()?;
        while self.eat_kw("intersect") {
            let all = self.eat_kw("all");
            if !all {
                self.eat_kw("distinct");
            }
            let right = self.select_primary()?;
            left = chain_set_op(left, SetOp::Intersect, all, right);
            self.deeper(1)?;
        }
        Ok(left)
    }

    fn select_primary(&mut self) -> PgResult<SelectStmt> {
        if self.eat(&Token::LParen) {
            let s = self.select_stmt()?;
            self.expect(&Token::RParen)?;
            return Ok(s);
        }
        let table_at = (self.loc(), Loc(self.loc().0 + 5));
        if self.eat_kw("table") {
            // TABLE relation_expr: SELECT * FROM relation_expr
            let (name, only, at) = self.relation_in_from()?;
            let mut s = empty_select();
            s.targets = vec![SelectItem::Star(None, table_at)];
            s.from = vec![FromItem::Table { name, alias: None, col_aliases: vec![], loc: at, only }];
            return Ok(s);
        }
        if self.eat_kw("values") {
            let mut rows: Vec<Vec<Expr>> = Vec::new();
            loop {
                self.expect(&Token::LParen)?;
                let mut row = vec![self.expr()?];
                while self.eat(&Token::Comma) {
                    row.push(self.expr()?);
                }
                self.expect(&Token::RParen)?;
                // transformValuesClause(): at exprLocation() of the sublist
                // (row.* counts when it is known what it is)
                if let Some(first) = rows.first()
                    && row.len() != first.len()
                    && !row.iter().chain(first).any(crate::analyze::is_star)
                {
                    let mut e = PgError::new(code::SYNTAX_ERROR, "VALUES lists must all be the same length");
                    e.position = row[0].location().map(|l| l + 1);
                    return Err(e);
                }
                rows.push(row);
                if !self.eat(&Token::Comma) {
                    break;
                }
            }
            // a single row is a SELECT of its expressions
            let first = rows[0].clone();
            return Ok(SelectStmt {
                targets: first
                    .into_iter()
                    .enumerate()
                    .map(|(i, e)| SelectItem::Expr { expr: e, alias: Some(format!("column{}", i + 1)) })
                    .collect(),
                one_row: rows.len() == 1,
                values: if rows.len() > 1 { rows } else { vec![] },
                ..empty_select()
            });
        }
        self.expect_kw("select")?;
        let mut s = empty_select();
        if self.eat_kw("distinct") {
            if self.eat_kw("on") {
                // DISTINCT ON '(' expr_list ')'
                self.expect(&Token::LParen)?;
                s.distinct_on.push(self.expr()?);
                while self.eat(&Token::Comma) {
                    s.distinct_on.push(self.expr()?);
                }
                self.expect(&Token::RParen)?;
            } else {
                s.distinct = true;
            }
        } else {
            self.eat_kw("all");
        }
        // PostgreSQL allows an empty target list: SELECT FROM t
        const AFTER: [&str; 14] = ["from", "into", "where", "group", "having", "window", "union", "intersect", "except", "order", "limit", "offset", "fetch", "for"];
        if !AFTER.iter().any(|k| self.is_kw(k)) && !matches!(self.peek(), Token::Eof | Token::Semicolon | Token::RParen) {
            s.targets = self.target_list()?;
        }
        if self.eat_kw("into") {
            // into_clause: INTO OptTempTableName
            let temp = self.opt_temp();
            let _ = !temp && self.eat_kw("unlogged");
            self.eat_kw("table");
            let at = self.loc();
            let mut name = self.qualified_name()?;
            if temp {
                Self::temp_name(&mut name, None)?;
            }
            s.into = Some((name, at));
        }
        if self.eat_kw("from") {
            s.from = self.from_list()?;
        }
        if self.eat_kw("where") {
            s.where_clause = Some(self.expr()?);
        }
        if self.eat_kw("group") {
            self.expect_kw("by")?;
            s.group_distinct = self.eat_kw("distinct");
            if !s.group_distinct {
                self.eat_kw("all");
            }
            s.group_by = self.group_by_list()?;
        }
        if self.eat_kw("having") {
            s.having = Some(self.expr()?);
        }
        // window_clause: WINDOW name AS (...), ...
        if self.eat_kw("window") {
            loop {
                let name = self.ident()?;
                self.expect_kw("as")?;
                let mut w = self.window_specification()?;
                w.name = Some(name);
                s.window.push(w);
                if !self.eat(&Token::Comma) {
                    break;
                }
            }
        }
        Ok(s)
    }

    /// CopyStmt
    fn copy(&mut self) -> PgResult<Statement> {
        self.expect_kw("copy")?;
        let mut st = CopyStmt {
            table: None,
            table_loc: Loc::NONE,
            query: None,
            dml: None,
            columns: vec![],
            is_from: false,
            is_program: false,
            filename: None,
            options: vec![],
            where_clause: None,
        };
        if self.eat(&Token::LParen) {
            // COPY '(' PreparableStmt ')' TO ...
            let start = self.i;
            if ["with", "insert", "update", "delete", "merge"].iter().any(|w| self.is_kw(w)) {
                match self.statement()? {
                    s @ (Statement::Insert(_) | Statement::Update(_) | Statement::Delete(_) | Statement::Merge(_)) => st.dml = Some(Box::new(s)),
                    _ => self.i = start,
                }
            } else if !self.is_kw("select") && !self.is_kw("values") && !self.is_kw("table") {
                return Err(self.syntax_error());
            }
            if st.dml.is_none() {
                st.query = Some(Box::new(self.select_stmt()?));
            }
            self.expect(&Token::RParen)?;
            let to_at = self.loc();
            self.expect_kw("to")?;
            st.is_program = self.eat_kw("program");
            st.filename = self.copy_file_name()?;
            if st.is_program && st.filename.is_none() {
                return Err(errpos_loc(PgError::new(code::SYNTAX_ERROR, "STDIN/STDOUT not allowed with PROGRAM"), to_at));
            }
            self.eat_kw("with");
            st.options = self.copy_options()?;
            return Ok(Statement::Copy(Box::new(st)));
        }
        let mut opts = Vec::new();
        if self.is_kw("binary") {
            let loc = self.loc();
            self.next();
            opts.push(CopyOption { name: "format".into(), arg: CopyArg::Str("binary".into()), loc });
        }
        st.table_loc = self.loc();
        st.table = Some(self.qualified_name()?);
        if self.peek() == &Token::LParen {
            st.columns = self.paren_ident_list()?;
        }
        st.is_from = if self.eat_kw("from") {
            true
        } else {
            self.expect_kw("to")?;
            false
        };
        st.is_program = self.eat_kw("program");
        let file_at = self.loc();
        st.filename = self.copy_file_name()?;
        // copy_delimiter: [USING] DELIMITERS 'x'
        let delim_at = self.loc();
        if self.is_kw("delimiters") || (self.is_kw("using") && self.is_kw_at(1, "delimiters")) {
            self.eat_kw("using");
            let at = self.loc();
            self.next();
            let _ = delim_at;
            opts.push(CopyOption { name: "delimiter".into(), arg: CopyArg::Str(self.sconst()?), loc: at });
        }
        if st.is_program && st.filename.is_none() {
            return Err(errpos_loc(PgError::new(code::SYNTAX_ERROR, "STDIN/STDOUT not allowed with PROGRAM"), file_at));
        }
        self.eat_kw("with");
        opts.extend(self.copy_options()?);
        st.options = opts;
        if self.is_kw("where") {
            let at = self.loc();
            self.next();
            let e = self.expr()?;
            if !st.is_from {
                return Err(errpos_loc(PgError::new(code::SYNTAX_ERROR, "WHERE clause not allowed with COPY TO").with_hint("Try the COPY (SELECT ... WHERE ...) TO variant."), at));
            }
            st.where_clause = Some(e);
        }
        Ok(Statement::Copy(Box::new(st)))
    }

    /// copy_file_name: Sconst | STDIN | STDOUT
    fn copy_file_name(&mut self) -> PgResult<Option<String>> {
        if self.eat_kw("stdin") || self.eat_kw("stdout") {
            return Ok(None);
        }
        Ok(Some(self.sconst()?))
    }

    fn sconst(&mut self) -> PgResult<String> {
        match self.peek().clone() {
            Token::String(s) => {
                self.next();
                Ok(s)
            }
            _ => Err(self.syntax_error()),
        }
    }

    /// copy_options: copy_opt_list | '(' copy_generic_opt_list ')'
    fn copy_options(&mut self) -> PgResult<Vec<CopyOption>> {
        let mut out = Vec::new();
        if self.peek() == &Token::LParen {
            self.next();
            loop {
                let loc = self.loc();
                let name = self.label()?;
                // copy_generic_opt_arg
                let arg = match self.peek().clone() {
                    Token::Comma | Token::RParen => CopyArg::None,
                    Token::String(s) => {
                        self.next();
                        CopyArg::Str(s)
                    }
                    Token::Integer(n) | Token::Float(n) => {
                        self.next();
                        CopyArg::Num(n)
                    }
                    Token::Op(o) if o == "-" || o == "+" => {
                        self.next();
                        match self.next() {
                            Token::Integer(n) | Token::Float(n) => CopyArg::Num(if o == "-" { format!("-{n}") } else { n }),
                            _ => return Err(self.syntax_error()),
                        }
                    }
                    Token::Op(o) if o == "*" => {
                        self.next();
                        CopyArg::Star
                    }
                    Token::LParen => {
                        self.next();
                        let mut v = Vec::new();
                        loop {
                            match self.next() {
                                Token::String(s) | Token::Word(s) | Token::QuotedIdent(s) => v.push(s),
                                _ => return Err(self.syntax_error()),
                            }
                            if !self.eat(&Token::Comma) {
                                break;
                            }
                        }
                        self.expect(&Token::RParen)?;
                        CopyArg::List(v)
                    }
                    Token::Word(w) if w == "true" || w == "on" => {
                        self.next();
                        CopyArg::Bool(true)
                    }
                    Token::Word(w) if w == "false" || w == "off" => {
                        self.next();
                        CopyArg::Bool(false)
                    }
                    Token::Word(w) | Token::QuotedIdent(w) => {
                        self.next();
                        CopyArg::Str(w)
                    }
                    _ => return Err(self.syntax_error()),
                };
                out.push(CopyOption { name, arg, loc });
                if !self.eat(&Token::Comma) {
                    break;
                }
            }
            self.expect(&Token::RParen)?;
            return Ok(out);
        }
        // copy_opt_list
        loop {
            let loc = self.loc();
            let o = |name: &str, arg: CopyArg| CopyOption { name: name.into(), arg, loc };
            if self.eat_kw("binary") {
                out.push(o("format", CopyArg::Str("binary".into())));
            } else if self.eat_kw("freeze") {
                out.push(o("freeze", CopyArg::Bool(true)));
            } else if self.eat_kw("delimiter") {
                self.eat_kw("as");
                out.push(o("delimiter", CopyArg::Str(self.sconst()?)));
            } else if self.eat_kw("null") {
                self.eat_kw("as");
                out.push(o("null", CopyArg::Str(self.sconst()?)));
            } else if self.eat_kw("csv") {
                out.push(o("format", CopyArg::Str("csv".into())));
            } else if self.eat_kw("json") {
                out.push(o("format", CopyArg::Str("json".into())));
            } else if self.eat_kw("json") {
                out.push(o("format", CopyArg::Str("json".into())));
            } else if self.eat_kw("header") {
                out.push(o("header", CopyArg::Bool(true)));
            } else if self.eat_kw("quote") {
                self.eat_kw("as");
                out.push(o("quote", CopyArg::Str(self.sconst()?)));
            } else if self.eat_kw("escape") {
                self.eat_kw("as");
                out.push(o("escape", CopyArg::Str(self.sconst()?)));
            } else if self.eat_kw("encoding") {
                out.push(o("encoding", CopyArg::Str(self.sconst()?)));
            } else if self.eat_kw("force") {
                let name = if self.eat_kw("quote") {
                    "force_quote"
                } else if self.eat_kw("not") {
                    self.expect_kw("null")?;
                    "force_not_null"
                } else {
                    self.expect_kw("null")?;
                    "force_null"
                };
                let arg = if self.eat_op("*") {
                    CopyArg::Star
                } else {
                    let mut v = vec![self.ident()?];
                    while self.eat(&Token::Comma) {
                        v.push(self.ident()?);
                    }
                    CopyArg::List(v)
                };
                out.push(o(name, arg));
            } else {
                break;
            }
        }
        Ok(out)
    }

    /// window_specification: '(' [existing_window_name] [PARTITION BY
    /// expr_list] [ORDER BY sortby_list] [frame_clause] ')'
    fn window_specification(&mut self) -> PgResult<WindowSpec> {
        let loc = self.loc();
        self.expect(&Token::LParen)?;
        // opt_existing_window_name: a ColId other than PARTITION, RANGE,
        // ROWS and GROUPS (which resolve the conflict towards no name)
        let refname = match self.peek() {
            Token::Word(w) if !["partition", "range", "rows", "groups"].contains(&w.as_str()) && !RESERVED.contains(&w.as_str()) => Some(self.ident()?),
            Token::QuotedIdent(_) => Some(self.ident()?),
            _ => None,
        };
        let mut partition_by = Vec::new();
        if self.is_kw("partition") && self.is_kw_at(1, "by") {
            self.next();
            self.next();
            partition_by = self.expr_list()?;
        }
        let order_by = if self.is_kw("order") && self.is_kw_at(1, "by") {
            self.next();
            self.next();
            self.order_list()?
        } else {
            vec![]
        };
        let mode = if self.eat_kw("range") {
            Some(FrameMode::Range)
        } else if self.eat_kw("rows") {
            Some(FrameMode::Rows)
        } else if self.eat_kw("groups") {
            Some(FrameMode::Groups)
        } else {
            None
        };
        let frame = match mode {
            None => None,
            Some(mode) => {
                let werr = |m: &str, at: Loc| errpos_loc(PgError::new("42P20", m), at);
                let (start, end, between) = if self.eat_kw("between") {
                    let l1 = self.loc();
                    let s = self.frame_bound()?;
                    self.expect_kw("and")?;
                    let l2 = self.loc();
                    let e = self.frame_bound()?;
                    use FrameBound as B;
                    if matches!(s, B::UnboundedFollowing) {
                        return Err(werr("frame start cannot be UNBOUNDED FOLLOWING", l1));
                    }
                    if matches!(e, B::UnboundedPreceding) {
                        return Err(werr("frame end cannot be UNBOUNDED PRECEDING", l2));
                    }
                    if matches!(s, B::CurrentRow) && matches!(e, B::Preceding(_)) {
                        return Err(werr("frame starting from current row cannot have preceding rows", l2));
                    }
                    if matches!(s, B::Following(_)) && matches!(e, B::Preceding(_) | B::CurrentRow) {
                        return Err(werr("frame starting from following row cannot have preceding rows", l2));
                    }
                    (s, e, true)
                } else {
                    let l1 = self.loc();
                    let s = self.frame_bound()?;
                    if matches!(s, FrameBound::UnboundedFollowing) {
                        return Err(werr("frame start cannot be UNBOUNDED FOLLOWING", l1));
                    }
                    if matches!(s, FrameBound::Following(_)) {
                        return Err(werr("frame starting from following row cannot end with current row", l1));
                    }
                    (s, FrameBound::CurrentRow, false)
                };
                // opt_window_exclusion_clause
                let exclude = if self.eat_kw("exclude") {
                    if self.eat_kw("current") {
                        self.expect_kw("row")?;
                        FrameExclude::CurrentRow
                    } else if self.eat_kw("group") {
                        FrameExclude::Group
                    } else if self.eat_kw("ties") {
                        FrameExclude::Ties
                    } else {
                        self.expect_kw("no")?;
                        self.expect_kw("others")?;
                        FrameExclude::NoOthers
                    }
                } else {
                    FrameExclude::NoOthers
                };
                Some(WindowFrame { mode, start, end, between, exclude })
            }
        };
        self.expect(&Token::RParen)?;
        Ok(WindowSpec { name: None, refname, partition_by, order_by, frame, loc })
    }

    /// frame_bound
    fn frame_bound(&mut self) -> PgResult<FrameBound> {
        if self.is_kw("unbounded") && (self.is_kw_at(1, "preceding") || self.is_kw_at(1, "following")) {
            self.next();
            return Ok(if self.eat_kw("preceding") {
                FrameBound::UnboundedPreceding
            } else {
                self.next();
                FrameBound::UnboundedFollowing
            });
        }
        if self.is_kw("current") && self.is_kw_at(1, "row") {
            self.next();
            self.next();
            return Ok(FrameBound::CurrentRow);
        }
        let e = self.expr()?;
        if self.eat_kw("preceding") {
            Ok(FrameBound::Preceding(Box::new(e)))
        } else if self.eat_kw("following") {
            Ok(FrameBound::Following(Box::new(e)))
        } else {
            Err(self.syntax_error())
        }
    }

    /// sortby_list: expr [ASC|DESC] [NULLS FIRST|LAST], ...
    fn order_list(&mut self) -> PgResult<Vec<OrderItem>> {
        let mut out = Vec::new();
        loop {
            let expr = self.expr()?;
            let mut using = None;
            let desc = if self.eat_kw("desc") {
                true
            } else if self.eat_kw("using") {
                // USING qual_all_Op: checked against the sort type's btree
                // operators by the binder
                let at = self.loc();
                match self.next() {
                    Token::Op(o) => using = Some((o, at)),
                    _ => {
                        self.i -= 1;
                        return Err(self.syntax_error());
                    }
                }
                false
            } else {
                self.eat_kw("asc");
                false
            };
            let mut nulls_first = None;
            // NULLS_LA: NULLS followed by FIRST or LAST
            if self.is_kw("nulls") && (self.is_kw_at(1, "first") || self.is_kw_at(1, "last")) {
                self.next();
                if self.eat_kw("first") {
                    nulls_first = Some(true);
                } else {
                    self.expect_kw("last")?;
                    nulls_first = Some(false);
                }
            }
            out.push(OrderItem { expr, desc, nulls_first, using });
            if !self.eat(&Token::Comma) {
                break;
            }
        }
        Ok(out)
    }

    /// ORDER BY / LIMIT / OFFSET / FETCH apply to the whole set-op result.
    fn select_tail(&mut self, s: &mut SelectStmt) -> PgResult<()> {
        if self.eat_kw("order") {
            self.expect_kw("by")?;
            s.order_by = self.order_list()?;
        }
        // FOR ... comes before or after LIMIT and OFFSET
        let first = self.for_locking_clause(&mut s.locking)?;
        for _ in 0..2 {
            if self.eat_kw("limit") {
                s.limit = if self.eat_kw("all") { None } else { Some(self.expr()?) };
            } else if self.eat_kw("offset") {
                s.offset = Some(self.expr()?);
                let _ = self.eat_kw("rows") || self.eat_kw("row");
            } else if self.eat_kw("fetch") {
                let _ = self.eat_kw("first") || self.eat_kw("next");
                s.limit = Some(if self.is_kw("row") || self.is_kw("rows") {
                    Expr::Literal(Literal::Integer("1".into()), Loc::NONE)
                } else {
                    self.expr_prec(Prec::Unary)?
                });
                let _ = self.eat_kw("rows") || self.eat_kw("row");
                self.expect_kw("only")?;
            }
        }
        if !first {
            self.for_locking_clause(&mut s.locking)?;
        }
        Ok(())
    }

    /// lock_type MODE
    fn lock_mode(&mut self) -> PgResult<LockMode> {
        let m = if self.eat_kw("access") {
            if self.eat_kw("share") {
                LockMode::AccessShare
            } else {
                self.expect_kw("exclusive")?;
                LockMode::AccessExclusive
            }
        } else if self.eat_kw("row") {
            if self.eat_kw("share") {
                LockMode::RowShare
            } else {
                self.expect_kw("exclusive")?;
                LockMode::RowExclusive
            }
        } else if self.eat_kw("exclusive") {
            LockMode::Exclusive
        } else {
            self.expect_kw("share")?;
            if self.eat_kw("update") {
                self.expect_kw("exclusive")?;
                LockMode::ShareUpdateExclusive
            } else if self.eat_kw("row") {
                self.expect_kw("exclusive")?;
                LockMode::ShareRowExclusive
            } else {
                LockMode::Share
            }
        };
        self.expect_kw("mode")?;
        Ok(m)
    }

    /// for_locking_clause; false if there is none
    fn for_locking_clause(&mut self, out: &mut Vec<LockingClause>) -> PgResult<bool> {
        if !self.is_kw("for") {
            return Ok(false);
        }
        if self.is_kw_at(1, "read") {
            self.next();
            self.next();
            self.expect_kw("only")?;
            return Ok(true);
        }
        while self.is_kw("for") {
            let strength = self.for_locking_strength()?;
            let mut rels = Vec::new();
            if self.eat_kw("of") {
                loop {
                    let loc = self.loc();
                    let name = self.ident()?;
                    let mut last = name;
                    let mut qualified = false;
                    while self.eat(&Token::Dot) {
                        qualified = true;
                        last = self.ident()?;
                    }
                    rels.push((last, qualified, loc));
                    if !self.eat(&Token::Comma) {
                        break;
                    }
                }
            }
            let wait = if self.eat_kw("nowait") {
                WaitPolicy::Error
            } else if self.eat_kw("skip") {
                self.expect_kw("locked")?;
                WaitPolicy::Skip
            } else {
                WaitPolicy::Block
            };
            out.push(LockingClause { strength, rels, wait });
        }
        Ok(true)
    }

    fn for_locking_strength(&mut self) -> PgResult<LockStrength> {
        self.expect_kw("for")?;
        Ok(if self.eat_kw("update") {
            LockStrength::Update
        } else if self.eat_kw("share") {
            LockStrength::Share
        } else if self.eat_kw("no") {
            self.expect_kw("key")?;
            self.expect_kw("update")?;
            LockStrength::NoKeyUpdate
        } else {
            self.expect_kw("key")?;
            self.expect_kw("share")?;
            LockStrength::KeyShare
        })
    }

    fn target_list(&mut self) -> PgResult<Vec<SelectItem>> {
        let mut v = vec![self.target()?];
        while self.eat(&Token::Comma) {
            v.push(self.target()?);
        }
        Ok(v)
    }

    fn target(&mut self) -> PgResult<SelectItem> {
        let start = self.loc();
        if self.eat_op("*") {
            return Ok(SelectItem::Star(None, (start, Loc(start.0 + 1))));
        }
        // t.*, unless it is an operand: then it is the whole row
        let operand = |t: &Token| match t {
            Token::Comma | Token::RParen | Token::QuotedIdent(_) => false,
            Token::Word(w) => ["is", "isnull", "notnull", "in", "not", "between", "like", "ilike", "similar", "and", "or", "operator", "collate"].contains(&w.as_str()),
            Token::Semicolon | Token::Eof => false,
            _ => true,
        };
        if self.at_ident() && self.peek_at(1) == &Token::Dot && matches!(self.peek_at(2), Token::Op(o) if o == "*") && !operand(self.peek_at(3)) {
            let t = self.ident()?;
            self.next();
            let end = Loc(self.loc().0 + 1);
            self.next();
            return Ok(SelectItem::Star(Some(t), (start, end)));
        }
        if self.at_ident() && self.peek_at(1) == &Token::Dot && self.is_name_at(2) && self.peek_at(3) == &Token::Dot && matches!(self.peek_at(4), Token::Op(o) if o == "*") && !operand(self.peek_at(5)) {
            let s = self.ident()?;
            self.next();
            let t = self.label()?;
            self.next();
            let end = Loc(self.loc().0 + 1);
            self.next();
            return Ok(SelectItem::Star(Some(crate::names::qualified(&s, &t)), (start, end)));
        }
        let expr = self.expr()?;
        // target_el: a_expr AS ColLabel | a_expr BareColLabel | a_expr
        let alias = if self.eat_kw("as") {
            Some(self.label()?)
        } else {
            match self.peek().clone() {
                Token::QuotedIdent(s) => {
                    self.next();
                    Some(s)
                }
                Token::Word(w) if crate::pgcat::is_bare_label(&w) => {
                    self.next();
                    Some(w)
                }
                _ => None,
            }
        };
        let next = self.loc();
        if let (Some(p), None, Some(next)) = (&mut self.places, &alias, next.get()) {
            p.items.push((next, expr.clone()));
        }
        Ok(SelectItem::Expr { expr, alias })
    }

    fn opt_alias(&mut self) -> PgResult<Option<String>> {
        if self.eat_kw("as") {
            return Ok(Some(self.ident()?));
        }
        if self.at_ident() && !self.is_join_keyword() {
            return Ok(Some(self.ident()?));
        }
        Ok(None)
    }

    fn is_join_keyword(&self) -> bool {
        // these are non-reserved in PG only in some contexts; treat as join syntax
        false
    }

    fn from_list(&mut self) -> PgResult<Vec<FromItem>> {
        let mut items = vec![self.from_item()?];
        while self.eat(&Token::Comma) {
            items.push(self.from_item()?);
            self.deeper(JOIN_LEVELS)?;
        }
        Ok(items)
    }

    fn from_item(&mut self) -> PgResult<FromItem> {
        self.nested(Self::from_item_rule)
    }

    fn from_item_rule(&mut self) -> PgResult<FromItem> {
        let left = self.from_primary()?;
        self.joins_after(left, false)
    }

    fn joins_follow(&self) -> bool {
        ["join", "inner", "left", "right", "full", "cross", "natural"].iter().any(|k| self.is_kw(k))
    }

    /// The joins of `left` with what follows. (`inside`: up to the ON that
    /// belongs to the join whose right side this is)
    fn joins_after(&mut self, left: FromItem, inside: bool) -> PgResult<FromItem> {
        let mut left = left;
        loop {
            if inside && (self.is_kw("on") || self.is_kw("using")) {
                break;
            }
            let at = self.loc();
            let kind = if self.eat_kw("cross") {
                self.expect_kw("join")?;
                JoinKind::Cross
            } else if self.eat_kw("natural") {
                // NATURAL join_type JOIN table_ref: no ON or USING may follow
                let kind = if self.eat_kw("left") {
                    JoinKind::Left
                } else if self.eat_kw("right") {
                    JoinKind::Right
                } else if self.eat_kw("full") {
                    JoinKind::Full
                } else {
                    self.eat_kw("inner");
                    JoinKind::Inner
                };
                if kind != JoinKind::Inner {
                    self.eat_kw("outer");
                }
                self.expect_kw("join")?;
                let right = self.from_primary()?;
                if self.is_kw("on") || self.is_kw("using") {
                    return Err(self.syntax_error());
                }
                let next = self.loc();
                if let (Some(p), Some(at), Some(next)) = (&mut self.places, at.get(), next.get()) {
                    p.naturals.push((at, next, kind));
                }
                left = FromItem::Join { kind, left: Box::new(left), right: Box::new(right), on: None, using: vec![], natural: Some(at), alias: None, using_alias: None };
                self.deeper(JOIN_LEVELS)?;
                continue;
            } else if self.eat_kw("join") {
                JoinKind::Inner
            } else if self.eat_kw("inner") {
                self.expect_kw("join")?;
                JoinKind::Inner
            } else if self.eat_kw("left") {
                self.eat_kw("outer");
                self.expect_kw("join")?;
                JoinKind::Left
            } else if self.eat_kw("right") {
                self.eat_kw("outer");
                self.expect_kw("join")?;
                JoinKind::Right
            } else if self.eat_kw("full") {
                self.eat_kw("outer");
                self.expect_kw("join")?;
                JoinKind::Full
            } else {
                break;
            };
            let mut right = self.from_primary()?;
            // (its ON comes after the joins that are written in between)
            if kind != JoinKind::Cross && self.joins_follow() {
                right = self.nested(|p| p.joins_after(right, true))?;
            }
            let (mut on, mut using, mut using_alias) = (None, Vec::new(), None);
            if kind != JoinKind::Cross {
                if self.eat_kw("on") {
                    on = Some(self.expr()?);
                } else if self.eat_kw("using") {
                    using = self.paren_ident_list()?;
                    // opt_alias_clause_for_join_using
                    if self.eat_kw("as") {
                        using_alias = Some(self.ident()?);
                    }
                } else {
                    return Err(self.syntax_error());
                }
            }
            left = FromItem::Join { kind, left: Box::new(left), right: Box::new(right), on, using, natural: None, alias: None, using_alias };
            self.deeper(JOIN_LEVELS)?;
        }
        Ok(left)
    }

    /// group_by_list
    fn group_by_list(&mut self) -> PgResult<Vec<Expr>> {
        let mut items = Vec::new();
        loop {
            let at = self.loc();
            let set = |name: &str, args| Expr::Func { name: name.into(), args, star: false, distinct: false, filter: None, order_by: vec![], sql_syntax: false, within: false, loc: at };
            if self.peek() == &Token::LParen && self.peek_at(1) == &Token::RParen {
                self.next();
                self.next();
                items.push(set(crate::grouping::EMPTY, vec![]));
            } else if (self.is_kw("rollup") || self.is_kw("cube")) && self.peek_at(1) == &Token::LParen {
                let name = if self.is_kw("cube") { crate::grouping::CUBE } else { crate::grouping::ROLLUP };
                self.next();
                self.next();
                let mut args = vec![self.expr()?];
                while self.eat(&Token::Comma) {
                    args.push(self.expr()?);
                }
                self.expect(&Token::RParen)?;
                items.push(set(name, args));
            } else if self.is_kw("grouping") && self.is_kw_at(1, "sets") {
                self.next();
                self.next();
                self.expect(&Token::LParen)?;
                let args = self.nested(Self::group_by_list)?;
                self.expect(&Token::RParen)?;
                items.push(set(crate::grouping::SETS, args));
            } else {
                items.push(self.expr()?);
            }
            if !self.eat(&Token::Comma) {
                return Ok(items);
            }
        }
    }

    /// joined_table ')'
    fn joined_table(&mut self) -> PgResult<FromItem> {
        let mut j = self.from_item()?;
        if !matches!(j, FromItem::Join { alias: None, .. }) {
            return Err(self.syntax_error());
        }
        self.expect(&Token::RParen)?;
        if let FromItem::Join { alias, .. } = &mut j {
            let at = if self.is_kw("as") { Loc(self.cpos.get(self.i + 1).copied().unwrap_or(-1)) } else { self.loc() };
            if let Some(name) = self.opt_alias()? {
                *alias = Some((name, self.opt_col_aliases()?, at.clone()));
                let next = self.loc();
                if let (Some(p), Some(at), Some(next)) = (&mut self.places, at.get(), next.get()) {
                    p.joins.push((at, next));
                }
            }
        }
        Ok(j)
    }

    fn from_primary(&mut self) -> PgResult<FromItem> {
        // a function in FROM sees the items before it with or without LATERAL
        let lateral = self.is_kw("lateral") && self.eat_kw("lateral");
        if self.peek() == &Token::LParen {
            let mut n = 1;
            while self.peek_at(n) == &Token::LParen {
                n += 1;
            }
            // "((" SELECT is a query, or a join whose first item is one
            let query = |p: &mut Self| {
                p.next();
                let q = p.select_stmt()?;
                p.expect(&Token::RParen)?;
                Ok(q)
            };
            let start = self.i;
            let found = match ["select", "values", "with", "table"].iter().any(|k| self.is_kw_at(n, k)) {
                false => None,
                true if n == 1 || lateral => Some(query(self)?),
                true => match query(self) {
                    Ok(q) => Some(q),
                    Err(e) => {
                        self.i = start + 1;
                        return match self.joined_table() {
                            // the one that came further says what is wrong
                            Err(other) => Err(if other.position > e.position { other } else { e }),
                            j => j,
                        };
                    }
                },
            };
            if let Some(q) = found {
                let alias = self.opt_alias()?.unwrap_or_default();
                let col_aliases = if !alias.is_empty() { self.opt_col_aliases()? } else { vec![] };
                return Ok(FromItem::Subquery { query: Box::new(q), alias, col_aliases, lateral });
            }
            if lateral {
                self.next();
                return Err(self.syntax_error());
            }
            self.next();
            return self.joined_table();
        }
        if self.is_kw("rows") && self.is_kw_at(1, "from") && self.peek_at(2) == &Token::LParen {
            // ROWS FROM '(' rowsfrom_list ')' opt_ordinality
            let at = self.loc();
            self.next();
            self.next();
            self.next();
            let mut all = Vec::new();
            loop {
                let at = self.loc();
                let name = self.qualified_name()?;
                if self.peek() != &Token::LParen {
                    return Err(self.syntax_error());
                }
                let args = self.func_args()?;
                let mut defs = vec![];
                if self.eat_kw("as") {
                    self.expect(&Token::LParen)?;
                    defs = self.column_defs()?;
                }
                all.extend(Self::func_items(name, args, defs, at));
                if !self.eat(&Token::Comma) {
                    break;
                }
            }
            self.expect(&Token::RParen)?;
            return self.func_table(all, at);
        }
        if self.is_kw("json_table") && self.peek_at(1) == &Token::LParen {
            return self.json_table(lateral);
        }
        let (name, only, at) = if lateral {
            let at = self.loc();
            (self.qualified_name()?, false, at)
        } else {
            self.relation_in_from()?
        };
        if lateral && self.peek() != &Token::LParen {
            return Err(self.syntax_error());
        }
        if self.peek() == &Token::LParen {
            let args = self.func_args()?;
            return self.func_table(Self::func_items(name, args, vec![], at.clone()), at);
        }
        let alias = self.opt_alias()?;
        let col_aliases = if alias.is_some() { self.opt_col_aliases()? } else { vec![] };
        let item = FromItem::Table { name, alias, col_aliases, loc: at, only };
        let next = self.loc();
        if let (Some(p), Some(next), FromItem::Table { name, .. }) = (&mut self.places, next.get(), &item)
            && !self.with_names.contains(name)
        {
            p.tables.push((next, item.clone()));
        }
        Ok(item)
    }

    fn func_args(&mut self) -> PgResult<Vec<Expr>> {
        self.expect(&Token::LParen)?;
        let mut args = Vec::new();
        if self.peek() != &Token::RParen {
            args.push(self.expr()?);
            while self.eat(&Token::Comma) {
                args.push(self.expr()?);
            }
        }
        self.expect(&Token::RParen)?;
        Ok(args)
    }

    /// TableFuncElementList ')'
    fn column_defs(&mut self) -> PgResult<Vec<(String, TypeName, Loc)>> {
        let mut defs = Vec::new();
        loop {
            let at = self.loc();
            let n = self.ident()?;
            defs.push((n, self.type_name()?, at));
            if !self.eat(&Token::Comma) {
                break;
            }
        }
        self.expect(&Token::RParen)?;
        Ok(defs)
    }

    /// A function of FROM. (transformRangeFunction(): unnest() of several
    /// arrays is as many functions)
    fn func_items(name: String, args: Vec<Expr>, col_defs: Vec<(String, TypeName, Loc)>, loc: Loc) -> Vec<crate::ast::FuncItem> {
        let several = name == "unnest" && args.len() > 1 && col_defs.is_empty();
        let name = match crate::names::explicit(&name) {
            Some("pg_catalog") => crate::names::bare(&name).to_string(),
            _ => crate::names::call_name(&name),
        };
        if several {
            return args.into_iter().map(|a| crate::ast::FuncItem { name: name.clone(), args: vec![a], col_defs: vec![], loc: loc.clone() }).collect();
        }
        vec![crate::ast::FuncItem { name, args, col_defs, loc }]
    }

    /// func_table opt_ordinality func_alias_clause, after the functions
    fn func_table(&mut self, all: Vec<crate::ast::FuncItem>, at: Loc) -> PgResult<FromItem> {
        let ordinality = if self.is_kw("with") && self.is_kw_at(1, "ordinality") {
            self.next();
            self.next();
            true
        } else {
            false
        };
        // func_alias_clause: AS (coldefs), [AS] alias (coldefs) or a
        // plain alias clause
        let alias = if self.is_kw("as") && self.peek_at(1) == &Token::LParen {
            self.next();
            None
        } else {
            self.opt_alias()?
        };
        let (mut col_aliases, mut col_defs) = (vec![], vec![]);
        let defs_at = self.loc();
        if self.peek() == &Token::LParen {
            if alias.is_some() && matches!(self.peek_at(2), Token::Comma | Token::RParen) {
                col_aliases = self.opt_col_aliases()?;
            } else {
                self.next();
                col_defs = self.column_defs()?;
            }
        }
        let mut all = all.into_iter();
        let first = all.next().expect("one at least");
        let more: Vec<crate::ast::FuncItem> = all.collect();
        if !col_defs.is_empty() {
            let at = col_defs.first().map_or(defs_at, |d| d.2.clone());
            let fail = |m: &str, hint: &'static str| Err(errpos_loc(PgError::new(code::SYNTAX_ERROR, m.to_string()).with_hint(hint), at.clone()));
            if !more.is_empty() {
                return if more.iter().all(|f| f.name == "unnest") && first.name == "unnest" {
                    fail("UNNEST() with multiple arguments cannot have a column definition list", "Use separate UNNEST() calls inside ROWS FROM(), and attach a column definition list to each one.")
                } else {
                    fail("ROWS FROM() with multiple functions cannot have a column definition list", "Put a separate column definition list for each function inside ROWS FROM().")
                };
            }
            if ordinality {
                return fail("WITH ORDINALITY cannot be used with a column definition list", "Put the column definition list inside ROWS FROM().");
            }
        } else {
            col_defs = first.col_defs;
        }
        Ok(FromItem::Function { name: first.name, args: first.args, alias, col_aliases, col_defs, ordinality, loc: if more.is_empty() { first.loc } else { at }, more })
    }

    /// alias_clause column list: AS t(a, b, c)
    fn opt_col_aliases(&mut self) -> PgResult<Vec<String>> {
        if self.peek() == &Token::LParen { self.paren_ident_list() } else { Ok(vec![]) }
    }

    // ------------------------------------------------------------------
    // Expressions (a_expr / b_expr / c_expr in gram.y)
    // ------------------------------------------------------------------

    fn expr(&mut self) -> PgResult<Expr> {
        self.expr_prec(Prec::Or)
    }

    /// gram.y b_expr (column DEFAULT): no AND/OR/NOT, IS [NOT] NULL/TRUE,
    /// IN, LIKE, BETWEEN, COLLATE or AT TIME ZONE at its top level, so a
    /// following NOT NULL or COLLATE belongs to the column definition
    fn b_expr(&mut self) -> PgResult<Expr> {
        if self.is_kw("not") {
            return Err(self.syntax_error());
        }
        let mut left = self.unary()?;
        loop {
            let Some((prec, kind)) = self.infix_info() else { break };
            let allowed = match kind {
                Infix::Or | Infix::And | Infix::Special | Infix::Collate | Infix::AtTimeZone => false,
                Infix::Is => self.is_kw("is") && (self.is_kw_at(1, "distinct") || (self.is_kw_at(1, "not") && self.is_kw_at(2, "distinct"))),
                _ => true,
            };
            if !allowed {
                break;
            }
            left = self.infix(left, prec, kind)?;
            self.deeper(1)?;
        }
        Ok(left)
    }

    fn expr_prec(&mut self, min: Prec) -> PgResult<Expr> {
        self.nested(|p| p.expr_prec_rule(min))
    }

    fn expr_prec_rule(&mut self, min: Prec) -> PgResult<Expr> {
        let mut left = if min <= Prec::Not && self.is_kw("not") && !self.is_kw_at(1, "exists") {
            let at = self.loc();
            self.next();
            let e = self.expr_prec(Prec::Not)?;
            Expr::UnaryOp { op: "not".into(), expr: Box::new(e), loc: at }
        } else {
            self.unary()?
        };
        loop {
            let Some((prec, kind)) = self.infix_info() else { break };
            if prec < min {
                break;
            }
            // %nonassoc levels: after a rule that ends in an a_expr (a < b,
            // a IS DISTINCT FROM b, a BETWEEN b AND c, a LIKE b), an operator
            // of the same level is a syntax error. The postfix forms (IS NULL,
            // IS TRUE, ISNULL, IN (...)) leave no conflict, so they chain.
            let ends_in_expr = match prec {
                // a = ANY (...) ends in a parenthesis
                Prec::Cmp => !(self.is_kw_at(1, "any") || self.is_kw_at(1, "some") || self.is_kw_at(1, "all")),
                Prec::Is => self.is_kw("is") && (self.is_kw_at(1, "distinct") || (self.is_kw_at(1, "not") && self.is_kw_at(2, "distinct"))),
                Prec::Like => !(self.is_kw("in") || (self.is_kw("not") && self.is_kw_at(1, "in"))),
                _ => false,
            };
            left = self.infix(left, prec, kind)?;
            self.deeper(1)?;
            if ends_in_expr && matches!(self.infix_info(), Some((p, _)) if p == prec) {
                return Err(self.syntax_error());
            }
        }
        Ok(left)
    }

    fn infix_info(&self) -> Option<(Prec, Infix)> {
        match self.peek() {
            Token::Word(w) => match w.as_str() {
                "or" => Some((Prec::Or, Infix::Or)),
                "at" if (self.is_kw_at(1, "time") && self.is_kw_at(2, "zone")) || self.is_kw_at(1, "local") => Some((Prec::At, Infix::AtTimeZone)),
                "and" => Some((Prec::And, Infix::And)),
                "operator" if self.peek_at(1) == &Token::LParen => Some((Prec::Other, Infix::Operator)),
                "collate" => Some((Prec::Collate, Infix::Collate)),
                "is" | "isnull" | "notnull" => Some((Prec::Is, Infix::Is)),
                "between" | "in" | "like" | "ilike" => Some((Prec::Like, Infix::Special)),
                "similar" if self.is_kw_at(1, "to") => Some((Prec::Like, Infix::Special)),
                "not" if matches!(self.peek_at(1), Token::Word(n) if ["between", "in", "like", "ilike"].contains(&n.as_str())) => {
                    Some((Prec::Like, Infix::Special))
                }
                "not" if self.is_kw_at(1, "similar") && self.is_kw_at(2, "to") => Some((Prec::Like, Infix::Special)),
                _ => None,
            },
            Token::Op(o) => match o.as_str() {
                "=" | "<" | ">" | "<=" | ">=" | "<>" => Some((Prec::Cmp, Infix::Bin)),
                "+" | "-" => Some((Prec::Add, Infix::Bin)),
                "*" | "/" | "%" => Some((Prec::Mul, Infix::Bin)),
                "^" => Some((Prec::Exp, Infix::Bin)),
                "::" => Some((Prec::Cast, Infix::Cast)),
                // single-character tokens without a rule, DOT_DOT,
                // COLON_EQUALS and EQUALS_GREATER are not operators
                ":" | ".." | ":=" | "=>" => None,
                _ => Some((Prec::Other, Infix::Bin)),
            },
            Token::LBracket => None,
            _ => None,
        }
    }

    fn infix(&mut self, left: Expr, prec: Prec, kind: Infix) -> PgResult<Expr> {
        let at = self.loc();
        match kind {
            Infix::Or | Infix::And => {
                let op = if let Token::Word(w) = self.next() { w } else { unreachable!() };
                let right = self.expr_prec(prec.next())?;
                Ok(Expr::BinaryOp { op, left: Box::new(left), right: Box::new(right), loc: at })
            }
            Infix::Operator => {
                let op = self.qualified_operator()?;
                self.binary_rhs(left, op, prec, at)
            }
            Infix::Collate => {
                self.next();
                let name_loc = self.loc();
                Ok(Expr::Collate { expr: Box::new(left), collation: self.qualified_name()?, loc: at, name_loc })
            }
            Infix::Bin => {
                let Token::Op(op) = self.next() else { unreachable!() };
                self.binary_rhs(left, op, prec, at)
            }

            Infix::AtTimeZone => {
                self.next();
                let args = if self.eat_kw("local") {
                    vec![left]
                } else {
                    self.next();
                    self.next();
                    vec![self.expr_prec(Prec::At.next())?, left]
                };
                Ok(Expr::Func { name: "pg_catalog.timezone".into(), args, star: false, distinct: false, filter: None, order_by: vec![], sql_syntax: true, within: false, loc: at })
            }
            Infix::Cast => {
                self.next();
                let type_name = self.type_name()?;
                Ok(Expr::Cast { expr: Box::new(left), type_name, loc: at })
            }
            Infix::Is => {
                if self.eat_kw("isnull") {
                    return Ok(Expr::IsNull { expr: Box::new(left), negated: false, loc: at });
                }
                if self.eat_kw("notnull") {
                    return Ok(Expr::IsNull { expr: Box::new(left), negated: true, loc: at });
                }
                self.expect_kw("is")?;
                let negated = self.eat_kw("not");
                if self.eat_kw("null") {
                    Ok(Expr::IsNull { expr: Box::new(left), negated, loc: at })
                } else if self.eat_kw("true") {
                    Ok(Expr::IsBool { expr: Box::new(left), value: Some(true), negated, loc: at })
                } else if self.eat_kw("false") {
                    Ok(Expr::IsBool { expr: Box::new(left), value: Some(false), negated, loc: at })
                } else if self.eat_kw("unknown") {
                    Ok(Expr::IsBool { expr: Box::new(left), value: None, negated, loc: at })
                } else if self.is_kw("normalized") || (unicode_form(self.peek()).is_some() && self.is_kw_at(1, "normalized")) {
                    // a IS [NOT] [form] NORMALIZED: is_normalized(a [, 'form'])
                    let mut args = vec![left];
                    if let Some(f) = unicode_form(self.peek()) {
                        self.next();
                        args.push(Expr::Literal(Literal::String(f.into()), Loc::NONE));
                    }
                    self.expect_kw("normalized")?;
                    let e = sys_func("is_normalized", args, at);
                    Ok(if negated { Expr::UnaryOp { op: "not".into(), expr: Box::new(e), loc: at } } else { e })
                } else if self.is_kw("json") {
                    self.json_predicate(left, negated, at)
                } else if self.eat_kw("distinct") {
                    self.expect_kw("from")?;
                    let right = self.expr_prec(Prec::Is.next())?;
                    Ok(Expr::IsDistinctFrom { left: Box::new(left), right: Box::new(right), negated, loc: at })
                } else {
                    Err(self.syntax_error())
                }
            }
            Infix::Special => {
                let negated = self.eat_kw("not");
                if self.eat_kw("between") {
                    // opt_asymmetric / SYMMETRIC
                    let symmetric = self.eat_kw("symmetric");
                    if !symmetric {
                        self.eat_kw("asymmetric");
                    }
                    let low = self.expr_prec(Prec::Like.next())?;
                    self.expect_kw("and")?;
                    let high = self.expr_prec(Prec::Like.next())?;
                    Ok(Expr::Between { expr: Box::new(left), low: Box::new(low), high: Box::new(high), negated, symmetric, loc: at })
                } else if self.eat_kw("in") {
                    self.expect(&Token::LParen)?;
                    if self.is_kw("select") || self.is_kw("values") || self.is_kw("with") || (self.is_kw("table") && matches!(self.peek_at(1), Token::Word(_) | Token::QuotedIdent(_))) {
                        let q = self.select_stmt()?;
                        self.expect(&Token::RParen)?;
                        return Ok(Expr::InSubquery { expr: Box::new(left), query: Box::new(q), negated, loc: at });
                    }
                    let mut list = vec![self.expr()?];
                    while self.eat(&Token::Comma) {
                        list.push(self.expr()?);
                    }
                    self.expect(&Token::RParen)?;
                    Ok(Expr::InList { expr: Box::new(left), list, negated, loc: at })
                } else if self.eat_kw("similar") {
                    // a SIMILAR TO b [ESCAPE c]: a ~ similar_to_escape(b [, c])
                    self.expect_kw("to")?;
                    let pattern = self.expr_prec(Prec::Like.next())?;
                    let mut args = vec![pattern];
                    if self.eat_kw("escape") {
                        args.push(self.expr_prec(Prec::Like.next())?);
                    }
                    let right = sys_call("similar_to_escape", args, at);
                    Ok(Expr::BinaryOp { op: if negated { "!~" } else { "~" }.into(), left: Box::new(left), right: Box::new(right), loc: at })
                } else {
                    let ci = if self.eat_kw("ilike") {
                        true
                    } else {
                        self.expect_kw("like")?;
                        false
                    };
                    // subquery_Op
                    if self.is_kw("any") || self.is_kw("some") || self.is_kw("all") {
                        let op = format!("{}~~{}", if negated { "!" } else { "" }, if ci { "*" } else { "" });
                        return self.binary_rhs(left, op, Prec::Like, at);
                    }
                    let mut pattern = self.expr_prec(Prec::Like.next())?;
                    // a LIKE b ESCAPE c: a ~~ like_escape(b, c)
                    if self.eat_kw("escape") {
                        let esc = self.expr_prec(Prec::Like.next())?;
                        pattern = sys_call("like_escape", vec![pattern, esc], at);
                    }
                    Ok(Expr::Like { expr: Box::new(left), pattern: Box::new(pattern), case_insensitive: ci, negated, loc: at })
                }
            }
        }
    }

    /// Right operand of a binary operator, including op ANY/ALL (...).
    fn binary_rhs(&mut self, left: Expr, op: String, prec: Prec, at: Loc) -> PgResult<Expr> {
        // a_expr subquery_Op sub_type '(' ... ')': ANY, SOME and ALL are
        // reserved, so the parenthesis must follow
        if self.is_kw("any") || self.is_kw("some") || self.is_kw("all") {
            let all = self.is_kw("all");
            self.next();
            self.expect(&Token::LParen)?;
            if self.is_kw("select") || self.is_kw("values") || self.is_kw("with") || (self.is_kw("table") && matches!(self.peek_at(1), Token::Word(_) | Token::QuotedIdent(_))) {
                let q = self.select_stmt()?;
                self.expect(&Token::RParen)?;
                return Ok(Expr::AnyAllSubquery { op, left: Box::new(left), query: Box::new(q), all, loc: at });
            }
            let right = self.expr()?;
            self.expect(&Token::RParen)?;
            return Ok(Expr::AnyAll { op, left: Box::new(left), right: Box::new(right), all, loc: at });
        }
        let right = self.expr_prec(prec.next())?;
        match op.as_str() {
            "~~" | "!~~" | "~~*" | "!~~*" => Ok(Expr::Like {
                expr: Box::new(left),
                pattern: Box::new(right),
                case_insensitive: op.ends_with('*'),
                negated: op.starts_with('!'), loc: at }),
            _ => Ok(Expr::BinaryOp { op, left: Box::new(left), right: Box::new(right), loc: at }),
        }
    }

    /// The rest of an indirection_el after [
    fn subscript(&mut self) -> PgResult<crate::ast::Sub<Expr>> {
        let colon = |p: &Self| p.is_op(":");
        let lower = if colon(self) { None } else { Some(self.expr()?) };
        let slice = self.eat_op(":");
        let upper = if slice && self.peek() != &Token::RBracket { Some(self.expr()?) } else { None };
        self.expect(&Token::RBracket)?;
        Ok(if slice { crate::ast::Sub { slice, lower, upper } } else { crate::ast::Sub { slice, lower: None, upper: lower } })
    }

    /// array_expr after [
    fn array_items(&mut self) -> PgResult<Vec<Expr>> {
        let mut items = Vec::new();
        while self.peek() != &Token::RBracket {
            let at = self.loc();
            items.push(if self.eat(&Token::LBracket) {
                self.deeper(1)?;
                Expr::Array(self.array_items()?, at)
            } else {
                self.expr()?
            });
            if !self.eat(&Token::Comma) {
                break;
            }
            if self.peek() == &Token::RBracket {
                return Err(self.syntax_error());
            }
        }
        self.expect(&Token::RBracket)?;
        Ok(items)
    }

    /// opt_indirection after a primary expression: a[1], (f(x))[2], (r).f
    fn subscripts(&mut self, mut e: Expr) -> PgResult<Expr> {
        // (those of (a[1])[2] are not in a row)
        let mut row = false;
        loop {
            if self.eat(&Token::LBracket) {
                let sub = self.subscript()?;
                match &mut e {
                    Expr::Subscript { subs, .. } if row => subs.push(sub),
                    _ => e = Expr::Subscript { expr: Box::new(e), subs: vec![sub] },
                }
                row = true;
                continue;
            }
            row = false;
            if self.eat(&Token::Dot) {
                let loc = self.loc();
                let name = if self.eat_op("*") { "*".into() } else { self.label()? };
                let last = name == "*";
                e = Expr::Field { expr: Box::new(e), name, loc };
                if last {
                    return Ok(e);
                }
            } else {
                return Ok(e);
            }
            self.deeper(1)?;
        }
    }

    fn unary(&mut self) -> PgResult<Expr> {
        let at = self.loc();
        if self.is_op("-") || self.is_op("+") {
            let Token::Op(op) = self.next() else { unreachable!() };
            let e = self.expr_prec(Prec::Unary)?;
            // fold -<numeric literal> into the literal, as gram.y doNegate() does
            if op == "-" {
                // doNegate(): an already negative constant loses its sign
                let neg = |s: &str| s.strip_prefix('-').map(str::to_string).unwrap_or_else(|| format!("-{s}"));
                if let Expr::Literal(Literal::Integer(s), _) = &e {
                    return Ok(Expr::Literal(Literal::Integer(neg(s)), at));
                }
                if let Expr::Literal(Literal::Float(s), _) = &e {
                    return Ok(Expr::Literal(Literal::Float(neg(s)), at));
                }
            }
            return Ok(Expr::UnaryOp { op, expr: Box::new(e), loc: at });
        }
        // a prefix operator other than + and - (gram.y "qual_Op a_expr
        // %prec Op"): the operand binds every tighter operator
        if let Token::Op(o) = self.peek() {
            // only the generic Op token (not a self character or one of
            // the special two-character tokens) is a prefix qual_Op
            let special = matches!(o.as_str(), "::" | ".." | ":=" | "=>" | "<=" | ">=" | "<>");
            if !special && !(o.len() == 1 && ",()[].;:+-*/%^<>=".contains(o.as_str())) {
                let Token::Op(op) = self.next() else { unreachable!() };
                let e = self.expr_prec(Prec::Other.next())?;
                return Ok(Expr::UnaryOp { op, expr: Box::new(e), loc: at });
            }
        }
        if self.is_kw("operator") && self.peek_at(1) == &Token::LParen {
            let op = self.qualified_operator()?;
            let e = self.expr_prec(Prec::Other.next())?;
            return Ok(Expr::UnaryOp { op, expr: Box::new(e), loc: at });
        }
        // c_expr: only a columnref, a PARAM and a parenthesized expression
        // or subquery take subscripts (opt_indirection)
        let paren = self.peek() == &Token::LParen;
        let e = self.primary()?;
        if paren || matches!(e, Expr::ColumnRef(..) | Expr::Param(..)) { self.subscripts(e) } else { Ok(e) }
    }

    /// Is what is in the next `n` parentheses, or in the last of them, an
    /// arm of UNION, INTERSECT or EXCEPT (or has it ORDER BY or LIMIT)?
    fn set_operation_after(&self, n: usize) -> bool {
        let (mut depth, mut i) = (0usize, 0);
        loop {
            match self.peek_at(i) {
                Token::LParen => depth += 1,
                Token::RParen => {
                    depth -= 1;
                    if depth < n {
                        if ["union", "intersect", "except", "order", "limit", "offset", "fetch"].iter().any(|k| self.is_kw_at(i + 1, k)) {
                            return true;
                        }
                        if depth == 0 || self.peek_at(i + 1) != &Token::RParen {
                            return false;
                        }
                    }
                }
                Token::Eof => return false,
                _ => {}
            }
            i += 1;
        }
    }

    fn primary(&mut self) -> PgResult<Expr> {
        let at = self.loc();
        let tok = self.peek().clone();
        match tok {
            Token::Integer(s) => {
                self.next();
                Ok(Expr::Literal(Literal::Integer(s), at))
            }
            Token::Float(s) => {
                self.next();
                Ok(Expr::Literal(Literal::Float(s), at))
            }
            Token::String(s) => {
                self.next();
                Ok(Expr::Literal(Literal::String(s), at))
            }
            // BCONST/XCONST would make a bit-string constant
            // BCONST/XCONST: makeBitStringConst()
            Token::BitString(s) => {
                self.next();
                Ok(Expr::Literal(Literal::BitString(s), at))
            }
            Token::Param(n) => {
                self.next();
                Ok(Expr::Param(n, at))
            }
            Token::LParen => {
                self.next();
                if self.is_kw("select") || self.is_kw("values") || self.is_kw("with") || (self.is_kw("table") && matches!(self.peek_at(1), Token::Word(_) | Token::QuotedIdent(_))) {
                    let q = self.select_stmt()?;
                    self.expect(&Token::RParen)?;
                    return Ok(Expr::ScalarSubquery(Box::new(q), at));
                }
                // select_with_parens: a set operation whose first part is in
                // parentheses itself
                let mut n = 0;
                while self.peek_at(n) == &Token::LParen {
                    n += 1;
                }
                if n > 0 && ["select", "values", "with"].iter().any(|k| self.is_kw_at(n, k)) && self.set_operation_after(n) {
                    let q = self.select_stmt()?;
                    self.expect(&Token::RParen)?;
                    return Ok(Expr::ScalarSubquery(Box::new(q), at));
                }
                let e = self.expr()?;
                // implicit_row: '(' expr_list ',' a_expr ')'
                if self.eat(&Token::Comma) {
                    let mut items = vec![e, self.expr()?];
                    while self.eat(&Token::Comma) {
                        items.push(self.expr()?);
                    }
                    self.expect(&Token::RParen)?;
                    return Ok(Expr::Row { items, explicit: false, loc: at });
                }
                self.expect(&Token::RParen)?;
                Ok(e)
            }
            Token::Word(w) => self.word_expr(&w),
            Token::QuotedIdent(_) => self.column_or_func(),
            _ => Err(self.syntax_error()),
        }
    }

    fn word_expr(&mut self, w: &str) -> PgResult<Expr> {
        let at = self.loc();
        match w {
            "null" => {
                self.next();
                Ok(Expr::Literal(Literal::Null, at))
            }
            "true" => {
                self.next();
                Ok(Expr::Literal(Literal::Bool(true), at))
            }
            "false" => {
                self.next();
                Ok(Expr::Literal(Literal::Bool(false), at))
            }
            "case" => self.case_expr(),
            "array" if matches!(self.peek_at(1), Token::LBracket | Token::LParen) => {
                self.next();
                if self.eat(&Token::LParen) {
                    let q = self.select_stmt()?;
                    self.expect(&Token::RParen)?;
                    return Ok(Expr::ArraySubquery(Box::new(q), at));
                }
                self.expect(&Token::LBracket)?;
                let items = self.array_items()?;
                Ok(Expr::Array(items, at))
            }
            "cast" => {
                self.next();
                self.expect(&Token::LParen)?;
                let e = self.expr()?;
                self.expect_kw("as")?;
                let type_name = self.type_name()?;
                self.expect(&Token::RParen)?;
                Ok(Expr::Cast { expr: Box::new(e), type_name, loc: at })
            }
            // explicit_row: ROW '(' [expr_list] ')'
            "row" if self.peek_at(1) == &Token::LParen => {
                self.next();
                self.next();
                let mut items = Vec::new();
                if self.peek() != &Token::RParen {
                    items.push(self.expr()?);
                    while self.eat(&Token::Comma) {
                        items.push(self.expr()?);
                    }
                }
                self.expect(&Token::RParen)?;
                Ok(Expr::Row { items, explicit: true, loc: at })
            }
            "exists" if self.peek_at(1) == &Token::LParen => {
                self.next();
                self.expect(&Token::LParen)?;
                let q = self.select_stmt()?;
                self.expect(&Token::RParen)?;
                Ok(Expr::Exists { query: Box::new(q), negated: false, loc: at })
            }
            "not" if self.is_kw_at(1, "exists") => {
                self.next();
                let Expr::Exists { query, loc, .. } = self.word_expr("exists")? else { unreachable!() };
                // the NOT is an A_Expr over the sublink in gram.y
                let _ = loc;
                Ok(Expr::Exists { query, negated: true, loc: at })
            }
            // NCHAR 'x', as scan.l makes of N'x': ConstCharacter Sconst
            // ConstBit Sconst: bit without a length modifier
            "bit" if matches!(self.peek_at(1), Token::String(_)) => {
                self.next();
                let Token::String(s) = self.next() else { unreachable!() };
                let type_name = TypeName { name: "\"bit\"".into(), typmod: None, scale: None, loc: at };
                Ok(Expr::Cast { expr: Box::new(Expr::Literal(Literal::String(s), self.loc_back(1))), type_name, loc: Loc::NONE })
            }
            "nchar" | "char" | "character" if matches!(self.peek_at(1), Token::String(_)) => {
                self.next();
                let Token::String(s) = self.next() else { unreachable!() };
                let type_name = TypeName { name: "bpchar".into(), typmod: None, scale: None, loc: at };
                Ok(Expr::Cast { expr: Box::new(Expr::Literal(Literal::String(s), self.loc_back(1))), type_name, loc: Loc::NONE })
            }
            // typed literal: int4 '42', text 'x', boolean 't' ...
            "int" | "int2" | "int4" | "int8" | "integer" | "smallint" | "bigint" | "text" | "boolean" | "bool"
            | "real" | "float4" | "float8" | "varchar" | "numeric" | "double" | "varbit" | "json" | "jsonb" | "bytea"
            | "regclass" | "regtype" | "regproc" | "regprocedure" | "regoper" | "regoperator" | "regnamespace" | "regrole" | "regcollation"
                if matches!(self.peek_at(1), Token::String(_))
                    || (w == "double" && self.is_kw_at(1, "precision") && matches!(self.peek_at(2), Token::String(_))) =>
            {
                let type_name = self.type_name()?;
                let Token::String(s) = self.next() else { unreachable!() };
                Ok(Expr::Cast { expr: Box::new(Expr::Literal(Literal::String(s), self.loc_back(1))), type_name, loc: Loc::NONE })
            }
            "date" | "time" | "timetz" | "timestamp" | "timestamptz" | "interval" => {
                // typed literal: TIMESTAMP [(p)] [WITH[OUT] TIME ZONE] 'x', INTERVAL 'x' [qualifier]
                let save = self.i;
                if let Ok(type_name) = self.type_name() {
                    if let Token::String(lit) = self.peek().clone() {
                        let sl = self.loc();
                        self.next();
                        let lit = if type_name.name == "interval" { self.apply_interval_qualifier(lit)? } else { lit };
                        return Ok(Expr::Cast { expr: Box::new(Expr::Literal(Literal::String(lit), sl)), type_name, loc: Loc::NONE });
                    }
                }
                self.i = save;
                self.column_or_func()
            }
            "collation" if self.is_kw_at(1, "for") && self.peek_at(2) == &Token::LParen => {
                let loc = self.loc();
                (0..3).for_each(|_| {
                    self.next();
                });
                let args = vec![self.expr()?];
                self.expect(&Token::RParen)?;
                Ok(Expr::Func { name: "pg_collation_for".into(), args, star: false, distinct: false, filter: None, order_by: vec![], sql_syntax: true, within: false, loc })
            }
            "substring" | "position" | "overlay" if self.peek_at(1) == &Token::LParen => {
                let save = self.i;
                if let Some(e) = self.sql_syntax_func(w)? {
                    return Ok(e);
                }
                self.i = save;
                self.column_or_func()
            }
            "trim" if self.peek_at(1) == &Token::LParen => {
                // TRIM([BOTH | LEADING | TRAILING] trim_list)
                self.next();
                self.next();
                let name = if self.eat_kw("leading") {
                    "ltrim"
                } else if self.eat_kw("trailing") {
                    "rtrim"
                } else {
                    self.eat_kw("both");
                    "btrim"
                };
                // trim_list: a FROM list | FROM list | list
                let args = if self.eat_kw("from") {
                    self.expr_list()?
                } else {
                    let first = self.expr()?;
                    if self.eat_kw("from") {
                        let mut l = self.expr_list()?;
                        l.push(first);
                        l
                    } else {
                        let mut l = vec![first];
                        while self.eat(&Token::Comma) {
                            l.push(self.expr()?);
                        }
                        l
                    }
                };
                self.expect(&Token::RParen)?;
                Ok(sys_func(name, args, at))
            }
            w if self.peek_at(1) == &Token::LParen && sqljson::is_function(w) => self.json_function(w),
            "json_table" if self.peek_at(1) == &Token::LParen => {
                self.next();
                Err(self.syntax_error())
            }
            "normalize" if self.peek_at(1) == &Token::LParen => {
                // NORMALIZE(a [, form])
                self.next();
                self.next();
                let mut args = vec![self.expr()?];
                if self.eat(&Token::Comma) {
                    let Some(f) = unicode_form(self.peek()) else { return Err(self.syntax_error()) };
                    self.next();
                    args.push(Expr::Literal(Literal::String(f.into()), at));
                }
                self.expect(&Token::RParen)?;
                Ok(sys_func("normalize", args, at))
            }
            "grouping" if self.peek_at(1) == &Token::LParen => {
                self.next();
                self.next();
                let mut args = vec![self.expr()?];
                while self.eat(&Token::Comma) {
                    args.push(self.expr()?);
                }
                self.expect(&Token::RParen)?;
                Ok(Expr::Func { name: crate::grouping::GROUPING.into(), args, star: false, distinct: false, filter: None, order_by: vec![], sql_syntax: false, within: false, loc: at })
            }
            "extract" if self.peek_at(1) == &Token::LParen => {
                self.next();
                self.next();
                let field = match self.next() {
                    Token::Word(w) | Token::QuotedIdent(w) | Token::String(w) => w,
                    _ => return Err(self.syntax_error()),
                };
                self.expect_kw("from")?;
                let e = self.expr()?;
                self.expect(&Token::RParen)?;
                Ok(sys_func("extract", vec![Expr::Literal(Literal::String(field), at), e], at))
            }
            "current_date" | "current_time" | "current_timestamp" | "localtime" | "localtimestamp" => {
                self.next();
                // optional precision: CURRENT_TIMESTAMP(3)
                let mut args = vec![];
                if w != "current_date" && self.eat(&Token::LParen) {
                    let Token::Integer(n) = self.peek().clone() else { return Err(self.syntax_error()) };
                    args.push(Expr::Literal(Literal::Integer(n), self.loc()));
                    self.next();
                    self.expect(&Token::RParen)?;
                }
                Ok(Expr::Func { name: w.to_string(), args, star: false, distinct: false, filter: None, order_by: vec![], sql_syntax: false, within: false, loc: at })
            }
            "current_user" | "current_role" | "session_user" | "user" | "current_catalog" | "current_schema" => {
                self.next();
                // current_schema / current_catalog may also be written with ()
                if (w == "current_schema" || w == "current_catalog") && self.peek() == &Token::LParen && self.peek_at(1) == &Token::RParen {
                    self.next();
                    self.next();
                }
                Ok(Expr::Func { name: w.to_string(), args: vec![], star: false, distinct: false, filter: None, order_by: vec![], sql_syntax: false, within: false, loc: at })
            }
            // type_func_name_keyword: usable as function names
            "left" | "right" if self.peek_at(1) == &Token::LParen => self.column_or_func(),
            // columnref: ColId, which takes unreserved and col_name keywords;
            // a type_func_name keyword can only start a function call
            _ if crate::pgcat::keyword_category(w) == Some(crate::pgcat::KeywordCategory::TypeFuncName) => {
                if self.peek_at(1) == &Token::LParen {
                    return self.column_or_func();
                }
                self.next();
                Err(self.syntax_error())
            }
            _ if crate::pgcat::keyword_category(w) == Some(crate::pgcat::KeywordCategory::Reserved) => Err(self.syntax_error()),
            _ => self.column_or_func(),
        }
    }

    fn column_or_func(&mut self) -> PgResult<Expr> {
        let at = self.loc();
        let first = self.label()?;
        if self.peek() == &Token::LParen {
            return self.func_call(first, at);
        }
        let mut parts = vec![first];
        while self.eat(&Token::Dot) {
            if self.is_op("*") {
                // name.*: a whole-row reference
                self.next();
                parts.push("*".into());
                return Ok(Expr::ColumnRef(parts, at));
            }
            parts.push(self.label()?);
        }
        // AexprConst: func_name Sconst, a literal of any type
        if let Token::String(s) = self.peek().clone() {
            let sl = self.loc();
            self.next();
            let type_name = TypeName { name: parts.join("."), typmod: None, scale: None, loc: at };
            return Ok(Expr::Cast { expr: Box::new(Expr::Literal(Literal::String(s), sl)), type_name, loc: Loc::NONE });
        }
        if parts.len() > 1 && self.peek() == &Token::LParen {
            // schema-qualified function: keep the schema for the binder's
            // FuncnameGetCandidates() (a leading database name is dropped)
            let name = parts.pop().unwrap();
            let name = format!("{}.{name}", parts.last().unwrap());
            return self.func_call(name, at);
        }
        Ok(Expr::ColumnRef(parts, at))
    }

    /// The SQL-syntax forms of SUBSTRING, POSITION and OVERLAY (gram.y
    /// substr_list, position_list, overlay_list), positioned at the
    /// keyword. None when the call uses the ordinary argument list.
    fn sql_syntax_func(&mut self, w: &str) -> PgResult<Option<Expr>> {
        let at = self.loc();
        self.next();
        self.next();
        if self.peek() == &Token::RParen {
            if w == "position" {
                return Err(self.syntax_error());
            }
            return Ok(None);
        }
        // b_expr in position_list: IN must not be taken as an IN list
        let first = if w == "position" { self.expr_prec(Prec::Like.next())? } else { self.expr()? };
        let args = match w {
            "substring" => {
                if self.eat_kw("from") {
                    let from = self.expr()?;
                    if self.eat_kw("for") { vec![first, from, self.expr()?] } else { vec![first, from] }
                } else if self.eat_kw("for") {
                    let count = self.expr()?;
                    if self.eat_kw("from") {
                        let from = self.expr()?;
                        vec![first, from, count]
                    } else {
                        // SUBSTRING(a FOR b): substring(a, 1, b::int4)
                        let count = Expr::Cast { expr: Box::new(count), type_name: TypeName { name: "int4".into(), typmod: None, scale: None, loc: Loc::NONE }, loc: at };
                        vec![first, Expr::Literal(Literal::Integer("1".into()), at), count]
                    }
                } else if self.eat_kw("similar") {
                    let pat = self.expr()?;
                    self.expect_kw("escape")?;
                    vec![first, pat, self.expr()?]
                } else {
                    return Ok(None);
                }
            }
            "position" => {
                if !self.eat_kw("in") {
                    return Err(self.syntax_error());
                }
                let within = self.expr_prec(Prec::Like.next())?;
                vec![within, first]
            }
            _ => {
                if !self.eat_kw("placing") {
                    return Ok(None);
                }
                let repl = self.expr()?;
                self.expect_kw("from")?;
                let from = self.expr()?;
                if self.eat_kw("for") { vec![first, repl, from, self.expr()?] } else { vec![first, repl, from] }
            }
        };
        self.expect(&Token::RParen)?;
        Ok(Some(sys_func(w, args, at)))
    }

    fn expr_list(&mut self) -> PgResult<Vec<Expr>> {
        let mut l = vec![self.expr()?];
        while self.eat(&Token::Comma) {
            l.push(self.expr()?);
        }
        Ok(l)
    }

    fn func_call(&mut self, name: String, at: Loc) -> PgResult<Expr> {
        self.expect(&Token::LParen)?;
        if self.eat_op("*") {
            self.expect(&Token::RParen)?;
            let filter = self.opt_filter()?;
            let f = Expr::Func { name, args: vec![], star: true, distinct: false, filter, order_by: vec![], sql_syntax: false, within: false, loc: at };
            return self.func_over(f);
        }
        let distinct = self.eat_kw("distinct");
        if !distinct {
            self.eat_kw("all");
        }
        let mut args = Vec::new();
        if self.peek() != &Token::RParen {
            loop {
                // VARIADIC marks the last argument as the variadic array
                if self.eat_kw("variadic") {
                    args.push(Expr::Variadic(Box::new(self.func_arg_expr()?)));
                    break;
                }
                args.push(self.func_arg_expr()?);
                if !self.eat(&Token::Comma) {
                    break;
                }
            }
        }
        // ParseFuncOrColumn(): positional arguments come first
        if let Some(i) = args.iter().position(|a| matches!(a, Expr::NamedArg { .. })) {
            for (k, a) in args.iter().enumerate().skip(i) {
                match a {
                    Expr::NamedArg { name, loc, .. } => {
                        if args[i..k].iter().any(|b| matches!(b, Expr::NamedArg { name: n, .. } if n == name)) {
                            return Err(crate::analyze::errpos(PgError::new(code::SYNTAX_ERROR, format!("argument name \"{name}\" used more than once")), loc.get()));
                        }
                    }
                    Expr::Variadic(_) => {}
                    a => return Err(crate::analyze::errpos(PgError::new(code::SYNTAX_ERROR, "positional argument cannot follow named argument"), a.location())),
                }
            }
        }
        let order_by = if self.is_kw("order") && self.is_kw_at(1, "by") {
            self.next();
            self.next();
            self.order_list()?
        } else {
            vec![]
        };
        self.expect(&Token::RParen)?;
        // within_group_clause
        let mut order_by = order_by;
        let within_at = self.loc();
        let within = self.is_kw("within");
        if within {
            self.next();
            self.expect_kw("group")?;
            self.expect(&Token::LParen)?;
            self.expect_kw("order")?;
            self.expect_kw("by")?;
            let list = self.order_list()?;
            self.expect(&Token::RParen)?;
            let refuse = |m: &str| Err(crate::analyze::errpos(PgError::new(code::SYNTAX_ERROR, m), within_at.get()));
            if !order_by.is_empty() {
                return refuse("cannot use multiple ORDER BY clauses with WITHIN GROUP");
            }
            if distinct {
                return refuse("cannot use DISTINCT with WITHIN GROUP");
            }
            if matches!(args.last(), Some(Expr::Variadic(_))) {
                return refuse("cannot use VARIADIC with WITHIN GROUP");
            }
            order_by = list;
        }
        let filter = self.opt_filter()?;
        let f = Expr::Func { name, args, star: false, distinct, filter, order_by, sql_syntax: false, within, loc: at };
        self.func_over(f)
    }

    /// func_arg_expr
    fn func_arg_expr(&mut self) -> PgResult<Expr> {
        if self.at_name() && matches!(self.peek_at(1), Token::Op(o) if o == "=>" || o == ":=") {
            let loc = self.loc();
            let name = self.label()?;
            self.next();
            return Ok(Expr::NamedArg { name, arg: Box::new(self.expr()?), loc });
        }
        self.expr()
    }

    /// a name of any kind (param_name is a type_function_name)
    fn at_name(&self) -> bool {
        matches!(self.peek(), Token::Word(_) | Token::QuotedIdent(_))
    }

    /// null_treatment over_clause after a func_application
    fn func_over(&mut self, f: Expr) -> PgResult<Expr> {
        let ignore_nulls = if (self.is_kw("ignore") || self.is_kw("respect")) && self.is_kw_at(1, "nulls") {
            let ignore = self.is_kw("ignore");
            self.next();
            self.next();
            Some(ignore)
        } else {
            None
        };
        let window = if self.eat_kw("over") {
            if self.peek() == &Token::LParen {
                Some(Box::new(self.window_specification()?))
            } else {
                let loc = self.loc();
                let name = self.ident()?;
                Some(Box::new(WindowSpec { name: Some(name), refname: None, partition_by: vec![], order_by: vec![], frame: None, loc }))
            }
        } else {
            None
        };
        if window.is_none() && ignore_nulls.is_none() {
            return Ok(f);
        }
        Ok(Expr::Over { func: Box::new(f), window, ignore_nulls })
    }

    /// filter_clause: FILTER (WHERE a_expr)
    fn opt_filter(&mut self) -> PgResult<Option<Box<Expr>>> {
        if !self.eat_kw("filter") {
            return Ok(None);
        }
        self.expect(&Token::LParen)?;
        self.expect_kw("where")?;
        let e = self.expr()?;
        self.expect(&Token::RParen)?;
        Ok(Some(Box::new(e)))
    }

    fn case_expr(&mut self) -> PgResult<Expr> {
        let at = self.loc();
        self.expect_kw("case")?;
        let operand = if self.is_kw("when") { None } else { Some(Box::new(self.expr()?)) };
        let mut whens = Vec::new();
        while self.eat_kw("when") {
            let cond = self.expr()?;
            self.expect_kw("then")?;
            let res = self.expr()?;
            whens.push((cond, res));
        }
        if whens.is_empty() {
            return Err(self.syntax_error());
        }
        let else_expr = if self.eat_kw("else") { Some(Box::new(self.expr()?)) } else { None };
        self.expect_kw("end")?;
        Ok(Expr::Case { operand, whens, else_expr, loc: at })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Prec {
    Or,
    And,
    Not,
    Is,
    Cmp,
    Like,
    Other,
    Add,
    Mul,
    Exp,
    At,
    Collate,
    Unary,
    Cast,
}

impl Prec {
    fn next(self) -> Prec {
        use Prec::*;
        match self {
            Or => And,
            And => Not,
            Not => Is,
            Is => Cmp,
            Cmp => Like,
            Like => Other,
            Other => Add,
            Add => Mul,
            Mul => Exp,
            Exp => At,
            At => Collate,
            Collate => Unary,
            Unary => Cast,
            Cast => Cast,
        }
    }
}

#[derive(Debug, Clone, Copy)]
enum Infix {
    AtTimeZone,
    Or,
    And,
    Bin,
    Cast,
    Is,
    Special,
    Operator,
    Collate,
}

fn empty_select() -> SelectStmt {
    SelectStmt {
        one_row: false,
        distinct: false,
        distinct_on: vec![],
        targets: vec![],
        values: vec![],
        from: vec![],
        where_clause: None,
        group_by: vec![],
        group_distinct: false,
        having: None,
        order_by: vec![],
        limit: None,
        offset: None,
        set_op: None,
        with: None,
        into: None,
        window: vec![],
        locking: vec![],
    }
}

/// Append a set operation at the end of the chain so that evaluation is
/// left-associative: ((a op1 b) op2 c).
fn chain_set_op(left: SelectStmt, op: SetOp, all: bool, right: SelectStmt) -> SelectStmt {
    // Wrap: the new node is an empty SELECT whose set_op combines left and right.
    // We represent "left op right" by storing left as-is with set_op pointing to right,
    // but if left already has a chain, nest it to preserve associativity.
    if left.set_op.is_none() && left.with.is_none() && left.order_by.is_empty() && left.limit.is_none() && left.offset.is_none() {
        let mut l = left;
        l.set_op = Some((op, all, Box::new(right)));
        l
    } else {
        // left is itself a set-op result: treat it as a subquery
        let mut wrapper = empty_select();
        wrapper.targets = vec![SelectItem::Star(None, (Loc::NONE, Loc::NONE))];
        wrapper.from = vec![FromItem::Subquery { query: Box::new(left), alias: "*SELECT*".into(), col_aliases: vec![], lateral: false }];
        wrapper.set_op = Some((op, all, Box::new(right)));
        wrapper
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Expr::to_sql must parse back to the same expression: ALTER TABLE
    /// stores definitions written with it.
    #[test]
    fn expr_sql_round_trip() {
        for src in [
            "1 + 2 * 3",
            "-5",
            "'it''s'",
            "now()",
            "CURRENT_DATE",
            "current_timestamp(3)",
            "CAST('1' AS numeric(10,2))",
            "'x'::varchar(5)",
            "a IS NOT NULL AND b IS DISTINCT FROM c",
            "x BETWEEN 1 AND 10 OR y NOT IN (1, 2)",
            "name ILIKE 'a%'",
            "CASE WHEN a > 1 THEN 'big' ELSE 'small' END",
            "CASE a WHEN 1 THEN 2 END",
            "coalesce(a, b, 0)",
            "(ARRAY[1, 2])[1]",
            "a = ANY (ARRAY[1, 2])",
            "'b' COLLATE \"C\"",
            "'2024-01-01'::timestamptz(3)",
            "'{1,2}'::int[]",
            "string_agg(a, ',' ORDER BY b DESC NULLS LAST)",
            "count(*) FILTER (WHERE a > 0)",
            "x AT TIME ZONE 'UTC'",
            "extract(year FROM d)",
            "substring(s FROM 2 FOR 3)",
            "substring(s FOR 3)",
            "position('a' IN s)",
            "overlay(s PLACING 'x' FROM 2)",
            "trim(leading 'x' FROM s)",
            "trim(s)",
            "s IS NFC NORMALIZED",
            "s LIKE 'a#%' ESCAPE '#'",
            "NOT (a OR b)",
            "-(a + 1)",
        ] {
            let Statement::Select(s1) = one(&format!("SELECT {src}")) else { panic!() };
            let SelectItem::Expr { expr: e1, .. } = &s1.targets[0] else { panic!() };
            let printed = e1.to_sql();
            let Statement::Select(s2) = one(&format!("SELECT {printed}")) else { panic!("{printed}") };
            let SelectItem::Expr { expr: e2, .. } = &s2.targets[0] else { panic!() };
            assert_eq!(e1, e2, "{src} printed as {printed}");
        }
    }

    fn one(sql: &str) -> Statement {
        let mut v = parse(sql).unwrap();
        assert_eq!(v.len(), 1);
        v.remove(0)
    }

    #[test]
    fn precedence() {
        let Statement::Select(s) = one("select 1 + 2 * 3") else { panic!() };
        let SelectItem::Expr { expr, .. } = &s.targets[0] else { panic!() };
        let Expr::BinaryOp { op, right, .. } = expr else { panic!() };
        assert_eq!(op, "+");
        assert!(matches!(**right, Expr::BinaryOp { ref op, .. } if op == "*"));
    }

    #[test]
    fn not_binds_looser_than_comparison() {
        let Statement::Select(s) = one("select not a = b") else { panic!() };
        let SelectItem::Expr { expr, .. } = &s.targets[0] else { panic!() };
        assert!(matches!(expr, Expr::UnaryOp { op, .. } if op == "not"));
    }

    #[test]
    fn full_select() {
        one("SELECT a, count(*) AS n FROM t1 JOIN t2 USING (id) LEFT JOIN t3 ON t3.x = t1.x \
             WHERE a BETWEEN 1 AND 10 AND b NOT IN (1,2) AND c LIKE 'x%' AND d IS NOT NULL \
             GROUP BY a HAVING count(*) > 1 ORDER BY n DESC NULLS LAST LIMIT 5 OFFSET 2");
    }

    #[test]
    fn ddl_dml() {
        one("create table t (id serial primary key, name varchar(20) not null default 'x', score double precision)");
        one("insert into t (name) values ('a'), (DEFAULT) returning id");
        one("update t set name = upper(name) where id = $1");
        one("delete from t where id in (select id from t where score < 0.5)");
    }

    #[test]
    fn syntax_error_message() {
        let e = parse("select from where").unwrap_err();
        assert_eq!(e.message, "syntax error at or near \"where\"");
        let e = parse("select (1").unwrap_err();
        assert_eq!(e.message, "syntax error at end of input");
    }

    #[test]
    fn chained_comparison_is_error() {
        assert!(parse("select 1 < 2 < 3").is_err());
    }
}

/// A call of a pg_catalog function written by the grammar (SystemFuncName)
fn sys_func(name: &str, args: Vec<Expr>, loc: Loc) -> Expr {
    Expr::Func { name: format!("pg_catalog.{name}"), args, star: false, distinct: false, filter: None, order_by: vec![], sql_syntax: true, within: false, loc }
}

/// A plain call of a pg_catalog function written by the grammar
/// (COERCE_EXPLICIT_CALL: like_escape, similar_to_escape)
fn sys_call(name: &str, args: Vec<Expr>, loc: Loc) -> Expr {
    Expr::Func { name: format!("pg_catalog.{name}"), args, star: false, distinct: false, filter: None, order_by: vec![], sql_syntax: false, within: false, loc }
}

/// unicode_normal_form: NFC | NFD | NFKC | NFKD
fn unicode_form(t: &Token) -> Option<&'static str> {
    match t {
        Token::Word(w) => match w.as_str() {
            "nfc" => Some("NFC"),
            "nfd" => Some("NFD"),
            "nfkc" => Some("NFKC"),
            "nfkd" => Some("NFKD"),
            _ => None,
        },
        _ => None,
    }
}

/// parser_errposition() at a token
fn errpos_loc(mut e: PgError, at: Loc) -> PgError {
    e.position = at.get().map(|l| l + 1);
    e
}

#[cfg(test)]
mod depth_tests {
    /// On a thread with a small stack, deep statements are refused rather
    /// than overflowing it, and long flat ones work.
    #[test]
    fn deep_statements_are_refused() {
        let n = 100_000;
        for sql in [
            format!("select {}1{}", "(".repeat(n), ")".repeat(n)),
            format!("select {}true", "not ".repeat(n)),
            format!("select 1{}", " + 1".repeat(n)),
            format!("select 1{}", " union all select 1".repeat(n)),
            format!("select * from t{}", " cross join t".repeat(n)),
        ] {
            assert_eq!(super::parse(&sql).unwrap_err().sqlstate, "54001", "{}", &sql[..30]);
        }
        assert!(super::parse(&format!("values (1){}", ", (1)".repeat(n))).is_ok());
    }
}

/// parseNameAndArgTypes(): the types of a regprocedure
pub fn split_type_list(s: &str) -> PgResult<Vec<TypeName>> {
    if s.trim().is_empty() {
        return Ok(vec![]);
    }
    let mut p = Parser::new(tokenize(s), s);
    let mut out = vec![p.func_type()?];
    while p.eat(&Token::Comma) {
        out.push(p.func_type()?);
    }
    if p.peek() != &Token::Eof {
        return Err(p.syntax_error());
    }
    Ok(out)
}
