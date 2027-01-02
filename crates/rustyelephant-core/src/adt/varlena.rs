//! Port of the text functions of src/backend/utils/adt/varlena.c,
//! oracle_compat.c (chr) and misc.c (parse_ident) in PostgreSQL 19.0.
//!
//! The older text functions that predate the module-by-module port (lower,
//! upper, substr, lpad, ...) are still in funcs.rs.
//!
//! Portions Copyright (c) 1996-2026, PostgreSQL Global Development Group
//! Portions Copyright (c) 1994, Regents of the University of California

use crate::memory::append;
use crate::error::{PgError, PgResult, code};
use crate::pg_err;
use crate::numeric::Numeric;
use crate::types::{ArrayVal, DataType, Datum};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TextOp {
    /// overlay(t1 placing t2 from sp [for sl])
    Overlay,
    Translate,
    StartsWith,
    /// text_pattern_lt() and so on: by bytes, whatever the collation
    Pattern { op: crate::plan::CmpOp, padded: bool },
    /// string_to_array(str, sep [, null_str]): not strict
    TextToArray,
    /// format(fmt, ...): not strict; `variadic` when called with VARIADIC
    Format { variadic: bool },
    /// concat(VARIADIC arr), concat_ws(sep, VARIADIC arr)
    ConcatVariadic,
    ConcatWsVariadic,
    ToHex32,
    ToHex64,
    ToBin32,
    ToBin64,
    ToOct32,
    ToOct64,
    Unistr,
    OctetLength,
    ParseIdent,
    LikeEscape,
    Chr,
    /// formatting.c to_char(number, fmt): 0 numeric, 1 int4, 2 int8,
    /// 3 float4, 4 float8
    ToChar(u8),
    /// formatting.c to_number(text, fmt)
    ToNumber,
    /// a value's text output (the type output function), as concat() and
    /// format() apply it to their "any" arguments
    Output,
}

fn text(d: &Datum) -> String {
    d.to_text().unwrap_or_default()
}

fn chars(s: &str) -> Vec<char> {
    s.chars().collect()
}

pub fn text_array(items: Vec<Datum>) -> Datum {
    ArrayVal::new(items, &DataType::Text)
}

/// concat_internal() with a separator
pub fn concat_ws(sep: &str, args: &[Datum]) -> PgResult<String> {
    let mut out = String::new();
    for (i, s) in args.iter().filter_map(|d| d.to_text()).enumerate() {
        if i > 0 {
            append(&mut out, sep)?;
        }
        append(&mut out, &s)?;
    }
    Ok(out)
}

