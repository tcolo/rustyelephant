//! Character encodings: a port of src/common/wchar.c (the checks of a
//! string), and of src/backend/utils/mb/conv.c and mbutils.c (the conversions
//! from and to UTF-8), PostgreSQL 19.0.
//!
//! The maps are those of src/backend/utils/mb/Unicode, which come from the
//! Unicode Consortium and the national standards, packed by
//! tools/gen_encodings.py.
//!
//! Portions Copyright (c) 1996-2026, PostgreSQL Global Development Group
//! Portions Copyright (c) 1994, Regents of the University of California

use crate::error::{PgError, PgResult, code};
use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::OnceLock;

/// enum pg_enc
pub const SQL_ASCII: i32 = 0;
const EUC_JP: i32 = 1;
const EUC_CN: i32 = 2;
const EUC_KR: i32 = 3;
const EUC_TW: i32 = 4;
const EUC_JIS_2004: i32 = 5;
pub const UTF8: i32 = 6;
const LATIN1: i32 = 8;
const SJIS: i32 = 35;
const BIG5: i32 = 36;
const GBK: i32 = 37;
const UHC: i32 = 38;
const GB18030: i32 = 39;
const JOHAB: i32 = 40;
const SHIFT_JIS_2004: i32 = 41;
const COUNT: usize = 42;

pub use crate::adt::misc::{char_to_encoding as number, encoding_to_char as name};

thread_local! {
    static CLIENT: std::cell::Cell<i32> = const { std::cell::Cell::new(UTF8) };
}

/// pg_get_client_encoding(), of the session that this thread works for
pub fn client() -> i32 {
    CLIENT.get()
}

/// SetClientEncoding()
pub fn set_client(enc: i32) {
    CLIENT.set(enc);
}

/// Do the client's bytes differ from the server's?
pub fn client_differs() -> bool {
    !matches!(client(), UTF8 | SQL_ASCII)
}

/// pg_server_to_client()
pub fn to_client(s: &str) -> PgResult<Cow<'_, [u8]>> {
    if s.is_ascii() || !client_differs() {
        return Ok(Cow::Borrowed(s.as_bytes()));
    }
    from_utf8(client(), s).map(Cow::Owned)
}

/// pg_client_to_server()
pub fn from_client(s: &[u8]) -> PgResult<Cow<'_, str>> {
    if client_differs() {
        return to_utf8(client(), s).map(Cow::Owned);
    }
    verify(UTF8, s)?;
    Ok(Cow::Borrowed(std::str::from_utf8(s).expect("it has been verified")))
}

fn euc(c: u8) -> bool {
    (0xa1..=0xfe).contains(&c)
}

/// pg_encoding_mblen()
fn mblen(enc: i32, s: &[u8]) -> usize {
    let c = s[0];
    match enc {
        UTF8 => match c {
            c if c & 0x80 == 0 => 1,
            c if c & 0xe0 == 0xc0 => 2,
            c if c & 0xf0 == 0xe0 => 3,
            c if c & 0xf8 == 0xf0 => 4,
            _ => 1,
        },
        _ if c & 0x80 == 0 => 1,
        // (longer than the characters there are)
        EUC_CN if matches!(c, 0x8e | 0x8f) => 3,
        EUC_JP | EUC_KR | EUC_JIS_2004 | JOHAB => if c == 0x8f { 3 } else { 2 },
        EUC_TW => match c {
            0x8e => 4,
            0x8f => 3,
            _ => 2,
        },
        EUC_CN => 2,
        SJIS | SHIFT_JIS_2004 => if (0xa1..=0xdf).contains(&c) { 1 } else { 2 },
        BIG5 | GBK | UHC => 2,
        GB18030 => if s.get(1).is_some_and(u8::is_ascii_digit) { 4 } else { 2 },
        _ => 1,
    }
}

