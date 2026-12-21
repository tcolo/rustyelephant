//! SQL lexer, modeled on src/backend/parser/scan.l.
//! Unquoted identifiers are folded to lower case; "quoted" ones keep case.

use crate::error::{PgError, PgResult, code};

#[derive(Debug, Clone, PartialEq)]
pub enum Token {
    /// Unquoted word (already lower-cased). Keywords are words too; the
    /// parser decides, which lets non-reserved keywords be identifiers.
    Word(String),
    /// "Quoted identifier"
    QuotedIdent(String),
    /// Integer literal as written (may overflow int8 -> treated as float)
    Integer(String),
    /// Decimal / exponent literal
    Float(String),
    /// 'string' or E'string'
    String(String),
    /// $1, $2, ...
    Param(usize),
    /// Operators and punctuation
    Op(String),
    LParen,
    RParen,
    Comma,
    Semicolon,
    Dot,
    LBracket,
    RBracket,
    Eof,
}

#[derive(Debug, Clone)]
pub struct Spanned {
    pub tok: Token,
    /// byte offset into the query, 0-based (used for error positions)
    pub pos: usize,
}

fn err_at(sql: &str, byte_pos: usize, msg: &str) -> PgError {
    PgError::new(code::SYNTAX_ERROR, msg).with_position(sql[..byte_pos].chars().count() + 1)
}

const OP_CHARS: &str = "+-*/<>=~!@#%^&|`?";

