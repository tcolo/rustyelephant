//! Ispell, MySpell and Hunspell dictionaries: ports of
//! src/backend/tsearch/spell.c and regis.c (PostgreSQL 19.0).
//!
//! Portions Copyright (c) 1996-2026, PostgreSQL Global Development Group
//! Portions Copyright (c) 1994, Regents of the University of California

use super::files::{is_space, open, CONFIG_FILE_ERROR};
use crate::adt::ctype::is_alpha;
use crate::adt::regexp::{re_match, REG_ADVANCED};
use crate::error::{PgError, PgResult};
use std::cmp::Ordering;

const COMPOUND_ONLY: u8 = 0x01;
const COMPOUND_BEGIN: u8 = 0x02;
const COMPOUND_MIDDLE: u8 = 0x04;
const COMPOUND_LAST: u8 = 0x08;
const COMPOUND_FLAG: u8 = COMPOUND_BEGIN | COMPOUND_MIDDLE | COMPOUND_LAST;
const COMPOUND_MASK: u8 = 0x0f;
const COMPOUND_PERMIT: u8 = 0x10;
const COMPOUND_FORBID: u8 = 0x20;
const CROSS_PRODUCT: u8 = 0x40;
const MAX_NORM: usize = 1024;
const MAXNORMLEN: usize = 256;
const FLAGNUM_MAXSIZE: i64 = 1 << 16;

fn wrong(m: impl Into<String>) -> PgError {
    PgError::new(CONFIG_FILE_ERROR, m)
}

/// FlagMode: how flags are written
#[derive(Clone, Copy, PartialEq, Default)]
enum FlagMode {
    #[default]
    Char,
    Long,
    Num,
}

/// Regis: a simple pattern of letters and classes of letters
struct Regis {
    suffix: bool,
    /// each with the letters, and whether they are those that it must not be
    nodes: Vec<(bool, String)>,
}

impl Regis {
    /// RS_isRegis() and RS_compile(). None: not such a pattern
    fn compile(suffix: bool, s: &str) -> Option<Regis> {
        let mut nodes: Vec<(bool, String)> = vec![];
        let mut it = s.chars();
        while let Some(c) = it.next() {
            if is_alpha(c) {
                nodes.push((false, c.to_string()));
            } else if c == '[' {
                let mut node = (false, String::new());
                loop {
                    match it.next()? {
                        '^' if !node.0 && node.1.is_empty() => node.0 = true,
                        c if is_alpha(c) => node.1.push(c),
                        ']' if node.0 || !node.1.is_empty() => break,
                        _ => return None,
                    }
                }
                nodes.push(node);
            } else {
                return None;
            }
        }
        Some(Regis { suffix, nodes })
    }

    /// RS_execute()
    fn matches(&self, word: &str) -> bool {
        let n = word.chars().count();
        if n < self.nodes.len() {
            return false;
        }
        let skip = if self.suffix { n - self.nodes.len() } else { 0 };
        word.chars().skip(skip).zip(&self.nodes).all(|(c, (not, letters))| letters.contains(c) != *not)
    }
}

enum Pattern {
    Simple,
    Regis(Regis),
    Regex(String),
}

/// AFFIX
struct Affix {
    flag: String,
    suffix: bool,
    flags: u8,
    pattern: Pattern,
    find: String,
    repl: String,
}

/// SPNodeData and SPNode
struct WordNode {
    val: u8,
    is_word: bool,
    compound: u8,
    affix: usize,
    next: Words,
}
type Words = Option<Vec<WordNode>>;

/// AffixNodeData and AffixNode
struct AffixNode {
    val: u8,
    affixes: Vec<usize>,
    next: Option<Box<AffixNodes>>,
}
#[derive(Default)]
struct AffixNodes {
    void: bool,
    data: Vec<AffixNode>,
}

/// CompoundAffixFlag
struct CompoundFlag {
    flag: String,
    num: i64,
    value: u8,
}

/// CMPDAffix
struct CompoundAffix {
    affix: String,
    suffix: bool,
}

/// IspellDict
#[derive(Default)]
pub struct Ispell {
    affixes: Vec<Affix>,
    prefixes: Option<Box<AffixNodes>>,
    suffixes: Option<Box<AffixNodes>>,
    words: Words,
    /// sets of flags
    sets: Vec<Option<String>>,
    use_aliases: bool,
    compound_affixes: Vec<CompoundAffix>,
    use_compound: bool,
    mode: FlagMode,
    compound_flags: Vec<CompoundFlag>,
    /// the words with their flags, while the dictionary is built
    spell: Vec<(String, String)>,
}

/// strtol(): the number and the rest; none if there is no number
fn number(s: &str) -> Option<(i64, &str)> {
    let t = s.trim_start_matches(is_space);
    let digits = t.strip_prefix(['+', '-']).unwrap_or(t);
    let n = digits.bytes().take_while(u8::is_ascii_digit).count();
    let end = t.len() - digits.len() + n;
    (n > 0).then(|| t[..end].parse().ok().map(|v| (v, &t[end..]))).flatten()
}

