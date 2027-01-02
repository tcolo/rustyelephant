//! Port of src/backend/statistics/relation_stats.c, attribute_stats.c,
//! extended_stats_funcs.c and stat_utils.c (PostgreSQL 19.0): statistics that
//! come from somewhere else, such as pg_dump --statistics.
//!
//! Portions Copyright (c) 1996-2026, PostgreSQL Global Development Group
//! Portions Copyright (c) 1994, Regents of the University of California

use crate::acl::{self, CLASS_DATABASE, Kind, MAINTAIN};
use crate::adt::json::Jb;
use crate::analyze::SessionInfo;
use crate::catalog::{Catalog, EXPR, Table};
use crate::error::{PgError, PgResult, code, notice_text};
use crate::exec::ExecCtx;
use crate::names;
use crate::opclasscmds::{BTREE, HASH, default_class};
use crate::statext::{Data, Item, Statext};
use crate::statistics::{ColumnStats, KIND_CORRELATION, KIND_DISTINCT_COUNTS, KIND_ELEMENTS, KIND_HISTOGRAM, KIND_MCV, KIND_RANGE_BOUNDS, KIND_RANGE_LENGTHS, Slot, slot_type};
use crate::storage::{LockMode, Storage, Txn};
use crate::types::{ArrayVal, DataType, Datum};

/// The functions
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Import {
    RestoreRelation,
    ClearRelation,
    RestoreAttribute,
    ClearAttribute,
    RestoreExtended,
    ClearExtended,
}

/// struct StatsArgInfo: the names of the arguments, and their types
type Info = &'static [(&'static str, u32)];

const TEXT: u32 = 25;
const BOOL: u32 = 16;
const INT4: u32 = 23;
const FLOAT4: u32 = 700;
const FLOAT4S: u32 = 1021;
const FLOAT8S: u32 = 1022;

const RELATION: Info = &[("schemaname", TEXT), ("relname", TEXT), ("relpages", INT4), ("reltuples", FLOAT4), ("relallvisible", INT4), ("relallfrozen", INT4)];

const ATTRIBUTE: Info = &[
    ("schemaname", TEXT),
    ("relname", TEXT),
    ("attname", TEXT),
    ("attnum", 21),
    ("inherited", BOOL),
    ("null_frac", FLOAT4),
    ("avg_width", INT4),
    ("n_distinct", FLOAT4),
    ("most_common_vals", TEXT),
    ("most_common_freqs", FLOAT4S),
    ("histogram_bounds", TEXT),
    ("correlation", FLOAT4),
    ("most_common_elems", TEXT),
    ("most_common_elem_freqs", FLOAT4S),
    ("elem_count_histogram", FLOAT4S),
    ("range_length_histogram", TEXT),
    ("range_empty_frac", FLOAT4),
    ("range_bounds_histogram", TEXT),
];

const CLEAR_ATTRIBUTE: Info = &[("schemaname", TEXT), ("relname", TEXT), ("attname", TEXT), ("inherited", BOOL)];

const EXTENDED: Info = &[
    ("schemaname", TEXT),
    ("relname", TEXT),
    ("statistics_schemaname", TEXT),
    ("statistics_name", TEXT),
    ("inherited", BOOL),
    ("n_distinct", 3361),
    ("dependencies", 3402),
    ("most_common_vals", 1009),
    ("most_common_freqs", FLOAT8S),
    ("most_common_base_freqs", FLOAT8S),
    ("exprs", 3802),
];

/// What the objects of exprs can have
const EXPRESSION: [&str; 13] = [
    "null_frac",
    "avg_width",
    "n_distinct",
    "most_common_vals",
    "most_common_freqs",
    "histogram_bounds",
    "correlation",
    "most_common_elems",
    "most_common_elem_freqs",
    "elem_count_histogram",
    "range_length_histogram",
    "range_empty_frac",
    "range_bounds_histogram",
];

struct Importer<'a> {
    cat: &'a Catalog,
    info: &'a SessionInfo,
    storage: &'a Storage,
    txn: &'a Txn,
    ctx: &'a ExecCtx<'a>,
    used: std::cell::RefCell<Vec<crate::trigger::Using>>,
}

/// The arguments by their names
struct Args {
    of: Info,
    values: Vec<Datum>,
}

impl Args {
    fn get(&self, name: &str) -> Option<&Datum> {
        self.of.iter().position(|a| a.0 == name).map(|i| &self.values[i]).filter(|d| !d.is_null())
    }
    fn has(&self, name: &str) -> bool {
        self.get(name).is_some()
    }
    fn text(&self, name: &str) -> Option<String> {
        self.get(name)?.to_text()
    }
    /// stats_check_required_arg()
    fn required(&self, name: &str) -> PgResult<String> {
        self.text(name).ok_or_else(|| PgError::new(code::INVALID_PARAMETER_VALUE, format!("argument \"{name}\" must not be null")))
    }
    fn flag(&self, name: &str) -> PgResult<bool> {
        self.required(name)?;
        Ok(self.get(name).and_then(Datum::as_bool).unwrap_or(false))
    }
}

fn array(d: &Datum) -> Option<&ArrayVal> {
    if let Datum::Array(a) = d { Some(a) } else { None }
}

/// ARR_NDIM()
fn dimensions(a: &ArrayVal) -> usize {
    match &a.dims {
        Some(d) => d.len(),
        None => !a.items.is_empty() as usize,
    }
}

fn reals(d: &Datum) -> Vec<f32> {
    array(d).map_or(vec![], |a| a.items.iter().filter_map(|v| v.as_f64()).map(|v| v as f32).collect())
}

