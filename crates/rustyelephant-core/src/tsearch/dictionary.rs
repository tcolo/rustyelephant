//! Dictionaries: what they make of a word. Ports of dict_simple.c,
//! dict_synonym.c, dict_thesaurus.c, dict_ispell.c (src/backend/tsearch) and
//! dict_snowball.c (src/backend/snowball) of PostgreSQL 19.0.
//!
//! Portions Copyright (c) 1996-2026, PostgreSQL Global Development Group
//! Portions Copyright (c) 1994, Regents of the University of California

use super::files::{is_space, open, StopList, CONFIG_FILE_ERROR};
use super::spell::Ispell;
use crate::ast::DefElem;
use crate::error::{code, PgError, PgResult};
use crate::pg_err;
use crate::operatorcmds::{def_bool, def_string};
use std::collections::HashMap;
use std::sync::Arc;

pub const TSL_ADDPOS: u8 = 1;
pub const TSL_PREFIX: u8 = 2;
pub const TSL_FILTER: u8 = 4;

/// TSLexeme
#[derive(Clone, Debug, PartialEq)]
pub struct Lexeme {
    pub word: String,
    pub variant: u16,
    pub flags: u8,
}

impl Lexeme {
    fn new(word: String) -> Lexeme {
        Lexeme { word, variant: 0, flags: 0 }
    }
}

/// DictSubState: of a dictionary that wants to see more words
#[derive(Default)]
pub struct State {
    pub is_end: bool,
    pub get_next: bool,
    matches: Vec<Entry>,
}

/// What a dictionary says of a word: nothing if it does not know it, no
/// lexemes if it is a stop word
pub type Lexized = Option<Vec<Lexeme>>;

pub enum Dictionary {
    Simple { stop: StopList, accept: bool },
    Synonym { words: HashMap<String, (String, u8)>, case_sensitive: bool },
    Snowball { stop: StopList, stem: rustyelephant_snowball::Stemmer },
    Ispell { stop: StopList, spell: Box<Ispell> },
    Thesaurus(Box<Thesaurus>),
}

/// The built-in templates
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum Kind {
    Simple,
    Synonym,
    Ispell,
    Thesaurus,
    Snowball,
}

fn invalid(m: impl Into<String>) -> PgError {
    PgError::new(code::INVALID_PARAMETER_VALUE, m)
}

fn once<T>(slot: &mut Option<T>, value: impl FnOnce() -> PgResult<T>, name: &str) -> PgResult<()> {
    if slot.is_some() {
        return Err(invalid(format!("multiple {name} parameters")));
    }
    *slot = Some(value()?);
    Ok(())
}

