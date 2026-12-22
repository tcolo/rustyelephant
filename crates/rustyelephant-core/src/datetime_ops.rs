//! Date/time operators and functions (pg_operator / pg_proc entries for the
//! datetime types), plus to_char/to_timestamp/to_date (formatting.c subset).

use crate::datetime::*;
use crate::error::{PgError, PgResult, code};
use crate::numeric::Numeric;
use crate::types::Datum;

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum DtOp {
    DateAddInt,
    DateSubInt,
    DateDiff,
    DateAddInterval,
    DateSubInterval,
    DateAddTime,
    TsAddInterval,
    TsSubInterval,
    TsDiff,
    TstzAddInterval,
    TstzSubInterval,
    TstzDiff,
    TimeAddInterval,
    TimeSubInterval,
    TimeDiff,
    IntervalAdd,
    IntervalSub,
    IntervalNeg,
    IntervalMul,
    IntervalDiv,
    // functions
    Now,
    StatementTimestamp,
    ClockTimestamp,
    /// pg_sleep()
    Sleep,
    CurrentDate,
    LocalTime,
    LocalTimestamp,
    /// extract(field, x) -> numeric; x: 0 date, 1 time, 2 timestamp, 3 timestamptz, 4 interval
    Extract(u8),
    /// date_part(field, x) -> float8
    DatePart(u8),
    /// date_trunc(field, x): 2 timestamp, 3 timestamptz, 4 interval
    DateTrunc(u8),
    DateTruncZone,
    Age2,
    Age1,
    AgeTz2,
    AgeTz1,
    MakeDate,
    MakeTime,
    MakeTimestamp,
    MakeTimestampTz,
    MakeInterval,
    JustifyDays,
    JustifyHours,
    JustifyInterval,
    /// isfinite(x)
    IsFinite(u8),
    /// zone AT TIME ZONE: 0 timestamp->tstz, 1 tstz->timestamp, 2 zone given as interval for ts, 3 interval for tstz
    AtTimeZone(u8),
    /// to_char(x, fmt): 2 timestamp, 3 timestamptz, 4 interval
    ToChar(u8),
    ToTimestampEpoch,
    ToTimestampFmt,
    ToDate,
}

fn i(d: &Datum) -> i64 {
    match d {
        Datum::Date(v) => *v as i64,
        Datum::Time(v) | Datum::Timestamp(v) | Datum::TimestampTz(v) => *v,
        other => other.as_i64().unwrap_or(0),
    }
}

fn iv(d: &Datum) -> Interval {
    match d {
        Datum::Interval(v) => *v,
        _ => Interval::default(),
    }
}

fn text(d: &Datum) -> String {
    d.to_text().unwrap_or_default()
}

fn f8(d: &Datum) -> f64 {
    d.as_f64().unwrap_or(0.0)
}

fn date_range(v: i64) -> PgResult<Datum> {
    i32::try_from(v).map(Datum::Date).map_err(|_| PgError::new("22008", "date out of range"))
}

fn date_to_ts(d: i32) -> i64 {
    match d {
        DATE_NOBEGIN => TS_NOBEGIN,
        DATE_NOEND => TS_NOEND,
        _ => d as i64 * USECS_PER_DAY,
    }
}

fn field_datum(f: Field, as_numeric: bool) -> PgResult<Datum> {
    Ok(match f {
        Field::Null => Datum::Null,
        Field::Inf(neg) => {
            if as_numeric {
                Datum::Numeric(Numeric::parse(if neg { "-Infinity" } else { "Infinity" })?)
            } else {
                Datum::Float8(if neg { f64::NEG_INFINITY } else { f64::INFINITY })
            }
        }
        Field::Int(v) => {
            if as_numeric {
                Datum::Numeric(Numeric::from_i64(v))
            } else {
                Datum::Float8(v as f64)
            }
        }
        Field::Scaled(v, scale) => {
            if as_numeric {
                Datum::Numeric(Numeric::parse(&format!("{v}e-{scale}"))?)
            } else {
                Datum::Float8(v as f64 / 10f64.powi(scale as i32))
            }
        }
    })
}

