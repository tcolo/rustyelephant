//! Date/time types, following src/backend/utils/adt/{date,timestamp,datetime}.c
//! and src/timezone.
//!
//! Representations match PostgreSQL:
//!   date        i32 days since 2000-01-01
//!   time        i64 microseconds since midnight
//!   timestamp   i64 microseconds since 2000-01-01 00:00 (local, no zone)
//!   timestamptz i64 microseconds since 2000-01-01 00:00 UTC
//!   interval    (months i32, days i32, microseconds i64)
//! ±infinity are i64/i32 MIN/MAX (DT_NOBEGIN / DT_NOEND).
//!
//! Time zones come from the system tz database (/usr/share/zoneinfo), like
//! PostgreSQL built --with-system-tzdata, including the POSIX rule in the
//! TZif footer for times past the last listed transition.
//!
//! Portions Copyright (c) 1996-2026, PostgreSQL Global Development Group
//! Portions Copyright (c) 1994, Regents of the University of California

use crate::adt::datetime::{
    DateOrder, DateStyle, Decoded, DtErr, IntervalStyle, PgTm, Special, decode_datetime, decode_interval, decode_iso8601_interval, encode_date_only, encode_datetime, encode_interval, encode_time_only,
    parse_datetime, parse_error,
};
use crate::error::{PgError, PgResult, code};
use std::cell::RefCell;
use std::cmp::Ordering;
use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};

pub const USECS_PER_SEC: i64 = 1_000_000;
pub const USECS_PER_MINUTE: i64 = 60 * USECS_PER_SEC;
pub const USECS_PER_HOUR: i64 = 60 * USECS_PER_MINUTE;
pub const USECS_PER_DAY: i64 = 24 * USECS_PER_HOUR;
/// days from 1970-01-01 to 2000-01-01
pub const UNIX_TO_PG_DAYS: i64 = 10957;
pub const UNIX_TO_PG_USECS: i64 = UNIX_TO_PG_DAYS * USECS_PER_DAY;
pub const TS_NOBEGIN: i64 = i64::MIN;
pub const TS_NOEND: i64 = i64::MAX;
pub const DATE_NOBEGIN: i32 = i32::MIN;
pub const DATE_NOEND: i32 = i32::MAX;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Interval {
    pub months: i32,
    pub days: i32,
    pub micros: i64,
}

impl Interval {
    pub const NOEND: Interval = Interval { months: i32::MAX, days: i32::MAX, micros: i64::MAX };
    pub const NOBEGIN: Interval = Interval { months: i32::MIN, days: i32::MIN, micros: i64::MIN };

    /// The days and the time get the same sign
    fn level_days(&mut self) {
        if self.days > 0 && self.micros < 0 {
            self.micros += USECS_PER_DAY;
            self.days -= 1;
        } else if self.days < 0 && self.micros > 0 {
            self.micros -= USECS_PER_DAY;
            self.days += 1;
        }
    }

    pub fn is_finite(&self) -> bool {
        *self != Self::NOEND && *self != Self::NOBEGIN
    }

    /// interval_cmp_value(): months count as 30 days, days as 24 hours
    pub fn span(&self) -> i128 {
        self.months as i128 * 30 * USECS_PER_DAY as i128 + self.days as i128 * USECS_PER_DAY as i128 + self.micros as i128
    }
    pub fn cmp_span(&self, o: &Interval) -> Ordering {
        self.span().cmp(&o.span())
    }
}

fn out_of_range(what: &str) -> PgError {
    PgError::new("22008", format!("{what} out of range"))
}

// ----------------------------------------------------------------------
// Calendar (proleptic Gregorian; year 0 = 1 BC)
// ----------------------------------------------------------------------

/// days since 1970-01-01 (H. Hinnant's days_from_civil)
pub fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (m as i64 + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe - 719468
}

pub fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719468;
    let era = z.div_euclid(146097);
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

pub fn is_leap(y: i64) -> bool {
    (y % 4 == 0 && y % 100 != 0) || y % 400 == 0
}

pub fn days_in_month(y: i64, m: u32) -> u32 {
    match m {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        _ => {
            if is_leap(y) {
                29
            } else {
                28
            }
        }
    }
}

/// Broken-down time (struct pg_tm), year in astronomical numbering.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Tm {
    pub year: i64,
    pub mon: u32,
    pub mday: u32,
    pub hour: u32,
    pub min: u32,
    pub sec: u32,
    pub usec: u32,
}

impl Tm {
    pub fn from_pg_usecs(t: i64) -> Tm {
        let days = t.div_euclid(USECS_PER_DAY);
        let rem = t.rem_euclid(USECS_PER_DAY);
        let (year, mon, mday) = civil_from_days(days + UNIX_TO_PG_DAYS);
        Tm {
            year,
            mon,
            mday,
            hour: (rem / USECS_PER_HOUR) as u32,
            min: (rem % USECS_PER_HOUR / USECS_PER_MINUTE) as u32,
            sec: (rem % USECS_PER_MINUTE / USECS_PER_SEC) as u32,
            usec: (rem % USECS_PER_SEC) as u32,
        }
    }

    pub fn to_pg_usecs(&self) -> Option<i64> {
        let days = days_from_civil(self.year, self.mon, self.mday) - UNIX_TO_PG_DAYS;
        let t = days.checked_mul(USECS_PER_DAY)?;
        t.checked_add(self.hour as i64 * USECS_PER_HOUR + self.min as i64 * USECS_PER_MINUTE + self.sec as i64 * USECS_PER_SEC + self.usec as i64)
    }

    pub fn pg_days(&self) -> i64 {
        days_from_civil(self.year, self.mon, self.mday) - UNIX_TO_PG_DAYS
    }
}

/// Valid range of timestamps: 4714-11-24 BC .. 294276 AD (approximately).
pub fn ts_in_range(t: i64) -> bool {
    const MIN: i64 = -211813488000000000; // 4714-11-24 00:00:00 BC
    const MAX: i64 = 9223371331200000000; // 294277-01-01 00:00:00
    (MIN..MAX).contains(&t)
}

// ----------------------------------------------------------------------
// Time zones
// ----------------------------------------------------------------------

#[derive(Debug, Clone)]
struct PosixRule {
    std_off: i32,
    std_abbr: String,
    dst: Option<(i32, String, RuleDate, i32, RuleDate, i32)>,
}

#[derive(Debug, Clone, Copy)]
enum RuleDate {
    /// Mm.w.d
    M(u32, u32, u32),
    /// Jn (1..365, Feb 29 never counted)
    J(u32),
    /// n (0..365)
    N(u32),
}

#[derive(Debug)]
pub struct ZoneData {
    trans: Vec<i64>,
    idx: Vec<u8>,
    types: Vec<(i32, bool, String)>,
    rule: Option<PosixRule>,
}

#[derive(Debug, Clone)]
pub enum Tz {
    /// seconds east of UTC
    Fixed(i32, String),
    Zone(String, Arc<ZoneData>),
}

impl Tz {
    pub fn utc() -> Tz {
        Tz::Fixed(0, "UTC".into())
    }

    pub fn name(&self) -> &str {
        match self {
            Tz::Fixed(_, n) | Tz::Zone(n, _) => n,
        }
    }

    /// (offset east of UTC in seconds, abbreviation) at a UTC instant (unix seconds)
    pub fn offset_at(&self, unix: i64) -> (i32, String) {
        match self {
            Tz::Fixed(o, n) => (*o, n.clone()),
            Tz::Zone(_, z) => z.offset_at(unix),
        }
    }

    /// Offset for a local wall-clock time (unix-style seconds of local time).
    /// Ambiguous times take the offset in effect after the transition and
    /// nonexistent ones the offset before it, as PostgreSQL does.
    pub fn local_offset(&self, local: i64) -> i32 {
        match self {
            Tz::Fixed(o, _) => *o,
            Tz::Zone(_, z) => {
                let mut cands: Vec<i32> = z.types.iter().map(|t| t.0).collect();
                if let Some(r) = &z.rule {
                    cands.push(r.std_off);
                    if let Some(d) = &r.dst {
                        cands.push(d.0);
                    }
                }
                cands.sort();
                cands.dedup();
                let mut valid: Vec<(i64, i32)> = cands.iter().filter(|&&o| z.offset_at(local - o as i64).0 == o).map(|&o| (local - o as i64, o)).collect();
                if valid.is_empty() {
                    // in a gap: use the offset before the transition
                    return z.offset_at(local - 86400).0;
                }
                valid.sort();
                valid.last().unwrap().1
            }
        }
    }
}

impl Tz {
    /// pg_get_timezone_offset(): the offset (seconds east) of a zone that
    /// has only one
    pub fn fixed_offset(&self) -> Option<i32> {
        match self {
            Tz::Fixed(o, _) => Some(*o),
            Tz::Zone(_, z) => {
                let mut all = z.types.iter().map(|t| t.0).chain(z.rule.iter().flat_map(|r| [Some(r.std_off), r.dst.as_ref().map(|d| d.0)].into_iter().flatten()));
                let first = all.next()?;
                all.all(|o| o == first).then_some(first)
            }
        }
    }

