//! Arrays of several dimensions, parts of arrays, and the functions that
//! put them together: a port of src/backend/utils/adt/arrayfuncs.c,
//! arrayutils.c, array_userfuncs.c and arraysubs.c (PostgreSQL 19.0).
//!
//! Portions Copyright (c) 1996-2026, PostgreSQL Global Development Group
//! Portions Copyright (c) 1994, Regents of the University of California

use crate::error::{PgError, PgResult, code};
use crate::types::{ArrayVal, DataType, Datum, compare_datums};
use std::cmp::Ordering;
use std::sync::Arc;

pub const MAXDIM: usize = 6;
/// MaxArraySize
const MAX_SIZE: i64 = 134_217_727;
const SUBSCRIPT_ERROR: &str = "2202E";

fn wrong(m: &str) -> PgError {
    PgError::new(SUBSCRIPT_ERROR, m)
}

fn too_big() -> PgError {
    PgError::new(code::PROGRAM_LIMIT_EXCEEDED, format!("array size exceeds the maximum allowed ({MAX_SIZE})"))
}

fn too_many_dims(n: usize) -> PgError {
    PgError::new(code::PROGRAM_LIMIT_EXCEEDED, format!("number of array dimensions ({n}) exceeds the maximum allowed ({MAXDIM})"))
}

/// ArrayGetNItems() and ArrayCheckBounds() of (length, lower bound)
fn check(dims: &[(i64, i64)]) -> PgResult<usize> {
    let mut n = 1i64;
    for d in dims {
        // (negative: the subscripts were too far apart)
        if d.0 < 0 || d.0 > i32::MAX as i64 {
            return Err(too_big());
        }
        n = n.saturating_mul(d.0);
        if n > MAX_SIZE {
            return Err(too_big());
        }
    }
    for d in dims {
        if d.0 + d.1 > i32::MAX as i64 {
            return Err(PgError::new(code::PROGRAM_LIMIT_EXCEEDED, format!("array lower bound is too large: {}", d.1)));
        }
    }
    Ok(n as usize)
}

impl ArrayVal {
    /// The length and the lower bound of each dimension; none if it is empty
    pub fn dimensions(&self) -> Vec<(i32, i32)> {
        match &self.dims {
            _ if self.items.is_empty() => vec![],
            Some(d) => d.to_vec(),
            None => vec![(self.items.len() as i32, self.lower)],
        }
    }

    pub fn ndim(&self) -> usize {
        if self.items.is_empty() { 0 } else { self.dims.as_ref().map_or(1, |d| d.len()) }
    }

    /// construct_md_array(): `dims` have as many elements as there are items
    pub fn with_dims(items: Vec<Datum>, dims: &[(i32, i32)], elem_oid: u32) -> ArrayVal {
        let lower = if items.is_empty() { 1 } else { dims.first().map_or(1, |d| d.1) };
        let dims = (dims.len() > 1 && !items.is_empty()).then(|| dims.into());
        ArrayVal { lower, items, elem_oid, vector: false, dims }
    }

    /// The same array with other elements: as many, of any type
    pub fn like(&self, items: Vec<Datum>, elem_oid: u32) -> ArrayVal {
        ArrayVal { lower: self.lower, items, elem_oid, vector: false, dims: self.dims.clone() }
    }

    /// What is in the first dimension: the elements, or arrays with one
    /// dimension less (array_create_iterator())
    pub fn parts(&self) -> Vec<Datum> {
        match &self.dims {
            Some(d) if !self.items.is_empty() => self.slices(d.len() - 1),
            _ => self.items.clone(),
        }
    }

    /// The arrays of `ndim` dimensions in it, or its elements for 0
    pub fn slices(&self, ndim: usize) -> Vec<Datum> {
        if ndim == 0 {
            return self.items.clone();
        }
        let dims = self.dimensions();
        let inner = &dims[dims.len() - ndim..];
        let n: usize = inner.iter().map(|d| d.0 as usize).product();
        self.items.chunks(n.max(1)).map(|c| Datum::Array(Arc::new(ArrayVal::with_dims(c.to_vec(), inner, self.elem_oid)))).collect()
    }

    fn wide(&self) -> Vec<(i64, i64)> {
        self.dimensions().iter().map(|d| (d.0 as i64, d.1 as i64)).collect()
    }
}

fn narrow(d: &[(i64, i64)]) -> Vec<(i32, i32)> {
    d.iter().map(|d| (d.0 as i32, d.1 as i32)).collect()
}

