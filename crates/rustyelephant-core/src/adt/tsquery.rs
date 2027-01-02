//! The type tsquery: a port of src/backend/utils/adt/tsquery.c,
//! tsquery_cleanup.c, tsquery_op.c, tsquery_util.c and tsquery_rewrite.c
//! (PostgreSQL 19.0).
//!
//! Portions Copyright (c) 1996-2026, PostgreSQL Global Development Group
//! Portions Copyright (c) 1994, Regents of the University of California

use crate::adt::tsvector::{MAXENTRYPOS, MAXSTRLEN, MAXSTRPOS, Words, is_operator, is_space, quoted};
use crate::error::{PgError, PgResult};
use crate::stack::check_stack_depth;
use crate::types::Datum;
use std::cmp::Ordering;
use std::sync::Arc;

/// QueryOperand
#[derive(Debug, Clone, PartialEq)]
pub struct Operand {
    pub word: String,
    /// which weights (0: any); A is the highest bit
    pub weight: u8,
    pub prefix: bool,
    pub crc: i32,
}

impl Operand {
    pub fn new(word: &str, weight: u8, prefix: bool) -> Operand {
        Operand { word: word.to_string(), weight, prefix, crc: legacy_crc32(word.as_bytes()) as i32 }
    }
}

/// QueryItem: the operators come before their operands, the right one first
#[derive(Debug, Clone, PartialEq)]
pub enum Item {
    Val(Operand),
    /// `left`: where the left operand is, from here
    Op { oper: u8, distance: i16, left: u32 },
    /// a stop word, only while a query is made
    Stop,
}

impl Item {
    pub const NOT: u8 = 1;
    pub const AND: u8 = 2;
    pub const OR: u8 = 3;
    pub const PHRASE: u8 = 4;
}

/// OP_PRIORITY()
fn priority(oper: u8) -> i32 {
    [4, 2, 1, 3][oper as usize - 1]
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct TsQuery {
    pub items: Vec<Item>,
}

/// COMP_LEGACY_CRC32()
pub fn legacy_crc32(b: &[u8]) -> u32 {
    static TABLE: std::sync::OnceLock<[u32; 256]> = std::sync::OnceLock::new();
    let t = TABLE.get_or_init(|| std::array::from_fn(|i| (0..8).fold(i as u32, |c, _| if c & 1 == 1 { c >> 1 ^ 0xEDB8_8320 } else { c >> 1 })));
    !b.iter().fold(!0u32, |c, x| t[((c >> 24) as u8 ^ x) as usize] ^ (c << 8))
}

pub fn datum(items: Vec<Item>) -> Datum {
    Datum::TsQuery(Arc::new(TsQuery { items }))
}

fn internal(m: &str) -> PgError {
    PgError::new("XX000", m.to_string())
}

/// findoprnd(): fill in where the left operands are. Are there stop words?
fn find_operands(items: &mut [Item]) -> PgResult<bool> {
    fn one(items: &mut [Item], pos: &mut usize, stops: &mut bool) -> PgResult<()> {
        check_stack_depth()?;
        let at = *pos;
        *pos += 1;
        match items.get(at) {
            None => return Err(internal("malformed tsquery: operand not found")),
            Some(Item::Val(_)) => {}
            Some(Item::Stop) => *stops = true,
            Some(Item::Op { oper, .. }) => {
                let not = *oper == Item::NOT;
                one(items, pos, stops)?;
                let next = if not { 1 } else { (*pos - at) as u32 };
                if let Item::Op { left, .. } = &mut items[at] {
                    *left = next;
                }
                if !not {
                    one(items, pos, stops)?;
                }
            }
        }
        Ok(())
    }
    let (mut pos, mut stops) = (0, false);
    one(items, &mut pos, &mut stops)?;
    if pos != items.len() {
        return Err(internal("malformed tsquery: extra nodes"));
    }
    Ok(stops)
}

// ----------------------------------------------------------------------
// The parser
// ----------------------------------------------------------------------

/// P_TSQ_PLAIN and P_TSQ_WEB
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Syntax {
    Standard,
    Plain,
    Web,
}

/// What a lexeme of the text is made to (PushFunction)
pub type Push<'a> = &'a mut dyn FnMut(&mut Builder, &str, u8, bool) -> PgResult<()>;

/// The items so far, the last one first
pub struct Builder {
    items: Vec<Item>,
    whole: String,
}

impl Builder {
    pub fn operator(&mut self, oper: u8, distance: i16) {
        self.items.push(Item::Op { oper, distance: if oper == Item::PHRASE { distance } else { 0 }, left: 0 });
    }
    pub fn stop(&mut self) {
        self.items.push(Item::Stop);
    }
    /// pushValue()
    pub fn value(&mut self, word: &str, weight: u8, prefix: bool) -> PgResult<()> {
        if word.len() > MAXSTRLEN {
            return Err(PgError::new("54000", format!("word is too long in tsquery: \"{}\"", self.whole)));
        }
        self.items.push(Item::Val(Operand::new(word, weight, prefix)));
        Ok(())
    }
}

#[derive(PartialEq, Clone, Copy)]
enum Wait {
    Operand,
    Operator,
    FirstOperand,
}

enum Token {
    End,
    Err,
    Val(String, u8, bool),
    Op(u8, i16),
    Open,
    Close,
}

struct Parser<'a> {
    whole: &'a str,
    buf: &'a [u8],
    at: usize,
    count: i32,
    state: Wait,
    words: Words<'a>,
    syntax: Syntax,
    out: Builder,
}

