//! Letters, digits, and upper and lower case: as the C library has them in
//! the locale C.UTF-8 (iswalpha() and so on of glibc), in the locale C, and as
//! the builtin provider of PostgreSQL 19.0 does (src/common/unicode_case.c and
//! src/common/unicode_category.c)
//!
//! Portions Copyright (c) 1996-2026, PostgreSQL Global Development Group
//! Portions Copyright (c) 1994, Regents of the University of California

use super::unicode_tables::*;
use crate::collate::{current, Ctype};

fn has(set: &[(u32, u32)], c: char) -> bool {
    let c = c as u32;
    set.get(set.partition_point(|r| r.1 < c)).is_some_and(|r| r.0 <= c)
}

fn alphabetic(c: char) -> bool {
    if c.is_ascii() { c.is_ascii_alphabetic() } else { has(ALPHABETIC, c) }
}

/// iswalpha(): the C standard lets only 0 to 9 be digits, so glibc counts
/// those of other scripts as letters
pub fn is_alpha(c: char) -> bool {
    alphabetic(c) || (!c.is_ascii() && has(DECIMAL, c))
}

/// iswalnum(): without numbers like ½ and ²
pub fn is_alnum(c: char) -> bool {
    c.is_ascii_digit() || is_alpha(c)
}

/// CaseKind: the column of the tables
#[derive(Clone, Copy, PartialEq)]
enum Case {
    Lower,
    Title,
    Upper,
    Fold,
}

/// find_case_map(), towupper() and towlower(): one character for one
fn simple(c: char, to: Case) -> char {
    if c.is_ascii() {
        return if matches!(to, Case::Title | Case::Upper) { c.to_ascii_uppercase() } else { c.to_ascii_lowercase() };
    }
    CASE.binary_search_by_key(&(c as u32), |e| e.0).ok().and_then(|i| char::from_u32(CASE[i].1[to as usize])).unwrap_or(c)
}

fn simple_upper(c: char) -> char {
    simple(c, Case::Upper)
}

fn simple_lower(c: char) -> char {
    simple(c, Case::Lower)
}

/// check_final_sigma(): is it the last letter of a word? `at`: where it is
fn final_sigma(s: &str, at: usize) -> bool {
    let cased = |c: char| has(LOWERCASE, c) || has(UPPERCASE, c) || has(TITLECASE, c);
    let counts = |c: &char| !has(CASE_IGNORABLE, *c);
    let after = s[at..].chars().skip(1).find(counts);
    s[..at].chars().rfind(counts).is_some_and(cased) && !after.is_some_and(cased)
}

/// casemap() with special cases, for the character at `at`
fn full(s: &str, at: usize, c: char, to: Case, out: &mut String) {
    if !c.is_ascii()
        && let Ok(i) = SPECIAL.binary_search_by_key(&(c as u32), |e| e.0)
        && (!SPECIAL[i].1 || final_sigma(s, at))
    {
        out.extend(SPECIAL[i].2[to as usize].iter().filter(|x| **x != 0).filter_map(|x| char::from_u32(*x)));
    } else {
        out.push(simple(c, to));
    }
}

fn all_full(s: &str, to: Case) -> String {
    let mut out = String::with_capacity(s.len() + 4);
    s.char_indices().for_each(|(i, c)| full(s, i, c, to, &mut out));
    out
}

/// One character for one, with a short way for those of ASCII
fn each(s: &str, ascii: impl Fn(char) -> char, other: impl Fn(char) -> char) -> String {
    let mut out = String::with_capacity(s.len() + 4);
    for c in s.chars() {
        out.push(if c.is_ascii() { ascii(c) } else { other(c) });
    }
    out
}

/// upper()
pub fn upper(s: &str) -> String {
    match current() {
        Ctype::C => s.to_ascii_uppercase(),
        _ if s.is_ascii() => s.to_ascii_uppercase(),
        Ctype::Full => all_full(s, Case::Upper),
        _ => each(s, |b| b.to_ascii_uppercase(), simple_upper),
    }
}

/// lower()
pub fn lower(s: &str) -> String {
    match current() {
        Ctype::C => s.to_ascii_lowercase(),
        Ctype::Full if !s.is_ascii() => all_full(s, Case::Lower),
        _ => lower_default(s),
    }
}

/// The same in the collation of the database, as text search has it
pub fn lower_default(s: &str) -> String {
    if s.is_ascii() { s.to_ascii_lowercase() } else { each(s, |b| b.to_ascii_lowercase(), simple_lower) }
}

/// initcap()
pub fn initcap(s: &str) -> String {
    let c = current();
    let word = |x: char| match c {
        Ctype::C => x.is_ascii_alphanumeric(),
        Ctype::Simple => alphabetic(x) || x.is_ascii_digit(),
        Ctype::Full => alphabetic(x) || has(DECIMAL, x),
        _ => is_alnum(x),
    };
    let mut out = String::with_capacity(s.len());
    let mut before = None;
    for (i, x) in s.char_indices() {
        let now = word(x);
        // (initcap_wbnext(): what is between words begins like one, too. The
        // C library's looks only for the end of a word)
        let first = match c {
            Ctype::Simple | Ctype::Full => before != Some(now),
            _ => before != Some(true),
        };
        match c {
            Ctype::C => out.push(if first { x.to_ascii_uppercase() } else { x.to_ascii_lowercase() }),
            Ctype::Full => full(s, i, x, if first { Case::Title } else { Case::Lower }, &mut out),
            _ => out.push(if first { simple_upper(x) } else { simple_lower(x) }),
        }
        before = Some(now);
    }
    out
}

