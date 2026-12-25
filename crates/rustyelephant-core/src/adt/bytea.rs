//! Port of src/backend/utils/adt/bytea.c and encode.c (PostgreSQL 19.0):
//! the bytea type's input and output (hex and escape formats, under the
//! bytea_output setting), encode() / decode() (hex, base64, base64url,
//! base32hex, escape), and the bytea functions: concatenation, substring,
//! overlay, position, get/set_byte, get/set_bit, bit_count, reverse, the
//! integer casts, btrim/ltrim/rtrim (oracle_compat.c), LIKE (like.c),
//! convert / convert_from / convert_to (mbutils.c, for UTF8, LATIN1 and
//! SQL_ASCII), and the hash functions md5, sha224..sha512 (cryptohashfuncs.c)
//! and crc32 / crc32c.
//!
//! Portions Copyright (c) 1996-2026, PostgreSQL Global Development Group
//! Portions Copyright (c) 1994, Regents of the University of California

use std::cell::Cell;
use std::sync::Arc;

use crate::error::{PgError, PgResult, code};
use crate::types::Datum;

thread_local! {
    /// bytea_output = escape for the statement running on this thread
    static OUTPUT_ESCAPE: Cell<bool> = const { Cell::new(false) };
}

/// Set the bytea_output style for what this thread converts to text next
/// (the engine sets it at the start of every statement, and the server
/// before it encodes result rows).
pub fn set_output_escape(escape: bool) {
    OUTPUT_ESCAPE.with(|c| c.set(escape));
}

pub fn output_escape() -> bool {
    OUTPUT_ESCAPE.with(|c| c.get())
}

/// Is a bytea_output value valid? (the setting's check hook)
pub fn parse_output_setting(v: &str) -> PgResult<&'static str> {
    match v.trim().to_lowercase().as_str() {
        "hex" => Ok("hex"),
        "escape" => Ok("escape"),
        _ => Err(PgError::new(code::INVALID_PARAMETER_VALUE, format!("invalid value for parameter \"bytea_output\": \"{v}\"")).with_hint("Available values: escape, hex.")),
    }
}

pub fn datum(v: Vec<u8>) -> Datum {
    Datum::Bytea(Arc::new(v))
}

// ----------------------------------------------------------------------
// byteain / byteaout
// ----------------------------------------------------------------------

fn bad_syntax() -> PgError {
    PgError::new(code::INVALID_TEXT_REPRESENTATION, "invalid input syntax for type bytea")
}

/// byteain(): `\x` followed by hex digits, or the traditional escaped form
/// (`\\` for a backslash, `\nnn` octal for any byte)
pub fn byteain(s: &str) -> PgResult<Vec<u8>> {
    let b = s.as_bytes();
    if b.len() >= 2 && b[0] == b'\\' && b[1] == b'x' {
        return hex_decode(&s[2..]);
    }
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] != b'\\' {
            out.push(b[i]);
            i += 1;
        } else if is_octal_escape(&b[i..]) {
            out.push(octal(&b[i + 1..i + 4]));
            i += 4;
        } else if i + 1 < b.len() && b[i + 1] == b'\\' {
            out.push(b'\\');
            i += 2;
        } else {
            return Err(bad_syntax());
        }
    }
    Ok(out)
}

/// `\` then [0-3][0-7][0-7]
fn is_octal_escape(b: &[u8]) -> bool {
    b.len() >= 4 && (b'0'..=b'3').contains(&b[1]) && (b'0'..=b'7').contains(&b[2]) && (b'0'..=b'7').contains(&b[3])
}

fn octal(d: &[u8]) -> u8 {
    (((d[0] - b'0') << 6) | ((d[1] - b'0') << 3) | (d[2] - b'0')) as u8
}

/// byteaout() under the thread's bytea_output
pub fn byteaout(v: &[u8]) -> String {
    byteaout_style(v, output_escape())
}

pub fn byteaout_style(v: &[u8], escape: bool) -> String {
    if !escape {
        let mut s = String::with_capacity(2 + v.len() * 2);
        s.push_str("\\x");
        s.push_str(&hex_encode(v));
        return s;
    }
    // the traditional escaped format: \\ for a backslash, \nnn for bytes
    // outside 0x20..0x7e
    let mut s = String::with_capacity(v.len());
    for &c in v {
        if c == b'\\' {
            s.push_str("\\\\");
        } else if !(0x20..=0x7e).contains(&c) {
            s.push_str(&format!("\\{:03o}", c));
        } else {
            s.push(c as char);
        }
    }
    s
}

// ----------------------------------------------------------------------
// encode.c
// ----------------------------------------------------------------------

pub fn hex_encode(v: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut s = String::with_capacity(v.len() * 2);
    for &c in v {
        s.push(HEX[(c >> 4) as usize] as char);
        s.push(HEX[(c & 15) as usize] as char);
    }
    s
}

fn hex_value(c: char) -> Option<u8> {
    c.to_digit(16).map(|d| d as u8)
}