pub fn call(op: TextOp, a: &[Datum]) -> PgResult<Datum> {
    // non-strict functions
    match op {
        TextOp::TextToArray => {
            return Ok(match text_to_array(a) {
                Some(v) => text_array(v),
                None => Datum::Null,
            });
        }
        TextOp::Format { variadic } => return text_format(a, variadic),
        TextOp::ConcatVariadic => {
            let Some(arr) = variadic_items(&a[0]) else { return Ok(Datum::Null) };
            let mut out = String::new();
            for s in arr.iter().filter_map(|d| d.to_text()) {
                append(&mut out, &s)?;
            }
            return Ok(Datum::Text(out));
        }
        TextOp::ConcatWsVariadic => {
            let Some(sep) = a[0].to_text() else { return Ok(Datum::Null) };
            let Some(arr) = variadic_items(&a[1]) else { return Ok(Datum::Null) };
            return Ok(Datum::Text(concat_ws(&sep, &arr)?));
        }
        _ => {}
    }
    if a.iter().any(|d| d.is_null()) {
        return Ok(Datum::Null);
    }
    let t = |s: String| Ok(Datum::Text(s));
    match op {
        TextOp::Overlay => {
            let t1 = text(&a[0]);
            let t2 = text(&a[1]);
            let sp = a[2].as_i64().unwrap_or(0) as i32;
            let sl = if a.len() > 3 { a[3].as_i64().unwrap_or(0) as i32 } else { t2.chars().count() as i32 };
            let r = text_overlay(&t1, &t2, sp, sl)?;
            crate::memory::check_alloc_size(r.len())?;
            t(r)
        }
        TextOp::Translate => {
            let from = chars(&text(&a[1]));
            let to = chars(&text(&a[2]));
            let mut out = String::new();
            for c in text(&a[0]).chars() {
                match from.iter().position(|&f| f == c) {
                    Some(i) => {
                        if let Some(r) = to.get(i) {
                            out.push(*r);
                        }
                    }
                    None => out.push(c),
                }
            }
            t(out)
        }
        TextOp::Pattern { op, padded } => {
            let o = text(&a[0]).trim_end_matches(|c| c == ' ' && padded).as_bytes().cmp(text(&a[1]).trim_end_matches(|c| c == ' ' && padded).as_bytes());
            Ok(Datum::Bool(op.holds(o)))
        }
        TextOp::StartsWith => Ok(Datum::Bool(text(&a[0]).starts_with(&text(&a[1])))),
        TextOp::ToHex32 => t(format!("{:x}", a[0].as_i64().unwrap_or(0) as i32 as u32)),
        TextOp::ToHex64 => t(format!("{:x}", a[0].as_i64().unwrap_or(0) as u64)),
        TextOp::ToBin32 => t(format!("{:b}", a[0].as_i64().unwrap_or(0) as i32 as u32)),
        TextOp::ToBin64 => t(format!("{:b}", a[0].as_i64().unwrap_or(0) as u64)),
        TextOp::ToOct32 => t(format!("{:o}", a[0].as_i64().unwrap_or(0) as i32 as u32)),
        TextOp::ToOct64 => t(format!("{:o}", a[0].as_i64().unwrap_or(0) as u64)),
        TextOp::Unistr => t(unistr(&text(&a[0]))?),
        TextOp::OctetLength => Ok(Datum::Int4(text(&a[0]).len() as i32)),
        TextOp::ParseIdent => {
            let strict = !matches!(a.get(1), Some(Datum::Bool(false)));
            Ok(text_array(parse_ident(&text(&a[0]), strict)?.into_iter().map(Datum::Text).collect()))
        }
        TextOp::LikeEscape => t(crate::adt::like::like_escape(&text(&a[0]), &text(&a[1]))?),
        TextOp::Chr => t(chr(a[0].as_i64().unwrap_or(0))?.to_string()),
        TextOp::Output => t(text(&a[0])),
        TextOp::ToChar(kind) => {
            use crate::adt::formatting::ToCharArg as A;
            let v = match kind {
                0 => A::Numeric(a[0].as_numeric().unwrap_or_else(Numeric::nan)),
                1 => A::Int4(a[0].as_i64().unwrap_or(0) as i32),
                2 => A::Int8(a[0].as_i64().unwrap_or(0)),
                3 => A::Float4(a[0].as_f64().unwrap_or(f64::NAN) as f32),
                _ => A::Float8(a[0].as_f64().unwrap_or(f64::NAN)),
            };
            t(crate::adt::formatting::to_char(v, &text(&a[1]))?)
        }
        TextOp::ToNumber => Ok(match crate::adt::formatting::to_number(&text(&a[0]), &text(&a[1]))? {
            Some(n) => Datum::Numeric(n),
            None => Datum::Null,
        }),
        TextOp::TextToArray | TextOp::Format { .. } | TextOp::ConcatVariadic | TextOp::ConcatWsVariadic => unreachable!(),
    }
}

/// The elements of a VARIADIC array argument (None: a NULL array)
fn variadic_items(d: &Datum) -> Option<Vec<Datum>> {
    match d {
        Datum::Array(a) => Some(a.items.clone()),
        Datum::Null => None,
        other => Some(vec![other.clone()]),
    }
}

/// text_substring(): characters [s, s+l) of `t`, 1-based
fn text_substring(t: &[char], s: i32, l: Option<i32>) -> PgResult<String> {
    let s1 = s.max(1);
    let len = t.len() as i64;
    let end = match l {
        None => len + 1,
        Some(l) => {
            if l < 0 {
                return pg_err!(code::SUBSTRING_ERROR, "negative substring length not allowed");
            }
            match s.checked_add(l) {
                Some(e) if e < 1 => return Ok(String::new()),
                Some(e) => e as i64,
                None => len + 1,
            }
        }
    };
    let lo = (s1 as i64 - 1).min(len) as usize;
    let hi = (end - 1).clamp(lo as i64, len) as usize;
    Ok(t[lo..hi].iter().collect())
}

/// text_overlay()
fn text_overlay(t1: &str, t2: &str, sp: i32, sl: i32) -> PgResult<String> {
    let Some(sp_pl_sl) = sp.checked_add(sl) else {
        return pg_err!(code::NUMERIC_VALUE_OUT_OF_RANGE, "integer out of range");
    };
    let c = chars(t1);
    let s1 = text_substring(&c, 1, Some(sp - 1))?;
    let s2 = text_substring(&c, sp_pl_sl, None)?;
    Ok(s1 + t2 + &s2)
}

