//! The date/time half of src/backend/utils/adt/formatting.c (PostgreSQL
//! 19.0): the template parser (parse_format, DCH_FLAG), DCH_from_char,
//! do_to_timestamp, and what is built on it: to_timestamp(text, text),
//! to_date() and parse_datetime() of the SQL/JSON .datetime() methods.
//!
//! Zone offsets are in seconds east of UTC here (PostgreSQL's are west).
//!
//! Portions Copyright (c) 1996-2026, PostgreSQL Global Development Group
//! Portions Copyright (c) 1994, Regents of the University of California

use super::datetime::{decode_timezone_abbrev, ZoneAbbrev};
use crate::datetime::{civil_from_days, days_from_civil, UNIX_TO_PG_DAYS};
use crate::error::{code, PgError, PgResult};

const BAD_FORMAT: &str = "22007"; // ERRCODE_INVALID_DATETIME_FORMAT
const FIELD_OVERFLOW: &str = "22008"; // ERRCODE_DATETIME_FIELD_OVERFLOW
const TZDISP_OVERFLOW: &str = "22009"; // ERRCODE_INVALID_TIME_ZONE_DISPLACEMENT_VALUE

pub const USECS_PER_SEC: i64 = 1_000_000;
pub const USECS_PER_DAY: i64 = 86_400 * USECS_PER_SEC;
/// 1970-01-01 in Julian days
const UNIX_JDATE: i64 = 2_440_588;

/// The components a template has (DCH_DATED, DCH_TIMED, DCH_ZONED)
pub const DCH_DATED: u32 = 1;
pub const DCH_TIMED: u32 = 2;
pub const DCH_ZONED: u32 = 4;

const SUFFIX_FM: u8 = 1;
const SUFFIX_TH: u8 = 2; // TH and th
const SUFFIX_SP: u8 = 4;
const SUFFIX_TM: u8 = 8;

/// DCH_poz: the variants that only differ in letter case are one here,
/// because input ignores case
#[derive(Debug, Clone, Copy, PartialEq)]
enum K {
    /// A.D., B.C.
    AdLong,
    Ad,
    /// A.M., P.M.
    AmLong,
    Am,
    Cc,
    Day,
    Ddd,
    Dd,
    Dy,
    D,
    Ff(u8),
    Fx,
    Hh24,
    Hh12,
    Iddd,
    Id,
    Iw,
    Iyyy,
    Iyy,
    Iy,
    I,
    J,
    Mi,
    Mm,
    Month,
    Mon,
    Ms,
    Of,
    Q,
    Rm,
    Ssss,
    Ss,
    Tzh,
    Tzm,
    Tz,
    Us,
    Ww,
    W,
    YYyy,
    Yyyy,
    Yyy,
    Yy,
    Y,
}

/// FromCharDateMode
#[derive(Debug, Clone, Copy, PartialEq)]
enum Mode {
    None,
    Gregorian,
    IsoWeek,
}
use Mode::{Gregorian as G, IsoWeek as W, None as N};

