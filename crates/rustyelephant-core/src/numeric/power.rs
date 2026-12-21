//! Port of numeric_power(), numeric_sqrt(), numeric_exp(), numeric_ln(),
//! numeric_log() and the NumericVar routines they need from
//! src/backend/utils/adt/numeric.c (PostgreSQL 19.0): power_var,
//! power_var_int, exp_var, ln_var, log_var, estimate_ln_dweight, sqrt_var.
//!
//! Portions Copyright (c) 1996-2026, PostgreSQL Global Development Group
//! Portions Copyright (c) 1994, Regents of the University of California
//!
//! A NumericVar here is an exact value plus its display scale. The C code's
//! mul_var() ignores input digits beyond a few guard digits and its
//! inexact div_var() (used by ln_var) approximates quotient digits; this port
//! computes those products and quotients exactly before rounding, which
//! gives the same result except when a carry would have crossed the guard
//! digits. sqrt_var() reproduces the C result exactly: the floor square root
//! of the input truncated to the digits Karatsuba's algorithm reads, then
//! rounded.

use super::*;

const DEC_DIGITS: i32 = 4;
const NBASE: i32 = 10000;
const NUMERIC_MIN_DISPLAY_SCALE: i32 = 0;
const NUMERIC_MAX_DISPLAY_SCALE_I: i32 = 1000;
const NUMERIC_MIN_SIG_DIGITS_I: i32 = 16;
const NUMERIC_MAX_RESULT_SCALE: f64 = (NUMERIC_MAX_PRECISION * 2) as f64;
const NUMERIC_WEIGHT_MAX: i32 = i16::MAX as i32;

fn power_error(msg: &str) -> PgError {
    PgError::new("2201F", msg) // ERRCODE_INVALID_ARGUMENT_FOR_POWER_FUNCTION
}

fn log_error(msg: &str) -> PgError {
    PgError::new("2201E", msg) // ERRCODE_INVALID_ARGUMENT_FOR_LOG
}

/// NumericVar: a finite value and its display scale (which may be
/// negative transiently, as in C).
#[derive(Clone, Debug)]
struct Var {
    v: Numeric,
    dscale: i32,
}

impl Var {
    fn from_num(n: &Numeric) -> Var {
        Var { v: n.clone(), dscale: n.scale as i32 }
    }
    fn int(i: i64) -> Var {
        Var::from_num(&Numeric::from_i64(i))
    }
    fn lit(s: &str) -> Var {
        Var::from_num(&Numeric::parse(s).expect("constant"))
    }
    fn zero(dscale: i32) -> Var {
        Var { v: Numeric::zero(), dscale }
    }
    fn is_zero(&self) -> bool {
        self.v.is_zero()
    }
    fn is_neg(&self) -> bool {
        self.v.neg
    }
    /// (weight, digits) in NBASE, stripped of leading and trailing zeroes
    fn nbase(&self) -> (i32, Vec<i32>) {
        let (w, _, _, d) = self.v.to_nbase();
        (w as i32, d.into_iter().map(|x| x as i32).collect())
    }
    fn weight(&self) -> i32 {
        if self.is_zero() { 0 } else { self.nbase().0 }
    }
    fn cmp(&self, o: &Var) -> Ordering {
        self.v.cmp(&o.v)
    }
    /// numericvar_to_double_no_overflow()
    fn to_f64(&self) -> f64 {
        self.v.to_f64()
    }
    /// make_result()
    fn into_numeric(self) -> Numeric {
        let s = self.dscale.max(0) as u32;
        self.v.round(s as i32).with_scale(s)
    }
}

fn exact_mul(a: &Numeric, b: &Numeric) -> Numeric {
    Numeric::finite(a.neg != b.neg, a.mag.mul(&b.mag), a.scale + b.scale)
}

/// round_var(): round to rscale fractional digits (rscale < 0 rounds left
/// of the decimal point) and set the display scale.
fn round_var(x: &Var, rscale: i32) -> Var {
    Var { v: x.v.round(rscale), dscale: rscale }
}

/// add_var()
fn add_var(a: &Var, b: &Var) -> Var {
    Var { v: a.v.signed_add(&b.v, false), dscale: a.dscale.max(b.dscale) }
}

