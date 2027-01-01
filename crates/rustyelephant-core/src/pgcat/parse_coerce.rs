//! Port of src/backend/parser/parse_coerce.c (PostgreSQL 19.0): deciding
//! whether and how one type can be coerced to another, and choosing the
//! common type of a set of expressions.
//!
//! Portions Copyright (c) 1996-2026, PostgreSQL Global Development Group
//! Portions Copyright (c) 1994, Regents of the University of California
//!
//! Composite-type inheritance and typed tables are not ported;
//! rustyelephant has none of those objects.

use super::*;
use crate::error::{PgError, code};

/// CoercionContext (primnodes.h). The order matters: a cast is usable when
/// the context is at least the cast's castcontext.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum CoercionContext {
    Implicit,
    Assignment,
    Plpgsql,
    Explicit,
}

/// CoercionPathType (parse_coerce.h)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CoercionPath {
    None,
    /// apply the cast function
    Func(u32),
    /// binary-compatible, no function
    RelabelType,
    /// element-wise array coercion
    ArrayCoerce,
    /// through the output and input functions
    CoerceViaIo,
}

pub const TYPCATEGORY_STRING: char = 'S';

/// IsPolymorphicType() (pg_type.h)
pub fn is_polymorphic_type(oid: u32) -> bool {
    matches!(
        oid,
        2283 | 2277 | 2776 | 3500 | 3831 | 4537 // anyelement, anyarray, anynonarray, anyenum, anyrange, anymultirange
            | 5077 | 5078 | 5079 | 5080 | 4538 // anycompatible, ...array, ...nonarray, ...range, ...multirange
    )
}

/// TypeCategory()
pub fn type_category(oid: u32) -> char {
    type_category_preferred(oid).0
}

/// IsPreferredType(): `category` '\0' means any category.
pub fn is_preferred_type(category: char, oid: u32) -> bool {
    let (c, p) = type_category_preferred(oid);
    if category == c || category == '\0' { p } else { false }
}

/// can_coerce_type() for a single argument.
pub fn can_coerce_type(input: u32, target: u32, ccontext: CoercionContext) -> bool {
    can_coerce_types(&[input], &[target], ccontext)
}

/// ISCOMPLEX(): a composite (row) type
fn is_complex(oid: u32) -> bool {
    type_row(crate::pgtype::base_oid(oid)).is_some_and(|t| t.typtype == 'c')
}

/// can_coerce_type(): can each input type be coerced to the matching
/// target type in this context?
pub fn can_coerce_types(inputs: &[u32], targets: &[u32], ccontext: CoercionContext) -> bool {
    let mut have_generics = false;
    for (&input, &target) in inputs.iter().zip(targets) {
        // no problem if same type
        if input == target {
            continue;
        }
        // reject all cases of casting something else to/from "internal"
        if input == INTERNALOID || target == INTERNALOID {
            return false;
        }
        // accept if target is ANY
        if target == ANYOID {
            continue;
        }
        // accept if target is polymorphic, for now
        if is_polymorphic_type(target) {
            have_generics = true; // do more checking later
            continue;
        }
        // if input is an untyped string constant, assume we can convert it to anything
        if input == UNKNOWNOID {
            continue;
        }
        // if pg_cast shows that we can coerce, accept
        if find_coercion_pathway(target, input, ccontext) != CoercionPath::None {
            continue;
        }
        // RECORD to a composite type, a composite type to RECORD
        if (input == RECORDOID && is_complex(target)) || (target == RECORDOID && is_complex(input)) {
            continue;
        }
        // a composite array type to record[]
        if target == RECORDARRAYOID && get_element_type(input) != 0 && is_complex(get_element_type(input)) {
            continue;
        }
        // input is a class type that inherits from the target, or is the row
        // type of a typed table
        if crate::pgtype::is_row_of(crate::pgtype::base_oid(input), target) {
            continue;
        }
        return false;
    }
    // if we found any generic argument types, cross-check them
    if have_generics && !check_generic_type_consistency(inputs, targets) {
        return false;
    }
    true
}

/// type_is_array_domain(): an array type, or a domain over one
fn type_is_array(oid: u32) -> bool {
    get_base_element_type(oid) != 0
}

/// get_base_element_type()
pub fn get_base_element_type(oid: u32) -> u32 {
    get_element_type(crate::pgtype::base_oid(oid))
}

/// verify_common_type_from_oids()
fn verify_common_type_from_oids(common: u32, types: &[u32]) -> bool {
    types.iter().all(|t| can_coerce_type(*t, common, CoercionContext::Implicit))
}