/// hex_decode_safe(): white space between the digit pairs is ignored
pub fn hex_decode(s: &str) -> PgResult<Vec<u8>> {
    let mut out = Vec::with_capacity(s.len() / 2);
    let mut it = s.chars().peekable();
    let bad = |c: char| PgError::new(code::INVALID_PARAMETER_VALUE, format!("invalid hexadecimal digit: \"{c}\""));
    while let Some(c) = it.next() {
        if matches!(c, ' ' | '\n' | '\t' | '\r') {
            continue;
        }
        let hi = hex_value(c).ok_or_else(|| bad(c))?;
        let Some(c2) = it.next() else {
            return Err(PgError::new(code::INVALID_PARAMETER_VALUE, "invalid hexadecimal data: odd number of digits"));
        };
        let lo = hex_value(c2).ok_or_else(|| bad(c2))?;
        out.push((hi << 4) | lo);
    }
    Ok(out)
}

const BASE64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
const BASE64URL: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";

/// pg_base64_encode_internal(): base64 breaks its lines after 76
/// characters and pads with '='; base64url does neither
fn base64_encode(src: &[u8], url: bool) -> String {
    let alphabet = if url { BASE64URL } else { BASE64 };
    let mut p: Vec<u8> = Vec::with_capacity(src.len().div_ceil(3) * 4 + src.len() / 57);
    let mut lend = 76;
    let mut pos: i32 = 2;
    let mut buf: u32 = 0;
    for &c in src {
        buf |= (c as u32) << (pos << 3);
        pos -= 1;
        if pos < 0 {
            p.push(alphabet[((buf >> 18) & 0x3f) as usize]);
            p.push(alphabet[((buf >> 12) & 0x3f) as usize]);
            p.push(alphabet[((buf >> 6) & 0x3f) as usize]);
            p.push(alphabet[(buf & 0x3f) as usize]);
            pos = 2;
            buf = 0;
            if !url && p.len() >= lend {
                p.push(b'\n');
                lend = p.len() + 76;
            }
        }
    }
    if pos != 2 {
        p.push(alphabet[((buf >> 18) & 0x3f) as usize]);
        p.push(alphabet[((buf >> 12) & 0x3f) as usize]);
        if pos == 0 {
            p.push(alphabet[((buf >> 6) & 0x3f) as usize]);
            if !url {
                p.push(b'=');
            }
        } else if !url {
            p.push(b'=');
            p.push(b'=');
        }
    }
    String::from_utf8(p).expect("base64 is ASCII")
}

fn b64_value(c: char) -> Option<u32> {
    match c {
        'A'..='Z' => Some(c as u32 - 'A' as u32),
        'a'..='z' => Some(c as u32 - 'a' as u32 + 26),
        '0'..='9' => Some(c as u32 - '0' as u32 + 52),
        '+' => Some(62),
        '/' => Some(63),
        _ => None,
    }
}

/// pg_base64_decode_internal()
fn base64_decode(s: &str, url: bool) -> PgResult<Vec<u8>> {
    let name = if url { "base64url" } else { "base64" };
    let mut out = Vec::with_capacity(s.len() * 3 / 4);
    let (mut buf, mut pos, mut end): (u32, i32, i32) = (0, 0, 0);
    for c in s.chars() {
        if matches!(c, ' ' | '\t' | '\n' | '\r') {
            continue;
        }
        let c = match (url, c) {
            (true, '-') => '+',
            (true, '_') => '/',
            _ => c,
        };
        let b = if c == '=' {
            if end == 0 {
                end = match pos {
                    2 => 1,
                    3 => 2,
                    _ => return Err(PgError::new(code::INVALID_PARAMETER_VALUE, format!("unexpected \"=\" while decoding {name} sequence"))),
                };
            }
            0
        } else {
            match b64_value(c) {
                Some(b) => b,
                None => return Err(PgError::new(code::INVALID_PARAMETER_VALUE, format!("invalid symbol \"{c}\" found while decoding {name} sequence"))),
            }
        };
        buf = (buf << 6) + b;
        pos += 1;
        if pos == 4 {
            out.push(((buf >> 16) & 255) as u8);
            if end == 0 || end > 1 {
                out.push(((buf >> 8) & 255) as u8);
            }
            if end == 0 || end > 2 {
                out.push((buf & 255) as u8);
            }
            buf = 0;
            pos = 0;
        }
    }
    if url && pos == 2 {
        buf <<= 12;
        out.push(((buf >> 16) & 0xFF) as u8);
    } else if url && pos == 3 {
        buf <<= 6;
        out.push(((buf >> 16) & 0xFF) as u8);
        out.push(((buf >> 8) & 0xFF) as u8);
    } else if pos != 0 {
        return Err(PgError::new(code::INVALID_PARAMETER_VALUE, format!("invalid {name} end sequence")).with_hint("Input data is missing padding, is truncated, or is otherwise corrupted."));
    }
    Ok(out)
}

const BASE32HEX: &[u8; 32] = b"0123456789ABCDEFGHIJKLMNOPQRSTUV";

/// base32hex_encode() (RFC 4648, padded to a multiple of 8)
fn base32hex_encode(src: &[u8]) -> String {
    let mut out: Vec<u8> = Vec::with_capacity(src.len().div_ceil(5) * 8);
    let (mut bits, mut n): (u32, i32) = (0, 0);
    for &c in src {
        bits = (bits << 8) | c as u32;
        n += 8;
        while n >= 5 {
            n -= 5;
            out.push(BASE32HEX[((bits >> n) & 0x1F) as usize]);
            bits &= (1u32 << n) - 1;
        }
    }
    if n > 0 {
        out.push(BASE32HEX[((bits << (5 - n)) & 0x1F) as usize]);
    }
    while out.len() % 8 != 0 {
        out.push(b'=');
    }
    String::from_utf8(out).expect("base32hex is ASCII")
}