fn extract(field: &str, x: &Datum, kind: u8, numeric: bool) -> PgResult<Datum> {
    let tz = session_tz();
    let f = match kind {
        0 => {
            // date: no time-of-day fields
            let d = match x {
                Datum::Date(d) => *d,
                _ => 0,
            };
            let name = field_name(field).unwrap_or("");
            if matches!(name, "hour" | "minute" | "second" | "milliseconds" | "microseconds" | "timezone" | "timezone_hour" | "timezone_minute") {
                return Err(PgError::new(code::FEATURE_NOT_SUPPORTED, format!("unit \"{field}\" not supported for type date")));
            }
            let t = date_to_ts(d);
            match ts_field(field, t, None, None, "date")? {
                // epoch of a date is a whole number of seconds
                Field::Scaled(v, 6) if name == "epoch" => Field::Int((v / 1_000_000) as i64),
                f => f,
            }
        }
        1 => {
            let t = i(x);
            let name = field_name(field).ok_or_else(|| PgError::new(code::INVALID_PARAMETER_VALUE, format!("unit \"{field}\" not recognized for type time without time zone")))?;
            match name {
                "microseconds" => Field::Int(t % USECS_PER_MINUTE),
                "milliseconds" => Field::Scaled((t % USECS_PER_MINUTE) as i128, 3),
                "second" => Field::Scaled((t % USECS_PER_MINUTE) as i128, 6),
                "minute" => Field::Int(t % USECS_PER_HOUR / USECS_PER_MINUTE),
                "hour" => Field::Int(t / USECS_PER_HOUR),
                "epoch" => Field::Scaled(t as i128, 6),
                _ => return Err(PgError::new(code::FEATURE_NOT_SUPPORTED, format!("unit \"{field}\" not supported for type time without time zone"))),
            }
        }
        2 => ts_field(field, i(x), None, None, "timestamp without time zone")?,
        3 => {
            let t = i(x);
            let (local, off, _) = tz_to_local(t, &tz);
            ts_field(field, local, Some(t), Some(off), "timestamp with time zone")?
        }
        _ => interval_field(field, &iv(x))?,
    };
    field_datum(f, numeric)
}

