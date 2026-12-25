//! Port of the core scanner, src/backend/parser/scan.l (PostgreSQL 19.0),
//! plus the part of parser.c `base_yylex` that turns U&'' strings and U&""
//! identifiers (with an optional UESCAPE clause) into ordinary tokens
//! (`str_udeescape`, `check_uescapechar`).
//!
//! Like the flex scanner, which the grammar calls one token at a time, a
//! lexical error is not raised when it is found: the token list ends there
//! and the error is reported when the parser asks for that token, so a
//! syntax error earlier in the statement wins. `tokenize` therefore returns
//! the tokens and the pending error.
//!
//! The scanner works on bytes, as flex does: every byte with the high bit set
//! may start or continue an identifier (`ident_start`, `ident_cont`), and
//! identifiers are folded to lower case for ASCII letters only
//! (`downcase_identifier` for a multibyte server encoding).
//!
//! Portions Copyright (c) 1996-2026, PostgreSQL Global Development Group
//! Portions Copyright (c) 1994, Regents of the University of California

use crate::error::{PgError, PgResult, code};
use std::cell::RefCell;

/// NAMEDATALEN of a standard build
pub const NAMEDATALEN: usize = 64;

#[derive(Debug, Clone, PartialEq)]
pub enum Token {
    /// identifier or keyword (IDENT and the keyword tokens): folded to lower
    /// case and truncated; the parser decides which words are keywords, which
    /// lets non-reserved keywords be identifiers
    Word(String),
    /// "quoted identifier" or U&"identifier" (IDENT)
    QuotedIdent(String),
    /// ICONST: an integer that fits int4, as its decimal value
    Integer(String),
    /// FCONST: a decimal, exponent or too-large integer literal as written
    Float(String),
    /// SCONST: 'string', E'string', U&'string', $$string$$
    String(String),
    /// BCONST / XCONST: B'...' and X'...', marked with a leading b or x
    BitString(String),
    /// PARAM: $1, $2, ...
    Param(usize),
    /// Op, the multi-character tokens (TYPECAST "::", DOT_DOT "..",
    /// COLON_EQUALS ":=", EQUALS_GREATER "=>", LESS_EQUALS "<=",
    /// GREATER_EQUALS ">=", NOT_EQUALS "<>" (also written "!=")) and the
    /// single-character operator tokens `+ - * / % ^ < > = :`
    Op(String),
    LParen,
    RParen,
    Comma,
    Semicolon,
    Dot,
    LBracket,
    RBracket,
    /// {other}: any other character, returned as itself
    Other(char),
    Eof,
}

#[derive(Debug, Clone)]
pub struct Spanned {
    pub tok: Token,
    /// byte offset of the token's first byte (yylloc)
    pub pos: usize,
    /// byte offset just past the token (the end of yytext)
    pub end: usize,
}

/// The tokens of a query string. When `err` is set, the last token is an
/// `Eof` at the place of the error.
pub struct Scanned {
    pub toks: Vec<Spanned>,
    pub err: Option<PgError>,
}

thread_local! {
    static NOTICES: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
}

/// NOTICE messages raised while scanning (identifier truncation), oldest
/// first, since the last call.
pub fn take_notices() -> Vec<String> {
    NOTICES.with(|n| std::mem::take(&mut *n.borrow_mut()))
}

/// pg_mbstrlen_with_len(): characters in the first `bytes` bytes (a
/// partial character counts as one), plus one for the 1-based position
/// scanner_errposition() reports.
pub fn char_position(sql: &str, bytes: usize) -> usize {
    let mut n = 0;
    for (i, _) in sql.char_indices() {
        if i >= bytes {
            break;
        }
        n += 1;
    }
    n + 1
}

fn is_space(c: u8) -> bool {
    matches!(c, b' ' | b'\t' | b'\n' | b'\r' | 0x0c | 0x0b)
}
fn is_newline(c: u8) -> bool {
    c == b'\n' || c == b'\r'
}
fn ident_start(c: u8) -> bool {
    c.is_ascii_alphabetic() || c == b'_' || c >= 0x80
}
fn ident_cont(c: u8) -> bool {
    ident_start(c) || c.is_ascii_digit() || c == b'$'
}
fn dolq_cont(c: u8) -> bool {
    ident_start(c) || c.is_ascii_digit()
}
fn op_char(c: u8) -> bool {
    b"~!@#^&|`?+-*/%<>=".contains(&c)
}
fn self_char(c: u8) -> bool {
    b",()[].;:+-*/%^<>=".contains(&c)
}

/// downcase_identifier() for a multibyte encoding: ASCII letters only
fn downcase(s: &[u8]) -> Vec<u8> {
    s.iter().map(|c| c.to_ascii_lowercase()).collect()
}

