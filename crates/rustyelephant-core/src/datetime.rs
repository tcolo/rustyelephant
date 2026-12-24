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
    /// interval_cmp_value(): months count as 30 days, days as 24 hours
    pub fn span(&self) -> i128 {
        self.months as i128 * 30 * USECS_PER_DAY as i128 + self.days as i128 * USECS_PER_DAY as i128 + self.micros as i128
    }
    pub fn cmp_span(&self, o: &Interval) -> Ordering {
        self.span().cmp(&o.span())
    }
}

fn bad_input(ty: &str, s: &str) -> PgError {
    PgError::new(code::INVALID_TEXT_REPRESENTATION, format!("invalid input syntax for type {ty}: \"{s}\""))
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
            while *i < b.len() && b[*i].is_ascii_alphabetic() {
                *i += 1;
            }
            if *i - start < 3 {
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
    let (sd, st) = date(&mut i)?;
    let (ed, et) = date(&mut i)?;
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

fn load_zone(name: &str) -> Option<Arc<ZoneData>> {
    if name.is_empty() || name.contains("..") || name.starts_with('/') || !name.chars().all(|c| c.is_ascii_alphanumeric() || "/_+-".contains(c)) {
        return None;
    }
    let mut cache = zone_cache().lock().unwrap_or_else(|e| e.into_inner());
    if let Some(z) = cache.get(name) {
        return z.clone();
    }
    let dir = std::env::var("TZDIR").unwrap_or_else(|_| "/usr/share/zoneinfo".into());
    // zone names are case-insensitive in PostgreSQL: try as given, then canonical case
    let z = std::fs::read(format!("{dir}/{name}")).ok().and_then(|d| parse_tzif(&d)).map(Arc::new);
    cache.insert(name.to_string(), z.clone());
    z
}

/// Canonical spelling of a zone name ("europe/madrid" -> "Europe/Madrid").
fn canonical_zone(name: &str) -> Option<String> {
    if load_zone(name).is_some() {
        return Some(name.to_string());
    }
    let dir = std::env::var("TZDIR").unwrap_or_else(|_| "/usr/share/zoneinfo".into());
    let mut path = String::new();
    for part in name.split('/') {
        let entries = std::fs::read_dir(format!("{dir}/{path}")).ok()?;
        let found = entries.filter_map(|e| e.ok()).map(|e| e.file_name().to_string_lossy().to_string()).find(|f| f.eq_ignore_ascii_case(part))?;
        if !path.is_empty() {
            path.push('/');
        }
        path.push_str(&found);
    }
    load_zone(&path).map(|_| path)
}

/// Abbreviations accepted in timestamp input (subset of the Default set).
pub(crate) fn abbrev(s: &str) -> Option<i32> {
    Some(match s.to_ascii_lowercase().as_str() {
        "utc" | "gmt" | "z" | "zulu" | "ut" => 0,
        "est" => -5 * 3600,
        "edt" => -4 * 3600,
        "cst" => -6 * 3600,
        "cdt" => -5 * 3600,
        "mst" => -7 * 3600,
        "mdt" => -6 * 3600,
        "pst" => -8 * 3600,
        "pdt" => -7 * 3600,
        "akst" => -9 * 3600,
        "akdt" => -8 * 3600,
        "hst" => -10 * 3600,
        "wet" => 0,
        "west" | "bst" => 3600,
        "cet" | "met" => 3600,
        "cest" | "mest" => 7200,
        "eet" => 7200,
        "eest" => 3 * 3600,
        "msk" => 3 * 3600,
        "ist" => 2 * 3600,
        "jst" | "kst" => 9 * 3600,
        "aest" => 10 * 3600,
        "aedt" => 11 * 3600,
        "nzst" => 12 * 3600,
        "nzdt" => 13 * 3600,
        _ => return None,
    })
}

/// Parse a zone given in data or AT TIME ZONE: zone name, abbreviation,
/// ISO offset ("+05:30", "-8"), or POSIX string ("EST5EDT", "<+02>-2").
pub fn parse_zone(s: &str, posix_numeric: bool) -> Option<Tz> {
    let t = s.trim();
    if let Some(o) = abbrev(t) {
        return Some(Tz::Fixed(o, t.to_uppercase()));
    }
    if let Some(off) = parse_offset(t) {
        let off = if posix_numeric { -off } else { off };
        return Some(Tz::Fixed(off, t.to_string()));
    }
    if let Some(name) = canonical_zone(t) {
        let z = load_zone(&name)?;
        return Some(Tz::Zone(name, z));
    }
    if let Some(r) = parse_posix(t) {
        return Some(Tz::Zone(t.to_string(), Arc::new(ZoneData { trans: vec![], idx: vec![], types: vec![], rule: Some(r) })));
    }
    None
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

/// TimeZone setting value -> zone (numeric strings are POSIX: west-positive).
pub fn zone_from_setting(s: &str) -> PgResult<Tz> {
    if s.eq_ignore_ascii_case("local") || s.eq_ignore_ascii_case("default") {
        return Ok(Tz::utc());
    }
    parse_zone(s, true).ok_or_else(|| PgError::new(code::INVALID_PARAMETER_VALUE, format!("invalid value for parameter \"TimeZone\": \"{s}\"")))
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
}

thread_local! {
    static CTX: RefCell<Ctx> = RefCell::new(Ctx { tz: Tz::utc(), txn_start: now_usecs(), stmt_start: now_usecs() });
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
// Output (DateStyle ISO, IntervalStyle postgres)
// ----------------------------------------------------------------------

fn fmt_year(y: i64) -> (String, bool) {
    if y <= 0 { (format!("{:04}", 1 - y), true) } else { (format!("{:04}", y), false) }
}

fn fmt_frac(usec: u32) -> String {
    if usec == 0 {
        return String::new();
    }
    let s = format!(".{:06}", usec);
    s.trim_end_matches('0').to_string()
}

pub fn date_out(d: i32) -> String {
    match d {
        DATE_NOBEGIN => "-infinity".into(),
        DATE_NOEND => "infinity".into(),
        _ => {
            let (y, m, dd) = civil_from_days(d as i64 + UNIX_TO_PG_DAYS);
            let (ys, bc) = fmt_year(y);
            format!("{ys}-{m:02}-{dd:02}{}", if bc { " BC" } else { "" })
        }
    }
}

pub fn time_out(t: i64) -> String {
    let h = t / USECS_PER_HOUR;
    let m = t % USECS_PER_HOUR / USECS_PER_MINUTE;
    let s = t % USECS_PER_MINUTE / USECS_PER_SEC;
    format!("{h:02}:{m:02}:{s:02}{}", fmt_frac((t % USECS_PER_SEC) as u32))
}

pub fn timestamp_out(t: i64) -> String {
    match t {
        TS_NOBEGIN => "-infinity".into(),
        TS_NOEND => "infinity".into(),
        _ => {
            let tm = Tm::from_pg_usecs(t);
            let (ys, bc) = fmt_year(tm.year);
            format!(
                "{ys}-{:02}-{:02} {:02}:{:02}:{:02}{}{}",
                tm.mon,
                tm.mday,
                tm.hour,
                tm.min,
                tm.sec,
                fmt_frac(tm.usec),
                if bc { " BC" } else { "" }
            )
        }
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
    match t {
        TS_NOBEGIN => "-infinity".into(),
        TS_NOEND => "infinity".into(),
        _ => {
            let (local, off, _) = tz_to_local(t, &session_tz());
            let s = timestamp_out(local);
            match s.strip_suffix(" BC") {
                Some(base) => format!("{base}{} BC", fmt_offset(off)),
                None => format!("{s}{}", fmt_offset(off)),
            }
        }
    }
}

/// EncodeInterval(), IntervalStyle = postgres
pub fn interval_out(iv: &Interval) -> String {
    let year = iv.months / 12;
    let mon = iv.months % 12;
    let mut out = String::new();
    let mut is_zero = true;
    let mut is_before = false;
    let mut part = |v: i64, unit: &str, out: &mut String| {
        if v == 0 {
            return;
        }
        out.push_str(&format!(
            "{}{}{} {}{}",
            if !is_zero { " " } else { "" },
            if is_before && v > 0 { "+" } else { "" },
            v,
            unit,
            if v != 1 { "s" } else { "" }
        ));
        is_before = v < 0;
        is_zero = false;
    };
    part(year as i64, "year", &mut out);
    part(mon as i64, "mon", &mut out);
    part(iv.days as i64, "day", &mut out);
    let t = iv.micros;
    let hour = t / USECS_PER_HOUR;
    let min = t % USECS_PER_HOUR / USECS_PER_MINUTE;
    let sec = t % USECS_PER_MINUTE / USECS_PER_SEC;
    let fsec = t % USECS_PER_SEC;
    if is_zero || t != 0 {
        let minus = t < 0;
        out.push_str(&format!(
            "{}{}{:02}:{:02}:{:02}{}",
            if is_zero { "" } else { " " },
            if minus { "-" } else if is_before { "+" } else { "" },
            hour.abs(),
            min.abs(),
            sec.abs(),
            fmt_frac(fsec.unsigned_abs() as u32)
        ));
    }
    out
}

// ----------------------------------------------------------------------
// Input (a practical subset of DecodeDateTime / DecodeInterval)
// ----------------------------------------------------------------------

const MONTHS: [&str; 12] = ["jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec"];
const MONTH_NAMES: [&str; 12] = ["January", "February", "March", "April", "May", "June", "July", "August", "September", "October", "November", "December"];
const DAY_NAMES: [&str; 7] = ["Sunday", "Monday", "Tuesday", "Wednesday", "Thursday", "Friday", "Saturday"];

fn month_from_name(s: &str) -> Option<u32> {
    let l = s.to_ascii_lowercase();
    if l.len() < 3 {
        return None;
    }
    MONTHS.iter().position(|m| l.starts_with(m) && MONTH_NAMES.iter().any(|full| full.to_ascii_lowercase().starts_with(&l))).map(|p| p as u32 + 1)
}

fn is_weekday(s: &str) -> bool {
    let l = s.to_ascii_lowercase();
    l.len() >= 3 && DAY_NAMES.iter().any(|d| d.to_ascii_lowercase().starts_with(&l))
}

/// Parsed date/time input.
#[derive(Debug, Default)]
struct Parsed {
    date: Option<(i64, u32, u32)>,
    time: Option<(u32, u32, u32, u32)>,
    zone: Option<Tz>,
    special: Option<&'static str>,
    bc: bool,
}

fn parse_time_part(s: &str) -> Option<(u32, u32, u32, u32)> {
    let p: Vec<&str> = s.split(':').collect();
    if p.len() < 2 || p.len() > 3 {
        return None;
    }
    let h: u32 = p[0].parse().ok()?;
    let m: u32 = p[1].parse().ok()?;
    let (sec, usec) = if p.len() == 3 {
        let (si, sf) = p[2].split_once('.').unwrap_or((p[2], ""));
        let sec: u32 = si.parse().ok()?;
        let frac = if sf.is_empty() {
            0
        } else {
            if !sf.chars().all(|c| c.is_ascii_digit()) {
                return None;
            }
            // round to microseconds
            let digits: String = sf.chars().chain("0000000".chars()).take(7).collect();
            let v: u64 = digits.parse().ok()?;
            ((v + 5) / 10) as u32
        };
        (sec, frac)
    } else {
        (0, 0)
    };
    if m > 59 || sec > 60 || h > 24 || (h == 24 && (m > 0 || sec > 0 || usec > 0)) {
        return None;
    }
    Some((h, m, sec, usec))
}

/// Parse, distinguishing malformed input (Err(false)) from well-formed
/// input with field values out of range (Err(true)).
fn parse_checked(input: &str, want_zone: bool) -> Result<Parsed, bool> {
    match parse_datetime(input, want_zone) {
        Some(p) => Ok(p),
        None => Err(parse_datetime_unchecked(input, want_zone)),
    }
}

fn parse_datetime_unchecked(input: &str, want_zone: bool) -> bool {
    RANGE_CHECK.with(|c| c.set(false));
    let ok = parse_datetime(input, want_zone).is_some();
    RANGE_CHECK.with(|c| c.set(true));
    ok
}

thread_local! {
    static RANGE_CHECK: std::cell::Cell<bool> = const { std::cell::Cell::new(true) };
}

fn field_range(s: &str) -> PgError {
    PgError::new("22008", format!("date/time field value out of range: \"{s}\""))
}

fn parse_datetime(input: &str, want_zone: bool) -> Option<Parsed> {
    let s = input.trim();
    let mut p = Parsed::default();
    let lower = s.to_ascii_lowercase();
    p.special = match lower.as_str() {
        "now" => Some("now"),
        "today" => Some("today"),
        "tomorrow" => Some("tomorrow"),
        "yesterday" => Some("yesterday"),
        "epoch" => Some("epoch"),
        "infinity" | "+infinity" => Some("infinity"),
        "-infinity" => Some("-infinity"),
        "allballs" => Some("allballs"),
        _ => None,
    };
    if p.special.is_some() {
        return Some(p);
    }
    // split ISO 'T' between date and time, then tokenize
    let mut fields: Vec<String> = Vec::new();
    for w in s.split_whitespace() {
        let w = w.trim_end_matches(',');
        if let Some((d, t)) = w.split_once(['T', 't']) {
            if d.len() >= 8 && d.chars().next().is_some_and(|c| c.is_ascii_digit()) && t.chars().next().is_some_and(|c| c.is_ascii_digit()) {
                fields.push(d.to_string());
                fields.push(t.to_string());
                continue;
            }
        }
        fields.push(w.to_string());
    }
    let mut i = 0;
    let mut pending_month: Option<u32> = None;
    let mut nums: Vec<i64> = Vec::new();
    while i < fields.len() {
        let f = fields[i].clone();
        let fl = f.to_ascii_lowercase();
        i += 1;
        if fl == "bc" {
            p.bc = true;
            continue;
        }
        if fl == "ad" || fl == "at" || is_weekday(&f) {
            continue;
        }
        if fl == "am" || fl == "pm" || fl == "a.m." || fl == "p.m." {
            let (h, m, sec, us) = p.time?;
            if h == 0 || h > 12 {
                return None;
            }
            let h = if fl.starts_with('p') { if h == 12 { 12 } else { h + 12 } } else if h == 12 { 0 } else { h };
            p.time = Some((h, m, sec, us));
            continue;
        }
        // date forms
        if p.date.is_none() {
            if let Some(d) = parse_date_token(&f) {
                p.date = Some(d);
                continue;
            }
            if let Some(m) = month_from_name(&f) {
                pending_month = Some(m);
                continue;
            }
        }
        // time with optional attached zone: 10:00:00+02, 10:00Z
        if f.contains(':') && f.chars().next().is_some_and(|c| c.is_ascii_digit()) && p.time.is_none() {
            let cut = f.find(['+', '-', 'z', 'Z']).unwrap_or(f.len());
            p.time = Some(parse_time_part(&f[..cut])?);
            if cut < f.len() {
                p.zone = Some(parse_zone(&f[cut..], false)?);
            }
            continue;
        }
        if f.chars().all(|c| c.is_ascii_digit()) && (pending_month.is_some() || !nums.is_empty() || f.len() <= 4) && p.date.is_none() {
            nums.push(f.parse().ok()?);
            if let Some(m) = pending_month {
                if nums.len() == 2 {
                    // Mon DD YYYY / DD Mon YYYY
                    let (a, b) = (nums[0], nums[1]);
                    let (d, y) = if a > 31 { (b, a) } else { (a, b) };
                    p.date = Some((y, m, d as u32));
                    pending_month = None;
                    nums.clear();
                }
            }
            continue;
        }
        // zone
        if want_zone || p.zone.is_none() {
            if let Some(z) = parse_zone(&f, false) {
                p.zone = Some(z);
                continue;
            }
        }
        return None;
    }
    if pending_month.is_some() || !nums.is_empty() {
        return None;
    }
    if let Some((y, m, d)) = p.date {
        if p.bc {
            if y <= 0 {
                return None;
            }
            p.date = Some((1 - y, m, d));
        }
        let (y2, _, _) = p.date.unwrap();
        let range_ok = (1..=12).contains(&m) && d >= 1 && d <= days_in_month(y2, m.clamp(1, 12));
        if !range_ok && RANGE_CHECK.with(|c| c.get()) {
            return None;
        }
    }
    Some(p)
}

/// YYYY-MM-DD, YYYY/MM/DD, MM/DD/YYYY (MDY), DD.MM.YYYY, YYYYMMDD, YYYY-Mon-DD
fn parse_date_token(f: &str) -> Option<(i64, u32, u32)> {
    if f.len() == 8 && f.chars().all(|c| c.is_ascii_digit()) {
        return Some((f[..4].parse().ok()?, f[4..6].parse().ok()?, f[6..].parse().ok()?));
    }
    let sep = f.chars().find(|c| matches!(c, '-' | '/' | '.'))?;
    let parts: Vec<&str> = f.split(sep).collect();
    if parts.len() != 3 || parts.iter().any(|x| x.is_empty()) {
        return None;
    }
    let num = |x: &str| x.parse::<i64>().ok();
    if let Some(m) = month_from_name(parts[1]) {
        let (a, c) = (num(parts[0])?, num(parts[2])?);
        return Some(if parts[0].len() >= 3 { (a, m, c as u32) } else { (c, m, a as u32) });
    }
    let (a, b, c) = (num(parts[0])?, num(parts[1])?, num(parts[2])?);
    if parts[0].len() >= 3 {
        Some((a, b as u32, c as u32))
    } else if sep == '.' {
        Some((c, b as u32, a as u32)) // DMY with dots
    } else {
        Some((c, a as u32, b as u32)) // MDY
    }
}

fn special_ts(sp: &str, tz: &Tz) -> i64 {
    let now = ctx().txn_start;
    let today = |plus: i64| {
        let (local, _, _) = tz_to_local(now, tz);
        let day = local.div_euclid(USECS_PER_DAY) + plus;
        local_to_tz(day * USECS_PER_DAY, tz)
    };
    match sp {
        "now" => now,
        "today" => today(0),
        "tomorrow" => today(1),
        "yesterday" => today(-1),
        "epoch" => -UNIX_TO_PG_USECS,
        "infinity" => TS_NOEND,
        _ => TS_NOBEGIN,
    }
}

pub fn timestamptz_in(s: &str) -> PgResult<i64> {
    let p = parse_checked(s, true).map_err(|range| if range { field_range(s) } else { bad_input("timestamp with time zone", s) })?;
    let tz = session_tz();
    if let Some(sp) = p.special {
        if sp == "allballs" {
            return Err(bad_input("timestamp with time zone", s));
        }
        return Ok(special_ts(sp, &tz));
    }
    let (y, m, d) = p.date.ok_or_else(|| bad_input("timestamp with time zone", s))?;
    let (h, mi, sec, us) = p.time.unwrap_or((0, 0, 0, 0));
    let tm = Tm { year: y, mon: m, mday: d, hour: h, min: mi, sec, usec: us };
    let local = tm.to_pg_usecs().ok_or_else(|| out_of_range("timestamp"))?;
    let t = match &p.zone {
        Some(z) => local_to_tz(local, z),
        None => local_to_tz(local, &tz),
    };
    if !ts_in_range(t) {
        return Err(PgError::new("22008", format!("timestamp out of range: \"{s}\"")));
    }
    Ok(t)
}

pub fn timestamp_in(s: &str) -> PgResult<i64> {
    let p = parse_checked(s, false).map_err(|range| if range { field_range(s) } else { bad_input("timestamp", s) })?;
    if let Some(sp) = p.special {
        if sp == "allballs" {
            return Err(bad_input("timestamp", s));
        }
        let tz = session_tz();
        let t = special_ts(sp, &tz);
        return Ok(if matches!(sp, "infinity" | "-infinity" | "epoch") { t } else { tz_to_local(t, &tz).0 });
    }
    let (y, m, d) = p.date.ok_or_else(|| bad_input("timestamp", s))?;
    let (h, mi, sec, us) = p.time.unwrap_or((0, 0, 0, 0));
    // a zone in timestamp-without-zone input is ignored, as in PostgreSQL
    let t = Tm { year: y, mon: m, mday: d, hour: h, min: mi, sec, usec: us }.to_pg_usecs().ok_or_else(|| out_of_range("timestamp"))?;
    if !ts_in_range(t) {
        return Err(PgError::new("22008", format!("timestamp out of range: \"{s}\"")));
    }
    Ok(t)
}

pub fn date_in(s: &str) -> PgResult<i32> {
    let p = parse_checked(s, false).map_err(|range| if range { field_range(s) } else { bad_input("date", s) })?;
    if let Some(sp) = p.special {
        return match sp {
            "infinity" => Ok(DATE_NOEND),
            "-infinity" => Ok(DATE_NOBEGIN),
            "epoch" => Ok(-(UNIX_TO_PG_DAYS as i32)),
            "now" | "today" | "tomorrow" | "yesterday" => {
                let tz = session_tz();
                Ok(tz_to_local(special_ts(sp, &tz), &tz).0.div_euclid(USECS_PER_DAY) as i32)
            }
            _ => Err(bad_input("date", s)),
        };
    }
    if p.time.is_some_and(|t| t != (0, 0, 0, 0)) && p.date.is_none() {
        return Err(bad_input("date", s));
    }
    let (y, m, d) = p.date.ok_or_else(|| bad_input("date", s))?;
    let days = days_from_civil(y, m, d) - UNIX_TO_PG_DAYS;
    i32::try_from(days).map_err(|_| PgError::new("22008", format!("date out of range: \"{s}\"")))
}

pub fn time_in(s: &str) -> PgResult<i64> {
    let t = s.trim();
    if t.eq_ignore_ascii_case("allballs") {
        return Ok(0);
    }
    if t.eq_ignore_ascii_case("now") {
        let tz = session_tz();
        return Ok(tz_to_local(ctx().txn_start, &tz).0.rem_euclid(USECS_PER_DAY));
    }
    let p = parse_datetime(t, false).ok_or_else(|| bad_input("time without time zone", s))?;
    let (h, m, sec, us) = p.time.ok_or_else(|| bad_input("time without time zone", s))?;
    let v = h as i64 * USECS_PER_HOUR + m as i64 * USECS_PER_MINUTE + sec as i64 * USECS_PER_SEC + us as i64;
    if v > USECS_PER_DAY {
        return Err(PgError::new("22008", format!("date/time field value out of range: \"{s}\"")));
    }
    Ok(v)
}

/// DecodeInterval / DecodeISO8601Interval (postgres, SQL and ISO 8601 forms)
pub fn interval_in(s: &str) -> PgResult<Interval> {
    let bad = || bad_input("interval", s);
    let t = s.trim();
    if t.starts_with(['P', 'p']) && t.len() > 1 {
        return iso_interval(&t[1..]).ok_or_else(bad);
    }
    let t = t.strip_prefix('@').unwrap_or(t).trim();
    let mut months: f64 = 0.0;
    let mut days: f64 = 0.0;
    let mut micros: f64 = 0.0;
    let mut ago = false;
    let toks: Vec<&str> = t.split_whitespace().collect();
    if toks.is_empty() {
        return Err(bad());
    }
    let mut i = 0;
    let mut any = false;
    while i < toks.len() {
        let tk = toks[i];
        i += 1;
        if tk.eq_ignore_ascii_case("ago") {
            ago = true;
            continue;
        }
        // hh:mm[:ss[.f]] with optional sign
        if tk.contains(':') {
            let (sign, body) = match tk.as_bytes()[0] {
                b'-' => (-1.0, &tk[1..]),
                b'+' => (1.0, &tk[1..]),
                _ => (1.0, tk),
            };
            let p: Vec<&str> = body.split(':').collect();
            if p.len() < 2 || p.len() > 3 {
                return Err(bad());
            }
            let h: f64 = p[0].parse().map_err(|_| bad())?;
            let m: f64 = p[1].parse().map_err(|_| bad())?;
            let sec: f64 = if p.len() == 3 { p[2].parse().map_err(|_| bad())? } else { 0.0 };
            if m >= 60.0 || sec >= 60.0 {
                return Err(PgError::new("22015", format!("interval field value out of range: \"{s}\"")));
            }
            micros += sign * (h * USECS_PER_HOUR as f64 + m * USECS_PER_MINUTE as f64 + sec * USECS_PER_SEC as f64);
            any = true;
            continue;
        }
        // number [unit] (unit may be attached: "1day", "3h")
        let split = tk.find(|c: char| c.is_ascii_alphabetic()).unwrap_or(tk.len());
        let (num_s, mut unit) = (&tk[..split], tk[split..].to_string());
        let v: f64 = num_s.parse().map_err(|_| bad())?;
        if unit.is_empty() {
            match toks.get(i) {
                Some(u) if u.chars().all(|c| c.is_ascii_alphabetic()) && !u.eq_ignore_ascii_case("ago") => {
                    unit = u.to_string();
                    i += 1;
                }
                // a bare number means seconds
                _ => unit = "second".into(),
            }
        }
        let u = unit.to_ascii_lowercase();
        let u = u.as_str();
        match u {
            "microsecond" | "microseconds" | "us" | "usec" | "usecs" | "useconds" => micros += v,
            "millisecond" | "milliseconds" | "ms" | "msec" | "msecs" | "mseconds" => micros += v * 1000.0,
            "second" | "seconds" | "s" | "sec" | "secs" => micros += v * USECS_PER_SEC as f64,
            "minute" | "minutes" | "m" | "min" | "mins" => micros += v * USECS_PER_MINUTE as f64,
            "hour" | "hours" | "h" | "hr" | "hrs" => micros += v * USECS_PER_HOUR as f64,
            "day" | "days" | "d" => {
                days += v.trunc();
                micros += v.fract() * USECS_PER_DAY as f64;
            }
            "week" | "weeks" | "w" => {
                let dd = v * 7.0;
                days += dd.trunc();
                micros += dd.fract() * USECS_PER_DAY as f64;
            }
            "month" | "months" | "mon" | "mons" => {
                months += v.trunc();
                let dd = v.fract() * 30.0;
                days += dd.trunc();
                micros += dd.fract() * USECS_PER_DAY as f64;
            }
            "year" | "years" | "y" | "yr" | "yrs" => months += (v * 12.0).trunc(),
            "decade" | "decades" => months += (v * 120.0).trunc(),
            "century" | "centuries" => months += (v * 1200.0).trunc(),
            "millennium" | "millennia" | "millenniums" => months += (v * 12000.0).trunc(),
            _ => return Err(bad()),
        }
        any = true;
    }
    if !any {
        return Err(bad());
    }
    let mut iv = Interval { months: months as i32, days: days as i32, micros: micros.round() as i64 };
    if ago {
        iv = interval_neg(&iv);
    }
    Ok(iv)
}

fn iso_interval(s: &str) -> Option<Interval> {
    let (date, time) = match s.split_once(['T', 't']) {
        Some((d, t)) => (d, Some(t)),
        None => (s, None),
    };
    let mut iv = Interval::default();
    let mut num = String::new();
    for c in date.chars() {
        if c.is_ascii_digit() || c == '.' || c == '-' {
            num.push(c);
            continue;
        }
        let v: f64 = num.parse().ok()?;
        num.clear();
        match c.to_ascii_uppercase() {
            'Y' => iv.months += (v * 12.0) as i32,
            'M' => iv.months += v as i32,
            'W' => iv.days += (v * 7.0) as i32,
            'D' => iv.days += v as i32,
            _ => return None,
        }
    }
    if !num.is_empty() {
        return None;
    }
    if let Some(t) = time {
        for c in t.chars() {
            if c.is_ascii_digit() || c == '.' || c == '-' {
                num.push(c);
                continue;
            }
            let v: f64 = num.parse().ok()?;
            num.clear();
            iv.micros += match c.to_ascii_uppercase() {
                'H' => (v * USECS_PER_HOUR as f64) as i64,
                'M' => (v * USECS_PER_MINUTE as f64) as i64,
                'S' => (v * USECS_PER_SEC as f64).round() as i64,
                _ => return None,
            };
        }
    }
    Some(iv)
}

// ----------------------------------------------------------------------
// Arithmetic (timestamp.c / date.c)
// ----------------------------------------------------------------------

pub fn interval_neg(a: &Interval) -> Interval {
    Interval { months: -a.months, days: -a.days, micros: -a.micros }
}

pub fn interval_add(a: &Interval, b: &Interval) -> PgResult<Interval> {
    Ok(Interval {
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
    if f.is_nan() {
        return Err(out_of_range("interval"));
    }
    let months = (a.months as f64 * f).trunc();
    let days = (a.days as f64 * f).trunc();
    let mut month_rem_days = (a.months as f64 * f - months) * 30.0;
    month_rem_days = tsround(month_rem_days);
    let mut sec_rem = (a.days as f64 * f - days + month_rem_days - month_rem_days.trunc()) * 86400.0;
    sec_rem = tsround(sec_rem);
    let mut days = days;
    if sec_rem.abs() >= 86400.0 {
        days += (sec_rem / 86400.0).trunc();
        sec_rem -= (sec_rem / 86400.0).trunc() * 86400.0;
    }
    days += month_rem_days.trunc();
    let micros = (a.micros as f64 * f + sec_rem * 1e6).round_ties_even();
    if months.abs() > i32::MAX as f64 || days.abs() > i32::MAX as f64 || micros.abs() > 9.2e18 {
        return Err(out_of_range("interval"));
    }
    Ok(Interval { months: months as i32, days: days as i32, micros: micros as i64 })
}

pub fn interval_div(a: &Interval, f: f64) -> PgResult<Interval> {
    if f == 0.0 {
        return Err(PgError::new(code::DIVISION_BY_ZERO, "division by zero"));
    }
    let months = (a.months as f64 / f).trunc();
    let days = (a.days as f64 / f).trunc();
    let mut month_rem_days = (a.months as f64 / f - months) * 30.0;
    month_rem_days = tsround(month_rem_days);
    let mut sec_rem = (a.days as f64 / f - days + month_rem_days - month_rem_days.trunc()) * 86400.0;
    sec_rem = tsround(sec_rem);
    let mut days = days;
    if sec_rem.abs() >= 86400.0 {
        days += (sec_rem / 86400.0).trunc();
        sec_rem -= (sec_rem / 86400.0).trunc() * 86400.0;
    }
    days += month_rem_days.trunc();
    let micros = (a.micros as f64 / f + sec_rem * 1e6).round_ties_even();
    Ok(Interval { months: months as i32, days: days as i32, micros: micros as i64 })
}

/// interval_justify_hours()
pub fn justify_hours(a: &Interval) -> Interval {
    let mut r = *a;
    let whole = r.micros / USECS_PER_DAY;
    r.micros -= whole * USECS_PER_DAY;
    r.days += whole as i32;
    if r.days > 0 && r.micros < 0 {
        r.micros += USECS_PER_DAY;
        r.days -= 1;
    } else if r.days < 0 && r.micros > 0 {
        r.micros -= USECS_PER_DAY;
        r.days += 1;
    }
    r
}

pub fn justify_days(a: &Interval) -> Interval {
    let mut r = *a;
    let whole = r.days / 30;
    r.days -= whole * 30;
    r.months += whole;
    if r.months > 0 && r.days < 0 {
        r.days += 30;
        r.months -= 1;
    } else if r.months < 0 && r.days > 0 {
        r.days -= 30;
        r.months += 1;
    }
    r
}

pub fn justify_interval(a: &Interval) -> Interval {
    let mut r = *a;
    let whole_days = r.micros / USECS_PER_DAY;
    r.micros -= whole_days * USECS_PER_DAY;
    r.days += whole_days as i32;
    let whole_months = r.days / 30;
    r.days -= whole_months * 30;
    r.months += whole_months;
    if r.months > 0 && (r.days < 0 || (r.days == 0 && r.micros < 0)) {
        r.days += 30;
        r.months -= 1;
    } else if r.months < 0 && (r.days > 0 || (r.days == 0 && r.micros > 0)) {
        r.days -= 30;
        r.months += 1;
    }
    if r.days > 0 && r.micros < 0 {
        r.micros += USECS_PER_DAY;
        r.days -= 1;
    } else if r.days < 0 && r.micros > 0 {
        r.micros -= USECS_PER_DAY;
        r.days += 1;
    }
    r
}

/// Add months and days in local time (clamping the day to the month's end).
fn add_months_days(local: i64, months: i32, days: i32) -> PgResult<i64> {
    let mut tm = Tm::from_pg_usecs(local);
    if months != 0 {
        let total = tm.year * 12 + (tm.mon as i64 - 1) + months as i64;
        tm.year = total.div_euclid(12);
        tm.mon = (total.rem_euclid(12) + 1) as u32;
        tm.mday = tm.mday.min(days_in_month(tm.year, tm.mon));
    }
    let t = tm.to_pg_usecs().ok_or_else(|| out_of_range("timestamp"))?;
    t.checked_add(days as i64 * USECS_PER_DAY).ok_or_else(|| out_of_range("timestamp"))
}

/// timestamp_pl_interval()
pub fn timestamp_add(t: i64, iv: &Interval) -> PgResult<i64> {
    if t == TS_NOBEGIN || t == TS_NOEND {
        return Ok(t);
    }
    let r = add_months_days(t, iv.months, iv.days)?.checked_add(iv.micros).ok_or_else(|| out_of_range("timestamp"))?;
    if !ts_in_range(r) {
        return Err(out_of_range("timestamp"));
    }
    Ok(r)
}

/// timestamptz_pl_interval(): months/days in local time of the session zone
pub fn timestamptz_add(t: i64, iv: &Interval) -> PgResult<i64> {
    if t == TS_NOBEGIN || t == TS_NOEND {
        return Ok(t);
    }
    let tz = session_tz();
    let mut r = t;
    if iv.months != 0 || iv.days != 0 {
        let (local, _, _) = tz_to_local(t, &tz);
        r = local_to_tz(add_months_days(local, iv.months, iv.days)?, &tz);
    }
    let r = r.checked_add(iv.micros).ok_or_else(|| out_of_range("timestamp"))?;
    if !ts_in_range(r) {
        return Err(out_of_range("timestamp"));
    }
    Ok(r)
}

/// timestamp_mi(): difference with whole days split out
pub fn timestamp_diff(a: i64, b: i64) -> PgResult<Interval> {
    if [a, b].iter().any(|x| *x == TS_NOBEGIN || *x == TS_NOEND) {
        return Err(PgError::new("22008", "cannot subtract infinite timestamps"));
    }
    let d = a.checked_sub(b).ok_or_else(|| out_of_range("interval"))?;
    Ok(justify_hours(&Interval { months: 0, days: 0, micros: d }))
}

/// age(): field-wise difference with borrowing (timestamp_age())
pub fn age(a: i64, b: i64) -> PgResult<Interval> {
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
        iv = interval_neg(&iv);
    }
    Ok(iv)
}

// ----------------------------------------------------------------------
// date_trunc / extract
// ----------------------------------------------------------------------

/// Normalize a field name (with aliases and plurals).
pub fn field_name(s: &str) -> Option<&'static str> {
    Some(match s.to_ascii_lowercase().trim() {
        "microsecond" | "microseconds" | "us" | "usec" | "usecs" | "useconds" => "microseconds",
        "millisecond" | "milliseconds" | "ms" | "msec" | "msecs" | "mseconds" => "milliseconds",
        "second" | "seconds" | "s" | "sec" | "secs" => "second",
        "minute" | "minutes" | "m" | "min" | "mins" => "minute",
        "hour" | "hours" | "h" | "hr" | "hrs" => "hour",
        "day" | "days" | "d" => "day",
        "week" | "weeks" | "w" => "week",
        "month" | "months" | "mon" | "mons" => "month",
        "quarter" | "qtr" => "quarter",
        "year" | "years" | "y" | "yr" | "yrs" => "year",
        "decade" | "decades" => "decade",
        "century" | "centuries" => "century",
        "millennium" | "millennia" | "millenniums" => "millennium",
        "epoch" => "epoch",
        "dow" => "dow",
        "doy" => "doy",
        "isodow" => "isodow",
        "isoyear" => "isoyear",
        "julian" => "julian",
        "timezone" => "timezone",
        "timezone_hour" => "timezone_hour",
        "timezone_minute" => "timezone_minute",
        _ => return None,
    })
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
        "isoyear" => Field::Int(iso_week(days).0),
        "julian" => {
            let frac = local.rem_euclid(USECS_PER_DAY);
            if frac == 0 {
                Field::Int(days + 2440588)
            } else {
                Field::Scaled((days + 2440588) as i128 * USECS_PER_DAY as i128 + frac as i128, 0).julian()
            }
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

impl Field {
    fn julian(self) -> Field {
        // julian day with fraction: value / USECS_PER_DAY, shown with many digits
        match self {
            Field::Scaled(v, _) => Field::Scaled(v * 1_000_000_000_000 / USECS_PER_DAY as i128, 12),
            x => x,
        }
    }
}

pub fn interval_field(f: &str, iv: &Interval) -> PgResult<Field> {
    let name = field_name(f).ok_or_else(|| PgError::new(code::INVALID_PARAMETER_VALUE, format!("unit \"{f}\" not recognized for type interval")))?;
    let t = iv.micros;
    Ok(match name {
        "microseconds" => Field::Int(t % USECS_PER_MINUTE),
        "milliseconds" => Field::Scaled((t % USECS_PER_MINUTE) as i128, 3),
        "second" => Field::Scaled((t % USECS_PER_MINUTE) as i128, 6),
        "minute" => Field::Int(t % USECS_PER_HOUR / USECS_PER_MINUTE),
        "hour" => Field::Int(t / USECS_PER_HOUR),
        "day" => Field::Int(iv.days as i64),
        "month" => Field::Int((iv.months % 12) as i64),
        "quarter" => Field::Int(((iv.months % 12) / 3 + 1) as i64),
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
        set_ctx(Ctx { tz: Tz::utc(), txn_start: 0, stmt_start: 0 });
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
        set_ctx(Ctx { tz: madrid.clone(), txn_start: 0, stmt_start: 0 });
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
        assert_eq!(interval_out(&justify_interval(&iv("1 mon -1 hour"))), "29 days 23:00:00");
        assert_eq!(iv("1 mon").cmp_span(&iv("30 days")), Ordering::Equal);
    }
}
