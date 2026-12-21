//! Port of the integer functions of src/backend/utils/adt/int.c and
//! int8.c (PostgreSQL 19.0) that rustyelephant did not already have:
//! bitwise operators, shifts, gcd/lcm, larger/smaller, and numeric_fac()
//! from numeric.c. The C files repeat each function per width (int2, int4,
//! int8); here one function takes the width.
//!
//! Portions Copyright (c) 1996-2026, PostgreSQL Global Development Group
//! Portions Copyright (c) 1994, Regents of the University of California

use crate::error::{PgError, PgResult, code};
use crate::numeric::Numeric;
use crate::types::{DataType, Datum};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum IntOp {
    And,
    Or,
    Xor,
    Not,
    Shl,
    Shr,
    Gcd,
    Lcm,
    Larger,
    Smaller,
    /// numeric_fac(int8) -> numeric
    Fac,
}

/// The C type's width in bits and its out-of-range message.
fn width(ty: &DataType) -> (u32, &'static str) {
    match ty {
        DataType::Int2 => (16, "smallint out of range"),
        DataType::Int8 => (64, "bigint out of range"),
        _ => (32, "integer out of range"),
    }
}

fn make(v: i64, ty: &DataType) -> Datum {
    match ty {
        DataType::Int2 => Datum::Int2(v as i16),
        DataType::Int8 => Datum::Int8(v),
        _ => Datum::Int4(v as i32),
    }
}

/// int4gcd_internal() / int8gcd_internal()
fn gcd_internal(mut arg1: i64, mut arg2: i64, min: i64, err: &str) -> PgResult<i64> {
    // put the greater absolute value in arg1; this would happen
    // automatically in the loop below, but avoids an expensive modulo
    // operation, and simplifies the special-case handling for MIN below
    // (absolute values are compared as negatives, which cannot overflow)
    let a1 = if arg1 < 0 { arg1 } else { -arg1 };
    let a2 = if arg2 < 0 { arg2 } else { -arg2 };
    if a1 > a2 {
        std::mem::swap(&mut arg1, &mut arg2);
    }
    // special care is needed if either input is MIN
    if arg1 == min {
        if arg2 == 0 || arg2 == min {
            return Err(PgError::new(code::NUMERIC_VALUE_OUT_OF_RANGE, err));
        }
        // some machines throw a floating-point exception for MIN % -1
        if arg2 == -1 {
            return Ok(1);
        }
    }
    // use the Euclidean algorithm to find the GCD
    while arg2 != 0 {
        let swap = arg2;
        arg2 = arg1 % arg2;
        arg1 = swap;
    }
    // make sure the result is positive (MIN was handled above)
    Ok(if arg1 < 0 { -arg1 } else { arg1 })
}

pub fn call(op: IntOp, a: &[Datum], ty: &DataType) -> PgResult<Datum> {
    if a.iter().any(|d| d.is_null()) {
        return Ok(Datum::Null);
    }
    let x = |i: usize| a[i].as_i64().unwrap();
    let (bits, err) = width(ty);
    let min = if bits == 64 { i64::MIN } else { -(1i64 << (bits - 1)) };
    // results computed in the C int type and converted back to the width
    let wrap = |v: i64| -> i64 {
        match bits {
            16 => v as i16 as i64,
            32 => v as i32 as i64,
            _ => v,
        }
    };
    Ok(match op {
        IntOp::And => make(x(0) & x(1), ty),
        IntOp::Or => make(x(0) | x(1), ty),
        IntOp::Xor => make(x(0) ^ x(1), ty),
        IntOp::Not => make(!x(0), ty),
        // int2shl: the int16 is promoted to int and shifted in 32 bits;
        // shift counts wrap as on the machines PostgreSQL runs on (x86, arm)
        IntOp::Shl => make(
            if bits == 64 { x(0).wrapping_shl(x(1) as u32) } else { wrap((x(0) as i32).wrapping_shl(x(1) as u32) as i64) },
            ty,
        ),
        IntOp::Shr => make(if bits == 64 { x(0).wrapping_shr(x(1) as u32) } else { (x(0) as i32).wrapping_shr(x(1) as u32) as i64 }, ty),
        IntOp::Gcd => make(gcd_internal(x(0), x(1), min, err)?, ty),
        IntOp::Lcm => {
            // handle lcm(x, 0) = lcm(0, x) = 0 as a special case
            if x(0) == 0 || x(1) == 0 {
                return Ok(make(0, ty));
            }
            // lcm(x, y) = abs(x / gcd(x, y) * y)
            let gcd = gcd_internal(x(0), x(1), min, err)?;
            let arg1 = x(0) / gcd;
            let result = arg1 as i128 * x(1) as i128;
            let max = if bits == 64 { i64::MAX as i128 } else { (1i128 << (bits - 1)) - 1 };
            // if the result is MIN, it cannot be represented as positive
            if result > max || result <= min as i128 {
                return Err(PgError::new(code::NUMERIC_VALUE_OUT_OF_RANGE, err));
            }
            make((result as i64).abs(), ty)
        }
        IntOp::Larger => make(x(0).max(x(1)), ty),
        IntOp::Smaller => make(x(0).min(x(1)), ty),
        IntOp::Fac => {
            let num = x(0);
            if num < 0 {
                return Err(PgError::new(code::NUMERIC_VALUE_OUT_OF_RANGE, "factorial of a negative number is undefined"));
            }
            if num <= 1 {
                return Ok(Datum::Numeric(Numeric::from_i64(1)));
            }
            // fail immediately if the result would overflow
            if num > 32177 {
                return Err(PgError::new(code::NUMERIC_VALUE_OUT_OF_RANGE, "value overflows numeric format"));
            }
            let mut result = Numeric::from_i64(num);
            for k in (2..num).rev() {
                result = result.mul(&Numeric::from_i64(k))?;
            }
            Datum::Numeric(result)
        }
    })
}