/// truncate_identifier(): clip to NAMEDATALEN-1 bytes at a character
/// boundary (pg_mbcliplen), with a NOTICE
fn truncate_identifier(s: String) -> String {
    if s.len() < NAMEDATALEN {
        return s;
    }
    let mut cut = NAMEDATALEN - 1;
    while !s.is_char_boundary(cut) {
        cut -= 1;
    }
    let t = s[..cut].to_string();
    NOTICES.with(|n| n.borrow_mut().push(format!("identifier \"{s}\" will be truncated to \"{t}\"")));
    t
}

/// report_invalid_encoding() for UTF8, as pg_verifymbstr raises it
fn verify_utf8(buf: Vec<u8>) -> PgResult<String> {
    // a NUL byte is invalid too
    if let Some(z) = buf.iter().position(|c| *c == 0)
        && std::str::from_utf8(&buf[..z]).is_ok()
    {
        return Err(PgError::new(code::CHARACTER_NOT_IN_REPERTOIRE, "invalid byte sequence for encoding \"UTF8\": 0x00"));
    }
    match String::from_utf8(buf) {
        Ok(s) => Ok(s),
        Err(e) => {
            let b = e.as_bytes();
            let at = e.utf8_error().valid_up_to();
            let first = b[at];
            let l = match first {
                0xc0..=0xdf => 2,
                0xe0..=0xef => 3,
                0xf0..=0xf7 => 4,
                _ => 1,
            };
            let n = l.min(b.len() - at).min(8);
            let bytes: Vec<String> = b[at..at + n].iter().map(|c| format!("0x{c:02x}")).collect();
            Err(PgError::new(code::CHARACTER_NOT_IN_REPERTOIRE, format!("invalid byte sequence for encoding \"UTF8\": {}", bytes.join(" "))))
        }
    }
}

/// is_valid_unicode_codepoint()
fn valid_codepoint(c: u32) -> bool {
    c > 0 && c <= 0x10ffff
}
fn surrogate_first(c: u32) -> bool {
    (0xd800..=0xdbff).contains(&c)
}
fn surrogate_second(c: u32) -> bool {
    (0xdc00..=0xdfff).contains(&c)
}
fn surrogate_pair(a: u32, b: u32) -> u32 {
    ((a & 0x3ff) << 10) + 0x10000 + (b & 0x3ff)
}
fn push_char(out: &mut Vec<u8>, c: u32) {
    let ch = char::from_u32(c).expect("valid code point");
    let mut buf = [0u8; 4];
    out.extend_from_slice(ch.encode_utf8(&mut buf).as_bytes());
}

/// The quoted-string states of scan.l that share the xqs lookahead
#[derive(Clone, Copy, PartialEq)]
enum StrKind {
    /// xq: '...'
    Plain,
    /// xe: E'...'
    Escape,
    /// xus: U&'...'
    Unicode,
    /// xb: B'...'
    Bit,
    /// xh: X'...'
    Hex,
}

/// a token before the UIDENT/USCONST pass
enum Raw {
    Tok(Token),
    /// USCONST / UIDENT: the literal before Unicode de-escaping
    UStr(String),
    UIdent(String),
}

struct Lexer<'a> {
    sql: &'a str,
    b: &'a [u8],
    i: usize,
    out: Vec<(Raw, usize, usize)>,
}

impl<'a> Lexer<'a> {
    fn at(&self, i: usize) -> u8 {
        self.b.get(i).copied().unwrap_or(0)
    }

    /// scanner_yyerror(): "<msg> at end of input" when yylloc is at the end
    /// of the buffer, else "<msg> at or near "<yytext>""
    fn yyerror(&self, msg: &str, loc: usize, text_end: usize) -> PgError {
        let pos = char_position(self.sql, loc);
        if loc >= self.b.len() {
            PgError::new(code::SYNTAX_ERROR, format!("{msg} at end of input")).with_position(pos)
        } else {
            let text = String::from_utf8_lossy(&self.b[loc..text_end.min(self.b.len())]);
            PgError::new(code::SYNTAX_ERROR, format!("{msg} at or near \"{text}\"")).with_position(pos)
        }
    }

    fn push(&mut self, t: Token, pos: usize, end: usize) {
        self.out.push((Raw::Tok(t), pos, end));
        self.i = end;
    }

