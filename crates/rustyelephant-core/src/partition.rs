//! Partitioned tables: a port of partitioning/partbounds.c and partdesc.c
//! (the partitions of a table with their bounds, in order),
//! and execPartition.c's choice of the partition for a row.
//!
//! Portions Copyright (c) 1996-2026, PostgreSQL Global Development Group
//! Portions Copyright (c) 1994, Regents of the University of California

use crate::analyze::{Binder, SessionInfo};
use crate::ast::{BoundKind, BoundSpec, Expr, Literal, Loc, PartitionSpec};
use crate::catalog::{Catalog, Row, Table};
use crate::error::{PgError, PgResult, code};
use crate::pg_err;
use crate::exec::{ExecCtx, eval};
use crate::names;
use crate::plan::{BExpr, CmpOp};
use crate::types::{DataType, Datum, compare_datums};
use std::cmp::Ordering;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

/// What was made of the partitions of each partitioned table, by its oid
#[derive(Debug, Clone, Default)]
pub struct Bounds(Arc<Mutex<HashMap<u32, Arc<PartDesc>>>>);

/// A column or expression of the partition key
#[derive(Debug, Clone, PartialEq)]
pub struct KeyPart {
    pub column: Option<usize>,
    /// over the table's row
    pub expr: BExpr,
    pub ty: DataType,
    pub collation: u32,
    /// a function of the operator class of a user: the hash of a value and
    /// a seed, or the comparison of two values
    pub call: Option<BExpr>,
}

/// PartitionRangeDatum
#[derive(Debug, Clone, PartialEq)]
pub enum RangeDatum {
    Min,
    Value(Datum),
    Max,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Bound {
    Default,
    List(Vec<Datum>),
    Range(Vec<RangeDatum>, Vec<RangeDatum>),
    Hash(i32, i32),
}

/// PartitionDesc, with the PartitionKey
#[derive(Debug, Clone, PartialEq)]
pub struct PartDesc {
    pub oid: u32,
    pub name: String,
    pub strategy: char,
    pub key: Vec<KeyPart>,
    /// in the order of their bounds, the default partition last
    pub parts: Vec<(u32, Bound)>,
    pub default: Option<usize>,
    pub null: Option<usize>,
    /// list partitions: each value, in order, and its partition
    pub values: Vec<(Datum, usize)>,
    /// hash partitions: the partition of each remainder of the greatest
    /// modulus
    pub remainders: Vec<Option<usize>>,
    /// the bounds of ranges, for binary searches
    pub ranges: crate::partprune::Bounds,
    /// of a table that is itself a partition: the partitions there, which
    /// one this is, and where its columns are in the table above
    pub above: Option<(Arc<PartDesc>, usize, Option<Vec<usize>>)>,
}

/// A set of partitions
pub type Set = Vec<bool>;

// ----------------------------------------------------------------------
// Text
// ----------------------------------------------------------------------

/// get_const_expr() without a type
fn const_sql(d: &Datum) -> String {
    let Some(t) = d.to_text() else { return "NULL".into() };
    match d {
        Datum::Int4(v) if *v >= 0 => t,
        Datum::Numeric(_) if t.starts_with(|c: char| c.is_ascii_digit()) && t.contains(['e', 'E', '.']) => t,
        Datum::Bool(b) => b.to_string(),
        _ => crate::syscat::quote_literal(&t),
    }
}

/// get_range_partbound_string()
fn range_sql(b: &[RangeDatum]) -> String {
    let one = |d: &RangeDatum| match d {
        RangeDatum::Min => "MINVALUE".to_string(),
        RangeDatum::Max => "MAXVALUE".to_string(),
        RangeDatum::Value(d) => const_sql(d),
    };
    format!("({})", b.iter().map(one).collect::<Vec<_>>().join(", "))
}

impl Bound {
    /// pg_get_expr(relpartbound)
    pub fn sql(&self) -> String {
        match self {
            Bound::Default => "DEFAULT".into(),
            Bound::List(v) => format!("FOR VALUES IN ({})", v.iter().map(const_sql).collect::<Vec<_>>().join(", ")),
            Bound::Range(l, u) => format!("FOR VALUES FROM {} TO {}", range_sql(l), range_sql(u)),
            Bound::Hash(m, r) => format!("FOR VALUES WITH (modulus {m}, remainder {r})"),
        }
    }
}

/// A bound as it is stored
pub fn bound_sql(b: &BoundSpec) -> String {
    let list = |v: &[Expr]| v.iter().map(Expr::to_sql).collect::<Vec<_>>().join(", ");
    match &b.kind {
        BoundKind::Default => "DEFAULT".into(),
        BoundKind::List(v) => format!("FOR VALUES IN ({})", list(v)),
        BoundKind::Range(l, u) => format!("FOR VALUES FROM ({}) TO ({})", list(l), list(u)),
        BoundKind::Hash { modulus, remainder } => format!("FOR VALUES WITH (modulus {modulus}, remainder {remainder})"),
    }
}

fn strategy_name(c: char) -> &'static str {
    match c {
        'l' => "LIST",
        'r' => "RANGE",
        _ => "HASH",
    }
}

/// A partition key as it is stored
pub fn spec_sql(p: &PartitionSpec) -> String {
    let keys: Vec<String> = p
        .keys
        .iter()
        .map(|k| {
            let mut s = match (&k.name, &k.expr) {
                (Some(n), _) => names::stored(n),
                (_, Some(e)) => format!("({})", e.to_sql()),
                _ => String::new(),
            };
            if let Some(c) = &k.collation {
                s.push_str(&format!(" COLLATE {}", names::stored(c)));
            }
            if let Some(o) = &k.opclass {
                s.push_str(&format!(" {}", names::stored(o)));
            }
            s
        })
        .collect();
    format!("{} ({})", strategy_name(p.strategy), keys.join(", "))
}

/// An expression of the key, as pg_get_partkeydef() shows it (without the
/// parentheses that one that is no function call gets)
pub fn key_expr_sql(t: &Table, e: &Expr, pretty: bool) -> (String, bool) {
    let cols: Vec<(String, DataType)> = t.columns.iter().map(|c| (c.name.clone(), c.ty.clone())).collect();
    match crate::parse_expr::cook_value(e, &t.name, &cols) {
        Ok(n) => {
            let call = crate::ruleutils::looks_like_function(&n);
            let names: Vec<String> = cols.into_iter().map(|c| c.0).collect();
            (crate::ruleutils::deparse_expression_cols(&n, crate::ruleutils::pretty_flags(pretty), false, &names), call)
        }
        Err(_) => (e.to_sql(), false),
    }
}

