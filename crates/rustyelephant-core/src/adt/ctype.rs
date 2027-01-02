//! Letters, digits, and upper and lower case: as the C library has them in
//! the locale C.UTF-8 (iswalpha() and so on of glibc), in the locale C, and as
//! the builtin provider of PostgreSQL 19.0 does (src/common/unicode_case.c and
//! src/common/unicode_category.c)
//!
//! Portions Copyright (c) 1996-2026, PostgreSQL Global Development Group
//! Portions Copyright (c) 1994, Regents of the University of California

use crate::collate::{current, Ctype};

/// The decimal digits (Nd) that are not ASCII
const DIGITS: &[(u32, u32)] = &[
    (0x660, 0x669), (0x6F0, 0x6F9), (0x7C0, 0x7C9), (0x966, 0x96F), (0x9E6, 0x9EF), (0xA66, 0xA6F),
    (0xAE6, 0xAEF), (0xB66, 0xB6F), (0xBE6, 0xBEF), (0xC66, 0xC6F), (0xCE6, 0xCEF), (0xD66, 0xD6F),
    (0xDE6, 0xDEF), (0xE50, 0xE59), (0xED0, 0xED9), (0xF20, 0xF29), (0x1040, 0x1049), (0x1090, 0x1099),
    (0x17E0, 0x17E9), (0x1810, 0x1819), (0x1946, 0x194F), (0x19D0, 0x19D9), (0x1A80, 0x1A89), (0x1A90, 0x1A99),
    (0x1B50, 0x1B59), (0x1BB0, 0x1BB9), (0x1C40, 0x1C49), (0x1C50, 0x1C59), (0xA620, 0xA629), (0xA8D0, 0xA8D9),
    (0xA900, 0xA909), (0xA9D0, 0xA9D9), (0xA9F0, 0xA9F9), (0xAA50, 0xAA59), (0xABF0, 0xABF9), (0xFF10, 0xFF19),
    (0x104A0, 0x104A9), (0x10D30, 0x10D39), (0x10D40, 0x10D49), (0x11066, 0x1106F), (0x110F0, 0x110F9), (0x11136, 0x1113F),
    (0x111D0, 0x111D9), (0x112F0, 0x112F9), (0x11450, 0x11459), (0x114D0, 0x114D9), (0x11650, 0x11659), (0x116C0, 0x116C9),
    (0x116D0, 0x116E3), (0x11730, 0x11739), (0x118E0, 0x118E9), (0x11950, 0x11959), (0x11BF0, 0x11BF9), (0x11C50, 0x11C59),
    (0x11D50, 0x11D59), (0x11DA0, 0x11DA9), (0x11DE0, 0x11DE9), (0x11F50, 0x11F59), (0x16130, 0x16139), (0x16A60, 0x16A69),
    (0x16AC0, 0x16AC9), (0x16B50, 0x16B59), (0x16D70, 0x16D79), (0x1CCF0, 0x1CCF9), (0x1D7CE, 0x1D7FF), (0x1E140, 0x1E149),
    (0x1E2F0, 0x1E2F9), (0x1E4F0, 0x1E4F9), (0x1E5F1, 0x1E5FA), (0x1E950, 0x1E959), (0x1FBF0, 0x1FBF9),
];

/// iswalpha(): the C standard lets only 0 to 9 be digits, so glibc counts
/// those of other scripts as letters
pub fn is_alpha(c: char) -> bool {
    c.is_alphabetic() || (!c.is_ascii() && c.is_numeric() && decimal(c as u32))
}

/// iswalnum(): without numbers like ½ and ²
pub fn is_alnum(c: char) -> bool {
    c.is_ascii_digit() || is_alpha(c)
}

fn decimal(c: u32) -> bool {
    let i = DIGITS.partition_point(|d| d.1 < c);
    DIGITS.get(i).is_some_and(|d| d.0 <= c)
}

/// unicode_uppercase_simple(), towupper(): one character for one
fn simple_upper(c: char) -> char {
    let mut it = c.to_uppercase();
    match (it.next(), it.next()) {
        (Some(u), None) => u,
        _ => subscript(c).unwrap_or(c),
    }
}

/// The Greek letters with an iota below it, whose upper case is two letters,
/// have one of their own, too
fn subscript(c: char) -> Option<char> {
    let n = c as u32;
    let add = match n {
        0x1F80..=0x1FAF if n & 8 == 0 => 8,
        0x1FB3 | 0x1FC3 | 0x1FF3 => 9,
        _ => return None,
    };
    char::from_u32(n + add)
}

fn simple_lower(c: char) -> char {
    c.to_lowercase().next().unwrap_or(c)
}

/// unicode_titlecase_simple()
fn simple_title(c: char) -> char {
    match c {
        '\u{1C4}'..='\u{1C6}' => '\u{1C5}',
        '\u{1C7}'..='\u{1C9}' => '\u{1C8}',
        '\u{1CA}'..='\u{1CC}' => '\u{1CB}',
        '\u{1F1}'..='\u{1F3}' => '\u{1F2}',
        // Georgian has capitals for whole words only
        '\u{10D0}'..='\u{10FA}' | '\u{10FD}'..='\u{10FF}' => c,
        _ => simple_upper(c),
    }
}