    fn run(&mut self) -> PgResult<()> {
        while self.i < self.b.len() {
            let start = self.i;
            let c = self.b[start];
            // {whitespace}
            if is_space(c) {
                self.i += 1;
                continue;
            }
            if c == b'-' && self.at(start + 1) == b'-' {
                while self.i < self.b.len() && !is_newline(self.b[self.i]) {
                    self.i += 1;
                }
                continue;
            }
            // {xcstart}: /* comments nest
            if c == b'/' && self.at(start + 1) == b'*' {
                self.comment(start)?;
                continue;
            }
            if ident_start(c) {
                let n = self.at(start + 1);
                match c {
                    // {xbstart}, {xhstart}
                    b'b' | b'B' if n == b'\'' => {
                        let (s, end) = self.string(start, start + 1, StrKind::Bit)?;
                        self.push(Token::BitString(s), start, end);
                        continue;
                    }
                    b'x' | b'X' if n == b'\'' => {
                        let (s, end) = self.string(start, start + 1, StrKind::Hex)?;
                        self.push(Token::BitString(s), start, end);
                        continue;
                    }
                    // {xnstart}: NCHAR, then the string from the quote
                    b'n' | b'N' if n == b'\'' => {
                        self.push(Token::Word("nchar".into()), start, start + 1);
                        continue;
                    }
                    // {xestart}
                    b'e' | b'E' if n == b'\'' => {
                        let (s, end) = self.string(start, start + 1, StrKind::Escape)?;
                        self.push(Token::String(s), start, end);
                        continue;
                    }
                    // {xusstart}, {xuistart}; {xufailed} is just the identifier "u"
                    b'u' | b'U' if n == b'&' && self.at(start + 2) == b'\'' => {
                        let (s, end) = self.string(start, start + 2, StrKind::Unicode)?;
                        self.out.push((Raw::UStr(s), start, end));
                        self.i = end;
                        continue;
                    }
                    b'u' | b'U' if n == b'&' && self.at(start + 2) == b'"' => {
                        let (s, end) = self.quoted_ident(start, start + 2)?;
                        self.out.push((Raw::UIdent(s), start, end));
                        self.i = end;
                        continue;
                    }
                    _ => {}
                }
                // {identifier}
                let mut j = start + 1;
                while j < self.b.len() && ident_cont(self.b[j]) {
                    j += 1;
                }
                let w = String::from_utf8(downcase(&self.b[start..j])).expect("ASCII folding keeps UTF-8");
                self.push(Token::Word(truncate_identifier(w)), start, j);
                continue;
            }
            // {dot_dot} before {numeric} before {self}
            if c == b'.' && self.at(start + 1) == b'.' {
                self.push(Token::Op("..".into()), start, start + 2);
                continue;
            }
            if c.is_ascii_digit() || (c == b'.' && self.at(start + 1).is_ascii_digit()) {
                let (tok, len) = scan_number(self.sql, start)?;
                self.push(tok, start, start + len);
                continue;
            }
            if c == b'$' {
                self.dollar(start)?;
                continue;
            }
            if c == b'"' {
                let (s, end) = self.quoted_ident(start, start)?;
                self.push(Token::QuotedIdent(truncate_identifier(s)), start, end);
                continue;
            }
            if c == b'\'' {
                let (s, end) = self.string(start, start, StrKind::Plain)?;
                self.push(Token::String(s), start, end);
                continue;
            }
            if c == b':' {
                match self.at(start + 1) {
                    b':' => self.push(Token::Op("::".into()), start, start + 2),
                    b'=' => self.push(Token::Op(":=".into()), start, start + 2),
                    _ => self.push(Token::Op(":".into()), start, start + 1),
                }
                continue;
            }
            if op_char(c) {
                self.operator(start)?;
                continue;
            }
            let punct = match c {
                b'(' => Some(Token::LParen),
                b')' => Some(Token::RParen),
                b',' => Some(Token::Comma),
                b';' => Some(Token::Semicolon),
                b'.' => Some(Token::Dot),
                b'[' => Some(Token::LBracket),
                b']' => Some(Token::RBracket),
                _ => None,
            };
            match punct {
                Some(t) => self.push(t, start, start + 1),
                // {other}
                None => self.push(Token::Other(c as char), start, start + 1),
            }
        }
        Ok(())
    }

    /// the <xc> state
    fn comment(&mut self, start: usize) -> PgResult<()> {
        let mut depth = 0;
        let mut i = start + 2;
        loop {
            if i >= self.b.len() {
                self.i = i;
                return Err(self.yyerror("unterminated /* comment", start, self.b.len()));
            }
            if self.b[i] == b'/' && self.at(i + 1) == b'*' {
                depth += 1;
                i += 2;
            } else if self.b[i] == b'*' && self.at(i + 1) == b'/' {
                i += 2;
                if depth == 0 {
                    self.i = i;
                    return Ok(());
                }
                depth -= 1;
            } else {
                i += 1;
            }
        }
    }