/// pg_encoding_verifymbchar(), without UTF8: how long the character is that
/// the string begins with, if it is one
fn verify_char(enc: i32, s: &[u8]) -> Option<usize> {
    let c = s[0];
    if c & 0x80 == 0 {
        return Some(1);
    }
    let n = mblen(enc, s);
    let at = |i: usize| s[i];
    if s.len() < n && !matches!(enc, GB18030 | EUC_KR | EUC_CN) {
        return None;
    }
    let ok = match enc {
        EUC_JP | EUC_JIS_2004 => match c {
            0x8e => (0xa1..=0xdf).contains(&at(1)),
            0x8f => euc(at(1)) && euc(at(2)),
            _ => euc(c) && euc(at(1)),
        },
        EUC_KR | EUC_CN => return (s.len() >= 2 && euc(c) && euc(at(1))).then_some(2),
        EUC_TW => match c {
            0x8e => (0xa1..=0xa7).contains(&at(1)) && euc(at(2)) && euc(at(3)),
            0x8f => false,
            _ => euc(at(1)),
        },
        JOHAB => s[1..n].iter().all(|c| euc(*c)),
        SJIS | SHIFT_JIS_2004 => n == 1 || (matches!(c, 0x81..=0x9f | 0xe0..=0xfc) && matches!(at(1), 0x40..=0x7e | 0x80..=0xfc)),
        // (the two bytes that stand for something invalid)
        BIG5 | GBK | UHC => at(1) != 0 && (c, at(1)) != (0x8d, b' '),
        GB18030 => {
            let digit = |i: usize| s.get(i).is_some_and(u8::is_ascii_digit);
            let high = |i: usize| s.get(i).is_some_and(|c| (0x81..=0xfe).contains(c));
            return if s.len() >= 4 && digit(1) {
                (high(0) && high(2) && digit(3)).then_some(4)
            } else {
                (s.len() >= 2 && high(0) && matches!(at(1), 0x40..=0x7e | 0x80..=0xfe)).then_some(2)
            };
        }
        _ => true,
    };
    ok.then_some(n)
}

fn bytes(s: &[u8]) -> String {
    s.iter().take(8).map(|c| format!("0x{c:02x}")).collect::<Vec<_>>().join(" ")
}

/// report_invalid_encoding()
fn invalid(enc: i32, s: &[u8]) -> PgError {
    PgError::new(code::CHARACTER_NOT_IN_REPERTOIRE, format!("invalid byte sequence for encoding \"{}\": {}", name(enc), bytes(&s[..mblen(enc, s).min(s.len())])))
}

/// report_untranslatable_char()
fn untranslatable(from: i32, to: i32, s: &[u8]) -> PgError {
    let what = bytes(&s[..mblen(from, s).min(s.len())]);
    PgError::new(code::UNTRANSLATABLE_CHARACTER, format!("character with byte sequence {what} in encoding \"{}\" has no equivalent in encoding \"{}\"", name(from), name(to)))
}

/// pg_verify_mbstr_len(): of a good string, the characters
pub fn length(enc: i32, s: &[u8]) -> PgResult<usize> {
    verify(enc, s)?;
    let (mut at, mut n) = (0, 0);
    while at < s.len() {
        at += mblen(enc, &s[at..]);
        n += 1;
    }
    Ok(n)
}

/// pg_verify_mbstr()
pub fn verify(enc: i32, s: &[u8]) -> PgResult<()> {
    if enc == UTF8 {
        let end = s.iter().position(|c| *c == 0).unwrap_or(s.len());
        let good = std::str::from_utf8(&s[..end]).map_or_else(|e| e.valid_up_to(), |_| end);
        return if good == s.len() { Ok(()) } else { Err(invalid(enc, &s[good..])) };
    }
    let mut at = 0;
    while at < s.len() {
        match verify_char(enc, &s[at..]).filter(|_| s[at] != 0) {
            Some(n) => at += n,
            None => return Err(invalid(enc, &s[at..])),
        }
    }
    Ok(())
}

// ----------------------------------------------------------------------
// The maps
// ----------------------------------------------------------------------

/// Between the codes of an encoding and those of Unicode, each sorted
#[derive(Default)]
struct Map {
    to_unicode: Vec<(u32, u32)>,
    from_unicode: Vec<(u32, u32)>,
    /// characters of two code points
    combined: Vec<(u32, [u32; 2])>,
}

fn find(v: &[(u32, u32)], c: u32) -> Option<u32> {
    v.binary_search_by_key(&c, |x| x.0).ok().map(|i| v[i].1)
}

static PACKED: &[u8] = include_bytes!("pgcat/encodings.bin");