/// check_generic_type_consistency(): are the actual argument types
/// consistent with the polymorphic declared ones?
pub fn check_generic_type_consistency(actual: &[u32], declared: &[u32]) -> bool {
    let mut elem_typeid = 0;
    let mut array_typeid = 0;
    let mut range_typeid = 0;
    let mut multirange_typeid = 0;
    let mut anycompatible_range_typeid = 0;
    let mut anycompatible_range_typelem = 0;
    let mut anycompatible_multirange_typeid = 0;
    let mut anycompatible_multirange_typelem = 0;
    let mut have_anynonarray = false;
    let mut have_anyenum = false;
    let mut have_anycompatible_nonarray = false;
    let mut anycompatible_actual_types: Vec<u32> = Vec::new();

    // loop through the arguments to see if we have any that are polymorphic;
    // if so, require the actual types to be consistent
    for (&actual_type, &decl_type) in actual.iter().zip(declared) {
        if decl_type == ANYELEMENTOID || decl_type == ANYNONARRAYOID || decl_type == ANYENUMOID {
            if decl_type == ANYNONARRAYOID {
                have_anynonarray = true;
            } else if decl_type == ANYENUMOID {
                have_anyenum = true;
            }
            if actual_type == UNKNOWNOID {
                continue;
            }
            if elem_typeid != 0 && actual_type != elem_typeid {
                return false;
            }
            elem_typeid = actual_type;
        } else if decl_type == ANYARRAYOID {
            if actual_type == UNKNOWNOID {
                continue;
            }
            let actual_type = crate::pgtype::base_oid(actual_type);
            if array_typeid != 0 && actual_type != array_typeid {
                return false;
            }
            array_typeid = crate::pgtype::base_oid(actual_type); // flatten domains
        } else if decl_type == ANYRANGEOID {
            if actual_type == UNKNOWNOID {
                continue;
            }
            let actual_type = crate::pgtype::base_oid(actual_type); // flatten domains
            if range_typeid != 0 && actual_type != range_typeid {
                return false;
            }
            range_typeid = actual_type;
        } else if decl_type == ANYMULTIRANGEOID {
            if actual_type == UNKNOWNOID {
                continue;
            }
            let actual_type = crate::pgtype::base_oid(actual_type); // flatten domains
            if multirange_typeid != 0 && actual_type != multirange_typeid {
                return false;
            }
            multirange_typeid = actual_type;
        } else if decl_type == ANYCOMPATIBLEOID || decl_type == ANYCOMPATIBLENONARRAYOID {
            if decl_type == ANYCOMPATIBLENONARRAYOID {
                have_anycompatible_nonarray = true;
            }
            if actual_type == UNKNOWNOID {
                continue;
            }
            // collect the actual types of non-unknown COMPATIBLE args
            anycompatible_actual_types.push(actual_type);
        } else if decl_type == ANYCOMPATIBLEARRAYOID {
            if actual_type == UNKNOWNOID {
                continue;
            }
            let elem_type = get_base_element_type(actual_type);
            if elem_type == 0 {
                return false; // not an array
            }
            // collect the element type for common-supertype choice
            anycompatible_actual_types.push(elem_type);
        } else if decl_type == ANYCOMPATIBLERANGEOID {
            if actual_type == UNKNOWNOID {
                continue;
            }
            let actual_type = crate::pgtype::base_oid(actual_type); // flatten domains
            if anycompatible_range_typeid != 0 {
                // all ANYCOMPATIBLERANGE arguments must be the same type
                if anycompatible_range_typeid != actual_type {
                    return false;
                }
            } else {
                anycompatible_range_typeid = actual_type;
                anycompatible_range_typelem = get_range_subtype(actual_type);
                if anycompatible_range_typelem == 0 {
                    return false; // not a range type
                }
                // collect the subtype for common-supertype choice
                anycompatible_actual_types.push(anycompatible_range_typelem);
            }
        } else if decl_type == ANYCOMPATIBLEMULTIRANGEOID {
            if actual_type == UNKNOWNOID {
                continue;
            }
            let actual_type = crate::pgtype::base_oid(actual_type); // flatten domains
            if anycompatible_multirange_typeid != 0 {
                // all ANYCOMPATIBLEMULTIRANGE arguments must be the same type
                if anycompatible_multirange_typeid != actual_type {
                    return false;
                }
            } else {
                anycompatible_multirange_typeid = actual_type;
                anycompatible_multirange_typelem = get_multirange_range(actual_type);
                if anycompatible_multirange_typelem == 0 {
                    return false; // not a multirange type
                }
                // we'll consider the subtype below
            }
        }
    }

    // get the element type based on the array type, if we have one
    if array_typeid != 0 {
        if array_typeid == ANYARRAYOID {
            // special case for matching ANYARRAY input to an ANYARRAY
            // argument: allow it for now; enforce_generic_type_consistency()
            // might complain later
        } else {
            let array_typelem = get_element_type(array_typeid);
            if array_typelem == 0 {
                return false; // should be an array, but isn't
            }
            if elem_typeid == 0 {
                // if we don't have an element type yet, use the one we just got
                elem_typeid = array_typelem;
            } else if array_typelem != elem_typeid {
                // otherwise, they better match
                return false;
            }
        }
    }

    // deduce range type from multirange type, or check that they agree
    if multirange_typeid != 0 {
        let multirange_typelem = get_multirange_range(multirange_typeid);
        if multirange_typelem == 0 {
            return false; // should be a multirange, but isn't
        }
        if range_typeid == 0 {
            // if we don't have a range type yet, use the one we just got
            range_typeid = multirange_typelem;
        } else if multirange_typelem != range_typeid {
            // otherwise, they better match
            return false;
        }
    }

    // get the element type based on the range type, if we have one
    if range_typeid != 0 {
        let range_typelem = get_range_subtype(range_typeid);
        if range_typelem == 0 {
            return false; // should be a range, but isn't
        }
        if elem_typeid == 0 {
            elem_typeid = range_typelem;
        } else if range_typelem != elem_typeid {
            return false;
        }
    }

    if have_anynonarray && type_is_array(elem_typeid) {
        // require the element type to not be an array
        return false;
    }

    if have_anyenum && !type_is_enum(elem_typeid) {
        // require the element type to be an enum
        return false;
    }

    // deduce range type from multirange type, or check that they agree
    if anycompatible_multirange_typeid != 0 {
        if anycompatible_range_typeid != 0 {
            if anycompatible_multirange_typelem != anycompatible_range_typeid {
                return false;
            }
        } else {
            anycompatible_range_typeid = anycompatible_multirange_typelem;
            anycompatible_range_typelem = get_range_subtype(anycompatible_range_typeid);
            if anycompatible_range_typelem == 0 {
                return false; // not a range type
            }
            // collect the subtype for common-supertype choice
            anycompatible_actual_types.push(anycompatible_range_typelem);
        }
    }

    // check matching of ANYCOMPATIBLE-family arguments, if any
    if !anycompatible_actual_types.is_empty() {
        let Ok(anycompatible_typeid) = select_common_type_from_oids(&anycompatible_actual_types) else {
            return false; // there's definitely no common supertype
        };
        // we have to verify that the selected type actually works
        if !verify_common_type_from_oids(anycompatible_typeid, &anycompatible_actual_types) {
            return false;
        }
        if have_anycompatible_nonarray && type_is_array(anycompatible_typeid) {
            // require the anycompatible type to not be an array
            return false;
        }
        // the anycompatible type must exactly match the range element type,
        // if we were able to identify one
        if anycompatible_range_typelem != 0 && anycompatible_range_typelem != anycompatible_typeid {
            return false;
        }
    }

    // looks valid
    true
}