fn float(d: &Datum) -> f32 {
    d.as_f64().unwrap_or(0.0) as f32
}

fn equals(ty: &DataType) -> Option<u32> {
    let base = crate::pgtype::base_type(ty);
    let known = crate::analyze::has_order(&base) || matches!(default_class(HASH, base.oid()), Ok(Some(_)));
    known.then(|| crate::pgcat::parse_oper::oper("=", base.oid(), base.oid()).ok().map(|o| o.oid)).flatten()
}

fn less(ty: &DataType) -> Option<u32> {
    let base = crate::pgtype::base_type(ty);
    let known = crate::analyze::has_order(&base) && (base.elem_type().is_some() || !matches!(default_class(BTREE, base.oid()), Ok(None)));
    known.then(|| crate::pgcat::parse_oper::oper("<", base.oid(), base.oid()).ok().map(|o| o.oid)).flatten()
}

/// statatt_get_elem_type()
fn element(ty: &DataType) -> Option<(DataType, u32)> {
    let base = crate::pgtype::base_type(ty);
    let e = if base == DataType::TsVector { DataType::Text } else { base.elem_type()? };
    let eq = equals(&e)?;
    Some((e, eq))
}

/// statatt_get_range_type()
fn is_range(ty: &DataType) -> bool {
    matches!(crate::pgtype::base_type(ty), DataType::Range(_) | DataType::Multirange(_))
}

/// statatt_set_slot()
fn set_slot(s: &mut ColumnStats, new: Slot) -> PgResult<()> {
    match s.slots.iter().position(|x| x.kind == new.kind) {
        Some(i) => s.slots[i] = new,
        None if s.slots.len() >= 5 => return Err(PgError::new("54000", "maximum number of statistics slots exceeded: 6")),
        None => s.slots.push(new),
    }
    Ok(())
}

/// What the arrays of an attribute are, or of an expression
struct Place {
    /// of an expression
    number: Option<i32>,
}

