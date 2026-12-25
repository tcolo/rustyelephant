//! The type tsvector: a port of src/backend/utils/adt/tsvector.c,
//! tsvector_parser.c and tsvector_op.c (PostgreSQL 19.0) without what needs
//! a configuration (see tsearch/).
//!
//! Portions Copyright (c) 1996-2026, PostgreSQL Global Development Group
//! Portions Copyright (c) 1994, Regents of the University of California

use crate::adt::tsquery::{Item, Operand, TsQuery};
use crate::error::{PgError, PgResult};
use crate::types::{ArrayVal, DataType, Datum};
use std::cmp::Ordering;
use std::sync::Arc;

pub const MAXSTRLEN: usize = (1 << 11) - 1;
pub const MAXSTRPOS: usize = (1 << 20) - 1;
pub const MAXNUMPOS: usize = 256;
pub const MAXENTRYPOS: i32 = 1 << 14;

/// A position and its weight (WordEntryPos): D is 0, A is 3
pub type Pos = u16;

pub fn pos_of(p: Pos) -> i32 {
    (p & 0x3fff) as i32
}
pub fn weight_of(p: Pos) -> usize {
    (p >> 14) as usize
}
pub fn make_pos(pos: i32, weight: u16) -> Pos {
    weight << 14 | (pos & 0x3fff) as u16
}
/// LIMITPOS()
pub fn limit_pos(p: i32) -> i32 {
    if p >= MAXENTRYPOS { MAXENTRYPOS - 1 } else { p }
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct Entry {
    /// where the lexeme starts, and where its positions do
    text: u32,
    pos: u32,
    len: u16,
    npos: u16,
}

/// The lexemes in their order (by length of bytes last), each with its
/// positions
#[derive(Debug, Clone, Default, PartialEq)]
pub struct TsVector {
    entries: Vec<Entry>,
    text: String,
    pos: Vec<Pos>,
}

/// Which of the bytes of a string the C locale calls spaces
pub fn is_space(b: u8) -> bool {
    matches!(b, b' ' | b'\t'..=b'\r')
}

/// tsCompareString()
pub fn compare(a: &str, b: &str, prefix: bool) -> Ordering {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    if prefix { a.cmp(&b[..a.len().min(b.len())]) } else { a.cmp(b) }
}

impl TsVector {
    pub fn len(&self) -> usize {
        self.entries.len()
    }
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
    pub fn word(&self, i: usize) -> &str {
        let e = &self.entries[i];
        &self.text[e.text as usize..e.text as usize + e.len as usize]
    }
    pub fn positions(&self, i: usize) -> &[Pos] {
        let e = &self.entries[i];
        &self.pos[e.pos as usize..e.pos as usize + e.npos as usize]
    }
    /// The next lexeme, in order
    pub fn push(&mut self, word: &str, pos: &[Pos]) {
        self.entries.push(Entry { text: self.text.len() as u32, pos: self.pos.len() as u32, len: word.len() as u16, npos: pos.len() as u16 });
        self.text.push_str(word);
        self.pos.extend_from_slice(pos);
    }
    pub fn iter(&self) -> impl Iterator<Item = (&str, &[Pos])> {
        (0..self.len()).map(|i| (self.word(i), self.positions(i)))
    }
    /// The bytes after the entries, in PostgreSQL's layout
    fn data_size(&self) -> usize {
        self.entries.iter().fold(0, |n, e| {
            let n = n + e.len as usize;
            if e.npos == 0 { n } else { n + n % 2 + 2 + 2 * e.npos as usize }
        })
    }
    /// VARSIZE()
    pub fn size(&self) -> usize {
        8 + 4 * self.len() + self.data_size()
    }
    /// The check that all functions make which build one
    pub fn fits(self) -> PgResult<TsVector> {
        let n = self.data_size();
        if n > MAXSTRPOS { Err(too_long(n)) } else { Ok(self) }
    }

    pub fn find(&self, word: &str) -> Option<usize> {
        let (mut lo, mut hi) = (0, self.len());
        while lo < hi {
            let mid = (lo + hi) / 2;
            match compare(word, self.word(mid), false) {
                Ordering::Less => hi = mid,
                Ordering::Greater => lo = mid + 1,
                Ordering::Equal => return Some(mid),
            }
        }
        None
    }

    pub fn encode(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(&(self.len() as u32).to_le_bytes());
        for e in &self.entries {
            out.extend_from_slice(&e.len.to_le_bytes());
            out.extend_from_slice(&e.npos.to_le_bytes());
        }
        out.extend_from_slice(self.text.as_bytes());
        self.pos.iter().for_each(|p| out.extend_from_slice(&p.to_le_bytes()));
    }
    pub fn encoded_len(&self) -> usize {
        4 + 4 * self.len() + self.text.len() + 2 * self.pos.len()
    }
    pub fn decode(b: &[u8]) -> Option<TsVector> {
        let n = u32::from_le_bytes(b.get(..4)?.try_into().ok()?) as usize;
        let heads = b.get(4..4 + 4 * n)?;
        let (mut text, mut pos) = (0u32, 0u32);
        let mut entries = Vec::with_capacity(n);
        for h in heads.chunks_exact(4) {
            let e = Entry { text, pos, len: u16::from_le_bytes([h[0], h[1]]), npos: u16::from_le_bytes([h[2], h[3]]) };
            text += e.len as u32;
            pos += e.npos as u32;
            entries.push(e);
        }
        let rest = &b[4 + 4 * n..];
        let words = std::str::from_utf8(rest.get(..text as usize)?).ok()?.to_string();
        let pos = rest[text as usize..].chunks_exact(2).map(|p| u16::from_le_bytes([p[0], p[1]])).collect();
        Some(TsVector { entries, text: words, pos })
    }
}

pub fn datum(v: TsVector) -> Datum {
    Datum::TsVector(Arc::new(v))
}

fn too_long(n: usize) -> PgError {
    PgError::new("54000", format!("string is too long for tsvector ({n} bytes, max {MAXSTRPOS} bytes)"))
}
pub fn word_too_long(n: usize) -> PgError {
    PgError::new("54000", format!("word is too long ({n} bytes, max {MAXSTRLEN} bytes)"))
}

/// silly_cmp_tsvector()
pub fn cmp(a: &TsVector, b: &TsVector) -> Ordering {
    let size = a.size().cmp(&b.size()).then(a.len().cmp(&b.len()));
    if size.is_ne() {
        return size;
    }
    for ((w, p), (x, q)) in a.iter().zip(b.iter()) {
        let c = q.is_empty().cmp(&p.is_empty()).reverse().then_with(|| compare(w, x, false)).then_with(|| q.len().cmp(&p.len()));
        if c.is_ne() {
            return c;
        }
        for (&p, &q) in p.iter().zip(q) {
            let c = pos_of(q).cmp(&pos_of(p)).then(weight_of(q).cmp(&weight_of(p)));
            if c.is_ne() {
                return c;
            }
        }
    }
    Ordering::Equal
}

// ----------------------------------------------------------------------
// Input and output
// ----------------------------------------------------------------------

/// TSVectorParseState
pub struct Words<'a> {
    pub buf: &'a [u8],
    pub at: usize,
    whole: &'a str,
    /// P_TSV_OPR_IS_DELIM and P_TSV_IS_TSQUERY
    query: bool,
    web: bool,
}