    /// TimeZoneAbbrevIsKnown(): does the zone use the abbreviation (in
    /// lower case), and always with the same offset? The offset is in
    /// seconds east.
    pub fn abbrev_is_known(&self, abbrev: &str) -> Option<(bool, i32, bool)> {
        let Tz::Zone(_, z) = self else { return None };
        let mut found: Option<(bool, i32, bool)> = None;
        let rule = z.rule.iter().filter(|_| z.types.is_empty()).flat_map(|r| {
            let dst = r.dst.as_ref().map(|d| (d.0, true, &d.1));
            [Some((r.std_off, false, &r.std_abbr)), dst].into_iter().flatten()
        });
        for (off, dst, name) in z.types.iter().map(|t| (t.0, t.1, &t.2)).chain(rule) {
            if !name.eq_ignore_ascii_case(abbrev) {
                continue;
            }
            match &mut found {
                None => found = Some((true, off, dst)),
                Some(f) if f.1 != off || f.2 != dst => f.0 = false,
                _ => {}
            }
        }
        found
    }

    /// The offset (seconds east), the abbreviation and whether that is
    /// daylight-saving time, at a time of day of PostgreSQL's
    pub fn now(&self, us: i64) -> (i32, String, bool) {
        let unix = us.div_euclid(USECS_PER_SEC) + UNIX_TO_PG_DAYS * 86400;
        let (off, name) = self.offset_at(unix);
        let dst = match self {
            Tz::Fixed(..) => false,
            Tz::Zone(_, z) => match &z.rule {
                Some(r) => r.dst.as_ref().is_some_and(|d| (d.0, &d.1) == (off, &name)),
                None => z.types.iter().rev().find(|t| t.0 == off && t.2 == name).is_some_and(|t| t.1),
            },
        };
        (off, name, dst)
    }

    /// The abbreviations that a zone uses, and what they mean now
    pub fn abbrevs(&self) -> Vec<(String, i32, bool)> {
        let Tz::Zone(_, z) = self else { return vec![] };
        let now = ctx().txn_start.div_euclid(USECS_PER_SEC) + UNIX_TO_PG_DAYS * 86400;
        let mut out: Vec<(String, i32, bool)> = Vec::new();
        for (_, _, name) in &z.types {
            if !name.is_empty()
                && name.bytes().all(|b| b.is_ascii_uppercase())
                && !out.iter().any(|o| o.0 == *name)
                && let Some(off) = self.interpret_abbrev(name, now)
            {
                let dst = z.types.iter().rev().find(|t| t.0 == off && t.2 == *name).is_some_and(|t| t.1);
                out.push((name.clone(), off, dst));
            }
        }
        out
    }

    /// pg_interpret_timezone_abbrev(): what the abbreviation meant last
    /// before a time (in seconds since 1970), or first after it
    pub fn interpret_abbrev(&self, abbrev: &str, t: i64) -> Option<i32> {
        let Tz::Zone(_, z) = self else { return None };
        let is = |name: &str| name.eq_ignore_ascii_case(abbrev);
        let n = z.trans.partition_point(|&x| x <= t);
        if n == z.trans.len()
            && let Some(r) = &z.rule
        {
            if is(&r.std_abbr) {
                return Some(r.std_off);
            }
            if let Some(d) = r.dst.as_ref().filter(|d| is(&d.1)) {
                return Some(d.0);
            }
        }
        let of = |i: &u8| z.types.get(*i as usize).filter(|t| is(&t.2)).map(|t| t.0);
        if let Some(o) = z.idx[..n].iter().rev().find_map(of) {
            return Some(o);
        }
        if let Some(first) = z.trans.first() {
            let (o, name) = z.offset_at(first - 1);
            if is(&name) {
                return Some(o);
            }
        }
        z.idx[n..].iter().find_map(of)
    }
}

impl ZoneData {
    fn offset_at(&self, t: i64) -> (i32, String) {
        let n = self.trans.partition_point(|&x| x <= t);
        if self.trans.is_empty() {
            if let Some(r) = &self.rule {
                return r.offset_at(t);
            }
        }
        if n == 0 {
            // before the first transition: first standard type
            let ty = self.types.iter().find(|t| !t.1).or(self.types.first());
            return ty.map(|t| (t.0, t.2.clone())).unwrap_or((0, "UTC".into()));
        }
        if n == self.trans.len() {
            if let Some(r) = &self.rule {
                return r.offset_at(t);
            }
        }
        let ty = &self.types[self.idx[n - 1] as usize];
        (ty.0, ty.2.clone())
    }
}

impl PosixRule {
    fn offset_at(&self, t: i64) -> (i32, String) {
        let Some((dst_off, dst_abbr, start, start_time, end, end_time)) = &self.dst else {
            return (self.std_off, self.std_abbr.clone());
        };
        let year = civil_from_days((t + self.std_off as i64).div_euclid(86400)).0;
        // transition instants in UTC: start is given in standard (local) time, end in DST time
        let start_utc = rule_day(*start, year) * 86400 + *start_time as i64 - self.std_off as i64;
        let end_utc = rule_day(*end, year) * 86400 + *end_time as i64 - *dst_off as i64;
        let in_dst = if start_utc < end_utc { t >= start_utc && t < end_utc } else { t >= start_utc || t < end_utc };
        if in_dst { (*dst_off, dst_abbr.clone()) } else { (self.std_off, self.std_abbr.clone()) }
    }
}

/// unix day number of a POSIX rule date in `year`
fn rule_day(d: RuleDate, year: i64) -> i64 {
    match d {
        RuleDate::M(m, w, wd) => {
            let first = days_from_civil(year, m, 1);
            let first_wd = (first + 4).rem_euclid(7) as u32; // 1970-01-01 was a Thursday
            let mut day = 1 + (wd + 7 - first_wd) % 7 + (w - 1) * 7;
            let dim = days_in_month(year, m);
            while day > dim {
                day -= 7;
            }
            days_from_civil(year, m, 1) + day as i64 - 1
        }
        RuleDate::J(n) => {
            let mut doy = n as i64 - 1;
            if is_leap(year) && n >= 60 {
                doy += 1;
            }
            days_from_civil(year, 1, 1) + doy
        }
        RuleDate::N(n) => days_from_civil(year, 1, 1) + n as i64,
    }
}

fn parse_posix(s: &str) -> Option<PosixRule> {
    let b = s.as_bytes();
    let mut i = 0;
    let name = |i: &mut usize| -> Option<String> {
        if b.get(*i) == Some(&b'<') {
            let start = *i + 1;
            while *i < b.len() && b[*i] != b'>' {
                *i += 1;
            }
            let n = s.get(start..*i)?.to_string();
            *i += 1;
            Some(n)
        } else {
            let start = *i;
            // getzname()
            while *i < b.len() && !b[*i].is_ascii_digit() && !matches!(b[*i], b',' | b'-' | b'+') {
                *i += 1;
            }
            // (tzparse() takes short names, and an offset without a name)
            if *i == start && (start > 0 || b.is_empty()) {
                return None;
            }
            Some(s[start..*i].to_string())
        }
    };
    // [+-]hh[:mm[:ss]] -> seconds
    let num = |i: &mut usize| -> Option<i32> {
        let mut sign = 1;
        if b.get(*i) == Some(&b'-') {
            sign = -1;
            *i += 1;
        } else if b.get(*i) == Some(&b'+') {
            *i += 1;
        }
        let mut parts = [0i32; 3];
        for (k, p) in parts.iter_mut().enumerate() {
            let start = *i;
            while *i < b.len() && b[*i].is_ascii_digit() {
                *i += 1;
            }
            if start == *i {
                if k == 0 {
                    return None;
                }
                break;
            }
            *p = s[start..*i].parse().ok()?;
            if b.get(*i) == Some(&b':') && k < 2 {
                *i += 1;
            } else {
                break;
            }
        }
        // getsecs(): up to a week less one hour
        if parts[0] > 167 || parts[1] > 59 || parts[2] > 60 {
            return None;
        }
        Some(sign * (parts[0] * 3600 + parts[1] * 60 + parts[2]))
    };
    let std_abbr = name(&mut i)?;
    let std_off = -num(&mut i)?; // POSIX offsets are west-positive
    if i >= b.len() {
        return Some(PosixRule { std_off, std_abbr, dst: None });
    }
    let dst_abbr = name(&mut i)?;
    let dst_off = if b.get(i).is_some_and(|c| *c == b'-' || *c == b'+' || c.is_ascii_digit()) { -num(&mut i)? } else { std_off + 3600 };
    let date = |i: &mut usize| -> Option<(RuleDate, i32)> {
        if b.get(*i) != Some(&b',') {
            return None;
        }
        *i += 1;
        let d = if b.get(*i) == Some(&b'M') {
            *i += 1;
            let rest = &s[*i..];
            let end = rest.find([',', '/']).unwrap_or(rest.len());
            let parts: Vec<u32> = rest[..end].split('.').filter_map(|x| x.parse().ok()).collect();
            *i += end;
            if parts.len() != 3 {
                return None;
            }
            RuleDate::M(parts[0], parts[1], parts[2])
        } else {
            let j = b.get(*i) == Some(&b'J');
            if j {
                *i += 1;
            }
            let start = *i;
            while *i < b.len() && b[*i].is_ascii_digit() {
                *i += 1;
            }
            let n: u32 = s[start..*i].parse().ok()?;
            if j { RuleDate::J(n) } else { RuleDate::N(n) }
        };
        let t = if b.get(*i) == Some(&b'/') {
            *i += 1;
            num(i)?
        } else {
            7200
        };
        Some((d, t))
    };
    // TZDEFRULESTRING: a daylight-saving zone without rules has these
    let ((sd, st), (ed, et)) = if i == b.len() { ((RuleDate::M(3, 2, 0), 7200), (RuleDate::M(11, 1, 0), 7200)) } else { (date(&mut i)?, date(&mut i)?) };
    Some(PosixRule { std_off, std_abbr, dst: Some((dst_off, dst_abbr, sd, st, ed, et)) })
}

