//! Port of numeric_in() (with set_var_from_str() and
//! set_var_from_non_decimal_integer_str()), make_result()'s format check,
//! apply_typmod()'s error report, and the numeric functions scale(),
//! min_scale(), trim_scale(), div(), gcd(), lcm(), width_bucket() and
//! numeric_inc() from src/backend/utils/adt/numeric.c (PostgreSQL 19.0).
//!
//! Portions Copyright (c) 1996-2026, PostgreSQL Global Development Group
//! Portions Copyright (c) 1994, Regents of the University of California

use super::*;

const DEC_DIGITS: i64 = 4;
const NUMERIC_WEIGHT_MAX: i64 = i16::MAX as i64;
const NUMERIC_WEIGHT_MIN: i64 = i16::MIN as i64;
/// NUMERIC_DSCALE_MASK: the largest storable display scale
const NUMERIC_DSCALE_MAX: u32 = 0x3FFF;

fn is_space(c: u8) -> bool {
    matches!(c, b' ' | b'\t' | b'\n' | b'\r' | 0x0b | 0x0c)
}

pub(super) fn overflows() -> PgError {
    PgError::new(code::NUMERIC_VALUE_OUT_OF_RANGE, "value overflows numeric format")
}

impl Numeric {
    /// make_result()'s check that the value fits the numeric format: an
    /// NBASE weight that fits int16 and a display scale of at most 16383.
    pub fn check_format(self) -> PgResult<Numeric> {
        if !self.is_finite() || self.mag.is_zero() {
            return Ok(self);
        }
        let (w, _) = self.nbase_weight_first();
        if w > NUMERIC_WEIGHT_MAX || w < NUMERIC_WEIGHT_MIN || self.scale > NUMERIC_DSCALE_MAX {
            return Err(overflows());
        }
        Ok(self)
    }

    /// numeric_in()
    pub fn parse(s: &str) -> PgResult<Numeric> {
        let invalid = || PgError::new(code::INVALID_TEXT_REPRESENTATION, format!("invalid input syntax for type numeric: \"{s}\""));
        let b = s.as_bytes();
        let at = |i: usize| b.get(i).copied().unwrap_or(0);
        // skip leading spaces
        let mut cp = 0;
        while cp < b.len() && is_space(b[cp]) {
            cp += 1;
        }
        // process the number's sign; this duplicates logic in
        // set_var_from_str(), but it's worth doing here, since it simplifies
        // the handling of infinities and non-decimal integers
        let numstart = cp;
        let mut neg = false;
        if at(cp) == b'+' {
            cp += 1;
        } else if at(cp) == b'-' {
            neg = true;
            cp += 1;
        }
        let rest_is_space = |from: usize| b[from.min(b.len())..].iter().all(|c| is_space(*c));
        let ci = |from: usize, w: &str| b.len() >= from + w.len() && b[from..from + w.len()].eq_ignore_ascii_case(w.as_bytes());
        // check for NaN and infinities
        if !at(cp).is_ascii_digit() && at(cp) != b'.' {
            // the number must be NaN or infinity; anything else can only be a
            // syntax error. Note that NaN mustn't have a sign.
            let (res, end) = if ci(numstart, "NaN") {
                (Numeric::nan(), numstart + 3)
            } else if ci(cp, "Infinity") {
                (Numeric::inf(neg), cp + 8)
            } else if ci(cp, "inf") {
                (Numeric::inf(neg), cp + 3)
            } else {
                return Err(invalid());
            };
            // should be nothing left but spaces
            if !rest_is_space(end) {
                return Err(invalid());
            }
            return Ok(res);
        }
        // determine the number's base by looking for a non-decimal prefix
        let base = if at(cp) == b'0' {
            match at(cp + 1) {
                b'x' | b'X' => 16,
                b'o' | b'O' => 8,
                b'b' | b'B' => 2,
                _ => 10,
            }
        } else {
            10
        };
        let (value, end) = if base == 10 { set_var_from_str(b, cp, neg, &invalid)? } else { non_decimal(b, cp + 2, neg, base, &invalid)? };
        // should be nothing left but spaces
        if !rest_is_space(end) {
            return Err(invalid());
        }
        value.check_format()
    }
}