/// sub_var()
fn sub_var(a: &Var, b: &Var) -> Var {
    Var { v: a.v.signed_add(&b.v, true), dscale: a.dscale.max(b.dscale) }
}

/// mul_var(): product rounded to rscale fractional digits
fn mul_var(a: &Var, b: &Var, rscale: i32) -> Var {
    if a.is_zero() || b.is_zero() {
        return Var::zero(rscale);
    }
    round_var(&Var { v: exact_mul(&a.v, &b.v), dscale: rscale }, rscale)
}

/// div_var(): quotient to rscale fractional digits, rounded or truncated
fn div_var(a: &Var, b: &Var, rscale: i32, round: bool) -> PgResult<Var> {
    if b.is_zero() {
        return Err(PgError::new(code::DIVISION_BY_ZERO, "division by zero"));
    }
    if a.is_zero() {
        return Ok(Var::zero(rscale));
    }
    let q = a.v.div_rscale(&b.v, rscale.max(0) as u32, round);
    let q = if rscale < 0 { if round { q.round(rscale) } else { q.trunc(rscale) } } else { q };
    Ok(Var { v: q, dscale: rscale })
}

/// div_var_int() with ival_weight 0
fn div_var_int(a: &Var, ival: i64, rscale: i32, round: bool) -> PgResult<Var> {
    div_var(a, &Var::int(ival), rscale, round)
}

/// Floor square root of a big unsigned integer (Newton's method).
fn isqrt(n: &BigUint) -> BigUint {
    if n.is_zero() {
        return BigUint::zero();
    }
    // start above the root: 10^ceil(digits/2)
    let digits = n.to_decimal().len() as u32;
    let mut x = BigUint::pow10(digits.div_ceil(2));
    loop {
        // y = (x + n / x) / 2
        let (q, _) = n.divmod(&x);
        let (y, _) = x.add(&q).divmod_small(2);
        if y.cmp_mag(&x) != Ordering::Less {
            return x;
        }
        x = y;
    }
}

/// sqrt_var(): the square root, rounded to rscale fractional digits
/// (rscale < 0 rounds before the decimal point).
fn sqrt_var(arg: &Var, rscale: i32) -> PgResult<Var> {
    match arg.cmp(&Var::int(0)) {
        Ordering::Equal => return Ok(Var::zero(rscale)),
        Ordering::Less => return Err(power_error("cannot take square root of a negative number")),
        Ordering::Greater => {}
    }
    let arg_weight = arg.weight();
    // the result weight is half the input weight, rounded towards minus infinity
    let res_weight = if arg_weight >= 0 { arg_weight / 2 } else { -((-arg_weight - 1) / 2 + 1) };
    // number of NBASE digits to compute: at least 1 extra decimal digit,
    // and always at least 1 NBASE digit
    let res_ndigits = if rscale + 1 >= 0 {
        res_weight + 1 + (rscale + DEC_DIGITS) / DEC_DIGITS
    } else {
        res_weight + 1 - (-rscale - 1) / DEC_DIGITS
    }
    .max(1);
    // number of source NBASE digits the integer square root reads
    let src_ndigits = (arg_weight + 1 + (res_ndigits - res_weight - 1) * 2).max(1);
    // the input as an integer of src_ndigits NBASE digits (truncated or
    // zero-padded): floor(arg * NBASE^e2)
    let e2 = src_ndigits - arg_weight - 1;
    let scaled = if e2 >= 0 {
        arg.v.mag.mul_pow10((e2 * DEC_DIGITS) as u32)
    } else {
        arg.v.mag.clone()
    };
    let int_part = {
        let s = arg.v.scale as i64 - if e2 >= 0 { 0 } else { (e2 * DEC_DIGITS) as i64 };
        let (q, _) = scaled.divmod(&BigUint::pow10(s as u32));
        q
    };
    let root = isqrt(&int_part);
    // the root has weight res_weight; its last digit is at NBASE^-(e2/2)
    let k = e2 / 2;
    let v = if k >= 0 {
        Numeric::finite(false, root, (k * DEC_DIGITS) as u32)
    } else {
        Numeric::finite(false, root.mul_pow10((-k * DEC_DIGITS) as u32), 0)
    };
    Ok(round_var(&Var { v, dscale: rscale }, rscale))
}