fn parse_tzif(data: &[u8]) -> Option<ZoneData> {
    let be32 = |b: &[u8], o: usize| -> Option<i64> { Some(i32::from_be_bytes(b.get(o..o + 4)?.try_into().ok()?) as i64) };
    if data.get(0..4)? != b"TZif" {
        return None;
    }
    let version = data[4];
    let counts = |o: usize| -> Option<[usize; 6]> {
        let mut c = [0usize; 6];
        for (k, v) in c.iter_mut().enumerate() {
            *v = be32(data, o + 20 + 4 * k)? as usize;
        }
        Some(c)
    };
    // [isutcnt, isstdcnt, leapcnt, timecnt, typecnt, charcnt]
    let c1 = counts(0)?;
    let v1_len = 44 + c1[3] * 5 + c1[4] * 6 + c1[5] + c1[2] * 8 + c1[1] + c1[0];
    let (base, c, tsize) = if version >= b'2' { (v1_len, counts(v1_len)?, 8) } else { (0, c1, 4) };
    let mut o = base + 44;
    let mut trans = Vec::with_capacity(c[3]);
    for k in 0..c[3] {
        let off = o + k * tsize;
        trans.push(if tsize == 8 { i64::from_be_bytes(data.get(off..off + 8)?.try_into().ok()?) } else { be32(data, off)? });
    }
    o += c[3] * tsize;
    let idx = data.get(o..o + c[3])?.to_vec();
    o += c[3];
    let mut raw = Vec::new();
    for k in 0..c[4] {
        let off = o + k * 6;
        raw.push((be32(data, off)? as i32, data[off + 4] != 0, data[off + 5] as usize));
    }
    o += c[4] * 6;
    let chars = data.get(o..o + c[5])?;
    let types = raw
        .into_iter()
        .map(|(off, dst, ai)| {
            let end = chars[ai..].iter().position(|&ch| ch == 0).map(|p| ai + p).unwrap_or(chars.len());
            (off, dst, String::from_utf8_lossy(&chars[ai..end]).to_string())
        })
        .collect();
    o += c[5] + c[2] * (tsize + 4) + c[1] + c[0];
    let rule = if version >= b'2' {
        let footer = data.get(o..)?;
        let s = String::from_utf8_lossy(footer);
        let s = s.trim_matches('\n');
        if s.is_empty() { None } else { parse_posix(s) }
    } else {
        None
    };
    Some(ZoneData { trans, idx, types, rule })
}

fn zone_cache() -> &'static Mutex<HashMap<String, Option<Arc<ZoneData>>>> {
    static C: OnceLock<Mutex<HashMap<String, Option<Arc<ZoneData>>>>> = OnceLock::new();
    C.get_or_init(|| Mutex::new(HashMap::new()))
}

#[cfg(any(target_family = "wasm", windows))]
fn zone_file(name: &str) -> Option<&'static [u8]> {
    crate::platform::tz::file(name)
}

#[cfg(unix)]
fn zone_file(name: &str) -> Option<Vec<u8>> {
    std::fs::read(format!("{}/{name}", zone_dir())).ok()
}

#[cfg(unix)]
fn zone_dir() -> String {
    std::env::var("TZDIR").unwrap_or_else(|_| "/usr/share/zoneinfo".into())
}

fn load_zone(name: &str) -> Option<Arc<ZoneData>> {
    if name.is_empty() || name.contains("..") || name.starts_with('/') || !name.chars().all(|c| c.is_ascii_alphanumeric() || "/_+-".contains(c)) {
        return None;
    }
    let mut cache = zone_cache().lock().unwrap_or_else(|e| e.into_inner());
    if let Some(z) = cache.get(name) {
        return z.clone();
    }
    // zone names are case-insensitive in PostgreSQL: try as given, then canonical case
    let z = zone_file(name).and_then(|d| parse_tzif(&d)).map(Arc::new);
    cache.insert(name.to_string(), z.clone());
    z
}

/// Canonical spelling of a zone name ("europe/madrid" -> "Europe/Madrid").
fn canonical_zone(name: &str) -> Option<String> {
    // (macOS's file system finds a file by any spelling of its name)
    if !cfg!(target_os = "macos") && load_zone(name).is_some() {
        return Some(name.to_string());
    }
    let path = zone_spelling(name)?;
    load_zone(&path).map(|_| path)
}

#[cfg(any(target_family = "wasm", windows))]
fn zone_spelling(name: &str) -> Option<String> {
    crate::platform::tz::names().find(|n| n.eq_ignore_ascii_case(name)).map(str::to_string)
}

#[cfg(unix)]
fn zone_spelling(name: &str) -> Option<String> {
    let dir = zone_dir();
    let mut path = String::new();
    for part in name.split('/') {
        let entries = std::fs::read_dir(format!("{dir}/{path}")).ok()?;
        let found = entries.filter_map(|e| e.ok()).map(|e| e.file_name().to_string_lossy().to_string()).find(|f| f.eq_ignore_ascii_case(part))?;
        if !path.is_empty() {
            path.push('/');
        }
        path.push_str(&found);
    }
    Some(path)
}

/// pg_tzenumerate_next(): the zones of the tz database
pub fn all_zones() -> Vec<Tz> {
    let mut names = zone_names();
    names.sort();
    names.into_iter().filter_map(|n| load_zone(&n).map(|z| Tz::Zone(n, z))).collect()
}

#[cfg(any(target_family = "wasm", windows))]
fn zone_names() -> Vec<String> {
    crate::platform::tz::names().map(str::to_string).collect()
}

#[cfg(unix)]
fn zone_names() -> Vec<String> {
    fn walk(dir: &std::path::Path, prefix: &str, out: &mut Vec<String>) {
        for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            let name = e.file_name().to_string_lossy().to_string();
            // (right: zones that count leap seconds, which are not acceptable)
            if name.starts_with('.') || (prefix.is_empty() && name == "right") {
                continue;
            }
            let full = format!("{prefix}{name}");
            if e.path().is_dir() { walk(&e.path(), &format!("{full}/"), out) } else { out.push(full) }
        }
    }
    let mut names = Vec::new();
    walk(zone_dir().as_ref(), "", &mut names);
    names
}

/// pg_tzset(): a zone's name, or a POSIX string
pub fn tzset(name: &str) -> Option<Tz> {
    if let Some(name) = canonical_zone(name) {
        let z = load_zone(&name)?;
        return Some(Tz::Zone(name, z));
    }
    let name = name.to_uppercase();
    let r = parse_posix(&name)?;
    Some(Tz::Zone(name, Arc::new(ZoneData { trans: vec![], idx: vec![], types: vec![], rule: Some(r) })))
}

/// pg_tzset_offset(): a zone with a fixed offset, in seconds east. Its name
/// is a POSIX string, with the sign turned round.
pub fn tzset_offset(off: i32) -> Tz {
    let a = off.abs();
    let mut n = format!("{:02}", a / 3600);
    if a % 3600 != 0 {
        n += &format!(":{:02}", a % 3600 / 60);
        if a % 60 != 0 {
            n += &format!(":{:02}", a % 60);
        }
    }
    let name = if off < 0 { format!("<-{n}>+{n}") } else { format!("<+{n}>-{n}") };
    tzset(&name).unwrap_or(Tz::Fixed(off, name))
}