impl Parser<'_> {
    fn c(&self) -> u8 {
        self.buf.get(self.at).copied().unwrap_or(0)
    }
    /// To the next character
    fn skip(&mut self) {
        self.at += 1;
        while self.buf.get(self.at).is_some_and(|b| b & 0xc0 == 0x80) {
            self.at += 1;
        }
    }
    fn word(&mut self) -> PgResult<Option<String>> {
        self.words.at = self.at;
        let w = self.words.next()?;
        if w.is_some() {
            self.at = self.words.at;
        }
        Ok(w.map(|w| w.0))
    }

    /// get_modifiers()
    fn modifiers(&mut self) -> (u8, bool) {
        let (mut weight, mut prefix) = (0, false);
        if self.c() != b':' {
            return (0, false);
        }
        self.at += 1;
        loop {
            match self.c() {
                b'a' | b'A' => weight |= 1 << 3,
                b'b' | b'B' => weight |= 1 << 2,
                b'c' | b'C' => weight |= 1 << 1,
                b'd' | b'D' => weight |= 1,
                b'*' => prefix = true,
                _ => return (weight, prefix),
            }
            self.at += 1;
        }
    }

    /// parse_phrase_operator()
    fn phrase_operator(&mut self) -> PgResult<Option<i16>> {
        let rest = &self.buf[self.at..];
        if rest.first() != Some(&b'<') {
            return Ok(None);
        }
        let digits = rest[1..].iter().take_while(|c| c.is_ascii_digit()).count();
        let (n, len) = if digits > 0 {
            (std::str::from_utf8(&rest[1..=digits]).expect("digits").parse::<i64>().unwrap_or(i64::MAX), digits)
        } else if rest.get(1) == Some(&b'-') {
            (1, 1)
        } else {
            return Ok(None);
        };
        if n > MAXENTRYPOS as i64 {
            return Err(bad_distance());
        }
        // (and there has to be something after it)
        if rest.get(1 + len) != Some(&b'>') || rest.len() == 2 + len {
            return Ok(None);
        }
        self.at += 2 + len;
        Ok(Some(n as i16))
    }

    /// parse_or_operator()
    fn or_operator(&mut self) -> bool {
        let rest = &self.whole[self.at..];
        let Some(tail) = rest.get(2..).filter(|_| rest[..2].eq_ignore_ascii_case("or")) else { return false };
        // it shouldn't be a part of any word
        if tail.chars().next().is_none_or(|c| matches!(c, '-' | '_') || crate::adt::ctype::is_alnum(c)) {
            return false;
        }
        // (the first character after it is not looked at)
        if tail.chars().skip(1).all(|c| c.is_ascii() && is_space(c as u8)) {
            return false;
        }
        self.at += 2;
        true
    }

    fn token(&mut self) -> PgResult<Token> {
        match self.syntax {
            Syntax::Standard => self.standard(),
            Syntax::Web => self.web(),
            // gettoken_query_plain()
            Syntax::Plain if self.at >= self.buf.len() => Ok(Token::End),
            Syntax::Plain => {
                self.at = self.buf.len();
                self.count += 1;
                Ok(Token::Val(self.whole.to_string(), 0, false))
            }
        }
    }

    /// gettoken_query_standard()
    fn standard(&mut self) -> PgResult<Token> {
        loop {
            let c = self.c();
            if self.state != Wait::Operator {
                match c {
                    b'!' => {
                        self.at += 1;
                        self.state = Wait::Operand;
                        return Ok(Token::Op(Item::NOT, 0));
                    }
                    b'(' => {
                        self.at += 1;
                        self.state = Wait::Operand;
                        self.count += 1;
                        return Ok(Token::Open);
                    }
                    b':' => return Ok(Token::Err),
                    c if !is_space(c) => {
                        return match self.word()? {
                            Some(w) => {
                                let (weight, prefix) = self.modifiers();
                                self.state = Wait::Operator;
                                Ok(Token::Val(w, weight, prefix))
                            }
                            None if self.state == Wait::FirstOperand => Ok(Token::End),
                            None => Err(PgError::new("42601", format!("no operand in tsquery: \"{}\"", self.whole))),
                        };
                    }
                    _ => {}
                }
            } else {
                match c {
                    b'&' | b'|' => {
                        self.at += 1;
                        self.state = Wait::Operand;
                        return Ok(Token::Op(if c == b'&' { Item::AND } else { Item::OR }, 0));
                    }
                    b')' => {
                        self.at += 1;
                        self.count -= 1;
                        return Ok(if self.count < 0 { Token::Err } else { Token::Close });
                    }
                    0 => return Ok(if self.count != 0 { Token::Err } else { Token::End }),
                    c => {
                        if let Some(d) = self.phrase_operator()? {
                            self.state = Wait::Operand;
                            return Ok(Token::Op(Item::PHRASE, d));
                        }
                        if !is_space(c) {
                            return Ok(Token::Err);
                        }
                    }
                }
            }
            self.skip();
        }
    }

    /// gettoken_query_websearch()
    fn web(&mut self) -> PgResult<Token> {
        loop {
            let c = self.c();
            if self.state != Wait::Operator {
                if c == b'-' {
                    self.at += 1;
                    self.state = Wait::Operand;
                    return Ok(Token::Op(Item::NOT, 0));
                } else if c == b'"' {
                    self.at += 1;
                    let start = self.at;
                    while self.at < self.buf.len() && self.c() != b'"' {
                        self.at += 1;
                    }
                    let w = self.whole[start..self.at].to_string();
                    if self.at < self.buf.len() {
                        self.at += 1;
                    }
                    self.state = Wait::Operator;
                    self.count += 1;
                    return Ok(Token::Val(w, 0, false));
                } else if is_operator(c) {
                    self.at += 1;
                    self.state = Wait::Operand;
                    continue;
                } else if !is_space(c) {
                    return Ok(match self.word()? {
                        Some(w) => {
                            self.state = Wait::Operator;
                            Token::Val(w, 0, false)
                        }
                        None => {
                            if self.state != Wait::FirstOperand {
                                self.out.stop();
                            }
                            Token::End
                        }
                    });
                }
            } else if c == 0 {
                return Ok(Token::End);
            } else if self.or_operator() {
                self.state = Wait::Operand;
                return Ok(Token::Op(Item::OR, 0));
            } else if is_operator(c) {
                self.at += 1;
                continue;
            } else if !is_space(c) {
                self.state = Wait::Operand;
                return Ok(Token::Op(Item::AND, 0));
            }
            self.skip();
        }
    }

    /// makepol()
    fn polish(&mut self, push: Push) -> PgResult<()> {
        check_stack_depth()?;
        let mut stack: Vec<(u8, i16)> = Vec::new();
        // cleanOpStack()
        fn clean(out: &mut Builder, stack: &mut Vec<(u8, i16)>, op: u8) {
            while let Some(&(top, d)) = stack.last() {
                let (a, b) = (priority(op), priority(top));
                if (op != Item::NOT && a > b) || (op == Item::NOT && a >= b) {
                    break;
                }
                stack.pop();
                out.operator(top, d);
            }
        }
        loop {
            match self.token()? {
                Token::End => break,
                Token::Val(w, weight, prefix) => push(&mut self.out, &w, weight, prefix)?,
                Token::Op(op, d) => {
                    clean(&mut self.out, &mut stack, op);
                    if stack.len() >= 32 {
                        return Err(PgError::new("54000", "tsquery is too complex"));
                    }
                    stack.push((op, d));
                }
                Token::Open => self.polish(push)?,
                Token::Close => {
                    clean(&mut self.out, &mut stack, Item::OR);
                    return Ok(());
                }
                Token::Err => return Err(PgError::new("42601", format!("syntax error in tsquery: \"{}\"", self.whole))),
            }
        }
        clean(&mut self.out, &mut stack, Item::OR);
        Ok(())
    }
}

