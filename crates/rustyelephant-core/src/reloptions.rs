//! The storage parameters of tables: a port of the checks of
//! src/backend/access/common/reloptions.c. They tune PostgreSQL's heap and
//! its autovacuum, of which only automatic ANALYZE is here: a table takes them,
//! and nothing comes of the others.
//!
//! Portions Copyright (c) 1996-2026, PostgreSQL Global Development Group
//! Portions Copyright (c) 1994, Regents of the University of California

use crate::error::{PgError, PgResult, code};

enum Kind {
    Bool,
    Int(i64, i64),
    Real(f64, f64),
    IndexCleanup,
    Buffering,
}

const MAX: i64 = i32::MAX as i64;

/// boolRelOpts, ternaryRelOpts, intRelOpts, realRelOpts and enumRelOpts of
/// RELOPT_KIND_HEAP, and whether RELOPT_KIND_TOAST has them too
const TABLE: &[(&str, bool, Kind)] = &[
    ("autovacuum_enabled", true, Kind::Bool),
    ("user_catalog_table", false, Kind::Bool),
    ("vacuum_truncate", true, Kind::Bool),
    ("fillfactor", false, Kind::Int(10, 100)),
    ("autovacuum_parallel_workers", false, Kind::Int(-1, 1024)),
    ("autovacuum_vacuum_threshold", true, Kind::Int(0, MAX)),
    ("autovacuum_vacuum_max_threshold", true, Kind::Int(-1, MAX)),
    ("autovacuum_vacuum_insert_threshold", true, Kind::Int(-1, MAX)),
    ("autovacuum_analyze_threshold", false, Kind::Int(0, MAX)),
    ("autovacuum_vacuum_cost_limit", true, Kind::Int(1, 10000)),
    ("autovacuum_freeze_min_age", true, Kind::Int(0, 1000000000)),
    ("autovacuum_multixact_freeze_min_age", true, Kind::Int(0, 1000000000)),
    ("autovacuum_freeze_max_age", true, Kind::Int(100000, 2000000000)),
    ("autovacuum_multixact_freeze_max_age", true, Kind::Int(10000, 2000000000)),
    ("autovacuum_freeze_table_age", true, Kind::Int(0, 2000000000)),
    ("autovacuum_multixact_freeze_table_age", true, Kind::Int(0, 2000000000)),
    ("log_autovacuum_min_duration", true, Kind::Int(-1, MAX)),
    ("log_autoanalyze_min_duration", false, Kind::Int(-1, MAX)),
    ("toast_tuple_target", false, Kind::Int(128, 8160)),
    ("parallel_workers", false, Kind::Int(0, 1024)),
    ("autovacuum_vacuum_cost_delay", true, Kind::Real(0.0, 100.0)),
    ("autovacuum_vacuum_scale_factor", true, Kind::Real(0.0, 100.0)),
    ("autovacuum_vacuum_insert_scale_factor", true, Kind::Real(0.0, 100.0)),
    ("autovacuum_analyze_scale_factor", false, Kind::Real(0.0, 100.0)),
    ("vacuum_max_eager_freeze_failure_rate", true, Kind::Real(0.0, 1.0)),
    ("vacuum_index_cleanup", true, Kind::IndexCleanup),
];

/// One parameter: [namespace.]name [= value]
#[derive(Debug, Clone, PartialEq)]
pub struct RelOption {
    pub namespace: Option<String>,
    pub name: String,
    pub value: Option<String>,
}

/// The same for the access methods
fn of_index(method: u32) -> &'static [(&'static str, Kind)] {
    use crate::opclasscmds::{BTREE, GIN, GIST, HASH, SPGIST};
    match method {
        BTREE => &[("deduplicate_items", Kind::Bool), ("fillfactor", Kind::Int(10, 100)), ("vacuum_cleanup_index_scale_factor", Kind::Real(0.0, 1e10))],
        GIST => &[("fillfactor", Kind::Int(10, 100)), ("buffering", Kind::Buffering)],
        HASH | SPGIST => &[("fillfactor", Kind::Int(10, 100))],
        GIN => &[("fastupdate", Kind::Bool), ("gin_pending_list_limit", Kind::Int(64, MAX / 1024 * 1024))],
        crate::brin::BRIN => &[("autosummarize", Kind::Bool), ("pages_per_range", Kind::Int(1, 131072))],
        _ => &[],
    }
}

