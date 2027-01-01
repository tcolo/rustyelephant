//! Built-in scalar functions (src/backend/utils/adt/varlena.c, float.c,
//! oracle_compat.c, misc.c ...). Arguments arrive already coerced.
//!
//! Portions Copyright (c) 1996-2026, PostgreSQL Global Development Group
//! Portions Copyright (c) 1994, Regents of the University of California

use crate::memory::append;
use crate::analyze::SessionInfo;
use crate::error::{PgError, PgResult, code};
use crate::pg_err;
use crate::plan::ScalarFunc;
use crate::types::{DataType, Datum, compare_datums};
use std::cmp::Ordering;

pub const VERSION: &str = "PostgreSQL 19.0 (rustyelephant 0.1.0, a Rust port) on x86_64, compiled by rustc";

fn text(d: &Datum) -> String {
    d.to_text().unwrap_or_default()
}

fn int(d: &Datum) -> i64 {
    d.as_i64().unwrap_or(0)
}

fn float(d: &Datum) -> f64 {
    d.as_f64().unwrap_or(0.0)
}

/// initcap()
pub fn initcap(s: &str) -> String {
    let mut out = String::new();
    let mut prev_alnum = false;
    for c in s.chars() {
        if prev_alnum { out.extend(c.to_lowercase()) } else { out.extend(c.to_uppercase()) }
        prev_alnum = crate::adt::ctype::is_alnum(c);
    }
    out
}

/// split_part(); `n` is not zero
pub fn split_part(s: &str, sep: &str, n: i64) -> String {
    let parts: Vec<&str> = if sep.is_empty() { vec![s] } else { s.split(sep).collect() };
    let i = if n > 0 { n - 1 } else { parts.len() as i64 + n };
    usize::try_from(i).ok().and_then(|i| parts.get(i)).map_or(String::new(), |x| x.to_string())
}

