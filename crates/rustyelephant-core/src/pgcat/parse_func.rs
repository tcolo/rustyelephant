//! Port of function resolution from src/backend/parser/parse_func.c
//! (PostgreSQL 19.0): func_match_argtypes, func_select_candidate,
//! func_get_detail and the "function does not exist" / "is not unique"
//! reports.
//!
//! Portions Copyright (c) 1996-2026, PostgreSQL Global Development Group
//! Portions Copyright (c) 1994, Regents of the University of California
//!
//! Not ported yet: ParseComplexProjection
//! (rustyelephant has no composite values), and the expression building of
//! ParseFuncOrColumn; the binder builds its own nodes from the result.

use super::namespace::*;
use super::parse_coerce::*;
use super::*;
use crate::error::{PgError, code};

/// FuncDetailCode (parse_func.h), with the details of a match.
#[derive(Debug, Clone)]
pub enum FuncDetail {
    NotFound { fgc_flags: u32 },
    Multiple,
    /// a function, aggregate, window function or procedure
    Found(FuncMatch),
    /// the name is a type name and the call is a cast to it
    Coercion { target: u32 },
}

#[derive(Debug, Clone)]
pub struct FuncMatch {
    pub proc: &'static PgProc,
    /// declared argument types, variadic expansion applied (still
    /// polymorphic; see enforce_generic_type_consistency)
    pub true_typeids: Vec<u32>,
    /// number of actual arguments collapsed into the variadic array
    pub nvargs: usize,
    /// variadic element type (0 if not variadic)
    pub vatype: u32,
    /// the default-argument literals to append, in order
    pub argdefaults: Vec<Option<&'static str>>,
    /// named notation: see FuncCandidate
    pub argnumbers: Option<Vec<usize>>,
}

/// func_match_argtypes(): the candidates whose arguments the inputs can be
/// coerced to implicitly. The result list is in reverse order, as in C.
pub fn func_match_argtypes(input_typeids: &[u32], raw_candidates: &[FuncCandidate]) -> Vec<FuncCandidate> {
    let mut out = Vec::new();
    for c in raw_candidates {
        if can_coerce_types(input_typeids, &c.args, CoercionContext::Implicit) {
            out.insert(0, c.clone());
        }
    }
    out
}