type KeyWord = (&'static str, K, bool, Mode);

/// DCH_keywords: name, id, is_digit, date_mode. A longer name comes before
/// its prefixes.
#[rustfmt::skip]
static KEYWORDS: &[KeyWord] = &[
    ("A.D.", K::AdLong, false, N), ("A.M.", K::AmLong, false, N), ("AD", K::Ad, false, N), ("AM", K::Am, false, N),
    ("B.C.", K::AdLong, false, N), ("BC", K::Ad, false, N), ("CC", K::Cc, true, N),
    ("DAY", K::Day, false, N), ("DDD", K::Ddd, true, G), ("DD", K::Dd, true, G), ("DY", K::Dy, false, N),
    ("Day", K::Day, false, N), ("Dy", K::Dy, false, N), ("D", K::D, true, G),
    ("FF1", K::Ff(1), true, N), ("FF2", K::Ff(2), true, N), ("FF3", K::Ff(3), true, N),
    ("FF4", K::Ff(4), true, N), ("FF5", K::Ff(5), true, N), ("FF6", K::Ff(6), true, N), ("FX", K::Fx, false, N),
    ("HH24", K::Hh24, true, N), ("HH12", K::Hh12, true, N), ("HH", K::Hh12, true, N),
    ("IDDD", K::Iddd, true, W), ("ID", K::Id, true, W), ("IW", K::Iw, true, W), ("IYYY", K::Iyyy, true, W),
    ("IYY", K::Iyy, true, W), ("IY", K::Iy, true, W), ("I", K::I, true, W), ("J", K::J, true, N),
    ("MI", K::Mi, true, N), ("MM", K::Mm, true, G), ("MONTH", K::Month, false, G), ("MON", K::Mon, false, G),
    ("MS", K::Ms, true, N), ("Month", K::Month, false, G), ("Mon", K::Mon, false, G), ("OF", K::Of, false, N),
    ("P.M.", K::AmLong, false, N), ("PM", K::Am, false, N), ("Q", K::Q, true, N), ("RM", K::Rm, false, G),
    ("SSSSS", K::Ssss, true, N), ("SSSS", K::Ssss, true, N), ("SS", K::Ss, true, N),
    ("TZH", K::Tzh, false, N), ("TZM", K::Tzm, true, N), ("TZ", K::Tz, false, N), ("US", K::Us, true, N),
    ("WW", K::Ww, true, G), ("W", K::W, true, G),
    ("Y,YYY", K::YYyy, true, G), ("YYYY", K::Yyyy, true, G), ("YYY", K::Yyy, true, G), ("YY", K::Yy, true, G), ("Y", K::Y, true, G),
    ("a.d.", K::AdLong, false, N), ("a.m.", K::AmLong, false, N), ("ad", K::Ad, false, N), ("am", K::Am, false, N),
    ("b.c.", K::AdLong, false, N), ("bc", K::Ad, false, N), ("cc", K::Cc, true, N),
    ("day", K::Day, false, N), ("ddd", K::Ddd, true, G), ("dd", K::Dd, true, G), ("dy", K::Dy, false, N), ("d", K::D, true, G),
    ("ff1", K::Ff(1), true, N), ("ff2", K::Ff(2), true, N), ("ff3", K::Ff(3), true, N),
    ("ff4", K::Ff(4), true, N), ("ff5", K::Ff(5), true, N), ("ff6", K::Ff(6), true, N), ("fx", K::Fx, false, N),
    ("hh24", K::Hh24, true, N), ("hh12", K::Hh12, true, N), ("hh", K::Hh12, true, N),
    ("iddd", K::Iddd, true, W), ("id", K::Id, true, W), ("iw", K::Iw, true, W), ("iyyy", K::Iyyy, true, W),
    ("iyy", K::Iyy, true, W), ("iy", K::Iy, true, W), ("i", K::I, true, W), ("j", K::J, true, N),
    ("mi", K::Mi, true, N), ("mm", K::Mm, true, G), ("month", K::Month, false, G), ("mon", K::Mon, false, G),
    ("ms", K::Ms, true, N), ("of", K::Of, false, N),
    ("p.m.", K::AmLong, false, N), ("pm", K::Am, false, N), ("q", K::Q, true, N), ("rm", K::Rm, false, G),
    ("sssss", K::Ssss, true, N), ("ssss", K::Ssss, true, N), ("ss", K::Ss, true, N),
    ("tzh", K::Tzh, false, N), ("tzm", K::Tzm, true, N), ("tz", K::Tz, false, N), ("us", K::Us, true, N),
    ("ww", K::Ww, true, G), ("w", K::W, true, G),
    ("y,yyy", K::YYyy, true, G), ("yyyy", K::Yyyy, true, G), ("yyy", K::Yyy, true, G), ("yy", K::Yy, true, G), ("y", K::Y, true, G),
];

#[derive(Debug, Clone)]
enum Node {
    Action { key: &'static KeyWord, suffix: u8 },
    Char(char),
    Separator(char),
    Space(char),
}

/// A parsed template
#[derive(Debug, Clone)]
pub struct Format(Vec<Node>);

fn is_separator_char(c: char) -> bool {
    c > ' ' && c < '\x7f' && !c.is_ascii_alphanumeric()
}

/// isspace() of the C locale
fn is_space(c: char) -> bool {
    matches!(c, ' ' | '\t' | '\n' | '\r' | '\x0b' | '\x0c')
}

/// parse_format() with DCH_FLAG; `std` is STD_FLAG
pub fn parse_format(fmt: &str, std: bool) -> PgResult<Format> {
    let mut nodes = vec![];
    let mut s = fmt;
    while !s.is_empty() {
        let mut suffix = 0;
        if s.starts_with("FM") || s.starts_with("fm") {
            suffix |= SUFFIX_FM;
            s = &s[2..];
        } else if s.starts_with("TM") || s.starts_with("tm") {
            suffix |= SUFFIX_TM;
            s = &s[2..];
        }
        if let Some(key) = KEYWORDS.iter().find(|k| s.starts_with(k.0)) {
            s = &s[key.0.len()..];
            for (name, bit) in [("TH", SUFFIX_TH), ("th", SUFFIX_TH), ("SP", SUFFIX_SP)] {
                if let Some(rest) = s.strip_prefix(name) {
                    suffix |= bit;
                    s = rest;
                    break;
                }
            }
            nodes.push(Node::Action { key, suffix });
            continue;
        }
        let mut cs = s.chars();
        let Some(c) = cs.next() else { break };
        if c == '"' {
            // a double-quoted literal
            while let Some(c) = cs.next() {
                match c {
                    '"' => break,
                    '\\' => nodes.push(Node::Char(cs.next().unwrap_or('\\'))),
                    c => nodes.push(Node::Char(c)),
                }
            }
        } else if std {
            if !"-./,':; ".contains(c) {
                return Err(PgError::new(BAD_FORMAT, format!("invalid datetime format separator: \"{c}\"")));
            }
            nodes.push(if c == ' ' { Node::Space(c) } else { Node::Separator(c) });
        } else {
            // outside double-quoted strings, backslash is only special
            // when it is immediately followed by a double quote
            let c = if c == '\\' && cs.as_str().starts_with('"') { cs.next().unwrap_or(c) } else { c };
            nodes.push(if is_separator_char(c) {
                Node::Separator(c)
            } else if is_space(c) {
                Node::Space(c)
            } else {
                Node::Char(c)
            });
        }
        s = cs.as_str();
    }
    Ok(Format(nodes))
}

/// datetime_format_has_tz()
pub fn has_zone(fmt: &str) -> bool {
    parse_format(fmt, false).is_ok_and(|f| f.datetime_type() & DCH_ZONED != 0)
}

impl Format {
    /// DCH_datetime_type()
    pub fn datetime_type(&self) -> u32 {
        self.0.iter().fold(0, |f, n| match n {
            Node::Action { key, .. } => {
                f | match key.1 {
                    K::Fx => 0,
                    K::AmLong | K::Am | K::Hh12 | K::Hh24 | K::Mi | K::Ss | K::Ms | K::Us | K::Ff(_) | K::Ssss => DCH_TIMED,
                    K::Tz | K::Of | K::Tzh | K::Tzm => DCH_ZONED,
                    // not in the list of DCH_datetime_type()
                    K::Iw => 0,
                    _ => DCH_DATED,
                }
            }
            _ => f,
        })
    }

    /// is_next_separator()
    fn is_next_separator(&self, i: usize) -> bool {
        if matches!(&self.0[i], Node::Action { suffix, .. } if suffix & SUFFIX_TH != 0) {
            return true;
        }
        match self.0.get(i + 1) {
            None => true,
            Some(Node::Action { key, .. }) => !key.2,
            Some(Node::Char(c) | Node::Separator(c) | Node::Space(c)) => !c.is_ascii_digit(),
        }
    }
}

/// TmFromChar
#[derive(Default)]
struct TmFromChar {
    mode: Option<Mode>,
    hh: i32,
    pm: i32,
    mi: i32,
    ss: i32,
    ssss: i32,
    d: i32,
    dd: i32,
    ddd: i32,
    mm: i32,
    ms: i32,
    year: i32,
    bc: i32,
    ww: i32,
    w: i32,
    cc: i32,
    j: i32,
    us: i32,
    yysz: i32,
    clock_12_hour: bool,
    tzsign: i32,
    tzh: i32,
    tzm: i32,
    ff: i32,
    /// a zone abbreviation, and what it means
    zone: Option<(String, ZoneAbbrev)>,
}

fn bad(m: String) -> PgError {
    PgError::new(BAD_FORMAT, m)
}

const FM_HINT: &str = "If your source string is not fixed-width, try using the \"FM\" modifier.";

/// The source string and the node that reads it
struct Src<'a> {
    s: &'a str,
    pos: usize,
    fmt: &'a Format,
    node: usize,
    key: &'static str,
    suffix: u8,
}

/// strtol(): the value, saturated on overflow, and the bytes used
fn strtol(s: &str) -> (Option<i64>, usize) {
    let b = s.as_bytes();
    let mut i = b.iter().take_while(|c| is_space(**c as char)).count();
    let neg = b.get(i) == Some(&b'-');
    if matches!(b.get(i), Some(b'-' | b'+')) {
        i += 1;
    }
    let start = i;
    let mut v = Some(0i64);
    while let Some(c) = b.get(i).filter(|c| c.is_ascii_digit()) {
        v = v.and_then(|v| v.checked_mul(10)).and_then(|v| v.checked_add((c - b'0') as i64));
        i += 1;
    }
    if i == start { (Some(0), 0) } else { (v.map(|v| if neg { -v } else { v }), i) }
}

impl<'a> Src<'a> {
    fn rest(&self) -> &'a str {
        &self.s[self.pos..]
    }

    fn peek(&self) -> Option<char> {
        self.rest().chars().next()
    }

    fn skip_spaces(&mut self) -> i32 {
        let n = self.rest().chars().take_while(|c| is_space(*c)).count();
        self.pos += n;
        n as i32
    }

    fn bump(&mut self) {
        self.pos += self.peek().map_or(0, |c| c.len_utf8());
    }

    /// The last skipped character
    fn after_minus(&self) -> bool {
        self.s[..self.pos].ends_with('-')
    }

    /// from_char_set_int()
    fn set(&self, dest: &mut i32, v: i32) -> PgResult<()> {
        if *dest != 0 && *dest != v {
            return Err(bad(format!("conflicting values for \"{}\" field in formatting string", self.key))
                .with_detail("This value contradicts a previous setting for the same field type."));
        }
        *dest = v;
        Ok(())
    }

    /// from_char_parse_int_len(): the characters consumed
    fn int_len(&mut self, dest: Option<&mut i32>, len: usize) -> PgResult<i32> {
        let init = self.pos;
        self.skip_spaces();
        // strlcpy() counts bytes; do not cut a character in two
        let rest = self.rest();
        let mut n = len.min(rest.len());
        while !rest.is_char_boundary(n) {
            n -= 1;
        }
        let copy = &rest[..n];
        let result;
        if self.suffix & SUFFIX_FM != 0 || self.fmt.is_next_separator(self.node) {
            // fill mode, or the next node is known to be a non-digit
            // value: as many characters as there are
            let (v, used) = strtol(&self.s[init..]);
            result = v;
            self.pos = init + used;
        } else {
            let remain = rest.len();
            if remain < len {
                return Err(bad(format!("source string too short for \"{}\" formatting field", self.key))
                    .with_detail(format!("Field requires {len} characters, but only {remain} remain."))
                    .with_hint(FM_HINT));
            }
            let (v, used) = strtol(copy);
            if used > 0 && used < len {
                return Err(bad(format!("invalid value \"{copy}\" for \"{}\"", self.key))
                    .with_detail(format!("Field requires {len} characters, but only {used} could be parsed."))
                    .with_hint(FM_HINT));
            }
            result = v;
            self.pos += used;
        }
        if self.pos == init {
            return Err(bad(format!("invalid value \"{copy}\" for \"{}\"", self.key)).with_detail("Value must be an integer."));
        }
        let Some(v) = result.and_then(|v| i32::try_from(v).ok()) else {
            return Err(PgError::new(code::DATETIME_VALUE_OUT_OF_RANGE, format!("value for \"{}\" in source string is out of range", self.key))
                .with_detail(format!("Value must be in the range {} to {}.", i32::MIN, i32::MAX)));
        };
        if let Some(d) = dest {
            self.set(d, v)?;
        }
        Ok((self.pos - init) as i32)
    }

    /// from_char_parse_int()
    fn int(&mut self, dest: &mut i32) -> PgResult<i32> {
        self.int_len(Some(dest), self.key.len())
    }

    /// from_char_seq_search() over English words
    fn seq_search(&mut self, words: &[&str]) -> PgResult<i32> {
        let rest = self.rest().as_bytes();
        for (i, w) in words.iter().enumerate() {
            if rest.len() >= w.len() && rest[..w.len()].eq_ignore_ascii_case(w.as_bytes()) {
                self.pos += w.len();
                return Ok(i as i32);
            }
        }
        let copy = self.rest().split([' ', '\t', '\n', '\r', '\x0b', '\x0c']).next().unwrap_or("");
        Err(bad(format!("invalid value \"{copy}\" for \"{}\"", self.key)).with_detail("The given value did not match any of the allowed values for this field."))
    }

    /// SKIP_THth()
    fn skip_th(&mut self) {
        if self.suffix & SUFFIX_TH != 0 {
            self.bump();
            self.bump();
        }
    }
}

