//! Port of src/backend/utils/adt/float.c and the inline arithmetic of
//! src/include/utils/float.h (PostgreSQL 19.0), with float4_numeric() and
//! float8_numeric() from numeric.c and the output formatting rules of
//! src/common/d2s.c / f2s.c.
//!
//! Portions Copyright (c) 1996-2026, PostgreSQL Global Development Group
//! Portions Copyright (c) 1994, Regents of the University of California
//! Portions Copyright 2018 Ulf Adams (d2s.c and f2s.c are from Ryu, used
//! under the Boost Software License: licenses/Ryu.txt)
//!
//! The C library calls (sin, pow, tgamma, ...) are the C library's own:
//! Rust's f64 methods call the platform libm, and erf, erfc, tgamma and
//! lgamma are declared from it directly. strtod() is reimplemented: the
//! decimal path uses Rust's correctly rounded parser (as glibc's strtod is
//! correctly rounded), and the hexadecimal form is parsed here.

use crate::error::{PgError, PgResult, code};
use crate::numeric::Numeric;

#[cfg(all(target_os = "linux", target_env = "gnu"))]
unsafe extern "C" {
    fn dlopen(filename: *const std::ffi::c_char, flag: i32) -> *mut std::ffi::c_void;
    fn dlsym(handle: *mut std::ffi::c_void, symbol: *const std::ffi::c_char) -> *mut std::ffi::c_void;
}

#[cfg(not(target_family = "wasm"))]
unsafe extern "C" {
    #[cfg_attr(target_vendor = "apple", link_name = "__error")]
    #[cfg_attr(windows, link_name = "_errno")]
    fn __errno_location() -> *mut i32;
}

unsafe extern "C" {
    fn erf(x: f64) -> f64;
    fn erfc(x: f64) -> f64;
    fn tgamma(x: f64) -> f64;
    fn lgamma(x: f64) -> f64;
}

/// WebAssembly's C library doesn't set errno in its math functions (nor does
/// macOS's): the checks of their results have to do
#[cfg(target_family = "wasm")]
#[allow(non_snake_case)]
unsafe fn __errno_location() -> *mut i32 {
    thread_local! {
        static ERRNO: std::cell::Cell<i32> = const { std::cell::Cell::new(0) };
    }
    ERRNO.with(|e| e.as_ptr())
}

const ERANGE: i32 = 34;

/// The C library's cbrt(). Rust links its own cbrt (compiler-builtins'
/// port of musl), which rounds differently from glibc's (cbrt(27) is
/// 3.0000000000000004 in glibc), so look glibc's up at run time.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
fn c_cbrt(x: f64) -> f64 {
    type F = extern "C" fn(f64) -> f64;
    static CBRT: std::sync::OnceLock<Option<F>> = std::sync::OnceLock::new();
    let f = CBRT.get_or_init(|| {
        // SAFETY: dlopen/dlsym of a libm symbol with the C signature above
        unsafe {
            let h = dlopen(c"libm.so.6".as_ptr(), 2 /* RTLD_NOW */);
            if h.is_null() {
                return None;
            }
            let p = dlsym(h, c"cbrt".as_ptr());
            if p.is_null() { None } else { Some(std::mem::transmute::<*mut std::ffi::c_void, F>(p)) }
        }
    });
    match f {
        Some(f) => f(x),
        None => x.cbrt(),
    }
}

#[cfg(not(all(target_os = "linux", target_env = "gnu")))]
fn c_cbrt(x: f64) -> f64 {
    x.cbrt()
}

fn set_errno(v: i32) {
    // SAFETY: the C library's thread-local errno
    unsafe { *__errno_location() = v }
}

fn errno() -> i32 {
    // SAFETY: as above
    unsafe { *__errno_location() }
}

pub fn float_overflow_error() -> PgError {
    PgError::new(code::NUMERIC_VALUE_OUT_OF_RANGE, "value out of range: overflow")
}

pub fn float_underflow_error() -> PgError {
    PgError::new(code::NUMERIC_VALUE_OUT_OF_RANGE, "value out of range: underflow")
}

fn float_zero_divide_error() -> PgError {
    PgError::new(code::DIVISION_BY_ZERO, "division by zero")
}

fn out_of_range_input() -> PgError {
    PgError::new(code::NUMERIC_VALUE_OUT_OF_RANGE, "input is out of range")
}

fn is_space(c: u8) -> bool {
    matches!(c, b' ' | b'\t' | b'\n' | b'\r' | 0x0b | 0x0c)
}

// ----------------------------------------------------------------------
// strtod()
// ----------------------------------------------------------------------

/// strtod() / strtof(): the value of the longest prefix of `s` that is a
/// floating-point number, its length (0 if none), and whether ERANGE would
/// be set. `single` rounds to float4, as strtof() does.
fn strtod(s: &[u8], single: bool) -> (f64, usize, bool) {
    let at = |i: usize| s.get(i).copied().unwrap_or(0);
    let mut i = 0;
    let neg = match at(0) {
        b'-' => {
            i = 1;
            true
        }
        b'+' => {
            i = 1;
            false
        }
        _ => false,
    };
    let sign = if neg { -1.0 } else { 1.0 };
    let lower = |k: usize, w: &str| s.len() >= k + w.len() && s[k..k + w.len()].eq_ignore_ascii_case(w.as_bytes());
    // inf, infinity, nan, nan(n-char-sequence)
    if lower(i, "infinity") {
        return (sign * f64::INFINITY, i + 8, false);
    }
    if lower(i, "inf") {
        return (sign * f64::INFINITY, i + 3, false);
    }
    if lower(i, "nan") {
        let mut j = i + 3;
        if at(j) == b'(' {
            let mut k = j + 1;
            while at(k).is_ascii_alphanumeric() || at(k) == b'_' {
                k += 1;
            }
            if at(k) == b')' {
                j = k + 1;
            }
        }
        return (f64::NAN, j, false);
    }
    // hexadecimal: 0x h* [. h*] [p [+-] d+]
    if at(i) == b'0' && matches!(at(i + 1), b'x' | b'X') {
        let mut j = i + 2;
        let mut mant: u128 = 0;
        let mut exp2: i64 = 0;
        let mut any = false;
        let mut sticky = false;
        while at(j).is_ascii_hexdigit() {
            let d = (at(j) as char).to_digit(16).unwrap() as u128;
            if mant >> 120 == 0 {
                mant = mant * 16 + d;
            } else {
                exp2 += 4;
                sticky |= d != 0;
            }
            any = true;
            j += 1;
        }
        if at(j) == b'.' {
            let mut k = j + 1;
            while at(k).is_ascii_hexdigit() {
                let d = (at(k) as char).to_digit(16).unwrap() as u128;
                if mant >> 120 == 0 {
                    mant = mant * 16 + d;
                    exp2 -= 4;
                } else {
                    sticky |= d != 0;
                }
                any = true;
                k += 1;
            }
            if any {
                j = k;
            }
        }
        if !any {
            // "0x" alone: strtod reads the "0"
            return (sign * 0.0, i + 1, false);
        }
        if matches!(at(j), b'p' | b'P') {
            let mut k = j + 1;
            let eneg = match at(k) {
                b'-' => {
                    k += 1;
                    true
                }
                b'+' => {
                    k += 1;
                    false
                }
                _ => false,
            };
            if at(k).is_ascii_digit() {
                let mut e: i64 = 0;
                while at(k).is_ascii_digit() {
                    e = (e * 10 + (at(k) - b'0') as i64).min(1 << 40);
                    k += 1;
                }
                exp2 += if eneg { -e } else { e };
                j = k;
            }
        }
        let v = sign * scale_binary(mant, sticky, exp2, single);
        let erange = v.is_infinite() || (mant != 0 && (v == 0.0 || v.abs() < if single { f32::MIN_POSITIVE as f64 } else { f64::MIN_POSITIVE }));
        return (v, j, erange);
    }
    // decimal: d* [. d*] [e [+-] d+], at least one digit
    let start = i;
    let mut j = i;
    while at(j).is_ascii_digit() {
        j += 1;
    }
    let mut ndig = j - i;
    if at(j) == b'.' {
        let mut k = j + 1;
        while at(k).is_ascii_digit() {
            k += 1;
        }
        ndig += k - j - 1;
        if ndig > 0 {
            j = k;
        }
    }
    if ndig == 0 {
        return (0.0, 0, false);
    }
    if matches!(at(j), b'e' | b'E') {
        let mut k = j + 1;
        if matches!(at(k), b'+' | b'-') {
            k += 1;
        }
        if at(k).is_ascii_digit() {
            while at(k).is_ascii_digit() {
                k += 1;
            }
            j = k;
        }
    }
    let text = std::str::from_utf8(&s[start..j]).unwrap();
    let (v, nonzero) = if single {
        let v: f32 = text.parse().unwrap_or(0.0);
        (v as f64, mantissa_nonzero(text))
    } else {
        (text.parse::<f64>().unwrap_or(0.0), mantissa_nonzero(text))
    };
    let tiny = if single { f32::MIN_POSITIVE as f64 } else { f64::MIN_POSITIVE };
    // glibc sets ERANGE on overflow and when the result is subnormal or zero
    // for a nonzero input
    let erange = v.is_infinite() || (nonzero && v.abs() < tiny);
    (sign * v, j, erange)
}

