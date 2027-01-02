//! Port of src/backend/utils/adt/regexp.c (PostgreSQL 19.0): the regexp_*
//! functions, substring(... FROM pattern), SIMILAR TO's similar_escape(),
//! the replacement-string handling of varlena.c's replace_text_regexp(),
//! and the ~ / ~* operators.
//!
//! Patterns are lexed and checked by a port of regc_lex.c and the parse
//! routines of regcomp.c, so syntax errors are reported with PostgreSQL's
//! regerror() messages. The result is twofold: the tree that spencer.rs (a
//! port of regexec.c) finds matches with, and a pattern of the regex crate,
//! which says faster whether there is a match, and where the first one
//! begins. That is the same in both; back references and lookaround are for
//! spencer.rs alone.
//!
//! Portions Copyright (c) 1996-2026, PostgreSQL Global Development Group
//! Portions Copyright (c) 1994, Regents of the University of California
//!
//! The lexer and the parse routines are a translation to Rust, changed to
//! write the regex crate's syntax, of regc_lex.c and regcomp.c, which bear
//! this notice:
//!
//! Copyright (c) 1998, 1999 Henry Spencer.  All rights reserved.
//!
//! Development of this software was funded, in part, by Cray Research Inc.,
//! UUNET Communications Services Inc., Sun Microsystems Inc., and Scriptics
//! Corporation, none of whom are responsible for the results.  The author
//! thanks all of them.
//!
//! Redistribution and use in source and binary forms -- with or without
//! modification -- are permitted for any purpose, provided that
//! redistributions in source form retain this entire copyright notice and
//! indicate the origin and nature of any modifications.
//!
//! I'd appreciate being given credit for this package in the documentation
//! of software which uses it, but that is not a requirement.
//!
//! THIS SOFTWARE IS PROVIDED ``AS IS'' AND ANY EXPRESS OR IMPLIED WARRANTIES,
//! INCLUDING, BUT NOT LIMITED TO, THE IMPLIED WARRANTIES OF MERCHANTABILITY
//! AND FITNESS FOR A PARTICULAR PURPOSE ARE DISCLAIMED.  IN NO EVENT SHALL
//! HENRY SPENCER BE LIABLE FOR ANY DIRECT, INDIRECT, INCIDENTAL, SPECIAL,
//! EXEMPLARY, OR CONSEQUENTIAL DAMAGES (INCLUDING, BUT NOT LIMITED TO,
//! PROCUREMENT OF SUBSTITUTE GOODS OR SERVICES; LOSS OF USE, DATA, OR PROFITS;
//! OR BUSINESS INTERRUPTION) HOWEVER CAUSED AND ON ANY THEORY OF LIABILITY,
//! WHETHER IN CONTRACT, STRICT LIABILITY, OR TORT (INCLUDING NEGLIGENCE OR
//! OTHERWISE) ARISING IN ANY WAY OUT OF THE USE OF THIS SOFTWARE, EVEN IF
//! ADVISED OF THE POSSIBILITY OF SUCH DAMAGE.
//!
//! The names of character classes are from regc_locale.c, which was developed
//! by the Tcl developers; licenses/regex.txt has their notice.

use crate::memory::append;
use crate::error::{PgError, PgResult, code};
use crate::pg_err;
use crate::types::{ArrayVal, DataType, Datum};
use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use super::spencer::{Assert, BACKR, CAP, Exec, LONGER, Look, MIXED, Node, Re, Regex, SHORTER, Set, Subject, combine, messy, pref, up};

// regex.h cflags
pub const REG_EXTENDED: u32 = 0o1;
pub const REG_ADVF: u32 = 0o2;
pub const REG_ADVANCED: u32 = 0o3;
pub const REG_QUOTE: u32 = 0o4;
pub const REG_ICASE: u32 = 0o10;
pub const REG_NOSUB: u32 = 0o20;
pub const REG_EXPANDED: u32 = 0o40;
pub const REG_NLSTOP: u32 = 0o100;
pub const REG_NLANCH: u32 = 0o200;
pub const REG_NEWLINE: u32 = 0o300;

/// regerror() messages (src/include/regex/regerrs.h)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RegErr {
    BadPat,
    ECollate,
    ECtype,
    EEscape,
    ESubreg,
    EBrack,
    EParen,
    EBrace,
    BadBr,
    ERange,
    BadRpt,
    BadOpt,
    /// REG_ETOOBIG, and what should not happen
    Unsupported(&'static str),
}

impl RegErr {
    fn msg(self) -> &'static str {
        match self {
            RegErr::BadPat => "invalid regexp (reg version 0.8)",
            RegErr::ECollate => "invalid collating element",
            RegErr::ECtype => "invalid character class",
            RegErr::EEscape => "invalid escape \\ sequence",
            RegErr::ESubreg => "invalid backreference number",
            RegErr::EBrack => "brackets [] not balanced",
            RegErr::EParen => "parentheses () not balanced",
            RegErr::EBrace => "braces {} not balanced",
            RegErr::BadBr => "invalid repetition count(s)",
            RegErr::ERange => "invalid character range",
            RegErr::BadRpt => "quantifier operand invalid",
            RegErr::BadOpt => "invalid embedded option",
            RegErr::Unsupported(w) => w,
        }
    }
}

// ---------------------------------------------------------------------
// regc_lex.c

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Con {
    Ere,
    Ebnd,
    /// basic regular expressions
    Bre,
    Bbnd,
    Brack,
    Cel,
    Ecl,
    Ccl,
}

/// Token types; the C code uses characters for most of them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tok {
    Empty,
    Eos,
    Plain,
    Digit,
    Backref,
    Collel,
    Eclass,
    Cclass,
    End,
    Range,
    Lacon,
    /// \A
    Sbegin,
    /// \Z
    Send,
    /// \d \s \w (value: class)
    CclassS,
    /// \D \S \W
    CclassC,
    Wbdry,
    Nwbdry,
    Ch(char),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ClassEsc {
    Digit,
    Space,
    Word,
}

struct Lex {
    s: Vec<char>,
    now: usize,
    cflags: u32,
    con: Con,
    /// what a bracket or a bound is in: Ere or Bre
    main: Con,
    nexttype: Tok,
    nextvalue: u32,
    lasttype: Tok,
    nsubexp: u32,
    err: Option<RegErr>,
    class: ClassEsc,
}

impl Lex {
    fn ateos(&self) -> bool {
        self.now >= self.s.len()
    }
    fn next1(&self, c: char) -> bool {
        self.s.get(self.now) == Some(&c)
    }
    fn have(&self, n: usize) -> bool {
        self.s.len() - self.now >= n
    }
    fn fail(&mut self, e: RegErr) -> bool {
        if self.err.is_none() {
            self.err = Some(e);
        }
        self.nexttype = Tok::Eos;
        false
    }
    fn ret(&mut self, t: Tok, v: u32) -> bool {
        self.nexttype = t;
        self.nextvalue = v;
        true
    }

    /// prefixes(): "***" directors and embedded options
    fn prefixes(&mut self) {
        if self.cflags & REG_QUOTE != 0 {
            return;
        }
        if self.have(4) && self.s[self.now..self.now + 3] == ['*', '*', '*'] {
            match self.s[self.now + 3] {
                '?' => {
                    self.err = Some(RegErr::BadPat);
                    return;
                }
                '=' => {
                    self.cflags |= REG_QUOTE;
                    self.cflags &= !(REG_ADVANCED | REG_EXPANDED | REG_NEWLINE);
                    self.now += 4;
                    return;
                }
                ':' => {
                    self.cflags |= REG_ADVANCED;
                    self.now += 4;
                }
                _ => {
                    self.err = Some(RegErr::BadRpt);
                    return;
                }
            }
        }
        if self.cflags & REG_ADVANCED != REG_ADVANCED {
            return;
        }
        if self.have(3) && self.s[self.now] == '(' && self.s[self.now + 1] == '?' && self.s[self.now + 2].is_alphabetic() {
            self.now += 2;
            while !self.ateos() && self.s[self.now].is_alphabetic() {
                match self.s[self.now] {
                    'b' => self.cflags &= !(REG_ADVANCED | REG_QUOTE),
                    'c' => self.cflags &= !REG_ICASE,
                    'e' => {
                        self.cflags |= REG_EXTENDED;
                        self.cflags &= !(REG_ADVF | REG_QUOTE);
                    }
                    'i' => self.cflags |= REG_ICASE,
                    'm' | 'n' => self.cflags |= REG_NEWLINE,
                    'p' => {
                        self.cflags |= REG_NLSTOP;
                        self.cflags &= !REG_NLANCH;
                    }
                    'q' => {
                        self.cflags |= REG_QUOTE;
                        self.cflags &= !REG_ADVANCED;
                    }
                    's' => self.cflags &= !REG_NEWLINE,
                    't' => self.cflags &= !REG_EXPANDED,
                    'w' => {
                        self.cflags &= !REG_NLSTOP;
                        self.cflags |= REG_NLANCH;
                    }
                    'x' => self.cflags |= REG_EXPANDED,
                    _ => {
                        self.err = Some(RegErr::BadOpt);
                        return;
                    }
                }
                self.now += 1;
            }
            if !self.next1(')') {
                self.err = Some(RegErr::BadOpt);
                return;
            }
            self.now += 1;
            if self.cflags & REG_QUOTE != 0 {
                self.cflags &= !(REG_EXPANDED | REG_NEWLINE);
            }
        }
    }

