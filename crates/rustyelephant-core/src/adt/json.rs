//! json and jsonb: port of src/common/jsonapi.c (lexer, parser and error
//! reports) and src/backend/utils/adt/json.c, jsonb.c, jsonb_util.c,
//! jsonb_op.c and jsonfuncs.c (PostgreSQL 19.0).
//!
//! json is its input text, validated. jsonb is a tree whose object keys are
//! sorted by length, then bytes, without duplicates (the last one wins), as
//! in jsonb_util.c. The binary format of jsonb.h is not used: the tree is
//! what the executor holds and storage/codec.rs writes.
//!
//! Portions Copyright (c) 1996-2026, PostgreSQL Global Development Group
//! Portions Copyright (c) 1994, Regents of the University of California

use std::cmp::Ordering;
use std::sync::Arc;

use crate::error::{PgError, PgResult, code};
use crate::numeric::Numeric;
use crate::exec::ExecCtx;
use crate::types::{ArrayVal, DataType, Datum, RecordVal};

// ----------------------------------------------------------------------
// jsonapi.c: the lexer and the recursive descent parser
// ----------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
pub enum JVal {
    Null,
    Bool(bool),
    /// a number, as written
    Num,
    /// a string, de-escaped (empty when parsed without need_escapes)
    Str(String),
    Arr(Vec<JNode>),
    Obj(Vec<(String, JNode)>),
}

/// A json value and the part of the input text it was read from
#[derive(Debug, Clone, PartialEq)]
pub struct JNode {
    pub v: JVal,
    start: usize,
    end: usize,
}