/// Does the decimal mantissa (before any exponent) have a nonzero digit?
fn mantissa_nonzero(text: &str) -> bool {
    text.split(['e', 'E']).next().unwrap_or("").bytes().any(|c| (b'1'..=b'9').contains(&c))
}

/// mant * 2^exp2, correctly rounded to double (or float), with `sticky`
/// recording nonzero bits dropped from mant.
fn scale_binary(mant: u128, sticky: bool, exp2: i64, single: bool) -> f64 {
    if mant == 0 {
        return 0.0;
    }
    let (prec, emin, emax): (i64, i64, i64) = if single { (24, -149, 127) } else { (53, -1074, 1023) };
    let nbits = 128 - mant.leading_zeros() as i64;
    // value = mant * 2^exp2, top bit at 2^(nbits - 1 + exp2)
    let top = nbits - 1 + exp2;
    if top > emax {
        return f64::INFINITY;
    }
    // the exponent of the last kept bit
    let lsb = (top - prec + 1).max(emin);
    let shift = lsb - exp2;
    let (mut q, half, rest) = if shift <= 0 {
        ((mant << (-shift).min(127)) as u128, false, false)
    } else if shift >= 128 {
        (0, false, true)
    } else {
        let q = mant >> shift;
        let rem = mant & ((1u128 << shift) - 1);
        let halfbit = 1u128 << (shift - 1);
        (q, rem & halfbit != 0, (rem & (halfbit - 1)) != 0 || sticky)
    };
    // round half to even
    if half && (rest || q & 1 == 1) {
        q += 1;
    }
    let v = (q as f64) * 2f64.powi(lsb as i32);
    if single { (v as f32) as f64 } else { v }
}

/// float8in_internal() / float4in_internal()
fn float_in(orig: &str, single: bool) -> PgResult<f64> {
    let type_name = if single { "real" } else { "double precision" };
    let invalid = || PgError::new(code::INVALID_TEXT_REPRESENTATION, format!("invalid input syntax for type {type_name}: \"{orig}\""));
    let b = orig.as_bytes();
    let mut num = 0;
    // skip leading whitespace
    while num < b.len() && is_space(b[num]) {
        num += 1;
    }
    // check for an empty-string input to begin with
    if num == b.len() {
        return Err(invalid());
    }
    let (val, len, erange) = strtod(&b[num..], single);
    // did we not see anything that looks like a double?
    if len == 0 {
        return Err(invalid());
    }
    if erange && (val == 0.0 || val.is_infinite()) {
        // some platforms return ERANGE for denormalized numbers; only a
        // zero or huge result is a real out-of-range condition. The error
        // prints only the part of the string that is the number.
        let errnumber = &orig[num..num + len];
        return Err(PgError::new(code::NUMERIC_VALUE_OUT_OF_RANGE, format!("\"{errnumber}\" is out of range for type {type_name}")));
    }
    let mut end = num + len;
    // skip trailing whitespace
    while end < b.len() && is_space(b[end]) {
        end += 1;
    }
    if end != b.len() {
        return Err(invalid());
    }
    Ok(val)
}

/// float8in_internal() with a place to go on: a number inside a value of
/// another type, which is all of `orig`; and where it ends, with the spaces
/// after it
pub fn float8in_internal(orig: &str, from: usize, type_name: &str) -> PgResult<(f64, usize)> {
    let invalid = || PgError::new(code::INVALID_TEXT_REPRESENTATION, format!("invalid input syntax for type {type_name}: \"{orig}\""));
    let b = orig.as_bytes();
    let mut num = from;
    while num < b.len() && is_space(b[num]) {
        num += 1;
    }
    if num == b.len() {
        return Err(invalid());
    }
    let (val, len, erange) = strtod(&b[num..], false);
    if len == 0 {
        return Err(invalid());
    }
    if erange && (val == 0.0 || val.is_infinite()) {
        return Err(PgError::new(code::NUMERIC_VALUE_OUT_OF_RANGE, format!("\"{}\" is out of range for type double precision", &orig[num..num + len])));
    }
    let mut end = num + len;
    while end < b.len() && is_space(b[end]) {
        end += 1;
    }
    Ok((val, end))
}

/// float8in()
pub fn float8in(s: &str) -> PgResult<f64> {
    float_in(s, false)
}

/// float4in()
pub fn float4in(s: &str) -> PgResult<f32> {
    float_in(s, true).map(|v| v as f32)
}

// ----------------------------------------------------------------------
// output: float8out / float4out (extra_float_digits = 1)
// ----------------------------------------------------------------------

/// The shortest round-trip decimal digits and exponent: mantissa digits
/// d1 d2 ... with value 0.d1d2... * 10^(exp+1), i.e. d1.d2... * 10^exp.
fn shortest(s: &str) -> (String, i32) {
    // Rust's {:e} prints the shortest digits that round-trip (as Ryu does)
    let (m, e) = s.split_once('e').unwrap();
    (m.replace(['.', '-'], ""), e.parse().unwrap())
}

