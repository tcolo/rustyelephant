//! Data types and datums. Mirrors the role of src/backend/utils/adt/*:
//! each type has an input function (text -> datum), an output function
//! (datum -> text), comparison and cast rules.

use crate::error::{PgError, PgResult, code};
use crate::datetime::Interval;
use crate::numeric::Numeric;
use crate::pg_err;
use std::cmp::Ordering;
use std::fmt;

/// SQL data types. `Unknown` is the type of an untyped string literal or
/// parameter, which is resolved from context exactly as in PostgreSQL
/// (see parse_coerce.c).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum DataType {
    Bool,
    Int2,
    Int4,
    Int8,
    Float4,
    Float8,
    /// numeric(precision, scale); None = unconstrained
    Numeric(Option<(u32, i32)>),
    Text,
    Varchar(Option<u32>),
    Char(u32),
    Date,
    /// time(p) without time zone
    Time(Option<u32>),
    /// timestamp(p) without time zone
    Timestamp(Option<u32>),
    /// timestamp(p) with time zone
    TimestampTz(Option<u32>),
    Interval,
    Unknown,
}

impl DataType {
    /// PostgreSQL type OID (pg_type.oid), used on the wire.
    pub fn oid(&self) -> u32 {
        match self {
            DataType::Bool => 16,
            DataType::Int2 => 21,
            DataType::Int4 => 23,
            DataType::Int8 => 20,
            DataType::Float4 => 700,
            DataType::Float8 => 701,
            DataType::Numeric(_) => 1700,
            DataType::Text => 25,
            DataType::Varchar(_) => 1043,
            DataType::Char(_) => 1042,
            DataType::Date => 1082,
            DataType::Time(_) => 1083,
            DataType::Timestamp(_) => 1114,
            DataType::TimestampTz(_) => 1184,
            DataType::Interval => 1186,
            DataType::Unknown => 705,
        }
    }

    /// Name as `format_type()` would print it.
    pub fn name(&self) -> String {
        match self {
            DataType::Bool => "boolean".into(),
            DataType::Int2 => "smallint".into(),
            DataType::Int4 => "integer".into(),
            DataType::Int8 => "bigint".into(),
            DataType::Float4 => "real".into(),
            DataType::Float8 => "double precision".into(),
            DataType::Numeric(None) => "numeric".into(),
            DataType::Numeric(Some((p, s))) => format!("numeric({p},{s})"),
            DataType::Text => "text".into(),
            DataType::Varchar(None) => "character varying".into(),
            DataType::Varchar(Some(n)) => format!("character varying({n})"),
            DataType::Char(n) => format!("character({n})"),
            DataType::Date => "date".into(),
            DataType::Time(None) => "time without time zone".into(),
            DataType::Time(Some(p)) => format!("time({p}) without time zone"),
            DataType::Timestamp(None) => "timestamp without time zone".into(),
            DataType::Timestamp(Some(p)) => format!("timestamp({p}) without time zone"),
            DataType::TimestampTz(None) => "timestamp with time zone".into(),
            DataType::TimestampTz(Some(p)) => format!("timestamp({p}) with time zone"),
            DataType::Interval => "interval".into(),
            DataType::Unknown => "unknown".into(),
        }
    }

