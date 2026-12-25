//! The jsonpath type: src/backend/utils/adt/jsonpath_scan.l,
//! jsonpath_gram.y and jsonpath.c (PostgreSQL 19.0). The executor is in
//! jsonpath_exec.rs.
//!
//! A jsonpath value is the parsed path. What jsonpath_out() prints does not
//! always read back as the same one: it leaves the parentheses out of
//! ($.a + 1).string() inside of a comparison. to_stored() has them.
//!
//! Portions Copyright (c) 1996-2026, PostgreSQL Global Development Group
//! Portions Copyright (c) 1994, Regents of the University of California

use std::fmt::Write;
use std::sync::Arc;

use super::json::escape_json;
use super::regexp::{self, REG_ADVANCED, REG_ICASE, REG_NLANCH, REG_NLSTOP, REG_QUOTE};
use crate::error::{code, PgError, PgResult};
use crate::numeric::Numeric;

/// The operators of jsonpath expressions (part of JsonPathItemType)
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Op {
    And,
    Or,
    Equal,
    NotEqual,
    Less,
    Greater,
    LessOrEqual,
    GreaterOrEqual,
    Add,
    Sub,
    Mul,
    Div,
    Mod,
    StartsWith,
}

impl Op {
    pub fn name(self) -> &'static str {
        match self {
            Op::And => "&&",
            Op::Or => "||",
            Op::Equal => "==",
            Op::NotEqual => "!=",
            Op::Less => "<",
            Op::Greater => ">",
            Op::LessOrEqual => "<=",
            Op::GreaterOrEqual => ">=",
            Op::Add => "+",
            Op::Sub => "-",
            Op::Mul => "*",
            Op::Div => "/",
            Op::Mod => "%",
            Op::StartsWith => "starts with",
        }
    }
}

/// The item methods
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Method {
    Abs,
    Size,
    Type,
    Floor,
    Double,
    Ceiling,
    KeyValue,
    Bigint,
    Boolean,
    Date,
    Integer,
    Number,
    String,
    Lower,
    Upper,
    Initcap,
    Decimal,
    Datetime,
    Time,
    TimeTz,
    Timestamp,
    TimestampTz,
    Replace,
    SplitPart,
    Ltrim,
    Rtrim,
    Btrim,
}

impl Method {
    /// jspOperationName()
    pub fn name(self) -> &'static str {
        METHODS.iter().find(|m| m.1 == self).map_or("", |m| m.0)
    }
}

static METHODS: &[(&str, Method)] = &[
    ("abs", Method::Abs),
    ("size", Method::Size),
    ("type", Method::Type),
    ("floor", Method::Floor),
    ("double", Method::Double),
    ("ceiling", Method::Ceiling),
    ("keyvalue", Method::KeyValue),
    ("bigint", Method::Bigint),
    ("boolean", Method::Boolean),
    ("date", Method::Date),
    ("integer", Method::Integer),
    ("number", Method::Number),
    ("string", Method::String),
    ("lower", Method::Lower),
    ("upper", Method::Upper),
    ("initcap", Method::Initcap),
    ("decimal", Method::Decimal),
    ("datetime", Method::Datetime),
    ("time", Method::Time),
    ("time_tz", Method::TimeTz),
    ("timestamp", Method::Timestamp),
    ("timestamp_tz", Method::TimestampTz),
    ("replace", Method::Replace),
    ("split_part", Method::SplitPart),
    ("ltrim", Method::Ltrim),
    ("rtrim", Method::Rtrim),
    ("btrim", Method::Btrim),
];

/// PG_UINT32_MAX in anybounds: "last"
pub const ANY_LAST: u32 = u32::MAX;