/// The digits that Ryu finds, as PostgreSQL has it. `{:e}` is different in
/// two cases:
/// - where the value is right between two numbers of as many digits, Ryu
///   takes the even one, `{:e}` the higher one (`{:.*e}` rounds to even)
/// - a number right between this value and the next one is read as one of
///   them; Ryu does not count on that (acceptBounds)
macro_rules! ryu {
    ($v:expr, $t:ty) => {{
        let is = |s: &str| s.parse::<$t>() == Ok($v);
        let (mut d, mut e) = shortest(&format!("{:e}", $v));
        // (the higher one of an even and an odd digit is odd)
        if d.ends_with(['1', '3', '5', '7', '9']) {
            let even = format!("{:.*e}", d.len() - 1, $v);
            let (d2, e2) = shortest(&even);
            if e2 == e && is(&even) {
                d = d2;
            }
        }
        // only numbers without a fraction can have so few digits there
        if $v.abs() >= (1u64 << (<$t>::MANTISSA_DIGITS - 3)) as $t {
            let sign = if $v < 0.0 { "-" } else { "" };
            // a little further from zero, and a little nearer to it
            let inside = |d: &str, e: i32| {
                let n: u64 = d.parse().unwrap_or(0);
                let e = e - d.len() as i32 + 1 - 20;
                is(&format!("{sign}{n}00000000000000000001e{e}")) && is(&format!("{sign}{}99999999999999999999e{e}", n - 1))
            };
            while d.len() < 17 && !inside(&d, e) {
                let (d2, e2) = shortest(&format!("{:.*e}", d.len(), $v));
                (d, e) = (d2, e2);
            }
        }
        (d, e)
    }};
}

/// to_chars() of d2s.c / f2s.c: fixed-point when -4 <= exp < limit,
/// otherwise d.ddde+XX
fn to_chars(neg: bool, digits: &str, exp: i32, limit: i32) -> String {
    let mut out = String::new();
    if neg {
        out.push('-');
    }
    let olength = digits.len() as i32;
    if exp >= -4 && exp < limit {
        // to_chars_f
        if exp < 0 {
            out.push_str("0.");
            for _ in 0..(-exp - 1) {
                out.push('0');
            }
            out.push_str(digits);
        } else if exp + 1 >= olength {
            out.push_str(digits);
            for _ in 0..(exp + 1 - olength) {
                out.push('0');
            }
        } else {
            out.push_str(&digits[..(exp + 1) as usize]);
            out.push('.');
            out.push_str(&digits[(exp + 1) as usize..]);
        }
        return out;
    }
    // scientific notation; trailing zeros of the mantissa move into the
    // exponent (the shortest digits have none)
    let digits = digits.trim_end_matches('0');
    let digits = if digits.is_empty() { "0" } else { digits };
    out.push_str(&digits[..1]);
    if digits.len() > 1 {
        out.push('.');
        out.push_str(&digits[1..]);
    }
    out.push('e');
    out.push(if exp < 0 { '-' } else { '+' });
    let a = exp.unsigned_abs();
    if a < 10 {
        out.push('0');
    }
    out.push_str(&a.to_string());
    out
}

fn special(v: f64) -> Option<String> {
    if v.is_nan() {
        Some("NaN".into())
    } else if v.is_infinite() {
        Some(if v > 0.0 { "Infinity".into() } else { "-Infinity".into() })
    } else if v == 0.0 {
        Some(if v.is_sign_negative() { "-0".into() } else { "0".into() })
    } else {
        None
    }
}

/// "%.*g", as pg_strfromd() has it
fn general(v: f64, precision: i32) -> String {
    let n = precision.clamp(1, 32);
    let (d, e) = shortest(&format!("{:.*e}", n as usize - 1, v));
    let d = d.trim_end_matches('0');
    to_chars(v < 0.0, d, e, n)
}

/// float8out()
pub fn float8out(v: f64) -> String {
    if let Some(s) = special(v) {
        return s;
    }
    let extra = crate::datetime::float_digits();
    if extra <= 0 {
        return general(v, 15 + extra);
    }
    let (d, e) = ryu!(v, f64);
    to_chars(v < 0.0, &d, e, 15)
}

/// float4out()
pub fn float4out(v: f32) -> String {
    if let Some(s) = special(v as f64) {
        return s;
    }
    let extra = crate::datetime::float_digits();
    if extra <= 0 {
        return general(v as f64, 6 + extra);
    }
    let (d, e) = ryu!(v, f32);
    to_chars(v < 0.0, &d, e, 6)
}

/// float4_numeric() / float8_numeric(): through "%.*g" with FLT_DIG (6) or
/// DBL_DIG (15) significant digits
pub fn float_to_numeric(v: f64, single: bool) -> PgResult<Numeric> {
    if v.is_nan() {
        return Ok(Numeric::nan());
    }
    if v.is_infinite() {
        return Ok(Numeric::inf(v < 0.0));
    }
    let p = if single { 6 } else { 15 };
    let s = if single { format!("{:.*e}", p - 1, v as f32) } else { format!("{:.*e}", p - 1, v) };
    let (m, e) = s.split_once('e').unwrap();
    // %g drops trailing zeros
    let m = if m.contains('.') { m.trim_end_matches('0').trim_end_matches('.') } else { m };
    Numeric::parse(&format!("{m}e{e}"))
}

// ----------------------------------------------------------------------
// arithmetic (float.h)
// ----------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArithKind {
    Add,
    Sub,
    Mul,
    Div,
}

/// float8_pl / _mi / _mul / _div
pub fn float8_arith(op: ArithKind, val1: f64, val2: f64) -> PgResult<f64> {
    let result = match op {
        ArithKind::Add => val1 + val2,
        ArithKind::Sub => val1 - val2,
        ArithKind::Mul => val1 * val2,
        ArithKind::Div => {
            if val2 == 0.0 && !val1.is_nan() {
                return Err(float_zero_divide_error());
            }
            val1 / val2
        }
    };
    check_arith(op, result, val1, val2)
}

/// float4_pl / _mi / _mul / _div, in single precision
pub fn float4_arith(op: ArithKind, val1: f32, val2: f32) -> PgResult<f32> {
    let result = match op {
        ArithKind::Add => val1 + val2,
        ArithKind::Sub => val1 - val2,
        ArithKind::Mul => val1 * val2,
        ArithKind::Div => {
            if val2 == 0.0 && !val1.is_nan() {
                return Err(float_zero_divide_error());
            }
            val1 / val2
        }
    };
    check_arith(op, result as f64, val1 as f64, val2 as f64).map(|v| v as f32)
}

fn check_arith(op: ArithKind, result: f64, val1: f64, val2: f64) -> PgResult<f64> {
    match op {
        ArithKind::Add | ArithKind::Sub | ArithKind::Mul => {
            if result.is_infinite() && !val1.is_infinite() && !val2.is_infinite() {
                return Err(float_overflow_error());
            }
            if op == ArithKind::Mul && result == 0.0 && val1 != 0.0 && val2 != 0.0 {
                return Err(float_underflow_error());
            }
        }
        ArithKind::Div => {
            if result.is_infinite() && !val1.is_infinite() {
                return Err(float_overflow_error());
            }
            if result == 0.0 && val1 != 0.0 && !val2.is_infinite() {
                return Err(float_underflow_error());
            }
        }
    }
    Ok(result)
}

