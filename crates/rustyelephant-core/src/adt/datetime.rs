//! Port of src/backend/utils/adt/datetime.c (PostgreSQL 19.0): how dates,
//! times and intervals are read and written, with DateStyle and
//! IntervalStyle. The *_in and *_out functions of date.c and timestamp.c
//! that use it are in ../datetime.rs.
//!
//! As in PostgreSQL, offsets (`tz`) are in seconds west of UTC here.
//!
//! Portions Copyright (c) 1996-2026, PostgreSQL Global Development Group
//! Portions Copyright (c) 1994, Regents of the University of California

use super::formatting_dch::{date2j, j2date};
use super::tznames::{self, Abbrev};
use crate::datetime::{session_tz, tzset, Tz};
use crate::error::{code, PgError};

const USECS_PER_SEC: i64 = 1_000_000;
const USECS_PER_MINUTE: i64 = 60 * USECS_PER_SEC;
const USECS_PER_HOUR: i64 = 60 * USECS_PER_MINUTE;
pub const USECS_PER_DAY: i64 = 24 * USECS_PER_HOUR;
const MAXDATEFIELDS: usize = 25;
const TOKMAXLEN: usize = 10;
const MAX_TZDISP_HOUR: i64 = 15;

/// The styles of DateStyle; Xsd is what JSON and XML use
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub enum DateStyle {
    #[default]
    Iso,
    Postgres,
    Sql,
    German,
    Xsd,
}

/// DateOrder
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub enum DateOrder {
    Ymd,
    Dmy,
    #[default]
    Mdy,
}

#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub enum IntervalStyle {
    #[default]
    Postgres,
    PostgresVerbose,
    SqlStandard,
    Iso8601,
}

/// DTERR_*: what is wrong with an input
#[derive(Debug, Clone, PartialEq)]
pub enum DtErr {
    BadFormat,
    FieldOverflow,
    MdFieldOverflow,
    IntervalOverflow,
    TzDispOverflow,
    BadTimezone(String),
}
use DtErr::*;

type Dt<X> = Result<X, DtErr>;

/// DateTimeParseError()
pub fn parse_error(e: DtErr, input: &str, datatype: &str) -> PgError {
    let field = || PgError::new("22008", format!("date/time field value out of range: \"{input}\""));
    match e {
        FieldOverflow => field(),
        MdFieldOverflow => field().with_hint("Perhaps you need a different \"DateStyle\" setting."),
        IntervalOverflow => PgError::new("22015", format!("interval field value out of range: \"{input}\"")),
        TzDispOverflow => PgError::new("22009", format!("time zone displacement out of range: \"{input}\"")),
        BadTimezone(z) => PgError::new(code::INVALID_PARAMETER_VALUE, format!("time zone \"{z}\" not recognized")),
        BadFormat => PgError::new("22007", format!("invalid input syntax for type {datatype}: \"{input}\"")),
    }
}

/// The types of tokens; their numbers are bits of the field masks
#[derive(Debug, Clone, Copy, PartialEq)]
enum T {
    Reserv = 0,
    Month = 1,
    Year = 2,
    Day = 3,
    Tz = 5,
    Dtz = 6,
    DynTz = 7,
    Ignore = 8,
    AmPm = 9,
    Hour = 10,
    Minute = 11,
    Second = 12,
    Millisecond = 13,
    Microsecond = 14,
    Doy = 15,
    Dow = 16,
    Units = 17,
    AdBc = 18,
    Ago = 19,
    IsoTime = 23,
    Week = 24,
    Decade = 25,
    Century = 26,
    Millennium = 27,
    DtzMod = 28,
    Unknown = 31,
}

/// DTK_M()
const fn m(t: T) -> u32 {
    1 << t as u32
}
const DTK_ALL_SECS_M: u32 = m(T::Second) | m(T::Millisecond) | m(T::Microsecond);
const DTK_DATE_M: u32 = m(T::Year) | m(T::Month) | m(T::Day);
const DTK_TIME_M: u32 = m(T::Hour) | m(T::Minute) | DTK_ALL_SECS_M;

/// INTERVAL_MASK() of the fields in an interval's typmod
pub const INTERVAL_MONTH: u32 = m(T::Month);
pub const INTERVAL_YEAR: u32 = m(T::Year);
pub const INTERVAL_DAY: u32 = m(T::Day);
pub const INTERVAL_HOUR: u32 = m(T::Hour);
pub const INTERVAL_MINUTE: u32 = m(T::Minute);
pub const INTERVAL_SECOND: u32 = m(T::Second);
pub const INTERVAL_FULL_RANGE: u32 = 0x7FFF;

const DTK_CENTURY: i32 = 27;
const DTK_DAY: i32 = 21;
const DTK_DECADE: i32 = 26;
const DTK_DOW: i32 = 32;
const DTK_DOY: i32 = 33;
const DTK_EARLY: i32 = 9;
const DTK_EPOCH: i32 = 11;
const DTK_HOUR: i32 = 20;
const DTK_ISODOW: i32 = 37;
const DTK_ISOYEAR: i32 = 36;
const DTK_JULIAN: i32 = 31;
const DTK_LATE: i32 = 10;
const DTK_MICROSEC: i32 = 30;
const DTK_MILLENNIUM: i32 = 28;
const DTK_MILLISEC: i32 = 29;
const DTK_MINUTE: i32 = 19;
const DTK_MONTH: i32 = 23;
const DTK_NOW: i32 = 12;
const DTK_QUARTER: i32 = 24;
const DTK_SECOND: i32 = 18;
const DTK_TIME: i32 = 3;
const DTK_TODAY: i32 = 14;
const DTK_TOMORROW: i32 = 15;
const DTK_TZ: i32 = 4;
const DTK_TZ_HOUR: i32 = 34;
const DTK_TZ_MINUTE: i32 = 35;
const DTK_WEEK: i32 = 22;
const DTK_YEAR: i32 = 25;
const DTK_YESTERDAY: i32 = 13;
const DTK_ZULU: i32 = 16;

const AD: i32 = 0;
const BC: i32 = 1;
const AM: i32 = 0;
const PM: i32 = 1;
const HR24: i32 = 2;

#[rustfmt::skip]
static DATE_TOKENS: &[(&str, T, i32)] = &[
    ("+infinity", T::Reserv, DTK_LATE),
    ("-infinity", T::Reserv, DTK_EARLY),
    ("ad", T::AdBc, AD),
    ("allballs", T::Reserv, DTK_ZULU),
    ("am", T::AmPm, AM),
    ("apr", T::Month, 4),
    ("april", T::Month, 4),
    ("at", T::Ignore, 0),
    ("aug", T::Month, 8),
    ("august", T::Month, 8),
    ("bc", T::AdBc, BC),
    ("d", T::Units, DTK_DAY),
    ("dec", T::Month, 12),
    ("december", T::Month, 12),
    ("dow", T::Units, DTK_DOW),
    ("doy", T::Units, DTK_DOY),
    ("dst", T::DtzMod, 3600),
    ("epoch", T::Reserv, DTK_EPOCH),
    ("feb", T::Month, 2),
    ("february", T::Month, 2),
    ("fri", T::Dow, 5),
    ("friday", T::Dow, 5),
    ("h", T::Units, DTK_HOUR),
    ("infinity", T::Reserv, DTK_LATE),
    ("isodow", T::Units, DTK_ISODOW),
    ("isoyear", T::Units, DTK_ISOYEAR),
    ("j", T::Units, DTK_JULIAN),
    ("jan", T::Month, 1),
    ("january", T::Month, 1),
    ("jd", T::Units, DTK_JULIAN),
    ("jul", T::Month, 7),
    ("julian", T::Units, DTK_JULIAN),
    ("july", T::Month, 7),
    ("jun", T::Month, 6),
    ("june", T::Month, 6),
    ("m", T::Units, DTK_MONTH),
    ("mar", T::Month, 3),
    ("march", T::Month, 3),
    ("may", T::Month, 5),
    ("mm", T::Units, DTK_MINUTE),
    ("mon", T::Dow, 1),
    ("monday", T::Dow, 1),
    ("nov", T::Month, 11),
    ("november", T::Month, 11),
    ("now", T::Reserv, DTK_NOW),
    ("oct", T::Month, 10),
    ("october", T::Month, 10),
    ("on", T::Ignore, 0),
    ("pm", T::AmPm, PM),
    ("s", T::Units, DTK_SECOND),
    ("sat", T::Dow, 6),
    ("saturday", T::Dow, 6),
    ("sep", T::Month, 9),
    ("sept", T::Month, 9),
    ("september", T::Month, 9),
    ("sun", T::Dow, 0),
    ("sunday", T::Dow, 0),
    ("t", T::IsoTime, DTK_TIME),
    ("thu", T::Dow, 4),
    ("thur", T::Dow, 4),
    ("thurs", T::Dow, 4),
    ("thursday", T::Dow, 4),
    ("today", T::Reserv, DTK_TODAY),
    ("tomorrow", T::Reserv, DTK_TOMORROW),
    ("tue", T::Dow, 2),
    ("tues", T::Dow, 2),
    ("tuesday", T::Dow, 2),
    ("wed", T::Dow, 3),
    ("wednesday", T::Dow, 3),
    ("weds", T::Dow, 3),
    ("y", T::Units, DTK_YEAR),
    ("yesterday", T::Reserv, DTK_YESTERDAY),
];