/// adjust_partial_year_to_2020()
fn adjust_partial_year_to_2020(year: i32) -> i32 {
    match year {
        y if y < 70 => y + 2000,
        y if y < 100 => y + 1900,
        y if y < 520 => y + 2000,
        y if y < 1000 => y + 1000,
        y => y,
    }
}

const MONTHS_FULL: [&str; 12] = ["January", "February", "March", "April", "May", "June", "July", "August", "September", "October", "November", "December"];
const MONTHS: [&str; 12] = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];
const DAYS: [&str; 7] = ["Sunday", "Monday", "Tuesday", "Wednesday", "Thursday", "Friday", "Saturday"];
const DAYS_SHORT: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
const RM_MONTHS: [&str; 12] = ["xii", "xi", "x", "ix", "viii", "vii", "vi", "v", "iv", "iii", "ii", "i"];

/// DCH_from_char()
fn from_char(fmt: &Format, input: &str, std: bool) -> PgResult<TmFromChar> {
    let mut out = TmFromChar::default();
    let mut s = Src { s: input, pos: 0, fmt, node: 0, key: "", suffix: 0 };
    let mut fx_mode = std;
    // extra skipped characters (more than given in the format string)
    let mut extra_skip = 0;
    let mut n = 0;
    while n < fmt.0.len() && !s.rest().is_empty() {
        let node = &fmt.0[n];
        // spaces at the beginning of the string and before fields are
        // ignored when not in FX (fixed width) mode
        let action = matches!(node, Node::Action { .. });
        if !fx_mode && !matches!(node, Node::Action { key, .. } if key.1 == K::Fx) && (action || n == 0) {
            extra_skip += s.skip_spaces();
        }
        let (key, suffix) = match node {
            Node::Space(c) | Node::Separator(c) => {
                if std {
                    if s.peek() != Some(*c) {
                        return Err(bad(format!("unmatched format separator \"{c}\"")));
                    }
                    s.bump();
                } else if !fx_mode {
                    // matches one space or separator, or nothing
                    extra_skip -= 1;
                    if s.peek().is_some_and(|c| is_space(c) || is_separator_char(c)) {
                        s.bump();
                        extra_skip += 1;
                    }
                } else {
                    s.bump();
                }
                n += 1;
                continue;
            }
            Node::Char(c) => {
                if !fx_mode {
                    if extra_skip > 0 {
                        extra_skip -= 1;
                    } else {
                        s.bump();
                    }
                } else {
                    if std && s.peek() != Some(*c) {
                        return Err(bad(format!("unmatched format character \"{c}\"")));
                    }
                    s.bump();
                }
                n += 1;
                continue;
            }
            Node::Action { key, suffix } => (*key, *suffix),
        };
        (s.node, s.key, s.suffix) = (n, key.0, suffix);
        // from_char_set_mode()
        if key.3 != N {
            if out.mode.is_some_and(|m| m != key.3) {
                return Err(bad("invalid combination of date conventions".into())
                    .with_hint("Do not mix Gregorian and ISO week date conventions in a formatting template."));
            }
            out.mode = Some(key.3);
        }
        let mut th = true;
        match key.1 {
            K::Fx => fx_mode = true,
            K::AmLong | K::Am => {
                let v = s.seq_search(if key.1 == K::Am { &["am", "pm"] } else { &["a.m.", "p.m."] })?;
                s.set(&mut out.pm, v % 2)?;
                out.clock_12_hour = true;
                th = false;
            }
            K::Hh12 | K::Hh24 => {
                s.int_len(Some(&mut out.hh), 2)?;
                out.clock_12_hour |= key.1 == K::Hh12;
            }
            K::Mi => _ = s.int(&mut out.mi)?,
            K::Ss => _ = s.int(&mut out.ss)?,
            K::Ms => {
                // 25 is 0.25 and 250 is 0.25 too; 025 is 0.025
                let len = s.int_len(Some(&mut out.ms), 3)?;
                out.ms = out.ms.wrapping_mul(match len {
                    1 => 100,
                    2 => 10,
                    _ => 1,
                });
            }
            K::Us | K::Ff(_) => {
                let want = if let K::Ff(n) = key.1 { n as usize } else { 6 };
                if key.1 != K::Us {
                    out.ff = want as i32;
                }
                let len = s.int_len(Some(&mut out.us), want)?;
                out.us = out.us.wrapping_mul(match len {
                    1 => 100_000,
                    2 => 10_000,
                    3 => 1000,
                    4 => 100,
                    5 => 10,
                    _ => 1,
                });
            }
            K::Ssss => _ = s.int(&mut out.ssss)?,
            K::Tz | K::Of | K::Tzh => {
                th = false;
                let mut done = false;
                if key.1 == K::Tz {
                    // DecodeTimezoneAbbrevPrefix(): the longest known one
                    let alpha = s.rest().bytes().take(10).take_while(|c| c.is_ascii_alphabetic()).count();
                    let known = (1..=alpha).rev().find_map(|l| {
                        let word = s.rest()[..l].to_ascii_lowercase();
                        decode_timezone_abbrev(&word).ok().flatten().map(|z| (l, word, z))
                    });
                    if let Some((len, word, zone)) = known {
                        out.zone = Some((word, zone));
                        out.tzsign = 0; // drop any earlier TZH/TZM info
                        s.pos += len;
                        done = true;
                    } else if alpha > 0 {
                        return Err(bad(format!("invalid value \"{}\" for \"{}\"", s.rest(), s.key)).with_detail("Time zone abbreviation is not recognized."));
                    }
                    // otherwise like OF
                }
                if !done {
                    // the minus sign can have been taken as a separator
                    out.tzsign = match s.peek() {
                        Some(c @ ('+' | '-' | ' ')) => {
                            s.bump();
                            if c == '-' { -1 } else { 1 }
                        }
                        _ if extra_skip > 0 && s.after_minus() => -1,
                        _ => 1,
                    };
                    s.int_len(Some(&mut out.tzh), 2)?;
                    if key.1 != K::Tzh && s.peek() == Some(':') {
                        s.bump();
                        s.int_len(Some(&mut out.tzm), 2)?;
                    }
                }
            }
            K::Tzm => {
                if out.tzsign == 0 {
                    out.tzsign = 1;
                }
                s.int_len(Some(&mut out.tzm), 2)?;
                th = false;
            }
            K::AdLong | K::Ad => {
                let v = s.seq_search(if key.1 == K::Ad { &["ad", "bc"] } else { &["a.d.", "b.c."] })?;
                s.set(&mut out.bc, v % 2)?;
                th = false;
            }
            K::Month | K::Mon => {
                let v = s.seq_search(if key.1 == K::Month { &MONTHS_FULL } else { &MONTHS })?;
                s.set(&mut out.mm, v + 1)?;
                th = false;
            }
            K::Mm => _ = s.int(&mut out.mm)?,
            K::Day | K::Dy => {
                let v = s.seq_search(if key.1 == K::Day { &DAYS } else { &DAYS_SHORT })?;
                s.set(&mut out.d, v)?;
                out.d += 1;
                th = false;
            }
            K::Ddd => _ = s.int(&mut out.ddd)?,
            K::Iddd => _ = s.int_len(Some(&mut out.ddd), 3)?,
            K::Dd => _ = s.int(&mut out.dd)?,
            K::D => _ = s.int(&mut out.d)?,
            K::Id => {
                s.int_len(Some(&mut out.d), 1)?;
                // the Gregorian numbering, where Sunday = 1
                out.d = out.d.wrapping_add(1);
                if out.d > 7 {
                    out.d = 1;
                }
            }
            K::Ww | K::Iw => _ = s.int(&mut out.ww)?,
            // parsed, but it says nothing about the date
            K::Q => _ = s.int_len(None, 1)?,
            K::Cc => _ = s.int(&mut out.cc)?,
            K::YYyy => {
                // sscanf("%d,%03d%n")
                let (millennia, used) = strtol(s.rest());
                let tail = &s.rest()[used..];
                let parsed = tail.strip_prefix(',').filter(|_| used > 0).and_then(|t| {
                    let sp = t.len() - t.trim_start_matches(is_space).len();
                    let mut end = (sp + 3).min(t.len());
                    while !t.is_char_boundary(end) {
                        end -= 1;
                    }
                    let (y, l) = strtol(&t[..end]);
                    (l > 0).then_some((y.unwrap_or(0), used + 1 + l))
                });
                let Some((years, len)) = parsed else {
                    return Err(bad(format!("invalid value \"{}\" for \"Y,YYY\"", s.rest())));
                };
                let years = millennia.and_then(|m| i32::try_from(m).ok()).and_then(|m| m.checked_mul(1000)).and_then(|m| m.checked_add(years as i32));
                let Some(years) = years else {
                    return Err(PgError::new(FIELD_OVERFLOW, "value for \"Y,YYY\" in source string is out of range"));
                };
                s.set(&mut out.year, years)?;
                out.yysz = 4;
                s.pos += len;
            }
            K::Yyyy | K::Iyyy => {
                s.int(&mut out.year)?;
                out.yysz = 4;
            }
            K::Yyy | K::Iyy | K::Yy | K::Iy | K::Y | K::I => {
                if s.int(&mut out.year)? < 4 {
                    out.year = adjust_partial_year_to_2020(out.year);
                }
                out.yysz = match key.1 {
                    K::Yyy | K::Iyy => 3,
                    K::Yy | K::Iy => 2,
                    _ => 1,
                };
            }
            K::Rm => {
                let v = s.seq_search(&RM_MONTHS)?;
                s.set(&mut out.mm, 12 - v)?;
                th = false;
            }
            K::W => _ = s.int(&mut out.w)?,
            K::J => _ = s.int(&mut out.j)?,
        }
        if th && key.1 != K::Fx {
            s.skip_th();
        }
        // all spaces after fields
        if !fx_mode {
            extra_skip = s.skip_spaces();
        }
        n += 1;
    }
    if std {
        if n < fmt.0.len() {
            return Err(bad("input string is too short for datetime format".into()));
        }
        s.skip_spaces();
        if !s.rest().is_empty() {
            return Err(bad("trailing characters remain in input string after datetime format".into()));
        }
    }
    Ok(out)
}