fn mismatch(msg: String) -> PgError {
    PgError::new(code::DATATYPE_MISMATCH, msg)
}

fn not_alike(family: &str, a: u32, b: u32) -> PgError {
    mismatch(format!("arguments declared \"{family}\" are not all alike"))
        .with_detail(format!("{} versus {}", format_type_be(a), format_type_be(b)))
}

fn not_consistent(a_decl: &str, b_decl: &str, a: u32, b: u32) -> PgError {
    mismatch(format!("argument declared {a_decl} is not consistent with argument declared {b_decl}"))
        .with_detail(format!("{} versus {}", format_type_be(a), format_type_be(b)))
}

fn cannot_determine(family: &str) -> PgError {
    mismatch(format!("could not determine polymorphic type {family} because input has type unknown"))
}

fn no_array_type(elem: u32) -> PgError {
    PgError::new(code::UNDEFINED_OBJECT, format!("could not find array type for data type {}", format_type_be(elem)))
}

/// enforce_generic_type_consistency(): resolve the actual result type of
/// a function with polymorphic arguments or result, and replace the
/// polymorphic entries of `declared` with the types the arguments must
/// be coerced to.
pub fn enforce_generic_type_consistency(actual: &[u32], declared: &mut [u32], rettype: u32, allow_poly: bool) -> Result<u32, PgError> {
    let mut have_poly_anycompatible = false;
    let mut have_poly_unknowns = false;
    let mut elem_typeid = 0;
    let mut array_typeid = 0;
    let mut range_typeid = 0;
    let mut multirange_typeid = 0;
    let mut anycompatible_typeid = 0;
    let mut anycompatible_array_typeid = 0;
    let mut anycompatible_range_typeid = 0;
    let mut anycompatible_range_typelem = 0;
    let mut anycompatible_multirange_typeid = 0;
    let mut anycompatible_multirange_typelem = 0;
    let mut have_anynonarray = rettype == ANYNONARRAYOID;
    let mut have_anyenum = rettype == ANYENUMOID;
    let have_anymultirange = rettype == ANYMULTIRANGEOID;
    let mut have_anycompatible_nonarray = rettype == ANYCOMPATIBLENONARRAYOID;
    let mut have_anycompatible_array = rettype == ANYCOMPATIBLEARRAYOID;
    let mut have_anycompatible_range = rettype == ANYCOMPATIBLERANGEOID;
    let mut have_anycompatible_multirange = rettype == ANYCOMPATIBLEMULTIRANGEOID;
    let mut n_poly_args = 0; // this counts all family-1 arguments
    let mut anycompatible_actual_types: Vec<u32> = Vec::new(); // only non-unknowns

    // loop through the arguments to see if we have any that are polymorphic;
    // if so, require the actual types to be consistent
    for (&actual_type, &decl_type) in actual.iter().zip(declared.iter()) {
        if decl_type == ANYELEMENTOID || decl_type == ANYNONARRAYOID || decl_type == ANYENUMOID {
            n_poly_args += 1;
            if decl_type == ANYNONARRAYOID {
                have_anynonarray = true;
            } else if decl_type == ANYENUMOID {
                have_anyenum = true;
            }
            if actual_type == UNKNOWNOID {
                have_poly_unknowns = true;
                continue;
            }
            if allow_poly && decl_type == actual_type {
                continue; // no new information here
            }
            if elem_typeid != 0 && actual_type != elem_typeid {
                return Err(not_alike("anyelement", elem_typeid, actual_type));
            }
            elem_typeid = actual_type;
        } else if decl_type == ANYARRAYOID {
            n_poly_args += 1;
            if actual_type == UNKNOWNOID {
                have_poly_unknowns = true;
                continue;
            }
            if allow_poly && decl_type == actual_type {
                continue;
            }
            let actual_type = crate::pgtype::base_oid(actual_type);
            if array_typeid != 0 && actual_type != array_typeid {
                return Err(not_alike("anyarray", array_typeid, actual_type));
            }
            array_typeid = crate::pgtype::base_oid(actual_type); // flatten domains
        } else if decl_type == ANYRANGEOID {
            n_poly_args += 1;
            if actual_type == UNKNOWNOID {
                have_poly_unknowns = true;
                continue;
            }
            if allow_poly && decl_type == actual_type {
                continue;
            }
            let actual_type = crate::pgtype::base_oid(actual_type); // flatten domains
            if range_typeid != 0 && actual_type != range_typeid {
                return Err(not_alike("anyrange", range_typeid, actual_type));
            }
            range_typeid = actual_type;
        } else if decl_type == ANYMULTIRANGEOID {
            n_poly_args += 1;
            if actual_type == UNKNOWNOID {
                have_poly_unknowns = true;
                continue;
            }
            if allow_poly && decl_type == actual_type {
                continue;
            }
            let actual_type = crate::pgtype::base_oid(actual_type); // flatten domains
            if multirange_typeid != 0 && actual_type != multirange_typeid {
                return Err(not_alike("anymultirange", multirange_typeid, actual_type));
            }
            multirange_typeid = actual_type;
        } else if decl_type == ANYCOMPATIBLEOID || decl_type == ANYCOMPATIBLENONARRAYOID {
            have_poly_anycompatible = true;
            if decl_type == ANYCOMPATIBLENONARRAYOID {
                have_anycompatible_nonarray = true;
            }
            if actual_type == UNKNOWNOID {
                continue;
            }
            if allow_poly && decl_type == actual_type {
                continue;
            }
            anycompatible_actual_types.push(actual_type);
        } else if decl_type == ANYCOMPATIBLEARRAYOID {
            have_poly_anycompatible = true;
            have_anycompatible_array = true;
            if actual_type == UNKNOWNOID {
                continue;
            }
            if allow_poly && decl_type == actual_type {
                continue;
            }
            let elem = get_base_element_type(actual_type);
            if elem == 0 {
                return Err(mismatch(format!(
                    "argument declared anycompatiblearray is not an array but type {}",
                    format_type_be(actual_type)
                )));
            }
            anycompatible_actual_types.push(elem);
        } else if decl_type == ANYCOMPATIBLERANGEOID {
            have_poly_anycompatible = true;
            have_anycompatible_range = true;
            if actual_type == UNKNOWNOID {
                continue;
            }
            if allow_poly && decl_type == actual_type {
                continue;
            }
            let actual_type = crate::pgtype::base_oid(actual_type); // flatten domains
            if anycompatible_range_typeid != 0 {
                if anycompatible_range_typeid != actual_type {
                    return Err(not_alike("anycompatiblerange", anycompatible_range_typeid, actual_type));
                }
            } else {
                anycompatible_range_typeid = actual_type;
                anycompatible_range_typelem = get_range_subtype(actual_type);
                if anycompatible_range_typelem == 0 {
                    return Err(mismatch(format!(
                        "argument declared anycompatiblerange is not a range type but type {}",
                        format_type_be(actual_type)
                    )));
                }
                anycompatible_actual_types.push(anycompatible_range_typelem);
            }
        } else if decl_type == ANYCOMPATIBLEMULTIRANGEOID {
            have_poly_anycompatible = true;
            have_anycompatible_multirange = true;
            if actual_type == UNKNOWNOID {
                continue;
            }
            if allow_poly && decl_type == actual_type {
                continue;
            }
            let actual_type = crate::pgtype::base_oid(actual_type); // flatten domains
            if anycompatible_multirange_typeid != 0 {
                if anycompatible_multirange_typeid != actual_type {
                    return Err(not_alike("anycompatiblemultirange", anycompatible_multirange_typeid, actual_type));
                }
            } else {
                anycompatible_multirange_typeid = actual_type;
                anycompatible_multirange_typelem = get_multirange_range(actual_type);
                if anycompatible_multirange_typelem == 0 {
                    return Err(mismatch(format!(
                        "argument declared anycompatiblemultirange is not a multirange type but type {}",
                        format_type_be(actual_type)
                    )));
                }
            }
        }
    }

    // fast track for the common case where there are no polymorphic arguments
    if n_poly_args == 0 && !have_poly_anycompatible {
        return Ok(rettype);
    }

    // check matching of family-1 polymorphic arguments, if any
    if n_poly_args > 0 {
        // get the element type based on the array type, if we have one
        if array_typeid != 0 {
            let array_typelem = if array_typeid == ANYARRAYOID {
                // special case for matching ANYARRAY input to an ANYARRAY
                // argument: allow it iff no other arguments are family-1
                // polymorphics and the result is not one either (if it is,
                // we can't determine its element type)
                if n_poly_args != 1 || (rettype != ANYARRAYOID && is_polymorphic_type_family1(rettype)) {
                    return Err(mismatch("cannot determine element type of \"anyarray\" argument".into()));
                }
                ANYELEMENTOID
            } else {
                let e = get_element_type(array_typeid);
                if e == 0 {
                    return Err(mismatch(format!(
                        "argument declared anyarray is not an array but type {}",
                        format_type_be(array_typeid)
                    )));
                }
                e
            };
            if elem_typeid == 0 {
                elem_typeid = array_typelem;
            } else if array_typelem != elem_typeid {
                return Err(not_consistent("anyarray", "anyelement", array_typeid, elem_typeid));
            }
        }

        // deduce range type from multirange type, or vice versa
        if multirange_typeid != 0 {
            let multirange_typelem = get_multirange_range(multirange_typeid);
            if multirange_typelem == 0 {
                return Err(mismatch(format!(
                    "argument declared anymultirange is not a multirange type but type {}",
                    format_type_be(multirange_typeid)
                )));
            }
            if range_typeid == 0 {
                range_typeid = multirange_typelem;
            } else if multirange_typelem != range_typeid {
                return Err(not_consistent("anymultirange", "anyrange", multirange_typeid, range_typeid));
            }
        } else if have_anymultirange && range_typeid != 0 {
            multirange_typeid = get_range_multirange(range_typeid);
            // we'll complain below if that didn't work
        }

        // get the element type based on the range type, if we have one
        if range_typeid != 0 {
            let range_typelem = get_range_subtype(range_typeid);
            if range_typelem == 0 {
                return Err(mismatch(format!(
                    "argument declared anyrange is not a range type but type {}",
                    format_type_be(range_typeid)
                )));
            }
            if elem_typeid == 0 {
                elem_typeid = range_typelem;
            } else if range_typelem != elem_typeid {
                return Err(not_consistent("anyrange", "anyelement", range_typeid, elem_typeid));
            }
        }

        if elem_typeid == 0 {
            if allow_poly {
                elem_typeid = ANYELEMENTOID;
                array_typeid = ANYARRAYOID;
                range_typeid = ANYRANGEOID;
                multirange_typeid = ANYMULTIRANGEOID;
            } else {
                // only way to get here is if all the family-1 polymorphic
                // arguments have UNKNOWN inputs
                return Err(mismatch("could not determine polymorphic type because input has type unknown".into()));
            }
        }

        if have_anynonarray && elem_typeid != ANYELEMENTOID && type_is_array(elem_typeid) {
            return Err(mismatch(format!(
                "type matched to anynonarray is an array type: {}",
                format_type_be(elem_typeid)
            )));
        }

        if have_anyenum && elem_typeid != ANYELEMENTOID && !type_is_enum(elem_typeid) {
            return Err(mismatch(format!(
                "type matched to anyenum is not an enum type: {}",
                format_type_be(elem_typeid)
            )));
        }
    }

    // check matching of family-2 polymorphic arguments, if any
    if have_poly_anycompatible {
        // deduce range type from multirange type, or vice versa
        if anycompatible_multirange_typeid != 0 {
            if anycompatible_range_typeid != 0 {
                if anycompatible_multirange_typelem != anycompatible_range_typeid {
                    return Err(not_consistent(
                        "anycompatiblemultirange",
                        "anycompatiblerange",
                        anycompatible_multirange_typeid,
                        anycompatible_range_typeid,
                    ));
                }
            } else {
                anycompatible_range_typeid = anycompatible_multirange_typelem;
                anycompatible_range_typelem = get_range_subtype(anycompatible_range_typeid);
                if anycompatible_range_typelem == 0 {
                    return Err(mismatch(format!(
                        "argument declared anycompatiblemultirange is not a multirange type but type {}",
                        format_type_be(anycompatible_multirange_typeid)
                    )));
                }
                // this enables element type matching check below
                have_anycompatible_range = true;
                // collect the subtype for common-supertype choice
                anycompatible_actual_types.push(anycompatible_range_typelem);
            }
        } else if have_anycompatible_multirange && anycompatible_range_typeid != 0 {
            anycompatible_multirange_typeid = get_range_multirange(anycompatible_range_typeid);
            // we'll complain below if that didn't work
        }

        if !anycompatible_actual_types.is_empty() {
            anycompatible_typeid = match select_common_type_from_oids(&anycompatible_actual_types) {
                Ok(t) => t,
                Err((a, b)) => {
                    return Err(mismatch(format!(
                        "argument types {} and {} cannot be matched",
                        format_type_be(a),
                        format_type_be(b)
                    )));
                }
            };
            if !verify_common_type_from_oids(anycompatible_typeid, &anycompatible_actual_types) {
                return Err(mismatch("arguments of anycompatible family cannot be cast to a common type".into()));
            }
            if have_anycompatible_array {
                anycompatible_array_typeid = get_array_type(anycompatible_typeid);
                if anycompatible_array_typeid == 0 {
                    return Err(no_array_type(anycompatible_typeid));
                }
            }
            if have_anycompatible_range {
                // we can't infer a range type from the others
                if anycompatible_range_typeid == 0 {
                    return Err(cannot_determine("anycompatiblerange"));
                }
                // the anycompatible type must exactly match the range element type
                if anycompatible_range_typelem != anycompatible_typeid {
                    return Err(mismatch(format!(
                        "anycompatiblerange type {} does not match anycompatible type {}",
                        format_type_be(anycompatible_range_typeid),
                        format_type_be(anycompatible_typeid)
                    )));
                }
            }
            if have_anycompatible_multirange {
                // we can't infer a multirange type from the others
                if anycompatible_multirange_typeid == 0 {
                    return Err(cannot_determine("anycompatiblemultirange"));
                }
                // the anycompatible type must exactly match the multirange
                // element type
                if anycompatible_range_typelem != anycompatible_typeid {
                    return Err(mismatch(format!(
                        "anycompatiblemultirange type {} does not match anycompatible type {}",
                        format_type_be(anycompatible_multirange_typeid),
                        format_type_be(anycompatible_typeid)
                    )));
                }
            }
            if have_anycompatible_nonarray && type_is_array(anycompatible_typeid) {
                return Err(mismatch(format!(
                    "type matched to anycompatiblenonarray is an array type: {}",
                    format_type_be(anycompatible_typeid)
                )));
            }
        } else if allow_poly {
            anycompatible_typeid = ANYCOMPATIBLEOID;
            anycompatible_array_typeid = ANYCOMPATIBLEARRAYOID;
            anycompatible_range_typeid = ANYCOMPATIBLERANGEOID;
            anycompatible_multirange_typeid = ANYCOMPATIBLEMULTIRANGEOID;
        } else {
            // only way to get here is if all the family-2 polymorphic
            // arguments have UNKNOWN inputs; resolve to TEXT as
            // select_common_type() would do. We can't infer a range or
            // multirange type that way, though.
            anycompatible_typeid = TEXTOID;
            anycompatible_array_typeid = TEXTARRAYOID;
            if have_anycompatible_range {
                return Err(cannot_determine("anycompatiblerange"));
            }
            if have_anycompatible_multirange {
                return Err(cannot_determine("anycompatiblemultirange"));
            }
        }

        // replace family-2 polymorphic types by selected types
        for d in declared.iter_mut() {
            if *d == ANYCOMPATIBLEOID || *d == ANYCOMPATIBLENONARRAYOID {
                *d = anycompatible_typeid;
            } else if *d == ANYCOMPATIBLEARRAYOID {
                *d = anycompatible_array_typeid;
            } else if *d == ANYCOMPATIBLERANGEOID {
                *d = anycompatible_range_typeid;
            } else if *d == ANYCOMPATIBLEMULTIRANGEOID {
                *d = anycompatible_multirange_typeid;
            }
        }
    }

    // if we had any UNKNOWN inputs for family-1 polymorphic arguments,
    // re-scan to assign correct types to them
    if have_poly_unknowns {
        for (j, d) in declared.iter_mut().enumerate() {
            if actual[j] != UNKNOWNOID {
                continue;
            }
            if *d == ANYELEMENTOID || *d == ANYNONARRAYOID || *d == ANYENUMOID {
                *d = elem_typeid;
            } else if *d == ANYARRAYOID {
                if array_typeid == 0 {
                    array_typeid = get_array_type(elem_typeid);
                    if array_typeid == 0 {
                        return Err(no_array_type(elem_typeid));
                    }
                }
                *d = array_typeid;
            } else if *d == ANYRANGEOID {
                if range_typeid == 0 {
                    // we can't infer a range type from the others
                    return Err(cannot_determine("anyrange"));
                }
                *d = range_typeid;
            } else if *d == ANYMULTIRANGEOID {
                if multirange_typeid == 0 {
                    // we can't infer a multirange type from the others
                    return Err(cannot_determine("anymultirange"));
                }
                *d = multirange_typeid;
            }
        }
    }

    // if we return ANYELEMENT use the appropriate argument type
    match rettype {
        ANYELEMENTOID | ANYNONARRAYOID | ANYENUMOID => Ok(elem_typeid),
        ANYARRAYOID => {
            if array_typeid == 0 {
                array_typeid = get_array_type(elem_typeid);
                if array_typeid == 0 {
                    return Err(no_array_type(elem_typeid));
                }
            }
            Ok(array_typeid)
        }
        ANYRANGEOID => {
            if range_typeid == 0 {
                return Err(cannot_determine("anyrange"));
            }
            Ok(range_typeid)
        }
        ANYMULTIRANGEOID => {
            if multirange_typeid == 0 {
                return Err(cannot_determine("anymultirange"));
            }
            Ok(multirange_typeid)
        }
        ANYCOMPATIBLEOID | ANYCOMPATIBLENONARRAYOID => {
            if anycompatible_typeid == 0 {
                return Err(mismatch("could not identify anycompatible type".into()));
            }
            Ok(anycompatible_typeid)
        }
        ANYCOMPATIBLEARRAYOID => {
            if anycompatible_array_typeid == 0 {
                return Err(mismatch("could not identify anycompatiblearray type".into()));
            }
            Ok(anycompatible_array_typeid)
        }
        ANYCOMPATIBLERANGEOID => {
            if anycompatible_range_typeid == 0 {
                return Err(mismatch("could not identify anycompatiblerange type".into()));
            }
            Ok(anycompatible_range_typeid)
        }
        ANYCOMPATIBLEMULTIRANGEOID => {
            if anycompatible_multirange_typeid == 0 {
                return Err(mismatch("could not identify anycompatiblemultirange type".into()));
            }
            Ok(anycompatible_multirange_typeid)
        }
        // we don't return a generic type; send back the original return type
        _ => Ok(rettype),
    }
}