pub fn call(f: ScalarFunc, a: Vec<Datum>, ty: &DataType, session: &SessionInfo) -> PgResult<Datum> {
    use ScalarFunc as F;
    if let F::Dt(op) = f {
        if a.iter().any(|d| d.is_null()) {
            return Ok(Datum::Null);
        }
        return crate::datetime_ops::call(op, &a);
    }
    if let F::Int(op) = f {
        return crate::adt::int::call(op, &a, ty);
    }
    if let F::Hash(op) = f {
        return crate::adt::hashfn::call(op, &a);
    }
    if let F::Num(op) = f {
        return crate::numeric::call_num(op, &a);
    }
    if let F::Float(op) = f {
        // all float.c functions are strict
        if a.iter().any(|d| d.is_null()) {
            return Ok(Datum::Null);
        }
        let count = if op == crate::adt::float::FloatOp::WidthBucket { a[3].as_i64().unwrap_or(0) } else { 0 };
        let args: Vec<f64> = a.iter().take(3).map(|d| d.as_f64().unwrap_or(f64::NAN)).collect();
        let v = crate::adt::float::call(op, &args, count)?;
        return Ok(match ty {
            DataType::Int4 => Datum::Int4(v as i32),
            _ => Datum::Float8(v),
        });
    }
    if let F::Text(op) = f {
        return crate::adt::varlena::call(op, &a);
    }
    if let F::Regexp(op) = f {
        return crate::adt::regexp::call(op, &a);
    }
    if let F::Bit(op) = f {
        return crate::adt::varbit::call(op, &a);
    }
    if let F::Json(op) = f {
        return crate::adt::json::call(op, &a);
    }
    if let F::Range(op) = f {
        return crate::adt::rangetypes::call(op, &a, ty);
    }
    if let F::Array(op) = f {
        return crate::adt::arrays::call(op, &a, ty);
    }
    if let F::Geo(op) = f {
        return crate::adt::geo::call(op, &a);
    }
    if let F::Basic(op) = f {
        return crate::adt::basic::call(op, &a);
    }
    if let F::Transition(oid) = f {
        return crate::node_agg::call(oid, &a, ty);
    }
    if let F::Misc(op) = f {
        return crate::adt::misc::call(op, &a, ty);
    }
    if let F::JsonPath(op) = f {
        let mut warnings = vec![];
        let r = crate::adt::jsonpath_exec::call(op, &a, &mut warnings);
        session.warn(warnings);
        return r;
    }
    if let F::TsVector(op) = f {
        return crate::adt::tsvector::call(op, &a);
    }
    if let F::TsQuery(op) = f {
        return crate::adt::tsquery::call(op, &a);
    }
    if let F::Bytea(op) = f {
        return crate::adt::bytea::call(op, &a);
    }
    if let F::Random(op) = f {
        return random(op, &a, ty, session);
    }
    // Non-strict functions first
    match f {
        F::Coalesce => return Ok(a.into_iter().find(|d| !d.is_null()).unwrap_or(Datum::Null)),
        F::Concat => {
            let mut out = String::new();
            for s in a.iter().filter_map(|d| d.to_text()) {
                append(&mut out, &s)?;
            }
            return Ok(Datum::Text(out));
        }
        F::ConcatWs => {
            let Some(sep) = a[0].to_text() else { return Ok(Datum::Null) };
            return Ok(Datum::Text(crate::adt::varlena::concat_ws(&sep, &a[1..])?));
        }
        F::NullIf => {
            if !a[0].is_null() && !a[1].is_null() && compare_datums(&a[0], &a[1]) == Ordering::Equal {
                return Ok(Datum::Null);
            }
            return Ok(a[0].clone());
        }
        F::Greatest | F::Least => {
            let want = if f == F::Greatest { Ordering::Greater } else { Ordering::Less };
            let mut best: Option<Datum> = None;
            for d in a.into_iter().filter(|d| !d.is_null()) {
                if best.as_ref().is_none_or(|b| compare_datums(&d, b) == want) {
                    best = Some(d);
                }
            }
            return Ok(best.unwrap_or(Datum::Null));
        }

        F::Pi => return Ok(Datum::Float8(std::f64::consts::PI)),
        F::Version => return Ok(Datum::Text(VERSION.into())),
        F::CurrentUser => return Ok(Datum::Text(session.user.clone())),
        F::SessionUser => return Ok(Datum::Text(session.settings.get("session_authorization").cloned().unwrap_or_else(|| session.user.clone()))),
        F::CurrentDatabase => return Ok(Datum::Text(session.database.clone())),
        F::CurrentSchema => {
            let p = crate::names::path();
            let first = if p.explicit_system && p.system == 0 { Some("pg_catalog") } else { p.schemas.first().map(String::as_str) };
            return Ok(first.map_or(Datum::Null, |s| Datum::Text(s.into())));
        }
        _ => {}
    }
    // Strict functions: NULL in, NULL out
    if a.iter().any(|d| d.is_null()) {
        return Ok(Datum::Null);
    }
    let t = |s: String| Ok(Datum::Text(s));
    let f8 = |v: f64| Ok(Datum::Float8(v));
    match f {
        F::Lower => t(text(&a[0]).to_lowercase()),
        F::Upper => t(text(&a[0]).to_uppercase()),
        F::InitCap => {
            t(initcap(&text(&a[0])))
        }
        F::Length => Ok(Datum::Int4(text(&a[0]).chars().count() as i32)),
        F::Reverse => t(text(&a[0]).chars().rev().collect()),
        F::Md5 => t(md5_hex(text(&a[0]).as_bytes())),
        F::Ascii => Ok(Datum::Int4(text(&a[0]).chars().next().map(|c| c as i32).unwrap_or(0))),
        F::Btrim | F::Ltrim | F::Rtrim => {
            let s = text(&a[0]);
            let chars: Vec<char> = if a.len() > 1 { text(&a[1]).chars().collect() } else { vec![' '] };
            let pat = |c: char| chars.contains(&c);
            t(match f {
                F::Btrim => s.trim_matches(pat).to_string(),
                F::Ltrim => s.trim_start_matches(pat).to_string(),
                _ => s.trim_end_matches(pat).to_string(),
            })
        }
        F::Substr => {
            // text_substr: 1-based start, may be <= 0
            let s: Vec<char> = text(&a[0]).chars().collect();
            let start = int(&a[1]);
            let end = if a.len() > 2 {
                let len = int(&a[2]);
                if len < 0 {
                    return pg_err!("22011", "negative substring length not allowed");
                }
                start.saturating_add(len)
            } else {
                i64::MAX
            };
            let lo = (start.max(1) - 1) as usize;
            let hi = if end == i64::MAX { s.len() } else { (end.max(1) - 1).max(0) as usize };
            let hi = hi.min(s.len());
            t(if lo >= hi { String::new() } else { s[lo..hi].iter().collect() })
        }
        F::Replace => {
            let from = text(&a[1]);
            let src = text(&a[0]);
            if from.is_empty() {
                return t(src);
            }
            let to = text(&a[2]);
            let mut out = String::new();
            let mut start = 0;
            for (i, _) in src.match_indices(&from) {
                crate::interrupt::check_for_interrupts()?;
                append(&mut out, &src[start..i])?;
                append(&mut out, &to)?;
                start = i + from.len();
            }
            append(&mut out, &src[start..])?;
            t(out)
        }
        F::Strpos => {
            let s = text(&a[0]);
            let sub = text(&a[1]);
            Ok(Datum::Int4(match s.find(&sub) {
                Some(b) => s[..b].chars().count() as i32 + 1,
                None => 0,
            }))
        }
        F::Left | F::Right => {
            let s: Vec<char> = text(&a[0]).chars().collect();
            let n = int(&a[1]);
            let len = s.len() as i64;
            let k = if n >= 0 { n.min(len) } else { (len + n).max(0) } as usize;
            t(if f == F::Left { s[..k].iter().collect() } else { s[s.len() - k..].iter().collect() })
        }
        F::Repeat => {
            let n = int(&a[1]).max(0) as usize;
            let s = text(&a[0]);
            crate::memory::check_result_length(s.len().checked_mul(n))?;
            t(s.repeat(n))
        }
        F::Lpad | F::Rpad => {
            let n = int(&a[1]).max(0) as usize;
            // n characters of up to pg_database_encoding_max_length() bytes
            crate::memory::check_result_length(n.checked_mul(4))?;
            let s: Vec<char> = text(&a[0]).chars().collect();
            let fill: Vec<char> = if a.len() > 2 { text(&a[2]).chars().collect() } else { vec![' '] };
            if s.len() >= n || fill.is_empty() {
                return t(s[..n.min(s.len())].iter().collect());
            }
            let pad: String = fill.iter().cycle().take(n - s.len()).collect();
            let s: String = s.into_iter().collect();
            t(if f == F::Lpad { pad + &s } else { s + &pad })
        }
        F::SplitPart => {
            let s = text(&a[0]);
            let d = text(&a[1]);
            let n = int(&a[2]);
            if n == 0 {
                return pg_err!(code::INVALID_PARAMETER_VALUE, "field position must not be zero");
            }
            t(split_part(&s, &d, n))
        }
        F::Abs | F::Round | F::Trunc | F::Floor | F::Ceil | F::Sign if ty.is_decimal() => {
            let n = a[0].as_numeric().unwrap();
            let digits = if a.len() > 1 { int(&a[1]).clamp(-2000, 2000) as i32 } else { 0 };
            Ok(Datum::Numeric(match f {
                F::Abs => n.abs(),
                F::Round => n.round(digits),
                F::Trunc => n.trunc(digits),
                F::Floor => n.floor(),
                F::Ceil => n.ceil(),
                _ => n.sign(),
            }))
        }
        F::Mod | F::Sqrt | F::Exp | F::Ln | F::Log | F::Power if ty.is_decimal() => {
            let x = a[0].as_numeric().unwrap();
            Ok(Datum::Numeric(match f {
                F::Mod => x.rem(&a[1].as_numeric().unwrap())?,
                F::Sqrt => x.sqrt()?,
                F::Exp => x.exp()?,
                F::Ln => x.ln()?,
                F::Log => x.log(&a[1].as_numeric().unwrap())?,
                _ => x.power(&a[1].as_numeric().unwrap())?,
            }))
        }
        F::Abs if *ty == DataType::Float4 => Ok(Datum::Float4(float(&a[0]).abs() as f32)),
        F::Abs => {
            if ty.is_integer() {
                crate::exec::make_int(int(&a[0]).checked_abs().ok_or_else(|| crate::exec::int_range(ty))?, ty)
            } else {
                f8(float(&a[0]).abs())
            }
        }
        F::Mod => {
            let b = int(&a[1]);
            if b == 0 {
                return pg_err!(code::DIVISION_BY_ZERO, "division by zero");
            }
            crate::exec::make_int(int(&a[0]).checked_rem(b).unwrap_or(0), ty)
        }
        // float8 variants: round(double) uses rint(), i.e. half to even
        F::Round => f8(float(&a[0]).round_ties_even()),
        F::Trunc => f8(float(&a[0]).trunc()),
        F::Floor => f8(float(&a[0]).floor()),
        F::Ceil => f8(float(&a[0]).ceil()),
        F::Sqrt => {
            let v = float(&a[0]);
            if v < 0.0 {
                return pg_err!("2201F", "cannot take square root of a negative number");
            }
            f8(v.sqrt())
        }
        F::Exp => f8(float(&a[0]).exp()),
        F::Ln | F::Log10 => {
            let v = float(&a[0]);
            if v == 0.0 {
                return pg_err!("2201E", "cannot take logarithm of zero");
            }
            if v < 0.0 {
                return pg_err!("2201E", "cannot take logarithm of a negative number");
            }
            f8(if f == F::Ln { v.ln() } else { v.log10() })
        }
        F::Power => {
            let (x, y) = (float(&a[0]), float(&a[1]));
            if x == 0.0 && y < 0.0 {
                return pg_err!("2201F", "zero raised to a negative power is undefined");
            }
            if x < 0.0 && y.fract() != 0.0 {
                return pg_err!("2201F", "a negative number raised to a non-integer power yields a complex result");
            }
            f8(x.powf(y))
        }
        F::Sign => {
            let v = float(&a[0]);
            f8(if v > 0.0 { 1.0 } else if v < 0.0 { -1.0 } else { 0.0 })
        }
        _ => Err(PgError::new(code::FEATURE_NOT_SUPPORTED, format!("function {f:?} not implemented"))),
    }
}