impl Importer<'_> {
    fn warning(&self, message: String, detail: Option<&str>, hint: Option<&str>, state: &str) {
        self.info.calls.notices.lock().unwrap_or_else(|e| e.into_inner()).push(("WARNING", notice_text(&message, detail, hint, state, None)));
    }
    fn warn(&self, message: String) {
        self.warning(message, None, None, code::INVALID_PARAMETER_VALUE);
    }
    fn warn_hint(&self, message: String, hint: &str) {
        self.warning(message, None, Some(hint), code::INVALID_PARAMETER_VALUE);
    }

    /// stats_fill_fcinfo_from_arg_pairs(): `types`: of the values. False:
    /// something was left out
    fn pairs(&self, of: Info, args: Vec<Datum>, types: &str) -> PgResult<(Args, bool)> {
        let mut values = vec![Datum::Null; of.len()];
        let (mut types, mut args): (Vec<u32>, _) = (types.split(' ').filter_map(|t| t.parse().ok()).collect(), args);
        // (VARIADIC and an array)
        if types.first() == Some(&0) {
            let all = args.pop().as_ref().and_then(array).map_or(vec![], |a| a.items.clone());
            types = vec![types.get(1).copied().unwrap_or(TEXT); all.len()];
            args = all;
        }
        let type_name = |t: u32| crate::syscat::format_type(t, None);
        if args.len() % 2 != 0 {
            return Err(PgError::new(code::INVALID_PARAMETER_VALUE, "variadic arguments must be name/value pairs").with_hint("Provide an even number of variadic arguments that can be divided into pairs."));
        }
        let mut whole = true;
        for i in (0..args.len()).step_by(2) {
            let Some(name) = args[i].to_text() else { return Err(PgError::new("22004", format!("name at variadic position {} is null", i + 1))) };
            if types[i] != TEXT {
                return Err(PgError::new(code::DATATYPE_MISMATCH, format!("name at variadic position {} has type {}, expected type text", i + 1, type_name(types[i]))));
            }
            if args[i + 1].is_null() || name.eq_ignore_ascii_case("version") {
                continue;
            }
            let Some(k) = of.iter().position(|a| a.0.eq_ignore_ascii_case(&name)) else {
                self.warning(format!("unrecognized argument name: \"{name}\""), None, None, "01000");
                whole = false;
                continue;
            };
            if types[i + 1] != of[k].1 {
                self.warning(format!("argument \"{name}\" has type {}, expected type {}", type_name(types[i + 1]), type_name(of[k].1)), None, None, "01000");
                whole = false;
                continue;
            }
            values[k] = std::mem::replace(&mut args[i + 1], Datum::Null);
        }
        Ok((Args { of, values }, whole))
    }

    /// RangeVarGetRelidExtended() with RangeVarCallbackForStats(): the table,
    /// and its index if that is meant. Both are locked
    fn relation(&self, schema: &str, name: &str) -> PgResult<(&Table, Option<crate::inherit::AnIndex>)> {
        let own = names::path();
        let key = names::key(if schema == names::TEMP { &own.temp } else { schema }, name);
        if let Some(s) = names::missing_schema(self.cat, &key).or_else(|| (schema == names::PUBLIC && !self.cat.schemas.contains_key(schema)).then_some(schema)) {
            return Err(names::no_schema(s));
        }
        let table = self.cat.tables.get(&key);
        let of_index = || self.cat.tables.values().filter(|t| names::schema_of(&t.name) == names::schema_of(&key)).find_map(|t| Some((t, crate::inherit::indexes(t).into_iter().find(|i| i.name == name)?)));
        let (t, index) = match table {
            Some(t) => (t, None),
            None => match of_index() {
                Some((t, i)) => (t, Some(i)),
                None => return Err(self.unsuitable(&key, name)),
            },
        };
        if !self.cat.sec.owns(self.info.me.role, CLASS_DATABASE, crate::syscat::DATABASE_OID) {
            acl::check_relation(self.cat, self.info, &t.name, MAINTAIN)?;
        }
        self.storage.lock_table(self.txn, t.oid, LockMode::ShareUpdateExclusive)?;
        // (functions of domains may run meanwhile)
        self.used.borrow_mut().push(crate::trigger::using(t.oid));
        if let Some(i) = &index {
            self.storage.lock_table(self.txn, i.oid, LockMode::ShareUpdateExclusive)?;
        }
        Ok((t, index))
    }

    fn unsuitable(&self, key: &str, name: &str) -> PgError {
        let Some((kind, _)) = acl::relation(self.cat, key) else {
            return PgError::new(code::UNDEFINED_TABLE, format!("relation \"{}.{name}\" does not exist", names::schema_of(key)));
        };
        let what = match kind {
            Kind::View => "views",
            Kind::Sequence => "sequences",
            _ => return PgError::new(code::FEATURE_NOT_SUPPORTED, "statistics of system tables cannot be restored"),
        };
        PgError::new(code::WRONG_OBJECT_TYPE, format!("cannot modify statistics for relation \"{name}\"")).with_detail(format!("This operation is not supported for {what}."))
    }

    // ------------------------------------------------------------------
    // relation_stats.c
    // ------------------------------------------------------------------

    /// relation_statistics_update()
    fn relation_update(&self, a: &Args) -> PgResult<bool> {
        let (schema, name) = (a.required("schemaname")?, a.required("relname")?);
        let (t, index) = self.relation(&schema, &name)?;
        let mut ok = true;
        let mut tuples = a.get("reltuples").map(float);
        if let Some(n) = tuples {
            let wrong = if !n.is_finite() {
                Some("must be a finite value")
            } else if n < -1.0 {
                Some("must not be less than -1.0")
            } else {
                None
            };
            if let Some(w) = wrong {
                self.warn(format!("argument \"reltuples\" {w}"));
                (ok, tuples) = (false, None);
            }
        }
        let int = |n: &str| a.get(n).and_then(Datum::as_i64).map(|n| n as i32);
        crate::statistics::update_sizes(self.storage, self.txn, index.map_or(t.oid, |i| i.oid), tuples, int("relpages"), int("relallvisible"), int("relallfrozen"))?;
        Ok(ok)
    }

    // ------------------------------------------------------------------
    // attribute_stats.c
    // ------------------------------------------------------------------

    /// The attributes of a relation: their names, the names that their
    /// statistics have and their types
    fn attributes(&self, t: &Table, index: &Option<crate::inherit::AnIndex>) -> PgResult<Vec<(String, String, DataType)>> {
        let Some(i) = index else { return Ok(t.columns.iter().map(|c| (c.name.clone(), c.name.clone(), c.ty.clone())).collect()) };
        let names = crate::indexing::column_names(t, &i.columns, i.more.as_deref());
        let own = t.indexes.iter().find(|x| x.oid == i.oid);
        let rule = match own {
            Some(x) => Some(self.cat.index_rules.get(self.cat, t, x)?),
            None => None,
        };
        let ty = |k: usize| match (i.columns[k], &rule) {
            (EXPR, Some(r)) => r.types[k].clone(),
            (c, _) => t.columns[c].ty.clone(),
        };
        Ok(names.into_iter().enumerate().map(|(k, n)| (n, crate::statistics::index_column(i.oid, k), ty(k))).collect())
    }

    /// attribute_statistics_update()
    fn attribute_update(&self, a: &Args) -> PgResult<bool> {
        let (schema, relname) = (a.required("schemaname")?, a.required("relname")?);
        let (t, index) = self.relation(&schema, &relname)?;
        let all = self.attributes(t, &index)?;
        let bad = |m: &str| Err(PgError::new(code::INVALID_PARAMETER_VALUE, m));
        let found = match (a.text("attname"), a.get("attnum").and_then(Datum::as_i64)) {
            (Some(_), Some(_)) => return bad("cannot specify both \"attname\" and \"attnum\""),
            (Some(n), None) => self.attribute(&all, index.is_some(), &n).map_err(|system| match system {
                true => PgError::new(code::FEATURE_NOT_SUPPORTED, format!("cannot modify statistics on system column \"{n}\"")),
                false => PgError::new(code::UNDEFINED_COLUMN, format!("column \"{n}\" of relation \"{relname}\" does not exist")),
            })?,
            (None, Some(n)) => {
                if let Some(c) = crate::syscat::system_column_by_number(n).filter(|_| index.is_none()) {
                    return Err(PgError::new(code::FEATURE_NOT_SUPPORTED, format!("cannot modify statistics on system column \"{c}\"")));
                }
                usize::try_from(n - 1).ok().filter(|i| *i < all.len()).ok_or_else(|| PgError::new(code::UNDEFINED_COLUMN, format!("column {n} of relation \"{relname}\" does not exist")))?
            }
            (None, None) => return bad("must specify either \"attname\" or \"attnum\""),
        };
        let inherited = a.flag("inherited")?;
        let (attname, id, ty) = &all[found];
        let mut ok = true;
        // stats_check_arg_array()
        let mut array_ok = |name: &str| {
            let Some(v) = a.get(name).and_then(array) else { return true };
            let wrong = if dimensions(v) != 1 {
                "must be a non-empty one-dimensional array"
            } else if v.items.iter().any(Datum::is_null) {
                "array must not contain null values"
            } else {
                return true;
            };
            self.warn(format!("argument \"{name}\" {wrong}"));
            ok = false;
            false
        };
        let mut mcv = a.has("most_common_vals") && a.has("most_common_freqs");
        let mut elements = a.has("most_common_elems") && a.has("most_common_elem_freqs");
        let mut counts = a.has("elem_count_histogram");
        let mut lengths = a.has("range_length_histogram") && a.has("range_empty_frac");
        mcv &= array_ok("most_common_freqs");
        elements &= array_ok("most_common_elem_freqs");
        counts &= array_ok("elem_count_histogram");
        // stats_check_arg_pair()
        for (x, y) in [("most_common_vals", "most_common_freqs"), ("most_common_elems", "most_common_elem_freqs"), ("range_length_histogram", "range_empty_frac")] {
            if a.has(x) != a.has(y) {
                let (none, other) = if a.has(x) { (y, x) } else { (x, y) };
                self.warn(format!("argument \"{none}\" must be specified when argument \"{other}\" is specified"));
                ok = false;
            }
        }
        let elem = element(ty);
        if (elements || counts) && elem.is_none() {
            self.warning(format!("could not determine element type of column \"{attname}\""), Some("Cannot set STATISTIC_KIND_MCELEM or STATISTIC_KIND_DECHIST."), None, "01000");
            (elements, counts, ok) = (false, false, false);
        }
        let lt = less(ty);
        let (mut histogram, mut correlation) = (a.has("histogram_bounds"), a.has("correlation"));
        if (histogram || correlation) && lt.is_none() {
            self.warning(format!("could not determine less-than operator for column \"{attname}\""), Some("Cannot set STATISTIC_KIND_HISTOGRAM or STATISTIC_KIND_CORRELATION."), None, code::INVALID_PARAMETER_VALUE);
            (histogram, correlation, ok) = (false, false, false);
        }
        let mut bounds = a.has("range_bounds_histogram");
        if (lengths || bounds) && !is_range(ty) {
            self.warning(format!("column \"{attname}\" is not a range type"), Some("Cannot set STATISTIC_KIND_RANGE_LENGTH_HISTOGRAM or STATISTIC_KIND_BOUNDS_HISTOGRAM."), None, code::INVALID_PARAMETER_VALUE);
            (lengths, bounds, ok) = (false, false, false);
        }
        let mut s = crate::statistics::find(self.storage, self.txn, t.oid, id, inherited)?.filter(|s| s.typ == ty.oid()).unwrap_or_else(|| empty(id, ty, inherited));
        a.get("null_frac").iter().for_each(|d| s.null_frac = float(d));
        a.get("avg_width").and_then(|d| d.as_i64()).iter().for_each(|n| s.width = *n as i32);
        a.get("n_distinct").iter().for_each(|d| s.distinct = float(d));
        let place = Place { number: None };
        let values = |name: &str, kind: i16, allow_empty: bool| self.values(&a.text(name).unwrap_or_default(), &slot_type(kind, ty), name, allow_empty, &place);
        let numbers = |name: &str| a.get(name).map_or(vec![], reals);
        if mcv {
            match values("most_common_vals", KIND_MCV, false)? {
                Some(v) if v.len() != numbers("most_common_freqs").len() => {
                    self.warn("could not parse \"most_common_vals\": incorrect number of elements (same as \"most_common_freqs\" required)".into());
                    ok = false;
                }
                Some(v) => set_slot(&mut s, Slot { kind: KIND_MCV, op: equals(ty).unwrap_or(0), numbers: numbers("most_common_freqs"), values: v })?,
                None => ok = false,
            }
        }
        if histogram {
            match values("histogram_bounds", KIND_HISTOGRAM, false)? {
                Some(v) => set_slot(&mut s, Slot { kind: KIND_HISTOGRAM, op: lt.unwrap_or(0), numbers: vec![], values: v })?,
                None => ok = false,
            }
        }
        if correlation {
            set_slot(&mut s, Slot { kind: KIND_CORRELATION, op: lt.unwrap_or(0), numbers: a.get("correlation").map(float).into_iter().collect(), values: vec![] })?;
        }
        let eq = elem.map_or(0, |e| e.1);
        if elements {
            match values("most_common_elems", KIND_ELEMENTS, true)? {
                Some(v) => set_slot(&mut s, Slot { kind: KIND_ELEMENTS, op: eq, numbers: numbers("most_common_elem_freqs"), values: v })?,
                None => ok = false,
            }
        }
        if counts {
            set_slot(&mut s, Slot { kind: KIND_DISTINCT_COUNTS, op: eq, numbers: numbers("elem_count_histogram"), values: vec![] })?;
        }
        if bounds {
            match values("range_bounds_histogram", KIND_RANGE_BOUNDS, false)? {
                Some(v) => set_slot(&mut s, Slot { kind: KIND_RANGE_BOUNDS, op: 0, numbers: vec![], values: v })?,
                None => ok = false,
            }
        }
        if lengths {
            match values("range_length_histogram", KIND_RANGE_LENGTHS, true)? {
                Some(v) => set_slot(&mut s, Slot { kind: KIND_RANGE_LENGTHS, op: 672, numbers: a.get("range_empty_frac").map(float).into_iter().collect(), values: v })?,
                None => ok = false,
            }
        }
        if !self.now(&|c| c.table_by_oid(t.oid).is_some_and(|t| index.is_some() || t.column_index(attname).is_some())) {
            return Err(PgError::new(code::UNDEFINED_COLUMN, format!("could not restore statistics for column \"{attname}\": it was dropped during the import")));
        }
        self.replace(t, &|n, i| n == id && i == inherited, vec![s])?;
        Ok(ok)
    }

    /// get_attnum(). Err: there is none, and is it a column of the system?
    fn attribute(&self, all: &[(String, String, DataType)], index: bool, name: &str) -> Result<usize, bool> {
        all.iter().position(|x| x.0 == name).ok_or(!index && acl::SYSTEM_COLUMNS.contains(&name))
    }

    fn replace(&self, t: &Table, gone: &dyn Fn(&str, bool) -> bool, new: Vec<ColumnStats>) -> PgResult<()> {
        crate::statistics::replace(self.storage, self.txn, t, gone, new)
    }

    /// pg_clear_attribute_stats()
    fn attribute_clear(&self, a: &Args) -> PgResult<()> {
        let (schema, relname, name) = (a.required("schemaname")?, a.required("relname")?, a.required("attname")?);
        let inherited = a.flag("inherited")?;
        let (t, index) = self.relation(&schema, &relname)?;
        let all = self.attributes(t, &index)?;
        let k = self.attribute(&all, index.is_some(), &name).map_err(|system| match system {
            true => PgError::new(code::FEATURE_NOT_SUPPORTED, format!("cannot clear statistics on system column \"{name}\"")),
            false => PgError::new(code::UNDEFINED_COLUMN, format!("column \"{name}\" of relation \"{relname}\" does not exist")),
        })?;
        self.replace(t, &|n, i| n == all[k].1 && i == inherited, vec![])
    }

    /// statatt_build_stavalues() and array_in_safe(): None: they are wrong,
    /// and a warning says so
    fn values(&self, s: &str, ty: &DataType, name: &str, allow_empty: bool, place: &Place) -> PgResult<Option<Vec<Datum>>> {
        let made = self.input(s, &DataType::Array(Box::new(ty.clone())));
        let made = match made {
            Ok(d) => d,
            Err(e) => return self.soft(e, name, place).map(|_| None),
        };
        let Some(v) = array(&made) else { return Ok(None) };
        let n = dimensions(v);
        let wrong = if n != 1 && !(allow_empty && n == 0) {
            Some(if allow_empty { "an empty or one-dimensional" } else { "a one-dimensional" })
        } else {
            None
        };
        match (wrong, place.number) {
            (Some(w), None) => self.warn(format!("\"{name}\" must be {w} array")),
            (Some(w), Some(x)) => self.warn(format!("could not import element \"{name}\" in expression {x}: must be {w} array")),
            (None, x) if v.items.iter().any(Datum::is_null) => match x {
                None => self.warn(format!("\"{name}\" array must not contain null values")),
                Some(x) => self.warn(format!("could not import element \"{name}\" in expression {x}: null value found")),
            },
            _ => return Ok(Some(v.items.clone())),
        }
        Ok(None)
    }

    /// InputFunctionCallSafe(): domains may call functions
    fn input(&self, s: &str, ty: &DataType) -> PgResult<Datum> {
        crate::adt::json::in_domain(crate::syscat::datum_in(self.cat, self.info, s, ty)?, ty, self.ctx)
    }

    /// The catalog as functions have left it
    fn now(&self, f: &dyn Fn(&Catalog) -> bool) -> bool {
        match &*self.info.calls.catalog.lock().unwrap_or_else(|e| e.into_inner()) {
            Some(c) => f(c),
            None => f(self.cat),
        }
    }

    /// An error of an input function is a warning here
    fn soft(&self, e: PgError, name: &str, place: &Place) -> PgResult<()> {
        if is_hard(&e) {
            return Err(e);
        }
        let hint = place.number.map(|x| format!("Element \"{name}\" in expression {x} could not be parsed.")).or(e.hint.clone());
        self.warning(e.message.clone(), e.detail.as_deref(), hint.as_deref(), e.sqlstate);
        Ok(())
    }

    // ------------------------------------------------------------------
    // extended_stats_funcs.c
    // ------------------------------------------------------------------

    /// get_pg_statistic_ext(), of this table. None: a warning says why
    fn object(&self, a: &Args, verb: &str) -> PgResult<Option<(&Table, &Statext)>> {
        let (schema, relname) = (a.required("schemaname")?, a.required("relname")?);
        let (of, name) = (a.required("statistics_schemaname")?, a.required("statistics_name")?);
        a.flag("inherited")?;
        let (t, index) = self.relation(&schema, &relname)?;
        let none = |m: String| {
            self.warning(m, None, None, code::UNDEFINED_OBJECT);
            Ok(None)
        };
        let builtin = matches!(of.as_str(), "pg_catalog" | "information_schema" | "pg_toast");
        if !builtin && !self.cat.schemas.contains_key(&of) {
            return none(format!("could not find schema \"{of}\""));
        }
        let key = names::key(&of, &name);
        let Some(s) = self.cat.statexts.iter().find(|s| s.key == key) else {
            return none(format!("could not find extended statistics object \"{of}.{name}\""));
        };
        if s.rel != t.oid || index.is_some() {
            self.warn(format!("could not {verb} extended statistics object \"{of}.{name}\": incorrect relation \"{schema}.{relname}\" specified"));
            return Ok(None);
        }
        Ok(Some((t, s)))
    }

    /// pg_clear_extended_stats()
    fn extended_clear(&self, a: &Args) -> PgResult<()> {
        let Some((t, s)) = self.object(a, "clear")? else { return Ok(()) };
        let inherited = a.flag("inherited")?;
        self.replace(t, &|n, i| crate::statext::object_of(n) == Some(s.oid) && i == inherited, vec![])
    }

    /// extended_statistics_update()
    fn extended_update(&self, a: &Args) -> PgResult<bool> {
        let Some((t, s)) = self.object(a, "restore")? else { return Ok(false) };
        let inherited = a.flag("inherited")?;
        let shown = format!("{}.{}", a.required("statistics_schemaname")?, a.required("statistics_name")?);
        let hint = format!("Extended statistics object \"{shown}\" does not support statistics of this type.");
        let mut ok = true;
        let mut supported = |arg: &str, kind: char| {
            let has = a.has(arg);
            if has && !s.kinds.contains(kind) {
                self.warn_hint(format!("cannot specify parameter \"{arg}\""), &hint);
                ok = false;
                return false;
            }
            has
        };
        let (ndistinct, dependencies) = (supported("n_distinct", 'd'), supported("dependencies", 'f'));
        const MCV: [&str; 3] = ["most_common_vals", "most_common_freqs", "most_common_base_freqs"];
        let given = MCV.iter().filter(|n| a.has(n)).count();
        let mut mcv = given == 3;
        let mut failed = false;
        if given > 0 && !s.kinds.contains('m') {
            self.warn_hint("cannot specify parameters \"most_common_vals\", \"most_common_freqs\", or \"most_common_base_freqs\"".into(), &hint);
            (mcv, failed) = (false, true);
        } else if given > 0 && !mcv {
            self.warn("could not use \"most_common_vals\", \"most_common_freqs\", and \"most_common_base_freqs\": missing one or more parameters".into());
            failed = true;
        }
        let expressions = supported("exprs", 'e');
        ok &= !failed;
        let Some(index) = s.as_index(t) else { return Err(PgError::new("XX000", "stxkeys references nonexistent attnum")) };
        let rule = self.cat.index_rules.get(self.cat, t, &index)?;
        let mut d = crate::statistics::find(self.storage, self.txn, t.oid, &crate::statext::data_name(s.oid), inherited)?.and_then(|c| Data::read(&c)).unwrap_or_default();
        d.types = rule.types.iter().map(DataType::oid).collect();
        // statext_ndistinct_validate(), statext_dependencies_validate()
        let sets = |arg: &str, ty: &str, deps: bool| -> PgResult<Option<Vec<(Vec<usize>, f64)>>> {
            let place = |n: i16| (0..rule.types.len()).find(|&i| s.attribute(t, i) == n as i64);
            let mut out = Vec::new();
            for (at, n) in crate::adt::mvstats::items(&a.text(arg).unwrap_or_default(), deps)? {
                let mut places = Vec::new();
                for x in at {
                    let Some(p) = place(x) else {
                        self.warning(format!("could not validate \"{ty}\" object: invalid attribute number {x} found"), None, None, code::INVALID_TEXT_REPRESENTATION);
                        return Ok(None);
                    };
                    places.push(p);
                }
                out.push((places, n));
            }
            Ok(Some(out))
        };
        if ndistinct {
            match sets("n_distinct", "pg_ndistinct", false)? {
                Some(l) => d.ndistinct = Some(l),
                None => ok = false,
            }
        }
        if dependencies {
            match sets("dependencies", "pg_dependencies", true)? {
                Some(l) => d.dependencies = Some(l),
                None => ok = false,
            }
        }
        if mcv {
            match self.mcv(a, &rule.types)? {
                Some(l) => d.mcv = Some(l),
                None => ok = false,
            }
        }
        let own = crate::statext::data_name(s.oid);
        let mut new = vec![d.write(s.oid, inherited)];
        let mut gone_too = false;
        if expressions {
            let first = s.columns.len();
            let exprs = a.get("exprs").cloned().unwrap_or(Datum::Null);
            match self.expressions(s, &rule.types[first..], first, &exprs, inherited)? {
                Some(l) => {
                    new.extend(l);
                    gone_too = true;
                }
                None => ok = false,
            }
        }
        if !self.now(&|c| c.statexts.iter().any(|x| x.oid == s.oid)) {
            return Err(PgError::new(code::UNDEFINED_OBJECT, format!("could not restore extended statistics object \"{shown}\": it was dropped during the import")));
        }
        self.replace(t, &|n, i| i == inherited && (n == own || gone_too && crate::statext::object_of(n) == Some(s.oid)), new)?;
        Ok(ok)
    }

    /// import_mcv() and statext_mcv_import()
    fn mcv(&self, a: &Args, types: &[DataType]) -> PgResult<Option<Vec<Item>>> {
        let none = |m: String| {
            self.warn(format!("could not parse array {m}"));
            Ok(None)
        };
        let get = |n: &str| a.get(n).and_then(array);
        let (Some(vals), Some(freqs), Some(bases)) = (get("most_common_vals"), get("most_common_freqs"), get("most_common_base_freqs")) else { return Ok(None) };
        let Some([(n, _), (width, _)]) = vals.dims.as_deref() else { return none("\"most_common_vals\": incorrect number of dimensions (2 required)".into()) };
        let (n, width) = (*n as usize, *width as usize);
        if width != types.len() {
            return none(format!("\"most_common_vals\": found {width} attributes but expected {}", types.len()));
        }
        // STATS_MCVLIST_MAX_ITEMS
        if n > 10000 {
            return none(format!("\"most_common_vals\": number of items ({n}) exceeds maximum (10000)"));
        }
        // check_mcvlist_array()
        for (name, v) in [("most_common_freqs", freqs), ("most_common_base_freqs", bases)] {
            if dimensions(v) != 1 {
                return none(format!("\"{name}\": incorrect number of dimensions (1 required)"));
            }
            if v.items.iter().any(Datum::is_null) {
                return none(format!("\"{name}\": NULL value found"));
            }
            if v.items.len() != n {
                return none(format!("\"{name}\": incorrect number of elements (same as \"most_common_vals\" required)"));
            }
        }
        let number = |v: &ArrayVal, i: usize| v.items[i].as_f64().unwrap_or(0.0);
        let mut out: Vec<Item> = (0..n).map(|i| Item { values: vec![Datum::Null; width], frequency: number(freqs, i), base: number(bases, i) }).collect();
        for (j, ty) in types.iter().enumerate() {
            for (i, item) in out.iter_mut().enumerate() {
                let Some(s) = vals.items[i * width + j].to_text() else { continue };
                match self.input(&s, ty) {
                    Ok(d) => item.values[j] = d,
                    Err(e) if is_hard(&e) => return Err(e),
                    Err(_) => {
                        self.warn(format!("could not parse MCV element \"{s}\": incorrect value"));
                        return Ok(None);
                    }
                }
            }
        }
        Ok(Some(out))
    }

    /// import_expressions(): None: nothing of it is used
    fn expressions(&self, s: &Statext, types: &[DataType], first: usize, d: &Datum, inherited: bool) -> PgResult<Option<Vec<ColumnStats>>> {
        let Datum::Jsonb(j) = d else { return Ok(None) };
        let Jb::Arr(items) = &**j else {
            self.warn("could not parse \"exprs\": root-level array required".into());
            return Ok(None);
        };
        if items.len() != types.len() {
            self.warn(format!("could not parse \"exprs\": incorrect number of elements ({} required)", types.len()));
            return Ok(None);
        }
        let (mut out, mut ok) = (Vec::new(), true);
        for (i, (item, ty)) in items.iter().zip(types).enumerate() {
            let number = -1 - i as i32;
            match item {
                Jb::Null => {}
                Jb::Arr(_) | Jb::Obj(_) => match self.expression(item, number, &crate::statistics::index_column(s.oid, first + i), ty, inherited)? {
                    Some(c) => out.push(c),
                    None => ok = false,
                },
                _ => {
                    self.warn(format!("could not parse \"exprs\": invalid element in expression {number}"));
                    return Ok(None);
                }
            }
        }
        Ok(ok.then_some(out))
    }

    /// import_pg_statistic()
    fn expression(&self, j: &Jb, number: i32, id: &str, ty: &DataType, inherited: bool) -> PgResult<Option<ColumnStats>> {
        let invalid = format!("could not parse \"exprs\": invalid element in expression {number}");
        let Jb::Obj(pairs) = j else {
            self.warn(invalid);
            return Ok(None);
        };
        let get = |n: &str| match j.get(n) {
            Some(Jb::Str(s)) => Some(s.as_str()),
            _ => None,
        };
        for n in EXPRESSION {
            if !matches!(j.get(n), None | Some(Jb::Null | Jb::Str(_))) {
                self.warn_hint(invalid, &format!("Value of element \"{n}\" must be a null or a string."));
                return Ok(None);
            }
        }
        if pairs.iter().any(|p| !EXPRESSION.contains(&p.0.as_str())) {
            self.warn(format!("could not import element in expression {number}: invalid key name"));
            return Ok(None);
        }
        for (x, y) in [("most_common_vals", "most_common_freqs"), ("most_common_elems", "most_common_elem_freqs"), ("range_length_histogram", "range_empty_frac")] {
            if get(x).is_some() != get(y).is_some() {
                self.warn_hint(invalid, &format!("\"{x}\" and \"{y}\" must be both either strings or nulls."));
                return Ok(None);
            }
        }
        let elem = element(ty);
        if (get("most_common_elems").is_some() || get("elem_count_histogram").is_some()) && elem.is_none() {
            self.warn(format!("could not parse \"exprs\": invalid element type in expression {number}"));
            return Ok(None);
        }
        if ["range_length_histogram", "range_empty_frac", "range_bounds_histogram"].iter().any(|n| get(n).is_some()) && !is_range(ty) {
            self.warn_hint(format!("could not parse \"exprs\": invalid data in expression {number}"), "\"range_length_histogram\", \"range_empty_frac\", and \"range_bounds_histogram\" can only be set for a range type.");
            return Ok(None);
        }
        let place = Place { number: Some(number) };
        // jbv_to_infunc_datum(). Some(None): it is wrong
        let scalar = |n: &str, ty: DataType| -> PgResult<Option<Option<Datum>>> {
            let Some(s) = get(n) else { return Ok(None) };
            match crate::types::datum_from_text(s, &ty) {
                Ok(d) => Ok(Some(Some(d))),
                Err(e) => self.soft(e, n, &place).map(|_| Some(None)),
            }
        };
        let values = |n: &str, kind: i16, empty: bool| self.values(get(n).unwrap_or_default(), &slot_type(kind, ty), n, empty, &place);
        let numbers = |n: &str| Ok::<_, PgError>(self.values(get(n).unwrap_or_default(), &DataType::Float4, n, false, &place)?.map(|v| v.iter().map(float).collect::<Vec<f32>>()));
        let mut s = empty(id, ty, inherited);
        for (n, t) in [("null_frac", DataType::Float4), ("avg_width", DataType::Int4), ("n_distinct", DataType::Float4)] {
            match scalar(n, t)? {
                None => {}
                Some(None) => return Ok(None),
                Some(Some(d)) => match n {
                    "null_frac" => s.null_frac = float(&d),
                    "avg_width" => s.width = d.as_i64().unwrap_or(0) as i32,
                    _ => s.distinct = float(&d),
                },
            }
        }
        if get("most_common_vals").is_some() {
            let (v, n) = (values("most_common_vals", KIND_MCV, false)?, numbers("most_common_freqs")?);
            let (Some(v), Some(n)) = (v, n) else { return Ok(None) };
            if v.len() != n.len() {
                self.warn("could not parse \"most_common_vals\": incorrect number of elements (same as \"most_common_freqs\" required)".into());
                return Ok(None);
            }
            s.slots.push(Slot { kind: KIND_MCV, op: equals(ty).unwrap_or(0), numbers: n, values: v });
        }
        if get("histogram_bounds").is_some() {
            let Some(v) = values("histogram_bounds", KIND_HISTOGRAM, false)? else { return Ok(None) };
            s.slots.push(Slot { kind: KIND_HISTOGRAM, op: less(ty).unwrap_or(0), numbers: vec![], values: v });
        }
        match scalar("correlation", DataType::Float4)? {
            None => {}
            Some(None) => return Ok(None),
            Some(Some(d)) => s.slots.push(Slot { kind: KIND_CORRELATION, op: less(ty).unwrap_or(0), numbers: vec![float(&d)], values: vec![] }),
        }
        let eq = elem.map_or(0, |e| e.1);
        if get("most_common_elems").is_some() {
            let (v, n) = (values("most_common_elems", KIND_ELEMENTS, true)?, numbers("most_common_elem_freqs")?);
            let (Some(values), Some(numbers)) = (v, n) else { return Ok(None) };
            s.slots.push(Slot { kind: KIND_ELEMENTS, op: eq, numbers, values });
        }
        if get("elem_count_histogram").is_some() {
            let Some(numbers) = numbers("elem_count_histogram")? else { return Ok(None) };
            s.slots.push(Slot { kind: KIND_DISTINCT_COUNTS, op: eq, numbers, values: vec![] });
        }
        if get("range_bounds_histogram").is_some() {
            let Some(values) = values("range_bounds_histogram", KIND_RANGE_BOUNDS, false)? else { return Ok(None) };
            s.slots.push(Slot { kind: KIND_RANGE_BOUNDS, op: 0, numbers: vec![], values });
        }
        if get("range_length_histogram").is_some() {
            let Some(Some(empty)) = scalar("range_empty_frac", DataType::Float4)? else { return Ok(None) };
            let Some(values) = values("range_length_histogram", KIND_RANGE_LENGTHS, true)? else { return Ok(None) };
            s.slots.push(Slot { kind: KIND_RANGE_LENGTHS, op: 672, numbers: vec![float(&empty)], values });
        }
        if s.slots.len() > 5 {
            return Err(PgError::new("54000", "maximum number of statistics slots exceeded: 6"));
        }
        Ok(Some(s))
    }
}