fn array(a: ArrayVal) -> Datum {
    Datum::Array(Arc::new(a))
}

/// The order of the dimensions, after that of the elements (array_cmp())
pub fn cmp_dims(a: &ArrayVal, b: &ArrayVal) -> Ordering {
    let (x, y) = (a.dimensions(), b.dimensions());
    let by = |f: fn(&(i32, i32)) -> i32| x.iter().map(f).cmp(y.iter().map(f));
    x.len().cmp(&y.len()).then_with(|| by(|d| d.0)).then_with(|| by(|d| d.1))
}

// ----------------------------------------------------------------------
// Subscripts
// ----------------------------------------------------------------------

/// The subscripts of a SubscriptingRef that is not just one index: how many,
/// and which bounds are given (a bit for each)
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Shape {
    pub n: u8,
    pub slice: bool,
    pub lower: u8,
    pub upper: u8,
}

impl Shape {
    /// How many expressions there are
    pub fn args(&self) -> usize {
        (self.lower.count_ones() + self.upper.count_ones()) as usize
    }

    /// The bounds: None if one is NULL
    #[allow(clippy::type_complexity)]
    fn bounds(&self, mut args: &[Datum]) -> Option<(Vec<Option<i32>>, Vec<Option<i32>>)> {
        let mut take = |mask: u8| -> Option<Vec<Option<i32>>> {
            (0..self.n)
                .map(|i| {
                    if mask & (1 << i) == 0 {
                        return Some(None);
                    }
                    let (d, rest) = args.split_first()?;
                    args = rest;
                    d.as_i64().map(|v| Some(v as i32))
                })
                .collect()
        };
        let lower = take(self.lower)?;
        Some((lower, take(self.upper)?))
    }
}

/// The place of an element (ArrayGetOffset()), if there is one
fn offset(dims: &[(i64, i64)], at: &[i64]) -> Option<usize> {
    let mut n = 0i64;
    for (d, i) in dims.iter().zip(at) {
        if *i < d.1 || *i >= d.0 + d.1 {
            return None;
        }
        n = n * d.0 + (i - d.1);
    }
    Some(n as usize)
}

/// array_subscript_fetch(), array_subscript_fetch_slice(): the container and
/// its subscripts
pub fn fetch(shape: Shape, args: &[Datum]) -> PgResult<Datum> {
    // one element
    if let (false, Datum::Array(a)) = (shape.slice, &args[0]) {
        if args[1..].iter().any(Datum::is_null) || a.ndim() != args.len() - 1 {
            return Ok(Datum::Null);
        }
        let Some(dims) = &a.dims else { return Ok(args[1].as_i64().map_or(Datum::Null, |i| a.get(i))) };
        let mut n = 0i64;
        for (d, i) in dims.iter().zip(&args[1..]) {
            let i = i.as_i64().unwrap_or(0) - d.1 as i64;
            if i < 0 || i >= d.0 as i64 {
                return Ok(Datum::Null);
            }
            n = n * d.0 as i64 + i;
        }
        return Ok(a.items[n as usize].clone());
    }
    let fixed = || PgError::new(code::FEATURE_NOT_SUPPORTED, "slices of fixed-length arrays not implemented");
    let Some((lower, upper)) = shape.bounds(&args[1..]) else { return Ok(Datum::Null) };
    let a = match &args[0] {
        Datum::Array(a) => a,
        Datum::Null => return Ok(Datum::Null),
        // (name, point and the like have one dimension)
        _ if shape.slice => return Err(fixed()),
        _ => return Ok(Datum::Null),
    };
    let dims = a.wide();
    let n = shape.n as usize;
    // array_get_slice()
    let empty = || array(ArrayVal::with_dims(vec![], &[], a.elem_oid));
    if dims.len() < n {
        return Ok(empty());
    }
    let mut from: Vec<(i64, i64)> = dims.iter().map(|d| (d.1, d.1 + d.0 - 1)).collect();
    for i in 0..n {
        from[i].0 = from[i].0.max(lower[i].map_or(i64::MIN, i64::from));
        from[i].1 = from[i].1.min(upper[i].map_or(i64::MAX, i64::from));
        if from[i].0 > from[i].1 {
            return Ok(empty());
        }
    }
    let items = places(&dims, &from).into_iter().map(|i| a.items[i].clone()).collect();
    let new: Vec<(i32, i32)> = from.iter().map(|f| ((f.1 - f.0 + 1) as i32, 1)).collect();
    Ok(array(ArrayVal::with_dims(items, &new, a.elem_oid)))
}