fn bad_distance() -> PgError {
    PgError::new("22023", format!("distance in phrase operator must be an integer value between zero and {MAXENTRYPOS} inclusive"))
}

/// parse_tsquery(). `notices`: what is said about queries without lexemes
pub fn parse(s: &str, syntax: Syntax, push: Push, notices: &mut Vec<String>) -> PgResult<Vec<Item>> {
    let out = Builder { items: vec![], whole: s.to_string() };
    let mut p = Parser { whole: s, buf: s.as_bytes(), at: 0, count: 0, state: Wait::FirstOperand, words: Words::new(s, true, syntax == Syntax::Web), syntax, out };
    p.polish(push)?;
    let mut items = p.out.items;
    if items.is_empty() {
        notices.push(format!("text-search query doesn't contain lexemes: \"{s}\""));
        return Ok(items);
    }
    items.reverse();
    if find_operands(&mut items)? {
        items = without_stops(&items)?;
        if items.is_empty() {
            notices.push("text-search query contains only stop words or doesn't contain lexemes, ignored".into());
        }
    }
    Ok(items)
}

/// tsqueryin()
pub fn tsquery_in(s: &str, notices: &mut Vec<String>) -> PgResult<Datum> {
    parse(s, Syntax::Standard, &mut |b, w, weight, prefix| b.value(w, weight, prefix), notices).map(datum)
}