    /// skip(): white space and comments in expanded mode
    fn skip(&mut self) {
        loop {
            while !self.ateos() && self.s[self.now].is_whitespace() {
                self.now += 1;
            }
            if self.ateos() || self.s[self.now] != '#' {
                break;
            }
            while !self.ateos() && self.s[self.now] != '\n' {
                self.now += 1;
            }
        }
    }

    /// next(): get the next token
    fn next(&mut self) -> bool {
        if self.err.is_some() {
            return false;
        }
        loop {
            self.lasttype = self.nexttype;
            if self.cflags & REG_EXPANDED != 0 && matches!(self.con, Con::Ere | Con::Ebnd | Con::Bre | Con::Bbnd) {
                self.skip();
            }
            if self.ateos() {
                return match self.con {
                    Con::Ere | Con::Bre => self.ret(Tok::Eos, 0),
                    Con::Ebnd | Con::Bbnd => self.fail(RegErr::EBrace),
                    Con::Brack | Con::Cel | Con::Ecl | Con::Ccl => self.fail(RegErr::EBrack),
                };
            }
            let c = self.s[self.now];
            self.now += 1;
            match self.con {
                Con::Ebnd => {
                    return match c {
                        '0'..='9' => self.ret(Tok::Digit, c as u32 - '0' as u32),
                        ',' => self.ret(Tok::Ch(','), 0),
                        '}' => {
                            self.con = Con::Ere;
                            if self.cflags & REG_ADVF != 0 && self.next1('?') {
                                self.now += 1;
                                return self.ret(Tok::Ch('}'), 0);
                            }
                            self.ret(Tok::Ch('}'), 1)
                        }
                        _ => self.fail(RegErr::BadBr),
                    };
                }
                Con::Bbnd => {
                    return match c {
                        '0'..='9' => self.ret(Tok::Digit, c as u32 - '0' as u32),
                        ',' => self.ret(Tok::Ch(','), 0),
                        '\\' if self.next1('}') => {
                            self.now += 1;
                            self.con = Con::Bre;
                            self.ret(Tok::Ch('}'), 1)
                        }
                        _ => self.fail(RegErr::BadBr),
                    };
                }
                Con::Brack => {
                    return match c {
                        ']' => {
                            if self.lasttype == Tok::Ch('[') {
                                self.ret(Tok::Plain, c as u32)
                            } else {
                                self.con = self.main;
                                self.ret(Tok::Ch(']'), 0)
                            }
                        }
                        '\\' => {
                            if self.cflags & REG_ADVF == 0 {
                                return self.ret(Tok::Plain, c as u32);
                            }
                            if self.ateos() {
                                return self.fail(RegErr::EEscape);
                            }
                            if !self.lexescape() {
                                return false;
                            }
                            match self.nexttype {
                                Tok::Plain | Tok::CclassS | Tok::CclassC => true,
                                _ => self.fail(RegErr::EEscape),
                            }
                        }
                        '-' => {
                            if self.lasttype == Tok::Ch('[') || self.next1(']') {
                                self.ret(Tok::Plain, c as u32)
                            } else {
                                self.ret(Tok::Range, c as u32)
                            }
                        }
                        '[' => {
                            if self.ateos() {
                                return self.fail(RegErr::EBrack);
                            }
                            let d = self.s[self.now];
                            self.now += 1;
                            match d {
                                '.' => {
                                    self.con = Con::Cel;
                                    self.ret(Tok::Collel, 0)
                                }
                                '=' => {
                                    self.con = Con::Ecl;
                                    self.ret(Tok::Eclass, 0)
                                }
                                ':' => {
                                    self.con = Con::Ccl;
                                    self.ret(Tok::Cclass, 0)
                                }
                                _ => {
                                    self.now -= 1;
                                    self.ret(Tok::Plain, c as u32)
                                }
                            }
                        }
                        _ => self.ret(Tok::Plain, c as u32),
                    };
                }
                Con::Cel | Con::Ecl | Con::Ccl => {
                    let endc = match self.con {
                        Con::Cel => '.',
                        Con::Ecl => '=',
                        _ => ':',
                    };
                    if c == endc && self.next1(']') {
                        self.now += 1;
                        self.con = Con::Brack;
                        return self.ret(Tok::End, c as u32);
                    }
                    return self.ret(Tok::Plain, c as u32);
                }
                Con::Bre => return self.brenext(c),
                Con::Ere => {}
            }
            let adv = self.cflags & REG_ADVF != 0;
            return match c {
                '|' => self.ret(Tok::Ch('|'), 0),
                '*' | '+' | '?' => {
                    if adv && self.next1('?') {
                        self.now += 1;
                        return self.ret(Tok::Ch(c), 0);
                    }
                    self.ret(Tok::Ch(c), 1)
                }
                '{' => {
                    if self.cflags & REG_EXPANDED != 0 {
                        self.skip();
                    }
                    if self.ateos() || !self.s[self.now].is_ascii_digit() {
                        self.ret(Tok::Plain, c as u32)
                    } else {
                        self.con = Con::Ebnd;
                        self.ret(Tok::Ch('{'), 0)
                    }
                }
                '(' => {
                    if adv && self.next1('?') {
                        self.now += 1;
                        if self.ateos() {
                            return self.fail(RegErr::BadRpt);
                        }
                        let d = self.s[self.now];
                        self.now += 1;
                        match d {
                            ':' => self.ret(Tok::Ch('('), 0),
                            '#' => {
                                while !self.ateos() && self.s[self.now] != ')' {
                                    self.now += 1;
                                }
                                if !self.ateos() {
                                    self.now += 1;
                                }
                                // the comment is not a token: lasttype stays
                                self.nexttype = self.lasttype;
                                continue;
                            }
                            '=' | '!' => self.ret(Tok::Lacon, if d == '!' { 2 } else { 0 }),
                            '<' => {
                                if self.ateos() {
                                    return self.fail(RegErr::BadRpt);
                                }
                                let e = self.s[self.now];
                                self.now += 1;
                                match e {
                                    '=' | '!' => self.ret(Tok::Lacon, if e == '!' { 3 } else { 1 }),
                                    _ => self.fail(RegErr::BadRpt),
                                }
                            }
                            _ => self.fail(RegErr::BadRpt),
                        }
                    } else {
                        self.ret(Tok::Ch('('), 1)
                    }
                }
                ')' => self.ret(Tok::Ch(')'), 0),
                '[' => {
                    if let Some(d) = self.word_end() {
                        return self.ret(Tok::Ch(d), 0);
                    }
                    self.con = Con::Brack;
                    if self.next1('^') {
                        self.now += 1;
                        return self.ret(Tok::Ch('['), 0);
                    }
                    self.ret(Tok::Ch('['), 1)
                }
                '.' => self.ret(Tok::Ch('.'), 0),
                '^' => self.ret(Tok::Ch('^'), 0),
                '$' => self.ret(Tok::Ch('$'), 0),
                '\\' => {
                    if self.ateos() {
                        return self.fail(RegErr::EEscape);
                    }
                    if !adv {
                        let d = self.s[self.now];
                        self.now += 1;
                        return self.ret(Tok::Plain, d as u32);
                    }
                    self.lexescape()
                }
                _ => self.ret(Tok::Plain, c as u32),
            };
        }
    }