/// base32hex_decode(): digits and letters A-V in either case
fn base32hex_decode(s: &str) -> PgResult<Vec<u8>> {
    let bad = |c: char| PgError::new(code::INVALID_PARAMETER_VALUE, format!("invalid symbol \"{c}\" found while decoding base32hex sequence"));
    let mut out = Vec::with_capacity(s.len() * 5 / 8);
    let (mut bits, mut n, mut pos, mut end): (u32, i32, i32, bool) = (0, 0, 0, false);
    for c in s.chars() {
        if matches!(c, ' ' | '\t' | '\n' | '\r') {
            continue;
        }
        if c == '=' {
            if !end {
                if !matches!(pos, 2 | 4 | 5 | 7) {
                    return Err(PgError::new(code::INVALID_PARAMETER_VALUE, "unexpected \"=\" while decoding base32hex sequence"));
                }
                end = true;
            }
            pos += 1;
            continue;
        }
        if end {
            return Err(bad(c));
        }
        let val = match c {
            '0'..='9' => c as u32 - '0' as u32,
            'A'..='V' => c as u32 - 'A' as u32 + 10,
            'a'..='v' => c as u32 - 'a' as u32 + 10,
            _ => return Err(bad(c)),
        };
        bits = (bits << 5) | val;
        n += 5;
        pos += 1;
        while n >= 8 {
            n -= 8;
            out.push((bits >> n) as u8);
            bits &= (1u32 << n) - 1;
        }
        if pos == 8 {
            pos = 0;
        }
    }
    Ok(out)
}

/// esc_encode(): NUL and bytes with the high bit as \nnn, backslash as \\
fn esc_encode(src: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(src.len());
    for &c in src {
        if c == 0 || c & 0x80 != 0 {
            out.extend_from_slice(format!("\\{:03o}", c).as_bytes());
        } else if c == b'\\' {
            out.extend_from_slice(b"\\\\");
        } else {
            out.push(c);
        }
    }
    out
}

/// esc_decode() (with esc_dec_len()'s syntax check)
fn esc_decode(b: &[u8]) -> PgResult<Vec<u8>> {
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] != b'\\' {
            out.push(b[i]);
            i += 1;
        } else if is_octal_escape(&b[i..]) {
            out.push(octal(&b[i + 1..i + 4]));
            i += 4;
        } else if i + 1 < b.len() && b[i + 1] == b'\\' {
            out.push(b'\\');
            i += 2;
        } else {
            return Err(bad_syntax());
        }
    }
    Ok(out)
}

fn unknown_encoding(name: &str) -> PgError {
    PgError::new(code::INVALID_PARAMETER_VALUE, format!("unrecognized encoding: \"{name}\""))
        .with_hint("Valid encodings are \"base32hex\", \"base64\", \"base64url\", \"escape\", and \"hex\".")
}

/// encode(bytea, text) -> text (binary_encode)
pub fn encode(data: &[u8], name: &str) -> PgResult<String> {
    let name_lc = name.to_lowercase();
    let n = data.len();
    // the encodings' encode_len functions
    crate::memory::check_encoded_length(match name_lc.as_str() {
        "hex" => n * 2,
        "base64" => n.div_ceil(3) * 4 + n / 57,
        "base64url" => n.div_ceil(3) * 4,
        "base32hex" => n.div_ceil(5) * 8,
        "escape" => data.iter().map(|&b| if b == 0 || b >= 0x80 { 4 } else if b == b'\\' { 2 } else { 1 }).sum(),
        _ => 0,
    })?;
    Ok(match name_lc.as_str() {
        "hex" => hex_encode(data),
        "base64" => base64_encode(data, false),
        "base64url" => base64_encode(data, true),
        "base32hex" => base32hex_encode(data),
        // the escaped bytes are ASCII except where the input was
        "escape" => String::from_utf8(esc_encode(data)).map_err(|e| invalid_utf8(e.as_bytes(), e.utf8_error().valid_up_to()))?,
        _ => return Err(unknown_encoding(name)),
    })
}

/// decode(text, text) -> bytea (binary_decode)
pub fn decode(data: &str, name: &str) -> PgResult<Vec<u8>> {
    match name.to_lowercase().as_str() {
        "hex" => hex_decode(data),
        "base64" => base64_decode(data, false),
        "base64url" => base64_decode(data, true),
        "base32hex" => base32hex_decode(data),
        "escape" => esc_decode(data.as_bytes()),
        _ => Err(unknown_encoding(name)),
    }
}

// ----------------------------------------------------------------------
// mbutils.c: the conversions between UTF8, LATIN1 and SQL_ASCII
// ----------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Encoding {
    Utf8,
    Latin1,
    SqlAscii,
}