/// exp_var(): e ^ arg to rscale fractional digits
fn exp_var(arg: &Var, rscale: i32) -> PgResult<Var> {
    let mut x = arg.clone();
    // estimate the dweight of the result using floating point arithmetic
    let mut val = x.to_f64();
    // guard against overflow/underflow
    if val.abs() >= NUMERIC_MAX_RESULT_SCALE * 3.0 {
        if val > 0.0 {
            return Err(overflow());
        }
        return Ok(Var::zero(rscale));
    }
    // decimal weight = log10(e^x) = x * log10(e)
    let dweight = (val * 0.434294481903252) as i32;
    // reduce x to the range -0.01 <= x <= 0.01 (approximately) by dividing
    // by 2^ndiv2, to improve the convergence rate of the Taylor series
    let mut ndiv2 = 0;
    if val.abs() > 0.01 {
        ndiv2 = 1;
        val /= 2.0;
        while val.abs() > 0.01 {
            ndiv2 += 1;
            val /= 2.0;
        }
        let local_rscale = x.dscale + ndiv2;
        x = div_var_int(&x, 1i64 << ndiv2, local_rscale, true)?;
    }
    // set the scale for the Taylor series expansion
    let sig_digits = (1 + dweight + rscale + (ndiv2 as f64 * 0.301029995663981) as i32).max(0) + 8;
    let local_rscale = sig_digits - 1;
    // exp(x) = 1 + x + x^2/2! + x^3/3! + ...
    let mut result = add_var(&Var::int(1), &x);
    let mut elem = mul_var(&x, &x, local_rscale);
    let mut ni = 2;
    elem = div_var_int(&elem, ni, local_rscale, true)?;
    while !elem.is_zero() {
        result = add_var(&result, &elem);
        elem = mul_var(&elem, &x, local_rscale);
        ni += 1;
        elem = div_var_int(&elem, ni, local_rscale, true)?;
    }
    // compensate for the argument range reduction
    while ndiv2 > 0 {
        ndiv2 -= 1;
        let local_rscale = (sig_digits - result.weight() * 2 * DEC_DIGITS).max(NUMERIC_MIN_DISPLAY_SCALE);
        result = mul_var(&result, &result, local_rscale);
    }
    // round to requested rscale
    Ok(round_var(&result, rscale))
}

/// estimate_ln_dweight(): approximately log10(abs(ln(var)))
fn estimate_ln_dweight(var: &Var) -> i32 {
    // caller should fail on ln(negative), but for the moment return zero
    if var.is_neg() {
        return 0;
    }
    if var.cmp(&Var::lit("0.9")) != Ordering::Less && var.cmp(&Var::lit("1.1")) != Ordering::Greater {
        // 0.9 <= var <= 1.1: estimate it using ln(1+x) ~= x
        let x = sub_var(var, &Var::int(1));
        if !x.is_zero() {
            let (w, d) = x.nbase();
            w * DEC_DIGITS + (d[0] as f64).log10() as i32
        } else {
            // x = 0; since ln(1) = 0 exactly, we don't need extra digits
            0
        }
    } else if !var.is_zero() {
        // estimate the logarithm using the first couple of digits
        let (w, d) = var.nbase();
        let mut digits = d[0];
        let mut dweight = w * DEC_DIGITS;
        if d.len() > 1 {
            digits = digits * NBASE + d[1];
            dweight -= DEC_DIGITS;
        }
        // var ~= digits * 10^dweight, so ln(var) ~= ln(digits) + dweight * ln(10)
        let ln_var = (digits as f64).ln() + dweight as f64 * 2.302585092994046;
        ln_var.abs().log10() as i32
    } else {
        // caller should fail on ln(0), but for the moment return zero
        0
    }
}