impl JNode {
    pub(crate) fn raw<'a>(&self, src: &'a str) -> &'a str {
        &src[self.start..self.end]
    }
    /// The value as ->> gives it: strings de-escaped, null as NULL
    fn text(&self, src: &str) -> Datum {
        match &self.v {
            JVal::Null => Datum::Null,
            JVal::Str(s) => Datum::Text(s.clone()),
            _ => Datum::Text(self.raw(src).to_string()),
        }
    }
    fn json(&self, src: &str) -> Datum {
        Datum::Text(self.raw(src).to_string())
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Tok {
    Invalid,
    Str,
    Num,
    ObjStart,
    ObjEnd,
    ArrStart,
    ArrEnd,
    Comma,
    Colon,
    True,
    False,
    Null,
    End,
}

#[derive(Debug, Clone, Copy)]
enum JErr {
    EscapingInvalid,
    EscapingRequired,
    /// "Expected ..., but found": the text before "but found"
    Expected(&'static str),
    More,
    InvalidToken,
    CodePointZero,
    EscapeFormat,
    HighSurrogate,
    LowSurrogate,
}

struct Lex<'a> {
    src: &'a str,
    b: &'a [u8],
    need_escapes: bool,
    /// start of the current token; None at the end of the input
    start: Option<usize>,
    term: usize,
    line: usize,
    line_start: usize,
    tok: Tok,
    strval: String,
}

fn alnum(c: u8) -> bool {
    c.is_ascii_alphanumeric() || c == b'_' || c >= 0x80
}

impl<'a> Lex<'a> {
    fn new(src: &'a str, need_escapes: bool) -> Self {
        Lex { src, b: src.as_bytes(), need_escapes, start: Some(0), term: 0, line: 1, line_start: 0, tok: Tok::Invalid, strval: String::new() }
    }

    /// json_errsave_error() with json_errdetail() and report_json_context()
    fn error(&self, e: JErr) -> PgError {
        let token = self.start.map(|s| String::from_utf8_lossy(&self.b[s..self.term.max(s)]).into_owned()).unwrap_or_default();
        let detail = match e {
            JErr::EscapingInvalid => format!("Escape sequence \"\\{token}\" is invalid."),
            JErr::EscapingRequired => format!("Character with value 0x{:02x} must be escaped.", self.b.get(self.term).copied().unwrap_or(0)),
            JErr::Expected(what) => format!("Expected {what}, but found \"{token}\"."),
            JErr::More => "The input string ended unexpectedly.".into(),
            JErr::InvalidToken => format!("Token \"{token}\" is invalid."),
            JErr::CodePointZero => "\\u0000 cannot be converted to text.".into(),
            JErr::EscapeFormat => "\"\\u\" must be followed by four hexadecimal digits.".into(),
            JErr::HighSurrogate => "Unicode high surrogate must not follow a high surrogate.".into(),
            JErr::LowSurrogate => "Unicode low surrogate must follow a high surrogate.".into(),
        };
        let err = if matches!(e, JErr::CodePointZero) {
            PgError::new(code::UNTRANSLATABLE_CHARACTER, "unsupported Unicode escape sequence")
        } else {
            PgError::new(code::INVALID_TEXT_REPRESENTATION, "invalid input syntax for type json")
        };
        // report_json_context(): the last 50 bytes of the line up to the error
        let end = self.term;
        let mut from = self.line_start;
        while end - from >= 50 {
            from += self.src[from..].chars().next().map_or(1, |c| c.len_utf8());
        }
        if from - self.line_start <= 3 {
            from = self.line_start;
        }
        let prefix = if from > self.line_start { "..." } else { "" };
        let suffix = if self.tok != Tok::End && end < self.b.len() && self.b[end] != b'\n' && self.b[end] != b'\r' { "..." } else { "" };
        let ctx = String::from_utf8_lossy(&self.b[from..end]);
        err.with_detail(detail).with_context(format!("JSON data, line {}: {prefix}{ctx}{suffix}", self.line))
    }

    /// report_parse_error()
    fn unexpected(&self, what: &'static str) -> PgError {
        if self.start.is_none() || self.tok == Tok::End { self.error(JErr::More) } else { self.error(JErr::Expected(what)) }
    }

    /// json_lex()
    fn next(&mut self) -> PgResult<()> {
        let mut s = self.term;
        while s < self.b.len() && matches!(self.b[s], b' ' | b'\t' | b'\n' | b'\r') {
            if self.b[s] == b'\n' {
                self.line += 1;
                self.line_start = s + 1;
            }
            s += 1;
        }
        self.start = Some(s);
        let Some(&c) = self.b.get(s) else {
            self.start = None;
            self.term = s;
            self.tok = Tok::End;
            return Ok(());
        };
        let punct = match c {
            b'{' => Some(Tok::ObjStart),
            b'}' => Some(Tok::ObjEnd),
            b'[' => Some(Tok::ArrStart),
            b']' => Some(Tok::ArrEnd),
            b',' => Some(Tok::Comma),
            b':' => Some(Tok::Colon),
            _ => None,
        };
        if let Some(t) = punct {
            self.term = s + 1;
            self.tok = t;
            return Ok(());
        }
        match c {
            b'"' => {
                self.string()?;
                self.tok = Tok::Str;
            }
            b'-' => self.number(s + 1)?,
            b'0'..=b'9' => self.number(s)?,
            _ => {
                let mut p = s;
                while p < self.b.len() && alnum(self.b[p]) {
                    p += 1;
                }
                if p == s {
                    self.term = s + 1;
                    return Err(self.error(JErr::InvalidToken));
                }
                self.term = p;
                self.tok = match &self.b[s..p] {
                    b"true" => Tok::True,
                    b"false" => Tok::False,
                    b"null" => Tok::Null,
                    _ => return Err(self.error(JErr::InvalidToken)),
                };
            }
        }
        Ok(())
    }

    /// json_lex_number(): `s` is after the minus sign
    fn number(&mut self, mut s: usize) -> PgResult<()> {
        let b = self.b;
        let digit = |i: usize| b.get(i).is_some_and(|c| c.is_ascii_digit());
        let mut error = false;
        if b.get(s) == Some(&b'0') {
            s += 1;
        } else if digit(s) {
            while digit(s) {
                s += 1;
            }
        } else {
            error = true;
        }
        if b.get(s) == Some(&b'.') {
            s += 1;
            error |= !digit(s);
            while digit(s) {
                s += 1;
            }
        }
        if matches!(b.get(s), Some(b'e' | b'E')) {
            s += 1;
            if matches!(b.get(s), Some(b'+' | b'-')) {
                s += 1;
            }
            error |= !digit(s);
            while digit(s) {
                s += 1;
            }
        }
        // trailing garbage is part of the token in the report
        while b.get(s).is_some_and(|c| alnum(*c)) {
            s += 1;
            error = true;
        }
        self.term = s;
        if error {
            return Err(self.error(JErr::InvalidToken));
        }
        self.tok = Tok::Num;
        Ok(())
    }

    fn fail_at_char_end(&mut self, s: usize, e: JErr) -> PgError {
        let n = self.src.get(s..).and_then(|r| r.chars().next()).map_or(1, |c| c.len_utf8());
        self.term = (s + n).min(self.b.len());
        self.error(e)
    }

    /// json_lex_string()
    fn string(&mut self) -> PgResult<()> {
        self.strval.clear();
        let end = self.b.len();
        let mut s = self.start.unwrap();
        let mut hi: Option<u32> = None;
        loop {
            s += 1;
            if s >= end {
                self.term = s.min(end);
                return Err(self.error(JErr::InvalidToken));
            }
            match self.b[s] {
                b'"' => break,
                b'\\' => {
                    s += 1;
                    if s >= end {
                        self.term = end;
                        return Err(self.error(JErr::InvalidToken));
                    }
                    if self.b[s] == b'u' {
                        let mut ch = 0u32;
                        for _ in 0..4 {
                            s += 1;
                            if s >= end {
                                self.term = end;
                                return Err(self.error(JErr::InvalidToken));
                            }
                            match (self.b[s] as char).to_digit(16) {
                                Some(d) => ch = ch * 16 + d,
                                None => return Err(self.fail_at_char_end(s, JErr::EscapeFormat)),
                            }
                        }
                        if !self.need_escapes {
                            continue;
                        }
                        if (0xD800..0xDC00).contains(&ch) {
                            if hi.is_some() {
                                return Err(self.fail_at_char_end(s, JErr::HighSurrogate));
                            }
                            hi = Some(ch);
                            continue;
                        }
                        if (0xDC00..0xE000).contains(&ch) {
                            let Some(h) = hi.take() else { return Err(self.fail_at_char_end(s, JErr::LowSurrogate)) };
                            ch = 0x10000 + ((h & 0x3FF) << 10) + (ch & 0x3FF);
                        }
                        if hi.is_some() {
                            return Err(self.fail_at_char_end(s, JErr::LowSurrogate));
                        }
                        if ch == 0 {
                            return Err(self.fail_at_char_end(s, JErr::CodePointZero));
                        }
                        self.strval.push(char::from_u32(ch).unwrap_or('\u{FFFD}'));
                    } else {
                        if self.need_escapes && hi.is_some() {
                            return Err(self.fail_at_char_end(s, JErr::LowSurrogate));
                        }
                        let c = match self.b[s] {
                            c @ (b'"' | b'\\' | b'/') => c as char,
                            b'b' => '\u{8}',
                            b'f' => '\u{c}',
                            b'n' => '\n',
                            b'r' => '\r',
                            b't' => '\t',
                            _ => {
                                // report just the escape sequence
                                self.start = Some(s);
                                return Err(self.fail_at_char_end(s, JErr::EscapingInvalid));
                            }
                        };
                        if self.need_escapes {
                            self.strval.push(c);
                        }
                    }
                }
                _ => {
                    if hi.is_some() {
                        return Err(self.fail_at_char_end(s, JErr::LowSurrogate));
                    }
                    let mut p = s;
                    while p < end && self.b[p] != b'\\' && self.b[p] != b'"' {
                        if self.b[p] <= 31 {
                            self.term = p;
                            return Err(self.error(JErr::EscapingRequired));
                        }
                        p += 1;
                    }
                    if self.need_escapes {
                        self.strval.push_str(&self.src[s..p]);
                    }
                    s = p - 1;
                }
            }
        }
        self.term = s + 1;
        if hi.is_some() {
            return Err(self.error(JErr::LowSurrogate));
        }
        Ok(())
    }

    /// parse_scalar(), parse_object(), parse_array(): the value starting at
    /// the current token
    fn value(&mut self) -> PgResult<JNode> {
        crate::stack::check_stack_depth()?;
        let start = self.start.unwrap_or(self.b.len());
        let v = match self.tok {
            Tok::Str => JVal::Str(std::mem::take(&mut self.strval)),
            Tok::Num => JVal::Num,
            Tok::True => JVal::Bool(true),
            Tok::False => JVal::Bool(false),
            Tok::Null => JVal::Null,
            Tok::ObjStart => {
                let mut fields = Vec::new();
                self.next()?;
                match self.tok {
                    Tok::ObjEnd => {}
                    Tok::Str => loop {
                        if self.tok != Tok::Str {
                            return Err(self.unexpected("string"));
                        }
                        let name = std::mem::take(&mut self.strval);
                        self.next()?;
                        if self.tok != Tok::Colon {
                            return Err(self.unexpected("\":\""));
                        }
                        self.next()?;
                        fields.push((name, self.value()?));
                        match self.tok {
                            Tok::Comma => self.next()?,
                            Tok::ObjEnd => break,
                            _ => return Err(self.unexpected("\",\" or \"}\"")),
                        }
                    },
                    _ => return Err(self.unexpected("string or \"}\"")),
                }
                JVal::Obj(fields)
            }
            Tok::ArrStart => {
                let mut items = Vec::new();
                self.next()?;
                if self.tok != Tok::ArrEnd {
                    loop {
                        items.push(self.value()?);
                        match self.tok {
                            Tok::Comma => self.next()?,
                            Tok::ArrEnd => break,
                            _ => return Err(self.unexpected("\",\" or \"]\"")),
                        }
                    }
                }
                JVal::Arr(items)
            }
            _ => return Err(self.unexpected("JSON value")),
        };
        let end = self.term;
        self.next()?;
        Ok(JNode { v, start, end })
    }
}

/// What JsonSemAction is told of
pub enum Event<'a> {
    ObjectStart,
    ObjectEnd,
    ArrayStart,
    ArrayEnd,
    Element { null: bool },
    Field(&'a str),
    Scalar(&'a str),
}

impl Lex<'_> {
    /// parse_scalar(), parse_object(), parse_array(), with these actions
    fn value_events(&mut self, f: &mut dyn FnMut(Event) -> PgResult<()>) -> PgResult<()> {
        crate::stack::check_stack_depth()?;
        match self.tok {
            Tok::Str => {
                let s = std::mem::take(&mut self.strval);
                self.next()?;
                f(Event::Scalar(&s))
            }
            Tok::Num | Tok::True | Tok::False | Tok::Null => {
                let s = &self.src[self.start.unwrap_or(self.term)..self.term];
                self.next()?;
                f(Event::Scalar(s))
            }
            Tok::ObjStart => {
                f(Event::ObjectStart)?;
                self.next()?;
                if self.tok != Tok::ObjEnd {
                    loop {
                        if self.tok != Tok::Str {
                            return Err(self.unexpected("string"));
                        }
                        let name = std::mem::take(&mut self.strval);
                        self.next()?;
                        if self.tok != Tok::Colon {
                            return Err(self.unexpected("\":\""));
                        }
                        self.next()?;
                        f(Event::Field(&name))?;
                        self.value_events(f)?;
                        match self.tok {
                            Tok::Comma => self.next()?,
                            Tok::ObjEnd => break,
                            _ => return Err(self.unexpected("\",\" or \"}\"")),
                        }
                    }
                }
                self.next()?;
                f(Event::ObjectEnd)
            }
            Tok::ArrStart => {
                f(Event::ArrayStart)?;
                self.next()?;
                if self.tok != Tok::ArrEnd {
                    loop {
                        f(Event::Element { null: self.tok == Tok::Null })?;
                        self.value_events(f)?;
                        match self.tok {
                            Tok::Comma => self.next()?,
                            Tok::ArrEnd => break,
                            _ => return Err(self.unexpected("\",\" or \"]\"")),
                        }
                    }
                }
                self.next()?;
                f(Event::ArrayEnd)
            }
            _ => Err(self.unexpected("JSON value")),
        }
    }
}

/// pg_parse_json() with actions, in the order of the text
pub fn events(src: &str, f: &mut dyn FnMut(Event) -> PgResult<()>) -> PgResult<()> {
    let mut lex = Lex::new(src, true);
    lex.next()?;
    lex.value_events(f)?;
    if lex.tok == Tok::End { Ok(()) } else { Err(lex.unexpected("end of input")) }
}

/// pg_parse_json(); need_escapes: strings are de-escaped, which makes
/// \u0000 and bad surrogate pairs errors
pub fn parse(src: &str, need_escapes: bool) -> PgResult<JNode> {
    let mut lex = Lex::new(src, need_escapes);
    lex.next()?;
    let n = lex.value()?;
    if lex.tok != Tok::End {
        return Err(lex.unexpected("end of input"));
    }
    Ok(n)
}

/// json_in(): the text, if it is valid
pub fn json_in(s: &str) -> PgResult<Datum> {
    parse(s, false)?;
    Ok(Datum::Text(s.to_string()))
}

/// escape_json()
pub fn escape_json(out: &mut String, s: &str) {
    out.push('"');
    for c in s.chars() {
        match c {
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
}

// ----------------------------------------------------------------------
// jsonb
// ----------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
pub enum Jb {
    Null,
    Str(String),
    Num(Numeric),
    Bool(bool),
    Arr(Vec<Jb>),
    /// sorted by key length, then key bytes; no duplicates
    Obj(Vec<(String, Jb)>),
}

fn key_cmp(a: &str, b: &str) -> Ordering {
    a.len().cmp(&b.len()).then_with(|| a.as_bytes().cmp(b.as_bytes()))
}

/// uniqueifyJsonbObject(): sort the pairs; the last of equal keys wins
fn object(mut pairs: Vec<(String, Jb)>) -> Jb {
    pairs.sort_by(|a, b| key_cmp(&a.0, &b.0));
    let mut out: Vec<(String, Jb)> = Vec::with_capacity(pairs.len());
    for p in pairs {
        match out.last_mut() {
            Some(l) if l.0 == p.0 => *l = p,
            _ => out.push(p),
        }
    }
    Jb::Obj(out)
}

pub fn datum(j: Jb) -> Datum {
    Datum::Jsonb(Arc::new(j))
}

/// jsonb_in()
pub fn jsonb_in(s: &str) -> PgResult<Jb> {
    fn conv(n: JNode, src: &str) -> PgResult<Jb> {
        Ok(match n.v {
            JVal::Null => Jb::Null,
            JVal::Bool(b) => Jb::Bool(b),
            JVal::Num => Jb::Num(Numeric::parse(&src[n.start..n.end])?),
            JVal::Str(s) => Jb::Str(s),
            JVal::Arr(v) => Jb::Arr(v.into_iter().map(|x| conv(x, src)).collect::<PgResult<_>>()?),
            JVal::Obj(v) => object(v.into_iter().map(|(k, x)| Ok((k, conv(x, src)?))).collect::<PgResult<_>>()?),
        })
    }
    conv(parse(s, true)?, s)
}

impl Jb {
    fn rank(&self) -> u8 {
        match self {
            Jb::Null => 0,
            Jb::Str(_) => 1,
            Jb::Num(_) => 2,
            Jb::Bool(_) => 3,
            Jb::Arr(_) => 4,
            Jb::Obj(_) => 5,
        }
    }

    pub fn is_scalar(&self) -> bool {
        self.rank() < 4
    }

    pub fn get(&self, key: &str) -> Option<&Jb> {
        match self {
            Jb::Obj(p) => p.binary_search_by(|x| key_cmp(&x.0, key)).ok().map(|i| &p[i].1),
            _ => None,
        }
    }

    /// JsonbToCString()
    fn write(&self, out: &mut String, indent: Option<usize>) {
        let nl = |out: &mut String, level: usize| {
            out.push('\n');
            out.extend(std::iter::repeat_n("    ", level));
        };
        match self {
            Jb::Null => out.push_str("null"),
            Jb::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
            Jb::Num(n) => out.push_str(&n.to_string()),
            Jb::Str(s) => escape_json(out, s),
            Jb::Arr(v) => {
                out.push('[');
                for (i, x) in v.iter().enumerate() {
                    if i > 0 {
                        out.push_str(if indent.is_some() { "," } else { ", " });
                    }
                    if let Some(l) = indent {
                        nl(out, l + 1);
                    }
                    x.write(out, indent.map(|l| l + 1));
                }
                if let Some(l) = indent {
                    nl(out, l);
                }
                out.push(']');
            }
            Jb::Obj(p) => {
                out.push('{');
                for (i, (k, x)) in p.iter().enumerate() {
                    if i > 0 {
                        out.push_str(if indent.is_some() { "," } else { ", " });
                    }
                    if let Some(l) = indent {
                        nl(out, l + 1);
                    }
                    escape_json(out, k);
                    out.push_str(": ");
                    x.write(out, indent.map(|l| l + 1));
                }
                if let Some(l) = indent {
                    nl(out, l);
                }
                out.push('}');
            }
        }
    }

    pub fn to_text(&self) -> String {
        let mut s = String::new();
        self.write(&mut s, None);
        s
    }

    pub fn pretty(&self) -> String {
        let mut s = String::new();
        self.write(&mut s, Some(0));
        s
    }

    /// JsonbValueAsText()
    fn as_text(&self) -> Datum {
        match self {
            Jb::Null => Datum::Null,
            Jb::Str(s) => Datum::Text(s.clone()),
            other => Datum::Text(other.to_text()),
        }
    }

    /// The size estimate used for memory accounting
    pub fn size(&self) -> usize {
        std::mem::size_of::<Jb>()
            + match self {
                Jb::Str(s) => s.len(),
                Jb::Arr(v) => v.iter().map(Jb::size).sum(),
                Jb::Obj(p) => p.iter().map(|(k, v)| std::mem::size_of::<String>() + k.len() + v.size()).sum(),
                Jb::Num(_) => 16,
                _ => 0,
            }
    }

    /// The bytes stored for a value
    pub fn encode(&self, out: &mut Vec<u8>) {
        let put = |out: &mut Vec<u8>, b: &[u8]| {
            out.extend_from_slice(&(b.len() as u32).to_le_bytes());
            out.extend_from_slice(b);
        };
        match self {
            Jb::Null => out.push(0),
            Jb::Bool(b) => out.push(1 + *b as u8),
            Jb::Str(s) => {
                out.push(3);
                put(out, s.as_bytes());
            }
            Jb::Num(n) => {
                out.push(4);
                put(out, n.to_string().as_bytes());
            }
            Jb::Arr(v) => {
                out.push(5);
                out.extend_from_slice(&(v.len() as u32).to_le_bytes());
                v.iter().for_each(|x| x.encode(out));
            }
            Jb::Obj(p) => {
                out.push(6);
                out.extend_from_slice(&(p.len() as u32).to_le_bytes());
                for (k, x) in p {
                    put(out, k.as_bytes());
                    x.encode(out);
                }
            }
        }
    }

    pub fn decode(b: &mut &[u8]) -> Option<Jb> {
        fn take<'a>(b: &mut &'a [u8], n: usize) -> Option<&'a [u8]> {
            let (h, t) = b.split_at_checked(n)?;
            *b = t;
            Some(h)
        }
        fn len(b: &mut &[u8]) -> Option<usize> {
            Some(u32::from_le_bytes(take(b, 4)?.try_into().ok()?) as usize)
        }
        fn text(b: &mut &[u8]) -> Option<String> {
            let n = len(b)?;
            String::from_utf8(take(b, n)?.to_vec()).ok()
        }
        Some(match take(b, 1)?[0] {
            0 => Jb::Null,
            1 => Jb::Bool(false),
            2 => Jb::Bool(true),
            3 => Jb::Str(text(b)?),
            4 => Jb::Num(Numeric::parse(&text(b)?).ok()?),
            5 => {
                let n = len(b)?;
                let mut v = Vec::with_capacity(n.min(4096));
                for _ in 0..n {
                    v.push(Jb::decode(b)?);
                }
                Jb::Arr(v)
            }
            6 => {
                let n = len(b)?;
                let mut v = Vec::with_capacity(n.min(4096));
                for _ in 0..n {
                    v.push((text(b)?, Jb::decode(b)?));
                }
                Jb::Obj(v)
            }
            _ => return None,
        })
    }
}

/// compareJsonbContainers() below the root
fn cmp_value(a: &Jb, b: &Jb) -> Ordering {
    match (a, b) {
        (Jb::Null, Jb::Null) => Ordering::Equal,
        (Jb::Str(x), Jb::Str(y)) => x.cmp(y),
        (Jb::Num(x), Jb::Num(y)) => x.cmp(y),
        (Jb::Bool(x), Jb::Bool(y)) => x.cmp(y),
        (Jb::Arr(x), Jb::Arr(y)) => x.len().cmp(&y.len()).then_with(|| x.iter().zip(y).map(|(p, q)| cmp_value(p, q)).find(|o| o.is_ne()).unwrap_or(Ordering::Equal)),
        (Jb::Obj(x), Jb::Obj(y)) => x
            .len()
            .cmp(&y.len())
            .then_with(|| x.iter().zip(y).map(|(p, q)| p.0.cmp(&q.0).then_with(|| cmp_value(&p.1, &q.1))).find(|o| o.is_ne()).unwrap_or(Ordering::Equal)),
        _ => a.rank().cmp(&b.rank()),
    }
}

/// compareJsonbContainers(): a scalar at the root is a one-element "raw
/// scalar" array, so an empty array sorts before every scalar
pub fn cmp(a: &Jb, b: &Jb) -> Ordering {
    match (a, b) {
        (Jb::Arr(v), s) if s.is_scalar() => if v.is_empty() { Ordering::Less } else { Ordering::Greater },
        (s, Jb::Arr(v)) if s.is_scalar() => if v.is_empty() { Ordering::Greater } else { Ordering::Less },
        _ => cmp_value(a, b),
    }
}

/// JsonbDeepContains()
fn deep_contains(a: &Jb, b: &Jb) -> bool {
    match (a, b) {
        (Jb::Obj(x), Jb::Obj(y)) => {
            x.len() >= y.len()
                && y.iter().all(|(k, v)| {
                    a.get(k).is_some_and(|l| {
                        l.is_scalar() == v.is_scalar() && if v.is_scalar() { cmp_value(l, v).is_eq() } else { deep_contains(l, v) }
                    })
                })
        }
        (Jb::Arr(x), Jb::Arr(y)) => y.iter().all(|v| if v.is_scalar() { x.iter().any(|l| cmp_value(l, v).is_eq()) } else { x.iter().any(|l| !l.is_scalar() && deep_contains(l, v)) }),
        _ => false,
    }
}

/// jsonb_contains(): a @> b
pub fn contains(a: &Jb, b: &Jb) -> bool {
    match (a, b) {
        // an array contains a primitive value among its elements
        (Jb::Arr(x), v) if v.is_scalar() => x.iter().any(|l| cmp_value(l, v).is_eq()),
        (x, y) if x.is_scalar() && y.is_scalar() => cmp_value(x, y).is_eq(),
        _ => deep_contains(a, b),
    }
}

/// jsonb_exists(): an object key, an array element or the string itself
fn exists(j: &Jb, key: &str) -> bool {
    match j {
        Jb::Obj(_) => j.get(key).is_some(),
        Jb::Arr(v) => v.iter().any(|x| matches!(x, Jb::Str(s) if s == key)),
        Jb::Str(s) => s == key,
        _ => false,
    }
}

// ----------------------------------------------------------------------
// SQL values to json (json_categorize_type, datum_to_json_internal)
// ----------------------------------------------------------------------

enum Cat<'a> {
    Bool,
    Numeric,
    DateTime,
    Json,
    Jsonb,
    Array(&'a ArrayVal),
    Composite(&'a RecordVal),
    Other,
}

/// json_categorize_type(): arrays and records describe themselves
fn categorize<'a>(d: &'a Datum, ty: &DataType) -> Cat<'a> {
    let ty = &crate::pgtype::base_type(ty);
    match (d, ty) {
        (Datum::Array(a), _) => Cat::Array(a),
        (Datum::Record(r), _) => Cat::Composite(r),
        (Datum::Bool(_), _) => Cat::Bool,
        (Datum::Int2(_) | Datum::Int4(_) | Datum::Int8(_) | Datum::Float4(_) | Datum::Float8(_) | Datum::Numeric(_), _) => Cat::Numeric,
        (Datum::Date(_) | Datum::Timestamp(_) | Datum::TimestampTz(_), _) => Cat::DateTime,
        (Datum::Jsonb(_), _) => Cat::Jsonb,
        (_, DataType::Json) => Cat::Json,
        _ => Cat::Other,
    }
}