/// The title case of SpecialCasing.txt
fn full_title(c: char, out: &mut String) {
    let mut it = c.to_uppercase();
    match (it.next(), it.next()) {
        (Some(_), None) => out.push(simple_title(c)),
        _ if subscript(c).is_some() => out.push(subscript(c).expect("it has one")),
        // (of a capital with an iota)
        (Some(_), Some('\u{399}')) if matches!(c as u32, 0x1F80..=0x1FAF | 0x1FBC | 0x1FCC | 0x1FFC) => out.push(c),
        (Some(first), Some(second)) => {
            out.push(first);
            let greek = matches!(c as u32, 0x1F00..=0x1FFF);
            // (an apostrophe and an n)
            if c == '\u{149}' {
                out.push('N');
                return;
            }
            for x in std::iter::once(second).chain(it) {
                if greek && x == '\u{399}' { out.push('\u{345}') } else { out.extend(x.to_lowercase()) }
            }
        }
        _ => out.push(c),
    }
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
        Ctype::Full => s.to_uppercase(),
        _ if s.is_ascii() => s.to_ascii_uppercase(),
        _ => each(s, |b| b.to_ascii_uppercase(), simple_upper),
    }
}

/// lower()
pub fn lower(s: &str) -> String {
    match current() {
        Ctype::C => s.to_ascii_lowercase(),
        Ctype::Full => s.to_lowercase(),
        _ if s.is_ascii() => s.to_ascii_lowercase(),
        _ => each(s, |b| b.to_ascii_lowercase(), simple_lower),
    }
}

/// initcap()
pub fn initcap(s: &str) -> String {
    let c = current();
    let word = |x: char| match c {
        Ctype::C => x.is_ascii_alphanumeric(),
        Ctype::Simple => x.is_alphabetic() || x.is_ascii_digit(),
        Ctype::Full => x.is_alphabetic() || x.is_ascii_digit() || decimal(x as u32),
        _ => is_alnum(x),
    };
    let mut out = String::with_capacity(s.len());
    let mut inside = false;
    // (the lower case of a sigma depends on what is around it)
    let mut rest = String::new();
    for x in s.chars() {
        let now = word(x);
        match (c, inside) {
            (Ctype::C, true) => out.push(x.to_ascii_lowercase()),
            (Ctype::C, false) => out.push(x.to_ascii_uppercase()),
            (Ctype::Simple, false) => out.push(simple_upper(x)),
            (Ctype::Full, false) => {
                out.push_str(&lower_after(&rest));
                rest.clear();
                full_title(x, &mut out)
            }
            (Ctype::Full, true) => rest.push(x),
            (_, true) => out.push(simple_lower(x)),
            (_, false) => out.push(simple_upper(x)),
        }
        inside = now;
    }
    out.push_str(&lower_after(&rest));
    out
}

/// The lower case of the rest of a word: a letter comes before it
fn lower_after(rest: &str) -> String {
    let all = format!("a{rest}").to_lowercase();
    all[1..].to_string()
}

/// casefold()
pub fn casefold(s: &str) -> String {
    match current() {
        Ctype::C => s.to_ascii_lowercase(),
        Ctype::Simple => s.chars().map(simple_fold).collect(),
        Ctype::Full => {
            let mut out = String::with_capacity(s.len());
            for c in s.chars() {
                match (c, c.to_uppercase().count()) {
                    ('\u{1E9E}', _) => out.push_str("ss"),
                    ('\u{130}', _) => out.push_str("i\u{307}"),
                    (_, 1) => out.push(simple_fold(c)),
                    _ => c.to_uppercase().for_each(|u| out.extend(u.to_lowercase())),
                }
            }
            out
        }
        _ => lower(s),
    }
}

/// unicode_casefold_simple()
fn simple_fold(c: char) -> char {
    match c {
        // (the capitals of Cherokee are what the small letters fold to)
        '\u{13A0}'..='\u{13F5}' => c,
        '\u{13F8}'..='\u{13FD}' | '\u{AB70}'..='\u{ABBF}' => simple_upper(c),
        '\u{131}' | '\u{130}' => c,
        // (two spellings of one letter)
        '\u{FB05}' => '\u{FB06}',
        '\u{1FD3}' => '\u{390}',
        '\u{1FE3}' => '\u{3B0}',
        _ => simple_lower(simple_upper(c)),
    }
}

/// Are two characters the same but for their case?
pub fn same_letter(a: char, b: char) -> bool {
    a == b || if current() == Ctype::C { a.eq_ignore_ascii_case(&b) } else { a.to_lowercase().eq(b.to_lowercase()) }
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
    assert!(DIGITS.windows(2).all(|w| w[0].1 < w[1].0));
}