/// func_select_candidate(): choose the best of several coercion-compatible
/// candidates, using PostgreSQL's ambiguity-resolution heuristics. None if
/// no single best candidate can be identified.
pub fn func_select_candidate(input_typeids: &[u32], candidates: Vec<FuncCandidate>) -> Option<FuncCandidate> {
    let nargs = input_typeids.len();

    // If any input types are domains, reduce them to their base types (there
    // are no domains), and count the unknowns.
    // the base types of domains; no change for what is not a domain
    let mut input_base_typeids: Vec<u32> = input_typeids.iter().map(|t| crate::pgtype::base_oid(*t)).collect();
    let nunknowns = input_typeids.iter().filter(|t| **t == UNKNOWNOID).count();

    // Run through all candidates and keep those with the most matches on
    // exact types. Keep all candidates if none match.
    let keep_best = |cands: Vec<FuncCandidate>, score: &dyn Fn(&FuncCandidate) -> usize| -> Vec<FuncCandidate> {
        let mut best: Vec<FuncCandidate> = Vec::new();
        let mut nbest_match = 0;
        for c in cands {
            let nmatch = score(&c);
            // take this one as the best choice so far?
            if nmatch > nbest_match || best.is_empty() {
                nbest_match = nmatch;
                best = vec![c];
            } else if nmatch == nbest_match {
                // no worse than the last choice, so keep this one too
                best.push(c);
            }
            // otherwise, don't bother keeping this one...
        }
        best
    };

    let candidates = keep_best(candidates, &|c| {
        (0..nargs).filter(|&i| input_base_typeids[i] != UNKNOWNOID && c.args[i] == input_base_typeids[i]).count()
    });
    if candidates.len() == 1 {
        return candidates.into_iter().next();
    }

    // Still too many candidates? Now look for candidates which have either
    // exact matches or preferred types at the args that will require
    // coercion. (Restriction added in 7.4: preferred type must be of same
    // category as input type; give no preference to cross-category
    // conversions to preferred types.) Keep all candidates if none match.
    let slot_category: Vec<char> = input_base_typeids.iter().map(|t| type_category(*t)).collect();
    let candidates = keep_best(candidates, &|c| {
        (0..nargs)
            .filter(|&i| {
                input_base_typeids[i] != UNKNOWNOID
                    && (c.args[i] == input_base_typeids[i] || is_preferred_type(slot_category[i], c.args[i]))
            })
            .count()
    });
    if candidates.len() == 1 {
        return candidates.into_iter().next();
    }

    // Still too many candidates? Try assigning types for the unknown inputs.
    // If there are no unknown inputs, we have no more heuristics that apply,
    // and must fail.
    if nunknowns == 0 {
        return None; // failed to select a best candidate
    }

    // The next step examines each unknown argument position to see if we can
    // determine a "type category" for it. If any candidate has an input
    // datatype of STRING category, use STRING category (this bias towards
    // STRING is appropriate since unknown-type literals look like strings).
    // Otherwise, if all the candidates agree on the type category of this
    // argument position, use that category. Otherwise, fail because we
    // cannot determine a category.
    //
    // If we are able to determine a type category, also notice whether any
    // of the candidates takes a preferred datatype within the category.
    //
    // Having completed this examination, remove candidates that accept the
    // wrong category at any unknown position. Also, if at least one
    // candidate accepted a preferred type at a position, remove candidates
    // that accept non-preferred types. If just one candidate remains, return
    // that one. However, if this rule turns out to reject all candidates,
    // keep them all instead.
    let mut slot_category = slot_category;
    let mut slot_has_preferred_type = vec![false; nargs];
    let mut resolved_unknowns = false;
    for i in 0..nargs {
        if input_base_typeids[i] != UNKNOWNOID {
            continue;
        }
        resolved_unknowns = true; // assume we can do it
        slot_category[i] = '\0'; // TYPCATEGORY_INVALID
        slot_has_preferred_type[i] = false;
        let mut have_conflict = false;
        for c in &candidates {
            let (current_category, current_is_preferred) = type_category_preferred(c.args[i]);
            if slot_category[i] == '\0' {
                // first candidate
                slot_category[i] = current_category;
                slot_has_preferred_type[i] = current_is_preferred;
            } else if current_category == slot_category[i] {
                // more candidates in same category
                slot_has_preferred_type[i] |= current_is_preferred;
            } else if current_category == TYPCATEGORY_STRING {
                // category conflict! STRING always wins
                slot_category[i] = current_category;
                slot_has_preferred_type[i] = current_is_preferred;
            } else {
                // remember conflict, but keep going (might find STRING)
                have_conflict = true;
            }
        }
        if have_conflict && slot_category[i] != TYPCATEGORY_STRING {
            // failed to resolve category conflict at this position
            resolved_unknowns = false;
            break;
        }
    }

    let mut candidates = candidates;
    if resolved_unknowns {
        // strip non-matching candidates
        let kept: Vec<FuncCandidate> = candidates
            .iter()
            .filter(|c| {
                (0..nargs).all(|i| {
                    if input_base_typeids[i] != UNKNOWNOID {
                        return true;
                    }
                    let (current_category, current_is_preferred) = type_category_preferred(c.args[i]);
                    current_category == slot_category[i] && !(slot_has_preferred_type[i] && !current_is_preferred)
                })
            })
            .cloned()
            .collect();
        // if we found any matches, restrict our attention to those
        if !kept.is_empty() {
            candidates = kept;
        }
        if candidates.len() == 1 {
            return candidates.into_iter().next();
        }
    }

    // Last gasp: if there are both known- and unknown-type inputs, and all
    // the known types are the same, assume the unknown inputs are also that
    // type, and see if that gives us a unique match. If so, use that match.
    //
    // NOTE: for a binary operator with one unknown and one non-unknown input,
    // we already tried this heuristic in binary_oper_exact(). However, that
    // code only finds exact matches, whereas here we will handle matches
    // that involve coercion, polymorphic type resolution, etc.
    if nunknowns < nargs {
        let mut known_type = UNKNOWNOID;
        for &t in &input_base_typeids {
            if t == UNKNOWNOID {
                continue;
            }
            if known_type == UNKNOWNOID {
                // first known arg?
                known_type = t;
            } else if known_type != t {
                // oops, not all match
                known_type = UNKNOWNOID;
                break;
            }
        }
        if known_type != UNKNOWNOID {
            // okay, just one known type, apply the heuristic
            for t in input_base_typeids.iter_mut() {
                *t = known_type;
            }
            let mut found: Option<&FuncCandidate> = None;
            for c in &candidates {
                if can_coerce_types(&input_base_typeids, &c.args, CoercionContext::Implicit) {
                    if found.is_some() {
                        return None; // not unique, give up
                    }
                    found = Some(c);
                }
            }
            // successfully identified a unique match
            return found.cloned();
        }
    }

    None // failed to select a best candidate
}