    /// <xd>/<xui>: a delimited identifier whose opening quote is at `q`
    fn quoted_ident(&mut self, start: usize, q: usize) -> PgResult<(String, usize)> {
        let mut out = Vec::new();
        let mut i = q + 1;
        loop {
            if i >= self.b.len() {
                return Err(self.yyerror("unterminated quoted identifier", start, self.b.len()));
            }
            if self.b[i] == b'"' {
                if self.at(i + 1) == b'"' {
                    out.push(b'"');
                    i += 2;
                    continue;
                }
                i += 1;
                break;
            }
            out.push(self.b[i]);
            i += 1;
        }
        if out.is_empty() {
            return Err(self.yyerror("zero-length delimited identifier", start, i));
        }
        Ok((String::from_utf8(out).expect("bytes of a UTF-8 query"), i))
    }

    /// The quoted-string states; `q` is the opening quote. Returns the
    /// literal and the end of the token. Adjacent literals separated by
    /// whitespace containing a newline continue the string ({quotecontinue}).
    fn string(&mut self, start: usize, q: usize, kind: StrKind) -> PgResult<(String, usize)> {
        let mut out: Vec<u8> = match kind {
            StrKind::Bit => vec![b'b'],
            StrKind::Hex => vec![b'x'],
            _ => Vec::new(),
        };
        let mut saw_non_ascii = false;
        let mut i = q + 1;
        let unterminated = match kind {
            StrKind::Bit => "unterminated bit string literal",
            StrKind::Hex => "unterminated hexadecimal string literal",
            _ => "unterminated quoted string",
        };
        loop {
            if i >= self.b.len() {
                return Err(self.yyerror(unterminated, start, self.b.len()));
            }
            let c = self.b[i];
            if c == b'\'' {
                if self.at(i + 1) == b'\'' && !matches!(kind, StrKind::Bit | StrKind::Hex) {
                    // {xqdouble}
                    out.push(b'\'');
                    i += 2;
                    continue;
                }
                i += 1;
                // <xqs>: look for a continuation
                if let Some(next) = self.quote_continue(i) {
                    i = next + 1;
                    continue;
                }
                break;
            }
            if kind == StrKind::Escape && c == b'\\' {
                i = self.escape(i, &mut out, &mut saw_non_ascii)?;
                continue;
            }
            out.push(c);
            i += 1;
        }
        let s = if saw_non_ascii { verify_utf8(out)? } else { String::from_utf8(out).expect("bytes of a UTF-8 query") };
        Ok((s, i))
    }

    /// {quotecontinue}: whitespace that includes a newline, then a quote.
    /// Returns the position of that quote.
    fn quote_continue(&self, mut i: usize) -> Option<usize> {
        // {non_newline_whitespace}*
        loop {
            match self.at(i) {
                b' ' | b'\t' | 0x0c | 0x0b => i += 1,
                b'-' if self.at(i + 1) == b'-' => {
                    while i < self.b.len() && !is_newline(self.b[i]) {
                        i += 1;
                    }
                }
                _ => break,
            }
        }
        // {newline}
        if !is_newline(self.at(i)) {
            return None;
        }
        i += 1;
        // {special_whitespace}*: spaces, or a comment followed by a newline
        loop {
            if i < self.b.len() && is_space(self.b[i]) {
                i += 1;
            } else if self.at(i) == b'-' && self.at(i + 1) == b'-' {
                let mut j = i;
                while j < self.b.len() && !is_newline(self.b[j]) {
                    j += 1;
                }
                if !is_newline(self.at(j)) {
                    return None;
                }
                i = j + 1;
            } else {
                break;
            }
        }
        (self.at(i) == b'\'').then_some(i)
    }