#[rustfmt::skip]
static DELTA_TOKENS: &[(&str, T, i32)] = &[
    ("@", T::Ignore, 0),
    ("ago", T::Ago, 0),
    ("c", T::Units, DTK_CENTURY),
    ("cent", T::Units, DTK_CENTURY),
    ("centuries", T::Units, DTK_CENTURY),
    ("century", T::Units, DTK_CENTURY),
    ("d", T::Units, DTK_DAY),
    ("day", T::Units, DTK_DAY),
    ("days", T::Units, DTK_DAY),
    ("dec", T::Units, DTK_DECADE),
    ("decade", T::Units, DTK_DECADE),
    ("decades", T::Units, DTK_DECADE),
    ("decs", T::Units, DTK_DECADE),
    ("h", T::Units, DTK_HOUR),
    ("hour", T::Units, DTK_HOUR),
    ("hours", T::Units, DTK_HOUR),
    ("hr", T::Units, DTK_HOUR),
    ("hrs", T::Units, DTK_HOUR),
    ("m", T::Units, DTK_MINUTE),
    ("microsecon", T::Units, DTK_MICROSEC),
    ("mil", T::Units, DTK_MILLENNIUM),
    ("millennia", T::Units, DTK_MILLENNIUM),
    ("millennium", T::Units, DTK_MILLENNIUM),
    ("millisecon", T::Units, DTK_MILLISEC),
    ("mils", T::Units, DTK_MILLENNIUM),
    ("min", T::Units, DTK_MINUTE),
    ("mins", T::Units, DTK_MINUTE),
    ("minute", T::Units, DTK_MINUTE),
    ("minutes", T::Units, DTK_MINUTE),
    ("mon", T::Units, DTK_MONTH),
    ("mons", T::Units, DTK_MONTH),
    ("month", T::Units, DTK_MONTH),
    ("months", T::Units, DTK_MONTH),
    ("ms", T::Units, DTK_MILLISEC),
    ("msec", T::Units, DTK_MILLISEC),
    ("msecond", T::Units, DTK_MILLISEC),
    ("mseconds", T::Units, DTK_MILLISEC),
    ("msecs", T::Units, DTK_MILLISEC),
    ("qtr", T::Units, DTK_QUARTER),
    ("quarter", T::Units, DTK_QUARTER),
    ("s", T::Units, DTK_SECOND),
    ("sec", T::Units, DTK_SECOND),
    ("second", T::Units, DTK_SECOND),
    ("seconds", T::Units, DTK_SECOND),
    ("secs", T::Units, DTK_SECOND),
    ("timezone", T::Units, DTK_TZ),
    ("timezone_h", T::Units, DTK_TZ_HOUR),
    ("timezone_m", T::Units, DTK_TZ_MINUTE),
    ("us", T::Units, DTK_MICROSEC),
    ("usec", T::Units, DTK_MICROSEC),
    ("usecond", T::Units, DTK_MICROSEC),
    ("useconds", T::Units, DTK_MICROSEC),
    ("usecs", T::Units, DTK_MICROSEC),
    ("w", T::Units, DTK_WEEK),
    ("week", T::Units, DTK_WEEK),
    ("weeks", T::Units, DTK_WEEK),
    ("y", T::Units, DTK_YEAR),
    ("year", T::Units, DTK_YEAR),
    ("years", T::Units, DTK_YEAR),
    ("yr", T::Units, DTK_YEAR),
    ("yrs", T::Units, DTK_YEAR),
];

/// datebsearch(): only the first TOKMAXLEN characters count
fn search(key: &str, table: &'static [(&'static str, T, i32)]) -> Option<(T, i32)> {
    let mut n = key.len().min(TOKMAXLEN);
    while !key.is_char_boundary(n) {
        n -= 1;
    }
    table.iter().find(|t| t.0 == &key[..n]).map(|t| (t.1, t.2))
}

/// DecodeSpecial()
fn decode_special(token: &str) -> (T, i32) {
    search(token, DATE_TOKENS).unwrap_or((T::Unknown, 0))
}

/// DecodeUnits()
fn decode_units(token: &str) -> (T, i32) {
    search(token, DELTA_TOKENS).unwrap_or((T::Unknown, 0))
}

/// The name of a field of date_part() and the like: DecodeUnits(), then
/// DecodeSpecial(). None when it is not one.
pub fn unit_name(token: &str) -> Option<&'static str> {
    let val = match search(token, DELTA_TOKENS) {
        Some((T::Units, v)) => v,
        _ => match decode_special(token) {
            (T::Units | T::Reserv, v) => v,
            _ => return None,
        },
    };
    Some(match val {
        DTK_MICROSEC => "microseconds",
        DTK_MILLISEC => "milliseconds",
        DTK_SECOND => "second",
        DTK_MINUTE => "minute",
        DTK_HOUR => "hour",
        DTK_DAY => "day",
        DTK_WEEK => "week",
        DTK_MONTH => "month",
        DTK_QUARTER => "quarter",
        DTK_YEAR => "year",
        DTK_DECADE => "decade",
        DTK_CENTURY => "century",
        DTK_MILLENNIUM => "millennium",
        DTK_EPOCH => "epoch",
        DTK_DOW => "dow",
        DTK_DOY => "doy",
        DTK_ISODOW => "isodow",
        DTK_ISOYEAR => "isoyear",
        DTK_JULIAN => "julian",
        DTK_TZ => "timezone",
        DTK_TZ_HOUR => "timezone_hour",
        DTK_TZ_MINUTE => "timezone_minute",
        // known, but not a field of anything
        _ => "special",
    })
}

/// struct pg_tm with its fsec
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct PgTm {
    pub year: i32,
    pub mon: i32,
    pub mday: i32,
    pub hour: i32,
    pub min: i32,
    pub sec: i32,
    pub fsec: i32,
    yday: i32,
}

impl PgTm {
    pub fn new(year: i32, mon: i32, mday: i32, time: i64) -> PgTm {
        let mut tm = PgTm { year, mon, mday, ..Default::default() };
        tm.set_time(time);
        tm
    }

    /// Microseconds since midnight
    pub fn time(&self) -> i64 {
        self.hour as i64 * USECS_PER_HOUR + self.min as i64 * USECS_PER_MINUTE + self.sec as i64 * USECS_PER_SEC + self.fsec as i64
    }

    fn set_time(&mut self, t: i64) {
        self.hour = (t / USECS_PER_HOUR) as i32;
        self.min = (t % USECS_PER_HOUR / USECS_PER_MINUTE) as i32;
        self.sec = (t % USECS_PER_MINUTE / USECS_PER_SEC) as i32;
        self.fsec = (t % USECS_PER_SEC) as i32;
    }

    fn set_julian(&mut self, jd: i64) {
        (self.year, self.mon, self.mday) = j2date(jd);
    }

    /// IS_VALID_JULIAN()
    pub fn valid_julian(&self) -> bool {
        (self.year > -4713 || (self.year == -4713 && self.mon >= 11)) && (self.year < 5_874_898 || (self.year == 5_874_898 && self.mon < 6))
    }

    /// Days since 2000-01-01
    pub fn pg_days(&self) -> i64 {
        date2j(self.year as i64, self.mon, self.mday) - 2_451_545
    }

    /// The local time as seconds since 1970, as if it were UTC
    fn unix_local(&self) -> i64 {
        (self.pg_days() + crate::datetime::UNIX_TO_PG_DAYS) * 86_400 + self.time().div_euclid(USECS_PER_SEC)
    }

    /// A local time of the session's zone
    fn from_pg_usecs(t: i64) -> PgTm {
        let mut tm = PgTm::default();
        tm.set_julian(t.div_euclid(USECS_PER_DAY) + 2_451_545);
        tm.set_time(t.rem_euclid(USECS_PER_DAY));
        tm
    }
}

/// GetCurrentTimeUsec(): the start of the transaction in the session's zone
fn current_time() -> (PgTm, i32) {
    let (local, off, _) = crate::datetime::tz_to_local(crate::datetime::ctx().txn_start, &session_tz());
    (PgTm::from_pg_usecs(local), -off)
}

/// DetermineTimeZoneOffset()
fn determine_offset(tm: &PgTm, tz: &Tz) -> i32 {
    if tm.valid_julian() { -tz.local_offset(tm.unix_local()) } else { 0 }
}

/// DetermineTimeZoneAbbrevOffset()
fn determine_abbrev_offset(tm: &PgTm, abbrev: &str, tz: &Tz) -> i32 {
    let off = determine_offset(tm, tz);
    tz.interpret_abbrev(abbrev, tm.unix_local() + off as i64).map_or(off, |o| -o)
}

/// strtoint(), strtoi64(): the value (None when it does not fit) and what
/// follows it
fn strtoi(s: &str, max: i64) -> (Option<i64>, &str) {
    let b = s.as_bytes();
    let mut i = b.iter().take_while(|c| is_space(**c as char)).count();
    let neg = b.get(i) == Some(&b'-');
    if matches!(b.get(i), Some(b'-' | b'+')) {
        i += 1;
    }
    let start = i;
    let mut v = Some(0i64);
    while let Some(c) = b.get(i).filter(|c| c.is_ascii_digit()) {
        let d = (c - b'0') as i64;
        v = v.and_then(|v| v.checked_mul(10)).and_then(|v| if neg { v.checked_sub(d) } else { v.checked_add(d) }).filter(|v| *v <= max && *v >= -max - 1);
        i += 1;
    }
    if i == start { (Some(0), s) } else { (v, &s[i..]) }
}

const INT_MAX: i64 = i32::MAX as i64;

fn strtoint(s: &str) -> (Option<i32>, &str) {
    let (v, rest) = strtoi(s, INT_MAX);
    (v.map(|v| v as i32), rest)
}