/// json is written as an array or an object (its category puts a line
/// feed between json_agg()'s elements)
pub fn is_container_type(ty: &DataType) -> bool {
    let ty = &crate::pgtype::base_type(ty);
    ty.is_array() || matches!(ty, DataType::Record | DataType::Composite(_))
}

fn elem_type(a: &ArrayVal, ty: &DataType) -> DataType {
    match ty {
        DataType::Array(e) => (**e).clone(),
        _ => DataType::from_oid(a.elem_oid).unwrap_or(DataType::Text),
    }
}

/// JsonEncodeDateTime(): ISO 8601 with a T, and a zone with minutes
fn encode_datetime(d: &Datum) -> String {
    use crate::adt::datetime::DateStyle::Xsd;
    use crate::datetime as dt;
    let order = Default::default();
    match d {
        Datum::Date(v) => dt::date_out_as(*v, Xsd, order),
        Datum::Timestamp(v) => dt::timestamp_out_as(*v, Xsd, order),
        Datum::TimestampTz(v) => dt::timestamptz_out_as(*v, Xsd, order),
        d => d.to_text().unwrap_or_default(),
    }
}

/// Is the text a valid JSON number? (NaN and Infinity are not)
fn valid_number(s: &str) -> bool {
    s.bytes().last().is_some_and(|c| c.is_ascii_digit()) && !s.contains(|c: char| c.is_ascii_alphabetic() && c != 'e')
}

/// datum_to_json_internal(); `pretty`: use_line_feeds for the outer level
pub fn to_json(out: &mut String, d: &Datum, ty: &DataType, pretty: bool) -> PgResult<()> {
    crate::stack::check_stack_depth()?;
    let sep = if pretty { ",\n " } else { "," };
    if d.is_null() {
        out.push_str("null");
        return Ok(());
    }
    match categorize(d, ty) {
        Cat::Bool => out.push_str(if d.as_bool() == Some(true) { "true" } else { "false" }),
        Cat::Numeric => {
            let s = d.to_text().unwrap_or_default();
            if valid_number(&s) { out.push_str(&s) } else { escape_json(out, &s) }
        }
        Cat::DateTime => escape_json(out, &encode_datetime(d)),
        Cat::Json | Cat::Jsonb => out.push_str(&d.to_text().unwrap_or_default()),
        Cat::Array(a) => {
            let e = elem_type(a, ty);
            out.push('[');
            // array_dim_to_json()
            for (i, x) in a.parts().iter().enumerate() {
                if i > 0 {
                    out.push_str(sep);
                }
                to_json(out, x, if a.ndim() > 1 { ty } else { &e }, false)?;
            }
            out.push(']');
        }
        Cat::Composite(r) => {
            out.push('{');
            for (i, (x, (name, t))) in r.vals.iter().zip(r.desc().iter()).enumerate() {
                if i > 0 {
                    out.push_str(sep);
                }
                escape_json(out, name);
                out.push(':');
                to_json(out, x, t, false)?;
            }
            out.push('}');
        }
        Cat::Other => escape_json(out, &d.to_text().unwrap_or_default()),
    }
    crate::memory::check_enlarge_len(out.len(), 0)
}