/// infix()
fn infix(q: &[Item], at: &mut usize, parent: i32, right_phrase: bool, out: &mut String) -> PgResult<()> {
    check_stack_depth()?;
    let item = &q[*at];
    *at += 1;
    match item {
        Item::Val(v) => {
            quoted(out, &v.word);
            if v.weight != 0 || v.prefix {
                out.push(':');
                if v.prefix {
                    out.push('*');
                }
                for (bit, c) in [(3, 'A'), (2, 'B'), (1, 'C'), (0, 'D')] {
                    if v.weight & 1 << bit != 0 {
                        out.push(c);
                    }
                }
            }
        }
        Item::Op { oper: Item::NOT, .. } => {
            let p = priority(Item::NOT);
            if p < parent {
                out.push_str("( ");
            }
            out.push('!');
            infix(q, at, p, false, out)?;
            if p < parent {
                out.push_str(" )");
            }
        }
        Item::Op { oper, distance, .. } => {
            let p = priority(*oper);
            let parens = p < parent || (*oper == Item::PHRASE && right_phrase);
            if parens {
                out.push_str("( ");
            }
            // the right operand comes first
            let mut right = String::new();
            infix(q, at, p, *oper == Item::PHRASE, &mut right)?;
            infix(q, at, p, false, out)?;
            match *oper {
                Item::OR => out.push_str(" | "),
                Item::AND => out.push_str(" & "),
                _ if *distance != 1 => out.push_str(&format!(" <{distance}> ")),
                _ => out.push_str(" <-> "),
            }
            out.push_str(&right);
            if parens {
                out.push_str(" )");
            }
        }
        Item::Stop => {}
    }
    Ok(())
}

pub fn text(q: &[Item]) -> PgResult<String> {
    let mut out = String::new();
    if !q.is_empty() {
        infix(q, &mut 0, -1, false, &mut out)?;
    }
    Ok(out)
}

impl TsQuery {
    /// The bytes of the words, in PostgreSQL's layout
    fn words(&self) -> usize {
        self.items.iter().map(|i| if let Item::Val(v) = i { v.word.len() + 1 } else { 0 }).sum()
    }
    /// VARSIZE()
    pub fn size(&self) -> usize {
        8 + 12 * self.items.len() + self.words()
    }
}

/// tsquerysend(), also what is stored
pub fn send(q: &TsQuery) -> PgResult<Vec<u8>> {
    write(q, crate::encoding::to_client)
}

/// The same as the server keeps it
pub fn pack(q: &TsQuery) -> Vec<u8> {
    write(q, |s| Ok(s.as_bytes().into())).expect("nothing is converted")
}

fn write(q: &TsQuery, text: impl for<'a> Fn(&'a str) -> PgResult<std::borrow::Cow<'a, [u8]>>) -> PgResult<Vec<u8>> {
    let mut out = (q.items.len() as i32).to_be_bytes().to_vec();
    for i in &q.items {
        match i {
            Item::Val(v) => {
                out.extend_from_slice(&[1, v.weight, u8::from(v.prefix)]);
                out.extend_from_slice(&text(&v.word)?);
                out.push(0);
            }
            Item::Op { oper, distance, .. } => {
                out.extend_from_slice(&[2, *oper]);
                if *oper == Item::PHRASE {
                    out.extend_from_slice(&distance.to_be_bytes());
                }
            }
            Item::Stop => {}
        }
    }
    Ok(out)
}

/// tsqueryrecv()
pub fn recv(b: &[u8]) -> PgResult<TsQuery> {
    read(b, |w| crate::encoding::from_client(w).map(|w| w.into_owned()))
}

pub fn unpack(b: &[u8]) -> PgResult<TsQuery> {
    read(b, |w| crate::encoding::to_utf8(crate::encoding::UTF8, w))
}

