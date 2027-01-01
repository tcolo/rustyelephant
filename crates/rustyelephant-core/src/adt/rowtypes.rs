//! Values of composite types (src/backend/utils/adt/rowtypes.c).
//!
//! Portions Copyright (c) 1996-2026, PostgreSQL Global Development Group
//! Portions Copyright (c) 1994, Regents of the University of California

use crate::error::{PgError, PgResult, code};
use crate::pgtype;
use crate::types::{DataType, Datum, RecordVal};

/// record_in(): `input` is the input function of the columns
pub fn record_in(s: &str, typ: u32, input: &mut dyn FnMut(&str, &DataType) -> PgResult<Datum>) -> PgResult<Datum> {
    crate::stack::check_stack_depth()?;
    let bad = |d: &str| PgError::new(code::INVALID_TEXT_REPRESENTATION, format!("malformed record literal: \"{s}\"")).with_detail(d);
    let space = |c: char| matches!(c, ' ' | '\t' | '\n' | '\r' | '\u{b}' | '\u{c}');
    let desc = pgtype::row_desc(typ).unwrap_or_default();
    let mut p = s.trim_start_matches(space);
    p = p.strip_prefix('(').ok_or_else(|| bad("Missing left parenthesis."))?;
    let mut vals = Vec::with_capacity(desc.len());
    for (i, (_, ty)) in desc.iter().enumerate() {
        if i > 0 {
            p = p.strip_prefix(',').ok_or_else(|| bad("Too few columns."))?;
        }
        // completely empty input means null
        if p.starts_with([',', ')']) {
            vals.push(Datum::Null);
            continue;
        }
        let mut buf = String::new();
        let mut quoted = false;
        let mut it = p.char_indices().peekable();
        loop {
            let &(at, c) = it.peek().ok_or_else(|| bad("Unexpected end of input."))?;
            if !quoted && matches!(c, ',' | ')') {
                p = &p[at..];
                break;
            }
            it.next();
            match c {
                '\\' => buf.push(it.next().ok_or_else(|| bad("Unexpected end of input."))?.1),
                '"' if !quoted => quoted = true,
                // doubled quote within quote sequence
                '"' if it.next_if(|x| x.1 == '"').is_some() => buf.push('"'),
                '"' => quoted = false,
                c => buf.push(c),
            }
        }
        vals.push(input(&buf, ty)?);
    }
    p = p.strip_prefix(')').ok_or_else(|| bad("Too many columns."))?;
    if !p.trim_start_matches(space).is_empty() {
        return Err(bad("Junk after right parenthesis."));
    }
    Ok(RecordVal::of_type(vals, typ))
}

/// A record as a value of a composite type: coerce_record_to_complex()
pub fn convert(r: &RecordVal, typ: u32, explicit: bool) -> PgResult<Datum> {
    if r.typ == typ {
        return Ok(RecordVal::of_type(r.vals.clone(), typ));
    }
    let (have, want) = (r.desc(), pgtype::row_desc(typ).unwrap_or_default());
    if r.vals.len() != want.len() {
        return Err(PgError::new(code::CANNOT_COERCE, format!("cannot cast type record to {}", crate::pgcat::format_type_be(typ)))
            .with_detail(if r.vals.len() > want.len() { "Input has too many columns." } else { "Input has too few columns." }));
    }
    let mut vals = Vec::with_capacity(want.len());
    for (i, v) in r.vals.iter().enumerate() {
        let from = have.get(i).map_or(DataType::Unknown, |c| c.1.clone());
        vals.push(crate::types::cast_datum(v.clone(), &from, &want[i].1, explicit)?);
    }
    Ok(RecordVal::of_type(vals, typ))
}