impl Encoding {
    /// pg_char_to_encoding(): case and punctuation are ignored
    fn from_name(name: &str) -> Option<Encoding> {
        let clean: String = name.chars().filter(|c| c.is_ascii_alphanumeric()).collect::<String>().to_lowercase();
        Some(match clean.as_str() {
            "utf8" | "unicode" => Encoding::Utf8,
            "latin1" | "iso88591" => Encoding::Latin1,
            "sqlascii" => Encoding::SqlAscii,
            _ => return None,
        })
    }

}

/// pg_utf_mblen()
fn utf8_mblen(c: u8) -> usize {
    if c & 0x80 == 0 {
        1
    } else if c & 0xe0 == 0xc0 {
        2
    } else if c & 0xf0 == 0xe0 {
        3
    } else if c & 0xf8 == 0xf0 {
        4
    } else {
        1
    }
}

fn byte_list(b: &[u8]) -> String {
    b.iter().map(|c| format!("0x{c:02x}")).collect::<Vec<_>>().join(" ")
}

/// report_invalid_encoding()
fn invalid_utf8(b: &[u8], at: usize) -> PgError {
    let n = utf8_mblen(b[at]).min(b.len() - at);
    PgError::new(code::CHARACTER_NOT_IN_REPERTOIRE, format!("invalid byte sequence for encoding \"UTF8\": {}", byte_list(&b[at..at + n])))
}

/// pg_verify_mbstr() for UTF8: valid UTF-8 with no NUL
fn verify_utf8(b: &[u8]) -> PgResult<String> {
    if let Some(at) = b.iter().position(|&c| c == 0) {
        let valid = std::str::from_utf8(&b[..at]).map(|_| at).unwrap_or_else(|e| e.valid_up_to());
        return Err(invalid_utf8(b, valid));
    }
    match std::str::from_utf8(b) {
        Ok(s) => Ok(s.to_string()),
        Err(e) => Err(invalid_utf8(b, e.valid_up_to())),
    }
}

fn source_encoding(name: &str) -> PgResult<Encoding> {
    Encoding::from_name(name).ok_or_else(|| PgError::new(code::INVALID_PARAMETER_VALUE, format!("invalid source encoding name \"{name}\"")))
}

fn dest_encoding(name: &str) -> PgResult<Encoding> {
    Encoding::from_name(name).ok_or_else(|| PgError::new(code::INVALID_PARAMETER_VALUE, format!("invalid destination encoding name \"{name}\"")))
}

/// Bytes in `from` to the database encoding (UTF8)
fn to_utf8(b: &[u8], from: Encoding) -> PgResult<String> {
    match from {
        Encoding::Utf8 | Encoding::SqlAscii => verify_utf8(b),
        Encoding::Latin1 => {
            if let Some(at) = b.iter().position(|&c| c == 0) {
                return Err(PgError::new(code::CHARACTER_NOT_IN_REPERTOIRE, format!("invalid byte sequence for encoding \"LATIN1\": {}", byte_list(&b[at..at + 1]))));
            }
            Ok(b.iter().map(|&c| c as char).collect())
        }
    }
}

/// UTF8 text to bytes in `to`
fn from_utf8(s: &str, to: Encoding) -> PgResult<Vec<u8>> {
    match to {
        Encoding::Utf8 | Encoding::SqlAscii => Ok(s.as_bytes().to_vec()),
        Encoding::Latin1 => {
            let mut out = Vec::with_capacity(s.len());
            for c in s.chars() {
                if (c as u32) < 256 {
                    out.push(c as u32 as u8);
                } else {
                    let mut buf = [0u8; 4];
                    let seq = c.encode_utf8(&mut buf).as_bytes();
                    return Err(PgError::new(
                        code::UNTRANSLATABLE_CHARACTER,
                        format!("character with byte sequence {} in encoding \"UTF8\" has no equivalent in encoding \"LATIN1\"", byte_list(seq)),
                    ));
                }
            }
            Ok(out)
        }
    }
}

/// convert_from(bytea, name) -> text
pub fn convert_from(b: &[u8], from: &str) -> PgResult<String> {
    to_utf8(b, source_encoding(from)?)
}

/// convert_to(text, name) -> bytea
pub fn convert_to(s: &str, to: &str) -> PgResult<Vec<u8>> {
    from_utf8(s, dest_encoding(to)?)
}

/// convert(bytea, name, name) -> bytea
pub fn convert(b: &[u8], from: &str, to: &str) -> PgResult<Vec<u8>> {
    let (f, t) = (source_encoding(from)?, dest_encoding(to)?);
    if f == t || f == Encoding::SqlAscii || t == Encoding::SqlAscii {
        return Ok(b.to_vec());
    }
    from_utf8(&to_utf8(b, f)?, t)
}

/// length(bytea, name): the characters of the bytes in that encoding
pub fn length_in_encoding(b: &[u8], enc: &str) -> PgResult<i32> {
    let e = Encoding::from_name(enc).ok_or_else(|| PgError::new(code::INVALID_PARAMETER_VALUE, format!("invalid encoding name \"{enc}\"")))?;
    Ok(match e {
        Encoding::Utf8 => verify_utf8(b)?.chars().count() as i32,
        Encoding::Latin1 | Encoding::SqlAscii => b.len() as i32,
    })
}

// ----------------------------------------------------------------------
// bytea.c
// ----------------------------------------------------------------------

fn negative_length() -> PgError {
    PgError::new(code::SUBSTRING_ERROR, "negative substring length not allowed")
}