struct Reader(&'static [u8]);

impl Reader {
    fn byte(&mut self) -> u8 {
        let b = self.0[0];
        self.0 = &self.0[1..];
        b
    }

    fn take(&mut self, n: usize) -> &'static [u8] {
        let (a, b) = self.0.split_at(n);
        self.0 = b;
        a
    }

    fn number(&mut self) -> u64 {
        let (mut n, mut shift) = (0, 0);
        loop {
            let b = self.byte();
            n |= ((b & 127) as u64) << shift;
            if b < 128 {
                return n;
            }
            shift += 7;
        }
    }

    /// Pairs, where both numbers mostly grow by one
    fn pairs(&mut self, mut f: impl FnMut(u32, u32)) {
        let (mut a, mut b) = (0i64, 0i64);
        for _ in 0..self.number() {
            let x = self.number();
            a += (x / 2) as i64;
            let d = self.number() as i64;
            b += if d % 2 == 0 { d / 2 } else { -(d + 1) / 2 };
            let n = if x % 2 == 1 { self.number() as i64 + 2 } else { 1 };
            (0..n).for_each(|i| f((a + i) as u32, (b + i) as u32));
            (a, b) = (a + n, b + n);
        }
    }
}

/// How characters of Japan and Taiwan go into another encoding of theirs
struct Direct {
    /// of what there is not: 1 it is invalid, 2 there is no equivalent, or
    /// what stands for it
    missing: u32,
    map: Vec<(u32, u32)>,
}

/// euc_jp_and_sjis.c, euc_tw_and_big5.c and euc2004_sjis2004.c
fn asian(from: i32, to: i32) -> Option<&'static Direct> {
    static MAPS: OnceLock<HashMap<(i32, i32), Direct>> = OnceLock::new();
    let maps = MAPS.get_or_init(|| {
        let mut all = sections().0;
        let mut maps = HashMap::new();
        while !all.0.is_empty() {
            let size = u32::from_le_bytes(all.take(4).try_into().expect("four bytes")) as usize;
            let mut r = Reader(all.take(size));
            let pair = (r.byte() as i32, r.byte() as i32);
            let missing = r.number() as u32;
            let mut map = vec![];
            r.pairs(|a, b| map.push((a, b)));
            maps.insert(pair, Direct { missing, map });
        }
        maps
    });
    maps.get(&(from, to))
}

/// The pairs of asian(), and the encodings with their maps to Unicode
fn sections() -> (Reader, Reader) {
    let mut r = Reader(PACKED);
    let n = r.byte() as usize;
    r.take(n * 130);
    let size = u32::from_le_bytes(r.take(4).try_into().expect("four bytes")) as usize;
    (Reader(r.take(size)), r)
}

/// local2local(): the upper half of one-byte encodings into each other
fn direct() -> &'static HashMap<(i32, i32), &'static [u8]> {
    static D: OnceLock<HashMap<(i32, i32), &'static [u8]>> = OnceLock::new();
    D.get_or_init(|| {
        let mut r = Reader(PACKED);
        (0..r.byte()).map(|_| ((r.byte() as i32, r.byte() as i32), r.take(128))).collect()
    })
}

fn map(enc: i32) -> &'static Map {
    static MAPS: [OnceLock<Map>; COUNT] = [const { OnceLock::new() }; COUNT];
    MAPS[enc as usize].get_or_init(|| {
        let mut r = sections().1;
        while !r.0.is_empty() {
            let size = u32::from_le_bytes(r.take(4).try_into().expect("four bytes")) as usize;
            let mut r = Reader(r.take(size));
            if r.byte() as i32 == enc {
                return unpack(&mut r);
            }
        }
        Map::default()
    })
}

fn unpack(r: &mut Reader) -> Map {
    let base = r.byte();
    let mut to: Vec<(u32, u32)> = if base == 255 { vec![] } else { map(base as i32).to_unicode.clone() };
    // parts of the other one that are not in this one
    let mut at = 0u64;
    for _ in 0..r.number() {
        let first = at + r.number();
        at = first + r.number();
        let (a, b) = (to.partition_point(|x| (x.0 as u64) < first), to.partition_point(|x| x.0 as u64 <= at));
        to.drain(a..b);
    }
    let mut own = Vec::new();
    r.pairs(|a, b| own.push((a, b)));
    if !own.is_empty() {
        to.retain(|x| own.binary_search_by_key(&x.0, |o| o.0).is_err());
        to.extend(own);
        to.sort_unstable();
    }
    // the way back: the first code of each, but for these
    let mut from: Vec<(u32, u32)> = to.iter().map(|x| (x.1, x.0)).collect();
    from.sort_unstable();
    from.dedup_by_key(|x| x.0);
    r.pairs(|a, _| {
        if let Ok(i) = from.binary_search_by_key(&a, |x| x.0) {
            from.remove(i);
        }
    });
    r.pairs(|a, b| match from.binary_search_by_key(&a, |x| x.0) {
        Ok(i) => from[i].1 = b,
        Err(i) => from.insert(i, (a, b)),
    });
    let combined = (0..r.number()).map(|_| (r.number() as u32, [r.number() as u32, r.number() as u32])).collect();
    Map { to_unicode: to, from_unicode: from, combined }
}