fn read(b: &[u8], text: impl Fn(&[u8]) -> PgResult<String>) -> PgResult<TsQuery> {
    let short = || PgError::new("08P01", "insufficient data left in message");
    let mut at = 0;
    let mut take = |n: usize| -> PgResult<&[u8]> {
        let s = b.get(at..at + n).ok_or_else(short)?;
        at += n;
        Ok(s)
    };
    let size = u32::from_be_bytes(take(4)?.try_into().expect("four"));
    if size as usize > 0x3fff_ffff / 12 {
        return Err(internal("invalid size of tsquery"));
    }
    let mut items = Vec::new();
    let mut bytes = 0;
    for i in 0..size {
        match take(1)?[0] as i8 {
            1 => {
                let (weight, prefix) = (take(1)?[0], take(1)?[0] != 0);
                let mut w = Vec::new();
                loop {
                    match take(1)?[0] {
                        0 => break,
                        c => w.push(c),
                    }
                }
                let w = text(&w)?;
                if weight > 15 {
                    return Err(internal("invalid tsquery: invalid weight bitmap"));
                }
                if w.is_empty() {
                    return Err(internal("invalid tsquery: empty operand"));
                }
                if w.len() > MAXSTRLEN {
                    return Err(internal("invalid tsquery: operand too long"));
                }
                if bytes > MAXSTRPOS {
                    return Err(internal("invalid tsquery: total operand length exceeded"));
                }
                bytes += w.len() + 1;
                items.push(Item::Val(Operand::new(&w, weight, prefix)));
            }
            2 => {
                let oper = take(1)?[0];
                if !(1..=4).contains(&oper) {
                    return Err(internal(&format!("invalid tsquery: unrecognized operator type {}", oper as i8)));
                }
                if i == size - 1 {
                    return Err(internal("invalid pointer to right operand"));
                }
                let mut distance = 0;
                if oper == Item::PHRASE {
                    let d = take(2)?;
                    let d = u16::from_be_bytes([d[0], d[1]]);
                    if d as i32 > MAXENTRYPOS {
                        return Err(internal(&format!("invalid tsquery: invalid phrase distance {d}")));
                    }
                    distance = d as i16;
                }
                items.push(Item::Op { oper, distance, left: 0 });
            }
            t => return Err(internal(&format!("unrecognized tsquery node type: {t}"))),
        }
    }
    if at != b.len() {
        return Err(PgError::new("08P01", "incorrect binary data format"));
    }
    if !items.is_empty() {
        find_operands(&mut items)?;
    }
    Ok(TsQuery { items })
}

// ----------------------------------------------------------------------
// Trees (QTNode), whose first child is the right operand
// ----------------------------------------------------------------------

#[derive(Debug, Clone)]
enum Node {
    Val(Operand),
    Op { oper: u8, distance: i16, kids: Vec<Node>, sign: u32, fixed: bool },
}

/// QT2QTN()
fn tree(q: &[Item], at: usize) -> PgResult<Node> {
    check_stack_depth()?;
    Ok(match &q[at] {
        Item::Val(v) => Node::Val(v.clone()),
        Item::Op { oper, distance, left } => {
            let mut kids = vec![tree(q, at + 1)?];
            if *oper != Item::NOT {
                kids.push(tree(q, at + *left as usize)?);
            }
            let sign = kids.iter().fold(0, |s, k| s | k.sign());
            Node::Op { oper: *oper, distance: *distance, kids, sign, fixed: false }
        }
        Item::Stop => return Err(internal("unrecognized QueryItem type: 3")),
    })
}

impl Node {
    fn sign(&self) -> u32 {
        match self {
            Node::Val(v) => 1 << (v.crc as u32 % 32),
            Node::Op { sign, .. } => *sign,
        }
    }

    /// QTN2QT()
    fn items(&self, out: &mut Vec<Item>) {
        match self {
            Node::Val(v) => out.push(Item::Val(v.clone())),
            Node::Op { oper, distance, kids, .. } => {
                let at = out.len();
                out.push(Item::Op { oper: *oper, distance: *distance, left: 1 });
                kids[0].items(out);
                if let Some(l) = kids.get(1) {
                    let n = (out.len() - at) as u32;
                    if let Item::Op { left, .. } = &mut out[at] {
                        *left = n;
                    }
                    l.items(out);
                }
            }
        }
    }

    /// QTNodeCompare(): what is greater there comes first
    fn cmp(&self, o: &Node) -> Ordering {
        match (self, o) {
            (Node::Val(_), Node::Op { .. }) => Ordering::Greater,
            (Node::Op { .. }, Node::Val(_)) => Ordering::Less,
            (Node::Val(a), Node::Val(b)) => b.crc.cmp(&a.crc).then_with(|| a.word.as_bytes().cmp(b.word.as_bytes())),
            (Node::Op { oper: a, distance: d, kids: k, .. }, Node::Op { oper: b, distance: e, kids: l, .. }) => {
                b.cmp(a).then(l.len().cmp(&k.len())).then_with(|| k.iter().zip(l).map(|(x, y)| x.cmp(y)).find(|c| c.is_ne()).unwrap_or(Ordering::Equal)).then_with(|| if *a == Item::PHRASE { e.cmp(d) } else { Ordering::Equal })
            }
        }
    }