/// bytea_substring(): `s` 1-based, `l` None for "to the end"
pub fn substring(v: &[u8], s: i32, l: Option<i32>) -> PgResult<Vec<u8>> {
    let s1 = s.max(1);
    let l1: Option<i64> = match l {
        None => None,
        Some(l) if l < 0 => return Err(negative_length()),
        Some(l) => match s.checked_add(l) {
            None => None,
            Some(e) if e < 1 => return Ok(vec![]),
            Some(e) => Some((e - s1) as i64),
        },
    };
    let start = (s1 - 1) as usize;
    if start >= v.len() {
        return Ok(vec![]);
    }
    let end = match l1 {
        None => v.len(),
        Some(n) => (start + n.max(0) as usize).min(v.len()),
    };
    Ok(v[start..end].to_vec())
}

/// bytea_overlay()
pub fn overlay(t1: &[u8], t2: &[u8], sp: i32, sl: i32) -> PgResult<Vec<u8>> {
    if sp <= 0 {
        return Err(negative_length());
    }
    let Some(sp_pl_sl) = sp.checked_add(sl) else {
        return Err(PgError::new(code::NUMERIC_VALUE_OUT_OF_RANGE, "integer out of range"));
    };
    let mut r = substring(t1, 1, Some(sp - 1))?;
    r.extend_from_slice(t2);
    let rest = substring(t1, sp_pl_sl, None)?;
    crate::memory::check_alloc_size(r.len() + rest.len())?;
    r.extend(rest);
    Ok(r)
}

/// byteapos(): 1-based, 0 when not found, 1 for an empty pattern
pub fn position(t1: &[u8], t2: &[u8]) -> i32 {
    if t2.is_empty() {
        return 1;
    }
    t1.windows(t2.len()).position(|w| w == t2).map_or(0, |p| p as i32 + 1)
}

fn index_error(n: i64, last: i64) -> PgError {
    PgError::new(code::ARRAY_SUBSCRIPT_ERROR, format!("index {n} out of valid range, 0..{last}"))
}

/// dobyteatrim()
pub fn trim(s: &[u8], set: &[u8], left: bool, right: bool) -> Vec<u8> {
    if s.is_empty() || set.is_empty() {
        return s.to_vec();
    }
    let (mut a, mut b) = (0, s.len());
    if left {
        while a < b && set.contains(&s[a]) {
            a += 1;
        }
    }
    if right {
        while b > a && set.contains(&s[b - 1]) {
            b -= 1;
        }
    }
    s[a..b].to_vec()
}

/// bytea_int2 / bytea_int4 / bytea_int8: big-endian, at most the width
pub fn to_int(v: &[u8], width: usize) -> PgResult<i64> {
    if v.len() > width {
        let what = match width {
            2 => "smallint",
            4 => "integer",
            _ => "bigint",
        };
        return Err(PgError::new(code::NUMERIC_VALUE_OUT_OF_RANGE, format!("{what} out of range")));
    }
    let mut r: u64 = 0;
    for &c in v {
        r = (r << 8) | c as u64;
    }
    Ok(match width {
        2 => r as u16 as i16 as i64,
        4 => r as u32 as i32 as i64,
        _ => r as i64,
    })
}

// ----------------------------------------------------------------------
// cryptohashfuncs.c, pg_crc32c / crc32
// ----------------------------------------------------------------------

const SHA256_K: [u32; 64] = [
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3,
    0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
    0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13,
    0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
    0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3, 0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208,
    0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
];

/// SHA-256 or (with its own initial values, truncated) SHA-224 (FIPS 180-4)
fn sha256_family(msg: &[u8], init: [u32; 8], out_len: usize) -> Vec<u8> {
    let mut h = init;
    let mut m = msg.to_vec();
    let bitlen = (msg.len() as u64).wrapping_mul(8);
    m.push(0x80);
    while m.len() % 64 != 56 {
        m.push(0);
    }
    m.extend_from_slice(&bitlen.to_be_bytes());
    for chunk in m.chunks(64) {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([chunk[4 * i], chunk[4 * i + 1], chunk[4 * i + 2], chunk[4 * i + 3]]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16].wrapping_add(s0).wrapping_add(w[i - 7]).wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ (!e & g);
            let t1 = hh.wrapping_add(s1).wrapping_add(ch).wrapping_add(SHA256_K[i]).wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);
            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }
        for (x, y) in h.iter_mut().zip([a, b, c, d, e, f, g, hh]) {
            *x = x.wrapping_add(y);
        }
    }
    h.iter().flat_map(|x| x.to_be_bytes()).take(out_len).collect()
}