/// dtof(): float8 -> float4
pub fn dtof(num: f64) -> PgResult<f32> {
    let result = num as f32;
    if result.is_infinite() && !num.is_infinite() {
        return Err(float_overflow_error());
    }
    if result == 0.0 && num != 0.0 {
        return Err(float_underflow_error());
    }
    Ok(result)
}

// ----------------------------------------------------------------------
// functions
// ----------------------------------------------------------------------

/// float.c functions, by their C name
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum FloatOp {
    Sqrt,
    Cbrt,
    Pow,
    Exp,
    Ln,
    Log10,
    Round,
    Trunc,
    Floor,
    Ceil,
    Sign,
    Acos,
    Asin,
    Atan,
    Atan2,
    Cos,
    Cot,
    Sin,
    Tan,
    Acosd,
    Asind,
    Atand,
    Atan2d,
    Cosd,
    Cotd,
    Sind,
    Tand,
    Degrees,
    Radians,
    Sinh,
    Cosh,
    Tanh,
    Asinh,
    Acosh,
    Atanh,
    Erf,
    Erfc,
    Gamma,
    Lgamma,
    WidthBucket,
}

const RADIANS_PER_DEGREE: f64 = 0.0174532925199432957692;

/// The degree constants of init_degree_constants(), computed at run time
/// as in C (the C code stores the inputs in volatile variables so that
/// the compiler cannot fold them).
struct DegreeConsts {
    sin_30: f64,
    one_minus_cos_60: f64,
    asin_0_5: f64,
    acos_0_5: f64,
    atan_1_0: f64,
    tan_45: f64,
    cot_45: f64,
}

fn degree_consts() -> &'static DegreeConsts {
    static C: std::sync::OnceLock<DegreeConsts> = std::sync::OnceLock::new();
    C.get_or_init(|| {
        let bb = std::hint::black_box;
        let sin_30 = (bb(30.0f64) * RADIANS_PER_DEGREE).sin();
        let one_minus_cos_60 = 1.0 - (bb(60.0f64) * RADIANS_PER_DEGREE).cos();
        let mut c = DegreeConsts {
            sin_30,
            one_minus_cos_60,
            asin_0_5: bb(0.5f64).asin(),
            acos_0_5: bb(0.5f64).acos(),
            atan_1_0: bb(1.0f64).atan(),
            tan_45: 0.0,
            cot_45: 0.0,
        };
        let s45 = sind_q1(&c, bb(45.0));
        let c45 = cosd_q1(&c, bb(45.0));
        c.tan_45 = s45 / c45;
        c.cot_45 = c45 / s45;
        c
    })
}

fn asind_q1(c: &DegreeConsts, x: f64) -> f64 {
    // stitch together inverse sine and cosine functions for the ranges
    // [0, 0.5] and (0.5, 1]; each expression below is guaranteed to return
    // exactly 30 for x = 0.5, so the result is continuous and monotonic
    if x <= 0.5 {
        let asin_x = std::hint::black_box(x.asin());
        (asin_x / c.asin_0_5) * 30.0
    } else {
        let acos_x = std::hint::black_box(x.acos());
        90.0 - (acos_x / c.acos_0_5) * 60.0
    }
}

fn acosd_q1(c: &DegreeConsts, x: f64) -> f64 {
    if x <= 0.5 {
        let asin_x = std::hint::black_box(x.asin());
        90.0 - (asin_x / c.asin_0_5) * 30.0
    } else {
        let acos_x = std::hint::black_box(x.acos());
        (acos_x / c.acos_0_5) * 60.0
    }
}

fn sind_0_to_30(c: &DegreeConsts, x: f64) -> f64 {
    let sin_x = std::hint::black_box((x * RADIANS_PER_DEGREE).sin());
    (sin_x / c.sin_30) / 2.0
}

fn cosd_0_to_60(c: &DegreeConsts, x: f64) -> f64 {
    let one_minus_cos_x = std::hint::black_box(1.0 - (x * RADIANS_PER_DEGREE).cos());
    1.0 - (one_minus_cos_x / c.one_minus_cos_60) / 2.0
}

fn sind_q1(c: &DegreeConsts, x: f64) -> f64 {
    // stitch together the sine and cosine functions for the ranges [0, 30]
    // and (30, 90]
    if x <= 30.0 { sind_0_to_30(c, x) } else { cosd_0_to_60(c, 90.0 - x) }
}

fn cosd_q1(c: &DegreeConsts, x: f64) -> f64 {
    if x <= 60.0 { cosd_0_to_60(c, x) } else { sind_0_to_30(c, 90.0 - x) }
}

/// Reduce degrees to the first quadrant as dsind/dcosd/dtand/dcotd do;
/// returns (angle, sign) with the sign rules of the function.
fn reduce_degrees(arg: f64, neg_flips: bool, gt180_flips: bool, gt90_flips: bool) -> (f64, f64) {
    let mut arg1 = arg % 360.0; // fmod
    let mut sign = 1.0;
    if arg1 < 0.0 {
        // sind(-x) = -sind(x), cosd(-x) = cosd(x)
        arg1 = -arg1;
        if neg_flips {
            sign = -sign;
        }
    }
    if arg1 > 180.0 {
        // sind(360-x) = -sind(x), cosd(360-x) = cosd(x)
        arg1 = 360.0 - arg1;
        if gt180_flips {
            sign = -sign;
        }
    }
    if arg1 > 90.0 {
        // sind(180-x) = sind(x), cosd(180-x) = -cosd(x)
        arg1 = 180.0 - arg1;
        if gt90_flips {
            sign = -sign;
        }
    }
    (arg1, sign)
}

fn overflow_if_inf(result: f64) -> PgResult<f64> {
    if result.is_infinite() { Err(float_overflow_error()) } else { Ok(result) }
}