/// The places of the elements between two corners, in their order
fn places(dims: &[(i64, i64)], from: &[(i64, i64)]) -> Vec<usize> {
    let mut at: Vec<i64> = from.iter().map(|f| f.0).collect();
    let mut found = vec![];
    loop {
        found.push(offset(dims, &at).expect("inside the array"));
        // mda_next_tuple()
        let Some(k) = (0..at.len()).rev().find(|&k| at[k] < from[k].1) else { return found };
        at[k] += 1;
        at[k + 1..].iter_mut().zip(&from[k + 1..]).for_each(|(a, f)| *a = f.0);
    }
}

/// array_subscript_assign(), array_subscript_assign_slice(): the container,
/// the new value and the subscripts
pub fn store(shape: Shape, args: &[Datum], elem_oid: u32) -> PgResult<Datum> {
    let Some((lower, upper)) = shape.bounds(&args[2..]) else {
        return Err(PgError::new(code::NULL_VALUE_NOT_ALLOWED, "array subscript in assignment must not be null"));
    };
    let new = &args[1];
    let mut a = match &args[0] {
        Datum::Array(a) => a.clone(),
        Datum::Null if elem_oid != 0 => Arc::new(ArrayVal::with_dims(vec![], &[], elem_oid)),
        // a fixed-length array
        d if d.is_null() || new.is_null() => return Ok(d.clone()),
        _ if shape.slice => return Err(PgError::new(code::FEATURE_NOT_SUPPORTED, "updates on slices of fixed-length arrays not implemented")),
        _ => return Err(wrong("wrong number of array subscripts")),
    };
    if !shape.slice {
        let at: Vec<i32> = upper.iter().map(|i| i.unwrap_or(0)).collect();
        set_element(&mut a, &at, new.clone())?;
        return Ok(Datum::Array(a));
    }
    // array_set_slice(): the assignment of NULL does nothing
    let Datum::Array(src) = new else { return Ok(Datum::Array(a)) };
    let n = shape.n as usize;
    if a.items.is_empty() {
        let mut dims = vec![];
        for (l, u) in lower.iter().zip(&upper) {
            let (Some(l), Some(u)) = (l, u) else {
                return Err(wrong("array slice subscript must provide both boundaries").with_detail("When assigning to a slice of an empty array value, slice boundaries must be fully specified."));
            };
            dims.push((*u as i64 - *l as i64 + 1, *l as i64));
        }
        let total = check(&dims)?;
        if src.items.len() < total {
            return Err(wrong("source array too small"));
        }
        return Ok(array(ArrayVal::with_dims(src.items[..total].to_vec(), &narrow(&dims), a.elem_oid)));
    }
    let mut dims = a.wide();
    if dims.len() < n {
        return Err(wrong("wrong number of array subscripts"));
    }
    let mut from: Vec<(i64, i64)> = dims.iter().map(|d| (d.1, d.1 + d.0 - 1)).collect();
    for (i, f) in from.iter_mut().enumerate().take(n) {
        *f = (lower[i].map_or(f.0, i64::from), upper[i].map_or(f.1, i64::from));
        if f.0 > f.1 {
            return Err(wrong("upper bound cannot be less than lower bound"));
        }
        if dims.len() > 1 && (f.0 < dims[i].1 || f.1 >= dims[i].0 + dims[i].1) {
            // (only an array of one dimension can grow)
            return Err(wrong("array subscript out of range"));
        }
    }
    let one = dims.len() == 1;
    let a = Arc::make_mut(&mut a);
    if one {
        let (start, end) = (from[0].0.min(dims[0].1), from[0].1.max(dims[0].1 + dims[0].0 - 1));
        let grown = [(end - start + 1, start)];
        check(&grown)?;
        need(src, (from[0].1 - from[0].0 + 1) as usize)?;
        a.items.splice(0..0, std::iter::repeat_n(Datum::Null, (dims[0].1 - start) as usize));
        a.items.resize(grown[0].0 as usize, Datum::Null);
        a.lower = start as i32;
        dims = grown.to_vec();
    }
    let at = places(&dims, &from);
    need(src, at.len())?;
    at.into_iter().zip(&src.items).for_each(|(i, d)| a.items[i] = d.clone());
    Ok(array(a.clone()))
}

fn need(src: &ArrayVal, n: usize) -> PgResult<()> {
    if src.items.len() < n { Err(wrong("source array too small")) } else { Ok(()) }
}