    /// A backslash sequence in <xe> (and the <xeu> state for the second
    /// half of a surrogate pair). `i` is at the backslash; returns the
    /// position after the sequence.
    fn escape(&self, i: usize, out: &mut Vec<u8>, saw_non_ascii: &mut bool) -> PgResult<usize> {
        let hex_run = |from: usize, max: usize| {
            let mut n = 0;
            while n < max && self.at(from + n).is_ascii_hexdigit() {
                n += 1;
            }
            n
        };
        let e = self.at(i + 1);
        if i + 1 >= self.b.len() {
            // <xe>. : a backslash just before the end
            out.push(b'\\');
            return Ok(i + 1);
        }
        match e {
            b'u' | b'U' => {
                let want = if e == b'u' { 4 } else { 8 };
                let n = hex_run(i + 2, want);
                if n < want {
                    // {xeunicodefail}
                    return Err(PgError::new(code::INVALID_ESCAPE_SEQUENCE, "invalid Unicode escape")
                        .with_hint("Unicode escapes must be \\uXXXX or \\UXXXXXXXX.")
                        .with_position(char_position(self.sql, i)));
                }
                let end = i + 2 + want;
                let c = u32::from_str_radix(&self.sql[i + 2..end], 16).unwrap_or(u32::MAX);
                if surrogate_first(c) {
                    // <xeu>: the second half must follow at once
                    let j = end;
                    if self.at(j) == b'\\' && matches!(self.at(j + 1), b'u' | b'U') {
                        let want2 = if self.at(j + 1) == b'u' { 4 } else { 8 };
                        let n2 = hex_run(j + 2, want2);
                        if n2 < want2 {
                            return Err(PgError::new(code::INVALID_ESCAPE_SEQUENCE, "invalid Unicode escape")
                                .with_hint("Unicode escapes must be \\uXXXX or \\UXXXXXXXX.")
                                .with_position(char_position(self.sql, j)));
                        }
                        let end2 = j + 2 + want2;
                        let c2 = u32::from_str_radix(&self.sql[j + 2..end2], 16).unwrap_or(u32::MAX);
                        if !surrogate_second(c2) {
                            return Err(self.yyerror("invalid Unicode surrogate pair", j, end2));
                        }
                        push_char(out, surrogate_pair(c, c2));
                        return Ok(end2);
                    }
                    let len = self.sql[j.min(self.sql.len())..].chars().next().map_or(1, |ch| ch.len_utf8());
                    return Err(self.yyerror("invalid Unicode surrogate pair", j, j + len));
                }
                if surrogate_second(c) {
                    return Err(self.yyerror("invalid Unicode surrogate pair", i, end));
                }
                if !valid_codepoint(c) {
                    // addunicode()
                    return Err(self.yyerror("invalid Unicode escape value", i, end));
                }
                push_char(out, c);
                Ok(end)
            }
            b'0'..=b'7' => {
                // {xeoctesc}: up to three octal digits, kept to one byte
                let mut n = 0;
                while n < 3 && (b'0'..=b'7').contains(&self.at(i + 1 + n)) {
                    n += 1;
                }
                let v = u32::from_str_radix(&self.sql[i + 1..i + 1 + n], 8).unwrap() as u8;
                out.push(v);
                if v == 0 || v >= 0x80 {
                    *saw_non_ascii = true;
                }
                Ok(i + 1 + n)
            }
            b'x' if self.at(i + 2).is_ascii_hexdigit() => {
                // {xehexesc}
                let n = hex_run(i + 2, 2);
                let v = u8::from_str_radix(&self.sql[i + 2..i + 2 + n], 16).unwrap();
                out.push(v);
                if v == 0 || v >= 0x80 {
                    *saw_non_ascii = true;
                }
                Ok(i + 2 + n)
            }
            _ => {
                // {xeescape}: unescape_single_char(); \' is accepted, as
                // backslash_quote = safe_encoding allows for UTF8
                let v = match e {
                    b'b' => 0x08,
                    b'f' => 0x0c,
                    b'n' => b'\n',
                    b'r' => b'\r',
                    b't' => b'\t',
                    b'v' => 0x0b,
                    other => {
                        if other >= 0x80 {
                            *saw_non_ascii = true;
                        }
                        other
                    }
                };
                out.push(v);
                Ok(i + 2)
            }
        }
    }

    /// {param}, {param_junk}, {dolqdelim} and the <xdolq> state, {dolqfailed}
    fn dollar(&mut self, start: usize) -> PgResult<()> {
        if self.at(start + 1).is_ascii_digit() {
            let mut j = start + 1;
            while self.at(j).is_ascii_digit() {
                j += 1;
            }
            if ident_start(self.at(j)) {
                let mut e = j;
                while e < self.b.len() && ident_cont(self.b[e]) {
                    e += 1;
                }
                return Err(self.yyerror("trailing junk after parameter", start, e));
            }
            let Ok(n) = crate::adt::numutils::pg_strtoint32(&self.sql[start + 1..j]) else {
                return Err(self.yyerror("parameter number too large", start, j));
            };
            self.push(Token::Param(n as usize), start, j);
            return Ok(());
        }
        let mut j = start + 1;
        if ident_start(self.at(j)) {
            j += 1;
            while j < self.b.len() && dolq_cont(self.b[j]) {
                j += 1;
            }
        }
        if self.at(j) != b'$' {
            // {dolqfailed} or a lone $: {other}
            self.push(Token::Other('$'), start, start + 1);
            return Ok(());
        }
        let tag = &self.sql[start..=j];
        let body = j + 1;
        match self.sql[body..].find(tag) {
            Some(n) => {
                let s = self.sql[body..body + n].to_string();
                self.push(Token::String(s), start, body + n + tag.len());
                Ok(())
            }
            None => Err(self.yyerror("unterminated dollar-quoted string", start, self.b.len())),
        }
    }