/// pg_get_partkeydef(), or with `columns_only` what is in its parentheses
/// without collations and operator classes
pub fn key_def(t: &Table, columns_only: bool, pretty: bool) -> Option<String> {
    let p = t.partition_by.as_ref()?;
    let keys: Vec<String> = p
        .keys
        .iter()
        .map(|k| {
            let (mut s, ty) = match key_column(t, k) {
                Some(c) => (crate::syscat::quote_ident(&t.columns[c].name), t.columns[c].ty.clone()),
                None => {
                    let e = k.expr.as_ref().expect("a column or an expression");
                    let (s, call) = key_expr_sql(t, e, pretty);
                    (if call { s } else { format!("({s})") }, DataType::Unknown)
                }
            };
            if !columns_only {
                // (where it is not that of the column)
                let natural = match key_column(t, k) {
                    Some(c) => t.columns[c].collation(),
                    None => k.expr.as_ref().map_or(0, |e| crate::parse_expr::collation_of(e, t)),
                };
                if let Some(c) = k.collation.as_deref().map(crate::collate::oid_of).filter(|c| *c != natural) {
                    s.push_str(&format!(" COLLATE {}", crate::collate::shown(c)));
                }
                let _ = &ty;
                if let Some(o) = k.opclass.as_deref().and_then(crate::opclasscmds::shown) {
                    s.push_str(&format!(" {o}"));
                }
            }
            s
        })
        .collect();
    let keys = keys.join(", ");
    Some(if columns_only { keys } else { format!("{} ({keys})", strategy_name(p.strategy)) })
}

/// The column that a part of the key is, if it is one: also "(a)"
fn key_column(t: &Table, k: &crate::ast::PartElem) -> Option<usize> {
    let name = match (&k.name, &k.expr) {
        (Some(n), _) => n,
        (_, Some(Expr::ColumnRef(parts, _))) => parts.last()?,
        _ => return None,
    };
    t.column_index(name)
}

// ----------------------------------------------------------------------
// The key
// ----------------------------------------------------------------------

fn no_position(e: PgError) -> PgError {
    PgError { position: None, ..e }
}

/// RelationBuildPartitionKey()
pub fn key_parts(cat: &Catalog, info: &SessionInfo, t: &Table) -> PgResult<Vec<KeyPart>> {
    let Some(p) = &t.partition_by else { return Ok(vec![]) };
    let call = |k: &crate::ast::PartElem, ty: &DataType| -> PgResult<Option<BExpr>> {
        use crate::opclasscmds::{class, like_default, method_name, referenced, support};
        let Some(c) = k.opclass.as_deref().and_then(referenced).and_then(class) else { return Ok(None) };
        let hash = p.strategy == 'h';
        // RelationBuildPartitionKey()
        let (number, second) = if hash { (2, DataType::Int8) } else { (1, ty.clone()) };
        let f = support(&c, number);
        if f == 0 {
            return pg_err!("42P17", "operator class \"{}\" of access method {} is missing support function {number} for type {}", names::bare(&c.key), method_name(c.method), crate::pgcat::format_type_be(ty.oid()));
        }
        if !hash && like_default(&c).0 {
            return Ok(None);
        }
        Binder::plain(cat, info).support_call(f, &[ty.clone(), second]).map(Some)
    };
    p.keys
        .iter()
        .map(|k| {
            if let Some(c) = key_column(t, k) {
                let ty = t.columns[c].ty.clone();
                let collation = k.collation.as_deref().map_or_else(|| t.columns[c].collation(), crate::collate::oid_of);
                return Ok(KeyPart { column: Some(c), expr: BExpr::Column(c), call: call(k, &ty)?, ty, collation });
            }
            let Some(e) = &k.expr else { return pg_err!(code::UNDEFINED_COLUMN, "column \"{}\" named in partition key does not exist", k.name.as_deref().unwrap_or("")) };
            let mut b = Binder::plain(cat, info);
            b.push_table_scope(t, None);
            b.set_expr_kind("partition key expressions");
            let (expr, ty) = b.bind_scalar(e)?;
            let natural = crate::collate::last().of(&ty);
            let collation = k.collation.as_deref().map_or(natural, crate::collate::oid_of);
            Ok(KeyPart { column: None, expr, call: call(k, &ty)?, ty, collation })
        })
        .collect()
}