/// ln_var(): the natural log of arg to rscale fractional digits
fn ln_var(arg: &Var, rscale: i32) -> PgResult<Var> {
    match arg.cmp(&Var::int(0)) {
        Ordering::Equal => return Err(log_error("cannot take logarithm of zero")),
        Ordering::Less => return Err(log_error("cannot take logarithm of a negative number")),
        Ordering::Greater => {}
    }
    let two = Var::int(2);
    let mut x = arg.clone();
    let mut fact = two.clone();
    // reduce input into range 0.9 < x < 1.1 with repeated sqrt() operations,
    // keeping about rscale+6 significant digits at each step
    let mut nsqrt = 0;
    while x.cmp(&Var::lit("0.9")) != Ordering::Greater {
        let local_rscale = rscale - x.weight() * DEC_DIGITS / 2 + 8;
        x = sqrt_var(&x, local_rscale)?;
        fact = mul_var(&fact, &two, 0);
        nsqrt += 1;
    }
    while x.cmp(&Var::lit("1.1")) != Ordering::Less {
        let local_rscale = rscale - x.weight() * DEC_DIGITS / 2 + 8;
        x = sqrt_var(&x, local_rscale)?;
        fact = mul_var(&fact, &two, 0);
        nsqrt += 1;
    }
    // Taylor series for 0.5 * ln((1+z)/(1-z)) = z + z^3/3 + z^5/5 + ...
    // with z = (x-1)/(x+1); the result is multiplied by 2^(nsqrt+1)
    let local_rscale = rscale + ((nsqrt + 1) as f64 * 0.301029995663981) as i32 + 8;
    let one = Var::int(1);
    let mut result = sub_var(&x, &one);
    let elem = add_var(&x, &one);
    result = div_var(&result, &elem, local_rscale, true)?;
    let mut xx = result.clone();
    let x = mul_var(&result, &result, local_rscale);
    let mut ni = 1;
    loop {
        ni += 2;
        xx = mul_var(&xx, &x, local_rscale);
        let elem = div_var_int(&xx, ni, local_rscale, true)?;
        if elem.is_zero() {
            break;
        }
        result = add_var(&result, &elem);
        if elem.weight() < result.weight() - local_rscale * 2 / DEC_DIGITS {
            break;
        }
    }
    // compensate for argument range reduction, round to requested rscale
    Ok(mul_var(&result, &fact, rscale))
}