/// atoi() of digits
fn atoi(s: &str) -> i32 {
    strtoi(s, i64::MAX).0.unwrap_or(-1) as i32
}

fn is_space(c: char) -> bool {
    matches!(c, ' ' | '\t' | '\n' | '\r' | '\x0b' | '\x0c')
}

/// ParseFraction(): `cp` starts with the decimal point
fn parse_fraction(cp: &str) -> Dt<f64> {
    if cp.len() == 1 {
        return Ok(0.0);
    }
    if !cp[1..].bytes().all(|c| c.is_ascii_digit()) {
        return Err(BadFormat);
    }
    cp.parse().map_err(|_| BadFormat)
}

/// ParseFractionalSecond()
fn parse_fractional_second(cp: &str) -> Dt<i32> {
    Ok((parse_fraction(cp)? * 1_000_000.0).round_ties_even() as i32)
}

/// The kinds of fields that ParseDateTime() finds
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Ft {
    Number,
    String,
    Date,
    Time,
    Tz,
    Special,
}

pub type Fields = Vec<(Ft, String)>;

/// The input of ParseDateTime() and the field that it copies to
struct Reader {
    s: Vec<char>,
    pos: usize,
    field: String,
}

impl Reader {
    fn peek(&self) -> char {
        self.s.get(self.pos).copied().unwrap_or('\0')
    }

    fn take(&mut self) {
        self.field.push(self.peek().to_ascii_lowercase());
        self.pos += 1;
    }

    fn take_while(&mut self, ok: impl Fn(char) -> bool) {
        while self.pos < self.s.len() && ok(self.peek()) {
            self.take();
        }
    }
}

/// ParseDateTime(): the fields of a string, in lower case. `buflen` is the
/// size of the buffer that PostgreSQL has for them.
pub fn parse_datetime(input: &str, buflen: usize) -> Dt<Fields> {
    let digit = |c: char| c.is_ascii_digit();
    let alpha = |c: char| c.is_ascii_alphabetic();
    let mut r = Reader { s: input.chars().collect(), pos: 0, field: String::new() };
    let mut out: Fields = vec![];
    let mut used = 0;
    while r.pos < r.s.len() {
        let c = r.peek();
        if is_space(c) {
            r.pos += 1;
            continue;
        }
        if out.len() >= MAXDATEFIELDS {
            return Err(BadFormat);
        }
        r.field.clear();
        let mut ty;
        if digit(c) {
            // a date, a time or a number
            r.take_while(digit);
            match r.peek() {
                ':' => {
                    ty = Ft::Time;
                    r.take_while(|c| digit(c) || c == ':' || c == '.');
                }
                delim @ ('-' | '/' | '.') => {
                    ty = Ft::Date;
                    r.take();
                    if digit(r.peek()) {
                        if delim == '.' {
                            ty = Ft::Number;
                        }
                        r.take_while(digit);
                        // more than two fields is a date
                        if r.peek() == delim {
                            ty = Ft::Date;
                            r.take_while(|c| digit(c) || c == delim);
                        }
                    } else {
                        // a text month
                        r.take_while(|c| c.is_ascii_alphanumeric() || c == delim);
                    }
                }
                // what it is depends on the fields around it
                _ => ty = Ft::Number,
            }
        } else if c == '.' {
            // fractional seconds
            ty = Ft::Number;
            r.take();
            r.take_while(digit);
        } else if alpha(c) {
            // a month, a day of the week, a zone, or a special
            ty = Ft::String;
            r.take_while(alpha);
            // dates can have an embedded '-', '/' or '.'; a zone name can
            // have those, and digits or a '+' too
            let next = r.peek();
            if matches!(next, '-' | '/' | '.') || ((next == '+' || digit(next)) && search(&r.field, DATE_TOKENS).is_none()) {
                ty = Ft::Date;
                r.take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '/' | '_' | '.' | ':'));
            }
        } else if c == '+' || c == '-' {
            // a sign, then a special or a numeric zone
            r.take();
            while is_space(r.peek()) {
                r.pos += 1;
            }
            if digit(r.peek()) {
                ty = Ft::Tz;
                r.take_while(|c| digit(c) || matches!(c, ':' | '.' | '-'));
            } else if alpha(r.peek()) {
                ty = Ft::Special;
                r.take_while(alpha);
            } else {
                return Err(BadFormat);
            }
        } else if c.is_ascii_punctuation() {
            // other punctuation is a delimiter
            r.pos += 1;
            continue;
        } else {
            return Err(BadFormat);
        }
        used += r.field.len() + 1;
        if used > buflen {
            return Err(BadFormat);
        }
        out.push((ty, r.field.clone()));
    }
    Ok(out)
}

/// DecodeTimezone()
fn decode_timezone(s: &str) -> Dt<i32> {
    if !s.starts_with(['+', '-']) {
        return Err(BadFormat);
    }
    let num = |s| {
        let (v, rest) = strtoi(s, INT_MAX);
        Ok((v.ok_or(TzDispOverflow)?, rest))
    };
    let (mut hr, mut cp) = num(&s[1..])?;
    let (mut min, mut sec) = (0, 0);
    if let Some(r) = cp.strip_prefix(':') {
        (min, cp) = num(r)?;
        if let Some(r) = cp.strip_prefix(':') {
            (sec, cp) = num(r)?;
        }
    } else if cp.is_empty() && s.len() > 3 {
        // a delimiter was left out, as in -0800
        (hr, min) = (hr / 100, hr % 100);
    }
    if !(0..=MAX_TZDISP_HOUR).contains(&hr) || !(0..60).contains(&min) || !(0..60).contains(&sec) {
        return Err(TzDispOverflow);
    }
    if !cp.is_empty() {
        return Err(BadFormat);
    }
    let tz = ((hr * 60 + min) * 60 + sec) as i32;
    Ok(if s.starts_with('-') { tz } else { -tz })
}

/// What an abbreviation means: a fixed offset (seconds east), or one that
/// depends on the date in a zone
pub enum ZoneAbbrev {
    Fixed(i32, bool),
    Dynamic(Tz),
}

/// The abbreviations of the table (lower case), with their offsets now
pub fn zone_abbrevs(now: i64) -> Vec<(&'static str, i32, bool)> {
    tznames::DEFAULT
        .iter()
        .filter_map(|(name, a)| match a {
            Abbrev::Off(o, dst) => Some((*name, *o, *dst)),
            Abbrev::Zone(z) => {
                let tz = tzset(z)?;
                let (o, _, dst) = tz.now(now);
                let unix = now.div_euclid(USECS_PER_SEC) + 10957 * 86400;
                match tz.interpret_abbrev(name, unix) {
                    Some(off) => Some((*name, off, off != o || dst)),
                    None => Some((*name, o, dst)),
                }
            }
        })
        .collect()
}

/// DecodeTimezoneAbbrev(): the session's zone first, then the table
pub fn decode_timezone_abbrev(token: &str) -> Dt<Option<ZoneAbbrev>> {
    let tz = session_tz();
    if let Some((fixed, off, dst)) = tz.abbrev_is_known(token) {
        return Ok(Some(if fixed { ZoneAbbrev::Fixed(off, dst) } else { ZoneAbbrev::Dynamic(tz) }));
    }
    let key = &token[..token.len().min(TOKMAXLEN)];
    Ok(match tznames::lookup(key) {
        Some(Abbrev::Off(o, dst)) => Some(ZoneAbbrev::Fixed(o, dst)),
        Some(Abbrev::Zone(z)) => Some(ZoneAbbrev::Dynamic(tzset(z).ok_or_else(|| BadTimezone(z.into()))?)),
        None => None,
    })
}

fn time_overflows(tm: &PgTm) -> bool {
    !(0..=24).contains(&tm.hour) || !(0..60).contains(&tm.min) || !(0..=60).contains(&tm.sec) || !(0..=1_000_000).contains(&tm.fsec) || tm.time() > USECS_PER_DAY
}

/// ValidateDate()
fn validate_date(fmask: u32, isjulian: bool, is2digits: bool, bc: bool, tm: &mut PgTm) -> Dt<()> {
    if fmask & m(T::Year) != 0 && !isjulian {
        if bc {
            // there is no year zero in AD/BC notation
            if tm.year <= 0 {
                return Err(FieldOverflow);
            }
            tm.year = -(tm.year - 1);
        } else if is2digits {
            if tm.year < 0 {
                return Err(FieldOverflow);
            }
            tm.year += match tm.year {
                y if y < 70 => 2000,
                y if y < 100 => 1900,
                _ => 0,
            };
        } else if tm.year <= 0 {
            return Err(FieldOverflow);
        }
    }
    if fmask & m(T::Doy) != 0 {
        tm.set_julian(date2j(tm.year as i64, 1, 1) + tm.yday as i64 - 1);
    }
    if (fmask & m(T::Month) != 0 && !(1..=12).contains(&tm.mon)) || (fmask & m(T::Day) != 0 && !(1..=31).contains(&tm.mday)) {
        return Err(MdFieldOverflow);
    }
    if fmask & DTK_DATE_M == DTK_DATE_M && tm.mday > super::formatting_dch::month_days(tm.year as i64, tm.mon) {
        return Err(FieldOverflow);
    }
    Ok(())
}

/// struct pg_itm: a time of an interval can have more than 24 hours
#[derive(Default)]
struct Itm {
    hour: i64,
    min: i32,
    sec: i32,
    usec: i32,
}