/// IsPolymorphicTypeFamily1() (pg_type.h)
pub fn is_polymorphic_type_family1(oid: u32) -> bool {
    matches!(oid, ANYELEMENTOID | ANYARRAYOID | ANYNONARRAYOID | ANYENUMOID | ANYRANGEOID | ANYMULTIRANGEOID)
}

/// find_coercion_pathway()
pub fn find_coercion_pathway(target: u32, source: u32, ccontext: CoercionContext) -> CoercionPath {
    // a domain is what it is over
    let (target, source) = (crate::pgtype::base_oid(target), crate::pgtype::base_oid(source));
    if source == target {
        return CoercionPath::RelabelType;
    }
    if source == INTERNALOID || target == INTERNALOID {
        return CoercionPath::None;
    }
    let mut result = CoercionPath::None;
    if let Some(cast) = cast_row(source, target) {
        let castcontext = match cast.context {
            'i' => CoercionContext::Implicit,
            'a' => CoercionContext::Assignment,
            _ => CoercionContext::Explicit,
        };
        if ccontext >= castcontext {
            result = match cast.method {
                'f' => CoercionPath::Func(cast.func),
                'i' => CoercionPath::CoerceViaIo,
                _ => CoercionPath::RelabelType,
            };
        }
    } else {
        // a pair of array types whose element types have a pathway; never to
        // oidvector or int2vector, which would capture coercions meant for
        // real arrays
        if target != OIDVECTOROID && target != INT2VECTOROID {
            let target_elem = get_element_type(target);
            let source_elem = get_element_type(source);
            if target_elem != 0 && source_elem != 0 && find_coercion_pathway(target_elem, source_elem, ccontext) != CoercionPath::None {
                result = CoercionPath::ArrayCoerce;
            }
        }
        // automatic I/O casts: assignment to string types, explicit from them
        if result == CoercionPath::None {
            if ccontext >= CoercionContext::Assignment && type_category(target) == TYPCATEGORY_STRING {
                result = CoercionPath::CoerceViaIo;
            } else if ccontext >= CoercionContext::Explicit && type_category(source) == TYPCATEGORY_STRING {
                result = CoercionPath::CoerceViaIo;
            }
        }
    }
    if result == CoercionPath::None && ccontext == CoercionContext::Plpgsql {
        result = CoercionPath::CoerceViaIo;
    }
    result
}