/// power_var_int(): base ^ exp for an integer exp; chooses the result scale
fn power_var_int(base: &Var, exp: i32, exp_dscale: i32) -> PgResult<Var> {
    // choose the result scale from an estimate of the decimal weight of the
    // result, computed in double precision
    let f = if !base.is_zero() {
        // base ~= f * 10^p
        let (w, d) = base.nbase();
        let mut f = d[0] as f64;
        let mut p = w * DEC_DIGITS;
        let mut i = 1;
        while i < d.len() && (i as i32) * DEC_DIGITS < 16 {
            f = f * NBASE as f64 + d[i] as f64;
            p -= DEC_DIGITS;
            i += 1;
        }
        exp as f64 * (f.log10() + p as f64) // approximate decimal result weight
    } else {
        0.0 // result is 0 or 1 (weight 0), or error
    };
    // overflow/underflow tests with fuzz factors
    if f > ((NUMERIC_WEIGHT_MAX + 1) * DEC_DIGITS) as f64 {
        return Err(overflow());
    }
    if f + 1.0 < -NUMERIC_MAX_DISPLAY_SCALE_I as f64 {
        return Ok(Var::zero(NUMERIC_MAX_DISPLAY_SCALE_I));
    }
    // choose the result scale in the same way as power_var()
    let rscale = (NUMERIC_MIN_SIG_DIGITS_I - f as i32)
        .max(base.dscale)
        .max(exp_dscale)
        .max(NUMERIC_MIN_DISPLAY_SCALE)
        .min(NUMERIC_MAX_DISPLAY_SCALE_I);

    // handle some common special cases, as well as corner cases
    match exp {
        // 0 ^ 0 is 1, as SQL:2003 requires
        0 => return Ok(Var { v: Numeric::from_i64(1), dscale: rscale }),
        1 => return Ok(round_var(base, rscale)),
        -1 => return div_var(&Var::int(1), base, rscale, true),
        2 => return Ok(mul_var(base, base, rscale)),
        _ => {}
    }
    // the special case where the base is zero
    if base.is_zero() {
        if exp < 0 {
            return Err(PgError::new(code::DIVISION_BY_ZERO, "division by zero"));
        }
        return Ok(Var::zero(rscale));
    }

    // the general case repeatedly multiplies base according to the bit
    // pattern of exp, with local rscales that keep a fixed number of
    // significant digits
    let mut sig_digits = 1 + rscale + f as i32;
    sig_digits += (exp as f64).abs().ln() as i32 + 8;

    let mut neg = exp < 0;
    let mut mask = exp.unsigned_abs();
    let mut base_prod = base.clone();
    let mut result = if mask & 1 != 0 { base.clone() } else { Var::int(1) };
    loop {
        mask >>= 1;
        if mask == 0 {
            break;
        }
        let local_rscale = (sig_digits - 2 * base_prod.weight() * DEC_DIGITS).min(2 * base_prod.dscale).max(NUMERIC_MIN_DISPLAY_SCALE);
        base_prod = mul_var(&base_prod, &base_prod, local_rscale);
        if mask & 1 != 0 {
            let local_rscale = (sig_digits - (base_prod.weight() + result.weight()) * DEC_DIGITS)
                .min(base_prod.dscale + result.dscale)
                .max(NUMERIC_MIN_DISPLAY_SCALE);
            result = mul_var(&base_prod, &result, local_rscale);
        }
        // once the weight exceeds what fits in int16, the result is sure to
        // overflow (or underflow, if exp < 0)
        if base_prod.weight() > NUMERIC_WEIGHT_MAX || result.weight() > NUMERIC_WEIGHT_MAX {
            if !neg {
                return Err(overflow());
            }
            result = Var::zero(0);
            neg = false;
            break;
        }
    }
    // compensate for input sign, and round to requested rscale
    if neg { div_var(&Var::int(1), &result, rscale, true) } else { Ok(round_var(&result, rscale)) }
}

/// Is the var an integer (no digits right of the decimal point)?
fn is_integral(v: &Var) -> bool {
    if v.is_zero() {
        return true;
    }
    let (w, d) = v.nbase();
    d.len() as i32 <= w + 1
}

/// The var is an odd integer
fn is_odd_integer(v: &Var) -> bool {
    if v.is_zero() {
        return false;
    }
    let (w, d) = v.nbase();
    d.len() as i32 == w + 1 && d[d.len() - 1] & 1 != 0
}

/// power_var(): base ^ exp; chooses the result scale
fn power_var(base: &Var, exp: &Var) -> PgResult<Var> {
    // if exp can be represented as an integer, use power_var_int
    if is_integral(exp) {
        if let Some(e) = exp.v.to_i64() {
            if e >= i32::MIN as i64 && e <= i32::MAX as i64 {
                return power_var_int(base, e as i32, exp.dscale);
            }
        }
    }
    // this avoids log(0) for cases of 0 raised to a non-integer
    if base.is_zero() {
        return Ok(Var::zero(NUMERIC_MIN_SIG_DIGITS_I));
    }
    // if base is negative, insist that exp be an integer; the result is
    // then positive if exp is even and negative if exp is odd
    let (res_neg, base) = if base.is_neg() {
        if !is_integral(exp) {
            return Err(power_error("a negative number raised to a non-integer power yields a complex result"));
        }
        (is_odd_integer(exp), Var { v: base.v.abs(), dscale: base.dscale })
    } else {
        (false, base.clone())
    };

    // decide on the scale for the ln() calculation from an initial
    // low-precision calculation of exp * ln(base)
    let ln_dweight = estimate_ln_dweight(&base);
    let local_rscale = (8 - ln_dweight).max(NUMERIC_MIN_DISPLAY_SCALE);
    let ln_base = ln_var(&base, local_rscale)?;
    let ln_num = mul_var(&ln_base, exp, local_rscale);
    let mut val = ln_num.to_f64();
    // initial overflow/underflow test with fuzz factor
    if val.abs() > NUMERIC_MAX_RESULT_SCALE * 3.01 {
        if val > 0.0 {
            return Err(overflow());
        }
        return Ok(Var::zero(NUMERIC_MAX_DISPLAY_SCALE_I));
    }
    val *= 0.434294481903252; // approximate decimal result weight
    // choose the result scale
    let rscale = (NUMERIC_MIN_SIG_DIGITS_I - val as i32)
        .max(base.dscale)
        .max(exp.dscale)
        .max(NUMERIC_MIN_DISPLAY_SCALE)
        .min(NUMERIC_MAX_DISPLAY_SCALE_I);
    // significant digits required in the result
    let sig_digits = (rscale + val as i32).max(0);
    // set the scale for the real exp * ln(base) calculation
    let local_rscale = (sig_digits - ln_dweight + 8).max(NUMERIC_MIN_DISPLAY_SCALE);
    // and do the real calculation
    let ln_base = ln_var(&base, local_rscale)?;
    let ln_num = mul_var(&ln_base, exp, local_rscale);
    let mut result = exp_var(&ln_num, rscale)?;
    if res_neg && !result.is_zero() {
        result.v = result.v.neg();
    }
    Ok(result)
}

