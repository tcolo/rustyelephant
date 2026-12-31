//! Arbitrary-precision NUMERIC, following src/backend/utils/adt/numeric.c:
//! display-scale (dscale) rules for + - * /, select_div_scale(), round half
//! away from zero, NaN / ±Infinity, and typmod (precision, scale) coercion.
//!
//! Representation: sign + unscaled magnitude (base 1e9 limbs) + dscale.
//! value = (-1)^neg * mag / 10^scale
//!
//! Portions Copyright (c) 1996-2026, PostgreSQL Global Development Group
//! Portions Copyright (c) 1994, Regents of the University of California

use crate::error::{PgError, PgResult, code};
use std::cmp::Ordering;
use std::fmt;

mod input;
pub use input::NumOp;
pub use input::call as call_num;
mod power;
pub use power::stddev_internal;

const BASE: u64 = 1_000_000_000;

/// Unsigned big integer, little-endian base 1e9 limbs, no trailing zero limbs.
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct BigUint(Vec<u32>);

impl BigUint {
    pub fn zero() -> Self {
        BigUint(vec![])
    }
    pub fn from_u128(mut v: u128) -> Self {
        let mut l = vec![];
        while v > 0 {
            l.push((v % BASE as u128) as u32);
            v /= BASE as u128;
        }
        BigUint(l)
    }
    pub fn is_zero(&self) -> bool {
        self.0.is_empty()
    }
    fn trim(mut self) -> Self {
        while self.0.last() == Some(&0) {
            self.0.pop();
        }
        self
    }
    pub fn to_u128(&self) -> Option<u128> {
        let mut v: u128 = 0;
        for &l in self.0.iter().rev() {
            v = v.checked_mul(BASE as u128)?.checked_add(l as u128)?;
        }
        Some(v)
    }
    fn cmp_mag(&self, o: &Self) -> Ordering {
        if self.0.len() != o.0.len() {
            return self.0.len().cmp(&o.0.len());
        }
        for (a, b) in self.0.iter().rev().zip(o.0.iter().rev()) {
            if a != b {
                return a.cmp(b);
            }
        }
        Ordering::Equal
    }
    fn add(&self, o: &Self) -> Self {
        let mut r = Vec::with_capacity(self.0.len().max(o.0.len()) + 1);
        let mut carry = 0u64;
        for i in 0..self.0.len().max(o.0.len()) {
            let s = *self.0.get(i).unwrap_or(&0) as u64 + *o.0.get(i).unwrap_or(&0) as u64 + carry;
            r.push((s % BASE) as u32);
            carry = s / BASE;
        }
        if carry > 0 {
            r.push(carry as u32);
        }
        BigUint(r).trim()
    }
    /// self - o, requires self >= o
    fn sub(&self, o: &Self) -> Self {
        let mut r = Vec::with_capacity(self.0.len());
        let mut borrow = 0i64;
        for i in 0..self.0.len() {
            let mut d = self.0[i] as i64 - *o.0.get(i).unwrap_or(&0) as i64 - borrow;
            if d < 0 {
                d += BASE as i64;
                borrow = 1;
            } else {
                borrow = 0;
            }
            r.push(d as u32);
        }
        BigUint(r).trim()
    }
    fn mul(&self, o: &Self) -> Self {
        if self.is_zero() || o.is_zero() {
            return BigUint::zero();
        }
        let mut r = vec![0u64; self.0.len() + o.0.len() + 1];
        for (i, &a) in self.0.iter().enumerate() {
            let mut carry = 0u64;
            for (j, &b) in o.0.iter().enumerate() {
                let t = r[i + j] + a as u64 * b as u64 + carry;
                r[i + j] = t % BASE;
                carry = t / BASE;
            }
            let mut k = i + o.0.len();
            while carry > 0 {
                let t = r[k] + carry;
                r[k] = t % BASE;
                carry = t / BASE;
                k += 1;
            }
        }
        BigUint(r.into_iter().map(|x| x as u32).collect()).trim()
    }
    fn mul_small(&self, m: u32) -> Self {
        let mut r = Vec::with_capacity(self.0.len() + 1);
        let mut carry = 0u64;
        for &a in &self.0 {
            let t = a as u64 * m as u64 + carry;
            r.push((t % BASE) as u32);
            carry = t / BASE;
        }
        if carry > 0 {
            r.push(carry as u32);
        }
        BigUint(r).trim()
    }
    fn add_small(&self, m: u32) -> Self {
        self.add(&BigUint::from_u128(m as u128))
    }
    fn divmod_small(&self, d: u32) -> (Self, u32) {
        let mut r = vec![0u32; self.0.len()];
        let mut rem = 0u64;
        for i in (0..self.0.len()).rev() {
            let cur = rem * BASE + self.0[i] as u64;
            r[i] = (cur / d as u64) as u32;
            rem = cur % d as u64;
        }
        (BigUint(r).trim(), rem as u32)
    }
    /// Long division: Knuth's algorithm D (TAOCP volume 2, 4.3.1) in base 1e9.
    fn divmod(&self, d: &Self) -> (Self, Self) {
        assert!(!d.is_zero());
        if self.cmp_mag(d) == Ordering::Less {
            return (BigUint::zero(), self.clone());
        }
        if d.0.len() == 1 {
            let (q, r) = self.divmod_small(d.0[0]);
            return (q, BigUint::from_u128(r as u128));
        }
        // scale both so that the divisor's first limb is at least BASE/2;
        // the quotient is unchanged and the remainder scales along
        let scale = (BASE / (*d.0.last().unwrap() as u64 + 1)) as u32;
        let v = d.mul_small(scale).0;
        let mut u = self.mul_small(scale).0;
        let n = v.len();
        u.resize(self.0.len() + 1, 0);
        let (v1, v2) = (v[n - 1] as u64, v[n - 2] as u64);
        let m = u.len() - n;
        let mut q = vec![0u32; m];
        for j in (0..m).rev() {
            // estimate the digit from the leading limbs: at most 2 too large
            let top = u[j + n] as u64 * BASE + u[j + n - 1] as u64;
            let (mut qh, mut rh) = (top / v1, top % v1);
            while qh >= BASE || qh * v2 > rh * BASE + u[j + n - 2] as u64 {
                qh -= 1;
                rh += v1;
                if rh >= BASE {
                    break;
                }
            }
            if qh == 0 {
                continue;
            }
            let (mut carry, mut borrow) = (0u64, 0i64);
            for i in 0..n {
                let p = qh * v[i] as u64 + carry;
                carry = p / BASE;
                let t = u[i + j] as i64 - (p % BASE) as i64 - borrow;
                borrow = (t < 0) as i64;
                u[i + j] = (t + borrow * BASE as i64) as u32;
            }
            let t = u[j + n] as i64 - carry as i64 - borrow;
            if t < 0 {
                // still one too large: add the divisor back
                qh -= 1;
                let mut c = 0u64;
                for i in 0..n {
                    let s = u[i + j] as u64 + v[i] as u64 + c;
                    u[i + j] = (s % BASE) as u32;
                    c = s / BASE;
                }
                u[j + n] = (t + c as i64) as u32;
            } else {
                u[j + n] = t as u32;
            }
            q[j] = qh as u32;
        }
        (BigUint(q).trim(), BigUint(u).trim().divmod_small(scale).0)
    }
    pub fn pow10(n: u32) -> Self {
        let mut l = vec![0u32; (n / 9) as usize];
        l.push(10u32.pow(n % 9));
        BigUint(l)
    }
    fn mul_pow10(&self, n: u32) -> Self {
        if n == 0 || self.is_zero() {
            return self.clone();
        }
        // whole limbs first
        let limbs = (n / 9) as usize;
        let mut v = self.0.clone();
        if limbs > 0 {
            let mut nv = vec![0u32; limbs];
            nv.extend(v);
            v = nv;
        }
        BigUint(v).mul_small(10u32.pow(n % 9))
    }
    pub fn to_decimal(&self) -> String {
        if self.is_zero() {
            return "0".into();
        }
        let mut s = format!("{}", self.0.last().unwrap());
        for l in self.0.iter().rev().skip(1) {
            s.push_str(&format!("{l:09}"));
        }
        s
    }
    fn from_decimal(s: &str) -> Self {
        // 9 digits a limb, from the end
        BigUint(s.as_bytes().rchunks(9).map(|c| c.iter().fold(0, |v, d| v * 10 + (d - b'0') as u32)).collect()).trim()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Finite,
    NaN,
    PosInf,
    NegInf,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Numeric {
    kind: Kind,
    neg: bool,
    mag: BigUint,
    /// display scale: number of digits after the decimal point
    scale: u32,
}

const NUMERIC_MIN_SIG_DIGITS: i64 = 16;
const NUMERIC_MAX_DISPLAY_SCALE: i64 = 1000;
pub const NUMERIC_MAX_PRECISION: u32 = 1000;

fn overflow() -> PgError {
    PgError::new(code::NUMERIC_VALUE_OUT_OF_RANGE, "value overflows numeric format")
}

impl Numeric {
    pub fn zero() -> Self {
        Numeric { kind: Kind::Finite, neg: false, mag: BigUint::zero(), scale: 0 }
    }
    pub fn nan() -> Self {
        Numeric { kind: Kind::NaN, neg: false, mag: BigUint::zero(), scale: 0 }
    }
    pub fn inf(neg: bool) -> Self {
        Numeric { kind: if neg { Kind::NegInf } else { Kind::PosInf }, neg, mag: BigUint::zero(), scale: 0 }
    }
    fn finite(neg: bool, mag: BigUint, scale: u32) -> Self {
        let neg = neg && !mag.is_zero();
        Numeric { kind: Kind::Finite, neg, mag, scale }
    }
    pub fn is_nan(&self) -> bool {
        self.kind == Kind::NaN
    }
    pub fn is_finite(&self) -> bool {
        self.kind == Kind::Finite
    }
    pub fn is_zero(&self) -> bool {
        self.kind == Kind::Finite && self.mag.is_zero()
    }
    pub fn scale(&self) -> u32 {
        self.scale
    }
    pub fn is_negative(&self) -> bool {
        self.neg || self.kind == Kind::NegInf
    }

    pub fn from_i64(v: i64) -> Self {
        Numeric::finite(v < 0, BigUint::from_u128(v.unsigned_abs() as u128), 0)
    }

    pub fn from_i128(v: i128) -> Self {
        Numeric::finite(v < 0, BigUint::from_u128(v.unsigned_abs()), 0)
    }

    /// float8_numeric(): via "%.15g" text, then numeric_in.
    pub fn from_f64(v: f64) -> PgResult<Self> {
        if v.is_nan() {
            return Ok(Numeric::nan());
        }
        if v.is_infinite() {
            return Ok(Numeric::inf(v < 0.0));
        }
        let s = format!("{:.14e}", v);
        let (m, e) = s.split_once('e').unwrap();
        let exp: i64 = e.parse().unwrap();
        let m = if m.contains('.') { m.trim_end_matches('0').trim_end_matches('.') } else { m };
        Numeric::parse(&format!("{m}e{exp}"))
    }

    /// numeric_in()
    pub fn to_f64(&self) -> f64 {
        match self.kind {
            Kind::NaN => f64::NAN,
            Kind::PosInf => f64::INFINITY,
            Kind::NegInf => f64::NEG_INFINITY,
            Kind::Finite => {
                // both exact: the quotient is the nearest number
                if let (true, Some(m)) = (self.scale <= 22 && self.mag.0.len() <= 2, self.mag.to_u128().filter(|m| *m <= 1 << 53)) {
                    let v = m as f64 / 10f64.powi(self.scale as i32);
                    return if self.neg { -v } else { v };
                }
                self.to_string().parse().unwrap_or(f64::NAN)
            }
        }
    }

    /// The length of its text
    pub fn text_len(&self) -> usize {
        match self.kind {
            Kind::NaN => 3,
            Kind::PosInf => 8,
            Kind::NegInf => 9,
            Kind::Finite => {
                let digits = self.mag.0.last().map_or(0, |l| 9 * (self.mag.0.len() - 1) + l.ilog10() as usize + 1);
                let scale = self.scale as usize;
                usize::from(self.neg) + digits.max(scale + 1) + usize::from(scale > 0)
            }
        }
    }

    /// numeric -> int8 with rounding half away from zero.
    pub fn to_i64(&self) -> Option<i64> {
        if !self.is_finite() {
            return None;
        }
        let r = self.round(0);
        let v = r.mag.to_u128()?;
        if r.neg {
            if v <= i64::MAX as u128 + 1 { Some((v as i128).wrapping_neg() as i64) } else { None }
        } else {
            i64::try_from(v).ok()
        }
    }

    fn rescale_mag(&self, scale: u32) -> BigUint {
        if scale >= self.scale { self.mag.mul_pow10(scale - self.scale) } else { unreachable!() }
    }

    fn special_cmp_key(&self) -> i32 {
        match self.kind {
            Kind::NegInf => -1,
            Kind::Finite => 0,
            Kind::PosInf => 1,
            Kind::NaN => 2,
        }
    }

    /// cmp_numerics(): NaN sorts above everything and equals itself.
    pub fn cmp(&self, o: &Numeric) -> Ordering {
        let (a, b) = (self.special_cmp_key(), o.special_cmp_key());
        if a != 0 || b != 0 {
            return a.cmp(&b);
        }
        match (self.neg, o.neg) {
            (false, true) => return Ordering::Greater,
            (true, false) => return Ordering::Less,
            _ => {}
        }
        let s = self.scale.max(o.scale);
        let c = self.rescale_mag(s).cmp_mag(&o.rescale_mag(s));
        if self.neg { c.reverse() } else { c }
    }

    /// Bytes that are in the order of the values, and the same for equal ones
    /// (numeric_abbrev_convert(), but of the whole value)
    pub fn sort_key(&self, out: &mut Vec<u8>) {
        match self.special_cmp_key() {
            0 => {}
            k if k < 0 => return out.push(0),
            k => return out.push(4 + k as u8),
        }
        if self.mag.0.iter().all(|d| *d == 0) {
            return out.push(2);
        }
        out.push(if self.neg { 1 } else { 3 });
        let start = out.len();
        // the digits, in groups that begin at the decimal point
        let scale = self.scale.next_multiple_of(9);
        let mag = self.rescale_mag(scale);
        let used = mag.0.len() - mag.0.iter().rev().take_while(|d| **d == 0).count();
        out.extend_from_slice(&((used as i64 - i64::from(scale / 9)) as u32 ^ 1 << 31).to_be_bytes());
        let zeros = mag.0.iter().take_while(|d| **d == 0).count();
        for d in mag.0[zeros..used].iter().rev() {
            out.extend_from_slice(&(d + 1).to_be_bytes());
        }
        out.extend_from_slice(&[0; 4]);
        if self.neg {
            out[start..].iter_mut().for_each(|b| *b = !*b);
        }
    }

    fn signed_add(&self, o: &Numeric, negate_o: bool) -> Numeric {
        let s = self.scale.max(o.scale);
        let (a, b) = (self.rescale_mag(s), o.rescale_mag(s));
        let (an, bn) = (self.neg, o.neg != negate_o);
        if an == bn {
            return Numeric::finite(an, a.add(&b), s);
        }
        match a.cmp_mag(&b) {
            Ordering::Less => Numeric::finite(bn, b.sub(&a), s),
            _ => Numeric::finite(an, a.sub(&b), s),
        }
    }

    pub fn add(&self, o: &Numeric) -> PgResult<Numeric> {
        if let Some(r) = special_addsub(self, o, false) {
            return Ok(r);
        }
        Ok(self.signed_add(o, false))
    }

    pub fn sub(&self, o: &Numeric) -> PgResult<Numeric> {
        if let Some(r) = special_addsub(self, o, true) {
            return Ok(r);
        }
        Ok(self.signed_add(o, true))
    }

    pub fn mul(&self, o: &Numeric) -> PgResult<Numeric> {
        if self.is_nan() || o.is_nan() {
            return Ok(Numeric::nan());
        }
        if !self.is_finite() || !o.is_finite() {
            if self.is_zero() || o.is_zero() {
                return Ok(Numeric::nan());
            }
            return Ok(Numeric::inf(self.is_negative() != o.is_negative()));
        }
        let scale = self.scale + o.scale;
        // numeric_mul: an exact product, rounded only if it has more digits
        // after the decimal point than a numeric can store
        let r = Numeric::finite(self.neg != o.neg, self.mag.mul(&o.mag), scale);
        if scale > 0x3FFF { Ok(r.round(0x3FFF)) } else { Ok(r) }
    }

    /// The (weight, first digit) of the value in NBASE=10000 representation.
    fn nbase_weight_first(&self) -> (i64, u32) {
        if self.mag.is_zero() {
            return (0, 0);
        }
        let d = self.mag.to_decimal();
        let l = d.len() as i64;
        let e = l - 1 - self.scale as i64; // exponent of the leading digit
        let w = e.div_euclid(4);
        let mut first = 0u32;
        for (i, c) in d.bytes().enumerate() {
            let exp = e - i as i64;
            if exp < 4 * w {
                break;
            }
            first += (c - b'0') as u32 * 10u32.pow((exp - 4 * w) as u32);
        }
        (w, first)
    }

    /// select_div_scale()
    fn select_div_scale(&self, o: &Numeric) -> u32 {
        let (w1, f1) = self.nbase_weight_first();
        let (w2, f2) = o.nbase_weight_first();
        let mut qweight = w1 - w2;
        if f1 <= f2 {
            qweight -= 1;
        }
        let mut rscale = NUMERIC_MIN_SIG_DIGITS - qweight * 4;
        rscale = rscale.max(self.scale as i64).max(o.scale as i64).max(0);
        rscale.min(NUMERIC_MAX_DISPLAY_SCALE) as u32
    }

    pub fn div(&self, o: &Numeric) -> PgResult<Numeric> {
        if self.is_nan() || o.is_nan() {
            return Ok(Numeric::nan());
        }
        if o.is_zero() {
            return Err(PgError::new(code::DIVISION_BY_ZERO, "division by zero"));
        }
        if !self.is_finite() {
            if !o.is_finite() {
                return Ok(Numeric::nan());
            }
            return Ok(Numeric::inf(self.is_negative() != o.is_negative()));
        }
        if !o.is_finite() {
            return Ok(Numeric::zero());
        }
        let rscale = self.select_div_scale(o);
        Ok(self.div_rscale(o, rscale, true))
    }

    /// Quotient rounded (or truncated) to `rscale` fractional digits.
    fn div_rscale(&self, o: &Numeric, rscale: u32, round: bool) -> Numeric {
        // a/b = (ma/10^sa) / (mb/10^sb); want q with rscale+1 digits:
        // q' = ma * 10^(rscale+1+sb) / (mb * 10^sa)
        let num = self.mag.mul_pow10(rscale + 1 + o.scale);
        let den = o.mag.mul_pow10(self.scale);
        let (q, _) = num.divmod(&den);
        let (q, last) = q.divmod_small(10);
        let q = if round && last >= 5 { q.add_small(1) } else { q };
        Numeric::finite(self.neg != o.neg, q, rscale)
    }

    /// numeric % numeric: result scale is max of input scales
    pub fn rem(&self, o: &Numeric) -> PgResult<Numeric> {
        if self.is_nan() || o.is_nan() {
            return Ok(Numeric::nan());
        }
        if o.is_zero() {
            return Err(PgError::new(code::DIVISION_BY_ZERO, "division by zero"));
        }
        if !self.is_finite() {
            return Ok(Numeric::nan());
        }
        if !o.is_finite() {
            return Ok(self.clone());
        }
        let q = self.div_rscale(o, 0, false);
        let prod = q.mul(o)?;
        let r = self.sub(&prod)?;
        let s = self.scale.max(o.scale);
        Ok(r.with_scale(s))
    }

    fn with_scale(&self, s: u32) -> Numeric {
        if s >= self.scale {
            Numeric::finite(self.neg, self.rescale_mag(s), s)
        } else {
            self.round(s as i32)
        }
    }

    pub fn neg(&self) -> Numeric {
        match self.kind {
            Kind::NaN => self.clone(),
            Kind::PosInf => Numeric::inf(true),
            Kind::NegInf => Numeric::inf(false),
            Kind::Finite => Numeric::finite(!self.neg, self.mag.clone(), self.scale),
        }
    }

    pub fn abs(&self) -> Numeric {
        if self.is_negative() { self.neg() } else { self.clone() }
    }

    /// round(numeric, s): half away from zero; negative s rounds left of the point.
    pub fn round(&self, s: i32) -> Numeric {
        self.round_mode(s, true)
    }

    pub fn trunc(&self, s: i32) -> Numeric {
        self.round_mode(s, false)
    }

    fn round_mode(&self, s: i32, round: bool) -> Numeric {
        if !self.is_finite() {
            return self.clone();
        }
        let target = s.max(0) as u32;
        if s >= 0 && target >= self.scale {
            return self.with_scale_up(target);
        }
        // number of decimal digits to drop from mag
        let drop = self.scale as i64 - s as i64;
        let divisor = BigUint::pow10(drop as u32);
        let (q, r) = self.mag.divmod(&divisor);
        let half = BigUint::pow10(drop as u32 - 1).mul_small(5);
        let q = if round && r.cmp_mag(&half) != Ordering::Less { q.add_small(1) } else { q };
        // q has scale s; bring to target (>= 0)
        let mag = if s < 0 { q.mul_pow10((-s) as u32) } else { q };
        Numeric::finite(self.neg, mag, target)
    }

    fn with_scale_up(&self, s: u32) -> Numeric {
        Numeric::finite(self.neg, self.rescale_mag(s), s)
    }

    pub fn floor(&self) -> Numeric {
        if !self.is_finite() {
            return self.clone();
        }
        let t = self.trunc(0);
        if self.neg && t.cmp(self) != Ordering::Equal { t.sub(&Numeric::from_i64(1)).unwrap() } else { t }
    }

    pub fn ceil(&self) -> Numeric {
        if !self.is_finite() {
            return self.clone();
        }
        let t = self.trunc(0);
        if !self.neg && t.cmp(self) != Ordering::Equal { t.add(&Numeric::from_i64(1)).unwrap() } else { t }
    }

    pub fn sign(&self) -> Numeric {
        match self.kind {
            Kind::NaN => self.clone(),
            _ if self.is_zero() => Numeric::zero(),
            _ => Numeric::from_i64(if self.is_negative() { -1 } else { 1 }),
        }
    }

    /// apply_typmod(): enforce numeric(precision, scale).
    pub fn apply_typmod(&self, precision: u32, scale: i32) -> PgResult<Numeric> {
        if !self.is_finite() {
            if self.is_nan() {
                return Ok(self.clone());
            }
            return Err(PgError::new(code::NUMERIC_VALUE_OUT_OF_RANGE, "numeric field overflow")
                .with_detail(format!("A field with precision {precision}, scale {scale} cannot hold an infinite value.")));
        }
        let r = self.round(scale);
        let r = if scale >= 0 { r.with_scale_up(scale as u32) } else { r };
        // count integer digits
        // (negative for a value with zeros after the decimal point)
        let int_digits = r.mag.to_decimal().len() as i64 - r.scale as i64;
        let maxdigits = precision as i64 - scale as i64;
        if !r.mag.is_zero() && int_digits > maxdigits {
            return Err(PgError::new(code::NUMERIC_VALUE_OUT_OF_RANGE, "numeric field overflow").with_detail(format!(
                "A field with precision {precision}, scale {scale} must round to an absolute value less than {}.",
                // maxdigits ? "10^" : "", maxdigits ? maxdigits : 1
                if maxdigits != 0 { format!("10^{maxdigits}") } else { "1".to_string() }
            )));
        }
        Ok(r)
    }

    /// Digits in NBASE (10000) form for the binary wire format:
    /// (weight, sign, dscale, digits).
    pub fn to_nbase(&self) -> (i16, u16, u16, Vec<i16>) {
        match self.kind {
            Kind::NaN => return (0, 0xC000, 0, vec![]),
            Kind::PosInf => return (0, 0xD000, 0, vec![]),
            Kind::NegInf => return (0, 0xF000, 0, vec![]),
            Kind::Finite => {}
        }
        let sign = if self.neg { 0x4000 } else { 0 };
        if self.mag.is_zero() {
            return (0, sign, self.scale as u16, vec![]);
        }
        // pad fractional digits to a multiple of 4
        let pad = (4 - self.scale % 4) % 4;
        let digits = self.mag.mul_pow10(pad).to_decimal();
        let frac_groups = ((self.scale + pad) / 4) as usize;
        // left-pad integer part to a multiple of 4
        let total_len = digits.len();
        let lead = (4 - total_len % 4) % 4;
        let padded = format!("{}{}", "0".repeat(lead), digits);
        let groups: Vec<i16> = padded.as_bytes().chunks(4).map(|c| std::str::from_utf8(c).unwrap().parse().unwrap()).collect();
        let weight = groups.len() as i64 - frac_groups as i64 - 1;
        // strip leading/trailing zero groups
        let mut start = 0;
        let mut w = weight;
        while start < groups.len() && groups[start] == 0 {
            start += 1;
            w -= 1;
        }
        let mut end = groups.len();
        while end > start && groups[end - 1] == 0 {
            end -= 1;
        }
        (w as i16, sign, self.scale as u16, groups[start..end].to_vec())
    }

    pub fn from_nbase(weight: i16, sign: u16, dscale: u16, digits: &[i16]) -> PgResult<Numeric> {
        match sign {
            0xC000 => return Ok(Numeric::nan()),
            0xD000 => return Ok(Numeric::inf(false)),
            0xF000 => return Ok(Numeric::inf(true)),
            _ => {}
        }
        let mut s = String::new();
        for (i, d) in digits.iter().enumerate() {
            if i == 0 {
                s.push_str(&d.to_string());
            } else {
                s.push_str(&format!("{d:04}"));
            }
        }
        if s.is_empty() {
            s.push('0');
        }
        let exp = (weight as i64 - (digits.len() as i64 - 1)) * 4;
        let n = Numeric::parse(&format!("{}{s}e{exp}", if sign == 0x4000 { "-" } else { "" }))?;
        Ok(n.with_scale(dscale as u32))
    }
}

fn special_addsub(a: &Numeric, b: &Numeric, sub: bool) -> Option<Numeric> {
    if a.is_nan() || b.is_nan() {
        return Some(Numeric::nan());
    }
    let bkind = if sub {
        match b.kind {
            Kind::PosInf => Kind::NegInf,
            Kind::NegInf => Kind::PosInf,
            k => k,
        }
    } else {
        b.kind
    };
    match (a.kind, bkind) {
        (Kind::Finite, Kind::Finite) => None,
        (Kind::PosInf, Kind::NegInf) | (Kind::NegInf, Kind::PosInf) => Some(Numeric::nan()),
        (Kind::PosInf, _) | (_, Kind::PosInf) => Some(Numeric::inf(false)),
        _ => Some(Numeric::inf(true)),
    }
}

impl fmt::Display for Numeric {
    /// numeric_out()
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.kind {
            Kind::NaN => return f.write_str("NaN"),
            Kind::PosInf => return f.write_str("Infinity"),
            Kind::NegInf => return f.write_str("-Infinity"),
            Kind::Finite => {}
        }
        let d = self.mag.to_decimal();
        let sc = self.scale as usize;
        let s = if sc == 0 {
            d
        } else if d.len() > sc {
            format!("{}.{}", &d[..d.len() - sc], &d[d.len() - sc..])
        } else {
            format!("0.{}{}", "0".repeat(sc - d.len()), d)
        };
        if self.neg { write!(f, "-{s}") } else { f.write_str(&s) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn n(s: &str) -> Numeric {
        Numeric::parse(s).unwrap()
    }

    #[test]
    fn io() {
        assert_eq!(n("1.50").to_string(), "1.50");
        assert_eq!(n("-0.001").to_string(), "-0.001");
        assert_eq!(n("1e20").to_string(), "100000000000000000000");
        assert_eq!(n("1.5e-7").to_string(), "0.00000015");
        assert_eq!(n("-0").to_string(), "0");
        assert_eq!(n("123456789012345678901234567890.5").to_string(), "123456789012345678901234567890.5");
        assert!(Numeric::parse("1.2.3").is_err());
    }

    #[test]
    fn arithmetic_scales() {
        assert_eq!(n("0.1").add(&n("0.2")).unwrap().to_string(), "0.3");
        assert_eq!(n("1.5").mul(&n("2.25")).unwrap().to_string(), "3.375");
        assert_eq!(n("10").div(&n("4.0")).unwrap().to_string(), "2.5000000000000000");
        assert_eq!(n("1").div(&n("3")).unwrap().to_string(), "0.33333333333333333333");
        assert_eq!(n("2").div(&n("3")).unwrap().to_string(), "0.66666666666666666667");
        assert_eq!(n("10000").div(&n("3")).unwrap().to_string(), "3333.3333333333333333");
        assert_eq!(n("7.5").rem(&n("2")).unwrap().to_string(), "1.5");
        assert_eq!(n("-7").rem(&n("2")).unwrap().to_string(), "-1");
    }

    #[test]
    fn rounding() {
        assert_eq!(n("2.5").round(0).to_string(), "3");
        assert_eq!(n("-2.5").round(0).to_string(), "-3");
        assert_eq!(n("1.2345").round(2).to_string(), "1.23");
        assert_eq!(n("1234.5").round(-2).to_string(), "1200");
        assert_eq!(n("-1.7").trunc(0).to_string(), "-1");
        assert_eq!(n("-1.5").floor().to_string(), "-2");
        assert_eq!(n("1.2").ceil().to_string(), "2");
        assert_eq!(n("2.5").to_i64(), Some(3));
    }

    #[test]
    fn typmod() {
        assert_eq!(n("3.14159").apply_typmod(5, 2).unwrap().to_string(), "3.14");
        assert_eq!(n("1").apply_typmod(5, 2).unwrap().to_string(), "1.00");
        assert!(n("1000").apply_typmod(5, 2).is_err());
    }

    #[test]
    fn from_float() {
        assert_eq!(Numeric::from_f64(0.1).unwrap().to_string(), "0.1");
        assert_eq!(Numeric::from_f64(1e20).unwrap().to_string(), "100000000000000000000");
        assert_eq!(Numeric::from_f64(0.30000000000000004).unwrap().to_string(), "0.3");
    }

    #[test]
    fn nbase_roundtrip() {
        for s in ["0", "1", "-12345.678", "0.0001", "10000", "99999999.99", "1e-10"] {
            let x = n(s);
            let (w, sign, ds, d) = x.to_nbase();
            assert_eq!(Numeric::from_nbase(w, sign, ds, &d).unwrap().to_string(), x.to_string(), "{s}");
        }
    }
}

#[cfg(test)]
mod div_tests {
    use super::BigUint;

    /// q * d + r == n and r < d, over limbs chosen to hit the corrections
    /// of algorithm D (digits 0, 1, BASE/2 and BASE-1)
    #[test]
    fn divmod_is_exact() {
        let limbs = [0u32, 1, 499_999_999, 500_000_000, 999_999_998, 999_999_999, 123_456_789];
        let mut seed = 42u64;
        let mut next = |n: usize| {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            (seed >> 33) as usize % n
        };
        for _ in 0..200_000 {
            let mut big = |len: usize| BigUint((0..len).map(|_| limbs[next(limbs.len())]).collect()).trim();
            let (n, d) = (big(8), big(4));
            if d.is_zero() {
                continue;
            }
            let (q, r) = n.divmod(&d);
            assert!(r.cmp_mag(&d).is_lt());
            assert_eq!(q.mul(&d).add(&r), n);
        }
    }
}