/// FuncNameAsType(): the type a function name names, if the call could be
/// a cast to it (built-in, non-composite types only).
fn func_name_as_type(funcname: &str) -> u32 {
    let (schema, name) = deconstruct_qualified_name(funcname);
    if schema.is_some_and(|s| s != "pg_catalog") {
        return 0;
    }
    match type_named(name) {
        Some(t) if t.typtype != 'c' && t.typtype != 'p' => t.oid,
        _ => 0,
    }
}

/// func_get_detail(): find the named function with these argument types.
///
/// `is_unknown_const` tells whether the single argument is an untyped
/// literal (an unknown-type Const), which is always treated as a cast when
/// the name is a type name.
pub fn func_get_detail(
    funcname: &str,
    argtypes: &[u32],
    is_unknown_const: bool,
    expand_variadic: bool,
    expand_defaults: bool,
) -> Result<FuncDetail, PgError> {
    func_get_detail_named(funcname, argtypes, &[], is_unknown_const, expand_variadic, expand_defaults)
}

/// The same for a call whose last arguments have these names
pub fn func_get_detail_named(
    funcname: &str,
    argtypes: &[u32],
    argnames: &[String],
    is_unknown_const: bool,
    expand_variadic: bool,
    expand_defaults: bool,
) -> Result<FuncDetail, PgError> {
    let nargs = argtypes.len();
    // get list of possible candidates from namespace search
    let (raw_candidates, fgc_flags) = funcname_get_candidates(funcname, nargs, argnames, expand_variadic, expand_defaults)?;

    // quickly check if there is an exact match to the input datatypes (there
    // can be only one)
    let mut best: Option<FuncCandidate> = raw_candidates.iter().find(|c| nargs == 0 || c.args[..nargs] == *argtypes).cloned();

    if best.is_none() {
        // If we didn't find an exact match, next consider the possibility
        // that this is really a type-coercion request: a single-argument
        // function call where the function name is a type name. If so, and
        // if the coercion path is RELABELTYPE or COERCEVIAIO, then go ahead
        // and treat the "function call" as a coercion.
        //
        // This interpretation needs to be given higher priority than
        // interpretations involving a type coercion followed by a function
        // call, otherwise we can produce surprising results. For example, we
        // want "text(varchar)" to be interpreted as a simple coercion, not as
        // "text(name(varchar))" which the code below this point is entirely
        // capable of selecting.
        //
        // We also treat a coercion of a previously-unknown-type literal
        // constant to a specific type this way.
        //
        // The reason we reject COERCION_PATH_FUNC here is that we expect the
        // cast implementation function to be named after the target type.
        // Thus the function will be found by normal lookup if appropriate.
        if nargs == 1 && argnames.is_empty() {
            let target = func_name_as_type(funcname);
            if target != 0 {
                let source = argtypes[0];
                let iscoercion = if source == UNKNOWNOID && is_unknown_const {
                    // always treat typename('literal') as coercion
                    true
                } else {
                    match find_coercion_pathway(target, source, CoercionContext::Explicit) {
                        CoercionPath::RelabelType => true,
                        CoercionPath::CoerceViaIo => {
                            // a record or composite input to a string type is
                            // not a coercion
                            !((source == RECORDOID || type_row(source).is_some_and(|t| t.typtype == 'c'))
                                && type_category(target) == TYPCATEGORY_STRING)
                        }
                        _ => false,
                    }
                };
                if iscoercion {
                    // Treat it as a type coercion
                    return Ok(FuncDetail::Coercion { target });
                }
            }
        }

        // didn't find an exact match, so now try to match up candidates...
        if !raw_candidates.is_empty() {
            let current = func_match_argtypes(argtypes, &raw_candidates);
            // one match only? then run with it...
            if current.len() == 1 {
                best = current.into_iter().next();
            } else if current.len() > 1 {
                // multiple candidates? then better decide or throw an error...
                best = func_select_candidate(argtypes, current);
                // If we were able to choose a best candidate, we're done.
                // Otherwise, ambiguous function call.
                if best.is_none() {
                    return Ok(FuncDetail::Multiple);
                }
            }
        }
    }

    let Some(best) = best else {
        return Ok(FuncDetail::NotFound { fgc_flags });
    };
    // If processing named args or expanding variadics or defaults, the "best
    // candidate" might represent multiple equivalently good functions; treat
    // this case as ambiguous.
    if best.oid == 0 {
        return Ok(FuncDetail::Multiple);
    }
    let proc = proc_row(best.oid).expect("candidate from pg_proc");
    // If there are default arguments, we have to include their types in
    // the true_typeids array, and return the last ndargs of the defaults.
    let argdefaults = if best.ndargs > 0 && best.argnumbers.is_none() {
        if best.ndargs > proc.nargdefaults as usize {
            return Err(PgError::new(code::INTERNAL_ERROR, "not enough default arguments"));
        }
        // (those of a user's function are expressions: functions.rs)
        proc.defaults.len().checked_sub(best.ndargs).map(|n| proc.defaults[n..].to_vec()).unwrap_or_default()
    } else {
        Vec::new()
    };
    Ok(FuncDetail::Found(FuncMatch {
        proc,
        true_typeids: best.args.clone(),
        nvargs: best.nvargs,
        vatype: if best.nvargs > 0 { proc.variadic } else { 0 },
        argdefaults,
        argnumbers: best.argnumbers.clone(),
    }))
}