    /// QTNEq()
    fn same(&self, o: &Node) -> bool {
        self.sign() == o.sign() && self.cmp(o).is_eq()
    }

    /// QTNTernary() and QTNSort()
    fn normal(&mut self) {
        let Node::Op { oper, kids, .. } = self else { return };
        kids.iter_mut().for_each(Node::normal);
        if matches!(*oper, Item::AND | Item::OR) {
            let op = *oper;
            let all = std::mem::take(kids);
            for k in all {
                match k {
                    Node::Op { oper, kids: more, .. } if oper == op => kids.extend(more),
                    k => kids.push(k),
                }
            }
        }
        if *oper != Item::PHRASE {
            kids.sort_by(Node::cmp);
        }
    }

    /// QTNBinary()
    fn binary(&mut self) {
        let Node::Op { oper, kids, .. } = self else { return };
        kids.iter_mut().for_each(Node::binary);
        while kids.len() > 2 {
            let last = kids.pop().expect("more than two");
            let two: Vec<Node> = kids.drain(..2).collect();
            let sign = two[0].sign() | two[1].sign();
            kids.insert(0, Node::Op { oper: *oper, distance: 0, kids: two, sign, fixed: false });
            kids.insert(1, last);
        }
    }

    /// QTNSort()
    fn sort(&mut self) {
        if let Node::Op { oper, kids, .. } = self {
            kids.iter_mut().for_each(Node::sort);
            if *oper != Item::PHRASE {
                kids.sort_by(Node::cmp);
            }
        }
    }
    fn thaw(&mut self) {
        if let Node::Op { kids, fixed, .. } = self {
            *fixed = false;
            kids.iter_mut().for_each(Node::thaw);
        }
    }
}

/// findeq() with dofindsubquery(). A substitute is not looked at again
/// before all is done: Err(node)
fn replace(node: Node, ex: &Node, subs: Option<&Node>) -> PgResult<Option<Kept>> {
    check_stack_depth()?;
    crate::interrupt::check_for_interrupts()?;
    let new = || subs.map(|s| Kept::Fixed(s.clone()));
    let mut node = node;
    if node.sign() & ex.sign() == ex.sign() {
        match (&mut node, ex) {
            (Node::Val(a), Node::Val(b)) => {
                if a.crc == b.crc && a.word == b.word {
                    return Ok(new());
                }
            }
            (Node::Op { oper: a, kids, .. }, Node::Op { oper: b, kids: want, .. }) if a == b => {
                if kids.len() == want.len() {
                    if node.same(ex) {
                        return Ok(new());
                    }
                } else if kids.len() > want.len() && !want.is_empty() {
                    let mut hit = vec![false; kids.len()];
                    let (mut i, mut j) = (0, 0);
                    while i < kids.len() && j < want.len() {
                        match kids[i].cmp(&want[j]) {
                            Ordering::Equal => {
                                hit[i] = true;
                                i += 1;
                                j += 1;
                            }
                            Ordering::Less => i += 1,
                            Ordering::Greater => break,
                        }
                    }
                    if hit.iter().filter(|h| **h).count() == want.len() {
                        let mut hit = hit.into_iter();
                        kids.retain(|_| !hit.next().expect("one for each"));
                        let mut kept: Vec<Kept> = std::mem::take(kids).into_iter().map(Kept::Open).collect();
                        // (QTNSort() goes through what is new as well)
                        kept.extend(subs.map(|s| {
                            let mut s = s.clone();
                            s.sort();
                            Kept::Fixed(s)
                        }));
                        kept.sort_by(|a, b| a.node().cmp(b.node()));
                        return below(node, kept, ex, subs);
                    }
                }
            }
            _ => {}
        }
    }
    match &mut node {
        Node::Op { kids, .. } => {
            let kept = std::mem::take(kids).into_iter().map(Kept::Open).collect();
            below(node, kept, ex, subs)
        }
        Node::Val(_) => Ok(Some(Kept::Open(node))),
    }
}

/// A node, and may it still be changed? (QTN_NOCHANGE)
enum Kept {
    Open(Node),
    Fixed(Node),
}