    /// {operator} with its trimming rules, and the tokens it can reduce to
    fn operator(&mut self, start: usize) -> PgResult<()> {
        let mut j = start;
        while j < self.b.len() && op_char(self.b[j]) {
            j += 1;
        }
        let text = &self.b[start..j];
        let mut nchars = text.len();
        // stop at an embedded comment start
        let find = |pat: &[u8]| text.windows(2).position(|w| w == pat);
        let cut = match (find(b"/*"), find(b"--")) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
        if let Some(c) = cut {
            nchars = c;
        }
        // a multi-character operator may end in + or - only if it holds
        // a character that is not a SQL operator character
        if nchars > 1 && matches!(text[nchars - 1], b'+' | b'-') && !text[..nchars - 1].iter().any(|c| b"~!@#^&|`?%".contains(c)) {
            loop {
                nchars -= 1;
                if !(nchars > 1 && matches!(text[nchars - 1], b'+' | b'-')) {
                    break;
                }
            }
        }
        let op = std::str::from_utf8(&text[..nchars]).unwrap();
        if nchars == 1 && self_char(text[0]) {
            self.push(Token::Op(op.into()), start, start + 1);
            return Ok(());
        }
        if op == "!=" {
            self.push(Token::Op("<>".into()), start, start + 2);
            return Ok(());
        }
        if nchars >= NAMEDATALEN {
            return Err(self.yyerror("operator too long", start, start + nchars));
        }
        self.push(Token::Op(op.into()), start, start + nchars);
        Ok(())
    }
}

/// check_uescapechar()
fn uescape_char_ok(c: u8) -> bool {
    !(c.is_ascii_hexdigit() || c == b'+' || c == b'\'' || c == b'"' || is_space(c))
}

/// str_udeescape(): `position` is the byte offset of the U& token; error
/// cursors point at the escape (offset in the literal, plus 3 for U&")
fn udeescape(sql: &str, s: &str, esc: u8, position: usize) -> PgResult<String> {
    let b = s.as_bytes();
    let at = |i: usize| b.get(i).copied().unwrap_or(0);
    let cursor = |i: usize| char_position(sql, i + position + 3);
    let invalid_pair = |i: usize| PgError::new(code::SYNTAX_ERROR, "invalid Unicode surrogate pair").with_position(cursor(i));
    let mut out = Vec::new();
    let mut pair_first = 0u32;
    let mut i = 0;
    while i < b.len() {
        if b[i] != esc {
            if pair_first != 0 {
                return Err(invalid_pair(i));
            }
            out.push(b[i]);
            i += 1;
            continue;
        }
        let hexes = |from: usize, n: usize| (0..n).all(|k| at(from + k).is_ascii_hexdigit());
        let (code_point, len) = if at(i + 1) == esc {
            if pair_first != 0 {
                return Err(invalid_pair(i));
            }
            out.push(esc);
            i += 2;
            continue;
        } else if hexes(i + 1, 4) {
            (u32::from_str_radix(&s[i + 1..i + 5], 16).unwrap(), 5)
        } else if at(i + 1) == b'+' && hexes(i + 2, 6) {
            (u32::from_str_radix(&s[i + 2..i + 8], 16).unwrap(), 8)
        } else {
            return Err(PgError::new(code::SYNTAX_ERROR, "invalid Unicode escape")
                .with_hint("Unicode escapes must be \\XXXX or \\+XXXXXX.")
                .with_position(cursor(i)));
        };
        if !valid_codepoint(code_point) {
            return Err(PgError::new(code::SYNTAX_ERROR, "invalid Unicode escape value").with_position(cursor(i)));
        }
        let mut cp = code_point;
        if pair_first != 0 {
            if surrogate_second(cp) {
                cp = surrogate_pair(pair_first, cp);
                pair_first = 0;
            } else {
                return Err(invalid_pair(i));
            }
        } else if surrogate_second(cp) {
            return Err(invalid_pair(i));
        }
        if surrogate_first(cp) {
            pair_first = cp;
        } else {
            push_char(&mut out, cp);
        }
        i += len;
    }
    if pair_first != 0 {
        return Err(invalid_pair(i));
    }
    Ok(String::from_utf8(out).expect("UTF-8 in, UTF-8 out"))
}

