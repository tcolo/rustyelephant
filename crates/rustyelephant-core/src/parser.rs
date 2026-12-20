//! Recursive-descent parser for the grammar in src/backend/parser/gram.y.
//! Operator precedence follows the %left/%right table in gram.y:
//!   OR < AND < NOT < IS < comparison < BETWEEN/IN/LIKE < Op (||) < + - < * / % < ^ < unary - < ::

use crate::ast::*;
use crate::error::{PgError, PgResult, code};
use crate::lexer::{Spanned, Token, tokenize};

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

pub fn parse(sql: &str) -> PgResult<Vec<Statement>> {
    let tokens = tokenize(sql)?;
    let mut p = Parser { toks: tokens, i: 0, sql };
    let mut stmts = Vec::new();
    loop {
        while p.eat(&Token::Semicolon) {}
        if p.peek() == &Token::Eof {
            break;
        }
        stmts.push(p.statement()?);
        if !p.eat(&Token::Semicolon) && p.peek() != &Token::Eof {
            return Err(p.syntax_error());
        }
    }
    Ok(stmts)
}

/// Parse a type name written as text, as regtypein / to_regtype do.
pub fn parse_type_name(s: &str) -> PgResult<TypeName> {
    let tokens = tokenize(s)?;
    let mut p = Parser { toks: tokens, i: 0, sql: s };
    let t = p.type_name()?;
    if p.peek() != &Token::Eof {
        return Err(p.syntax_error());
    }
    Ok(t)
}

pub fn is_reserved_keyword(w: &str) -> bool {
    RESERVED.contains(&w)
}

struct Parser<'a> {
    toks: Vec<Spanned>,
    i: usize,
    sql: &'a str,
}

impl<'a> Parser<'a> {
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
        let charpos = self.sql[..sp.pos].chars().count() + 1;
        if sp.tok == Token::Eof {
            return PgError::new(code::SYNTAX_ERROR, "syntax error at end of input").with_position(charpos);
        }
        let rest = &self.sql[sp.pos..];
        let end = self.toks.get(self.i + 1).map(|t| t.pos - sp.pos).unwrap_or(rest.len());
        let text = rest[..end].trim_end();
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

    /// qualified_name: [schema.]name; schema is accepted and ignored if public.
    fn qualified_name(&mut self) -> PgResult<String> {
        let first = self.ident()?;
        if self.eat(&Token::Dot) {
            let second = self.label()?;
            return match first.as_str() {
                "public" => Ok(second),
                // system schemas keep their prefix; the binder resolves them
                "pg_catalog" | "information_schema" => Ok(format!("{first}.{second}")),
                _ => Err(PgError::new(code::UNDEFINED_TABLE, format!("schema \"{first}\" does not exist"))),
            };
        }
        Ok(first)
    }

    // ------------------------------------------------------------------
    // Statements
    // ------------------------------------------------------------------