/// IsBinaryCoercible()
pub fn is_binary_coercible(source: u32, target: u32) -> bool {
    let source = if source == target { source } else { crate::pgtype::base_oid(source) };
    if source == target || target == ANYOID || target == ANYELEMENTOID || target == ANYCOMPATIBLEOID {
        return true;
    }
    if (target == ANYARRAYOID || target == ANYCOMPATIBLEARRAYOID) && get_element_type(source) != 0 {
        return true;
    }
    if (target == ANYNONARRAYOID || target == ANYCOMPATIBLENONARRAYOID) && get_element_type(source) == 0 {
        return true;
    }
    if target == ANYENUMOID && type_is_enum(source) {
        return true;
    }
    if (target == ANYRANGEOID || target == ANYCOMPATIBLERANGEOID) && get_range_subtype(source) != 0 {
        return true;
    }
    if (target == ANYMULTIRANGEOID || target == ANYCOMPATIBLEMULTIRANGEOID) && get_multirange_range(source) != 0 {
        return true;
    }
    // any composite type is OK for RECORD, and its arrays for record[]
    if (target == RECORDOID && is_complex(source)) || (target == RECORDARRAYOID && is_complex(get_element_type(source))) {
        return true;
    }
    matches!(cast_row(source, target), Some(c) if c.method == 'b' && c.context == 'i')
}