const SHA512_K: [u64; 80] = [
    0x428a2f98d728ae22, 0x7137449123ef65cd, 0xb5c0fbcfec4d3b2f, 0xe9b5dba58189dbbc, 0x3956c25bf348b538, 0x59f111f1b605d019, 0x923f82a4af194f9b,
    0xab1c5ed5da6d8118, 0xd807aa98a3030242, 0x12835b0145706fbe, 0x243185be4ee4b28c, 0x550c7dc3d5ffb4e2, 0x72be5d74f27b896f, 0x80deb1fe3b1696b1,
    0x9bdc06a725c71235, 0xc19bf174cf692694, 0xe49b69c19ef14ad2, 0xefbe4786384f25e3, 0x0fc19dc68b8cd5b5, 0x240ca1cc77ac9c65, 0x2de92c6f592b0275,
    0x4a7484aa6ea6e483, 0x5cb0a9dcbd41fbd4, 0x76f988da831153b5, 0x983e5152ee66dfab, 0xa831c66d2db43210, 0xb00327c898fb213f, 0xbf597fc7beef0ee4,
    0xc6e00bf33da88fc2, 0xd5a79147930aa725, 0x06ca6351e003826f, 0x142929670a0e6e70, 0x27b70a8546d22ffc, 0x2e1b21385c26c926, 0x4d2c6dfc5ac42aed,
    0x53380d139d95b3df, 0x650a73548baf63de, 0x766a0abb3c77b2a8, 0x81c2c92e47edaee6, 0x92722c851482353b, 0xa2bfe8a14cf10364, 0xa81a664bbc423001,
    0xc24b8b70d0f89791, 0xc76c51a30654be30, 0xd192e819d6ef5218, 0xd69906245565a910, 0xf40e35855771202a, 0x106aa07032bbd1b8, 0x19a4c116b8d2d0c8,
    0x1e376c085141ab53, 0x2748774cdf8eeb99, 0x34b0bcb5e19b48a8, 0x391c0cb3c5c95a63, 0x4ed8aa4ae3418acb, 0x5b9cca4f7763e373, 0x682e6ff3d6b2b8a3,
    0x748f82ee5defb2fc, 0x78a5636f43172f60, 0x84c87814a1f0ab72, 0x8cc702081a6439ec, 0x90befffa23631e28, 0xa4506cebde82bde9, 0xbef9a3f7b2c67915,
    0xc67178f2e372532b, 0xca273eceea26619c, 0xd186b8c721c0c207, 0xeada7dd6cde0eb1e, 0xf57d4f7fee6ed178, 0x06f067aa72176fba, 0x0a637dc5a2c898a6,
    0x113f9804bef90dae, 0x1b710b35131c471b, 0x28db77f523047d84, 0x32caab7b40c72493, 0x3c9ebe0a15c9bebc, 0x431d67c49c100d4c, 0x4cc5d4becb3e42b6,
    0x597f299cfc657e2a, 0x5fcb6fab3ad6faec, 0x6c44198c4a475817,
];

/// SHA-512 or (with its own initial values, truncated) SHA-384
fn sha512_family(msg: &[u8], init: [u64; 8], out_len: usize) -> Vec<u8> {
    let mut h = init;
    let mut m = msg.to_vec();
    let bitlen = (msg.len() as u128).wrapping_mul(8);
    m.push(0x80);
    while m.len() % 128 != 112 {
        m.push(0);
    }
    m.extend_from_slice(&bitlen.to_be_bytes());
    for chunk in m.chunks(128) {
        let mut w = [0u64; 80];
        for i in 0..16 {
            let mut b = [0u8; 8];
            b.copy_from_slice(&chunk[8 * i..8 * i + 8]);
            w[i] = u64::from_be_bytes(b);
        }
        for i in 16..80 {
            let s0 = w[i - 15].rotate_right(1) ^ w[i - 15].rotate_right(8) ^ (w[i - 15] >> 7);
            let s1 = w[i - 2].rotate_right(19) ^ w[i - 2].rotate_right(61) ^ (w[i - 2] >> 6);
            w[i] = w[i - 16].wrapping_add(s0).wrapping_add(w[i - 7]).wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..80 {
            let s1 = e.rotate_right(14) ^ e.rotate_right(18) ^ e.rotate_right(41);
            let ch = (e & f) ^ (!e & g);
            let t1 = hh.wrapping_add(s1).wrapping_add(ch).wrapping_add(SHA512_K[i]).wrapping_add(w[i]);
            let s0 = a.rotate_right(28) ^ a.rotate_right(34) ^ a.rotate_right(39);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);
            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }
        for (x, y) in h.iter_mut().zip([a, b, c, d, e, f, g, hh]) {
            *x = x.wrapping_add(y);
        }
    }
    h.iter().flat_map(|x| x.to_be_bytes()).take(out_len).collect()
}

pub fn sha224(m: &[u8]) -> Vec<u8> {
    sha256_family(m, [0xc1059ed8, 0x367cd507, 0x3070dd17, 0xf70e5939, 0xffc00b31, 0x68581511, 0x64f98fa7, 0xbefa4fa4], 28)
}

pub fn sha256(m: &[u8]) -> Vec<u8> {
    sha256_family(m, [0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19], 32)
}

pub fn sha384(m: &[u8]) -> Vec<u8> {
    sha512_family(
        m,
        [0xcbbb9d5dc1059ed8, 0x629a292a367cd507, 0x9159015a3070dd17, 0x152fecd8f70e5939, 0x67332667ffc00b31, 0x8eb44a8768581511, 0xdb0c2e0d64f98fa7, 0x47b5481dbefa4fa4],
        48,
    )
}

pub fn sha512(m: &[u8]) -> Vec<u8> {
    sha512_family(
        m,
        [0x6a09e667f3bcc908, 0xbb67ae8584caa73b, 0x3c6ef372fe94f82b, 0xa54ff53a5f1d36f1, 0x510e527fade682d1, 0x9b05688c2b3e6c1f, 0x1f83d9abfb41bd6b, 0x5be0cd19137e2179],
        64,
    )
}