// ----------------------------------------------------------------------
// GB18030: most of its codes of four bytes follow those of Unicode
// (utf8_and_gb18030.c)
// ----------------------------------------------------------------------

/// The first and last of Unicode, and the code of the first
const RANGES: [(u32, u32, u32); 13] = [
    (0x0452, 0x200F, 0x8130D330), (0x2643, 0x2E80, 0x8137A839), (0x361B, 0x3917, 0x8230A633), (0x3CE1, 0x4055, 0x8231D438), (0x4160, 0x4336, 0x8232C937),
    (0x44D7, 0x464B, 0x8233A339), (0x478E, 0x4946, 0x8233E838), (0x49B8, 0x4C76, 0x8234A131), (0x9FA6, 0xD7FF, 0x82358F33), (0xE865, 0xF92B, 0x8336D030),
    (0xFA2A, 0xFE2F, 0x84309C38), (0xFFE6, 0xFFFF, 0x8431A234), (0x10000, 0x10FFFF, 0x90308130),
];

fn linear(gb: u32) -> u32 {
    let [a, b, c, d] = gb.to_be_bytes().map(u32::from);
    (a * 12600 + b * 1260 + c * 10 + d).wrapping_sub(0x81 * 12600 + 0x30 * 1260 + 0x81 * 10 + 0x30)
}

fn unlinear(n: u32) -> u32 {
    (0x81 + n / 12600) << 24 | (0x30 + n / 1260 % 10) << 16 | (0x81 + n / 10 % 126) << 8 | (0x30 + n % 10)
}

// ----------------------------------------------------------------------
// Conversions
// ----------------------------------------------------------------------

/// LocalToUtf()
pub fn to_utf8(enc: i32, s: &[u8]) -> PgResult<String> {
    if matches!(enc, UTF8 | SQL_ASCII) {
        verify(UTF8, s)?;
        return Ok(String::from_utf8(s.to_vec()).expect("it has been verified"));
    }
    let mut out = String::with_capacity(s.len() * 2);
    local_to_utf(enc, s, &mut out)?;
    Ok(out)
}

/// The same as far as it goes, with the error that stopped it
pub fn to_utf8_until(enc: i32, s: &[u8]) -> (String, Option<PgError>) {
    let mut out = String::with_capacity(s.len() * 2);
    let e = local_to_utf(enc, s, &mut out).err();
    (out, e)
}

fn local_to_utf(enc: i32, s: &[u8], out: &mut String) -> PgResult<()> {
    let map = map(enc);
    let mut at = 0;
    while at < s.len() {
        let c = s[at];
        if c == 0 {
            return Err(invalid(enc, &s[at..]));
        }
        if c < 0x80 {
            out.push(c as char);
            at += 1;
            continue;
        }
        if enc == LATIN1 {
            out.push(c as char);
            at += 1;
            continue;
        }
        let Some(n) = verify_char(enc, &s[at..]) else { return Err(invalid(enc, &s[at..])) };
        let word = s[at..at + n].iter().fold(0u32, |w, b| w << 8 | *b as u32);
        if let Some(u) = find(&map.to_unicode, word).and_then(char::from_u32) {
            out.push(u);
        } else if let Some((_, pair)) = map.combined.iter().find(|x| x.0 == word) {
            out.extend(pair.iter().filter_map(|u| char::from_u32(*u)));
        } else {
            let of = |r: &&(u32, u32, u32)| n == 4 && word >= r.2 && linear(word) - linear(r.2) <= r.1 - r.0;
            let u = RANGES.iter().find(of).filter(|_| enc == GB18030).and_then(|r| char::from_u32(linear(word) - linear(r.2) + r.0));
            out.push(u.ok_or_else(|| untranslatable(enc, UTF8, &s[at..]))?);
        }
        at += n;
    }
    Ok(())
}