/// parseNumericAffixFlag()
fn numeric_flag(s: &str) -> PgResult<i64> {
    let (n, _) = number(s).ok_or_else(|| wrong(format!("invalid affix flag \"{s}\"")))?;
    if (0..=FLAGNUM_MAXSIZE).contains(&n) { Ok(n) } else { Err(wrong(format!("affix flag \"{s}\" is out of range"))) }
}

/// One field of a line of an affix file: get_nextfield()
fn next_field<'a>(s: &mut &'a str) -> Option<&'a str> {
    let t = s.trim_start_matches(is_space);
    if t.is_empty() || t.starts_with('#') {
        *s = "";
        return None;
    }
    let end = t.find(is_space).unwrap_or(t.len());
    *s = &t[end..];
    Some(&t[..end])
}

/// parse_affentry(): a rule in the format of ispell, `mask > -find,repl`
fn old_rule(s: &str) -> PgResult<Option<(String, String, String)>> {
    #[derive(PartialEq)]
    enum At {
        WaitMask,
        Mask,
        WaitFind,
        Find,
        WaitRepl,
        Repl,
    }
    let (mut mask, mut find, mut repl) = (String::new(), String::new(), String::new());
    let mut at = At::WaitMask;
    for c in s.chars() {
        let alpha = is_alpha(c);
        match at {
            At::WaitMask if c == '#' => return Ok(None),
            At::WaitMask if !is_space(c) => {
                mask.push(c);
                at = At::Mask;
            }
            At::Mask if c == '>' => at = At::WaitFind,
            At::Mask if !is_space(c) => mask.push(c),
            At::WaitFind if c == '-' => at = At::Find,
            At::WaitFind if alpha || c == '\'' => {
                repl.push(c);
                at = At::Repl;
            }
            At::Find if c == ',' => at = At::WaitRepl,
            At::Find if alpha => find.push(c),
            At::WaitRepl if c == '-' => break,
            At::WaitRepl if alpha => {
                repl.push(c);
                at = At::Repl;
            }
            At::Repl if c == '#' => break,
            At::Repl if alpha => repl.push(c),
            _ if is_space(c) => {}
            _ => return Err(wrong("syntax error")),
        }
    }
    Ok((!mask.is_empty() && (!find.is_empty() || !repl.is_empty())).then_some((mask, find, repl)))
}

/// The byte of a word at a level: from its end for suffixes
fn byte_at(w: &[u8], level: usize, suffix: bool) -> u8 {
    if suffix { w[w.len() - 1 - level] } else { w[level] }
}

impl Ispell {
    /// getNextFlagFromString()
    fn next_flag(&self, s: &mut &str) -> PgResult<String> {
        let whole = *s;
        match self.mode {
            FlagMode::Num => {
                let (n, rest) = number(s).ok_or_else(|| wrong(format!("invalid affix flag \"{s}\"")))?;
                if !(0..=FLAGNUM_MAXSIZE).contains(&n) {
                    return Err(wrong(format!("affix flag \"{s}\" is out of range")));
                }
                *s = rest;
                let mut comma = false;
                while let Some(c) = s.chars().next() {
                    if c.is_ascii_digit() {
                        if !comma {
                            return Err(wrong(format!("invalid affix flag \"{s}\"")));
                        }
                        break;
                    } else if c == ',' {
                        if comma {
                            return Err(wrong(format!("invalid affix flag \"{s}\"")));
                        }
                        comma = true;
                    } else if !is_space(c) {
                        return Err(wrong(format!("invalid character in affix flag \"{s}\"")));
                    }
                    *s = &s[c.len_utf8()..];
                }
                Ok(n.to_string())
            }
            m => {
                let n = if m == FlagMode::Long { 2 } else { 1 };
                let end = s.char_indices().nth(n).map_or(s.len(), |x| x.0);
                let flag = s[..end].to_string();
                *s = &s[end..];
                if m == FlagMode::Long && flag.chars().count() < 2 {
                    return Err(wrong(format!("invalid affix flag \"{whole}\" with \"long\" flag value")));
                }
                Ok(flag)
            }
        }
    }