/// The reflected CRC-32 with the given polynomial: crc32() uses the
/// ISO-HDLC one (0xEDB88320, as zlib), crc32c() Castagnoli's (0x82F63B78)
fn crc32_reflected(data: &[u8], poly: u32) -> u32 {
    let mut crc = !0u32;
    for &b in data {
        crc ^= b as u32;
        for _ in 0..8 {
            crc = if crc & 1 != 0 { (crc >> 1) ^ poly } else { crc >> 1 };
        }
    }
    !crc
}

pub fn crc32(data: &[u8]) -> u32 {
    crc32_reflected(data, 0xEDB8_8320)
}

pub fn crc32c(data: &[u8]) -> u32 {
    crc32_reflected(data, 0x82F6_3B78)
}

// ----------------------------------------------------------------------
// the built-in table's entry point
// ----------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ByteaOp {
    Cat,
    OctetLength,
    Substr,
    SubstrNoLen,
    Overlay,
    OverlayNoLen,
    Position,
    GetByte,
    SetByte,
    GetBit,
    SetBit,
    BitCount,
    Reverse,
    Btrim,
    Ltrim,
    Rtrim,
    Like,
    NotLike,
    LikeEscape,
    Encode,
    Decode,
    ConvertFrom,
    ConvertTo,
    Convert,
    LengthInEncoding,
    Md5,
    Sha224,
    Sha256,
    Sha384,
    Sha512,
    Crc32,
    Crc32c,
    ToInt2,
    ToInt4,
    ToInt8,
    FromInt2,
    FromInt4,
    FromInt8,
    Larger,
    Smaller,
    Cmp,
}

fn bytes(d: &Datum) -> &[u8] {
    match d {
        Datum::Bytea(v) => v,
        Datum::Text(s) => s.as_bytes(),
        other => panic!("bytea argument expected, got {other:?}"),
    }
}

fn text(d: &Datum) -> String {
    d.to_text().unwrap_or_default()
}

fn int(d: &Datum) -> i64 {
    d.as_i64().unwrap_or(0)
}