/// set_var_from_str(): a decimal number starting at `cp` (after the sign).
/// Returns the value and the end position.
fn set_var_from_str(b: &[u8], mut cp: usize, neg: bool, invalid: &dyn Fn() -> PgError) -> PgResult<(Numeric, usize)> {
    let at = |i: usize| b.get(i).copied().unwrap_or(0);
    let mut have_dp = false;
    let mut dweight: i64 = -1;
    let mut dscale: i64 = 0;
    let mut digits = String::new();
    if at(cp) == b'.' {
        have_dp = true;
        cp += 1;
    }
    if !at(cp).is_ascii_digit() {
        return Err(invalid());
    }
    while cp < b.len() {
        let c = b[cp];
        if c.is_ascii_digit() {
            digits.push(c as char);
            cp += 1;
            if !have_dp {
                dweight += 1;
            } else {
                dscale += 1;
            }
        } else if c == b'.' {
            if have_dp {
                return Err(invalid());
            }
            have_dp = true;
            cp += 1;
            // decimal point must not be followed by underscore
            if at(cp) == b'_' {
                return Err(invalid());
            }
        } else if c == b'_' {
            // underscore must be followed by more digits
            cp += 1;
            if !at(cp).is_ascii_digit() {
                return Err(invalid());
            }
        } else {
            break;
        }
    }
    // process the exponent
    if matches!(at(cp), b'e' | b'E') {
        let mut exponent: i64 = 0;
        let mut eneg = false;
        cp += 1;
        if at(cp) == b'+' {
            cp += 1;
        } else if at(cp) == b'-' {
            eneg = true;
            cp += 1;
        }
        if !at(cp).is_ascii_digit() {
            return Err(invalid());
        }
        while cp < b.len() {
            let c = b[cp];
            if c.is_ascii_digit() {
                exponent = exponent * 10 + (c - b'0') as i64;
                cp += 1;
                if exponent > i32::MAX as i64 / 2 {
                    return Err(overflows());
                }
            } else if c == b'_' {
                cp += 1;
                if !at(cp).is_ascii_digit() {
                    return Err(invalid());
                }
            } else {
                break;
            }
        }
        if eneg {
            exponent = -exponent;
        }
        dweight += exponent;
        dscale -= exponent;
        if dscale < 0 {
            dscale = 0;
        }
    }
    // the value is digits * 10^(dweight + 1 - ndigits); with display scale
    // dscale. Values whose NBASE weight cannot be stored overflow, as in
    // make_result().
    let ndigits = digits.len() as i64;
    let trimmed = digits.trim_start_matches('0');
    if !trimmed.is_empty() {
        // NBASE weight of the leading nonzero digit
        let lead = dweight - (ndigits - trimmed.len() as i64);
        let weight = lead.div_euclid(DEC_DIGITS);
        if weight > NUMERIC_WEIGHT_MAX {
            return Err(overflows());
        }
        if weight < NUMERIC_WEIGHT_MIN {
            // the value is too small for the format's weight; dscale (which
            // must then exceed 16383) reports the overflow below
        }
    }
    if dscale > NUMERIC_DSCALE_MAX as i64 {
        return Err(overflows());
    }
    // exponent of the last digit
    let last = dweight + 1 - ndigits;
    let mag = BigUint::from_decimal(if trimmed.is_empty() { "0" } else { trimmed });
    // value = mag * 10^last, expressed at scale dscale (rounding away any
    // digits beyond dscale cannot happen: dscale >= -last whenever there
    // are fractional digits)
    let n = if last >= 0 {
        Numeric::finite(neg, mag.mul_pow10((last + dscale) as u32), dscale as u32)
    } else {
        let frac = -last;
        if dscale >= frac {
            Numeric::finite(neg, mag.mul_pow10((dscale - frac) as u32), dscale as u32)
        } else {
            Numeric::finite(neg, mag, frac as u32).round(dscale as i32)
        }
    };
    Ok((n, cp))
}

