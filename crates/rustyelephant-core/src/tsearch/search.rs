//! From texts to tsvector and tsquery, and headlines: ports of ts_parse.c,
//! to_tsany.c, wparser.c and the headline part of wparser_def.c
//! (src/backend/tsearch, PostgreSQL 19.0).
//!
//! Portions Copyright (c) 1996-2026, PostgreSQL Global Development Group
//! Portions Copyright (c) 1994, Regents of the University of California

use super::dictionary::{Dictionary, Lexeme, Lexized, State, TSL_ADDPOS, TSL_FILTER, TSL_PREFIX};
use super::objects;
use super::parser::*;
use crate::adt::numutils::pg_strtoint32;
use crate::adt::tsquery::{self, Builder, Item, Syntax, TsQuery};
use crate::adt::tsvector::{self, compare, limit_pos, make_pos, pos_of, Match, Phrase, TsVector, MAXENTRYPOS, MAXNUMPOS, MAXSTRLEN};
use crate::ast::DefElem;
use crate::error::{code, notice_text, PgError, PgResult};
use crate::pg_err;
use crate::operatorcmds::def_string;
use std::collections::VecDeque;
use std::sync::Arc;

/// What of a configuration is needed to read a text: TSConfigCacheEntry
pub struct Config {
    /// the dictionaries of each kind of token
    pub map: Vec<Vec<u32>>,
}

/// ParsedLex
#[derive(Clone)]
struct Token<'a> {
    kind: u8,
    text: &'a str,
}

/// LexizeData
struct Lexer<'a, 'c> {
    config: &'c Config,
    dictionaries: Vec<(u32, Arc<Dictionary>)>,
    /// the dictionary that wants more words, and how many of the list for the
    /// kind of token were asked before
    current: u32,
    asked: usize,
    state: State,
    /// the tokens that wait, and how many came before them
    work: VecDeque<Token<'a>>,
    gone: usize,
    /// the next one to be given to the current dictionary
    next: usize,
    /// tokens that the last result stands for
    done: Vec<Token<'a>>,
    /// what the current dictionary has found so far, and with which token
    found: Option<(usize, Vec<Lexeme>)>,
}

impl<'a, 'c> Lexer<'a, 'c> {
    fn new(config: &'c Config) -> Lexer<'a, 'c> {
        Lexer { config, dictionaries: vec![], current: 0, asked: 0, state: State::default(), work: VecDeque::new(), gone: 0, next: 0, done: vec![], found: None }
    }

    fn dictionary(&mut self, oid: u32) -> PgResult<Arc<Dictionary>> {
        if let Some(d) = self.dictionaries.iter().find(|d| d.0 == oid) {
            return Ok(d.1.clone());
        }
        let d = objects::dictionary(oid)?;
        self.dictionaries.push((oid, d.clone()));
        Ok(d)
    }

    /// LexizeAddLemm()
    fn add(&mut self, kind: u8, text: &'a str) {
        self.work.push_back(Token { kind, text });
        self.next = self.gone + self.work.len() - 1;
    }

    /// RemoveHead()
    fn remove_head(&mut self) {
        if let Some(t) = self.work.pop_front() {
            self.done.push(t);
            self.gone += 1;
        }
        self.asked = 0;
    }