    /// brenext(): a token of a basic regular expression
    fn brenext(&mut self, c: char) -> bool {
        match c {
            '*' => {
                if matches!(self.lasttype, Tok::Empty | Tok::Ch('(' | '^')) {
                    return self.ret(Tok::Plain, c as u32);
                }
                self.ret(Tok::Ch('*'), 1)
            }
            '[' => {
                if let Some(d) = self.word_end() {
                    return self.ret(Tok::Ch(d), 0);
                }
                self.con = Con::Brack;
                if self.next1('^') {
                    self.now += 1;
                    return self.ret(Tok::Ch('['), 0);
                }
                self.ret(Tok::Ch('['), 1)
            }
            '.' => self.ret(Tok::Ch('.'), 0),
            '^' if matches!(self.lasttype, Tok::Empty | Tok::Ch('(')) => self.ret(Tok::Ch('^'), 0),
            '$' => {
                if self.cflags & REG_EXPANDED != 0 {
                    self.skip();
                }
                if self.ateos() || (self.have(2) && self.s[self.now] == '\\' && self.s[self.now + 1] == ')') {
                    return self.ret(Tok::Ch('$'), 0);
                }
                self.ret(Tok::Plain, c as u32)
            }
            '\\' => {
                if self.ateos() {
                    return self.fail(RegErr::EEscape);
                }
                let c = self.s[self.now];
                self.now += 1;
                match c {
                    '{' => {
                        self.con = Con::Bbnd;
                        self.ret(Tok::Ch('{'), 0)
                    }
                    '(' => self.ret(Tok::Ch('('), 1),
                    ')' | '<' | '>' => self.ret(Tok::Ch(c), 0),
                    '1'..='9' => self.ret(Tok::Backref, c as u32 - '0' as u32),
                    _ => self.ret(Tok::Plain, c as u32),
                }
            }
            _ => self.ret(Tok::Plain, c as u32),
        }
    }

    /// [[:<:]] and [[:>:]], after the first bracket
    fn word_end(&mut self) -> Option<char> {
        let rest = &self.s[self.now..];
        let d = *rest.get(2)?;
        let is = matches!(d, '<' | '>') && rest.starts_with(&['[', ':', d, ':', ']', ']']);
        is.then(|| {
            self.now += 6;
            d
        })
    }

    /// lexdigits(): base-n digits, at least minlen, at most maxlen
    fn lexdigits(&mut self, base: u32, minlen: usize, maxlen: usize) -> u32 {
        let mut n: u32 = 0;
        let mut len = 0;
        while len < maxlen && !self.ateos() {
            let Some(d) = self.s[self.now].to_digit(base.max(10)) else { break };
            if d >= base || !self.s[self.now].is_ascii() {
                break;
            }
            self.now += 1;
            n = n.wrapping_mul(base).wrapping_add(d);
            len += 1;
        }
        if len < minlen {
            self.err.get_or_insert(RegErr::EEscape);
        }
        n
    }

    /// lexescape(): an ARE backslash sequence (backslash already eaten)
    fn lexescape(&mut self) -> bool {
        let c = self.s[self.now];
        self.now += 1;
        if !c.is_ascii_alphanumeric() {
            return self.ret(Tok::Plain, c as u32);
        }
        let range_ok = |c: u32| char::from_u32(c).is_some();
        match c {
            'a' => self.ret(Tok::Plain, 7),
            'A' => self.ret(Tok::Sbegin, 0),
            'b' => self.ret(Tok::Plain, 8),
            'B' => self.ret(Tok::Plain, '\\' as u32),
            'c' => {
                if self.ateos() {
                    return self.fail(RegErr::EEscape);
                }
                let d = self.s[self.now] as u32 & 0o37;
                self.now += 1;
                self.ret(Tok::Plain, d)
            }
            'd' => self.class_esc(ClassEsc::Digit, true),
            'D' => self.class_esc(ClassEsc::Digit, false),
            'e' => self.ret(Tok::Plain, 0o33),
            'f' => self.ret(Tok::Plain, 0x0c),
            'm' => self.ret(Tok::Ch('<'), 0),
            'M' => self.ret(Tok::Ch('>'), 0),
            'n' => self.ret(Tok::Plain, '\n' as u32),
            'r' => self.ret(Tok::Plain, '\r' as u32),
            's' => self.class_esc(ClassEsc::Space, true),
            'S' => self.class_esc(ClassEsc::Space, false),
            't' => self.ret(Tok::Plain, '\t' as u32),
            'u' | 'U' => {
                let n = if c == 'u' { 4 } else { 8 };
                let v = self.lexdigits(16, n, n);
                if self.err.is_some() || !range_ok(v) {
                    return self.fail(RegErr::EEscape);
                }
                self.ret(Tok::Plain, v)
            }
            'v' => self.ret(Tok::Plain, 0x0b),
            'w' => self.class_esc(ClassEsc::Word, true),
            'W' => self.class_esc(ClassEsc::Word, false),
            'x' => {
                let v = self.lexdigits(16, 1, 255);
                if self.err.is_some() || !range_ok(v) {
                    return self.fail(RegErr::EEscape);
                }
                self.ret(Tok::Plain, v)
            }
            'y' => self.ret(Tok::Wbdry, 0),
            'Y' => self.ret(Tok::Nwbdry, 0),
            'Z' => self.ret(Tok::Send, 0),
            '1'..='9' => {
                let save = self.now;
                self.now -= 1;
                let v = self.lexdigits(10, 1, 255);
                if self.err.is_some() {
                    return self.fail(RegErr::EEscape);
                }
                if self.now == save || (v > 0 && v <= self.nsubexp) {
                    return self.ret(Tok::Backref, v);
                }
                self.now = save;
                self.octal()
            }
            '0' => self.octal(),
            _ => self.fail(RegErr::EEscape),
        }
    }

    fn octal(&mut self) -> bool {
        self.now -= 1;
        let mut v = self.lexdigits(8, 1, 3);
        if self.err.is_some() {
            return self.fail(RegErr::EEscape);
        }
        if v > 0xff {
            self.now -= 1;
            v >>= 3;
        }
        self.ret(Tok::Plain, v)
    }

    fn class_esc(&mut self, cls: ClassEsc, positive: bool) -> bool {
        self.class = cls;
        self.ret(if positive { Tok::CclassS } else { Tok::CclassC }, 0)
    }

    fn see(&self, t: Tok) -> bool {
        self.nexttype == t
    }
}

// ---------------------------------------------------------------------
// regcomp.c parse(), parsebranch(), parseqatom(), bracket() — checking the
// pattern and writing it in the regex crate's syntax

struct Comp {
    lex: Lex,
    out: String,
    looks: Vec<Look>,
    /// what the parentheses have in them, when they are closed
    subs: Vec<Option<Re>>,
    /// the regex crate cannot do it
    own: bool,
    /// how many atoms can match strings of different lengths, or in different
    /// ways
    choices: usize,
}

/// The characters of an atom that is written in the regex crate's syntax
fn set_of(text: &str, icase: bool) -> Result<Rc<Set>, RegErr> {
    use regex_syntax::hir::{Class, HirKind};
    let bad = RegErr::Unsupported("this pattern is not supported yet by rustyelephant's regular expression engine");
    // (in the locale C, only letters of ASCII have another case)
    let ascii = crate::collate::current() == crate::collate::Ctype::C;
    let hir = regex_syntax::ParserBuilder::new().case_insensitive(icase && !ascii).build().parse(text).map_err(|_| bad)?;
    let mut ranges: Vec<(char, char)> = match hir.kind() {
        HirKind::Class(Class::Unicode(c)) => c.ranges().iter().map(|r| (r.start(), r.end())).collect(),
        HirKind::Literal(l) => {
            let mut it = std::str::from_utf8(&l.0).map_err(|_| bad)?.chars();
            match (it.next(), it.next()) {
                (Some(c), None) => vec![(c, c)],
                _ => return Err(bad),
            }
        }
        // (nothing is in it)
        _ => vec![],
    };
    if icase && ascii {
        let has = |c: char| ranges.iter().any(|r| r.0 <= c && c <= r.1);
        let more: Vec<(char, char)> = ('A'..='Z').flat_map(|u| [(u, u.to_ascii_lowercase()), (u.to_ascii_lowercase(), u)]).filter(|(a, b)| has(*a) && !has(*b)).map(|(_, b)| (b, b)).collect();
        ranges.extend(more);
        ranges.sort();
    }
    Ok(Rc::new(Set::new(ranges)))
}

fn esc_char(out: &mut String, c: char, in_class: bool) {
    if in_class {
        if c.is_ascii_punctuation() {
            out.push('\\');
        }
        if c.is_control() {
            out.push_str(&format!("\\x{{{:x}}}", c as u32));
            return;
        }
        out.push(c);
    } else if c.is_control() {
        out.push_str(&format!("\\x{{{:x}}}", c as u32));
    } else {
        out.push_str(&regex::escape(&c.to_string()));
    }
}

fn class_text(cls: ClassEsc) -> &'static str {
    let name = match cls {
        ClassEsc::Digit => "digit",
        ClassEsc::Space => "space",
        ClassEsc::Word => "word",
    };
    named_class(name).expect("there is such a class")
}

/// [:name:] (regc_locale.c lookupcclass), as the inside of a class
fn named_class(name: &str) -> Option<&'static str> {
    super::ctype::class(name)
}