pub fn tokenize(sql: &str) -> PgResult<Vec<Spanned>> {
    let b = sql.as_bytes();
    let mut i = 0;
    let mut out = Vec::new();
    while i < b.len() {
        let c = b[i] as char;
        // whitespace
        if c.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        // -- comment
        if c == '-' && b.get(i + 1) == Some(&b'-') {
            while i < b.len() && b[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        // /* nested comment */
        if c == '/' && b.get(i + 1) == Some(&b'*') {
            let mut depth = 0;
            loop {
                if i + 1 >= b.len() {
                    return Err(PgError::new(code::SYNTAX_ERROR, "unterminated /* comment"));
                }
                if b[i] == b'/' && b[i + 1] == b'*' {
                    depth += 1;
                    i += 2;
                } else if b[i] == b'*' && b[i + 1] == b'/' {
                    depth -= 1;
                    i += 2;
                    if depth == 0 {
                        break;
                    }
                } else {
                    i += 1;
                }
            }
            continue;
        }
        let start = i;
        // E'...' escape string
        if (c == 'e' || c == 'E') && b.get(i + 1) == Some(&b'\'') {
            let (s, ni) = read_string(sql, i + 1, true)?;
            out.push(Spanned { tok: Token::String(s), pos: start });
            i = ni;
            continue;
        }
        if c == '\'' {
            let (s, ni) = read_string(sql, i, false)?;
            out.push(Spanned { tok: Token::String(s), pos: start });
            i = ni;
            continue;
        }
        if c == '"' {
            let mut s = String::new();
            i += 1;
            loop {
                if i >= b.len() {
                    return Err(PgError::new(code::SYNTAX_ERROR, "unterminated quoted identifier"));
                }
                if b[i] == b'"' {
                    if b.get(i + 1) == Some(&b'"') {
                        s.push('"');
                        i += 2;
                        continue;
                    }
                    i += 1;
                    break;
                }
                let ch = sql[i..].chars().next().unwrap();
                s.push(ch);
                i += ch.len_utf8();
            }
            if s.is_empty() {
                return Err(PgError::new(code::SYNTAX_ERROR, "zero-length delimited identifier"));
            }
            out.push(Spanned { tok: Token::QuotedIdent(s), pos: start });
            continue;
        }
        if c.is_ascii_alphabetic() || c == '_' || (b[i] >= 0x80) {
            while i < b.len() {
                let ch = sql[i..].chars().next().unwrap();
                if ch.is_alphanumeric() || ch == '_' || ch == '$' {
                    i += ch.len_utf8();
                } else {
                    break;
                }
            }
            out.push(Spanned { tok: Token::Word(sql[start..i].to_lowercase()), pos: start });
            continue;
        }
        if c.is_ascii_digit() || (c == '.' && b.get(i + 1).is_some_and(|d| d.is_ascii_digit())) {
            let (tok, len) = scan_number(sql, i)?;
            out.push(Spanned { tok, pos: start });
            i += len;
            continue;
        }
        // $tag$ ... $tag$ dollar-quoted string (tag: optional identifier, not starting with a digit)
        if c == '$' && !b.get(i + 1).is_some_and(|d| d.is_ascii_digit()) {
            let mut j = i + 1;
            while j < b.len() && (b[j].is_ascii_alphanumeric() || b[j] == b'_' || b[j] >= 0x80) {
                j += 1;
            }
            if j < b.len() && b[j] == b'$' {
                let tag = &sql[i..=j];
                let body_start = j + 1;
                match sql[body_start..].find(tag) {
                    Some(end) => {
                        out.push(Spanned { tok: Token::String(sql[body_start..body_start + end].to_string()), pos: start });
                        i = body_start + end + tag.len();
                        continue;
                    }
                    None => return Err(err_at(sql, start, "unterminated dollar-quoted string")),
                }
            }
        }
        if c == '$' && b.get(i + 1).is_some_and(|d| d.is_ascii_digit()) {
            i += 1;
            while i < b.len() && b[i].is_ascii_digit() {
                i += 1;
            }
            let n: usize = sql[start + 1..i].parse().unwrap();
            out.push(Spanned { tok: Token::Param(n), pos: start });
            continue;
        }
        let simple = match c {
            '(' => Some(Token::LParen),
            ')' => Some(Token::RParen),
            ',' => Some(Token::Comma),
            ';' => Some(Token::Semicolon),
            '.' => Some(Token::Dot),
            '[' => Some(Token::LBracket),
            ']' => Some(Token::RBracket),
            _ => None,
        };
        if let Some(t) = simple {
            out.push(Spanned { tok: t, pos: start });
            i += 1;
            continue;
        }
        if c == ':' {
            if b.get(i + 1) == Some(&b':') {
                out.push(Spanned { tok: Token::Op("::".into()), pos: start });
                i += 2;
            } else {
                out.push(Spanned { tok: Token::Op(":".into()), pos: start });
                i += 1;
            }
            continue;
        }
        if OP_CHARS.contains(c) {
            while i < b.len() && OP_CHARS.contains(b[i] as char) {
                // stop before a comment start inside an operator
                if (b[i] == b'-' && b.get(i + 1) == Some(&b'-')) || (b[i] == b'/' && b.get(i + 1) == Some(&b'*')) {
                    break;
                }
                i += 1;
            }
            let mut op = &sql[start..i];
            // scan.l rule: a multi-char operator may not end in + or -
            // unless it contains one of ~ ! @ # % ^ & | ` ?
            if op.len() > 1 && !op.chars().any(|ch| "~!@#%^&|`?".contains(ch)) {
                while op.len() > 1 && (op.ends_with('+') || op.ends_with('-')) {
                    op = &op[..op.len() - 1];
                }
            }
            i = start + op.len();
            let op = if op == "!=" { "<>" } else { op };
            out.push(Spanned { tok: Token::Op(op.to_string()), pos: start });
            continue;
        }
        return Err(err_at(sql, start, &format!("syntax error at or near \"{c}\"")));
    }
    out.push(Spanned { tok: Token::Eof, pos: sql.len() });
    Ok(out)
}

/// Read a '...' string starting at the opening quote. Handles '' and,
/// for E'' strings, backslash escapes. Adjacent strings separated by a
/// newline are concatenated (SQL standard, as scan.l does).
fn read_string(sql: &str, mut i: usize, escape: bool) -> PgResult<(String, usize)> {
    let b = sql.as_bytes();
    let mut s = String::new();
    loop {
        debug_assert_eq!(b[i], b'\'');
        i += 1;
        loop {
            if i >= b.len() {
                return Err(PgError::new(code::SYNTAX_ERROR, "unterminated quoted string"));
            }
            if b[i] == b'\'' {
                if b.get(i + 1) == Some(&b'\'') {
                    s.push('\'');
                    i += 2;
                    continue;
                }
                i += 1;
                break;
            }
            if escape && b[i] == b'\\' && i + 1 < b.len() {
                let e = b[i + 1] as char;
                i += 2;
                match e {
                    'n' => s.push('\n'),
                    't' => s.push('\t'),
                    'r' => s.push('\r'),
                    'b' => s.push('\u{8}'),
                    'f' => s.push('\u{c}'),
                    _ => {
                        i -= 1;
                        let ch = sql[i..].chars().next().unwrap();
                        s.push(ch);
                        i += ch.len_utf8();
                    }
                }
                continue;
            }
            let ch = sql[i..].chars().next().unwrap();
            s.push(ch);
            i += ch.len_utf8();
        }
        // continuation: whitespace containing a newline, then another quote
        let mut j = i;
        let mut saw_newline = false;
        while j < b.len() && b[j].is_ascii_whitespace() {
            if b[j] == b'\n' {
                saw_newline = true;
            }
            j += 1;
        }
        if saw_newline && j < b.len() && b[j] == b'\'' {
            i = j;
            continue;
        }
        return Ok((s, i));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn toks(s: &str) -> Vec<Token> {
        tokenize(s).unwrap().into_iter().map(|t| t.tok).collect()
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
        assert_eq!(toks("/* a /* nested */ b */ 1"), vec![Token::Integer("1".into()), Token::Eof]);
    }

    #[test]
    fn escape_strings() {
        assert_eq!(toks("E'a\\nb'")[0], Token::String("a\nb".into()));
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