impl Kept {
    fn node(&self) -> &Node {
        match self {
            Kept::Open(n) | Kept::Fixed(n) => n,
        }
    }
    fn into(self) -> Node {
        match self {
            Kept::Open(n) | Kept::Fixed(n) => n,
        }
    }
}

fn below(mut node: Node, kept: Vec<Kept>, ex: &Node, subs: Option<&Node>) -> PgResult<Option<Kept>> {
    let mut out = Vec::with_capacity(kept.len());
    for k in kept {
        out.extend(match k {
            Kept::Open(n) => replace(n, ex, subs)?,
            k => Some(k),
        });
    }
    let Node::Op { oper, kids, .. } = &mut node else { unreachable!("an operator") };
    match out.len() {
        0 => Ok(None),
        1 if *oper != Item::NOT => Ok(out.pop()),
        _ => {
            *kids = out.into_iter().map(Kept::into).collect();
            Ok(Some(Kept::Open(node)))
        }
    }
}

/// The query of ts_rewrite(), as it is changed step by step
pub struct Rewrite(Option<Node>);

impl Rewrite {
    pub fn new(q: &TsQuery) -> PgResult<Rewrite> {
        let mut t = tree(&q.items, 0)?;
        t.normal();
        Ok(Rewrite(Some(t)))
    }
    pub fn step(&mut self, what: &TsQuery, by: &TsQuery, again: bool) -> PgResult<()> {
        let Some(t) = self.0.take() else { return Ok(()) };
        if what.items.is_empty() {
            self.0 = Some(t);
            return Ok(());
        }
        let mut ex = tree(&what.items, 0)?;
        ex.normal();
        let subs = if by.items.is_empty() { None } else { Some(tree(&by.items, 0)?) };
        self.0 = replace(t, &ex, subs.as_ref())?.map(Kept::into);
        if let Some(t) = self.0.as_mut().filter(|_| again) {
            t.thaw();
            t.normal();
        }
        Ok(())
    }
    pub fn done(self) -> Vec<Item> {
        let mut out = Vec::new();
        if let Some(mut t) = self.0 {
            t.binary();
            t.items(&mut out);
        }
        out
    }
}

// ----------------------------------------------------------------------
// Stop words (tsquery_cleanup.c)
// ----------------------------------------------------------------------

/// clean_stopword_intree(): what is left, and how much farther apart its
/// neighbours to the left and right are
fn clean_stops(q: &[Item], at: usize) -> PgResult<(Option<Vec<Item>>, i32, i32)> {
    check_stack_depth()?;
    let (oper, distance, left) = match &q[at] {
        Item::Val(_) => return Ok((Some(vec![q[at].clone()]), 0, 0)),
        Item::Stop => return Ok((None, 0, 0)),
        Item::Op { oper, distance, left } => (*oper, *distance, at + *left as usize),
    };
    if oper == Item::NOT {
        let (r, l, d) = clean_stops(q, at + 1)?;
        return Ok((r.map(|r| [vec![q[at].clone()], r].concat()), l, d));
    }
    let (l, lladd, lradd) = clean_stops(q, left)?;
    let (r, rladd, rradd) = clean_stops(q, at + 1)?;
    let phrase = oper == Item::PHRASE;
    let nd = if phrase { distance as i32 } else { 0 };
    Ok(match (l, r) {
        (None, None) => {
            let n = if phrase { lladd + nd + rladd } else { lladd.max(rladd) };
            (None, n, n)
        }
        (None, Some(r)) if phrase => (Some(r), lladd + nd + rladd, rradd),
        (None, Some(r)) => (Some(r), rladd, rradd),
        (Some(l), None) if phrase => (Some(l), lladd, lradd + nd + rradd),
        (Some(l), None) => (Some(l), lladd, lradd),
        (Some(l), Some(r)) => {
            let distance = if phrase { distance.wrapping_add((lradd + rladd) as i16) } else { distance };
            let head = Item::Op { oper, distance, left: r.len() as u32 + 1 };
            (Some([vec![head], r, l].concat()), if phrase { lladd } else { 0 }, if phrase { rradd } else { 0 })
        }
    })
}

fn without_stops(q: &[Item]) -> PgResult<Vec<Item>> {
    Ok(clean_stops(q, 0)?.0.unwrap_or_default())
}

/// clean_NOT(): the part of a query that an index can look for
pub fn without_not(q: &[Item], at: usize) -> PgResult<Option<Vec<Item>>> {
    check_stack_depth()?;
    let (oper, left) = match &q[at] {
        Item::Op { oper, left, .. } => (*oper, at + *left as usize),
        i => return Ok(Some(vec![i.clone()])),
    };
    if oper == Item::NOT {
        return Ok(None);
    }
    Ok(match (without_not(q, left)?, without_not(q, at + 1)?) {
        (Some(l), Some(r)) => {
            let mut head = q[at].clone();
            if let Item::Op { left, .. } = &mut head {
                *left = r.len() as u32 + 1;
            }
            Some([vec![head], r, l].concat())
        }
        _ if oper == Item::OR => None,
        (l, r) => l.or(r),
    })
}