impl Comp {
    fn err(&mut self, e: RegErr) {
        self.lex.err.get_or_insert(e);
        self.lex.nexttype = Tok::Eos;
    }
    fn iserr(&self) -> bool {
        self.lex.err.is_some()
    }
    fn next(&mut self) {
        self.lex.next();
    }

    /// parse(): a sequence of branches separated by |, ending at `stopper`
    fn parse(&mut self, stopper: Tok, lacon: bool) -> Node {
        if crate::stack::check_stack_depth().is_err() {
            self.err(RegErr::Unsupported("regular expression is too complex"));
            return Node::new('=', 0, Re::empty(), vec![]);
        }
        let mut flags = LONGER;
        let mut branches = Vec::new();
        loop {
            let b = self.parsebranch(stopper, lacon);
            if self.iserr() {
                return b;
            }
            flags |= up(flags | b.flags);
            branches.push(b);
            if self.lex.see(Tok::Ch('|')) {
                self.choices += 2;
                self.out.push('|');
                self.next();
                continue;
            }
            break;
        }
        if !self.lex.see(stopper) {
            debug_assert!(stopper == Tok::Ch(')') && self.lex.see(Tok::Eos));
            self.err(RegErr::EParen);
        }
        if branches.len() == 1 {
            return branches.pop().expect("one branch");
        }
        let re = Re::Alt(branches.iter().map(|b| b.re.clone()).collect());
        if messy(flags) { Node::new('|', flags, re, branches) } else { Node::new('=', flags, re, vec![]) }
    }

    fn parsebranch(&mut self, stopper: Tok, lacon: bool) -> Node {
        let mut t = Node::new('=', 0, Re::empty(), vec![]);
        while !self.branch_ends(stopper) {
            // (it may swallow the rest of the branch)
            t = self.parseqatom(stopper, lacon, t);
            if self.iserr() {
                break;
            }
        }
        t
    }

    fn branch_ends(&self, stopper: Tok) -> bool {
        self.lex.see(Tok::Ch('|')) || self.lex.see(stopper) || self.lex.see(Tok::Eos)
    }

    /// A set of characters, as the crate writes it
    fn set(&mut self, text: &str) -> Re {
        let icase = self.lex.cflags & REG_ICASE != 0;
        match set_of(text, icase) {
            Ok(s) => Re::Set(s),
            Err(e) => {
                self.err(e);
                Re::empty()
            }
        }
    }

    /// parseqatom(): an atom or constraint, possibly quantified, and after
    /// one that is "messy" the rest of the branch
    fn parseqatom(&mut self, stopper: Tok, lacon: bool, mut top: Node) -> Node {
        let nlstop = self.lex.cflags & REG_NLSTOP != 0;
        let nlanch = self.lex.cflags & REG_NLANCH != 0;
        let t = self.lex.nexttype;
        // constraints: no quantifier may follow
        let constraint = match t {
            Tok::Ch('^') => Some((if nlanch { "(?m:^)" } else { "^" }, Assert::Start(nlanch))),
            Tok::Ch('$') => Some((if nlanch { "(?m:$)" } else { "$" }, Assert::End(nlanch))),
            Tok::Sbegin => Some(("\\A", Assert::Start(false))),
            Tok::Send => Some(("\\z", Assert::End(false))),
            Tok::Ch('<') => Some(("\\b{start}", Assert::WordStart)),
            Tok::Ch('>') => Some(("\\b{end}", Assert::WordEnd)),
            Tok::Wbdry => Some(("\\b", Assert::Boundary)),
            Tok::Nwbdry => Some(("\\B", Assert::NoBoundary)),
            _ => None,
        };
        if let Some((text, a)) = constraint {
            self.out.push_str(text);
            top.re.push(Re::Assert(a));
            self.next();
            return top;
        }
        let start = self.out.len();
        // the atom: what it matches, its tree if it has one, and is it more
        // than an automaton?
        let (mut atom_re, mut atom, mut special): (Re, Option<Node>, bool) = (Re::empty(), None, false);
        match t {
            Tok::Lacon => {
                let kind = self.lex.nextvalue;
                self.own = true;
                self.next();
                let inner = self.parse(Tok::Ch(')'), true);
                if self.iserr() {
                    return top;
                }
                self.next();
                self.looks.push(Look::new(kind & 1 != 0, kind & 2 != 0, inner.re));
                top.re.push(Re::Assert(Assert::Look(self.looks.len() - 1)));
                return top;
            }
            Tok::Ch('*') | Tok::Ch('+') | Tok::Ch('?') | Tok::Ch('{') => {
                self.err(RegErr::BadRpt);
                return top;
            }
            Tok::Ch(')') => {
                if self.lex.cflags & REG_ADVANCED != REG_EXTENDED {
                    self.err(RegErr::EParen);
                    return top;
                }
                esc_char(&mut self.out, ')', false);
                self.next();
            }
            Tok::Plain => {
                let c = char::from_u32(self.lex.nextvalue).unwrap_or('\u{fffd}');
                esc_char(&mut self.out, c, false);
                self.next();
            }
            Tok::Ch('[') => {
                let negate = self.lex.nextvalue == 0;
                self.next();
                self.bracket(negate);
                if self.iserr() {
                    return top;
                }
                // the lexer already consumed the closing ] and returned to ERE
                self.next();
            }
            Tok::CclassS | Tok::CclassC => {
                let neg = t == Tok::CclassC;
                self.out.push_str(if neg { "[^" } else { "[" });
                self.out.push_str(class_text(self.lex.class));
                self.out.push(']');
                self.next();
            }
            Tok::Ch('.') => {
                self.out.push_str(if nlstop { "[^\\n]" } else { "(?s:.)" });
                self.next();
            }
            Tok::Ch('(') => {
                let cap = self.lex.nextvalue == 1 && !lacon;
                if cap {
                    self.lex.nsubexp += 1;
                    self.subs.push(None);
                }
                let subno = self.lex.nsubexp as usize;
                self.out.push_str(if cap { "(" } else { "(?:" });
                self.next();
                let mut inner = self.parse(Tok::Ch(')'), lacon);
                if self.iserr() {
                    return top;
                }
                self.out.push(')');
                self.next();
                if cap {
                    if inner.capno != 0 {
                        // a node that does nothing, for "((x))"
                        inner = Node::new('(', inner.flags, inner.re.clone(), vec![inner]);
                    }
                    inner.flags |= CAP;
                    inner.capno = subno;
                    self.subs[subno - 1] = Some(inner.re.clone());
                    special = true;
                }
                atom_re = inner.re.clone();
                atom = Some(inner);
            }
            Tok::Backref => {
                let n = self.lex.nextvalue as usize;
                let Some(Some(re)) = self.subs.get(n.wrapping_sub(1)).filter(|_| !lacon) else {
                    self.err(RegErr::ESubreg);
                    return top;
                };
                atom_re = re.without_constraints();
                let mut b = Node::new('b', BACKR, atom_re.clone(), vec![]);
                b.backno = n;
                atom = Some(b);
                special = true;
                self.own = true;
                self.next();
            }
            _ => {
                self.err(RegErr::BadPat);
                return top;
            }
        }
        if self.iserr() {
            return top;
        }
        if atom.is_none() {
            let text = self.out[start..].to_string();
            atom_re = self.set(&text);
        }
        // the quantifier, if any
        let (mut m, mut n, mut prefer) = (1, Some(1), 0);
        let quantifier = self.lex.nexttype;
        let text = match quantifier {
            Tok::Ch(c @ ('*' | '+' | '?')) => {
                prefer = if self.lex.nextvalue == 1 { LONGER } else { SHORTER };
                (m, n) = match c {
                    '*' => (0, None),
                    '+' => (1, None),
                    _ => (0, Some(1)),
                };
                self.next();
                c.to_string()
            }
            Tok::Ch('{') => {
                self.next();
                m = self.scannum();
                n = Some(m);
                let mut q = format!("{{{m}");
                let bounds = self.lex.see(Tok::Ch(','));
                if bounds {
                    self.next();
                    if self.lex.see(Tok::Digit) {
                        let to = self.scannum();
                        if m > to {
                            self.err(RegErr::BadBr);
                            return top;
                        }
                        n = Some(to);
                        q.push_str(&format!(",{to}"));
                    } else {
                        n = None;
                        q.push(',');
                    }
                }
                if self.iserr() {
                    return top;
                }
                if !self.lex.see(Tok::Ch('}')) {
                    self.err(RegErr::BadBr);
                    return top;
                }
                // {m,n} exercises preference, even if it is {m,m}; {m} passes
                // that of its operand through
                if bounds {
                    prefer = if self.lex.nextvalue == 1 { LONGER } else { SHORTER };
                }
                q.push('}');
                self.next();
                q
            }
            _ => String::new(),
        };
        if !text.is_empty() {
            self.choices += if (m, n) == (1, Some(1)) { 0 } else if atom.is_some() { 2 } else { 1 };
            // wrap the atom so the quantifier applies to all of it
            let inner = self.out.split_off(start);
            self.out.push_str(&format!("(?:{inner}){text}{}", if prefer == SHORTER { "?" } else { "" }));
        }
        // {0} or {0,0} cancels everything
        if (m, n) == (0, Some(0)) {
            return top;
        }
        // if not a messy case, avoid the hard part
        let f = top.flags | prefer | atom.as_ref().map_or(0, |a| a.flags);
        if !special && !messy(up(f)) {
            top.re.push(atom_re.repeated(m, n));
            top.flags = f;
            return top;
        }
        // something messy: capturing parentheses, a back reference, a clash
        // of short and long, or an atom with one of those in it
        let mut atom = atom.unwrap_or_else(|| Node::new('=', 0, atom_re, vec![]));
        // (what follows is the node `t` of regcomp.c: the atom and the rest
        // of the branch)
        let mut t_flags = combine(prefer, atom.flags);
        let prefs = atom.flags & (LONGER | SHORTER | MIXED);
        let f = combine(prefer, atom.flags);
        let whole = atom.re.clone().repeated(m, n);
        let first = if t == Tok::Backref {
            // back references have internal quantifiers
            (atom.min, atom.max) = (m, n);
            atom.flags |= f;
            atom.re = whole.clone();
            atom
        } else if (m, n) == (1, Some(1)) && (prefer == 0 || prefs == 0 || prefer == prefs) {
            atom
        } else if atom.flags & (CAP | BACKR) == 0 {
            Node::new('=', f, whole.clone(), vec![])
        } else if m > 0 && atom.flags & BACKR == 0 {
            // x{m,n} is x{m-1,n-1}x: only what the last one matches counts
            let before = Node::new('=', pref(f), atom.re.clone().repeated(m - 1, n.map(|n| n - 1)), vec![]);
            Node::new('.', f, whole.clone(), vec![before, atom])
        } else {
            let mut i = Node::new('*', f, whole.clone(), vec![atom]);
            (i.min, i.max) = (m, n);
            i
        };
        let prefix = top;
        let vacuous = prefix.re.is_empty();
        let mut flags = prefix.flags;
        let mut all = prefix.re.clone();
        all.push(whole.clone());
        if self.branch_ends(stopper) {
            flags |= combine(flags, first.flags);
            return if vacuous { first } else { Node::new('.', flags, all, vec![prefix, first]) };
        }
        let rest = self.parsebranch(stopper, lacon);
        if self.iserr() {
            return rest;
        }
        t_flags |= combine(t_flags, rest.flags);
        flags |= combine(flags, t_flags);
        all.push(rest.re.clone());
        if vacuous {
            return Node::new('.', flags, all, vec![first, rest]);
        }
        let both = Re::Seq(vec![whole, rest.re.clone()]);
        let t = if first.op == '=' && rest.op == '=' && !messy(up(first.flags | rest.flags)) {
            Node::new('=', combine(first.flags, rest.flags), both, vec![])
        } else {
            Node::new('.', t_flags, both, vec![first, rest])
        };
        Node::new('.', flags, all, vec![prefix, t])
    }

