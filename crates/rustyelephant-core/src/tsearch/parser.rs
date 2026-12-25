//! The default parser: splitting text into tokens. A port of
//! src/backend/tsearch/wparser_def.c (PostgreSQL 19.0); its state tables are
//! in tables.rs.
//!
//! Portions Copyright (c) 1996-2026, PostgreSQL Global Development Group
//! Portions Copyright (c) 1994, Regents of the University of California

use super::nonspacing::NONSPACING;
use super::tables::{BASE, IN_URLPATH_FIRST, STATES, STRANGE};
use crate::error::PgResult;

pub const ASCIIWORD: u8 = 1;
pub const WORD_T: u8 = 2;
pub const NUMWORD: u8 = 3;
pub const URL_T: u8 = 5;
pub const HOST: u8 = 6;
pub const SCIENTIFIC: u8 = 7;
pub const VERSIONNUMBER: u8 = 8;
pub const SPACE: u8 = 12;
pub const TAG_T: u8 = 13;
pub const PROTOCOL: u8 = 14;
pub const NUMHWORD: u8 = 15;
pub const ASCIIHWORD: u8 = 16;
pub const HWORD: u8 = 17;
pub const URLPATH: u8 = 18;
pub const DECIMAL_T: u8 = 20;
pub const SIGNEDINT: u8 = 21;
pub const UNSIGNEDINT: u8 = 22;
pub const XMLENTITY: u8 = 23;
pub const LASTNUM: u8 = 23;

/// What the current character must be
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Test {
    Eof,
    Is,
    IsNot,
    Ignore,
    AsciiLetter,
    Alpha,
    Digit,
    Alnum,
    NotAlnum,
    Special,
    HexDigit,
    Space,
    StopHost,
    Host,
    UrlPath,
    UrlChar,
    Any,
}

/// What some actions do in addition
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Special {
    None,
    Tags,
    Furl,
    Hyphen,
    VerVersion,
}

/// TParserStateActionItem
#[derive(Debug)]
pub struct Action {
    pub test: Test,
    pub c: u8,
    pub flags: u8,
    pub to: u8,
    pub token: u8,
    pub special: Special,
}

const BINGO: u8 = 1;
const POP: u8 = 2;
const PUSH: u8 = 4;
const RERUN: u8 = 8;
const CLEAR: u8 = 16;
const MERGE: u8 = 32;
const CLRALL: u8 = 64;
/// the state stays
const STAYS: u8 = 255;

/// TParserPosition
#[derive(Clone, Copy, Default)]
struct Position {
    at: usize,
    /// the length of the character there; 0 at the end
    charlen: usize,
    bytes: usize,
    chars: usize,
    state: u8,
    pushed_at: Option<usize>,
}

/// TParser
pub struct Parser<'a> {
    s: &'a str,
    /// the current position is the last one
    stack: Vec<Position>,
    ignore: bool,
    want_host: bool,
    token: usize,
    pub kind: u8,
    len: usize,
}

/// Has the character no width of its own (pg_dsplen() is 0)?
fn nonspacing(c: char) -> bool {
    let c = c as u32;
    c == 0 || NONSPACING.binary_search_by(|r| if r.1 < c { std::cmp::Ordering::Less } else if r.0 > c { std::cmp::Ordering::Greater } else { std::cmp::Ordering::Equal }).is_ok()
}