/// datum_to_jsonb_internal()
pub fn to_jsonb(d: &Datum, ty: &DataType) -> PgResult<Jb> {
    crate::stack::check_stack_depth()?;
    if d.is_null() {
        return Ok(Jb::Null);
    }
    Ok(match categorize(d, ty) {
        Cat::Bool => Jb::Bool(d.as_bool() == Some(true)),
        Cat::Numeric => match d {
            Datum::Numeric(n) if n.is_finite() => Jb::Num(n.clone()),
            _ => {
                let s = d.to_text().unwrap_or_default();
                if valid_number(&s) { Jb::Num(Numeric::parse(&s)?) } else { Jb::Str(s) }
            }
        },
        Cat::DateTime => Jb::Str(encode_datetime(d)),
        Cat::Json => jsonb_in(&d.to_text().unwrap_or_default())?,
        Cat::Jsonb => match d {
            Datum::Jsonb(j) => (**j).clone(),
            _ => unreachable!(),
        },
        Cat::Array(a) => {
            let e = elem_type(a, ty);
            let e = if a.ndim() > 1 { ty } else { &e };
            Jb::Arr(a.parts().iter().map(|x| to_jsonb(x, e)).collect::<PgResult<_>>()?)
        }
        Cat::Composite(r) => object(r.vals.iter().zip(r.desc().iter()).map(|(x, (n, t))| Ok((n.clone(), to_jsonb(x, t)?))).collect::<PgResult<_>>()?),
        Cat::Other => Jb::Str(d.to_text().unwrap_or_default()),
    })
}

/// A value as an object key (key_scalar)
fn to_key(d: &Datum, ty: &DataType) -> PgResult<Datum> {
    Ok(Datum::Text(match categorize(d, ty) {
        Cat::Array(_) | Cat::Composite(_) | Cat::Json | Cat::Jsonb => {
            return Err(PgError::new(code::INVALID_PARAMETER_VALUE, "key value must be scalar, not array, composite, or json"));
        }
        Cat::DateTime => encode_datetime(d),
        Cat::Bool => if d.as_bool() == Some(true) { "true" } else { "false" }.to_string(),
        _ => d.to_text().unwrap_or_default(),
    }))
}

/// How BExpr::JsonConv turns an argument of an "any" or polymorphic
/// parameter into json, while its type is still known
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Conv {
    /// to json text; a second argument is the pretty flag
    Json,
    Jsonb,
    /// an object key: text
    Key,
    /// json_build_array/object(VARIADIC array)
    Build { object: bool, jsonb: bool },
}

pub fn convert(c: Conv, args: &[Datum], ty: &DataType) -> PgResult<Datum> {
    if args.iter().any(|d| d.is_null()) {
        return Ok(Datum::Null);
    }
    let d = &args[0];
    match c {
        Conv::Json => {
            let mut s = String::new();
            to_json(&mut s, d, ty, args.get(1).and_then(|p| p.as_bool()) == Some(true))?;
            Ok(Datum::Text(s))
        }
        Conv::Jsonb => Ok(datum(to_jsonb(d, ty)?)),
        Conv::Key => to_key(d, ty),
        Conv::Build { object, jsonb } => {
            let Datum::Array(a) = d else { return Ok(Datum::Null) };
            let e = elem_type(a, ty);
            let mut v = Vec::with_capacity(a.items.len());
            for (i, x) in a.items.iter().enumerate() {
                let c = if object && i % 2 == 0 {
                    Conv::Key
                } else if jsonb {
                    Conv::Jsonb
                } else {
                    Conv::Json
                };
                v.push(convert(c, std::slice::from_ref(x), &e)?);
            }
            call(if object { JsonOp::BuildObject { jsonb } } else { JsonOp::BuildArray { jsonb } }, &v)
        }
    }
}

// ----------------------------------------------------------------------
// jsonfuncs.c
// ----------------------------------------------------------------------

/// The functions run through funcs.rs. `jsonb` picks the jsonb variant,
/// `text` the ..._text one.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum JsonOp {
    ObjectField { jsonb: bool, text: bool },
    ArrayElement { jsonb: bool, text: bool },
    ExtractPath { jsonb: bool, text: bool },
    ArrayLength { jsonb: bool },
    Typeof { jsonb: bool },
    StripNulls { jsonb: bool },
    BuildObject { jsonb: bool },
    BuildArray { jsonb: bool },
    /// json_object(text[]) and json_object(text[], text[])
    Object { jsonb: bool },
    Contains,
    Contained,
    Exists,
    ExistsAny,
    ExistsAll,
    Concat,
    DeleteKey,
    DeleteIdx,
    DeleteKeys,
    DeletePath,
    Set,
    SetLax,
    Insert,
    Pretty,
    Cmp,
    /// j[a][b]: jsonb subscripting, the subscripts as text
    Subscript,
    /// SET j[a][b] = v; `array`: the first subscript is an integer, so a
    /// NULL column becomes an array
    SetElement { array: bool },
}

fn invalid(m: impl Into<String>) -> PgError {
    PgError::new(code::INVALID_PARAMETER_VALUE, m.into())
}

fn null_key() -> PgError {
    PgError::new(code::NULL_VALUE_NOT_ALLOWED, "null value not allowed for object key")
}

fn jb(d: &Datum) -> &Jb {
    match d {
        Datum::Jsonb(j) => j,
        other => panic!("jsonb argument expected, got {other:?}"),
    }
}

fn txt(d: &Datum) -> &str {
    match d {
        Datum::Text(s) => s,
        other => panic!("text argument expected, got {other:?}"),
    }
}

/// The elements of a text[]
fn texts(d: &Datum) -> Vec<Option<String>> {
    match d {
        Datum::Array(a) => a.items.iter().map(|x| x.to_text()).collect(),
        _ => vec![],
    }
}

/// strtoint(): the whole string is an int4
fn strtoint(s: &str) -> Option<i32> {
    s.trim_start().parse().ok()
}

/// A possibly negative subscript as an index
fn index(i: i64, len: usize) -> Option<usize> {
    let i = if i < 0 { i + len as i64 } else { i };
    (i >= 0 && (i as usize) < len).then_some(i as usize)
}

fn json_field<'a>(n: &'a JNode, key: &str) -> Option<&'a JNode> {
    match &n.v {
        JVal::Obj(f) => f.iter().rev().find(|(k, _)| k == key).map(|(_, v)| v),
        _ => None,
    }
}

fn json_elem(n: &JNode, i: i64) -> Option<&JNode> {
    match &n.v {
        JVal::Arr(v) => index(i, v.len()).map(|i| &v[i]),
        _ => None,
    }
}

fn json_result(n: Option<&JNode>, src: &str, text: bool) -> Datum {
    match n {
        None => Datum::Null,
        Some(n) if text => n.text(src),
        Some(n) => n.json(src),
    }
}

fn jsonb_result(j: Option<&Jb>, text: bool) -> Datum {
    match j {
        None => Datum::Null,
        Some(j) if text => j.as_text(),
        Some(j) => datum(j.clone()),
    }
}

/// jsonb_get_element()
fn jsonb_path<'a>(mut j: &'a Jb, path: &[Option<String>]) -> Option<&'a Jb> {
    for p in path {
        let p = p.as_deref()?;
        j = match j {
            Jb::Obj(_) => j.get(p)?,
            Jb::Arr(v) => &v[index(strtoint(p)? as i64, v.len())?],
            _ => return None,
        };
    }
    Some(j)
}

fn strip_nulls_jsonb(j: &Jb, arrays: bool) -> Jb {
    match j {
        Jb::Arr(v) => Jb::Arr(v.iter().filter(|x| !(arrays && **x == Jb::Null)).map(|x| strip_nulls_jsonb(x, arrays)).collect()),
        Jb::Obj(p) => Jb::Obj(p.iter().filter(|(_, x)| *x != Jb::Null).map(|(k, x)| (k.clone(), strip_nulls_jsonb(x, arrays))).collect()),
        other => other.clone(),
    }
}

fn strip_nulls_json(n: &JNode, src: &str, arrays: bool, out: &mut String) {
    match &n.v {
        JVal::Str(s) => escape_json(out, s),
        JVal::Arr(v) => {
            out.push('[');
            for (i, x) in v.iter().filter(|x| !(arrays && x.v == JVal::Null)).enumerate() {
                if i > 0 {
                    out.push(',');
                }
                strip_nulls_json(x, src, arrays, out);
            }
            out.push(']');
        }
        JVal::Obj(f) => {
            out.push('{');
            for (i, (k, x)) in f.iter().filter(|(_, x)| x.v != JVal::Null).enumerate() {
                if i > 0 {
                    out.push(',');
                }
                escape_json(out, k);
                out.push(':');
                strip_nulls_json(x, src, arrays, out);
            }
            out.push('}');
        }
        _ => out.push_str(n.raw(src)),
    }
}

/// jsonb_concat()
fn concat(a: &Jb, b: &Jb) -> Jb {
    match (a, b) {
        (Jb::Obj(x), Jb::Obj(y)) => object(x.iter().chain(y).cloned().collect()),
        _ => {
            let part = |j: &Jb| match j {
                Jb::Arr(v) => v.clone(),
                other => vec![other.clone()],
            };
            let mut v = part(a);
            v.extend(part(b));
            Jb::Arr(v)
        }
    }
}

/// The JB_PATH_* operations of setPath()
#[derive(Clone, Copy, PartialEq)]
enum PathOp {
    Create,
    Replace,
    Delete,
    InsertBefore,
    InsertAfter,
}