/// Strict datetime functions (NULL handling done by the caller).
pub fn call(op: DtOp, a: &[Datum]) -> PgResult<Datum> {
    use DtOp::*;
    let tz = session_tz();
    Ok(match op {
        DateAddInt => match a[0] {
            Datum::Date(DATE_NOBEGIN) | Datum::Date(DATE_NOEND) => a[0].clone(),
            _ => date_range(i(&a[0]) + i(&a[1]))?,
        },
        DateSubInt => match a[0] {
            Datum::Date(DATE_NOBEGIN) | Datum::Date(DATE_NOEND) => a[0].clone(),
            _ => date_range(i(&a[0]) - i(&a[1]))?,
        },
        DateDiff => {
            if [&a[0], &a[1]].iter().any(|d| matches!(d, Datum::Date(DATE_NOBEGIN) | Datum::Date(DATE_NOEND))) {
                return Err(PgError::new("22008", "cannot subtract infinite dates"));
            }
            Datum::Int4((i(&a[0]) - i(&a[1])) as i32)
        }
        DateAddInterval => Datum::Timestamp(timestamp_add(date_to_ts(i(&a[0]) as i32), &iv(&a[1]))?),
        DateSubInterval => Datum::Timestamp(timestamp_add(date_to_ts(i(&a[0]) as i32), &interval_neg(&iv(&a[1])))?),
        DateAddTime => Datum::Timestamp(date_to_ts(i(&a[0]) as i32) + i(&a[1])),
        TsAddInterval => Datum::Timestamp(timestamp_add(i(&a[0]), &iv(&a[1]))?),
        TsSubInterval => Datum::Timestamp(timestamp_add(i(&a[0]), &interval_neg(&iv(&a[1])))?),
        TsDiff | TstzDiff => Datum::Interval(timestamp_diff(i(&a[0]), i(&a[1]))?),
        TstzAddInterval => Datum::TimestampTz(timestamptz_add(i(&a[0]), &iv(&a[1]))?),
        TstzSubInterval => Datum::TimestampTz(timestamptz_add(i(&a[0]), &interval_neg(&iv(&a[1])))?),
        TimeAddInterval => Datum::Time((i(&a[0]) + iv(&a[1]).micros).rem_euclid(USECS_PER_DAY)),
        TimeSubInterval => Datum::Time((i(&a[0]) - iv(&a[1]).micros).rem_euclid(USECS_PER_DAY)),
        TimeDiff => Datum::Interval(Interval { months: 0, days: 0, micros: i(&a[0]) - i(&a[1]) }),
        IntervalAdd => Datum::Interval(interval_add(&iv(&a[0]), &iv(&a[1]))?),
        IntervalSub => Datum::Interval(interval_add(&iv(&a[0]), &interval_neg(&iv(&a[1])))?),
        IntervalNeg => Datum::Interval(interval_neg(&iv(&a[0]))),
        IntervalMul => {
            let (v, f) = if let Datum::Interval(x) = a[0] { (x, f8(&a[1])) } else { (iv(&a[1]), f8(&a[0])) };
            Datum::Interval(interval_mul(&v, f)?)
        }
        IntervalDiv => Datum::Interval(interval_div(&iv(&a[0]), f8(&a[1]))?),
        Now => Datum::TimestampTz(ctx().txn_start),
        StatementTimestamp => Datum::TimestampTz(ctx().stmt_start),
        ClockTimestamp => Datum::TimestampTz(now_usecs()),
        Sleep => {
            // in short steps, so that it can be cancelled
            let end = now_usecs() as f64 + f8(&a[0]) * 1e6;
            loop {
                crate::interrupt::check_for_interrupts()?;
                let left = end - now_usecs() as f64;
                if left.is_nan() || left <= 0.0 {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_micros(left.min(10_000.0) as u64));
            }
            Datum::Text(String::new())
        }
        CurrentDate => Datum::Date(tz_to_local(ctx().txn_start, &tz).0.div_euclid(USECS_PER_DAY) as i32),
        LocalTime => Datum::Time(tz_to_local(ctx().txn_start, &tz).0.rem_euclid(USECS_PER_DAY)),
        LocalTimestamp => Datum::Timestamp(tz_to_local(ctx().txn_start, &tz).0),
        Extract(k) => extract(&text(&a[0]), &a[1], k, true)?,
        DatePart(k) => extract(&text(&a[0]), &a[1], k, false)?,
        DateTrunc(2) => Datum::Timestamp(trunc_local(&text(&a[0]), i(&a[1]))?),
        DateTrunc(3) | DateTruncZone => {
            let zone = if op == DateTruncZone { zone_arg(&a[2])? } else { tz.clone() };
            let t = i(&a[1]);
            if t == TS_NOBEGIN || t == TS_NOEND {
                return Ok(a[1].clone());
            }
            let (local, _, _) = tz_to_local(t, &zone);
            let f = field_name(&text(&a[0])).unwrap_or("");
            let tr = trunc_local(&text(&a[0]), local)?;
            // sub-day truncation keeps the original offset (no re-resolution)
            if matches!(f, "hour" | "minute" | "second" | "milliseconds" | "microseconds") {
                Datum::TimestampTz(t - (local - tr))
            } else {
                Datum::TimestampTz(local_to_tz(tr, &zone))
            }
        }
        DateTrunc(_) => Datum::Interval(trunc_interval(&text(&a[0]), &iv(&a[1]))?),
        Age2 => Datum::Interval(age(i(&a[0]), i(&a[1]))?),
        Age1 => {
            let today = tz_to_local(ctx().txn_start, &tz).0.div_euclid(USECS_PER_DAY) * USECS_PER_DAY;
            Datum::Interval(age(today, i(&a[0]))?)
        }
        AgeTz2 => Datum::Interval(age(tz_to_local(i(&a[0]), &tz).0, tz_to_local(i(&a[1]), &tz).0)?),
        AgeTz1 => {
            let today = tz_to_local(ctx().txn_start, &tz).0.div_euclid(USECS_PER_DAY) * USECS_PER_DAY;
            Datum::Interval(age(today, tz_to_local(i(&a[0]), &tz).0)?)
        }
        MakeDate => {
            let (y, m, d) = (i(&a[0]), i(&a[1]), i(&a[2]));
            let y = if y < 0 { y + 1 } else { y };
            if y == 1 && i(&a[0]) == 0 || !(1..=12).contains(&m) || d < 1 || d > days_in_month(y, m as u32) as i64 {
                return Err(PgError::new("22008", format!("date field value out of range: {}-{:02}-{:02}", i(&a[0]), m, d)));
            }
            date_range(days_from_civil(y, m as u32, d as u32) - UNIX_TO_PG_DAYS)?
        }
        MakeTime => {
            let (h, m, s) = (i(&a[0]), i(&a[1]), f8(&a[2]));
            if !(0..24).contains(&h) || !(0..60).contains(&m) || !(0.0..60.0).contains(&s) {
                return Err(PgError::new("22008", format!("time field value out of range: {h}:{m:02}:{s:02}")));
            }
            Datum::Time(h * USECS_PER_HOUR + m * USECS_PER_MINUTE + (s * 1e6).round() as i64)
        }
        MakeTimestamp | MakeTimestampTz => {
            let d = call(MakeDate, &a[0..3])?;
            let t = call(MakeTime, &a[3..6])?;
            let local = date_to_ts(i(&d) as i32) + i(&t);
            if op == MakeTimestamp {
                Datum::Timestamp(local)
            } else {
                let zone = if a.len() > 6 { zone_arg(&a[6])? } else { tz.clone() };
                Datum::TimestampTz(local_to_tz(local, &zone))
            }
        }
        MakeInterval => {
            let g = |k: usize| a.get(k).map(i).unwrap_or(0);
            let secs = a.get(6).map(f8).unwrap_or(0.0);
            Datum::Interval(Interval {
                months: (g(0) * 12 + g(1)) as i32,
                days: (g(2) * 7 + g(3)) as i32,
                micros: g(4) * USECS_PER_HOUR + g(5) * USECS_PER_MINUTE + (secs * 1e6).round() as i64,
            })
        }
        JustifyDays => Datum::Interval(justify_days(&iv(&a[0]))),
        JustifyHours => Datum::Interval(justify_hours(&iv(&a[0]))),
        JustifyInterval => Datum::Interval(justify_interval(&iv(&a[0]))),
        IsFinite(_) => Datum::Bool(match &a[0] {
            Datum::Date(d) => *d != DATE_NOBEGIN && *d != DATE_NOEND,
            Datum::Timestamp(t) | Datum::TimestampTz(t) => *t != TS_NOBEGIN && *t != TS_NOEND,
            _ => true,
        }),
        AtTimeZone(k) => {
            let zone = match k {
                0 | 1 => zone_arg(&a[0])?,
                _ => Tz::Fixed((iv(&a[0]).micros / USECS_PER_SEC) as i32, "interval".into()),
            };
            let t = i(&a[1]);
            if k % 2 == 0 {
                Datum::TimestampTz(local_to_tz(t, &zone))
            } else {
                Datum::Timestamp(tz_to_local(t, &zone).0)
            }
        }
        ToChar(k) => {
            let fmt = text(&a[1]);
            match k {
                2 => Datum::Text(to_char_ts(i(&a[0]), None, &fmt)),
                3 => {
                    let (local, off, abbr) = tz_to_local(i(&a[0]), &tz);
                    Datum::Text(to_char_ts(local, Some((off, abbr)), &fmt))
                }
                _ => Datum::Text(to_char_interval(&iv(&a[0]), &fmt)),
            }
        }
        ToTimestampEpoch => {
            let s = f8(&a[0]);
            if s.is_infinite() {
                Datum::TimestampTz(if s > 0.0 { TS_NOEND } else { TS_NOBEGIN })
            } else if s.is_nan() {
                return Err(PgError::new("22008", "timestamp cannot be NaN"));
            } else {
                Datum::TimestampTz((s * 1e6).round() as i64 - UNIX_TO_PG_USECS)
            }
        }
        ToTimestampFmt => {
            let (local, zone) = parse_with_format(&text(&a[0]), &text(&a[1]))?;
            Datum::TimestampTz(match zone {
                Some(off) => local - off as i64 * USECS_PER_SEC,
                None => local_to_tz(local, &tz),
            })
        }
        ToDate => {
            let (local, _) = parse_with_format(&text(&a[0]), &text(&a[1]))?;
            date_range(local.div_euclid(USECS_PER_DAY))?
        }
    })
}