/// func_signature_string(): "name(type, type)" for error messages.
pub fn func_signature_string(funcname: &str, argtypes: &[u32]) -> String {
    func_signature_string_named(funcname, argtypes, &[])
}

fn func_signature_string_named(funcname: &str, argtypes: &[u32], argnames: &[String]) -> String {
    let numposargs = argtypes.len() - argnames.len();
    let args: Vec<String> = argtypes
        .iter()
        .enumerate()
        .map(|(i, t)| if i >= numposargs { format!("{} => {}", argnames[i - numposargs], format_type_be(*t)) } else { format_type_be(*t) })
        .collect();
    format!("{funcname}({})", args.join(", "))
}

/// The ereport() calls of ParseFuncOrColumn for a function that could not
/// be resolved, with func_lookup_failure_details().
pub fn func_lookup_error(funcname: &str, argtypes: &[u32], detail: &FuncDetail) -> PgError {
    routine_lookup_error("function", funcname, argtypes, &[], detail)
}

/// The same for a function or a procedure, called with these names
pub fn routine_lookup_error(what: &str, funcname: &str, argtypes: &[u32], argnames: &[String], detail: &FuncDetail) -> PgError {
    let sig = func_signature_string_named(funcname, argtypes, argnames);
    match detail {
        FuncDetail::Multiple => PgError::new(code::AMBIGUOUS_FUNCTION, format!("{what} {sig} is not unique"))
            .with_detail(format!("Could not choose a best candidate {what}."))
            .with_hint("You might need to add explicit type casts."),
        FuncDetail::NotFound { fgc_flags } => {
            let e = PgError::new(code::UNDEFINED_FUNCTION, format!("{what} {sig} does not exist"));
            func_lookup_failure_details(e, *fgc_flags, what, !argnames.is_empty())
        }
        _ => PgError::new(code::INTERNAL_ERROR, "function lookup did not fail"),
    }
}