    /// Short internal name (typname), used for output column labels of casts.
    pub fn typname(&self) -> &'static str {
        match self {
            DataType::Bool => "bool",
            DataType::Int2 => "int2",
            DataType::Int4 => "int4",
            DataType::Int8 => "int8",
            DataType::Float4 => "float4",
            DataType::Float8 => "float8",
            DataType::Numeric(_) => "numeric",
            DataType::Text => "text",
            DataType::Varchar(_) => "varchar",
            DataType::Char(_) => "bpchar",
            DataType::Date => "date",
            DataType::Time(_) => "time",
            DataType::Timestamp(_) => "timestamp",
            DataType::TimestampTz(_) => "timestamptz",
            DataType::Interval => "interval",
            DataType::Unknown => "unknown",
        }
    }

    /// Resolve a type name as written in SQL (see TypeName handling in gram.y).
    pub fn from_sql_name(name: &str, typmod: Option<u32>) -> PgResult<DataType> {
        Self::from_sql_name_mods(name, typmod, None)
    }

    pub fn from_sql_name_mods(name: &str, typmod: Option<u32>, scale: Option<i32>) -> PgResult<DataType> {
        Ok(match name {
            "bool" | "boolean" => DataType::Bool,
            "int2" | "smallint" => DataType::Int2,
            "int" | "int4" | "integer" => DataType::Int4,
            "int8" | "bigint" => DataType::Int8,
            "float4" | "real" => DataType::Float4,
            "float8" | "double precision" | "float" => DataType::Float8,
            "numeric" | "decimal" => match typmod {
                None => DataType::Numeric(None),
                Some(p) => {
                    let sc = scale.unwrap_or(0);
                    if !(1..=crate::numeric::NUMERIC_MAX_PRECISION).contains(&p) {
                        return pg_err!(code::INVALID_PARAMETER_VALUE, "NUMERIC precision {p} must be between 1 and {}", crate::numeric::NUMERIC_MAX_PRECISION);
                    }
                    if !(-1000..=1000).contains(&sc) {
                        return pg_err!(code::INVALID_PARAMETER_VALUE, "NUMERIC scale {sc} must be between -1000 and 1000");
                    }
                    DataType::Numeric(Some((p, sc)))
                }
            },
            "text" => DataType::Text,
            "varchar" | "character varying" => DataType::Varchar(typmod),
            "char" | "character" | "bpchar" => DataType::Char(typmod.unwrap_or(1)),
            "date" => DataType::Date,
            "time" | "time without time zone" => DataType::Time(check_prec(typmod)?),
            "timestamp" | "timestamp without time zone" => DataType::Timestamp(check_prec(typmod)?),
            "timestamptz" | "timestamp with time zone" => DataType::TimestampTz(check_prec(typmod)?),
            "interval" => DataType::Interval,
            "timetz" | "time with time zone" => {
                return pg_err!(code::FEATURE_NOT_SUPPORTED, "type time with time zone is not implemented yet");
            }
            _ => return pg_err!(code::UNDEFINED_OBJECT, "type \"{name}\" does not exist"),
        })
    }

    pub fn is_integer(&self) -> bool {
        matches!(self, DataType::Int2 | DataType::Int4 | DataType::Int8)
    }
    pub fn is_float(&self) -> bool {
        matches!(self, DataType::Float4 | DataType::Float8)
    }
    /// numeric category (pg_type.typcategory = 'N')
    pub fn is_numeric(&self) -> bool {
        self.is_integer() || self.is_float() || self.is_decimal()
    }
    pub fn is_decimal(&self) -> bool {
        matches!(self, DataType::Numeric(_))
    }
    /// date, timestamp, timestamptz (pg_type category 'D', ordered by preference)
    pub fn datetime_rank(&self) -> Option<u8> {
        match self {
            DataType::Date => Some(1),
            DataType::Timestamp(_) => Some(2),
            DataType::TimestampTz(_) => Some(3),
            _ => None,
        }
    }
    pub fn is_datetime(&self) -> bool {
        matches!(self, DataType::Date | DataType::Time(_) | DataType::Timestamp(_) | DataType::TimestampTz(_) | DataType::Interval)
    }
    /// Same type ignoring typmods (precision, length).
    pub fn same_base(&self, o: &DataType) -> bool {
        std::mem::discriminant(self) == std::mem::discriminant(o)
    }

    pub fn is_string(&self) -> bool {
        matches!(self, DataType::Text | DataType::Varchar(_) | DataType::Char(_))
    }

    /// Category + preference like pg_type.typcategory/typispreferred.
    /// Higher rank wins when promoting numeric operands.
    fn numeric_rank(&self) -> u8 {
        match self {
            DataType::Int2 => 1,
            DataType::Int4 => 2,
            DataType::Int8 => 3,
            DataType::Numeric(_) => 4,
            DataType::Float4 => 5,
            DataType::Float8 => 6,
            _ => 0,
        }
    }

    /// Common type for two numeric operands (implicit cast resolution).
    pub fn numeric_common(a: &DataType, b: &DataType) -> DataType {
        let t = if a.numeric_rank() >= b.numeric_rank() { a } else { b };
        match t {
            DataType::Numeric(_) => DataType::Numeric(None),
            other => other.clone(),
        }
    }
}