    fn map(&self, kind: u8) -> &'c [u32] {
        self.config.map.get(kind as usize).map_or(&[], Vec::as_slice)
    }

    /// LexizeExec(): the lexemes of the next tokens. Their list may be empty,
    /// for a stop word
    fn exec(&mut self) -> PgResult<Lexized> {
        'again: loop {
            if self.current == 0 {
                while let Some(token) = self.work.front().cloned() {
                    let map = self.map(token.kind);
                    let mut text = std::borrow::Cow::Borrowed(token.text);
                    for i in self.asked..map.len() {
                        self.state = State::default();
                        let d = self.dictionary(map[i])?;
                        let r = d.lexize(&text, Some(&mut self.state))?;
                        if self.state.get_next {
                            // it wants to see more
                            self.current = map[i];
                            self.asked = i + 1;
                            self.next = self.gone + 1;
                            if let Some(r) = r {
                                self.found = Some((self.gone, r));
                            }
                            continue 'again;
                        }
                        let Some(mut r) = r else { continue };
                        if r.first().is_some_and(|l| l.flags & TSL_FILTER != 0) {
                            text = std::mem::take(&mut r[0].word).into();
                            continue;
                        }
                        self.remove_head();
                        return Ok(Some(r));
                    }
                    self.remove_head();
                }
                return Ok(None);
            }
            let d = self.dictionary(self.current)?;
            while let Some(token) = self.work.get(self.next - self.gone).cloned() {
                if token.kind != 0 {
                    let map = self.map(token.kind);
                    if map.is_empty() {
                        self.next += 1;
                        continue;
                    }
                    if !map.contains(&self.current) {
                        // the dictionary cannot know this one
                        self.current = 0;
                        continue 'again;
                    }
                }
                self.state.is_end = token.kind == 0;
                self.state.get_next = false;
                let r = d.lexize(token.text, Some(&mut self.state))?;
                if self.state.get_next {
                    if let Some(r) = r {
                        self.found = Some((self.next, r));
                    }
                    self.next += 1;
                    continue;
                }
                let (upto, r) = match r {
                    Some(r) => (self.next, r),
                    None => match self.found.take() {
                        Some(f) => f,
                        None => {
                            self.current = 0;
                            continue 'again;
                        }
                    },
                };
                // moveToWaste()
                while self.gone <= upto && !self.work.is_empty() {
                    self.remove_head();
                }
                self.next = upto + 1;
                self.current = 0;
                self.asked = 0;
                self.found = None;
                return Ok(Some(r));
            }
            return Ok(None);
        }
    }

    /// setCorrLex()
    fn take_done(&mut self) -> Vec<Token<'a>> {
        std::mem::take(&mut self.done)
    }
}

fn too_long() {
    let detail = format!("Words longer than {MAXSTRLEN} characters are ignored.");
    super::notice(notice_text("word is too long to be indexed", Some(&detail), None, "54000", None));
}

/// ParsedWord
struct Word {
    lexeme: Lexeme,
    pos: i32,
}

/// ParsedText
#[derive(Default)]
pub struct Parsed {
    words: Vec<Word>,
    pos: i32,
}

impl Parsed {
    /// parsetext()
    pub fn add(&mut self, config: &Config, text: &str) -> PgResult<()> {
        let mut parser = Parser::new(text);
        let mut lexer = Lexer::new(config);
        loop {
            let (kind, token) = parser.next()?.unwrap_or((0, ""));
            if token.len() > MAXSTRLEN {
                too_long();
                continue;
            }
            lexer.add(kind, token);
            while let Some(lexemes) = lexer.exec()? {
                self.pos += 1;
                for l in lexemes {
                    if l.word.len() > MAXSTRLEN {
                        too_long();
                        continue;
                    }
                    if l.flags & TSL_ADDPOS != 0 {
                        self.pos += 1;
                    }
                    self.words.push(Word { lexeme: l, pos: limit_pos(self.pos) });
                }
            }
            lexer.done.clear();
            if kind == 0 {
                return Ok(());
            }
        }
    }

    /// add_to_tsvector(): one of several texts, which no phrase spans
    pub fn add_part(&mut self, config: &Config, text: &str) -> PgResult<()> {
        let before = self.words.len();
        self.add(config, text)?;
        if self.words.len() > before {
            self.pos += 1;
        }
        Ok(())
    }

    /// make_tsvector() and uniqueWORD()
    pub fn vector(mut self) -> PgResult<TsVector> {
        self.words.sort_by(|a, b| compare(&a.lexeme.word, &b.lexeme.word, false).then(a.pos.cmp(&b.pos)));
        let mut v = TsVector::default();
        let mut pos: Vec<u16> = vec![];
        for same in self.words.chunk_by(|a, b| a.lexeme.word == b.lexeme.word) {
            pos.clear();
            for w in same {
                let last = pos.last().map(|p| pos_of(*p));
                if last.is_none_or(|l| pos.len() < MAXNUMPOS - 1 && l != MAXENTRYPOS - 1 && l != w.pos) {
                    pos.push(make_pos(w.pos, 0));
                }
            }
            let w = &same[0].lexeme.word;
            if w.is_empty() {
                return pg_err!(code::PROGRAM_LIMIT_EXCEEDED, "lexeme is too long for tsvector (0 bytes, max {MAXSTRLEN} bytes)");
            }
            v.push(w, &pos);
        }
        v.fits()
    }
}