/// index_opclass_options(): the parameters of an operator class
pub fn check_class_options(method: u32, class: &str, options: &[RelOption]) -> PgResult<()> {
    const SIGLEN: &[(&str, Kind)] = &[("siglen", Kind::Int(1, 2024))];
    if method == crate::brin::BRIN && class.ends_with("_bloom_ops") {
        return check(&[("n_distinct_per_range", Kind::Real(-1.0, i32::MAX as f64)), ("false_positive_rate", Kind::Real(0.0001, 0.25))], options);
    }
    if method == crate::brin::BRIN && class.ends_with("_minmax_multi_ops") {
        return check(&[("values_per_range", Kind::Int(8, 256))], options);
    }
    if method != crate::opclasscmds::GIST || class != "tsvector_ops" {
        return Err(invalid(format!("operator class {class} has no options")));
    }
    check(SIGLEN, options)
}

/// index_reloptions()
pub fn check_index_options(method: u32, options: &[RelOption]) -> PgResult<()> {
    check(of_index(method), options)
}

/// tablespace_reloptions()
pub fn check_space_options(options: &[RelOption]) -> PgResult<()> {
    let (cost, depth) = (|| Kind::Real(0.0, f64::MAX), || Kind::Int(0, 1000));
    check(&[("random_page_cost", cost()), ("seq_page_cost", cost()), ("effective_io_concurrency", depth()), ("maintenance_io_concurrency", depth())], options)
}

/// attribute_reloptions()
pub fn check_column_options(options: &[RelOption]) -> PgResult<()> {
    check(&[("n_distinct", Kind::Real(-1.0, f64::MAX)), ("n_distinct_inherited", Kind::Real(-1.0, f64::MAX))], options)
}

fn check(known: &[(&str, Kind)], options: &[RelOption]) -> PgResult<()> {
    if let Some(ns) = options.iter().find_map(|o| o.namespace.as_deref()) {
        return Err(invalid(format!("unrecognized parameter namespace \"{ns}\"")));
    }
    for (i, o) in options.iter().enumerate() {
        let Some((name, kind)) = known.iter().find(|t| t.0 == o.name) else {
            return Err(invalid(format!("unrecognized parameter \"{}\"", o.name)));
        };
        if options[..i].iter().any(|p| p.name == o.name) {
            return Err(invalid(format!("parameter \"{name}\" specified more than once")));
        }
        check_value(name, kind, o.value.as_deref().unwrap_or("true"))?;
    }
    Ok(())
}

/// transformRelOptions(): those that were there, changed by SET or RESET
pub fn changed(old: &[RelOption], given: &[RelOption], reset: bool) -> PgResult<Vec<RelOption>> {
    let mut out: Vec<RelOption> = old.iter().filter(|o| !given.iter().any(|g| g.name == o.name && g.namespace == o.namespace)).cloned().collect();
    if reset {
        if given.iter().any(|g| g.value.is_some()) {
            return Err(PgError::new(code::SYNTAX_ERROR, "RESET must not include values for parameters"));
        }
    } else {
        out.extend(given.iter().cloned());
    }
    Ok(out)
}

/// The options as they are stored in definitions
pub fn stored(options: &[RelOption]) -> String {
    if options.is_empty() {
        return String::new();
    }
    let q = crate::syscat::quote_ident;
    let one = |o: &RelOption| format!("{}{}{}", o.namespace.as_ref().map_or(String::new(), |n| q(n) + "."), q(&o.name), o.value.as_ref().map_or(String::new(), |v| format!(" = {}", crate::sequence::quote_literal(v))));
    format!(" WITH ({})", options.iter().map(one).collect::<Vec<_>>().join(", "))
}

/// pg_class.reloptions, of the relation itself or of its TOAST table
pub fn shown(options: &[RelOption], toast: bool) -> Vec<String> {
    options.iter().filter(|o| o.namespace.is_some() == toast && o.name != "oids").map(|o| format!("{}={}", o.name, o.value.as_deref().unwrap_or("true"))).collect()
}

