//! Full-text search: what turns texts into tsvector and tsquery values (the
//! types themselves are in adt/tsvector.rs and adt/tsquery.rs).
//!
//! Portions Copyright (c) 1996-2026, PostgreSQL Global Development Group
//! Portions Copyright (c) 1994, Regents of the University of California

pub mod commands;
pub mod dictionary;
pub mod files;
mod nonspacing;
pub mod objects;
pub mod parser;
pub mod search;
pub mod spell;
mod tables;

use crate::adt::json::{self, JNode, JVal, Jb};
use crate::adt::tsquery::{self, Item, Rewrite, Syntax, TsQuery};
use crate::adt::tsvector::{self, Stat, TsVector};
use crate::catalog::{Catalog, Row};
use crate::error::{code, PgError, PgResult};
use crate::pg_err;
use crate::exec::ExecCtx;
use crate::names;
use crate::types::{ArrayVal, DataType, Datum, RegKind, RegName};
use objects::{Body, Class};
use search::{Config, Options, Parsed};
use std::cell::RefCell;

thread_local! {
    static NOTICES: RefCell<Vec<String>> = const { RefCell::new(vec![]) };
}

/// ereport(NOTICE), from where the session is not at hand
pub fn notice(m: String) {
    NOTICES.with_borrow_mut(|n| n.push(m));
}

/// Those since the last call
pub fn take_notices() -> Vec<String> {
    NOTICES.with_borrow_mut(std::mem::take)
}

/// The functions that need the catalog. Those with a configuration have it
/// as their first argument, or take the current one
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Func {
    CurrentConfig,
    Lexize,
    Vector,
    JsonVector { flags: bool },
    /// The syntax, and whether & joins the words that a word becomes (<->)
    Query(Syntax, bool),
    Headline,
    JsonHeadline,
    Visible(Class),
    RewriteQuery,
    /// text @@ tsquery, or text @@ text
    Match { words: bool },
}

const STRING: u8 = 1;
const NUMERIC: u8 = 2;
const BOOL: u8 = 4;
const KEY: u8 = 8;

/// parse_jsonb_index_flags()
fn json_flags(j: &Jb) -> PgResult<u8> {
    const HINT: &str = "Possible values are: \"string\", \"numeric\", \"boolean\", \"key\", and \"all\".";
    let list = match j {
        Jb::Obj(_) => return pg_err!(code::INVALID_PARAMETER_VALUE, "wrong flag type, only arrays and scalars are allowed"),
        Jb::Arr(l) => l.as_slice(),
        j => std::slice::from_ref(j),
    };
    let mut flags = 0;
    for x in list {
        let Jb::Str(s) = x else { return Err(PgError::new(code::INVALID_PARAMETER_VALUE, "flag array element is not a string").with_hint(HINT)) };
        flags |= match s.to_ascii_lowercase().as_str() {
            "all" => STRING | NUMERIC | BOOL | KEY,
            "key" => KEY,
            "string" => STRING,
            "numeric" => NUMERIC,
            "boolean" => BOOL,
            _ => return Err(PgError::new(code::INVALID_PARAMETER_VALUE, format!("wrong flag in flag array: \"{s}\"")).with_hint(HINT)),
        };
    }
    Ok(flags)
}

/// iterate_jsonb_values()
fn jsonb_values(j: &Jb, flags: u8, f: &mut dyn FnMut(&str) -> PgResult<()>) -> PgResult<()> {
    match j {
        Jb::Str(s) if flags & STRING != 0 => f(s),
        Jb::Num(n) if flags & NUMERIC != 0 => f(&n.to_string()),
        Jb::Bool(b) if flags & BOOL != 0 => f(if *b { "true" } else { "false" }),
        Jb::Arr(l) => l.iter().try_for_each(|x| jsonb_values(x, flags, f)),
        Jb::Obj(l) => l.iter().try_for_each(|(k, v)| {
            if flags & KEY != 0 {
                f(k)?;
            }
            jsonb_values(v, flags, f)
        }),
        _ => Ok(()),
    }
}

/// iterate_json_values()
fn json_values(j: &JNode, src: &str, flags: u8, f: &mut dyn FnMut(&str) -> PgResult<()>) -> PgResult<()> {
    match &j.v {
        JVal::Str(s) if flags & STRING != 0 => f(s),
        JVal::Num if flags & NUMERIC != 0 => f(j.raw(src)),
        JVal::Bool(b) if flags & BOOL != 0 => f(if *b { "true" } else { "false" }),
        JVal::Arr(l) => l.iter().try_for_each(|x| json_values(x, src, flags, f)),
        JVal::Obj(l) => l.iter().try_for_each(|(k, v)| {
            if flags & KEY != 0 {
                f(k)?;
            }
            json_values(v, src, flags, f)
        }),
        _ => Ok(()),
    }
}