/// transformPartitionSpec() and ComputePartitionAttrs(): the checks of a new
/// partition key
pub fn check_key(cat: &Catalog, info: &SessionInfo, t: &mut Table) -> PgResult<()> {
    let Some(p) = &t.partition_by else { return Ok(()) };
    let mut classes = Vec::new();
    let bad = |m: &str| PgError::new("42P17", m);
    let at = crate::analyze::errpos;
    if p.keys.len() > 32 {
        return pg_err!("54011", "cannot partition using more than 32 columns");
    }
    if p.strategy == 'l' && p.keys.len() != 1 {
        return Err(bad("cannot use \"list\" partition strategy with more than one column"));
    }
    const SYSTEM: [&str; 6] = ["tableoid", "ctid", "xmin", "xmax", "cmin", "cmax"];
    for k in &p.keys {
        let mut ty = None;
        if let Some(n) = &k.name {
            match t.column_index(n) {
                Some(c) if t.columns[c].generated.is_some() => return Err(at(bad("cannot use generated column in partition key").with_detail(crate::generated::detail(n)), k.loc.get())),
                Some(c) => ty = Some(t.columns[c].ty.clone()),
                None if SYSTEM.contains(&n.as_str()) => return Err(at(bad(&format!("cannot use system column \"{n}\" in partition key")), k.loc.get())),
                None => return Err(at(PgError::new(code::UNDEFINED_COLUMN, format!("column \"{n}\" named in partition key does not exist")), k.loc.get())),
            }
        }
        if let Some(e) = &k.expr {
            if let Some(loc) = crate::ri::first_sublink(e) {
                let _ = loc;
                return Err(PgError::new(code::FEATURE_NOT_SUPPORTED, "cannot use subquery in partition key expression"));
            }
            let mut b = Binder::plain(cat, info);
            b.push_table_scope(t, None);
            b.set_expr_kind("partition key expressions");
            let (x, et) = b.bind_scalar(e).map_err(|e| if e.message.contains("are not allowed in partition key") { no_position(e) } else { e })?;
            let mut system = false;
            crate::analyze::walk_expr(e, &mut |x| system |= matches!(x, Expr::ColumnRef(p, _) if p.last().is_some_and(|c| SYSTEM.contains(&c.as_str()) && t.column_index(c).is_none())));
            if system {
                return Err(bad("partition key expressions cannot contain system column references"));
            }
            match crate::generated::reference(t, e, "sv", crate::generated::has(t, 's') || crate::generated::has(t, 'v')) {
                Some((Some(n), _)) => return Err(at(bad("cannot use generated column in partition key").with_detail(crate::generated::detail(&n)), k.loc.get())),
                Some((None, _)) => {
                    let n = t.columns.iter().find(|c| c.generated.is_some()).map(|c| c.name.clone()).unwrap_or_default();
                    return Err(at(bad("cannot use generated column in partition key").with_detail(crate::generated::detail(&n)), k.loc.get()));
                }
                None => {}
            }
            if matches!(et, DataType::Unknown) || matches!(et, DataType::Record) {
                return pg_err!("42P16", "partition key column {} has pseudo-type {}", p.keys.iter().position(|o| std::ptr::eq(o, k)).unwrap_or(0) + 1, et.name());
            }
            if key_column(t, k).is_none() {
                if mutable(t, e) || crate::optimizer::has_volatile(&x) {
                    return Err(bad("functions in partition key expression must be marked IMMUTABLE"));
                }
                if x.columns_used().is_some_and(|c| c.is_empty()) {
                    return Err(bad("cannot use constant expression as partition key"));
                }
            }
            ty = Some(et);
        }
        let ty = ty.expect("a column or an expression");
        let collatable = crate::collate::of_type(ty.oid()) != 0;
        if let Some(c) = &k.collation {
            if !collatable {
                return pg_err!(code::DATATYPE_MISMATCH, "collations are not supported by type {}", ty.name());
            }
            crate::collate::existing(c)?;
        } else if collatable && k.expr.as_ref().is_some_and(|e| crate::parse_expr::collation_of(e, t) == 0) {
            return Err(PgError::new("42P22", "could not determine which collation to use for partition expression").with_hint("Use the COLLATE clause to set the collation explicitly."));
        }
        let am = if p.strategy == 'h' { "hash" } else { "btree" };
        let method = if p.strategy == 'h' { crate::opclasscmds::HASH } else { crate::opclasscmds::BTREE };
        let c = crate::opclasscmds::resolve(method, k.opclass.as_deref(), ty.oid()).map_err(|e| match &k.opclass {
            None => e.with_hint(format!("You must specify a {am} operator class or define a default {am} operator class for the data type.")),
            Some(_) => e,
        })?;
        classes.push(crate::opclasscmds::kept(&c));
    }
    let mut p = (**p).clone();
    p.keys.iter_mut().zip(classes).for_each(|(k, c)| k.opclass = c);
    t.partition_by = Some(Arc::new(p));
    Ok(())
}

/// contain_mutable_functions()
pub(crate) fn mutable(t: &Table, e: &Expr) -> bool {
    let cols: Vec<(String, DataType)> = t.columns.iter().map(|c| (c.name.clone(), c.ty.clone())).collect();
    crate::parse_expr::cook_value(e, &t.name, &cols).is_ok_and(|n| crate::analyze::contains_mutable(&n))
}

pub(crate) fn sortable(ty: &DataType) -> bool {
    !matches!(ty.oid(), 114 | 600 | 601 | 602 | 603 | 604 | 628 | 718 | 142 | 28 | 29)
}

// ----------------------------------------------------------------------
// Bounds
// ----------------------------------------------------------------------

/// transformPartitionBound(): the bound of a new partition of `parent`,
/// with its values as constants, and as it is stored
pub fn transform_bound(ctx: &ExecCtx, info: &SessionInfo, parent: &Table, spec: &BoundSpec) -> PgResult<(Bound, BoundSpec)> {
    let cat = ctx.catalog;
    let bad = |m: &str| PgError::new("42P16", m);
    let at = crate::analyze::errpos;
    let p = parent.partition_by.as_ref().expect("a partitioned table");
    let key = key_parts(cat, info, parent)?;
    let value = |e: &Expr, k: usize| -> PgResult<Datum> {
        let mut b = Binder::plain(cat, info);
        b.push_empty_scope("partition bound expressions");
        if let Some(loc) = crate::ri::first_sublink(e) {
            return Err(at(PgError::new(code::FEATURE_NOT_SUPPORTED, "cannot use subquery in partition bound"), loc));
        }
        let (x, ty) = b.bind_scalar(e).map_err(|er| {
            if er.sqlstate == code::UNDEFINED_COLUMN || er.sqlstate == code::UNDEFINED_TABLE {
                let loc = first_column(e).or(e.location());
                return at(PgError::new(code::INVALID_COLUMN_REFERENCE, "cannot use column reference in partition bound expression"), loc);
            }
            er
        })?;
        let to = &key[k].ty;
        let name = match key[k].column {
            Some(c) => parent.columns[c].name.clone(),
            None => key_expr_sql(parent, p.keys[k].expr.as_ref().expect("an expression"), false).0,
        };
        let x = b.coerce_assign(x, &ty, &name, to).map_err(|er| {
            if er.sqlstate == code::DATATYPE_MISMATCH {
                return at(PgError::new(code::DATATYPE_MISMATCH, format!("specified value cannot be cast to type {} for column \"{name}\"", crate::pgcat::format_type_be(to.oid()))), e.location());
            }
            crate::analyze::assign_errpos(er, e)
        })?;
        eval(&x, &vec![], ctx, None)
    };
    let stored = |d: &Datum| match d.to_text() {
        None => Expr::Literal(Literal::Null, Loc::NONE),
        Some(t) => Expr::Literal(Literal::String(t), Loc::NONE),
    };
    let wrong = |what: &str| Err(at(bad(&format!("invalid bound specification for a {what} partition")), spec.loc.get()));
    let (bound, kind) = match (&spec.kind, p.strategy) {
        (BoundKind::Default, 'h') => return Err(bad("a hash-partitioned table may not have a default partition")),
        (BoundKind::Default, _) => (Bound::Default, BoundKind::Default),
        (BoundKind::Hash { modulus, remainder }, 'h') => {
            if *modulus <= 0 {
                return Err(bad("modulus for hash partition must be an integer value greater than zero"));
            }
            if remainder >= modulus {
                return Err(bad("remainder for hash partition must be less than modulus"));
            }
            (Bound::Hash(*modulus, *remainder), spec.kind.clone())
        }
        (_, 'h') => return wrong("hash"),
        (BoundKind::List(l), 'l') => {
            let mut out: Vec<Datum> = Vec::new();
            for e in l {
                let d = value(e, 0)?;
                if !out.contains(&d) {
                    out.push(d);
                }
            }
            let kind = BoundKind::List(out.iter().map(stored).collect());
            (Bound::List(out), kind)
        }
        (_, 'l') => return wrong("list"),
        (BoundKind::Range(l, u), _) => {
            let n = key.len();
            if l.len() != n {
                return Err(bad("FROM must specify exactly one value per partitioning column"));
            }
            if u.len() != n {
                return Err(bad("TO must specify exactly one value per partitioning column"));
            }
            let side = |v: &[Expr]| -> PgResult<Vec<RangeDatum>> {
                let mut out = Vec::new();
                for (k, e) in v.iter().enumerate() {
                    out.push(match infinite(e) {
                        Some(d) => d,
                        None => match value(e, k)? {
                            Datum::Null => return pg_err!("42P17", "cannot specify NULL in range bound"),
                            d => RangeDatum::Value(d),
                        },
                    });
                }
                // validateInfiniteBounds()
                for k in 1..out.len() {
                    let what = match (&out[k - 1], &out[k]) {
                        (RangeDatum::Max, RangeDatum::Max) | (RangeDatum::Min, RangeDatum::Min) | (RangeDatum::Value(_), _) => continue,
                        (RangeDatum::Max, _) => "MAXVALUE",
                        (RangeDatum::Min, _) => "MINVALUE",
                    };
                    return Err(at(PgError::new(code::DATATYPE_MISMATCH, format!("every bound following {what} must also be {what}")), v[k].location()));
                }
                Ok(out)
            };
            let (l, u) = (side(l)?, side(u)?);
            let one = |d: &RangeDatum| match d {
                RangeDatum::Min => Expr::ColumnRef(vec!["minvalue".into()], Loc::NONE),
                RangeDatum::Max => Expr::ColumnRef(vec!["maxvalue".into()], Loc::NONE),
                RangeDatum::Value(d) => stored(d),
            };
            let kind = BoundKind::Range(l.iter().map(one).collect(), u.iter().map(one).collect());
            (Bound::Range(l, u), kind)
        }
        _ => return wrong("range"),
    };
    Ok((bound, BoundSpec { kind, loc: Loc::NONE }))
}