fn random_f64() -> f64 {
    use std::cell::Cell;
    use std::time::{SystemTime, UNIX_EPOCH};
    thread_local! {
        static STATE: Cell<u64> = Cell::new(
            SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos() as u64).unwrap_or(0x9E3779B97F4A7C15) | 1
        );
    }
    STATE.with(|s| {
        // xorshift64*
        let mut x = s.get();
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        s.set(x);
        (x.wrapping_mul(0x2545F4914F6CDD1D) >> 11) as f64 / (1u64 << 53) as f64
    })
}

/// MD5 (RFC 1321), as used by md5() and md5 password auth.
pub fn md5_hex(input: &[u8]) -> String {
    const S: [u32; 64] = [
        7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 5, 9, 14, 20, 5, 9, 14, 20, 5, 9, 14, 20, 5, 9, 14, 20, 4,
        11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21,
    ];
    let k: Vec<u32> = (0..64).map(|i| ((i as f64 + 1.0).sin().abs() * 4294967296.0) as u32).collect();
    let mut msg = input.to_vec();
    let bitlen = (input.len() as u64).wrapping_mul(8);
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bitlen.to_le_bytes());
    let (mut a0, mut b0, mut c0, mut d0) = (0x67452301u32, 0xefcdab89u32, 0x98badcfeu32, 0x10325476u32);
    for chunk in msg.chunks(64) {
        let m: Vec<u32> = chunk.chunks(4).map(|w| u32::from_le_bytes([w[0], w[1], w[2], w[3]])).collect();
        let (mut a, mut b, mut c, mut d) = (a0, b0, c0, d0);
        for i in 0..64 {
            let (f, g) = match i / 16 {
                0 => ((b & c) | (!b & d), i),
                1 => ((d & b) | (!d & c), (5 * i + 1) % 16),
                2 => (b ^ c ^ d, (3 * i + 5) % 16),
                _ => (c ^ (b | !d), (7 * i) % 16),
            };
            let f2 = f.wrapping_add(a).wrapping_add(k[i]).wrapping_add(m[g]);
            a = d;
            d = c;
            c = b;
            b = b.wrapping_add(f2.rotate_left(S[i]));
        }
        a0 = a0.wrapping_add(a);
        b0 = b0.wrapping_add(b);
        c0 = c0.wrapping_add(c);
        d0 = d0.wrapping_add(d);
    }
    [a0, b0, c0, d0].iter().flat_map(|v| v.to_le_bytes()).map(|b| format!("{b:02x}")).collect()
}