/// transform_jsonb_string_values()
fn jsonb_changed(j: &Jb, f: &mut dyn FnMut(&str) -> PgResult<String>) -> PgResult<Jb> {
    Ok(match j {
        Jb::Str(s) => Jb::Str(f(s)?),
        Jb::Arr(l) => Jb::Arr(l.iter().map(|x| jsonb_changed(x, f)).collect::<PgResult<_>>()?),
        Jb::Obj(l) => Jb::Obj(l.iter().map(|(k, v)| Ok((k.clone(), jsonb_changed(v, f)?))).collect::<PgResult<_>>()?),
        j => j.clone(),
    })
}

/// transform_json_string_values()
fn json_changed(j: &JNode, src: &str, out: &mut String, f: &mut dyn FnMut(&str) -> PgResult<String>) -> PgResult<()> {
    match &j.v {
        JVal::Str(s) => json::escape_json(out, &f(s)?),
        JVal::Arr(l) => {
            out.push('[');
            for (i, x) in l.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                json_changed(x, src, out, f)?;
            }
            out.push(']');
        }
        JVal::Obj(l) => {
            out.push('{');
            for (i, (k, v)) in l.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                json::escape_json(out, k);
                out.push(':');
                json_changed(v, src, out, f)?;
            }
            out.push('}');
        }
        _ => out.push_str(j.raw(src)),
    }
    Ok(())
}

fn text(d: &Datum) -> std::borrow::Cow<'_, str> {
    match d {
        Datum::Text(s) => s.as_str().into(),
        d => d.to_text().unwrap_or_default().into(),
    }
}

fn a_query(d: &Datum) -> PgResult<&TsQuery> {
    if let Datum::TsQuery(q) = d { Ok(q) } else { pg_err!(code::INTERNAL_ERROR, "tsquery argument expected") }
}

pub fn call(f: Func, args: &[Datum], ctx: &ExecCtx) -> PgResult<Datum> {
    let (cat, session) = (ctx.catalog, ctx.session);
    // the functions of an older catalog could have run in between
    objects::set_user_objects(cat.tsearch.clone());
    names::enter(cat, session);
    // the arguments after the configuration
    let given = matches!(args.first(), Some(Datum::Reg(..)));
    let a = if given { &args[1..] } else { args };
    let config = || objects::config(if given { args[0].as_oid().unwrap_or(0) } else { objects::current(cat, session)? });
    Ok(match f {
        Func::CurrentConfig => Datum::Reg(objects::current(cat, session)?, RegName::Of(RegKind::Config)),
        Func::Visible(class) => objects::visible(cat, class, args[0].as_oid().unwrap_or(0)).map_or(Datum::Null, Datum::Bool),
        Func::Lexize => lexize(args[0].as_oid().unwrap_or(0), &text(&args[1]))?,
        Func::Vector => tsvector::datum(search::to_tsvector(&*config()?, &text(&a[0]))?),
        Func::JsonVector { flags } => {
            let flags = match (flags, a.get(1)) {
                (true, Some(Datum::Jsonb(j))) => json_flags(j)?,
                _ => STRING,
            };
            let config = config()?;
            let mut p = Parsed::default();
            let mut add = |s: &str| p.add_part(&config, s);
            match &a[0] {
                Datum::Jsonb(j) => jsonb_values(j, flags, &mut add)?,
                d => {
                    let s = text(d);
                    json_values(&json::parse(&s, true)?, &s, flags, &mut add)?;
                }
            }
            tsvector::datum(p.vector()?)
        }
        Func::Query(syntax, and) => tsquery::datum(search::to_tsquery(&*config()?, &text(&a[0]), syntax, if and { Item::AND } else { Item::PHRASE })?.items),
        Func::Headline | Func::JsonHeadline => {
            let config: std::sync::Arc<Config> = config()?;
            let query = a_query(&a[1])?;
            // (without a word to mark, nothing asks for the options)
            let options = || a.get(2).map_or_else(|| Ok(vec![]), |o| objects::read_options(&text(o)));
            if f == Func::Headline {
                return Ok(Datum::Text(search::headline(&config, &text(&a[0]), query, &Options::new(&options()?)?)?));
            }
            let list = options()?;
            let mut mark = |s: &str| search::headline(&config, s, query, &Options::new(&list)?);
            match &a[0] {
                Datum::Jsonb(j) => json::datum(jsonb_changed(j, &mut mark)?),
                d => {
                    let s = text(d);
                    let mut out = String::new();
                    json_changed(&json::parse(&s, true)?, &s, &mut out, &mut mark)?;
                    Datum::Text(out)
                }
            }
        }
        // ts_match_tq() and ts_match_tt()
        Func::Match { words } => {
            let config = objects::config(objects::current(cat, session)?)?;
            let v = search::to_tsvector(&config, &text(&args[0]))?;
            if words {
                Datum::Bool(tsvector::matches(&v, &search::to_tsquery(&config, &text(&args[1]), Syntax::Plain, Item::AND)?)?)
            } else {
                Datum::Bool(tsvector::matches(&v, a_query(&args[1])?)?)
            }
        }
        // tsquery_rewrite_query()
        Func::RewriteQuery => {
            let q = a_query(&args[0])?;
            if q.items.is_empty() {
                return Ok(args[0].clone());
            }
            let (types, rows) = run(&text(&args[1]), ctx)?;
            if types != [DataType::TsQuery, DataType::TsQuery] {
                return pg_err!(code::INVALID_PARAMETER_VALUE, "ts_rewrite query must return two tsquery columns");
            }
            let mut r = Rewrite::new(q)?;
            for row in &rows {
                if let [Datum::TsQuery(what), Datum::TsQuery(by)] = row.as_slice()
                    && !what.items.is_empty()
                {
                    r.step(what, by, true)?;
                }
            }
            tsquery::datum(r.done())
        }
    })
}