/// setPath(), setPathObject() and setPathArray()
fn set_path(j: &Jb, path: &[Option<String>], level: usize, new: &Jb, op: PathOp) -> PgResult<Jb> {
    crate::stack::check_stack_depth()?;
    let Some(p) = path[level].as_deref() else {
        return Err(PgError::new(code::NULL_VALUE_NOT_ALLOWED, format!("path element at position {} is null", level + 1)));
    };
    let last = level == path.len() - 1;
    let creates = matches!(op, PathOp::Create | PathOp::InsertBefore | PathOp::InsertAfter);
    match j {
        Jb::Obj(pairs) => {
            let mut out = Vec::with_capacity(pairs.len() + 1);
            let mut done = false;
            for (k, v) in pairs {
                if k != p {
                    out.push((k.clone(), v.clone()));
                    continue;
                }
                done = true;
                if !last {
                    out.push((k.clone(), set_path(v, path, level + 1, new, op)?));
                } else if matches!(op, PathOp::InsertBefore | PathOp::InsertAfter) {
                    return Err(invalid("cannot replace existing key").with_hint("Try using the function jsonb_set to replace key value."));
                } else if op != PathOp::Delete {
                    out.push((k.clone(), new.clone()));
                }
            }
            if !done && last && creates {
                out.push((p.to_string(), new.clone()));
            }
            Ok(object(out))
        }
        Jb::Arr(items) => {
            let n = items.len() as i64;
            let Some(idx) = strtoint(p) else {
                return Err(PgError::new(code::INVALID_TEXT_REPRESENTATION, format!("path element at position {} is not an integer: \"{p}\"", level + 1)));
            };
            let mut idx = idx as i64;
            // before the start: the new element goes first
            let before_start = idx < 0 && -idx > n;
            if idx < 0 && !before_start {
                idx += n;
            }
            idx = idx.min(n);
            let mut out = Vec::with_capacity(items.len() + 1);
            let mut done = false;
            if last && creates && (before_start || n == 0) {
                out.push(new.clone());
                done = true;
            }
            for (i, v) in items.iter().enumerate() {
                if before_start || i as i64 != idx {
                    out.push(v.clone());
                    continue;
                }
                done = true;
                if !last {
                    out.push(set_path(v, path, level + 1, new, op)?);
                    continue;
                }
                match op {
                    PathOp::Create | PathOp::Replace => out.push(new.clone()),
                    PathOp::InsertBefore => out.extend([new.clone(), v.clone()]),
                    PathOp::InsertAfter => out.extend([v.clone(), new.clone()]),
                    PathOp::Delete => {}
                }
            }
            if creates && !done && last {
                out.push(new.clone());
            }
            Ok(Jb::Arr(out))
        }
        scalar => Ok(scalar.clone()),
    }
}

/// push_path(): the containers a missing path needs, around the new value
fn new_path(path: &[&str], new: &Jb) -> Jb {
    match path {
        [] => new.clone(),
        [p, rest @ ..] => match strtoint(p) {
            Some(i) => {
                let mut v = vec![Jb::Null; i.max(0) as usize];
                v.push(new_path(rest, new));
                Jb::Arr(v)
            }
            None => Jb::Obj(vec![(p.to_string(), new_path(rest, new))]),
        },
    }
}

/// jsonb_set_element(): setPath() with JB_PATH_CREATE, FILL_GAPS and
/// CONSISTENT_POSITION
fn set_element(j: &Jb, path: &[&str], level: usize, new: &Jb) -> PgResult<Jb> {
    crate::stack::check_stack_depth()?;
    let Some(p) = path.get(level) else { return Ok(new.clone()) };
    match j {
        Jb::Obj(pairs) => {
            let mut pairs = pairs.clone();
            match pairs.iter_mut().find(|(k, _)| k == p) {
                Some((_, v)) => *v = set_element(v, path, level + 1, new)?,
                None => pairs.push((p.to_string(), new_path(&path[level + 1..], new))),
            }
            Ok(object(pairs))
        }
        Jb::Arr(items) => {
            let Some(i) = strtoint(p) else {
                return Err(PgError::new(code::INVALID_TEXT_REPRESENTATION, format!("path element at position {} is not an integer: \"{p}\"", level + 1)));
            };
            let n = items.len() as i64;
            let at = if i < 0 { i as i64 + n } else { i as i64 };
            if at < 0 {
                return Err(invalid(format!("path element at position {} is out of range: {i}", level + 1)));
            }
            let at = at as usize;
            crate::memory::check_enlarge_len(0, at.saturating_mul(std::mem::size_of::<Jb>()))?;
            let mut items = items.clone();
            if at < items.len() {
                items[at] = set_element(&items[at], path, level + 1, new)?;
            } else {
                items.resize(at, Jb::Null);
                items.push(new_path(&path[level + 1..], new));
            }
            Ok(Jb::Arr(items))
        }
        _ => Err(invalid("cannot replace existing key").with_detail("The path assumes key is a composite object, but it is a scalar value.")),
    }
}

fn is_empty_container(j: &Jb) -> bool {
    matches!(j, Jb::Arr(v) if v.is_empty()) || matches!(j, Jb::Obj(v) if v.is_empty())
}

fn jsonb_set(j: &Jb, path: &Datum, new: &Jb, create: bool) -> PgResult<Datum> {
    if j.is_scalar() {
        return Err(invalid("cannot set path in scalar"));
    }
    let path = texts(path);
    if (is_empty_container(j) && !create) || path.is_empty() {
        return Ok(datum(j.clone()));
    }
    Ok(datum(set_path(j, &path, 0, new, if create { PathOp::Create } else { PathOp::Replace })?))
}

fn delete_path(j: &Jb, path: &Datum) -> PgResult<Datum> {
    if j.is_scalar() {
        return Err(invalid("cannot delete path in scalar"));
    }
    let path = texts(path);
    if is_empty_container(j) || path.is_empty() {
        return Ok(datum(j.clone()));
    }
    Ok(datum(set_path(j, &path, 0, &Jb::Null, PathOp::Delete)?))
}

fn type_name(rank: u8) -> &'static str {
    ["null", "string", "number", "boolean", "array", "object"][rank as usize]
}

fn build_object(a: &[Datum], jsonb: bool) -> PgResult<Datum> {
    if !a.len().is_multiple_of(2) {
        let name = if jsonb { "jsonb_build_object()" } else { "json_build_object()" };
        return Err(invalid("argument list must have even number of elements").with_hint(format!("The arguments of {name} must consist of alternating keys and values.")));
    }
    if jsonb {
        let mut p = Vec::with_capacity(a.len() / 2);
        for (i, kv) in a.chunks(2).enumerate() {
            if kv[0].is_null() {
                return Err(invalid(format!("argument {}: key must not be null", 2 * i + 1)));
            }
            p.push((txt(&kv[0]).to_string(), if kv[1].is_null() { Jb::Null } else { jb(&kv[1]).clone() }));
        }
        return Ok(datum(object(p)));
    }
    let mut s = String::from("{");
    for (i, kv) in a.chunks(2).enumerate() {
        if i > 0 {
            s.push_str(", ");
        }
        if kv[0].is_null() {
            return Err(null_key());
        }
        escape_json(&mut s, txt(&kv[0]));
        s.push_str(" : ");
        s.push_str(if kv[1].is_null() { "null" } else { txt(&kv[1]) });
    }
    s.push('}');
    Ok(Datum::Text(s))
}

pub fn build_array(a: &[Datum], jsonb: bool) -> Datum {
    if jsonb {
        return datum(Jb::Arr(a.iter().map(|d| if d.is_null() { Jb::Null } else { jb(d).clone() }).collect()));
    }
    let v: Vec<&str> = a.iter().map(|d| if d.is_null() { "null" } else { txt(d) }).collect();
    Datum::Text(format!("[{}]", v.join(", ")))
}

/// json_build_object_worker(), jsonb_build_object_worker(), for JSON_OBJECT()
pub fn build_object_worker(a: &[Datum], jsonb: bool, absent: bool, unique: bool) -> PgResult<Datum> {
    if !unique && !absent {
        return build_object(a, jsonb);
    }
    let mut seen = std::collections::HashSet::new();
    let mut kept = Vec::with_capacity(a.len());
    for (i, kv) in a.chunks(2).enumerate() {
        let skip = absent && kv[1].is_null();
        if kv[0].is_null() && (jsonb || !skip || unique) {
            return Err(if jsonb { invalid(format!("argument {}: key must not be null", 2 * i + 1)) } else { null_key() });
        }
        if unique && !seen.insert(txt(&kv[0])) {
            let m = "duplicate JSON object key value";
            let mut shown = String::new();
            escape_json(&mut shown, txt(&kv[0]));
            return Err(PgError::new("22030", if jsonb { m.to_string() } else { format!("{m}: {shown}") }));
        }
        if !skip {
            kept.extend_from_slice(kv);
        }
    }
    build_object(&kept, jsonb)
}

/// Are the keys of all objects in it different? (json_unique_...())
pub fn unique_keys(n: &JNode) -> bool {
    match &n.v {
        JVal::Arr(v) => v.iter().all(unique_keys),
        JVal::Obj(v) => {
            let mut seen = std::collections::HashSet::new();
            v.iter().all(|(k, x)| seen.insert(k.as_str()) && unique_keys(x))
        }
        _ => true,
    }
}

/// json_populate_type() of a jsonb value. `omit_quotes`: a string comes
/// without its quotes
pub fn populate_type(d: &Datum, ty: &DataType, omit_quotes: bool, ctx: &ExecCtx) -> PgResult<Datum> {
    if let DataType::Domain(_) = ty {
        let v = populate_type(d, &crate::pgtype::base_type(ty), omit_quotes, ctx)?;
        return in_domain(v, ty, ctx);
    }
    let Datum::Jsonb(j) = d else { return Ok(Datum::Null) };
    if omit_quotes {
        // JsonbUnquote()
        let s = match &**j {
            Jb::Str(s) => s.clone(),
            j => j.to_text(),
        };
        return crate::types::datum_from_text(&s, ty);
    }
    match (&**j, ty) {
        (_, DataType::Jsonb) => Ok(d.clone()),
        (j @ (Jb::Arr(_) | Jb::Obj(_)), DataType::Array(_) | DataType::Composite(_)) => populate_field(JsVal::Jsonb(j), ty, &Datum::Null, None, ctx),
        (j, DataType::Array(e)) => populate_array(&JsVal::Jsonb(j), e, None, ctx),
        (_, DataType::Composite(_)) => Err(invalid("cannot call populate_composite on a scalar")),
        (j, ty) => crate::types::datum_from_text(&j.to_text(), ty),
    }
}

