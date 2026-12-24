//! Port of the function and operator candidate searches of
//! src/backend/catalog/namespace.c (PostgreSQL 19.0): FuncnameGetCandidates,
//! OpernameGetOprid, OpernameGetCandidates.
//!
//! Portions Copyright (c) 1996-2026, PostgreSQL Global Development Group
//! Portions Copyright (c) 1994, Regents of the University of California
//!
//! All built-in functions and operators live in pg_catalog. A name without
//! a schema stands for a function there or, as in stored definitions, in
//! public; one that names.rs marks with no schema is looked for along the
//! search path.

use super::*;
use crate::error::PgError;

// fgc_flags bits (namespace.h)
pub const FGC_SCHEMA_GIVEN: u32 = 0x0001;
pub const FGC_SCHEMA_EXISTS: u32 = 0x0002;
pub const FGC_NAME_EXISTS: u32 = 0x0004;
pub const FGC_NAME_VISIBLE: u32 = 0x0008;
pub const FGC_ARGCOUNT_MATCH: u32 = 0x0010;
pub const FGC_ARGNAMES_MATCH: u32 = 0x0020;
pub const FGC_ARGNAMES_NONDUP: u32 = 0x0040;
pub const FGC_ARGNAMES_ALL: u32 = 0x0080;
pub const FGC_ARGNAMES_VALID: u32 = 0x0100;
pub const FGC_VARIADIC_FAIL: u32 = 0x0200;

/// One entry of a FuncCandidateList (namespace.h).
#[derive(Debug, Clone)]
pub struct FuncCandidate {
    pub pathpos: i32,
    /// the function or operator; 0 when ambiguous
    pub oid: u32,
    pub nominalnargs: usize,
    /// effective number of arguments (variadic expansion included)
    pub nargs: usize,
    /// number of arguments collapsed into the variadic array
    pub nvargs: usize,
    /// number of defaulted arguments
    pub ndargs: usize,
    /// named notation: the function's parameter that each argument of the
    /// call is for, then those that take their default
    pub argnumbers: Option<Vec<usize>>,
    pub args: Vec<u32>,
}

/// A possibly schema-qualified name, split (DeconstructQualifiedName).
/// The schema is "" for a name to be found along the search path.
pub fn deconstruct_qualified_name(name: &str) -> (Option<&str>, &str) {
    crate::names::of_call(name)
}

/// LookupExplicitNamespace(missing_ok = false)
fn lookup_explicit_namespace(schema: &str) -> Result<(), PgError> {
    if crate::names::schema_exists(schema) { Ok(()) } else { Err(crate::names::no_schema(schema)) }
}