pub fn is_operator(b: u8) -> bool {
    matches!(b, b'!' | b'&' | b'|' | b'(' | b')' | b'<')
}

impl<'a> Words<'a> {
    pub fn new(s: &'a str, query: bool, web: bool) -> Words<'a> {
        Words { buf: s.as_bytes(), at: 0, whole: s, query, web }
    }

    fn syntax<T>(&self) -> PgResult<T> {
        Err(PgError::new("42601", format!("syntax error in {}: \"{}\"", if self.query { "tsquery" } else { "tsvector" }, self.whole)))
    }

    /// gettoken_tsvector()
    pub fn next(&mut self) -> PgResult<Option<(String, Vec<Pos>)>> {
        #[derive(Clone, Copy, PartialEq)]
        enum S {
            Word,
            EndWord,
            NextChar,
            EndQuoted,
            PosInfo,
            InPosInfo,
            PosDelim,
            CharQuoted,
        }
        let mut word: Vec<u8> = Vec::new();
        let mut pos: Vec<Pos> = Vec::new();
        let (mut state, mut old) = (S::Word, S::EndWord);
        let done = |w: Vec<u8>, p| Ok(Some((String::from_utf8(w).expect("whole characters"), p)));
        loop {
            // (0: the end)
            let c = self.buf.get(self.at).copied().unwrap_or(0);
            let width = match c {
                0..0xc0 => 1,
                0xc0..0xe0 => 2,
                0xe0..0xf0 => 3,
                _ => 4,
            };
            let quote = !self.web && c == b'\'';
            let escape = !self.web && c == b'\\';
            let delim = self.query && is_operator(c) || self.web && c == b'"';
            match state {
                S::Word => {
                    if c == 0 {
                        return Ok(None);
                    } else if quote {
                        state = S::EndQuoted;
                    } else if escape {
                        (state, old) = (S::NextChar, S::EndWord);
                    } else if delim {
                        return self.syntax();
                    } else if !is_space(c) {
                        word.extend_from_slice(&self.buf[self.at..self.at + width]);
                        state = S::EndWord;
                    }
                }
                S::NextChar => {
                    if c == 0 {
                        return Err(PgError::new("42601", format!("there is no escaped character: \"{}\"", self.whole)));
                    }
                    word.extend_from_slice(&self.buf[self.at..self.at + width]);
                    state = old;
                }
                S::EndWord => {
                    if escape {
                        (state, old) = (S::NextChar, S::EndWord);
                    } else if is_space(c) || c == 0 || delim {
                        return if word.is_empty() { self.syntax() } else { done(word, pos) };
                    } else if c == b':' {
                        if word.is_empty() {
                            return self.syntax();
                        }
                        if self.query {
                            return done(word, pos);
                        }
                        state = S::InPosInfo;
                    } else {
                        word.extend_from_slice(&self.buf[self.at..self.at + width]);
                    }
                }
                S::EndQuoted => {
                    if quote {
                        state = S::CharQuoted;
                    } else if escape {
                        (state, old) = (S::NextChar, S::EndQuoted);
                    } else if c == 0 {
                        return self.syntax();
                    } else {
                        word.extend_from_slice(&self.buf[self.at..self.at + width]);
                    }
                }
                S::CharQuoted => {
                    if quote {
                        word.push(c);
                        state = S::EndQuoted;
                    } else {
                        if word.is_empty() {
                            return self.syntax();
                        }
                        if self.query {
                            return done(word, pos);
                        }
                        state = S::PosInfo;
                        continue;
                    }
                }
                S::PosInfo => {
                    if c != b':' {
                        return done(word, pos);
                    }
                    state = S::InPosInfo;
                }
                S::InPosInfo => {
                    if !c.is_ascii_digit() {
                        return self.syntax();
                    }
                    // (atoi())
                    let n = self.buf[self.at..].iter().take_while(|c| c.is_ascii_digit()).fold(0i64, |n, d| n.saturating_mul(10).saturating_add((d - b'0') as i64));
                    let p = make_pos(limit_pos(n as i32), 0);
                    if p == 0 {
                        return Err(PgError::new("42601", format!("wrong position info in tsvector: \"{}\"", self.whole)));
                    }
                    pos.push(p);
                    state = S::PosDelim;
                }
                S::PosDelim => {
                    let weight = match c {
                        b'a' | b'A' | b'*' => Some(3),
                        b'b' | b'B' => Some(2),
                        b'c' | b'C' => Some(1),
                        b'd' | b'D' => Some(0),
                        _ => None,
                    };
                    if c == b',' {
                        state = S::InPosInfo;
                    } else if let Some(w) = weight {
                        let p = pos.last_mut().expect("a position");
                        if weight_of(*p) != 0 {
                            return self.syntax();
                        }
                        *p = make_pos(pos_of(*p), w);
                    } else if is_space(c) || c == 0 {
                        return done(word, pos);
                    } else if !c.is_ascii_digit() {
                        return self.syntax();
                    }
                }
            }
            self.at += width;
        }
    }
}

/// uniquePos(): in order, each once with its highest weight
pub fn unique_pos(pos: &mut Vec<Pos>) {
    if pos.len() <= 1 {
        return;
    }
    // (of several at the last position, the first one counts)
    crate::tsearch::spell::pg_qsort(pos, &mut |a, b| pos_of(*a).cmp(&pos_of(*b)));
    let mut out: Vec<Pos> = vec![pos[0]];
    for &p in &pos[1..] {
        let last = out.last_mut().expect("the first");
        if pos_of(p) != pos_of(*last) {
            out.push(p);
            if out.len() >= MAXNUMPOS || pos_of(p) == MAXENTRYPOS - 1 {
                break;
            }
        } else if weight_of(p) > weight_of(*last) {
            *last = p;
        }
    }
    *pos = out;
}

/// tsvectorin()
pub fn tsvector_in(s: &str) -> PgResult<TsVector> {
    let mut words = Words::new(s, false, false);
    let mut all: Vec<(String, Vec<Pos>)> = Vec::new();
    let mut bytes = 0;
    while let Some((w, pos)) = words.next()? {
        if w.len() > MAXSTRLEN {
            return Err(word_too_long(w.len()));
        }
        if bytes > MAXSTRPOS {
            return Err(too_long(bytes));
        }
        bytes += w.len();
        all.push((w, pos));
    }
    // uniqueentry()
    crate::tsearch::spell::pg_qsort(&mut all, &mut |a, b| a.0.as_bytes().cmp(b.0.as_bytes()));
    let mut out = TsVector::default();
    let mut all = all.into_iter().peekable();
    while let Some((w, mut pos)) = all.next() {
        while let Some((_, more)) = all.next_if(|n| n.0 == w) {
            pos.extend(more);
        }
        unique_pos(&mut pos);
        out.push(&w, &pos);
    }
    out.fits()
}

pub fn quoted(out: &mut String, w: &str) {
    out.push('\'');
    for c in w.chars() {
        if matches!(c, '\'' | '\\') {
            out.push(c);
        }
        out.push(c);
    }
    out.push('\'');
}

/// tsvectorout()
pub fn tsvector_out(v: &TsVector) -> String {
    let mut out = String::with_capacity(v.text.len() + 4 * v.len() + 4 * v.pos.len());
    for (i, (w, pos)) in v.iter().enumerate() {
        if i > 0 {
            out.push(' ');
        }
        quoted(&mut out, w);
        for (j, &p) in pos.iter().enumerate() {
            out.push(if j == 0 { ':' } else { ',' });
            out.push_str(&pos_of(p).to_string());
            out.push_str(["", "C", "B", "A"][weight_of(p)]);
        }
    }
    out
}

/// tsvectorsend()
pub fn send(v: &TsVector) -> Vec<u8> {
    let mut out = (v.len() as i32).to_be_bytes().to_vec();
    for (w, pos) in v.iter() {
        out.extend_from_slice(w.as_bytes());
        out.push(0);
        out.extend_from_slice(&(pos.len() as u16).to_be_bytes());
        pos.iter().for_each(|p| out.extend_from_slice(&p.to_be_bytes()));
    }
    out
}

/// tsvectorrecv()
pub fn recv(b: &[u8]) -> PgResult<TsVector> {
    let bad = |m: &str| PgError::new("XX000", m.to_string());
    let short = || PgError::new("08P01", "insufficient data left in message");
    let n = i32::from_be_bytes(b.get(..4).ok_or_else(short)?.try_into().expect("four"));
    if n < 0 || n as usize > MAXSTRPOS {
        return Err(bad("invalid size of tsvector"));
    }
    let mut at = 4;
    let mut all: Vec<(String, Vec<Pos>)> = Vec::new();
    for _ in 0..n {
        let end = b[at..].iter().position(|c| *c == 0).ok_or_else(|| PgError::new("08P01", "invalid string in message"))?;
        let w = std::str::from_utf8(&b[at..at + end]).map_err(|_| PgError::new("22021", "invalid byte sequence for encoding \"UTF8\""))?;
        at += end + 1;
        let int2 = |at: &mut usize| -> PgResult<u16> {
            let v = b.get(*at..*at + 2).ok_or_else(short)?;
            *at += 2;
            Ok(u16::from_be_bytes([v[0], v[1]]))
        };
        let npos = int2(&mut at)? as usize;
        if w.is_empty() {
            return Err(bad("invalid tsvector: empty lexeme"));
        }
        if w.len() > MAXSTRLEN {
            return Err(bad("invalid tsvector: lexeme too long"));
        }
        if npos > MAXNUMPOS {
            return Err(bad("unexpected number of tsvector positions"));
        }
        let pos = (0..npos).map(|_| int2(&mut at)).collect::<PgResult<Vec<Pos>>>()?;
        if pos.windows(2).any(|p| pos_of(p[1]) <= pos_of(p[0])) {
            return Err(bad("position information is misordered"));
        }
        all.push((w.to_string(), pos));
    }
    if at != b.len() {
        return Err(PgError::new("08P01", "incorrect binary data format"));
    }
    all.sort_by(|a, b| a.0.as_bytes().cmp(b.0.as_bytes()));
    let mut out = TsVector::default();
    all.iter().for_each(|(w, p)| out.push(w, p));
    if out.data_size() > MAXSTRPOS {
        return Err(bad("invalid tsvector: maximum total lexeme length exceeded"));
    }
    Ok(out)
}

// ----------------------------------------------------------------------
// Does a tsvector match a tsquery?
// ----------------------------------------------------------------------

/// TSTernaryValue
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Match {
    No,
    Yes,
    Maybe,
}

/// ExecPhraseData: where an expression matches
#[derive(Debug, Clone, Default)]
pub struct Phrase {
    pub pos: Vec<Pos>,
    /// everywhere but there
    pub negate: bool,
    pub width: i32,
}

/// TSExecuteCallback: is the operand (the item of the query) there, and
/// where?
pub type Check<'a> = &'a mut dyn FnMut(usize, &Operand, Option<&mut Phrase>) -> Match;

pub const SKIP_NOT: u32 = 1;
pub const PHRASE_NO_POS: u32 = 2;

/// checkclass_str()
fn check_class(pos: &[Pos], val: &Operand, data: Option<&mut Phrase>) -> Match {
    let fits = |p: &&Pos| val.weight == 0 || val.weight & 1 << weight_of(**p) != 0;
    match data {
        // no positions: nothing is known of them
        Some(_) if pos.is_empty() => Match::Maybe,
        None if pos.is_empty() => Match::Yes,
        Some(d) => {
            d.pos = pos.iter().filter(fits).map(|p| pos_of(*p) as Pos).collect();
            if d.pos.is_empty() { Match::No } else { Match::Yes }
        }
        None if pos.iter().any(|p| fits(&p)) => Match::Yes,
        None => Match::No,
    }
}

/// checkcondition_str()
pub fn check_word(v: &TsVector, val: &Operand, mut data: Option<&mut Phrase>) -> Match {
    let (mut lo, mut hi) = (0, v.len());
    let mut mid = hi;
    let mut res = Match::No;
    while lo < hi {
        mid = lo + (hi - lo) / 2;
        match compare(&val.word, v.word(mid), false) {
            Ordering::Equal => {
                res = check_class(v.positions(mid), val, data.as_deref_mut());
                break;
            }
            Ordering::Greater => lo = mid + 1,
            Ordering::Less => hi = mid,
        }
    }
    if !val.prefix || (res == Match::Yes && data.is_none()) {
        return res;
    }
    if lo >= hi {
        mid = hi;
    }
    res = Match::No;
    let mut all: Vec<Pos> = Vec::new();
    while (res != Match::Yes || data.is_some()) && mid < v.len() && compare(&val.word, v.word(mid), true).is_eq() {
        let sub = match &data {
            Some(_) => {
                let mut one = Phrase::default();
                let sub = check_class(v.positions(mid), val, Some(&mut one));
                all.extend(one.pos);
                sub
            }
            None => check_class(v.positions(mid), val, None),
        };
        if data.is_some() {
            if sub == Match::Maybe {
                res = Match::Maybe;
                all.clear();
                break;
            }
        } else if sub == Match::Yes || (sub != Match::No && res == Match::No) {
            res = sub;
        }
        mid += 1;
    }
    if let Some(d) = data {
        d.pos.clear();
        if !all.is_empty() {
            all.sort_by_key(|p| pos_of(*p));
            all.dedup_by_key(|p| pos_of(*p));
            d.pos = all;
            res = Match::Yes;
        }
    }
    res
}

const L_ONLY: u8 = 1;
const R_ONLY: u8 = 2;
const BOTH: u8 = 4;

/// TS_phrase_output()
fn phrase_output(mut data: Option<&mut Phrase>, l: &Phrase, r: &Phrase, emit: u8, loff: i32, roff: i32) -> Match {
    let (mut i, mut j) = (0, 0);
    while i < l.pos.len() || j < r.pos.len() {
        let lpos = match l.pos.get(i) {
            Some(p) => pos_of(*p) + loff,
            None if emit & R_ONLY == 0 => break,
            None => i32::MAX,
        };
        let rpos = match r.pos.get(j) {
            Some(p) => pos_of(*p) + roff,
            None if emit & L_ONLY == 0 => break,
            None => i32::MAX,
        };
        let (what, at) = match lpos.cmp(&rpos) {
            Ordering::Less => {
                i += 1;
                (L_ONLY, lpos)
            }
            Ordering::Equal => {
                i += 1;
                j += 1;
                (BOTH, rpos)
            }
            Ordering::Greater => {
                j += 1;
                (R_ONLY, rpos)
            }
        };
        if emit & what != 0 && at > 0 {
            match &mut data {
                Some(d) => d.pos.push(at as Pos),
                None => return Match::Yes,
            }
        }
    }
    if data.is_some_and(|d| !d.pos.is_empty()) { Match::Yes } else { Match::No }
}

/// TS_phrase_execute()
fn phrase_execute(q: &[Item], at: usize, flags: u32, check: Check, mut data: Option<&mut Phrase>) -> PgResult<Match> {
    crate::stack::check_stack_depth()?;
    let (oper, distance, left) = match &q[at] {
        Item::Val(v) => return Ok(check(at, v, data)),
        Item::Op { oper, distance, left } => (*oper, *distance as i32, at + *left as usize),
        Item::Stop => return Ok(Match::No),
    };
    if oper == Item::NOT {
        let d = data.as_deref_mut().expect("NOT is below another operator");
        if flags & SKIP_NOT != 0 {
            d.negate = true;
            return Ok(Match::Yes);
        }
        return Ok(match phrase_execute(q, at + 1, flags, check, Some(&mut *d))? {
            Match::No => {
                d.negate = true;
                Match::Yes
            }
            Match::Yes if !d.pos.is_empty() => {
                d.negate = !d.negate;
                Match::Yes
            }
            Match::Yes => {
                d.negate = false;
                Match::No
            }
            Match::Maybe => Match::Maybe,
        });
    }
    let (mut l, mut r) = (Phrase::default(), Phrase::default());
    let lmatch = phrase_execute(q, left, flags, &mut *check, Some(&mut l))?;
    if oper == Item::OR {
        let rmatch = phrase_execute(q, at + 1, flags, check, Some(&mut r))?;
        if lmatch == Match::No && rmatch == Match::No {
            return Ok(Match::No);
        }
        if lmatch == Match::Maybe || rmatch == Match::Maybe {
            return Ok(Match::Maybe);
        }
        if lmatch == Match::No {
            l.width = 0;
        }
        if rmatch == Match::No {
            r.width = 0;
        }
        let most = l.width.max(r.width);
        let (loff, roff) = (most - l.width, most - r.width);
        if let Some(d) = &mut data {
            d.width = most;
        }
        let emit = match (l.negate, r.negate) {
            (true, true) => BOTH,
            (true, false) => L_ONLY,
            (false, true) => R_ONLY,
            (false, false) => return Ok(phrase_output(data, &l, &r, BOTH | L_ONLY | R_ONLY, loff, roff)),
        };
        phrase_output(data.as_deref_mut(), &l, &r, emit, loff, roff);
        if let Some(d) = data {
            d.negate = true;
        }
        return Ok(Match::Yes);
    }
    if lmatch == Match::No {
        return Ok(Match::No);
    }
    let rmatch = phrase_execute(q, at + 1, flags, check, Some(&mut r))?;
    if rmatch == Match::No {
        return Ok(Match::No);
    }
    if lmatch == Match::Maybe || rmatch == Match::Maybe {
        return Ok(Match::Maybe);
    }
    let (loff, roff);
    if oper == Item::PHRASE {
        (loff, roff) = (distance + r.width, 0);
        if let Some(d) = &mut data {
            d.width = distance + l.width + r.width;
        }
    } else {
        let most = l.width.max(r.width);
        (loff, roff) = (most - l.width, most - r.width);
        if let Some(d) = &mut data {
            d.width = most;
        }
    }
    Ok(match (l.negate, r.negate) {
        (true, true) => {
            phrase_output(data.as_deref_mut(), &l, &r, BOTH | L_ONLY | R_ONLY, loff, roff);
            if let Some(d) = data {
                d.negate = true;
            }
            Match::Yes
        }
        (true, false) => phrase_output(data, &l, &r, R_ONLY, loff, roff),
        (false, true) => phrase_output(data, &l, &r, L_ONLY, loff, roff),
        (false, false) => phrase_output(data, &l, &r, BOTH, loff, roff),
    })
}

/// TS_execute_recurse()
pub fn execute(q: &[Item], at: usize, flags: u32, check: Check) -> PgResult<Match> {
    crate::stack::check_stack_depth()?;
    let (oper, left) = match &q[at] {
        Item::Val(v) => return Ok(check(at, v, None)),
        Item::Op { oper, left, .. } => (*oper, at + *left as usize),
        Item::Stop => return Ok(Match::No),
    };
    Ok(match oper {
        Item::NOT if flags & SKIP_NOT != 0 => Match::Yes,
        Item::NOT => match execute(q, at + 1, flags, check)? {
            Match::No => Match::Yes,
            Match::Yes => Match::No,
            Match::Maybe => Match::Maybe,
        },
        Item::AND => match execute(q, left, flags, &mut *check)? {
            Match::No => Match::No,
            l => match execute(q, at + 1, flags, check)? {
                Match::Yes => l,
                r => r,
            },
        },
        Item::OR => match execute(q, left, flags, &mut *check)? {
            Match::Yes => Match::Yes,
            l => match execute(q, at + 1, flags, check)? {
                Match::No => l,
                r => r,
            },
        },
        _ => match phrase_execute(q, at, flags, check, None)? {
            Match::Maybe if flags & PHRASE_NO_POS == 0 => Match::No,
            m => m,
        },
    })
}

/// TS_execute_locations(): where the parts of the query match
pub fn locations(q: &[Item], at: usize, check: Check) -> PgResult<Option<Vec<Phrase>>> {
    crate::stack::check_stack_depth()?;
    let (oper, left) = match &q[at] {
        Item::Val(v) => {
            let mut d = Phrase::default();
            return Ok((check(at, v, Some(&mut d)) == Match::Yes).then(|| vec![d]));
        }
        Item::Op { oper, left, .. } => (*oper, at + *left as usize),
        Item::Stop => return Ok(None),
    };
    Ok(match oper {
        Item::NOT => locations(q, at + 1, check)?.is_none().then(Vec::new),
        Item::AND => match locations(q, left, &mut *check)? {
            None => None,
            Some(mut l) => locations(q, at + 1, check)?.map(|r| {
                l.extend(r);
                l
            }),
        },
        Item::OR => match (locations(q, left, &mut *check)?, locations(q, at + 1, check)?) {
            (None, None) => None,
            (l, r) => {
                let (l, r) = (l.unwrap_or_default(), r.unwrap_or_default());
                Some(if l.is_empty() {
                    r
                } else if r.is_empty() {
                    l
                } else {
                    let mut out = Vec::new();
                    for a in &l {
                        for b in &r {
                            let mut d = Phrase { width: a.width.max(b.width), ..Phrase::default() };
                            phrase_output(Some(&mut d), a, b, BOTH | L_ONLY | R_ONLY, 0, 0);
                            out.push(d);
                        }
                    }
                    out
                })
            }
        },
        _ => {
            let mut d = Phrase::default();
            (phrase_execute(q, at, 0, check, Some(&mut d))? == Match::Yes).then(|| if d.negate { vec![] } else { vec![d] })
        }
    })
}

/// ts_match_vq()
pub fn matches(v: &TsVector, q: &TsQuery) -> PgResult<bool> {
    if q.items.is_empty() {
        return Ok(false);
    }
    Ok(execute(&q.items, 0, 0, &mut |_, val, data| check_word(v, val, data))? != Match::No)
}

// ----------------------------------------------------------------------
// Functions
// ----------------------------------------------------------------------

/// parse_weight()
pub fn parse_weight(c: &Datum) -> PgResult<u16> {
    let s = c.to_text().unwrap_or_default();
    Ok(match s.bytes().next().unwrap_or(0) {
        b'A' | b'a' => 3,
        b'B' | b'b' => 2,
        b'C' | b'c' => 1,
        b'D' | b'd' => 0,
        c @ b' '..0x7f => return Err(PgError::new("22023", format!("unrecognized weight: \"{}\"", c as char))),
        c => return Err(PgError::new("22023", format!("unrecognized weight: \"\\{c:03o}\""))),
    })
}

fn items(d: &Datum) -> &[Datum] {
    if let Datum::Array(a) = d { &a.items } else { &[] }
}

/// The same with other positions; None: without the lexeme
fn changed(v: &TsVector, f: &mut dyn FnMut(usize, &str, &[Pos]) -> Option<Vec<Pos>>) -> TsVector {
    let mut out = TsVector::default();
    for (i, (w, p)) in v.iter().enumerate() {
        if let Some(p) = f(i, w, p) {
            out.push(w, &p);
        }
    }
    out
}

pub fn strip(v: &TsVector) -> TsVector {
    changed(v, &mut |_, _, _| Some(vec![]))
}

/// tsvector_setweight() and tsvector_setweight_by_filter()
pub fn set_weight(v: &TsVector, weight: &Datum, only: Option<&Datum>) -> PgResult<TsVector> {
    let w = parse_weight(weight)?;
    let which: Option<Vec<usize>> = only.map(|l| items(l).iter().filter_map(|d| if let Datum::Text(s) = d { v.find(s) } else { None }).collect());
    Ok(changed(v, &mut |i, _, p| Some(if which.as_ref().is_none_or(|l| l.contains(&i)) { p.iter().map(|p| make_pos(pos_of(*p), w)).collect() } else { p.to_vec() })))
}

/// tsvector_delete_str() and tsvector_delete_arr()
pub fn delete(v: &TsVector, what: &Datum) -> TsVector {
    let find = |d: &Datum| if let Datum::Text(s) = d { v.find(s) } else { None };
    let gone: Vec<usize> = if let Datum::Array(a) = what { a.items.iter().filter_map(find).collect() } else { find(what).into_iter().collect() };
    changed(v, &mut |i, _, p| (!gone.contains(&i)).then(|| p.to_vec()))
}

/// tsvector_to_array()
pub fn to_array(v: &TsVector) -> Datum {
    ArrayVal::new(v.iter().map(|(w, _)| Datum::Text(w.into())).collect(), &DataType::Text)
}

/// array_to_tsvector()
pub fn from_array(a: &Datum) -> PgResult<TsVector> {
    let mut words = Vec::new();
    for d in items(a) {
        let Datum::Text(s) = d else { return Err(PgError::new("22004", "lexeme array may not contain nulls")) };
        if s.is_empty() {
            return Err(PgError::new("2200F", "lexeme array may not contain empty strings"));
        }
        if s.len() > MAXSTRLEN {
            return Err(word_too_long(s.len()));
        }
        words.push(s.as_str());
    }
    words.sort_by(|a, b| a.as_bytes().cmp(b.as_bytes()));
    words.dedup();
    let mut out = TsVector::default();
    words.iter().for_each(|w| out.push(w, &[]));
    out.fits()
}

/// tsvector_filter()
pub fn filter(v: &TsVector, weights: &Datum) -> PgResult<TsVector> {
    let mut mask = 0;
    for w in items(weights) {
        if w.is_null() {
            return Err(PgError::new("22004", "weight array may not contain nulls"));
        }
        mask |= 1 << parse_weight(w)?;
    }
    Ok(changed(v, &mut |_, _, p| {
        let p: Vec<Pos> = p.iter().copied().filter(|p| mask & 1 << weight_of(*p) != 0).collect();
        (!p.is_empty()).then_some(p)
    }))
}

/// tsvector_concat()
pub fn concat(a: &TsVector, b: &TsVector) -> PgResult<TsVector> {
    let most = a.pos.iter().map(|p| pos_of(*p)).max().unwrap_or(0);
    // add_pos()
    let add = |mut out: Vec<Pos>, more: &[Pos]| {
        for &p in more {
            if out.len() >= MAXNUMPOS || out.last().is_some_and(|l| pos_of(*l) == MAXENTRYPOS - 1) {
                break;
            }
            out.push(make_pos(limit_pos(pos_of(p) + most), weight_of(p) as u16));
        }
        out
    };
    let mut out = TsVector::default();
    let (mut i, mut j) = (0, 0);
    while i < a.len() || j < b.len() {
        let c = if i == a.len() {
            Ordering::Greater
        } else if j == b.len() {
            Ordering::Less
        } else {
            compare(a.word(i), b.word(j), false)
        };
        match c {
            Ordering::Less => out.push(a.word(i), a.positions(i)),
            Ordering::Greater => out.push(b.word(j), &add(vec![], b.positions(j))),
            Ordering::Equal => out.push(a.word(i), &add(a.positions(i).to_vec(), b.positions(j))),
        }
        i += usize::from(c.is_le());
        j += usize::from(c.is_ge());
    }
    out.fits()
}

/// tsvector_unnest()
pub fn unnest(v: &TsVector) -> Vec<Vec<Datum>> {
    v.iter()
        .map(|(w, p)| {
            let list = |f: &dyn Fn(Pos) -> Datum, ty| if p.is_empty() { Datum::Null } else { ArrayVal::new(p.iter().map(|p| f(*p)).collect(), &ty) };
            vec![Datum::Text(w.into()), list(&|p| Datum::Int2(pos_of(p) as i16), DataType::Int2), list(&|p| Datum::Text(["D", "C", "B", "A"][weight_of(p)].into()), DataType::Text)]
        })
        .collect()
}

/// ts_accum(): the statistics of ts_stat(), in the order of the lexemes
#[derive(Default)]
pub struct Stat(std::collections::BTreeMap<Vec<u8>, (i32, i32)>);

impl Stat {
    /// `weights`: which ones count (0: all)
    pub fn add(&mut self, v: &TsVector, weights: u8) {
        for (w, p) in v.iter() {
            let n = match weights {
                0 => p.len().max(1),
                m => p.iter().filter(|p| m & 1 << weight_of(**p) != 0).count(),
            };
            if n > 0 {
                let e = self.0.entry(w.as_bytes().to_vec()).or_default();
                e.0 += 1;
                e.1 += n as i32;
            }
        }
    }
    pub fn rows(self) -> Vec<Vec<Datum>> {
        self.0.into_iter().map(|(w, (d, n))| vec![Datum::Text(String::from_utf8(w).expect("a lexeme")), Datum::Int4(d), Datum::Int4(n)]).collect()
    }
    /// The weights of ts_stat()'s second argument
    pub fn weights(s: &str) -> u8 {
        s.bytes().fold(0, |m, c| m | [0, 1 << 3, 1 << 2, 1 << 1, 1][b"ABCD".iter().position(|w| *w == c.to_ascii_uppercase()).map_or(0, |i| i + 1)])
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum VectorOp {
    Compare(crate::plan::CmpOp),
    Cmp,
    Strip,
    Length,
    SetWeight,
    Delete,
    ToArray,
    FromArray,
    Filter,
    Concat,
    /// vector @@ query, query @@ vector
    MatchVq,
    MatchQv,
    /// ts_rank(), ts_rank_cd(); are the first argument weights?
    Rank { cover: bool, weights: bool },
}

pub fn call(op: VectorOp, a: &[Datum]) -> PgResult<Datum> {
    use VectorOp as V;
    if a.iter().any(Datum::is_null) {
        return Ok(Datum::Null);
    }
    let bad = || PgError::new("XX000", "tsvector argument expected");
    let vector = |i: usize| if let Some(Datum::TsVector(v)) = a.get(i) { Ok(v) } else { Err(bad()) };
    let query = |i: usize| if let Some(Datum::TsQuery(q)) = a.get(i) { Ok(q) } else { Err(bad()) };
    Ok(match op {
        V::Compare(c) => Datum::Bool(c.holds(cmp(vector(0)?, vector(1)?))),
        V::Cmp => Datum::Int4(cmp(vector(0)?, vector(1)?) as i32),
        V::Strip => datum(strip(vector(0)?)),
        V::Length => Datum::Int4(vector(0)?.len() as i32),
        V::SetWeight => datum(set_weight(vector(0)?, &a[1], a.get(2))?),
        V::Delete => datum(delete(vector(0)?, &a[1])),
        V::ToArray => to_array(vector(0)?),
        V::FromArray => datum(from_array(&a[0])?),
        V::Filter => datum(filter(vector(0)?, &a[1])?),
        V::Concat => datum(concat(vector(0)?, vector(1)?)?),
        V::MatchVq => Datum::Bool(matches(vector(0)?, query(1)?)?),
        V::MatchQv => Datum::Bool(matches(vector(1)?, query(0)?)?),
        V::Rank { cover, weights } => {
            let w = usize::from(weights);
            let given = weights.then(|| crate::adt::tsrank::weights(&a[0])).transpose()?;
            let method = a.get(w + 2).and_then(Datum::as_i64).unwrap_or(0) as i32;
            Datum::Float4(crate::adt::tsrank::rank(given, vector(w)?, query(w + 1)?, method, cover)?)
        }
    })
}