/// select_common_type_from_oids() / the type part of select_common_type().
/// Earlier entries have some preference over later ones. On failure
/// returns the two types that could not be matched.
pub fn select_common_type_from_oids(types: &[u32]) -> Result<u32, (u32, u32)> {
    let Some(&first) = types.first() else { return Ok(TEXTOID) };
    let mut ptype = first;
    // if all inputs are the same (known) type, pick that type
    if ptype != UNKNOWNOID && types.iter().all(|t| *t == ptype) {
        return Ok(ptype);
    }
    // domains count as their base types
    ptype = crate::pgtype::base_oid(ptype);
    let (mut pcategory, mut pispreferred) = type_category_preferred(ptype);
    for &ntype in &types[1..] {
        let ntype = crate::pgtype::base_oid(ntype);
        // move on to next one if no new information...
        if ntype != UNKNOWNOID && ntype != ptype {
            let (ncategory, nispreferred) = type_category_preferred(ntype);
            if ptype == UNKNOWNOID {
                // so far, only unknowns so take anything...
                ptype = ntype;
                pcategory = ncategory;
                pispreferred = nispreferred;
            } else if ncategory != pcategory {
                // both types in different categories? then not much hope...
                return Err((ptype, ntype));
            } else if !pispreferred
                && can_coerce_type(ptype, ntype, CoercionContext::Implicit)
                && !can_coerce_type(ntype, ptype, CoercionContext::Implicit)
            {
                // take new type if can coerce to it implicitly but not the
                // other way; but if we have a preferred type, stay on it
                ptype = ntype;
                pcategory = ncategory;
                pispreferred = nispreferred;
            }
        }
    }
    // all inputs were unknown-type literals: resolve as text
    if ptype == UNKNOWNOID {
        ptype = TEXTOID;
    }
    Ok(ptype)
}