/// JsonPathParseItem: an item and what follows it
#[derive(Debug, Clone, PartialEq)]
pub struct Item {
    pub kind: Kind,
    pub next: Option<Box<Item>>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Kind {
    Null,
    String(String),
    Numeric(Numeric),
    Bool(bool),
    Variable(String),
    Key(String),
    Binary(Op, Box<Item>, Box<Item>),
    Not(Box<Item>),
    IsUnknown(Box<Item>),
    Exists(Box<Item>),
    Plus(Box<Item>),
    Minus(Box<Item>),
    Filter(Box<Item>),
    AnyArray,
    AnyKey,
    IndexArray(Vec<(Item, Option<Item>)>),
    Any(u32, u32),
    Current,
    Root,
    Last,
    LikeRegex { expr: Box<Item>, pattern: String, flags: u32 },
    Method(Method, Vec<Item>),
}

/// JsonPath
#[derive(Debug, Clone, PartialEq)]
pub struct JsonPath {
    pub lax: bool,
    pub expr: Item,
}

const JSP_REGEX_ICASE: u32 = 0x01;
const JSP_REGEX_DOTALL: u32 = 0x02;
const JSP_REGEX_MLINE: u32 = 0x04;
const JSP_REGEX_WSPACE: u32 = 0x08;
const JSP_REGEX_QUOTE: u32 = 0x10;

// ----------------------------------------------------------------------
// The scanner (jsonpath_scan.l)
// ----------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
enum Tok {
    Ident(String),
    /// a keyword, as it was written, and its lower-case name
    Word(String, &'static str),
    Str(String),
    Var(String),
    Numeric(String),
    Int(String),
    And,
    Or,
    Not,
    Any,
    Cmp(Op),
    /// a character of its own
    Ch(char),
    Eof,
}

/// The keywords; the first ones are only keywords in lower case
static KEYWORDS: &[&str] = &[
    "null", "true", "false", "is", "to", "abs", "lax", "date", "flag", "last", "size", "time", "type", "with", "btrim", "floor", "lower", "ltrim", "rtrim", "upper", "bigint", "double", "exists",
    "number", "starts", "strict", "string", "boolean", "ceiling", "decimal", "initcap", "integer", "replace", "time_tz", "unknown", "datetime", "keyvalue", "timestamp", "like_regex", "split_part",
    "timestamp_tz",
];

fn check_keyword(s: String) -> Tok {
    match KEYWORDS.iter().position(|k| k.eq_ignore_ascii_case(&s)) {
        Some(i) if i > 2 || KEYWORDS[i] == s => Tok::Word(s, KEYWORDS[i]),
        _ => Tok::Ident(s),
    }
}

fn is_blank(c: char) -> bool {
    matches!(c, ' ' | '\t' | '\n' | '\r' | '\x0c')
}

fn is_special(c: char) -> bool {
    "?%$.[]{}()|&!=<>@#,*:-+/".contains(c)
}

fn is_other(c: char) -> bool {
    !is_special(c) && !is_blank(c) && c != '\\' && c != '"'
}

/// {digit}(_?{digit})*: the bytes matched
fn digits(s: &str, ok: impl Fn(char) -> bool) -> usize {
    let b: Vec<char> = s.chars().take_while(|c| ok(*c) || *c == '_').collect();
    let mut n = 0;
    while n < b.len() {
        if ok(b[n]) {
            n += 1;
        } else if n > 0 && b[n - 1] != '_' && b.get(n + 1).is_some_and(|c| ok(*c)) {
            n += 1;
        } else {
            break;
        }
    }
    n
}

fn dec(c: char) -> bool {
    c.is_ascii_digit()
}

fn decinteger(s: &str) -> usize {
    if s.starts_with('0') { 1 } else { digits(s, dec) }
}

/// {decimal}: decinteger.decdigits? or .decdigits
fn decimal(s: &str) -> usize {
    let i = decinteger(s);
    match s[i..].strip_prefix('.') {
        Some(rest) => match digits(rest, dec) {
            0 if i == 0 => 0,
            n => i + 1 + n,
        },
        None => 0,
    }
}

/// ({decinteger}|{decimal})[Ee][-+]?{decdigits}: the length of the match
/// and that of {realfail}, which has no digits after the sign
fn real(s: &str) -> (usize, usize) {
    let (mut best, mut fail) = (0, 0);
    for m in [decinteger(s), decimal(s)] {
        if m == 0 || !s[m..].starts_with(['e', 'E']) {
            continue;
        }
        let sign = s[m + 1..].starts_with(['-', '+']) as usize;
        let n = digits(&s[m + 1 + sign..], dec);
        if n > 0 {
            best = best.max(m + 1 + sign + n);
        }
        if sign > 0 {
            fail = fail.max(m + 2);
        }
    }
    (best, fail)
}

/// 0x..., 0o..., 0b...
fn prefixed(s: &str) -> usize {
    let Some(c) = s.strip_prefix('0').and_then(|r| r.chars().next()) else { return 0 };
    let base = match c.to_ascii_lowercase() {
        'x' => 16,
        'o' => 8,
        'b' => 2,
        _ => return 0,
    };
    let ok = |c: char| c.is_digit(base);
    let rest = &s[2..];
    if !rest.starts_with(ok) {
        return 0;
    }
    2 + digits(rest, ok)
}

struct Lexer<'a> {
    src: &'a str,
    pos: usize,
    /// yytext of the last rule
    text: String,
}

/// jsonpath_yyerror()
fn yyerror(text: &str, message: &str) -> PgError {
    let m = if text.is_empty() { format!("{message} at end of jsonpath input") } else { format!("{message} at or near \"{text}\" of jsonpath input") };
    PgError::new(code::SYNTAX_ERROR, m)
}

fn bad_syntax(detail: impl Into<String>) -> PgError {
    PgError::new(code::SYNTAX_ERROR, "invalid input syntax for type jsonpath").with_detail(detail)
}

impl<'a> Lexer<'a> {
    fn rest(&self) -> &'a str {
        &self.src[self.pos..]
    }