#[cfg(test)]
mod tests {
    #[test]
    fn md5() {
        assert_eq!(super::md5_hex(b""), "d41d8cd98f00b204e9800998ecf8427e");
        assert_eq!(super::md5_hex(b"hello"), "5d41402abc4b2a76b9719d911017c592");
    }
}

/// pseudorandomfuncs.c: drandom, drandom_normal, int4random/int8random,
/// setseed, over the session's pg_prng state
fn random(op: crate::plan::RandomOp, a: &[Datum], ty: &DataType, session: &SessionInfo) -> PgResult<Datum> {
    use crate::adt::pg_prng::PgPrngState;
    use crate::plan::RandomOp;
    if a.iter().any(|d| d.is_null()) {
        return Ok(Datum::Null);
    }
    let mut guard = session.prng.lock().unwrap_or_else(|e| e.into_inner());
    if op == RandomOp::Setseed {
        let seed = a[0].as_f64().unwrap();
        if !(-1.0..=1.0).contains(&seed) || seed.is_nan() {
            return pg_err!(
                code::INVALID_PARAMETER_VALUE,
                "setseed parameter {} is out of allowed range [-1,1]",
                crate::funcs::fmt_g(seed)
            );
        }
        *guard = Some(PgPrngState::fseed(seed));
        // a void result prints as an empty string (void_out)
        return Ok(Datum::Text(String::new()));
    }
    // initialize_prng(): seed from a random source on first use
    let state = guard.get_or_insert_with(|| PgPrngState::seed(random_f64().to_bits() ^ crate::platform::pid() as u64));
    Ok(match op {
        RandomOp::Double => Datum::Float8(state.double()),
        RandomOp::Normal => {
            let (mean, stddev) = (a[0].as_f64().unwrap(), a[1].as_f64().unwrap());
            Datum::Float8(stddev * state.double_normal() + mean)
        }
        RandomOp::IntRange => {
            let raw = |d: &Datum| match d {
                Datum::Date(v) => *v as i64,
                Datum::Timestamp(v) | Datum::TimestampTz(v) => *v,
                d => d.as_i64().unwrap(),
            };
            let (rmin, rmax) = (raw(&a[0]), raw(&a[1]));
            if rmin > rmax {
                return pg_err!(code::INVALID_PARAMETER_VALUE, "lower bound must be less than or equal to upper bound");
            }
            let infinite = match a[0] {
                Datum::Date(_) => rmin == i32::MIN as i64 || rmax == i32::MAX as i64,
                Datum::Timestamp(_) | Datum::TimestampTz(_) => rmin == i64::MIN || rmax == i64::MAX,
                _ => false,
            };
            if infinite {
                return pg_err!(code::INVALID_PARAMETER_VALUE, "lower and upper bounds must be finite");
            }
            let v = state.int64_range(rmin, rmax);
            match a[0] {
                Datum::Date(_) => Datum::Date(v as i32),
                Datum::Timestamp(_) => Datum::Timestamp(v),
                Datum::TimestampTz(_) => Datum::TimestampTz(v),
                _ if *ty == DataType::Int4 => Datum::Int4(v as i32),
                _ => Datum::Int8(v),
            }
        }
        RandomOp::NumericRange => match (&a[0], &a[1]) {
            (Datum::Numeric(x), Datum::Numeric(y)) => Datum::Numeric(random_numeric(state, x, y)?),
            _ => return pg_err!(code::INTERNAL_ERROR, "numeric arguments expected"),
        },
        RandomOp::ArrayShuffle | RandomOp::ArraySample => {
            // array_shuffle_n()
            let Datum::Array(v) = &a[0] else { return pg_err!(code::INTERNAL_ERROR, "array argument expected") };
            // (of the first dimension)
            let mut items = v.parts();
            let len = items.len();
            let mut n = len;
            if op == RandomOp::ArraySample {
                n = usize::try_from(a[1].as_i64().unwrap()).unwrap_or(usize::MAX);
                if n > len {
                    return pg_err!(code::INVALID_PARAMETER_VALUE, "sample size must be between 0 and {len}");
                }
            }
            for i in 0..n {
                items.swap(i, state.uint64_range(i as u64, len as u64 - 1) as usize);
            }
            items.truncate(n);
            let lower = if op == RandomOp::ArraySample { 1 } else { v.lower };
            crate::adt::misc::with_items(v, items, lower)
        }
        RandomOp::Setseed => unreachable!(),
    })
}