/// array_set_element(): one of one dimension grows, with NULLs between
pub fn set_element(a: &mut Arc<ArrayVal>, at: &[i32], v: Datum) -> PgResult<()> {
    if a.items.is_empty() {
        let dims: Vec<(i64, i64)> = at.iter().map(|i| (1, *i as i64)).collect();
        check(&dims)?;
        *a = Arc::new(ArrayVal::with_dims(vec![v], &narrow(&dims), a.elem_oid));
        return Ok(());
    }
    if a.ndim() != at.len() {
        return Err(wrong("wrong number of array subscripts"));
    }
    if at.len() > 1 {
        let at: Vec<i64> = at.iter().map(|i| *i as i64).collect();
        let Some(i) = offset(&a.wide(), &at) else { return Err(wrong("array subscript out of range")) };
        Arc::make_mut(a).items[i] = v;
        return Ok(());
    }
    let (i, lower) = (at[0] as i64, a.lower as i64);
    let (start, end) = (lower.min(i), (lower + a.items.len() as i64).max(i + 1));
    check(&[(end - start, start)])?;
    let a = Arc::make_mut(a);
    if start < lower {
        a.items.splice(0..0, std::iter::repeat_n(Datum::Null, (lower - start) as usize));
    }
    a.items.resize((end - start) as usize, Datum::Null);
    a.lower = start as i32;
    // (a vector that is changed is an array)
    a.vector = false;
    a.items[(i - start) as usize] = v;
    Ok(())
}

// ----------------------------------------------------------------------
// Arrays made of arrays
// ----------------------------------------------------------------------

/// ExecEvalArrayExpr() with multidims: ARRAY[a, b] of arrays
pub fn of_arrays(vals: &[Datum], elem_oid: u32) -> PgResult<Datum> {
    let unlike = || wrong("multidimensional arrays must have array expressions with matching dimensions");
    let full: Vec<&Arc<ArrayVal>> = vals.iter().filter_map(|d| if let Datum::Array(a) = d { Some(a) } else { None }).filter(|a| !a.items.is_empty()).collect();
    let Some(first) = full.first() else { return Ok(array(ArrayVal::with_dims(vec![], &[], elem_oid))) };
    let inner = first.dimensions();
    if inner.len() + 1 > MAXDIM {
        return Err(too_many_dims(inner.len() + 1));
    }
    if full.iter().any(|a| a.dimensions() != inner) || full.len() != vals.len() {
        return Err(unlike());
    }
    joined(&full, &inner, elem_oid)
}

fn joined(all: &[&Arc<ArrayVal>], inner: &[(i32, i32)], elem_oid: u32) -> PgResult<Datum> {
    let mut dims = vec![(all.len() as i64, 1)];
    dims.extend(inner.iter().map(|d| (d.0 as i64, d.1 as i64)));
    check(&dims)?;
    Ok(array(ArrayVal::with_dims(all.iter().flat_map(|a| a.items.iter().cloned()).collect(), &narrow(&dims), elem_oid)))
}

/// accumArrayResultArr(): can this array be one more in `all`?
pub fn check_accumulated(all: &[Datum], new: &Datum) -> PgResult<()> {
    let Datum::Array(a) = new else { return Err(PgError::new(code::NULL_VALUE_NOT_ALLOWED, "cannot accumulate null arrays")) };
    match all.first() {
        None if a.items.is_empty() => Err(wrong("cannot accumulate empty arrays")),
        None if a.ndim() + 1 > MAXDIM => Err(too_many_dims(a.ndim() + 1)),
        Some(Datum::Array(f)) if f.dimensions() != a.dimensions() => Err(wrong("cannot accumulate arrays of different dimensionality")),
        _ => Ok(()),
    }
}

/// makeArrayResultArr()
pub fn accumulated(all: &[Datum], elem_oid: u32) -> PgResult<Datum> {
    let all: Vec<&Arc<ArrayVal>> = all.iter().filter_map(|d| if let Datum::Array(a) = d { Some(a) } else { None }).collect();
    let Some(first) = all.first() else { return Ok(array(ArrayVal::with_dims(vec![], &[], elem_oid))) };
    joined(&all, &first.dimensions(), elem_oid)
}