impl Dictionary {
    /// The template's init method. `other` finds a dictionary by its name
    pub fn new(kind: Kind, options: &[DefElem], other: &mut dyn FnMut(&str) -> PgResult<Arc<Dictionary>>) -> PgResult<Dictionary> {
        let stop_words = |d: &DefElem| StopList::read(&def_string(d)?);
        let mut stop = None;
        Ok(match kind {
            Kind::Simple => {
                let mut accept = None;
                for d in options {
                    match d.name.as_str() {
                        "stopwords" => once(&mut stop, || stop_words(d), "StopWords")?,
                        "accept" => once(&mut accept, || def_bool(d), "Accept")?,
                        n => return Err(invalid(format!("unrecognized simple dictionary parameter: \"{n}\""))),
                    }
                }
                Dictionary::Simple { stop: stop.unwrap_or_default(), accept: accept.unwrap_or(true) }
            }
            Kind::Synonym => {
                let (mut file, mut case_sensitive) = (None, false);
                for d in options {
                    match d.name.as_str() {
                        "synonyms" => file = Some(def_string(d)?),
                        "casesensitive" => case_sensitive = def_bool(d)?,
                        n => return Err(invalid(format!("unrecognized synonym parameter: \"{n}\""))),
                    }
                }
                let file = file.ok_or_else(|| invalid("missing Synonyms parameter"))?;
                Dictionary::Synonym { words: synonyms(&file, case_sensitive)?, case_sensitive }
            }
            Kind::Snowball => {
                let mut stem = None;
                for d in options {
                    match d.name.as_str() {
                        "stopwords" => once(&mut stop, || stop_words(d), "StopWords")?,
                        "language" => once(&mut stem, || stemmer(&def_string(d)?), "Language")?,
                        n => return Err(invalid(format!("unrecognized Snowball parameter: \"{n}\""))),
                    }
                }
                Dictionary::Snowball { stem: stem.ok_or_else(|| invalid("missing Language parameter"))?, stop: stop.unwrap_or_default() }
            }
            Kind::Ispell => {
                let mut spell = Box::new(Ispell::default());
                let (mut dict, mut affixes) = (None, None);
                for d in options {
                    match d.name.as_str() {
                        "dictfile" => once(&mut dict, || spell.import_dictionary(&def_string(d)?), "DictFile")?,
                        "afffile" => once(&mut affixes, || spell.import_affixes(&def_string(d)?), "AffFile")?,
                        "stopwords" => once(&mut stop, || stop_words(d), "StopWords")?,
                        n => return Err(invalid(format!("unrecognized Ispell parameter: \"{n}\""))),
                    }
                }
                if affixes.is_none() {
                    return Err(invalid("missing AffFile parameter"));
                }
                if dict.is_none() {
                    return Err(invalid("missing DictFile parameter"));
                }
                spell.sort_dictionary()?;
                spell.sort_affixes()?;
                Dictionary::Ispell { spell, stop: stop.unwrap_or_default() }
            }
            Kind::Thesaurus => {
                let (mut read, mut sub) = (None, None);
                for d in options {
                    match d.name.as_str() {
                        "dictfile" => once(&mut read, || read_thesaurus(&def_string(d)?), "DictFile")?,
                        "dictionary" => once(&mut sub, || def_string(d), "Dictionary")?,
                        n => return Err(invalid(format!("unrecognized Thesaurus parameter: \"{n}\""))),
                    }
                }
                let read = read.ok_or_else(|| invalid("missing DictFile parameter"))?;
                let sub = other(&sub.ok_or_else(|| invalid("missing Dictionary parameter"))?)?;
                Dictionary::Thesaurus(Box::new(Thesaurus::compile(read, sub)?))
            }
        })
    }

    /// The template's lexize method. No state: the caller has a single word
    pub fn lexize(&self, word: &str, state: Option<&mut State>) -> PgResult<Lexized> {
        Ok(match self {
            // dsimple_lexize()
            Dictionary::Simple { stop, accept } => {
                let w = crate::adt::ctype::lower_default(word);
                if w.is_empty() || stop.has(&w) {
                    Some(vec![])
                } else {
                    accept.then(|| vec![Lexeme::new(w)])
                }
            }
            // dsynonym_lexize()
            Dictionary::Synonym { words, case_sensitive } => {
                let found = if *case_sensitive { words.get(word) } else { words.get(&crate::adt::ctype::lower_default(word)) };
                found.filter(|_| !word.is_empty()).map(|(w, flags)| vec![Lexeme { flags: *flags, ..Lexeme::new(w.clone()) }])
            }
            // dsnowball_lexize(). (Longer strings are no words of any language)
            Dictionary::Snowball { stop, stem } => {
                let w = crate::adt::ctype::lower_default(word);
                Some(if word.len() > 1000 {
                    vec![Lexeme::new(w)]
                } else if w.is_empty() || stop.has(&w) {
                    vec![]
                } else {
                    let s = stem(&w);
                    vec![Lexeme::new(if s.is_empty() { w } else { s })]
                })
            }
            // dispell_lexize()
            Dictionary::Ispell { stop, spell } => {
                if word.is_empty() {
                    return Ok(None);
                }
                spell.normalize(&crate::adt::ctype::lower_default(word))?.map(|l| l.into_iter().filter(|x| !stop.has(&x.0)).map(|(word, variant)| Lexeme { word, variant, flags: 0 }).collect())
            }
            Dictionary::Thesaurus(t) => match state {
                Some(s) => t.lexize(word, s)?,
                None => return pg_err!(code::INTERNAL_ERROR, "forbidden call of thesaurus or nested call"),
            },
        })
    }
}

/// locate_stem_module()
fn stemmer(language: &str) -> PgResult<rustyelephant_snowball::Stemmer> {
    let found = rustyelephant_snowball::LANGUAGES.iter().find(|l| l.0.eq_ignore_ascii_case(language));
    found.map(|l| l.1).ok_or_else(|| PgError::new(code::UNDEFINED_OBJECT, format!("no Snowball stemmer available for language \"{language}\" and encoding \"UTF8\"")))
}