/// to_tsvector()
pub fn to_tsvector(config: &Config, text: &str) -> PgResult<TsVector> {
    let mut p = Parsed::default();
    p.add(config, text)?;
    p.vector()
}

/// pushval_morph(): a word of a query as the configuration reads it. `oper`
/// joins the words that it becomes
fn push_words(config: &Config, oper: u8, out: &mut Builder, text: &str, weight: u8, prefix: bool) -> PgResult<()> {
    let mut p = Parsed::default();
    p.add(config, text)?;
    if p.words.is_empty() {
        out.stop();
        return Ok(());
    }
    let (mut pos, mut positions) = (0, 0);
    for here in p.words.chunk_by(|a, b| a.pos == b.pos) {
        // stop words in between
        while pos > 0 && pos + 1 < here[0].pos {
            out.stop();
            if positions > 0 {
                out.operator(oper, 1);
            }
            positions += 1;
            pos += 1;
        }
        pos = here[0].pos;
        for (n, variant) in here.chunk_by(|a, b| a.lexeme.variant == b.lexeme.variant).enumerate() {
            for (i, w) in variant.iter().enumerate() {
                out.value(&w.lexeme.word, weight, w.lexeme.flags & TSL_PREFIX != 0 || prefix)?;
                if i > 0 {
                    out.operator(Item::AND, 0);
                }
            }
            if n > 0 {
                out.operator(Item::OR, 0);
            }
        }
        if positions > 0 {
            out.operator(oper, 1);
        }
        positions += 1;
    }
    Ok(())
}

/// to_tsquery() and its relatives: `oper` joins the words that one word of
/// the query becomes
pub fn to_tsquery(config: &Config, text: &str, syntax: Syntax, oper: u8) -> PgResult<TsQuery> {
    let mut notices = vec![];
    let items = tsquery::parse(text, syntax, &mut |out, w, weight, prefix| push_words(config, oper, out, w, weight, prefix), &mut notices)?;
    notices.into_iter().for_each(super::notice);
    Ok(TsQuery { items })
}

// ----------------------------------------------------------------------
// Headlines
// ----------------------------------------------------------------------

/// HeadlineWordEntry
#[derive(Clone, Default)]
struct Entry<'a> {
    selected: bool,
    within: bool,
    replace: bool,
    repeated: bool,
    skip: bool,
    kind: u8,
    word: &'a str,
    pos: i32,
    /// the operand of the query that it matches
    item: Option<usize>,
}

fn ignored(kind: u8) -> bool {
    matches!(kind, TAG_T | PROTOCOL | SPACE | XMLENTITY)
}

/// HLIDSKIP(): its parts come as well
fn skipped(kind: u8) -> bool {
    matches!(kind, URL_T | NUMHWORD | ASCIIHWORD | HWORD)
}

/// NONWORDTOKEN()
fn no_word(kind: u8) -> bool {
    kind == SPACE || kind == TAG_T || skipped(kind)
}

/// The options of a headline
pub struct Options {
    max_words: i32,
    min_words: i32,
    short_word: i32,
    max_fragments: i32,
    all: bool,
    start: String,
    stop: String,
    delimiter: String,
}

impl Options {
    /// The first part of prsd_headline(); the lengths are checked last
    pub fn new(list: &[DefElem]) -> PgResult<Options> {
        let mut o = Options { max_words: 35, min_words: 15, short_word: 3, max_fragments: 0, all: false, start: "<b>".into(), stop: "</b>".into(), delimiter: " ... ".into() };
        for d in list {
            let v = def_string(d)?;
            match d.name.to_ascii_lowercase().as_str() {
                "maxwords" => o.max_words = pg_strtoint32(&v)?,
                "minwords" => o.min_words = pg_strtoint32(&v)?,
                "shortword" => o.short_word = pg_strtoint32(&v)?,
                "maxfragments" => o.max_fragments = pg_strtoint32(&v)?,
                "startsel" => o.start = v,
                "stopsel" => o.stop = v,
                "fragmentdelimiter" => o.delimiter = v,
                "highlightall" => o.all = ["1", "on", "true", "t", "y", "yes"].iter().any(|w| v.eq_ignore_ascii_case(w)),
                _ => return pg_err!(code::INVALID_PARAMETER_VALUE, "unrecognized headline parameter: \"{}\"", d.name),
            }
        }
        if !o.all {
            let wrong = if o.min_words >= o.max_words {
                "MinWords must be less than MaxWords"
            } else if o.min_words <= 0 {
                "MinWords must be positive"
            } else if o.short_word < 0 {
                "ShortWord must be >= 0"
            } else if o.max_fragments < 0 {
                "MaxFragments must be >= 0"
            } else {
                ""
            };
            if !wrong.is_empty() {
                return Err(PgError::new(code::INVALID_PARAMETER_VALUE, wrong));
            }
        }
        for (what, v) in [("StartSel", &o.start), ("StopSel", &o.stop), ("FragmentDelimiter", &o.delimiter)] {
            if v.len() > i16::MAX as usize {
                return pg_err!(code::INVALID_PARAMETER_VALUE, "value for \"{what}\" is too long");
            }
        }
        Ok(o)
    }
}

