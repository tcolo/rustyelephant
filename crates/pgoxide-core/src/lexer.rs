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
            let mut is_float = false;
            while i < b.len() && (b[i].is_ascii_digit() || b[i] == b'_') {
                i += 1;
            }
            if i < b.len() && b[i] == b'.' && b.get(i + 1) != Some(&b'.') {
                is_float = true;
                i += 1;
                while i < b.len() && b[i].is_ascii_digit() {
                    i += 1;
                }
            }
            if i < b.len() && (b[i] == b'e' || b[i] == b'E') {
                let mut j = i + 1;
                if j < b.len() && (b[j] == b'+' || b[j] == b'-') {
                    j += 1;
                }
                if j < b.len() && b[j].is_ascii_digit() {
                    is_float = true;
                    i = j;
                    while i < b.len() && b[i].is_ascii_digit() {
                        i += 1;
                    }
                }
            }
            if i < b.len() && (b[i].is_ascii_alphabetic() || b[i] == b'_') {
                return Err(PgError::new(
                    code::SYNTAX_ERROR,
                    format!("trailing junk after numeric literal at or near \"{}\"", &sql[start..=i]),
                ));
            }
            let text = sql[start..i].replace('_', "");
            out.push(Spanned { tok: if is_float { Token::Float(text) } else { Token::Integer(text) }, pos: start });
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