/// The file of dsynonym_init()
fn synonyms(file: &str, case_sensitive: bool) -> PgResult<HashMap<String, (String, u8)>> {
    let mut words = HashMap::new();
    open(file, "syn", "synonym")?.lines(|line| {
        let mut parts = line.split(is_space).filter(|w| !w.is_empty());
        if let (Some(from), Some(to)) = (parts.next(), parts.next()) {
            let (to, flags) = match to.strip_suffix('*') {
                Some(t) if !t.is_empty() => (t, TSL_PREFIX),
                _ => (to, 0),
            };
            let of = |s: &str| if case_sensitive { s.to_string() } else { crate::adt::ctype::lower_default(s) };
            // (of several, which one bsearch() finds is not defined)
            words.entry(of(from)).or_insert((of(to), flags));
        }
        Ok(true)
    })?;
    Ok(words)
}

// ----------------------------------------------------------------------
// Thesaurus
// ----------------------------------------------------------------------

/// LexemeInfo: which phrase has the word, where, and how many lexemes its
/// variant has
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
struct Entry {
    phrase: u32,
    pos: u16,
    variants: u16,
}

/// DictThesaurus
pub struct Thesaurus {
    sub: Arc<Dictionary>,
    /// None stands for a stop word
    words: HashMap<Option<String>, Vec<Entry>>,
    /// TheSubstitute: the last position of the phrase, and what it becomes
    phrases: Vec<(u16, Vec<Lexeme>)>,
}

/// The rules of a file: the words of a phrase, and what it becomes; true:
/// the word as it is
type Rules = Vec<(Vec<String>, Vec<(String, bool)>)>;

/// thesaurusRead()
fn read_thesaurus(file: &str) -> PgResult<Rules> {
    #[derive(PartialEq)]
    enum At {
        WaitWord,
        Word,
        WaitResult,
        Result,
    }
    let wrong = |m: &str| Err(PgError::new(CONFIG_FILE_ERROR, m));
    let mut rules: Rules = vec![];
    open(file, "ths", "thesaurus")?.lines(|line| {
        let line = line.trim_start_matches(is_space);
        if line.is_empty() || line.starts_with('#') {
            return Ok(true);
        }
        let (mut from, mut to) = (vec![], vec![]);
        let (mut at, mut begin, mut as_is) = (At::WaitWord, 0, false);
        for (i, c) in line.char_indices() {
            match at {
                At::WaitWord if c == ':' => {
                    if from.is_empty() {
                        return wrong("unexpected delimiter");
                    }
                    at = At::WaitResult;
                }
                At::WaitWord if !is_space(c) => (begin, at) = (i, At::Word),
                At::Word if c == ':' || is_space(c) => {
                    from.push(line[begin..i].to_string());
                    at = if c == ':' { At::WaitResult } else { At::WaitWord };
                }
                At::WaitResult if !is_space(c) => {
                    as_is = c == '*';
                    begin = if matches!(c, '*' | '\\') { i + 1 } else { i };
                    at = At::Result;
                }
                At::Result if is_space(c) => {
                    if i == begin {
                        return wrong("unexpected end of line or lexeme");
                    }
                    to.push((line[begin..i].to_string(), as_is));
                    at = At::WaitResult;
                }
                _ => {}
            }
        }
        if at == At::Result {
            if begin == line.len() {
                return wrong("unexpected end of line or lexeme");
            }
            to.push((line[begin..].to_string(), as_is));
        }
        if from.is_empty() || to.is_empty() {
            return wrong("unexpected end of line");
        }
        if from.len() > 0xFFFF || to.len() > 0xFFFF {
            return wrong("too many lexemes in thesaurus entry");
        }
        rules.push((from, to));
        Ok(true)
    })?;
    Ok(rules)
}