/// Scan a query string into tokens, ending with Eof. A lexical error
/// stops the scan; it is returned beside the tokens read so far.
pub fn tokenize(sql: &str) -> Scanned {
    let mut lx = Lexer { sql, b: sql.as_bytes(), i: 0, out: Vec::new() };
    let mut err = lx.run().err();
    let raw = std::mem::take(&mut lx.out);
    // base_yylex(): UIDENT/USCONST [UESCAPE SCONST]
    let mut toks: Vec<Spanned> = Vec::with_capacity(raw.len() + 1);
    let mut it = raw.into_iter().peekable();
    let mut stop = None;
    while let Some((r, pos, end)) = it.next() {
        let (lit, ident) = match r {
            Raw::Tok(t) => {
                toks.push(Spanned { tok: t, pos, end });
                continue;
            }
            Raw::UStr(s) => (s, false),
            Raw::UIdent(s) => (s, true),
        };
        let mut esc = b'\\';
        let mut tok_end = end;
        if matches!(it.peek(), Some((Raw::Tok(Token::Word(w)), _, _)) if w == "uescape") {
            it.next();
            // the third token: errors here point at it
            let third = it.next();
            if third.is_none() && err.is_some() {
                // the third token is where the scan failed
                stop = Some((pos, err.take().unwrap()));
                break;
            }
            let at_third = |msg: &str| match &third {
                Some((_, p, e)) => lx.yyerror(msg, *p, *e),
                None => lx.yyerror(msg, sql.len(), sql.len()),
            };
            match &third {
                Some((Raw::Tok(Token::String(e)), _, e_end)) => {
                    if e.len() != 1 || !uescape_char_ok(e.as_bytes()[0]) {
                        stop = Some((pos, at_third("invalid Unicode escape character")));
                        break;
                    }
                    esc = e.as_bytes()[0];
                    tok_end = *e_end;
                }
                _ => {
                    stop = Some((pos, at_third("UESCAPE must be followed by a simple string literal")));
                    break;
                }
            }
        }
        match udeescape(sql, &lit, esc, pos) {
            Ok(s) => {
                let tok = if ident { Token::QuotedIdent(truncate_identifier(s)) } else { Token::String(s) };
                toks.push(Spanned { tok, pos, end: tok_end });
            }
            Err(e) => {
                stop = Some((pos, e));
                break;
            }
        }
    }
    let eof_at = match stop {
        Some((p, e)) => {
            err = Some(e);
            p
        }
        None => match &err {
            Some(_) => lx.i.min(sql.len()),
            None => sql.len(),
        },
    };
    toks.push(Spanned { tok: Token::Eof, pos: eof_at, end: eof_at });
    Scanned { toks, err }
}