fn first_column(e: &Expr) -> Option<usize> {
    let mut at = None;
    crate::analyze::walk_expr(e, &mut |x| {
        if let Expr::ColumnRef(_, l) = x
            && at.is_none()
        {
            at = l.get();
        }
    });
    at
}

fn infinite(e: &Expr) -> Option<RangeDatum> {
    match e {
        Expr::ColumnRef(p, _) if p.len() == 1 && p[0] == "minvalue" => Some(RangeDatum::Min),
        Expr::ColumnRef(p, _) if p.len() == 1 && p[0] == "maxvalue" => Some(RangeDatum::Max),
        _ => None,
    }
}

/// A stored bound
fn load_bound(cat: &Catalog, info: &SessionInfo, key: &[KeyPart], spec: &BoundSpec) -> PgResult<Bound> {
    let value = |e: &Expr, k: usize| match e {
        Expr::Literal(Literal::String(s), _) => crate::syscat::datum_in(cat, info, s, &key.get(k).ok_or_else(|| PgError::new("XX001", "a bound has too many values"))?.ty),
        _ => Ok(Datum::Null),
    };
    let side = |v: &[Expr]| v.iter().enumerate().map(|(k, e)| infinite(e).map_or_else(|| value(e, k).map(RangeDatum::Value), Ok)).collect::<PgResult<Vec<_>>>();
    Ok(match &spec.kind {
        BoundKind::Default => Bound::Default,
        BoundKind::Hash { modulus, remainder } => Bound::Hash(*modulus, *remainder),
        BoundKind::List(v) => Bound::List(v.iter().map(|e| value(e, 0)).collect::<PgResult<_>>()?),
        BoundKind::Range(l, u) => Bound::Range(side(l)?, side(u)?),
    })
}

/// partition_rbound_cmp() of two bounds, `lower`: the sides they are. Not
/// 0: 1 + the place where they differ, with the sign of the comparison
pub(crate) fn cmp_bounds(a: &[RangeDatum], a_lower: bool, b: &[RangeDatum], b_lower: bool) -> i32 {
    for (k, (x, y)) in a.iter().zip(b).enumerate() {
        let c = cmp_datum(x, y);
        if c != Ordering::Equal {
            return if c == Ordering::Less { -(k as i32 + 1) } else { k as i32 + 1 };
        }
        // the same infinity: nothing after it matters
        if !matches!(x, RangeDatum::Value(_)) {
            break;
        }
    }
    match (a_lower, b_lower) {
        (true, false) => 1,
        (false, true) => -1,
        _ => 0,
    }
}

fn cmp_datum(x: &RangeDatum, y: &RangeDatum) -> Ordering {
    use RangeDatum::*;
    match (x, y) {
        (Min, Min) | (Max, Max) => Ordering::Equal,
        (Min, _) | (_, Max) => Ordering::Less,
        (_, Min) | (Max, _) => Ordering::Greater,
        (Value(a), Value(b)) => compare_datums(a, b),
    }
}

/// RelationGetPartitionDesc()
pub fn desc(cat: &Catalog, info: &SessionInfo, t: &Table) -> PgResult<Arc<PartDesc>> {
    if let Some(d) = cat.bounds.0.lock().unwrap_or_else(|e| e.into_inner()).get(&t.oid) {
        return Ok(d.clone());
    }
    let key = key_parts(cat, info, t).map_err(no_position)?;
    let mut parts = Vec::new();
    for c in cat.children_of(t.oid) {
        if let Some(b) = &c.bound {
            parts.push((c.oid, load_bound(cat, info, &key, b).map_err(no_position)?));
        }
    }
    let mut d = PartDesc::new(t, key, parts);
    if let Some(p) = t.parents.first().filter(|_| t.bound.is_some()).and_then(|o| cat.table_by_oid(*o)) {
        let above = desc(cat, info, p)?;
        if let Some(i) = above.parts.iter().position(|x| x.0 == t.oid) {
            d.above = Some((above, i, t.map_to(p)));
        }
    }
    let d = Arc::new(d);
    cat.bounds.0.lock().unwrap_or_else(|e| e.into_inner()).insert(t.oid, d.clone());
    Ok(d)
}