/// set_var_from_non_decimal_integer_str(): hex, octal or binary digits
/// (with underscores) starting at `cp`, after the prefix
fn non_decimal(b: &[u8], mut cp: usize, neg: bool, base: u32, invalid: &dyn Fn() -> PgError) -> PgResult<(Numeric, usize)> {
    let at = |i: usize| b.get(i).copied().unwrap_or(0);
    let is_digit = |c: u8| (c as char).is_digit(base);
    let firstdigit = cp;
    let mut v = BigUint::zero();
    while cp < b.len() {
        let c = b[cp];
        if is_digit(c) {
            v = v.mul_small(base).add_small((c as char).to_digit(base).unwrap());
            cp += 1;
        } else if c == b'_' {
            // underscore must be followed by more digits
            cp += 1;
            if !is_digit(at(cp)) {
                return Err(invalid());
            }
        } else {
            break;
        }
    }
    if cp == firstdigit {
        return Err(invalid());
    }
    let n = Numeric::finite(neg, v, 0);
    let n = n.check_format().map_err(|_| overflows())?;
    Ok((n, cp))
}

impl Numeric {
    /// numeric_scale(): the display scale, NULL for NaN and infinities
    pub fn display_scale(&self) -> Option<i32> {
        self.is_finite().then_some(self.scale as i32)
    }

    /// get_min_scale(): the smallest scale that represents the value exactly
    pub fn min_scale(&self) -> Option<i32> {
        if !self.is_finite() {
            return None;
        }
        if self.mag.is_zero() {
            return Some(0);
        }
        let d = self.mag.to_decimal();
        let trailing = d.len() - d.trim_end_matches('0').len();
        Some((self.scale as i64 - trailing as i64).max(0) as i32)
    }

    /// numeric_trim_scale()
    pub fn trim_scale(&self) -> Numeric {
        match self.min_scale() {
            Some(s) => self.round(s),
            None => self.clone(),
        }
    }

    /// numeric_div_trunc(): the integer quotient
    pub fn div_trunc(&self, o: &Numeric) -> PgResult<Numeric> {
        if !self.is_finite() || !o.is_finite() {
            if self.is_nan() || o.is_nan() {
                return Ok(Numeric::nan());
            }
            if !self.is_finite() {
                // [-]Inf / [-]Inf is NaN; [-]Inf / finite is a signed infinity
                if !o.is_finite() {
                    return Ok(Numeric::nan());
                }
                if o.is_zero() {
                    return Err(PgError::new(code::DIVISION_BY_ZERO, "division by zero"));
                }
                return Ok(Numeric::inf(self.is_negative() != o.is_negative()));
            }
            // finite / [-]Inf is zero
            return Ok(Numeric::zero());
        }
        if o.is_zero() {
            return Err(PgError::new(code::DIVISION_BY_ZERO, "division by zero"));
        }
        self.div_rscale(o, 0, false).check_format()
    }

    /// gcd_var(): the gcd of the absolute values, at the larger display scale
    fn gcd_var(&self, o: &Numeric) -> PgResult<Numeric> {
        let res_dscale = self.scale.max(o.scale);
        let (mut a, mut b) = if self.abs().cmp(&o.abs()) == Ordering::Less { (o.abs(), self.abs()) } else { (self.abs(), o.abs()) };
        if a.cmp(&b) == Ordering::Equal || b.is_zero() {
            return Ok(a.with_scale(res_dscale));
        }
        loop {
            let m = a.rem(&b)?;
            if m.is_zero() {
                break;
            }
            a = b;
            b = m;
        }
        Ok(b.with_scale(res_dscale))
    }

    /// numeric_gcd()
    pub fn gcd(&self, o: &Numeric) -> PgResult<Numeric> {
        if !self.is_finite() || !o.is_finite() {
            return Ok(Numeric::nan());
        }
        self.gcd_var(o)?.check_format()
    }

    /// numeric_lcm(): abs(x / gcd(x, y) * y)
    pub fn lcm(&self, o: &Numeric) -> PgResult<Numeric> {
        if !self.is_finite() || !o.is_finite() {
            return Ok(Numeric::nan());
        }
        let dscale = self.scale.max(o.scale);
        if self.is_zero() || o.is_zero() {
            return Ok(Numeric::zero().with_scale(dscale));
        }
        let gcd = self.gcd_var(o)?;
        let q = self.div_rscale(&gcd, 0, false);
        let r = Numeric::finite(false, q.mag.mul(&o.mag), q.scale + o.scale).round(o.scale as i32);
        r.with_scale(dscale).check_format()
    }