#[cfg(test)]
mod tests {
    use super::*;
    use CoercionContext::*;

    #[test]
    fn coercion_paths_follow_pg_cast() {
        // int4 -> int8 implicit, int8 -> int4 assignment only
        assert!(can_coerce_type(23, 20, Implicit));
        assert!(!can_coerce_type(20, 23, Implicit));
        assert!(can_coerce_type(20, 23, Assignment));
        // int4 -> bool explicit only
        assert!(!can_coerce_type(23, 16, Assignment));
        assert!(can_coerce_type(23, 16, Explicit));
        // anything to text by assignment (I/O), text to int4 explicitly (I/O)
        assert_eq!(find_coercion_pathway(25, 1082, Assignment), CoercionPath::CoerceViaIo);
        assert_eq!(find_coercion_pathway(23, 25, Explicit), CoercionPath::CoerceViaIo);
        assert_eq!(find_coercion_pathway(23, 25, Assignment), CoercionPath::None);
        // varchar -> text is binary
        assert_eq!(find_coercion_pathway(25, 1043, Implicit), CoercionPath::RelabelType);
        // int2vector -> int2[] through the element types
        assert_eq!(find_coercion_pathway(1005, 22, Implicit), CoercionPath::ArrayCoerce);
        // int4[] -> int8[] implicit
        assert!(can_coerce_type(1007, 1016, Implicit));
    }