impl PartDesc {
    /// partition_bounds_create()
    fn new(t: &Table, key: Vec<KeyPart>, mut parts: Vec<(u32, Bound)>) -> PartDesc {
        let least = |v: &[Datum]| v.iter().filter(|d| !d.is_null()).min_by(|a, b| compare_datums(a, b)).cloned();
        parts.sort_by(|a, b| match (&a.1, &b.1) {
            (Bound::Default, Bound::Default) => Ordering::Equal,
            (Bound::Default, _) => Ordering::Greater,
            (_, Bound::Default) => Ordering::Less,
            (Bound::List(x), Bound::List(y)) => match (least(x), least(y)) {
                (Some(x), Some(y)) => compare_datums(&x, &y),
                (x, y) => y.is_some().cmp(&x.is_some()),
            },
            (Bound::Range(x, _), Bound::Range(y, _)) => cmp_bounds(x, true, y, true).cmp(&0),
            (Bound::Hash(m, r), Bound::Hash(n, s)) => (m, r).cmp(&(n, s)),
            _ => Ordering::Equal,
        });
        let mut d = PartDesc {
            oid: t.oid,
            name: t.name.clone(),
            strategy: t.partition_by.as_ref().map_or('r', |p| p.strategy),
            key,
            default: parts.iter().position(|p| p.1 == Bound::Default),
            null: parts.iter().position(|p| matches!(&p.1, Bound::List(v) if v.iter().any(Datum::is_null))),
            values: vec![],
            remainders: vec![],
            ranges: Default::default(),
            above: None,
            parts,
        };
        let greatest = d.parts.iter().map(|p| if let Bound::Hash(m, _) = p.1 { m } else { 0 }).max().unwrap_or(0);
        d.remainders = vec![None; greatest as usize];
        for (i, (_, b)) in d.parts.iter().enumerate() {
            match b {
                Bound::List(v) => d.values.extend(v.iter().filter(|x| !x.is_null()).map(|x| (x.clone(), i))),
                Bound::Hash(m, r) => (*r..greatest).step_by(*m as usize).for_each(|k| d.remainders[k as usize] = Some(i)),
                _ => {}
            }
        }
        // a char(n) compares without its trailing spaces
        for k in 0..d.key.len() {
            if matches!(d.key[k].ty, DataType::Char(_)) {
                d.values.iter_mut().for_each(|v| v.0 = trimmed(&v.0));
            }
        }
        d.values.sort_by(|a, b| compare_datums(&a.0, &b.0));
        d.ranges = crate::partprune::Bounds::new(&d.parts, &d.key);
        d
    }

    /// FormPartitionKeyDatum()
    pub fn values(&self, row: &Row, ctx: &ExecCtx) -> PgResult<Vec<Datum>> {
        self.key.iter().map(|k| eval(&k.expr, row, ctx, None)).collect()
    }

    /// get_partition_for_tuple()
    pub fn find(&self, vals: &[Datum], ctx: &ExecCtx) -> PgResult<Option<usize>> {
        let short: Vec<Datum>;
        let mut vals = vals;
        if self.key.iter().any(|k| matches!(k.ty, DataType::Char(_))) {
            short = vals.iter().zip(&self.key).map(|(d, k)| if matches!(k.ty, DataType::Char(_)) { trimmed(d) } else { d.clone() }).collect();
            vals = &short;
        }
        let found = match self.strategy {
            'h' => {
                if self.remainders.is_empty() {
                    return Ok(None);
                }
                let h = hash_values(&self.key, vals, Some(ctx))?;
                self.remainders[(h % self.remainders.len() as u64) as usize]
            }
            'l' if vals[0].is_null() => self.null,
            'l' => self.values.binary_search_by(|v| compare_datums(&v.0, &vals[0])).ok().map(|i| self.values[i].1),
            _ if vals.iter().any(Datum::is_null) => None,
            _ => self.ranges.find(vals),
        };
        self.agree(vals, found, ctx)?;
        Ok(found.or(self.default))
    }

    /// The bounds are searched in the built-in order of the type. A
    /// comparison function of a user has to say the same
    fn agree(&self, vals: &[Datum], found: Option<usize>, ctx: &ExecCtx) -> PgResult<()> {
        if self.strategy == 'h' || self.key.iter().all(|k| k.call.is_none()) || vals.iter().any(Datum::is_null) {
            return Ok(());
        }
        // (in the order of the partitions, where its bounds are is known)
        let sign = |k: &KeyPart, a: &Datum, b: &Datum| match &k.call {
            None => Ok(compare_datums(a, b) as i64),
            Some(f) => Ok(eval(f, &vec![a.clone(), b.clone()], ctx, None)?.as_i64().unwrap_or(0).signum()),
        };
        let against = |bound: &[RangeDatum]| -> PgResult<i64> {
            for ((k, v), b) in self.key.iter().zip(vals).zip(bound) {
                let c = match b {
                    RangeDatum::Min => 1,
                    RangeDatum::Max => -1,
                    RangeDatum::Value(b) => sign(k, v, b)?,
                };
                if c != 0 {
                    return Ok(c);
                }
            }
            Ok(0)
        };
        for (i, p) in self.parts.iter().enumerate() {
            let inside = match &p.1 {
                Bound::Range(lo, hi) => against(lo)? >= 0 && against(hi)? < 0,
                Bound::List(list) => list.iter().filter(|x| !x.is_null()).map(|x| sign(&self.key[0], &vals[0], x)).collect::<PgResult<Vec<_>>>()?.contains(&0),
                _ => continue,
            };
            if inside != (found == Some(i)) {
                return pg_err!(code::FEATURE_NOT_SUPPORTED, "partition keys whose comparison function has another order than the type are not implemented yet");
            }
        }
        Ok(())
    }