    /// scannum(): a repetition count, at most DUPMAX (255)
    fn scannum(&mut self) -> u32 {
        let mut n = 0u32;
        while self.lex.see(Tok::Digit) && n < 255 {
            n = n * 10 + self.lex.nextvalue;
            self.next();
        }
        if self.lex.see(Tok::Digit) || n > 255 {
            self.err(RegErr::BadBr);
            return 0;
        }
        n
    }

    /// scanplain(): the text of [. .], [= =], [: :] up to its END token
    fn scanplain(&mut self) -> String {
        let mut s = String::new();
        self.next();
        while self.lex.see(Tok::Plain) {
            s.push(char::from_u32(self.lex.nextvalue).unwrap_or('\u{fffd}'));
            self.next();
        }
        if !self.iserr() && self.lex.see(Tok::End) {
            self.next();
        }
        s
    }

    /// bracket(): the items of a bracket expression, up to its ]
    fn bracket(&mut self, negate: bool) {
        let mut body = String::new();
        while !self.lex.see(Tok::Ch(']')) && !self.lex.see(Tok::Eos) {
            self.brackpart(&mut body);
            if self.iserr() {
                return;
            }
        }
        if self.iserr() {
            return;
        }
        if !self.lex.see(Tok::Ch(']')) {
            self.err(RegErr::EBrack);
            return;
        }
        let nlstop = self.lex.cflags & REG_NLSTOP != 0;
        if negate {
            self.out.push_str("[^");
            if nlstop {
                self.out.push_str("\\n");
            }
        } else {
            self.out.push('[');
        }
        self.out.push_str(&body);
        self.out.push(']');
    }

    fn element(&mut self, s: &str) -> Option<char> {
        let mut it = s.chars();
        match (it.next(), it.next()) {
            (Some(c), None) => Some(c),
            _ => {
                self.err(RegErr::ECollate);
                None
            }
        }
    }

    fn brackpart(&mut self, body: &mut String) {
        let startc = match self.lex.nexttype {
            Tok::Range => {
                self.err(RegErr::ERange);
                return;
            }
            Tok::Plain => {
                let c = char::from_u32(self.lex.nextvalue).unwrap_or('\u{fffd}');
                self.next();
                if !self.lex.see(Tok::Range) {
                    esc_char(body, c, true);
                    return;
                }
                c
            }
            Tok::Collel => {
                let s = self.scanplain();
                if self.iserr() {
                    return;
                }
                if s.is_empty() {
                    self.err(RegErr::ECollate);
                    return;
                }
                let Some(c) = self.element(&s) else { return };
                c
            }
            Tok::Eclass => {
                let s = self.scanplain();
                if self.iserr() {
                    return;
                }
                if s.is_empty() {
                    self.err(RegErr::ECollate);
                    return;
                }
                let Some(c) = self.element(&s) else { return };
                esc_char(body, c, true);
                return;
            }
            Tok::Cclass => {
                let s = self.scanplain();
                if self.iserr() {
                    return;
                }
                match named_class(&s) {
                    Some(x) if !s.is_empty() => body.push_str(x),
                    _ => self.err(RegErr::ECtype),
                }
                return;
            }
            Tok::CclassS => {
                body.push_str(class_text(self.lex.class));
                self.next();
                return;
            }
            Tok::CclassC => {
                body.push_str(&format!("[^{}]", class_text(self.lex.class)));
                self.next();
                return;
            }
            _ => {
                self.err(RegErr::BadPat);
                return;
            }
        };
        // a range
        self.next();
        let endc = match self.lex.nexttype {
            Tok::Plain | Tok::Range => {
                let c = char::from_u32(self.lex.nextvalue).unwrap_or('\u{fffd}');
                self.next();
                c
            }
            Tok::Collel => {
                let s = self.scanplain();
                if self.iserr() {
                    return;
                }
                if s.is_empty() {
                    self.err(RegErr::ECollate);
                    return;
                }
                let Some(c) = self.element(&s) else { return };
                c
            }
            _ => {
                self.err(RegErr::ERange);
                return;
            }
        };
        if self.iserr() {
            return;
        }
        if startc > endc {
            self.err(RegErr::ERange);
            return;
        }
        esc_char(body, startc, true);
        body.push('-');
        esc_char(body, endc, true);
    }
}

/// A compiled pattern, and the number of its capturing parentheses (re_nsub)
pub struct Compiled {
    /// None: the regex crate cannot do it
    re: Option<regex::Regex>,
    tree: Regex,
    /// the crate finds the same match in it: there is nothing to choose
    plain: bool,
    pub nsub: usize,
}