/// DecodeTimeCommon()
fn decode_time_common(s: &str, range: u32) -> Dt<Itm> {
    let mut t = Itm::default();
    let (h, cp) = strtoi(s, i64::MAX);
    t.hour = h.ok_or(FieldOverflow)?;
    let cp = cp.strip_prefix(':').ok_or(BadFormat)?;
    let (min, cp) = strtoint(cp);
    t.min = min.ok_or(FieldOverflow)?;
    let shift = |t: &mut Itm| {
        // MM:SS
        t.sec = t.min;
        t.min = i32::try_from(t.hour).map_err(|_| FieldOverflow)?;
        t.hour = 0;
        Ok(())
    };
    if cp.is_empty() {
        if range == INTERVAL_MINUTE | INTERVAL_SECOND {
            shift(&mut t)?;
        }
    } else if cp.starts_with('.') {
        // always assume mm:ss.sss is MINUTE TO SECOND
        t.usec = parse_fractional_second(cp)?;
        shift(&mut t)?;
    } else if let Some(cp) = cp.strip_prefix(':') {
        let (sec, cp) = strtoint(cp);
        t.sec = sec.ok_or(FieldOverflow)?;
        if cp.starts_with('.') {
            t.usec = parse_fractional_second(cp)?;
        } else if !cp.is_empty() {
            return Err(BadFormat);
        }
    } else {
        return Err(BadFormat);
    }
    if t.hour < 0 || !(0..60).contains(&t.min) || !(0..=60).contains(&t.sec) || !(0..=1_000_000).contains(&t.usec) {
        return Err(FieldOverflow);
    }
    Ok(t)
}

/// DecodeTime()
fn decode_time(s: &str, tm: &mut PgTm) -> Dt<u32> {
    let t = decode_time_common(s, INTERVAL_FULL_RANGE)?;
    tm.hour = i32::try_from(t.hour).map_err(|_| FieldOverflow)?;
    (tm.min, tm.sec, tm.fsec) = (t.min, t.sec, t.usec);
    Ok(DTK_TIME_M)
}

/// The state that DecodeDateTime() and DecodeTimeOnly() share
struct Decoder {
    tm: PgTm,
    fmask: u32,
    is2digits: bool,
    order: DateOrder,
}

impl Decoder {
    /// DecodeNumberField(): concatenated date or time fields
    fn number_field(&mut self, s: &str, fmask: u32) -> Dt<u32> {
        if !s.bytes().all(|c| c.is_ascii_digit() || c == b'.') {
            return Err(BadFormat);
        }
        let mut s = s;
        if let Some(p) = s.find('.') {
            // a time with fractional seconds
            self.tm.fsec = parse_fractional_second(&s[p..])?;
            s = &s[..p];
        } else if fmask & DTK_DATE_M != DTK_DATE_M && s.len() >= 6 {
            // yyyymmdd or yymmdd
            let n = s.len();
            self.tm.mday = atoi(&s[n - 2..]);
            self.tm.mon = atoi(&s[n - 4..n - 2]);
            self.tm.year = atoi(&s[..n - 4]);
            if n - 4 == 2 {
                self.is2digits = true;
            }
            return Ok(DTK_DATE_M);
        }
        if fmask & DTK_TIME_M != DTK_TIME_M && matches!(s.len(), 4 | 6) {
            self.tm.sec = if s.len() == 6 { atoi(&s[4..]) } else { 0 };
            self.tm.min = atoi(&s[2..4]);
            self.tm.hour = atoi(&s[..2]);
            return Ok(DTK_TIME_M);
        }
        Err(BadFormat)
    }

    /// DecodeNumber(): what a plain number is, by the fields before it
    fn number(&mut self, s: &str, have_text_month: bool, fmask: u32) -> Dt<u32> {
        let flen = s.len();
        let (val, cp) = strtoint(s);
        let val = val.ok_or(FieldOverflow)?;
        if cp.len() == flen {
            return Err(BadFormat);
        }
        if cp.starts_with('.') {
            // more than two digits before the decimal point: a date or a
            // time without delimiters
            if flen - cp.len() > 2 {
                return self.number_field(s, fmask | DTK_DATE_M);
            }
            self.tm.fsec = parse_fractional_second(cp)?;
        } else if !cp.is_empty() {
            return Err(BadFormat);
        }
        const Y: u32 = m(T::Year);
        const M: u32 = m(T::Month);
        const D: u32 = m(T::Day);
        const YM: u32 = Y | M;
        const MD: u32 = M | D;
        // a day of the year
        if flen == 3 && fmask & DTK_DATE_M == Y && (1..=366).contains(&val) {
            self.tm.yday = val;
            return Ok(m(T::Doy) | MD);
        }
        let mut old_year = None;
        let tmask = match fmask & DTK_DATE_M {
            // nothing so far; what the first field is depends on DateOrder
            0 if flen >= 3 || self.order == DateOrder::Ymd => Y,
            0 if self.order == DateOrder::Dmy => D,
            0 => M,
            Y => M,
            // a text month, and unknown whether day or year comes next
            M if have_text_month && (flen >= 3 || self.order == DateOrder::Ymd) => Y,
            M => D,
            YM if have_text_month && flen >= 3 && self.is2digits => {
                // the year was really the day
                old_year = Some(self.tm.year);
                D
            }
            YM => D,
            D => M,
            MD => Y,
            DTK_DATE_M => return self.number_field(s, fmask),
            _ => return Err(BadFormat),
        };
        if let Some(y) = old_year {
            self.tm.mday = y;
            self.tm.year = val;
            self.is2digits = false;
            return Ok(D);
        }
        match tmask {
            Y => {
                self.tm.year = val;
                self.is2digits = flen <= 2;
            }
            M => self.tm.mon = val,
            _ => self.tm.mday = val,
        }
        Ok(tmask)
    }

    /// DecodeDate(): a date with delimiters
    fn date(&mut self, s: &str, fmask: u32) -> Dt<u32> {
        let b = s.as_bytes();
        let mut fields: Vec<Option<&str>> = vec![];
        let mut i = 0;
        while i < b.len() && fields.len() < MAXDATEFIELDS {
            while i < b.len() && !b[i].is_ascii_alphanumeric() {
                i += 1;
            }
            if i == b.len() {
                return Err(BadFormat);
            }
            let start = i;
            let digit = b[i].is_ascii_digit();
            while i < b.len() && if digit { b[i].is_ascii_digit() } else { b[i].is_ascii_alphabetic() } {
                i += 1;
            }
            fields.push(Some(&s[start..i]));
            // the character after a field goes, whatever it is
            i += 1;
        }
        let (mut fmask, mut tmask) = (fmask, 0);
        let mut have_text_month = false;
        // text months first, as they are unambiguous
        for f in fields.iter_mut() {
            let Some(t) = f.filter(|f| f.as_bytes()[0].is_ascii_alphabetic()) else { continue };
            match decode_special(t) {
                (T::Ignore, _) => continue,
                (T::Month, v) => {
                    self.tm.mon = v;
                    have_text_month = true;
                }
                _ => return Err(BadFormat),
            }
            if fmask & m(T::Month) != 0 {
                return Err(BadFormat);
            }
            fmask |= m(T::Month);
            tmask |= m(T::Month);
            *f = None;
        }
        for f in fields.into_iter().flatten() {
            let dmask = self.number(f, have_text_month, fmask)?;
            if fmask & dmask != 0 {
                return Err(BadFormat);
            }
            fmask |= dmask;
            tmask |= dmask;
        }
        if fmask & !(m(T::Doy) | m(T::Tz)) != DTK_DATE_M {
            return Err(BadFormat);
        }
        Ok(tmask)
    }

    /// A number after "j": a Julian date
    fn julian(&mut self, value: i32, cp: &str) -> Dt<u32> {
        if value < 0 {
            return Err(FieldOverflow);
        }
        self.tm.set_julian(value as i64);
        if cp.starts_with('.') {
            let t = parse_fraction(cp)? * USECS_PER_DAY as f64;
            self.tm.set_time(t as i64);
            return Ok(DTK_DATE_M | DTK_TIME_M);
        }
        Ok(DTK_DATE_M)
    }

    /// AM and PM
    fn meridian(&mut self, mer: i32) -> Dt<()> {
        if mer != HR24 && self.tm.hour > 12 {
            return Err(FieldOverflow);
        }
        if mer == AM && self.tm.hour == 12 {
            self.tm.hour = 0;
        } else if mer == PM && self.tm.hour != 12 {
            self.tm.hour += 12;
        }
        Ok(())
    }
}

/// What a string stands for (dtype)
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Special {
    None,
    Epoch,
    Late,
    Early,
}

/// The result of DecodeDateTime() or DecodeTimeOnly(); `tz` has a meaning
/// for types with a zone
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Decoded {
    pub tm: PgTm,
    pub tz: i32,
    pub special: Special,
}