/// The float.c function `op` on float8 arguments.
pub fn call(op: FloatOp, a: &[f64], count: i64) -> PgResult<f64> {
    use FloatOp::*;
    let arg1 = a[0];
    Ok(match op {
        Sqrt => {
            if arg1 < 0.0 {
                return Err(PgError::new("2201F", "cannot take square root of a negative number"));
            }
            let result = arg1.sqrt();
            if result.is_infinite() && !arg1.is_infinite() {
                return Err(float_overflow_error());
            }
            if result == 0.0 && arg1 != 0.0 {
                return Err(float_underflow_error());
            }
            result
        }
        Cbrt => {
            let result = c_cbrt(arg1);
            if result.is_infinite() && !arg1.is_infinite() {
                return Err(float_overflow_error());
            }
            if result == 0.0 && arg1 != 0.0 {
                return Err(float_underflow_error());
            }
            result
        }
        Pow => dpow(arg1, a[1])?,
        Exp => {
            if arg1.is_nan() {
                arg1
            } else if arg1.is_infinite() {
                // per POSIX, exp(-Inf) is 0
                if arg1 > 0.0 { arg1 } else { 0.0 }
            } else {
                set_errno(0);
                let result = arg1.exp();
                if errno() == ERANGE {
                    return Err(if result != 0.0 { float_overflow_error() } else { float_underflow_error() });
                } else if result.is_infinite() {
                    return Err(float_overflow_error());
                } else if result == 0.0 {
                    return Err(float_underflow_error());
                }
                result
            }
        }
        Ln | Log10 => {
            // log(0) and log(negative) are errors per SQL:2008
            if arg1 == 0.0 {
                return Err(PgError::new("2201E", "cannot take logarithm of zero"));
            }
            if arg1 < 0.0 {
                return Err(PgError::new("2201E", "cannot take logarithm of a negative number"));
            }
            let result = if op == Ln { arg1.ln() } else { arg1.log10() };
            if result.is_infinite() && !arg1.is_infinite() {
                return Err(float_overflow_error());
            }
            if result == 0.0 && arg1 != 1.0 {
                return Err(float_underflow_error());
            }
            result
        }
        // rint(): round half to even
        Round => arg1.round_ties_even(),
        Trunc => {
            if arg1 >= 0.0 {
                arg1.floor()
            } else {
                -(-arg1).floor()
            }
        }
        Floor => arg1.floor(),
        Ceil => arg1.ceil(),
        Sign => {
            if arg1 > 0.0 {
                1.0
            } else if arg1 < 0.0 {
                -1.0
            } else {
                0.0
            }
        }
        Acos | Asin => {
            // per the POSIX spec, return NaN if the input is NaN
            if arg1.is_nan() {
                return Ok(f64::NAN);
            }
            // the principal values are in [-1, 1]
            if !(-1.0..=1.0).contains(&arg1) {
                return Err(out_of_range_input());
            }
            overflow_if_inf(if op == Acos { arg1.acos() } else { arg1.asin() })?
        }
        Atan => {
            if arg1.is_nan() {
                return Ok(f64::NAN);
            }
            overflow_if_inf(arg1.atan())?
        }
        Atan2 => {
            if arg1.is_nan() || a[1].is_nan() {
                return Ok(f64::NAN);
            }
            overflow_if_inf(arg1.atan2(a[1]))?
        }
        Cos | Sin | Tan | Cot => {
            if arg1.is_nan() {
                return Ok(f64::NAN);
            }
            // the C library sets EDOM for infinite inputs
            if arg1.is_infinite() {
                return Err(out_of_range_input());
            }
            match op {
                Cos => overflow_if_inf(arg1.cos())?,
                Sin => overflow_if_inf(arg1.sin())?,
                Tan => arg1.tan(),
                _ => 1.0 / arg1.tan(),
            }
        }
        Acosd | Asind => {
            if arg1.is_nan() {
                return Ok(f64::NAN);
            }
            let c = degree_consts();
            if !(-1.0..=1.0).contains(&arg1) {
                return Err(out_of_range_input());
            }
            let result = if op == Acosd {
                if arg1 >= 0.0 { acosd_q1(c, arg1) } else { 90.0 + asind_q1(c, -arg1) }
            } else if arg1 >= 0.0 {
                asind_q1(c, arg1)
            } else {
                -asind_q1(c, -arg1)
            };
            overflow_if_inf(result)?
        }
        Atand => {
            if arg1.is_nan() {
                return Ok(f64::NAN);
            }
            let c = degree_consts();
            let atan_arg1 = std::hint::black_box(arg1.atan());
            overflow_if_inf((atan_arg1 / c.atan_1_0) * 45.0)?
        }
        Atan2d => {
            if arg1.is_nan() || a[1].is_nan() {
                return Ok(f64::NAN);
            }
            let c = degree_consts();
            let atan2_arg1_arg2 = std::hint::black_box(arg1.atan2(a[1]));
            overflow_if_inf((atan2_arg1_arg2 / c.atan_1_0) * 45.0)?
        }
        Cosd | Cotd | Sind | Tand => {
            if arg1.is_nan() {
                return Ok(f64::NAN);
            }
            if arg1.is_infinite() {
                return Err(out_of_range_input());
            }
            let c = degree_consts();
            match op {
                Cosd => {
                    let (x, sign) = reduce_degrees(arg1, false, false, true);
                    overflow_if_inf(sign * cosd_q1(c, x))?
                }
                Sind => {
                    let (x, sign) = reduce_degrees(arg1, true, true, false);
                    overflow_if_inf(sign * sind_q1(c, x))?
                }
                Tand => {
                    let (x, sign) = reduce_degrees(arg1, true, true, true);
                    let tan_arg1 = std::hint::black_box(sind_q1(c, x) / cosd_q1(c, x));
                    let result = sign * (tan_arg1 / c.tan_45);
                    // on some machines we get tand(180) = minus zero
                    if result == 0.0 { 0.0 } else { result }
                }
                _ => {
                    let (x, sign) = reduce_degrees(arg1, true, true, true);
                    let cot_arg1 = std::hint::black_box(cosd_q1(c, x) / sind_q1(c, x));
                    let result = sign * (cot_arg1 / c.cot_45);
                    if result == 0.0 { 0.0 } else { result }
                }
            }
        }
        Degrees => float8_arith(ArithKind::Div, arg1, RADIANS_PER_DEGREE)?,
        Radians => float8_arith(ArithKind::Mul, arg1, RADIANS_PER_DEGREE)?,
        Sinh => {
            set_errno(0);
            let result = arg1.sinh();
            // if an ERANGE error occurs, the result is +/- infinity
            if errno() == ERANGE {
                if arg1 < 0.0 { f64::NEG_INFINITY } else { f64::INFINITY }
            } else {
                result
            }
        }
        Cosh => {
            set_errno(0);
            let mut result = arg1.cosh();
            if errno() == ERANGE {
                result = f64::INFINITY;
            }
            if result == 0.0 {
                return Err(float_underflow_error());
            }
            result
        }
        Tanh => overflow_if_inf(arg1.tanh())?,
        Asinh => arg1.asinh(),
        Acosh => {
            // the domain is [1, inf)
            if arg1 < 1.0 {
                return Err(out_of_range_input());
            }
            arg1.acosh()
        }
        Atanh => {
            // the domain is [-1, 1]
            if !(-1.0..=1.0).contains(&arg1) {
                return Err(out_of_range_input());
            }
            // glibc versions may produce the wrong errno for input of -1 or
            // 1, so handle those cases explicitly
            if arg1 == -1.0 {
                f64::NEG_INFINITY
            } else if arg1 == 1.0 {
                f64::INFINITY
            } else {
                arg1.atanh()
            }
        }
        // SAFETY: libm functions on plain doubles
        Erf => overflow_if_inf(unsafe { erf(arg1) })?,
        Erfc => overflow_if_inf(unsafe { erfc(arg1) })?,
        Gamma => {
            if arg1.is_nan() {
                arg1
            } else if arg1.is_infinite() {
                // per POSIX, an input of -Inf causes a domain error
                if arg1 < 0.0 {
                    return Err(float_overflow_error());
                }
                arg1
            } else {
                set_errno(0);
                // SAFETY: libm tgamma
                let result = unsafe { tgamma(arg1) };
                if errno() != 0 || result.is_infinite() || result.is_nan() {
                    return Err(if result != 0.0 { float_overflow_error() } else { float_underflow_error() });
                } else if result == 0.0 {
                    return Err(float_underflow_error());
                }
                result
            }
        }
        Lgamma => {
            set_errno(0);
            // SAFETY: libm lgamma
            let result = unsafe { lgamma(arg1) };
            if errno() == ERANGE || (result.is_infinite() && !arg1.is_infinite()) {
                return Err(float_overflow_error());
            }
            result
        }
        WidthBucket => width_bucket_float8(arg1, a[1], a[2], count)? as f64,
    })
}

