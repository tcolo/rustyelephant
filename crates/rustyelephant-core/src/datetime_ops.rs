//! Date/time operators and functions (pg_operator / pg_proc entries for the
//! datetime types), plus to_char/to_timestamp/to_date (formatting.c subset).
//!
//! Portions Copyright (c) 1996-2026, PostgreSQL Global Development Group
//! Portions Copyright (c) 1994, Regents of the University of California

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
    DateAddTimeTz,
    CurrentTime,
    /// date_bin(): 2 timestamp, 3 timestamptz
    DateBin(u8),
    /// AT LOCAL: 1 timestamptz, 2 timestamp, 3 timetz
    AtLocal(u8),
    /// timezone(zone, timetz): false zone's name, true an interval
    TimeTzZone(bool),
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
    TstzAddIntervalZone,
    TstzSubIntervalZone,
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
        Datum::Time(v) | Datum::TimeTz(v, _) | Datum::Timestamp(v) | Datum::TimestampTz(v) => *v,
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
        // the day and its fraction, which is a quotient
        Field::Julian(days, usecs) => {
            if as_numeric {
                Datum::Numeric(Numeric::from_i64(days).add(&Numeric::from_i64(usecs).div(&Numeric::from_i64(USECS_PER_DAY))?)?)
            } else {
                // (the seconds and their fraction are added first)
                Datum::Float8(days as f64 + ((usecs / USECS_PER_SEC) as f64 + (usecs % USECS_PER_SEC) as f64 / 1e6) / 86400.0)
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
                Field::Julian(d, _) => Field::Int(d),
                f => f,
            }
        }
        1 | 5 => {
            let t = i(x);
            let (ty, zone) = match x {
                Datum::TimeTz(_, z) => ("time with time zone", Some(*z as i64)),
                _ => ("time without time zone", None),
            };
            let name = field_name(field).ok_or_else(|| PgError::new(code::INVALID_PARAMETER_VALUE, format!("unit \"{field}\" not recognized for type {ty}")))?;
            match name {
                "microseconds" => Field::Int(t % USECS_PER_MINUTE),
                "milliseconds" => Field::Scaled((t % USECS_PER_MINUTE) as i128, 3),
                "second" => Field::Scaled((t % USECS_PER_MINUTE) as i128, 6),
                "minute" => Field::Int(t % USECS_PER_HOUR / USECS_PER_MINUTE),
                "hour" => Field::Int(t / USECS_PER_HOUR),
                // timetz_part_common(): the zone is added as a float
                "epoch" if !numeric && zone.is_some() => return Ok(Datum::Float8(t as f64 / 1e6 - zone.unwrap_or(0) as f64)),
                "epoch" => Field::Scaled((t - zone.unwrap_or(0) * USECS_PER_SEC) as i128, 6),
                "timezone" if zone.is_some() => Field::Int(zone.unwrap_or(0)),
                "timezone_hour" if zone.is_some() => Field::Int(zone.unwrap_or(0) / 3600),
                "timezone_minute" if zone.is_some() => Field::Int(zone.unwrap_or(0) / 60 % 60),
                _ => return Err(PgError::new(code::FEATURE_NOT_SUPPORTED, format!("unit \"{field}\" not supported for type {ty}"))),
            }
        }
        2 => ts_field(field, i(x), None, None, "timestamp without time zone")?,
        3 => {
            let t = i(x);
            let (local, off, _) = tz_to_local(t, &tz);
            ts_field(field, local, Some(t), Some(off), "timestamp with time zone")?
        }
        // interval_part_common(): the parts are added as floats
        _ if !numeric && field_name(field) == Some("epoch") && iv(x).is_finite() => {
            let v = iv(x);
            let day = 86400.0;
            return Ok(Datum::Float8(v.micros as f64 / 1e6 + 365.25 * day * (v.months / 12) as f64 + 30.0 * day * (v.months % 12) as f64 + day * v.days as f64));
        }
        _ => interval_field(field, &iv(x))?,
    };
    // tm_sec * 1000.0 + fsec / 1000.0, and tm_sec + fsec / 1000000.0
    if let (Field::Scaled(v, scale), false, Some("second" | "milliseconds")) = (&f, numeric, field_name(field)) {
        let (sec, fsec) = ((v / 1_000_000) as f64, (v % 1_000_000) as f64);
        return Ok(Datum::Float8(if *scale == 3 { sec * 1000.0 + fsec / 1000.0 } else { sec + fsec / 1e6 }));
    }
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
        DateSubInterval => Datum::Timestamp(timestamp_add(date_to_ts(i(&a[0]) as i32), &interval_neg(&iv(&a[1]))?)?),
        DateAddTime => Datum::Timestamp(date_to_ts(i(&a[0]) as i32) + i(&a[1])),
        TsAddInterval => Datum::Timestamp(timestamp_add(i(&a[0]), &iv(&a[1]))?),
        TsSubInterval => Datum::Timestamp(timestamp_add(i(&a[0]), &interval_neg(&iv(&a[1]))?)?),
        TsDiff | TstzDiff => Datum::Interval(timestamp_diff(i(&a[0]), i(&a[1]))?),
        TstzAddIntervalZone | TstzSubIntervalZone => {
            // date_add(), date_subtract() with a zone
            let own = crate::datetime::ctx();
            crate::datetime::set_ctx(crate::datetime::Ctx { tz: zone_arg(&a[2])?, ..own.clone() });
            let v = if op == TstzSubIntervalZone { interval_neg(&iv(&a[1])) } else { Ok(iv(&a[1])) };
            let r = v.and_then(|v| timestamptz_add(i(&a[0]), &v));
            crate::datetime::set_ctx(own);
            Datum::TimestampTz(r?)
        }
        TstzAddInterval => Datum::TimestampTz(timestamptz_add(i(&a[0]), &iv(&a[1]))?),
        TstzSubInterval => Datum::TimestampTz(timestamptz_add(i(&a[0]), &interval_neg(&iv(&a[1]))?)?),
        TimeAddInterval | TimeSubInterval => {
            let v = iv(&a[1]);
            if !v.is_finite() {
                let m = if op == TimeAddInterval { "cannot add infinite interval to time" } else { "cannot subtract infinite interval from time" };
                return Err(PgError::new(code::DATETIME_VALUE_OUT_OF_RANGE, m));
            }
            let by = v.micros % USECS_PER_DAY;
            let t = (i(&a[0]) + if op == TimeAddInterval { by } else { -by }).rem_euclid(USECS_PER_DAY);
            match a[0] {
                Datum::TimeTz(_, z) => Datum::TimeTz(t, z),
                _ => Datum::Time(t),
            }
        }
        DateAddTimeTz => {
            let Datum::TimeTz(t, z) = a[1] else { return Ok(Datum::Null) };
            match date_to_ts(i(&a[0]) as i32) {
                d @ (TS_NOBEGIN | TS_NOEND) => Datum::TimestampTz(d),
                d => {
                    let r = d.checked_add(t - z as i64 * USECS_PER_SEC).filter(|r| ts_in_range(*r));
                    Datum::TimestampTz(r.ok_or_else(|| PgError::new(code::DATETIME_VALUE_OUT_OF_RANGE, "date out of range for timestamp"))?)
                }
            }
        }
        CurrentTime => {
            let (local, off, _) = tz_to_local(ctx().txn_start, &tz);
            Datum::TimeTz(local.rem_euclid(USECS_PER_DAY), off)
        }
        DateBin(_) => {
            // timestamp_bin()
            let (stride, t, origin) = (iv(&a[0]), i(&a[1]), i(&a[2]));
            let bad = |state: &'static str, m: &str| Err(PgError::new(state, m));
            const RANGE: &str = code::DATETIME_VALUE_OUT_OF_RANGE;
            if t == TS_NOBEGIN || t == TS_NOEND {
                return Ok(a[1].clone());
            }
            if origin == TS_NOBEGIN || origin == TS_NOEND {
                return bad(RANGE, "origin out of range");
            }
            if !stride.is_finite() {
                return bad(RANGE, "timestamps cannot be binned into infinite intervals");
            }
            if stride.months != 0 {
                return bad(code::FEATURE_NOT_SUPPORTED, "timestamps cannot be binned into intervals containing months or years");
            }
            let usecs = (stride.days as i64).checked_mul(USECS_PER_DAY).and_then(|d| d.checked_add(stride.micros));
            let Some(usecs) = usecs else { return bad(RANGE, "interval out of range") };
            if usecs <= 0 {
                return bad(RANGE, "stride must be greater than zero");
            }
            let Some(diff) = t.checked_sub(origin) else { return bad(RANGE, "interval out of range") };
            let r = origin.checked_add(diff.div_euclid(usecs) * usecs).filter(|r| ts_in_range(*r));
            let Some(r) = r else { return bad(RANGE, "timestamp out of range") };
            if matches!(a[1], Datum::TimestampTz(_)) { Datum::TimestampTz(r) } else { Datum::Timestamp(r) }
        }
        AtLocal(k) => match (k, &a[0]) {
            (1, Datum::TimestampTz(t)) => Datum::Timestamp(tz_to_local(*t, &tz).0),
            (_, Datum::Timestamp(t)) => Datum::TimestampTz(local_to_tz(*t, &tz)),
            (_, Datum::TimeTz(t, z)) => timetz_at(*t, *z, tz_to_local(ctx().txn_start, &tz).1),
            _ => Datum::Null,
        },
        TimeTzZone(interval) => {
            let Datum::TimeTz(t, z) = a[1] else { return Ok(Datum::Null) };
            let off = if interval { interval_zone(&iv(&a[0]))? } else { tz_to_local(ctx().txn_start, &zone_arg(&a[0])?).1 };
            timetz_at(t, z, off)
        }
        TimeDiff => Datum::Interval(Interval { months: 0, days: 0, micros: i(&a[0]) - i(&a[1]) }),
        IntervalAdd => Datum::Interval(interval_add(&iv(&a[0]), &iv(&a[1]))?),
        IntervalSub => Datum::Interval(interval_add(&iv(&a[0]), &interval_neg(&iv(&a[1]))?)?),
        IntervalNeg => Datum::Interval(interval_neg(&iv(&a[0]))?),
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
            let _waits = crate::interrupt::waits("Timeout", "PgSleep");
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
            // make_interval()
            let g = |k: usize| a.get(k).map(i).unwrap_or(0) as i32;
            let secs = a.get(6).map(f8).unwrap_or(0.0);
            let out = || PgError::new(code::DATETIME_VALUE_OUT_OF_RANGE, "interval out of range");
            let sum = |x: i32, by: i32, y: i32| x.checked_mul(by).and_then(|v| v.checked_add(y)).ok_or_else(out);
            let secs = (secs * 1e6).round_ties_even();
            // (a range check that is false for NaN)
            if !(secs >= i64::MIN as f64 && secs < -(i64::MIN as f64)) {
                return Err(out());
            }
            let time = (g(4) as i64 * USECS_PER_HOUR).checked_add(g(5) as i64 * USECS_PER_MINUTE).and_then(|t| t.checked_add(secs as i64)).ok_or_else(out)?;
            let v = Interval { months: sum(g(0), 12, g(1))?, days: sum(g(2), 7, g(3))?, micros: time };
            if !v.is_finite() {
                return Err(out());
            }
            Datum::Interval(v)
        }
        JustifyDays => Datum::Interval(justify_days(&iv(&a[0]))?),
        JustifyHours => Datum::Interval(justify_hours(&iv(&a[0]))?),
        JustifyInterval => Datum::Interval(justify_interval(&iv(&a[0]))?),
        IsFinite(_) => Datum::Bool(match &a[0] {
            Datum::Date(d) => *d != DATE_NOBEGIN && *d != DATE_NOEND,
            Datum::Timestamp(t) | Datum::TimestampTz(t) => *t != TS_NOBEGIN && *t != TS_NOEND,
            Datum::Interval(v) => v.is_finite(),
            _ => true,
        }),
        AtTimeZone(k) => {
            let t = i(&a[1]);
            let zone = match k {
                0 | 1 => zone_at(&a[0], t, k == 1)?,
                _ => Tz::Fixed(interval_zone(&iv(&a[0]))?, "interval".into()),
            };
            if t == TS_NOBEGIN || t == TS_NOEND {
                return Ok(if k % 2 == 0 { Datum::TimestampTz(t) } else { Datum::Timestamp(t) });
            }
            let r = if k % 2 == 0 { local_to_tz(t, &zone) } else { tz_to_local(t, &zone).0 };
            if !ts_in_range(r) {
                return Err(PgError::new(code::DATETIME_VALUE_OUT_OF_RANGE, "timestamp out of range"));
            }
            if k % 2 == 0 { Datum::TimestampTz(r) } else { Datum::Timestamp(r) }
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
        ToTimestampFmt => Datum::TimestampTz(crate::adt::formatting_dch::to_timestamp(&text(&a[0]), &text(&a[1]))?),
        ToDate => Datum::Date(crate::adt::formatting_dch::to_date(&text(&a[0]), &text(&a[1]))?),
    })
}