/// pg_regcomp(): check the pattern and translate it
fn compile(pattern: &str, cflags: u32) -> Result<Compiled, RegErr> {
    let mut lex = Lex {
        s: pattern.chars().collect(),
        now: 0,
        cflags,
        con: Con::Ere,
        main: Con::Ere,
        nexttype: Tok::Empty,
        nextvalue: 0,
        lasttype: Tok::Empty,
        nsubexp: 0,
        err: None,
        class: ClassEsc::Digit,
    };
    lex.prefixes();
    if let Some(e) = lex.err {
        return Err(e);
    }
    let cflags = lex.cflags;
    let icase = cflags & REG_ICASE != 0;
    let word = set_of(&format!("[{}]", class_text(ClassEsc::Word)), false)?;
    let mut out = String::new();
    let (mut tree, mut looks, mut own, mut plain, mut nsub) = (Node::new('=', 0, Re::empty(), vec![]), vec![], false, true, 0);
    if cflags & REG_QUOTE != 0 {
        for c in &lex.s[lex.now..] {
            esc_char(&mut out, *c, false);
        }
    } else {
        if cflags & REG_EXTENDED == 0 {
            (lex.con, lex.main) = (Con::Bre, Con::Bre);
        }
        let mut comp = Comp { lex, out, looks: vec![], subs: vec![], own: false, choices: 0 };
        comp.next();
        tree = comp.parse(Tok::Eos, false);
        if let Some(e) = comp.lex.err {
            return Err(e);
        }
        (looks, own, plain, nsub) = (comp.looks, comp.own, comp.choices <= 1 && !comp.own, comp.lex.nsubexp as usize);
        out = comp.out;
    }
    let big = RegErr::Unsupported("regular expression is too complex");
    if super::spencer::too_big(&tree, &looks) {
        return Err(big);
    }
    // (the crate has its own idea of letters)
    let re = match own || crate::collate::current() == crate::collate::Ctype::C {
        true => None,
        false => Some(regex::RegexBuilder::new(&out).case_insensitive(icase).size_limit(64 << 20).build().map_err(|e| match e {
            regex::Error::CompiledTooBig(_) => big,
            _ => RegErr::Unsupported("this pattern is not supported yet by rustyelephant's regular expression engine"),
        })?),
    };
    Ok(Compiled { re, tree: Regex::new(tree, looks, icase, word), plain, nsub })
}

/// RE_compile_and_cache(): compiled patterns are kept per thread
pub fn compile_and_cache(pattern: &str, cflags: u32) -> PgResult<Rc<Compiled>> {
    thread_local! {
        static CACHE: RefCell<HashMap<(String, u32, crate::collate::Ctype), Rc<Compiled>>> = RefCell::new(HashMap::new());
    }
    let cflags = cflags & !REG_NOSUB;
    CACHE.with(|c| {
        let key = (pattern.to_string(), cflags, crate::collate::current());
        if let Some(r) = c.borrow().get(&key) {
            return Ok(r.clone());
        }
        let r = Rc::new(compile(pattern, cflags).map_err(|e| match e {
            RegErr::Unsupported(w) if !w.starts_with("regular expression is too complex") => {
                PgError::new(code::FEATURE_NOT_SUPPORTED, format!("invalid regular expression: {w}"))
            }
            _ => PgError::new(code::INVALID_REGULAR_EXPRESSION, format!("invalid regular expression: {}", e.msg())),
        })?);
        let mut c = c.borrow_mut();
        if c.len() > 256 {
            c.clear();
        }
        c.insert(key, r.clone());
        Ok(r)
    })
}

/// textregexeq / texticregexeq and friends
pub fn re_match(s: &str, pattern: &str, cflags: u32) -> PgResult<bool> {
    let re = compile_and_cache(pattern, cflags)?;
    match &re.re {
        Some(r) => Ok(r.is_match(s)),
        None => {
            let subject = Subject::new(s);
            Ok(Exec::new(&re.tree, &subject, re.nsub).find(0)?.is_some())
        }
    }
}

/// The flags of regexp_* functions (pg_re_flags)
#[derive(Debug, Clone, Copy)]
pub struct ReFlags {
    pub cflags: u32,
    pub glob: bool,
}

/// parse_re_flags()
pub fn parse_re_flags(opts: Option<&str>) -> PgResult<ReFlags> {
    let mut f = ReFlags { cflags: REG_ADVANCED, glob: false };
    for c in opts.unwrap_or("").chars() {
        match c {
            'g' => f.glob = true,
            'b' => f.cflags &= !(REG_ADVANCED | REG_EXTENDED | REG_QUOTE),
            'c' => f.cflags &= !REG_ICASE,
            'e' => {
                f.cflags |= REG_EXTENDED;
                f.cflags &= !(REG_ADVANCED | REG_QUOTE);
            }
            'i' => f.cflags |= REG_ICASE,
            'm' | 'n' => f.cflags |= REG_NEWLINE,
            'p' => {
                f.cflags |= REG_NLSTOP;
                f.cflags &= !REG_NLANCH;
            }
            'q' => {
                f.cflags |= REG_QUOTE;
                f.cflags &= !(REG_ADVANCED | REG_EXTENDED);
            }
            's' => f.cflags &= !REG_NEWLINE,
            't' => f.cflags &= !REG_EXPANDED,
            'w' => {
                f.cflags &= !REG_NLSTOP;
                f.cflags |= REG_NLANCH;
            }
            'x' => f.cflags |= REG_EXPANDED,
            _ => return pg_err!(code::INVALID_PARAMETER_VALUE, "invalid regular expression option: \"{c}\""),
        }
    }
    Ok(f)
}

/// Character positions of a string: byte offset of each character, plus
/// the length.
struct Chars<'a> {
    s: &'a str,
    offs: Vec<usize>,
    /// for spencer.rs (one pattern looks at it)
    subject: std::cell::OnceCell<Subject>,
}

impl<'a> Chars<'a> {
    fn new(s: &'a str) -> Self {
        let mut offs: Vec<usize> = s.char_indices().map(|(i, _)| i).collect();
        offs.push(s.len());
        Chars { s, offs, subject: Default::default() }
    }
    fn len(&self) -> usize {
        self.offs.len() - 1
    }
    fn byte(&self, ch: usize) -> usize {
        self.offs[ch.min(self.len())]
    }
    fn ch(&self, byte: usize) -> usize {
        self.offs.partition_point(|&b| b < byte)
    }
    fn slice(&self, so: usize, eo: usize) -> &'a str {
        &self.s[self.byte(so)..self.byte(eo)]
    }
}

/// pg_regexec() from character position `start`: the match locations (in
/// characters) of the whole match and each subexpression.
#[allow(clippy::type_complexity)]
fn exec_at(re: &Compiled, cs: &Chars, start: usize, subs: bool) -> PgResult<Option<Vec<Option<(usize, usize)>>>> {
    if start > cs.len() {
        return Ok(None);
    }
    let from = cs.byte(start);
    let mut first = start;
    if let Some(r) = &re.re {
        if re.plain && subs {
            return Ok(r.captures_at(cs.s, from).map(|caps| (0..caps.len()).map(|i| caps.get(i).map(|m| (cs.ch(m.start()), cs.ch(m.end())))).collect()));
        }
        let Some(m) = r.find_at(cs.s, from) else { return Ok(None) };
        first = cs.ch(m.start());
        if re.plain {
            return Ok(Some(vec![Some((first, cs.ch(m.end())))]));
        }
    }
    let mut x = Exec::new(&re.tree, cs.subject.get_or_init(|| Subject::new(cs.s)), re.nsub);
    Ok(x.find(first)?.map(|_| x.caps))
}

/// regexp_matches_ctx
struct MatchCtx {
    npatterns: usize,
    nmatches: usize,
    /// per match, npatterns (start, end) pairs; None for an unmatched
    /// subexpression
    locs: Vec<Option<(usize, usize)>>,
}

/// setup_regexp_matches()
fn setup_regexp_matches(
    cs: &Chars,
    pattern: &str,
    flags: &ReFlags,
    mut start_search: usize,
    mut use_subpatterns: bool,
    ignore_degenerate: bool,
) -> PgResult<MatchCtx> {
    let re = compile_and_cache(pattern, flags.cflags)?;
    let npatterns = if use_subpatterns && re.nsub > 0 {
        re.nsub
    } else {
        use_subpatterns = false;
        1
    };
    let wide_len = cs.len();
    let mut ctx = MatchCtx { npatterns, nmatches: 0, locs: Vec::new() };
    let mut prev_match_end = 0;
    while let Some(m) = exec_at(&re, cs, start_search, use_subpatterns)? {
        let (so, eo) = m[0].unwrap();
        if !ignore_degenerate || (so < wide_len && eo > prev_match_end) {
            if use_subpatterns {
                ctx.locs.extend(m[1..].iter().copied());
            } else {
                ctx.locs.push(m[0]);
            }
            ctx.nmatches += 1;
        }
        prev_match_end = eo;
        if !flags.glob {
            break;
        }
        start_search = prev_match_end;
        if so == eo {
            start_search += 1;
        }
        if start_search > wide_len {
            break;
        }
    }
    Ok(ctx)
}

fn text_array(items: Vec<Datum>) -> Datum {
    ArrayVal::new(items, &DataType::Text)
}

/// build_regexp_match_result()
fn match_result(cs: &Chars, ctx: &MatchCtx, i: usize) -> Datum {
    let items = ctx.locs[i * ctx.npatterns..(i + 1) * ctx.npatterns]
        .iter()
        .map(|l| match l {
            Some((so, eo)) => Datum::Text(cs.slice(*so, *eo).to_string()),
            None => Datum::Null,
        })
        .collect();
    text_array(items)
}