/// dpow()
fn dpow(arg1: f64, arg2: f64) -> PgResult<f64> {
    // the POSIX spec says that NaN ^ 0 = 1, and 1 ^ NaN = 1, while all other
    // cases with NaN inputs yield NaN
    if arg1.is_nan() {
        if arg2.is_nan() || arg2 != 0.0 {
            return Ok(f64::NAN);
        }
        return Ok(1.0);
    }
    if arg2.is_nan() {
        if arg1 != 1.0 {
            return Ok(f64::NAN);
        }
        return Ok(1.0);
    }
    // the SQL spec requires that we emit a particular SQLSTATE error code
    // for certain error conditions
    if arg1 == 0.0 && arg2 < 0.0 {
        return Err(PgError::new("2201F", "zero raised to a negative power is undefined"));
    }
    if arg1 < 0.0 && arg2.floor() != arg2 {
        return Err(PgError::new("2201F", "a negative number raised to a non-integer power yields a complex result"));
    }
    // we don't trust the platform's pow() to handle infinity cases per
    // POSIX spec either, so deal with those explicitly too
    if arg2.is_infinite() {
        let absx = arg1.abs();
        return Ok(if absx == 1.0 {
            1.0
        } else if arg2 > 0.0 {
            // y = +Inf
            if absx > 1.0 { arg2 } else { 0.0 }
        } else if absx > 1.0 {
            // y = -Inf
            0.0
        } else {
            -arg2
        });
    }
    if arg1.is_infinite() {
        return Ok(if arg2 == 0.0 {
            1.0
        } else if arg1 > 0.0 {
            // x = +Inf
            if arg2 > 0.0 { arg1 } else { 0.0 }
        } else {
            // x = -Inf: the result sign depends on whether y is an odd
            // integer (y/2 is computed exactly)
            let halfy = arg2 / 2.0;
            let yisoddinteger = halfy.floor() != halfy;
            if arg2 > 0.0 {
                if yisoddinteger { arg1 } else { -arg1 }
            } else if yisoddinteger {
                -0.0
            } else {
                0.0
            }
        });
    }
    // pow() sets errno on only some platforms, so check both errno and
    // invalid output values
    set_errno(0);
    let result = arg1.powf(arg2);
    if result.is_nan() {
        // old glibc versions fail this way for abs(y) greater than 2^63:
        // assume y is finite but large
        if arg1 == 0.0 {
            return Ok(0.0); // we already verified y is positive
        }
        let absx = arg1.abs();
        if absx == 1.0 {
            return Ok(1.0);
        }
        return Err(if if arg2 >= 0.0 { absx > 1.0 } else { absx < 1.0 } { float_overflow_error() } else { float_underflow_error() });
    }
    if errno() == ERANGE {
        return Err(if result != 0.0 { float_overflow_error() } else { float_underflow_error() });
    }
    if result.is_infinite() {
        return Err(float_overflow_error());
    }
    if result == 0.0 && arg1 != 0.0 {
        return Err(float_underflow_error());
    }
    Ok(result)
}