    fn take(&mut self, n: usize) -> &'a str {
        let t = &self.rest()[..n];
        self.pos += n;
        self.text = t.to_string();
        t
    }

    fn error<T>(&self, m: &str) -> PgResult<T> {
        Err(yyerror(&self.text, m))
    }

    /// The end of a \u escape at the start of `s`, and whether it is good
    fn unicode(s: &str) -> Option<(usize, bool)> {
        let r = s.strip_prefix("\\u")?;
        let hex = |t: &str, max: usize| t.chars().take(max).take_while(|c| c.is_ascii_hexdigit()).count();
        Some(match r.strip_prefix('{') {
            Some(t) => {
                let n = hex(t, 6);
                if n > 0 && t[n..].starts_with('}') { (n + 4, true) } else { (n + 3, false) }
            }
            None => {
                let n = hex(r, 4);
                (n + 2, n == 4)
            }
        })
    }

    /// parseUnicode(), addUnicode()
    fn add_unicode(text: &str, out: &mut String) -> PgResult<()> {
        const LOW: &str = "Unicode low surrogate must follow a high surrogate.";
        let bad = |d: &str| Err(PgError::new(code::INVALID_TEXT_REPRESENTATION, "invalid input syntax for type jsonpath").with_detail(d));
        let mut hi: Option<u32> = None;
        for esc in text.split("\\u").skip(1) {
            let mut ch = u32::from_str_radix(esc.trim_matches(['{', '}']), 16).unwrap_or(0);
            match ch {
                0xD800..=0xDBFF => {
                    if hi.is_some() {
                        return bad("Unicode high surrogate must not follow a high surrogate.");
                    }
                    hi = Some(ch);
                    continue;
                }
                0xDC00..=0xDFFF => match hi.take() {
                    Some(h) => ch = 0x10000 + ((h & 0x3FF) << 10) + (ch & 0x3FF),
                    None => return bad(LOW),
                },
                _ if hi.is_some() => return bad(LOW),
                _ => {}
            }
            Self::add_unicode_char(ch, out)?;
        }
        if hi.is_some() { bad(LOW) } else { Ok(()) }
    }

    /// addUnicodeChar()
    fn add_unicode_char(ch: u32, out: &mut String) -> PgResult<()> {
        if ch == 0 {
            return Err(PgError::new(code::UNTRANSLATABLE_CHARACTER, "unsupported Unicode escape sequence").with_detail("\\u0000 cannot be converted to text."));
        }
        out.push(char::from_u32(ch).ok_or_else(|| PgError::new(code::SYNTAX_ERROR, "invalid Unicode code point"))?);
        Ok(())
    }

    /// A backslash in <xnq>, <xq> or <xvq>
    fn escape(&mut self, out: &mut String) -> PgResult<()> {
        let s = self.rest();
        let (mut good, mut n) = (0, 0);
        while let Some((l, ok)) = Self::unicode(&s[n..]) {
            n += l;
            if !ok {
                self.take(n);
                return self.error("invalid Unicode escape sequence");
            }
            good = n;
        }
        if good > 0 {
            let t = self.take(good);
            return Self::add_unicode(t, out);
        }
        if let Some(r) = s.strip_prefix("\\x") {
            let n = r.chars().take(2).take_while(|c| c.is_ascii_hexdigit()).count();
            let t = self.take(2 + n);
            if n < 2 {
                return self.error("invalid hexadecimal character sequence");
            }
            return Self::add_unicode_char(u32::from_str_radix(&t[2..], 16).unwrap_or(0), out);
        }
        match s[1..].chars().next() {
            None | Some('\n') => {
                self.take(1);
                return self.error("unexpected end after backslash");
            }
            Some(c) => {
                self.take(1 + c.len_utf8());
                out.push(match c {
                    'b' => '\x08',
                    'f' => '\x0c',
                    'n' => '\n',
                    'r' => '\r',
                    't' => '\t',
                    'v' => '\x0b',
                    c => c,
                });
            }
        }
        Ok(())
    }

    /// <xq> and <xvq>: up to the closing quote
    fn quoted(&mut self) -> PgResult<String> {
        let mut out = String::new();
        loop {
            let s = self.rest();
            match s.chars().next() {
                None => {
                    self.take(0);
                    return self.error("unterminated quoted string");
                }
                Some('"') => {
                    self.take(1);
                    return Ok(out);
                }
                Some('\\') => self.escape(&mut out)?,
                Some(_) => out.push_str(self.take(s.find(['\\', '"']).unwrap_or(s.len()))),
            }
        }
    }

    /// <xc>
    fn comment(&mut self) -> PgResult<()> {
        self.take(2);
        match self.rest().find("*/") {
            Some(n) => {
                self.take(n);
                self.take(2);
                Ok(())
            }
            None => {
                self.pos = self.src.len();
                self.take(0);
                self.error("unexpected end of comment")
            }
        }
    }

    /// jsonpath_yylex()
    fn next(&mut self) -> PgResult<Tok> {
        loop {
            let s = self.rest();
            let Some(c) = s.chars().next() else {
                self.take(0);
                return Ok(Tok::Eof);
            };
            if is_blank(c) {
                self.take(s.find(|c| !is_blank(c)).unwrap_or(s.len()));
                continue;
            }
            if s.starts_with("/*") {
                self.comment()?;
                continue;
            }
            // {other} at the start of `t`
            let others = |t: &str| t.find(|c| !is_other(c)).unwrap_or(t.len());
            if c == '"' {
                self.take(1);
                return Ok(Tok::Str(self.quoted()?));
            }
            if s.starts_with("$\"") {
                self.take(2);
                return Ok(Tok::Var(self.quoted()?));
            }
            if c == '$' && others(&s[1..]) > 0 {
                let t = self.take(1 + others(&s[1..]));
                return Ok(Tok::Var(t[1..].to_string()));
            }
            // numbers: the longest match wins, then the first rule
            let (r, rf) = real(s);
            let (d, i) = (decimal(s), decinteger(s));
            let junk = |n: usize| match s[n..].chars().next() {
                Some(c) if n > 0 && is_other(c) => n + c.len_utf8(),
                _ => 0,
            };
            let lens = [r, d, i, prefixed(s), rf, junk(i), junk(d), junk(r), if is_other(c) { others(s) } else { 0 }];
            let best = lens.iter().copied().max().unwrap_or(0);
            if best > 0 {
                match lens.iter().position(|l| *l == best) {
                    Some(0 | 1) => return Ok(Tok::Numeric(self.take(best).to_string())),
                    Some(2 | 3) => return Ok(Tok::Int(self.take(best).to_string())),
                    Some(4) => {
                        self.take(best);
                        return self.error("invalid numeric literal");
                    }
                    Some(5..=7) => {
                        self.take(best);
                        return self.error("trailing junk after numeric literal");
                    }
                    _ => {}
                }
            }
            if is_other(c) || c == '\\' {
                match self.unquoted()? {
                    Some(t) => return Ok(t),
                    None => continue,
                }
            }
            for (t, tok) in [
                ("&&", Tok::And),
                ("||", Tok::Or),
                ("**", Tok::Any),
                ("<=", Tok::Cmp(Op::LessOrEqual)),
                ("==", Tok::Cmp(Op::Equal)),
                ("<>", Tok::Cmp(Op::NotEqual)),
                ("!=", Tok::Cmp(Op::NotEqual)),
                (">=", Tok::Cmp(Op::GreaterOrEqual)),
                ("<", Tok::Cmp(Op::Less)),
                (">", Tok::Cmp(Op::Greater)),
                ("!", Tok::Not),
            ] {
                if s.starts_with(t) {
                    self.take(t.len());
                    return Ok(tok);
                }
            }
            self.take(c.len_utf8());
            return Ok(Tok::Ch(c));
        }
    }

    /// <xnq>: an unquoted name. A comment right after it drops it, as in
    /// PostgreSQL.
    fn unquoted(&mut self) -> PgResult<Option<Tok>> {
        let mut out = String::new();
        loop {
            let s = self.rest();
            match s.chars().next() {
                Some('\\') => self.escape(&mut out)?,
                Some(c) if is_other(c) => out.push_str(self.take(s.find(|c| !is_other(c)).unwrap_or(s.len()))),
                Some(c) if is_blank(c) => {
                    self.take(s.find(|c| !is_blank(c)).unwrap_or(s.len()));
                    return Ok(Some(check_keyword(out)));
                }
                _ if s.starts_with("/*") => {
                    self.comment()?;
                    return Ok(None);
                }
                // yyless(0) leaves yytext empty
                _ => {
                    self.take(0);
                    return Ok(Some(check_keyword(out)));
                }
            }
        }
    }
}