fn zone_arg(d: &Datum) -> PgResult<Tz> {
    let s = text(d);
    parse_zone(&s, true).ok_or_else(|| PgError::new(code::INVALID_PARAMETER_VALUE, format!("time zone \"{s}\" not recognized")))
}

// ----------------------------------------------------------------------
// to_char (formatting.c, common patterns)
// ----------------------------------------------------------------------

const MON_ABBR: [&str; 12] = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];
const MON_FULL: [&str; 12] = ["January", "February", "March", "April", "May", "June", "July", "August", "September", "October", "November", "December"];
const DAY_ABBR: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
const DAY_FULL: [&str; 7] = ["Sunday", "Monday", "Tuesday", "Wednesday", "Thursday", "Friday", "Saturday"];

/// Format patterns, longest first so prefixes match correctly.
const PATTERNS: &[&str] = &[
    "HH24", "HH12", "HH", "MI", "SS", "MS", "US", "SSSSS", "SSSS", "AM", "am", "PM", "pm", "A.M.", "a.m.", "P.M.", "p.m.", "YYYY", "YYY", "YY", "Y", "IYYY", "MONTH", "Month", "month", "MON",
    "Mon", "mon", "MM", "DAY", "Day", "day", "DY", "Dy", "dy", "DDD", "DD", "D", "ID", "IW", "WW", "Q", "J", "TZH", "TZM", "TZ", "tz", "OF", "CC", "FF1", "FF2", "FF3", "FF4", "FF5", "FF6",
];