/// flatten_reloptions()
pub fn flat(options: &[RelOption]) -> String {
    let one = |o: &RelOption| {
        let v = o.value.as_deref().unwrap_or("true");
        let q = crate::pgcat::quote_identifier(v);
        format!("{}={}", crate::pgcat::quote_identifier(&o.name), if q == v { q } else { crate::sequence::quote_literal(v) })
    };
    options.iter().filter(|o| o.namespace.is_none()).map(one).collect::<Vec<_>>().join(", ")
}

fn invalid(m: String) -> PgError {
    PgError::new(code::INVALID_PARAMETER_VALUE, m)
}

/// transformRelOptions() and heap_reloptions()
pub fn check_table_options(options: &[RelOption]) -> PgResult<()> {
    if let Some(ns) = options.iter().find_map(|o| o.namespace.as_deref().filter(|n| *n != "toast")) {
        return Err(invalid(format!("unrecognized parameter namespace \"{ns}\"")));
    }
    // the table's own come first, then those of its TOAST table
    for toast in [false, true] {
        let mine = || options.iter().filter(move |o| o.namespace.is_some() == toast);
        for (i, o) in mine().enumerate() {
            let value = o.value.as_deref().unwrap_or("true");
            if o.name == "oids" && !toast {
                // interpretOidsOption()
                if bool_value(value) == Some(true) {
                    return Err(PgError::new(code::FEATURE_NOT_SUPPORTED, "tables declared WITH OIDS are not supported"));
                }
                continue;
            }
            let Some((name, _, kind)) = TABLE.iter().find(|t| t.0 == o.name && (t.1 || !toast)) else {
                return Err(invalid(format!("unrecognized parameter \"{}\"", o.name)));
            };
            if mine().take(i).any(|p| p.name == o.name) {
                return Err(invalid(format!("parameter \"{name}\" specified more than once")));
            }
            check_value(name, kind, value)?;
        }
    }
    Ok(())
}

/// parse_bool(): on and off, and unique prefixes of the words
fn bool_value(v: &str) -> Option<bool> {
    let v = v.to_ascii_lowercase();
    let is = |word: &str, min: usize| v.len() >= min && word.starts_with(&v);
    if is("true", 1) || is("yes", 1) || v == "on" || v == "1" {
        Some(true)
    } else if is("false", 1) || is("no", 1) || is("off", 2) || v == "0" {
        Some(false)
    } else {
        None
    }
}

/// parse_one_reloption()
fn check_value(name: &str, kind: &Kind, value: &str) -> PgResult<()> {
    let bounds = |ok: bool, min: String, max: String| {
        if ok { Ok(()) } else { Err(invalid(format!("value {value} out of bounds for option \"{name}\"")).with_detail(format!("Valid values are between \"{min}\" and \"{max}\"."))) }
    };
    match kind {
        Kind::Bool => bool_value(value).map(|_| ()).ok_or_else(|| invalid(format!("invalid value for boolean option \"{name}\": {value}"))),
        Kind::Int(min, max) => {
            let v = value.parse::<f64>().ok().filter(|v| v.abs() <= MAX as f64 + 1.0).ok_or_else(|| invalid(format!("invalid value for integer option \"{name}\": {value}")))?;
            let v = v.round_ties_even() as i64;
            bounds((*min..=*max).contains(&v), min.to_string(), max.to_string())
        }
        Kind::Real(min, max) => {
            let v = value.parse::<f64>().map_err(|_| invalid(format!("invalid value for floating point option \"{name}\": {value}")))?;
            bounds((*min..=*max).contains(&v), format!("{min:.6}"), format!("{max:.6}"))
        }
        Kind::Buffering => {
            if ["on", "off", "auto"].iter().any(|x| x.eq_ignore_ascii_case(value)) {
                Ok(())
            } else {
                Err(invalid(format!("invalid value for enum option \"{name}\": {value}")).with_detail("Valid values are \"on\", \"off\", and \"auto\"."))
            }
        }
        Kind::IndexCleanup => {
            if ["auto", "on", "off", "true", "false", "yes", "no", "1", "0"].iter().any(|x| x.eq_ignore_ascii_case(value)) {
                Ok(())
            } else {
                Err(invalid(format!("invalid value for enum option \"{name}\": {value}")).with_detail("Valid values are \"on\", \"off\", and \"auto\"."))
            }
        }
    }
}