/// Parse a zone given in data or AT TIME ZONE: zone name, abbreviation,
/// ISO offset ("+05:30", "-8"), or POSIX string ("EST5EDT", "<+02>-2").
pub fn parse_zone(s: &str, posix_numeric: bool) -> Option<Tz> {
    use crate::adt::datetime::{decode_timezone_abbrev, ZoneAbbrev};
    let t = s.trim();
    match decode_timezone_abbrev(&t.to_ascii_lowercase()) {
        Ok(Some(ZoneAbbrev::Fixed(o, _))) => return Some(Tz::Fixed(o, t.to_uppercase())),
        Ok(Some(ZoneAbbrev::Dynamic(z))) => return Some(z),
        _ => {}
    }
    if let Some(off) = parse_offset(t) {
        let off = if posix_numeric { -off } else { off };
        return Some(Tz::Fixed(off, t.to_string()));
    }
    tzset(t)
}

/// "+05", "-0530", "+05:30", "+05:30:15", "5" -> seconds east
pub fn parse_offset(s: &str) -> Option<i32> {
    let (sign, rest) = match s.as_bytes().first()? {
        b'+' => (1, &s[1..]),
        b'-' => (-1, &s[1..]),
        c if c.is_ascii_digit() => (1, s),
        _ => return None,
    };
    if rest.is_empty() || !rest.chars().all(|c| c.is_ascii_digit() || c == ':') {
        return None;
    }
    let (h, m, sec) = if rest.contains(':') {
        let p: Vec<&str> = rest.split(':').collect();
        (p[0].parse::<i32>().ok()?, p.get(1).map(|x| x.parse::<i32>()).transpose().ok()?.unwrap_or(0), p.get(2).map(|x| x.parse::<i32>()).transpose().ok()?.unwrap_or(0))
    } else if rest.len() == 4 {
        (rest[..2].parse().ok()?, rest[2..].parse().ok()?, 0)
    } else if rest.len() == 6 {
        (rest[..2].parse().ok()?, rest[2..4].parse().ok()?, rest[4..].parse().ok()?)
    } else if rest.len() <= 2 {
        (rest.parse().ok()?, 0, 0)
    } else {
        return None;
    };
    if h > 15 || m > 59 || sec > 59 {
        return None;
    }
    Some(sign * (h * 3600 + m * 60 + sec))
}

/// check_timezone(): the value of the TimeZone setting. A number is hours
/// east of UTC.
pub fn zone_from_setting(s: &str) -> PgResult<Tz> {
    let bad = || PgError::new(code::INVALID_PARAMETER_VALUE, format!("invalid value for parameter \"TimeZone\": \"{s}\""));
    if s.eq_ignore_ascii_case("local") || s.eq_ignore_ascii_case("default") {
        return Ok(Tz::utc());
    }
    if s.len() >= 8 && s.is_char_boundary(8) && s[..8].eq_ignore_ascii_case("interval") {
        // INTERVAL 'offset'
        let v = s[8..].trim().strip_prefix('\'').and_then(|v| v.strip_suffix('\'')).ok_or_else(bad)?;
        let v = interval_in(v)?;
        if v.months != 0 {
            return Err(bad().with_detail("Cannot specify months in time zone interval."));
        }
        if v.days != 0 {
            return Err(bad().with_detail("Cannot specify days in time zone interval."));
        }
        return Ok(tzset_offset((v.micros / USECS_PER_SEC) as i32));
    }
    if let Ok(hours) = s.trim_start().parse::<f64>()
        && hours.is_finite()
        && hours.abs() < 168.0
        && s.trim_start().starts_with(|c: char| c.is_ascii_digit() || "+-.".contains(c))
    {
        return Ok(tzset_offset((hours * 3600.0) as i32));
    }
    tzset(s).ok_or_else(bad)
}

// ----------------------------------------------------------------------
// Session context (session_timezone, transaction/statement start times)
// ----------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct Ctx {
    pub tz: Tz,
    /// transaction_timestamp(), as pg microseconds UTC
    pub txn_start: i64,
    pub stmt_start: i64,
    pub date_style: DateStyle,
    pub date_order: DateOrder,
    pub interval_style: IntervalStyle,
    /// extra_float_digits
    pub float_digits: i32,
}

impl Default for Ctx {
    fn default() -> Ctx {
        Ctx { tz: Tz::utc(), txn_start: now_usecs(), stmt_start: now_usecs(), date_style: Default::default(), date_order: Default::default(), interval_style: Default::default(), float_digits: 1 }
    }
}

thread_local! {
    static CTX: RefCell<Ctx> = RefCell::new(Ctx::default());
}

pub fn set_ctx(c: Ctx) {
    CTX.with(|x| *x.borrow_mut() = c);
}

pub fn ctx() -> Ctx {
    CTX.with(|x| x.borrow().clone())
}

pub fn session_tz() -> Tz {
    CTX.with(|x| x.borrow().tz.clone())
}

pub fn float_digits() -> i32 {
    CTX.with(|x| x.borrow().float_digits)
}

/// Current time as a timestamptz value.
pub fn now_usecs() -> i64 {
    let d = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
    d.as_micros() as i64 - UNIX_TO_PG_USECS
}

// ----------------------------------------------------------------------
// Conversions between timestamp and timestamptz
// ----------------------------------------------------------------------

fn unix_secs(pg_usecs: i64) -> i64 {
    (pg_usecs + UNIX_TO_PG_USECS).div_euclid(USECS_PER_SEC)
}

/// timestamptz -> local timestamp in `tz` (plus offset and abbreviation)
pub fn tz_to_local(t: i64, tz: &Tz) -> (i64, i32, String) {
    if t == TS_NOBEGIN || t == TS_NOEND {
        return (t, 0, String::new());
    }
    let (off, abbr) = tz.offset_at(unix_secs(t));
    (t + off as i64 * USECS_PER_SEC, off, abbr)
}

/// local timestamp interpreted in `tz` -> timestamptz
pub fn local_to_tz(local: i64, tz: &Tz) -> i64 {
    if local == TS_NOBEGIN || local == TS_NOEND {
        return local;
    }
    let off = tz.local_offset(unix_secs(local));
    local - off as i64 * USECS_PER_SEC
}

// ----------------------------------------------------------------------
// Output and input: the functions of date.c and timestamp.c. The formats
// are in adt/datetime.rs.
// ----------------------------------------------------------------------

fn tm_of(t: i64) -> PgTm {
    let tm = Tm::from_pg_usecs(t);
    PgTm::new(tm.year as i32, tm.mon as i32, tm.mday as i32, t.rem_euclid(USECS_PER_DAY))
}

fn infinite(late: bool) -> String {
    if late { "infinity" } else { "-infinity" }.into()
}

pub fn date_out(d: i32) -> String {
    let c = ctx();
    date_out_as(d, c.date_style, c.date_order)
}

pub fn date_out_as(d: i32, style: DateStyle, order: DateOrder) -> String {
    match d {
        DATE_NOBEGIN | DATE_NOEND => infinite(d == DATE_NOEND),
        _ => {
            let (y, m, dd) = civil_from_days(d as i64 + UNIX_TO_PG_DAYS);
            encode_date_only(&PgTm::new(y as i32, m as i32, dd as i32, 0), style, order)
        }
    }
}

pub fn time_out(t: i64) -> String {
    encode_time_only(&PgTm::new(2000, 1, 1, t), None, DateStyle::Iso)
}

/// timetz_out(); `off` is in seconds east
pub fn timetz_out(t: i64, off: i32) -> String {
    timetz_out_as(t, off, ctx().date_style)
}

pub fn timetz_out_as(t: i64, off: i32, style: DateStyle) -> String {
    encode_time_only(&PgTm::new(2000, 1, 1, t), Some(-off), style)
}

pub fn timestamp_out(t: i64) -> String {
    let c = ctx();
    timestamp_out_as(t, c.date_style, c.date_order)
}

pub fn timestamp_out_as(t: i64, style: DateStyle, order: DateOrder) -> String {
    match t {
        TS_NOBEGIN | TS_NOEND => infinite(t == TS_NOEND),
        _ => encode_datetime(&tm_of(t), None, style, order),
    }
}

pub fn fmt_offset(off: i32) -> String {
    let sign = if off < 0 { '-' } else { '+' };
    let a = off.abs();
    let (h, m, s) = (a / 3600, a % 3600 / 60, a % 60);
    if s != 0 {
        format!("{sign}{h:02}:{m:02}:{s:02}")
    } else if m != 0 {
        format!("{sign}{h:02}:{m:02}")
    } else {
        format!("{sign}{h:02}")
    }
}

pub fn timestamptz_out(t: i64) -> String {
    let c = ctx();
    timestamptz_out_as(t, c.date_style, c.date_order)
}