struct FmtTok {
    text: String,
    fm: bool,
    pattern: bool,
    /// TH / th suffix: Some(uppercase)
    th: Option<bool>,
}

fn tokenize_fmt(fmt: &str) -> Vec<FmtTok> {
    let lit = |t: String| FmtTok { text: t, fm: false, pattern: false, th: None };
    let mut out = Vec::new();
    let b = fmt;
    let mut i = 0;
    while i < b.len() {
        let rest = &b[i..];
        if rest.starts_with('"') {
            let end = rest[1..].find('"').map(|e| e + 1).unwrap_or(rest.len());
            out.push(lit(rest[1..end.min(rest.len())].to_string()));
            i += (end + 1).min(rest.len());
            continue;
        }
        if rest.starts_with('\\') && rest.len() > 1 {
            let ch = rest[1..].chars().next().unwrap();
            out.push(lit(ch.to_string()));
            i += 1 + ch.len_utf8();
            continue;
        }
        let (fm, body) = if rest.starts_with("FM") || rest.starts_with("fm") { (true, &rest[2..]) } else { (false, rest) };
        // longest pattern wins ("Month" over "Mon", "SSSSS" over "SS")
        if let Some(p) = PATTERNS.iter().filter(|p| body.starts_with(**p)).max_by_key(|p| p.len()) {
            let mut len = p.len() + if fm { 2 } else { 0 };
            let after = &body[p.len()..];
            let th = if after.starts_with("TH") {
                Some(true)
            } else if after.starts_with("th") {
                Some(false)
            } else {
                None
            };
            if th.is_some() {
                len += 2;
            }
            out.push(FmtTok { text: p.to_string(), fm, pattern: true, th });
            i += len;
            continue;
        }
        let ch = rest.chars().next().unwrap();
        out.push(lit(ch.to_string()));
        i += ch.len_utf8();
    }
    out
}

fn ordinal(n: i64, upper: bool) -> &'static str {
    let s = match (n % 100, n % 10) {
        (11..=13, _) => "th",
        (_, 1) => "st",
        (_, 2) => "nd",
        (_, 3) => "rd",
        _ => "th",
    };
    if upper {
        match s {
            "st" => "ST",
            "nd" => "ND",
            "rd" => "RD",
            _ => "TH",
        }
    } else {
        s
    }
}