/// FuncnameGetCandidates(): the functions of a given name that could take
/// `nargs` arguments, with variadic arrays expanded and defaults applied as
/// requested. Also returns the fgc_flags describing how far the search got.
pub fn funcname_get_candidates(
    name: &str,
    nargs: usize,
    argnames: &[String],
    expand_variadic: bool,
    expand_defaults: bool,
) -> Result<(Vec<FuncCandidate>, u32), PgError> {
    let mut fgc_flags = 0;
    let (schemaname, funcname) = deconstruct_qualified_name(name);
    let own = crate::names::path();
    let path = if schemaname == Some(crate::names::NOWHERE) { Some(crate::names::path()) } else { None };
    let namespace_id = match schemaname.filter(|_| path.is_none()) {
        Some(s) => {
            fgc_flags |= FGC_SCHEMA_GIVEN; // report that a schema is given
            lookup_explicit_namespace(s)?;
            fgc_flags |= FGC_SCHEMA_EXISTS; // report that the schema exists
            Some(if s == crate::names::TEMP { own.temp.as_str() } else { s })
        }
        None => None,
    };

    // the list is built by prepending, as in the C code
    let mut result: Vec<FuncCandidate> = Vec::new();
    let mut any_special = false;
    for proc in procs_named(funcname) {
        let pronargs = proc.args.len();
        fgc_flags |= FGC_NAME_EXISTS; // the name is present in pg_proc

        // consider only procs in specified namespace, or in the search path
        let user = proc.oid >= FIRST_NORMAL_OID;
        let namespace = if user { proc_schema(proc.oid) } else { "pg_catalog".to_string() };
        if namespace_id.is_some_and(|ns| ns != namespace) {
            continue;
        }
        let pathpos = match &path {
            // pg_catalog comes before the schema at its place
            Some(p) if !user => 2 * p.system as i32,
            // (functions in the temporary schema need its name)
            Some(p) => match p.schemas.iter().position(|s| *s == namespace && *s != p.temp) {
                Some(i) => 2 * i as i32 + 1,
                None => continue,
            },
            None if namespace_id.is_none() && user && namespace != "public" => continue,
            None => user as i32,
        };
        fgc_flags |= FGC_NAME_VISIBLE; // routine is in the right schema

        if !argnames.is_empty() {
            // call uses named or mixed notation: a variadic function can
            // match only if expand_variadic is off (the VARIADIC keyword)
            if proc.variadic != 0 && expand_variadic {
                fgc_flags |= FGC_VARIADIC_FAIL;
                continue;
            }
            // check argument count
            if nargs > pronargs {
                continue; // too many
            }
            fgc_flags |= FGC_ARGCOUNT_MATCH;
            // check for name matches; if ok, the actual type matches come later
            let Some(argnumbers) = match_named_call(proc, nargs, argnames, &mut fgc_flags) else { continue };
            if proc.variadic != 0 && argnumbers[nargs - 1] != pronargs - 1 {
                continue; // the VARIADIC argument has to be the last parameter
            }
            fgc_flags |= FGC_ARGNAMES_VALID;
            any_special = true;
            let args = argnumbers.iter().map(|&k| proc.args[k]).collect();
            let new = FuncCandidate { pathpos, oid: proc.oid, nominalnargs: pronargs, nargs: pronargs, nvargs: 0, ndargs: pronargs - nargs, argnumbers: Some(argnumbers), args };
            add_candidate(&mut result, new, false, any_special || namespace_id.is_none());
            continue;
        }

        // check if function is variadic, and get variadic element type if so;
        // if expand_variadic is false, we should just ignore variadic-ness
        let (variadic, va_elem_type) = if pronargs <= nargs && expand_variadic {
            let v = proc.variadic;
            any_special |= v != 0;
            (v != 0, v)
        } else {
            (false, 0)
        };

        // check if function can match by using parameter defaults
        let use_defaults = if pronargs > nargs && expand_defaults {
            // ignore if not enough default expressions
            if nargs + (proc.nargdefaults as usize) < pronargs {
                continue;
            }
            any_special = true;
            true
        } else {
            false
        };

        // ignore if it doesn't match requested argument count
        if pronargs != nargs && !variadic && !use_defaults {
            continue;
        }
        // we found a routine with a suitable number of arguments
        fgc_flags |= FGC_ARGCOUNT_MATCH;

        // the effective argument list, so we can compare it to earlier results
        let effective_nargs = pronargs.max(nargs);
        let mut args = proc.args.to_vec();
        args.resize(effective_nargs, 0);
        let nvargs = if variadic {
            for a in args.iter_mut().take(effective_nargs).skip(pronargs - 1) {
                *a = va_elem_type;
            }
            effective_nargs - pronargs + 1
        } else {
            0
        };
        let new = FuncCandidate {
            pathpos,
            oid: proc.oid,
            nominalnargs: pronargs,
            nargs: effective_nargs,
            nvargs,
            ndargs: if use_defaults { pronargs - nargs } else { 0 },
            argnumbers: None,
            args,
        };

        add_candidate(&mut result, new, variadic, any_special || namespace_id.is_none());
    }
    Ok((result, fgc_flags))
}

/// What stands between the schemas that an operator in a stored definition
/// is looked for in
pub const EITHER: char = '\u{1f}';

/// The name of an operator, the schemas to look for it in, one after the
/// other, and whether it was written with one
fn operator_places(name: &str) -> (Vec<String>, &str, bool) {
    let path = crate::names::path();
    let (schema, op) = match (crate::names::explicit(name), name.strip_prefix("pg_catalog.")) {
        (Some(s), _) => (Some(s), crate::names::bare(name)),
        (_, Some(o)) => (Some("pg_catalog"), o),
        _ => (None, name),
    };
    match schema {
        Some(s) if s == crate::names::TEMP => (vec![path.temp.clone()], op, true),
        Some(s) => (s.split(EITHER).map(String::from).collect(), op, !s.contains(EITHER)),
        None => {
            let mut v = path.schemas.clone();
            v.insert(path.system.min(v.len()), "pg_catalog".into());
            // the temporary schema is only searched if it is named
            v.retain(|s| path.temp.is_empty() || *s != path.temp);
            (v, op, false)
        }
    }
}

/// OpernameGetOprid(): the operator of exactly these input types, or 0.
/// Prefix operators have `oprleft` 0.
pub fn opername_get_oprid(name: &str, oprleft: u32, oprright: u32) -> u32 {
    let (places, op, _) = operator_places(name);
    let hits: Vec<_> = operators_named(op).into_iter().filter(|o| o.left == oprleft && o.right == oprright).collect();
    match hits.as_slice() {
        [] => 0,
        // (by far the most of them)
        [o] if o.oid < FIRST_NORMAL_OID => if places.iter().any(|p| p == "pg_catalog") { o.oid } else { 0 },
        _ => places.iter().find_map(|p| hits.iter().find(|o| oper_schema(o.oid) == *p)).map_or(0, |o| o.oid),
    }
}