impl fmt::Display for DataType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.name())
    }
}

/// A single value. `Null` carries no type; the type lives in the plan.
#[derive(Debug, Clone, PartialEq)]
pub enum Datum {
    Null,
    Bool(bool),
    Int2(i16),
    Int4(i32),
    Int8(i64),
    Float4(f32),
    Float8(f64),
    Numeric(Numeric),
    Text(String),
    /// days since 2000-01-01
    Date(i32),
    /// microseconds since midnight
    Time(i64),
    /// microseconds since 2000-01-01 (no zone)
    Timestamp(i64),
    /// microseconds since 2000-01-01 UTC
    TimestampTz(i64),
    Interval(Interval),
}

impl Datum {
    pub fn is_null(&self) -> bool {
        matches!(self, Datum::Null)
    }

    pub fn as_i64(&self) -> Option<i64> {
        match self {
            Datum::Int2(v) => Some(*v as i64),
            Datum::Int4(v) => Some(*v as i64),
            Datum::Int8(v) => Some(*v),
            _ => None,
        }
    }

    pub fn as_f64(&self) -> Option<f64> {
        match self {
            Datum::Float4(v) => Some(*v as f64),
            Datum::Float8(v) => Some(*v),
            Datum::Numeric(n) => Some(n.to_f64()),
            other => other.as_i64().map(|v| v as f64),
        }
    }

    /// Numeric value of any number datum (int -> numeric is exact).
    pub fn as_numeric(&self) -> Option<Numeric> {
        match self {
            Datum::Numeric(n) => Some(n.clone()),
            Datum::Float4(_) | Datum::Float8(_) => Numeric::from_f64(self.as_f64()?).ok(),
            other => other.as_i64().map(Numeric::from_i64),
        }
    }

    pub fn as_bool(&self) -> Option<bool> {
        match self {
            Datum::Bool(b) => Some(*b),
            _ => None,
        }
    }

    /// Type output function (e.g. int4out, float8out, boolout).
    /// Returns None for NULL.
    pub fn to_text(&self) -> Option<String> {
        Some(match self {
            Datum::Null => return None,
            Datum::Bool(b) => if *b { "t" } else { "f" }.to_string(),
            Datum::Int2(v) => v.to_string(),
            Datum::Int4(v) => v.to_string(),
            Datum::Int8(v) => v.to_string(),
            Datum::Float4(v) => float4_out(*v),
            Datum::Float8(v) => float_out(*v),
            Datum::Numeric(n) => n.to_string(),
            Datum::Text(s) => s.clone(),
            Datum::Date(d) => crate::datetime::date_out(*d),
            Datum::Time(t) => crate::datetime::time_out(*t),
            Datum::Timestamp(t) => crate::datetime::timestamp_out(*t),
            Datum::TimestampTz(t) => crate::datetime::timestamptz_out(*t),
            Datum::Interval(v) => crate::datetime::interval_out(v),
        })
    }
}

/// float8out with extra_float_digits = 1 (the default since PG 12):
/// shortest representation that round-trips.
pub fn float_out(v: f64) -> String {
    if v.is_nan() {
        "NaN".into()
    } else if v.is_infinite() {
        if v > 0.0 { "Infinity".into() } else { "-Infinity".into() }
    } else if v == 0.0 && v.is_sign_negative() {
        "-0".into()
    } else {
        let abs = v.abs();
        if abs != 0.0 && !(1e-4..1e15).contains(&abs) {
            // PostgreSQL switches to exponent notation like printf %g
            let s = format!("{:e}", v);
            // Rust: 1e20 -> "1e20"; PG prints "1e+20"
            if let Some((m, e)) = s.split_once('e') {
                let (sign, digits) = if let Some(d) = e.strip_prefix('-') { ("-", d) } else { ("+", e) };
                let digits = if digits.len() < 2 { format!("0{digits}") } else { digits.to_string() };
                return format!("{m}e{sign}{digits}");
            }
            s
        } else {
            format!("{}", v)
        }
    }
}