impl Numeric {
    /// numeric_power()
    pub fn power(&self, o: &Numeric) -> PgResult<Numeric> {
        let sign = |n: &Numeric| -> i32 {
            match n.kind {
                Kind::PosInf => 1,
                Kind::NegInf => -1,
                _ if n.is_zero() => 0,
                _ if n.neg => -1,
                _ => 1,
            }
        };
        let one = Numeric::from_i64(1);
        // handle NaN and infinities, following POSIX pow(3): NaN ^ 0 = 1 and
        // 1 ^ NaN = 1, while all other cases with NaN inputs yield NaN
        if !self.is_finite() || !o.is_finite() {
            if self.is_nan() {
                if o.is_finite() && o.is_zero() {
                    return Ok(one);
                }
                return Ok(Numeric::nan());
            }
            if o.is_nan() {
                if self.is_finite() && self.cmp(&one) == Ordering::Equal {
                    return Ok(one);
                }
                return Ok(Numeric::nan());
            }
            // at least one input is infinite, but error rules still apply
            let (sign1, sign2) = (sign(self), sign(o));
            if sign1 == 0 && sign2 < 0 {
                return Err(power_error("zero raised to a negative power is undefined"));
            }
            let o_integral = !o.is_finite() || is_integral(&Var::from_num(o));
            if sign1 < 0 && !o_integral {
                return Err(power_error("a negative number raised to a non-integer power yields a complex result"));
            }
            // for any value of y, if x is +1, 1.0 shall be returned
            if self.is_finite() && self.cmp(&one) == Ordering::Equal {
                return Ok(one);
            }
            // for any value of x, if y is [-]0, 1.0 shall be returned
            if sign2 == 0 {
                return Ok(one);
            }
            // for y > 0, if x is [-]0, +0 shall be returned
            if sign1 == 0 && sign2 > 0 {
                return Ok(Numeric::zero());
            }
            // infinite y: compare |x| with 1
            if !o.is_finite() {
                let abs_x_gt_one = if !self.is_finite() {
                    true // x is either Inf or -Inf
                } else {
                    if self.cmp(&Numeric::from_i64(-1)) == Ordering::Equal {
                        return Ok(one);
                    }
                    self.abs().cmp(&one) == Ordering::Greater
                };
                return Ok(if abs_x_gt_one == (sign2 > 0) { Numeric::inf(false) } else { Numeric::zero() });
            }
            // x is +Inf
            if self.kind == Kind::PosInf {
                return Ok(if sign2 > 0 { Numeric::inf(false) } else { Numeric::zero() });
            }
            // x is -Inf: y < 0 gives 0; y > 0 gives -Inf for odd integers
            if sign2 < 0 {
                return Ok(Numeric::zero());
            }
            return Ok(if is_odd_integer(&Var::from_num(o)) { Numeric::inf(true) } else { Numeric::inf(false) });
        }
        // the SQL spec requires a particular SQLSTATE for 0 ^ -1
        if self.is_zero() && o.neg && !o.is_zero() {
            return Err(power_error("zero raised to a negative power is undefined"));
        }
        let r = power_var(&Var::from_num(self), &Var::from_num(o))?;
        Ok(r.into_numeric())
    }
}