/// The result of do_to_timestamp(): struct pg_tm, fsec, the zone's offset
/// (seconds east) and the fractional precision
#[derive(Debug, Clone, Copy, Default)]
pub struct Parsed {
    year: i64,
    mon: i32,
    mday: i32,
    hour: i32,
    min: i32,
    sec: i32,
    fsec: i32,
    pub zone: Option<i32>,
    pub fprec: i32,
}

pub fn date2j(y: i64, m: i32, d: i32) -> i64 {
    days_from_civil(y, m as u32, 1) + d as i64 - 1 + UNIX_JDATE
}

pub fn j2date(jd: i64) -> (i32, i32, i32) {
    let (y, m, d) = civil_from_days(jd - UNIX_JDATE);
    (y as i32, m as i32, d as i32)
}

/// isoweek2j()
fn isoweek2j(year: i64, week: i64) -> i64 {
    let day4 = date2j(year, 1, 4);
    let day0 = (day4 - 1 + 1).rem_euclid(7); // j2day()
    (week - 1) * 7 + (day4 - day0)
}

fn is_leap(y: i64) -> bool {
    y % 4 == 0 && (y % 100 != 0 || y % 400 == 0)
}

const DAY_TAB: [i32; 12] = [31, 28, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31];

pub fn month_days(y: i64, m: i32) -> i32 {
    if m == 2 && is_leap(y) { 29 } else { DAY_TAB[m as usize - 1] }
}