fn to_char_ts(local: i64, zone: Option<(i32, String)>, fmt: &str) -> String {
    if local == TS_NOBEGIN || local == TS_NOEND {
        return String::new();
    }
    let tm = Tm::from_pg_usecs(local);
    let days = tm.pg_days() + UNIX_TO_PG_DAYS;
    let dow = (days + 4).rem_euclid(7) as usize;
    let doy = days - days_from_civil(tm.year, 1, 1) + 1;
    let year = if tm.year > 0 { tm.year } else { 1 - tm.year };
    let mut out = String::new();
    for t in tokenize_fmt(fmt) {
        if !t.pattern {
            out.push_str(&t.text);
            continue;
        }
        let (base, th, fm) = (t.text.as_str(), t.th, t.fm);
        let num = |v: i64, w: usize| if fm { v.to_string() } else { format!("{v:0w$}") };
        let pad = |s: &str, w: usize| if fm { s.to_string() } else { format!("{s:<w$}") };
        let (s, n): (String, Option<i64>) = match base {
            "HH24" => (num(tm.hour as i64, 2), Some(tm.hour as i64)),
            "HH12" | "HH" => {
                let h = if tm.hour % 12 == 0 { 12 } else { tm.hour % 12 } as i64;
                (num(h, 2), Some(h))
            }
            "MI" => (num(tm.min as i64, 2), Some(tm.min as i64)),
            "SS" => (num(tm.sec as i64, 2), Some(tm.sec as i64)),
            "MS" => (num((tm.usec / 1000) as i64, 3), None),
            "US" => (num(tm.usec as i64, 6), None),
            "FF1" | "FF2" | "FF3" | "FF4" | "FF5" | "FF6" => {
                let d = base[2..].parse::<u32>().unwrap();
                (format!("{:0w$}", tm.usec / 10u32.pow(6 - d), w = d as usize), None)
            }
            "SSSS" | "SSSSS" => (((tm.hour * 3600 + tm.min * 60 + tm.sec) as i64).to_string(), None),
            "AM" | "PM" => ((if tm.hour >= 12 { "PM" } else { "AM" }).into(), None),
            "am" | "pm" => ((if tm.hour >= 12 { "pm" } else { "am" }).into(), None),
            "A.M." | "P.M." => ((if tm.hour >= 12 { "P.M." } else { "A.M." }).into(), None),
            "a.m." | "p.m." => ((if tm.hour >= 12 { "p.m." } else { "a.m." }).into(), None),
            "YYYY" => (num(year, 4), Some(year)),
            "YYY" => (num(year % 1000, 3), Some(year % 1000)),
            "YY" => (num(year % 100, 2), Some(year % 100)),
            "Y" => ((year % 10).to_string(), Some(year % 10)),
            "IYYY" => {
                let iy = crate::datetime::ts_field("isoyear", local, None, None, "").ok();
                let v = match iy {
                    Some(Field::Int(v)) => v,
                    _ => year,
                };
                (num(v, 4), Some(v))
            }
            "MONTH" => (pad(&MON_FULL[tm.mon as usize - 1].to_uppercase(), 9), None),
            "Month" => (pad(MON_FULL[tm.mon as usize - 1], 9), None),
            "month" => (pad(&MON_FULL[tm.mon as usize - 1].to_lowercase(), 9), None),
            "MON" => (MON_ABBR[tm.mon as usize - 1].to_uppercase(), None),
            "Mon" => (MON_ABBR[tm.mon as usize - 1].to_string(), None),
            "mon" => (MON_ABBR[tm.mon as usize - 1].to_lowercase(), None),
            "MM" => (num(tm.mon as i64, 2), Some(tm.mon as i64)),
            "DAY" => (pad(&DAY_FULL[dow].to_uppercase(), 9), None),
            "Day" => (pad(DAY_FULL[dow], 9), None),
            "day" => (pad(&DAY_FULL[dow].to_lowercase(), 9), None),
            "DY" => (DAY_ABBR[dow].to_uppercase(), None),
            "Dy" => (DAY_ABBR[dow].to_string(), None),
            "dy" => (DAY_ABBR[dow].to_lowercase(), None),
            "DDD" => (num(doy, 3), Some(doy)),
            "DD" => (num(tm.mday as i64, 2), Some(tm.mday as i64)),
            "D" => ((dow + 1).to_string(), Some(dow as i64 + 1)),
            "ID" => (((days + 3).rem_euclid(7) + 1).to_string(), None),
            "IW" | "WW" => {
                let w = if base == "IW" {
                    match crate::datetime::ts_field("week", local, None, None, "").ok() {
                        Some(Field::Int(v)) => v,
                        _ => 0,
                    }
                } else {
                    (doy - 1) / 7 + 1
                };
                (num(w, 2), Some(w))
            }
            "Q" => ((((tm.mon - 1) / 3) + 1).to_string(), None),
            "CC" => {
                let c = (year + 99) / 100;
                (num(c, 2), Some(c))
            }
            "J" => ((days + 2440588).to_string(), None),
            "TZ" | "tz" => {
                let a = zone.as_ref().map(|z| z.1.clone()).unwrap_or_default();
                (if base == "TZ" { a.to_uppercase() } else { a.to_lowercase() }, None)
            }
            "OF" => (zone.as_ref().map(|z| fmt_offset(z.0)).unwrap_or_default(), None),
            "TZH" => {
                let o = zone.as_ref().map(|z| z.0).unwrap_or(0);
                (format!("{}{:02}", if o < 0 { '-' } else { '+' }, o.abs() / 3600), None)
            }
            "TZM" => (format!("{:02}", zone.as_ref().map(|z| z.0.abs() % 3600 / 60).unwrap_or(0)), None),
            other => (other.to_string(), None),
        };
        out.push_str(&s);
        if let (Some(up), Some(v)) = (th, n) {
            out.push_str(ordinal(v, up));
        }
    }
    out
}