/// float4out: shortest representation that round-trips as float4.
pub fn float4_out(v: f32) -> String {
    if v.is_nan() || v.is_infinite() || v == 0.0 {
        return float_out(v as f64);
    }
    let abs = v.abs();
    if !(1e-4..1e15).contains(&abs) {
        let s = format!("{:e}", v);
        if let Some((m, e)) = s.split_once('e') {
            let (sign, digits) = if let Some(d) = e.strip_prefix('-') { ("-", d) } else { ("+", e) };
            let digits = if digits.len() < 2 { format!("0{digits}") } else { digits.to_string() };
            return format!("{m}e{sign}{digits}");
        }
        return s;
    }
    format!("{}", v)
}

/// Type input functions (int4in, boolin, float8in, ...).
pub fn datum_from_text(s: &str, ty: &DataType) -> PgResult<Datum> {
    let bad = || {
        PgError::new(
            code::INVALID_TEXT_REPRESENTATION,
            format!("invalid input syntax for type {}: \"{}\"", ty.name(), s),
        )
    };
    let t = s.trim();
    Ok(match ty {
        DataType::Bool => match t.to_ascii_lowercase().as_str() {
            "t" | "true" | "yes" | "y" | "on" | "1" => Datum::Bool(true),
            "f" | "false" | "no" | "n" | "off" | "0" => Datum::Bool(false),
            _ => return Err(bad()),
        },
        DataType::Int2 => {
            let v: i64 = t.parse().map_err(|_| bad())?;
            Datum::Int2(i16::try_from(v).map_err(|_| out_of_range_input(s, ty))?)
        }
        DataType::Int4 => {
            let v: i64 = t.parse().map_err(|_| {
                if t.chars().all(|c| c.is_ascii_digit() || c == '-' || c == '+') && !t.is_empty() {
                    out_of_range_input(s, ty)
                } else {
                    bad()
                }
            })?;
            Datum::Int4(i32::try_from(v).map_err(|_| out_of_range_input(s, ty))?)
        }
        DataType::Int8 => Datum::Int8(t.parse().map_err(|_| bad())?),
        DataType::Float4 | DataType::Float8 => {
            let v = match t.to_ascii_lowercase().as_str() {
                "nan" => f64::NAN,
                "infinity" | "inf" | "+infinity" | "+inf" => f64::INFINITY,
                "-infinity" | "-inf" => f64::NEG_INFINITY,
                _ => t.parse::<f64>().map_err(|_| bad())?,
            };
            if matches!(ty, DataType::Float4) { Datum::Float4(v as f32) } else { Datum::Float8(v) }
        }
        DataType::Numeric(m) => {
            let n = Numeric::parse(s)?;
            match m {
                Some((p, sc)) => Datum::Numeric(n.apply_typmod(*p, *sc)?),
                None => Datum::Numeric(n),
            }
        }
        DataType::Text | DataType::Unknown => Datum::Text(s.to_string()),
        DataType::Date => Datum::Date(crate::datetime::date_in(s)?),
        DataType::Time(p) => Datum::Time(round_prec(crate::datetime::time_in(s)?, *p)),
        DataType::Timestamp(p) => Datum::Timestamp(round_prec(crate::datetime::timestamp_in(s)?, *p)),
        DataType::TimestampTz(p) => Datum::TimestampTz(round_prec(crate::datetime::timestamptz_in(s)?, *p)),
        DataType::Interval => Datum::Interval(crate::datetime::interval_in(s)?),
        DataType::Varchar(n) => Datum::Text(check_length(s, *n, false)?),
        DataType::Char(n) => Datum::Text(check_length(s, Some(*n), true)?),
    })
}

fn check_prec(p: Option<u32>) -> PgResult<Option<u32>> {
    match p {
        Some(p) if p > 6 => Ok(Some(6)), // PostgreSQL warns and reduces to 6
        other => Ok(other),
    }
}

/// AdjustTimestampForTypmod(): round microseconds to `p` fractional digits.
pub fn round_prec(t: i64, p: Option<u32>) -> i64 {
    let Some(p) = p else { return t };
    if p >= 6 || t == i64::MIN || t == i64::MAX {
        return t;
    }
    let scale = 10i64.pow(6 - p);
    let half = scale / 2;
    if t >= 0 { (t + half) / scale * scale } else { -((-t + half) / scale * scale) }
}