/// HeadlineParsedText
struct Headline<'a> {
    words: Vec<Entry<'a>>,
    query: &'a TsQuery,
    options: &'a Options,
}

/// checkcondition_HL()
fn check(words: &[Entry], item: usize, data: Option<&mut Phrase>) -> Match {
    let mut here = words.iter().filter(|w| w.item == Some(item));
    let Some(d) = data else { return if here.next().is_some() { Match::Yes } else { Match::No } };
    for w in here {
        if d.pos.last().is_none_or(|p| pos_of(*p) < w.pos) {
            d.pos.push(make_pos(w.pos, 0));
        }
    }
    if d.pos.is_empty() { Match::No } else { Match::Yes }
}

/// hlparsetext()
fn headline_words<'a>(config: &Config, query: &TsQuery, text: &'a str) -> PgResult<Vec<Entry<'a>>> {
    let mut words: Vec<Entry> = vec![];
    let mut parser = Parser::new(text);
    let mut lexer = Lexer::new(config);
    let mut pos = 0;
    loop {
        let (kind, token) = parser.next()?.unwrap_or((0, ""));
        if token.len() > MAXSTRLEN {
            too_long();
            continue;
        }
        lexer.add(kind, token);
        loop {
            let lexemes = lexer.exec()?;
            if lexemes.is_some() {
                pos += 1;
            }
            // addHLParsedLex()
            let found = lexemes.as_deref().unwrap_or(&[]);
            for t in lexer.take_done() {
                if t.kind > 0 {
                    words.push(Entry { kind: t.kind, word: t.text, ..Entry::default() });
                }
                let mut at = pos;
                for l in found {
                    if l.flags & TSL_ADDPOS != 0 {
                        at += 1;
                    }
                    // hlfinditem()
                    let n = words.len() - 1;
                    words[n].pos = limit_pos(at);
                    for (i, item) in query.items.iter().enumerate() {
                        let Item::Val(v) = item else { continue };
                        if compare(&v.word, &l.word, v.prefix).is_eq() {
                            if words[n].item.is_some() {
                                words.push(Entry { item: Some(i), repeated: true, ..words[n].clone() });
                            } else {
                                words[n].item = Some(i);
                            }
                        }
                    }
                }
            }
            pos += found.iter().filter(|l| l.flags & TSL_ADDPOS != 0).count() as i32;
            if lexemes.is_none() {
                break;
            }
        }
        if kind == 0 {
            return Ok(words);
        }
    }
}

/// CoverPos
struct Cover {
    start: i32,
    end: i32,
    words: i32,
    found: i32,
    chosen: bool,
    excluded: bool,
}