/// json_object() / jsonb_object() of text arrays
fn object_from_texts(a: &[Datum], jsonb: bool) -> PgResult<Datum> {
    let bad = |m: &str| PgError::new(code::ARRAY_SUBSCRIPT_ERROR, m.to_string());
    // a list of pairs has one dimension, or two of which the second is 2
    let dims = |d: &Datum| if let Datum::Array(a) = d { a.dimensions() } else { vec![] };
    match (a.len(), &dims(&a[0])[..]) {
        (1, [] | [_] | [_, (2, _)]) | (_, [] | [_]) => {}
        (1, [_, _]) => return Err(bad("array must have two columns")),
        _ => return Err(bad("wrong number of array subscripts")),
    }
    if a.len() > 1 && dims(&a[1]).len() != dims(&a[0]).len() {
        return Err(bad("wrong number of array subscripts"));
    }
    let first = texts(&a[0]);
    let pairs: Vec<(Option<String>, Option<String>)> = if a.len() > 1 {
        let vals = texts(&a[1]);
        if vals.len() != first.len() {
            return Err(bad("mismatched array dimensions"));
        }
        first.into_iter().zip(vals).collect()
    } else {
        if !first.len().is_multiple_of(2) {
            return Err(bad("array must have even number of elements"));
        }
        first.chunks(2).map(|c| (c[0].clone(), c[1].clone())).collect()
    };
    let mut jp = Vec::new();
    let mut s = String::from("{");
    for (i, (k, v)) in pairs.into_iter().enumerate() {
        let k = k.ok_or_else(null_key)?;
        if jsonb {
            jp.push((k, v.map_or(Jb::Null, Jb::Str)));
            continue;
        }
        if i > 0 {
            s.push_str(", ");
        }
        escape_json(&mut s, &k);
        s.push_str(" : ");
        match v {
            Some(v) => escape_json(&mut s, &v),
            None => s.push_str("null"),
        }
    }
    s.push('}');
    Ok(if jsonb { datum(object(jp)) } else { Datum::Text(s) })
}

pub fn call(op: JsonOp, a: &[Datum]) -> PgResult<Datum> {
    use JsonOp as J;
    // the functions that are not strict
    match op {
        J::BuildObject { jsonb } => return build_object(a, jsonb),
        J::BuildArray { jsonb } => return Ok(build_array(a, jsonb)),
        J::SetElement { array } => {
            if a[2..].iter().any(|s| s.is_null()) {
                return Err(PgError::new(code::NULL_VALUE_NOT_ALLOWED, "jsonb subscript in assignment must not be null"));
            }
            let empty = if array { Jb::Arr(vec![]) } else { Jb::Obj(vec![]) };
            let old = if a[0].is_null() { &empty } else { jb(&a[0]) };
            let new = if a[1].is_null() { &Jb::Null } else { jb(&a[1]) };
            let path: Vec<&str> = a[2..].iter().map(txt).collect();
            return Ok(datum(set_element(old, &path, 0, new)?));
        }
        J::SetLax => {
            if a[0].is_null() || a[1].is_null() || a[3].is_null() {
                return Ok(Datum::Null);
            }
            let bad = || invalid("null_value_treatment must be \"delete_key\", \"return_target\", \"use_json_null\", or \"raise_exception\"");
            let Some(how) = a[4].to_text() else { return Err(bad()) };
            let create = a[3].as_bool() == Some(true);
            if !a[2].is_null() {
                return jsonb_set(jb(&a[0]), &a[1], jb(&a[2]), create);
            }
            return match how.as_str() {
                "raise_exception" => Err(PgError::new(code::NULL_VALUE_NOT_ALLOWED, "JSON value must not be null")
                    .with_detail("Exception was raised because null_value_treatment is \"raise_exception\".")
                    .with_hint("To avoid, either change the null_value_treatment argument or ensure that an SQL NULL is not passed.")),
                "use_json_null" => jsonb_set(jb(&a[0]), &a[1], &Jb::Null, create),
                "delete_key" => delete_path(jb(&a[0]), &a[1]),
                "return_target" => Ok(a[0].clone()),
                _ => Err(bad()),
            };
        }
        _ => {}
    }
    if a.iter().any(|d| d.is_null()) {
        return Ok(Datum::Null);
    }
    let b = |v: bool| Ok(Datum::Bool(v));
    match op {
        J::ObjectField { jsonb: true, text } => Ok(jsonb_result(jb(&a[0]).get(txt(&a[1])), text)),
        J::ObjectField { jsonb: false, text } => {
            let n = parse(txt(&a[0]), true)?;
            Ok(json_result(json_field(&n, txt(&a[1])), txt(&a[0]), text))
        }
        J::ArrayElement { jsonb: true, text } => {
            let i = a[1].as_i64().unwrap_or(0);
            Ok(match jb(&a[0]) {
                Jb::Arr(v) => jsonb_result(index(i, v.len()).map(|i| &v[i]), text),
                Jb::Obj(_) => Datum::Null,
                // a scalar at the root is a one-element array
                s => jsonb_result(index(i, 1).map(|_| s), text),
            })
        }
        J::ArrayElement { jsonb: false, text } => {
            let n = parse(txt(&a[0]), true)?;
            Ok(json_result(json_elem(&n, a[1].as_i64().unwrap_or(0)), txt(&a[0]), text))
        }
        J::ExtractPath { jsonb, text } => {
            let path = texts(&a[1]);
            if path.iter().any(|p| p.is_none()) {
                return Ok(Datum::Null);
            }
            if jsonb {
                return Ok(match (jsonb_path(jb(&a[0]), &path), path.is_empty()) {
                    // the whole value as text keeps its quotes unless scalar
                    (Some(j), true) if !j.is_scalar() && text => Datum::Text(j.to_text()),
                    (j, _) => jsonb_result(j, text),
                });
            }
            let src = txt(&a[0]);
            let root = parse(src, true)?;
            let mut n = Some(&root);
            for p in path.iter().flatten() {
                n = n.and_then(|x| match &x.v {
                    JVal::Obj(_) => json_field(x, p),
                    JVal::Arr(_) => strtoint(p).and_then(|i| json_elem(x, i as i64)),
                    _ => None,
                });
            }
            Ok(json_result(n, src, text))
        }
        J::Subscript => Ok(jsonb_result(jsonb_path(jb(&a[0]), &a[1..].iter().map(|d| d.to_text()).collect::<Vec<_>>()), false)),
        J::ArrayLength { jsonb } => {
            let (len, scalar) = if jsonb {
                match jb(&a[0]) {
                    Jb::Arr(v) => (Some(v.len()), false),
                    j => (None, j.is_scalar()),
                }
            } else {
                match parse(txt(&a[0]), false)?.v {
                    JVal::Arr(v) => (Some(v.len()), false),
                    JVal::Obj(_) => (None, false),
                    _ => (None, true),
                }
            };
            match len {
                Some(n) => Ok(Datum::Int4(n as i32)),
                None if scalar => Err(invalid("cannot get array length of a scalar")),
                None => Err(invalid("cannot get array length of a non-array")),
            }
        }
        J::Typeof { jsonb: true } => Ok(Datum::Text(type_name(jb(&a[0]).rank()).into())),
        J::Typeof { jsonb: false } => Ok(Datum::Text(
            match parse(txt(&a[0]), false)?.v {
                JVal::Null => "null",
                JVal::Bool(_) => "boolean",
                JVal::Num => "number",
                JVal::Str(_) => "string",
                JVal::Arr(_) => "array",
                JVal::Obj(_) => "object",
            }
            .into(),
        )),
        J::StripNulls { jsonb } => {
            let arrays = a.get(1).and_then(|d| d.as_bool()) == Some(true);
            if jsonb {
                return Ok(datum(strip_nulls_jsonb(jb(&a[0]), arrays)));
            }
            let src = txt(&a[0]);
            let mut s = String::new();
            strip_nulls_json(&parse(src, true)?, src, arrays, &mut s);
            Ok(Datum::Text(s))
        }
        J::Object { jsonb } => object_from_texts(a, jsonb),
        J::Contains => b(contains(jb(&a[0]), jb(&a[1]))),
        J::Contained => b(contains(jb(&a[1]), jb(&a[0]))),
        J::Exists => b(exists(jb(&a[0]), txt(&a[1]))),
        J::ExistsAny => b(texts(&a[1]).iter().flatten().any(|k| exists(jb(&a[0]), k))),
        J::ExistsAll => b(texts(&a[1]).iter().flatten().all(|k| exists(jb(&a[0]), k))),
        J::Concat => Ok(datum(concat(jb(&a[0]), jb(&a[1])))),
        J::DeleteKey | J::DeleteKeys => {
            let keys: Vec<String> = if op == J::DeleteKey { vec![txt(&a[1]).to_string()] } else { texts(&a[1]).into_iter().flatten().collect() };
            match jb(&a[0]) {
                Jb::Obj(p) => Ok(datum(Jb::Obj(p.iter().filter(|(k, _)| !keys.contains(k)).cloned().collect()))),
                Jb::Arr(v) => Ok(datum(Jb::Arr(v.iter().filter(|x| !matches!(x, Jb::Str(s) if keys.contains(s))).cloned().collect()))),
                _ => Err(invalid("cannot delete from scalar")),
            }
        }
        J::DeleteIdx => match jb(&a[0]) {
            Jb::Obj(_) => Err(invalid("cannot delete from object using integer index")),
            Jb::Arr(v) => {
                let mut v = v.clone();
                if let Some(i) = index(a[1].as_i64().unwrap_or(0), v.len()) {
                    v.remove(i);
                }
                Ok(datum(Jb::Arr(v)))
            }
            _ => Err(invalid("cannot delete from scalar")),
        },
        J::DeletePath => delete_path(jb(&a[0]), &a[1]),
        J::Set => jsonb_set(jb(&a[0]), &a[1], jb(&a[2]), a.get(3).is_none_or(|d| d.as_bool() == Some(true))),
        J::Insert => {
            let j = jb(&a[0]);
            if j.is_scalar() {
                return Err(invalid("cannot set path in scalar"));
            }
            let path = texts(&a[1]);
            if path.is_empty() {
                return Ok(a[0].clone());
            }
            let after = a.get(3).and_then(|d| d.as_bool()) == Some(true);
            Ok(datum(set_path(j, &path, 0, jb(&a[2]), if after { PathOp::InsertAfter } else { PathOp::InsertBefore })?))
        }
        J::Pretty => Ok(Datum::Text(jb(&a[0]).pretty())),
        J::Cmp => Ok(Datum::Int4(cmp(jb(&a[0]), jb(&a[1])) as i32)),
        J::BuildObject { .. } | J::BuildArray { .. } | J::SetLax | J::SetElement { .. } => unreachable!(),
    }
}

/// jsonb_bool, jsonb_numeric, jsonb_int4, ...: a json null is NULL
pub fn cast_jsonb(j: &Jb, to: &DataType) -> PgResult<Datum> {
    let bad = || {
        let what = if matches!(j, Jb::Num(_)) { "numeric" } else { type_name(j.rank()) };
        invalid(format!("cannot cast jsonb {what} to type {}", crate::syscat::format_type(to.oid(), None)))
    };
    match (j, to) {
        (Jb::Null, _) => Ok(Datum::Null),
        (Jb::Bool(b), DataType::Bool) => Ok(Datum::Bool(*b)),
        (Jb::Num(n), t) if t.is_numeric() => crate::types::cast_datum(Datum::Numeric(n.clone()), &DataType::Numeric(None), to, true),
        _ => Err(bad()),
    }
}