/// do_to_timestamp()
pub fn do_to_timestamp(input: &str, fmt: &Format, std: bool) -> PgResult<Parsed> {
    let mut f = from_char(fmt, input, std)?;
    // DateTimeParseError(DTERR_FIELD_OVERFLOW)
    let overflow = || PgError::new(FIELD_OVERFLOW, format!("date/time field value out of range: \"{input}\""));
    // ZERO_tm()
    let mut tm = Parsed { mon: 1, mday: 1, fprec: f.ff, ..Default::default() };
    let (mut has_year, mut has_mon, mut has_day) = (false, false, false);
    let set_julian = |tm: &mut Parsed, j: i64| {
        let (y, m, d) = civil_from_days(j - UNIX_JDATE);
        (tm.year, tm.mon, tm.mday) = (y, m as i32, d as i32);
    };
    if f.ssss != 0 {
        (tm.hour, tm.min, tm.sec) = (f.ssss / 3600, f.ssss % 3600 / 60, f.ssss % 60);
    }
    if f.ss != 0 {
        tm.sec = f.ss;
    }
    if f.mi != 0 {
        tm.min = f.mi;
    }
    if f.hh != 0 {
        tm.hour = f.hh;
    }
    if f.clock_12_hour {
        if tm.hour < 1 || tm.hour > 12 {
            return Err(bad(format!("hour \"{}\" is invalid for the 12-hour clock", tm.hour)).with_hint("Use the 24-hour clock, or give an hour between 1 and 12."));
        }
        if f.pm != 0 && tm.hour < 12 {
            tm.hour += 12;
        } else if f.pm == 0 && tm.hour == 12 {
            tm.hour = 0;
        }
    }
    let narrow = |v: i64| i32::try_from(v).map(i64::from).map_err(|_| overflow());
    if f.year != 0 {
        if f.cc != 0 && f.yysz <= 2 {
            // YY is the 2 low-order digits of the year in the given
            // century. The 21st century AD runs from 2001 to 2100; the 6th
            // century BC from 600BC to 501BC.
            let cc = if f.bc != 0 { -(f.cc as i64) } else { f.cc as i64 };
            let y = (f.year % 100) as i64;
            tm.year = narrow(match (y != 0, cc >= 0) {
                (true, true) => y + narrow((cc - 1) * 100)?,
                (true, false) => narrow((cc + 1) * 100)? - y + 1,
                (false, up) => cc * 100 + if up { 0 } else { 1 },
            })?;
        } else {
            tm.year = f.year as i64;
            if f.bc != 0 {
                tm.year = -tm.year;
            }
            // our representation of BC years
            if tm.year < 0 {
                tm.year += 1;
            }
        }
        has_year = true;
    } else if f.cc != 0 {
        // the first year of the century: 2001, and 599 is 600 BC
        let cc = if f.bc != 0 { -(f.cc as i64) } else { f.cc as i64 };
        tm.year = narrow(narrow(if cc >= 0 { cc - 1 } else { cc } * 100)? + 1)?;
        has_year = true;
    }
    if f.j != 0 {
        set_julian(&mut tm, f.j as i64);
        (has_year, has_mon, has_day) = (true, true, true);
    }
    if f.ww != 0 {
        if f.mode == Some(W) {
            // without a day, the beginning of the ISO week (Monday)
            let monday = isoweek2j(tm.year, f.ww as i64);
            let day = match f.d {
                0 => 0,
                d if d > 1 => d as i64 - 2,
                _ => 6,
            };
            set_julian(&mut tm, monday + day);
            (has_year, has_mon, has_day) = (true, true, true);
        } else {
            f.ddd = narrow((f.ww as i64 - 1) * 7 + 1)? as i32;
        }
    }
    if f.w != 0 {
        f.dd = narrow((f.w as i64 - 1) * 7 + 1)? as i32;
    }
    if f.dd != 0 {
        tm.mday = f.dd;
        has_day = true;
    }
    if f.mm != 0 {
        tm.mon = f.mm;
        has_mon = true;
    }
    if f.ddd != 0 && (tm.mon <= 1 || tm.mday <= 1) {
        // the month and day from the day of the year
        if tm.year == 0 && f.bc == 0 {
            return Err(bad("cannot calculate day of year without year information".into()));
        }
        if f.mode == Some(W) {
            let j0 = isoweek2j(tm.year, 1) - 1; // zeroth day of the ISO year
            set_julian(&mut tm, j0 + f.ddd as i64);
            (has_year, has_mon, has_day) = (true, true, true);
        } else {
            let (mut mon, mut before) = (1, 0);
            while mon <= 12 && f.ddd > before + month_days(tm.year, mon) {
                before += month_days(tm.year, mon);
                mon += 1;
            }
            if tm.mon <= 1 {
                tm.mon = mon;
            }
            if tm.mday <= 1 {
                tm.mday = f.ddd - before;
            }
            (has_mon, has_day) = (true, true);
        }
    }
    let mut fsec = 0;
    if f.ms != 0 {
        fsec = narrow(f.ms as i64 * 1000)?;
    }
    fsec += f.us as i64;
    // ValidateDate()
    if (has_mon && !(1..=12).contains(&tm.mon)) || (has_day && !(1..=31).contains(&tm.mday)) || (has_year && has_mon && has_day && tm.mday > month_days(tm.year, tm.mon)) {
        return Err(overflow());
    }
    if !(0..24).contains(&tm.hour) || !(0..60).contains(&tm.min) || !(0..60).contains(&tm.sec) || !(0..USECS_PER_SEC).contains(&fsec) {
        return Err(overflow());
    }
    tm.fsec = fsec as i32;
    if f.tzsign != 0 {
        if !(0..=15).contains(&f.tzh) || !(0..60).contains(&f.tzm) {
            return Err(PgError::new(TZDISP_OVERFLOW, format!("time zone displacement out of range: \"{input}\"")));
        }
        tm.zone = Some((f.tzh * 60 + f.tzm) * 60 * f.tzsign);
    } else {
        // a dynamic abbreviation is resolved by the time
        tm.zone = f.zone.map(|(word, z)| match z {
            ZoneAbbrev::Fixed(o, _) => o,
            ZoneAbbrev::Dynamic(z) => {
                let days = date2j(tm.year, tm.mon, tm.mday) - UNIX_JDATE;
                let local = days * 86_400 + tm.time().div_euclid(USECS_PER_SEC);
                let off = z.local_offset(local);
                z.interpret_abbrev(&word, local - off as i64).unwrap_or(off)
            }
        });
    }
    Ok(tm)
}

