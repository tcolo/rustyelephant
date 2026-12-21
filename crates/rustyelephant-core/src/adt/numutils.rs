//! Port of the integer input functions of src/backend/utils/adt/numutils.c
//! (PostgreSQL 19.0): pg_strtoint16_safe, pg_strtoint32_safe,
//! pg_strtoint64_safe. The three C functions are identical apart from the
//! integer width, so one function takes the bounds.
//!
//! Portions Copyright (c) 1996-2026, PostgreSQL Global Development Group
//! Portions Copyright (c) 1994, Regents of the University of California

use crate::error::{PgError, PgResult, code};

/// isspace() in the C locale
fn is_space(c: u8) -> bool {
    matches!(c, b' ' | b'\t' | b'\n' | b'\r' | 0x0b | 0x0c)
}

/// Convert input string to a signed integer of `typname` with the given
/// most negative value. Input strings may be expressed in base-10,
/// hexadecimal (0x), octal (0o) or binary (0b) format, with an optional
/// sign, underscores between digits, and leading and trailing whitespace.
fn pg_strtoint(s: &str, min: i128, max: i128, typname: &str) -> PgResult<i128> {
    let b = s.as_bytes();
    let at = |i: usize| b.get(i).copied().unwrap_or(0);
    let out_of_range = || PgError::new(code::NUMERIC_VALUE_OUT_OF_RANGE, format!("value \"{s}\" is out of range for type {typname}"));
    let invalid = || PgError::new(code::INVALID_TEXT_REPRESENTATION, format!("invalid input syntax for type {typname}: \"{s}\""));
    // the magnitude limit is -min (the C code accumulates in unsigned)
    let limit = -min;
    let mut tmp: i128 = 0;
    let mut neg = false;
    let mut ptr = 0;

    // skip leading spaces
    while is_space(at(ptr)) {
        ptr += 1;
    }
    // handle sign
    if at(ptr) == b'-' {
        ptr += 1;
        neg = true;
    } else if at(ptr) == b'+' {
        ptr += 1;
    }

    // process digits
    let (radix, is_digit): (i128, fn(u8) -> bool) = if at(ptr) == b'0' && matches!(at(ptr + 1), b'x' | b'X') {
        ptr += 2;
        (16, |c: u8| c.is_ascii_hexdigit())
    } else if at(ptr) == b'0' && matches!(at(ptr + 1), b'o' | b'O') {
        ptr += 2;
        (8, |c: u8| (b'0'..=b'7').contains(&c))
    } else if at(ptr) == b'0' && matches!(at(ptr + 1), b'b' | b'B') {
        ptr += 2;
        (2, |c: u8| c == b'0' || c == b'1')
    } else {
        (10, |c: u8| c.is_ascii_digit())
    };
    let firstdigit = ptr;
    loop {
        let c = at(ptr);
        if is_digit(c) {
            if tmp > limit / radix {
                return Err(out_of_range());
            }
            tmp = tmp * radix + (c as char).to_digit(16).unwrap() as i128;
            ptr += 1;
        } else if c == b'_' {
            // underscore may not be first (in base 10; after a prefix the
            // C code accepts 0x_1)
            if radix == 10 && ptr == firstdigit {
                return Err(invalid());
            }
            // and it must be followed by more digits
            ptr += 1;
            if !is_digit(at(ptr)) {
                return Err(invalid());
            }
        } else {
            break;
        }
    }
    // require at least one digit
    if ptr == firstdigit {
        return Err(invalid());
    }
    // allow trailing whitespace, but not other trailing chars
    while is_space(at(ptr)) {
        ptr += 1;
    }
    if ptr != b.len() {
        return Err(invalid());
    }
    if neg {
        // check the negative equivalent will fit without overflowing
        if tmp > limit {
            return Err(out_of_range());
        }
        return Ok(-tmp);
    }
    if tmp > max {
        return Err(out_of_range());
    }
    Ok(tmp)
}

/// pg_strtoint16_safe()
pub fn pg_strtoint16(s: &str) -> PgResult<i16> {
    pg_strtoint(s, i16::MIN as i128, i16::MAX as i128, "smallint").map(|v| v as i16)
}

/// pg_strtoint32_safe()
pub fn pg_strtoint32(s: &str) -> PgResult<i32> {
    pg_strtoint(s, i32::MIN as i128, i32::MAX as i128, "integer").map(|v| v as i32)
}

/// pg_strtoint64_safe()
pub fn pg_strtoint64(s: &str) -> PgResult<i64> {
    pg_strtoint(s, i64::MIN as i128, i64::MAX as i128, "bigint").map(|v| v as i64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_like_postgres() {
        assert_eq!(pg_strtoint32(" 42 ").unwrap(), 42);
        assert_eq!(pg_strtoint32("+7").unwrap(), 7);
        assert_eq!(pg_strtoint32("1_000").unwrap(), 1000);
        assert_eq!(pg_strtoint32("0x1F").unwrap(), 31);
        assert_eq!(pg_strtoint32("0o17").unwrap(), 15);
        assert_eq!(pg_strtoint32("0b101").unwrap(), 5);
        assert_eq!(pg_strtoint32("-0x80000000").unwrap(), i32::MIN);
        assert_eq!(pg_strtoint64("-9223372036854775808").unwrap(), i64::MIN);
        assert_eq!(pg_strtoint64("0x7FFFFFFFFFFFFFFF").unwrap(), i64::MAX);
        assert_eq!(pg_strtoint16("-32768").unwrap(), i16::MIN);
        assert_eq!(pg_strtoint32("2147483648").unwrap_err().message, "value \"2147483648\" is out of range for type integer");
        assert_eq!(pg_strtoint16("40000").unwrap_err().message, "value \"40000\" is out of range for type smallint");
        for bad in ["12a", "", "1__0", "_1", "1_", "0x", "- 1", "1 2"] {
            assert_eq!(pg_strtoint32(bad).unwrap_err().sqlstate, code::INVALID_TEXT_REPRESENTATION, "{bad:?}");
        }
    }
}