fn to_char_interval(v: &Interval, fmt: &str) -> String {
    // interval to_char uses the fields directly (no calendar)
    let mut out = String::new();
    let t = v.micros;
    for t0 in tokenize_fmt(fmt) {
        if !t0.pattern {
            out.push_str(&t0.text);
            continue;
        }
        let fm = t0.fm;
        let num = |x: i64, w: usize| if fm { x.to_string() } else { format!("{x:0w$}") };
        let s = match t0.text.as_str() {
            "HH24" | "HH" | "HH12" => num(t / USECS_PER_HOUR, 2),
            "MI" => num(t % USECS_PER_HOUR / USECS_PER_MINUTE, 2),
            "SS" => num(t % USECS_PER_MINUTE / USECS_PER_SEC, 2),
            "MS" => num(t % USECS_PER_SEC / 1000, 3),
            "US" => num(t % USECS_PER_SEC, 6),
            "DD" => num(v.days as i64, 2),
            "D" => v.days.to_string(),
            "MM" => num((v.months % 12) as i64, 2),
            "YYYY" => num((v.months / 12) as i64, 4),
            "YY" => num((v.months / 12 % 100) as i64, 2),
            other => other.to_string(),
        };
        out.push_str(&s);
    }
    out
}

/// to_timestamp(text, fmt) / to_date(text, fmt): returns local timestamp
/// and an explicit zone offset if the format had TZH/TZM/OF.
fn parse_with_format(input: &str, fmt: &str) -> PgResult<(i64, Option<i32>)> {
    let bad = |why: &str| PgError::new("22007", format!("invalid value \"{input}\" for \"{fmt}\": {why}"));
    let mut tm = Tm { year: 1, mon: 1, mday: 1, ..Default::default() };
    let mut pm: Option<bool> = None;
    let mut zone: Option<i32> = None;
    let s: Vec<char> = input.chars().collect();
    let mut pos = 0;
    let skip_space = |pos: &mut usize| {
        while *pos < s.len() && s[*pos].is_whitespace() {
            *pos += 1;
        }
    };
    let take_num = |pos: &mut usize, max: usize| -> Option<i64> {
        while *pos < s.len() && s[*pos] == ' ' {
            *pos += 1;
        }
        let start = *pos;
        if *pos < s.len() && (s[*pos] == '-' || s[*pos] == '+') {
            *pos += 1;
        }
        while *pos < s.len() && s[*pos].is_ascii_digit() && *pos - start < max {
            *pos += 1;
        }
        s[start..*pos].iter().collect::<String>().parse().ok()
    };
    for t in tokenize_fmt(fmt) {
        let base = t.text.as_str();
        let tok = &t.text;
        if !t.pattern {
            // literal text: skip the same number of characters (or whitespace)
            for ch in tok.chars() {
                if ch.is_whitespace() {
                    skip_space(&mut pos);
                } else if pos < s.len() && !s[pos].is_ascii_alphanumeric() {
                    pos += 1;
                } else if pos < s.len() && s[pos] == ch {
                    pos += 1;
                }
            }
            continue;
        }
        match base {
            "YYYY" | "IYYY" => tm.year = take_num(&mut pos, 6).ok_or_else(|| bad("year"))?,
            "YY" => tm.year = 2000 + take_num(&mut pos, 2).ok_or_else(|| bad("year"))?,
            "MM" => tm.mon = take_num(&mut pos, 2).ok_or_else(|| bad("month"))? as u32,
            "DD" => tm.mday = take_num(&mut pos, 2).ok_or_else(|| bad("day"))? as u32,
            "DDD" => {
                let d = take_num(&mut pos, 3).ok_or_else(|| bad("day of year"))?;
                let t = days_from_civil(tm.year, 1, 1) + d - 1;
                let (_, m, dd) = civil_from_days(t);
                tm.mon = m;
                tm.mday = dd;
            }
            "HH24" | "HH" | "HH12" => tm.hour = take_num(&mut pos, 2).ok_or_else(|| bad("hour"))? as u32,
            "MI" => tm.min = take_num(&mut pos, 2).ok_or_else(|| bad("minute"))? as u32,
            "SS" => tm.sec = take_num(&mut pos, 2).ok_or_else(|| bad("second"))? as u32,
            "MS" => tm.usec = take_num(&mut pos, 3).ok_or_else(|| bad("milliseconds"))? as u32 * 1000,
            "US" => tm.usec = take_num(&mut pos, 6).ok_or_else(|| bad("microseconds"))? as u32,
            "AM" | "PM" | "am" | "pm" | "A.M." | "P.M." | "a.m." | "p.m." => {
                skip_space(&mut pos);
                let w: String = s[pos..].iter().take(base.len()).collect();
                pm = Some(w.to_ascii_lowercase().starts_with('p'));
                pos += w.chars().count();
            }
            "Mon" | "MON" | "mon" | "Month" | "MONTH" | "month" => {
                skip_space(&mut pos);
                let rest: String = s[pos..].iter().collect::<String>().to_ascii_lowercase();
                let full = base.len() > 3;
                let (idx, len) = MON_FULL
                    .iter()
                    .enumerate()
                    .find_map(|(k, m)| {
                        let name = if full { m.to_ascii_lowercase() } else { m[..3].to_ascii_lowercase() };
                        rest.starts_with(&name).then_some((k, name.len()))
                    })
                    .ok_or_else(|| bad("month name"))?;
                tm.mon = idx as u32 + 1;
                pos += len;
            }
            "Dy" | "DY" | "dy" | "Day" | "DAY" | "day" => {
                skip_space(&mut pos);
                while pos < s.len() && s[pos].is_alphabetic() {
                    pos += 1;
                }
            }
            "TZH" => {
                let h = take_num(&mut pos, 3).ok_or_else(|| bad("time zone"))?;
                zone = Some(h as i32 * 3600 + zone.unwrap_or(0) % 3600);
            }
            "TZM" => {
                let m = take_num(&mut pos, 2).ok_or_else(|| bad("time zone"))? as i32;
                let z = zone.unwrap_or(0);
                zone = Some(z + if z < 0 { -m * 60 } else { m * 60 });
            }
            _ => return Err(PgError::new(code::FEATURE_NOT_SUPPORTED, format!("formatting field \"{base}\" is only supported in to_char"))),
        }
    }
    if let Some(p) = pm {
        if tm.hour > 12 || tm.hour == 0 {
            return Err(PgError::new("22008", format!("hour \"{}\" is invalid for the 12-hour clock", tm.hour)));
        }
        tm.hour = match (p, tm.hour) {
            (true, 12) => 12,
            (true, h) => h + 12,
            (false, 12) => 0,
            (false, h) => h,
        };
    }
    if !(1..=12).contains(&tm.mon) || tm.mday < 1 || tm.mday > days_in_month(tm.year, tm.mon) || tm.hour > 23 || tm.min > 59 || tm.sec > 59 {
        return Err(PgError::new("22008", format!("date/time field value out of range: \"{input}\"")));
    }
    Ok((tm.to_pg_usecs().ok_or_else(|| PgError::new("22008", "timestamp out of range"))?, zone))
}