/// UtfToLocal()
pub fn from_utf8(enc: i32, s: &str) -> PgResult<Vec<u8>> {
    if matches!(enc, UTF8 | SQL_ASCII) {
        return Ok(s.as_bytes().to_vec());
    }
    let map = map(enc);
    let mut out = Vec::with_capacity(s.len());
    let mut it = s.char_indices().peekable();
    while let Some((at, c)) = it.next() {
        let u = c as u32;
        if u < 0x80 {
            if u == 0 {
                return Err(invalid(UTF8, &s.as_bytes()[at..]));
            }
            out.push(u as u8);
            continue;
        }
        let mut two = || {
            let next = it.peek()?.1 as u32;
            map.combined.iter().find(|x| x.1 == [u, next]).map(|x| x.0)
        };
        let code = if enc == LATIN1 {
            Some(u).filter(|u| *u < 256)
        } else if let Some(c) = if map.combined.is_empty() { None } else { two() } {
            it.next();
            Some(c)
        } else {
            let range = || RANGES.iter().find(|r| enc == GB18030 && (r.0..=r.1).contains(&u)).map(|r| unlinear(u - r.0 + linear(r.2)));
            find(&map.from_unicode, u).or_else(range)
        };
        let Some(code) = code else { return Err(untranslatable(UTF8, enc, &s.as_bytes()[at..])) };
        out.extend(code.to_be_bytes().into_iter().skip((code.leading_zeros() as usize / 8).min(3)));
    }
    Ok(out)
}

/// FindDefaultConversionProc(): is there a conversion?
pub fn convertible(from: i32, to: i32) -> bool {
    from == to || [from, to].iter().any(|e| matches!(*e, UTF8 | SQL_ASCII)) || direct().contains_key(&(from, to)) || asian(from, to).is_some()
}

/// pg_do_encoding_conversion(), after a look at the string
pub fn convert(s: &[u8], from: i32, to: i32) -> PgResult<Cow<'_, [u8]>> {
    verify(from, s)?;
    if from == to || to == SQL_ASCII {
        return Ok(Cow::Borrowed(s));
    }
    if from == SQL_ASCII {
        verify(to, s)?;
        return Ok(Cow::Borrowed(s));
    }
    if !convertible(from, to) {
        return Err(PgError::new(code::UNDEFINED_FUNCTION, format!("default conversion function for encoding \"{}\" to \"{}\" does not exist", name(from), name(to))));
    }
    if let Some(t) = direct().get(&(from, to)) {
        let one = |(i, c): (usize, &u8)| match *c {
            c if c < 0x80 => Ok(c),
            c if t[c as usize - 128] != 0 => Ok(t[c as usize - 128]),
            _ => Err(untranslatable(from, to, &s[i..])),
        };
        return s.iter().enumerate().map(one).collect::<PgResult<Vec<u8>>>().map(Cow::Owned);
    }
    if from == UTF8 {
        return from_utf8(to, std::str::from_utf8(s).expect("it has been verified")).map(Cow::Owned);
    }
    if to == UTF8 {
        return to_utf8(from, s).map(|s| Cow::Owned(s.into_bytes()));
    }
    let d = asian(from, to).expect("it is convertible");
    let (mut at, mut out) = (0, Vec::with_capacity(s.len()));
    while at < s.len() {
        let c = &s[at..at + verify_char(from, &s[at..]).expect("it has been verified")];
        let code = match c {
            [c] if c.is_ascii() => *c as u32,
            c => match find(&d.map, c.iter().fold(0, |w, b| w << 8 | *b as u32)).unwrap_or(d.missing) {
                1 => return Err(invalid(from, &s[at..])),
                2 => return Err(untranslatable(from, to, &s[at..])),
                c => c,
            },
        };
        out.extend(code.to_be_bytes().into_iter().skip((code.leading_zeros() as usize / 8).min(3)));
        at += c.len();
    }
    Ok(Cow::Owned(out))
}

#[test]
fn every_character_and_back() {
    for enc in 0..COUNT as i32 {
        if name(enc).is_empty() {
            continue;
        }
        let m = map(enc);
        assert!(!m.to_unicode.is_empty() || matches!(enc, UTF8 | SQL_ASCII | LATIN1), "{}", name(enc));
        for (u, c) in &m.from_unicode {
            let u = char::from_u32(*u).unwrap().to_string();
            let b = from_utf8(enc, &u).unwrap_or_else(|e| panic!("{}: {u:?}: {}", name(enc), e.message));
            assert_eq!(b.iter().fold(0u32, |w, b| w << 8 | *b as u32), *c, "{} {u}", name(enc));
        }
    }
    assert_eq!(from_utf8(number("win1252"), "ä€").unwrap(), b"\xe4\x80");
    assert_eq!(to_utf8(GB18030, &from_utf8(GB18030, "a😀ж一\u{fffd}").unwrap()).unwrap(), "a😀ж一\u{fffd}");
    assert_eq!(from_utf8(EUC_JIS_2004, "か\u{309a}か").unwrap(), b"\xa4\xf7\xa4\xab");
}