pub fn timestamptz_out_as(t: i64, style: DateStyle, order: DateOrder) -> String {
    match t {
        TS_NOBEGIN | TS_NOEND => infinite(t == TS_NOEND),
        _ => {
            let (local, off, abbrev) = tz_to_local(t, &session_tz());
            encode_datetime(&tm_of(local), Some((-off, Some(&abbrev))), style, order)
        }
    }
}

pub fn interval_out(iv: &Interval) -> String {
    if !iv.is_finite() {
        return infinite(*iv == Interval::NOEND);
    }
    encode_interval(iv.months, iv.days, iv.micros, ctx().interval_style)
}

/// MAXDATELEN + 1, the buffer for the fields of dates and times
const DATE_BUFFER: usize = 129;
const TIMESTAMP_BUFFER: usize = 153;

pub fn timestamptz_in(s: &str) -> PgResult<i64> {
    let bad = |e| parse_error(e, s, "timestamp with time zone");
    let d = parse_datetime(s, TIMESTAMP_BUFFER).and_then(|f| decode_datetime(&f, false)).map_err(bad)?;
    timestamp_of(&d, d.tz).ok_or_else(|| PgError::new(code::DATETIME_VALUE_OUT_OF_RANGE, format!("timestamp out of range: \"{s}\"")))
}

/// tm2timestamp(), and the special values
fn timestamp_of(d: &Decoded, tz: i32) -> Option<i64> {
    match d.special {
        Special::Epoch => Some(-UNIX_TO_PG_USECS),
        Special::Late => Some(TS_NOEND),
        Special::Early => Some(TS_NOBEGIN),
        Special::None => {
            if !d.tm.valid_julian() {
                return None;
            }
            let t = d.tm.pg_days().checked_mul(USECS_PER_DAY)?.checked_add(d.tm.time())?;
            t.checked_add(tz as i64 * USECS_PER_SEC).filter(|t| ts_in_range(*t))
        }
    }
}

pub fn timestamp_in(s: &str) -> PgResult<i64> {
    let bad = |e| parse_error(e, s, "timestamp");
    let d = parse_datetime(s, TIMESTAMP_BUFFER).and_then(|f| decode_datetime(&f, false)).map_err(bad)?;
    timestamp_of(&d, 0).ok_or_else(|| PgError::new(code::DATETIME_VALUE_OUT_OF_RANGE, format!("timestamp out of range: \"{s}\"")))
}

pub fn date_in(s: &str) -> PgResult<i32> {
    let bad = |e| parse_error(e, s, "date");
    let d = parse_datetime(s, DATE_BUFFER).and_then(|f| decode_datetime(&f, false)).map_err(bad)?;
    match d.special {
        Special::Epoch => return Ok(-(UNIX_TO_PG_DAYS as i32)),
        Special::Late => return Ok(DATE_NOEND),
        Special::Early => return Ok(DATE_NOBEGIN),
        Special::None => {}
    }
    let days = d.tm.pg_days();
    // IS_VALID_DATE()
    if !d.tm.valid_julian() || !(-2_451_545..2_145_031_949).contains(&days) {
        return Err(PgError::new(code::DATETIME_VALUE_OUT_OF_RANGE, format!("date out of range: \"{s}\"")));
    }
    Ok(days as i32)
}

pub fn time_in(s: &str) -> PgResult<i64> {
    let bad = |e| parse_error(e, s, "time");
    Ok(parse_datetime(s, DATE_BUFFER).and_then(|f| decode_datetime(&f, true)).map_err(bad)?.tm.time())
}

/// timetz_in(): the time and its offset, in seconds east
pub fn timetz_in(s: &str) -> PgResult<(i64, i32)> {
    let bad = |e| parse_error(e, s, "time with time zone");
    let d = parse_datetime(s, DATE_BUFFER).and_then(|f| decode_datetime(&f, true)).map_err(bad)?;
    Ok((d.tm.time(), -d.tz))
}

/// time_timetz(): with the session's offset of today
pub fn time_timetz(t: i64) -> (i64, i32) {
    let tz = session_tz();
    let today = tz_to_local(ctx().txn_start, &tz).0.div_euclid(USECS_PER_DAY) * USECS_PER_DAY;
    (t, ((today + t - local_to_tz(today + t, &tz)) / USECS_PER_SEC) as i32)
}

/// timetz_cmp_internal(): by the time in UTC, then by the zone
pub fn timetz_cmp(a: (i64, i32), b: (i64, i32)) -> Ordering {
    let utc = |x: (i64, i32)| x.0 - x.1 as i64 * USECS_PER_SEC;
    utc(a).cmp(&utc(b)).then(b.1.cmp(&a.1))
}

pub fn interval_in(s: &str) -> PgResult<Interval> {
    interval_in_range(s, crate::adt::datetime::INTERVAL_FULL_RANGE)
}

/// AdjustIntervalForTypmod()
pub fn adjust_interval(mut v: Interval, range: u32, precision: Option<u32>) -> Interval {
    use crate::adt::datetime::{INTERVAL_DAY, INTERVAL_HOUR, INTERVAL_MINUTE, INTERVAL_MONTH, INTERVAL_SECOND, INTERVAL_YEAR};
    if !v.is_finite() {
        return v;
    }
    let least = [INTERVAL_SECOND, INTERVAL_MINUTE, INTERVAL_HOUR, INTERVAL_DAY, INTERVAL_MONTH, INTERVAL_YEAR].into_iter().find(|f| range & f != 0);
    match least {
        Some(INTERVAL_YEAR) => v = Interval { months: v.months / 12 * 12, days: 0, micros: 0 },
        Some(INTERVAL_MONTH) => (v.days, v.micros) = (0, 0),
        Some(INTERVAL_DAY) => v.micros = 0,
        Some(INTERVAL_HOUR) => v.micros = v.micros / USECS_PER_HOUR * USECS_PER_HOUR,
        Some(INTERVAL_MINUTE) => v.micros = v.micros / USECS_PER_MINUTE * USECS_PER_MINUTE,
        _ => {}
    }
    v.micros = crate::types::round_prec(v.micros, precision);
    v
}

/// interval_in(); `range`: the fields of the typmod
pub fn interval_in_range(s: &str, range: u32) -> PgResult<Interval> {
    let r = parse_datetime(s, 256).and_then(|f| decode_interval(&f, range));
    // a bad format can be one of ISO 8601
    let r = match r {
        Err(DtErr::BadFormat) => decode_iso8601_interval(s).map(|i| (i, Special::None)),
        r => r,
    };
    let (itm, special) = r.map_err(|e| parse_error(if e == DtErr::FieldOverflow { DtErr::IntervalOverflow } else { e }, s, "interval"))?;
    match special {
        Special::Late => return Ok(Interval::NOEND),
        Special::Early => return Ok(Interval::NOBEGIN),
        _ => {}
    }
    // itmin2interval()
    let months = i32::try_from(itm.year as i64 * 12 + itm.mon as i64).ok().map(|months| Interval { months, days: itm.mday, micros: itm.usec });
    months.filter(|v| v.is_finite()).ok_or_else(|| out_of_range("interval"))
}

// ----------------------------------------------------------------------
// Arithmetic (timestamp.c / date.c)
// ----------------------------------------------------------------------

/// interval_um_internal()
pub fn interval_neg(a: &Interval) -> PgResult<Interval> {
    if !a.is_finite() {
        return Ok(if *a == Interval::NOEND { Interval::NOBEGIN } else { Interval::NOEND });
    }
    let out = || out_of_range("interval");
    finite(Interval { months: a.months.checked_neg().ok_or_else(out)?, days: a.days.checked_neg().ok_or_else(out)?, micros: a.micros.checked_neg().ok_or_else(out)? })
}

fn finite(v: Interval) -> PgResult<Interval> {
    if v.is_finite() { Ok(v) } else { Err(out_of_range("interval")) }
}

/// interval_sign()
fn interval_sign(a: &Interval) -> i32 {
    a.span().signum() as i32
}

pub fn interval_add(a: &Interval, b: &Interval) -> PgResult<Interval> {
    match (a.is_finite(), b.is_finite()) {
        (true, true) => {}
        (false, false) if a != b => return Err(out_of_range("interval")),
        (false, _) => return Ok(*a),
        _ => return Ok(*b),
    }
    finite(Interval {
        months: a.months.checked_add(b.months).ok_or_else(|| out_of_range("interval"))?,
        days: a.days.checked_add(b.days).ok_or_else(|| out_of_range("interval"))?,
        micros: a.micros.checked_add(b.micros).ok_or_else(|| out_of_range("interval"))?,
    })
}

fn tsround(x: f64) -> f64 {
    (x * 1e6).round_ties_even() / 1e6
}