    /// IsAffixFlagInUse(): is the flag in the set?
    fn has_flag(&self, set: usize, flag: &str) -> PgResult<bool> {
        if flag.is_empty() {
            return Ok(true);
        }
        let mut s = self.set(set);
        while !s.is_empty() {
            if self.next_flag(&mut s)? == flag {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn set(&self, n: usize) -> &str {
        self.sets.get(n).and_then(Option::as_deref).unwrap_or("")
    }

    /// NIImportDictionary()
    pub fn import_dictionary(&mut self, file: &str) -> PgResult<()> {
        open(file, "dict", "dictionary")?.lines(|line| {
            let (word, flags) = line.split_once('/').unwrap_or((line, ""));
            let flags = flags.split(|c: char| !c.is_ascii_graphic()).next().unwrap_or("");
            let word = word.split(is_space).next().unwrap_or("");
            self.spell.push((crate::adt::ctype::lower_default(word), flags.to_string()));
            Ok(true)
        })
    }

    /// FindWord()
    fn find_word(&self, word: &str, affix: &str, flag: u8) -> PgResult<bool> {
        let flag = flag & COMPOUND_MASK;
        let mut node = self.words.as_ref();
        let w = word.as_bytes();
        for (i, c) in w.iter().enumerate() {
            let Some(n) = node else { return Ok(false) };
            let Ok(k) = n.binary_search_by_key(c, |d| d.val) else { return Ok(false) };
            let d = &n[k];
            if i + 1 == w.len() && d.is_word {
                if if flag == 0 { d.compound & COMPOUND_ONLY != 0 } else { flag & d.compound == 0 } {
                    return Ok(false);
                }
                return self.has_flag(d.affix, affix);
            }
            node = d.next.as_ref();
        }
        Ok(false)
    }

    /// NIAddAffix()
    fn add_affix(&mut self, flag: &str, flags: u8, mask: &str, find: &str, repl: &str, suffix: bool) -> PgResult<()> {
        let pattern = if mask == "." || mask.is_empty() {
            Pattern::Simple
        } else if let Some(r) = Regis::compile(suffix, mask) {
            Pattern::Regis(r)
        } else {
            let p = if suffix { format!("{mask}$") } else { format!("^{mask}") };
            re_match("", &p, REG_ADVANCED)?;
            Pattern::Regex(p)
        };
        let flags = if flags & (COMPOUND_ONLY | COMPOUND_PERMIT) != 0 && flags & COMPOUND_FLAG == 0 { flags | COMPOUND_FLAG } else { flags };
        self.affixes.push(Affix { flag: flag.into(), suffix, flags, pattern, find: find.into(), repl: repl.into() });
        Ok(())
    }

    /// addCompoundAffixFlagValue()
    fn add_compound_flag(&mut self, s: &str, value: u8) -> PgResult<()> {
        let s = s.trim_start_matches(is_space);
        if s.is_empty() {
            return Err(wrong("syntax error"));
        }
        let flag = s.split(is_space).next().unwrap_or("").to_string();
        self.compound_flags.push(CompoundFlag { flag, num: 0, value });
        self.use_compound = true;
        Ok(())
    }

    fn compare_flags(&self, a: (&str, i64), b: (&str, i64)) -> Ordering {
        if self.mode == FlagMode::Num { a.1.cmp(&b.1) } else { a.0.cmp(b.0) }
    }

    /// finalizeCompoundAffixFlags()
    fn finish_compound_flags(&mut self, sort: bool) -> PgResult<()> {
        let mut all = std::mem::take(&mut self.compound_flags);
        if self.mode == FlagMode::Num {
            for f in &mut all {
                f.num = numeric_flag(&f.flag)?;
            }
        }
        if sort {
            pg_qsort(&mut all, &mut |a, b| self.compare_flags((&a.flag, a.num), (&b.flag, b.num)));
        }
        self.compound_flags = all;
        Ok(())
    }

    /// getCompoundAffixFlagValue()
    fn compound_value(&self, s: &str) -> PgResult<u8> {
        let mut value = 0;
        if self.compound_flags.is_empty() {
            return Ok(0);
        }
        let mut s = s;
        while !s.is_empty() {
            let f = self.next_flag(&mut s)?;
            let num = if self.mode == FlagMode::Num { numeric_flag(&f)? } else { 0 };
            if let Ok(i) = bsearch(&self.compound_flags, |x| self.compare_flags((&f, num), (&x.flag, x.num))) {
                value |= self.compound_flags[i].value;
            }
        }
        Ok(value)
    }

    /// getAffixFlagSet()
    fn flag_set(&self, s: &str) -> PgResult<String> {
        if !self.use_aliases || s.is_empty() {
            return Ok(s.to_string());
        }
        let bad = || wrong(format!("invalid affix alias \"{s}\""));
        let (n, _) = number(s).ok_or_else(bad)?;
        let count = self.sets.len() as i64;
        if n > 0 && n < count {
            self.sets[n as usize].clone().ok_or_else(bad)
        } else if n > count {
            Err(bad())
        } else {
            Ok(String::new())
        }
    }

    /// NIImportOOAffixes(): the formats of MySpell and Hunspell
    fn import_new_affixes(&mut self, file: &str) -> PgResult<()> {
        self.use_compound = false;
        self.use_aliases = false;
        self.mode = FlagMode::Char;
        let file = open(file, "affix", "affix")?;
        let skip = |l: &str| l.is_empty() || l.starts_with(is_space) || l.starts_with('#');
        file.lines(|line| {
            if skip(line) {
                return Ok(true);
            }
            const COMPOUND: [(&str, u8); 8] = [
                ("COMPOUNDFLAG", COMPOUND_FLAG),
                ("COMPOUNDBEGIN", COMPOUND_BEGIN),
                ("COMPOUNDLAST", COMPOUND_LAST),
                ("COMPOUNDEND", COMPOUND_LAST),
                ("COMPOUNDMIDDLE", COMPOUND_MIDDLE),
                ("ONLYINCOMPOUND", COMPOUND_ONLY),
                ("COMPOUNDPERMITFLAG", COMPOUND_PERMIT),
                ("COMPOUNDFORBIDFLAG", COMPOUND_FORBID),
            ];
            if let Some((name, value)) = COMPOUND.iter().find(|c| line.starts_with(c.0)) {
                self.add_compound_flag(&line[name.len()..], *value)?;
            } else if let Some(s) = line.strip_prefix("FLAG") {
                let s = s.trim_start_matches(is_space);
                if s.starts_with("long") {
                    self.mode = FlagMode::Long;
                } else if s.starts_with("num") {
                    self.mode = FlagMode::Num;
                } else if !s.is_empty() && !s.starts_with("default") {
                    return Err(wrong("Ispell dictionary supports only \"default\", \"long\", and \"num\" flag values"));
                }
            }
            Ok(true)
        })?;
        self.finish_compound_flags(true)?;
        let (mut naffix, mut cur) = (0, 0);
        let (mut suffix, mut flags) = (false, 0);
        file.lines(|line| {
            if skip(line) {
                return Ok(true);
            }
            // parse_ooaffentry()
            let mut rest = line;
            let fields: Vec<&str> = std::iter::from_fn(|| next_field(&mut rest)).take(5).collect();
            let field = |i: usize| fields.get(i).copied().unwrap_or("");
            let (kind, flag, find, repl, mask) = (crate::adt::ctype::lower_default(field(0)), field(1), field(2), field(3), field(4));
            if kind.starts_with("af") {
                if !self.use_aliases {
                    self.use_aliases = true;
                    let n = number(flag).map_or(0, |n| n.0);
                    if n <= 0 {
                        return Err(wrong("invalid number of flag vector aliases"));
                    }
                    naffix = n as usize + 1;
                    // (a wrong number takes no memory before its lines are there)
                    self.sets = vec![Some(String::new())];
                    cur = 1;
                } else if cur < naffix {
                    self.sets.push(Some(flag.to_string()));
                    cur += 1;
                } else {
                    return Err(wrong(format!("number of aliases exceeds specified number {}", naffix - 1)));
                }
                return Ok(true);
            }
            let sfx = kind.starts_with("sfx");
            if fields.len() < 4 || !sfx && !kind.starts_with("pfx") {
                return Ok(true);
            }
            if flag.is_empty() || flag.len() > 1 && self.mode == FlagMode::Char || flag.len() > 2 && self.mode == FlagMode::Long {
                return Ok(true);
            }
            if fields.len() == 4 {
                suffix = sfx;
                flags = if find.starts_with(['y', 'Y']) { CROSS_PRODUCT } else { 0 };
                return Ok(true);
            }
            let more = match repl.split_once('/') {
                Some((_, s)) => self.compound_value(&self.flag_set(s)?)?,
                None => 0,
            };
            let lower = crate::adt::ctype::lower_default(repl);
            let new = if repl.starts_with('0') { "" } else { lower.split('/').next().unwrap_or("") };
            let find = if find.starts_with('0') { String::new() } else { crate::adt::ctype::lower_default(find) };
            self.add_affix(flag, flags | more, &crate::adt::ctype::lower_default(mask), &find, new, suffix)?;
            Ok(true)
        })?;
        if self.use_aliases && cur != naffix {
            return Err(wrong(format!("number of aliases is less than specified number {}", naffix - 1)));
        }
        Ok(())
    }

    /// NIImportAffixes()
    pub fn import_affixes(&mut self, name: &str) -> PgResult<()> {
        let file = open(name, "affix", "affix")?;
        let (mut suffixes, mut prefixes, mut old, mut new) = (false, false, false, false);
        let (mut flag, mut flags) = (String::new(), 0);
        self.use_compound = false;
        self.use_aliases = false;
        self.mode = FlagMode::Char;
        file.lines(|line| {
            let lower = crate::adt::ctype::lower_default(line);
            if lower.starts_with(['#', '\n']) {
                return Ok(true);
            }
            if lower.starts_with("compoundwords") {
                if let Some(i) = line.find(['l', 'L']) {
                    let s = line[i..].trim_start_matches(|c| !is_space(c)).trim_start_matches(is_space);
                    if s.chars().next().is_some_and(|c| c.is_ascii()) {
                        self.add_compound_flag(s, COMPOUND_FLAG)?;
                    }
                    old = true;
                    return Ok(true);
                }
            }
            if lower.starts_with("suffixes") || lower.starts_with("prefixes") {
                suffixes = lower.starts_with('s');
                prefixes = !suffixes;
                old = true;
                return Ok(true);
            }
            let mut is_new = false;
            if lower.starts_with("flag") {
                let mut s = line[4..].trim_start_matches(is_space);
                flags = 0;
                if let Some(t) = s.strip_prefix('*') {
                    flags = CROSS_PRODUCT;
                    s = t;
                } else if let Some(t) = s.strip_prefix('~') {
                    flags = COMPOUND_ONLY;
                    s = t;
                }
                s = s.strip_prefix('\\').unwrap_or(s);
                if let Some(c) = s.chars().next().filter(char::is_ascii) {
                    flag = c.to_string();
                    s = &s[1..];
                    if s.is_empty() || s.starts_with(['#', ':']) || s.starts_with(is_space) {
                        old = true;
                        return Ok(true);
                    }
                }
                is_new = true;
            }
            if is_new || ["COMPOUNDFLAG", "COMPOUNDMIN", "PFX", "SFX"].iter().any(|w| line.starts_with(w)) {
                if old {
                    return Err(wrong("affix file contains both old-style and new-style commands"));
                }
                new = true;
                return Ok(false);
            }
            if suffixes || prefixes {
                if let Some((mask, find, repl)) = old_rule(&lower)? {
                    self.add_affix(&flag, flags, &mask, &find, &repl, suffixes)?;
                }
            }
            Ok(true)
        })?;
        if new {
            return self.import_new_affixes(name);
        }
        self.finish_compound_flags(false)
    }

    /// MergeAffix(): a set with the flags of two
    fn merge_sets(&mut self, a: usize, b: usize) -> usize {
        let (x, y) = (self.set(a), self.set(b));
        if x.is_empty() {
            return b;
        }
        if y.is_empty() {
            return a;
        }
        let new = if self.mode == FlagMode::Num { format!("{x},{y}") } else { format!("{x}{y}") };
        self.sets.push(Some(new));
        self.sets.len() - 1
    }

    /// makeCompoundFlags()
    fn compound_flags_of(&self, set: usize) -> PgResult<u8> {
        Ok(self.compound_value(self.set(set))? & COMPOUND_MASK)
    }

    /// mkSPNode(), of sorted words with their sets of flags
    fn word_nodes(&mut self, spell: &[(String, usize)], level: usize) -> PgResult<Words> {
        let mut nodes: Vec<WordNode> = vec![];
        // (words that end before the level come first)
        let spell = &spell[spell.partition_point(|s| s.0.len() <= level)..];
        for same in spell.chunk_by(|a, b| a.0.as_bytes()[level] == b.0.as_bytes()[level]) {
            let mut d = WordNode { val: same[0].0.as_bytes()[level], is_word: false, compound: 0, affix: 0, next: None };
            for (_, set) in same.iter().take_while(|s| s.0.len() == level + 1) {
                let mut clear = false;
                if d.is_word && d.affix != *set {
                    clear = COMPOUND_ONLY & d.compound & self.compound_flags_of(*set)? == 0;
                    d.affix = self.merge_sets(d.affix, *set);
                } else {
                    d.affix = *set;
                }
                d.is_word = true;
                d.compound = self.compound_flags_of(d.affix)?;
                if d.compound & COMPOUND_ONLY != 0 && d.compound & COMPOUND_FLAG == 0 {
                    d.compound |= COMPOUND_FLAG;
                }
                if clear {
                    d.compound &= !COMPOUND_ONLY;
                }
            }
            d.next = self.word_nodes(same, level + 1)?;
            nodes.push(d);
        }
        Ok((!nodes.is_empty()).then_some(nodes))
    }

    /// NISortDictionary()
    pub fn sort_dictionary(&mut self) -> PgResult<()> {
        let mut spell = std::mem::take(&mut self.spell);
        let mut words: Vec<(String, usize)> = Vec::with_capacity(spell.len());
        if self.use_aliases {
            for (w, flag) in spell {
                let bad = || wrong(format!("invalid affix alias \"{flag}\""));
                let mut set = 0;
                if !flag.is_empty() {
                    let (n, rest) = number(&flag).ok_or_else(bad)?;
                    if n < 0 || n >= self.sets.len() as i64 || !rest.is_empty() && !rest.starts_with(is_space) {
                        return Err(bad());
                    }
                    set = n as usize;
                }
                words.push((w, set));
            }
        } else {
            pg_qsort(&mut spell, &mut |a, b| a.1.cmp(&b.1));
            self.sets.clear();
            for (w, flag) in spell {
                if self.sets.last().is_none_or(|s| s.as_deref() != Some(&flag)) {
                    self.sets.push(Some(flag));
                }
                words.push((w, self.sets.len() - 1));
            }
        }
        pg_qsort(&mut words, &mut |a, b| a.0.cmp(&b.0));
        self.words = self.word_nodes(&words, 0)?;
        Ok(())
    }

    /// mkANode(): the affixes from `low` to `high` by their letters
    fn affix_nodes(&self, low: usize, high: usize, level: usize, suffix: bool) -> Option<Box<AffixNodes>> {
        let mut data: Vec<AffixNode> = vec![];
        let mut start = low;
        for i in low..high {
            let repl = self.affixes[i].repl.as_bytes();
            if repl.len() <= level {
                continue;
            }
            let val = byte_at(repl, level, suffix);
            if data.last().is_none_or(|d| d.val != val) {
                if let Some(d) = data.last_mut() {
                    d.next = self.affix_nodes(start, i, level + 1, suffix);
                    start = i;
                }
                data.push(AffixNode { val, affixes: vec![], next: None });
            }
            if repl.len() == level + 1 {
                data.last_mut().expect("a node").affixes.push(i);
            }
        }
        let last = data.last_mut()?;
        last.next = self.affix_nodes(start, high, level + 1, suffix);
        Some(Box::new(AffixNodes { void: false, data }))
    }

    /// NISortAffixes()
    pub fn sort_affixes(&mut self) -> PgResult<()> {
        if self.affixes.is_empty() {
            return Ok(());
        }
        // cmpaffix() and strbcmp()
        pg_qsort(&mut self.affixes, &mut |a, b| {
            a.suffix.cmp(&b.suffix).then_with(|| if a.suffix { a.repl.bytes().rev().cmp(b.repl.bytes().rev()) } else { a.repl.cmp(&b.repl) })
        });
        let first = self.affixes.iter().position(|a| a.suffix).unwrap_or(self.affixes.len());
        for a in &self.affixes {
            if a.flags & COMPOUND_FLAG == 0 || a.repl.is_empty() {
                continue;
            }
            let mut used = false;
            for i in 0..self.sets.len() {
                used = used || self.has_flag(i, &a.flag)?;
            }
            // strbncmp(): does it end like the one before?
            if used && self.compound_affixes.last().is_none_or(|l| l.suffix != a.suffix || !a.repl.ends_with(&l.affix)) {
                self.compound_affixes.push(CompoundAffix { affix: a.repl.clone(), suffix: a.suffix });
            }
        }
        // mkVoidAffix(): those that add nothing to the word
        let all = self.affixes.len();
        let void = |low: usize, high: usize, suffix: bool| {
            let affixes = (low..high).filter(|i| self.affixes[*i].repl.is_empty()).collect();
            Some(Box::new(AffixNodes { void: true, data: vec![AffixNode { val: 0, affixes, next: self.affix_nodes(low, high, 0, suffix) }] }))
        };
        let (prefixes, suffixes) = (void(0, first, false), void(first, all, true));
        (self.prefixes, self.suffixes) = (prefixes, suffixes);
        Ok(())
    }

    /// CheckAffix(): the word without the affix, if it can have it
    fn without(&self, word: &str, a: &Affix, flags: u8, base: Option<&mut usize>) -> PgResult<Option<String>> {
        let has = |f: u8| a.flags & f != 0;
        let no = if flags == 0 {
            has(COMPOUND_ONLY)
        } else if flags & COMPOUND_BEGIN != 0 {
            has(COMPOUND_FORBID) || !has(COMPOUND_BEGIN) && a.suffix
        } else if flags & COMPOUND_MIDDLE != 0 {
            !has(COMPOUND_MIDDLE) || has(COMPOUND_FORBID)
        } else if flags & COMPOUND_LAST != 0 {
            has(COMPOUND_FORBID) || !has(COMPOUND_LAST) && !a.suffix
        } else {
            false
        };
        if no || word.len() < a.repl.len() {
            return Ok(None);
        }
        let keep = word.len() - a.repl.len();
        if keep + a.find.len() >= 2 * MAXNORMLEN {
            return Ok(None);
        }
        let new = if a.suffix {
            if let Some(b) = base {
                *b = keep;
            }
            format!("{}{}", &word[..keep], a.find)
        } else {
            // (the prefix and the suffix must not be all of the word)
            if base.is_some_and(|b| *b + a.find.len() <= a.repl.len()) {
                return Ok(None);
            }
            format!("{}{}", a.find, &word[a.repl.len()..])
        };
        let ok = match &a.pattern {
            Pattern::Simple => true,
            Pattern::Regis(r) => r.matches(&new),
            Pattern::Regex(p) => re_match(&new, p, REG_ADVANCED)?,
        };
        Ok(ok.then_some(new))
    }

    /// NormalizeSubWord()
    fn normalize_part(&self, word: &str, flag: u8) -> PgResult<Vec<String>> {
        let mut forms: Vec<String> = vec![];
        if word.len() > MAXNORMLEN {
            return Ok(forms);
        }
        // addToResult()
        let add = |forms: &mut Vec<String>, w: &str| {
            if forms.len() < MAX_NORM - 1 && forms.last().is_none_or(|l| l != w) {
                forms.push(w.to_string());
            }
        };
        if self.find_word(word, "", flag)? {
            forms.push(word.to_string());
        }
        let (mut node, mut level) = (self.prefixes.as_deref(), 0);
        while let Some(p) = node.and_then(|n| find_affixes(n, word.as_bytes(), &mut level, false)) {
            for a in p.affixes.iter().map(|i| &self.affixes[*i]) {
                if let Some(new) = self.without(word, a, flag, None)? {
                    if self.find_word(&new, &a.flag, flag)? {
                        add(&mut forms, &new);
                    }
                }
            }
            node = p.next.as_deref();
        }
        let (mut node, mut level) = (self.suffixes.as_deref(), 0);
        while let Some(s) = node.and_then(|n| find_affixes(n, word.as_bytes(), &mut level, true)) {
            let mut base = 0;
            for a in s.affixes.iter().map(|i| &self.affixes[*i]) {
                let Some(new) = self.without(word, a, flag, Some(&mut base))? else { continue };
                if self.find_word(&new, &a.flag, flag)? {
                    add(&mut forms, &new);
                }
                // the word with a prefix as well
                let (mut node, mut level) = (self.prefixes.as_deref(), 0);
                while let Some(p) = node.and_then(|n| find_affixes(n, new.as_bytes(), &mut level, false)) {
                    for b in p.affixes.iter().map(|i| &self.affixes[*i]) {
                        if let Some(both) = self.without(&new, b, flag, Some(&mut base))? {
                            let f = if a.flags & b.flags & CROSS_PRODUCT != 0 { "" } else { &b.flag };
                            if self.find_word(&both, f, flag)? {
                                add(&mut forms, &both);
                            }
                        }
                    }
                    node = p.next.as_deref();
                }
            }
            node = s.next.as_deref();
        }
        Ok(forms)
    }

    /// CheckCompoundAffixes(): the next affix that the rest of the word has,
    /// from number `n` on
    fn compound_affix(&self, n: &mut usize, rest: &[u8], in_place: bool) -> Option<usize> {
        while let Some(c) = self.compound_affixes.get(*n) {
            *n += 1;
            let a = c.affix.as_bytes();
            if rest.len() > a.len() {
                let at = if in_place { rest.starts_with(a).then_some(0) } else { rest.windows(a.len()).position(|w| w == a) };
                if let Some(at) = at {
                    return Some(if !c.suffix { 0 } else if in_place { a.len() } else { a.len() + at });
                }
            }
        }
        None
    }

    /// SplitToVariants(): the ways to split a word into words. Each result
    /// has what `stems` has first
    fn split(&self, start_node: Option<&Vec<WordNode>>, stems: Vec<String>, word: &str, mut start: usize, min: isize) -> PgResult<Vec<Vec<String>>> {
        crate::stack::check_stack_depth()?;
        let w = word.as_bytes();
        let part = |a: usize, b: usize| String::from_utf8_lossy(&w[a..b]).into_owned();
        let mut out = vec![stems];
        let mut level = if start_node.is_some() { min as usize } else { start };
        let mut node = start_node.or(self.words.as_ref());
        let mut probed = vec![false; w.len()];
        while level < w.len() {
            let mut n = 0;
            while level > start {
                let Some(len) = self.compound_affix(&mut n, &w[level..], node.is_some()) else { break };
                let len = level - start + len;
                if probed[start + len - 1] || (level + len) as isize - 1 <= min || len >= MAXNORMLEN {
                    continue;
                }
                let flag = if level == 0 {
                    COMPOUND_BEGIN
                } else if level == w.len() - 1 {
                    COMPOUND_LAST
                } else {
                    COMPOUND_MIDDLE
                };
                let Ok(buf) = std::str::from_utf8(&w[start..start + len]) else { continue };
                let forms = self.normalize_part(buf, flag)?;
                if !forms.is_empty() {
                    probed[start + len - 1] = true;
                    let new = out[0].iter().cloned().chain(forms).collect();
                    out.extend(self.split(None, new, word, start + len, (start + len) as isize)?);
                }
            }
            let Some(now) = node else { break };
            match now.binary_search_by_key(&w[level], |d| d.val) {
                Ok(i) => {
                    let d = &now[i];
                    let flag = if start == 0 {
                        COMPOUND_BEGIN
                    } else if level == w.len() - 1 {
                        COMPOUND_LAST
                    } else {
                        COMPOUND_MIDDLE
                    };
                    if d.is_word && d.compound & flag != 0 && !probed[level] && level as isize > min {
                        if w.len() == level + 1 {
                            // the end of the word
                            out[0].push(part(start, w.len()));
                            return Ok(out);
                        }
                        // it can also go on
                        let more = self.split(Some(now), out[0].clone(), word, start, level as isize)?;
                        out.extend(more);
                        level += 1;
                        out[0].push(part(start, level));
                        node = self.words.as_ref();
                        start = level;
                        continue;
                    }
                    node = d.next.as_ref();
                }
                Err(_) => node = None,
            }
            level += 1;
        }
        out[0].push(part(start, w.len()));
        Ok(out)
    }

    /// NINormalizeWord(): the forms that the dictionary has of a word, each
    /// with the number of its variant
    pub fn normalize(&self, word: &str) -> PgResult<Option<Vec<(String, u16)>>> {
        let mut out: Vec<(String, u16)> = vec![];
        let mut variant: u16 = 1;
        let add = |out: &mut Vec<(String, u16)>, w: String, v: u16| {
            if out.len() < MAX_NORM - 1 {
                out.push((w, v));
            }
        };
        for w in self.normalize_part(word, 0)? {
            add(&mut out, w, variant);
            variant = variant.wrapping_add(1);
        }
        if self.use_compound {
            for mut stems in self.split(None, vec![], word, 0, -1)? {
                if stems.len() > 1 {
                    let last = stems.pop().unwrap_or_default();
                    for w in self.normalize_part(&last, COMPOUND_LAST)? {
                        for s in &stems {
                            add(&mut out, s.clone(), variant);
                        }
                        add(&mut out, w, variant);
                        variant = variant.wrapping_add(1);
                    }
                }
            }
        }
        Ok((!out.is_empty()).then_some(out))
    }
}

/// FindAffixes()
fn find_affixes<'a>(node: &'a AffixNodes, word: &[u8], level: &mut usize, suffix: bool) -> Option<&'a AffixNode> {
    let mut node = node;
    if node.void {
        if !node.data[0].affixes.is_empty() {
            return Some(&node.data[0]);
        }
        node = node.data[0].next.as_deref()?;
    }
    while *level < word.len() {
        let c = byte_at(word, *level, suffix);
        let d = &node.data[node.data.binary_search_by_key(&c, |d| d.val).ok()?];
        *level += 1;
        if !d.affixes.is_empty() {
            return Some(d);
        }
        node = d.next.as_deref()?;
    }
    None
}

/// bsearch() of the C library: which one of equal ones it finds counts
fn bsearch<T>(v: &[T], cmp: impl Fn(&T) -> Ordering) -> Result<usize, ()> {
    let (mut low, mut high) = (0, v.len());
    while low < high {
        let mid = (low + high) / 2;
        match cmp(&v[mid]) {
            Ordering::Less => high = mid,
            Ordering::Greater => low = mid + 1,
            Ordering::Equal => return Ok(mid),
        }
    }
    Err(())
}

/// pg_qsort() of src/include/lib/sort_template.h: in which order equal ones
/// come out decides in which order the forms of a word are found
pub fn pg_qsort<T>(v: &mut [T], cmp: &mut dyn FnMut(&T, &T) -> Ordering) {
    fn med3<T>(v: &[T], a: usize, b: usize, c: usize, cmp: &mut dyn FnMut(&T, &T) -> Ordering) -> usize {
        if cmp(&v[a], &v[b]).is_lt() {
            if cmp(&v[b], &v[c]).is_lt() { b } else if cmp(&v[a], &v[c]).is_lt() { c } else { a }
        } else if cmp(&v[b], &v[c]).is_gt() {
            b
        } else if cmp(&v[a], &v[c]).is_lt() {
            a
        } else {
            c
        }
    }
    let mut v = v;
    loop {
        let n = v.len();
        if n < 7 {
            for m in 1..n {
                let mut l = m;
                while l > 0 && cmp(&v[l - 1], &v[l]).is_gt() {
                    v.swap(l, l - 1);
                    l -= 1;
                }
            }
            return;
        }
        if (1..n).all(|i| cmp(&v[i - 1], &v[i]).is_le()) {
            return;
        }
        let mut m = n / 2;
        if n > 7 {
            let (mut l, mut e) = (0, n - 1);
            if n > 40 {
                let d = n / 8;
                l = med3(v, l, l + d, l + 2 * d, cmp);
                m = med3(v, m - d, m, m + d, cmp);
                e = med3(v, e - 2 * d, e - d, e, cmp);
            }
            m = med3(v, l, m, e, cmp);
        }
        v.swap(0, m);
        let (mut a, mut b, mut c, mut d) = (1usize, 1usize, n - 1, n - 1);
        loop {
            while b <= c {
                let r = cmp(&v[b], &v[0]);
                if r.is_gt() {
                    break;
                }
                if r.is_eq() {
                    v.swap(a, b);
                    a += 1;
                }
                b += 1;
            }
            while b <= c {
                let r = cmp(&v[c], &v[0]);
                if r.is_lt() {
                    break;
                }
                if r.is_eq() {
                    v.swap(c, d);
                    d -= 1;
                }
                c -= 1;
            }
            if b > c {
                break;
            }
            v.swap(b, c);
            b += 1;
            c -= 1;
        }
        let d1 = a.min(b - a);
        for i in 0..d1 {
            v.swap(i, b - d1 + i);
        }
        let d1 = (d - c).min(n - d - 1);
        for i in 0..d1 {
            v.swap(b + i, n - d1 + i);
        }
        let (d1, d2) = (b - a, d - c);
        let whole = v;
        if d1 <= d2 {
            pg_qsort(&mut whole[..d1], cmp);
            v = &mut whole[n - d2..];
        } else {
            pg_qsort(&mut whole[n - d2..], cmp);
            v = &mut whole[..d1];
        }
    }
}