/// A timetz in another zone
fn timetz_at(t: i64, z: i32, off: i32) -> Datum {
    Datum::TimeTz((t + (off - z) as i64 * USECS_PER_SEC).rem_euclid(USECS_PER_DAY), off)
}

/// An interval as a zone: the offset, in seconds east
fn interval_zone(v: &Interval) -> PgResult<i32> {
    let bad = |what: &str| Err(PgError::new(code::INVALID_PARAMETER_VALUE, format!("interval time zone \"{}\" must {what}", interval_out(v))));
    if !v.is_finite() {
        return bad("be finite");
    }
    if v.months != 0 || v.days != 0 {
        return bad("not include months or days");
    }
    Ok((v.micros / USECS_PER_SEC) as i32)
}

/// The zone of AT TIME ZONE at a time (`utc`: a timestamptz). What an
/// abbreviation like MSK means depends on it.
fn zone_at(d: &Datum, t: i64, utc: bool) -> PgResult<Tz> {
    use crate::adt::datetime::{decode_timezone_abbrev, ZoneAbbrev};
    let word = text(d).to_ascii_lowercase();
    if let Ok(Some(ZoneAbbrev::Dynamic(z))) = decode_timezone_abbrev(&word) {
        let unix = |t: i64| (t.saturating_add(UNIX_TO_PG_USECS)).div_euclid(USECS_PER_SEC);
        let (at, usual) = if utc { (unix(t), z.offset_at(unix(t)).0) } else { (unix(t) - z.local_offset(unix(t)) as i64, z.local_offset(unix(t))) };
        return Ok(Tz::Fixed(z.interpret_abbrev(&word, at).unwrap_or(usual), word));
    }
    zone_arg(d)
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