/// array_cat()
pub fn cat(x: &Datum, y: &Datum) -> PgResult<Datum> {
    let (Datum::Array(a), Datum::Array(b)) = (x, y) else { return Ok(if x.is_null() { y.clone() } else { x.clone() }) };
    if a.items.is_empty() && !b.items.is_empty() {
        return Ok(y.clone());
    }
    if b.items.is_empty() {
        return Ok(x.clone());
    }
    let unlike = |d: String| wrong("cannot concatenate incompatible arrays").with_detail(d);
    let (d1, d2) = (a.dimensions(), b.dimensions());
    let differing = || unlike("Arrays with differing dimensions are not compatible for concatenation.".into());
    let mut dims = if d1.len() == d2.len() {
        if d1[1..] != d2[1..] {
            return Err(unlike("Arrays with differing element dimensions are not compatible for concatenation.".into()));
        }
        let mut d = a.wide();
        d[0].0 += d2[0].0 as i64;
        d
    } else if d1.len() + 1 == d2.len() {
        if d1[..] != d2[1..] {
            return Err(differing());
        }
        let mut d = b.wide();
        d[0].0 += 1;
        d
    } else if d1.len() == d2.len() + 1 {
        if d2[..] != d1[1..] {
            return Err(differing());
        }
        let mut d = a.wide();
        d[0].0 += 1;
        d
    } else {
        return Err(unlike(format!("Arrays of {} and {} dimensions are not compatible for concatenation.", d1.len(), d2.len())));
    };
    check(&dims)?;
    let dims = narrow(&std::mem::take(&mut dims));
    Ok(array(ArrayVal::with_dims(a.items.iter().chain(&b.items).cloned().collect(), &dims, a.elem_oid)))
}

/// array_append(), array_prepend()
pub fn add(a: &Datum, v: &Datum, elem_oid: u32, front: bool) -> PgResult<Datum> {
    let Datum::Array(a) = a else { return Ok(array(ArrayVal::with_dims(vec![v.clone()], &[(1, 1)], elem_oid))) };
    if a.ndim() > 1 {
        return Err(PgError::new("22000", "argument must be empty or one-dimensional array"));
    }
    let lower = if a.items.is_empty() { 1 } else { a.lower };
    let end = lower as i64 + if front { -1 } else { a.items.len() as i64 };
    if i32::try_from(end).is_err() {
        return Err(PgError::new(code::NUMERIC_VALUE_OUT_OF_RANGE, "integer out of range"));
    }
    let n = check(&[(a.items.len() as i64 + 1, if front { end } else { lower as i64 })])?;
    let mut items = Vec::with_capacity(n);
    if front {
        items.push(v.clone());
    }
    items.extend(a.items.iter().cloned());
    if !front {
        items.push(v.clone());
    }
    Ok(array(ArrayVal::with_dims(items, &[(n as i32, lower)], a.elem_oid)))
}

/// array_fill_internal()
pub fn fill(v: &Datum, dims: &ArrayVal, lower: Option<&ArrayVal>, elem: &DataType) -> PgResult<Datum> {
    let subscripts = |d: &str| wrong("wrong number of array subscripts").with_detail(d);
    let no_null = |m: &str| PgError::new(code::NULL_VALUE_NOT_ALLOWED, m);
    let numbers = |a: &ArrayVal| a.items.iter().map(|d| d.as_i64()).collect::<Option<Vec<i64>>>();
    if dims.ndim() > 1 {
        return Err(subscripts("Dimension array must be one dimensional."));
    }
    let Some(lens) = numbers(dims) else { return Err(no_null("dimension values cannot be null")) };
    let nd = lens.len();
    if nd > MAXDIM {
        return Err(too_many_dims(nd));
    }
    let lows = match lower {
        None => vec![1; nd],
        Some(l) if l.ndim() > 1 => return Err(subscripts("Dimension array must be one dimensional.")),
        Some(l) => numbers(l).ok_or_else(|| no_null("dimension values cannot be null"))?,
    };
    if lows.len() != nd {
        return Err(subscripts("Low bound array has different size than dimensions array."));
    }
    let empty = || Ok(ArrayVal::new(vec![], elem));
    if nd == 0 {
        return empty();
    }
    let all: Vec<(i64, i64)> = lens.into_iter().zip(lows).collect();
    let n = match check(&all) {
        // (no elements: the bounds do not matter)
        Err(_) if all.iter().all(|d| d.0 >= 0) && all.iter().any(|d| d.0 == 0) => 0,
        n => n?,
    };
    if n == 0 {
        return empty();
    }
    Ok(array(ArrayVal::with_dims(vec![v.clone(); n], &narrow(&all), elem.oid())))
}