/// tsquery_requires_match()
pub fn requires_match(q: &[Item], at: usize) -> PgResult<bool> {
    check_stack_depth()?;
    Ok(match &q[at] {
        Item::Op { oper: Item::NOT, .. } => false,
        Item::Op { oper, left, .. } => {
            let l = requires_match(q, at + *left as usize)?;
            if *oper == Item::OR { l && requires_match(q, at + 1)? } else { l || requires_match(q, at + 1)? }
        }
        _ => true,
    })
}

// ----------------------------------------------------------------------
// Functions
// ----------------------------------------------------------------------

/// CompareTSQ()
pub fn cmp(a: &TsQuery, b: &TsQuery) -> Ordering {
    a.items.len().cmp(&b.items.len()).then_with(|| a.size().cmp(&b.size())).then_with(|| match (tree(&a.items, 0), tree(&b.items, 0)) {
        _ if a.items.is_empty() => Ordering::Equal,
        (Ok(a), Ok(b)) => a.cmp(&b),
        _ => Ordering::Equal,
    })
}

/// join_tsqueries()
pub fn join(a: &TsQuery, b: &TsQuery, oper: u8, distance: i16) -> Vec<Item> {
    if a.items.is_empty() {
        return b.items.clone();
    }
    if b.items.is_empty() {
        return a.items.clone();
    }
    let head = Item::Op { oper, distance, left: b.items.len() as u32 + 1 };
    [std::slice::from_ref(&head), &b.items, &a.items].concat()
}

/// tsq_mcontains()
pub fn contains(a: &TsQuery, b: &TsQuery) -> bool {
    let words = |q: &TsQuery| q.items.iter().filter_map(|i| if let Item::Val(v) = i { Some(v.word.clone()) } else { None }).collect::<std::collections::BTreeSet<_>>();
    words(b).is_subset(&words(a))
}

/// makeTSQuerySign()
pub fn sign(q: &TsQuery) -> u64 {
    q.items.iter().fold(0, |s, i| if let Item::Val(v) = i { s | 1 << (v.crc as u32 % 64) } else { s })
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum QueryOp {
    Compare(crate::plan::CmpOp),
    Cmp,
    NumNode,
    And,
    Or,
    Not,
    Phrase,
    Contains,
    Contained,
    Tree,
    /// ts_rewrite(query, target, substitute)
    Rewrite,
}

pub fn call(op: QueryOp, a: &[Datum]) -> PgResult<Datum> {
    use QueryOp as Q;
    if a.iter().any(Datum::is_null) {
        return Ok(Datum::Null);
    }
    let query = |i: usize| if let Some(Datum::TsQuery(q)) = a.get(i) { Ok(q) } else { Err(internal("tsquery argument expected")) };
    let q = query(0)?;
    Ok(match op {
        Q::Compare(c) => Datum::Bool(c.holds(cmp(q, query(1)?))),
        Q::Cmp => Datum::Int4(cmp(q, query(1)?) as i32),
        Q::NumNode => Datum::Int4(q.items.len() as i32),
        Q::And => datum(join(q, query(1)?, Item::AND, 0)),
        Q::Or => datum(join(q, query(1)?, Item::OR, 0)),
        Q::Not if q.items.is_empty() => a[0].clone(),
        Q::Not => datum([&[Item::Op { oper: Item::NOT, distance: 0, left: 1 }][..], &q.items].concat()),
        Q::Phrase => {
            let d = a.get(2).and_then(Datum::as_i64).unwrap_or(1);
            if !(0..=MAXENTRYPOS as i64).contains(&d) {
                return Err(bad_distance());
            }
            datum(join(q, query(1)?, Item::PHRASE, d as i16))
        }
        Q::Contains => Datum::Bool(contains(q, query(1)?)),
        Q::Contained => Datum::Bool(contains(query(1)?, q)),
        // tsquerytree()
        Q::Tree if q.items.is_empty() => Datum::Text(String::new()),
        Q::Tree => Datum::Text(match without_not(&q.items, 0)? {
            Some(q) => text(&q)?,
            None => "T".into(),
        }),
        // tsquery_rewrite()
        Q::Rewrite if q.items.is_empty() || query(1)?.items.is_empty() => a[0].clone(),
        Q::Rewrite => {
            let mut r = Rewrite::new(q)?;
            r.step(query(1)?, query(2)?, false)?;
            datum(r.done())
        }
    })
}