/// interval_mul(): fractional months cascade to days, fractional days to time
pub fn interval_mul(a: &Interval, f: f64) -> PgResult<Interval> {
    if f.is_nan() || (!a.is_finite() && f == 0.0) || (f.is_infinite() && interval_sign(a) == 0) {
        return Err(out_of_range("interval"));
    }
    if !a.is_finite() {
        return if f < 0.0 { interval_neg(a) } else { Ok(*a) };
    }
    if f.is_infinite() {
        return Ok(if f * (interval_sign(a) as f64) < 0.0 { Interval::NOBEGIN } else { Interval::NOEND });
    }
    interval_cascade(a, |x| x * f)
}

/// The end of interval_mul() and interval_div(): fractions of months are
/// days, and those of days time
fn interval_cascade(a: &Interval, by: impl Fn(f64) -> f64) -> PgResult<Interval> {
    let out = || out_of_range("interval");
    let int32 = |x: f64| (x >= i32::MIN as f64 && x < -(i32::MIN as f64)).then_some(x as i32).ok_or_else(out);
    let months = int32(by(a.months as f64))?;
    let mut days = int32(by(a.days as f64))?;
    let month_days = tsround((by(a.months as f64) - months as f64) * 30.0);
    let mut secs = tsround((by(a.days as f64) - days as f64 + month_days - month_days.trunc()) * 86400.0);
    if secs.abs() >= 86400.0 {
        let more = (secs / 86400.0) as i32;
        days = days.checked_add(more).ok_or_else(out)?;
        secs -= more as f64 * 86400.0;
    }
    days = days.checked_add(month_days as i32).ok_or_else(out)?;
    let micros = (by(a.micros as f64) + secs * 1e6).round_ties_even();
    if !(micros >= i64::MIN as f64 && micros < -(i64::MIN as f64)) {
        return Err(out());
    }
    finite(Interval { months, days, micros: micros as i64 })
}

pub fn interval_div(a: &Interval, f: f64) -> PgResult<Interval> {
    if f == 0.0 {
        return Err(PgError::new(code::DIVISION_BY_ZERO, "division by zero"));
    }
    if f.is_nan() || (!a.is_finite() && f.is_infinite()) {
        return Err(out_of_range("interval"));
    }
    if !a.is_finite() {
        return if f < 0.0 { interval_neg(a) } else { Ok(*a) };
    }
    interval_cascade(a, |x| x / f)
}

/// interval_justify_hours()
/// interval_justify_hours()
pub fn justify_hours(a: &Interval) -> PgResult<Interval> {
    let mut r = *a;
    if !r.is_finite() {
        return Ok(r);
    }
    let whole = r.micros / USECS_PER_DAY;
    r.micros -= whole * USECS_PER_DAY;
    r.days = r.days.checked_add(whole as i32).ok_or_else(|| out_of_range("interval"))?;
    r.level_days();
    Ok(r)
}

/// interval_justify_days()
pub fn justify_days(a: &Interval) -> PgResult<Interval> {
    let mut r = *a;
    if !r.is_finite() {
        return Ok(r);
    }
    let whole = r.days / 30;
    r.days -= whole * 30;
    r.months = r.months.checked_add(whole).ok_or_else(|| out_of_range("interval"))?;
    if r.months > 0 && r.days < 0 {
        r.days += 30;
        r.months -= 1;
    } else if r.months < 0 && r.days > 0 {
        r.days -= 30;
        r.months += 1;
    }
    Ok(r)
}

/// interval_justify_interval()
pub fn justify_interval(a: &Interval) -> PgResult<Interval> {
    let mut r = *a;
    if !r.is_finite() {
        return Ok(r);
    }
    let out = || out_of_range("interval");
    // pre-justify days if it might prevent overflow
    if (r.days > 0 && r.micros > 0) || (r.days < 0 && r.micros < 0) {
        let whole = r.days / 30;
        r.days -= whole * 30;
        r.months = r.months.checked_add(whole).ok_or_else(out)?;
    }
    let whole_days = r.micros / USECS_PER_DAY;
    r.micros -= whole_days * USECS_PER_DAY;
    r.days += whole_days as i32;
    let whole_months = r.days / 30;
    r.days -= whole_months * 30;
    r.months = r.months.checked_add(whole_months).ok_or_else(out)?;
    if r.months > 0 && (r.days < 0 || (r.days == 0 && r.micros < 0)) {
        r.days += 30;
        r.months -= 1;
    } else if r.months < 0 && (r.days > 0 || (r.days == 0 && r.micros > 0)) {
        r.days -= 30;
        r.months += 1;
    }
    r.level_days();
    Ok(r)
}

/// Add months and days in local time (clamping the day to the month's end).
/// (`first`: the smallest Julian day that days may lead to)
fn add_months_days(local: i64, months: i32, days: i32, first: i64) -> PgResult<i64> {
    let mut tm = Tm::from_pg_usecs(local);
    if months != 0 {
        let total = tm.year * 12 + (tm.mon as i64 - 1) + months as i64;
        tm.year = total.div_euclid(12);
        tm.mon = (total.rem_euclid(12) + 1) as u32;
        tm.mday = tm.mday.min(days_in_month(tm.year, tm.mon));
    }
    let t = tm.to_pg_usecs().ok_or_else(|| out_of_range("timestamp"))?;
    // 2451545: the Julian day of 2000-01-01
    if days != 0 && t.div_euclid(USECS_PER_DAY) + 2451545 + (days as i64) < first {
        return Err(out_of_range("timestamp"));
    }
    (days as i64).checked_mul(USECS_PER_DAY).and_then(|d| t.checked_add(d)).ok_or_else(|| out_of_range("timestamp"))
}

/// A sum with an infinite timestamp or interval
fn add_infinite(t: i64, iv: &Interval) -> Option<PgResult<i64>> {
    if !iv.is_finite() {
        let r = if *iv == Interval::NOEND { TS_NOEND } else { TS_NOBEGIN };
        // the infinities cancel each other
        let clash = (t == TS_NOBEGIN || t == TS_NOEND) && t != r;
        return Some(if clash { Err(out_of_range("timestamp")) } else { Ok(r) });
    }
    (t == TS_NOBEGIN || t == TS_NOEND).then_some(Ok(t))
}

/// timestamp_pl_interval()
pub fn timestamp_add(t: i64, iv: &Interval) -> PgResult<i64> {
    if let Some(r) = add_infinite(t, iv) {
        return r;
    }
    let mut r = t;
    // each step has to stay in range (tm2timestamp())
    for (months, days) in [(iv.months, 0), (0, iv.days)] {
        if (months, days) != (0, 0) {
            r = add_months_days(r, months, days, 0)?;
            if !ts_in_range(r) {
                return Err(out_of_range("timestamp"));
            }
        }
    }
    let r = r.checked_add(iv.micros).ok_or_else(|| out_of_range("timestamp"))?;
    if !ts_in_range(r) {
        return Err(out_of_range("timestamp"));
    }
    Ok(r)
}

/// timestamptz_pl_interval(): months/days in local time of the session zone
pub fn timestamptz_add(t: i64, iv: &Interval) -> PgResult<i64> {
    if let Some(r) = add_infinite(t, iv) {
        return r;
    }
    let tz = session_tz();
    let mut r = t;
    for (months, days) in [(iv.months, 0), (0, iv.days)] {
        if (months, days) != (0, 0) {
            let (local, _, _) = tz_to_local(r, &tz);
            r = local_to_tz(add_months_days(local, months, days, -1)?, &tz);
            if !ts_in_range(r) {
                return Err(out_of_range("timestamp"));
            }
        }
    }
    let r = r.checked_add(iv.micros).ok_or_else(|| out_of_range("timestamp"))?;
    if !ts_in_range(r) {
        return Err(out_of_range("timestamp"));
    }
    Ok(r)
}

/// A difference with infinite timestamps
fn diff_infinite(a: i64, b: i64) -> Option<PgResult<Interval>> {
    let infinite = |t: i64| t == TS_NOBEGIN || t == TS_NOEND;
    if !infinite(a) && !infinite(b) {
        return None;
    }
    Some(if a == b { Err(out_of_range("interval")) } else { Ok(if a == TS_NOEND || b == TS_NOBEGIN { Interval::NOEND } else { Interval::NOBEGIN }) })
}

/// timestamp_mi(): difference with whole days split out
pub fn timestamp_diff(a: i64, b: i64) -> PgResult<Interval> {
    if let Some(r) = diff_infinite(a, b) {
        return r;
    }
    let d = a.checked_sub(b).ok_or_else(|| out_of_range("interval"))?;
    justify_hours(&Interval { months: 0, days: 0, micros: d })
}