    /// check_new_partition_bound()
    pub fn check_new(&self, cat: &Catalog, name: &str, new: &Bound, spec: &BoundSpec) -> PgResult<()> {
        let at = crate::analyze::errpos;
        let bad = |m: String| PgError::new("42P17", m);
        let other = |i: usize| cat.table_by_oid(self.parts[i].0).map_or(String::new(), |t| names::bare(&t.name).to_string());
        let name = names::bare(name);
        let overlap = |i: usize, loc: Option<usize>| Err(at(bad(format!("partition \"{name}\" would overlap partition \"{}\"", other(i))), loc));
        match new {
            Bound::Default => match self.default {
                Some(d) => Err(at(bad(format!("partition \"{name}\" conflicts with existing default partition \"{}\"", other(d))), spec.loc.get())),
                None => Ok(()),
            },
            Bound::Hash(m, r) => {
                let all: Vec<(i32, i32)> = self.parts.iter().filter_map(|p| if let Bound::Hash(m, r) = p.1 { Some((m, r)) } else { None }).collect();
                if all.is_empty() {
                    return Ok(());
                }
                let wrong = |detail: String| Err(bad("every hash partition modulus must be a factor of the next larger modulus".into()).with_detail(detail));
                let after = all.partition_point(|x| *x <= (*m, *r));
                if after > 0 && m % all[after - 1].0 != 0 {
                    return wrong(format!("The new modulus {m} is not divisible by {}, the modulus of existing partition \"{}\".", all[after - 1].0, other(after - 1)));
                }
                if after < all.len() && all[after].0 % m != 0 {
                    return wrong(format!("The new modulus {m} is not a factor of {}, the modulus of existing partition \"{}\".", all[after].0, other(after)));
                }
                let greatest = self.remainders.len();
                match ((*r as usize % greatest)..greatest).step_by(*m as usize).find_map(|k| self.remainders[k]) {
                    Some(i) => overlap(i, spec.loc.get()),
                    None => Ok(()),
                }
            }
            Bound::List(v) => {
                let locs: Vec<Option<usize>> = if let BoundKind::List(l) = &spec.kind { l.iter().map(Expr::location).collect() } else { vec![] };
                for (k, d) in v.iter().enumerate() {
                    let hit = if d.is_null() { self.null } else { self.values.binary_search_by(|x| compare_datums(&x.0, d)).ok().map(|i| self.values[i].1) };
                    if let Some(i) = hit {
                        return overlap(i, locs.get(k).copied().flatten());
                    }
                }
                Ok(())
            }
            Bound::Range(l, u) => {
                let (ll, ul) = match &spec.kind {
                    BoundKind::Range(a, b) => (a.iter().map(Expr::location).collect::<Vec<_>>(), b.iter().map(Expr::location).collect::<Vec<_>>()),
                    _ => (vec![], vec![]),
                };
                let c = cmp_bounds(l, true, u, false);
                if c > 0 {
                    return Err(at(
                        bad(format!("empty range bound specified for partition \"{name}\"")).with_detail(format!("Specified lower bound {} is greater than or equal to upper bound {}.", range_sql(l), range_sql(u))),
                        ll.get(c as usize - 1).copied().flatten(),
                    ));
                }
                // the bounds in order, a lower one that is the upper one of the
                // partition before it only once: (bound, is_lower, partition)
                let mut bounds: Vec<(&Vec<RangeDatum>, bool, usize)> = vec![];
                for (i, (_, b)) in self.parts.iter().enumerate() {
                    let Bound::Range(pl, pu) = b else { continue };
                    if bounds.last().is_none_or(|x| x.0 != pl) {
                        bounds.push((pl, true, i));
                    }
                    bounds.push((pu, false, i));
                }
                // partition_range_bsearch(): the place in the error message is
                // that of its last comparison
                let (mut lo, mut hi, mut last) = (0, bounds.len(), 0);
                while lo < hi {
                    let mid = (lo + hi).div_ceil(2);
                    last = cmp_bounds(bounds[mid - 1].0, bounds[mid - 1].1, l, true);
                    if last > 0 {
                        hi = mid - 1;
                        continue;
                    }
                    lo = mid;
                    if last == 0 {
                        break;
                    }
                }
                match bounds.get(lo) {
                    Some((_, false, i)) => return overlap(*i, ll.get((last.unsigned_abs() as usize).max(1) - 1).copied().flatten()),
                    Some((next, true, i)) => {
                        let end = cmp_bounds(next, true, u, false);
                        if end < 0 {
                            return overlap(*i, ul.get(end.unsigned_abs() as usize - 1).copied().flatten());
                        }
                    }
                    None => {}
                }
                Ok(())
            }
        }
    }
}

// ----------------------------------------------------------------------
// Hashes
// ----------------------------------------------------------------------

/// compute_partition_hash_value()
pub fn hash_values(key: &[KeyPart], vals: &[Datum], ctx: Option<&ExecCtx>) -> PgResult<u64> {
    const SEED: u64 = 0x7A5B22367996DCFD;
    let mut row: u64 = 0;
    for (d, k) in vals.iter().zip(key) {
        if d.is_null() {
            continue;
        }
        let h = match (&k.call, ctx) {
            (None, _) => crate::adt::hashfn::hash_extended(d, &k.ty, SEED),
            (Some(f), Some(ctx)) => eval(f, &vec![d.clone(), Datum::Int8(SEED as i64)], ctx, None)?.as_i64().unwrap_or(0) as u64,
            (Some(_), None) => return Err(PgError::new(code::INTERNAL_ERROR, "a hash function cannot be called here")),
        };
        // hash_combine64()
        row ^= h.wrapping_add(0x49a0f4dd15e5a8e3).wrapping_add(row << 54).wrapping_add(row >> 7);
    }
    Ok(row)
}

// ----------------------------------------------------------------------
// Rows
// ----------------------------------------------------------------------

/// Which column of the partition each of the row's is in, applied
pub fn convert(row: &Row, map: &Option<Vec<usize>>, width: usize) -> Row {
    let Some(m) = map else { return row.clone() };
    let mut out = vec![Datum::Null; width];
    for (i, to) in m.iter().enumerate() {
        if *to != usize::MAX {
            out[*to] = row[i].clone();
        }
    }
    out
}

/// The other way: the partition's row as the partitioned table's
pub fn convert_back(row: &Row, map: &Option<Vec<usize>>) -> Row {
    match map {
        None => row.clone(),
        Some(m) => m.iter().map(|&i| row.get(i).cloned().unwrap_or(Datum::Null)).collect(),
    }
}

/// ExecFindPartition(): the table without partitions that a row of `t` goes
/// to
pub fn route<'c>(cat: &'c Catalog, info: &SessionInfo, t: &'c Table, row: &Row, ctx: &ExecCtx) -> PgResult<&'c Table> {
    let mut at = t;
    let mut own;
    let mut r = row;
    while at.partitioned() {
        let d = desc(cat, info, at)?;
        let vals = d.values(r, ctx)?;
        let Some(i) = d.find(&vals, ctx)? else { return Err(no_partition(cat, info, at, &vals)) };
        let next = cat.table_by_oid(d.parts[i].0).ok_or_else(|| PgError::new("XX000", "a partition is missing"))?;
        if next.partitioned() {
            own = convert(r, &at.map_to(next), next.columns.len());
            r = &own;
            at = next;
            continue;
        }
        return Ok(next);
    }
    Ok(at)
}