    /// numeric_inc()
    pub fn inc(&self) -> PgResult<Numeric> {
        if !self.is_finite() {
            return Ok(self.clone());
        }
        self.add(&Numeric::from_i64(1))?.check_format()
    }

    /// width_bucket_numeric()
    pub fn width_bucket(&self, bound1: &Numeric, bound2: &Numeric, count: i64) -> PgResult<i32> {
        let wb = |m: &str| PgError::new("2201G", m);
        if count <= 0 {
            return Err(wb("count must be greater than zero"));
        }
        if !bound1.is_finite() || !bound2.is_finite() {
            if bound1.is_nan() || bound2.is_nan() {
                return Err(wb("lower and upper bounds cannot be NaN"));
            }
            return Err(wb("lower and upper bounds must be finite"));
        }
        let count_var = Numeric::from_i64(count);
        // compute_bucket(): (operand - bound1) * count / (bound2 - bound1) + 1,
        // with the quotient truncated
        let compute = |op: &Numeric, b1: &Numeric, b2: &Numeric| -> PgResult<Numeric> {
            let num = op.sub(b1)?;
            let den = b2.sub(b1)?;
            let num = exact_mul(&num, &count_var);
            num.div_rscale(&den, 0, false).add(&Numeric::from_i64(1))
        };
        let result = match bound1.cmp(bound2) {
            Ordering::Equal => return Err(wb("lower bound cannot equal upper bound")),
            Ordering::Less => {
                if self.cmp(bound1) == Ordering::Less {
                    Numeric::zero()
                } else if self.cmp(bound2) != Ordering::Less {
                    count_var.add(&Numeric::from_i64(1))?
                } else {
                    compute(self, bound1, bound2)?
                }
            }
            Ordering::Greater => {
                if self.cmp(bound1) == Ordering::Greater {
                    Numeric::zero()
                } else if self.cmp(bound2) != Ordering::Greater {
                    count_var.add(&Numeric::from_i64(1))?
                } else {
                    compute(self, bound1, bound2)?
                }
            }
        };
        result.to_i64().and_then(|v| i32::try_from(v).ok()).ok_or_else(|| PgError::new(code::NUMERIC_VALUE_OUT_OF_RANGE, "integer out of range"))
    }
}

/// numeric.c functions dispatched through fmgr
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum NumOp {
    Scale,
    MinScale,
    TrimScale,
    DivTrunc,
    Gcd,
    Lcm,
    Inc,
    WidthBucket,
}

/// Run a NumOp; NULL inputs give NULL (all are strict)
pub fn call(op: NumOp, a: &[crate::types::Datum]) -> PgResult<crate::types::Datum> {
    use crate::types::Datum;
    if a.iter().any(|d| d.is_null()) {
        return Ok(Datum::Null);
    }
    let n = |i: usize| a[i].as_numeric().unwrap();
    let x = n(0);
    Ok(match op {
        NumOp::Scale => x.display_scale().map(Datum::Int4).unwrap_or(Datum::Null),
        NumOp::MinScale => x.min_scale().map(Datum::Int4).unwrap_or(Datum::Null),
        NumOp::TrimScale => Datum::Numeric(x.trim_scale()),
        NumOp::DivTrunc => Datum::Numeric(x.div_trunc(&n(1))?),
        NumOp::Gcd => Datum::Numeric(x.gcd(&n(1))?),
        NumOp::Lcm => Datum::Numeric(x.lcm(&n(1))?),
        NumOp::Inc => Datum::Numeric(x.inc()?),
        NumOp::WidthBucket => Datum::Int4(x.width_bucket(&n(1), &n(2), a[3].as_i64().unwrap())?),
    })
}

fn exact_mul(a: &Numeric, b: &Numeric) -> Numeric {
    Numeric::finite(a.neg != b.neg, a.mag.mul(&b.mag), a.scale + b.scale)
}