/// random_numeric() and random_var() of numeric.c: the same random numbers
/// in the same order, so that a seed gives the same values
fn random_numeric(state: &mut crate::adt::pg_prng::PgPrngState, rmin: &crate::numeric::Numeric, rmax: &crate::numeric::Numeric) -> PgResult<crate::numeric::Numeric> {
    use crate::numeric::Numeric;
    for (n, what) in [(rmin, "lower"), (rmax, "upper")] {
        if !n.is_finite() {
            return pg_err!(code::INVALID_PARAMETER_VALUE, "{what} bound cannot be {}", if n.is_nan() { "NaN" } else { "infinity" });
        }
    }
    let rlen = rmax.sub(rmin)?;
    if rlen.is_negative() && !rlen.is_zero() {
        return pg_err!(code::INVALID_PARAMETER_VALUE, "lower bound must be less than or equal to upper bound");
    }
    if rlen.is_zero() {
        return rmin.add(&rlen);
    }
    // its digits in base 10000, without leading zeros
    let text = rlen.to_string();
    let (int, frac) = text.split_once('.').unwrap_or((&text, ""));
    let rscale = frac.len();
    let pow10 = 10u64.pow(((4 - rscale % 4) % 4) as u32);
    let all = format!("{}{int}{frac}{}", "0".repeat((4 - int.len() % 4) % 4), "0".repeat((4 - rscale % 4) % 4));
    let digits: Vec<u64> = all.as_bytes().chunks(4).map(|c| c.iter().fold(0, |a, b| a * 10 + (b - b'0') as u64)).skip_while(|d| *d == 0).collect();
    let n = digits.len();
    let first = n.min(4);
    let rlen64 = digits[..first].iter().fold(0, |a, d| a * 10000 + d);
    loop {
        let mut out = vec![0u64; n];
        let mut put = |at: std::ops::Range<usize>, mut v: u64, backwards: bool| {
            let mut at: Vec<usize> = at.collect();
            if backwards {
                at.reverse();
            }
            for i in at {
                out[i] = v % 10000;
                v /= 10000;
            }
        };
        let v = if first == n && pow10 != 1 { state.uint64_range(0, rlen64 / pow10) * pow10 } else { state.uint64_range(0, rlen64) };
        put(0..first, v, true);
        let whole = if pow10 != 1 { n - 1 } else { n };
        let mut i = first;
        while i + 3 < whole {
            put(i..i + 4, state.uint64_range(0, 10000u64.pow(4) - 1), false);
            i += 4;
        }
        while i < whole {
            put(i..i + 1, state.uint64_range(0, 9999), false);
            i += 1;
        }
        if i < n {
            put(i..i + 1, state.uint64_range(0, 10000 / pow10 - 1) * pow10, false);
        }
        // the number, with the scale of the range
        let mut s: String = out.iter().map(|d| format!("{d:04}")).collect();
        let fraction = rscale.div_ceil(4) * 4;
        if s.len() < fraction {
            s = "0".repeat(fraction - s.len()) + &s;
        }
        let point = s.len() - fraction;
        let s = format!("0{}.{}", &s[..point], &s[point..point + rscale]);
        let v = Numeric::parse(s.trim_end_matches('.'))?;
        if v.cmp(&rlen) != std::cmp::Ordering::Greater {
            return v.add(rmin);
        }
    }
}

/// printf("%g")
pub fn fmt_g(v: f64) -> String {
    if v.is_nan() {
        return "nan".into();
    }
    let s = format!("{:.5e}", v);
    let (m, e) = s.split_once('e').unwrap();
    let e: i32 = e.parse().unwrap();
    if (-4..6).contains(&e) {
        let digits = (5 - e).max(0) as usize;
        let f = format!("{:.*}", digits, v);
        if f.contains('.') { f.trim_end_matches('0').trim_end_matches('.').to_string() } else { f }
    } else {
        let m = if m.contains('.') { m.trim_end_matches('0').trim_end_matches('.') } else { m };
        format!("{m}e{}{:02}", if e < 0 { '-' } else { '+' }, e.abs())
    }
}