/// text_to_array_internal() / split_text(): None for a NULL input string
pub fn text_to_array(a: &[Datum]) -> Option<Vec<Datum>> {
    let input = a.first()?.to_text()?;
    let sep = a.get(1).and_then(|d| d.to_text());
    let null_str = a.get(2).and_then(|d| d.to_text());
    let field = |s: &str| if null_str.as_deref() == Some(s) { Datum::Null } else { Datum::Text(s.to_string()) };
    if input.is_empty() {
        return Some(vec![]);
    }
    Some(match sep {
        // NULL separator: every character is a field
        None => input.chars().map(|c| field(&c.to_string())).collect(),
        Some(s) if s.is_empty() => vec![field(&input)],
        Some(s) => input.split(s.as_str()).map(field).collect(),
    })
}

/// chr(): the character with code point `n`
pub fn chr(n: i64) -> PgResult<char> {
    if n < 0 {
        return pg_err!(code::INVALID_PARAMETER_VALUE, "character number must be positive");
    }
    if n == 0 {
        return pg_err!(code::PROGRAM_LIMIT_EXCEEDED, "null character not permitted");
    }
    if n > 0x10FFFF {
        return pg_err!(code::PROGRAM_LIMIT_EXCEEDED, "requested character too large for encoding: {n}");
    }
    match char::from_u32(n as u32) {
        Some(c) => Ok(c),
        None => pg_err!(code::PROGRAM_LIMIT_EXCEEDED, "requested character not valid for encoding: {n}"),
    }
}

/// unistr(): resolve Unicode escapes
fn unistr(s: &str) -> PgResult<String> {
    let b: Vec<char> = s.chars().collect();
    let mut out = String::new();
    let mut pair_first: u32 = 0;
    let bad_pair = || Err(PgError::new(code::SYNTAX_ERROR, "invalid Unicode surrogate pair"));
    let hexn = |at: usize, n: usize| -> Option<u32> {
        if at + n > b.len() || !b[at..at + n].iter().all(|c| c.is_ascii_hexdigit()) {
            return None;
        }
        Some(b[at..at + n].iter().fold(0u32, |v, c| v * 16 + c.to_digit(16).unwrap()))
    };
    let mut i = 0;
    while i < b.len() {
        if b[i] != '\\' {
            if pair_first != 0 {
                return bad_pair();
            }
            out.push(b[i]);
            i += 1;
            continue;
        }
        if b.get(i + 1) == Some(&'\\') {
            if pair_first != 0 {
                return bad_pair();
            }
            out.push('\\');
            i += 2;
            continue;
        }
        let (u, step) = if let Some(u) = hexn(i + 1, 4) {
            (u, 5)
        } else if b.get(i + 1) == Some(&'u') && hexn(i + 2, 4).is_some() {
            (hexn(i + 2, 4).unwrap(), 6)
        } else if b.get(i + 1) == Some(&'+') && hexn(i + 2, 6).is_some() {
            (hexn(i + 2, 6).unwrap(), 8)
        } else if b.get(i + 1) == Some(&'U') && hexn(i + 2, 8).is_some() {
            (hexn(i + 2, 8).unwrap(), 10)
        } else {
            return Err(PgError::new(code::SYNTAX_ERROR, "invalid Unicode escape")
                .with_hint("Unicode escapes must be \\XXXX, \\+XXXXXX, \\uXXXX, or \\UXXXXXXXX."));
        };
        if u == 0 || u > 0x10FFFF {
            return pg_err!(code::INVALID_PARAMETER_VALUE, "invalid Unicode code point: {u:04X}");
        }
        let second = (0xDC00..=0xDFFF).contains(&u);
        let mut cp = u;
        if pair_first != 0 {
            if !second {
                return bad_pair();
            }
            cp = ((pair_first & 0x3FF) << 10) + (u & 0x3FF) + 0x10000;
            pair_first = 0;
        } else if second {
            return bad_pair();
        }
        if (0xD800..=0xDBFF).contains(&cp) {
            pair_first = cp;
        } else {
            out.push(char::from_u32(cp).unwrap_or('\u{fffd}'));
        }
        i += step;
    }
    if pair_first != 0 {
        return bad_pair();
    }
    Ok(out)
}