/// age(): field-wise difference with borrowing (timestamp_age())
pub fn age(a: i64, b: i64) -> PgResult<Interval> {
    if let Some(r) = diff_infinite(a, b) {
        return r;
    }
    let (t1, t2) = (Tm::from_pg_usecs(a), Tm::from_pg_usecs(b));
    let mut usec = t1.usec as i64 - t2.usec as i64;
    let mut sec = t1.sec as i64 - t2.sec as i64;
    let mut min = t1.min as i64 - t2.min as i64;
    let mut hour = t1.hour as i64 - t2.hour as i64;
    let mut mday = t1.mday as i64 - t2.mday as i64;
    let mut mon = t1.mon as i64 - t2.mon as i64;
    let mut year = t1.year - t2.year;
    // flip sign if necessary to keep the borrowing logic simple
    let neg = a < b;
    if neg {
        usec = -usec;
        sec = -sec;
        min = -min;
        hour = -hour;
        mday = -mday;
        mon = -mon;
        year = -year;
    }
    while usec < 0 {
        usec += USECS_PER_SEC;
        sec -= 1;
    }
    while sec < 0 {
        sec += 60;
        min -= 1;
    }
    while min < 0 {
        min += 60;
        hour -= 1;
    }
    while hour < 0 {
        hour += 24;
        mday -= 1;
    }
    while mday < 0 {
        let (y, m) = if neg { (t1.year, t1.mon) } else { (t2.year, t2.mon) };
        mday += days_in_month(y, m) as i64;
        mon -= 1;
    }
    while mon < 0 {
        mon += 12;
        year -= 1;
    }
    let mut iv = Interval {
        months: (year * 12 + mon) as i32,
        days: mday as i32,
        micros: hour * USECS_PER_HOUR + min * USECS_PER_MINUTE + sec * USECS_PER_SEC + usec,
    };
    if neg {
        iv = interval_neg(&iv)?;
    }
    Ok(iv)
}

// ----------------------------------------------------------------------
// date_trunc / extract
// ----------------------------------------------------------------------

/// Normalize a field name (with aliases and plurals).
pub fn field_name(s: &str) -> Option<&'static str> {
    crate::adt::datetime::unit_name(&s.to_ascii_lowercase())
}

fn bad_unit(f: &str, ty: &str) -> PgError {
    PgError::new(code::FEATURE_NOT_SUPPORTED, format!("unit \"{f}\" not supported for type {ty}"))
}

/// ISO week number and ISO year of a date (days since 1970)
fn iso_week(days: i64) -> (i64, i64) {
    let wd = (days + 3).rem_euclid(7); // 0 = Monday
    let thursday = days - wd + 3;
    let (y, _, _) = civil_from_days(thursday);
    let jan1 = days_from_civil(y, 1, 1);
    (y, (thursday - jan1) / 7 + 1)
}

pub fn trunc_local(field: &str, t: i64) -> PgResult<i64> {
    if t == TS_NOBEGIN || t == TS_NOEND {
        return Ok(t);
    }
    let f = field_name(field).ok_or_else(|| bad_unit(field, "timestamp without time zone"))?;
    let mut tm = Tm::from_pg_usecs(t);
    match f {
        "millennium" => {
            tm.year = if tm.year > 0 { (tm.year + 999) / 1000 * 1000 - 999 } else { -((999 - (tm.year - 1)) / 1000 * 1000) + 1 };
            tm.mon = 1;
            tm.mday = 1;
            tm.hour = 0;
            tm.min = 0;
            tm.sec = 0;
            tm.usec = 0;
        }
        "century" => {
            tm.year = if tm.year > 0 { (tm.year + 99) / 100 * 100 - 99 } else { -((99 - (tm.year - 1)) / 100 * 100) + 1 };
            tm.mon = 1;
            tm.mday = 1;
            tm.hour = 0;
            tm.min = 0;
            tm.sec = 0;
            tm.usec = 0;
        }
        "decade" => {
            tm.year = if tm.year > 0 { tm.year / 10 * 10 } else { -((8 - (tm.year - 1)) / 10 * 10) };
            tm.mon = 1;
            tm.mday = 1;
            tm.hour = 0;
            tm.min = 0;
            tm.sec = 0;
            tm.usec = 0;
        }
        "year" | "quarter" | "month" | "day" | "hour" | "minute" | "second" | "milliseconds" | "microseconds" => {
            if f == "year" {
                tm.mon = 1;
            }
            if f == "quarter" {
                tm.mon = (tm.mon - 1) / 3 * 3 + 1;
            }
            if matches!(f, "year" | "quarter" | "month") {
                tm.mday = 1;
            }
            if matches!(f, "year" | "quarter" | "month" | "day") {
                tm.hour = 0;
            }
            if matches!(f, "year" | "quarter" | "month" | "day" | "hour") {
                tm.min = 0;
            }
            if matches!(f, "year" | "quarter" | "month" | "day" | "hour" | "minute") {
                tm.sec = 0;
            }
            match f {
                "milliseconds" => tm.usec = tm.usec / 1000 * 1000,
                "microseconds" => {}
                _ => tm.usec = 0,
            }
        }
        "week" => {
            let days = tm.pg_days() + UNIX_TO_PG_DAYS;
            let monday = days - (days + 3).rem_euclid(7);
            return Ok((monday - UNIX_TO_PG_DAYS) * USECS_PER_DAY);
        }
        _ => return Err(bad_unit(field, "timestamp without time zone")),
    }
    tm.to_pg_usecs().ok_or_else(|| out_of_range("timestamp"))
}

pub fn trunc_interval(field: &str, iv: &Interval) -> PgResult<Interval> {
    let f = field_name(field).ok_or_else(|| bad_unit(field, "interval"))?;
    let mut r = *iv;
    if f == "week" {
        return Err(bad_unit(field, "interval").with_detail("Months usually have fractional weeks."));
    }
    if !iv.is_finite() {
        return Ok(r);
    }
    let (years, mons) = (iv.months / 12, iv.months % 12);
    let t = iv.micros;
    let keep = |unit: i64| t / unit * unit;
    match f {
        "millennium" => r = Interval { months: years / 1000 * 1000 * 12, days: 0, micros: 0 },
        "century" => r = Interval { months: years / 100 * 100 * 12, days: 0, micros: 0 },
        "decade" => r = Interval { months: years / 10 * 10 * 12, days: 0, micros: 0 },
        "year" => r = Interval { months: years * 12, days: 0, micros: 0 },
        "quarter" => r = Interval { months: years * 12 + mons / 3 * 3, days: 0, micros: 0 },
        "month" => r = Interval { months: iv.months, days: 0, micros: 0 },
        "day" => r.micros = 0,
        "hour" => r.micros = keep(USECS_PER_HOUR),
        "minute" => r.micros = keep(USECS_PER_MINUTE),
        "second" => r.micros = keep(USECS_PER_SEC),
        "milliseconds" => r.micros = keep(1000),
        "microseconds" => {}
        _ => return Err(bad_unit(field, "interval")),
    }
    Ok(r)
}

/// Value of a field (used by extract() and date_part()). Returns
/// (value as integer-ish f64 or exact microsecond value, decimal scale for
/// extract's numeric result).
pub enum Field {
    /// integral result
    Int(i64),
    /// value * 10^-scale, exactly
    Scaled(i128, u32),
    /// a Julian day and the microseconds after its midnight
    Julian(i64, i64),
    /// non-finite (true = -infinity)
    Inf(bool),
    Null,
}

/// fields of a local timestamp; `zone` = (offset seconds) for timestamptz
pub fn ts_field(f: &str, local: i64, utc: Option<i64>, zone: Option<i32>, ty: &str) -> PgResult<Field> {
    let name = field_name(f).ok_or_else(|| PgError::new(code::INVALID_PARAMETER_VALUE, format!("unit \"{f}\" not recognized for type {ty}")))?;
    if local == TS_NOBEGIN || local == TS_NOEND {
        return match name {
            "epoch" | "year" | "decade" | "century" | "millennium" | "julian" | "isoyear" => Ok(Field::Inf(local == TS_NOBEGIN)),
            // other fields of an infinite timestamp are NULL
            _ => Ok(Field::Null),
        };
    }
    let tm = Tm::from_pg_usecs(local);
    let days = tm.pg_days() + UNIX_TO_PG_DAYS;
    let usec_in_min = tm.sec as i64 * USECS_PER_SEC + tm.usec as i64;
    Ok(match name {
        "microseconds" => Field::Int(usec_in_min),
        "milliseconds" => Field::Scaled(usec_in_min as i128, 3),
        "second" => Field::Scaled(usec_in_min as i128, 6),
        "minute" => Field::Int(tm.min as i64),
        "hour" => Field::Int(tm.hour as i64),
        "day" => Field::Int(tm.mday as i64),
        "month" => Field::Int(tm.mon as i64),
        "quarter" => Field::Int(((tm.mon - 1) / 3 + 1) as i64),
        "year" => Field::Int(if tm.year > 0 { tm.year } else { tm.year - 1 }),
        "decade" => Field::Int(if tm.year >= 0 { tm.year / 10 } else { -((8 - (tm.year - 1)) / 10) }),
        "century" => Field::Int(if tm.year > 0 { (tm.year + 99) / 100 } else { -((99 - (tm.year - 1)) / 100) }),
        "millennium" => Field::Int(if tm.year > 0 { (tm.year + 999) / 1000 } else { -((999 - (tm.year - 1)) / 1000) }),
        "dow" => Field::Int((days + 4).rem_euclid(7)),
        "isodow" => Field::Int((days + 3).rem_euclid(7) + 1),
        "doy" => Field::Int(days - days_from_civil(tm.year, 1, 1) + 1),
        "week" => Field::Int(iso_week(days).1),
        // there is no year 0
        "isoyear" => Field::Int(match iso_week(days).0 {
            y if y > 0 => y,
            y => y - 1,
        }),
        "julian" => {
            // (an exact day is an integer in the numeric result too)
            Field::Julian(days + 2440588, local.rem_euclid(USECS_PER_DAY))
        }
        "epoch" => {
            let t = utc.unwrap_or(local) + UNIX_TO_PG_USECS;
            Field::Scaled(t as i128, 6)
        }
        "timezone" => Field::Int(zone.ok_or_else(|| bad_unit(f, ty))? as i64),
        "timezone_hour" => Field::Int((zone.ok_or_else(|| bad_unit(f, ty))? / 3600) as i64),
        "timezone_minute" => Field::Int((zone.ok_or_else(|| bad_unit(f, ty))? / 60 % 60) as i64),
        _ => return Err(bad_unit(f, ty)),
    })
}