impl Headline<'_> {
    fn word(&self, i: i32) -> &Entry<'_> {
        &self.words[i as usize]
    }

    fn counts(&self, i: i32) -> bool {
        !no_word(self.word(i).kind)
    }

    /// INTERESTINGWORD()
    fn interesting(&self, i: i32) -> bool {
        let w = self.word(i);
        w.item.is_some() && !w.repeated
    }

    /// BADENDPOINT()
    fn bad_end(&self, i: i32) -> bool {
        if i < 0 {
            return true;
        }
        let w = self.word(i);
        let no_end = no_word(w.kind) || ignored(w.kind) || matches!(w.kind, SCIENTIFIC | VERSIONNUMBER | DECIMAL_T | SIGNEDINT | UNSIGNEDINT);
        (no_end || w.word.len() as i32 <= self.options.short_word) && !self.interesting(i)
    }

    /// hlCover(): the next part of the text that matches the query
    fn cover(&self, places: &[Phrase], next: &mut i32) -> PgResult<Option<(i32, i32)>> {
        let mut pos = *next;
        loop {
            crate::interrupt::check_for_interrupts()?;
            let mut end = -1;
            for p in places {
                match p.pos.iter().map(|x| pos_of(*x)).find(|x| *x >= pos) {
                    Some(first) => end = end.max(first),
                    None => return Ok(None),
                }
            }
            if end < 0 {
                return Ok(None);
            }
            let mut begin = i32::MAX - 1;
            for p in places {
                begin = begin.min(p.pos.iter().rev().map(|x| pos_of(*x) - p.width).find(|x| *x <= end).unwrap_or(-1));
            }
            let begin = begin.max(pos);
            if begin <= end {
                let (mut from, mut to) = (None, None);
                for (i, w) in self.words.iter().enumerate().filter(|w| w.1.item.is_some()) {
                    if from.is_none() && w.pos >= begin {
                        from = Some(i);
                    }
                    if w.pos > end {
                        break;
                    }
                    to = Some(i);
                }
                if let (Some(from), Some(to)) = (from, to)
                    && to >= from
                {
                    let part = &self.words[from..=to];
                    if tsvector::execute(&self.query.items, 0, 0, &mut |i, _, d| check(part, i, d))? != Match::No {
                        *next = begin + 1;
                        return Ok(Some((from as i32, to as i32)));
                    }
                }
            }
            pos = begin + 1;
        }
    }

    /// mark_fragment()
    fn mark(&mut self, start: i32, end: i32) {
        for i in start..=end {
            let all = self.options.all;
            let w = &mut self.words[i as usize];
            w.selected |= w.item.is_some();
            w.replace |= !all && w.kind == TAG_T;
            w.skip |= skipped(w.kind);
            w.within = !w.repeated;
        }
    }

    /// The first words of the text, where nothing matches
    fn beginning(&self) -> i32 {
        let (mut words, mut end) = (0, -1);
        for i in 0..self.words.len() as i32 {
            if words >= self.options.min_words {
                break;
            }
            words += self.counts(i) as i32;
            end = i;
        }
        end
    }

    /// get_next_fragment(): a part of a cover that is not too long
    fn next_fragment(&self, start: &mut i32, end: &mut i32) -> (i32, i32) {
        for i in *start..=*end {
            *start = i;
            if self.interesting(i) {
                break;
            }
        }
        let (mut words, mut found) = (0, 0);
        let mut i = *start;
        while i <= *end && words < self.options.max_words {
            words += self.counts(i) as i32;
            found += self.interesting(i) as i32;
            i += 1;
        }
        if *end > i {
            *end = i;
            while i >= *start {
                *end = i;
                if self.interesting(i) {
                    break;
                }
                words -= self.counts(i) as i32;
                i -= 1;
            }
        }
        (words, found)
    }

    /// mark_hl_fragments()
    fn fragments(&mut self, places: &[Phrase]) -> PgResult<()> {
        let max = self.options.max_words;
        let count = self.words.len() as i32;
        let mut covers: Vec<Cover> = vec![];
        let mut next = 0;
        while let Some((p, q)) = self.cover(places, &mut next)? {
            let (mut start, mut end) = (p, q);
            while start <= end {
                let (words, found) = self.next_fragment(&mut start, &mut end);
                covers.push(Cover { start, end, words, found, chosen: false, excluded: false });
                start = end + 1;
                end = q;
            }
        }
        let mut marked = 0;
        for _ in 0..self.options.max_fragments {
            // the one with the most of the query, and the shortest of these
            let (mut best, mut found, mut words) = (None, 0, i32::MAX);
            for (i, c) in covers.iter().enumerate().filter(|c| !c.1.chosen && !c.1.excluded) {
                if found < c.found || found == c.found && words > c.words {
                    (best, found, words) = (Some(i), c.found, c.words);
                }
            }
            let Some(best) = best else { break };
            covers[best].chosen = true;
            let Cover { mut start, mut end, mut words, .. } = covers[best];
            if words < max {
                // stretch it on both sides
                let most = (max - words) / 2;
                let (mut stretch, mut mark) = (0, start);
                let mut i = start - 1;
                while i >= 0 && stretch < most && !self.word(i).within {
                    if self.counts(i) {
                        words += 1;
                        stretch += 1;
                    }
                    mark = i;
                    i -= 1;
                }
                i = mark;
                while i < start && self.bad_end(i) {
                    words -= self.counts(i) as i32;
                    i += 1;
                }
                start = i;
                mark = end;
                i = end + 1;
                while i < count && words < max && !self.word(i).within {
                    words += self.counts(i) as i32;
                    mark = i;
                    i += 1;
                }
                i = mark;
                while i > end && self.bad_end(i) {
                    words -= self.counts(i) as i32;
                    i -= 1;
                }
                end = i;
            }
            (covers[best].start, covers[best].end, covers[best].words) = (start, end, words);
            self.mark(start, end);
            marked += 1;
            for (i, c) in covers.iter_mut().enumerate() {
                if i != best && (c.start >= start && c.start <= end || c.end >= start && c.end <= end || c.start < start && c.end > end) {
                    c.excluded = true;
                }
            }
        }
        if marked == 0 {
            let end = self.beginning();
            self.mark(0, end);
        }
        Ok(())
    }

    /// mark_hl_words()
    fn best_part(&mut self, places: &[Phrase]) -> PgResult<()> {
        let count = self.words.len() as i32;
        if self.options.all {
            self.mark(0, count - 1);
            return Ok(());
        }
        let (min, max) = (self.options.min_words, self.options.max_words);
        let (mut next, mut best, mut best_found, mut best_whole) = (0, (-1, -1), -1, false);
        while let Some((p, q)) = self.cover(places, &mut next)? {
            let (mut words, mut found) = (0, 0);
            let (mut begin, mut end) = (p, p);
            let mut i = p;
            while i <= q && words < max {
                words += self.counts(i) as i32;
                found += self.interesting(i) as i32;
                end = i;
                i += 1;
            }
            if words < max {
                // too short: more after it
                i -= 1;
                while i < count && words < max {
                    if i > q {
                        words += self.counts(i) as i32;
                        found += self.interesting(i) as i32;
                    }
                    end = i;
                    if !self.bad_end(i) && words >= min {
                        break;
                    }
                    i += 1;
                }
                if words < min {
                    // and before it
                    i = p - 1;
                    while i >= 0 {
                        words += self.counts(i) as i32;
                        found += self.interesting(i) as i32;
                        if words >= max || !self.bad_end(i) && words >= min {
                            break;
                        }
                        i -= 1;
                    }
                    begin = i.max(0);
                }
            } else {
                // too long: less of it
                i = i.min(q);
                while words > min && self.bad_end(i) {
                    words -= self.counts(i) as i32;
                    found -= self.interesting(i) as i32;
                    end = i - 1;
                    i -= 1;
                }
            }
            let whole = begin <= p && end >= q;
            if whole && !best_whole || whole == best_whole && (found > best_found || found == best_found && !self.bad_end(end) && self.bad_end(best.1)) {
                (best, best_found, best_whole) = ((begin, end), found, whole);
            }
        }
        if best_found < 0 {
            best = (0, self.beginning());
        }
        self.mark(best.0, best.1);
        Ok(())
    }

    /// generateHeadline()
    fn text(&self) -> String {
        let mut out = String::new();
        let (mut fragments, mut inside) = (0, false);
        let o = self.options;
        for w in self.words.iter().filter(|w| !w.repeated) {
            if !w.within {
                inside = false;
                continue;
            }
            if !inside {
                inside = true;
                fragments += 1;
                if fragments > 1 {
                    out.push_str(&o.delimiter);
                }
            }
            if w.replace {
                out.push(' ');
            } else if !w.skip {
                if w.selected {
                    out.push_str(&o.start);
                }
                out.push_str(w.word);
                if w.selected {
                    out.push_str(&o.stop);
                }
            }
        }
        out
    }
}

/// ts_headline()
pub fn headline(config: &Config, text: &str, query: &TsQuery, options: &Options) -> PgResult<String> {
    let words = headline_words(config, query, text)?;
    let mut places = vec![];
    if !query.items.is_empty() {
        places = tsvector::locations(&query.items, 0, &mut |i, _, d| check(&words, i, d))?.unwrap_or_default();
    }
    let mut h = Headline { words, query, options };
    if options.max_fragments == 0 { h.best_part(&places)? } else { h.fragments(&places)? }
    Ok(h.text())
}