/// misc.c parse_ident()
fn parse_ident(qualname: &str, strict: bool) -> PgResult<Vec<String>> {
    let invalid = |detail: Option<&str>| {
        let e = PgError::new(code::INVALID_PARAMETER_VALUE, format!("string is not a valid identifier: \"{qualname}\""));
        Err(match detail {
            Some(d) => e.with_detail(d),
            None => e,
        })
    };
    let s: Vec<char> = qualname.chars().collect();
    let isspace = |c: char| matches!(c, ' ' | '\t' | '\n' | '\r' | '\x0c' | '\x0b');
    let ident_start = |c: char| c.is_ascii_alphabetic() || c == '_' || !c.is_ascii();
    let ident_cont = |c: char| ident_start(c) || c.is_ascii_digit() || c == '$';
    let mut out = Vec::new();
    let mut p = 0;
    let mut after_dot = false;
    while p < s.len() && isspace(s[p]) {
        p += 1;
    }
    loop {
        let mut missing = true;
        if s.get(p) == Some(&'"') {
            let mut name = String::new();
            let mut q = p + 1;
            loop {
                match s[q.min(s.len())..].iter().position(|&c| c == '"') {
                    None => return invalid(Some("String has unclosed double quotes.")),
                    Some(k) => {
                        name.extend(&s[q..q + k]);
                        q += k;
                        if s.get(q + 1) == Some(&'"') {
                            name.push('"');
                            q += 2;
                            continue;
                        }
                        break;
                    }
                }
            }
            p = q + 1;
            if name.is_empty() {
                return invalid(Some("Quoted identifier must not be empty."));
            }
            out.push(name);
            missing = false;
        } else if s.get(p).is_some_and(|&c| ident_start(c)) {
            let st = p;
            p += 1;
            while s.get(p).is_some_and(|&c| ident_cont(c)) {
                p += 1;
            }
            out.push(s[st..p].iter().map(|c| c.to_ascii_lowercase()).collect());
            missing = false;
        }
        if missing {
            if s.get(p) == Some(&'.') {
                return invalid(Some("No valid identifier before \".\"."));
            } else if after_dot {
                return invalid(Some("No valid identifier after \".\"."));
            }
            return invalid(None);
        }
        while p < s.len() && isspace(s[p]) {
            p += 1;
        }
        if s.get(p) == Some(&'.') {
            after_dot = true;
            p += 1;
            while p < s.len() && isspace(s[p]) {
                p += 1;
            }
        } else if p >= s.len() {
            break;
        } else {
            if strict {
                return invalid(None);
            }
            break;
        }
    }
    Ok(out)
}

fn fmt_err(msg: String) -> PgError {
    PgError::new(code::INVALID_PARAMETER_VALUE, msg).with_hint("For a single \"%\" use \"%%\".")
}

