//! Port of src/backend/utils/adt/like.c and like_match.c (PostgreSQL
//! 19.0): LIKE / ILIKE matching (MatchText) and like_escape().
//!
//! ILIKE in a multibyte database lowercases both strings and then runs the
//! ordinary matcher, as Generic_Text_IC_like() does. Collations are
//! deterministic here, so the nondeterministic branch of MatchText is not
//! needed.
//!
//! Portions Copyright (c) 1996-2026, PostgreSQL Global Development Group
//! Portions Copyright (c) 1994, Regents of the University of California

use crate::error::{PgError, PgResult, code};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Like {
    True,
    False,
    Abort,
}

fn end_with_escape() -> PgError {
    PgError::new(code::INVALID_ESCAPE_SEQUENCE, "LIKE pattern must not end with escape character")
}

/// A unit of LIKE matching: a character of text (MB_MatchText), or a byte
/// of bytea (SB_MatchText)
trait Unit: Copy + Eq {
    const PERCENT: Self;
    const UNDERSCORE: Self;
    const BACKSLASH: Self;
}

impl Unit for char {
    const PERCENT: char = '%';
    const UNDERSCORE: char = '_';
    const BACKSLASH: char = '\\';
}

impl Unit for u8 {
    const PERCENT: u8 = b'%';
    const UNDERSCORE: u8 = b'_';
    const BACKSLASH: u8 = b'\\';
}

/// MatchText(): match text `t` against LIKE pattern `p` (backslash escape)
fn match_text<T: Unit>(t: &[T], p: &[T]) -> PgResult<Like> {
    if p.len() == 1 && p[0] == T::PERCENT {
        return Ok(Like::True);
    }
    let (mut t, mut p) = (t, p);
    while !t.is_empty() && !p.is_empty() {
        if p[0] == T::PERCENT {
            p = &p[1..];
            while !p.is_empty() {
                if p[0] == T::PERCENT {
                    p = &p[1..];
                } else if p[0] == T::UNDERSCORE {
                    if t.is_empty() {
                        return Ok(Like::Abort);
                    }
                    t = &t[1..];
                    p = &p[1..];
                } else {
                    break;
                }
            }
            if p.is_empty() {
                return Ok(Like::True);
            }
            let firstpat = if p[0] == T::BACKSLASH {
                if p.len() < 2 {
                    return Err(end_with_escape());
                }
                p[1]
            } else {
                p[0]
            };
            while !t.is_empty() {
                if t[0] == firstpat {
                    let matched = match_text(t, p)?;
                    if matched != Like::False {
                        return Ok(matched);
                    }
                }
                t = &t[1..];
            }
            return Ok(Like::Abort);
        } else if p[0] == T::UNDERSCORE {
            t = &t[1..];
            p = &p[1..];
            continue;
        } else if p[0] == T::BACKSLASH {
            p = &p[1..];
            if p.is_empty() {
                return Err(end_with_escape());
            }
            if p[0] != t[0] {
                return Ok(Like::False);
            }
        } else if p[0] != t[0] {
            return Ok(Like::False);
        }
        t = &t[1..];
        p = &p[1..];
    }
    if !t.is_empty() {
        return Ok(Like::False);
    }
    while !p.is_empty() && p[0] == T::PERCENT {
        p = &p[1..];
    }
    Ok(if p.is_empty() { Like::True } else { Like::Abort })
}

/// textlike / texticlike
pub fn like(s: &str, pattern: &str, case_insensitive: bool) -> PgResult<bool> {
    let (s, p): (Vec<char>, Vec<char>) = if case_insensitive {
        (super::ctype::lower(s).chars().collect(), super::ctype::lower(pattern).chars().collect())
    } else {
        (s.chars().collect(), pattern.chars().collect())
    };
    Ok(match_text(&s, &p)? == Like::True)
}

/// bytealike: SB_MatchText over the bytes
pub fn like_bytes(s: &[u8], pattern: &[u8]) -> PgResult<bool> {
    Ok(match_text(s, pattern)? == Like::True)
}

/// do_like_escape(): rewrite `pat` to use backslash as its escape
/// character instead of `esc`
fn do_like_escape<T: Unit>(pat: &[T], esc: &[T]) -> PgResult<Vec<T>> {
    let mut r = Vec::with_capacity(pat.len() * 2);
    let Some(&e) = esc.first() else {
        // no escape character wanted: double the backslashes
        for &c in pat {
            if c == T::BACKSLASH {
                r.push(T::BACKSLASH);
            }
            r.push(c);
        }
        return Ok(r);
    };
    if esc.len() > 1 {
        return Err(PgError::new(code::INVALID_ESCAPE_SEQUENCE, "invalid escape string").with_hint("Escape string must be empty or one character."));
    }
    if e == T::BACKSLASH {
        return Ok(pat.to_vec());
    }
    let mut afterescape = false;
    for &c in pat {
        if c == e && !afterescape {
            r.push(T::BACKSLASH);
            afterescape = true;
        } else if c == T::BACKSLASH {
            r.push(T::BACKSLASH);
            if !afterescape {
                r.push(T::BACKSLASH);
            }
            afterescape = false;
        } else {
            r.push(c);
            afterescape = false;
        }
    }
    Ok(r)
}

/// like_escape(text, text)
pub fn like_escape(pat: &str, esc: &str) -> PgResult<String> {
    let p: Vec<char> = pat.chars().collect();
    let e: Vec<char> = esc.chars().collect();
    Ok(do_like_escape(&p, &e)?.into_iter().collect())
}

/// like_escape(bytea, bytea): SB_do_like_escape
pub fn like_escape_bytes(pat: &[u8], esc: &[u8]) -> PgResult<Vec<u8>> {
    do_like_escape(pat, esc)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matching() {
        assert!(like("abc", "a%", false).unwrap());
        assert!(like("abc", "_b_", false).unwrap());
        assert!(!like("abc", "a\\%", false).unwrap());
        assert!(like("a%", "a\\%", false).unwrap());
        assert!(like("ABC", "a%c", true).unwrap());
        assert!(like("abc", "a\\", false).is_err());
        assert_eq!(like_escape("a#%b\\", "#").unwrap(), "a\\%b\\\\");
        assert_eq!(like_escape("a\\b", "").unwrap(), "a\\\\b");
        assert!(like_bytes(b"a\xffb", b"a_b").unwrap());
        assert!(!like_bytes(b"abc", b"a\\%").unwrap());
        assert_eq!(like_escape_bytes(b"a#%", b"#").unwrap(), b"a\\%");
    }
}