fn no_partition(cat: &Catalog, info: &SessionInfo, t: &Table, vals: &[Datum]) -> PgError {
    let e = PgError::new(code::CHECK_VIOLATION, format!("no partition of relation \"{}\" found for row", names::bare(&t.name)));
    // ExecBuildSlotPartitionKeyDescription(): not to who may not read it
    let p = t.partition_by.as_ref().expect("a partitioned table");
    let me = info.me.role;
    let readable = cat.sec.allows(crate::acl::Kind::Table, crate::acl::CLASS_REL, t.oid, me, crate::acl::SELECT)
        || p.keys.iter().all(|k| key_column(t, k).is_some_and(|c| cat.sec.column_allows(t.oid, &t.columns[c].name, me, crate::acl::SELECT)));
    if !readable {
        return e;
    }
    let vals: Vec<String> = vals
        .iter()
        .map(|d| match d.to_text() {
            None => "null".into(),
            // (at most 64 bytes of each)
            Some(s) if s.len() > 64 => {
                let mut n = 64;
                while !s.is_char_boundary(n) {
                    n -= 1;
                }
                format!("{}...", &s[..n])
            }
            Some(s) => s,
        })
        .collect();
    e.with_detail(format!("Partition key of the failing row contains ({}) = ({}).", key_def(t, true, true).unwrap_or_default(), vals.join(", ")))
}

/// ExecPartitionCheck(): does the row of a partition belong to it?
pub fn fits(cat: &Catalog, info: &SessionInfo, t: &Table, row: &Row, ctx: &ExecCtx) -> PgResult<bool> {
    let mut below = t;
    for a in cat.ancestors(t) {
        let d = desc(cat, info, a)?;
        let r = convert_back(row, &a.map_to(t));
        if d.find(&d.values(&r, ctx)?, ctx)?.map(|i| d.parts[i].0) != Some(below.oid) {
            return Ok(false);
        }
        below = a;
    }
    Ok(true)
}

/// ExecPartitionCheckEmitError()
pub fn check_fits(cat: &Catalog, info: &SessionInfo, t: &Table, row: &Row, ctx: &ExecCtx) -> PgResult<()> {
    if t.bound.is_none() || fits(cat, info, t, row, ctx)? {
        return Ok(());
    }
    Err(PgError::new(code::CHECK_VIOLATION, format!("new row for relation \"{}\" violates partition constraint", names::bare(&t.name))).with_row(t.oid, row))
}


/// The value of a char(n) as it is compared
pub fn trimmed(d: &Datum) -> Datum {
    match d {
        Datum::Text(s) => Datum::Text(s.trim_end_matches(' ').into()),
        d => d.clone(),
    }
}

pub fn same_type(d: Datum, ty: &DataType) -> Datum {
    match (&d, ty) {
        (Datum::Int2(_) | Datum::Int4(_) | Datum::Int8(_), t) if t.is_integer() => {
            let v = d.as_i64().unwrap_or(0);
            match t {
                DataType::Int2 => i16::try_from(v).map_or(d, Datum::Int2),
                DataType::Int4 => i32::try_from(v).map_or(d, Datum::Int4),
                _ => Datum::Int8(v),
            }
        }
        _ => d,
    }
}

pub fn flip(op: CmpOp) -> CmpOp {
    match op {
        CmpOp::Lt => CmpOp::Gt,
        CmpOp::Le => CmpOp::Ge,
        CmpOp::Gt => CmpOp::Lt,
        CmpOp::Ge => CmpOp::Le,
        op => op,
    }
}

pub fn conjuncts(e: &BExpr) -> Vec<&BExpr> {
    match e {
        BExpr::And(a, b) => {
            let mut v = conjuncts(a);
            v.extend(conjuncts(b));
            v
        }
        BExpr::Secure { expr, .. } => conjuncts(expr),
        e => vec![e],
    }
}

// ----------------------------------------------------------------------
// pg_get_partition_constraintdef()
// ----------------------------------------------------------------------

/// RelationGetPartitionQual(), over the table's row
pub fn constraint(cat: &Catalog, info: &SessionInfo, t: &Table) -> Vec<BExpr> {
    let mut made = Vec::new();
    for c in constraint_conditions(cat, info, t).unwrap_or_default().iter().filter(|c| !c.starts_with("satisfies_hash_partition")) {
        let mut b = Binder::plain(cat, info);
        b.push_table_scope(t, None);
        if let Ok(e) = crate::parser::parse_expr(c)
            && let Ok(e) = b.bind_bool(&e, "CHECK")
        {
            made.push(e);
        }
    }
    made
}