/// OpernameGetCandidates(): the operators of a name and kind ('b' binary,
/// 'l' prefix, '\0' either). Candidates have two argument types (left 0 for
/// prefix).
pub fn opername_get_candidates(name: &str, oprkind: char) -> Result<(Vec<FuncCandidate>, u32), PgError> {
    let mut fgc_flags = 0;
    let (places, op, given) = operator_places(name);
    if given {
        fgc_flags |= FGC_SCHEMA_GIVEN;
        lookup_explicit_namespace(&places[0])?;
        fgc_flags |= FGC_SCHEMA_EXISTS;
    }
    let mut result: Vec<FuncCandidate> = Vec::new();
    for o in operators_named(op) {
        if oprkind != '\0' && o.kind != oprkind {
            continue;
        }
        fgc_flags |= FGC_NAME_EXISTS; // the name is present in pg_operator
        let schema = oper_schema(o.oid);
        let Some(pathpos) = places.iter().position(|p| *p == schema) else { continue };
        fgc_flags |= FGC_NAME_VISIBLE; // operator is in the right schema
        // does it have the same arguments as something we already accepted?
        // the one that comes first in the path hides the other
        if let Some(prev) = result.iter_mut().find(|p| p.args == [o.left, o.right]) {
            if (pathpos as i32) < prev.pathpos {
                (prev.pathpos, prev.oid) = (pathpos as i32, o.oid);
            }
            continue;
        }
        result.insert(
            0,
            FuncCandidate { pathpos: pathpos as i32, oid: o.oid, nominalnargs: 2, nargs: 2, nvargs: 0, ndargs: 0, argnumbers: None, args: vec![o.left, o.right] },
        );
    }
    Ok((result, fgc_flags))
}

/// The part of FuncnameGetCandidates() that keeps one candidate for each
/// list of argument types
fn add_candidate(result: &mut Vec<FuncCandidate>, new: FuncCandidate, variadic: bool, collisions: bool) {
    // Does it have the same arguments as something we already accepted?
    // If so, decide what to do (the variadic and defaults cases are the
    // only ones that can collide among built-ins).
    if !result.is_empty() && (collisions) {
        let cmp_nargs = new.nargs - new.ndargs;
        let prev = result
            .iter()
            .position(|p| cmp_nargs == p.nargs - p.ndargs && new.args[..cmp_nargs] == p.args[..cmp_nargs]);
        if let Some(pi) = prev {
            let p = &result[pi];
            // We have a match with a previous result. Decide which one to
            // keep, or mark it ambiguous if we can't decide. The logic
            // here is preference > 0 means prefer the old result,
            // preference < 0 means prefer the new, preference = 0 means
            // ambiguous.
            let preference = if new.pathpos != p.pathpos {
                new.pathpos - p.pathpos
            } else if variadic && p.nvargs == 0 {
                // with variadic functions we could have, eg, foo(numeric)
                // and foo(variadic numeric[]) in the same namespace; if
                // so we prefer the non-variadic match on efficiency
                // grounds
                1
            } else if !variadic && p.nvargs > 0 {
                -1
            } else {
                // we can't decide; this can happen with default
                // arguments, eg foo(int, int default 0) and foo(int)
                0
            };
            if preference > 0 {
                // keep previous result
                return;
            } else if preference < 0 {
                // remove previous result from the list
                result.remove(pi);
            } else {
                // mark old result as ambiguous, discard new
                result[pi].oid = 0;
                return;
            }
        }
    }
    // okay to add it to result list
    result.insert(0, new);
}

/// MatchNamedCall(): given that the call has the argument names, the
/// parameter each argument is for, followed by the parameters that take
/// their default
fn match_named_call(proc: &PgProc, nargs: usize, argnames: &[String], fgc_flags: &mut u32) -> Option<Vec<usize>> {
    let names = proc_argnames(proc.oid)?;
    let pronargs = proc.args.len();
    let numposargs = nargs - argnames.len();
    let mut argnumbers: Vec<usize> = (0..numposargs).collect();
    let mut given = vec![false; pronargs];
    given[..numposargs].fill(true);
    let mut filled_twice = false;
    for a in argnames {
        // if name isn't in proargnames, fail
        let pp = names.iter().position(|n| n == a)?;
        // note if argname matches a positional argument
        filled_twice |= std::mem::replace(&mut given[pp], true);
        argnumbers.push(pp);
    }
    // the function did match all the supplied argnames
    *fgc_flags |= FGC_ARGNAMES_MATCH;
    // ... however, some of them might have been placed wrong
    if filled_twice {
        return None;
    }
    *fgc_flags |= FGC_ARGNAMES_NONDUP;
    // check for default arguments
    let first_with_default = pronargs - proc.nargdefaults as usize;
    for (pp, given) in given.iter().enumerate().skip(numposargs) {
        if *given {
            continue;
        }
        if pp < first_with_default {
            return None;
        }
        argnumbers.push(pp);
    }
    *fgc_flags |= FGC_ARGNAMES_ALL;
    Some(argnumbers)
}
