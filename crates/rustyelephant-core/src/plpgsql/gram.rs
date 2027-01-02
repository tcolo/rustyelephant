//! PL/pgSQL's scanner, grammar and namespace: pl_scanner.c, pl_gram.y and
//! the compile-time part of pl_comp.c and pl_funcs.c, as a recursive
//! descent parser over the tokens of the SQL scanner.
//!
//! Portions Copyright (c) 1996-2026, PostgreSQL Global Development Group
//! Portions Copyright (c) 1994, Regents of the University of California

use crate::analyze::errpos;
use crate::ast::{self, FetchDir, SelectItem, Statement};
use crate::catalog::Catalog;
use crate::error::{PgError, PgResult, code};
use crate::pg_err;
use crate::pgcat;
use crate::scan::{Spanned, Token, tokenize};
use crate::types::{DataType, RowDesc};
use std::sync::Arc;

// ----------------------------------------------------------------------
// What a function is compiled to
// ----------------------------------------------------------------------

/// The type of a variable (PLpgSQL_type)
#[derive(Debug, Clone, PartialEq)]
pub enum PlType {
    Scalar(DataType),
    /// refcursor: the name of a cursor
    Cursor,
    Record,
    /// a composite type, or a domain over one, or the rows of a table or
    /// view (0: of the catalog's)
    Rel(u32, RowDesc),
}

#[derive(Debug, Clone)]
pub struct CursorDef {
    pub query: PExpr,
    /// the variables of its arguments
    pub args: Option<Vec<usize>>,
}