pub fn interval_field(f: &str, iv: &Interval) -> PgResult<Field> {
    let name = field_name(f).ok_or_else(|| PgError::new(code::INVALID_PARAMETER_VALUE, format!("unit \"{f}\" not recognized for type interval")))?;
    let t = iv.micros;
    if !iv.is_finite() {
        // NonFiniteIntervalPart()
        return match name {
            "microseconds" | "milliseconds" | "second" | "minute" | "week" | "month" | "quarter" => Ok(Field::Null),
            "hour" | "day" | "year" | "decade" | "century" | "millennium" | "epoch" => Ok(Field::Inf(*iv == Interval::NOBEGIN)),
            _ => Err(bad_unit(f, "interval")),
        };
    }
    Ok(match name {
        "week" => Field::Int((iv.days / 7) as i64),
        "microseconds" => Field::Int(t % USECS_PER_MINUTE),
        "milliseconds" => Field::Scaled((t % USECS_PER_MINUTE) as i128, 3),
        "second" => Field::Scaled((t % USECS_PER_MINUTE) as i128, 6),
        "minute" => Field::Int(t % USECS_PER_HOUR / USECS_PER_MINUTE),
        "hour" => Field::Int(t / USECS_PER_HOUR),
        "day" => Field::Int(iv.days as i64),
        "month" => Field::Int((iv.months % 12) as i64),
        // (never 0: it has the sign of the month)
        "quarter" => Field::Int((iv.months % 12 / 3 + if iv.months < 0 { -1 } else { 1 }) as i64),
        "year" => Field::Int((iv.months / 12) as i64),
        "decade" => Field::Int((iv.months / 120) as i64),
        "century" => Field::Int((iv.months / 1200) as i64),
        "millennium" => Field::Int((iv.months / 12000) as i64),
        "epoch" => {
            // months count as 365.25/12 days for epoch, as in interval_part
            let secs_months = (iv.months / 12) as i128 * 31557600 + (iv.months % 12) as i128 * 2592000;
            let v = secs_months * USECS_PER_SEC as i128 + iv.days as i128 * 86400 * USECS_PER_SEC as i128 + t as i128;
            Field::Scaled(v, 6)
        }
        _ => return Err(bad_unit(f, "interval")),
    })
}

/// Compare helpers used by compare_datums
pub fn cmp_i64(a: i64, b: i64) -> Ordering {
    a.cmp(&b)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn calendar() {
        assert_eq!(days_from_civil(2000, 1, 1), UNIX_TO_PG_DAYS);
        for d in [-800000, -1, 0, 59, 60, 11016, 2932896] {
            let (y, m, dd) = civil_from_days(d);
            assert_eq!(days_from_civil(y, m, dd), d);
        }
        assert_eq!(date_out(date_in("2024-02-29").unwrap()), "2024-02-29");
        assert!(date_in("2023-02-29").is_err());
        assert_eq!(date_out(date_in("0001-01-01 BC").unwrap()), "0001-01-01 BC");
    }

    #[test]
    fn io_formats() {
        set_ctx(Ctx { tz: Tz::utc(), txn_start: 0, stmt_start: 0, ..Default::default() });
        assert_eq!(timestamp_out(timestamp_in("2024-03-05 13:04:05.120").unwrap()), "2024-03-05 13:04:05.12");
        assert_eq!(timestamp_out(timestamp_in("2024-03-05T13:04:05").unwrap()), "2024-03-05 13:04:05");
        assert_eq!(timestamp_out(timestamp_in("March 5, 2024 1:04 pm").unwrap()), "2024-03-05 13:04:00");
        assert_eq!(timestamp_out(timestamp_in("03/05/2024").unwrap()), "2024-03-05 00:00:00");
        assert_eq!(timestamptz_out(timestamptz_in("2024-03-05 13:04:05+02").unwrap()), "2024-03-05 11:04:05+00");
        assert_eq!(time_out(time_in("23:59:59.999999").unwrap()), "23:59:59.999999");
        assert_eq!(interval_out(&interval_in("1.5 days 3 hours").unwrap()), "1 day 15:00:00");
        assert_eq!(interval_out(&interval_in("-1 days +02:00").unwrap()), "-1 days +02:00:00");
        assert_eq!(interval_out(&interval_in("1 year 2 months 3 days 04:05:06.5").unwrap()), "1 year 2 mons 3 days 04:05:06.5");
        assert_eq!(interval_out(&interval_in("P1Y2M3DT4H5M6S").unwrap()), "1 year 2 mons 3 days 04:05:06");
        assert_eq!(interval_out(&interval_in("2 hours ago").unwrap()), "-02:00:00");
        assert_eq!(interval_out(&Interval::default()), "00:00:00");
    }

    #[test]
    fn zones_and_dst() {
        let madrid = parse_zone("Europe/Madrid", false).expect("tzdata");
        set_ctx(Ctx { tz: madrid.clone(), txn_start: 0, stmt_start: 0, ..Default::default() });
        // summer and winter offsets
        assert_eq!(timestamptz_out(timestamptz_in("2024-07-01 12:00").unwrap()), "2024-07-01 12:00:00+02");
        assert_eq!(timestamptz_out(timestamptz_in("2024-01-01 12:00").unwrap()), "2024-01-01 12:00:00+01");
        // nonexistent local time (spring forward) and ambiguous one (fall back)
        assert_eq!(timestamptz_out(timestamptz_in("2024-03-31 02:30").unwrap()), "2024-03-31 03:30:00+02");
        assert_eq!(timestamptz_out(timestamptz_in("2024-10-27 02:30").unwrap()), "2024-10-27 02:30:00+01");
        // far future uses the POSIX rule from the TZif footer
        assert_eq!(timestamptz_out(timestamptz_in("2100-07-01 12:00").unwrap()), "2100-07-01 12:00:00+02");
        // adding a day across DST keeps the wall-clock time
        let t = timestamptz_in("2024-03-30 12:00").unwrap();
        let r = timestamptz_add(t, &Interval { months: 0, days: 1, micros: 0 }).unwrap();
        assert_eq!(timestamptz_out(r), "2024-03-31 12:00:00+02");
        assert!(parse_zone("Nowhere/City", false).is_none());
        assert_eq!(parse_zone("europe/madrid", false).unwrap().name(), "Europe/Madrid");
    }

    #[test]
    fn arithmetic() {
        let iv = |s: &str| interval_in(s).unwrap();
        assert_eq!(interval_out(&interval_mul(&iv("1 mon"), 1.5).unwrap()), "1 mon 15 days");
        assert_eq!(interval_out(&interval_div(&iv("1 day"), 3.0).unwrap()), "08:00:00");
        let a = timestamp_in("2024-01-31").unwrap();
        assert_eq!(timestamp_out(timestamp_add(a, &iv("1 mon")).unwrap()), "2024-02-29 00:00:00");
        let d = timestamp_diff(timestamp_in("2024-03-02 03:00").unwrap(), timestamp_in("2024-03-01").unwrap()).unwrap();
        assert_eq!(interval_out(&d), "1 day 03:00:00");
        let g = age(timestamp_in("2024-03-01").unwrap(), timestamp_in("2023-01-15").unwrap()).unwrap();
        assert_eq!(interval_out(&g), "1 year 1 mon 17 days");
        assert_eq!(interval_out(&justify_interval(&iv("1 mon -1 hour")).unwrap()), "29 days 23:00:00");
        assert_eq!(iv("1 mon").cmp_span(&iv("30 days")), Ordering::Equal);
    }
}
