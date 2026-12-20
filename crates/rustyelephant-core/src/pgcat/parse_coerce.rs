//! Port of src/backend/parser/parse_coerce.c (PostgreSQL 19.0): deciding
//! whether and how one type can be coerced to another, and choosing the
//! common type of a set of expressions.
//!
//! Portions Copyright (c) 1996-2026, PostgreSQL Global Development Group
//! Portions Copyright (c) 1994, Regents of the University of California
//!
//! Domains, composite types, inheritance and polymorphic-argument
//! consistency checks are not ported yet; rustyelephant has none of those
//! objects, so the corresponding branches of the C code cannot be reached.

use super::*;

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

/// can_coerce_type(), for one argument. Polymorphic targets are accepted
/// here; the generic consistency check belongs to function resolution.
pub fn can_coerce_type(input: u32, target: u32, ccontext: CoercionContext) -> bool {
    // no problem if same type
    if input == target {
        return true;
    }
    // reject all cases of casting something else to/from "internal"
    if input == INTERNALOID || target == INTERNALOID {
        return false;
    }
    // accept if target is ANY
    if target == ANYOID {
        return true;
    }
    // accept if target is polymorphic, for now
    if is_polymorphic_type(target) {
        return true;
    }
    // if input is an untyped string constant, assume we can convert it to anything
    if input == UNKNOWNOID {
        return true;
    }
    // if pg_cast shows that we can coerce, accept
    find_coercion_pathway(target, input, ccontext) != CoercionPath::None
}

/// can_coerce_type() over argument lists.
pub fn can_coerce_types(inputs: &[u32], targets: &[u32], ccontext: CoercionContext) -> bool {
    inputs.iter().zip(targets).all(|(i, t)| can_coerce_type(*i, *t, ccontext))
}

/// find_coercion_pathway()
pub fn find_coercion_pathway(target: u32, source: u32, ccontext: CoercionContext) -> CoercionPath {
    // (no domains: base types are the types themselves)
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
    if source == target || target == ANYOID || target == ANYELEMENTOID || target == ANYCOMPATIBLEOID {
        return true;
    }
    if (target == ANYARRAYOID || target == ANYCOMPATIBLEARRAYOID) && get_element_type(source) != 0 {
        return true;
    }
    if (target == ANYNONARRAYOID || target == ANYCOMPATIBLENONARRAYOID) && get_element_type(source) == 0 {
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
    let (mut pcategory, mut pispreferred) = type_category_preferred(ptype);
    for &ntype in &types[1..] {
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