/// PLpgSQL_datum: what a name can stand for
#[derive(Debug, Clone)]
pub enum Var {
    Var { name: String, ty: PlType, constant: bool, not_null: bool, default: Option<PExpr>, cursor: Option<Box<CursorDef>> },
    Rec { name: String, ty: PlType, constant: bool, not_null: bool, default: Option<PExpr> },
    /// a list of scalar variables
    Row(Vec<(String, usize)>),
    Field { rec: usize, name: String },
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum NsKind {
    /// the start of a block; is it a loop's?
    Label(bool),
    Var,
    Rec,
}

#[derive(Debug, Clone)]
pub struct NsItem {
    pub kind: NsKind,
    pub name: String,
    pub no: usize,
    pub prev: Option<usize>,
}

/// plpgsql_ns_lookup()
pub fn ns_lookup(ns: &[NsItem], mut cur: Option<usize>, local: bool, n1: &str, n2: Option<&str>, n3: Option<&str>) -> Option<(usize, usize)> {
    while let Some(top) = cur {
        let mut i = top;
        while !matches!(ns[i].kind, NsKind::Label(_)) {
            if ns[i].name == n1 && (n2.is_none() || ns[i].kind != NsKind::Var) {
                return Some((i, 1));
            }
            i = ns[i].prev.expect("a label ends each level");
        }
        if let Some(n2) = n2
            && ns[i].name == n1
        {
            let mut k = top;
            while !matches!(ns[k].kind, NsKind::Label(_)) {
                if ns[k].name == n2 && (n3.is_none() || ns[k].kind != NsKind::Var) {
                    return Some((k, 2));
                }
                k = ns[k].prev.expect("a label ends each level");
            }
        }
        if local {
            return None;
        }
        cur = ns[i].prev;
    }
    None
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Mode {
    /// RAW_PARSE_DEFAULT
    Statement,
    /// RAW_PARSE_PLPGSQL_EXPR
    Expr,
    /// RAW_PARSE_PLPGSQL_ASSIGNn
    Assign,
}

#[derive(Debug, Clone)]
pub enum Parsed {
    /// one expression, without FROM or the like
    Scalar(ast::Expr),
    Sql(Statement),
}

/// PLpgSQL_expr: SQL in the function's text
#[derive(Debug, Clone)]
pub struct PExpr {
    pub mode: Mode,
    /// the text, as error messages show it
    pub text: String,
    /// where locations in `parsed` are in the text (in characters)
    pub shift: isize,
    pub parsed: Parsed,
    /// the innermost name visible
    pub ns: Option<usize>,
    /// its place among the function's cached plans
    pub id: usize,
}

#[derive(Debug, Clone)]
pub struct Block {
    pub label: Option<String>,
    pub init: Vec<usize>,
    pub body: Vec<Stmt>,
    pub exceptions: Option<Exceptions>,
}

#[derive(Debug, Clone)]
pub struct Exceptions {
    pub sqlstate: usize,
    pub sqlerrm: usize,
    /// conditions (SQLSTATEs; None is OTHERS) and statements
    pub list: Vec<(Vec<Option<String>>, Vec<Stmt>)>,
}

/// The variable a statement's result goes to: a record, or a Row
pub type Target = usize;

#[derive(Debug, Clone)]
pub enum LoopVar {
    /// a variable of the loop's own, or a declared one
    To(Target),
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Diag {
    RowCount,
    RoutineOid,
    Context,
    ErrorContext,
    ErrorDetail,
    ErrorHint,
    Sqlstate,
    Column,
    Constraint,
    Datatype,
    Message,
    Table,
    Schema,
}

/// The place an assignment goes to: a variable, and array elements or
/// fields in it
#[derive(Debug, Clone)]
pub enum Step {
    /// all in a row
    Index(Vec<crate::ast::Sub<PExpr>>),
    Field(String),
}

#[derive(Debug, Clone)]
pub struct Stmt {
    pub line: usize,
    pub kind: Kind,
}

#[derive(Debug, Clone)]
pub enum OpenQuery {
    Bound(Option<PExpr>),
    Static(PExpr),
    Dynamic(PExpr, Vec<PExpr>),
}

#[derive(Debug, Clone)]
pub enum Kind {
    Block(Box<Block>),
    Assign { var: usize, path: Vec<Step>, expr: PExpr },
    If { arms: Vec<(PExpr, Vec<Stmt>)>, otherwise: Vec<Stmt> },
    Case { test: Option<(PExpr, usize)>, arms: Vec<(PExpr, Vec<Stmt>)>, otherwise: Option<Vec<Stmt>> },
    Loop { label: Option<String>, body: Vec<Stmt> },
    While { label: Option<String>, cond: PExpr, body: Vec<Stmt> },
    ForInt { label: Option<String>, var: usize, lower: PExpr, upper: PExpr, step: Option<PExpr>, reverse: bool, body: Vec<Stmt> },
    ForQuery { label: Option<String>, target: Target, query: PExpr, body: Vec<Stmt> },
    ForDynamic { label: Option<String>, target: Target, query: PExpr, params: Vec<PExpr>, body: Vec<Stmt> },
    ForCursor { label: Option<String>, target: Target, cursor: usize, args: Option<PExpr>, body: Vec<Stmt> },
    ForEach { label: Option<String>, var: usize, slice: i64, expr: PExpr, body: Vec<Stmt> },
    Exit { is_exit: bool, label: Option<String>, cond: Option<PExpr> },
    Return { expr: Option<PExpr>, var: Option<usize> },
    ReturnNext { expr: Option<PExpr>, var: Option<usize> },
    ReturnQuery { query: Option<PExpr>, dynamic: Option<(PExpr, Vec<PExpr>)> },
    Raise { level: &'static str, condition: Option<String>, message: Option<String>, params: Vec<PExpr>, options: Vec<(&'static str, PExpr)>, bare: bool },
    Assert { cond: PExpr, message: Option<PExpr> },
    Sql { query: PExpr, into: Option<Target>, strict: bool },
    Execute { query: PExpr, into: Option<Target>, strict: bool, params: Vec<PExpr> },
    Perform(PExpr),
    Call(PExpr, bool),
    GetDiag { stacked: bool, items: Vec<(Diag, usize)> },
    Open { cursor: usize, query: OpenQuery },
    Fetch { cursor: usize, dir: FetchDir, count: Option<PExpr>, target: Option<Target>, is_move: bool },
    Close(usize),
    /// COMMIT or ROLLBACK
    Transaction { commit: bool, chain: bool },
}

impl Stmt {
    /// plpgsql_stmt_typename()
    pub fn name(&self) -> &'static str {
        match &self.kind {
            Kind::Block(_) => "statement block",
            Kind::Assign { .. } => "assignment",
            Kind::If { .. } => "IF",
            Kind::Case { .. } => "CASE",
            Kind::Loop { .. } => "LOOP",
            Kind::While { .. } => "WHILE",
            Kind::ForInt { .. } => "FOR with integer loop variable",
            Kind::ForQuery { .. } => "FOR over SELECT rows",
            Kind::ForDynamic { .. } => "FOR over EXECUTE statement",
            Kind::ForCursor { .. } => "FOR over cursor",
            Kind::ForEach { .. } => "FOREACH over array",
            Kind::Exit { is_exit: true, .. } => "EXIT",
            Kind::Exit { .. } => "CONTINUE",
            Kind::Return { .. } => "RETURN",
            Kind::ReturnNext { .. } => "RETURN NEXT",
            Kind::ReturnQuery { .. } => "RETURN QUERY",
            Kind::Raise { .. } => "RAISE",
            Kind::Assert { .. } => "ASSERT",
            Kind::Sql { .. } => "SQL statement",
            Kind::Execute { .. } => "EXECUTE",
            Kind::Perform(_) => "PERFORM",
            Kind::Call(_, true) => "CALL",
            Kind::Call(_, false) => "DO",
            Kind::GetDiag { stacked: true, .. } => "GET STACKED DIAGNOSTICS",
            Kind::GetDiag { .. } => "GET DIAGNOSTICS",
            Kind::Open { .. } => "OPEN",
            Kind::Fetch { is_move: true, .. } => "MOVE",
            Kind::Fetch { .. } => "FETCH",
            Kind::Close(_) => "CLOSE",
            Kind::Transaction { commit: true, .. } => "COMMIT",
            Kind::Transaction { .. } => "ROLLBACK",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Conflict {
    Error,
    Variable,
    Column,
}

/// What the compiler has to know about the function
#[derive(Debug, Clone, Default)]
pub struct Signature {
    pub name: String,
    /// name, mode (as proargmodes) and type of each parameter
    pub params: Vec<(String, char, Option<PlType>)>,
    /// the result, if it is not void
    pub ret: Option<PlType>,
    pub polymorphic_ret: bool,
    pub retset: bool,
    pub procedure: bool,
    /// a trigger function
    pub trigger: bool,
    /// one of event triggers
    pub event: bool,
}

/// PLpgSQL_function
#[derive(Debug)]
pub struct Compiled {
    pub vars: Vec<Var>,
    pub ns: Vec<NsItem>,
    pub body: Block,
    pub line: usize,
    /// the line of each variable's declaration
    pub lines: Vec<usize>,
    /// the variables of the input arguments
    pub args: Vec<usize>,
    /// the variable of the OUT parameter, or the Row of several
    pub out: Option<usize>,
    pub found: usize,
    pub conflict: Conflict,
    /// #print_strict_params
    pub strict_params: Option<bool>,
    /// how many expressions there are
    pub exprs: usize,
}

// ----------------------------------------------------------------------
// The scanner
// ----------------------------------------------------------------------

const RESERVED: &[&str] = &[
    "all", "begin", "by", "case", "declare", "else", "end", "for", "foreach", "from", "if", "in", "into", "loop", "not", "null", "or", "then", "to", "using", "when", "while",
];
const UNRESERVED: &[&str] = &[
    "absolute", "alias", "and", "array", "assert", "backward", "call", "chain", "close", "collate", "column", "column_name", "commit", "constant", "constraint", "constraint_name", "continue", "current", "cursor",
    "datatype", "debug", "default", "detail", "diagnostics", "do", "dump", "elseif", "elsif", "errcode", "error", "exception", "execute", "exit", "fetch", "first", "forward", "get", "hint", "import", "info", "insert",
    "is", "last", "log", "merge", "message", "message_text", "move", "next", "no", "notice", "open", "option", "perform", "pg_context", "pg_datatype_name", "pg_exception_context", "pg_exception_detail",
    "pg_exception_hint", "pg_routine_oid", "print_strict_params", "prior", "query", "raise", "relative", "return", "returned_sqlstate", "reverse", "rollback", "row_count", "rowtype", "schema", "schema_name", "scroll",
    "slice", "sqlstate", "stacked", "strict", "table", "table_name", "type", "use_column", "use_variable", "variable_conflict", "warning",
];

#[derive(Debug, Clone, PartialEq)]
enum Tk {
    Kw(&'static str),
    Word(String),
    CWord(Vec<String>),
    /// a variable, its name as written, and whether it is one plain
    /// unquoted word
    Datum(usize, Vec<String>, bool),
    Str(String),
    Int(String),
    Sym(String),
    Eof,
}

impl Tk {
    fn sym(&self, s: &str) -> bool {
        matches!(self, Tk::Sym(x) if x == s)
    }
    /// tok_is_keyword()
    fn kw(&self, k: &str) -> bool {
        match self {
            Tk::Kw(x) => *x == k,
            Tk::Datum(_, n, true) => n[0] == k,
            _ => false,
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Lookup {
    Normal,
    Declare,
    Expr,
}

pub struct Gram<'a> {
    cat: &'a Catalog,
    src: &'a str,
    toks: Vec<Spanned>,
    lex_err: Option<PgError>,
    /// the next token, and the first and last+1 of the one just read
    i: usize,
    cur: (usize, usize),
    /// at the start of a statement?
    at_start: bool,
    was_start: bool,
    lookup: Lookup,
    vars: Vec<Var>,
    ns: Vec<NsItem>,
    top: Option<usize>,
    exprs: usize,
    /// where each variable is declared, by line; and the declaration at hand
    lines: Vec<(usize, usize)>,
    decl: Option<usize>,
    sig: &'a Signature,
    out: Option<usize>,
    conflict: Conflict,
    strict_params: Option<bool>,
}

fn syntax(m: impl Into<String>) -> PgError {
    PgError::new(code::SYNTAX_ERROR, m)
}

fn mismatch(m: impl Into<String>) -> PgError {
    PgError::new(code::DATATYPE_MISMATCH, m)
}

/// plpgsql_recognize_err_condition() and plpgsql_parse_err_condition():
/// the SQLSTATEs of a condition name
pub fn conditions(name: &str) -> PgResult<Vec<String>> {
    let v: Vec<String> = super::errcodes::CONDITIONS.iter().filter(|c| c.0 == name).map(|c| c.1.to_string()).collect();
    if v.is_empty() {
        return pg_err!(code::UNDEFINED_OBJECT, "unrecognized exception condition \"{name}\"");
    }
    Ok(v)
}

pub fn is_sqlstate(s: &str) -> bool {
    s.len() == 5 && s.bytes().all(|b| b.is_ascii_digit() || b.is_ascii_uppercase())
}

type R<T> = PgResult<T>;

/// plpgsql_compile(): positions in errors are characters of the source
pub fn compile(cat: &Catalog, src: &str, sig: &Signature, conflict: Conflict) -> PgResult<Compiled> {
    let s = tokenize(src);
    let mut g = Gram {
        cat,
        src,
        toks: s.toks,
        lex_err: s.err,
        i: 0,
        cur: (0, 0),
        at_start: false,
        was_start: false,
        lookup: Lookup::Normal,
        vars: vec![],
        ns: vec![],
        top: None,
        exprs: 0,
        lines: vec![],
        decl: None,
        sig,
        out: None,
        conflict,
        strict_params: None,
    };
    let r = g.function();
    r.map_err(|e| {
        // plpgsql_compile_error_callback()
        if e.position.is_some() || e.context.is_some() {
            return e;
        }
        let line = g.line_at(g.cur.0);
        e.with_context(format!("compilation of PL/pgSQL function \"{}\" near line {line}", g.sig.name))
    })
}

impl<'a> Gram<'a> {
    fn chars(&self, byte: usize) -> usize {
        self.src[..byte.min(self.src.len())].chars().count()
    }
    fn byte(&self, tok: usize) -> usize {
        self.toks.get(tok).map_or(self.src.len(), |t| t.pos.min(self.src.len()))
    }
    fn line_at(&self, tok: usize) -> usize {
        self.src[..self.byte(tok)].matches('\n').count() + 1
    }
    fn line(&self) -> usize {
        self.line_at(self.cur.0)
    }
    /// parser_errposition() at a token
    fn at(&self, e: PgError, tok: usize) -> PgError {
        errpos(e, Some(self.chars(self.byte(tok))))
    }
    fn here(&self, e: PgError) -> PgError {
        self.at(e, self.cur.0)
    }
    /// plpgsql_yyerror()
    fn yyerror(&mut self, m: &str) -> PgError {
        if let Some(e) = self.lex_err.take()
            && self.toks[self.cur.0].tok == Token::Eof
        {
            return e;
        }
        let e = match self.toks.get(self.cur.0) {
            Some(t) if t.tok != Token::Eof => syntax(format!("{m} at or near \"{}\"", &self.src[t.pos..self.toks[self.cur.1 - 1].end])),
            _ => syntax(format!("{m} at end of input")),
        };
        self.here(e)
    }

    /// plpgsql_yylex()
    fn lex(&mut self) -> Tk {
        let start = self.i;
        self.was_start = self.at_start;
        let word = |t: &Token| match t {
            Token::Word(w) => Some((w.clone(), false)),
            Token::QuotedIdent(w) => Some((w.clone(), true)),
            Token::Param(n) => Some((format!("${n}"), false)),
            _ => None,
        };
        let get = |i: usize| self.toks.get(i).map_or(&Token::Eof, |t| &t.tok);
        let t = get(start).clone();
        let mut n = 1;
        let tk = if let Some((w, quoted)) = word(&t).filter(|(w, q)| *q || !RESERVED.contains(&w.as_str())) {
            let mut names = vec![w.clone()];
            while names.len() < 3
                && get(start + n) == &Token::Dot
                && let Some((x, _)) = word(get(start + n + 1)).filter(|_| !matches!(get(start + n + 1), Token::Param(_)))
            {
                names.push(x);
                n += 2;
            }
            let is_kw = !quoted && names.len() == 1;
            let assign = matches!(get(start + n), Token::LBracket) || matches!(get(start + n), Token::Op(o) if o == "=" || o == ":=");
            let found = if self.lookup == Lookup::Normal && (names.len() > 1 || !self.at_start || assign) { self.find_datum(&names) } else { None };
            // record.field.more: what is behind the field is left
            let found = found.or_else(|| {
                let d = if self.lookup == Lookup::Normal && names.len() == 3 { self.find_datum(&names[..2]) } else { None };
                d.filter(|d| matches!(self.vars[*d], Var::Field { .. })).inspect(|_| {
                    names.pop();
                    n -= 2;
                })
            });
            match found {
                Some(d) => Tk::Datum(d, names, is_kw),
                None if names.len() > 1 => Tk::CWord(names),
                None => match UNRESERVED.iter().find(|k| is_kw && **k == w) {
                    Some(k) => Tk::Kw(k),
                    None => Tk::Word(w),
                },
            }
        } else {
            match t {
                Token::Word(w) => Tk::Kw(RESERVED.iter().find(|k| **k == w).expect("a reserved word")),
                Token::String(s) => Tk::Str(s),
                Token::Integer(s) => Tk::Int(s),
                Token::Float(s) => Tk::Sym(s),
                Token::BitString(s) => Tk::Sym(s),
                Token::Op(o) => Tk::Sym(o),
                Token::LParen => Tk::Sym("(".into()),
                Token::RParen => Tk::Sym(")".into()),
                Token::Comma => Tk::Sym(",".into()),
                Token::Semicolon => Tk::Sym(";".into()),
                Token::Dot => Tk::Sym(".".into()),
                Token::LBracket => Tk::Sym("[".into()),
                Token::RBracket => Tk::Sym("]".into()),
                Token::Other(c) => Tk::Sym(c.to_string()),
                Token::Eof => Tk::Eof,
                _ => Tk::Sym(String::new()),
            }
        };
        self.cur = (start, start + n);
        if tk != Tk::Eof {
            self.i = start + n;
        }
        self.at_start = tk.sym(";") || matches!(tk, Tk::Kw("begin" | "then" | "else" | "loop"));
        tk
    }
    fn unlex(&mut self) {
        self.i = self.cur.0;
        self.at_start = self.was_start;
    }
    fn peek(&mut self) -> Tk {
        let (cur, was) = (self.cur, self.was_start);
        let t = self.lex();
        self.unlex();
        (self.cur, self.was_start) = (cur, was);
        t
    }
    fn eat_kw(&mut self, k: &str) -> bool {
        let t = self.lex();
        if matches!(&t, Tk::Kw(x) if *x == k) {
            return true;
        }
        self.unlex();
        false
    }
    fn eat(&mut self, s: &str) -> bool {
        if self.lex().sym(s) {
            return true;
        }
        self.unlex();
        false
    }
    fn expect(&mut self, s: &str) -> R<()> {
        if self.lex().sym(s) { Ok(()) } else { Err(self.yyerror("syntax error")) }
    }
    fn expect_kw(&mut self, k: &str) -> R<()> {
        if matches!(self.lex(), Tk::Kw(x) if x == k) { Ok(()) } else { Err(self.yyerror("syntax error")) }
    }

    /// plpgsql_parse_word(), _dblword() and _tripword()
    fn find_datum(&mut self, names: &[String]) -> Option<usize> {
        let (i, used) = ns_lookup(&self.ns, self.top, false, &names[0], names.get(1).map(String::as_str), names.get(2).map(String::as_str))?;
        let item = self.ns[i].clone();
        match item.kind {
            NsKind::Var if used == names.len() => Some(item.no),
            NsKind::Rec if used == names.len() => Some(item.no),
            NsKind::Rec if used + 1 == names.len() => Some(self.field(item.no, &names[used])),
            _ => None,
        }
    }

    /// plpgsql_build_recfield()
    fn field(&mut self, rec: usize, name: &str) -> usize {
        if let Some(i) = self.vars.iter().position(|v| matches!(v, Var::Field { rec: r, name: n } if *r == rec && n == name)) {
            return i;
        }
        self.vars.push(Var::Field { rec, name: name.to_string() });
        self.vars.len() - 1
    }

    fn ns_push(&mut self, label: &str, is_loop: bool) {
        self.ns.push(NsItem { kind: NsKind::Label(is_loop), name: label.to_string(), no: 0, prev: self.top });
        self.top = Some(self.ns.len() - 1);
    }
    fn ns_pop(&mut self) {
        while let Some(i) = self.top {
            self.top = self.ns[i].prev;
            if matches!(self.ns[i].kind, NsKind::Label(_)) {
                break;
            }
        }
    }
    fn ns_add(&mut self, no: usize, name: &str) {
        let kind = if matches!(self.vars[no], Var::Rec { .. }) { NsKind::Rec } else { NsKind::Var };
        self.ns.push(NsItem { kind, name: name.to_string(), no, prev: self.top });
        self.top = Some(self.ns.len() - 1);
    }

    /// plpgsql_build_variable()
    fn variable(&mut self, name: &str, ty: PlType, named: bool) -> usize {
        let v = match ty {
            PlType::Scalar(_) | PlType::Cursor => Var::Var { name: name.into(), ty, constant: false, not_null: false, default: None, cursor: None },
            _ => Var::Rec { name: name.into(), ty, constant: false, not_null: false, default: None },
        };
        self.vars.push(v);
        let no = self.vars.len() - 1;
        let line = self.decl.unwrap_or_else(|| if self.cur.1 == 0 { 0 } else { self.line() });
        self.lines.push((no, line));
        if named {
            self.ns_add(no, name);
        }
        no
    }

    // ------------------------------------------------------------------
    // SQL in the text
    // ------------------------------------------------------------------

    /// check_sql_expr(): parse it. `start`: the token it starts at
    fn expression(&mut self, mode: Mode, text: String, start: usize, shown: Option<(String, usize)>) -> R<PExpr> {
        let base = self.chars(self.byte(start));
        let (prefix, sql) = match mode {
            Mode::Statement => (0, text.clone()),
            _ => (7, format!("SELECT {text}")),
        };
        let stmts = crate::parser::parse_written(&sql).map_err(|mut e| {
            let p = e.position.map_or(0, |p| (p - 1).saturating_sub(prefix));
            e.position = Some(base + p + 1);
            e
        })?;
        let mut it = stmts.into_iter();
        let parsed = match (it.next(), it.next()) {
            (Some(Statement::Select(s)), None) if mode != Mode::Statement => match s.targets.as_slice() {
                [SelectItem::Expr { expr, .. }]
                    if *s == (ast::SelectStmt { targets: s.targets.clone(), ..Default::default() }) && !crate::analyze::contains_agg(expr) && !crate::analyze::contains_window(expr) =>
                {
                    Parsed::Scalar(expr.clone())
                }
                _ => Parsed::Sql(Statement::Select(s)),
            },
            (Some(s), None) => Parsed::Sql(s),
            _ => return Err(self.at(syntax("syntax error"), start)),
        };
        self.exprs += 1;
        let (text, off) = shown.unwrap_or((text, 0));
        Ok(PExpr { mode, text, shift: off as isize - prefix as isize, parsed, ns: self.top, id: self.exprs - 1 })
    }

    /// read_sql_construct(): the tokens up to one of `until`, and that one
    fn read(&mut self, until: &[&str], expected: &str, is_expr: bool) -> R<(usize, String, Tk)> {
        let saved = std::mem::replace(&mut self.lookup, Lookup::Expr);
        let start = self.i;
        let mut depth = 0i32;
        let mut last = None;
        let end = loop {
            let t = self.lex();
            let stop = until.iter().any(|u| if u.as_bytes()[0].is_ascii_alphabetic() { matches!(&t, Tk::Kw(k) if k == u) } else { t.sym(u) });
            // the end of the text ends it too (until2 and until3 are 0 if
            // there is no such token): what follows is then missing
            if (stop || t == Tk::Eof && until.len() < 3 && expected != "]" && self.lex_err.is_none()) && depth == 0 {
                break t;
            }
            if t.sym("(") || t.sym("[") {
                depth += 1;
            } else if t.sym(")") || t.sym("]") {
                depth -= 1;
                if depth < 0 {
                    return Err(self.yyerror("mismatched parentheses"));
                }
            }
            if t == Tk::Eof || t.sym(";") {
                if t == Tk::Eof && let Some(e) = self.lex_err.take() {
                    return Err(e);
                }
                if depth != 0 || expected == "]" {
                    return Err(self.yyerror("mismatched parentheses"));
                }
                let what = if is_expr { "expression" } else { "statement" };
                return Err(self.here(syntax(format!("missing \"{expected}\" at end of SQL {what}"))));
            }
            last = Some(self.cur.1 - 1);
        };
        self.lookup = saved;
        let Some(last) = last else {
            return Err(self.yyerror(if end == Tk::Eof { "syntax error" } else if is_expr { "missing expression" } else { "missing SQL statement" }));
        };
        Ok((start, self.src[self.byte(start)..self.toks[last].end].to_string(), end))
    }
    fn read_expr(&mut self, until: &[&str], expected: &str) -> R<(PExpr, Tk)> {
        let (start, text, end) = self.read(until, expected, true)?;
        Ok((self.expression(Mode::Expr, text, start, None)?, end))
    }
    fn read_stmt(&mut self) -> R<PExpr> {
        let (start, text, _) = self.read(&[";"], ";", false)?;
        self.expression(Mode::Statement, text, start, None)
    }

    // ------------------------------------------------------------------
    // The grammar
    // ------------------------------------------------------------------

    fn function(&mut self) -> R<Compiled> {
        let sig = self.sig;
        self.ns_push(&sig.name, false);
        // do_compile(): the arguments
        let (mut args, mut outs) = (vec![], vec![]);
        for (i, (name, mode, ty)) in sig.params.iter().enumerate() {
            let ty = ty.clone().unwrap_or(PlType::Scalar(DataType::Unknown));
            let no = self.variable(name, ty, false);
            if let Var::Var { name: n, .. } | Var::Rec { name: n, .. } = &mut self.vars[no]
                && n.is_empty()
            {
                *n = format!("${}", i + 1);
            }
            if matches!(mode, 'i' | 'b' | 'v') {
                args.push(no);
            }
            if matches!(mode, 'o' | 'b' | 't') {
                outs.push((name.clone(), no));
            }
            self.ns_add(no, &format!("${}", i + 1));
            if !name.is_empty() {
                if ns_lookup(&self.ns, self.top, true, name, None, None).is_some() {
                    return pg_err!("42P13", "parameter name \"{name}\" used more than once");
                }
                self.ns_add(no, name);
            }
        }
        if let ([(_, one)], false) = (outs.as_slice(), sig.procedure) {
            self.out = Some(*one);
        } else if !outs.is_empty() {
            self.vars.push(Var::Row(outs));
            self.out = Some(self.vars.len() - 1);
        }
        if sig.polymorphic_ret && let Some(t) = &sig.ret {
            self.variable("$0", t.clone(), true);
        }
        if sig.event {
            if !sig.params.is_empty() {
                return Err(PgError::new("42P13", "event trigger functions cannot have declared arguments"));
            }
            self.variable("tg_event", PlType::Scalar(DataType::Text), true);
            self.variable("tg_tag", PlType::Scalar(DataType::Text), true);
        }
        if sig.trigger {
            if !sig.params.is_empty() {
                return Err(PgError::new("42P13", "trigger functions cannot have declared arguments").with_hint("The arguments of the trigger can be accessed through TG_NARGS and TG_ARGV instead."));
            }
            for n in ["new", "old"] {
                self.variable(n, PlType::Record, true);
            }
            for (n, t) in [
                ("tg_name", DataType::Name),
                ("tg_when", DataType::Text),
                ("tg_level", DataType::Text),
                ("tg_op", DataType::Text),
                ("tg_relid", DataType::Oid),
                ("tg_relname", DataType::Name),
                ("tg_table_name", DataType::Name),
                ("tg_table_schema", DataType::Name),
                ("tg_nargs", DataType::Int4),
                ("tg_argv", DataType::Array(Box::new(DataType::Text))),
            ] {
                self.variable(n, PlType::Scalar(t), true);
            }
        }
        let found = self.variable("found", PlType::Scalar(DataType::Bool), true);
        // comp_options
        while self.eat("#") {
            let o = self.lex();
            let v = self.lex();
            let word = |t: &Tk| match t {
                Tk::Kw(k) => k.to_string(),
                Tk::Word(w) => w.clone(),
                _ => String::new(),
            };
            match (word(&o).as_str(), word(&v).as_str()) {
                ("option", "dump") => {}
                ("print_strict_params", "on") => self.strict_params = Some(true),
                ("print_strict_params", "off") => self.strict_params = Some(false),
                ("print_strict_params", w) if !w.is_empty() => return pg_err!(code::INTERNAL_ERROR, "unrecognized print_strict_params option {w}"),
                ("variable_conflict", "error") => self.conflict = Conflict::Error,
                ("variable_conflict", "use_variable") => self.conflict = Conflict::Variable,
                ("variable_conflict", "use_column") => self.conflict = Conflict::Column,
                _ => return Err(self.yyerror("syntax error")),
            }
        }
        let (label, _) = self.opt_block_label(false)?;
        let (body, line) = self.block(label)?;
        self.eat(";");
        if self.lex() != Tk::Eof {
            return Err(self.yyerror("syntax error"));
        }
        if let Some(e) = self.lex_err.take() {
            return Err(e);
        }
        let mut lines = vec![0; self.vars.len()];
        for (no, line) in &self.lines {
            lines[*no] = *line;
        }
        Ok(Compiled {
            lines,
            vars: std::mem::take(&mut self.vars),
            ns: std::mem::take(&mut self.ns),
            body,
            line,
            args,
            out: self.out,
            found,
            conflict: self.conflict,
            strict_params: self.strict_params,
            exprs: self.exprs,
        })
    }

    /// opt_block_label and opt_loop_label: they start a namespace level
    fn opt_block_label(&mut self, in_body: bool) -> R<(Option<String>, usize)> {
        let start = self.i;
        if !self.eat("<<") {
            if !in_body {
                self.ns_push("", false);
            }
            return Ok((None, start));
        }
        let l = self.any_identifier()?;
        self.expect(">>")?;
        if !in_body {
            self.ns_push(&l, false);
        }
        Ok((Some(l), start))
    }

    fn any_identifier(&mut self) -> R<String> {
        let saved = std::mem::replace(&mut self.lookup, Lookup::Declare);
        let t = self.lex();
        self.lookup = saved;
        match t {
            Tk::Word(w) => Ok(w),
            Tk::Kw(k) if UNRESERVED.contains(&k) => Ok(k.to_string()),
            _ => Err(self.yyerror("syntax error")),
        }
    }

    /// pl_block, after its label; its namespace level is open
    fn block(&mut self, label: Option<String>) -> R<(Block, usize)> {
        let mut init = vec![];
        if self.eat_kw("declare") {
            let first = self.vars.len();
            self.lookup = Lookup::Declare;
            loop {
                if self.eat_kw("declare") {
                    continue;
                }
                if self.peek().sym("<<") {
                    self.lex();
                    return Err(self.here(syntax("block label must be placed before DECLARE, not after")));
                }
                if matches!(self.peek(), Tk::Kw("begin")) {
                    break;
                }
                self.declaration()?;
            }
            self.lookup = Lookup::Normal;
            // plpgsql_add_initdatums()
            init = (first..self.vars.len()).filter(|&i| matches!(self.vars[i], Var::Var { .. } | Var::Rec { .. })).collect();
        }
        self.expect_kw("begin")?;
        let line = self.line();
        let body = self.statements()?;
        let exceptions = if self.eat_kw("exception") { Some(self.exceptions()?) } else { None };
        self.expect_kw("end")?;
        self.end_label(&label)?;
        self.ns_pop();
        Ok((Block { label, init, body, exceptions }, line))
    }

    /// opt_label at an END, and check_labels()
    fn end_label(&mut self, start: &Option<String>) -> R<()> {
        if self.peek().sym(";") || self.peek() == Tk::Eof {
            return Ok(());
        }
        let l = self.any_identifier()?;
        match start {
            None => Err(self.here(syntax(format!("end label \"{l}\" specified for unlabeled block")))),
            Some(s) if *s != l => Err(self.here(syntax(format!("end label \"{l}\" differs from block's label \"{s}\"")))),
            _ => Ok(()),
        }
    }

    fn exceptions(&mut self) -> R<Exceptions> {
        let text = || PlType::Scalar(DataType::Text);
        let sqlstate = self.variable("sqlstate", text(), true);
        let sqlerrm = self.variable("sqlerrm", text(), true);
        for i in [sqlstate, sqlerrm] {
            if let Var::Var { constant, .. } = &mut self.vars[i] {
                *constant = true;
            }
        }
        let mut list = vec![];
        self.expect_kw("when")?;
        loop {
            let mut conds = vec![];
            loop {
                let name = self.any_identifier()?;
                if name == "sqlstate" {
                    let Tk::Str(s) = self.lex() else { return Err(self.yyerror("syntax error")) };
                    if !is_sqlstate(&s) {
                        return Err(self.yyerror("invalid SQLSTATE code"));
                    }
                    conds.push(Some(s));
                } else if name == "others" {
                    conds.push(None);
                } else {
                    conds.extend(conditions(&name)?.into_iter().map(Some));
                }
                if !self.eat_kw("or") {
                    break;
                }
            }
            self.expect_kw("then")?;
            let body = self.statements()?;
            list.push((conds, body));
            if !self.eat_kw("when") {
                break;
            }
        }
        Ok(Exceptions { sqlstate, sqlerrm, list })
    }

    /// decl_varname
    fn decl_name(&mut self) -> R<String> {
        let name = match self.lex() {
            Tk::Word(w) => w,
            Tk::Kw(k) if UNRESERVED.contains(&k) => k.to_string(),
            _ => return Err(self.yyerror("syntax error")),
        };
        if ns_lookup(&self.ns, self.top, true, &name, None, None).is_some() {
            return Err(self.yyerror("duplicate declaration"));
        }
        Ok(name)
    }

    fn declaration(&mut self) -> R<()> {
        let name = self.decl_name()?;
        self.decl = Some(self.line());
        let r = self.declared(name);
        self.decl = None;
        r
    }

    /// a declaration after its name
    fn declared(&mut self, name: String) -> R<()> {
        if self.eat_kw("alias") {
            self.expect_kw("for")?;
            let names = match self.lex() {
                Tk::Word(w) => vec![w],
                Tk::CWord(w) => w,
                Tk::Kw(k) if UNRESERVED.contains(&k) => vec![k.to_string()],
                _ => return Err(self.yyerror("syntax error")),
            };
            let get = |i: usize| names.get(i).map(String::as_str);
            let Some((i, _)) = ns_lookup(&self.ns, self.top, false, &names[0], get(1), get(2)) else {
                return Err(self.here(PgError::new(code::UNDEFINED_OBJECT, format!("variable \"{}\" does not exist", names.join(".")))));
            };
            let (no, at) = (self.ns[i].no, self.cur);
            self.ns_add(no, &name);
            self.cur = at;
            return self.expect(";");
        }
        // [NO] SCROLL CURSOR
        let mark = (self.i, self.cur);
        let scroll = if self.eat_kw("no") { self.eat_kw("scroll") } else { self.eat_kw("scroll") };
        if self.eat_kw("cursor") {
            self.ns_push(&name, false);
            let mut args = None;
            if self.eat("(") {
                let mut list = vec![];
                loop {
                    let n = self.decl_name()?;
                    let ty = self.datatype()?;
                    list.push(self.variable(&n, ty, true));
                    if !self.eat(",") {
                        break;
                    }
                }
                self.expect(")")?;
                args = Some(list);
            }
            if !self.eat_kw("is") {
                self.expect_kw("for")?;
            }
            let query = self.read_stmt()?;
            self.ns_pop();
            let no = self.variable(&name, PlType::Cursor, true);
            if let Var::Var { cursor, .. } = &mut self.vars[no] {
                *cursor = Some(Box::new(CursorDef { query, args }));
            }
            return Ok(());
        }
        let _ = scroll;
        (self.i, self.cur) = mark;
        let constant_ = self.eat_kw("constant");
        let ty = self.datatype()?;
        if self.eat_kw("collate") {
            self.any_identifier()?;
        }
        let mut nn_at = None;
        if self.eat_kw("not") {
            nn_at = Some(self.cur.0);
            self.expect_kw("null")?;
        }
        let default_ = if self.eat(";") {
            None
        } else if self.eat("=") || self.eat(":=") || self.eat_kw("default") {
            Some(self.read_expr(&[";"], ";")?.0)
        } else {
            self.lex();
            return Err(self.yyerror("syntax error"));
        };
        let none = default_.is_none();
        let no = self.variable(&name, ty, true);
        if let Var::Var { constant, not_null, default, .. } | Var::Rec { constant, not_null, default, .. } = &mut self.vars[no] {
            *constant = constant_;
            *not_null = nn_at.is_some();
            *default = default_;
        }
        if let (Some(t), true) = (nn_at, none) {
            return Err(self.at(PgError::new(code::NULL_VALUE_NOT_ALLOWED, format!("variable \"{name}\" must have a default value, since it's declared NOT NULL")), t));
        }
        Ok(())
    }

    /// read_datatype()
    fn datatype(&mut self) -> R<PlType> {
        let start = self.i;
        let names = match self.lex() {
            Tk::Word(w) => vec![w],
            Tk::CWord(w) => w,
            Tk::Kw(k) if UNRESERVED.contains(&k) => vec![k.to_string()],
            _ => vec![],
        };
        if !names.is_empty() && self.eat("%") {
            let t = self.lex();
            let ty = if t.kw("type") {
                Some(self.type_of(&names)?)
            } else if t.kw("rowtype") {
                Some(self.rowtype(&names)?)
            } else {
                None
            };
            if let Some(mut ty) = ty {
                let mut array = self.eat_kw("array");
                while self.eat("[") {
                    array = true;
                    if matches!(self.peek(), Tk::Int(_)) {
                        self.lex();
                    }
                    if !self.lex().sym("]") {
                        return Err(self.yyerror("syntax error, expected \"]\""));
                    }
                }
                if array {
                    ty = match ty {
                        PlType::Scalar(t @ DataType::Array(_)) => PlType::Scalar(t),
                        PlType::Rel(o, _) if o != 0 => PlType::Scalar(DataType::Array(Box::new(DataType::from_oid(o).unwrap_or(DataType::Composite(o))))),
                        PlType::Scalar(t) => PlType::Scalar(DataType::Array(Box::new(t))),
                        _ => return pg_err!(code::FEATURE_NOT_SUPPORTED, "arrays of row types are not implemented yet"),
                    };
                }
                return Ok(ty);
            }
        }
        self.i = start;
        let (mut depth, mut last) = (0, None);
        loop {
            let t = self.lex();
            if t.sym(";") {
                break;
            }
            if t == Tk::Eof {
                return Err(self.yyerror(if depth != 0 { "mismatched parentheses" } else { "incomplete data type declaration" }));
            }
            if matches!(t, Tk::Kw("collate" | "not" | "default")) || t.sym("=") || t.sym(":=") || ((t.sym(",") || t.sym(")")) && depth == 0) {
                break;
            }
            if t.sym("(") {
                depth += 1;
            } else if t.sym(")") {
                depth -= 1;
            }
            last = Some(self.cur.1 - 1);
        }
        let Some(last) = last else { return Err(self.yyerror("missing data type declaration")) };
        self.unlex();
        let text = self.src[self.byte(start)..self.toks[last].end].to_string();
        self.named_type(&text).map_err(|mut e| {
            let p = e.position.take().unwrap_or(1);
            errpos(e, Some(self.chars(self.byte(start)) + p - 1))
        })
    }

    /// parse_datatype()
    fn named_type(&self, text: &str) -> R<PlType> {
        let bare = text.trim().trim_matches('"').to_lowercase();
        match bare.as_str() {
            "record" => return Ok(PlType::Record),
            "refcursor" => return Ok(PlType::Cursor),
            _ => {}
        }
        let mut list = crate::parser::split_type_list(text)?;
        let [t] = list.as_mut_slice() else { return Err(syntax("syntax error")) };
        let written = t.clone();
        crate::resolve::type_name(self.cat, &crate::names::path(), t);
        match t.resolve() {
            Ok(ty) if matches!(crate::pgtype::base_type(&ty), DataType::Composite(_)) => Ok(PlType::Rel(ty.oid(), crate::pgtype::row_desc(crate::pgtype::base_oid(ty.oid())).unwrap_or_default())),
            Ok(ty) => Ok(PlType::Scalar(ty)),
            Err(e) => match self.rowtype(std::slice::from_ref(&written.name)) {
                Ok(r) => Ok(r),
                Err(_) if pgcat::type_named(&t.name).is_some_and(|p| p.typtype == 'p') => pg_err!(code::FEATURE_NOT_SUPPORTED, "variable has pseudo-type {}", t.name),
                Err(_) => Err(errpos(e, t.loc.get())),
            },
        }
    }

    /// plpgsql_parse_wordrowtype() and _cwordrowtype()
    fn rowtype(&self, names: &[String]) -> R<PlType> {
        let shown = names.join(".");
        let missing = || pg_err!(code::UNDEFINED_TABLE, "relation \"{shown}\" does not exist");
        let name = match names {
            [n] => n.clone(),
            [s, n] => crate::names::qualified(s, n),
            _ => return pg_err!(code::FEATURE_NOT_SUPPORTED, "cross-database references are not implemented: \"{shown}\""),
        };
        let key = crate::names::find(self.cat, &crate::names::path(), &name);
        if let Some(d) = crate::syscat::lookup(&key) {
            return Ok(PlType::Rel(0, Arc::new(crate::syscat::columns(d).to_vec())));
        }
        if let Some(s) = crate::names::missing_schema(self.cat, &key) {
            return Err(crate::names::no_schema(s));
        }
        let rel = key.as_str();
        let oid = match (self.cat.tables.get(rel), self.cat.views.get(rel)) {
            (Some(t), _) => t.oid,
            (_, Some(v)) => v.oid,
            _ => match crate::pgtype::current().named(rel).and_then(|o| Some((o, crate::pgtype::row_desc(o)?))) {
                Some((o, d)) => return Ok(PlType::Rel(o, d)),
                None => return missing(),
            },
        };
        let typ = crate::pgtype::row_type(oid);
        Ok(PlType::Rel(typ, crate::pgtype::row_desc(typ).unwrap_or_default()))
    }

    /// plpgsql_parse_wordtype() and _cwordtype()
    fn type_of(&mut self, names: &[String]) -> R<PlType> {
        let get = |i: usize| names.get(i).map(String::as_str);
        if let Some((i, used)) = ns_lookup(&self.ns, self.top, false, &names[0], get(1), get(2)) {
            let item = &self.ns[i];
            match &self.vars[item.no] {
                Var::Var { ty, .. } | Var::Rec { ty, .. } if used == names.len() => return Ok(ty.clone()),
                Var::Rec { ty: PlType::Rel(_, desc), .. } if used + 1 == names.len() => {
                    if let Some(c) = desc.iter().find(|c| c.0 == names[used]) {
                        return Ok(PlType::Scalar(c.1.clone()));
                    }
                }
                _ => {}
            }
        }
        match names {
            [v] => pg_err!(code::UNDEFINED_OBJECT, "variable \"{v}\" does not exist"),
            [rel @ .., col] => {
                let PlType::Rel(_, desc) = self.rowtype(rel)? else { unreachable!() };
                match desc.iter().find(|c| c.0 == *col) {
                    Some(c) => Ok(PlType::Scalar(c.1.clone())),
                    None => pg_err!(code::UNDEFINED_COLUMN, "column \"{col}\" of relation \"{}\" does not exist", rel.last().map_or("", String::as_str)),
                }
            }
            [] => unreachable!(),
        }
    }

    /// proc_sect: up to a word that ends it
    fn statements(&mut self) -> R<Vec<Stmt>> {
        crate::stack::check_stack_depth()?;
        let mut out = vec![];
        loop {
            // what can follow a statement list
            if matches!(self.peek(), Tk::Kw("end" | "exception" | "else" | "elsif" | "elseif" | "when") | Tk::Eof) {
                return Ok(out);
            }
            if let Some(s) = self.statement()? {
                out.push(s);
            }
        }
    }

    fn word_error(&self, names: &[String]) -> PgError {
        self.here(syntax(format!("\"{}\" is not a known variable", names.join("."))))
    }

    /// current_token_is_not_variable()
    fn not_variable(&mut self, t: &Tk) -> PgError {
        match t {
            Tk::Word(w) => self.word_error(std::slice::from_ref(w)),
            Tk::CWord(w) => self.word_error(w),
            _ => self.yyerror("syntax error"),
        }
    }

    fn check_assignable(&self, no: usize, tok: usize) -> R<()> {
        match &self.vars[no] {
            Var::Var { name, constant: true, .. } | Var::Rec { name, constant: true, .. } => Err(self.at(PgError::new("22005", format!("variable \"{name}\" is declared CONSTANT")), tok)),
            Var::Field { rec, .. } => self.check_assignable(*rec, tok),
            _ => Ok(()),
        }
    }
    fn is_row(&self, no: usize) -> bool {
        matches!(self.vars[no], Var::Rec { .. } | Var::Row(_))
    }

    /// read_into_scalar_list(): the first variable has been read
    fn scalar_list(&mut self, name: &[String], no: usize) -> R<usize> {
        self.check_assignable(no, self.cur.0)?;
        let mut list = vec![(name.join("."), no)];
        while self.eat(",") {
            if list.len() >= 1024 {
                return Err(self.here(PgError::new(code::PROGRAM_LIMIT_EXCEEDED, "too many INTO variables specified")));
            }
            match self.lex() {
                Tk::Datum(d, n, _) => {
                    self.check_assignable(d, self.cur.0)?;
                    if self.is_row(d) {
                        return Err(self.here(syntax(format!("\"{}\" is not a scalar variable", n.join(".")))));
                    }
                    list.push((n.join("."), d));
                }
                t => return Err(self.not_variable(&t)),
            }
        }
        self.vars.push(Var::Row(list));
        Ok(self.vars.len() - 1)
    }

    /// read_into_target()
    fn into_target(&mut self, strict: Option<&mut bool>) -> R<usize> {
        let mut t = self.lex();
        if let Some(s) = strict
            && t.kw("strict")
        {
            *s = true;
            t = self.lex();
        }
        match t {
            Tk::Datum(d, ..) if self.is_row(d) => {
                self.check_assignable(d, self.cur.0)?;
                if self.eat(",") {
                    return Err(self.here(syntax("record variable cannot be part of multiple-item INTO list")));
                }
                Ok(d)
            }
            Tk::Datum(d, n, _) => self.scalar_list(&n, d),
            t => Err(self.not_variable(&t)),
        }
    }

    fn statement(&mut self) -> R<Option<Stmt>> {
        let first = self.i;
        let mut t = self.lex();
        let line = self.line();
        // a label: of a block or a loop
        let mut label = None;
        if t.sym("<<") {
            self.unlex();
            label = self.opt_block_label(true)?.0;
            t = self.lex();
            if !matches!(t, Tk::Kw("declare" | "begin" | "loop" | "while" | "for" | "foreach")) {
                return Err(self.yyerror("syntax error"));
            }
        }
        let start = self.cur.0;
        let line = if label.is_some() { self.line() } else { line };
        let some = |kind: Kind| -> R<Option<Stmt>> { Ok(Some(Stmt { line, kind })) };
        match t {
            Tk::Kw("declare" | "begin") => {
                self.unlex();
                self.ns_push(label.as_deref().unwrap_or(""), false);
                let (b, line) = self.block(label)?;
                self.expect(";")?;
                Ok(Some(Stmt { line, kind: Kind::Block(Box::new(b)) }))
            }
            Tk::Kw("if") => {
                let mut arms = vec![];
                loop {
                    let cond = self.read_expr(&["then"], "THEN")?.0;
                    arms.push((cond, self.statements()?));
                    if !(self.eat_kw("elsif") || self.eat_kw("elseif")) {
                        break;
                    }
                }
                let otherwise = if self.eat_kw("else") { self.statements()? } else { vec![] };
                self.expect_kw("end")?;
                self.expect_kw("if")?;
                self.expect(";")?;
                some(Kind::If { arms, otherwise })
            }
            Tk::Kw("case") => self.case(line).map(Some),
            Tk::Kw("loop") => {
                self.ns_push(label.as_deref().unwrap_or(""), true);
                let body = self.loop_body(&label)?;
                some(Kind::Loop { label, body })
            }
            Tk::Kw("while") => {
                self.ns_push(label.as_deref().unwrap_or(""), true);
                let cond = self.read_expr(&["loop"], "LOOP")?.0;
                let body = self.loop_body(&label)?;
                some(Kind::While { label, cond, body })
            }
            Tk::Kw("for") => {
                self.ns_push(label.as_deref().unwrap_or(""), true);
                let k = self.for_loop(label)?;
                some(k)
            }
            Tk::Kw("foreach") => {
                self.ns_push(label.as_deref().unwrap_or(""), true);
                let at = self.i;
                let (_, scalar, row) = self.for_variable()?;
                let slice = if self.eat_kw("slice") {
                    let Tk::Int(n) = self.lex() else { return Err(self.yyerror("syntax error")) };
                    n.parse().unwrap_or(0)
                } else {
                    0
                };
                self.expect_kw("in")?;
                self.expect_kw("array")?;
                let expr = self.read_expr(&["loop"], "LOOP")?.0;
                let Some(var) = row.or(scalar) else {
                    return Err(self.at(syntax("loop variable of FOREACH must be a known variable or list of variables"), at));
                };
                self.check_assignable(var, at)?;
                let body = self.loop_body(&label)?;
                some(Kind::ForEach { label, var, slice, expr, body })
            }
            Tk::Kw(w @ ("exit" | "continue")) => {
                let is_exit = w == "exit";
                let mut lab = None;
                let next = self.peek();
                if !next.sym(";") && !matches!(next, Tk::Kw("when")) {
                    let l = self.any_identifier()?;
                    let mut i = self.top;
                    // plpgsql_ns_lookup_label()
                    let found = loop {
                        match i {
                            None => break None,
                            Some(k) => match self.ns[k].kind {
                                NsKind::Label(is_loop) if self.ns[k].name == l => break Some(is_loop),
                                _ => i = self.ns[k].prev,
                            },
                        }
                    };
                    match found {
                        None => return Err(self.here(syntax(format!("there is no label \"{l}\" attached to any block or loop enclosing this statement")))),
                        Some(false) if !is_exit => return Err(self.here(syntax(format!("block label \"{l}\" cannot be used in CONTINUE")))),
                        _ => {}
                    }
                    lab = Some(l);
                }
                let cond = if self.eat(";") {
                    None
                } else {
                    self.expect_kw("when")?;
                    Some(self.read_expr(&[";"], ";")?.0)
                };
                if lab.is_none() {
                    let mut i = self.top;
                    while i.is_some_and(|k| self.ns[k].kind != NsKind::Label(true)) {
                        i = self.ns[i.expect("checked")].prev;
                    }
                    if i.is_none() {
                        return Err(self.at(syntax(if is_exit { "EXIT cannot be used outside a loop, unless it has a label" } else { "CONTINUE cannot be used outside a loop" }), start));
                    }
                }
                some(Kind::Exit { is_exit, label: lab, cond })
            }
            Tk::Kw("return") => {
                let k = self.return_stmt(start)?;
                some(k)
            }
            Tk::Kw("raise") => {
                let k = self.raise()?;
                some(k)
            }
            Tk::Kw("assert") => {
                let (cond, end) = self.read_expr(&[",", ";"], ", or ;")?;
                let message = if end.sym(",") { Some(self.read_expr(&[";"], ";")?.0) } else { None };
                some(Kind::Assert { cond, message })
            }
            Tk::Kw("execute") => {
                let (query, mut end) = self.read_expr(&["into", "using", ";"], "INTO or USING or ;")?;
                let (mut into, mut strict, mut params) = (None, false, vec![]);
                loop {
                    if matches!(end, Tk::Kw("into")) {
                        if into.is_some() {
                            return Err(self.yyerror("syntax error"));
                        }
                        into = Some(self.into_target(Some(&mut strict))?);
                        end = self.lex();
                    } else if matches!(end, Tk::Kw("using")) {
                        if !params.is_empty() {
                            return Err(self.yyerror("syntax error"));
                        }
                        loop {
                            let (e, t) = self.read_expr(&[",", ";", "into"], ", or ; or INTO")?;
                            params.push(e);
                            end = t;
                            if !end.sym(",") {
                                break;
                            }
                        }
                    } else if end.sym(";") {
                        break;
                    } else {
                        return Err(self.yyerror("syntax error"));
                    }
                }
                some(Kind::Execute { query, into, strict, params })
            }
            Tk::Kw("perform") => {
                // read "SELECT" for PERFORM
                let (_, text, _) = self.read(&[";"], ";", false)?;
                let text_start = self.byte(start) + "perform".len();
                let between = &self.src[text_start..self.src[text_start..].find(&text).map_or(text_start, |p| p + text_start)];
                let sql = format!("SELECT{between}{text}");
                // positions are those in the function, one less for the
                // shorter word
                let base = self.chars(self.byte(start)) + 1;
                let stmts = crate::parser::parse_written(&sql).map_err(|mut e| {
                    e.position = Some(base + e.position.unwrap_or(1));
                    e
                })?;
                let Some(s) = stmts.into_iter().next() else { return Err(self.yyerror("syntax error")) };
                self.exprs += 1;
                some(Kind::Perform(PExpr { mode: Mode::Statement, text: sql, shift: 0, parsed: Parsed::Sql(s), ns: self.top, id: self.exprs - 1 }))
            }
            Tk::Kw(w @ ("call" | "do")) => {
                self.unlex();
                let e = self.read_stmt()?;
                if let Parsed::Sql(Statement::Call(c)) = &e.parsed
                    && let crate::ast::Expr::Func { args, .. } = &**c
                {
                    // fields that take the values of output parameters
                    for a in args {
                        let a = if let crate::ast::Expr::NamedArg { arg, .. } = a { arg } else { a };
                        if let crate::ast::Expr::ColumnRef(parts, _) = a {
                            self.find_datum(parts);
                        }
                    }
                }
                some(Kind::Call(e, w == "call"))
            }
            Tk::Kw("get") => {
                let k = self.get_diagnostics(start)?;
                some(k)
            }
            Tk::Kw("open") => {
                let k = self.open()?;
                some(k)
            }
            Tk::Kw(w @ ("fetch" | "move")) => {
                let k = self.fetch(start, w == "move")?;
                some(k)
            }
            Tk::Kw("close") => {
                let c = self.cursor_variable()?;
                self.expect(";")?;
                some(Kind::Close(c))
            }
            Tk::Kw("null") => {
                self.expect(";")?;
                Ok(None)
            }
            Tk::Kw(w @ ("commit" | "rollback")) => {
                let mut chain = false;
                if self.eat_kw("and") {
                    chain = !self.eat_kw("no");
                    self.expect_kw("chain")?;
                }
                self.expect(";")?;
                some(Kind::Transaction { commit: w == "commit", chain })
            }
            Tk::Datum(d, ..) => {
                self.check_assignable(d, start)?;
                let k = self.assignment(d, start)?;
                some(k)
            }
            Tk::Kw("import" | "insert" | "merge") => {
                let k = self.execsql(first, &t)?;
                some(k)
            }
            Tk::Word(_) | Tk::CWord(_) => {
                let next = self.peek();
                if ["=", ":=", "[", "."].iter().any(|s| next.sym(s)) {
                    return Err(self.not_variable(&t));
                }
                let k = self.execsql(first, &t)?;
                some(k)
            }
            _ => Err(self.yyerror("syntax error")),
        }
    }

    /// stmt_assign: var[index].field := expression
    fn assignment(&mut self, var: usize, start: usize) -> R<Kind> {
        let mut path = vec![];
        loop {
            if self.eat("[") {
                // [e], [l:u], [l:], [:u] or [:]
                let mut sub = crate::ast::Sub { slice: self.eat(":"), lower: None, upper: None };
                if !sub.slice {
                    let (e, end) = self.read_expr(&["]", ":"], "]")?;
                    sub.slice = end.sym(":");
                    if sub.slice { sub.lower = Some(e) } else { sub.upper = Some(e) }
                }
                if sub.slice && !self.eat("]") {
                    sub.upper = Some(self.read_expr(&["]"], "]")?.0);
                }
                match path.last_mut() {
                    Some(Step::Index(s)) => s.push(sub),
                    _ => path.push(Step::Index(vec![sub])),
                }
            } else if self.eat(".") {
                path.push(Step::Field(self.any_identifier()?));
            } else if self.eat(":=") || self.eat("=") {
                break;
            } else {
                self.lex();
                return Err(self.yyerror("syntax error"));
            }
        }
        let (from, text, _) = self.read(&[";"], ";", false)?;
        let whole = self.src[self.byte(start)..self.byte(from) + text.len()].to_string();
        let off = self.chars(self.byte(from)) - self.chars(self.byte(start));
        let expr = self.expression(Mode::Assign, text, from, Some((whole, off)))?;
        Ok(Kind::Assign { var, path, expr })
    }

    fn case(&mut self, line: usize) -> R<Stmt> {
        let test = if self.eat_kw("when") {
            self.unlex();
            None
        } else {
            let e = self.read_expr(&["when"], "WHEN")?.0;
            self.unlex();
            Some(e)
        };
        let var = test.is_some().then(|| {
            let n = format!("__Case__Variable_{}__", self.vars.len());
            self.variable(&n, PlType::Scalar(DataType::Int4), true)
        });
        let mut arms = vec![];
        self.expect_kw("when")?;
        loop {
            let cond = match var {
                None => self.read_expr(&["then"], "THEN")?.0,
                Some(v) => {
                    // "VAR IN (expression)"
                    let (from, text, _) = self.read(&["then"], "THEN", true)?;
                    let Var::Var { name, .. } = &self.vars[v] else { unreachable!() };
                    let head = format!("\"{name}\" IN (");
                    let shown = format!("{head}{text})");
                    // its own syntax errors first
                    let probe = format!("SELECT {text}");
                    let base = self.chars(self.byte(from));
                    crate::parser::parse_written(&probe).map_err(|mut e| {
                        e.position = Some(base + e.position.map_or(0, |p| (p - 1).saturating_sub(7)) + 1);
                        e
                    })?;
                    self.expression(Mode::Expr, shown, from, None)?
                }
            };
            arms.push((cond, self.statements()?));
            if !self.eat_kw("when") {
                break;
            }
        }
        let otherwise = if self.eat_kw("else") { Some(self.statements()?) } else { None };
        self.expect_kw("end")?;
        self.expect_kw("case")?;
        self.expect(";")?;
        Ok(Stmt { line, kind: Kind::Case { test: test.zip(var), arms, otherwise } })
    }

    /// loop_body, and the end of the loop's namespace level
    fn loop_body(&mut self, label: &Option<String>) -> R<Vec<Stmt>> {
        let body = self.statements()?;
        self.expect_kw("end")?;
        self.expect_kw("loop")?;
        self.end_label(label)?;
        self.expect(";")?;
        self.ns_pop();
        Ok(body)
    }

    /// for_variable: its name, the scalar variable of that name, and the
    /// record or list
    fn for_variable(&mut self) -> R<(String, Option<usize>, Option<usize>)> {
        match self.lex() {
            Tk::Datum(d, n, _) if self.is_row(d) => Ok((n.join("."), None, Some(d))),
            Tk::Datum(d, n, _) => {
                let row = if self.peek().sym(",") { Some(self.scalar_list(&n, d)?) } else { None };
                Ok((n.join("."), Some(d), row))
            }
            Tk::Word(w) => {
                if self.peek().sym(",") {
                    return Err(self.word_error(&[w]));
                }
                Ok((w, None, None))
            }
            Tk::Kw(k) if UNRESERVED.contains(&k) => Ok((k.to_string(), None, None)),
            t => Err(self.not_variable(&t)),
        }
    }

    fn for_loop(&mut self, label: Option<String>) -> R<Kind> {
        const ROWS: &str = "loop variable of loop over rows must be a record variable or list of scalar variables";
        let at = self.i;
        let (name, scalar, row) = self.for_variable()?;
        self.expect_kw("in")?;
        let t = self.lex();
        let tok = self.cur.0;
        let target = |g: &mut Self| -> R<Option<usize>> {
            if let Some(r) = row {
                g.check_assignable(r, at)?;
                Ok(Some(r))
            } else if let Some(s) = scalar {
                g.check_assignable(s, at)?;
                g.vars.push(Var::Row(vec![(name.clone(), s)]));
                Ok(Some(g.vars.len() - 1))
            } else {
                Ok(None)
            }
        };
        if t.kw("execute") {
            let (query, mut end) = self.read_expr(&["loop", "using"], "LOOP or USING")?;
            let Some(target) = target(self)? else { return Err(self.at(mismatch(ROWS), at)) };
            let mut params = vec![];
            while matches!(end, Tk::Kw("using")) || end.sym(",") {
                let (e, t) = self.read_expr(&[",", "loop"], ", or LOOP")?;
                params.push(e);
                end = t;
            }
            let body = self.loop_body(&label)?;
            return Ok(Kind::ForDynamic { label, target, query, params, body });
        }
        if let Tk::Datum(c, ..) = t
            && let Var::Var { ty: PlType::Cursor, cursor, .. } = &self.vars[c]
        {
            let bound = cursor.is_some();
            if scalar.is_some() && row.is_some() {
                return Err(self.at(syntax("cursor FOR loop must have only one target variable"), at));
            }
            if !bound {
                return Err(self.at(syntax("cursor FOR loop must use a bound cursor variable"), tok));
            }
            let args = self.cursor_args(c, "loop")?;
            let target = self.variable(&name, PlType::Record, true);
            let body = self.loop_body(&label)?;
            return Ok(Kind::ForCursor { label, target, cursor: c, args, body });
        }
        let reverse = t.kw("reverse");
        if !reverse {
            self.unlex();
        }
        let (from, text, end) = self.read(&["..", "loop"], "LOOP", true)?;
        if end.sym("..") {
            let lower = self.expression(Mode::Expr, text, from, None)?;
            let (upper, end) = self.read_expr(&["loop", "by"], "LOOP")?;
            let step = if matches!(end, Tk::Kw("by")) { Some(self.read_expr(&["loop"], "LOOP")?.0) } else { None };
            if scalar.is_some() && row.is_some() {
                return Err(self.at(syntax("integer FOR loop must have only one target variable"), at));
            }
            let var = self.variable(&name, PlType::Scalar(DataType::Int4), true);
            let body = self.loop_body(&label)?;
            return Ok(Kind::ForInt { label, var, lower, upper, step, reverse, body });
        }
        if reverse {
            return Err(self.at(syntax("cannot specify REVERSE in query FOR loop"), tok));
        }
        let query = self.expression(Mode::Statement, text, from, None)?;
        let Some(target) = target(self)? else { return Err(self.at(syntax(ROWS), at)) };
        let body = self.loop_body(&label)?;
        Ok(Kind::ForQuery { label, target, query, body })
    }

    fn return_stmt(&mut self, start: usize) -> R<Kind> {
        let t = self.lex();
        if t == Tk::Eof {
            return Err(self.yyerror("unexpected end of function definition"));
        }
        let sig = self.sig;
        if t.kw("next") {
            if !sig.retset {
                return Err(self.at(mismatch("cannot use RETURN NEXT in a non-SETOF function"), start));
            }
            if self.out.is_some() {
                if !self.lex().sym(";") {
                    return Err(self.here(mismatch("RETURN NEXT cannot have a parameter in function with OUT parameters")));
                }
                return Ok(Kind::ReturnNext { expr: None, var: self.out });
            }
            let (expr, var) = self.returned()?;
            return Ok(Kind::ReturnNext { expr, var });
        }
        if t.kw("query") {
            if !sig.retset {
                return Err(self.at(mismatch("cannot use RETURN QUERY in a non-SETOF function"), start));
            }
            if self.lex().kw("execute") {
                let (q, mut end) = self.read_expr(&[";", "using"], "; or USING")?;
                let mut params = vec![];
                while matches!(end, Tk::Kw("using")) || end.sym(",") {
                    let (e, t) = self.read_expr(&[",", ";"], ", or ;")?;
                    params.push(e);
                    end = t;
                }
                return Ok(Kind::ReturnQuery { query: None, dynamic: Some((q, params)) });
            }
            self.unlex();
            return Ok(Kind::ReturnQuery { query: Some(self.read_stmt()?), dynamic: None });
        }
        self.unlex();
        let plain = |e: &'static str, c: &'static str| PgError::new(c, e);
        let refused = if sig.retset {
            Some(plain("RETURN cannot have a parameter in function returning set", code::DATATYPE_MISMATCH).with_hint("Use RETURN NEXT or RETURN QUERY."))
        } else if sig.ret.is_none() && !sig.trigger {
            Some(if sig.procedure { plain("RETURN cannot have a parameter in a procedure", code::SYNTAX_ERROR) } else { plain("RETURN cannot have a parameter in function returning void", code::DATATYPE_MISMATCH) })
        } else if self.out.is_some() {
            Some(plain("RETURN cannot have a parameter in function with OUT parameters", code::DATATYPE_MISMATCH))
        } else {
            None
        };
        if let Some(e) = refused {
            if !self.lex().sym(";") {
                return Err(self.here(e));
            }
            return Ok(Kind::Return { expr: None, var: self.out });
        }
        let (expr, var) = self.returned()?;
        Ok(Kind::Return { expr, var })
    }

    /// a variable alone, or an expression
    fn returned(&mut self) -> R<(Option<PExpr>, Option<usize>)> {
        if let Tk::Datum(d, ..) = self.lex()
            && !matches!(self.vars[d], Var::Field { .. })
            && self.peek().sym(";")
        {
            self.lex();
            return Ok((None, Some(d)));
        }
        self.unlex();
        Ok((Some(self.read_expr(&[";"], ";")?.0), None))
    }

    fn raise(&mut self) -> R<Kind> {
        let mut t = self.lex();
        if t == Tk::Eof {
            return Err(self.yyerror("unexpected end of function definition"));
        }
        let (mut level, mut condition, mut message, mut params, mut options) = ("ERROR", None, None, vec![], vec![]);
        if t.sym(";") {
            return Ok(Kind::Raise { level, condition, message, params, options, bare: true });
        }
        for (k, l) in [("exception", "ERROR"), ("warning", "WARNING"), ("notice", "NOTICE"), ("info", "INFO"), ("log", "LOG"), ("debug", "DEBUG")] {
            if t.kw(k) {
                level = l;
                t = self.lex();
                break;
            }
        }
        if t == Tk::Eof {
            return Err(self.yyerror("unexpected end of function definition"));
        }
        if let Tk::Str(s) = &t {
            message = Some(s.clone());
            t = self.lex();
            if !(t.sym(",") || t.sym(";") || matches!(t, Tk::Kw("using"))) {
                return Err(self.yyerror("syntax error"));
            }
            while t.sym(",") {
                let (e, end) = self.read_expr(&[",", ";", "using"], ", or ; or USING")?;
                params.push(e);
                t = end;
            }
        } else if !matches!(t, Tk::Kw("using")) {
            if t.kw("sqlstate") {
                let Tk::Str(s) = self.lex() else { return Err(self.yyerror("syntax error")) };
                if !is_sqlstate(&s) {
                    return Err(self.yyerror("invalid SQLSTATE code"));
                }
                condition = Some(s);
            } else {
                let name = match &t {
                    Tk::Word(w) => w.clone(),
                    Tk::Kw(k) if UNRESERVED.contains(k) => k.to_string(),
                    _ => return Err(self.yyerror("syntax error")),
                };
                conditions(&name)?;
                condition = Some(name);
            }
            t = self.lex();
            if !(t.sym(";") || matches!(t, Tk::Kw("using"))) {
                return Err(self.yyerror("syntax error"));
            }
        }
        if matches!(t, Tk::Kw("using")) {
            loop {
                let t = self.lex();
                if t == Tk::Eof {
                    return Err(self.yyerror("unexpected end of function definition"));
                }
                let known = [("errcode", "ERRCODE"), ("message", "MESSAGE"), ("detail", "DETAIL"), ("hint", "HINT"), ("column", "COLUMN"), ("constraint", "CONSTRAINT"), ("datatype", "DATATYPE"), ("table", "TABLE"), ("schema", "SCHEMA")];
                let Some((_, o)) = known.iter().find(|k| t.kw(k.0)) else { return Err(self.yyerror("unrecognized RAISE statement option")) };
                let e = self.lex();
                if !(e.sym("=") || e.sym(":=")) {
                    return Err(self.yyerror("syntax error, expected \"=\""));
                }
                let (e, end) = self.read_expr(&[",", ";"], ", or ;")?;
                options.push((*o, e));
                if end.sym(";") {
                    break;
                }
            }
        }
        // check_raise_parameters()
        if let Some(m) = &message {
            let want = m.replace("%%", "").matches('%').count();
            if want != params.len() {
                return pg_err!(code::SYNTAX_ERROR, "too {} parameters specified for RAISE", if want < params.len() { "many" } else { "few" });
            }
        }
        Ok(Kind::Raise { level, condition, message, params, options, bare: false })
    }

    fn get_diagnostics(&mut self, start: usize) -> R<Kind> {
        let stacked = if self.eat_kw("stacked") {
            true
        } else {
            self.eat_kw("current");
            false
        };
        self.expect_kw("diagnostics")?;
        let mut items = vec![];
        loop {
            let var = match self.lex() {
                Tk::Datum(d, n, _) => {
                    let at = self.cur.0;
                    if self.is_row(d) || self.peek().sym("[") {
                        return Err(self.at(syntax(format!("\"{}\" is not a scalar variable", n.join("."))), at));
                    }
                    self.check_assignable(d, at)?;
                    d
                }
                t => return Err(self.not_variable(&t)),
            };
            if !(self.eat("=") || self.eat(":=")) {
                self.lex();
                return Err(self.yyerror("syntax error"));
            }
            let t = self.lex();
            let known = [
                ("row_count", Diag::RowCount),
                ("pg_routine_oid", Diag::RoutineOid),
                ("pg_context", Diag::Context),
                ("pg_exception_detail", Diag::ErrorDetail),
                ("pg_exception_hint", Diag::ErrorHint),
                ("pg_exception_context", Diag::ErrorContext),
                ("column_name", Diag::Column),
                ("constraint_name", Diag::Constraint),
                ("pg_datatype_name", Diag::Datatype),
                ("message_text", Diag::Message),
                ("table_name", Diag::Table),
                ("schema_name", Diag::Schema),
                ("returned_sqlstate", Diag::Sqlstate),
            ];
            let Some((name, kind)) = known.iter().find(|k| t.kw(k.0)) else { return Err(self.yyerror("unrecognized GET DIAGNOSTICS item")) };
            items.push((*name, *kind, var));
            if !self.eat(",") {
                break;
            }
        }
        self.expect(";")?;
        for (name, kind, _) in &items {
            let current_only = matches!(kind, Diag::RowCount | Diag::RoutineOid);
            if (stacked && current_only) || (!stacked && !current_only && *kind != Diag::Context) {
                let area = if stacked { "STACKED" } else { "CURRENT" };
                return Err(self.at(syntax(format!("diagnostics item {} is not allowed in GET {area} DIAGNOSTICS", name.to_uppercase())), start));
            }
        }
        Ok(Kind::GetDiag { stacked, items: items.into_iter().map(|x| (x.1, x.2)).collect() })
    }

    fn cursor_variable(&mut self) -> R<usize> {
        match self.lex() {
            Tk::Datum(d, ..) => {
                let at = self.cur.0;
                match &self.vars[d] {
                    Var::Var { ty, name, .. } if !self.toks.get(self.i).is_some_and(|t| t.tok == Token::LBracket) => {
                        if *ty != PlType::Cursor {
                            return Err(self.at(mismatch(format!("variable \"{name}\" must be of type cursor or refcursor")), at));
                        }
                        Ok(d)
                    }
                    _ => Err(self.at(mismatch("cursor variable must be a simple variable"), at)),
                }
            }
            t => Err(self.not_variable(&t)),
        }
    }

    fn open(&mut self) -> R<Kind> {
        let cursor = self.cursor_variable()?;
        if matches!(&self.vars[cursor], Var::Var { cursor: Some(_), .. }) {
            let args = self.cursor_args(cursor, ";")?;
            return Ok(Kind::Open { cursor, query: OpenQuery::Bound(args) });
        }
        let mut t = self.lex();
        if t.kw("no") {
            t = self.lex();
        }
        if t.kw("scroll") {
            t = self.lex();
        }
        if !matches!(t, Tk::Kw("for")) {
            return Err(self.yyerror("syntax error, expected \"FOR\""));
        }
        if self.lex().kw("execute") {
            let (q, mut end) = self.read_expr(&["using", ";"], "USING or ;")?;
            let mut params = vec![];
            while matches!(end, Tk::Kw("using")) || end.sym(",") {
                let (e, t) = self.read_expr(&[",", ";"], ", or ;")?;
                params.push(e);
                end = t;
            }
            return Ok(Kind::Open { cursor, query: OpenQuery::Dynamic(q, params) });
        }
        self.unlex();
        Ok(Kind::Open { cursor, query: OpenQuery::Static(self.read_stmt()?) })
    }

    /// read_cursor_args()
    fn cursor_args(&mut self, cursor: usize, until: &str) -> R<Option<PExpr>> {
        let Var::Var { name, cursor: Some(def), .. } = &self.vars[cursor] else { unreachable!() };
        let name = name.clone();
        let names: Option<Vec<String>> = def.args.as_ref().map(|a| {
            a.iter()
                .map(|&i| match &self.vars[i] {
                    Var::Var { name, .. } | Var::Rec { name, .. } => name.clone(),
                    _ => String::new(),
                })
                .collect()
        });
        let t = self.lex();
        let ends = |t: &Tk| if until == ";" { t.sym(";") } else { matches!(t, Tk::Kw(k) if *k == until) };
        let Some(names) = names else {
            if t.sym("(") {
                return Err(self.here(syntax(format!("cursor \"{name}\" has no arguments"))));
            }
            if !ends(&t) {
                return Err(self.yyerror("syntax error"));
            }
            return Ok(None);
        };
        if !t.sym("(") {
            return Err(self.here(syntax(format!("cursor \"{name}\" has arguments"))));
        }
        let from = self.i;
        let mut given: Vec<Option<String>> = vec![None; names.len()];
        let mut any_named = false;
        for k in 0..names.len() {
            let at = self.i;
            let named = matches!(self.toks.get(self.i + 1).map(|t| &t.tok), Some(Token::Op(o)) if o == ":=" || o == "=>") && matches!(self.toks[self.i].tok, Token::Word(_) | Token::QuotedIdent(_));
            let pos = if named {
                let n = self.any_identifier()?;
                let Some(p) = names.iter().position(|x| *x == n) else {
                    return Err(self.here(syntax(format!("cursor \"{name}\" has no argument named \"{n}\""))));
                };
                self.lex();
                any_named = true;
                p
            } else {
                k
            };
            if given[pos].is_some() {
                return Err(self.at(syntax(format!("value for parameter \"{}\" of cursor \"{name}\" specified more than once", names[pos])), at));
            }
            let (s, text, end) = self.read(&[",", ")"], ",\" or \")", true)?;
            self.expression(Mode::Expr, text.clone(), s, None)?;
            given[pos] = Some(text);
            if end.sym(")") && k + 1 < names.len() {
                return Err(self.here(syntax(format!("not enough arguments for cursor \"{name}\""))));
            }
            if end.sym(",") && k + 1 == names.len() {
                return Err(self.here(syntax(format!("too many arguments for cursor \"{name}\""))));
            }
        }
        let list: Vec<String> = given
            .into_iter()
            .zip(&names)
            .map(|(g, n)| {
                let g = g.unwrap_or_default();
                if any_named { format!("{g} AS {}", pgcat::quote_identifier(n)) } else { g }
            })
            .collect();
        let e = self.expression(Mode::Expr, list.join(", "), from, None)?;
        let t = self.lex();
        if !ends(&t) {
            return Err(self.yyerror("syntax error"));
        }
        Ok(Some(e))
    }

    /// read_fetch_direction()
    fn fetch(&mut self, start: usize, is_move: bool) -> R<Kind> {
        let t = self.lex();
        if t == Tk::Eof {
            return Err(self.yyerror("unexpected end of function definition"));
        }
        let (mut dir, mut count, mut many, mut from) = (FetchDir::Forward(Some(1)), None, false, true);
        const FROM: &[&str] = &["from", "in"];
        if t.kw("next") {
        } else if t.kw("prior") {
            dir = FetchDir::Backward(Some(1));
        } else if t.kw("first") {
            dir = FetchDir::Absolute(1);
        } else if t.kw("last") {
            dir = FetchDir::Absolute(-1);
        } else if t.kw("absolute") || t.kw("relative") {
            dir = if t.kw("absolute") { FetchDir::Absolute(1) } else { FetchDir::Relative(1) };
            count = Some(self.read_expr(FROM, "FROM or IN")?.0);
            from = false;
        } else if t.kw("all") {
            dir = FetchDir::Forward(None);
            many = true;
        } else if t.kw("forward") || t.kw("backward") {
            let fwd = t.kw("forward");
            dir = if fwd { FetchDir::Forward(Some(1)) } else { FetchDir::Backward(Some(1)) };
            let n = self.lex();
            if matches!(n, Tk::Kw("from" | "in")) {
                from = false;
            } else if matches!(n, Tk::Kw("all")) {
                dir = if fwd { FetchDir::Forward(None) } else { FetchDir::Backward(None) };
                many = true;
            } else {
                self.unlex();
                count = Some(self.read_expr(FROM, "FROM or IN")?.0);
                many = true;
                from = false;
            }
        } else if matches!(t, Tk::Kw("from" | "in")) {
            from = false;
        } else if matches!(t, Tk::Datum(..)) {
            self.unlex();
            from = false;
        } else {
            self.unlex();
            count = Some(self.read_expr(FROM, "FROM or IN")?.0);
            many = true;
            from = false;
        }
        if from && !matches!(self.lex(), Tk::Kw("from" | "in")) {
            return Err(self.yyerror("expected FROM or IN"));
        }
        let cursor = self.cursor_variable()?;
        if is_move {
            self.expect(";")?;
            return Ok(Kind::Fetch { cursor, dir, count, target: None, is_move });
        }
        self.expect_kw("into")?;
        let target = self.into_target(None)?;
        self.expect(";")?;
        if many {
            return Err(self.at(PgError::new(code::FEATURE_NOT_SUPPORTED, "FETCH statement cannot return multiple rows"), start));
        }
        Ok(Kind::Fetch { cursor, dir, count, target: Some(target), is_move })
    }

    /// make_execsql_stmt(): its first token has been read
    fn execsql(&mut self, first: usize, t: &Tk) -> R<Kind> {
        let word = |t: &Tk, w: &str| matches!(t, Tk::Word(x) if x == w);
        let start = self.byte(first);
        self.lookup = Lookup::Expr;
        let create = word(t, "create");
        let import = matches!(t, Tk::Kw("import"));
        let (mut head, mut routine) = (vec![], false);
        let (mut depth, mut begins) = (0i32, 0i32);
        let mut into: Option<(usize, usize, usize)> = None;
        let mut strict = false;
        let mut prev = t.clone();
        let end = loop {
            let t = self.lex();
            if create && head.len() < 3 {
                head.push(match &t {
                    Tk::Kw("or") => 'o',
                    t if word(t, "replace") => 'r',
                    t if word(t, "function") || word(t, "procedure") => 'f',
                    _ => ' ',
                });
                routine |= head == ['f'] || head == ['o', 'r', 'f'];
            }
            if t.sym("(") {
                depth += 1;
            } else if t.sym(")") && depth > 0 {
                depth -= 1;
            }
            if routine && depth == 0 {
                if matches!(t, Tk::Kw("begin" | "case")) {
                    begins += 1;
                } else if matches!(t, Tk::Kw("end")) && begins > 0 {
                    begins -= 1;
                }
            }
            if t.sym(";") && depth == 0 && begins == 0 {
                break self.byte(self.cur.0);
            }
            if t == Tk::Eof {
                return Err(self.yyerror("unexpected end of function definition"));
            }
            if matches!(t, Tk::Kw("into")) && !matches!(prev, Tk::Kw("insert" | "merge")) && !import {
                if into.is_some() {
                    return Err(self.yyerror("INTO specified more than once"));
                }
                let from = self.byte(self.cur.0);
                self.lookup = Lookup::Normal;
                let target = self.into_target(Some(&mut strict))?;
                self.lookup = Lookup::Expr;
                into = Some((target, from, self.byte(self.i)));
            }
            prev = t;
        };
        self.lookup = Lookup::Normal;
        let text = match into {
            Some((_, a, b)) => format!("{}{}{}", &self.src[start..a], " ".repeat(self.src[a..b].chars().count()), &self.src[b.min(end)..end]),
            None => self.src[start..end].to_string(),
        };
        let query = self.expression(Mode::Statement, text.trim_end().to_string(), first, None)?;
        Ok(Kind::Sql { query, into: into.map(|x| x.0), strict })
    }
}
