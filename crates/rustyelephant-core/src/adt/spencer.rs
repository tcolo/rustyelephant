//! Port of src/backend/regex/regexec.c (PostgreSQL 19.0): where a match of a
//! regular expression begins and ends, and what its parentheses match.
//!
//! Portions Copyright (c) 1996-2026, PostgreSQL Global Development Group
//! Portions Copyright (c) 1994, Regents of the University of California
//!
//! It is a translation to Rust, with changes, of work that bears this notice:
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
//! The parser (regexp.rs) makes the same tree of subexpressions as
//! regcomp.c. Each has an automaton of its own, which is made when it is
//! needed; its states become those of a DFA as they are met.

use crate::error::PgResult;
use std::cell::{Cell, OnceCell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;

// regguts.h: the flags of a subexpression
pub const LONGER: u8 = 0o1;
pub const SHORTER: u8 = 0o2;
pub const MIXED: u8 = 0o4;
pub const CAP: u8 = 0o10;
pub const BACKR: u8 = 0o20;

pub fn up(f: u8) -> u8 {
    (f & (MIXED | CAP | BACKR)) | ((f << 2) & (f << 1) & MIXED)
}
pub fn messy(f: u8) -> bool {
    f & (MIXED | CAP | BACKR) != 0
}
pub fn pref(f: u8) -> u8 {
    f & (LONGER | SHORTER)
}
pub fn combine(a: u8, b: u8) -> u8 {
    up(a | b) | if pref(a) != 0 { pref(a) } else { pref(b) }
}

/// The characters that an atom matches: ranges in order
#[derive(Debug, Clone, PartialEq)]
pub struct Set {
    ascii: [bool; 128],
    ranges: Vec<(char, char)>,
}

impl Set {
    pub fn new(ranges: Vec<(char, char)>) -> Set {
        let mut ascii = [false; 128];
        for (a, b) in &ranges {
            (*a as u32..=(*b as u32).min(127)).for_each(|c| ascii[c as usize] = true);
        }
        Set { ascii, ranges }
    }
    fn has(&self, c: char) -> bool {
        if c.is_ascii() {
            return self.ascii[c as usize];
        }
        let i = self.ranges.partition_point(|r| r.1 < c);
        self.ranges.get(i).is_some_and(|r| r.0 <= c)
    }
}

/// A constraint: true or false between two characters
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Assert {
    /// ^ and $, at newlines too if so
    Start(bool),
    End(bool),
    WordStart,
    WordEnd,
    Boundary,
    NoBoundary,
    /// lookaround: its place in Regex::looks
    Look(usize),
}

/// What an automaton is made of
#[derive(Debug, Clone, PartialEq)]
pub enum Re {
    Set(Rc<Set>),
    Seq(Vec<Re>),
    Alt(Vec<Re>),
    /// None: without end
    Repeat(Box<Re>, u32, Option<u32>),
    Assert(Assert),
}

impl Re {
    pub fn empty() -> Re {
        Re::Seq(vec![])
    }
    pub fn is_empty(&self) -> bool {
        matches!(self, Re::Seq(v) if v.is_empty())
    }
    pub fn push(&mut self, more: Re) {
        match self {
            Re::Seq(v) => v.push(more),
            x => *x = Re::Seq(vec![std::mem::replace(x, Re::empty()), more]),
        }
    }
    /// repeat()
    pub fn repeated(self, m: u32, n: Option<u32>) -> Re {
        if (m, n) == (1, Some(1)) { self } else { Re::Repeat(Box::new(self), m, n) }
    }
    /// removeconstraints()
    pub fn without_constraints(&self) -> Re {
        match self {
            Re::Set(_) => self.clone(),
            Re::Seq(v) => Re::Seq(v.iter().map(Re::without_constraints).collect()),
            Re::Alt(v) => Re::Alt(v.iter().map(Re::without_constraints).collect()),
            Re::Repeat(x, m, n) => Re::Repeat(Box::new(x.without_constraints()), *m, *n),
            Re::Assert(_) => Re::empty(),
        }
    }
    /// how many instructions it needs
    fn size(&self) -> usize {
        match self {
            Re::Set(_) | Re::Assert(_) => 1,
            Re::Seq(v) => v.iter().fold(0, |a, x| a.saturating_add(x.size())),
            Re::Alt(v) => v.iter().fold(0, |a, x| a.saturating_add(x.size() + 2)),
            Re::Repeat(x, m, n) => (x.size() + 1).saturating_mul(n.unwrap_or(*m + 1).max(1) as usize),
        }
    }
}

/// struct subre
#[derive(Debug)]
pub struct Node {
    /// '=' an automaton alone, 'b' back reference, '(' no-op for capture,
    /// '.' concatenation, '|' alternation, '*' iteration
    pub op: char,
    pub flags: u8,
    /// capturing parentheses, or 0
    pub capno: usize,
    pub backno: usize,
    pub min: u32,
    pub max: Option<u32>,
    pub kids: Vec<Node>,
    pub re: Re,
    dfa: OnceCell<Dfa>,
}

impl Node {
    pub fn new(op: char, flags: u8, re: Re, kids: Vec<Node>) -> Node {
        Node { op, flags, capno: 0, backno: 0, min: 1, max: Some(1), kids, re, dfa: OnceCell::new() }
    }
    fn dfa(&self) -> &Dfa {
        self.dfa.get_or_init(|| Dfa::new(&self.re))
    }
}

/// A lookaround constraint
#[derive(Debug)]
pub struct Look {
    pub behind: bool,
    pub negative: bool,
    pub re: Re,
    dfa: OnceCell<Dfa>,
}

/// A whole expression
#[derive(Debug)]
pub struct Regex {
    pub tree: Node,
    pub looks: Vec<Look>,
    /// without regard to case: of back references
    pub icase: bool,
    pub word: Rc<Set>,
    search: OnceCell<Dfa>,
}

impl Regex {
    pub fn new(tree: Node, looks: Vec<Look>, icase: bool, word: Rc<Set>) -> Regex {
        Regex { tree, looks, icase, word, search: OnceCell::new() }
    }
}

impl Look {
    pub fn new(behind: bool, negative: bool, re: Re) -> Look {
        Look { behind, negative, re, dfa: OnceCell::new() }
    }
}

/// The largest automaton (REG_ETOOBIG)
const MAX_SIZE: usize = 300_000;

pub fn too_big(tree: &Node, looks: &[Look]) -> bool {
    tree.re.size() > MAX_SIZE || looks.iter().any(|l| l.re.size() > MAX_SIZE)
}

#[derive(Debug)]
enum Ins {
    Set(Rc<Set>),
    Split(u32, u32),
    Jump(u32),
    Assert(Assert),
    Match,
}

const UNKNOWN: u32 = u32::MAX;
/// when there are more states than this, they are made anew
const MAX_STATES: usize = 2000;

#[derive(Debug)]
struct States {
    /// the instructions of each that read a character, and is one a match?
    sets: Vec<(Rc<[u32]>, bool)>,
    known: HashMap<Rc<[u32]>, u32>,
    /// what follows each, by what is after the character (Exec::after())
    ascii: Vec<[Option<Box<[u32; 128]>>; 8]>,
    other: HashMap<(u32, char, u8), u32>,
    /// the first one, by what is around the place
    first: [Option<u32>; 64],
}

impl Default for States {
    fn default() -> States {
        States { sets: vec![], known: HashMap::new(), ascii: vec![], other: HashMap::new(), first: [None; 64] }
    }
}

#[derive(Debug)]
struct Dfa {
    code: Vec<Ins>,
    /// it has constraints: what follows a state depends on the characters
    /// around the place, too
    asserts: bool,
    /// or, with lookaround, on all others: its states are not kept
    placed: bool,
    states: RefCell<States>,
}

impl Dfa {
    fn new(re: &Re) -> Dfa {
        let mut code = Vec::new();
        Self::emit(re, &mut code);
        code.push(Ins::Match);
        let asserts = code.iter().any(|i| matches!(i, Ins::Assert(_)));
        let placed = code.iter().any(|i| matches!(i, Ins::Assert(Assert::Look(_))));
        Dfa { code, asserts, placed, states: Default::default() }
    }

    fn emit(re: &Re, code: &mut Vec<Ins>) {
        match re {
            Re::Set(s) => code.push(Ins::Set(s.clone())),
            Re::Assert(a) => code.push(Ins::Assert(*a)),
            Re::Seq(v) => v.iter().for_each(|x| Self::emit(x, code)),
            Re::Alt(v) => {
                let mut ends = Vec::new();
                for (i, x) in v.iter().enumerate() {
                    if i + 1 == v.len() {
                        Self::emit(x, code);
                        break;
                    }
                    let split = code.len();
                    code.push(Ins::Match);
                    Self::emit(x, code);
                    ends.push(code.len());
                    code.push(Ins::Match);
                    code[split] = Ins::Split(split as u32 + 1, code.len() as u32);
                }
                let end = code.len() as u32;
                ends.into_iter().for_each(|e| code[e] = Ins::Jump(end));
            }
            Re::Repeat(x, m, n) => {
                (0..*m).for_each(|_| Self::emit(x, code));
                match n {
                    None => {
                        let split = code.len();
                        code.push(Ins::Match);
                        Self::emit(x, code);
                        code.push(Ins::Jump(split as u32));
                        code[split] = Ins::Split(split as u32 + 1, code.len() as u32);
                    }
                    Some(n) => {
                        let mut splits = Vec::new();
                        for _ in *m..*n {
                            splits.push(code.len());
                            code.push(Ins::Match);
                            Self::emit(x, code);
                        }
                        let end = code.len() as u32;
                        splits.into_iter().for_each(|s| code[s] = Ins::Split(s as u32 + 1, end));
                    }
                }
            }
        }
    }
}

/// The string, and what is known about it
pub struct Subject {
    pub s: Vec<char>,
    /// of each lookaround: lookbehind for all places at once, lookahead for
    /// those that were asked for
    behind: RefCell<HashMap<usize, Rc<Vec<bool>>>>,
    ahead: RefCell<HashMap<(usize, usize), bool>>,
}

impl Subject {
    pub fn new(s: &str) -> Subject {
        Subject { s: s.chars().collect(), behind: Default::default(), ahead: Default::default() }
    }
}

/// struct vars of regexec.c
pub struct Exec<'a> {
    re: &'a Regex,
    subject: &'a Subject,
    /// pmatch
    pub caps: Vec<Option<(usize, usize)>>,
    steps: Cell<u32>,
}