    #[test]
    fn common_types() {
        assert_eq!(select_common_type_from_oids(&[23, 20]), Ok(20));
        assert_eq!(select_common_type_from_oids(&[23, 1700]), Ok(1700));
        assert_eq!(select_common_type_from_oids(&[1700, 701]), Ok(701));
        // float8 is preferred: it stays even though numeric follows
        assert_eq!(select_common_type_from_oids(&[701, 1700]), Ok(701));
        assert_eq!(select_common_type_from_oids(&[705, 705]), Ok(25));
        assert_eq!(select_common_type_from_oids(&[705, 1082]), Ok(1082));
        // the first string type wins: varchar and text coerce to each other implicitly
        assert_eq!(select_common_type_from_oids(&[1043, 25]), Ok(1043));
        assert_eq!(select_common_type_from_oids(&[25, 1043]), Ok(25));
        assert_eq!(select_common_type_from_oids(&[1082, 1114, 1184]), Ok(1184));
        assert_eq!(select_common_type_from_oids(&[23, 25]), Err((23, 25)));
    }
}

/// A type for a polymorphic argument when there is no call: integer, or
/// what is made of integers (cfunc_resolve_polymorphic_argtypes)
pub fn sample_type(oid: u32) -> crate::types::DataType {
    use crate::types::DataType;
    match oid {
        super::ANYARRAYOID | super::ANYCOMPATIBLEARRAYOID => DataType::Array(Box::new(DataType::Int4)),
        super::ANYRANGEOID | super::ANYCOMPATIBLERANGEOID => DataType::Range(3904),
        super::ANYMULTIRANGEOID | super::ANYCOMPATIBLEMULTIRANGEOID => DataType::Multirange(4451),
        _ => DataType::Int4,
    }
}