fn out_of_range_input(s: &str, ty: &DataType) -> PgError {
    PgError::new(
        code::NUMERIC_VALUE_OUT_OF_RANGE,
        format!("value \"{}\" is out of range for type {}", s, ty.name()),
    )
}

/// varchar(n)/char(n) length check (varchar_input / bpchar_input).
fn check_length(s: &str, n: Option<u32>, pad: bool) -> PgResult<String> {
    let Some(n) = n else { return Ok(s.to_string()) };
    let len = s.chars().count();
    let n = n as usize;
    if len > n {
        // trailing spaces may be truncated silently, like PostgreSQL
        let trimmed: String = s.chars().take(n).collect();
        if s.chars().skip(n).all(|c| c == ' ') {
            return Ok(trimmed);
        }
        let tyname = if pad { "character" } else { "character varying" };
        return pg_err!(code::STRING_DATA_RIGHT_TRUNCATION, "value too long for type {tyname}({n})");
    }
    if pad && len < n {
        let mut out = s.to_string();
        out.extend(std::iter::repeat_n(' ', n - len));
        return Ok(out);
    }
    Ok(s.to_string())
}

/// Cast a datum to a target type. `explicit` = CAST/:: (vs assignment).
pub fn cast_datum(d: Datum, from: &DataType, to: &DataType, explicit: bool) -> PgResult<Datum> {
    if d.is_null() {
        return Ok(Datum::Null);
    }
    if from == to && !matches!(to, DataType::Varchar(Some(_)) | DataType::Char(_) | DataType::Numeric(Some(_))) {
        return Ok(d);
    }
    // Anything -> string types: via output function (I/O conversion cast).
    if to.is_string() {
        let s = d.to_text().unwrap_or_default();
        let s = if matches!(from, DataType::Char(_)) { s.trim_end_matches(' ').to_string() } else { s };
        return match to {
            DataType::Varchar(Some(n)) if explicit => Ok(Datum::Text(s.chars().take(*n as usize).collect())),
            DataType::Char(n) if explicit => {
                let mut t: String = s.chars().take(*n as usize).collect();
                let l = t.chars().count();
                t.extend(std::iter::repeat_n(' ', *n as usize - l));
                Ok(Datum::Text(t))
            }
            _ => datum_from_text(&s, to),
        };
    }
    // String / unknown -> anything: via input function.
    if from.is_string() || matches!(from, DataType::Unknown) {
        let s = d.to_text().unwrap_or_default();
        return datum_from_text(&s, to);
    }
    if from.is_datetime() || to.is_datetime() {
        return cast_datetime(d, from, to);
    }
    let range = || {
        let what = match to {
            DataType::Int2 => "smallint",
            DataType::Int8 => "bigint",
            _ => "integer",
        };
        PgError::new(code::NUMERIC_VALUE_OUT_OF_RANGE, format!("{what} out of range"))
    };
    match to {
        DataType::Numeric(m) => {
            let n = match &d {
                Datum::Bool(_) => return cannot_cast(from, to),
                _ => d.as_numeric().ok_or_else(|| cannot_cast_err(from, to))?,
            };
            let n = match m {
                Some((p, sc)) => n.apply_typmod(*p, *sc)?,
                None => n,
            };
            Ok(Datum::Numeric(n))
        }
        DataType::Int2 | DataType::Int4 | DataType::Int8 => {
            let v: i64 = if let Some(i) = d.as_i64() {
                i
            } else if let Datum::Numeric(n) = &d {
                // numeric -> int rounds half away from zero
                if n.is_nan() {
                    return pg_err!(code::FEATURE_NOT_SUPPORTED, "cannot convert NaN to {}", to.name());
                }
                if !n.is_finite() {
                    return pg_err!(code::FEATURE_NOT_SUPPORTED, "cannot convert infinity to {}", to.name());
                }
                n.to_i64().ok_or_else(range)?
            } else if let Some(f) = d.as_f64() {
                // float -> int rounds half to even like rint()
                if f.is_nan() || f.is_infinite() {
                    return Err(range());
                }
                let r = f.round_ties_even();
                if r < i64::MIN as f64 || r >= i64::MAX as f64 {
                    return Err(range());
                }
                r as i64
            } else if let Datum::Bool(b) = d {
                if matches!(to, DataType::Int4) && explicit {
                    b as i64
                } else {
                    return cannot_cast(from, to);
                }
            } else {
                return cannot_cast(from, to);
            };
            Ok(match to {
                DataType::Int2 => Datum::Int2(i16::try_from(v).map_err(|_| range())?),
                DataType::Int4 => Datum::Int4(i32::try_from(v).map_err(|_| range())?),
                _ => Datum::Int8(v),
            })
        }
        DataType::Float4 | DataType::Float8 => {
            let f = d.as_f64().ok_or_else(|| cannot_cast_err(from, to))?;
            Ok(if matches!(to, DataType::Float4) { Datum::Float4(f as f32) } else { Datum::Float8(f) })
        }
        DataType::Bool => match d {
            Datum::Int4(i) if explicit => Ok(Datum::Bool(i != 0)),
            Datum::Bool(_) => Ok(d),
            _ => cannot_cast(from, to),
        },
        _ => cannot_cast(from, to),
    }
}

