//! The syntax of SQL/JSON (gram.y, PostgreSQL 19.0): see sqljson.rs.
//!
//! Portions Copyright (c) 1996-2026, PostgreSQL Global Development Group
//! Portions Copyright (c) 1994, Regents of the University of California

use super::{Parser, Token, sys_call};
use crate::analyze::errpos;
use crate::ast::{Expr, FromItem, Literal, Loc, OrderItem, SelectItem, SelectStmt};
use crate::error::{PgError, PgResult, code};
use crate::sqljson::*;

/// Is this the name of one of the functions with a syntax of their own?
pub(super) fn is_function(w: &str) -> bool {
    matches!(
        w,
        "json" | "json_scalar" | "json_serialize" | "json_object" | "json_array" | "json_objectagg" | "json_arrayagg" | "json_exists" | "json_query" | "json_value"
    )
}

impl Parser<'_> {
    /// Is it one of the words `v`, one after the other?
    fn words(&self, v: &[&str]) -> bool {
        v.iter().enumerate().all(|(i, w)| self.is_kw_at(i, w))
    }

    fn eat_words(&mut self, v: &[&str]) -> bool {
        let hit = self.words(v);
        if hit {
            v.iter().for_each(|_| drop(self.next()));
        }
        hit
    }

    /// The functions of func_expr_common_subexpr and json_aggregate_func,
    /// from their name on. None: json_object() in its older form
    pub(super) fn json_function(&mut self, w: &str) -> PgResult<Expr> {
        let at = self.loc();
        self.next();
        self.expect(&Token::LParen)?;
        let e = match w {
            "json" => {
                let value = self.json_value_expr()?;
                JsonExpr::Parse { value, unique: self.json_unique_keys() }
            }
            "json_scalar" => JsonExpr::Scalar(self.expr()?),
            "json_serialize" => JsonExpr::Serialize { value: self.json_value_expr()?, output: self.json_returning()? },
            "json_object" => {
                if self.peek() == &Token::RParen || self.is_kw("returning") {
                    JsonExpr::Object { pairs: vec![], absent: false, unique: false, output: self.json_returning()? }
                } else {
                    // func_arg_list, or json_name_and_value_list
                    let start = self.i;
                    let first = self.func_arg_expr()?;
                    self.json_simple_key(start)?;
                    if matches!(self.peek(), Token::Comma | Token::RParen) {
                        let mut args = vec![first];
                        while self.eat(&Token::Comma) {
                            args.push(self.func_arg_expr()?);
                        }
                        self.expect(&Token::RParen)?;
                        return Ok(sys_call("json_object", args, at));
                    }
                    let mut pairs = vec![self.json_pair(Some(first))?];
                    while self.eat(&Token::Comma) {
                        pairs.push(self.json_pair(None)?);
                    }
                    let absent = self.json_null_clause(false);
                    JsonExpr::Object { pairs, absent, unique: self.json_unique_keys(), output: self.json_returning()? }
                }
            }
            "json_array" => {
                if self.peek() == &Token::RParen || self.is_kw("returning") {
                    JsonExpr::Array { items: vec![], absent: true, output: self.json_returning()? }
                } else if ["select", "values", "with", "table"].iter().any(|k| self.is_kw(k)) {
                    let query = self.select_stmt()?;
                    let format = self.json_format()?;
                    let output = self.json_returning()?;
                    let agg = array_query(&query, format, &output, at);
                    JsonExpr::ArrayQuery { query: Box::new(query), format, absent: true, output, agg }
                } else {
                    let mut items = vec![self.json_value_expr()?];
                    while self.eat(&Token::Comma) {
                        items.push(self.json_value_expr()?);
                    }
                    let absent = self.json_null_clause(true);
                    JsonExpr::Array { items, absent, output: self.json_returning()? }
                }
            }
            "json_objectagg" | "json_arrayagg" => {
                let object = w == "json_objectagg";
                let (args, order_by) = if object {
                    let (key, value) = self.json_pair(None)?;
                    let loc = value.expr.location().map_or(Loc::NONE, |l| Loc(l as i32));
                    (vec![key, Expr::Json(Box::new(JsonExpr::AggValue { value, object }), loc)], vec![])
                } else {
                    let value = self.json_value_expr()?;
                    let loc = value.expr.location().map_or(Loc::NONE, |l| Loc(l as i32));
                    let order: Vec<OrderItem> = if self.eat_words(&["order", "by"]) { self.order_list()? } else { vec![] };
                    (vec![Expr::Json(Box::new(JsonExpr::AggValue { value, object }), loc)], order)
                };
                let absent = self.json_null_clause(!object);
                let unique = object && self.json_unique_keys();
                let output = self.json_returning()?;
                self.expect(&Token::RParen)?;
                let filter = self.opt_filter()?;
                let name = format!("pg_catalog.{}", if object { "json_object_agg" } else { "json_agg" });
                let f = Expr::Func { name, args, star: false, distinct: false, filter, order_by, sql_syntax: false, within: false, loc: at };
                let call = self.func_over(f)?;
                return Ok(Expr::Json(Box::new(JsonExpr::Agg { call, object, absent, unique, output }), at));
            }
            _ => {
                let op = match w {
                    "json_exists" => FuncOp::Exists,
                    "json_query" => FuncOp::Query,
                    _ => FuncOp::Value,
                };
                let item = self.json_value_expr()?;
                self.expect(&Token::Comma)?;
                let path = self.expr()?;
                let passing = self.json_passing()?;
                let output = if op == FuncOp::Exists { None } else { self.json_returning()? };
                let (wrapper, quotes) = if op == FuncOp::Query { (self.json_wrapper()?, self.json_quotes()?) } else { Default::default() };
                let (on_empty, on_error) = if op == FuncOp::Exists { (None, self.json_on_error()?) } else { self.json_behaviors()? };
                JsonExpr::Func(Func { op, item: Some(item), path, passing, output, wrapper, quotes, on_empty, on_error, column: None })
            }
        };
        self.expect(&Token::RParen)?;
        Ok(Expr::Json(Box::new(e), at))
    }

    /// json_predicate_type_constraint json_key_uniqueness_constraint_opt,
    /// after IS [NOT]
    pub(super) fn json_predicate(&mut self, expr: Expr, negated: bool, at: Loc) -> PgResult<Expr> {
        self.expect_kw("json")?;
        let item = if self.eat_kw("object") {
            ItemType::Object
        } else if self.eat_kw("array") {
            ItemType::Array
        } else if self.eat_kw("scalar") {
            ItemType::Scalar
        } else {
            self.eat_kw("value");
            ItemType::Any
        };
        let unique = self.json_unique_keys();
        let e = Expr::Json(Box::new(JsonExpr::Is { expr, item, unique }), at);
        Ok(if negated { Expr::UnaryOp { op: "not".into(), expr: Box::new(e), loc: at } } else { e })
    }

    fn json_value_expr(&mut self) -> PgResult<Value> {
        let expr = self.expr()?;
        Ok(Value { expr, format: self.json_format()? })
    }

    /// json_format_clause_opt
    fn json_format(&mut self) -> PgResult<Format> {
        let loc = self.loc();
        if !self.eat_words(&["format", "json"]) {
            return Ok(Format::default());
        }
        let mut encoding = Encoding::Default;
        if self.eat_kw("encoding") {
            let at = self.loc();
            let name = self.ident()?;
            encoding = match name.to_ascii_lowercase().as_str() {
                "utf8" => Encoding::Utf8,
                "utf16" => Encoding::Utf16,
                "utf32" => Encoding::Utf32,
                _ => return Err(errpos(PgError::new(code::INVALID_PARAMETER_VALUE, format!("unrecognized JSON encoding: {name}")), at.get())),
            };
        }
        Ok(Format { ty: FormatType::Json, encoding, loc })
    }

    /// json_returning_clause_opt
    fn json_returning(&mut self) -> PgResult<Option<Output>> {
        if !self.eat_kw("returning") {
            return Ok(None);
        }
        let at = self.loc();
        if self.eat_kw("setof") {
            self.type_name()?;
            return Err(errpos(PgError::new(code::FEATURE_NOT_SUPPORTED, "returning SETOF types is not supported in SQL/JSON functions"), at.get()));
        }
        let ty = self.type_name()?;
        Ok(Some(Output { ty, format: self.json_format()? }))
    }

    /// json_name_and_value
    fn json_pair(&mut self, key: Option<Expr>) -> PgResult<(Expr, Value)> {
        let key = match key {
            Some(k) => k,
            None => {
                let start = self.i;
                let k = self.expr()?;
                self.json_simple_key(start)?;
                k
            }
        };
        if !self.eat_kw("value") {
            if !matches!(self.peek(), Token::Op(o) if o == ":") {
                return Err(self.syntax_error());
            }
            self.next();
        }
        Ok((key, self.json_value_expr()?))
    }

    /// The key from token `start` on, if VALUE comes now, has to be a c_expr
    fn json_simple_key(&mut self, start: usize) -> PgResult<()> {
        if self.is_kw("value") {
            let end = std::mem::replace(&mut self.i, start);
            let simple = self.primary().is_ok() && self.i == end;
            self.i = end;
            if !simple {
                return Err(self.syntax_error());
            }
        }
        Ok(())
    }

    /// json_..._constructor_null_clause_opt
    fn json_null_clause(&mut self, default: bool) -> bool {
        if self.eat_words(&["null", "on", "null"]) {
            false
        } else if self.eat_words(&["absent", "on", "null"]) {
            true
        } else {
            default
        }
    }

    /// json_key_uniqueness_constraint_opt
    fn json_unique_keys(&mut self) -> bool {
        let with = self.is_kw("with");
        if !(self.words(&["with", "unique"]) || self.words(&["without", "unique"])) {
            return false;
        }
        self.next();
        self.next();
        self.eat_kw("keys");
        with
    }

    /// json_passing_clause_opt
    fn json_passing(&mut self) -> PgResult<Vec<(String, Value)>> {
        let mut v = Vec::new();
        if self.eat_kw("passing") {
            loop {
                let value = self.json_value_expr()?;
                self.expect_kw("as")?;
                v.push((self.label()?, value));
                if !self.eat(&Token::Comma) {
                    break;
                }
            }
        }
        Ok(v)
    }

    /// json_wrapper_behavior
    fn json_wrapper(&mut self) -> PgResult<Wrapper> {
        let without = self.is_kw("without");
        if !without && !self.is_kw("with") {
            return Ok(Wrapper::Unspec);
        }
        self.next();
        let w = if without {
            Wrapper::None
        } else if self.eat_kw("conditional") {
            Wrapper::Conditional
        } else {
            self.eat_kw("unconditional");
            Wrapper::Unconditional
        };
        self.eat_kw("array");
        self.expect_kw("wrapper")?;
        Ok(w)
    }

    /// json_quotes_clause_opt
    fn json_quotes(&mut self) -> PgResult<Quotes> {
        let q = if self.eat_kw("keep") {
            Quotes::Keep
        } else if self.eat_kw("omit") {
            Quotes::Omit
        } else {
            return Ok(Quotes::Unspec);
        };
        self.expect_kw("quotes")?;
        if self.eat_words(&["on", "scalar"]) {
            self.expect_kw("string")?;
        }
        Ok(q)
    }

    /// json_behavior, and where it ends: ON EMPTY (true) or ON ERROR
    fn json_behavior(&mut self) -> PgResult<Option<(Behavior, bool)>> {
        let loc = self.loc();
        let mut expr = None;
        let ty = if self.eat_kw("default") {
            expr = Some(self.expr()?);
            BehaviorType::Default
        } else if self.eat_kw("error") {
            BehaviorType::Error
        } else if self.eat_kw("null") {
            BehaviorType::Null
        } else if self.eat_kw("true") {
            BehaviorType::True
        } else if self.eat_kw("false") {
            BehaviorType::False
        } else if self.eat_kw("unknown") {
            BehaviorType::Unknown
        } else if self.eat_kw("empty") {
            if self.eat_kw("object") {
                BehaviorType::EmptyObject
            } else {
                self.eat_kw("array");
                BehaviorType::EmptyArray
            }
        } else {
            return Ok(None);
        };
        self.expect_kw("on")?;
        let empty = self.is_kw("empty");
        if !empty && !self.is_kw("error") {
            return Err(self.syntax_error());
        }
        self.next();
        Ok(Some((Behavior { ty, expr, loc }, empty)))
    }

    /// json_behavior_clause_opt
    fn json_behaviors(&mut self) -> PgResult<(Option<Behavior>, Option<Behavior>)> {
        match self.json_behavior()? {
            None => Ok((None, None)),
            Some((b, false)) => Ok((None, Some(b))),
            Some((b, true)) => Ok((Some(b), self.json_on_error()?)),
        }
    }

    /// json_on_error_clause_opt
    fn json_on_error(&mut self) -> PgResult<Option<Behavior>> {
        let mark = self.i;
        match self.json_behavior()? {
            None => Ok(None),
            Some((b, false)) => Ok(Some(b)),
            Some(_) => {
                self.i = self.i.max(mark + 1) - 1;
                Err(self.syntax_error())
            }
        }
    }

    /// json_table opt_alias_clause, at JSON_TABLE
    pub(super) fn json_table(&mut self, lateral: bool) -> PgResult<FromItem> {
        let loc = self.loc();
        self.next();
        self.expect(&Token::LParen)?;
        let item = self.json_value_expr()?;
        self.expect(&Token::Comma)?;
        let at = self.loc();
        let path = match self.expr()? {
            Expr::Literal(Literal::String(s), _) => (s, at),
            _ => return Err(errpos(PgError::new(code::FEATURE_NOT_SUPPORTED, "only string constants are supported in JSON_TABLE path specification"), at.get())),
        };
        let path_name = if self.eat_kw("as") { Some(self.ident()?) } else { None };
        let passing = self.json_passing()?;
        let columns = self.json_columns()?;
        let on_error = self.json_on_error()?;
        self.expect(&Token::RParen)?;
        let alias = self.opt_alias()?;
        let col_aliases = if alias.is_some() { self.opt_col_aliases()? } else { vec![] };
        Ok(FromItem::JsonTable(Box::new(JsonTable { item, path, path_name, passing, columns, on_error, lateral, alias, col_aliases, loc })))
    }

    /// COLUMNS '(' json_table_column_definition_list ')'
    fn json_columns(&mut self) -> PgResult<Vec<Column>> {
        self.nested(|p| {
            p.expect_kw("columns")?;
            p.expect(&Token::LParen)?;
            let mut v = vec![p.json_column()?];
            while p.eat(&Token::Comma) {
                v.push(p.json_column()?);
            }
            p.expect(&Token::RParen)?;
            Ok(v)
        })
    }

    /// json_table_column_definition
    fn json_column(&mut self) -> PgResult<Column> {
        let loc = self.loc();
        let mut c = Column {
            kind: ColumnKind::Regular,
            name: String::new(),
            ty: None,
            format: Format::default(),
            path: None,
            path_name: None,
            wrapper: Wrapper::Unspec,
            quotes: Quotes::Unspec,
            on_empty: None,
            on_error: None,
            columns: vec![],
            loc,
        };
        if self.is_kw("nested") && (matches!(self.peek_at(1), Token::String(_)) || (self.is_kw_at(1, "path") && matches!(self.peek_at(2), Token::String(_)))) {
            self.next();
            self.eat_kw("path");
            c.kind = ColumnKind::Nested;
            let at = self.loc();
            c.path = Some((self.sconst()?, at));
            if self.eat_kw("as") {
                let at = self.loc();
                c.path_name = Some((self.ident()?, at));
            }
            c.columns = self.json_columns()?;
            return Ok(c);
        }
        c.name = self.ident()?;
        if self.eat_words(&["for", "ordinality"]) {
            c.kind = ColumnKind::Ordinality;
            return Ok(c);
        }
        c.ty = Some(self.type_name()?);
        if self.eat_kw("exists") {
            c.kind = ColumnKind::Exists;
            c.wrapper = Wrapper::None;
        } else {
            c.format = self.json_format()?;
            if c.format.ty != FormatType::Default {
                c.kind = ColumnKind::Formatted;
            }
        }
        if self.eat_kw("path") {
            let at = self.loc();
            c.path = Some((self.sconst()?, at));
        }
        if c.kind == ColumnKind::Exists {
            c.on_error = self.json_on_error()?;
            return Ok(c);
        }
        c.wrapper = self.json_wrapper()?;
        c.quotes = self.json_quotes()?;
        (c.on_empty, c.on_error) = self.json_behaviors()?;
        Ok(c)
    }
}

/// transformJsonArrayQueryConstructor():
/// (SELECT JSON_ARRAYAGG(a [FORMAT]) FROM (query) q(a))
fn array_query(query: &SelectStmt, format: Format, output: &Option<Output>, loc: Loc) -> Expr {
    let value = Value { expr: Expr::ColumnRef(vec!["q".into(), "a".into()], loc), format };
    let args = vec![Expr::Json(Box::new(JsonExpr::AggValue { value, object: false }), loc)];
    let call = Expr::Func { name: "pg_catalog.json_agg".into(), args, star: false, distinct: false, filter: None, order_by: vec![], sql_syntax: false, within: false, loc };
    let expr = Expr::Json(Box::new(JsonExpr::Agg { call, object: false, absent: true, unique: false, output: output.clone() }), loc);
    let select = SelectStmt {
        targets: vec![SelectItem::Expr { expr, alias: None }],
        from: vec![FromItem::Subquery { query: Box::new(query.clone()), alias: "q".into(), col_aliases: vec!["a".into()], lateral: false }],
        ..Default::default()
    };
    Expr::ScalarSubquery(Box::new(select), loc)
}