fn clamp_rscale(r: i32, dscale: i32) -> i32 {
    r.max(dscale).max(NUMERIC_MIN_DISPLAY_SCALE).min(NUMERIC_MAX_DISPLAY_SCALE_I)
}

impl Numeric {
    /// numeric_sqrt()
    pub fn sqrt(&self) -> PgResult<Numeric> {
        if !self.is_finite() {
            if self.kind == Kind::NegInf {
                return Err(power_error("cannot take square root of a negative number"));
            }
            return Ok(self.clone());
        }
        let arg = Var::from_num(self);
        // assume the input was normalized, so arg.weight is accurate
        let sweight = arg.weight() * DEC_DIGITS / 2 + 1;
        let rscale = clamp_rscale(NUMERIC_MIN_SIG_DIGITS_I - sweight, arg.dscale);
        Ok(sqrt_var(&arg, rscale)?.into_numeric())
    }

    /// numeric_exp()
    pub fn exp(&self) -> PgResult<Numeric> {
        if !self.is_finite() {
            if self.kind == Kind::NegInf {
                return Ok(Numeric::zero());
            }
            return Ok(self.clone());
        }
        let arg = Var::from_num(self);
        // the result scale from an estimate of the result's decimal weight
        let val = (arg.to_f64() * 0.434294481903252).clamp(-NUMERIC_MAX_RESULT_SCALE, NUMERIC_MAX_RESULT_SCALE);
        let rscale = clamp_rscale(NUMERIC_MIN_SIG_DIGITS_I - val as i32, arg.dscale);
        Ok(exp_var(&arg, rscale)?.into_numeric())
    }

    /// numeric_ln()
    pub fn ln(&self) -> PgResult<Numeric> {
        if !self.is_finite() {
            if self.kind == Kind::NegInf {
                return Err(log_error("cannot take logarithm of a negative number"));
            }
            return Ok(self.clone());
        }
        let arg = Var::from_num(self);
        let ln_dweight = estimate_ln_dweight(&arg);
        let rscale = clamp_rscale(NUMERIC_MIN_SIG_DIGITS_I - ln_dweight, arg.dscale);
        Ok(ln_var(&arg, rscale)?.into_numeric())
    }

    /// numeric_log(): logarithm of `num` in base `self`
    pub fn log(&self, num: &Numeric) -> PgResult<Numeric> {
        if !self.is_finite() || !num.is_finite() {
            if self.is_nan() || num.is_nan() {
                return Ok(Numeric::nan());
            }
            let s1 = if self.is_negative() { -1 } else if self.is_zero() { 0 } else { 1 };
            let s2 = if num.is_negative() { -1 } else if num.is_zero() { 0 } else { 1 };
            if s1 < 0 || s2 < 0 {
                return Err(log_error("cannot take logarithm of a negative number"));
            }
            if s1 == 0 || s2 == 0 {
                return Err(log_error("cannot take logarithm of zero"));
            }
            if self.kind == Kind::PosInf {
                return Ok(if num.kind == Kind::PosInf { Numeric::nan() } else { Numeric::zero() });
            }
            return Ok(Numeric::inf(false));
        }
        Ok(log_var(&Var::from_num(self), &Var::from_num(num))?.into_numeric())
    }
}