// ----------------------------------------------------------------------
// set-returning functions
// ----------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JsonSrf {
    ArrayElements { jsonb: bool, text: bool },
    Each { jsonb: bool, text: bool },
    ObjectKeys { jsonb: bool },
    /// jsonb_path_query(), and its ..._tz variant (jsonpath_exec.rs)
    PathQuery { tz: bool },
    /// json_to_record(), json_populate_record() and the set-returning
    /// ones; the first argument is the base record, whose description is
    /// the result's (for json_to_record, NULLs described by the column
    /// definition list)
    /// (`domain`: of the rows, 0 if they are of no domain)
    Record { jsonb: bool, set: bool, populate: bool, domain: u32 },
}

impl JsonSrf {
    pub fn from_src(src: &str) -> Option<JsonSrf> {
        let (jsonb, rest) = match src.strip_prefix("jsonb_") {
            Some(r) => (true, r),
            None => (false, src.strip_prefix("json_")?),
        };
        Some(match rest {
            "array_elements" => JsonSrf::ArrayElements { jsonb, text: false },
            "array_elements_text" => JsonSrf::ArrayElements { jsonb, text: true },
            "each" => JsonSrf::Each { jsonb, text: false },
            "each_text" => JsonSrf::Each { jsonb, text: true },
            "object_keys" => JsonSrf::ObjectKeys { jsonb },
            "path_query" if jsonb => JsonSrf::PathQuery { tz: false },
            "path_query_tz" if jsonb => JsonSrf::PathQuery { tz: true },
            "to_record" => JsonSrf::Record { jsonb, set: false, populate: false, domain: 0 },
            "to_recordset" => JsonSrf::Record { jsonb, set: true, populate: false, domain: 0 },
            "populate_record" => JsonSrf::Record { jsonb, set: false, populate: true, domain: 0 },
            "populate_recordset" => JsonSrf::Record { jsonb, set: true, populate: true, domain: 0 },
            _ => return None,
        })
    }

    pub fn name(self) -> String {
        let (jsonb, s) = match self {
            JsonSrf::ArrayElements { jsonb, text } => (jsonb, if text { "array_elements_text" } else { "array_elements" }),
            JsonSrf::Each { jsonb, text } => (jsonb, if text { "each_text" } else { "each" }),
            JsonSrf::ObjectKeys { jsonb } => (jsonb, "object_keys"),
            JsonSrf::PathQuery { tz } => (true, if tz { "path_query_tz" } else { "path_query" }),
            JsonSrf::Record { jsonb, set, populate, .. } => (
                jsonb,
                match (populate, set) {
                    (false, false) => "to_record",
                    (false, true) => "to_recordset",
                    (true, false) => "populate_record",
                    (true, true) => "populate_recordset",
                },
            ),
        };
        format!("{}_{s}", if jsonb { "jsonb" } else { "json" })
    }

    /// The description of json_each()'s (key, value) rows
    pub fn each_desc(jsonb: bool, text: bool) -> Vec<(String, DataType)> {
        let v = if text {
            DataType::Text
        } else if jsonb {
            DataType::Jsonb
        } else {
            DataType::Json
        };
        vec![("key".into(), DataType::Text), ("value".into(), v)]
    }
}

/// A value being put into a record field (JsValue)
#[derive(Clone, Copy)]
enum JsVal<'a> {
    Json(&'a JNode, &'a str),
    Jsonb(&'a Jb),
}

impl<'a> JsVal<'a> {
    fn is_null(&self) -> bool {
        matches!(self, JsVal::Json(JNode { v: JVal::Null, .. }, _) | JsVal::Jsonb(Jb::Null))
    }
    fn string(&self) -> Option<&'a str> {
        match *self {
            JsVal::Json(JNode { v: JVal::Str(s), .. }, _) | JsVal::Jsonb(Jb::Str(s)) => Some(s),
            _ => None,
        }
    }
    fn elements(&self) -> Option<Vec<JsVal<'a>>> {
        match *self {
            JsVal::Json(JNode { v: JVal::Arr(v), .. }, src) => Some(v.iter().map(|x| JsVal::Json(x, src)).collect()),
            JsVal::Jsonb(Jb::Arr(v)) => Some(v.iter().map(JsVal::Jsonb).collect()),
            _ => None,
        }
    }
    fn is_object(&self) -> bool {
        matches!(self, JsVal::Json(JNode { v: JVal::Obj(_), .. }, _) | JsVal::Jsonb(Jb::Obj(_)))
    }
    fn field(&self, key: &str) -> Option<JsVal<'a>> {
        match *self {
            JsVal::Json(n, src) => json_field(n, key).map(|x| JsVal::Json(x, src)),
            JsVal::Jsonb(j) => j.get(key).map(JsVal::Jsonb),
        }
    }
    /// The value as it goes to an input function
    fn text(&self) -> String {
        match *self {
            JsVal::Json(n, src) => n.raw(src).to_string(),
            JsVal::Jsonb(j) => j.to_text(),
        }
    }
}

/// populate_record_field()
/// `old`: the value a row has already, whose fields stay where there are no new ones
fn populate_field(v: JsVal, ty: &DataType, old: &Datum, col: Option<&str>, ctx: &ExecCtx) -> PgResult<Datum> {
    if let DataType::Domain(_) = ty {
        let d = populate_field(v, &crate::pgtype::base_type(ty), old, col, ctx)?;
        return in_domain(d, ty, ctx);
    }
    if v.is_null() {
        return Ok(Datum::Null);
    }
    match (v, ty) {
        (JsVal::Jsonb(j), DataType::Jsonb) => return Ok(datum(j.clone())),
        (_, DataType::Json | DataType::Jsonb) => return crate::types::datum_from_text(&v.text(), ty),
        _ => {}
    }
    if let Some(s) = v.string() {
        return crate::types::datum_from_text(s, ty);
    }
    match ty {
        DataType::Array(e) => populate_array(&v, e, col, ctx),
        // populate_composite()
        DataType::Composite(o) if v.is_object() => match old {
            Datum::Record(r) => populate_record(r, v, ctx),
            _ => populate_record(&RecordVal::nulls(*o), v, ctx),
        },
        DataType::Composite(_) if v.elements().is_some() => Err(invalid("cannot call populate_composite on an array")),
        DataType::Composite(_) => Err(invalid("cannot call populate_composite on a scalar")),
        DataType::Record => Err(PgError::new(code::FEATURE_NOT_SUPPORTED, "input of anonymous composite types is not implemented")),
        _ => crate::types::datum_from_text(&v.text(), ty),
    }
}

/// PopulateArrayContext
struct ArrayBuild<'a, 'b> {
    elem: &'a DataType,
    col: Option<&'a str>,
    ctx: &'a ExecCtx<'b>,
    items: Vec<Datum>,
    /// how many dimensions there are, once that is known
    ndims: usize,
    /// their lengths, and how many elements there are so far
    dims: Vec<Option<i32>>,
    sizes: Vec<i32>,
}

/// populate_array()
fn populate_array(v: &JsVal, elem: &DataType, col: Option<&str>, ctx: &ExecCtx) -> PgResult<Datum> {
    let mut b = ArrayBuild { elem, col, ctx, items: vec![], ndims: 0, dims: vec![], sizes: vec![] };
    b.dimension(v, 0)?;
    let dims: Vec<(i32, i32)> = b.dims.iter().map(|d| (d.unwrap_or(0), 1)).collect();
    Ok(Datum::Array(std::sync::Arc::new(ArrayVal::with_dims(b.items, &dims, elem.oid()))))
}

impl ArrayBuild<'_, '_> {
    /// populate_array_dim_jsonb()
    fn dimension(&mut self, v: &JsVal, depth: usize) -> PgResult<()> {
        crate::stack::check_stack_depth()?;
        let Some(parts) = v.elements() else {
            // populate_array_report_expected_array()
            let err = PgError::new(code::INVALID_TEXT_REPRESENTATION, "expected JSON array");
            let at: String = self.sizes[..depth].iter().map(|i| format!("[{i}]")).collect();
            return Err(match (self.col, depth) {
                (Some(c), 0) => err.with_hint(format!("See the value of key \"{c}\".")),
                (Some(c), _) => err.with_hint(format!("See the array element {at} of key \"{c}\".")),
                (None, 0) => err,
                (None, _) => err.with_hint(format!("See the array element {at}.")),
            });
        };
        if self.dims.len() <= depth {
            if depth >= crate::adt::arrays::MAXDIM {
                return crate::pg_err!(code::PROGRAM_LIMIT_EXCEEDED, "number of array dimensions ({}) exceeds the maximum allowed ({})", depth + 1, crate::adt::arrays::MAXDIM);
            }
            self.dims.push(None);
            self.sizes.push(0);
        }
        // populate_array_assign_ndims()
        if self.ndims == 0 && parts.first().is_none_or(|p| p.elements().is_none()) {
            self.ndims = depth + 1;
        }
        self.sizes[depth] = 0;
        for p in parts {
            if self.ndims > 0 && depth + 1 >= self.ndims {
                let d = populate_field(p, self.elem, &Datum::Null, None, self.ctx)?;
                self.items.push(d);
            } else {
                self.dimension(&p, depth + 1)?;
            }
            self.sizes[depth] += 1;
        }
        // populate_array_check_dimension()
        let n = self.sizes[depth];
        if *self.dims[depth].get_or_insert(n) != n {
            return Err(PgError::new(code::INVALID_TEXT_REPRESENTATION, "malformed JSON array").with_detail("Multidimensional arrays must have sub-arrays with matching dimensions."));
        }
        Ok(())
    }
}

/// populate_domain()
pub fn in_domain(d: Datum, ty: &DataType, ctx: &ExecCtx) -> PgResult<Datum> {
    if let Some(c) = crate::domains::Checks::new(ctx.catalog, ctx.session, ty)? {
        c.run(&d, ctx)?;
    }
    Ok(d)
}

/// populate_record(): fields missing in the object keep the base's value
fn populate_record(base: &RecordVal, v: JsVal, ctx: &ExecCtx) -> PgResult<Datum> {
    let mut vals = Vec::with_capacity(base.vals.len());
    for (d, (name, ty)) in base.vals.iter().zip(base.desc().iter()) {
        vals.push(match v.field(name) {
            Some(x) => populate_field(x, ty, d, Some(name), ctx)?,
            None if d.is_null() && matches!(ty, DataType::Domain(_)) => in_domain(Datum::Null, ty, ctx)?,
            None => d.clone(),
        });
    }
    Ok(base.with(vals))
}