impl Parsed {
    /// Days since 2000-01-01; None when the date is out of range
    pub fn date(&self) -> Option<i32> {
        let d = date2j(self.year, self.mon, self.mday) - UNIX_JDATE - UNIX_TO_PG_DAYS;
        // IS_VALID_DATE(): from 4714-11-24 BC up to 5874898-01-01
        (-2_451_545..2_145_031_949).contains(&d).then_some(d as i32)
    }

    pub fn time(&self) -> i64 {
        (self.hour as i64 * 3600 + self.min as i64 * 60 + self.sec as i64) * USECS_PER_SEC + self.fsec as i64
    }

    /// tm2timestamp() without a zone
    pub fn timestamp(&self) -> Option<i64> {
        let d = date2j(self.year, self.mon, self.mday) - UNIX_JDATE - UNIX_TO_PG_DAYS;
        d.checked_mul(USECS_PER_DAY)?.checked_add(self.time()).filter(|t| crate::datetime::ts_in_range(*t))
    }
}

/// to_timestamp(text, text)
pub fn to_timestamp(input: &str, fmt: &str) -> PgResult<i64> {
    let tm = do_to_timestamp(input, &parse_format(fmt, false)?, false)?;
    let range = || PgError::new(code::DATETIME_VALUE_OUT_OF_RANGE, "timestamp out of range");
    let local = tm.timestamp().ok_or_else(range)?;
    let t = match tm.zone {
        Some(z) => local.checked_sub(z as i64 * USECS_PER_SEC).ok_or_else(range)?,
        None => crate::datetime::local_to_tz(local, &crate::datetime::session_tz()),
    };
    if !crate::datetime::ts_in_range(t) {
        return Err(range());
    }
    Ok(crate::types::round_prec(t, (tm.fprec != 0).then_some(tm.fprec as u32)))
}