/// tokenize() for callers that want the lexical error at once
pub fn tokenize_strict(sql: &str) -> PgResult<Vec<Spanned>> {
    let s = tokenize(sql);
    match s.err {
        Some(e) => Err(e),
        None => Ok(s.toks),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn toks(s: &str) -> Vec<Token> {
        tokenize_strict(s).unwrap().into_iter().map(|t| t.tok).collect()
    }

    #[test]
    fn basics() {
        assert_eq!(
            toks("SELECT \"Foo\", 'it''s', 1.5e3, $1 FROM t -- c\n;"),
            vec![
                Token::Word("select".into()),
                Token::QuotedIdent("Foo".into()),
                Token::Comma,
                Token::String("it's".into()),
                Token::Comma,
                Token::Float("1.5e3".into()),
                Token::Comma,
                Token::Param(1),
                Token::Word("from".into()),
                Token::Word("t".into()),
                Token::Semicolon,
                Token::Eof
            ]
        );
    }

    #[test]
    fn operators() {
        assert_eq!(toks("a<=-1")[1], Token::Op("<=".into()));
        assert_eq!(toks("a<=-1")[2], Token::Op("-".into()));
        assert_eq!(toks("a != b")[1], Token::Op("<>".into()));
        assert_eq!(toks("x::int")[1], Token::Op("::".into()));
        assert_eq!(toks("1..2")[1], Token::Op("..".into()));
        assert_eq!(toks("/* a /* nested */ b */ 1"), vec![Token::Integer("1".into()), Token::Eof]);
    }

    #[test]
    fn strings() {
        assert_eq!(toks("E'a\\nb'")[0], Token::String("a\nb".into()));
        assert_eq!(toks("'a'\n  'b'")[0], Token::String("ab".into()));
        assert_eq!(toks("'a' 'b'").len(), 3);
        assert_eq!(toks("U&'d\\0061t\\+000061'")[0], Token::String("data".into()));
        assert_eq!(toks("U&'d!0061t' UESCAPE '!'")[0], Token::String("dat".into()));
        assert_eq!(toks("E'\\u00e9\\xc3\\xa9'")[0], Token::String("éé".into()));
        assert_eq!(toks("$a$x$$a$")[0], Token::String("x$".into()));
    }

    #[test]
    fn identifiers() {
        assert_eq!(toks("ÉCOLE")[0], Token::Word("École".into()));
        assert_eq!(toks("a€b")[0], Token::Word("a€b".into()));
    }

    #[test]
    fn deferred_error() {
        let s = tokenize("select 1, 'abc");
        assert_eq!(s.toks.len(), 4);
        assert_eq!(s.err.unwrap().message, "unterminated quoted string at or near \"'abc\"");
    }
}

/// The numeric-literal rules of scan.l (PostgreSQL 19.0): decinteger,
/// hexinteger, octinteger, bininteger, numeric, real and their fail/junk
/// rules. Returns the token and its length. An integer that fits int4
/// becomes an Integer token holding its decimal value (ICONST, via
/// process_integer_literal); anything else keeps its text as a Float token
/// (FCONST), which the binder turns into int8 or numeric (make_const).
fn scan_number(sql: &str, start: usize) -> PgResult<(Token, usize)> {
    let b = sql.as_bytes();
    let at = |i: usize| b.get(i).copied().unwrap_or(0);
    let ident_start = |c: u8| c.is_ascii_alphabetic() || c == b'_' || c >= 0x80;
    let near = |end: usize| &sql[start..end.min(sql.len())];
    // SET_YYLLOC(): errors point at the literal (1-based, in characters)
    let pos = sql[..start].chars().count() + 1;
    let junk = |end: usize| {
        // {integer_junk} etc.: the literal followed by an identifier
        let mut e = end;
        while e < b.len() && (b[e].is_ascii_alphanumeric() || b[e] == b'_' || b[e] == b'$' || b[e] >= 0x80) {
            e += 1;
        }
        PgError::new(code::SYNTAX_ERROR, format!("trailing junk after numeric literal at or near \"{}\"", near(e))).with_position(pos)
    };
    // {digit}(_?{digit})* starting at i; returns the end
    let digits = |mut i: usize, is_digit: &dyn Fn(u8) -> bool| -> usize {
        if !is_digit(at(i)) {
            return i;
        }
        i += 1;
        loop {
            if is_digit(at(i)) {
                i += 1;
            } else if at(i) == b'_' && is_digit(at(i + 1)) {
                i += 2;
            } else {
                return i;
            }
        }
    };
    let dec = |c: u8| c.is_ascii_digit();
    let mut i = start;
    // hexinteger, octinteger, bininteger and their fail rules
    if at(i) == b'0' && matches!(at(i + 1), b'x' | b'X' | b'o' | b'O' | b'b' | b'B') {
        let (radix, kind): (u32, &str) = match at(i + 1) {
            b'x' | b'X' => (16, "hexadecimal"),
            b'o' | b'O' => (8, "octal"),
            _ => (2, "binary"),
        };
        let is_digit = move |c: u8| (c as char).is_digit(radix);
        let mut j = i + 2;
        // (_?{digit})+
        let mut any = false;
        loop {
            if is_digit(at(j)) {
                j += 1;
                any = true;
            } else if at(j) == b'_' && is_digit(at(j + 1)) {
                j += 2;
                any = true;
            } else {
                break;
            }
        }
        if !any {
            // {hexfail}: 0x or 0x_ (unless an identifier follows: junk)
            // flex takes the longest match: {integer_junk} ("0" followed by
            // an identifier) wins when that identifier is longer than the
            // fail text; on a tie the earlier {hexfail} rule wins
            let fail_end = if at(i + 2) == b'_' { i + 3 } else { i + 2 };
            let mut ident_end = i + 1;
            while ident_end < b.len() && (b[ident_end].is_ascii_alphanumeric() || b[ident_end] == b'_' || b[ident_end] == b'$' || b[ident_end] >= 0x80) {
                ident_end += 1;
            }
            if ident_end > fail_end {
                return Err(junk(i + 1));
            }
            return Err(PgError::new(code::SYNTAX_ERROR, format!("invalid {kind} integer at or near \"{}\"", near(fail_end))).with_position(pos));
        }
        if ident_start(at(j)) {
            return Err(junk(j));
        }
        return Ok((integer_token(&sql[start..j]), j - start));
    }
    let mut is_float = false;
    i = digits(i, &dec);
    if at(i) == b'.' && at(i + 1) != b'.' {
        // {numeric}
        is_float = true;
        i += 1;
        i = digits(i, &dec);
    }
    if matches!(at(i), b'e' | b'E') {
        let mut j = i + 1;
        if matches!(at(j), b'+' | b'-') {
            j += 1;
        }
        if dec(at(j)) {
            // {real}
            is_float = true;
            i = digits(j, &dec);
        } else if j > i + 1 {
            // {realfail}: an exponent sign with no digits
            return Err(PgError::new(code::SYNTAX_ERROR, format!("trailing junk after numeric literal at or near \"{}\"", near(j))).with_position(pos));
        }
    }
    if ident_start(at(i)) {
        return Err(junk(i));
    }
    let text = &sql[start..i];
    Ok((if is_float { Token::Float(text.to_string()) } else { integer_token(text) }, i - start))
}

/// process_integer_literal(): int4 if it fits, else a float constant
fn integer_token(text: &str) -> Token {
    match crate::adt::numutils::pg_strtoint32(text) {
        Ok(v) => Token::Integer(v.to_string()),
        Err(_) => Token::Float(text.to_string()),
    }
}