// ----------------------------------------------------------------------
// The parser (jsonpath_gram.y)
// ----------------------------------------------------------------------

struct Parser<'a> {
    lex: Lexer<'a>,
    tok: Tok,
    depth: usize,
}

fn item(kind: Kind) -> Item {
    Item { kind, next: None }
}

/// Is it what the grammar calls a predicate? (One followed by an accessor
/// is an expression.)
fn is_predicate(i: &Item) -> bool {
    use Op::*;
    i.next.is_none()
        && match &i.kind {
            Kind::Binary(op, ..) => !matches!(op, Add | Sub | Mul | Div | Mod),
            Kind::Not(_) | Kind::IsUnknown(_) | Kind::Exists(_) | Kind::LikeRegex { .. } => true,
            _ => false,
        }
}

/// makeItemUnary() for + and -: folds the sign into a number
fn signed(minus: bool, a: Item) -> Item {
    match a {
        Item { kind: Kind::Numeric(n), next: None } => item(Kind::Numeric(if minus { n.neg() } else { n })),
        a if minus => item(Kind::Minus(Box::new(a))),
        a => item(Kind::Plus(Box::new(a))),
    }
}

fn binary(op: Op, l: Item, r: Item) -> Item {
    item(Kind::Binary(op, Box::new(l), Box::new(r)))
}

fn append(head: &mut Item, tail: Item) {
    let mut end = head;
    while let Some(ref mut n) = end.next {
        end = n;
    }
    end.next = Some(Box::new(tail));
}