/// ts_lexize()
fn lexize(dictionary: u32, word: &str) -> PgResult<Datum> {
    let d = objects::dictionary(dictionary)?;
    let mut state = dictionary::State::default();
    let mut found = d.lexize(word, Some(&mut state))?;
    if state.get_next {
        // it wants the next word, but there is none
        state.is_end = true;
        if let Some(more) = d.lexize(word, Some(&mut state))? {
            found = Some(more);
        }
    }
    let array = |l: Vec<dictionary::Lexeme>| ArrayVal::new(l.into_iter().map(|x| Datum::Text(x.word)).collect(), &DataType::Text);
    Ok(found.map_or(Datum::Null, array))
}

/// SPI_cursor_open() of a query without parameters: the types of its columns
/// and its rows
fn run(sql: &str, ctx: &ExecCtx) -> PgResult<(Vec<DataType>, Vec<Row>)> {
    let mut list = crate::parser::parse(sql)?;
    let (Some(stmt), true) = (list.pop(), list.is_empty()) else { return pg_err!("42P11", "cannot open multi-query plan as cursor") };
    if !matches!(&stmt, crate::ast::Statement::Select(s) if crate::ast::modifying(&s.with).is_none()) {
        return pg_err!("42P11", "cannot open {} query as cursor", crate::engine::command_name(&stmt));
    }
    let stmt = crate::resolve::ready(ctx.catalog, ctx.session, &stmt)?;
    let crate::ast::Statement::Select(s) = &stmt else { return pg_err!("42P11", "cannot open this query as cursor") };
    let mut b = crate::analyze::Binder::new(ctx.catalog, ctx.session, &[]);
    let q = b.bind_select(s)?;
    b.check_rights()?;
    let q = crate::optimizer::optimize_query(q, ctx.catalog, &crate::engine::planner_settings(&ctx.session.settings));
    let types = q.columns.iter().map(|c| c.ty.clone()).collect();
    let rows = crate::exec::exec_query(&q, &ExecCtx::new(ctx.catalog, ctx.rows, &[], ctx.session), None)?;
    Ok((types, rows))
}