/// width_bucket_float8()
fn width_bucket_float8(operand: f64, bound1: f64, bound2: f64, count: i64) -> PgResult<i32> {
    let wb = |m: &str| PgError::new("2201G", m); // ERRCODE_INVALID_ARGUMENT_FOR_WIDTH_BUCKET_FUNCTION
    let int_range = || PgError::new(code::NUMERIC_VALUE_OUT_OF_RANGE, "integer out of range");
    let count = count as i32;
    if count <= 0 {
        return Err(wb("count must be greater than zero"));
    }
    if bound1.is_nan() || bound2.is_nan() {
        return Err(wb("lower and upper bounds cannot be NaN"));
    }
    if bound1.is_infinite() || bound2.is_infinite() {
        return Err(wb("lower and upper bounds must be finite"));
    }
    let bucket = |num: f64, den: f64| -> i32 {
        // the C code stores the double into an int32 (truncation)
        let mut result = (count as f64 * (num / den)) as i32;
        // the product might round up to count due to roundoff error
        if result >= count {
            result = count - 1;
        }
        result + 1
    };
    Ok(if bound1 < bound2 {
        if operand.is_nan() || operand >= bound2 {
            count.checked_add(1).ok_or_else(int_range)?
        } else if operand < bound1 {
            0
        } else if !(bound2 - bound1).is_infinite() {
            bucket(operand - bound1, bound2 - bound1)
        } else {
            // the bounds are so far apart that their difference overflows
            bucket(operand / 2.0 - bound1 / 2.0, bound2 / 2.0 - bound1 / 2.0)
        }
    } else if bound1 > bound2 {
        if operand.is_nan() || operand > bound1 {
            0
        } else if operand <= bound2 {
            count.checked_add(1).ok_or_else(int_range)?
        } else if !(bound1 - bound2).is_infinite() {
            bucket(bound1 - operand, bound1 - bound2)
        } else {
            bucket(bound1 / 2.0 - operand / 2.0, bound1 / 2.0 - bound2 / 2.0)
        }
    } else {
        return Err(wb("lower bound cannot equal upper bound"));
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn input_like_postgres() {
        assert_eq!(float8in(" 1.5 ").unwrap(), 1.5);
        assert_eq!(float8in("0x10").unwrap(), 16.0);
        assert_eq!(float8in("0x1.8p1").unwrap(), 3.0);
        assert!(float8in("NaN").unwrap().is_nan());
        assert_eq!(float8in("-inf").unwrap(), f64::NEG_INFINITY);
        assert_eq!(float8in("4.9e-324").unwrap(), 4.9e-324);
        assert_eq!(float8in("1e309").unwrap_err().message, "\"1e309\" is out of range for type double precision");
        assert_eq!(float8in("2.4e-324").unwrap_err().message, "\"2.4e-324\" is out of range for type double precision");
        assert_eq!(float4in("1e39").unwrap_err().message, "\"1e39\" is out of range for type real");
        assert_eq!(float4in("1e-46").unwrap_err().message, "\"1e-46\" is out of range for type real");
        for bad in ["", " ", "1.5x", "1_000", "1e", "."] {
            assert_eq!(float8in(bad).unwrap_err().sqlstate, code::INVALID_TEXT_REPRESENTATION, "{bad:?}");
        }
    }

    #[test]
    fn output_like_postgres() {
        assert_eq!(float8out(1e15), "1e+15");
        assert_eq!(float8out(123456789012345.0), "123456789012345");
        assert_eq!(float8out(1.5e-5), "1.5e-05");
        assert_eq!(float8out(0.0001), "0.0001");
        assert_eq!(float4out(1e7), "1e+07");
        assert_eq!(float4out(100000.0), "100000");
        assert_eq!(float4out(1.25e-7), "1.25e-07");
        assert_eq!(float4out(0.1), "0.1");
        assert_eq!(float_to_numeric(0.1f32 as f64, true).unwrap().to_string(), "0.1");
    }
}

// ----------------------------------------------------------------------
// aggregates: float8_accum / float8_regr_accum and their final functions
// ----------------------------------------------------------------------

/// The final function of a float8_accum aggregate
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum AccumFinal {
    Avg,
    VarPop,
    VarSamp,
    StddevPop,
    StddevSamp,
}

/// The final function of a float8_regr_accum aggregate
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum RegrFinal {
    Count,
    Sxx,
    Syy,
    Sxy,
    AvgX,
    AvgY,
    R2,
    Slope,
    Intercept,
    CovarPop,
    CovarSamp,
    Corr,
}

/// float8_accum's transition array {N, Sx, Sxx}, using the Youngs-Cramer
/// algorithm
#[derive(Debug, Clone, Copy, Default)]
pub struct Accum {
    n: f64,
    sx: f64,
    sxx: f64,
}

impl Accum {
    /// the float8[] transition value {N, Sx, Sxx}
    pub fn from_array(v: &[f64]) -> Accum {
        Accum { n: v[0], sx: v[1], sxx: v[2] }
    }
    pub fn to_array(&self) -> [f64; 3] {
        [self.n, self.sx, self.sxx]
    }

    /// float8_accum() (and float4_accum(), whose input is widened first)
    pub fn add(&mut self, newval: f64) -> PgResult<()> {
        let n = self.n + 1.0;
        let sx = self.sx + newval;
        let mut sxx = self.sxx;
        if self.n > 0.0 {
            let tmp = newval * n - sx;
            sxx += tmp * tmp / (n * self.n);
            // overflow check: we only report an overflow error when finite
            // inputs lead to infinite results; Sxx becomes NaN when any
            // input is infinite
            if sx.is_infinite() || sxx.is_infinite() {
                if !self.sx.is_infinite() && !newval.is_infinite() {
                    return Err(float_overflow_error());
                }
                sxx = f64::NAN;
            }
        } else {
            // at the first input, we normally can leave Sxx as 0; but if
            // the first input is Inf or NaN, force Sxx to NaN
            if newval.is_nan() || newval.is_infinite() {
                sxx = f64::NAN;
            }
        }
        *self = Accum { n, sx, sxx };
        Ok(())
    }

    /// float8_combine()
    pub fn combine(&mut self, o: &Accum) -> PgResult<()> {
        if self.n == 0.0 {
            *self = Accum { ..*o };
        } else if o.n != 0.0 {
            let n = self.n + o.n;
            let sx = float8_arith(ArithKind::Add, self.sx, o.sx)?;
            let tmp = self.sx / self.n - o.sx / o.n;
            let sxx = self.sxx + o.sxx + self.n * o.n * tmp * tmp / n;
            if sxx.is_infinite() && !self.sxx.is_infinite() && !o.sxx.is_infinite() {
                return Err(float_overflow_error());
            }
            *self = Accum { n, sx, sxx };
        }
        Ok(())
    }

    pub fn finish(&self, f: AccumFinal) -> Option<f64> {
        let (n, sxx) = (self.n, self.sxx);
        match f {
            AccumFinal::Avg => (n != 0.0).then(|| self.sx / n),
            AccumFinal::VarPop => (n != 0.0).then(|| sxx / n),
            AccumFinal::VarSamp => (n > 1.0).then(|| sxx / (n - 1.0)),
            AccumFinal::StddevPop => (n != 0.0).then(|| (sxx / n).sqrt()),
            AccumFinal::StddevSamp => (n > 1.0).then(|| (sxx / (n - 1.0)).sqrt()),
        }
    }
}

/// float8_regr_accum's transition array {N, Sx, Sxx, Sy, Syy, Sxy,
/// commonX, commonY}
#[derive(Debug, Clone, Copy, Default)]
pub struct RegrAccum {
    n: f64,
    sx: f64,
    sxx: f64,
    sy: f64,
    syy: f64,
    sxy: f64,
    common_x: f64,
    common_y: f64,
    /// regr_count's int8inc_float8_float8
    count: i64,
}

impl RegrAccum {
    /// the float8[] transition value {N, Sx, Sxx, Sy, Syy, Sxy, commonX, commonY}
    pub fn from_array(v: &[f64]) -> RegrAccum {
        RegrAccum { n: v[0], sx: v[1], sxx: v[2], sy: v[3], syy: v[4], sxy: v[5], common_x: v[6], common_y: v[7], count: 0 }
    }
    pub fn to_array(&self) -> [f64; 8] {
        [self.n, self.sx, self.sxx, self.sy, self.syy, self.sxy, self.common_x, self.common_y]
    }

    /// float8_regr_combine()
    pub fn combine(&mut self, o: &RegrAccum) -> PgResult<()> {
        let t = *self;
        if t.n == 0.0 {
            *self = *o;
            return Ok(());
        }
        if o.n == 0.0 {
            return Ok(());
        }
        let n = t.n + o.n;
        let (sx, sy) = (t.sx + o.sx, t.sy + o.sy);
        // have there been different inputs?
        let same = |a: f64, b: f64| if a == b || (a.is_nan() && b.is_nan()) { a } else { f64::NAN };
        let (common_x, common_y) = (same(t.common_x, o.common_x), same(t.common_y, o.common_y));
        let (tmp_x, tmp_y) = (t.sx / t.n - o.sx / o.n, t.sy / t.n - o.sy / o.n);
        let (mut sxx, mut syy, mut sxy) = (t.sxx + o.sxx, t.syy + o.syy, t.sxy + o.sxy);
        if common_x.is_nan() {
            sxx += t.n * o.n * tmp_x * tmp_x / n;
        }
        if common_y.is_nan() {
            syy += t.n * o.n * tmp_y * tmp_y / n;
        }
        if common_x.is_nan() && common_y.is_nan() {
            sxy += t.n * o.n * tmp_x * tmp_y / n;
        } else if !sx.is_finite() || !sy.is_finite() {
            sxy = f64::NAN;
        }
        let inf = f64::is_infinite;
        if (inf(sx) || inf(sxx)) && !inf(t.sx) && !inf(o.sx) || (inf(sy) || inf(syy)) && !inf(t.sy) && !inf(o.sy) || inf(sxy) && !inf(t.sx) && !inf(o.sx) && !inf(t.sy) && !inf(o.sy) {
            return Err(float_overflow_error());
        }
        if sxx.is_infinite() {
            sxx = f64::NAN;
        }
        if syy.is_infinite() {
            syy = f64::NAN;
        }
        if sxy.is_infinite() {
            sxy = f64::NAN;
        }
        *self = RegrAccum { n, sx, sxx, sy, syy, sxy, common_x, common_y, count: t.count + o.count };
        Ok(())
    }

    /// float8_regr_accum(Y, X)
    pub fn add(&mut self, new_y: f64, new_x: f64) -> PgResult<()> {
        let t = *self;
        let n = t.n + 1.0;
        let sx = t.sx + new_x;
        let sy = t.sy + new_y;
        let (mut sxx, mut syy, mut sxy) = (t.sxx, t.syy, t.sxy);
        let (mut common_x, mut common_y) = (t.common_x, t.common_y);
        if t.n > 0.0 {
            // track whether all inputs are the same: then the sums are
            // exactly 0, which roundoff could otherwise spoil
            if new_x != common_x || new_x.is_nan() {
                common_x = f64::NAN;
            }
            if new_y != common_y || new_y.is_nan() {
                common_y = f64::NAN;
            }
            let tmp_x = new_x * n - sx;
            let tmp_y = new_y * n - sy;
            let scale = 1.0 / (n * t.n);
            if common_x.is_nan() {
                sxx += tmp_x * tmp_x * scale;
            }
            if common_y.is_nan() {
                syy += tmp_y * tmp_y * scale;
            }
            if common_x.is_nan() && common_y.is_nan() {
                sxy += tmp_x * tmp_y * scale;
            } else if new_x.is_nan() || new_x.is_infinite() || new_y.is_nan() || new_y.is_infinite() {
                sxy = f64::NAN;
            }
            // overflow check, as in float8_accum
            if sx.is_infinite() || sxx.is_infinite() || sy.is_infinite() || syy.is_infinite() || sxy.is_infinite() {
                if ((sx.is_infinite() || sxx.is_infinite()) && !t.sx.is_infinite() && !new_x.is_infinite())
                    || ((sy.is_infinite() || syy.is_infinite()) && !t.sy.is_infinite() && !new_y.is_infinite())
                    || (sxy.is_infinite() && !t.sx.is_infinite() && !new_x.is_infinite() && !t.sy.is_infinite() && !new_y.is_infinite())
                {
                    return Err(float_overflow_error());
                }
                if sxx.is_infinite() {
                    sxx = f64::NAN;
                }
                if syy.is_infinite() {
                    syy = f64::NAN;
                }
                if sxy.is_infinite() {
                    sxy = f64::NAN;
                }
            }
        } else {
            // at the first input, force the dependent sums to NaN when the
            // input is Inf or NaN
            if new_x.is_nan() || new_x.is_infinite() {
                sxx = f64::NAN;
                sxy = f64::NAN;
            }
            if new_y.is_nan() || new_y.is_infinite() {
                syy = f64::NAN;
                sxy = f64::NAN;
            }
            common_x = new_x;
            common_y = new_y;
        }
        *self = RegrAccum { n, sx, sxx, sy, syy, sxy, common_x, common_y, count: t.count + 1 };
        Ok(())
    }

    /// The final functions; regr_count returns its count as f64
    pub fn finish(&self, f: RegrFinal) -> Option<f64> {
        let t = self;
        let n = t.n;
        match f {
            RegrFinal::Count => Some(t.count as f64),
            RegrFinal::Sxx => (n >= 1.0).then_some(t.sxx),
            RegrFinal::Syy => (n >= 1.0).then_some(t.syy),
            RegrFinal::Sxy => (n >= 1.0).then_some(t.sxy),
            RegrFinal::AvgX => (n >= 1.0).then(|| if !t.common_x.is_nan() { t.common_x } else { t.sx / n }),
            RegrFinal::AvgY => (n >= 1.0).then(|| if !t.common_y.is_nan() { t.common_y } else { t.sy / n }),
            RegrFinal::CovarPop => (n >= 1.0).then(|| t.sxy / n),
            RegrFinal::CovarSamp => (n >= 2.0).then(|| t.sxy / (n - 1.0)),
            RegrFinal::Corr => {
                if n < 1.0 || t.sxx == 0.0 || t.syy == 0.0 {
                    return None;
                }
                // the product Sxx * Syy might underflow or overflow
                let product = t.sxx * t.syy;
                let sqrtproduct = if product == 0.0 || product.is_infinite() { t.sxx.sqrt() * t.syy.sqrt() } else { product.sqrt() };
                Some((t.sxy / sqrtproduct).clamp(-1.0, 1.0))
            }
            RegrFinal::R2 => {
                if n < 1.0 || t.sxx == 0.0 {
                    return None;
                }
                // per spec, return 1.0 for a horizontal line
                if t.syy == 0.0 {
                    return Some(1.0);
                }
                let numerator = t.sxy * t.sxy;
                let denominator = t.sxx * t.syy;
                let result = if numerator == 0.0 || numerator.is_infinite() || denominator == 0.0 || denominator.is_infinite() {
                    let sqrtresult = t.sxy / (t.sxx.sqrt() * t.syy.sqrt());
                    sqrtresult * sqrtresult
                } else {
                    numerator / denominator
                };
                // (NaN stays NaN)
                Some(if result > 1.0 { 1.0 } else { result })
            }
            RegrFinal::Slope => (n >= 1.0 && t.sxx != 0.0).then(|| t.sxy / t.sxx),
            RegrFinal::Intercept => {
                if n < 1.0 || t.sxx == 0.0 {
                    return None;
                }
                // the intercept is (Sy - dy) / N with dy = Sx * Sxy / Sxx; the
                // intermediate product might underflow or overflow, so then
                // recompute from normalized mantissas and exponents
                let mut dy = t.sx * t.sxy / t.sxx;
                if (dy == 0.0 || dy.is_infinite()) && ![t.sx, t.sxy, t.sxx].iter().any(|v| v.is_infinite() || v.is_nan()) {
                    let (m_sx, n_sx) = frexp(t.sx);
                    let (m_sxy, n_sxy) = frexp(t.sxy);
                    let (m_sxx, n_sxx) = frexp(t.sxx);
                    let m_dy = m_sx * m_sxy / m_sxx;
                    dy = ldexp(m_dy, n_sx + n_sxy - n_sxx);
                }
                Some((t.sy - dy) / n)
            }
        }
    }
}

/// frexp(): x = m * 2^e with 0.5 <= |m| < 1
fn frexp(x: f64) -> (f64, i32) {
    if x == 0.0 || x.is_nan() || x.is_infinite() {
        return (x, 0);
    }
    let bits = x.to_bits();
    let exp = ((bits >> 52) & 0x7ff) as i32;
    if exp == 0 {
        // subnormal: scale up first
        let (m, e) = frexp(x * 2f64.powi(54));
        return (m, e - 54);
    }
    let e = exp - 1022;
    let m = f64::from_bits((bits & !(0x7ffu64 << 52)) | (1022u64 << 52));
    (m, e)
}

/// ldexp(): m * 2^e, with gradual underflow
fn ldexp(m: f64, e: i32) -> f64 {
    // split the scaling so intermediate powers stay finite
    let mut v = m;
    let mut e = e;
    while e > 1000 {
        v *= 2f64.powi(1000);
        e -= 1000;
    }
    while e < -1000 {
        v *= 2f64.powi(-1000);
        e += 1000;
    }
    v * 2f64.powi(e)
}