impl Parser<'_> {
    fn advance(&mut self) -> PgResult<Tok> {
        let t = self.lex.next()?;
        Ok(std::mem::replace(&mut self.tok, t))
    }

    fn error<T>(&self) -> PgResult<T> {
        self.lex.error("syntax error")
    }

    fn at(&self, c: char) -> bool {
        self.tok == Tok::Ch(c)
    }

    fn at_word(&self, w: &str) -> bool {
        matches!(&self.tok, Tok::Word(_, k) if *k == w)
    }

    fn eat(&mut self, c: char) -> PgResult<bool> {
        let yes = self.at(c);
        if yes {
            self.advance()?;
        }
        Ok(yes)
    }

    fn expect(&mut self, c: char) -> PgResult<()> {
        if self.eat(c)? { Ok(()) } else { self.error() }
    }

    fn expect_word(&mut self, w: &str) -> PgResult<()> {
        if self.at_word(w) {
            self.advance()?;
            return Ok(());
        }
        self.error()
    }

    /// check_stack_depth()
    fn nested<T>(&mut self, f: impl FnOnce(&mut Self) -> PgResult<T>) -> PgResult<T> {
        if self.depth > 2000 {
            return Err(PgError::new("54001", "stack depth limit exceeded")
                .with_hint("Increase the configuration parameter \"max_stack_depth\" (currently 2048kB), after ensuring the platform's stack depth limit is adequate."));
        }
        self.depth += 1;
        let r = f(self);
        self.depth -= 1;
        r
    }

    fn need_expr(&self, i: Item) -> PgResult<Item> {
        if is_predicate(&i) { self.error() } else { Ok(i) }
    }

    fn need_predicate(&self, i: Item) -> PgResult<Item> {
        if is_predicate(&i) { Ok(i) } else { self.error() }
    }

    /// expr_or_predicate
    fn or(&mut self) -> PgResult<Item> {
        self.nested(|p| {
            let mut l = p.and()?;
            while p.tok == Tok::Or && is_predicate(&l) {
                p.advance()?;
                let r = p.and()?;
                l = binary(Op::Or, l, p.need_predicate(r)?);
            }
            Ok(l)
        })
    }

    fn and(&mut self) -> PgResult<Item> {
        let mut l = self.comparison()?;
        while self.tok == Tok::And && is_predicate(&l) {
            self.advance()?;
            let r = self.comparison()?;
            l = binary(Op::And, l, self.need_predicate(r)?);
        }
        Ok(l)
    }

    fn comparison(&mut self) -> PgResult<Item> {
        if self.tok == Tok::Not {
            // NOT_P delimited_predicate
            self.advance()?;
            let p = if self.at_word("exists") {
                self.primary()?
            } else {
                self.expect('(')?;
                let p = self.or()?;
                let p = self.need_predicate(p)?;
                self.expect(')')?;
                p
            };
            return Ok(item(Kind::Not(Box::new(p))));
        }
        let l = self.additive()?;
        if is_predicate(&l) {
            return Ok(l);
        }
        if let Tok::Cmp(op) = self.tok {
            self.advance()?;
            let r = self.additive()?;
            return Ok(binary(op, l, self.need_expr(r)?));
        }
        if self.at_word("starts") {
            self.advance()?;
            self.expect_word("with")?;
            let r = match &self.tok {
                Tok::Str(s) => item(Kind::String(s.clone())),
                Tok::Var(s) => item(Kind::Variable(s.clone())),
                _ => return self.error(),
            };
            self.advance()?;
            return Ok(binary(Op::StartsWith, l, r));
        }
        if self.at_word("like_regex") {
            self.advance()?;
            let pattern = self.string()?;
            let flags = if self.at_word("flag") {
                self.advance()?;
                self.string()?
            } else {
                String::new()
            };
            return like_regex(l, pattern, &flags);
        }
        Ok(l)
    }

    fn additive(&mut self) -> PgResult<Item> {
        let mut l = self.multiplicative()?;
        loop {
            let op = match self.tok {
                Tok::Ch('+') => Op::Add,
                Tok::Ch('-') => Op::Sub,
                _ => return Ok(l),
            };
            if is_predicate(&l) {
                return Ok(l);
            }
            self.advance()?;
            let r = self.multiplicative()?;
            l = binary(op, l, self.need_expr(r)?);
        }
    }

    fn multiplicative(&mut self) -> PgResult<Item> {
        let mut l = self.unary()?;
        loop {
            let op = match self.tok {
                Tok::Ch('*') => Op::Mul,
                Tok::Ch('/') => Op::Div,
                Tok::Ch('%') => Op::Mod,
                _ => return Ok(l),
            };
            if is_predicate(&l) {
                return Ok(l);
            }
            self.advance()?;
            let r = self.unary()?;
            l = binary(op, l, self.need_expr(r)?);
        }
    }

    fn unary(&mut self) -> PgResult<Item> {
        let minus = match self.tok {
            Tok::Ch('+') => false,
            Tok::Ch('-') => true,
            _ => return self.primary(),
        };
        self.nested(|p| {
            p.advance()?;
            let a = p.unary()?;
            Ok(signed(minus, p.need_expr(a)?))
        })
    }

    /// accessor_expr, '(' expr ')', delimited_predicate
    fn primary(&mut self) -> PgResult<Item> {
        let mut head;
        if self.at('(') {
            self.advance()?;
            head = self.or()?;
            self.expect(')')?;
            let accessor = matches!(self.tok, Tok::Ch('.' | '[' | '?'));
            if !accessor {
                if is_predicate(&head) && self.at_word("is") {
                    self.advance()?;
                    self.expect_word("unknown")?;
                    return Ok(item(Kind::IsUnknown(Box::new(head))));
                }
                return Ok(head);
            }
        } else {
            let kind = match &self.tok {
                Tok::Str(s) => Kind::String(s.clone()),
                Tok::Var(s) => Kind::Variable(s.clone()),
                Tok::Numeric(s) | Tok::Int(s) => Kind::Numeric(Numeric::parse(s)?),
                Tok::Ch('$') => Kind::Root,
                Tok::Ch('@') => Kind::Current,
                Tok::Word(_, "null") => Kind::Null,
                Tok::Word(_, "true") => Kind::Bool(true),
                Tok::Word(_, "false") => Kind::Bool(false),
                Tok::Word(_, "last") => Kind::Last,
                Tok::Word(_, "exists") => {
                    self.advance()?;
                    self.expect('(')?;
                    let e = self.or()?;
                    let e = self.need_expr(e)?;
                    self.expect(')')?;
                    return Ok(item(Kind::Exists(Box::new(e))));
                }
                _ => return self.error(),
            };
            self.advance()?;
            head = item(kind);
        }
        loop {
            match self.tok {
                Tok::Ch('.') => {
                    self.advance()?;
                    let a = self.after_dot()?;
                    append(&mut head, a);
                }
                Tok::Ch('[') => {
                    let a = self.array_accessor()?;
                    append(&mut head, a);
                }
                Tok::Ch('?') => {
                    self.advance()?;
                    self.expect('(')?;
                    let p = self.or()?;
                    let p = self.need_predicate(p)?;
                    self.expect(')')?;
                    append(&mut head, item(Kind::Filter(Box::new(p))));
                }
                _ => return Ok(head),
            }
        }
    }

    fn array_accessor(&mut self) -> PgResult<Item> {
        self.expect('[')?;
        if self.eat('*')? {
            self.expect(']')?;
            return Ok(item(Kind::AnyArray));
        }
        let mut list = vec![];
        loop {
            let from = self.index_expr()?;
            let to = if self.at_word("to") {
                self.advance()?;
                Some(self.index_expr()?)
            } else {
                None
            };
            list.push((from, to));
            if !self.eat(',')? {
                break;
            }
        }
        self.expect(']')?;
        Ok(item(Kind::IndexArray(list)))
    }

    fn index_expr(&mut self) -> PgResult<Item> {
        let e = self.nested(|p| p.additive())?;
        self.need_expr(e)
    }

    /// any_level
    fn any_level(&mut self) -> PgResult<u32> {
        let v = match &self.tok {
            Tok::Int(s) => super::numutils::pg_strtoint32(s)? as u32,
            Tok::Word(_, "last") => ANY_LAST,
            _ => return self.error(),
        };
        self.advance()?;
        Ok(v)
    }

    /// The accessor_ops that start with a dot
    fn after_dot(&mut self) -> PgResult<Item> {
        match self.tok.clone() {
            Tok::Ch('*') => {
                self.advance()?;
                Ok(item(Kind::AnyKey))
            }
            Tok::Any => {
                self.advance()?;
                if !self.eat('{')? {
                    return Ok(item(Kind::Any(0, ANY_LAST)));
                }
                let first = self.any_level()?;
                let last = if self.at_word("to") {
                    self.advance()?;
                    self.any_level()?
                } else {
                    first
                };
                self.expect('}')?;
                Ok(item(Kind::Any(first, last)))
            }
            Tok::Ident(s) | Tok::Str(s) => {
                self.advance()?;
                Ok(item(Kind::Key(s)))
            }
            Tok::Word(s, w) => {
                self.advance()?;
                match METHODS.iter().find(|m| m.0 == w) {
                    Some((_, m)) if self.at('(') => {
                        self.advance()?;
                        let args = self.method_args(*m)?;
                        self.expect(')')?;
                        if args.len() > 2 {
                            return Err(bad_syntax(".decimal() can only have an optional precision[,scale]."));
                        }
                        Ok(item(Kind::Method(*m, args)))
                    }
                    _ => Ok(item(Kind::Key(s))),
                }
            }
            _ => self.error(),
        }
    }

    fn string(&mut self) -> PgResult<String> {
        match self.tok.clone() {
            Tok::Str(s) => {
                self.advance()?;
                Ok(s)
            }
            _ => self.error(),
        }
    }

    fn str_elem(&mut self) -> PgResult<Item> {
        Ok(item(Kind::String(self.string()?)))
    }

    /// int_elem; uint_elem when no sign can come
    fn int_elem(&mut self, sign: bool) -> PgResult<Item> {
        let mut minus = false;
        if sign && matches!(self.tok, Tok::Ch('+' | '-')) {
            minus = self.advance()? == Tok::Ch('-');
        }
        let Tok::Int(s) = &self.tok else { return self.error() };
        let n = Numeric::parse(s)?;
        self.advance()?;
        Ok(signed(minus, item(Kind::Numeric(n))))
    }

    fn method_args(&mut self, m: Method) -> PgResult<Vec<Item>> {
        let empty = self.at(')');
        Ok(match m {
            Method::Decimal if !empty => {
                let mut v = vec![self.int_elem(true)?];
                while self.eat(',')? {
                    v.push(self.int_elem(true)?);
                }
                v
            }
            Method::Time | Method::TimeTz | Method::Timestamp | Method::TimestampTz if !empty => vec![self.int_elem(false)?],
            Method::Datetime | Method::Ltrim | Method::Rtrim | Method::Btrim if !empty => vec![self.str_elem()?],
            Method::Replace | Method::SplitPart => {
                let a = self.str_elem()?;
                self.expect(',')?;
                vec![a, if m == Method::Replace { self.str_elem()? } else { self.int_elem(true)? }]
            }
            _ => vec![],
        })
    }
}