/// record_image_eq() and record_image_cmp(): by the bytes that PostgreSQL
/// has for the values. (`equal`: only that is asked)
pub fn image_compare(a: &RecordVal, b: &RecordVal, equal: bool) -> PgResult<std::cmp::Ordering> {
    use std::cmp::Ordering;
    fn bytes(d: &Datum) -> Vec<u8> {
        let mut v = Vec::new();
        crate::storage::codec::encode_row(&mut v, &vec![d.clone()]);
        v
    }
    // (values that fit into a Datum are compared as unsigned numbers)
    fn word(d: &Datum) -> Option<u64> {
        Some(match d {
            Datum::Bool(v) => *v as u64,
            Datum::Int2(v) => *v as i64 as u64,
            Datum::Int4(v) => *v as i64 as u64,
            Datum::Int8(v) => *v as u64,
            Datum::Float4(v) => v.to_bits() as i32 as i64 as u64,
            Datum::Float8(v) => v.to_bits(),
            Datum::Date(v) => *v as i64 as u64,
            Datum::Oid(v) => *v as u64,
            _ => return None,
        })
    }
    // (NumericShort if it can be, or NumericLong)
    fn number(n: &crate::numeric::Numeric) -> Vec<u8> {
        let (weight, sign, scale, digits) = n.to_nbase();
        let head: Vec<u16> = match sign {
            0xC000.. => vec![sign],
            _ if scale <= 0x3F && (-64..=63).contains(&weight) => vec![0x8000 | (if sign == 0 { 0 } else { 0x2000 }) | scale << 7 | (if weight < 0 { 0x40 } else { 0 }) | (weight as u16 & 0x3F)],
            _ => vec![sign | scale, weight as u16],
        };
        head.into_iter().chain(digits.into_iter().map(|d| d as u16)).flat_map(u16::to_le_bytes).collect()
    }
    if a.vals.len() != b.vals.len() && equal {
        return Err(PgError::new(code::DATATYPE_MISMATCH, "cannot compare record types with different numbers of columns"));
    }
    let (da, db) = (a.desc(), b.desc());
    for (i, (x, y)) in a.vals.iter().zip(&b.vals).enumerate() {
        if let (Some((_, s)), Some((_, t))) = (da.get(i), db.get(i))
            && s.oid() != t.oid()
        {
            return Err(PgError::new(
                code::DATATYPE_MISMATCH,
                format!("cannot compare dissimilar column types {} and {} at record column {}", crate::pgcat::format_type_be(s.oid()), crate::pgcat::format_type_be(t.oid()), i + 1),
            ));
        }
        let c = match (x, y) {
            _ if x.is_null() || y.is_null() => x.is_null().cmp(&y.is_null()),
            (Datum::Text(x), Datum::Text(y)) => x.as_bytes().cmp(y.as_bytes()),
            (Datum::Numeric(x), Datum::Numeric(y)) => number(x).cmp(&number(y)),
            (x, y) => match (word(x), word(y)) {
                (Some(x), Some(y)) => x.cmp(&y),
                _ => bytes(x).cmp(&bytes(y)),
            },
        };
        if c != Ordering::Equal {
            return Ok(c);
        }
    }
    if a.vals.len() != b.vals.len() {
        return Err(PgError::new(code::DATATYPE_MISMATCH, "cannot compare record types with different numbers of columns"));
    }
    Ok(Ordering::Equal)
}

/// record_eq() and record_cmp(): the columns have to have the same types
pub fn compare(a: &RecordVal, b: &RecordVal) -> PgResult<std::cmp::Ordering> {
    let (da, db) = (a.desc(), b.desc());
    for (i, (x, y)) in a.vals.iter().zip(&b.vals).enumerate() {
        if let (Some((_, s)), Some((_, t))) = (da.get(i), db.get(i))
            && s.oid() != t.oid()
        {
            return Err(PgError::new(
                code::DATATYPE_MISMATCH,
                format!("cannot compare dissimilar column types {} and {} at record column {}", crate::pgcat::format_type_be(s.oid()), crate::pgcat::format_type_be(t.oid()), i + 1),
            ));
        }
        // (two NULLs are equal; a NULL comes after everything else)
        let c = match (x, y) {
            (Datum::Record(x), Datum::Record(y)) => compare(x, y)?,
            _ => crate::types::compare_datums(x, y),
        };
        if c != std::cmp::Ordering::Equal {
            return Ok(c);
        }
    }
    if a.vals.len() != b.vals.len() {
        return Err(PgError::new(code::DATATYPE_MISMATCH, "cannot compare record types with different numbers of columns"));
    }
    Ok(std::cmp::Ordering::Equal)
}