/// Is it an error of more than the value: of the server, or of a function
/// that a domain calls?
fn is_hard(e: &PgError) -> bool {
    matches!(&e.sqlstate[..2], "XX" | "57" | "54" | "55") || e.context.iter().any(|c| c.contains("function "))
}

/// statatt_init_empty_tuple()
fn empty(id: &str, ty: &DataType, inherited: bool) -> ColumnStats {
    ColumnStats { name: id.to_string(), typ: ty.oid(), inherited, null_frac: 0.0, width: 0, distinct: 0.0, slots: vec![] }
}

/// `args` begin with the types of the others if they are pairs
pub fn call(f: Import, mut args: Vec<Datum>, ctx: &ExecCtx) -> PgResult<Datum> {
    let Some((storage, txn)) = ctx.rows.transaction() else { return crate::pg_err!(code::FEATURE_NOT_SUPPORTED, "statistics cannot be changed here") };
    let m = Importer { cat: ctx.catalog, info: ctx.session, storage, txn, ctx, used: Default::default() };
    let of = match f {
        Import::RestoreRelation | Import::ClearRelation => RELATION,
        Import::RestoreAttribute => ATTRIBUTE,
        Import::ClearAttribute => CLEAR_ATTRIBUTE,
        Import::RestoreExtended | Import::ClearExtended => EXTENDED,
    };
    if matches!(f, Import::RestoreRelation | Import::RestoreAttribute | Import::RestoreExtended) {
        let types = args.remove(0).to_text().unwrap_or_default();
        let (a, whole) = m.pairs(of, args, &types)?;
        let ok = match f {
            Import::RestoreRelation => m.relation_update(&a)?,
            Import::RestoreAttribute => m.attribute_update(&a)?,
            _ => m.extended_update(&a)?,
        };
        return Ok(Datum::Bool(ok && whole));
    }
    if f == Import::ClearRelation {
        args.extend([Datum::Int4(0), Datum::Float4(-1.0), Datum::Int4(0), Datum::Int4(0)]);
    }
    args.resize(of.len(), Datum::Null);
    let a = Args { of, values: args };
    match f {
        Import::ClearRelation => m.relation_update(&a).map(|_| ())?,
        Import::ClearAttribute => m.attribute_clear(&a)?,
        _ => m.extended_clear(&a)?,
    }
    Ok(Datum::Text(String::new()))
}