/// makeItemLikeRegex()
fn like_regex(expr: Item, pattern: String, flag_text: &str) -> PgResult<Item> {
    let mut flags = 0;
    for c in flag_text.chars() {
        flags |= match c {
            'i' => JSP_REGEX_ICASE,
            's' => JSP_REGEX_DOTALL,
            'm' => JSP_REGEX_MLINE,
            'x' => JSP_REGEX_WSPACE,
            'q' => JSP_REGEX_QUOTE,
            c => return Err(bad_syntax(format!("Unrecognized flag character \"{c}\" in LIKE_REGEX predicate."))),
        };
    }
    regexp::compile_and_cache(&pattern, convert_regex_flags(flags)?)?;
    Ok(item(Kind::LikeRegex { expr: Box::new(expr), pattern, flags }))
}

/// jspConvertRegexFlags()
pub fn convert_regex_flags(xflags: u32) -> PgResult<u32> {
    let icase = if xflags & JSP_REGEX_ICASE != 0 { REG_ICASE } else { 0 };
    if xflags & JSP_REGEX_QUOTE != 0 {
        return Ok(REG_QUOTE | icase);
    }
    let mut c = REG_ADVANCED | icase;
    // dot and negated brackets match a newline only with DOTALL
    if xflags & JSP_REGEX_DOTALL == 0 {
        c |= REG_NLSTOP;
    }
    if xflags & JSP_REGEX_MLINE != 0 {
        c |= REG_NLANCH;
    }
    if xflags & JSP_REGEX_WSPACE != 0 {
        return Err(PgError::new(code::FEATURE_NOT_SUPPORTED, "XQuery \"x\" flag (expanded regular expressions) is not implemented"));
    }
    Ok(c)
}