impl<'a> Parser<'a> {
    /// TParserInit()
    pub fn new(s: &'a str) -> Parser<'a> {
        Parser::at(s, 0, BASE)
    }

    /// TParserCopyInit(): the same text from a position on
    fn at(s: &'a str, at: usize, state: u8) -> Parser<'a> {
        Parser { s, stack: vec![Position { at, state, ..Position::default() }], ignore: false, want_host: false, token: at, kind: 0, len: 0 }
    }

    fn now(&mut self) -> &mut Position {
        self.stack.last_mut().expect("a position")
    }

    fn char(&self, p: &Position) -> Option<char> {
        if p.charlen == 1 { Some(self.s.as_bytes()[p.at] as char) } else { self.s[p.at..].chars().next() }
    }

    /// The next token: its kind and its text
    pub fn next(&mut self) -> PgResult<Option<(u8, &'a str)>> {
        Ok(self.get()?.then(|| (self.kind, &self.s[self.token..self.token + self.len])))
    }

    /// p_ishost() and p_isURLPath(): is there a whole token of a kind?
    fn nested(&mut self, kind: u8, state: u8) -> PgResult<bool> {
        crate::stack::check_stack_depth()?;
        let mut p = Parser::at(self.s, self.now().at, state);
        if kind == HOST {
            p.want_host = true;
        } else {
            // (what is under it is of no use, but some actions remove it)
            let below = Position { state: BASE, ..*p.now() };
            p.stack.insert(0, below);
        }
        if !p.get()? || p.kind != kind {
            return Ok(false);
        }
        let (len, charlen) = (p.len, p.now().charlen);
        let chars = self.s[p.token..p.token + len].chars().count();
        let now = self.now();
        now.at += len;
        now.bytes += len;
        now.chars += chars;
        now.charlen = charlen;
        Ok(true)
    }

    fn test(&mut self, a: &Action) -> PgResult<bool> {
        let p = *self.now();
        let c = if p.charlen == 0 { None } else { self.char(&p) };
        let alpha = |c: char| if c.is_ascii() { c.is_ascii_alphabetic() } else { c.is_alphabetic() };
        let one = |c: u8| p.charlen == 1 && self.s.as_bytes()[p.at] == c;
        Ok(match a.test {
            Test::Eof => p.charlen == 0,
            Test::Is => one(a.c),
            Test::IsNot => !one(a.c),
            Test::Ignore => self.ignore,
            Test::AsciiLetter => c.is_some_and(|c| c.is_ascii_alphabetic()),
            Test::Alpha => c.is_some_and(alpha),
            Test::Digit => c.is_some_and(|c| c.is_ascii_digit()),
            Test::Alnum => c.is_some_and(|c| c.is_ascii_digit() || alpha(c)),
            Test::NotAlnum => !c.is_some_and(|c| c.is_ascii_digit() || alpha(c)),
            Test::Special => c.is_some_and(|c| !c.is_ascii() && (nonspacing(c) || STRANGE.binary_search(&(c as u32)).is_ok())),
            Test::HexDigit => c.is_some_and(|c| c.is_ascii_hexdigit()),
            Test::Space => c.is_some_and(|c| c.is_whitespace()),
            Test::StopHost => std::mem::take(&mut self.want_host),
            Test::Host => self.nested(HOST, BASE)?,
            Test::UrlPath => self.nested(URLPATH, IN_URLPATH_FIRST)?,
            Test::UrlChar => c.is_some_and(|c| c.is_ascii_graphic() && !matches!(c, '"' | '<' | '>' | '\\' | '^' | '`' | '{' | '|' | '}')),
            Test::Any => true,
        })
    }

    fn special(&mut self, what: Special) {
        let token = self.token;
        let starts = |s: &str| self.s.as_bytes().get(token..token + s.len()).is_some_and(|t| t.eq_ignore_ascii_case(s.as_bytes()));
        match what {
            Special::None => {}
            Special::Tags => match self.stack.last().map_or(0, |p| p.chars) {
                8 if starts("</script") => self.ignore = false,
                7 if starts("</style") => self.ignore = false,
                7 if starts("<script") => self.ignore = true,
                6 if starts("<style") => self.ignore = true,
                _ => {}
            },
            Special::Furl | Special::Hyphen | Special::VerVersion => {
                self.want_host |= what == Special::Furl;
                let p = self.now();
                p.at -= p.bytes;
                if what == Special::VerVersion {
                    (p.bytes, p.chars) = (0, 0);
                }
            }
        }
    }

    /// TParserGet()
    fn get(&mut self) -> PgResult<bool> {
        let end = self.s.len();
        if self.now().at >= end {
            return Ok(false);
        }
        self.token = self.now().at;
        self.now().pushed_at = None;
        let mut flags = 0;
        while self.now().at <= end {
            let at = self.now().at;
            let len = if at == end { 0 } else { self.s[at..].chars().next().map_or(0, char::len_utf8) };
            let p = self.now();
            p.charlen = len;
            let state = STATES[p.state as usize];
            // after a POP: the rule after the one that pushed
            let mut n = p.pushed_at.take().map_or(0, |n| n + 1);
            while state[n].test != Test::Any && !self.test(&state[n])? {
                n += 1;
            }
            let a = &state[n];
            flags = a.flags;
            self.special(a.special);
            if flags & BINGO != 0 {
                let p = self.now();
                let bytes = p.bytes;
                (p.bytes, p.chars) = (0, 0);
                self.len = bytes;
                self.kind = a.token;
            }
            if flags & POP != 0 {
                self.stack.pop();
            } else if flags & PUSH != 0 {
                let p = self.now();
                p.pushed_at = Some(n);
                let new = Position { pushed_at: None, ..*p };
                self.stack.push(new);
            } else if flags & CLEAR != 0 {
                self.stack.remove(self.stack.len() - 2);
            } else if flags & CLRALL != 0 {
                self.stack.drain(..self.stack.len() - 1);
            } else if flags & MERGE != 0 {
                let top = self.stack.pop().expect("a position");
                let p = self.now();
                *p = Position { state: p.state, pushed_at: p.pushed_at, ..top };
            }
            let p = self.now();
            if a.to != STAYS {
                p.state = a.to;
            }
            if flags & BINGO != 0 || p.at >= end && flags & RERUN == 0 {
                break;
            }
            if flags & (RERUN | POP) != 0 {
                continue;
            }
            if p.charlen != 0 {
                p.at += p.charlen;
                p.bytes += p.charlen;
                p.chars += 1;
            }
        }
        Ok(flags & BINGO != 0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tokens(s: &str) -> Vec<(u8, &str)> {
        let mut p = Parser::new(s);
        std::iter::from_fn(|| p.next().unwrap()).collect()
    }

    #[test]
    fn the_default_parser() {
        assert_eq!(tokens("a 12"), [(1, "a"), (12, " "), (22, "12")]);
        assert_eq!(tokens("http://x.org/a?b"), [(14, "http://"), (5, "x.org/a?b"), (6, "x.org"), (18, "/a?b")]);
        assert_eq!(tokens("foo-bär"), [(17, "foo-bär"), (11, "foo"), (12, "-"), (10, "bär")]);
        assert_eq!(tokens(""), []);
    }
}