/// log_var(): logarithm of num in the given base; chooses the result scale
fn log_var(base: &Var, num: &Var) -> PgResult<Var> {
    // estimated dweights of ln(base), ln(num) and the final result
    let ln_base_dweight = estimate_ln_dweight(base);
    let ln_num_dweight = estimate_ln_dweight(num);
    let result_dweight = ln_num_dweight - ln_base_dweight;
    // select the result scale, so it has at least NUMERIC_MIN_SIG_DIGITS
    // significant digits and is not less than either input's display scale
    let rscale = clamp_rscale(NUMERIC_MIN_SIG_DIGITS_I - result_dweight, base.dscale.max(num.dscale));
    // set the scales for ln(base) and ln(num) so that they each have more
    // significant digits than the final result
    let ln_base_rscale = (rscale + result_dweight - ln_base_dweight + 8).max(NUMERIC_MIN_DISPLAY_SCALE);
    let ln_num_rscale = (rscale + result_dweight - ln_num_dweight + 8).max(NUMERIC_MIN_DISPLAY_SCALE);
    // form natural logarithms
    let ln_base = ln_var(base, ln_base_rscale)?;
    let ln_num = ln_var(num, ln_num_rscale)?;
    // divide and round to the required scale
    div_var(&ln_num, &ln_base, rscale, true)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(a: &str, b: &str) -> String {
        Numeric::parse(a).unwrap().power(&Numeric::parse(b).unwrap()).map(|n| n.to_string()).unwrap_or_else(|e| e.message)
    }

    #[test]
    fn matches_postgres() {
        // values from PostgreSQL 19.0
        assert_eq!(p("2", "0.5"), "1.4142135623730950");
        assert_eq!(p("4", "-1"), "0.2500000000000000");
        assert_eq!(p("2", "10"), "1024.0000000000000");
        assert_eq!(p("1.5", "3"), "3.3750000000000000");
        assert_eq!(p("2", "2.5"), "5.6568542494923802");
        assert_eq!(p("0.5", "100"), "0.0000000000000000000000000000007888609052210118");
        assert_eq!(p("1.000001", "1000000"), "2.7182804693193769");
        assert_eq!(p("12.34", "5.6"), "1292304.6121742964");
        assert_eq!(p("10", "-20"), "0.000000000000000000010000000000000000");
        assert_eq!(p("0.9", "0.1"), "0.9895192582062144");
        assert_eq!(p("-8", "0.3333333333333333"), "a negative number raised to a non-integer power yields a complex result");
        assert_eq!(p("0", "-1"), "zero raised to a negative power is undefined");
        let n = |x: &str| Numeric::parse(x).unwrap();
        assert_eq!(n("2").sqrt().unwrap().to_string(), "1.414213562373095");
        assert_eq!(n("1").exp().unwrap().to_string(), "2.7182818284590452");
        assert_eq!(n("10").ln().unwrap().to_string(), "2.3025850929940457");
        assert_eq!(n("10").log(&n("1000")).unwrap().to_string(), "3.0000000000000000");
        assert_eq!(n("2").log(&n("10")).unwrap().to_string(), "3.3219280948873623");
    }
}

/// numeric_stddev_internal(): variance or standard deviation from the
/// count, sum and sum of squares accumulated by numeric_accum (or the
/// int2/int4/int8 accumulators, whose sums are integers)
pub fn stddev_internal(n: i64, sum_x: &Numeric, sum_x2: &Numeric, variance: bool, sample: bool) -> PgResult<Option<Numeric>> {
    if n == 0 || (sample && n <= 1) {
        return Ok(None);
    }
    let vn = Var::int(n);
    let vsum_x = Var::from_num(sum_x);
    let vsum_x2 = Var::from_num(sum_x2);
    let vnminus1 = sub_var(&vn, &Var::int(1));
    // compute rscale for mul_var calls
    let rscale = vsum_x.dscale * 2;
    let sq = mul_var(&vsum_x, &vsum_x, rscale); // sumX * sumX
    let nx2 = mul_var(&vn, &vsum_x2, rscale); // N * sumX2
    let num = sub_var(&nx2, &sq); // N * sumX2 - sumX * sumX
    if num.cmp(&Var::int(0)) != Ordering::Greater {
        // watch out for roundoff error producing a negative numerator
        return Ok(Some(Numeric::zero()));
    }
    let den = if sample { mul_var(&vn, &vnminus1, 0) } else { mul_var(&vn, &vn, 0) };
    let num_n = num.clone().into_numeric();
    let den_n = den.clone().into_numeric();
    let rscale = num_n.select_div_scale(&den_n) as i32;
    let var = div_var(&num, &den, rscale, true)?; // variance
    let r = if variance { var } else { sqrt_var(&var, rscale)? }; // stddev
    Ok(Some(r.into_numeric().check_format()?))
}