/// DecodeDateTime() (`time_only` false) and DecodeTimeOnly(). The callers
/// always want the zone (tzp is not NULL).
pub fn decode_datetime(fields: &Fields, time_only: bool) -> Dt<Decoded> {
    let mut d = Decoder { tm: PgTm::default(), fmask: 0, is2digits: false, order: crate::datetime::ctx().date_order };
    let mut ptype = 0;
    let mut tz = 0;
    let mut special = Special::None;
    let mut mer = HR24;
    let (mut have_text_month, mut isjulian, mut bc) = (false, false, false);
    let mut named_tz: Option<Tz> = None;
    let mut abbrev_tz: Option<(Tz, &str)> = None;
    let named = |f: &str| tzset(f).ok_or_else(|| BadTimezone(f.to_string()));
    let mut kinds: Vec<Ft> = fields.iter().map(|f| f.0).collect();
    for (i, (ft, f)) in fields.iter().enumerate() {
        let f = f.as_str();
        let starts_digit = f.as_bytes()[0].is_ascii_digit();
        let tmask;
        match ft {
            Ft::Date if time_only => {
                if i == 0 && kinds.len() >= 2 && (kinds[kinds.len() - 1] == Ft::Date || kinds[1] == Ft::Time) {
                    tmask = d.date(f, d.fmask)?;
                } else if starts_digit {
                    // a run-together time with a zone
                    if d.fmask & DTK_TIME_M == DTK_TIME_M {
                        return Err(BadFormat);
                    }
                    let p = f.find('-').ok_or(BadFormat)?;
                    tz = decode_timezone(&f[p..])?;
                    let t = d.number_field(&f[..p], d.fmask | DTK_DATE_M)?;
                    kinds[i] = Ft::Time;
                    tmask = t | m(T::Tz);
                } else {
                    named_tz = Some(named(f)?);
                    kinds[i] = Ft::Tz;
                    tmask = m(T::Tz);
                }
            }
            Ft::Date => {
                if ptype == DTK_JULIAN {
                    // a Julian day with a zone, as in 'J2452271-08'
                    let (jd, cp) = strtoint(f);
                    d.tm.set_julian(jd.filter(|j| *j >= 0).ok_or(FieldOverflow)? as i64);
                    isjulian = true;
                    tz = decode_timezone(cp)?;
                    tmask = DTK_DATE_M | DTK_TIME_M | m(T::Tz);
                    ptype = 0;
                } else if ptype != 0 || d.fmask & (m(T::Month) | m(T::Day)) == (m(T::Month) | m(T::Day)) {
                    // the date is there already: a zone name, or a
                    // run-together time with a zone
                    if starts_digit || ptype != 0 {
                        if ptype != 0 {
                            if ptype != DTK_TIME {
                                return Err(BadFormat);
                            }
                            ptype = 0;
                        }
                        if d.fmask & DTK_TIME_M == DTK_TIME_M {
                            return Err(BadFormat);
                        }
                        let p = f.find('-').ok_or(BadFormat)?;
                        tz = decode_timezone(&f[p..])?;
                        tmask = d.number_field(&f[..p], d.fmask)? | m(T::Tz);
                    } else {
                        named_tz = Some(named(f)?);
                        tmask = m(T::Tz);
                    }
                } else {
                    tmask = d.date(f, d.fmask)?;
                }
            }
            Ft::Time => {
                // after "t" of ISO 8601
                if ptype != 0 {
                    if ptype != DTK_TIME {
                        return Err(BadFormat);
                    }
                    ptype = 0;
                }
                tmask = decode_time(f, &mut d.tm)?;
                if !time_only && time_overflows(&d.tm) {
                    return Err(FieldOverflow);
                }
            }
            Ft::Tz => {
                tz = decode_timezone(f)?;
                tmask = m(T::Tz);
            }
            Ft::Number if ptype != 0 => {
                // an "ISO" date or time field, or a Julian date
                let (value, cp) = strtoint(f);
                let value = value.ok_or(FieldOverflow)?;
                if !cp.is_empty() && !cp.starts_with('.') {
                    return Err(BadFormat);
                }
                match ptype {
                    DTK_JULIAN => {
                        tmask = d.julian(value, cp)?;
                        isjulian = true;
                    }
                    DTK_TIME => {
                        tmask = d.number_field(f, d.fmask | DTK_DATE_M)?;
                        if tmask != DTK_TIME_M {
                            return Err(BadFormat);
                        }
                        kinds[i] = Ft::Time;
                    }
                    _ => return Err(BadFormat),
                }
                ptype = 0;
            }
            Ft::Number => {
                let flen = f.len();
                let dot = f.find('.');
                if time_only {
                    if let Some(p) = dot {
                        if i == 0 && kinds.len() >= 2 && kinds[kinds.len() - 1] == Ft::Date {
                            // under limited circumstances, a date
                            tmask = d.date(f, d.fmask)?;
                        } else if p > 2 {
                            tmask = d.number_field(f, d.fmask | DTK_DATE_M)?;
                            kinds[i] = Ft::Time;
                        } else {
                            return Err(BadFormat);
                        }
                    } else if flen > 4 {
                        tmask = d.number_field(f, d.fmask | DTK_DATE_M)?;
                        kinds[i] = if tmask == DTK_TIME_M { Ft::Time } else { Ft::Date };
                    } else {
                        tmask = d.number(f, false, d.fmask | DTK_DATE_M)?;
                    }
                } else if dot.is_some() && d.fmask & DTK_DATE_M == 0 {
                    // an embedded decimal, and no date yet
                    tmask = d.date(f, d.fmask)?;
                } else if dot.is_some_and(|p| p > 2) || (flen >= 6 && (d.fmask & DTK_DATE_M == 0 || d.fmask & DTK_TIME_M == 0)) {
                    // concatenated date or time
                    tmask = d.number_field(f, d.fmask)?;
                } else {
                    tmask = d.number(f, have_text_month, d.fmask)?;
                }
            }
            Ft::String | Ft::Special => {
                let (ty, val) = match decode_timezone_abbrev(f)? {
                    Some(ZoneAbbrev::Fixed(o, dst)) => (if dst { T::Dtz } else { T::Tz }, o),
                    Some(ZoneAbbrev::Dynamic(z)) => {
                        abbrev_tz = Some((z, f));
                        (T::DynTz, 0)
                    }
                    None => decode_special(f),
                };
                let mut mask = m(ty);
                match ty {
                    T::Ignore => continue,
                    T::Reserv => match val {
                        DTK_NOW => {
                            let (now, off) = current_time();
                            if time_only {
                                mask = DTK_TIME_M;
                                d.tm.set_time(now.time());
                            } else {
                                mask = DTK_DATE_M | DTK_TIME_M | m(T::Tz);
                                (d.tm, tz) = (now, off);
                            }
                        }
                        DTK_ZULU => {
                            mask = DTK_TIME_M | m(T::Tz);
                            (d.tm.hour, d.tm.min, d.tm.sec) = (0, 0, 0);
                            if !time_only {
                                tz = 0;
                            }
                        }
                        _ if time_only => return Err(BadFormat),
                        DTK_YESTERDAY | DTK_TODAY | DTK_TOMORROW => {
                            mask = DTK_DATE_M;
                            let now = current_time().0;
                            let shift = match val {
                                DTK_YESTERDAY => -1,
                                DTK_TOMORROW => 1,
                                _ => 0,
                            };
                            d.tm.set_julian(date2j(now.year as i64, now.mon, now.mday) + shift);
                        }
                        _ => {
                            mask = DTK_DATE_M | DTK_TIME_M | m(T::Tz);
                            special = match val {
                                DTK_EPOCH => Special::Epoch,
                                DTK_LATE => Special::Late,
                                _ => Special::Early,
                            };
                        }
                    },
                    T::Month if !time_only => {
                        // already have a (numeric) month? then see if we
                        // can substitute it for the day
                        if d.fmask & m(T::Month) != 0 && !have_text_month && d.fmask & m(T::Day) == 0 && (1..=31).contains(&d.tm.mon) {
                            d.tm.mday = d.tm.mon;
                            mask = m(T::Day);
                        }
                        have_text_month = true;
                        d.tm.mon = val;
                    }
                    T::DtzMod => {
                        // daylight saving time modifier (solves "MET DST")
                        mask |= m(T::Dtz);
                        tz -= val;
                    }
                    T::Dtz => {
                        // a zone with DST in its name; TZ is set too, so
                        // that no other zone can come
                        mask |= m(T::Tz);
                        tz = -val;
                    }
                    T::Tz => tz = -val,
                    T::DynTz => mask |= m(T::Tz),
                    T::AmPm => mer = val,
                    T::AdBc => bc = val == BC,
                    T::Dow if !time_only => {}
                    T::Units | T::IsoTime => {
                        // "t" needs a date before it
                        if ty == T::IsoTime && !time_only && d.fmask & DTK_DATE_M != DTK_DATE_M {
                            return Err(BadFormat);
                        }
                        if ptype != 0 {
                            return Err(BadFormat);
                        }
                        mask = 0;
                        ptype = val;
                    }
                    T::Unknown => {
                        // a zone name without punctuation
                        named_tz = Some(tzset(f).ok_or(BadFormat)?);
                        mask = m(T::Tz);
                    }
                    _ => return Err(BadFormat),
                }
                if time_only && matches!(ty, T::Tz | T::Dtz | T::DynTz) {
                    kinds[i] = Ft::Tz;
                }
                tmask = mask;
            }
        }
        if tmask & d.fmask != 0 {
            return Err(BadFormat);
        }
        d.fmask |= tmask;
    }
    // no number after "j" or "t"
    if ptype != 0 {
        return Err(BadFormat);
    }
    if special != Special::None {
        return Ok(Decoded { tm: d.tm, tz, special });
    }
    let fmask = d.fmask;
    validate_date(fmask, isjulian, d.is2digits, bc, &mut d.tm)?;
    d.meridian(mer)?;
    let has_mod = fmask & m(T::DtzMod) != 0;
    let mut at = d.tm;
    if time_only {
        if time_overflows(&d.tm) {
            return Err(FieldOverflow);
        }
        if fmask & DTK_TIME_M != DTK_TIME_M {
            return Err(BadFormat);
        }
        if let Some(o) = named_tz.as_ref().and_then(|z| z.fixed_offset()) {
            if has_mod {
                return Err(BadFormat);
            }
            return Ok(Decoded { tm: d.tm, tz: -o, special });
        }
        // an offset that varies needs a date; today without one, except
        // for a named zone
        if fmask & DTK_DATE_M == 0 {
            if named_tz.is_some() {
                return Err(BadFormat);
            }
            let now = current_time().0;
            (at.year, at.mon, at.mday) = (now.year, now.mon, now.mday);
        } else if fmask & DTK_DATE_M != DTK_DATE_M && (named_tz.is_some() || abbrev_tz.is_some() || fmask & m(T::Tz) == 0) {
            return Err(BadFormat);
        }
    } else if fmask & DTK_DATE_M != DTK_DATE_M {
        return Err(BadFormat);
    }
    if has_mod && (named_tz.is_some() || abbrev_tz.is_some() || fmask & m(T::Tz) == 0) {
        return Err(BadFormat);
    }
    if let Some(z) = &named_tz {
        tz = determine_offset(&at, z);
    }
    if let Some((z, a)) = &abbrev_tz {
        tz = determine_abbrev_offset(&at, a, z);
    }
    if fmask & m(T::Tz) == 0 {
        tz = determine_offset(&at, &session_tz());
    }
    Ok(Decoded { tm: d.tm, tz, special })
}