    fn statement(&mut self) -> PgResult<Statement> {
        match self.peek() {
            Token::Word(w) => match w.as_str() {
                "select" | "values" => Ok(Statement::Select(Box::new(self.select_stmt()?))),
                "with" => Err(PgError::new(code::FEATURE_NOT_SUPPORTED, "WITH queries are not implemented yet")),
                "insert" => self.insert(),
                "update" => self.update(),
                "delete" => self.delete(),
                "create" => self.create(),
                "drop" => self.drop(),
                "truncate" => {
                    self.next();
                    self.eat_kw("table");
                    let mut names = vec![self.qualified_name()?];
                    while self.eat(&Token::Comma) {
                        names.push(self.qualified_name()?);
                    }
                    Ok(Statement::Truncate { names })
                }
                "begin" | "start" => {
                    self.next();
                    if !self.eat_kw("transaction") {
                        self.eat_kw("work");
                    }
                    self.skip_transaction_modes();
                    Ok(Statement::Begin)
                }
                "commit" | "end" => {
                    self.next();
                    let _ = self.eat_kw("transaction") || self.eat_kw("work");
                    Ok(Statement::Commit)
                }
                "rollback" | "abort" => {
                    self.next();
                    let _ = self.eat_kw("transaction") || self.eat_kw("work");
                    Ok(Statement::Rollback)
                }
                "set" => self.set(),
                "deallocate" => {
                    self.next();
                    self.eat_kw("prepare");
                    let tag = if self.eat_kw("all") { "DEALLOCATE ALL" } else {
                        self.label()?;
                        "DEALLOCATE"
                    };
                    Ok(Statement::Utility { tag: tag.into() })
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
                    if self.is_kw("analyze") || self.is_kw("verbose") || self.peek() == &Token::LParen {
                        return Err(PgError::new(code::FEATURE_NOT_SUPPORTED, "EXPLAIN options are not implemented yet"));
                    }
                    Ok(Statement::Explain(Box::new(self.statement()?)))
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

    fn skip_transaction_modes(&mut self) {
        // ISOLATION LEVEL ..., READ ONLY/WRITE, [NOT] DEFERRABLE — accepted, ignored
        while matches!(self.peek(), Token::Word(_)) || self.peek() == &Token::Comma {
            self.next();
        }
    }

    fn set(&mut self) -> PgResult<Statement> {
        self.expect_kw("set")?;
        let _ = self.eat_kw("session") || self.eat_kw("local");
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
            match self.next() {
                Token::Word(w) => parts.push(w),
                Token::QuotedIdent(s) | Token::String(s) => parts.push(s),
                Token::Integer(s) | Token::Float(s) => parts.push(s),
                _ => return Err(self.syntax_error()),
            }
            if !self.eat(&Token::Comma) {
                break;
            }
        }
        Ok(Statement::Set { name, value: parts.join(", ") })
    }

    fn create(&mut self) -> PgResult<Statement> {
        let start = self.toks[self.i].pos;
        self.expect_kw("create")?;
        let _ = self.eat_kw("temp") || self.eat_kw("temporary") || self.eat_kw("unlogged");
        let unique = self.eat_kw("unique");
        if self.eat_kw("index") {
            return self.create_index(unique);
        }
        if unique || !self.eat_kw("table") {
            return Err(PgError::new(code::FEATURE_NOT_SUPPORTED, "only CREATE TABLE and CREATE INDEX are implemented yet"));
        }
        let mut if_not_exists = false;
        if self.is_kw("if") {
            self.next();
            self.expect_kw("not")?;
            self.expect_kw("exists")?;
            if_not_exists = true;
        }
        let name = self.qualified_name()?;
        self.expect(&Token::LParen)?;
        let mut columns = Vec::new();
        let mut constraints = Vec::new();
        loop {
            if self.eat_kw("constraint") {
                self.ident()?; // constraint name, ignored
            }
            if self.eat_kw("primary") {
                self.expect_kw("key")?;
                constraints.push(TableConstraint::PrimaryKey(self.paren_ident_list()?));
            } else if self.eat_kw("unique") {
                constraints.push(TableConstraint::Unique(self.paren_ident_list()?));
            } else {
                columns.push(self.column_def()?);
            }
            if !self.eat(&Token::Comma) {
                break;
            }
        }
        self.expect(&Token::RParen)?;
        let end = self.toks[self.i].pos;
        let source = self.sql[start..end].trim().to_string();
        Ok(Statement::CreateTable(CreateTableStmt { name, if_not_exists, columns, constraints, source }))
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

    fn column_def(&mut self) -> PgResult<ColumnDef> {
        let name = self.ident()?;
        let mut type_name = self.type_name()?;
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
        let mut col = ColumnDef { name, type_name, not_null: serial, primary_key: false, unique: false, default: None, serial };
        loop {
            if self.eat_kw("constraint") {
                self.ident()?;
            }
            if self.eat_kw("not") {
                self.expect_kw("null")?;
                col.not_null = true;
            } else if self.eat_kw("null") {
                col.not_null = false;
            } else if self.eat_kw("primary") {
                self.expect_kw("key")?;
                col.primary_key = true;
                col.not_null = true;
            } else if self.eat_kw("unique") {
                col.unique = true;
            } else if self.eat_kw("default") {
                col.default = Some(self.expr_prec(Prec::Cmp)?);
            } else {
                break;
            }
        }
        Ok(col)
    }

    /// Typename, incl. multi-word names and (n) modifiers.
    fn type_name(&mut self) -> PgResult<TypeName> {
        let quoted_char = matches!(self.peek(), Token::QuotedIdent(q) if q == "char");
        let mut first = self.label()?;
        if quoted_char {
            first = "\"char\"".into();
        }
        if first == "pg_catalog" && self.eat(&Token::Dot) {
            let quoted_char = matches!(self.peek(), Token::QuotedIdent(q) if q == "char");
            first = self.label()?;
            if quoted_char {
                first = "\"char\"".into();
            }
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
        }
        if dims > 1 {
            return Err(PgError::new(code::FEATURE_NOT_SUPPORTED, "multidimensional arrays are not implemented yet"));
        }
        if dims == 1 {
            name.push_str("[]");
        }
        Ok(TypeName { name, typmod, scale })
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
        let name = if self.is_kw("on") { None } else { Some(self.ident()?) };
        self.expect_kw("on")?;
        self.eat_kw("only");
        let table = self.qualified_name()?;
        if self.eat_kw("using") {
            let m = self.label()?;
            if m != "btree" {
                return Err(PgError::new(code::FEATURE_NOT_SUPPORTED, format!("access method \"{m}\" is not supported")));
            }
        }
        self.expect(&Token::LParen)?;
        let mut columns = Vec::new();
        loop {
            if self.peek() == &Token::LParen {
                return Err(PgError::new(code::FEATURE_NOT_SUPPORTED, "expression indexes are not implemented yet"));
            }
            columns.push(self.ident()?);
            let _ = self.eat_kw("asc") || self.eat_kw("desc");
            if self.eat_kw("nulls") {
                let _ = self.eat_kw("first") || self.eat_kw("last");
            }
            if !self.eat(&Token::Comma) {
                break;
            }
        }
        self.expect(&Token::RParen)?;
        if self.is_kw("include") || self.is_kw("where") || self.is_kw("with") {
            return Err(PgError::new(code::FEATURE_NOT_SUPPORTED, "INCLUDE, WITH and partial indexes are not implemented yet"));
        }
        Ok(Statement::CreateIndex(CreateIndexStmt { name, table, columns, unique, if_not_exists }))
    }

    /// interval field qualifier: YEAR | MONTH | DAY | HOUR | MINUTE | SECOND [TO ...]
    fn interval_qualifier(&mut self) -> Option<String> {
        const FIELDS: [&str; 6] = ["year", "month", "day", "hour", "minute", "second"];
        let mut last = None;
        if let Token::Word(w) = self.peek().clone() {
            if FIELDS.contains(&w.as_str()) {
                self.next();
                last = Some(w);
                if self.eat_kw("to") {
                    if let Token::Word(w2) = self.peek().clone() {
                        if FIELDS.contains(&w2.as_str()) {
                            self.next();
                            last = Some(w2);
                        }
                    }
                }
                if last.as_deref() == Some("second") && self.peek() == &Token::LParen {
                    self.next();
                    self.next();
                    let _ = self.expect(&Token::RParen);
                }
            }
        }
        last
    }

    /// INTERVAL '2' HOUR: a bare number takes the qualifier's unit, and
    /// fields below the qualifier are dropped.
    fn apply_interval_qualifier(&mut self, lit: String) -> PgResult<String> {
        let Some(field) = self.interval_qualifier() else { return Ok(lit) };
        let text = if lit.trim().parse::<f64>().is_ok() { format!("{lit} {field}") } else { lit };
        let iv = crate::datetime::interval_in(&text)?;
        let t = if field == "second" { iv } else { crate::datetime::trunc_interval(&field, &iv)? };
        Ok(crate::datetime::interval_out(&t))
    }

    fn drop(&mut self) -> PgResult<Statement> {
        self.expect_kw("drop")?;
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
        if !self.eat_kw("table") {
            return Err(PgError::new(code::FEATURE_NOT_SUPPORTED, "only DROP TABLE and DROP INDEX are implemented yet"));
        }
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
        Ok(Statement::DropTable { names, if_exists })
    }

    fn insert(&mut self) -> PgResult<Statement> {
        self.expect_kw("insert")?;
        self.expect_kw("into")?;
        let table = self.qualified_name()?;
        let mut columns = Vec::new();
        if self.peek() == &Token::LParen && !self.is_kw_at(1, "select") && !self.is_kw_at(1, "values") {
            columns = self.paren_ident_list()?;
        }
        let source = if self.eat_kw("default") {
            self.expect_kw("values")?;
            InsertSource::DefaultValues
        } else if self.is_kw("values") && !self.looks_like_set_op_after_values() {
            self.next();
            let mut rows = Vec::new();
            loop {
                self.expect(&Token::LParen)?;
                let mut row = vec![self.insert_value()?];
                while self.eat(&Token::Comma) {
                    row.push(self.insert_value()?);
                }
                self.expect(&Token::RParen)?;
                rows.push(row);
                if !self.eat(&Token::Comma) {
                    break;
                }
            }
            InsertSource::Values(rows)
        } else {
            InsertSource::Select(Box::new(self.select_stmt()?))
        };
        if self.is_kw("on") {
            return Err(PgError::new(code::FEATURE_NOT_SUPPORTED, "ON CONFLICT is not implemented yet"));
        }
        let returning = self.returning()?;
        Ok(Statement::Insert(InsertStmt { table, columns, source, returning }))
    }

    fn looks_like_set_op_after_values(&self) -> bool {
        false
    }

    fn insert_value(&mut self) -> PgResult<Expr> {
        if self.eat_kw("default") { Ok(Expr::Default) } else { self.expr() }
    }

    fn returning(&mut self) -> PgResult<Vec<SelectItem>> {
        if self.eat_kw("returning") { self.target_list() } else { Ok(vec![]) }
    }

    fn update(&mut self) -> PgResult<Statement> {
        self.expect_kw("update")?;
        let table = self.qualified_name()?;
        let alias = self.opt_alias()?;
        self.expect_kw("set")?;
        let mut assignments = Vec::new();
        loop {
            let col = self.ident()?;
            if !self.eat_op("=") {
                return Err(self.syntax_error());
            }
            let e = if self.eat_kw("default") { Expr::Default } else { self.expr()? };
            assignments.push((col, e));
            if !self.eat(&Token::Comma) {
                break;
            }
        }
        if self.is_kw("from") {
            return Err(PgError::new(code::FEATURE_NOT_SUPPORTED, "UPDATE ... FROM is not implemented yet"));
        }
        let where_clause = if self.eat_kw("where") { Some(self.expr()?) } else { None };
        let returning = self.returning()?;
        Ok(Statement::Update(UpdateStmt { table, alias, assignments, where_clause, returning }))
    }

    fn delete(&mut self) -> PgResult<Statement> {
        self.expect_kw("delete")?;
        self.expect_kw("from")?;
        let table = self.qualified_name()?;
        let alias = self.opt_alias()?;
        let where_clause = if self.eat_kw("where") { Some(self.expr()?) } else { None };
        let returning = self.returning()?;
        Ok(Statement::Delete(DeleteStmt { table, alias, where_clause, returning }))
    }

    // ------------------------------------------------------------------
    // SELECT
    // ------------------------------------------------------------------

    /// select_stmt with set operations. UNION/EXCEPT bind looser than INTERSECT.
    fn select_stmt(&mut self) -> PgResult<SelectStmt> {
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
        }
        Ok(left)
    }

    fn select_primary(&mut self) -> PgResult<SelectStmt> {
        if self.eat(&Token::LParen) {
            let s = self.select_stmt()?;
            self.expect(&Token::RParen)?;
            return Ok(s);
        }
        if self.eat_kw("values") {
            // VALUES (..), (..) as a SELECT: represented as UNION ALL of single rows
            let mut rows = Vec::new();
            loop {
                self.expect(&Token::LParen)?;
                let mut row = vec![self.expr()?];
                while self.eat(&Token::Comma) {
                    row.push(self.expr()?);
                }
                self.expect(&Token::RParen)?;
                rows.push(row);
                if !self.eat(&Token::Comma) {
                    break;
                }
            }
            let mut iter = rows.into_iter().map(|row| SelectStmt {
                targets: row
                    .into_iter()
                    .enumerate()
                    .map(|(i, e)| SelectItem::Expr { expr: e, alias: Some(format!("column{}", i + 1)) })
                    .collect(),
                ..empty_select()
            });
            let mut s = iter.next().unwrap();
            for r in iter {
                s = chain_set_op(s, SetOp::Union, true, r);
            }
            return Ok(s);
        }
        self.expect_kw("select")?;
        let mut s = empty_select();
        if self.eat_kw("distinct") {
            if self.is_kw("on") {
                return Err(PgError::new(code::FEATURE_NOT_SUPPORTED, "SELECT DISTINCT ON is not implemented yet"));
            }
            s.distinct = true;
        } else {
            self.eat_kw("all");
        }
        // PostgreSQL allows an empty target list: SELECT FROM t
        if !self.is_kw("from") && self.peek() != &Token::Eof && self.peek() != &Token::Semicolon {
            s.targets = self.target_list()?;
        }
        if self.is_kw("into") {
            return Err(PgError::new(code::FEATURE_NOT_SUPPORTED, "SELECT INTO is not implemented yet"));
        }
        if self.eat_kw("from") {
            s.from.push(self.from_item()?);
            while self.eat(&Token::Comma) {
                s.from.push(self.from_item()?);
            }
        }
        if self.eat_kw("where") {
            s.where_clause = Some(self.expr()?);
        }
        if self.eat_kw("group") {
            self.expect_kw("by")?;
            s.group_by.push(self.expr()?);
            while self.eat(&Token::Comma) {
                s.group_by.push(self.expr()?);
            }
        }
        if self.eat_kw("having") {
            s.having = Some(self.expr()?);
        }
        Ok(s)
    }

    /// ORDER BY / LIMIT / OFFSET / FETCH apply to the whole set-op result.
    fn select_tail(&mut self, s: &mut SelectStmt) -> PgResult<()> {
        if self.eat_kw("order") {
            self.expect_kw("by")?;
            loop {
                let expr = self.expr()?;
                let desc = if self.eat_kw("desc") {
                    true
                } else {
                    self.eat_kw("asc");
                    false
                };
                let mut nulls_first = None;
                if self.eat_kw("nulls") {
                    if self.eat_kw("first") {
                        nulls_first = Some(true);
                    } else {
                        self.expect_kw("last")?;
                        nulls_first = Some(false);
                    }
                }
                s.order_by.push(OrderItem { expr, desc, nulls_first });
                if !self.eat(&Token::Comma) {
                    break;
                }
            }
        }
        for _ in 0..2 {
            if self.eat_kw("limit") {
                s.limit = if self.eat_kw("all") { None } else { Some(self.expr()?) };
            } else if self.eat_kw("offset") {
                s.offset = Some(self.expr()?);
                let _ = self.eat_kw("rows") || self.eat_kw("row");
            } else if self.eat_kw("fetch") {
                let _ = self.eat_kw("first") || self.eat_kw("next");
                s.limit = Some(if self.is_kw("row") || self.is_kw("rows") {
                    Expr::Literal(Literal::Integer("1".into()))
                } else {
                    self.expr_prec(Prec::Unary)?
                });
                let _ = self.eat_kw("rows") || self.eat_kw("row");
                self.expect_kw("only")?;
            }
        }
        if self.is_kw("for") {
            return Err(PgError::new(code::FEATURE_NOT_SUPPORTED, "row locking clauses are not implemented yet"));
        }
        Ok(())
    }

    fn target_list(&mut self) -> PgResult<Vec<SelectItem>> {
        let mut v = vec![self.target()?];
        while self.eat(&Token::Comma) {
            v.push(self.target()?);
        }
        Ok(v)
    }

    fn target(&mut self) -> PgResult<SelectItem> {
        if self.eat_op("*") {
            return Ok(SelectItem::Star(None));
        }
        // t.*
        if self.at_ident() && self.peek_at(1) == &Token::Dot && matches!(self.peek_at(2), Token::Op(o) if o == "*") {
            let t = self.ident()?;
            self.next();
            self.next();
            return Ok(SelectItem::Star(Some(t)));
        }
        let expr = self.expr()?;
        let alias = if self.eat_kw("as") {
            Some(self.label()?)
        } else if self.at_ident() {
            Some(self.ident()?)
        } else {
            None
        };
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

    fn from_item(&mut self) -> PgResult<FromItem> {
        let mut left = self.from_primary()?;
        loop {
            let kind = if self.eat_kw("cross") {
                self.expect_kw("join")?;
                JoinKind::Cross
            } else if self.eat_kw("natural") {
                return Err(PgError::new(code::FEATURE_NOT_SUPPORTED, "NATURAL JOIN is not implemented yet"));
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
            let right = self.from_primary()?;
            let (mut on, mut using) = (None, Vec::new());
            if kind != JoinKind::Cross {
                if self.eat_kw("on") {
                    on = Some(self.expr()?);
                } else if self.eat_kw("using") {
                    using = self.paren_ident_list()?;
                } else {
                    return Err(self.syntax_error());
                }
            }
            left = FromItem::Join { kind, left: Box::new(left), right: Box::new(right), on, using };
        }
        Ok(left)
    }

    fn from_primary(&mut self) -> PgResult<FromItem> {
        if self.peek() == &Token::LParen {
            if self.is_kw_at(1, "select") || self.is_kw_at(1, "values") || self.peek_at(1) == &Token::LParen {
                self.next();
                let q = self.select_stmt()?;
                self.expect(&Token::RParen)?;
                let alias = self.opt_alias()?.unwrap_or_default();
                let col_aliases = if !alias.is_empty() { self.opt_col_aliases()? } else { vec![] };
                return Ok(FromItem::Subquery { query: Box::new(q), alias, col_aliases });
            }
            self.next();
            let j = self.from_item()?;
            self.expect(&Token::RParen)?;
            return Ok(j);
        }
        self.eat_kw("only");
        let name = self.qualified_name()?;
        if self.peek() == &Token::LParen {
            self.next();
            let mut args = Vec::new();
            if self.peek() != &Token::RParen {
                args.push(self.expr()?);
                while self.eat(&Token::Comma) {
                    args.push(self.expr()?);
                }
            }
            self.expect(&Token::RParen)?;
            let ordinality = if self.is_kw("with") && self.is_kw_at(1, "ordinality") {
                self.next();
                self.next();
                true
            } else {
                false
            };
            let alias = self.opt_alias()?;
            let col_aliases = if alias.is_some() { self.opt_col_aliases()? } else { vec![] };
            let name = name.strip_prefix("pg_catalog.").unwrap_or(&name).to_string();
            return Ok(FromItem::Function { name, args, alias, col_aliases, ordinality });
        }
        let alias = self.opt_alias()?;
        let col_aliases = if alias.is_some() { self.opt_col_aliases()? } else { vec![] };
        Ok(FromItem::Table { name, alias, col_aliases })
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

    fn expr_prec(&mut self, min: Prec) -> PgResult<Expr> {
        let mut left = if min <= Prec::Not && self.is_kw("not") && !self.is_kw_at(1, "exists") {
            self.next();
            let e = self.expr_prec(Prec::Not)?;
            Expr::UnaryOp { op: "not".into(), expr: Box::new(e) }
        } else {
            self.unary()?
        };
        loop {
            let Some((prec, kind)) = self.infix_info() else { break };
            if prec < min {
                break;
            }
            left = self.infix(left, prec, kind)?;
        }
        Ok(left)
    }

    fn infix_info(&self) -> Option<(Prec, Infix)> {
        match self.peek() {
            Token::Word(w) => match w.as_str() {
                "or" => Some((Prec::Or, Infix::Or)),
                "at" if self.is_kw_at(1, "time") && self.is_kw_at(2, "zone") => Some((Prec::At, Infix::AtTimeZone)),
                "and" => Some((Prec::And, Infix::And)),
                "operator" if self.peek_at(1) == &Token::LParen => Some((Prec::Other, Infix::Operator)),
                "collate" => Some((Prec::Collate, Infix::Collate)),
                "is" | "isnull" | "notnull" => Some((Prec::Is, Infix::Is)),
                "between" | "in" | "like" | "ilike" => Some((Prec::Like, Infix::Special)),
                "not" if matches!(self.peek_at(1), Token::Word(n) if ["between", "in", "like", "ilike"].contains(&n.as_str())) => {
                    Some((Prec::Like, Infix::Special))
                }
                _ => None,
            },
            Token::Op(o) => match o.as_str() {
                "=" | "<" | ">" | "<=" | ">=" | "<>" => Some((Prec::Cmp, Infix::Bin)),
                "+" | "-" => Some((Prec::Add, Infix::Bin)),
                "*" | "/" | "%" => Some((Prec::Mul, Infix::Bin)),
                "^" => Some((Prec::Exp, Infix::Bin)),
                "::" => Some((Prec::Cast, Infix::Cast)),
                "~~" | "!~~" | "~~*" | "!~~*" => Some((Prec::Like, Infix::Bin)),
                ":" => None,
                _ => Some((Prec::Other, Infix::Bin)),
            },
            Token::LBracket => None,
            _ => None,
        }
    }

    fn infix(&mut self, left: Expr, prec: Prec, kind: Infix) -> PgResult<Expr> {
        match kind {
            Infix::Or | Infix::And => {
                let op = if let Token::Word(w) = self.next() { w } else { unreachable!() };
                let right = self.expr_prec(prec.next())?;
                Ok(Expr::BinaryOp { op, left: Box::new(left), right: Box::new(right) })
            }
            Infix::Operator => {
                // OPERATOR(pg_catalog.~): an explicitly qualified operator
                self.next();
                self.expect(&Token::LParen)?;
                if let Token::Word(w) = self.peek().clone() {
                    if w != "pg_catalog" {
                        return Err(PgError::new(code::UNDEFINED_TABLE, format!("schema \"{w}\" does not exist")));
                    }
                    self.next();
                    self.expect(&Token::Dot)?;
                }
                let Token::Op(op) = self.next() else { return Err(self.syntax_error()) };
                self.expect(&Token::RParen)?;
                self.binary_rhs(left, op, prec)
            }
            Infix::Collate => {
                self.next();
                let mut name = self.label()?;
                if self.eat(&Token::Dot) {
                    if name != "pg_catalog" {
                        return Err(PgError::new(code::UNDEFINED_TABLE, format!("schema \"{name}\" does not exist")));
                    }
                    name = self.label()?;
                }
                Ok(Expr::Collate { expr: Box::new(left), collation: name })
            }
            Infix::Bin => {
                let Token::Op(op) = self.next() else { unreachable!() };
                self.binary_rhs(left, op, prec)
            }

            Infix::AtTimeZone => {
                self.next();
                self.next();
                self.next();
                let zone = self.expr_prec(Prec::At.next())?;
                Ok(Expr::Func { name: "pg_catalog.timezone".into(), args: vec![zone, left], star: false, distinct: false, filter: None })
            }
            Infix::Cast => {
                self.next();
                let type_name = self.type_name()?;
                Ok(Expr::Cast { expr: Box::new(left), type_name })
            }
            Infix::Is => {
                if self.eat_kw("isnull") {
                    return Ok(Expr::IsNull { expr: Box::new(left), negated: false });
                }
                if self.eat_kw("notnull") {
                    return Ok(Expr::IsNull { expr: Box::new(left), negated: true });
                }
                self.expect_kw("is")?;
                let negated = self.eat_kw("not");
                if self.eat_kw("null") {
                    Ok(Expr::IsNull { expr: Box::new(left), negated })
                } else if self.eat_kw("true") {
                    Ok(Expr::IsBool { expr: Box::new(left), value: Some(true), negated })
                } else if self.eat_kw("false") {
                    Ok(Expr::IsBool { expr: Box::new(left), value: Some(false), negated })
                } else if self.eat_kw("unknown") {
                    Ok(Expr::IsBool { expr: Box::new(left), value: None, negated })
                } else if self.eat_kw("distinct") {
                    self.expect_kw("from")?;
                    let right = self.expr_prec(Prec::Is.next())?;
                    Ok(Expr::IsDistinctFrom { left: Box::new(left), right: Box::new(right), negated })
                } else {
                    Err(self.syntax_error())
                }
            }
            Infix::Special => {
                let negated = self.eat_kw("not");
                if self.eat_kw("between") {
                    self.eat_kw("symmetric");
                    let low = self.expr_prec(Prec::Like.next())?;
                    self.expect_kw("and")?;
                    let high = self.expr_prec(Prec::Like.next())?;
                    Ok(Expr::Between { expr: Box::new(left), low: Box::new(low), high: Box::new(high), negated })
                } else if self.eat_kw("in") {
                    self.expect(&Token::LParen)?;
                    if self.is_kw("select") || self.is_kw("values") {
                        let q = self.select_stmt()?;
                        self.expect(&Token::RParen)?;
                        return Ok(Expr::InSubquery { expr: Box::new(left), query: Box::new(q), negated });
                    }
                    let mut list = vec![self.expr()?];
                    while self.eat(&Token::Comma) {
                        list.push(self.expr()?);
                    }
                    self.expect(&Token::RParen)?;
                    Ok(Expr::InList { expr: Box::new(left), list, negated })
                } else {
                    let ci = if self.eat_kw("ilike") {
                        true
                    } else {
                        self.expect_kw("like")?;
                        false
                    };
                    let pattern = self.expr_prec(Prec::Like.next())?;
                    if self.is_kw("escape") {
                        return Err(PgError::new(code::FEATURE_NOT_SUPPORTED, "LIKE ... ESCAPE is not implemented yet"));
                    }
                    Ok(Expr::Like { expr: Box::new(left), pattern: Box::new(pattern), case_insensitive: ci, negated })
                }
            }
        }
    }

    /// Right operand of a binary operator, including op ANY/ALL (...).
    fn binary_rhs(&mut self, left: Expr, op: String, prec: Prec) -> PgResult<Expr> {
        if (self.is_kw("any") || self.is_kw("some") || self.is_kw("all")) && self.peek_at(1) == &Token::LParen {
            let all = self.is_kw("all");
            self.next();
            self.next();
            if self.is_kw("select") || self.is_kw("values") {
                let q = self.select_stmt()?;
                self.expect(&Token::RParen)?;
                return Ok(Expr::AnyAllSubquery { op, left: Box::new(left), query: Box::new(q), all });
            }
            let right = self.expr()?;
            self.expect(&Token::RParen)?;
            return Ok(Expr::AnyAll { op, left: Box::new(left), right: Box::new(right), all });
        }
        // comparisons are %nonassoc: a < b < c is an error
        let right = self.expr_prec(prec.next())?;
        if prec == Prec::Cmp && matches!(self.infix_info(), Some((Prec::Cmp, _))) {
            return Err(self.syntax_error());
        }
        match op.as_str() {
            "~~" | "!~~" | "~~*" | "!~~*" => Ok(Expr::Like {
                expr: Box::new(left),
                pattern: Box::new(right),
                case_insensitive: op.ends_with('*'),
                negated: op.starts_with('!'),
            }),
            _ => Ok(Expr::BinaryOp { op, left: Box::new(left), right: Box::new(right) }),
        }
    }

    /// Subscripts after a primary expression: a[1], f(x)[2]
    fn subscripts(&mut self, mut e: Expr) -> PgResult<Expr> {
        while self.peek() == &Token::LBracket {
            self.next();
            let index = self.expr()?;
            if self.is_op(":") {
                return Err(PgError::new(code::FEATURE_NOT_SUPPORTED, "array slices are not implemented yet"));
            }
            self.expect(&Token::RBracket)?;
            e = Expr::Subscript { expr: Box::new(e), index: Box::new(index) };
        }
        Ok(e)
    }

    fn unary(&mut self) -> PgResult<Expr> {
        if self.is_op("-") || self.is_op("+") {
            let Token::Op(op) = self.next() else { unreachable!() };
            let e = self.expr_prec(Prec::Unary)?;
            // fold -<numeric literal> into the literal, as gram.y doNegate() does
            if op == "-" {
                if let Expr::Literal(Literal::Integer(s)) = &e {
                    return Ok(Expr::Literal(Literal::Integer(format!("-{s}"))));
                }
                if let Expr::Literal(Literal::Float(s)) = &e {
                    return Ok(Expr::Literal(Literal::Float(format!("-{s}"))));
                }
            }
            return Ok(Expr::UnaryOp { op, expr: Box::new(e) });
        }
        let e = self.primary()?;
        self.subscripts(e)
    }

    fn primary(&mut self) -> PgResult<Expr> {
        let tok = self.peek().clone();
        match tok {
            Token::Integer(s) => {
                self.next();
                Ok(Expr::Literal(Literal::Integer(s)))
            }
            Token::Float(s) => {
                self.next();
                Ok(Expr::Literal(Literal::Float(s)))
            }
            Token::String(s) => {
                self.next();
                Ok(Expr::Literal(Literal::String(s)))
            }
            Token::Param(n) => {
                self.next();
                Ok(Expr::Param(n))
            }
            Token::LParen => {
                self.next();
                if self.is_kw("select") || self.is_kw("values") {
                    let q = self.select_stmt()?;
                    self.expect(&Token::RParen)?;
                    return Ok(Expr::ScalarSubquery(Box::new(q)));
                }
                let e = self.expr()?;
                if self.peek() == &Token::Comma {
                    return Err(PgError::new(code::FEATURE_NOT_SUPPORTED, "row constructors are not implemented yet"));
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
        match w {
            "null" => {
                self.next();
                Ok(Expr::Literal(Literal::Null))
            }
            "true" => {
                self.next();
                Ok(Expr::Literal(Literal::Bool(true)))
            }
            "false" => {
                self.next();
                Ok(Expr::Literal(Literal::Bool(false)))
            }
            "case" => self.case_expr(),
            "array" if matches!(self.peek_at(1), Token::LBracket | Token::LParen) => {
                self.next();
                if self.eat(&Token::LParen) {
                    let q = self.select_stmt()?;
                    self.expect(&Token::RParen)?;
                    return Ok(Expr::ArraySubquery(Box::new(q)));
                }
                self.expect(&Token::LBracket)?;
                let mut items = Vec::new();
                if self.peek() != &Token::RBracket {
                    loop {
                        if self.peek() == &Token::LBracket {
                            return Err(PgError::new(code::FEATURE_NOT_SUPPORTED, "multidimensional arrays are not implemented yet"));
                        }
                        items.push(self.expr()?);
                        if !self.eat(&Token::Comma) {
                            break;
                        }
                    }
                }
                self.expect(&Token::RBracket)?;
                Ok(Expr::Array(items))
            }
            "cast" => {
                self.next();
                self.expect(&Token::LParen)?;
                let e = self.expr()?;
                self.expect_kw("as")?;
                let type_name = self.type_name()?;
                self.expect(&Token::RParen)?;
                Ok(Expr::Cast { expr: Box::new(e), type_name })
            }
            "exists" => {
                self.next();
                self.expect(&Token::LParen)?;
                let q = self.select_stmt()?;
                self.expect(&Token::RParen)?;
                Ok(Expr::Exists { query: Box::new(q), negated: false })
            }
            "not" if self.is_kw_at(1, "exists") => {
                self.next();
                let Expr::Exists { query, .. } = self.word_expr("exists")? else { unreachable!() };
                Ok(Expr::Exists { query, negated: true })
            }
            // typed literal: int4 '42', text 'x', boolean 't' ...
            "int" | "int2" | "int4" | "int8" | "integer" | "smallint" | "bigint" | "text" | "boolean" | "bool"
            | "real" | "float4" | "float8" | "varchar" | "numeric" | "double"
                if matches!(self.peek_at(1), Token::String(_))
                    || (w == "double" && self.is_kw_at(1, "precision") && matches!(self.peek_at(2), Token::String(_))) =>
            {
                let type_name = self.type_name()?;
                let Token::String(s) = self.next() else { unreachable!() };
                Ok(Expr::Cast { expr: Box::new(Expr::Literal(Literal::String(s))), type_name })
            }
            "date" | "time" | "timestamp" | "timestamptz" | "interval" => {
                // typed literal: TIMESTAMP [(p)] [WITH[OUT] TIME ZONE] 'x', INTERVAL 'x' [qualifier]
                let save = self.i;
                if let Ok(type_name) = self.type_name() {
                    if let Token::String(lit) = self.peek().clone() {
                        self.next();
                        let lit = if type_name.name == "interval" { self.apply_interval_qualifier(lit)? } else { lit };
                        return Ok(Expr::Cast { expr: Box::new(Expr::Literal(Literal::String(lit))), type_name });
                    }
                }
                self.i = save;
                self.column_or_func()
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
                Ok(Expr::Func { name: "extract".into(), args: vec![Expr::Literal(Literal::String(field)), e], star: false, distinct: false, filter: None })
            }
            "current_date" | "current_time" | "current_timestamp" | "localtime" | "localtimestamp" => {
                self.next();
                // optional precision: CURRENT_TIMESTAMP(3)
                if w != "current_date" && self.peek() == &Token::LParen {
                    self.next();
                    self.next();
                    self.expect(&Token::RParen)?;
                }
                Ok(Expr::Func { name: w.to_string(), args: vec![], star: false, distinct: false, filter: None })
            }
            "current_user" | "session_user" | "user" | "current_catalog" | "current_schema" => {
                self.next();
                // current_schema / current_catalog may also be written with ()
                if (w == "current_schema" || w == "current_catalog") && self.peek() == &Token::LParen && self.peek_at(1) == &Token::RParen {
                    self.next();
                    self.next();
                }
                Ok(Expr::Func { name: w.to_string(), args: vec![], star: false, distinct: false, filter: None })
            }
            // type_func_name_keyword: usable as function names
            "left" | "right" if self.peek_at(1) == &Token::LParen => self.column_or_func(),
            _ if RESERVED.contains(&w) => Err(self.syntax_error()),
            _ => self.column_or_func(),
        }
    }

    fn column_or_func(&mut self) -> PgResult<Expr> {
        let first = self.label()?;
        if self.peek() == &Token::LParen {
            return self.func_call(first);
        }
        let mut parts = vec![first];
        while self.eat(&Token::Dot) {
            if self.is_op("*") {
                return Err(self.syntax_error());
            }
            parts.push(self.label()?);
        }
        if parts.len() > 1 && self.peek() == &Token::LParen {
            // schema-qualified function: pg_catalog.lower(x)
            let name = parts.pop().unwrap();
            return self.func_call(name);
        }
        Ok(Expr::ColumnRef(parts))
    }

    fn func_call(&mut self, name: String) -> PgResult<Expr> {
        self.expect(&Token::LParen)?;
        if self.eat_op("*") {
            self.expect(&Token::RParen)?;
            let filter = self.opt_filter()?;
            return Ok(Expr::Func { name, args: vec![], star: true, distinct: false, filter });
        }
        let distinct = self.eat_kw("distinct");
        if !distinct {
            self.eat_kw("all");
        }
        let mut args = Vec::new();
        if self.peek() != &Token::RParen {
            args.push(self.expr()?);
            while self.eat(&Token::Comma) {
                args.push(self.expr()?);
            }
        }
        if self.is_kw("order") {
            return Err(PgError::new(code::FEATURE_NOT_SUPPORTED, "ordered aggregates are not implemented yet"));
        }
        self.expect(&Token::RParen)?;
        let filter = self.opt_filter()?;
        if self.is_kw("over") || self.is_kw("within") {
            return Err(PgError::new(code::FEATURE_NOT_SUPPORTED, "window functions are not implemented yet"));
        }
        Ok(Expr::Func { name, args, star: false, distinct, filter })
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
        Ok(Expr::Case { operand, whens, else_expr })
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
        distinct: false,
        targets: vec![],
        from: vec![],
        where_clause: None,
        group_by: vec![],
        having: None,
        order_by: vec![],
        limit: None,
        offset: None,
        set_op: None,
    }
}

/// Append a set operation at the end of the chain so that evaluation is
/// left-associative: ((a op1 b) op2 c).
fn chain_set_op(left: SelectStmt, op: SetOp, all: bool, right: SelectStmt) -> SelectStmt {
    // Wrap: the new node is an empty SELECT whose set_op combines left and right.
    // We represent "left op right" by storing left as-is with set_op pointing to right,
    // but if left already has a chain, nest it to preserve associativity.
    if left.set_op.is_none() && left.order_by.is_empty() && left.limit.is_none() && left.offset.is_none() {
        let mut l = left;
        l.set_op = Some((op, all, Box::new(right)));
        l
    } else {
        // left is itself a set-op result: treat it as a subquery
        let mut wrapper = empty_select();
        wrapper.targets = vec![SelectItem::Star(None)];
        wrapper.from = vec![FromItem::Subquery { query: Box::new(left), alias: "*SELECT*".into(), col_aliases: vec![] }];
        wrapper.set_op = Some((op, all, Box::new(right)));
        wrapper
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