/// func_lookup_failure_details()
fn func_lookup_failure_details(e: PgError, fgc_flags: u32, what: &str, named: bool) -> PgError {
    // If not FGC_NAME_VISIBLE, we shouldn't raise the question of whether
    // the arguments are wrong. If the function name was not
    // schema-qualified, it's helpful to distinguish between
    // doesn't-exist-anywhere and not-in-search-path; but if it was, there's
    // really nothing to add to the basic message.
    if fgc_flags & FGC_NAME_VISIBLE == 0 {
        if fgc_flags & FGC_SCHEMA_GIVEN != 0 {
            return e; // schema-qualified name
        } else if fgc_flags & FGC_NAME_EXISTS == 0 {
            return e.with_detail(format!("There is no {what} of that name."));
        } else {
            return e.with_detail(format!("A {what} of that name exists, but it is not in the search_path."));
        }
    }
    // Next, complain if nothing had the right number of arguments.
    if fgc_flags & FGC_ARGCOUNT_MATCH == 0 {
        return e.with_detail(format!("No {what} of that name accepts the given number of arguments."));
    }
    // If there are argnames, and we failed to match them, again we should
    // mention that and not bring up argument types.
    if named && fgc_flags & FGC_ARGNAMES_MATCH == 0 {
        return e.with_detail(format!("No {what} of that name accepts the given argument names."));
    }
    if named && fgc_flags & FGC_ARGNAMES_NONDUP == 0 {
        return e.with_detail("In the closest available match, an argument was specified both positionally and by name.");
    }
    if named && fgc_flags & FGC_ARGNAMES_ALL == 0 {
        return e.with_detail("In the closest available match, not all required arguments were supplied.");
    }
    if named && fgc_flags & FGC_ARGNAMES_VALID == 0 {
        return e.with_hint("This call would be correct if the variadic array were labeled VARIADIC and placed last.");
    }
    if fgc_flags & FGC_VARIADIC_FAIL != 0 {
        return e.with_hint("The VARIADIC parameter must be placed last, even when using argument names.");
    }
    // Otherwise, the problem must be incorrect argument types.
    e.with_detail(format!("No {what} of that name accepts the given argument types.")).with_hint("You might need to add explicit type casts.")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn found(name: &str, args: &[u32]) -> &'static PgProc {
        match func_get_detail(name, args, false, true, true).unwrap() {
            FuncDetail::Found(m) => m.proc,
            d => panic!("{name}: {d:?}"),
        }
    }

    #[test]
    fn resolves_like_postgres() {
        // exact
        assert_eq!(found("abs", &[23]).src, "int4abs");
        // implicit coercion int2 -> int4 preferred? abs(int2) exists
        assert_eq!(found("abs", &[21]).src, "int2abs");
        // unknown resolves through the preferred type of the category
        assert_eq!(found("abs", &[UNKNOWNOID]).src, "float8abs");
        // length(unknown) prefers text in the string category
        assert_eq!(found("length", &[UNKNOWNOID]).src, "textlen");
        // round(int4) -> round(numeric)? int4 -> numeric and float8 both
        // implicit; float8 is preferred in the numeric category
        assert_eq!(found("round", &[23]).src, "dround");
        // variadic: concat(any...)
        assert_eq!(found("concat", &[23, 25, 16]).name, "concat");
        // defaults: is_normalized(text) uses the default form
        match func_get_detail("is_normalized", &[25], false, true, true).unwrap() {
            FuncDetail::Found(m) => assert_eq!(m.argdefaults, vec![Some("NFC")]),
            d => panic!("{d:?}"),
        }
        // a type name with an I/O or binary path is a cast
        assert!(matches!(func_get_detail("text", &[1043], false, true, true).unwrap(), FuncDetail::Coercion { target: 25 }));
        assert!(matches!(func_get_detail("nosuchfn", &[23], false, true, true).unwrap(), FuncDetail::NotFound { .. }));
    }
}
