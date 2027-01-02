//! CREATE COLLATION: a port of DefineCollation() of
//! src/backend/commands/collationcmds.c (PostgreSQL 19.0). The other
//! commands are in tsearch/commands.rs, with those of the other objects that
//! have a name, a schema and an owner.
//!
//! Portions Copyright (c) 1996-2026, PostgreSQL Global Development Group
//! Portions Copyright (c) 1994, Regents of the University of California

use crate::analyze::errpos;
use crate::ast::{DefElem, Loc};
use crate::catalog::Catalog;
use crate::collate::{self, Collation};
use crate::error::{code, PgError, PgResult};
use crate::operatorcmds::{def_bool, def_name, def_string};
use crate::pg_err;
use crate::tsearch::objects::{existing, Body, Class};

/// The options of CREATE COLLATION; `locs`: where they are in the text
pub fn define(cat: &Catalog, defs: &[DefElem], locs: &[Loc]) -> PgResult<Collation> {
    const KNOWN: [&str; 8] = ["from", "locale", "lc_collate", "lc_ctype", "provider", "deterministic", "rules", "version"];
    let mut given: [Option<&DefElem>; 8] = [None; 8];
    for (k, d) in defs.iter().enumerate() {
        let at = locs.get(k).and_then(|l| l.get());
        let Some(i) = KNOWN.iter().position(|n| *n == d.name) else {
            return Err(errpos(PgError::new(code::SYNTAX_ERROR, format!("collation attribute \"{}\" not recognized", d.name)), at));
        };
        if given[i].is_some() {
            return Err(errpos(PgError::new(code::SYNTAX_ERROR, "conflicting or redundant options"), at));
        }
        given[i] = Some(d);
    }
    let [from, locale, lc_collate, lc_ctype, provider, deterministic, rules, version] = given;
    let redundant = |detail: &str| PgError::new(code::SYNTAX_ERROR, "conflicting or redundant options").with_detail(detail);
    if locale.is_some() && (lc_collate.is_some() || lc_ctype.is_some()) {
        return Err(redundant("LOCALE cannot be specified together with LC_COLLATE or LC_CTYPE."));
    }
    if from.is_some() && defs.len() != 1 {
        return Err(redundant("FROM cannot be specified together with any other options."));
    }
    let invalid = |m: String| PgError::new("42P17", m);
    let missing = |what: &str| invalid(format!("parameter \"{what}\" must be specified"));
    let text = |d: Option<&DefElem>| d.map(def_string).transpose();
    let mut c = if let Some(d) = from {
        let o = existing(cat, Class::Collation, &def_name(d)?)?;
        let Body::Collation(c) = &o.body else { unreachable!() };
        if c.provider == 'd' {
            return Err(invalid("collation \"default\" cannot be copied".into()));
        }
        Collation { version: None, ..c.clone() }
    } else {
        let named = text(provider)?;
        let deterministic = deterministic.map(def_bool).transpose()?.unwrap_or(true);
        let (rules, version) = (text(rules)?, text(version)?);
        let provider = match named.as_deref().map(str::to_ascii_lowercase).as_deref() {
            None | Some("libc") => 'c',
            Some("builtin") => 'b',
            Some("icu") => 'i',
            _ => return Err(invalid(format!("unrecognized collation provider: {}", named.unwrap_or_default()))),
        };
        let locale = text(locale)?;
        let (mut collate, mut ctype, mut name) = if provider == 'c' { (locale.clone(), locale, None) } else { (None, None, locale) };
        collate = text(lc_collate)?.or(collate);
        ctype = text(lc_ctype)?.or(ctype);
        if provider == 'c' {
            if collate.is_none() {
                return Err(missing("lc_collate"));
            }
            if ctype.is_none() {
                return Err(missing("lc_ctype"));
            }
        } else {
            let n = name.as_deref().ok_or_else(|| missing("locale"))?;
            // builtin_validate_locale()
            if provider == 'b' {
                name = Some(
                    match n {
                        "C" => "C",
                        "C.UTF-8" | "C.UTF8" => "C.UTF-8",
                        "PG_UNICODE_FAST" => "PG_UNICODE_FAST",
                        _ => return pg_err!(code::WRONG_OBJECT_TYPE, "invalid locale name \"{n}\" for builtin provider"),
                    }
                    .to_string(),
                );
            }
        }
        if !deterministic && provider != 'i' {
            return pg_err!(code::FEATURE_NOT_SUPPORTED, "nondeterministic collations not supported with this provider");
        }
        if rules.is_some() && provider != 'i' {
            return Err(invalid("ICU rules cannot be specified unless locale provider is ICU".into()));
        }
        let encoding = match provider {
            'c' => 6,
            'b' if name.as_deref() != Some("C") => 6,
            _ => -1,
        };
        Collation { provider, deterministic, encoding, collate, ctype, locale: name, rules, version }
    };
    let actual = c.actual_version();
    c.version = c.version.take().or_else(|| actual.clone());
    // pg_newlocale_from_collation(): can it be used?
    c.ctype()?;
    match (&c.version, &actual) {
        (Some(v), Some(a)) if v != a => collate::version_differs(v, a),
        (Some(_), None) => return pg_err!(code::INTERNAL_ERROR, "collation has no actual version, but a version was recorded"),
        _ => {}
    }
    Ok(c)
}