/// casefold()
pub fn casefold(s: &str) -> String {
    match current() {
        Ctype::C => s.to_ascii_lowercase(),
        _ if s.is_ascii() => s.to_ascii_lowercase(),
        Ctype::Simple => s.chars().map(|c| simple(c, Case::Fold)).collect(),
        Ctype::Full => all_full(s, Case::Fold),
        _ => lower(s),
    }
}

/// Are two characters the same but for their case?
pub fn same_letter(a: char, b: char) -> bool {
    a == b || if current() == Ctype::C { a.eq_ignore_ascii_case(&b) } else { simple_lower(a) == simple_lower(b) }
}

/// A class of characters of a regular expression, as the regex crate writes
/// it in brackets: pg_wc_isalpha() and so on
pub fn class(name: &str) -> Option<&'static str> {
    let c = current();
    Some(match (name, c) {
        ("alnum", Ctype::C) => "0-9A-Za-z",
        ("alpha", Ctype::C) => "A-Za-z",
        ("graph", Ctype::C) => "!-~",
        ("lower", Ctype::C) => "a-z",
        ("print", Ctype::C) => " -~",
        ("punct", Ctype::C) => "!-/:-@\\[-`{-~",
        ("space", Ctype::C) => "\\t-\\r ",
        ("upper", Ctype::C) => "A-Z",
        ("word", Ctype::C) => "0-9A-Za-z_",
        ("digit", Ctype::Full) => "\\p{Nd}",
        ("alnum", Ctype::Simple) => "\\p{Alphabetic}0-9",
        ("alpha", Ctype::Simple | Ctype::Full) => "\\p{Alphabetic}",
        ("punct", Ctype::Simple) => "[[\\p{P}\\p{S}]--\\p{Alphabetic}]",
        ("punct", Ctype::Full) => "\\p{P}",
        ("word", Ctype::Simple) => "\\p{Alphabetic}0-9_",
        ("alnum", _) => "\\p{Alphabetic}\\p{Nd}",
        ("alpha", _) => "\\p{Alphabetic}[\\p{Nd}--0-9]",
        ("ascii", _) => "\\x00-\\x7f",
        ("blank", _) => " \\t",
        ("cntrl", _) => "\\x00-\\x1f\\x7f-\\x{9f}",
        ("digit", _) => "0-9",
        ("graph", _) => "\\p{L}\\p{M}\\p{N}\\p{P}\\p{S}\\p{Cf}\\p{Co}",
        ("lower", Ctype::Simple | Ctype::Full) => "\\p{Lowercase}",
        // (the C library counts a letter like ǅ as both)
        ("lower", _) => "\\p{Lowercase}\\x{1c5}\\x{1c8}\\x{1cb}\\x{1f2}",
        ("print", _) => "\\p{L}\\p{M}\\p{N}\\p{P}\\p{S}\\p{Cf}\\p{Co}\\p{Zs}",
        // (what is neither a letter nor a digit: ½, too)
        ("punct", _) => "[[\\p{M}\\p{N}\\p{P}\\p{S}\\p{Cf}\\p{Co}]--[\\p{Alphabetic}\\p{Nd}]]",
        ("space", Ctype::Simple | Ctype::Full) => "\\s",
        // (without those that do not let a line end there)
        ("space", _) => "[\\s--[\\x{85}\\x{a0}\\x{2007}\\x{202f}]]",
        ("upper", Ctype::Simple | Ctype::Full) => "\\p{Uppercase}",
        ("upper", _) => "\\p{Uppercase}\\p{Lt}",
        ("xdigit", _) => "0-9A-Fa-f",
        ("word", _) => "\\p{Alphabetic}\\p{Nd}_",
        _ => return None,
    })
}

#[test]
fn classes() {
    for (c, alpha, alnum) in [('a', true, true), ('7', false, true), ('_', false, false), ('é', true, true), ('٤', true, true), ('९', true, true), ('𝟗', true, true), ('１', true, true), ('½', false, false), ('²', false, false), ('Ⅷ', true, true), ('東', true, true)] {
        assert_eq!((is_alpha(c), is_alnum(c)), (alpha, alnum), "{c}");
    }
    for t in [ALPHABETIC, LOWERCASE, UPPERCASE, TITLECASE, CASE_IGNORABLE, DECIMAL] {
        assert!(t.windows(2).all(|w| w[0].1 < w[1].0));
    }
    assert!(CASE.is_sorted_by_key(|e| e.0) && SPECIAL.is_sorted_by_key(|e| e.0));
}