/// Those of the functions that return records (sysfuncs.rs)
pub fn rows(src: &str, args: &[Datum], ctx: &ExecCtx) -> PgResult<Vec<Row>> {
    let cat = ctx.catalog;
    objects::set_user_objects(cat.tsearch.clone());
    names::enter(cat, ctx.session);
    // (all parsers have the functions of the default one)
    let parser = |by_name: bool| -> PgResult<()> {
        if by_name {
            objects::existing(cat, Class::Parser, &names::from_text(&text(&args[0]))?)?;
        } else if let Some(oid) = args[0].as_oid().filter(|o| cat.ts_object(Class::Parser, *o).is_none()) {
            return pg_err!(code::INTERNAL_ERROR, "cache lookup failed for text search parser {oid}");
        }
        Ok(())
    };
    let str = |s: &str| Datum::Text(s.to_string());
    let tokens = |s: &str| -> PgResult<Vec<(u8, String)>> {
        let mut p = parser::Parser::new(s);
        let mut out = vec![];
        while let Some((kind, t)) = p.next()? {
            out.push((kind, t.to_string()));
        }
        Ok(out)
    };
    Ok(match src {
        "ts_token_type_byid" | "ts_token_type_byname" => {
            parser(src == "ts_token_type_byname")?;
            tables::TOKENS.iter().enumerate().map(|(i, t)| vec![Datum::Int4(i as i32 + 1), str(t.0), str(t.1)]).collect()
        }
        "ts_parse_byid" | "ts_parse_byname" => {
            parser(src == "ts_parse_byname")?;
            tokens(&text(&args[1]))?.into_iter().map(|t| vec![Datum::Int4(t.0 as i32), Datum::Text(t.1)]).collect()
        }
        "tsvector_unnest" => match &args[0] {
            Datum::TsVector(v) => tsvector::unnest(v),
            _ => vec![],
        },
        "ts_stat1" | "ts_stat2" => {
            let (types, rows) = run(&text(&args[0]), ctx)?;
            if types != [DataType::TsVector] {
                return pg_err!(code::INVALID_PARAMETER_VALUE, "ts_stat query must return one tsvector column");
            }
            let weights = args.get(1).map_or(0, |w| Stat::weights(&text(w)));
            let mut s = Stat::default();
            for r in &rows {
                if let Datum::TsVector(v) = &r[0] {
                    s.add(v, weights);
                }
            }
            s.rows()
        }
        // the query of system_functions.sql
        _ => {
            let (config, document) = match args {
                [c, d] => (c.as_oid().unwrap_or(0), d),
                a => (objects::current(cat, ctx.session)?, &a[0]),
            };
            let Some(Body::Config { map, .. }) = cat.ts_object(Class::Config, config).map(|o| &o.body) else { return Ok(vec![]) };
            let reg = |o: u32| Datum::Reg(o, RegName::Of(RegKind::Dictionary));
            let mut out = vec![];
            for (kind, token) in tokens(&text(document))? {
                let dicts: Vec<u32> = map.iter().filter(|m| m.0 == kind as i32).map(|m| m.2).collect();
                let mut found = (Datum::Null, Datum::Null);
                for d in &dicts {
                    let l = lexize(*d, &token)?;
                    if found.0.is_null() || !l.is_null() {
                        found = (reg(*d), l);
                    }
                    if !found.1.is_null() {
                        break;
                    }
                }
                let t = tables::TOKENS[kind as usize - 1];
                out.push(vec![str(t.0), str(t.1), Datum::Text(token), ArrayVal::new(dicts.into_iter().map(reg).collect(), &DataType::Reg(RegKind::Dictionary)), found.0, found.1]);
            }
            out
        }
    })
}

/// tsvector_update_trigger() and tsvector_update_trigger_column(): the row
/// with the new vector
pub fn update_trigger(cat: &Catalog, columns: &[(String, DataType)], args: &[String], by_column: bool, mut row: Row, changed: Option<&dyn Fn(&str) -> bool>) -> PgResult<Row> {
    if args.len() < 3 {
        return pg_err!(code::INTERNAL_ERROR, "tsvector_update_trigger: arguments must be tsvector_field, ts_config, text_field1, ...)");
    }
    let column = |name: &str, what: &str| columns.iter().position(|c| c.0 == name).ok_or_else(|| PgError::new(code::UNDEFINED_COLUMN, format!("{what} \"{name}\" does not exist")));
    let has = |at: usize, ok: &dyn Fn(&DataType) -> bool, what: &str| if ok(&crate::pgtype::base_type(&columns[at].1)) { Ok(()) } else { pg_err!(code::DATATYPE_MISMATCH, "column \"{}\" is not of {what} type", columns[at].0) };
    let to = column(&args[0], "tsvector column")?;
    has(to, &|t| *t == DataType::TsVector, "tsvector")?;
    let config = if by_column {
        let at = column(&args[1], "configuration column")?;
        has(at, &|t| *t == DataType::Reg(RegKind::Config), "regconfig")?;
        row[at].as_oid().ok_or_else(|| PgError::new(code::NULL_VALUE_NOT_ALLOWED, format!("configuration column \"{}\" must not be null", args[1])))?
    } else {
        let name = names::from_text(&args[1])?;
        if names::explicit(&name).is_none() {
            return pg_err!(code::INVALID_PARAMETER_VALUE, "text search configuration name \"{}\" must be schema-qualified", args[1]);
        }
        objects::existing(cat, Class::Config, &name)?.oid
    };
    let config = objects::config(config)?;
    let mut parsed = Parsed::default();
    let mut needed = changed.is_none();
    for name in &args[2..] {
        let at = column(name, "column")?;
        has(at, &|t| matches!(t, DataType::Text | DataType::Varchar(_) | DataType::Char(_)), "a character")?;
        needed |= changed.is_some_and(|c| c(name));
        if !row[at].is_null() {
            parsed.add(&config, &text(&row[at]))?;
        }
    }
    if needed {
        row[to] = tsvector::datum(parsed.vector()?);
    }
    Ok(row)
}

/// The vector of a column's statistics and of indexes
pub fn vector_of(d: &Datum) -> Option<&TsVector> {
    if let Datum::TsVector(v) = d { Some(v) } else { None }
}
