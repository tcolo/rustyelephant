//! Port of operator resolution from src/backend/parser/parse_oper.c
//! (PostgreSQL 19.0): oper(), left_oper(), binary_oper_exact(),
//! oper_select_candidate() and op_error().
//!
//! Portions Copyright (c) 1996-2026, PostgreSQL Global Development Group
//! Portions Copyright (c) 1994, Regents of the University of California
//!
//! The lookaside cache (make_oper_cache_key and friends) is not ported:
//! lookups here are over in-memory tables.

use super::namespace::*;
use super::parse_func::{func_match_argtypes, func_select_candidate};
use super::*;
use crate::error::{PgError, code};

enum OperResult {
    NotFound,
    Multiple,
    Normal(u32),
}

/// binary_oper_exact(): an operator taking exactly these types. If one
/// operand is an unknown literal, assume it should be taken to be the same
/// type as the other operand for this purpose.
fn binary_oper_exact(opname: &str, mut arg1: u32, mut arg2: u32) -> u32 {
    let mut was_unknown = false;
    // unspecified type for one of the arguments? then use the other
    if arg1 == UNKNOWNOID && arg2 != 0 {
        arg1 = arg2;
        was_unknown = true;
    } else if arg2 == UNKNOWNOID && arg1 != 0 {
        arg2 = arg1;
        was_unknown = true;
    }
    let result = opername_get_oprid(opname, arg1, arg2);
    if result != 0 {
        return result;
    }
    // arg1 and arg2 are the same here, need only look at arg1
    let base = crate::pgtype::base_oid(arg1);
    if was_unknown && base != arg1 { opername_get_oprid(opname, base, base) } else { 0 }
}

/// oper_select_candidate(): given the input argtypes and the candidates
/// for the operator, attempt to resolve the conflict. The caller has
/// already determined that no candidate matches exactly.
fn oper_select_candidate(input_typeids: &[u32], candidates: &[FuncCandidate]) -> OperResult {
    // delete any candidates that cannot actually accept the given input
    // types, whether directly or by coercion
    let candidates = func_match_argtypes(input_typeids, candidates);
    // done if no candidate or only one candidate survives
    match candidates.len() {
        0 => return OperResult::NotFound,
        1 => return OperResult::Normal(candidates[0].oid),
        _ => {}
    }
    // use the same heuristics as for ambiguous functions to resolve the conflict
    match func_select_candidate(input_typeids, candidates) {
        Some(c) => OperResult::Normal(c.oid),
        None => OperResult::Multiple, // failed to select a best candidate
    }
}

/// oper(): find a binary operator. The result is only promised to be
/// coercion-compatible with the input types.
pub fn oper(opname: &str, mut ltype: u32, mut rtype: u32) -> Result<&'static PgOperator, PgError> {
    let mut fgc_flags = 0;
    let mut fdresult = OperResult::NotFound;
    // first try for an "exact" match
    let mut oper_oid = binary_oper_exact(opname, ltype, rtype);
    if oper_oid == 0 {
        // otherwise, search for the most suitable candidate
        let (clist, flags) = opername_get_candidates(opname, 'b')?;
        fgc_flags = flags;
        if !clist.is_empty() {
            // unspecified type for one of the arguments? then use the other
            if rtype == 0 {
                rtype = ltype;
            } else if ltype == 0 {
                ltype = rtype;
            }
            fdresult = oper_select_candidate(&[ltype, rtype], &clist);
            if let OperResult::Normal(o) = fdresult {
                oper_oid = o;
            }
        }
    }
    if oper_oid != 0 {
        if let Some(o) = data::OPERATORS.iter().find(|o| o.oid == oper_oid) {
            return Ok(o);
        }
    }
    Err(op_error(opname, ltype, rtype, &fdresult, fgc_flags))
}