/// The checks of flattenJsonPathParseItem()
fn check(i: &Item, nesting: u32, in_subscript: bool) -> PgResult<()> {
    let arg = |a: &Item| check(a, nesting, in_subscript);
    match &i.kind {
        Kind::Binary(_, l, r) => {
            arg(l)?;
            arg(r)?;
        }
        Kind::LikeRegex { expr: a, .. } | Kind::Not(a) | Kind::IsUnknown(a) | Kind::Exists(a) | Kind::Plus(a) | Kind::Minus(a) => arg(a)?,
        Kind::Filter(a) => check(a, nesting + 1, in_subscript)?,
        Kind::Method(_, args) => args.iter().try_for_each(arg)?,
        Kind::Current if nesting == 0 => return Err(PgError::new(code::SYNTAX_ERROR, "@ is not allowed in root expressions")),
        Kind::Last if !in_subscript => return Err(PgError::new(code::SYNTAX_ERROR, "LAST is allowed only in array subscripts")),
        Kind::IndexArray(v) => {
            for (from, to) in v {
                check(from, nesting, true)?;
                if let Some(to) = to {
                    check(to, nesting, true)?;
                }
            }
        }
        _ => {}
    }
    match &i.next {
        Some(n) => check(n, nesting, in_subscript),
        None => Ok(()),
    }
}

/// jsonPathFromCstring()
pub fn parse(src: &str) -> PgResult<JsonPath> {
    let mut p = Parser { lex: Lexer { src, pos: 0, text: String::new() }, tok: Tok::Eof, depth: 0 };
    p.advance()?;
    if p.tok == Tok::Eof {
        return Err(PgError::new(code::INVALID_TEXT_REPRESENTATION, format!("invalid input syntax for type jsonpath: \"{src}\"")));
    }
    let mut lax = true;
    if p.at_word("strict") || p.at_word("lax") {
        lax = p.at_word("lax");
        p.advance()?;
    }
    let expr = p.or()?;
    if p.tok != Tok::Eof {
        return p.error();
    }
    check(&expr, 0, false)?;
    Ok(JsonPath { lax, expr })
}

/// jsonpath_in()
pub fn jsonpath_in(src: &str) -> PgResult<crate::types::Datum> {
    Ok(crate::types::Datum::JsonPath(Arc::new(parse(src)?)))
}

// ----------------------------------------------------------------------
// Output (jsonPathToCstring)
// ----------------------------------------------------------------------

/// operationPriority()
fn priority(k: &Kind) -> u32 {
    match k {
        Kind::Binary(op, ..) => match op {
            Op::Or => 0,
            Op::And => 1,
            Op::Add | Op::Sub => 3,
            Op::Mul | Op::Div | Op::Mod => 4,
            _ => 2,
        },
        Kind::Plus(_) | Kind::Minus(_) => 5,
        _ => 6,
    }
}

impl std::fmt::Display for JsonPath {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.text(false))
    }
}

impl JsonPath {
    /// A text that reads back as the same path
    pub fn to_stored(&self) -> String {
        self.text(true)
    }

    fn text(&self, exact: bool) -> String {
        let mut out = String::new();
        if !self.lax {
            out.push_str("strict ");
        }
        print(&mut out, &self.expr, false, true, exact);
        out
    }
}

