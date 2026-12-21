//! Port of src/backend/utils/adt/like.c and like_match.c (PostgreSQL
//! 19.0): LIKE / ILIKE matching (MatchText) and like_escape().
//!
//! ILIKE in a multibyte database lowercases both strings and then runs the
//! ordinary matcher, as Generic_Text_IC_like() does. Collations are
//! deterministic here, so the nondeterministic branch of MatchText is not
//! needed.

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

/// MatchText(): match text `t` against LIKE pattern `p` (backslash escape)
fn match_text(t: &[char], p: &[char]) -> PgResult<Like> {
    if p.len() == 1 && p[0] == '%' {
        return Ok(Like::True);
    }
    let (mut t, mut p) = (t, p);
    while !t.is_empty() && !p.is_empty() {
        if p[0] == '%' {
            p = &p[1..];
            while !p.is_empty() {
                if p[0] == '%' {
                    p = &p[1..];
                } else if p[0] == '_' {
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
            let firstpat = if p[0] == '\\' {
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
        } else if p[0] == '_' {
            t = &t[1..];
            p = &p[1..];
            continue;
        } else if p[0] == '\\' {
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
    while !p.is_empty() && p[0] == '%' {
        p = &p[1..];
    }
    Ok(if p.is_empty() { Like::True } else { Like::Abort })
}

/// textlike / texticlike
pub fn like(s: &str, pattern: &str, case_insensitive: bool) -> PgResult<bool> {
    let (s, p): (Vec<char>, Vec<char>) = if case_insensitive {
        (s.to_lowercase().chars().collect(), pattern.to_lowercase().chars().collect())
    } else {
        (s.chars().collect(), pattern.chars().collect())
    };
    Ok(match_text(&s, &p)? == Like::True)
}

/// like_escape() (do_like_escape): rewrite `pat` to use backslash as its
/// escape character instead of `esc`
pub fn like_escape(pat: &str, esc: &str) -> PgResult<String> {
    let mut r = String::with_capacity(pat.len() * 2);
    let mut ec = esc.chars();
    let Some(e) = ec.next() else {
        // no escape character wanted: double the backslashes
        for c in pat.chars() {
            if c == '\\' {
                r.push('\\');
            }
            r.push(c);
        }
        return Ok(r);
    };
    if ec.next().is_some() {
        return Err(PgError::new(code::INVALID_ESCAPE_SEQUENCE, "invalid escape string").with_hint("Escape string must be empty or one character."));
    }
    if e == '\\' {
        return Ok(pat.to_string());
    }
    let mut afterescape = false;
    for c in pat.chars() {
        if c == e && !afterescape {
            r.push('\\');
            afterescape = true;
        } else if c == '\\' {
            r.push('\\');
            if !afterescape {
                r.push('\\');
            }
            afterescape = false;
        } else {
            r.push(c);
            afterescape = false;
        }
    }
    Ok(r)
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
    }
}