/// struct pg_itm_in
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct ItmIn {
    pub usec: i64,
    pub mday: i32,
    pub mon: i32,
    pub year: i32,
}

/// The Adjust...() functions: None is an overflow
impl ItmIn {
    fn fract_microseconds(&mut self, frac: f64, scale: i64) -> Option<()> {
        if frac == 0.0 {
            return Some(());
        }
        let frac = frac * scale as f64;
        let mut usec = frac as i64;
        let rest = frac - usec as f64;
        if rest > 0.5 {
            usec += 1;
        } else if rest < -0.5 {
            usec -= 1;
        }
        self.usec = self.usec.checked_add(usec)?;
        Some(())
    }

    fn fract_days(&mut self, frac: f64, scale: i32) -> Option<()> {
        if frac == 0.0 {
            return Some(());
        }
        let frac = frac * scale as f64;
        let extra = frac as i32;
        self.mday = self.mday.checked_add(extra)?;
        self.fract_microseconds(frac - extra as f64, USECS_PER_DAY)
    }

    fn fract_years(&mut self, frac: f64, scale: i32) -> Option<()> {
        self.mon = self.mon.checked_add((frac * scale as f64 * 12.0).round_ties_even() as i32)?;
        Some(())
    }

    fn microseconds(&mut self, val: i64, fval: f64, scale: i64) -> Option<()> {
        self.usec = self.usec.checked_add(val.checked_mul(scale)?)?;
        self.fract_microseconds(fval, scale)
    }

    fn days(&mut self, val: i64, scale: i32) -> Option<()> {
        self.mday = self.mday.checked_add(i32::try_from(val).ok()?.checked_mul(scale)?)?;
        Some(())
    }

    fn months(&mut self, val: i64) -> Option<()> {
        self.mon = self.mon.checked_add(i32::try_from(val).ok()?)?;
        Some(())
    }

    fn years(&mut self, val: i64, scale: i32) -> Option<()> {
        self.year = self.year.checked_add(i32::try_from(val).ok()?.checked_mul(scale)?)?;
        Some(())
    }

    fn time(&mut self, t: &Itm) -> Option<()> {
        self.usec = t.usec as i64;
        self.usec = self.usec.checked_add(t.hour.checked_mul(USECS_PER_HOUR)?)?;
        self.usec = self.usec.checked_add(t.min as i64 * USECS_PER_MINUTE)?.checked_add(t.sec as i64 * USECS_PER_SEC)?;
        Some(())
    }
}

/// DecodeInterval()
pub fn decode_interval(fields: &Fields, range: u32) -> Dt<(ItmIn, Special)> {
    let mut itm = ItmIn::default();
    let mut special = Special::None;
    let mut is_before = false;
    let mut parsing_unit_val = false;
    let mut fmask = 0;
    let nf = fields.len();
    let signed = |f: &str| f.starts_with(['-', '+']);
    // SQL's syntax: a leading minus is for all fields, unless another has
    // a sign too
    let force_negative = crate::datetime::ctx().interval_style == IntervalStyle::SqlStandard && nf > 0 && fields[0].1.starts_with('-') && !fields[1..].iter().any(|f| signed(&f.1));
    // the unit of the next number (IGNORE_DTF: none seen yet)
    const NO_UNIT: i32 = -1;
    let mut unit = NO_UNIT;
    // backwards, so that units come before their values
    for (i, (ft, f)) in fields.iter().enumerate().rev() {
        let f = f.as_str();
        let mut tmask;
        match ft {
            Ft::Time => {
                itm.time(&decode_time_common(f, range)?).ok_or(FieldOverflow)?;
                if force_negative && itm.usec > 0 {
                    itm.usec = -itm.usec;
                }
                tmask = DTK_TIME_M;
                unit = DTK_DAY;
                parsing_unit_val = false;
            }
            Ft::Tz | Ft::Date | Ft::Number => {
                // a signed hh:mm or hh:mm:ss
                if *ft == Ft::Tz && f[1..].contains(':') {
                    let mut t = itm;
                    if decode_time_common(&f[1..], range).ok().and_then(|x| t.time(&x)).is_some() {
                        itm = t;
                        if f.starts_with('-') {
                            itm.usec = itm.usec.checked_neg().ok_or(FieldOverflow)?;
                        }
                        if force_negative && itm.usec > 0 {
                            itm.usec = -itm.usec;
                        }
                        unit = DTK_DAY;
                        parsing_unit_val = false;
                        if DTK_TIME_M & fmask != 0 {
                            return Err(BadFormat);
                        }
                        fmask |= DTK_TIME_M;
                        continue;
                    }
                    // otherwise, fall through to the number case
                }
                if unit == NO_UNIT {
                    // the typmod says what a number without a unit is
                    unit = match range {
                        r if r == INTERVAL_YEAR => DTK_YEAR,
                        r if r == INTERVAL_MONTH || r == INTERVAL_YEAR | INTERVAL_MONTH => DTK_MONTH,
                        r if r == INTERVAL_DAY => DTK_DAY,
                        r if r == INTERVAL_HOUR || r == INTERVAL_DAY | INTERVAL_HOUR => DTK_HOUR,
                        r if r == INTERVAL_MINUTE || r == INTERVAL_HOUR | INTERVAL_MINUTE || r == INTERVAL_DAY | INTERVAL_HOUR | INTERVAL_MINUTE => DTK_MINUTE,
                        _ => DTK_SECOND,
                    };
                }
                let (val, cp) = strtoi(f, i64::MAX);
                let mut val = val.ok_or(FieldOverflow)?;
                let mut fval = 0.0;
                if let Some(r) = cp.strip_prefix('-') {
                    // SQL "years-months" syntax
                    let (v2, r) = strtoint(r);
                    let mut v2 = v2.filter(|v| (0..12).contains(v)).ok_or(FieldOverflow)? as i64;
                    if !r.is_empty() {
                        return Err(BadFormat);
                    }
                    unit = DTK_MONTH;
                    if f.starts_with('-') {
                        v2 = -v2;
                    }
                    val = val.checked_mul(12).and_then(|v| v.checked_add(v2)).ok_or(FieldOverflow)?;
                } else if cp.starts_with('.') {
                    fval = parse_fraction(cp)?;
                    if f.starts_with('-') {
                        fval = -fval;
                    }
                } else if !cp.is_empty() {
                    return Err(BadFormat);
                }
                if force_negative {
                    val = -val.abs();
                    fval = -fval.abs();
                }
                let done;
                (done, tmask) = match unit {
                    DTK_MICROSEC => (itm.microseconds(val, fval, 1), m(T::Microsecond)),
                    DTK_MILLISEC => (itm.microseconds(val, fval, 1000), m(T::Millisecond)),
                    // fractional seconds take the place of milli- and
                    // microseconds
                    DTK_SECOND => (itm.microseconds(val, fval, USECS_PER_SEC), if fval == 0.0 { m(T::Second) } else { DTK_ALL_SECS_M }),
                    DTK_MINUTE => (itm.microseconds(val, fval, USECS_PER_MINUTE), m(T::Minute)),
                    DTK_HOUR => {
                        unit = DTK_DAY;
                        (itm.microseconds(val, fval, USECS_PER_HOUR), m(T::Hour))
                    }
                    DTK_DAY => (itm.days(val, 1).and_then(|_| itm.fract_microseconds(fval, USECS_PER_DAY)), m(T::Day)),
                    DTK_WEEK => (itm.days(val, 7).and_then(|_| itm.fract_days(fval, 7)), m(T::Week)),
                    DTK_MONTH => (itm.months(val).and_then(|_| itm.fract_days(fval, 30)), m(T::Month)),
                    DTK_YEAR => (itm.years(val, 1).and_then(|_| itm.fract_years(fval, 1)), m(T::Year)),
                    DTK_DECADE => (itm.years(val, 10).and_then(|_| itm.fract_years(fval, 10)), m(T::Decade)),
                    DTK_CENTURY => (itm.years(val, 100).and_then(|_| itm.fract_years(fval, 100)), m(T::Century)),
                    DTK_MILLENNIUM => (itm.years(val, 1000).and_then(|_| itm.fract_years(fval, 1000)), m(T::Millennium)),
                    _ => return Err(BadFormat),
                };
                done.ok_or(FieldOverflow)?;
                parsing_unit_val = false;
            }
            Ft::String | Ft::Special => {
                // two units without a value between them
                if parsing_unit_val {
                    return Err(BadFormat);
                }
                let (mut ty, mut val) = decode_units(f);
                if ty == T::Unknown {
                    (ty, val) = decode_special(f);
                }
                tmask = 0;
                match ty {
                    T::Ignore => continue,
                    T::Units => {
                        unit = val;
                        parsing_unit_val = true;
                    }
                    T::Ago => {
                        // only at the end
                        if i != nf - 1 {
                            return Err(BadFormat);
                        }
                        is_before = true;
                        unit = val;
                    }
                    T::Reserv => {
                        tmask = DTK_DATE_M | DTK_TIME_M;
                        special = match val {
                            DTK_LATE => Special::Late,
                            DTK_EARLY => Special::Early,
                            _ => return Err(BadFormat),
                        };
                        if i != nf - 1 {
                            return Err(BadFormat);
                        }
                    }
                    _ => return Err(BadFormat),
                }
            }
        }
        if tmask & fmask != 0 {
            return Err(BadFormat);
        }
        fmask |= tmask;
    }
    // no fields, or a unit without a value
    if fmask == 0 || parsing_unit_val {
        return Err(BadFormat);
    }
    if is_before {
        let neg = |v: i32| v.checked_neg().ok_or(FieldOverflow);
        itm = ItmIn { usec: itm.usec.checked_neg().ok_or(FieldOverflow)?, mday: neg(itm.mday)?, mon: neg(itm.mon)?, year: neg(itm.year)? };
    }
    Ok((itm, special))
}