fn cast_datetime(d: Datum, from: &DataType, to: &DataType) -> PgResult<Datum> {
    use crate::datetime::*;
    let tz = session_tz();
    let date_ts = |v: i32| match v {
        DATE_NOBEGIN => TS_NOBEGIN,
        DATE_NOEND => TS_NOEND,
        _ => v as i64 * USECS_PER_DAY,
    };
    let ts_date = |t: i64| -> PgResult<Datum> {
        Ok(Datum::Date(match t {
            TS_NOBEGIN => DATE_NOBEGIN,
            TS_NOEND => DATE_NOEND,
            _ => i32::try_from(t.div_euclid(USECS_PER_DAY)).map_err(|_| PgError::new("22008", "date out of range"))?,
        }))
    };
    Ok(match (&d, to) {
        (Datum::Date(v), DataType::Timestamp(_)) => Datum::Timestamp(date_ts(*v)),
        (Datum::Date(v), DataType::TimestampTz(_)) => Datum::TimestampTz(local_to_tz(date_ts(*v), &tz)),
        (Datum::Timestamp(t), DataType::TimestampTz(p)) => Datum::TimestampTz(round_prec(local_to_tz(*t, &tz), *p)),
        (Datum::Timestamp(t), DataType::Timestamp(p)) => Datum::Timestamp(round_prec(*t, *p)),
        (Datum::TimestampTz(t), DataType::TimestampTz(p)) => Datum::TimestampTz(round_prec(*t, *p)),
        (Datum::TimestampTz(t), DataType::Timestamp(p)) => Datum::Timestamp(round_prec(tz_to_local(*t, &tz).0, *p)),
        (Datum::Timestamp(t), DataType::Date) => ts_date(*t)?,
        (Datum::TimestampTz(t), DataType::Date) => ts_date(tz_to_local(*t, &tz).0)?,
        (Datum::Timestamp(t), DataType::Time(p)) => Datum::Time(round_prec(t.rem_euclid(USECS_PER_DAY), *p)),
        (Datum::TimestampTz(t), DataType::Time(p)) => Datum::Time(round_prec(tz_to_local(*t, &tz).0.rem_euclid(USECS_PER_DAY), *p)),
        (Datum::Time(t), DataType::Time(p)) => Datum::Time(round_prec(*t, *p)),
        (Datum::Time(t), DataType::Interval) => Datum::Interval(Interval { months: 0, days: 0, micros: *t }),
        (Datum::Interval(v), DataType::Time(_)) => Datum::Time(v.micros.rem_euclid(USECS_PER_DAY)),
        (Datum::Interval(_), DataType::Interval) | (Datum::Date(_), DataType::Date) => d,
        _ => return cannot_cast(from, to),
    })
}

fn cannot_cast_err(from: &DataType, to: &DataType) -> PgError {
    PgError::new(code::FEATURE_NOT_SUPPORTED, format!("cannot cast type {from} to {to}"))
}
fn cannot_cast<T>(from: &DataType, to: &DataType) -> PgResult<T> {
    Err(cannot_cast_err(from, to))
}