impl Thesaurus {
    /// compileTheLexeme() and compileTheSubstitute()
    fn compile(rules: Rules, sub: Arc<Dictionary>) -> PgResult<Thesaurus> {
        let wrong = |what: &str, word: &str, how: &str, rule: usize| PgError::new(CONFIG_FILE_ERROR, format!("thesaurus {what} word \"{word}\" {how} (rule {})", rule + 1));
        let mut words: HashMap<Option<String>, Vec<Entry>> = HashMap::new();
        for (n, (from, _)) in rules.iter().enumerate() {
            for (pos, w) in from.iter().enumerate() {
                let (phrase, pos) = (n as u32, pos as u16);
                if w == "?" {
                    words.entry(None).or_default().push(Entry { phrase, pos, variants: 1 });
                    continue;
                }
                let lexemes = sub.lexize(w, None)?.ok_or_else(|| wrong("sample", w, "isn't recognized by subdictionary", n))?;
                if lexemes.is_empty() {
                    return Err(wrong("sample", w, "is a stop word", n).with_hint("Use \"?\" to represent a stop word within a sample phrase."));
                }
                for same in lexemes.chunk_by(|a, b| a.variant == b.variant) {
                    for l in same {
                        words.entry(Some(l.word.clone())).or_default().push(Entry { phrase, pos, variants: same.len() as u16 });
                    }
                }
            }
        }
        for e in words.values_mut() {
            e.sort_unstable();
            e.dedup();
        }
        let mut phrases = Vec::with_capacity(rules.len());
        for (n, (from, to)) in rules.into_iter().enumerate() {
            let mut out: Vec<Lexeme> = vec![];
            for (i, (w, as_is)) in to.into_iter().enumerate() {
                let mut l = if as_is { vec![Lexeme { variant: i as u16, ..Lexeme::new(w) }] } else {
                    match sub.lexize(&w, None)? {
                        None => return Err(wrong("substitute", &w, "isn't recognized by subdictionary", n)),
                        Some(l) if l.is_empty() => return Err(wrong("substitute", &w, "is a stop word", n)),
                        Some(l) => l,
                    }
                };
                if !out.is_empty() {
                    l[0].flags |= TSL_ADDPOS;
                }
                out.append(&mut l);
            }
            phrases.push((from.len() as u16 - 1, out));
        }
        Ok(Thesaurus { sub, words, phrases })
    }

    /// thesaurus_lexize()
    fn lexize(&self, word: &str, state: &mut State) -> PgResult<Lexized> {
        if state.is_end {
            return Ok(None);
        }
        let stored = std::mem::take(&mut state.matches);
        let pos = stored.first().map_or(0, |e| e.pos.wrapping_add(1));
        // (the newest first, as the C code links them)
        let mut found: Vec<Entry> = vec![];
        let entries = |w: Option<String>| self.words.get(&w).map(Vec::as_slice);
        match self.sub.lexize(word, None)? {
            Some(l) if l.is_empty() => {
                if let Some(e) = entries(None) {
                    find_variant(&mut found, &stored, pos, vec![e]);
                }
            }
            Some(l) => {
                for same in l.chunk_by(|a, b| a.variant == b.variant) {
                    if let Some(lists) = same.iter().map(|x| entries(Some(x.word.clone()))).collect::<Option<Vec<_>>>() {
                        find_variant(&mut found, &stored, pos, lists);
                    }
                }
            }
            None => {}
        }
        if found.is_empty() {
            state.get_next = false;
            return Ok(None);
        }
        // checkMatch()
        let at = found.iter().position(|e| self.phrases[e.phrase as usize].0 == pos);
        state.get_next = at.is_none_or(|i| found.len() > 1 && (i > 0 || i + 1 < found.len()));
        let result = at.map(|i| self.phrases[found[i].phrase as usize].1.clone());
        state.matches = found;
        Ok(result)
    }
}

/// findVariant(): the phrases that all the lists have at the position and
/// that were possible before
fn find_variant(found: &mut Vec<Entry>, stored: &[Entry], pos: u16, mut lists: Vec<&[Entry]>) {
    let n = lists.len();
    let has = |l: &[Entry], phrase: u32| l.iter().any(|e| e.phrase == phrase);
    loop {
        let Some(mut at) = lists[0].first().copied() else { return };
        let mut i = 0;
        while i < n {
            while lists[i].first().is_some_and(|e| e.phrase < at.phrase) {
                lists[i] = &lists[i][1..];
            }
            let Some(e) = lists[i].first() else { return };
            if e.phrase > at.phrase {
                (at, i) = (*e, 0);
                continue;
            }
            loop {
                let Some(e) = lists[i].first() else { return };
                if e.phrase != at.phrase || e.pos == pos && e.variants as usize == n {
                    break;
                }
                lists[i] = &lists[i][1..];
            }
            let e = lists[i][0];
            i = if e.phrase != at.phrase { 0 } else { i + 1 };
            at = e;
        }
        if (stored.is_empty() || has(stored, at.phrase)) && !has(found, at.phrase) {
            found.insert(0, at);
        }
        for l in &mut lists {
            *l = &l[1..];
        }
    }
}