/// ParseISO8601Number(): integer part, fraction, and the rest
fn parse_iso8601_number(s: &str) -> Dt<(i64, f64, &str)> {
    let b = s.as_bytes();
    if !b.first().is_some_and(|c| c.is_ascii_digit() || matches!(c, b'-' | b'.')) {
        return Err(BadFormat);
    }
    // strtod()
    let run = |mut i: usize| {
        while b.get(i).is_some_and(|c| c.is_ascii_digit()) {
            i += 1;
        }
        i
    };
    let mut end = run((b[0] == b'-') as usize);
    if b.get(end) == Some(&b'.') {
        end = run(end + 1);
    }
    if matches!(b.get(end), Some(b'e' | b'E')) {
        let sign = matches!(b.get(end + 1), Some(b'-' | b'+')) as usize;
        let e = run(end + 1 + sign);
        if e > end + 1 + sign {
            end = e;
        }
    }
    let val: f64 = s[..end].parse().map_err(|_| BadFormat)?;
    if val.is_nan() || !(-1.0e15..=1.0e15).contains(&val) {
        return Err(FieldOverflow);
    }
    let ipart = val.trunc();
    Ok((ipart as i64, val - ipart, &s[end..]))
}

/// DecodeISO8601Interval()
pub fn decode_iso8601_interval(s: &str) -> Dt<ItmIn> {
    let mut itm = ItmIn::default();
    if s.len() < 2 || !s.starts_with('P') {
        return Err(BadFormat);
    }
    let mut s = &s[1..];
    let mut datepart = true;
    let mut havefield = false;
    let o = |x: Option<()>| x.ok_or(FieldOverflow);
    while !s.is_empty() {
        if let Some(r) = s.strip_prefix('T') {
            datepart = false;
            havefield = false;
            s = r;
            continue;
        }
        let field = s;
        let (mut val, mut fval, rest) = parse_iso8601_number(s)?;
        // ISO8601IntegerWidth()
        let width = field.trim_start_matches('-').bytes().take_while(|c| c.is_ascii_digit()).count();
        let unit = rest.chars().next();
        s = &rest[unit.map_or(0, |c| c.len_utf8())..];
        if datepart {
            match unit {
                Some('Y') => o(itm.years(val, 1).and_then(|_| itm.fract_years(fval, 1)))?,
                Some('M') => o(itm.months(val).and_then(|_| itm.fract_days(fval, 30)))?,
                Some('W') => o(itm.days(val, 7).and_then(|_| itm.fract_days(fval, 7)))?,
                Some('D') => o(itm.days(val, 1).and_then(|_| itm.fract_microseconds(fval, USECS_PER_DAY)))?,
                Some('T') | None if width == 8 && !havefield => {
                    // 4.4.3.3 alternative format, basic
                    o(itm.years(val / 10000, 1).and_then(|_| itm.months(val / 100 % 100)).and_then(|_| itm.days(val % 100, 1)).and_then(|_| itm.fract_microseconds(fval, USECS_PER_DAY)))?;
                    datepart = false;
                    havefield = false;
                    continue;
                }
                Some('T' | '-') | None => {
                    // 4.4.3.3 alternative format, extended
                    if havefield {
                        return Err(BadFormat);
                    }
                    o(itm.years(val, 1).and_then(|_| itm.fract_years(fval, 1)))?;
                    if unit == Some('-') {
                        (val, fval, s) = parse_iso8601_number(s)?;
                        o(itm.months(val).and_then(|_| itm.fract_days(fval, 30)))?;
                        if let Some(r) = s.strip_prefix('-') {
                            (val, fval, s) = parse_iso8601_number(r)?;
                            o(itm.days(val, 1).and_then(|_| itm.fract_microseconds(fval, USECS_PER_DAY)))?;
                        }
                        if !s.is_empty() && !s.starts_with('T') {
                            return Err(BadFormat);
                        }
                    }
                    datepart = false;
                    havefield = false;
                    continue;
                }
                _ => return Err(BadFormat),
            }
        } else {
            match unit {
                Some('H') => o(itm.microseconds(val, fval, USECS_PER_HOUR))?,
                Some('M') => o(itm.microseconds(val, fval, USECS_PER_MINUTE))?,
                Some('S') => o(itm.microseconds(val, fval, USECS_PER_SEC))?,
                None if width == 6 && !havefield => {
                    o(itm
                        .microseconds(val / 10000, 0.0, USECS_PER_HOUR)
                        .and_then(|_| itm.microseconds(val / 100 % 100, 0.0, USECS_PER_MINUTE))
                        .and_then(|_| itm.microseconds(val % 100, 0.0, USECS_PER_SEC))
                        .and_then(|_| itm.fract_microseconds(fval, 1)))?;
                    return Ok(itm);
                }
                Some(':') | None => {
                    if havefield {
                        return Err(BadFormat);
                    }
                    o(itm.microseconds(val, fval, USECS_PER_HOUR))?;
                    if unit.is_none() {
                        return Ok(itm);
                    }
                    (val, fval, s) = parse_iso8601_number(s)?;
                    o(itm.microseconds(val, fval, USECS_PER_MINUTE))?;
                    if s.is_empty() {
                        return Ok(itm);
                    }
                    (val, fval, s) = parse_iso8601_number(s.strip_prefix(':').ok_or(BadFormat)?)?;
                    o(itm.microseconds(val, fval, USECS_PER_SEC))?;
                    return if s.is_empty() { Ok(itm) } else { Err(BadFormat) };
                }
                _ => return Err(BadFormat),
            }
        }
        havefield = true;
    }
    Ok(itm)
}

// ----------------------------------------------------------------------
// Output
// ----------------------------------------------------------------------

/// AppendSeconds()
fn seconds(sec: i32, fsec: i32, fill: bool) -> String {
    let s = if fill { format!("{:02}", sec.abs()) } else { sec.abs().to_string() };
    if fsec == 0 {
        return s;
    }
    let f = format!("{:06}", fsec.abs());
    format!("{s}.{}", f.trim_end_matches('0'))
}

/// EncodeTimezone()
pub fn encode_timezone(tz: i32, style: DateStyle) -> String {
    let a = tz.abs();
    let sign = if tz <= 0 { '+' } else { '-' };
    let (h, mi, s) = (a / 3600, a % 3600 / 60, a % 60);
    if s != 0 {
        format!("{sign}{h:02}:{mi:02}:{s:02}")
    } else if mi != 0 || style == DateStyle::Xsd {
        format!("{sign}{h:02}:{mi:02}")
    } else {
        format!("{sign}{h:02}")
    }
}

fn year(tm: &PgTm) -> String {
    format!("{:04}", if tm.year > 0 { tm.year } else { -(tm.year - 1) })
}

fn era(tm: &PgTm) -> &'static str {
    if tm.year <= 0 { " BC" } else { "" }
}

/// The day and the month, by DateOrder
fn day_month(tm: &PgTm, sep: char, order: DateOrder) -> String {
    if order == DateOrder::Dmy { format!("{:02}{sep}{:02}", tm.mday, tm.mon) } else { format!("{:02}{sep}{:02}", tm.mon, tm.mday) }
}

/// EncodeDateOnly()
pub fn encode_date_only(tm: &PgTm, style: DateStyle, order: DateOrder) -> String {
    let y = year(tm);
    let d = match style {
        DateStyle::Iso | DateStyle::Xsd => format!("{y}-{:02}-{:02}", tm.mon, tm.mday),
        DateStyle::Sql => format!("{}/{y}", day_month(tm, '/', order)),
        DateStyle::German => format!("{:02}.{:02}.{y}", tm.mday, tm.mon),
        DateStyle::Postgres => format!("{}-{y}", day_month(tm, '-', order)),
    };
    d + era(tm)
}

/// EncodeTimeOnly()
pub fn encode_time_only(tm: &PgTm, tz: Option<i32>, style: DateStyle) -> String {
    let t = format!("{:02}:{:02}:{}", tm.hour, tm.min, seconds(tm.sec, tm.fsec, true));
    match tz {
        Some(tz) => t + &encode_timezone(tz, style),
        None => t,
    }
}

const DAY_NAMES: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
const MONTH_NAMES: [&str; 12] = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];