/// printJsonPathItem()
/// `exact`: with all parentheses that are needed to read it back
fn print(out: &mut String, v: &Item, in_key: bool, brackets: bool, exact: bool) {
    let arg = |out: &mut String, a: &Item| print(out, a, false, priority(&a.kind) <= priority(&v.kind), exact);
    let plain = |out: &mut String, a: &Item| print(out, a, false, false, exact);
    let operator = matches!(v.kind, Kind::Binary(..) | Kind::Plus(_) | Kind::Minus(_) | Kind::LikeRegex { .. });
    let group = exact && v.next.is_some() && !(operator && brackets) && (operator || matches!(v.kind, Kind::Not(_) | Kind::IsUnknown(_) | Kind::Exists(_)));
    if group {
        out.push('(');
    }
    let open = |out: &mut String| if brackets { out.push('(') };
    let close = |out: &mut String| if brackets { out.push(')') };
    match &v.kind {
        Kind::Null => out.push_str("null"),
        Kind::String(s) => escape_json(out, s),
        Kind::Numeric(n) if v.next.is_some() => _ = write!(out, "({n})"),
        Kind::Numeric(n) => _ = write!(out, "{n}"),
        Kind::Bool(b) => _ = write!(out, "{b}"),
        Kind::Binary(op, l, r) => {
            open(out);
            arg(out, l);
            _ = write!(out, " {} ", op.name());
            arg(out, r);
            close(out);
        }
        Kind::Not(a) => {
            out.push_str("!(");
            plain(out, a);
            out.push(')');
        }
        Kind::IsUnknown(a) => {
            out.push('(');
            plain(out, a);
            out.push_str(") is unknown");
        }
        Kind::Plus(a) | Kind::Minus(a) => {
            open(out);
            out.push(if matches!(v.kind, Kind::Plus(_)) { '+' } else { '-' });
            arg(out, a);
            close(out);
        }
        Kind::AnyArray => out.push_str("[*]"),
        Kind::AnyKey => out.push_str(if in_key { ".*" } else { "*" }),
        Kind::IndexArray(list) => {
            out.push('[');
            for (i, (from, to)) in list.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                plain(out, from);
                if let Some(to) = to {
                    out.push_str(" to ");
                    plain(out, to);
                }
            }
            out.push(']');
        }
        Kind::Any(first, last) => {
            if in_key {
                out.push('.');
            }
            let level = |l: u32| if l == ANY_LAST { "last".to_string() } else { l.to_string() };
            _ = match (*first, *last) {
                (0, ANY_LAST) => write!(out, "**"),
                (f, l) if f == l => write!(out, "**{{{}}}", level(f)),
                (f, l) => write!(out, "**{{{} to {}}}", level(f), level(l)),
            };
        }
        Kind::Key(s) => {
            if in_key {
                out.push('.');
            }
            escape_json(out, s);
        }
        Kind::Current => out.push('@'),
        Kind::Root => out.push('$'),
        Kind::Last => out.push_str("last"),
        Kind::Variable(s) => {
            out.push('$');
            escape_json(out, s);
        }
        Kind::Filter(a) => {
            out.push_str("?(");
            plain(out, a);
            out.push(')');
        }
        Kind::Exists(a) => {
            out.push_str("exists (");
            plain(out, a);
            out.push(')');
        }
        Kind::LikeRegex { expr, pattern, flags } => {
            open(out);
            arg(out, expr);
            out.push_str(" like_regex ");
            escape_json(out, pattern);
            if *flags != 0 {
                out.push_str(" flag \"");
                for (bit, c) in [(JSP_REGEX_ICASE, 'i'), (JSP_REGEX_DOTALL, 's'), (JSP_REGEX_MLINE, 'm'), (JSP_REGEX_WSPACE, 'x'), (JSP_REGEX_QUOTE, 'q')] {
                    if flags & bit != 0 {
                        out.push(c);
                    }
                }
                out.push('"');
            }
            close(out);
        }
        Kind::Method(m, args) => {
            _ = write!(out, ".{}(", m.name());
            for (i, a) in args.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                plain(out, a);
            }
            out.push(')');
        }
    }
    if group {
        out.push(')');
    }
    if let Some(n) = &v.next {
        print(out, n, true, true, exact);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn printed_and_stored() {
        // the input, jsonpath_out(), and what is stored if it differs
        for (src, out, stored) in [
            ("$.a[*] ? (@.b > 1).c", "$.\"a\"[*]?(@.\"b\" > 1).\"c\"", None),
            ("1 == ($.a % 0x1F).string()", "(1 == $.\"a\" % 31.string())", Some("(1 == ($.\"a\" % 31).string())")),
            ("strict (!($ == 1)).type()", "strict !($ == 1).type()", Some("strict (!($ == 1)).type()")),
            ("(-1).type()", "(-1).type()", None),
            ("-$.a", "(-$.\"a\")", None),
            ("$.** {2 to last}", "$.**{2 to last}", None),
        ] {
            let p = parse(src).unwrap();
            assert_eq!(p.to_string(), out);
            assert_eq!(p.to_stored(), stored.unwrap_or(out));
            assert_eq!(parse(&p.to_stored()).unwrap(), p, "{src}");
        }
    }

    #[test]
    fn errors() {
        for (src, message) in [
            ("", "invalid input syntax for type jsonpath: \"\""),
            ("$ ? (@.a", "syntax error at end of jsonpath input"),
            ("@ + 1", "@ is not allowed in root expressions"),
            ("$[1].last + last", "LAST is allowed only in array subscripts"),
            ("1a", "trailing junk after numeric literal at or near \"1a\" of jsonpath input"),
            ("\"abc", "unterminated quoted string at end of jsonpath input"),
        ] {
            assert_eq!(parse(src).unwrap_err().message, message, "{src}");
        }
    }
}