/// to_date()
pub fn to_date(input: &str, fmt: &str) -> PgResult<i32> {
    let tm = do_to_timestamp(input, &parse_format(fmt, false)?, false)?;
    tm.date().ok_or_else(|| PgError::new(code::DATETIME_VALUE_OUT_OF_RANGE, format!("date out of range: \"{input}\"")))
}

/// The types that parse_datetime() can give
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum DateTimeType {
    Date,
    Time,
    TimeTz,
    Timestamp,
    TimestampTz,
}

/// A value of one of them: days or microseconds, and the offset (seconds
/// east) that belongs to a timetz or that a timestamptz is shown in
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DateTime {
    pub ty: DateTimeType,
    pub value: i64,
    pub tz: i32,
}

/// parse_datetime()
pub fn parse_datetime(input: &str, fmt: &Format, strict: bool) -> PgResult<DateTime> {
    use DateTimeType as T;
    let tm = do_to_timestamp(input, fmt, strict)?;
    let flags = fmt.datetime_type();
    let has = |f: u32| flags & f != 0;
    let range = |t: &str| PgError::new(code::DATETIME_VALUE_OUT_OF_RANGE, format!("{t} out of range"));
    let round = |t: i64| crate::types::round_prec(t, (tm.fprec != 0).then_some(tm.fprec as u32));
    let zone = |t: &str| tm.zone.ok_or_else(|| bad(format!("missing time zone in input string for type {t}")));
    Ok(match (has(DCH_DATED), has(DCH_TIMED), has(DCH_ZONED)) {
        (true, true, true) => {
            let tz = zone("timestamptz")?;
            let t = tm.timestamp().and_then(|t| t.checked_sub(tz as i64 * USECS_PER_SEC)).filter(|t| crate::datetime::ts_in_range(*t));
            DateTime { ty: T::TimestampTz, value: round(t.ok_or_else(|| range("timestamptz"))?), tz }
        }
        (true, true, false) => DateTime { ty: T::Timestamp, value: round(tm.timestamp().ok_or_else(|| range("timestamp"))?), tz: 0 },
        (true, false, true) => return Err(bad("datetime format is zoned but not timed".into())),
        (true, false, false) => {
            let d = tm.date().ok_or_else(|| PgError::new(code::DATETIME_VALUE_OUT_OF_RANGE, format!("date out of range: \"{input}\"")))?;
            DateTime { ty: T::Date, value: d as i64, tz: 0 }
        }
        (false, true, true) => DateTime { ty: T::TimeTz, value: round(tm.time()), tz: zone("timetz")? },
        (false, true, false) => DateTime { ty: T::Time, value: round(tm.time()), tz: 0 },
        (false, false, _) => return Err(bad("datetime format is not dated and not timed".into())),
    })
}