/// EncodeDateTime(); `zone`: the offset and the zone's abbreviation
pub fn encode_datetime(tm: &PgTm, zone: Option<(i32, Option<&str>)>, style: DateStyle, order: DateOrder) -> String {
    let y = year(tm);
    let time = format!("{:02}:{:02}:{}", tm.hour, tm.min, seconds(tm.sec, tm.fsec, true));
    // MAXTZLEN is 10
    let abbrev = |space: &str| match zone {
        Some((_, Some(n))) => format!(" {}", n.chars().take(10).collect::<String>()),
        Some((tz, None)) => format!("{space}{}", encode_timezone(tz, style)),
        None => String::new(),
    };
    let s = match style {
        DateStyle::Iso | DateStyle::Xsd => {
            let sep = if style == DateStyle::Iso { ' ' } else { 'T' };
            format!("{y}-{:02}-{:02}{sep}{time}{}", tm.mon, tm.mday, zone.map_or(String::new(), |z| encode_timezone(z.0, style)))
        }
        DateStyle::Sql => format!("{}/{y} {time}{}", day_month(tm, '/', order), abbrev("")),
        DateStyle::German => format!("{:02}.{:02}.{y} {time}{}", tm.mday, tm.mon, abbrev("")),
        DateStyle::Postgres => {
            // Day Mon hh:mm:ss yyyy tz
            let wday = DAY_NAMES[(date2j(tm.year as i64, tm.mon, tm.mday) + 1).rem_euclid(7) as usize];
            let mon = MONTH_NAMES[(tm.mon - 1) as usize];
            let date = if order == DateOrder::Dmy { format!("{:02} {mon}", tm.mday) } else { format!("{mon} {:02}", tm.mday) };
            format!("{wday} {date} {time} {y}{}", abbrev(" "))
        }
    };
    s + era(tm)
}

/// EncodeInterval()
pub fn encode_interval(months: i32, days: i32, micros: i64, style: IntervalStyle) -> String {
    let (mut year, mut mon, mut mday) = (months / 12, months % 12, days as i64);
    let mut hour = micros / USECS_PER_HOUR;
    let mut min = (micros % USECS_PER_HOUR / USECS_PER_MINUTE) as i32;
    let mut sec = (micros % USECS_PER_MINUTE / USECS_PER_SEC) as i32;
    let mut fsec = (micros % USECS_PER_SEC) as i32;
    let mut out = String::new();
    let (mut is_before, mut is_zero) = (false, true);
    match style {
        IntervalStyle::SqlStandard => {
            let all = [year as i64, mon as i64, mday, hour, min as i64, sec as i64, fsec as i64];
            let (negative, positive) = (all.iter().any(|v| *v < 0), all.iter().any(|v| *v > 0));
            let year_month = year != 0 || mon != 0;
            let day_time = all[2..].iter().any(|v| *v != 0);
            let standard = !(negative && positive) && !(year_month && day_time);
            if negative && standard {
                // a leading sign is for all fields
                out.push('-');
                (year, mon, mday, hour, min, sec, fsec) = (-year, -mon, -mday, -hour, -min, -sec, -fsec);
            }
            let secs = seconds(sec, fsec, true);
            if !negative && !positive {
                out.push('0');
            } else if !standard {
                // signs on every part, to be sure that it reads back
                let sign = |neg: bool| if neg { '-' } else { '+' };
                out = format!(
                    "{}{}-{} {}{} {}{}:{:02}:{secs}",
                    sign(year < 0 || mon < 0),
                    year.abs(),
                    mon.abs(),
                    sign(mday < 0),
                    mday.abs(),
                    sign(hour < 0 || min < 0 || sec < 0 || fsec < 0),
                    hour.abs(),
                    min.abs()
                );
            } else if year_month {
                out += &format!("{year}-{mon}");
            } else if mday != 0 {
                out += &format!("{mday} {hour}:{min:02}:{secs}");
            } else {
                out += &format!("{hour}:{min:02}:{secs}");
            }
        }
        IntervalStyle::Iso8601 => {
            if months == 0 && days == 0 && micros == 0 {
                return "PT0S".into();
            }
            // AddISO8601IntPart()
            let mut part = |v: i64, unit: char| {
                if v != 0 {
                    out += &format!("{v}{unit}");
                }
            };
            part(year as i64, 'Y');
            part(mon as i64, 'M');
            part(mday, 'D');
            out.insert(0, 'P');
            if micros != 0 {
                out.push('T');
                let mut part = |v: i64, unit: char| {
                    if v != 0 {
                        out += &format!("{v}{unit}");
                    }
                };
                part(hour, 'H');
                part(min as i64, 'M');
                if sec != 0 || fsec != 0 {
                    if sec < 0 || fsec < 0 {
                        out.push('-');
                    }
                    out += &seconds(sec, fsec, false);
                    out.push('S');
                }
            }
        }
        IntervalStyle::Postgres => {
            // AddPostgresIntPart()
            for (v, unit) in [(year as i64, "year"), (mon as i64, "mon"), (mday, "day")] {
                if v != 0 {
                    out += &format!("{}{}{v} {unit}{}", if is_zero { "" } else { " " }, if is_before && v > 0 { "+" } else { "" }, if v != 1 { "s" } else { "" });
                    is_before = v < 0;
                    is_zero = false;
                }
            }
            if is_zero || micros != 0 {
                let sign = if micros < 0 {
                    "-"
                } else if is_before {
                    "+"
                } else {
                    ""
                };
                out += &format!("{}{sign}{:02}:{:02}:{}", if is_zero { "" } else { " " }, hour.abs(), min.abs(), seconds(sec, fsec, true));
            }
        }
        IntervalStyle::PostgresVerbose => {
            out.push('@');
            // AddVerboseIntPart(): the first field's sign is for all
            for (v, unit) in [(year as i64, "year"), (mon as i64, "mon"), (mday, "day"), (hour, "hour"), (min as i64, "min")] {
                if v == 0 {
                    continue;
                }
                let mut v = v;
                if is_zero {
                    is_before = v < 0;
                    v = v.abs();
                } else if is_before {
                    v = -v;
                }
                out += &format!(" {v} {unit}{}", if v == 1 { "" } else { "s" });
                is_zero = false;
            }
            if sec != 0 || fsec != 0 {
                out.push(' ');
                if sec < 0 || (sec == 0 && fsec < 0) {
                    if is_zero {
                        is_before = true;
                    } else if !is_before {
                        out.push('-');
                    }
                } else if is_before {
                    out.push('-');
                }
                out += &seconds(sec, fsec, false);
                out += if sec.abs() != 1 || fsec != 0 { " secs" } else { " sec" };
                is_zero = false;
            }
            if is_zero {
                out += " 0";
            }
            if is_before {
                out += " ago";
            }
        }
    }
    out
}

/// check_datestyle(): the new style and order, by the old ones, or the
/// errdetail()
pub fn parse_datestyle(value: &str, old: (DateStyle, DateOrder)) -> Result<(DateStyle, DateOrder), String> {
    const CONFLICT: &str = "Conflicting \"DateStyle\" specifications.";
    let (mut style, mut order) = old;
    let (mut have_style, mut have_order) = (false, false);
    for tok in value.split(',').map(|t| t.trim().trim_matches('"').to_ascii_lowercase()) {
        let t = tok.as_str();
        let new_style = match t {
            "iso" => Some(DateStyle::Iso),
            "sql" => Some(DateStyle::Sql),
            "german" => Some(DateStyle::German),
            _ if t.starts_with("postgres") => Some(DateStyle::Postgres),
            _ => None,
        };
        let new_order = match t {
            "ymd" => Some(DateOrder::Ymd),
            "us" | "mdy" => Some(DateOrder::Mdy),
            _ if t.starts_with("dmy") || t.starts_with("euro") => Some(DateOrder::Dmy),
            _ if t.starts_with("noneuro") => Some(DateOrder::Mdy),
            _ => None,
        };
        if let Some(s) = new_style {
            if have_style && style != s {
                return Err(CONFLICT.into());
            }
            style = s;
            have_style = true;
            // GERMAN also sets DMY, unless the order was given
            if s == DateStyle::German && !have_order {
                order = DateOrder::Dmy;
            }
        } else if let Some(o) = new_order {
            if have_order && order != o {
                return Err(CONFLICT.into());
            }
            order = o;
            have_order = true;
        } else if t == "default" {
            if !have_style {
                style = DateStyle::Iso;
            }
            if !have_order {
                order = DateOrder::Mdy;
            }
        } else if t.is_empty() {
            return Err("List syntax is invalid.".into());
        } else {
            return Err(format!("Unrecognized key word: \"{t}\"."));
        }
    }
    Ok((style, order))
}

/// The value of DateStyle as SHOW gives it
pub fn show_datestyle(style: DateStyle, order: DateOrder) -> String {
    let s = match style {
        DateStyle::Iso | DateStyle::Xsd => "ISO",
        DateStyle::Sql => "SQL",
        DateStyle::German => "German",
        DateStyle::Postgres => "Postgres",
    };
    let o = match order {
        DateOrder::Ymd => "YMD",
        DateOrder::Dmy => "DMY",
        DateOrder::Mdy => "MDY",
    };
    format!("{s}, {o}")
}

pub fn parse_intervalstyle(value: &str) -> Option<(IntervalStyle, &'static str)> {
    [
        (IntervalStyle::Postgres, "postgres"),
        (IntervalStyle::PostgresVerbose, "postgres_verbose"),
        (IntervalStyle::SqlStandard, "sql_standard"),
        (IntervalStyle::Iso8601, "iso_8601"),
    ]
    .into_iter()
    .find(|s| s.1.eq_ignore_ascii_case(value))
}