/// The rows of regexp_matches()
pub fn regexp_matches(s: &str, pattern: &str, flags: Option<&str>) -> PgResult<Vec<Datum>> {
    let f = parse_re_flags(flags)?;
    let cs = Chars::new(s);
    let ctx = setup_regexp_matches(&cs, pattern, &f, 0, true, false)?;
    Ok((0..ctx.nmatches).map(|i| match_result(&cs, &ctx, i)).collect())
}

fn no_global(f: &ReFlags, func: &str, hint: Option<&str>) -> PgResult<()> {
    if f.glob {
        let e = PgError::new(code::INVALID_PARAMETER_VALUE, format!("{func} does not support the \"global\" option"));
        return Err(match hint {
            Some(h) => e.with_hint(h),
            None => e,
        });
    }
    Ok(())
}

fn bad_param(name: &str, v: i64) -> PgError {
    PgError::new(code::INVALID_PARAMETER_VALUE, format!("invalid value for parameter \"{name}\": {v}"))
}

/// regexp_split_to_table() / regexp_split_to_array() pieces
pub fn regexp_split(s: &str, pattern: &str, flags: Option<&str>, func: &str) -> PgResult<Vec<Datum>> {
    let mut f = parse_re_flags(flags)?;
    no_global(&f, func, None)?;
    f.glob = true;
    let cs = Chars::new(s);
    let ctx = setup_regexp_matches(&cs, pattern, &f, 0, false, true)?;
    let mut out = Vec::new();
    let mut start = 0;
    for l in &ctx.locs {
        let (so, eo) = l.unwrap();
        out.push(Datum::Text(cs.slice(start, so).to_string()));
        start = eo;
    }
    out.push(Datum::Text(cs.slice(start, cs.len()).to_string()));
    Ok(out)
}

fn arg_text(a: &[Datum], i: usize) -> Option<String> {
    a.get(i).and_then(|d| d.to_text())
}

fn arg_int(a: &[Datum], i: usize) -> Option<i64> {
    a.get(i).and_then(|d| d.as_i64())
}

/// The scalar regexp.c functions, by prosrc (all strict).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RegexpOp {
    /// substring(text FROM pattern)
    Substr,
    /// regexp_replace(s, p, r)
    ReplaceNoOpt,
    /// regexp_replace(s, p, r, flags)
    Replace,
    /// regexp_replace(s, p, r, start [, n [, flags]])
    ReplaceExtended,
    Count,
    Instr,
    Like,
    Match,
    SplitToArray,
    Substring,
    /// similar_to_escape(pat [, esc])
    SimilarToEscape,
    /// similar_escape(pat, esc): not strict
    SimilarEscape,
}

pub fn call(op: RegexpOp, a: &[Datum]) -> PgResult<Datum> {
    if op == RegexpOp::SimilarEscape {
        let Some(p) = arg_text(a, 0) else { return Ok(Datum::Null) };
        return Ok(Datum::Text(similar_escape(&p, Some(arg_text(a, 1).as_deref()))?));
    }
    if a.iter().any(|d| d.is_null()) {
        return Ok(Datum::Null);
    }
    let s = arg_text(a, 0).unwrap_or_default();
    let p = arg_text(a, 1).unwrap_or_default();
    match op {
        RegexpOp::Substr => {
            let re = compile_and_cache(&p, REG_ADVANCED)?;
            let cs = Chars::new(&s);
            let Some(m) = exec_at(&re, &cs, 0, true)? else { return Ok(Datum::Null) };
            let l = if re.nsub > 0 { m[1] } else { m[0] };
            Ok(match l {
                Some((so, eo)) => Datum::Text(cs.slice(so, eo).to_string()),
                None => Datum::Null,
            })
        }
        RegexpOp::ReplaceNoOpt => Ok(Datum::Text(replace_text_regexp(&s, &p, &arg_text(a, 2).unwrap_or_default(), REG_ADVANCED, 0, 1)?)),
        RegexpOp::Replace => {
            let opt = arg_text(a, 3).unwrap_or_default();
            if let Some(c) = opt.chars().next().filter(|c| c.is_ascii_digit()) {
                return Err(PgError::new(code::INVALID_PARAMETER_VALUE, format!("invalid regular expression option: \"{c}\"")).with_hint(
                    "If you meant to use regexp_replace() with a start parameter, cast the fourth argument to integer explicitly.",
                ));
            }
            let f = parse_re_flags(Some(&opt))?;
            Ok(Datum::Text(replace_text_regexp(&s, &p, &arg_text(a, 2).unwrap_or_default(), f.cflags, 0, if f.glob { 0 } else { 1 })?))
        }
        RegexpOp::ReplaceExtended => {
            let start = arg_int(a, 3).unwrap_or(1);
            if start <= 0 {
                return Err(bad_param("start", start));
            }
            let mut n = 1;
            if a.len() > 4 {
                n = arg_int(a, 4).unwrap_or(1);
                if n < 0 {
                    return Err(bad_param("n", n));
                }
            }
            let f = parse_re_flags(arg_text(a, 5).as_deref())?;
            if a.len() <= 4 {
                n = if f.glob { 0 } else { 1 };
            }
            Ok(Datum::Text(replace_text_regexp(&s, &p, &arg_text(a, 2).unwrap_or_default(), f.cflags, start as usize - 1, n as usize)?))
        }
        RegexpOp::Count => {
            let start = if a.len() > 2 { arg_int(a, 2).unwrap_or(1) } else { 1 };
            if start <= 0 {
                return Err(bad_param("start", start));
            }
            let mut f = parse_re_flags(arg_text(a, 3).as_deref())?;
            no_global(&f, "regexp_count()", None)?;
            f.glob = true;
            let cs = Chars::new(&s);
            let ctx = setup_regexp_matches(&cs, &p, &f, start as usize - 1, false, false)?;
            Ok(Datum::Int4(ctx.nmatches as i32))
        }
        RegexpOp::Instr | RegexpOp::Substring => {
            let instr = op == RegexpOp::Instr;
            let start = if a.len() > 2 { arg_int(a, 2).unwrap_or(1) } else { 1 };
            if start <= 0 {
                return Err(bad_param("start", start));
            }
            let n = if a.len() > 3 { arg_int(a, 3).unwrap_or(1) } else { 1 };
            if n <= 0 {
                return Err(bad_param("n", n));
            }
            let mut endoption = 0;
            let (flags_at, subexpr_at) = if instr { (5, 6) } else { (4, 5) };
            if instr && a.len() > 4 {
                endoption = arg_int(a, 4).unwrap_or(0);
                if endoption != 0 && endoption != 1 {
                    return Err(bad_param("endoption", endoption));
                }
            }
            let mut subexpr = 0;
            if a.len() > subexpr_at {
                subexpr = arg_int(a, subexpr_at).unwrap_or(0);
                if subexpr < 0 {
                    return Err(bad_param("subexpr", subexpr));
                }
            }
            let mut f = parse_re_flags(arg_text(a, flags_at).as_deref())?;
            no_global(&f, if instr { "regexp_instr()" } else { "regexp_substr()" }, None)?;
            f.glob = true;
            let cs = Chars::new(&s);
            let ctx = setup_regexp_matches(&cs, &p, &f, start as usize - 1, subexpr > 0, false)?;
            let none = if instr { Datum::Int4(0) } else { Datum::Null };
            if n as usize > ctx.nmatches || subexpr as usize > ctx.npatterns {
                return Ok(none);
            }
            let mut pos = (n as usize - 1) * ctx.npatterns;
            if subexpr > 0 {
                pos += subexpr as usize - 1;
            }
            Ok(match ctx.locs[pos] {
                Some((so, eo)) if instr => Datum::Int4(if endoption == 1 { eo } else { so } as i32 + 1),
                Some((so, eo)) => Datum::Text(cs.slice(so, eo).to_string()),
                None => none,
            })
        }
        RegexpOp::Like => {
            let f = parse_re_flags(arg_text(a, 2).as_deref())?;
            no_global(&f, "regexp_like()", None)?;
            Ok(Datum::Bool(re_match(&s, &p, f.cflags)?))
        }
        RegexpOp::Match => {
            let f = parse_re_flags(arg_text(a, 2).as_deref())?;
            no_global(&f, "regexp_match()", Some("Use the regexp_matches function instead."))?;
            let cs = Chars::new(&s);
            let ctx = setup_regexp_matches(&cs, &p, &f, 0, true, false)?;
            Ok(if ctx.nmatches == 0 { Datum::Null } else { match_result(&cs, &ctx, 0) })
        }
        RegexpOp::SplitToArray => Ok(text_array(regexp_split(&s, &p, arg_text(a, 2).as_deref(), "regexp_split_to_array()")?)),
        RegexpOp::SimilarToEscape => {
            let esc = if a.len() > 1 { Some(arg_text(a, 1)) } else { None };
            Ok(Datum::Text(similar_escape(&s, esc.as_ref().map(|e| e.as_deref()))?))
        }
        RegexpOp::SimilarEscape => unreachable!(),
    }
}