pub fn call(op: ByteaOp, a: &[Datum]) -> PgResult<Datum> {
    // every bytea function is strict
    if a.iter().any(|d| d.is_null()) {
        return Ok(Datum::Null);
    }
    use ByteaOp as B;
    Ok(match op {
        B::Cat => {
            crate::memory::check_alloc_size(bytes(&a[0]).len() + bytes(&a[1]).len())?;
            let mut v = bytes(&a[0]).to_vec();
            v.extend_from_slice(bytes(&a[1]));
            datum(v)
        }
        B::OctetLength => Datum::Int4(bytes(&a[0]).len() as i32),
        B::Substr => datum(substring(bytes(&a[0]), int(&a[1]) as i32, Some(int(&a[2]) as i32))?),
        B::SubstrNoLen => datum(substring(bytes(&a[0]), int(&a[1]) as i32, None)?),
        B::Overlay => datum(overlay(bytes(&a[0]), bytes(&a[1]), int(&a[2]) as i32, int(&a[3]) as i32)?),
        B::OverlayNoLen => {
            let sl = bytes(&a[1]).len() as i32;
            datum(overlay(bytes(&a[0]), bytes(&a[1]), int(&a[2]) as i32, sl)?)
        }
        B::Position => Datum::Int4(position(bytes(&a[0]), bytes(&a[1]))),
        B::GetByte => {
            let v = bytes(&a[0]);
            let n = int(&a[1]);
            if n < 0 || n >= v.len() as i64 {
                return Err(index_error(n, v.len() as i64 - 1));
            }
            Datum::Int4(v[n as usize] as i32)
        }
        B::SetByte => {
            let mut v = bytes(&a[0]).to_vec();
            let n = int(&a[1]);
            if n < 0 || n >= v.len() as i64 {
                return Err(index_error(n, v.len() as i64 - 1));
            }
            v[n as usize] = int(&a[2]) as u8;
            datum(v)
        }
        B::GetBit => {
            let v = bytes(&a[0]);
            let n = int(&a[1]);
            if n < 0 || n >= v.len() as i64 * 8 {
                return Err(index_error(n, v.len() as i64 * 8 - 1));
            }
            Datum::Int4(((v[(n / 8) as usize] >> (n % 8)) & 1) as i32)
        }
        B::SetBit => {
            let mut v = bytes(&a[0]).to_vec();
            let n = int(&a[1]);
            if n < 0 || n >= v.len() as i64 * 8 {
                return Err(index_error(n, v.len() as i64 * 8 - 1));
            }
            let bit = int(&a[2]);
            if bit != 0 && bit != 1 {
                return Err(PgError::new(code::INVALID_PARAMETER_VALUE, "new bit must be 0 or 1"));
            }
            let (byte, b) = ((n / 8) as usize, n % 8);
            if bit == 0 {
                v[byte] &= !(1 << b);
            } else {
                v[byte] |= 1 << b;
            }
            datum(v)
        }
        B::BitCount => Datum::Int8(bytes(&a[0]).iter().map(|c| c.count_ones() as i64).sum()),
        B::Reverse => datum(bytes(&a[0]).iter().rev().copied().collect()),
        B::Btrim => datum(trim(bytes(&a[0]), bytes(&a[1]), true, true)),
        B::Ltrim => datum(trim(bytes(&a[0]), bytes(&a[1]), true, false)),
        B::Rtrim => datum(trim(bytes(&a[0]), bytes(&a[1]), false, true)),
        B::Like => Datum::Bool(crate::adt::like::like_bytes(bytes(&a[0]), bytes(&a[1]))?),
        B::NotLike => Datum::Bool(!crate::adt::like::like_bytes(bytes(&a[0]), bytes(&a[1]))?),
        B::LikeEscape => datum(crate::adt::like::like_escape_bytes(bytes(&a[0]), bytes(&a[1]))?),
        B::Encode => Datum::Text(encode(bytes(&a[0]), &text(&a[1]))?),
        B::Decode => datum(decode(&text(&a[0]), &text(&a[1]))?),
        B::ConvertFrom => Datum::Text(convert_from(bytes(&a[0]), &text(&a[1]))?),
        B::ConvertTo => datum(convert_to(&text(&a[0]), &text(&a[1]))?),
        B::Convert => datum(convert(bytes(&a[0]), &text(&a[1]), &text(&a[2]))?),
        B::LengthInEncoding => Datum::Int4(length_in_encoding(bytes(&a[0]), &text(&a[1]))?),
        B::Md5 => Datum::Text(crate::funcs::md5_hex(bytes(&a[0]))),
        B::Sha224 => datum(sha224(bytes(&a[0]))),
        B::Sha256 => datum(sha256(bytes(&a[0]))),
        B::Sha384 => datum(sha384(bytes(&a[0]))),
        B::Sha512 => datum(sha512(bytes(&a[0]))),
        B::Crc32 => Datum::Int8(crc32(bytes(&a[0])) as i64),
        B::Crc32c => Datum::Int8(crc32c(bytes(&a[0])) as i64),
        B::ToInt2 => Datum::Int2(to_int(bytes(&a[0]), 2)? as i16),
        B::ToInt4 => Datum::Int4(to_int(bytes(&a[0]), 4)? as i32),
        B::ToInt8 => Datum::Int8(to_int(bytes(&a[0]), 8)?),
        B::FromInt2 => datum((int(&a[0]) as i16).to_be_bytes().to_vec()),
        B::FromInt4 => datum((int(&a[0]) as i32).to_be_bytes().to_vec()),
        B::FromInt8 => datum(int(&a[0]).to_be_bytes().to_vec()),
        B::Larger => if bytes(&a[0]) >= bytes(&a[1]) { a[0].clone() } else { a[1].clone() },
        B::Smaller => if bytes(&a[0]) <= bytes(&a[1]) { a[0].clone() } else { a[1].clone() },
        B::Cmp => Datum::Int4(match bytes(&a[0]).cmp(bytes(&a[1])) {
            std::cmp::Ordering::Less => -1,
            std::cmp::Ordering::Equal => 0,
            std::cmp::Ordering::Greater => 1,
        }),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn io() {
        assert_eq!(byteain("\\x01ff").unwrap(), vec![1, 255]);
        assert_eq!(byteain("\\x 01 FF").unwrap(), vec![1, 255]);
        assert!(byteain("\\x0").is_err());
        assert_eq!(byteain("a\\\\b\\001").unwrap(), b"a\\b\x01".to_vec());
        assert!(byteain("a\\b").is_err());
        assert_eq!(byteaout_style(&[1, 255], false), "\\x01ff");
        assert_eq!(byteaout_style(b"a\\b\x01\xff", true), "a\\\\b\\001\\377");
    }

    #[test]
    fn encodings() {
        assert_eq!(encode(b"hello world, a longer text", "base64").unwrap(), "aGVsbG8gd29ybGQsIGEgbG9uZ2VyIHRleHQ=");
        assert_eq!(decode("aGVsbG8=", "base64").unwrap(), b"hello");
        assert_eq!(encode(&[0xfb, 0xff], "base64url").unwrap(), "-_8");
        assert_eq!(decode("-_8", "base64url").unwrap(), vec![0xfb, 0xff]);
        assert_eq!(encode(b"foobar", "base32hex").unwrap(), "CPNMUOJ1E8======");
        assert_eq!(decode("CPNMUOJ1E8======", "base32hex").unwrap(), b"foobar");
        assert_eq!(encode(b"a\0\\", "escape").unwrap(), "a\\000\\\\");
    }

    #[test]
    fn hashes() {
        assert_eq!(hex_encode(&sha256(b"abc")), "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
        assert_eq!(hex_encode(&sha224(b"abc")), "23097d223405d8228642a477bda255b32aadbce4bda0b3f7e36c9da7");
        assert_eq!(&hex_encode(&sha512(b"abc"))[..16], "ddaf35a193617aba");
        assert_eq!(&hex_encode(&sha384(b"abc"))[..16], "cb00753f45a35e8b");
        assert_eq!(crc32(b"The quick brown fox jumps over the lazy dog"), 0x414FA339);
        assert_eq!(crc32c(b"123456789"), 0xE3069283);
    }
}