/// array_contain_compare(): is each (`all`) or any element of `a` in `b`?
pub fn contained(a: &ArrayVal, b: &ArrayVal, all: bool) -> PgResult<bool> {
    if a.elem_oid != b.elem_oid {
        return Err(PgError::new(code::DATATYPE_MISMATCH, "cannot compare arrays of different element types"));
    }
    // (the usual types have one)
    if !matches!(a.elem_oid, 20 | 21 | 23 | 25 | 1043 | 1700)
        && let e = DataType::from_oid(a.elem_oid).unwrap_or(DataType::Text)
        && !crate::analyze::has_order(&e)
    {
        return Err(PgError::new(code::UNDEFINED_FUNCTION, format!("could not identify an equality operator for type {}", e.name())));
    }
    // (many elements: look them up in their order)
    let sorted = (a.items.len() > 8 && b.items.len() > 8).then(|| {
        let mut v: Vec<&Datum> = b.items.iter().filter(|d| !d.is_null()).collect();
        v.sort_by(|x, y| compare_datums(x, y));
        v
    });
    let found = |d: &Datum| match &sorted {
        _ if d.is_null() => false,
        Some(v) => v.binary_search_by(|x| compare_datums(x, d)).is_ok(),
        None if let Datum::Int4(d) = d => b.items.iter().any(|x| matches!(x, Datum::Int4(x) if x == d)),
        None => b.items.iter().any(|x| !x.is_null() && compare_datums(d, x).is_eq()),
    };
    Ok(if all { a.items.iter().all(found) } else { a.items.iter().any(found) })
}

/// The functions behind @>, <@ and && of arrays
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ArrayOp {
    Contains,
    Contained,
    Overlap,
    /// a[1][2], a[1:2]
    Fetch(Shape),
    Store(Shape),
    /// ARRAY[ARRAY[...], ...]
    OfArrays,
}

pub fn call(op: ArrayOp, a: &[Datum], ty: &DataType) -> PgResult<Datum> {
    let elem = || ty.elem_type().map_or(0, |e| e.oid());
    let all = match op {
        ArrayOp::Fetch(s) => return fetch(s, a),
        ArrayOp::Store(s) => return store(s, a, elem()),
        ArrayOp::OfArrays => return of_arrays(a, elem()),
        ArrayOp::Overlap => false,
        ArrayOp::Contains | ArrayOp::Contained => true,
    };
    let (Datum::Array(x), Datum::Array(y)) = (&a[0], &a[1]) else { return Ok(Datum::Null) };
    let (x, y) = if op == ArrayOp::Contains { (y, x) } else { (x, y) };
    Ok(Datum::Bool(contained(x, y, all)?))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ints(s: &str) -> Datum {
        crate::types::datum_from_text(s, &DataType::Array(Box::new(DataType::Int4))).unwrap()
    }

    #[test]
    fn dimensions_stay() {
        // through text, and through a stored row
        for s in ["{}", "{1,NULL}", "{{1,2},{3,4}}", "[0:1][-1:-1]={{1},{NULL}}", "{{{{{{7}}}}}}"] {
            let d = ints(s);
            assert_eq!(d.to_text().unwrap(), s);
            let mut b = vec![];
            crate::storage::codec::encode_datum(&mut b, &d);
            let back = crate::storage::codec::decode_datum(&mut crate::storage::codec::Reader::new(&b)).unwrap();
            assert_eq!(back.to_text().unwrap(), s);
        }
    }

    #[test]
    fn slices() {
        let two = Shape { n: 2, slice: true, lower: 0b01, upper: 0b11 };
        let at = |a: &str, l: i32, u: i32, v: i32| fetch(two, &[ints(a), Datum::Int4(l), Datum::Int4(u), Datum::Int4(v)]).unwrap().to_text().unwrap();
        assert_eq!(at("{{1,2},{3,4}}", 2, 2, 1), "{{3}}");
        assert_eq!(at("{{1,2},{3,4}}", 3, 5, 1), "{}");
        let new = store(two, &[ints("{{1,2},{3,4}}"), ints("{9}"), Datum::Int4(2), Datum::Int4(2), Datum::Int4(1)], 23).unwrap();
        assert_eq!(new.to_text().unwrap(), "{{1,2},{9,4}}");
        assert!(store(two, &[ints("{{1,2}}"), ints("{9}"), Datum::Int4(2), Datum::Int4(2), Datum::Int4(1)], 23).is_err());
    }
}