pub fn srf_rows(f: JsonSrf, a: &[Datum], ctx: &ExecCtx) -> PgResult<Vec<Datum>> {
    if let JsonSrf::Record { jsonb, set, domain, .. } = f {
        let row = |base: &RecordVal, v: JsVal| {
            let d = populate_record(base, v, ctx)?;
            if domain != 0 { in_domain(d, &DataType::Domain(domain), ctx) } else { Ok(d) }
        };
        let Datum::Record(base) = &a[0] else {
            return Err(PgError::new(code::FEATURE_NOT_SUPPORTED, format!("could not determine row type for result of {}", f.name()))
                .with_hint("Provide a non-null record argument, or call the function in the FROM clause using a column definition list."));
        };
        if a[1].is_null() {
            return Ok(if set { vec![] } else { vec![a[0].clone()] });
        }
        let node;
        let root = if jsonb {
            JsVal::Jsonb(jb(&a[1]))
        } else {
            node = parse(txt(&a[1]), true)?;
            JsVal::Json(&node, txt(&a[1]))
        };
        if !set {
            if !root.is_object() {
                let what = if root.elements().is_some() { "an array" } else { "a scalar" };
                return Err(invalid(format!("cannot call populate_composite on {what}")));
            }
            return Ok(vec![row(base, root)?]);
        }
        let Some(items) = root.elements() else {
            let what = if jsonb {
                "a non-array"
            } else if root.is_object() {
                "an object"
            } else {
                "a scalar"
            };
            return Err(invalid(format!("cannot call {} on {what}", f.name())));
        };
        return items
            .into_iter()
            .map(|x| if x.is_object() { row(base, x) } else { Err(invalid(format!("argument of {} must be an array of objects", f.name()))) })
            .collect();
    }
    if a.iter().any(|d| d.is_null()) {
        return Ok(vec![]);
    }
    let name = f.name();
    match f {
        JsonSrf::ArrayElements { jsonb: true, text } => match jb(&a[0]) {
            Jb::Arr(v) => Ok(v.iter().map(|x| jsonb_result(Some(x), text)).collect()),
            Jb::Obj(_) => Err(invalid("cannot extract elements from an object")),
            _ => Err(invalid("cannot extract elements from a scalar")),
        },
        JsonSrf::ArrayElements { jsonb: false, text } => {
            let src = txt(&a[0]);
            match parse(src, text)?.v {
                JVal::Arr(v) => Ok(v.iter().map(|x| json_result(Some(x), src, text)).collect()),
                JVal::Obj(_) => Err(invalid(format!("cannot call {name} on a non-array"))),
                _ => Err(invalid(format!("cannot call {name} on a scalar"))),
            }
        }
        JsonSrf::Each { jsonb, text } => {
            let desc = Arc::new(JsonSrf::each_desc(jsonb, text));
            let row = |k: &str, v: Datum| Datum::Record(Arc::new(RecordVal::new(vec![Datum::Text(k.to_string()), v], desc.clone())));
            if jsonb {
                return match jb(&a[0]) {
                    Jb::Obj(p) => Ok(p.iter().map(|(k, x)| row(k, jsonb_result(Some(x), text))).collect()),
                    _ => Err(invalid(format!("cannot call {name} on a non-object"))),
                };
            }
            let src = txt(&a[0]);
            match parse(src, true)?.v {
                JVal::Obj(p) => Ok(p.iter().map(|(k, x)| row(k, json_result(Some(x), src, text))).collect()),
                JVal::Arr(_) => Err(invalid("cannot deconstruct an array as an object")),
                _ => Err(invalid("cannot deconstruct a scalar")),
            }
        }
        JsonSrf::ObjectKeys { jsonb } => {
            let bad = |arr: bool| Err(invalid(format!("cannot call {name} on {}", if arr { "an array" } else { "a scalar" })));
            if jsonb {
                return match jb(&a[0]) {
                    Jb::Obj(p) => Ok(p.iter().map(|(k, _)| Datum::Text(k.clone())).collect()),
                    j => bad(!j.is_scalar()),
                };
            }
            match parse(txt(&a[0]), true)?.v {
                JVal::Obj(p) => Ok(p.into_iter().map(|(k, _)| Datum::Text(k)).collect()),
                JVal::Arr(_) => bad(true),
                _ => bad(false),
            }
        }
        JsonSrf::PathQuery { tz } => {
            let mut warnings = vec![];
            let r = super::jsonpath_exec::query(tz, a, &mut warnings);
            ctx.session.warn(warnings);
            r
        }
        JsonSrf::Record { .. } => unreachable!(),
    }
}

// ----------------------------------------------------------------------
// aggregates (json.c, jsonb.c); the arguments come converted by Conv
// ----------------------------------------------------------------------

/// JsonAggState / JsonbAggState
#[derive(Debug, Clone)]
pub struct JsonAgg {
    buf: String,
    items: Vec<Jb>,
    pairs: Vec<(String, Jb)>,
    /// the keys seen, for the unique variants
    keys: std::collections::HashSet<String>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AggKind {
    jsonb: bool,
    object: bool,
    strict: bool,
    unique: bool,
}

impl AggKind {
    /// from the transition function's name
    pub fn from_src(src: &str) -> Option<AggKind> {
        let base = src.strip_suffix("_transfn")?;
        let (jsonb, rest) = match base.strip_prefix("jsonb_") {
            Some(r) => (true, r),
            None => (false, base.strip_prefix("json_")?),
        };
        let (object, rest) = match rest.strip_prefix("object_agg") {
            Some(r) => (true, r),
            None => (false, rest.strip_prefix("agg")?),
        };
        let (unique, strict) = match rest {
            "" => (false, false),
            "_strict" => (false, true),
            "_unique" => (true, false),
            "_unique_strict" => (true, true),
            _ => return None,
        };
        Some(AggKind { jsonb, object, strict, unique })
    }

    /// The conversion of the aggregate's `i`th argument
    pub fn conv(self, i: usize) -> Conv {
        if self.object && i == 0 {
            Conv::Key
        } else if self.jsonb {
            Conv::Jsonb
        } else {
            Conv::Json
        }
    }
}

impl JsonAgg {
    pub fn new(k: AggKind) -> Self {
        let buf = match (k.jsonb, k.object) {
            (true, _) => String::new(),
            (false, false) => "[".into(),
            (false, true) => "{ ".into(),
        };
        JsonAgg { buf, items: vec![], pairs: vec![], keys: Default::default() }
    }

    pub fn add(&mut self, k: AggKind, a: &[Datum], arg_type: &DataType) -> PgResult<()> {
        let val = a.last().unwrap();
        if !k.object {
            if k.strict && val.is_null() {
                return Ok(());
            }
            if k.jsonb {
                self.items.push(if val.is_null() { Jb::Null } else { jb(val).clone() });
                return Ok(());
            }
            let first = self.buf.len() == 1;
            if !first {
                self.buf.push_str(", ");
            }
            let s = if val.is_null() { "null" } else { txt(val) };
            if !first && !val.is_null() && is_container_type(arg_type) {
                self.buf.push_str("\n ");
            }
            crate::memory::check_enlarge_len(self.buf.len(), s.len())?;
            self.buf.push_str(s);
            return Ok(());
        }
        if a[0].is_null() {
            return Err(if k.jsonb { invalid("field name must not be null") } else { null_key() });
        }
        let key = txt(&a[0]);
        if k.unique && !self.keys.insert(key.to_string()) {
            let m = "duplicate JSON object key value";
            let mut shown = String::new();
            escape_json(&mut shown, key);
            return Err(PgError::new("22030", if k.jsonb { m.to_string() } else { format!("{m}: {shown}") }));
        }
        if k.strict && val.is_null() {
            return Ok(());
        }
        if k.jsonb {
            self.pairs.push((key.to_string(), if val.is_null() { Jb::Null } else { jb(val).clone() }));
            return Ok(());
        }
        if self.buf.len() > 2 {
            self.buf.push_str(", ");
        }
        escape_json(&mut self.buf, key);
        self.buf.push_str(" : ");
        let s = if val.is_null() { "null" } else { txt(val) };
        crate::memory::check_enlarge_len(self.buf.len(), s.len())?;
        self.buf.push_str(s);
        Ok(())
    }

    pub fn finish(&self, finalfn: &str) -> Datum {
        match finalfn {
            "json_agg_finalfn" => Datum::Text(format!("{}]", self.buf)),
            "json_object_agg_finalfn" => Datum::Text(format!("{} }}", self.buf)),
            "jsonb_agg_finalfn" => datum(Jb::Arr(self.items.clone())),
            _ => datum(object(self.pairs.clone())),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn jsonb_text_and_storage() {
        let j = jsonb_in(r#" {"bb":1.50, "a":[1,null,"x\ny"], "bb":2, "c":{}} "#).unwrap();
        assert_eq!(j.to_text(), r#"{"a": [1, null, "x\ny"], "c": {}, "bb": 2}"#);
        let mut b = Vec::new();
        j.encode(&mut b);
        let mut r = &b[..];
        assert_eq!(Jb::decode(&mut r).unwrap(), j);
        assert!(r.is_empty());
        assert!(Jb::decode(&mut &b[..b.len() - 1]).is_none());
    }

    #[test]
    fn errors() {
        for (s, d) in [
            ("", "The input string ended unexpectedly."),
            ("{\"a\":1", "The input string ended unexpectedly."),
            ("[1,]", "Expected JSON value, but found \"]\"."),
            ("{\"a\" 1}", "Expected \":\", but found \"1\"."),
            ("01", "Token \"01\" is invalid."),
            ("\"\\v\"", "Escape sequence \"\\v\" is invalid."),
            ("1 2", "Expected end of input, but found \"2\"."),
        ] {
            assert_eq!(parse(s, true).unwrap_err().detail.as_deref(), Some(d), "{s}");
        }
    }

    #[test]
    fn order_and_containment() {
        let j = |s: &str| jsonb_in(s).unwrap();
        for w in ["[]", "null", "\"a\"", "1", "true", "[1]", "[1,2]", "{}", "{\"a\":1}"].windows(2) {
            assert_eq!(cmp(&j(w[0]), &j(w[1])), Ordering::Less, "{w:?}");
        }
        assert!(contains(&j(r#"{"a":[1,{"b":2,"c":3}],"d":4}"#), &j(r#"{"a":[{"b":2}]}"#)));
        assert!(contains(&j("[1,2]"), &j("2")));
        assert!(!contains(&j("2"), &j("[2]")));
    }
}