/// where a run over the string is
struct Run {
    state: u32,
    list: Vec<u32>,
    accepts: bool,
}

impl<'a> Exec<'a> {
    pub fn new(re: &'a Regex, subject: &'a Subject, nsub: usize) -> Exec<'a> {
        Exec { re, subject, caps: vec![None; nsub + 1], steps: Cell::new(0) }
    }

    fn len(&self) -> usize {
        self.subject.s.len()
    }

    fn tick(&self) -> PgResult<()> {
        self.steps.set(self.steps.get() + 1);
        if self.steps.get() < 8192 {
            return Ok(());
        }
        self.steps.set(0);
        crate::interrupt::check_for_interrupts()
    }

    fn holds(&self, a: Assert, at: usize) -> PgResult<bool> {
        let s = &self.subject.s;
        let word = |i: Option<usize>| i.and_then(|i| s.get(i)).is_some_and(|c| self.re.word.has(*c));
        let (before, after) = (|| word(at.checked_sub(1)), || word(Some(at)));
        Ok(match a {
            Assert::Start(nl) => at == 0 || nl && s[at - 1] == '\n',
            Assert::End(nl) => at == s.len() || nl && s[at] == '\n',
            Assert::WordStart => !before() && after(),
            Assert::WordEnd => before() && !after(),
            Assert::Boundary => before() != after(),
            Assert::NoBoundary => before() == after(),
            Assert::Look(k) => {
                let l = &self.re.looks[k];
                let dfa = l.dfa.get_or_init(|| Dfa::new(&l.re));
                if l.behind {
                    let known = self.subject.behind.borrow().get(&k).cloned();
                    let all = match known {
                        Some(v) => v,
                        None => {
                            let v = Rc::new(self.ends(dfa)?);
                            self.subject.behind.borrow_mut().insert(k, v.clone());
                            v
                        }
                    };
                    return Ok(all[at] != l.negative);
                }
                let known = self.subject.ahead.borrow().get(&(k, at)).copied();
                let found = match known {
                    Some(f) => f,
                    None => {
                        let f = self.shortest(dfa, at, at, s.len())?.is_some();
                        self.subject.ahead.borrow_mut().insert((k, at), f);
                        f
                    }
                };
                found != l.negative
            }
        })
    }

    /// All places where a match that begins anywhere ends
    fn ends(&self, d: &Dfa) -> PgResult<Vec<bool>> {
        let s = &self.subject.s;
        let mut out = Vec::with_capacity(s.len() + 1);
        let mut list: Vec<u32> = vec![];
        let mut seen = vec![usize::MAX; d.code.len()];
        for at in 0..=s.len() {
            self.tick()?;
            let mut from: Vec<u32> = vec![0];
            if at > 0 {
                from.extend(list.iter().filter(|i| matches!(&d.code[**i as usize], Ins::Set(x) if x.has(s[at - 1]))).map(|i| i + 1));
            }
            let (next, accepts) = self.close(d, from, at, &mut seen, at)?;
            out.push(accepts);
            list = next;
        }
        Ok(out)
    }

    /// The instructions that read a character, from these on
    fn close(&self, d: &Dfa, mut from: Vec<u32>, at: usize, seen: &mut [usize], mark: usize) -> PgResult<(Vec<u32>, bool)> {
        let (mut out, mut accepts) = (Vec::new(), false);
        while let Some(i) = from.pop() {
            if std::mem::replace(&mut seen[i as usize], mark) == mark {
                continue;
            }
            match &d.code[i as usize] {
                Ins::Set(_) => out.push(i),
                Ins::Split(a, b) => from.extend([*a, *b]),
                Ins::Jump(a) => from.push(*a),
                Ins::Match => accepts = true,
                Ins::Assert(a) => {
                    if self.holds(*a, at)? {
                        from.push(i + 1);
                    }
                }
            }
        }
        out.sort_unstable();
        Ok((out, accepts))
    }

    /// What constraints can see after a place
    fn after(&self, d: &Dfa, at: usize) -> u8 {
        match self.subject.s.get(at) {
            _ if !d.asserts => 0,
            None => 1,
            Some('\n') => 2,
            Some(c) => (self.re.word.has(*c) as u8) << 2,
        }
    }

    /// The number of a state, at this place
    fn state(&self, d: &Dfa, from: Vec<u32>, at: usize) -> PgResult<u32> {
        let (list, accepts) = self.close(d, from, at, &mut vec![0; d.code.len()], 1)?;
        let mut st = d.states.borrow_mut();
        // (a match is a part of what makes a state)
        let key: Rc<[u32]> = list.iter().copied().chain(accepts.then_some(UNKNOWN)).collect();
        if let Some(n) = st.known.get(&key) {
            return Ok(*n);
        }
        let n = st.sets.len() as u32;
        st.sets.push((list.into(), accepts));
        st.ascii.push(Default::default());
        st.known.insert(key, n);
        Ok(n)
    }

    fn start(&self, d: &Dfa, at: usize) -> PgResult<Run> {
        if d.placed {
            let (list, accepts) = self.close(d, vec![0], at, &mut vec![0; d.code.len()], 1)?;
            return Ok(Run { state: 0, list, accepts });
        }
        let before = match at.checked_sub(1).map(|i| self.subject.s[i]) {
            _ if !d.asserts => 0,
            None => 1,
            Some('\n') => 2,
            Some(c) => (self.re.word.has(c) as u8) << 2,
        };
        let key = (before << 3 | self.after(d, at)) as usize;
        let known = d.states.borrow().first[key];
        let state = match known {
            Some(n) => n,
            None => {
                let n = self.state(d, vec![0], at)?;
                d.states.borrow_mut().first[key] = Some(n);
                n
            }
        };
        let accepts = d.states.borrow().sets[state as usize].1;
        Ok(Run { state, list: vec![], accepts })
    }

    /// Over the character at this place. False: no match can come any more
    fn step(&self, d: &Dfa, r: &mut Run, at: usize) -> PgResult<bool> {
        self.tick()?;
        let c = self.subject.s[at];
        let follow = |list: &[u32]| list.iter().filter(|i| matches!(&d.code[**i as usize], Ins::Set(x) if x.has(c))).map(|i| i + 1).collect::<Vec<u32>>();
        if d.placed {
            (r.list, r.accepts) = self.close(d, follow(&r.list), at + 1, &mut vec![0; d.code.len()], 1)?;
            return Ok(!r.list.is_empty() || r.accepts);
        }
        let after = self.after(d, at + 1);
        let known = {
            let st = d.states.borrow();
            if c.is_ascii() { st.ascii[r.state as usize][after as usize].as_ref().map_or(UNKNOWN, |t| t[c as usize]) } else { st.other.get(&(r.state, c, after)).copied().unwrap_or(UNKNOWN) }
        };
        if known != UNKNOWN {
            r.state = known;
        } else {
            let from = follow(&d.states.borrow().sets[r.state as usize].0.clone());
            if d.states.borrow().sets.len() > MAX_STATES {
                *d.states.borrow_mut() = States::default();
                r.state = self.state(d, from, at + 1)?;
            } else {
                let n = self.state(d, from, at + 1)?;
                let mut st = d.states.borrow_mut();
                if c.is_ascii() {
                    st.ascii[r.state as usize][after as usize].get_or_insert_with(|| Box::new([UNKNOWN; 128]))[c as usize] = n;
                } else {
                    st.other.insert((r.state, c, after), n);
                }
                r.state = n;
            }
        }
        let st = d.states.borrow();
        let (list, accepts) = &st.sets[r.state as usize];
        r.accepts = *accepts;
        Ok(*accepts || !list.is_empty())
    }

    /// Go on from `at` as long as the states that follow are known, and until
    /// `stop`, the first match that ends at `min` or later (if `first`), or
    /// no match can come any more. Where that is
    fn known(&self, d: &Dfa, r: &mut Run, mut at: usize, stop: usize, last: &mut Option<usize>, first: Option<usize>) -> (usize, bool) {
        let from = at;
        let st = d.states.borrow();
        let s = &self.subject.s[..];
        let mut done = false;
        while at < stop && s[at].is_ascii() {
            let Some(t) = &st.ascii[r.state as usize][self.after(d, at + 1) as usize] else { break };
            let n = t[s[at] as usize];
            if n == UNKNOWN {
                break;
            }
            (r.state, at) = (n, at + 1);
            let (list, accepts) = &st.sets[n as usize];
            r.accepts = *accepts;
            if *accepts && first.is_none_or(|min| at >= min) {
                *last = Some(at);
                done = first.is_some();
            } else if list.is_empty() {
                done = true;
            }
            if done {
                break;
            }
        }
        self.steps.set(self.steps.get().saturating_add((at - from) as u32));
        (at, done || at >= stop)
    }

    /// The end of a match from `begin` on, not after `stop`: the last one, or
    /// the first one that is not before `first`
    fn end(&self, d: &Dfa, begin: usize, stop: usize, first: Option<usize>) -> PgResult<Option<usize>> {
        self.tick()?;
        let mut r = self.start(d, begin)?;
        let wanted = |at: usize| first.is_none_or(|min| at >= min);
        let mut last = (r.accepts && wanted(begin)).then_some(begin);
        let mut at = begin;
        if last.is_some() && first.is_some() {
            return Ok(last);
        }
        while at < stop {
            if !d.placed {
                let done;
                (at, done) = self.known(d, &mut r, at, stop, &mut last, first);
                if done {
                    break;
                }
            }
            let more = self.step(d, &mut r, at)?;
            at += 1;
            if r.accepts && wanted(at) {
                last = Some(at);
                if first.is_some() {
                    break;
                }
            }
            if !more {
                break;
            }
        }
        Ok(last)
    }

    /// longest(): the last end of a match from `begin` on, not after `stop`
    fn longest(&self, d: &Dfa, begin: usize, stop: usize) -> PgResult<Option<usize>> {
        self.end(d, begin, stop, None)
    }

    /// shortest(): the first end of a match from `begin` on, from `min` to
    /// `max`
    fn shortest(&self, d: &Dfa, begin: usize, min: usize, max: usize) -> PgResult<Option<usize>> {
        self.end(d, begin, max, Some(min))
    }

    /// cfindloop(): the first match that begins at `start` or later
    pub fn find(&mut self, start: usize) -> PgResult<Option<(usize, usize)>> {
        let d = self.re.tree.dfa();
        // without back references the automata know it all
        if self.re.tree.flags & BACKR == 0 {
            for begin in start..=self.len() {
                if let Some(m) = self.find_at(d, begin)? {
                    return Ok(Some(m));
                }
            }
            return Ok(None);
        }
        // (the search RE: where a match ends that begins there or later)
        let search = self.re.search.get_or_init(|| {
            let any = Re::Set(Rc::new(Set::new(vec![('\0', char::MAX)])));
            Dfa::new(&Re::Seq(vec![any.repeated(0, None), self.re.tree.re.clone()]))
        });
        let (mut begin, mut close) = (start, start);
        loop {
            let Some(end) = self.shortest(search, close, close, self.len())? else { return Ok(None) };
            while begin <= end {
                if let Some(m) = self.find_at(d, begin)? {
                    return Ok(Some(m));
                }
                begin += 1;
            }
            // (a match that is only at the end of the string is not looked
            // for any more)
            close = end + 1;
            if close >= self.len() {
                return Ok(None);
            }
        }
    }

    fn find_at(&mut self, d: &Dfa, begin: usize) -> PgResult<Option<(usize, usize)>> {
        let re = self.re;
        let tree = &re.tree;
        let shorter = tree.flags & SHORTER != 0;
        let (mut from, mut stop) = (begin, self.len());
        loop {
            let end = if shorter { self.shortest(d, begin, from, stop)? } else { self.longest(d, begin, stop)? };
            let Some(end) = end else { return Ok(None) };
            self.caps.fill(None);
            if self.dissect(tree, begin, end)? {
                self.caps[0] = Some((begin, end));
                return Ok(Some((begin, end)));
            }
            // the next longer or shorter match with the same beginning
            if shorter {
                if end == stop {
                    return Ok(None);
                }
                from = end + 1;
            } else {
                if end == begin {
                    return Ok(None);
                }
                stop = end - 1;
            }
        }
    }

    /// zaptreesubs()
    fn zap(&mut self, t: &Node) {
        if t.capno > 0 {
            self.caps[t.capno] = None;
        }
        t.kids.iter().for_each(|k| self.zap(k));
    }

    /// cdissect(): divide a match among the parts of the expression
    fn dissect(&mut self, t: &Node, begin: usize, end: usize) -> PgResult<bool> {
        crate::stack::check_stack_depth()?;
        let ok = match t.op {
            'b' => self.back_reference(t, begin, end),
            '.' => self.concatenation(t, begin, end)?,
            '|' => self.alternation(t, begin, end)?,
            '*' => self.iteration(t, begin, end)?,
            '(' => self.dissect(&t.kids[0], begin, end)?,
            _ => true,
        };
        if ok && t.capno > 0 {
            self.caps[t.capno] = Some((begin, end));
        }
        Ok(ok)
    }

    /// The next end of a match after `at`, not after `stop`
    fn next_end(&self, d: &Dfa, r: &mut Run, at: &mut usize, stop: usize) -> PgResult<Option<usize>> {
        while *at < stop {
            if !d.placed {
                let mut found = None;
                let (to, done) = self.known(d, r, *at, stop, &mut found, Some(0));
                *at = to;
                if done {
                    return Ok(found);
                }
            }
            let more = self.step(d, r, *at)?;
            *at += 1;
            if r.accepts {
                return Ok(Some(*at));
            }
            if !more {
                break;
            }
        }
        Ok(None)
    }

    /// ccondissect() and crevcondissect(). (These look for each midpoint
    /// from the beginning. Here one pass finds them all)
    fn concatenation(&mut self, t: &Node, begin: usize, end: usize) -> PgResult<bool> {
        let (left, right) = (&t.kids[0], &t.kids[1]);
        let d = left.dfa();
        let mut r = self.start(d, begin)?;
        let mut at = begin;
        let mut mid = if r.accepts { Some(begin) } else { self.next_end(d, &mut r, &mut at, end)? };
        if left.flags & SHORTER != 0 {
            while let Some(m) = mid {
                if self.divides(left, right, begin, m, end)? {
                    return Ok(true);
                }
                mid = self.next_end(d, &mut r, &mut at, end)?;
            }
            return Ok(false);
        }
        let mut all = Vec::new();
        while let Some(m) = mid {
            all.push(m);
            mid = self.next_end(d, &mut r, &mut at, end)?;
        }
        while let Some(m) = all.pop() {
            if self.divides(left, right, begin, m, end)? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn divides(&mut self, left: &Node, right: &Node, begin: usize, mid: usize, end: usize) -> PgResult<bool> {
        if self.longest(right.dfa(), mid, end)? != Some(end) || !self.dissect(left, begin, mid)? {
            return Ok(false);
        }
        if self.dissect(right, mid, end)? {
            return Ok(true);
        }
        self.zap(left);
        Ok(false)
    }

    /// cbrdissect()
    fn back_reference(&self, t: &Node, begin: usize, end: usize) -> bool {
        let Some((from, to)) = self.caps[t.backno] else { return false };
        let len = to - from;
        // any number of repetitions of nothing
        if len == 0 {
            return begin == end && t.max.is_none_or(|n| t.min <= n);
        }
        if begin == end {
            return t.min == 0;
        }
        let n = (end - begin) / len;
        if (end - begin) % len != 0 || n < t.min as usize || t.max.is_some_and(|m| n > m as usize) {
            return false;
        }
        let s = &self.subject.s;
        // casecmp()
        let same = |a: char, b: char| a == b || self.re.icase && (a.to_lowercase().eq(b.to_lowercase()));
        s[begin..end].chunks(len).all(|c| c.iter().zip(&s[from..to]).all(|(a, b)| same(*a, *b)))
    }

    /// caltdissect()
    fn alternation(&mut self, t: &Node, begin: usize, end: usize) -> PgResult<bool> {
        for k in &t.kids {
            if self.longest(k.dfa(), begin, end)? == Some(end) && self.dissect(k, begin, end)? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// citerdissect() and creviterdissect()
    fn iteration(&mut self, t: &Node, begin: usize, end: usize) -> PgResult<bool> {
        let kid = &t.kids[0];
        let d = kid.dfa();
        let shorter = kid.flags & SHORTER != 0;
        if shorter && t.min == 0 && begin == end {
            return Ok(true);
        }
        let min = t.min.max(1) as usize;
        let max = t.max.map_or(end - begin, |m| (end - begin).min(m as usize)).max(min);
        // ends[k] is the end of the k'th, ends[0] the beginning
        let mut ends = vec![begin; max + 1];
        let (mut verified, mut k) = (0, 1);
        let mut limit = if shorter { begin } else { end };
        'next: while k > 0 {
            let before = ends[k - 1];
            // an empty one only if it is needed to have enough
            let found = if shorter {
                if limit == before && limit != end && (k >= min || min - k < end - limit) {
                    limit += 1;
                }
                if k >= max {
                    limit = end;
                }
                self.shortest(d, before, limit, end)?
            } else {
                self.longest(d, before, limit)?
            };
            'fit: {
                let Some(e) = found else {
                    k -= 1;
                    break 'fit;
                };
                ends[k] = e;
                // (it has to be looked at again)
                if verified >= k {
                    verified = k - 1;
                }
                if e != end {
                    if k >= max {
                        k -= 1;
                        break 'fit;
                    }
                    if !shorter && e == before && (k >= min || min - k < end - e) {
                        break 'fit;
                    }
                    k += 1;
                    limit = if shorter { e } else { end };
                    continue 'next;
                }
                if k < min {
                    break 'fit;
                }
                // they fit as far as the automaton can tell: now each of them
                let mut i = verified + 1;
                while i <= k {
                    self.zap(kid);
                    if !self.dissect(kid, ends[i - 1], ends[i])? {
                        break;
                    }
                    verified = i;
                    i += 1;
                }
                if i > k {
                    return Ok(true);
                }
                k = i;
            }
            // backtrack: another end for the k'th
            while k > 0 {
                if shorter {
                    if ends[k] < end {
                        limit = ends[k] + 1;
                        break;
                    }
                } else if ends[k] > ends[k - 1] {
                    limit = ends[k] - 1;
                    if limit > ends[k - 1] || (k < min && min - k >= end - ends[k - 1]) {
                        break;
                    }
                }
                k -= 1;
            }
        }
        // zero repetitions
        Ok(!shorter && t.min == 0 && begin == end)
    }
}