/// text_format(): format(fmt, args...). The arguments arrive as their
/// text output (NULL stays NULL); with VARIADIC the last one is the array.
fn text_format(a: &[Datum], variadic: bool) -> PgResult<Datum> {
    let Some(fmt) = a.first().and_then(|d| d.to_text()) else { return Ok(Datum::Null) };
    let args: Vec<Option<String>> = if variadic {
        match a.get(1) {
            Some(Datum::Array(arr)) => arr.items.iter().map(|d| d.to_text()).collect(),
            _ => vec![],
        }
    } else {
        a[1..].iter().map(|d| d.to_text()).collect()
    };
    let nargs = args.len() + 1;
    let f: Vec<char> = fmt.chars().collect();
    let end = f.len();
    let unterminated = || fmt_err("unterminated format() type specifier".into());
    let advance = |cp: &mut usize| -> PgResult<()> {
        *cp += 1;
        if *cp >= end { Err(unterminated()) } else { Ok(()) }
    };
    // text_format_parse_digits()
    let parse_digits = |cp: &mut usize| -> PgResult<Option<i32>> {
        let mut found = false;
        let mut val: i32 = 0;
        while f[*cp].is_ascii_digit() {
            let d = f[*cp] as i32 - '0' as i32;
            val = val
                .checked_mul(10)
                .and_then(|v| v.checked_add(d))
                .ok_or_else(|| PgError::new(code::NUMERIC_VALUE_OUT_OF_RANGE, "number is out of range"))?;
            advance(cp)?;
            found = true;
        }
        Ok(if found { Some(val) } else { None })
    };
    let mut out = String::new();
    let mut arg = 1usize;
    let mut cp = 0usize;
    while cp < end {
        if f[cp] != '%' {
            append(&mut out, f[cp].encode_utf8(&mut [0; 4]))?;
            cp += 1;
            continue;
        }
        advance(&mut cp)?;
        if f[cp] == '%' {
            append(&mut out, "%")?;
            cp += 1;
            continue;
        }
        // text_format_parse_format()
        let mut argpos: i32 = -1;
        let mut widthpos: i32 = -1;
        let mut minus = false;
        let mut width: i32 = 0;
        'parse: {
            if let Some(n) = parse_digits(&mut cp)? {
                if f[cp] != '$' {
                    width = n;
                    break 'parse;
                }
                if n == 0 {
                    return pg_err!(code::INVALID_PARAMETER_VALUE, "format specifies argument 0, but arguments are numbered from 1");
                }
                argpos = n;
                advance(&mut cp)?;
            }
            while f[cp] == '-' {
                minus = true;
                advance(&mut cp)?;
            }
            if f[cp] == '*' {
                advance(&mut cp)?;
                if let Some(n) = parse_digits(&mut cp)? {
                    if f[cp] != '$' {
                        return pg_err!(code::INVALID_PARAMETER_VALUE, "width argument position must be ended by \"$\"");
                    }
                    if n == 0 {
                        return pg_err!(code::INVALID_PARAMETER_VALUE, "format specifies argument 0, but arguments are numbered from 1");
                    }
                    widthpos = n;
                    advance(&mut cp)?;
                } else {
                    widthpos = 0;
                }
            } else if let Some(n) = parse_digits(&mut cp)? {
                width = n;
            }
        }
        let conv = f[cp];
        if !matches!(conv, 's' | 'I' | 'L') {
            return Err(fmt_err(format!("unrecognized format() type specifier \"{conv}\"")));
        }
        if widthpos >= 0 {
            if widthpos > 0 {
                arg = widthpos as usize;
            }
            if arg >= nargs {
                return pg_err!(code::INVALID_PARAMETER_VALUE, "too few arguments for format()");
            }
            width = match &args[arg - 1] {
                None => 0,
                Some(s) => crate::adt::numutils::pg_strtoint32(s)?,
            };
            arg += 1;
        }
        if argpos > 0 {
            arg = argpos as usize;
        }
        if arg >= nargs {
            return pg_err!(code::INVALID_PARAMETER_VALUE, "too few arguments for format()");
        }
        let value = args[arg - 1].clone();
        arg += 1;
        // text_format_string_conversion()
        let s = match (value, conv) {
            (None, 's') => String::new(),
            (None, 'L') => "NULL".into(),
            (None, _) => return pg_err!(code::NULL_VALUE_NOT_ALLOWED, "null values cannot be formatted as an SQL identifier"),
            (Some(v), 'I') => crate::syscat::quote_ident(&v),
            (Some(v), 'L') => crate::syscat::quote_literal_e(&v),
            (Some(v), _) => v,
        };
        // text_format_append_string()
        if width == 0 {
            append(&mut out, &s)?;
        } else {
            let mut left = minus;
            if width < 0 {
                left = true;
                if width == i32::MIN {
                    return pg_err!(code::NUMERIC_VALUE_OUT_OF_RANGE, "number is out of range");
                }
                width = -width;
            }
            let pad = (width as usize).saturating_sub(s.chars().count());
            if left {
                append(&mut out, &s)?;
                crate::memory::check_enlarge(&out, pad)?;
                out.extend(std::iter::repeat_n(' ', pad));
            } else {
                crate::memory::check_enlarge(&out, pad)?;
                out.extend(std::iter::repeat_n(' ', pad));
                append(&mut out, &s)?;
            }
        }
        cp += 1;
    }
    Ok(Datum::Text(out))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fmt(a: &[&str]) -> String {
        let d: Vec<Datum> = a.iter().map(|s| Datum::Text(s.to_string())).collect();
        text_format(&d, false).unwrap().to_text().unwrap()
    }

    #[test]
    fn format_specs() {
        assert_eq!(fmt(&["%2$s %1$s", "a", "b"]), "b a");
        assert_eq!(fmt(&["%-5s|%5s|", "x", "y"]), "x    |    y|");
        assert_eq!(fmt(&["%*s|", "4", "a"]), "   a|");
        assert_eq!(fmt(&["%I", "my col"]), "\"my col\"");
    }

    #[test]
    fn misc() {
        assert_eq!(text_overlay("Txxxxas", "hom", 2, 4).unwrap(), "Thomas");
        assert_eq!(unistr("d\\0061t\\+000061").unwrap(), "data");
        assert_eq!(parse_ident("\"Foo\".bar", true).unwrap(), vec!["Foo", "bar"]);
    }
}