/// RelationGetPartitionQual(), as the conditions of a SQL expression
fn constraint_conditions(cat: &Catalog, info: &SessionInfo, t: &Table) -> PgResult<Vec<String>> {
    let Some(p) = t.parents.first().filter(|_| t.bound.is_some()).and_then(|o| cat.table_by_oid(*o)) else { return Ok(vec![]) };
    let mut out = constraint_conditions(cat, info, p)?;
    let d = desc(cat, info, p)?;
    let Some((_, bound)) = d.parts.iter().find(|x| x.0 == t.oid) else { return Ok(out) };
    let spec = p.partition_by.as_ref().expect("a partitioned table");
    let keys: Vec<String> = spec.keys.iter().map(|k| match (&k.name, &k.expr) {
        (Some(n), _) => names::stored(n),
        (_, Some(e)) => format!("({})", e.to_sql()),
        _ => String::new(),
    }).collect();
    let value = |d_: &Datum, k: usize| {
        let ty = crate::syscat::format_type(d.key[k].ty.oid(), Some(crate::syscat::typmod_of(&d.key[k].ty)));
        let c = d.key[k].collation;
        let own = if c == 0 || c == crate::collate::of_type(d.key[k].ty.oid()) { String::new() } else { format!(" COLLATE {}", names::stored(&crate::collate::stored(c))) };
        format!("{}::{ty}{own}", crate::syscat::quote_literal(&d_.to_text().unwrap_or_default()))
    };
    // make_partition_op_expr(): what has another collation than the key
    let plain = &keys;
    let keys: Vec<String> = keys.iter().enumerate().map(|(i, s)| {
        let natural = match (d.key[i].column, &spec.keys[i].expr) {
            (Some(c), _) => p.columns[c].collation(),
            (_, Some(e)) => crate::parse_expr::collation_of(e, p),
            _ => 0,
        };
        if d.key[i].collation == natural { s.clone() } else { format!("{s}::{}", crate::syscat::format_type(d.key[i].ty.oid(), None)) }
    }).collect();
    let not_null = |ks: &[String]| ks.iter().map(|k| format!("{k} IS NOT NULL")).collect::<Vec<_>>();
    let list = |vals: Vec<&Datum>, null: bool| -> Vec<String> {
        let (k, of) = (&keys[0], &plain[0]);
        let op = match vals.as_slice() {
            [] => None,
            [v] => Some(format!("{k} = {}", value(v, 0))),
            // (an array of arrays would be something else)
            v if matches!(d.key[0].ty, DataType::Array(_)) => Some(format!("({})", v.iter().map(|v| format!("{k} = {}", value(v, 0))).collect::<Vec<_>>().join(" OR "))),
            v => Some(format!("{k} = ANY (ARRAY[{}])", v.iter().map(|v| value(v, 0)).collect::<Vec<_>>().join(", "))),
        };
        match (null, op) {
            (false, Some(op)) => vec![format!("{of} IS NOT NULL"), op],
            (false, None) => vec![format!("{of} IS NOT NULL")],
            (true, Some(op)) => vec![format!("({of} IS NULL OR {op})")],
            (true, None) => vec![format!("{of} IS NULL")],
        }
    };
    let range = |l: &[RangeDatum], u: &[RangeDatum], for_default: bool| -> Vec<String> {
        let mut res = if for_default { vec![] } else { not_null(plain) };
        let n = keys.len();
        let mut i = 0;
        while i < n && let (RangeDatum::Value(a), RangeDatum::Value(b)) = (&l[i], &u[i]) && compare_datums(a, b) == Ordering::Equal {
            res.push(format!("{} = {}", keys[i], value(a, i)));
            i += 1;
        }
        let (mut lower_arms, mut upper_arms) = (vec![], vec![]);
        let (mut next_lower, mut next_upper) = (true, true);
        for arm in 0..n - i {
            let (mut la, mut ua) = (vec![], vec![]);
            for j in i..=i + arm {
                let last = j + 1 == n;
                if next_lower && let RangeDatum::Value(v) = &l[j] {
                    let op = if j - i < arm { "=" } else if last || l[j + 1] == RangeDatum::Min { ">=" } else { ">" };
                    la.push(format!("{} {op} {}", keys[j], value(v, j)));
                }
                if next_upper && let RangeDatum::Value(v) = &u[j] {
                    let op = if j - i < arm { "=" } else if !last && u[j + 1] == RangeDatum::Max { "<=" } else { "<" };
                    ua.push(format!("{} {op} {}", keys[j], value(v, j)));
                }
                if j - i == arm {
                    let more = |b: &[RangeDatum]| matches!(b[j], RangeDatum::Value(_)) && !last && matches!(b[j + 1], RangeDatum::Value(_));
                    next_lower = more(l);
                    next_upper = more(u);
                }
            }
            for (a, arms) in [(la, &mut lower_arms), (ua, &mut upper_arms)] {
                if !a.is_empty() {
                    arms.push(if a.len() > 1 { format!("({})", a.join(" AND ")) } else { a[0].clone() });
                }
            }
            if !next_lower && !next_upper {
                break;
            }
        }
        for arms in [lower_arms, upper_arms] {
            match arms.len() {
                0 => {}
                1 => {
                    let a = arms[0].strip_prefix('(').filter(|_| arms[0].contains(" AND ")).and_then(|a| a.strip_suffix(')')).unwrap_or(&arms[0]).to_string();
                    res.push(a);
                }
                _ => res.push(format!("({})", arms.join(" OR "))),
            }
        }
        if res.is_empty() { if for_default { not_null(plain) } else { vec!["true".into()] } } else { res }
    };
    match bound {
        Bound::Hash(m, r) => out.push(format!("satisfies_hash_partition('{}'::oid, {m}, {r}, {})", p.oid, plain.join(", "))),
        Bound::List(v) => out.extend(list(v.iter().filter(|d| !d.is_null()).collect(), v.iter().any(Datum::is_null))),
        Bound::Range(l, u) => out.extend(range(l, u, false)),
        Bound::Default if d.strategy == 'l' => {
            if !d.values.is_empty() || d.null.is_some() {
                out.push(format!("NOT ({})", list(d.values.iter().map(|v| &v.0).collect(), d.null.is_some()).join(" AND ")));
            }
        }
        Bound::Default => {
            let arms: Vec<String> = d
                .parts
                .iter()
                .filter_map(|x| if let Bound::Range(l, u) = &x.1 { Some(range(l, u, true)) } else { None })
                .map(|a| if a.len() > 1 { format!("({})", a.join(" AND ")) } else { a[0].clone() })
                .collect();
            if !arms.is_empty() {
                let mut all = not_null(plain);
                all.push(if arms.len() > 1 { format!("({})", arms.join(" OR ")) } else { arms[0].clone() });
                out.push(format!("NOT ({})", all.join(" AND ")));
            }
        }
    }
    Ok(out)
}

pub fn constraint_def(cat: &Catalog, info: &SessionInfo, t: &Table) -> Option<String> {
    let c = constraint_conditions(cat, info, t).ok()?;
    if c.is_empty() {
        return None;
    }
    let sql = c.join(" AND ");
    let e = crate::parser::parse_expr(&sql).ok()?;
    let mut s = crate::syscat::check_expr_sql(t, &e, false);
    if s.is_empty() {
        s = sql;
    }
    Some(s)
}

/// satisfies_hash_partition()
pub fn satisfies_hash(cat: &Catalog, info: &SessionInfo, args: &[Datum]) -> PgResult<Datum> {
    let bad = |m: String| PgError::new(code::INVALID_PARAMETER_VALUE, m);
    if args.iter().take(3).any(Datum::is_null) {
        return Ok(Datum::Null);
    }
    let int = |i: usize| args[i].as_i64().unwrap_or(0);
    let (oid, modulus, remainder) = (args[0].as_oid().unwrap_or(0), int(1), int(2));
    if modulus <= 0 {
        return Err(bad("modulus for hash partition must be an integer value greater than zero".into()));
    }
    if remainder < 0 {
        return Err(bad("remainder for hash partition must be an integer value greater than or equal to zero".into()));
    }
    if remainder >= modulus {
        return Err(bad("remainder for hash partition must be less than modulus".into()));
    }
    let Some(t) = cat.table_by_oid(oid) else {
        if crate::syscat::by_oid(oid).is_some() || cat.views.values().any(|v| v.oid == oid) {
            return Err(bad(format!("\"{}\" is not a hash partitioned table", crate::syscat::reg_name(cat, info, crate::types::RegKind::Class, oid).unwrap_or_default())));
        }
        return pg_err!("XX000", "could not open relation with OID {oid}");
    };
    if t.partition_by.as_ref().is_none_or(|p| p.strategy != 'h') {
        return Err(bad(format!("\"{}\" is not a hash partitioned table", names::bare(&t.name))));
    }
    let key = key_parts(cat, info, t)?;
    let vals = &args[3..];
    if vals.len() != key.len() {
        return Err(bad(format!("number of partitioning columns ({}) does not match number of partition keys provided ({})", key.len(), vals.len())));
    }
    let h = hash_values(&key, vals, Some(&ExecCtx::new(cat, &crate::exec::NoRows, &[], info)))?;
    Ok(Datum::Bool(h % modulus as u64 == remainder as u64))
}