/// Can `from` be implicitly / by assignment coerced to `to`?
/// (A simplified view of pg_cast castcontext 'i' and 'a'.)
pub fn can_coerce(from: &DataType, to: &DataType, assignment: bool) -> bool {
    if from == to || matches!(from, DataType::Unknown) || (from.is_datetime() && from.same_base(to)) {
        return true;
    }
    // date -> timestamp -> timestamptz implicitly; the reverse by assignment
    if let (Some(a), Some(b)) = (from.datetime_rank(), to.datetime_rank()) {
        return assignment || a <= b;
    }
    match (from, to) {
        (DataType::Time(_), DataType::Interval) => return true,
        (DataType::Timestamp(_) | DataType::TimestampTz(_) | DataType::Interval, DataType::Time(_)) => return assignment,
        _ => {}
    }
    if from.is_numeric() && to.is_numeric() {
        // implicit: only widening; assignment: any numeric
        return assignment || from.numeric_rank() <= to.numeric_rank();
    }
    if from.is_string() && to.is_string() {
        return true;
    }
    // assignment to string columns from any type (I/O conversion)
    if assignment && to.is_string() {
        return true;
    }
    false
}

/// Comparison used by btree opclasses, ORDER BY, GROUP BY, DISTINCT.
/// NULLs sort last (ascending) as in PostgreSQL. Callers handle NULL
/// semantics for `=` themselves.
pub fn compare_datums(a: &Datum, b: &Datum) -> Ordering {
    match (a, b) {
        (Datum::Null, Datum::Null) => Ordering::Equal,
        (Datum::Null, _) => Ordering::Greater,
        (_, Datum::Null) => Ordering::Less,
        (Datum::Bool(x), Datum::Bool(y)) => x.cmp(y),
        (Datum::Text(x), Datum::Text(y)) => x.cmp(y),
        (Datum::Numeric(x), Datum::Numeric(y)) => x.cmp(y),
        (Datum::Date(x), Datum::Date(y)) => x.cmp(y),
        (Datum::Time(x), Datum::Time(y)) | (Datum::Timestamp(x), Datum::Timestamp(y)) | (Datum::TimestampTz(x), Datum::TimestampTz(y)) => x.cmp(y),
        (Datum::Interval(x), Datum::Interval(y)) => x.cmp_span(y),
        _ => {
            if let (Some(x), Some(y)) = (a.as_i64(), b.as_i64()) {
                return x.cmp(&y);
            }
            match (a.as_f64(), b.as_f64()) {
                // float8 btree ordering: NaN is greater than everything
                (Some(x), Some(y)) => match (x.is_nan(), y.is_nan()) {
                    (true, true) => Ordering::Equal,
                    (true, false) => Ordering::Greater,
                    (false, true) => Ordering::Less,
                    _ => x.partial_cmp(&y).unwrap(),
                },
                _ => Ordering::Equal,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn float_output_matches_postgres() {
        assert_eq!(float_out(1.0), "1");
        assert_eq!(float_out(0.1), "0.1");
        assert_eq!(float_out(1e20), "1e+20");
        assert_eq!(float_out(1.5e-7), "1.5e-07");
        assert_eq!(float_out(f64::INFINITY), "Infinity");
    }

    #[test]
    fn int4_input() {
        assert_eq!(datum_from_text(" 42 ", &DataType::Int4).unwrap(), Datum::Int4(42));
        assert_eq!(datum_from_text("abc", &DataType::Int4).unwrap_err().sqlstate, code::INVALID_TEXT_REPRESENTATION);
        assert_eq!(datum_from_text("99999999999", &DataType::Int4).unwrap_err().sqlstate, code::NUMERIC_VALUE_OUT_OF_RANGE);
    }

    #[test]
    fn varchar_length() {
        assert!(datum_from_text("abcdef", &DataType::Varchar(Some(3))).is_err());
        assert_eq!(datum_from_text("ab", &DataType::Char(4)).unwrap(), Datum::Text("ab  ".into()));
    }
}