/// varlena.c replace_text_regexp(): replace the n'th match (0: all) at or
/// after character `search_start`
pub fn replace_text_regexp(src: &str, pattern: &str, replace: &str, cflags: u32, mut search_start: usize, n: usize) -> PgResult<String> {
    let re = compile_and_cache(pattern, cflags)?;
    let cs = Chars::new(src);
    let data_len = cs.len();
    let escapes = replace.contains('\\');
    let mut out = String::new();
    let mut data_pos = 0;
    let mut nmatches = 0;
    while search_start <= data_len {
        let Some(m) = exec_at(&re, &cs, search_start, escapes)? else { break };
        let (so, eo) = m[0].unwrap();
        nmatches += 1;
        if n > 0 && nmatches != n {
            search_start = eo;
            if so == eo {
                search_start += 1;
            }
            continue;
        }
        crate::interrupt::check_for_interrupts()?;
        append(&mut out, cs.slice(data_pos, so))?;
        if escapes {
            append_regexp_substr(&mut out, replace, &m, &cs)?;
        } else {
            append(&mut out, replace)?;
        }
        data_pos = eo;
        if n > 0 {
            break;
        }
        search_start = data_pos;
        if so == eo {
            search_start += 1;
        }
    }
    append(&mut out, cs.slice(data_pos, data_len))?;
    Ok(out)
}

/// appendStringInfoRegexpSubstr(): \1..\9, \& and \\ in the replacement
fn append_regexp_substr(out: &mut String, replace: &str, m: &[Option<(usize, usize)>], cs: &Chars) -> PgResult<()> {
    let mut it = replace.chars().peekable();
    while let Some(c) = it.next() {
        if c != '\\' {
            append(out, c.encode_utf8(&mut [0; 4]))?;
            continue;
        }
        let idx = match it.peek() {
            None => {
                append(out, "\\")?;
                break;
            }
            Some(d @ '1'..='9') => Some(*d as usize - '0' as usize),
            Some('&') => Some(0),
            Some('\\') => {
                append(out, "\\")?;
                it.next();
                continue;
            }
            Some(_) => {
                append(out, "\\")?;
                continue;
            }
        };
        it.next();
        if let Some(Some((so, eo))) = idx.and_then(|i| m.get(i)) {
            append(out, cs.slice(*so, *eo))?;
        }
    }
    Ok(())
}

/// similar_escape_internal(): convert a SQL SIMILAR TO pattern to an ARE.
/// `esc` None: no ESCAPE clause (backslash); Some(None): a NULL escape
/// (similar_escape() only), treated as the default.
pub fn similar_escape(pat: &str, esc: Option<Option<&str>>) -> PgResult<String> {
    let e: Option<char> = match esc.flatten() {
        None => Some('\\'),
        Some(e) => {
            let mut it = e.chars();
            match (it.next(), it.next()) {
                (None, _) => None,
                (Some(c), None) => Some(c),
                _ => {
                    return Err(PgError::new(code::INVALID_ESCAPE_SEQUENCE, "invalid escape string")
                        .with_hint("Escape string must be empty or one character."));
                }
            }
        }
    };
    let mut r = String::from("^(?:");
    let mut afterescape = false;
    let mut nquotes = 0;
    let mut bracket_depth = 0;
    let mut charclass_pos = 0;
    for pchar in pat.chars() {
        if afterescape {
            if pchar == '"' && bracket_depth < 1 {
                match nquotes {
                    0 => r.push_str("){1,1}?("),
                    1 => r.push_str("){1,1}(?:"),
                    _ => {
                        return pg_err!(
                            code::INVALID_USE_OF_ESCAPE_CHARACTER,
                            "SQL regular expression may not contain more than two escape-double-quote separators"
                        );
                    }
                }
                nquotes += 1;
            } else {
                r.push('\\');
                r.push(pchar);
                charclass_pos = 3;
            }
            afterescape = false;
        } else if Some(pchar) == e {
            afterescape = true;
        } else if bracket_depth > 0 {
            if pchar == '\\' {
                r.push('\\');
            }
            r.push(pchar);
            if pchar == ']' && charclass_pos > 2 {
                bracket_depth -= 1;
            } else if pchar == '[' {
                bracket_depth += 1;
                charclass_pos = 3;
            } else if pchar == '^' {
                charclass_pos += 1;
            } else {
                charclass_pos = 3;
            }
        } else if pchar == '[' {
            r.push(pchar);
            bracket_depth = 1;
            charclass_pos = 1;
        } else if pchar == '%' {
            r.push_str(".*");
        } else if pchar == '_' {
            r.push('.');
        } else if pchar == '(' {
            r.push_str("(?:");
        } else if matches!(pchar, '\\' | '.' | '^' | '$') {
            r.push('\\');
            r.push(pchar);
        } else {
            r.push(pchar);
        }
    }
    r.push_str(")$");
    Ok(r)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn err(p: &str) -> String {
        match compile(p, REG_ADVANCED) {
            Err(e) => e.msg().to_string(),
            Ok(_) => "ok".into(),
        }
    }

    #[test]
    fn regcomp_errors() {
        assert_eq!(err("["), "brackets [] not balanced");
        assert_eq!(err("(a"), "parentheses () not balanced");
        assert_eq!(err("a)"), "parentheses () not balanced");
        assert_eq!(err("*a"), "quantifier operand invalid");
        assert_eq!(err("a**"), "quantifier operand invalid");
        assert_eq!(err("a{2,1}"), "invalid repetition count(s)");
        assert_eq!(err("a{1"), "braces {} not balanced");
        assert_eq!(err("[z-a]"), "invalid character range");
        assert_eq!(err("[[:foo:]]"), "invalid character class");
        assert_eq!(err("\\q"), "invalid escape \\ sequence");
        assert_eq!(err("(a)\\2"), "invalid backreference number");
        assert_eq!(err("a{x"), "ok");
        assert_eq!(err("[]a]"), "ok");
    }

    #[test]
    fn matches_like_spencer() {
        let m = |p: &str, s: &str| {
            let re = compile_and_cache(p, REG_ADVANCED).unwrap();
            exec_at(&re, &Chars::new(s), 0, true).unwrap()
        };
        let at = |v: &[(usize, usize)]| Some(v.iter().map(|x| Some(*x)).collect::<Vec<_>>());
        // the longest match, and the shortest if a quantifier asks for it
        assert_eq!(m("a|ab", "xab"), at(&[(1, 3)]));
        assert_eq!(m("(a|ab)(c|bcd)(d*)", "abcd"), at(&[(0, 4), (0, 2), (2, 3), (3, 4)]));
        assert_eq!(m("Y*?([0-9]{1,3})", "XY1234Z"), at(&[(1, 3), (2, 3)]));
        assert_eq!(m("(.*)\\1", "abcabc"), at(&[(0, 6), (0, 3)]));
        assert_eq!(m("^(a|b)*\\1$", "aba"), None);
        assert_eq!(m("(?<=b)a(?!b)", "abab ba"), at(&[(6, 7)]));
        assert_eq!(m("(?<!x)\\mb", "ab xb b"), at(&[(6, 7)]));
    }

    #[test]
    fn translation() {
        let m = |p: &str, s: &str| re_match(s, p, REG_ADVANCED).unwrap();
        assert!(m("^a.c$", "a\nc"));
        assert!(m("\\mfoo\\M", "a foo b"));
        assert!(!m("\\mfoo\\M", "afoob"));
        assert!(m("[[:alpha:]]+\\d", "abc1"));
        assert!(m("^[[:alpha:]x]$", "٤") && m("^[[:alnum:]]$", "٤") && !m("[[:alpha:]]", "4½") && !m("[^[:alpha:]]", "a٤") && m("[^[:alpha:]]", "4"));
        assert!(m("a\\b", "a\u{8}"));
        assert!(m("***=a.b", "a.b"));
        assert!(!m("***=a.b", "axb"));
        assert!(m("(?i)ABC", "abc"));
        assert!(m("(?x) a b # comment", "ab"));
    }

    #[test]
    fn similar() {
        assert_eq!(similar_escape("a%_(b|c)", None).unwrap(), "^(?:a.*.(?:b|c))$");
        assert_eq!(similar_escape("%#\"o_a#\"_", Some(Some("#"))).unwrap(), "^(?:.*){1,1}?(o.a){1,1}(?:.)$");
    }
}