/// left_oper(): find a prefix operator.
pub fn left_oper(opname: &str, arg: u32) -> Result<&'static PgOperator, PgError> {
    let mut fgc_flags = 0;
    let mut fdresult = OperResult::NotFound;
    // first try for an "exact" match
    let mut oper_oid = opername_get_oprid(opname, 0, arg);
    if oper_oid == 0 {
        // otherwise, search for the most suitable candidate
        let (mut clist, flags) = opername_get_candidates(opname, 'l')?;
        fgc_flags = flags;
        if !clist.is_empty() {
            // The returned list has args in the form (0, oprright). Move the
            // useful data into args[0] to keep oper_select_candidate simple.
            for c in clist.iter_mut() {
                c.args = vec![c.args[1]];
                c.nargs = 1;
            }
            // we must run oper_select_candidate even if only one candidate,
            // otherwise we may falsely return a non-type-compatible operator
            fdresult = oper_select_candidate(&[arg], &clist);
            if let OperResult::Normal(o) = fdresult {
                oper_oid = o;
            }
        }
    }
    if oper_oid != 0 {
        if let Some(o) = data::OPERATORS.iter().find(|o| o.oid == oper_oid) {
            return Ok(o);
        }
    }
    Err(op_error(opname, 0, arg, &fdresult, fgc_flags))
}

/// op_signature_string(): "integer + integer"
pub fn op_signature_string(opname: &str, arg1: u32, arg2: u32) -> String {
    let mut s = String::new();
    if arg1 != 0 {
        s.push_str(&format_type_be(arg1));
        s.push(' ');
    }
    s.push_str(opname);
    s.push(' ');
    s.push_str(&format_type_be(arg2));
    s
}

/// op_error(): complain about an unresolvable operator.
fn op_error(opname: &str, arg1: u32, arg2: u32, fdresult: &OperResult, fgc_flags: u32) -> PgError {
    let sig = op_signature_string(opname, arg1, arg2);
    if let OperResult::Multiple = fdresult {
        return PgError::new(code::AMBIGUOUS_FUNCTION, format!("operator is not unique: {sig}"))
            .with_detail("Could not choose a best candidate operator.")
            .with_hint("You might need to add explicit type casts.");
    }
    let e = PgError::new(code::UNDEFINED_FUNCTION, format!("operator does not exist: {sig}"));
    oper_lookup_failure_details(e, fgc_flags, arg1 == 0 || arg2 == 0)
}

/// oper_lookup_failure_details()
fn oper_lookup_failure_details(e: PgError, fgc_flags: u32, is_unary_op: bool) -> PgError {
    // If not FGC_NAME_VISIBLE, we shouldn't raise the question of whether
    // the arguments are wrong. If the operator name was not
    // schema-qualified, it's helpful to distinguish between
    // doesn't-exist-anywhere and not-in-search-path; but if it was, there's
    // really nothing to add to the basic "operator does not exist" message.
    if fgc_flags & FGC_NAME_VISIBLE == 0 {
        if fgc_flags & FGC_SCHEMA_GIVEN != 0 {
            return e; // schema-qualified name
        } else if fgc_flags & FGC_NAME_EXISTS == 0 {
            return e.with_detail("There is no operator of that name.");
        } else {
            return e.with_detail("An operator of that name exists, but it is not in the search_path.");
        }
    }
    // otherwise, the problem must be incorrect argument type(s)
    if is_unary_op {
        e.with_detail("No operator of that name accepts the given argument type.").with_hint("You might need to add an explicit type cast.")
    } else {
        e.with_detail("No operator of that name accepts the given argument types.").with_hint("You might need to add explicit type casts.")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn code_of(name: &str, l: u32, r: u32) -> &'static str {
        proc_row(oper(name, l, r).unwrap().code).unwrap().src
    }

    #[test]
    fn resolves_like_postgres() {
        assert_eq!(code_of("+", 23, 23), "int4pl");
        assert_eq!(code_of("+", 23, 20), "int48pl");
        assert_eq!(code_of("+", 23, UNKNOWNOID), "int4pl");
        assert_eq!(code_of("=", 25, 1043), "texteq");
        assert_eq!(code_of("+", 23, 1700), "numeric_add");
        assert_eq!(code_of("<", 1082, 1114), "date_lt_timestamp");
        assert_eq!(proc_row(left_oper("-", 23).unwrap().code).unwrap().src, "int4um");
        let e = oper("+", UNKNOWNOID, UNKNOWNOID).unwrap_err();
        assert_eq!(e.message, "operator is not unique: unknown + unknown");
        let e = oper("+", 16, 16).unwrap_err();
        assert_eq!(e.message, "operator does not exist: boolean + boolean");
        let e = oper("<%%>", 23, 23).unwrap_err();
        assert_eq!(e.detail.as_deref(), Some("There is no operator of that name."));
    }
}
