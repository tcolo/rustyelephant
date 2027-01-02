//! Functions and procedures in LANGUAGE sql: commands/functioncmds.c
//! (CreateFunction, interpret_function_parameter_list, AlterFunction,
//! ExecuteCallStmt), catalog/pg_proc.c (ProcedureCreate and the SQL
//! validator), executor/functions.c (running a body, check_sql_fn_retval)
//! and the function parts of utils/adt/ruleutils.c.
//!
//! A function is stored as its CREATE statement. Its body is analyzed once
//! for each statement that calls it, with the types of the arguments. The
//! statements of a volatile function see what the transaction has done so
//! far, those of other functions what the calling query sees; the calling
//! query never sees what its functions change.
//!
//! Portions Copyright (c) 1996-2026, PostgreSQL Global Development Group
//! Portions Copyright (c) 1994, Regents of the University of California

use crate::names;
use crate::analyze::{Binder, SessionInfo, errpos};
use crate::ast::*;
use crate::catalog::{Catalog, Row};
use crate::engine::{ExecResult, catalog_insert};
use crate::error::{PgError, PgResult, code};
use crate::exec::{ExecCtx, eval};
use crate::pg_err;
use crate::pgcat::{self, PgProc, quote_identifier};
use crate::plan::{BExpr, OutputColumn, Query};
use crate::storage::{CATALOG_TREE, Storage, Txn, WriteMode};
use crate::types::{DataType, Datum, RecordVal};
use std::collections::{BTreeSet, HashMap};
use std::sync::{Arc, Mutex, OnceLock};

/// A type in a function's signature
#[derive(Debug, Clone, PartialEq)]
pub struct FnType {
    pub oid: u32,
}

const VOIDOID: u32 = 2278;
const RECORDOID: u32 = pgcat::RECORDOID;

impl FnType {
    pub fn format(&self) -> String {
        if self.oid == pgcat::ANYOID { "\"any\"".into() } else { pgcat::format_type_be(self.oid) }
    }
    /// The table or view whose row type it is
    pub fn rel(&self) -> Option<String> {
        crate::pgtype::relation_of(self.oid)?;
        crate::pgtype::get(self.oid).map(|t| t.key.clone())
    }
    /// SQL for definitions that are stored
    fn stored(&self) -> String {
        match DataType::from_oid(self.oid) {
            Some(t) if self.oid >= pgcat::FIRST_NORMAL_OID => t.stored(),
            // (a shell)
            None if self.oid >= pgcat::FIRST_NORMAL_OID => format!("\"{}\"", crate::pgtype::token(self.oid)),
            _ => pgcat::format_type_be(self.oid),
        }
    }
    fn polymorphic(&self) -> bool {
        pgcat::parse_coerce::is_polymorphic_type(self.oid)
    }
}

#[derive(Debug, Clone)]
pub struct Param {
    pub name: String,
    /// proargmodes: 'i', 'o', 'b' (INOUT), 'v' (VARIADIC) or 't' (TABLE)
    pub mode: char,
    pub ty: FnType,
    pub default: Option<Expr>,
}

impl Param {
    pub fn is_input(&self) -> bool {
        matches!(self.mode, 'i' | 'b' | 'v')
    }
    pub fn is_output(&self) -> bool {
        matches!(self.mode, 'o' | 'b' | 't')
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Body {
    /// AS 'text'
    Text(String),
    /// RETURN expression
    Return(Box<Expr>, String),
    /// BEGIN ATOMIC ... END: the statements, and each as written
    Atomic(Vec<(Statement, String)>),
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Lang {
    Sql,
    PlPgSql,
    /// a built-in function under another name, or an aggregate
    Internal,
}

impl Lang {
    pub fn name(self) -> &'static str {
        match self {
            Lang::Sql => "sql",
            Lang::PlPgSql => "plpgsql",
            Lang::Internal => "internal",
        }
    }
    /// pg_language.oid
    pub fn oid(self) -> u32 {
        match self {
            Lang::Sql => 14,
            Lang::PlPgSql => 13672,
            Lang::Internal => 12,
        }
    }
}

/// A pg_proc row made by CREATE FUNCTION or CREATE PROCEDURE
#[derive(Debug, Clone)]
pub struct Function {
    pub name: String,
    pub oid: u32,
    pub lang: Lang,
    pub procedure: bool,
    pub params: Vec<Param>,
    pub ret: FnType,
    pub retset: bool,
    pub body: Body,
    pub volatile: char,
    pub strict: bool,
    pub secdef: bool,
    pub leakproof: bool,
    pub parallel: char,
    pub cost: f64,
    pub rows: f64,
    /// SET name TO value
    pub config: Vec<(String, String)>,
    pub comment: Option<String>,
    /// of an aggregate
    pub agg: Option<Arc<crate::aggregatecmds::Agg>>,
    /// the row of the catalog's system view
    pub row: &'static PgProc,
}

impl Function {
    pub fn inputs(&self) -> impl Iterator<Item = &Param> {
        self.params.iter().filter(|p| p.is_input())
    }
    /// the arguments a call has: for CALL, those for OUT parameters too
    pub fn call_params(&self) -> impl Iterator<Item = &Param> {
        self.params.iter().filter(|p| p.is_input() || self.procedure)
    }
    pub fn input_types(&self) -> Vec<u32> {
        self.inputs().map(|p| p.ty.oid).collect()
    }
    pub fn kind(&self) -> &'static str {
        match self.agg {
            Some(_) => "aggregate",
            None if self.procedure => "procedure",
            None => "function",
        }
    }
    /// format_procedure(): name(argument types)
    pub fn signature(&self) -> String {
        let args: Vec<String> = self.params.iter().filter(|p| p.is_input() || self.procedure).map(|p| p.ty.format()).collect();
        format!("{}({})", if names::function_visible(&self.name, &self.input_types()) { quote_identifier(names::bare(&self.name)) } else { names::full(&self.name) }, args.join(","))
    }
    /// funcname_signature_string()
    pub fn long_signature(&self) -> String {
        self.signature().replace(',', ", ")
    }
    /// the body, of a PL/pgSQL function
    pub fn source(&self) -> &str {
        match &self.body {
            Body::Text(t) => t,
            _ => "",
        }
    }
    pub fn is_trigger(&self) -> bool {
        matches!(self.ret.oid, pgcat::TRIGGEROID | pgcat::EVENT_TRIGGEROID)
    }
    pub fn polymorphic(&self) -> bool {
        self.inputs().any(|p| p.ty.polymorphic())
    }
    pub fn names(&self) -> Option<Vec<String>> {
        self.params.iter().any(|p| !p.name.is_empty()).then(|| self.call_params().map(|p| p.name.clone()).collect())
    }
}

/// CatalogTupleInsert's key: apart from the names of relations, and
/// different for functions with different arguments
fn catalog_key(f: &Function) -> String {
    let types: Vec<String> = f.input_types().iter().map(u32::to_string).collect();
    format!("\u{1}{}({})", f.name, types.join(","))
}

// ----------------------------------------------------------------------
// The definition: from the statement, and back
// ----------------------------------------------------------------------

/// A pg_proc row for the resolution of calls. These live as long as the
/// process, like the built-in ones; there is one for each definition
fn proc_row(f: &Function, def: &str) -> &'static PgProc {
    type Rows = HashMap<(u32, String), &'static PgProc>;
    static ROWS: OnceLock<Mutex<Rows>> = OnceLock::new();
    let mut rows = ROWS.get_or_init(Default::default).lock().unwrap_or_else(|e| e.into_inner());
    if let Some(p) = rows.get(&(f.oid, def.to_string())) {
        return p;
    }
    let last = f.inputs().last();
    let p: &'static PgProc = Box::leak(Box::new(PgProc {
        oid: f.oid,
        name: Box::leak(names::bare(&f.name).to_string().into_boxed_str()),
        args: Box::leak(f.call_params().map(|p| arg_oid(p.ty.oid)).collect::<Vec<_>>().into_boxed_slice()),
        ret: arg_oid(f.ret.oid),
        retset: f.retset,
        strict: f.strict,
        volatile: f.volatile,
        kind: if f.agg.is_some() { 'a' } else if f.procedure { 'p' } else { 'f' },
        variadic: match last {
            Some(p) if p.mode == 'v' => match p.ty.oid {
                pgcat::ANYARRAYOID => pgcat::ANYELEMENTOID,
                pgcat::ANYCOMPATIBLEARRAYOID => pgcat::ANYCOMPATIBLEOID,
                pgcat::ANYOID => pgcat::ANYOID,
                t => pgcat::get_element_type(t),
            },
            _ => 0,
        },
        nargdefaults: f.inputs().filter(|p| p.default.is_some()).count() as u16,
        defaults: &[],
        // (a built-in function under another name is run like that one)
        src: if f.lang == Lang::Internal { Box::leak(f.source().to_string().into_boxed_str()) } else { "" },
        lang: if f.lang == Lang::Internal && f.agg.is_none() { 'i' } else { 'u' },
        sql_body: None,
    }));
    rows.insert((f.oid, def.to_string()), p);
    p
}

/// The type for calls: a refcursor is its name, a text
fn arg_oid(oid: u32) -> u32 {
    if oid == pgcat::REFCURSOROID { DataType::Text.oid() } else { oid }
}

fn data_type(oid: u32) -> Option<DataType> {
    DataType::from_oid(arg_oid(oid))
}

fn invalid(m: impl Into<String>) -> PgError {
    PgError::new("42P13", m)
}

/// A type name of a signature. `cat`: None when reading a stored
/// definition, whose tables may not have been read yet
/// The oid of a type in a command, pseudo-types too
pub fn type_oid(cat: &Catalog, t: &TypeName) -> PgResult<u32> {
    Ok(resolve_type(Some(cat), t, &mut vec![])?.oid)
}

/// A shell type in the signature of a function
fn shell_type(cat: Option<&Catalog>, t: &TypeName) -> Option<FnType> {
    let oid = crate::pgtype::token_oid(&t.name).or_else(|| crate::pgtype::current().named(&t.name))?;
    // (a stored definition may be read before its types are whole)
    let shell = crate::pgtype::get(oid).is_some_and(|t| t.kind == crate::pgtype::Kind::Shell);
    (shell || cat.is_none() && crate::pgtype::data_type(oid).is_none()).then_some(FnType { oid })
}

fn resolve_type(cat: Option<&Catalog>, t: &TypeName, notices: &mut Vec<(&'static str, String)>) -> PgResult<FnType> {
    if let Some((rel, col)) = t.name.strip_suffix("%TYPE").and_then(|n| n.rsplit_once('.')) {
        let cat = cat.expect("not stored");
        let cols: Vec<(String, DataType)> = match (cat.tables.get(rel), cat.views.get(rel)) {
            (Some(t), _) => t.columns.iter().map(|c| (c.name.clone(), c.ty.clone())).collect(),
            (_, Some(v)) => v.columns.clone(),
            _ => return Err(errpos(cat.missing(rel), t.loc.get())),
        };
        let Some((_, ty)) = cols.into_iter().find(|c| c.0 == col) else {
            return Err(errpos(PgError::new(code::UNDEFINED_COLUMN, format!("column \"{col}\" of relation \"{rel}\" does not exist")), t.loc.get()));
        };
        let ty = FnType { oid: ty.oid() };
        notices.push(("NOTICE", format!("type reference {rel}.{col}%TYPE converted to {}", ty.format())));
        return Ok(ty);
    }
    // the pseudo-types, which are no types of columns
    if t.name == "refcursor" {
        return Ok(FnType { oid: pgcat::REFCURSOROID });
    }
    if let Some(p) = pgcat::type_named(&t.name)
        && p.typtype == 'p'
    {
        return Ok(FnType { oid: p.oid });
    }
    if t.name == "record[]" {
        return Ok(FnType { oid: pgcat::RECORDARRAYOID });
    }
    match t.resolve() {
        Ok(ty) => Ok(FnType { oid: ty.oid() }),
        // of a function that an older version stored
        Err(_) if cat.is_none() && crate::pgtype::current().named(&t.name).is_some() => Ok(FnType { oid: crate::pgtype::current().named(&t.name).expect("just seen") }),
        Err(_) if names::explicit(&t.name).is_some() => Err(crate::resolve::missing_type(&t.name)),
        Err(e) => Err(e),
    }
}

/// CreateFunction() up to ProcedureCreate(): the function a statement
/// defines
fn from_statement(cat: Option<&Catalog>, info: &SessionInfo, c: &CreateFunctionStmt, oid: u32, notices: &mut Vec<(&'static str, String)>) -> PgResult<Function> {
    let at = |e: PgError, l: Loc| errpos(e, l.get());
    let mut f = Function {
        name: c.name.clone(),
        oid,
        lang: Lang::Sql,
        procedure: c.procedure,
        params: vec![],
        ret: FnType { oid: VOIDOID },
        retset: false,
        body: Body::Text(String::new()),
        volatile: 'v',
        strict: false,
        secdef: false,
        leakproof: false,
        parallel: 'u',
        cost: 100.0,
        rows: 0.0,
        config: vec![],
        comment: c.comment.clone(),
        agg: None,
        row: &pgcat::data::PROCS[0],
    };
    let mut language = None;
    let mut text = None;
    let mut rows = None;
    // compute_function_attributes()
    let mut seen: Vec<&str> = Vec::new();
    for (o, loc) in &c.options {
        let what = o.name();
        if what != "set" {
            if seen.contains(&what) {
                return Err(at(PgError::new(code::SYNTAX_ERROR, "conflicting or redundant options"), *loc));
            }
            seen.push(what);
        }
        if c.procedure && !matches!(o, FnOption::Language(_) | FnOption::As(..) | FnOption::Security(_) | FnOption::Set(..) | FnOption::Reset(_)) {
            return Err(at(invalid("invalid attribute in procedure definition"), *loc));
        }
        match o {
            FnOption::Language(l) => language = Some(l.clone()),
            FnOption::As(s, second) => {
                if second.is_some() && c.options.iter().any(|o| matches!(&o.0, FnOption::Language(l) if l.eq_ignore_ascii_case("c"))) {
                    // (this server does not load libraries in C)
                    return pg_err!("58P01", "could not access file \"{s}\": No such file or directory");
                }
                if second.is_some() {
                    return Err(invalid(format!("only one AS item needed for language \"{}\"", language.as_deref().unwrap_or("sql"))));
                }
                text = Some(s.clone());
            }
            FnOption::Rows(r) => rows = Some(*r),
            FnOption::Aggregate(a) => f.agg = crate::aggregatecmds::Agg::load(a).map(Arc::new),
            FnOption::Window => return Err(invalid("cannot specify WINDOW for a function in language sql")),
            o => apply_option(&mut f, o, info)?,
        }
    }
    let language = match language {
        Some(l) => l.to_lowercase(),
        None if c.body.is_some() => "sql".into(),
        None => return Err(invalid("no language specified")),
    };
    match language.as_str() {
        "sql" => {}
        "plpgsql" => f.lang = Lang::PlPgSql,
        "internal" => {
            f.lang = Lang::Internal;
            if !c.options.iter().any(|o| matches!(o.0, FnOption::Cost(_))) {
                f.cost = 1.0;
            }
        }
        "c" => return pg_err!(code::FEATURE_NOT_SUPPORTED, "LANGUAGE {language} is not implemented yet"),
        l => {
            let e = PgError::new(code::UNDEFINED_OBJECT, format!("language \"{l}\" does not exist"));
            return Err(if ["plpython3u", "plperl", "plperlu", "pltcl", "pltclu"].contains(&l) { e.with_hint("Use CREATE EXTENSION to load the language into the database.") } else { e });
        }
    }
    // interpret_function_parameter_list()
    let (mut variadic, mut defaults, mut outputs) = (false, false, Vec::new());
    for (i, p) in c.params.iter().enumerate() {
        let shell = shell_type(cat, &p.ty);
        if let (Some(t), Some(_)) = (&shell, cat) {
            if f.lang == Lang::Sql {
                return Err(at(invalid(format!("SQL function cannot accept shell type {}", t.format())), p.ty.loc));
            }
            let at = p.ty.loc.get().map_or_else(String::new, |l| format!("\u{1}\u{1}\u{1}\u{1}\u{1}{}", l + 1));
            notices.push(("NOTICE", format!("argument type {} is only a shell{at}", t.format())));
        }
        let ty = shell.map_or_else(|| resolve_type(cat, &p.ty, notices), Ok).map_err(|e| if e.message.ends_with("does not exist") && e.sqlstate == code::UNDEFINED_OBJECT { PgError { message: e.message.replace('"', ""), ..e } } else { e }).map_err(|e| at(e, p.ty.loc))?;
        if p.setof {
            return Err(at(invalid(format!("{}s cannot accept set arguments", if c.procedure { "procedure" } else { "function" })), p.loc));
        }
        let new = Param { name: p.name.clone(), mode: p.mode, ty, default: p.default.clone() };
        if new.is_input() {
            if variadic {
                return Err(at(invalid("VARIADIC parameter must be the last input parameter"), p.loc));
            }
        }
        if new.is_output() {
            if c.procedure && variadic {
                return Err(at(invalid("VARIADIC parameter must be the last parameter"), p.loc));
            }
            outputs.push(new.ty.clone());
        }
        if p.mode == 'v' {
            variadic = true;
            if ![pgcat::ANYARRAYOID, pgcat::ANYCOMPATIBLEARRAYOID, pgcat::ANYOID].contains(&new.ty.oid) && pgcat::get_element_type(new.ty.oid) == 0 {
                return Err(at(invalid("VARIADIC parameter must be an array"), p.loc));
            }
        }
        let pure = |m: char| (matches!(m, 'i' | 'v'), matches!(m, 'o' | 't'));
        if !p.name.is_empty()
            && c.params[..i].iter().any(|q| q.name == p.name && !((pure(q.mode).0 && pure(p.mode).1) || (pure(q.mode).1 && pure(p.mode).0)))
        {
            return Err(at(invalid(format!("parameter name \"{}\" used more than once", p.name)), p.loc));
        }
        if let Some(d) = &p.default {
            if !new.is_input() {
                return Err(at(invalid("only input parameters can have default values"), p.loc));
            }
            if let Some(cat) = cat {
                let mut b = Binder::new(cat, info, &[]);
                b.bind_argument_default(d, new.ty.oid)?;
            }
            defaults = true;
        } else if defaults && new.is_input() {
            return Err(at(invalid("input parameters after one with a default value must also have defaults"), p.loc));
        } else if defaults && c.procedure {
            return Err(at(invalid("procedure OUT parameters cannot appear after one with a default value"), p.loc));
        }
        f.params.push(new);
    }
    let required = match outputs.as_slice() {
        [] => None,
        [t] if !c.procedure => Some(t.clone()),
        _ => Some(FnType { oid: RECORDOID }),
    };
    match (&c.returns, required) {
        (Some((t, setof)), required) if !c.table => {
            f.ret = match shell_type(cat, t) {
                Some(s) => {
                    if cat.is_some() {
                        if f.lang == Lang::Sql {
                            return Err(invalid(format!("SQL function cannot return shell type {}", s.format())));
                        }
                        notices.push(("NOTICE", format!("return type {} is only a shell", s.format())));
                    }
                    s
                }
                None => resolve_type(cat, t, notices)?,
            };
            f.retset = *setof;
            if let Some(r) = required
                && r != f.ret
            {
                return Err(invalid(format!("function result type must be {} because of OUT parameters", r.format())));
            }
        }
        (_, Some(r)) => {
            f.ret = r;
            f.retset = c.table;
        }
        (_, None) if c.procedure => {}
        _ => return Err(invalid("function result type must be specified")),
    }
    // interpret_AS_clause()
    f.body = match (&c.body, text) {
        (Some(_), Some(_)) => return Err(invalid("duplicate function body specified")),
        (Some(_), None) if f.lang != Lang::Sql => return Err(invalid("inline SQL function body only valid for language SQL")),
        (Some(b), None) => {
            if f.polymorphic() {
                return Err(invalid("SQL function with unquoted function body cannot have polymorphic arguments"));
            }
            b.clone()
        }
        (None, Some(s)) => Body::Text(s),
        (None, None) => return Err(invalid("no function body specified")),
    };
    f.rows = match rows {
        Some(_) if !f.retset => return pg_err!(code::INVALID_PARAMETER_VALUE, "ROWS is not applicable when function does not return a set"),
        Some(r) if r <= 0.0 => return pg_err!(code::INVALID_PARAMETER_VALUE, "ROWS must be positive"),
        Some(r) => r,
        None if f.retset => 1000.0,
        None => 0.0,
    };
    // ProcedureCreate(): polymorphic results need polymorphic arguments
    let inputs: Vec<u32> = f.input_types();
    for t in std::iter::once(&f.ret).chain(f.params.iter().filter(|p| p.is_output()).map(|p| &p.ty)) {
        if let Some(d) = undetermined_result(t.oid, &inputs) {
            return Err(PgError::new("42P13", "cannot determine result data type").with_detail(d));
        }
    }
    if f.lang == Lang::Internal {
        // fmgr_internal_validator()
        let src = f.source().to_string();
        if f.agg.is_none() && cat.is_some() && !pgcat::data::PROCS.iter().any(|p| p.lang == 'i' && p.src == src) {
            return pg_err!(code::UNDEFINED_FUNCTION, "there is no built-in function named \"{src}\"");
        }
        let def = definition(&f);
        f.row = proc_row(&f, &def);
        return Ok(f);
    }
    // fmgr_sql_validator(), plpgsql_validator()
    let pseudo = |t: &FnType| t.oid != RECORDOID && !t.polymorphic() && pgcat::type_row(t.oid).is_some_and(|t| t.typtype == 'p');
    let pl = f.lang == Lang::PlPgSql;
    if pseudo(&f.ret) && f.ret.oid != VOIDOID && f.ret.oid != pgcat::RECORDARRAYOID && !(pl && f.is_trigger()) {
        return Err(invalid(format!("{} functions cannot return type {}", if pl { "PL/pgSQL" } else { "SQL" }, f.ret.format())).with_state(if pl { code::FEATURE_NOT_SUPPORTED } else { "42P13" }));
    }
    for p in &f.params {
        if pl && pseudo(&p.ty) {
            return pg_err!(code::FEATURE_NOT_SUPPORTED, "PL/pgSQL functions cannot accept type {}", p.ty.format());
        }
        let refused = !pl && ((pseudo(&p.ty) && (p.is_input() || p.ty.oid != pgcat::RECORDARRAYOID)) || (p.is_input() && p.ty.oid == RECORDOID));
        if refused {
            return Err(invalid(format!("SQL functions cannot have arguments of type {}", p.ty.format())));
        }
    }
    let def = definition(&f);
    f.row = proc_row(&f, &def);
    Ok(f)
}

/// check_valid_polymorphic_signature(): why the result type cannot be
/// derived from the arguments
pub fn undetermined_result(ret: u32, args: &[u32]) -> Option<String> {
    use pgcat::*;
    let (family, name): (&[u32], &str) = match ret {
        ANYELEMENTOID | ANYARRAYOID | ANYNONARRAYOID | ANYENUMOID => {
            (&[ANYELEMENTOID, ANYARRAYOID, ANYNONARRAYOID, ANYENUMOID, ANYRANGEOID, ANYMULTIRANGEOID], "anyelement, anyarray, anynonarray, anyenum, anyrange, or anymultirange")
        }
        ANYRANGEOID | ANYMULTIRANGEOID => (&[ANYRANGEOID, ANYMULTIRANGEOID], "anyrange or anymultirange"),
        ANYCOMPATIBLEOID | ANYCOMPATIBLEARRAYOID | ANYCOMPATIBLENONARRAYOID => (
            &[ANYCOMPATIBLEOID, ANYCOMPATIBLEARRAYOID, ANYCOMPATIBLENONARRAYOID, ANYCOMPATIBLERANGEOID, ANYCOMPATIBLEMULTIRANGEOID],
            "anycompatible, anycompatiblearray, anycompatiblenonarray, anycompatiblerange, or anycompatiblemultirange",
        ),
        ANYCOMPATIBLERANGEOID | ANYCOMPATIBLEMULTIRANGEOID => (&[ANYCOMPATIBLERANGEOID, ANYCOMPATIBLEMULTIRANGEOID], "anycompatiblerange or anycompatiblemultirange"),
        _ => return None,
    };
    if args.iter().any(|a| family.contains(a)) { None } else { Some(format!("A result of type {} requires at least one input of type {name}.", format_type_be(ret))) }
}

/// The options that CREATE and ALTER share
fn apply_option(f: &mut Function, o: &FnOption, info: &SessionInfo) -> PgResult<()> {
    match o {
        FnOption::Volatility(v) => f.volatile = *v,
        FnOption::Strict(s) => f.strict = *s,
        FnOption::Security(s) => f.secdef = *s,
        FnOption::Leakproof(l) => f.leakproof = *l,
        FnOption::Parallel(p) => {
            f.parallel = match p.as_str() {
                "safe" => 's',
                "unsafe" => 'u',
                "restricted" => 'r',
                _ => return Err(PgError::new(code::SYNTAX_ERROR, "parameter \"parallel\" must be SAFE, RESTRICTED, or UNSAFE")),
            }
        }
        FnOption::Cost(c) => {
            if *c <= 0.0 {
                return pg_err!(code::INVALID_PARAMETER_VALUE, "COST must be positive");
            }
            f.cost = *c;
        }
        FnOption::Rows(r) => {
            if *r <= 0.0 {
                return pg_err!(code::INVALID_PARAMETER_VALUE, "ROWS must be positive");
            }
            if !f.retset {
                return pg_err!(code::INVALID_PARAMETER_VALUE, "ROWS is not applicable when function does not return a set");
            }
            f.rows = *r;
        }
        FnOption::Set(name, value) => {
            // the names of settings are kept as guc_tables.c has them
            let shown = match name.as_str() {
                "datestyle" => "DateStyle",
                "timezone" => "TimeZone",
                "intervalstyle" => "IntervalStyle",
                n => n,
            };
            f.config.retain(|c| c.0 != shown);
            let value = match value {
                Some(v) => v.clone(),
                // SET ... FROM CURRENT
                None => info.settings.get(name).cloned().unwrap_or_default(),
            };
            f.config.push((shown.to_string(), value));
        }
        FnOption::Reset(None) => f.config.clear(),
        FnOption::Reset(Some(name)) => f.config.retain(|c| !c.0.eq_ignore_ascii_case(name)),
        FnOption::Support => return pg_err!(code::FEATURE_NOT_SUPPORTED, "SUPPORT functions are not implemented yet"),
        FnOption::Language(_) | FnOption::As(..) | FnOption::Window | FnOption::Aggregate(_) => {}
    }
    Ok(())
}

fn quote_name(s: &str) -> String {
    names::stored(s)
}

/// The statement a function is stored as
fn definition(f: &Function) -> String {
    let ty = |t: &FnType| t.stored();
    let params: Vec<String> = f
        .params
        .iter()
        .map(|p| {
            let mode = match p.mode {
                'o' => "OUT ",
                'b' => "INOUT ",
                'v' => "VARIADIC ",
                // RETURNS TABLE: read back as such
                't' => "TABLE ",
                _ => "IN ",
            };
            let name = if p.name.is_empty() { String::new() } else { format!("{} ", quote_name(&p.name)) };
            let default = p.default.as_ref().map(|d| format!(" DEFAULT {}", d.to_sql())).unwrap_or_default();
            format!("{mode}{name}{}{default}", ty(&p.ty))
        })
        .collect();
    let mut s = format!("CREATE {} {}({})", if f.procedure { "PROCEDURE" } else { "FUNCTION" }, quote_name(&f.name), params.join(", "));
    if !f.procedure {
        s.push_str(&format!(" RETURNS {}{}", if f.retset { "SETOF " } else { "" }, ty(&f.ret)));
    }
    s.push_str(&format!(" LANGUAGE {}", f.lang.name()));
    if !f.procedure {
        s.push_str(match f.volatile {
            'i' => " IMMUTABLE",
            's' => " STABLE",
            _ => " VOLATILE",
        });
        s.push_str(if f.strict { " STRICT" } else { "" });
        s.push_str(if f.leakproof { " LEAKPROOF" } else { "" });
        s.push_str(match f.parallel {
            's' => " PARALLEL safe",
            'r' => " PARALLEL restricted",
            _ => "",
        });
        s.push_str(&format!(" COST {}", f.cost));
        if f.retset {
            s.push_str(&format!(" ROWS {}", f.rows));
        }
    }
    s.push_str(if f.secdef { " SECURITY DEFINER" } else { "" });
    for (n, v) in &f.config {
        s.push_str(&format!(" SET {} TO {}", quote_name(n), crate::sequence::quote_literal(v)));
    }
    // rustyelephant extension, in stored definitions
    if let Some(a) = &f.agg {
        s.push_str(&format!(" AGGREGATE {}", crate::sequence::quote_literal(&a.save())));
    }
    if let Some(c) = &f.comment {
        s.push_str(&format!(" COMMENT {}", crate::sequence::quote_literal(c)));
    }
    match &f.body {
        Body::Text(t) => s.push_str(&format!(" AS {}", crate::sequence::quote_literal(t))),
        Body::Return(_, sql) => s.push_str(&format!(" RETURN {sql}")),
        Body::Atomic(stmts) => {
            s.push_str(" BEGIN ATOMIC ");
            stmts.iter().for_each(|(_, sql)| s.push_str(&format!("{sql}; ")));
            s.push_str("END");
        }
    }
    s
}

/// A function from its catalog row
pub fn load(oid: u32, sql: &str) -> PgResult<Function> {
    let Some(Statement::CreateFunction(c)) = crate::parser::parse(sql)?.into_iter().next() else {
        return pg_err!("XX001", "not a CREATE FUNCTION statement");
    };
    from_statement(None, &SessionInfo::default(), &c, oid, &mut vec![])
}

/// The functions of a catalog, for the resolution of calls
pub fn visible_procs(cat: &Catalog) -> Vec<pgcat::UserProc> {
    let mut v = range_constructors(cat);
    v.extend(cat.functions.values().map(|f| pgcat::UserProc { row: f.row, schema: names::schema_of(&f.name).to_string(), agg: f.agg.as_ref().map(|a| (a.row(f.oid), a.clone())), argnames: f.names(), defaults: f.inputs().filter_map(|p| p.default.clone()).collect() }));
    v
}

/// makeRangeConstructors() and makeMultirangeConstructors(): the functions
/// named after the range types that users made. Their rows live as long as
/// the process
fn range_constructors(cat: &Catalog) -> Vec<pgcat::UserProc> {
    type Rows = HashMap<(u32, String), &'static PgProc>;
    static ROWS: OnceLock<Mutex<Rows>> = OnceLock::new();
    let mut rows = ROWS.get_or_init(Default::default).lock().unwrap_or_else(|e| e.into_inner());
    let mut out = Vec::new();
    let mut add = |t: &crate::pgtype::UserType, oid: u32, args: &[u32], strict: bool, variadic: u32, src: &'static str| {
        let name = names::bare(&t.key).to_string();
        let row = *rows.entry((oid, name.clone())).or_insert_with(|| {
            Box::leak(Box::new(PgProc {
                oid,
                name: Box::leak(name.into_boxed_str()),
                args: Box::leak(args.to_vec().into_boxed_slice()),
                ret: t.oid,
                retset: false,
                strict,
                volatile: 'i',
                kind: 'f',
                variadic,
                nargdefaults: 0,
                defaults: &[],
                src,
                lang: 'i',
                sql_body: None,
            }))
        });
        out.push(pgcat::UserProc { row, schema: names::schema_of(&t.key).to_string(), agg: None, argnames: None, defaults: vec![] });
    };
    for t in cat.types.list() {
        match &t.kind {
            crate::pgtype::Kind::Range(r) => {
                let s = r.subtype.oid();
                add(t, r.make[0], &[s, s], false, 0, "range_constructor2");
                add(t, r.make[1], &[s, s, 25], false, 0, "range_constructor3");
            }
            crate::pgtype::Kind::Multirange { range, make } => {
                let Some(r) = cat.types.get(*range) else { continue };
                add(t, make[0], &[], true, 0, "multirange_constructor0");
                add(t, make[1], &[*range], true, 0, "multirange_constructor1");
                add(t, make[2], &[r.array_oid], true, *range, "multirange_constructor2");
            }
            _ => {}
        }
    }
    out
}

fn store(storage: &Storage, txn: &Txn, f: &Function) -> PgResult<()> {
    let sql = definition(f);
    // a row that does not read back as it is would lose the function
    match load(f.oid, &sql) {
        Ok(back) if definition(&back) == sql => {}
        r => {
            let why = r.err().map(|e| format!(": {}", e.message)).unwrap_or_default();
            return pg_err!(code::FEATURE_NOT_SUPPORTED, "the definition of function \"{}\" cannot be stored{why}", f.name);
        }
    }
    catalog_insert(storage, txn, &catalog_key(f), f.oid, &sql, "function")
}

/// A function with another definition
pub(crate) fn replace(storage: &Storage, txn: &Txn, old: &Function, mut f: Function) -> PgResult<()> {
    remove(storage, txn, old)?;
    f.row = proc_row(&f, &definition(&f));
    store(storage, txn, &f)
}

fn remove(storage: &Storage, txn: &Txn, f: &Function) -> PgResult<()> {
    storage.write(txn, CATALOG_TREE, vec![Datum::Text(catalog_key(f))], WriteMode::Delete, None)?;
    Ok(())
}

// ----------------------------------------------------------------------
// Commands
// ----------------------------------------------------------------------

/// The type that an input function returns, if it does not exist yet: its key
pub fn shell_needed(cat: &Catalog, c: &CreateFunctionStmt) -> PgResult<Option<String>> {
    let internal = c.options.iter().any(|o| matches!(&o.0, FnOption::Language(l) if l.eq_ignore_ascii_case("internal")));
    let Some((t, _)) = c.returns.as_ref().filter(|_| internal && !c.table) else { return Ok(None) };
    if t.typmod.is_some() || t.name.ends_with("[]") || t.name.ends_with("%TYPE") || shell_type(Some(cat), t).is_some() {
        return Ok(None);
    }
    match resolve_type(Some(cat), t, &mut vec![]) {
        Err(e) if e.sqlstate == code::UNDEFINED_OBJECT => Ok(Some(names::to_create(cat, &names::path(), &t.name)?)),
        _ => Ok(None),
    }
}

/// CreateFunction() and ProcedureCreate()
pub fn create(storage: &Storage, txn: &Txn, cat: &Catalog, info: &SessionInfo, c: &CreateFunctionStmt) -> PgResult<ExecResult> {
    let mut notices = Vec::new();
    let mut f = from_statement(Some(cat), info, c, 0, &mut notices)?;
    let old = cat.functions.values().find(|o| o.name == f.name && o.input_types() == f.input_types());
    match old {
        Some(_) if !c.or_replace => return pg_err!("42723", "function \"{}\" already exists with same argument types", f.name),
        Some(o) => {
            check_replacement(o, &f)?;
            f.oid = o.oid;
            f.comment = o.comment.clone();
            remove(storage, txn, o)?;
        }
        None => f.oid = storage.alloc_oid(),
    }
    f.row = proc_row(&f, &definition(&f));
    let checked = f.lang != Lang::Internal && info.settings.get("check_function_bodies").is_none_or(|v| !matches!(v.as_str(), "off" | "false" | "no" | "0"));
    if checked || !matches!(f.body, Body::Text(_)) {
        // the body may call the function itself
        let mut with_self = cat.clone();
        with_self.functions.insert(f.oid, Arc::new(f.clone()));
        pgcat::set_user_procs(Arc::new(visible_procs(&with_self)));
        let r = validate(&with_self, info, &f, c);
        pgcat::set_user_procs(Arc::new(visible_procs(cat)));
        r?;
    }
    store(storage, txn, &f)?;
    if !names::in_temp(&f.name) {
        // what it needs goes with the session
        let temporary = |k: &String| cat.tables.get(k).map(|t| (t.oid, if t.matview.is_some() { "materialized view" } else { "table" })).or_else(|| cat.views.get(k).map(|v| (v.oid, "view"))).map(|(o, what)| (o, format!("{what} {}", names::shown(k))));
        let types = [f.ret.oid].into_iter().chain(f.params.iter().map(|p| p.ty.oid));
        let of_type = types.map(|t| crate::pgtype::base_oid(t)).find_map(|t| {
            let e = pgcat::get_element_type(t);
            crate::pgtype::get(if e == 0 { t } else { e }).filter(|t| names::in_temp(&t.key)).map(|t| (0, format!("type {}", t.shown())))
        });
        if let Some((_, what)) = of_type.or_else(|| body_relations(&f).iter().filter(|k| names::in_temp(k)).filter_map(temporary).max()) {
            notices.push(("NOTICE", format!("function \"{}\" will be effectively temporary\u{1}It depends on temporary {what}.", f.name)));
        }
    }
    let mut r = ExecResult::command(if c.procedure { "CREATE PROCEDURE" } else { "CREATE FUNCTION" });
    r.notices = notices;
    Ok(r)
}

/// ProcedureCreate() for an aggregate
pub fn define_aggregate(storage: &Storage, txn: &Txn, cat: &Catalog, info: &SessionInfo, mut f: Function, or_replace: bool, shown: &str) -> PgResult<()> {
    match cat.functions.values().find(|o| o.name == f.name && o.input_types() == f.input_types()) {
        Some(_) if !or_replace => return pg_err!("42723", "function \"{shown}\" already exists with same argument types"),
        Some(o) => {
            if !cat.sec.owns(info.me.role, crate::acl::CLASS_PROC, o.oid) {
                return Err(crate::acl::not_owner(crate::acl::Kind::Function, shown));
            }
            check_replacement(o, &f)?;
            let kind = |f: &Function| f.agg.as_ref().map(|a| (a.kind, a.direct));
            if let (Some(old), Some(new)) = (kind(o), kind(&f)) {
                if old.0 != new.0 {
                    let what = match old.0 {
                        'n' => "an ordinary aggregate function",
                        'o' => "an ordered-set aggregate",
                        _ => "a hypothetical-set aggregate",
                    };
                    return Err(PgError::new(code::WRONG_OBJECT_TYPE, "cannot change routine kind").with_detail(format!("\"{shown}\" is {what}.")));
                }
                if old.1 != new.1 {
                    return Err(invalid("cannot change number of direct arguments of an aggregate function"));
                }
            }
            f.oid = o.oid;
            f.comment = o.comment.clone();
            remove(storage, txn, o)?;
        }
        None => f.oid = storage.alloc_oid(),
    }
    f.row = proc_row(&f, &definition(&f));
    store(storage, txn, &f)
}

/// What CREATE OR REPLACE cannot change
fn check_replacement(o: &Function, f: &Function) -> PgResult<()> {
    let drop = format!("Use DROP {} {} first.", o.kind().to_uppercase(), o.signature());
    if o.kind() != f.kind() {
        let kind = if o.agg.is_some() { "an aggregate function" } else if o.procedure { "a procedure" } else { "a function" };
        return Err(PgError::new(code::WRONG_OBJECT_TYPE, "cannot change routine kind").with_detail(format!("\"{}\" is {kind}.", names::bare(&o.name))));
    }
    if o.ret != f.ret || o.retset != f.retset {
        let what = if o.procedure { "cannot change whether a procedure has output parameters" } else { "cannot change return type of existing function" };
        return Err(invalid(what).with_hint(drop));
    }
    let out = |f: &Function| f.params.iter().filter(|p| p.is_output()).map(|p| (p.name.clone(), p.ty.clone())).collect::<Vec<_>>();
    if f.ret.oid == RECORDOID && out(o) != out(f) {
        return Err(invalid("cannot change return type of existing function").with_detail("Row type defined by OUT parameters is different.").with_hint(drop));
    }
    if o.names().is_some() {
        for (a, b) in o.inputs().zip(f.inputs()) {
            if !a.name.is_empty() && a.name != b.name {
                return Err(invalid(format!("cannot change name of input parameter \"{}\"", a.name)).with_hint(drop));
            }
        }
    }
    if o.inputs().filter(|p| p.default.is_some()).count() > f.inputs().filter(|p| p.default.is_some()).count() {
        return Err(invalid("cannot remove parameter defaults from existing function").with_hint(drop));
    }
    Ok(())
}

/// The position in a statement of one in a string in it
fn transpose(mut e: PgError, src: &str, start: usize, escaped: bool) -> PgError {
    if let Some(p) = e.position {
        // a quote in the text is written twice
        let quotes = if escaped { src.chars().take(p - 1).filter(|c| *c == '\'').count() } else { 0 };
        e.position = Some(start + p + quotes);
    }
    e
}

/// ExecuteDoStmt(), called by a function or directly
pub(crate) fn run_do<'a>(language: &str, body: &str, ctx: &ExecCtx<'a>, control: Option<&'a dyn crate::engine::Transactions>) -> PgResult<()> {
    match language.to_lowercase().as_str() {
        "plpgsql" => crate::plpgsql::run_inline(body, ctx, control),
        l @ ("sql" | "c" | "internal") => pg_err!(code::FEATURE_NOT_SUPPORTED, "language \"{l}\" does not support inline code execution"),
        l => pg_err!(code::UNDEFINED_OBJECT, "language \"{l}\" does not exist"),
    }
}

/// DO, as a statement of the client
pub(crate) fn execute_do<'a>(language: &str, body: &str, at: Option<(usize, bool)>, ctx: &ExecCtx<'a>, control: Option<&'a dyn crate::engine::Transactions>) -> PgResult<ExecResult> {
    ctx.rows.enter();
    run_do(language, body, ctx, control).map_err(|e| match at {
        Some((start, escaped)) if e.internal_query().is_none() => transpose(e, body, start, escaped),
        _ => e,
    })?;
    Ok(ExecResult::command("DO"))
}

/// fmgr_sql_validator(): analyze the body, if the types are known
fn validate(cat: &Catalog, info: &SessionInfo, f: &Function, c: &CreateFunctionStmt) -> PgResult<()> {
    let r = if f.lang == Lang::PlPgSql {
        // polymorphic arguments as if they were integers
        let types = f.inputs().map(|p| if p.ty.polymorphic() { pgcat::parse_coerce::sample_type(p.ty.oid) } else { data_type(p.ty.oid).unwrap_or(DataType::Unknown) }).collect();
        Call::new(cat, Arc::new(f.clone()), types).and_then(|call| crate::plpgsql::validate(cat, info, &call))
    } else if f.polymorphic() {
        statements(f).map(|_| ())
    } else {
        let types: Vec<DataType> = f.inputs().map(|p| data_type(p.ty.oid).unwrap_or(DataType::Unknown)).collect();
        if let Some(p) = f.inputs().find(|p| data_type(p.ty.oid).is_none()) {
            return pg_err!(code::FEATURE_NOT_SUPPORTED, "arguments of type {} are not implemented yet", p.ty.format());
        }
        let call = Call::new(cat, Arc::new(f.clone()), types)?;
        bind_body(cat, info, &call, 0, true).map(|_| ())
    };
    // function_parse_error_transpose(): the position in the statement
    r.map_err(|e| match (e.position, &c.body_at) {
        (Some(_), Some((start, escaped))) if matches!(f.body, Body::Text(_)) => {
            let Body::Text(src) = &f.body else { unreachable!() };
            // a quote in the text is written twice
            transpose(e, src, *start, *escaped)
        }
        (Some(_), _) => e,
        (None, _) if f.lang == Lang::PlPgSql => e,
        (None, _) if matches!(f.body, Body::Text(_)) => e.with_context(format!("SQL function \"{}\"", f.name)),
        _ => e,
    })
}

/// LookupFuncWithArgs(): the function a command names
pub fn lookup<'c>(cat: &'c Catalog, kind: RoutineKind, o: &FunctionRef, missing_ok: bool) -> PgResult<Option<&'c Arc<Function>>> {
    let what = kind.name();
    let named: Vec<&Arc<Function>> = cat.functions.values().filter(|f| f.name == o.name).collect();
    let builtins: &[&'static PgProc] = match names::explicit(&o.name) {
        None | Some("pg_catalog" | names::NOWHERE) => pgcat::builtins_named(names::bare(&o.name)),
        _ => &[],
    };
    let required = |p: &PgProc| {
        let types: Vec<String> = p.args.iter().map(|t| pgcat::format_type_be(*t)).collect();
        PgError::new("2BP01", format!("cannot drop function {}({}) because it is required by the database system", p.name, types.join(",")))
    };
    let found = match &o.args {
        None => match named.as_slice() {
            [] if builtins.len() == 1 => return Err(required(builtins[0])),
            _ if named.len() + builtins.len() > 1 => {
                return Err(PgError::new(code::AMBIGUOUS_FUNCTION, format!("{what} name \"{}\" is not unique", o.name))
                    .with_hint(format!("Specify the argument list to select the {what} unambiguously.")));
            }
            [] if missing_ok => return Ok(None),
            [] => return pg_err!(code::UNDEFINED_FUNCTION, "could not find {} {what} named \"{}\"", if what == "aggregate" { "an" } else { "a" }, names::dotted(&o.name)),
            [f] => *f,
            _ => unreachable!(),
        },
        Some(args) => {
            let mut types = Vec::new();
            for (_, t) in args {
                types.push(resolve_type(Some(cat), t, &mut vec![])?);
            }
            let inputs: Vec<u32> = args.iter().zip(&types).filter(|((m, _), _)| *m != 'o').map(|(_, t)| t.oid).collect();
            let all: Vec<u32> = types.iter().map(|t| t.oid).collect();
            let mut hit = named.iter().find(|f| f.input_types() == inputs && (kind != RoutineKind::Procedure || f.procedure));
            // of a procedure, all parameters may be listed, or only the
            // input ones; if no modes are given that can be ambiguous
            if kind != RoutineKind::Function && args.iter().all(|(m, _)| *m == 'i') {
                let other = named.iter().find(|f| f.procedure && f.params.iter().map(|p| p.ty.oid).collect::<Vec<_>>() == all);
                match (hit, other) {
                    (Some(a), Some(b)) if a.oid != b.oid => return pg_err!(code::AMBIGUOUS_FUNCTION, "{what} name \"{}\" is not unique", o.name),
                    (None, b) => hit = b,
                    _ => {}
                }
            }
            let list = types.iter().map(FnType::format).collect::<Vec<_>>().join(", ");
            match hit {
                Some(f) => *f,
                None if let Some(p) = builtins.iter().find(|p| p.args == inputs) => {
                    if kind == RoutineKind::Aggregate && p.kind != 'a' {
                        return pg_err!(code::WRONG_OBJECT_TYPE, "function {}({list}) is not an aggregate", names::dotted(&o.name));
                    }
                    return Err(required(p));
                }
                None if missing_ok => return Ok(None),
                None => {
                    let list = if kind == RoutineKind::Aggregate && args.is_empty() { "*".into() } else { list };
                    return pg_err!(code::UNDEFINED_FUNCTION, "{what} {}({list}) does not exist", names::dotted(&o.name));
                }
            }
        }
    };
    if kind == RoutineKind::Aggregate && found.agg.is_none() {
        return pg_err!(code::WRONG_OBJECT_TYPE, "function {} is not an aggregate", found.long_signature());
    }
    if (kind == RoutineKind::Function && found.procedure) || (kind == RoutineKind::Procedure && !found.procedure) {
        return pg_err!(code::WRONG_OBJECT_TYPE, "{} is not a {what}", found.long_signature());
    }
    Ok(Some(found))
}

/// TypeNameToString(): the types with a syntax of their own are those of
/// pg_catalog
pub(crate) fn type_name_text(t: &TypeName) -> String {
    let (base, array) = match t.name.strip_suffix("[]") {
        Some(b) => (b, "[]"),
        None => (t.name.as_str(), ""),
    };
    let own = match base {
        "int" | "integer" => "int4",
        "smallint" => "int2",
        "bigint" => "int8",
        "real" => "float4",
        "double precision" | "float" => "float8",
        "decimal" | "numeric" | "dec" => "numeric",
        "boolean" => "bool",
        "varchar" => "varchar",
        "char" | "character" => "bpchar",
        "bit" | "varbit" | "interval" => base,
        "timestamp" | "timestamp without time zone" => "timestamp",
        "timestamp with time zone" => "timestamptz",
        "time" | "time without time zone" => "time",
        "time with time zone" => "timetz",
        _ => return t.name.clone(),
    };
    format!("pg_catalog.{own}{array}")
}

/// The functions that return rows of dropped tables or views, or whose
/// SQL-standard bodies use them
pub fn drop_dependents(storage: &Storage, txn: &Txn, cat: &Catalog, info: &SessionInfo, rels: &[String], cascade: bool, notices: &mut Vec<(&'static str, String)>) -> PgResult<()> {
    let mut found: Vec<Arc<Function>> = Vec::new();
    for r in rels {
        let using = functions_using(cat, r);
        if !using.is_empty() && !cascade {
            let me = crate::views::described(cat, r);
            let by_type = |f: &&Arc<Function>| f.ret.rel().as_ref() == Some(r);
            let line = |f: &Arc<Function>, what: &str| format!("function {} depends on {what}", f.signature());
            let mut lines: Vec<String> = using.iter().filter(by_type).map(|f| line(f, &format!("type {}", names::shown(r)))).collect();
            lines.extend(using.iter().filter(|f| !by_type(f)).map(|f| line(f, &me)));
            lines.extend(crate::views::dependency_tree(cat, r).into_iter().map(|(v, on)| format!("{} depends on {on}", crate::views::described(cat, &v))));
            return Err(PgError::new("2BP01", format!("cannot drop {me} because other objects depend on it"))
                .with_detail(lines.join("\n"))
                .with_hint("Use DROP ... CASCADE to drop the dependent objects too."));
        }
        for f in using {
            if !found.iter().any(|g| g.oid == f.oid) {
                found.push(f);
            }
        }
    }
    if found.is_empty() {
        return Ok(());
    }
    if let Some(d) = found.iter().flat_map(|f| dependents(cat, info, f.oid)).find(|d| !matches!(d, Dependent::Function(g) if found.iter().any(|f| f.oid == g.oid))) {
        return pg_err!(code::FEATURE_NOT_SUPPORTED, "DROP ... CASCADE to a function that {} uses is not implemented yet", d.describe(cat));
    }
    notices.push(("NOTICE", crate::engine::cascade_notice(&found.iter().map(|f| format!("function {}", f.signature())).collect::<Vec<_>>())));
    for f in &found {
        remove(storage, txn, f)?;
    }
    Ok(())
}

/// DROP FUNCTION, PROCEDURE and ROUTINE
#[allow(clippy::too_many_arguments)]
pub fn drop(db: &crate::engine::Database, txn: &Txn, cat: &Catalog, info: &SessionInfo, kind: RoutineKind, list: &[FunctionRef], if_exists: bool, cascade: bool, ri: &mut crate::ri::RiState) -> PgResult<ExecResult> {
    let mut r = ExecResult::command(format!("DROP {}", kind.name().to_uppercase()));
    let mut found: Vec<&Arc<Function>> = Vec::new();
    for n in list {
        if if_exists && let Some(s) = names::missing_schema(cat, &n.name) {
            r.notices.push(("NOTICE", format!("schema \"{s}\" does not exist, skipping")));
            continue;
        }
        match lookup(cat, kind, n, if_exists)? {
            Some(f) if f.agg.is_some() && kind != RoutineKind::Aggregate => {
                // RemoveObjects()
                return Err(PgError::new(code::WRONG_OBJECT_TYPE, format!("\"{}\" is an aggregate function", names::dotted(&n.name))).with_hint("Use DROP AGGREGATE to drop aggregate functions."));
            }
            Some(f) => found.push(f),
            None => {
                let args = match &n.args {
                    Some(a) => {
                        let types = a.iter().map(|(_, t)| resolve_type(Some(cat), t, &mut vec![]).map(|_| type_name_text(t))).collect::<PgResult<Vec<_>>>()?;
                        types.join(",")
                    }
                    None => String::new(),
                };
                r.notices.push(("NOTICE", format!("{} {}({args}) does not exist, skipping", kind.name(), names::dotted(&n.name))));
            }
        }
    }
    // where operators are among what depends on them
    let mut roots: Vec<_> = found.iter().map(|f| crate::schema::Object::Function(f.oid)).collect();
    roots.dedup();
    // (or functions, that use views which go)
    let views_used = |f: &&Arc<Function>| {
        dependents(cat, info, f.oid).iter().any(|d| match d {
            Dependent::View(v) => std::iter::once(v.clone()).chain(crate::views::dependent_views_deep(cat, v)).any(|v| !functions_using(cat, &v).is_empty()),
            _ => false,
        })
    };
    if crate::schema::reaches_operators(cat, info, &roots) || found.iter().any(views_used) || cat.event_triggers.iter().any(|t| found.iter().any(|f| f.oid == t.func)) {
        crate::schema::drop_objects(db, txn, cat, info, &roots, cascade, ri, &mut r.notices)?;
        return Ok(r);
    }
    drop_found(&db.storage, txn, cat, info, kind, found, cascade, r)
}

/// DROP SCHEMA ... CASCADE: its functions
pub fn drop_oids(storage: &Storage, txn: &Txn, cat: &Catalog, info: &SessionInfo, oids: &[u32]) -> PgResult<()> {
    let found = oids.iter().filter_map(|o| cat.functions.get(o)).collect();
    drop_found(storage, txn, cat, info, RoutineKind::Function, found, true, ExecResult::command("")).map(|_| ())
}

#[allow(clippy::too_many_arguments)]
fn drop_found(storage: &Storage, txn: &Txn, cat: &Catalog, info: &SessionInfo, kind: RoutineKind, found: Vec<&Arc<Function>>, cascade: bool, mut r: ExecResult) -> PgResult<ExecResult> {
    let gone: Vec<u32> = found.iter().map(|f| f.oid).collect();
    let mut views: Vec<String> = Vec::new();
    let mut functions: Vec<Arc<Function>> = Vec::new();
    let mut triggers: Vec<(String, u32)> = Vec::new();
    let mut policies: Vec<(String, u32)> = Vec::new();
    let mut rules: Vec<(String, u32)> = Vec::new();
    let mut statistics: Vec<(String, u32)> = Vec::new();
    let mut indexes: Vec<(String, String, String)> = Vec::new();
    for f in &found {
        let deps = dependents(cat, info, f.oid);
        let mut lines: Vec<(String, String)> = Vec::new();
        for d in deps {
            match d {
                Dependent::View(v) => {
                    lines.push((crate::views::described(cat, &v), String::new()));
                    lines.extend(crate::views::dependency_tree(cat, &v).into_iter().map(|(n, on)| (crate::views::described(cat, &n), on)));
                    let mut all = vec![v.clone()];
                    all.extend(crate::views::dependent_views_deep(cat, &v));
                    all.into_iter().for_each(|v| if !views.contains(&v) { views.push(v) });
                }
                Dependent::Function(g) if !gone.contains(&g.oid) => {
                    lines.push((format!("function {}", g.signature()), String::new()));
                    if !functions.iter().any(|x| x.oid == g.oid) {
                        functions.push(g);
                    }
                }
                Dependent::Function(_) => {}
                Dependent::Rule(_, _, oid) => {
                    let what = d.describe(cat);
                    lines.push((what.clone(), String::new()));
                    if !rules.iter().any(|x| x.1 == oid) {
                        rules.push((what, oid));
                    }
                }
                Dependent::Policy(_, _, oid) => {
                    let what = d.describe(cat);
                    lines.push((what.clone(), String::new()));
                    if !policies.iter().any(|x| x.1 == oid) {
                        policies.push((what, oid));
                    }
                }
                Dependent::Statistics(what, oid) => {
                    lines.push((what.clone(), String::new()));
                    if !statistics.iter().any(|x| x.1 == oid) {
                        statistics.push((what, oid));
                    }
                }
                Dependent::Trigger(what, oid) => {
                    lines.push((what.clone(), String::new()));
                    triggers.push((what, oid));
                }
                Dependent::Index(ref t, ref i) => {
                    let what = d.describe(cat);
                    lines.push((what.clone(), String::new()));
                    if !indexes.iter().any(|x| x.0 == *t && x.1 == *i) {
                        indexes.push((t.clone(), i.clone(), what));
                    }
                }
                Dependent::Relation(_) | Dependent::Table(..) => {
                    let what = d.describe(cat);
                    if cascade {
                        return pg_err!(code::FEATURE_NOT_SUPPORTED, "DROP {} ... CASCADE is not implemented yet for {what}", kind.name().to_uppercase());
                    }
                    lines.push((what, String::new()));
                }
            }
        }
        if !lines.is_empty() && !cascade {
            let me = format!("function {}", f.signature());
            let detail: Vec<String> = lines.iter().map(|(n, on)| format!("{n} depends on {}", if on.is_empty() { &me } else { on })).collect();
            return Err(PgError::new("2BP01", format!("cannot drop {me} because other objects depend on it"))
                .with_detail(detail.join("\n"))
                .with_hint("Use DROP ... CASCADE to drop the dependent objects too."));
        }
    }
    let extra: Vec<String> = functions.iter().map(|g| format!("function {}", g.signature())).chain(views.iter().map(|v| crate::views::described(cat, v))).chain(triggers.iter().map(|t| t.0.clone())).chain(indexes.iter().map(|i| i.2.clone())).chain(policies.iter().map(|p| p.0.clone())).chain(rules.iter().map(|p| p.0.clone())).chain(statistics.iter().map(|p| p.0.clone())).collect();
    if !extra.is_empty() {
        r.notices.push(("NOTICE", crate::engine::cascade_notice(&extra)));
    }
    for v in &views {
        crate::views::drop_row(storage, txn, cat, v)?;
    }
    let gone: Vec<&crate::trigger::Trigger> = cat.triggers.values().flat_map(|l| l.iter()).filter(|t| triggers.iter().any(|x| x.1 == t.oid)).collect();
    crate::trigger::drop_all(storage, txn, &gone)?;
    let gone: Vec<&crate::policy::Policy> = crate::policy::all(cat).filter(|p| policies.iter().any(|x| x.1 == p.oid)).collect();
    crate::policy::drop_all(storage, txn, &gone)?;
    crate::rules::all(cat).filter(|r| rules.iter().any(|x| x.1 == r.oid)).try_for_each(|r| r.remove(storage, txn))?;
    for s in cat.statexts.iter().filter(|s| statistics.iter().any(|x| x.1 == s.oid)) {
        crate::statext::delete(storage, txn, s)?;
    }
    for (t, i, _) in &indexes {
        let t = &cat.tables[t];
        if let Some(i) = t.indexes.iter().find(|x| x.name == *i) {
            crate::engine::remove_index(storage, txn, t, i)?;
        }
    }
    for f in found.into_iter().chain(&functions) {
        remove(storage, txn, f)?;
    }
    Ok(r)
}

/// AlterFunction(), RenameFunction and the like
pub fn alter(storage: &Storage, txn: &Txn, cat: &Catalog, info: &SessionInfo, kind: RoutineKind, name: &FunctionRef, action: &AlterFunctionAction) -> PgResult<ExecResult> {
    let Some(old) = lookup(cat, kind, name, false)? else { unreachable!() };
    let mut f = (**old).clone();
    match action {
        AlterFunctionAction::Options(list) => {
            let mut seen: Vec<&str> = Vec::new();
            for (o, loc) in list {
                let what = o.name();
                if what != "set" && seen.contains(&what) {
                    return Err(errpos(PgError::new(code::SYNTAX_ERROR, "conflicting or redundant options"), loc.get()));
                }
                seen.push(what);
                if f.procedure && !matches!(o, FnOption::Security(_) | FnOption::Set(..) | FnOption::Reset(_)) {
                    return Err(errpos(invalid("invalid attribute in procedure definition"), loc.get()));
                }
                apply_option(&mut f, o, info)?;
            }
        }
        AlterFunctionAction::Rename(to) => {
            crate::schema::rename_function(storage, txn, cat, info, old, to.clone())?;
            return Ok(ExecResult::command(format!("ALTER {}", kind.name().to_uppercase())));
        }
        AlterFunctionAction::Owner(_) => {}
        AlterFunctionAction::Schema(s) => {
            if s != names::schema_of(&f.name) {
                crate::schema::rename_function(storage, txn, cat, info, old, names::key(s, names::bare(&f.name)))?;
            }
            return Ok(ExecResult::command(format!("ALTER {}", kind.name().to_uppercase())));
        }
    }
    remove(storage, txn, old)?;
    f.row = proc_row(&f, &definition(&f));
    store(storage, txn, &f)?;
    Ok(ExecResult::command(format!("ALTER {}", kind.name().to_uppercase())))
}

pub fn comment(storage: &Storage, txn: &Txn, cat: &Catalog, kind: RoutineKind, name: &FunctionRef, text: Option<String>) -> PgResult<ExecResult> {
    let Some(old) = lookup(cat, kind, name, false)? else { unreachable!() };
    let mut f = (**old).clone();
    f.comment = text;
    remove(storage, txn, old)?;
    store(storage, txn, &f)?;
    Ok(ExecResult::command("COMMENT"))
}

/// What uses a function
pub enum Dependent {
    View(String),
    Function(Arc<Function>),
    /// a default or a constraint of a table, and which
    Table(String, String),
    /// an index: its table and name
    Index(String, String),
    /// a table whose partition key it is in
    Relation(String),
    /// its description and its oid
    Trigger(String, u32),
    /// its table, name and oid
    Policy(String, String, u32),
    Rule(String, String, u32),
    /// its description and its oid
    Statistics(String, u32),
}

impl Dependent {
    pub fn describe(&self, cat: &Catalog) -> String {
        match self {
            Dependent::View(v) => crate::views::described(cat, v),
            Dependent::Function(f) => format!("function {}", f.signature()),
            Dependent::Relation(t) => format!("table {}", names::shown(t)),
            Dependent::Table(t, _) | Dependent::Trigger(t, _) | Dependent::Statistics(t, _) => t.clone(),
            Dependent::Rule(t, r, _) => format!("rule {r} on {}", crate::views::described(cat, t)),
            Dependent::Policy(t, p, _) => format!("policy {} on table {}", quote_identifier(p), names::shown(t)),
            Dependent::Index(t, i) => format!("index {}", names::shown(&names::beside(t, i))),
        }
    }
}

/// The user's functions that a query, an expression or a statement calls
/// (what recordDependencyOnExpr() finds)
pub(crate) fn calls(cat: &Catalog, info: &SessionInfo, bind: impl FnOnce(&mut Binder) -> PgResult<()>) -> BTreeSet<u32> {
    let mut b = Binder::new(cat, info, &[]);
    // what cannot be analyzed any more depends on nothing
    let _ = bind(&mut b);
    // (what a user's operator calls: the operator depends on it)
    b.called.retain(|f| !b.called_by_operator.contains(f));
    b.called
}

/// The tables whose primary key a view's GROUP BY relies on
pub fn view_keys(cat: &Catalog, info: &SessionInfo, v: &crate::catalog::View) -> BTreeSet<u32> {
    if !v.query_sql.to_ascii_lowercase().contains("group") {
        return BTreeSet::new();
    }
    let mut b = Binder::new(cat, info, &[]);
    let _ = b.bind_select(&v.query);
    b.keyed
}

pub fn view_calls(cat: &Catalog, info: &SessionInfo, v: &crate::catalog::View) -> BTreeSet<u32> {
    if cat.functions.is_empty() && cat.operators.is_empty() {
        return BTreeSet::new();
    }
    calls(cat, info, |b| b.bind_select(&v.query).map(|_| ()))
}

pub fn default_calls(cat: &Catalog, info: &SessionInfo, d: &Expr, ty: &DataType) -> BTreeSet<u32> {
    if cat.functions.is_empty() && cat.operators.is_empty() {
        return BTreeSet::new();
    }
    calls(cat, info, |b| b.bind_argument_default(d, ty.oid()).map(|_| ()))
}

pub fn check_calls(cat: &Catalog, info: &SessionInfo, t: &crate::catalog::Table, e: &Expr) -> BTreeSet<u32> {
    if cat.functions.is_empty() && cat.operators.is_empty() {
        return BTreeSet::new();
    }
    calls(cat, info, |b| {
        b.push_table_scope(t, None);
        b.bind_scalar(e).map(|_| ())
    })
}

/// The functions that a body in SQL-standard form calls
pub fn body_calls(cat: &Catalog, info: &SessionInfo, f: &Arc<Function>) -> BTreeSet<u32> {
    if matches!(f.body, Body::Text(_)) {
        return BTreeSet::new();
    }
    let types: Vec<DataType> = f.inputs().map(|p| data_type(p.ty.oid).unwrap_or(DataType::Unknown)).collect();
    let Ok(call) = Call::new(cat, f.clone(), types) else { return BTreeSet::new() };
    let info = call.info(cat, info);
    let mut out = BTreeSet::new();
    for s in statements(f).unwrap_or_default() {
        out.extend(calls(cat, &info, |b| {
            b.params_from(&call.arg_types);
            b.modifying_with = s.with().is_some_and(|w| w.modifying().is_some());
            crate::engine::describe_statement(b, &s).map(|_| ())
        }));
    }
    out
}

/// Look at a body with its arguments
pub fn in_body<T>(cat: &Catalog, info: &SessionInfo, f: &Arc<Function>, look: impl FnOnce(&Catalog, &SessionInfo, &[DataType]) -> PgResult<T>) -> PgResult<T> {
    let types: Vec<DataType> = f.inputs().map(|p| data_type(p.ty.oid).unwrap_or(DataType::Unknown)).collect();
    let call = Call::new(cat, f.clone(), types)?;
    let info = call.info(cat, info);
    look(cat, &info, &call.arg_types)
}

/// The tables and views a body in SQL-standard form names
pub fn body_relations(f: &Function) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    out.extend(f.params.iter().map(|p| &p.ty).chain([&f.ret]).filter_map(FnType::rel));
    if !matches!(f.body, Body::Text(_)) {
        for s in statements(f).unwrap_or_default() {
            out.extend(crate::parse_cte::statement_references(&s));
            match &s {
                Statement::Insert(i) => out.insert(i.table.clone()),
                Statement::Update(u) => out.insert(u.table.clone()),
                Statement::Delete(d) => out.insert(d.table.clone()),
                Statement::Merge(m) => out.insert(m.table.clone()),
                _ => false,
            };
        }
    }
    out
}

/// Is the type in the function's signature, or in a body in SQL-standard
/// form?
pub fn uses_type(f: &Function, oid: u32) -> bool {
    let uses = |t: &FnType| t.oid == oid || data_type(t.oid).is_some_and(|t| crate::pgtype::mentions(&t, oid));
    let token = format!("\"{}\"", crate::pgtype::token(oid));
    uses(&f.ret)
        || f.params.iter().any(|p| uses(&p.ty) || p.default.as_ref().is_some_and(|d| d.to_sql().contains(&token)))
        || match &f.body {
            Body::Text(_) => false,
            Body::Return(_, sql) => sql.contains(&token),
            Body::Atomic(list) => list.iter().any(|x| x.1.contains(&token)),
        }
}

/// The functions that keep a table or view from being dropped
pub fn functions_using(cat: &Catalog, rel: &str) -> Vec<Arc<Function>> {
    // those that return its rows come first
    let mut v: Vec<Arc<Function>> = cat.functions.values().filter(|f| body_relations(f).contains(rel)).cloned().collect();
    v.sort_by_key(|f| f.ret.rel().as_deref() != Some(rel));
    v
}

pub fn dependents(cat: &Catalog, info: &SessionInfo, oid: u32) -> Vec<Dependent> {
    // reportDependentObjects(): by age
    let mut out: Vec<(u32, Dependent)> = Vec::new();
    for t in cat.tables.values() {
        for c in &t.columns {
            if let Some(d) = &c.default
                && (if c.generated.is_some() { check_calls(cat, info, t, d) } else { default_calls(cat, info, d, &c.ty) }).contains(&oid)
            {
                out.push((t.oid, Dependent::Table(format!("{}column {} of table {}", if c.generated.is_some() { "" } else { "default value for " }, quote_identifier(&c.name), names::shown(&t.name)), t.name.clone())));
            }
        }
        if t.partition_by.as_ref().is_some_and(|p| p.keys.iter().filter_map(|k| k.expr.as_ref()).any(|e| check_calls(cat, info, t, e).contains(&oid))) {
            out.push((t.oid, Dependent::Relation(t.name.clone())));
        }
        for c in &t.checks {
            if check_calls(cat, info, t, &c.expr).contains(&oid) {
                out.push((t.oid, Dependent::Table(format!("constraint {} on table {}", quote_identifier(&c.name), names::shown(&t.name)), t.name.clone())));
            }
        }
    }
    for t in cat.tables.values() {
        out.extend(t.indexes.iter().filter(|i| i.exprs().any(|e| check_calls(cat, info, t, e).contains(&oid))).map(|i| (i.oid, Dependent::Index(t.name.clone(), i.name.clone()))));
    }
    for s in cat.statexts.iter().filter(|s| !s.exprs().is_empty()) {
        if cat.table_by_oid(s.rel).is_some_and(|t| s.exprs().iter().any(|e| check_calls(cat, info, t, e).contains(&oid))) {
            out.push((s.oid, Dependent::Statistics(s.describe(), s.oid)));
        }
    }
    out.extend(cat.rules().filter(|v| view_calls(cat, info, v).contains(&oid)).map(|v| (v.oid, Dependent::View(v.name.clone()))));
    out.extend(cat.functions.values().filter(|f| f.oid != oid && body_calls(cat, info, f).contains(&oid)).map(|f| (f.oid, Dependent::Function(f.clone()))));
    out.extend(cat.triggers.values().flat_map(|l| l.iter()).filter(|t| t.func == oid).map(|t| (t.oid, Dependent::Trigger(crate::trigger::describe(cat, t), t.oid))));
    for r in crate::rules::all(cat).filter(|r| crate::rules::calls(cat, info, r).contains(&oid)) {
        if let Some(t) = crate::rules::relation_name(cat, r.rel) {
            out.push((r.oid, Dependent::Rule(t.to_string(), r.def.name.clone(), r.oid)));
        }
    }
    for p in crate::policy::all(cat).filter(|p| crate::policy::calls(cat, info, p).contains(&oid)) {
        if let Some(t) = cat.table_by_oid(p.rel) {
            out.push((p.oid, Dependent::Policy(t.name.clone(), p.name.clone(), p.oid)));
        }
    }
    out.sort_by_key(|x| x.0);
    out.into_iter().map(|x| x.1).collect()
}

// ----------------------------------------------------------------------
// Calls
// ----------------------------------------------------------------------

/// A call of a function: what depends on the types of its arguments
#[derive(Debug, Clone)]
pub struct Call {
    pub func: Arc<Function>,
    /// of the input arguments (for a procedure called: of all)
    pub arg_types: Vec<DataType>,
    pub ret: DataType,
    /// the columns of a composite result; None if it is one value, or a
    /// record whose columns are not known
    pub columns: Option<Vec<(String, DataType)>>,
}

impl PartialEq for Call {
    fn eq(&self, o: &Call) -> bool {
        self.func.oid == o.func.oid && self.arg_types == o.arg_types && self.ret == o.ret && self.columns == o.columns
    }
}

/// resolve_polymorphic_argtypes(), for one type
fn actual_type(t: &FnType, f: &Function, args: &[DataType]) -> PgResult<DataType> {
    use pgcat::*;
    if matches!(t.oid, pgcat::TRIGGEROID | pgcat::EVENT_TRIGGEROID) {
        return Ok(DataType::Void);
    }
    if !t.polymorphic() {
        return data_type(t.oid).or((t.oid == VOIDOID).then_some(DataType::Void)).ok_or_else(|| PgError::new(code::FEATURE_NOT_SUPPORTED, format!("type {} is not implemented yet", t.format())));
    }
    // (ranges, their subtypes and multiranges follow from each other)
    let ranges = |o: u32| matches!(o, ANYRANGEOID | ANYMULTIRANGEOID | ANYCOMPATIBLERANGEOID | ANYCOMPATIBLEMULTIRANGEOID);
    if ranges(t.oid) || f.inputs().any(|p| ranges(p.ty.oid)) {
        let actual: Vec<u32> = args.iter().map(DataType::oid).collect();
        let mut declared: Vec<u32> = f.inputs().map(|p| p.ty.oid).take(actual.len()).collect();
        let oid = parse_coerce::enforce_generic_type_consistency(&actual, &mut declared, t.oid, false)?;
        return DataType::from_oid(oid).ok_or_else(|| PgError::new(code::FEATURE_NOT_SUPPORTED, format!("type {} is not implemented yet", pgcat::format_type_be(oid))));
    }
    let family = |o: u32| matches!(o, ANYCOMPATIBLEOID | ANYCOMPATIBLEARRAYOID | ANYCOMPATIBLENONARRAYOID);
    let array = |o: u32| matches!(o, ANYARRAYOID | ANYCOMPATIBLEARRAYOID);
    let elem = f.inputs().zip(args).filter(|(p, _)| p.ty.polymorphic() && family(p.ty.oid) == family(t.oid)).find_map(|(p, a)| match a {
        DataType::Unknown => None,
        DataType::Array(e) if array(p.ty.oid) => Some((**e).clone()),
        a if !array(p.ty.oid) => Some(a.clone()),
        _ => None,
    });
    match elem {
        Some(e) if array(t.oid) => Ok(DataType::Array(Box::new(e))),
        Some(e) => Ok(e),
        None => pg_err!(code::DATATYPE_MISMATCH, "could not determine actual type of argument declared {}", t.format()),
    }
}

impl Call {
    pub fn new(_cat: &Catalog, func: Arc<Function>, arg_types: Vec<DataType>) -> PgResult<Call> {
        let outputs: Vec<&Param> = func.params.iter().filter(|p| p.is_output()).collect();
        let ret = actual_type(&func.ret, &func, &arg_types)?;
        let columns = if let DataType::Composite(o) = &crate::pgtype::base_type(&ret) {
            Some(crate::pgtype::row_desc(*o).unwrap_or_default().to_vec())
        } else if ret == DataType::Record && !outputs.is_empty() {
            let mut cols = Vec::new();
            for (i, p) in outputs.iter().enumerate() {
                let name = if p.name.is_empty() { format!("column{}", i + 1) } else { p.name.clone() };
                cols.push((name, actual_type(&p.ty, &func, &arg_types)?));
            }
            Some(cols)
        } else {
            None
        };
        Ok(Call { func, arg_types, ret, columns })
    }

    /// The name of the single result column: that of the only output
    /// argument, if it has one
    pub fn value_name(&self) -> Option<&str> {
        let mut out = self.func.params.iter().filter(|p| p.is_output());
        match (out.next(), out.next()) {
            (Some(p), None) if !p.name.is_empty() => Some(&p.name),
            _ => None,
        }
    }

    /// The type of an output parameter
    pub fn output_type(&self, p: &Param) -> Option<DataType> {
        actual_type(&p.ty, &self.func, &self.arg_types).ok()
    }

    /// The session as the body's statements see it: with the names of the
    /// arguments, and the function's settings
    pub fn info(&self, cat: &Catalog, info: &SessionInfo) -> SessionInfo {
        let mut info = info.clone();
        if self.func.secdef {
            // fmgr_security_definer()
            info.me = crate::acl::Me { role: cat.sec.owner(crate::acl::CLASS_PROC, self.func.oid), definer: true, ..info.me };
            info.user = cat.sec.role_name(info.me.role);
        }
        let names = self.func.params.iter().filter(|p| p.is_input()).map(|p| p.name.clone()).collect();
        info.fn_args = Some(Arc::new(FnArgs { function: names::bare(&self.func.name).to_string(), names, scope: None }));
        info.transitions = Default::default();
        if !self.func.config.is_empty() {
            let mut s = (*info.settings).clone();
            s.extend(self.func.config.iter().map(|(n, v)| (n.to_lowercase(), v.clone())));
            info.settings = Arc::new(s);
        }
        info
    }
}

/// What a name in the SQL of a PL/pgSQL function stands for
#[derive(Debug, Clone)]
pub struct NamedArg {
    pub index: usize,
    pub ty: DataType,
    /// of a record
    pub columns: Option<crate::types::RowDesc>,
}

impl From<(usize, DataType)> for NamedArg {
    fn from((index, ty): (usize, DataType)) -> NamedArg {
        NamedArg { index, ty, columns: None }
    }
}

/// The variables of a PL/pgSQL function, for the SQL in it
pub trait Names: std::fmt::Debug + Send + Sync {
    fn resolve(&self, parts: &[String]) -> PgResult<Option<NamedArg>>;
    /// the fields of a record: name, parameter and type
    fn fields(&self, parts: &[String]) -> PgResult<Option<Vec<(String, usize, DataType)>>>;
    fn conflict(&self) -> crate::plpgsql::gram::Conflict;
}

/// The names of a function's arguments, for its body (sql_fn_make_param)
#[derive(Debug)]
pub struct FnArgs {
    pub function: String,
    pub names: Vec<String>,
    pub scope: Option<Arc<dyn Names>>,
}

impl FnArgs {
    /// sql_fn_post_column_ref(): the argument that a name stands for which
    /// is no column's
    pub fn find(&self, parts: &[String]) -> Option<usize> {
        let name = match parts {
            [n] => n,
            [f, n] if *f == self.function => n,
            _ => return None,
        };
        self.names.iter().position(|n| n == name && !n.is_empty())
    }
}

/// What the functions called by one statement share: their analyzed
/// bodies, and the constraint checks they leave for the end of the
/// transaction
#[derive(Debug, Default)]
pub struct Calls {
    pub read_only: std::sync::atomic::AtomicBool,
    pub(crate) bodies: Mutex<Vec<(Call, Arc<Vec<Step>>, crate::acl::Me)>>,
    pub ri: Mutex<crate::ri::RiState>,
    /// PL/pgSQL functions, compiled for their arguments' types
    pub(crate) programs: Mutex<Vec<(Call, Arc<crate::plpgsql::exec::Program>)>>,
    /// the catalog, once a function has changed it, and how often that was
    pub(crate) catalog: Mutex<Option<Arc<Catalog>>>,
    pub(crate) generation: std::sync::atomic::AtomicU64,
    /// RAISE NOTICE and the like
    pub(crate) notices: Mutex<Vec<(&'static str, String)>>,
    /// blocks with an EXCEPTION clause that are running
    pub(crate) guarded: std::sync::atomic::AtomicUsize,
    /// loops over the rows of something else than a SELECT
    pub(crate) writing_loops: std::sync::atomic::AtomicUsize,
    /// the errors that loops will meet when they have used up their rows
    pub(crate) broken: Mutex<Vec<PgError>>,
}

impl Calls {
    pub(crate) fn is_read_only(&self) -> bool {
        self.read_only.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// A function has defined something: the others see it
    pub(crate) fn defined(&self, now: &Arc<Catalog>) {
        self.generation.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.bodies.lock().unwrap_or_else(|e| e.into_inner()).clear();
        self.programs.lock().unwrap_or_else(|e| e.into_inner()).clear();
        *self.catalog.lock().unwrap_or_else(|e| e.into_inner()) = Some(now.clone());
    }
}

/// A statement of a body, analyzed
#[derive(Debug)]
pub(crate) enum Step {
    /// `locks`: the command, if it locks rows
    Query { query: Query, rights: (Vec<crate::acl::Need>, std::collections::BTreeSet<u32>), locks: Option<&'static str>, result: Option<Shape> },
    Statement { stmt: Statement, what: &'static str, result: Option<Shape> },
    /// a command that defines something; the statements after it are
    /// analyzed when it is done
    Utility { stmt: Statement, what: &'static str },
    Call { call: Arc<Call>, args: Vec<BExpr> },
    /// a statement that is an error when it runs
    Refused(&'static str),
}

/// How the last statement's rows become the result
#[derive(Debug)]
pub(crate) enum Shape {
    /// one column that is the value (or the whole row)
    Value(BExpr),
    /// a row of these columns
    Row(Vec<BExpr>, Arc<Vec<(String, DataType)>>),
}

/// The statements of a body
fn statements(f: &Function) -> PgResult<Vec<Statement>> {
    match &f.body {
        Body::Text(t) => crate::parser::parse_written(t),
        Body::Return(e, _) => Ok(vec![Statement::Select(Box::new(SelectStmt { targets: vec![SelectItem::Expr { expr: (**e).clone(), alias: None }], ..Default::default() }))]),
        Body::Atomic(s) => Ok(s.iter().map(|x| x.0.clone()).collect()),
    }
}

/// The analysis of a body, with check_sql_fn_retval() at the end: of the
/// statements from `from` on, up to one that defines something
fn bind_body(cat: &Catalog, info: &SessionInfo, call: &Call, from: usize, validating: bool) -> PgResult<Vec<Step>> {
    let f = &call.func;
    let info = call.info(cat, info);
    let ps = crate::engine::planner_settings(&info.settings);
    let stmts = statements(f)?;
    let n = stmts.len();
    let mut steps = Vec::new();
    let context = |e: PgError, i: usize| {
        if validating || e.sqlstate == crate::storage::WAIT_SQLSTATE {
            return e;
        }
        let e = match &f.body {
            Body::Text(t) if e.position.is_some() && e.internal_query().is_none() => e.with_query(t),
            Body::Text(_) => e,
            _ => PgError { position: None, ..e },
        };
        e.with_context(format!("SQL function \"{}\" statement {}", f.name, i + 1))
    };
    for (i, mut stmt) in stmts.into_iter().enumerate().skip(from) {
        if matches!(f.body, Body::Text(_)) && crate::engine::defines(&stmt) {
            let what = crate::engine::command_name(&stmt);
            if i + 1 == n && f.ret.oid != VOIDOID {
                shape(cat, &info, call, None).map_err(|e| context(e, i))?;
            }
            steps.push(Step::Utility { stmt, what });
            if validating {
                continue;
            }
            return Ok(steps);
        }
        if matches!(f.body, Body::Text(_)) {
            crate::resolve::statement(cat, &info, &mut stmt).map_err(|e| context(e, i))?;
        }
        let mut b = Binder::new(cat, &info, &[]);
        b.params_from(&call.arg_types);
        let modifying = stmt.with().is_some_and(|w| w.modifying().is_some());
        let what = crate::engine::command_name(&stmt);
        let mut step = match &stmt {
            Statement::Select(s) if !modifying => {
                let q = b.bind_select(s).map_err(|e| context(e, i))?;
                Step::Query { query: crate::optimizer::optimize_select(q, cat, &ps), rights: (std::mem::take(&mut b.needs), std::mem::take(&mut b.called)), locks: crate::engine::writes(&stmt), result: None }
            }
            Statement::Select(_) | Statement::Insert(_) | Statement::Update(_) | Statement::Delete(_) | Statement::Merge(_) => {
                b.modifying_with = modifying;
                let columns = crate::engine::describe_statement(&mut b, &stmt).map_err(|e| context(e, i))?;
                if i + 1 == n && f.ret.oid != VOIDOID {
                    let shape = shape(cat, &info, call, columns.as_deref()).map_err(|e| context(e, i))?;
                    steps.push(Step::Statement { stmt, what, result: Some(shape) });
                    break;
                }
                Step::Statement { stmt, what, result: None }
            }
            Statement::Begin { .. } | Statement::Commit { .. } | Statement::Rollback { .. } | Statement::Savepoint { .. } | Statement::Release { .. } | Statement::RollbackTo { .. } => {
                Step::Refused(what)
            }
            Statement::Call(e) => {
                let (call, args) = b.bind_call(e).map_err(|e| context(e, i))?;
                if call.columns.is_some() {
                    return Err(context(PgError::new(code::FEATURE_NOT_SUPPORTED, "calling procedures with output arguments is not supported in SQL functions"), i));
                }
                Step::Call { call, args }
            }
            Statement::Notify { .. } | Statement::Listen { .. } | Statement::Unlisten { .. } if matches!(f.body, Body::Text(_)) => Step::Statement { stmt, what, result: None },
            _ if matches!(f.body, Body::Atomic(_)) => {
                return Err(context(PgError::new(code::FEATURE_NOT_SUPPORTED, format!("{what} is not yet supported in unquoted SQL function body")), i));
            }
            _ => return Err(context(PgError::new(code::FEATURE_NOT_SUPPORTED, format!("{what} in an SQL function is not implemented yet")), i)),
        };
        if i + 1 == n && f.ret.oid != VOIDOID && matches!(step, Step::Call { .. } | Step::Refused(_)) {
            shape(cat, &info, call, None).map_err(|e| context(e, i))?;
        }
        if i + 1 == n
            && f.ret.oid != VOIDOID
            && let Step::Query { query, result, .. } = &mut step
        {
            *result = Some(shape(cat, &info, call, Some(&query.columns)).map_err(|e| context(e, i))?);
        }
        steps.push(step);
    }
    if steps.is_empty() && f.ret.oid != VOIDOID {
        shape(cat, &info, call, None)?;
    }
    Ok(steps)
}

/// check_sql_stmt_retval()
fn shape(cat: &Catalog, info: &SessionInfo, call: &Call, columns: Option<&[OutputColumn]>) -> PgResult<Shape> {
    let f = &call.func;
    let declared = if f.ret.polymorphic() { pgcat::format_type_be(call.ret.oid()) } else { f.ret.format() };
    let mismatch = |d: String| invalid(format!("return type mismatch in function declared to return {declared}")).with_detail(d);
    let Some(columns) = columns else {
        return Err(mismatch("Function's final statement must be SELECT or INSERT/UPDATE/DELETE/MERGE RETURNING.".into()));
    };
    let mut b = Binder::new(cat, info, &[]);
    let name = |t: &DataType| pgcat::format_type_be(t.oid());
    let mut cast = |k: usize, to: &DataType| {
        let from = &columns[k].ty;
        if from.oid() == to.oid() && !matches!(to, DataType::Char(1..) | DataType::Varchar(Some(_)) | DataType::Numeric(Some(_)) | DataType::Bit(1..)) {
            return Some(BExpr::Column(k));
        }
        b.coerce_assign(BExpr::Column(k), from, "", to).ok()
    };
    let whole = |t: &DataType| *t == DataType::Record || *t == call.ret;
    if !matches!(call.ret, DataType::Record | DataType::Composite(_)) {
        if columns.len() != 1 {
            return Err(mismatch("Final statement must return exactly one column.".into()));
        }
        return cast(0, &call.ret).map(Shape::Value).ok_or_else(|| mismatch(format!("Actual return type is {}.", name(&columns[0].ty))));
    }
    // a single column may be the whole row
    if columns.len() == 1 && !f.procedure && whole(&columns[0].ty) {
        return Ok(Shape::Value(BExpr::Column(0)));
    }
    let Some(want) = &call.columns else {
        // a record of whatever columns there are
        let desc: Vec<(String, DataType)> = columns.iter().map(|c| (c.name.clone(), c.ty.clone())).collect();
        return Ok(Shape::Row((0..columns.len()).map(BExpr::Column).collect(), Arc::new(desc)));
    };
    let mut casts = Vec::new();
    for (k, c) in columns.iter().enumerate() {
        let Some((_, t)) = want.get(k) else { return Err(mismatch("Final statement returns too many columns.".into())) };
        casts.push(cast(k, t).ok_or_else(|| mismatch(format!("Final statement returns {} instead of {} at column {}.", name(&c.ty), name(t), k + 1)))?);
    }
    if columns.len() < want.len() {
        return Err(mismatch("Final statement returns too few columns.".into()));
    }
    Ok(Shape::Row(casts, Arc::new(want.clone())))
}

/// fmgr_sql(): run the body; its result as values, or as records
fn run(call: &Call, args: &[Datum], ctx: &ExecCtx, first_only: bool) -> PgResult<Vec<Datum>> {
    let f = &call.func;
    if f.strict && args.iter().any(Datum::is_null) {
        return Ok(vec![]);
    }
    if f.lang == Lang::PlPgSql {
        return crate::plpgsql::call(call, args, ctx, None);
    }
    crate::stack::check_stack_depth()?;
    let shared = ctx.session.calls.clone();
    // a function called before may have changed the catalog
    let changed = shared.catalog.lock().unwrap_or_else(|e| e.into_inner()).clone();
    if let (Some(c), Some((storage, txn))) = (&changed, ctx.rows.transaction())
        && !std::ptr::eq(&**c, ctx.catalog)
    {
        let rows = crate::engine::TxnRows::new(storage, txn, c);
        return run(call, args, &ExecCtx::new(c, &rows, ctx.params, ctx.session), first_only);
    }
    let known = shared.bodies.lock().unwrap_or_else(|e| e.into_inner()).iter().find(|b| b.0 == *call && b.2 == ctx.session.me).map(|b| b.1.clone());
    let steps = match known {
        Some(s) => s,
        None => {
            let s = Arc::new(bind_body(ctx.catalog, ctx.session, call, 0, false)?);
            if !matches!(s.last(), Some(Step::Utility { .. })) {
                shared.bodies.lock().unwrap_or_else(|e| e.into_inner()).push((call.clone(), s.clone(), ctx.session.me));
            }
            s
        }
    };
    let n = if matches!(steps.last(), Some(Step::Utility { .. })) { statements(f)?.len() } else { steps.len() };
    let info = call.info(ctx.catalog, ctx.session);
    let types: Vec<Option<DataType>> = call.arg_types.iter().cloned().map(Some).collect();
    let mut out = Vec::new();
    let mut steps = steps;
    let mut first = 0;
    // what the function itself has defined
    let mut own: Option<Arc<Catalog>> = None;
    for i in 0..n {
        let last = own.clone();
        let rows = last.as_ref().and_then(|c| ctx.rows.transaction().map(|(s, t)| crate::engine::TxnRows::new(s, t, c)));
        let ctx = &match (&last, &rows) {
            (Some(c), Some(r)) => ExecCtx::new(c, r, ctx.params, ctx.session),
            _ => ExecCtx::new(ctx.catalog, ctx.rows, ctx.params, ctx.session),
        };
        let r = (|| {
            crate::interrupt::check_for_interrupts()?;
            if f.volatile == 'v' && i > 0
                && let Some((storage, txn)) = ctx.rows.transaction()
            {
                storage.next_statement(txn);
            }
            if i == first + steps.len() {
                steps = Arc::new(bind_body(ctx.catalog, ctx.session, call, i, false).map_err(|e| PgError { context: None, ..e })?);
                first = i;
            }
            let step = &steps[i - first];
            let inner = ExecCtx::new(ctx.catalog, ctx.rows, args, &info);
            let (rows, result) = match step {
                Step::Query { query, rights, locks, result } => {
                    crate::acl::check(ctx.catalog, &info, &rights.0, &rights.1)?;
                    if let Some(what) = locks
                        && f.volatile != 'v'
                    {
                        return pg_err!(code::FEATURE_NOT_SUPPORTED, "{what} is not allowed in a non-volatile function");
                    }
                    let first = first_only && !f.retset && result.is_some();
                    (if first { crate::exec::first_row(query, &inner)?.into_iter().collect() } else { crate::exec::exec_query(query, &inner, None)? }, result)
                }
                Step::Utility { stmt, what } => {
                    if f.volatile != 'v' {
                        return pg_err!(code::FEATURE_NOT_SUPPORTED, "{what} is not allowed in a non-volatile function");
                    }
                    if shared.is_read_only() {
                        return pg_err!("25006", "cannot execute {what} in a read-only transaction");
                    }
                    let (Some((_, txn)), Some(seq)) = (ctx.rows.transaction(), &info.seq) else {
                        return pg_err!(code::FEATURE_NOT_SUPPORTED, "{what} is not possible here");
                    };
                    let stmt = crate::resolve::ready(ctx.catalog, &info, stmt)?;
                    let queue = || shared.ri.lock().unwrap_or_else(|e| e.into_inner());
                    let mut ri = queue().nested();
                    let r = crate::engine::utility(&seq.db, txn, ctx.catalog, &info, &stmt, args, &types, &mut ri).expect("a command that defines something")?;
                    queue().deferred.append(&mut ri.deferred);
                    shared.notices.lock().unwrap_or_else(|e| e.into_inner()).extend(r.notices);
                    let now = seq.db.catalog(txn, &info)?;
                    shared.defined(&now);
                    own = Some(now);
                    (vec![], &None)
                }
                Step::Refused(what) => return pg_err!(code::FEATURE_NOT_SUPPORTED, "{what} is not allowed in an SQL function"),
                Step::Call { call, args } => {
                    if f.volatile != 'v' {
                        return pg_err!(code::FEATURE_NOT_SUPPORTED, "CALL is not allowed in a non-volatile function");
                    }
                    crate::acl::check_function(ctx.catalog, &info, &call.func)?;
                    let vals = args.iter().map(|a| eval(a, &vec![], &inner, None)).collect::<PgResult<Vec<_>>>()?;
                    run_visible(call, &vals, &inner, false)?;
                    (vec![], &None)
                }
                Step::Statement { stmt, what, result } => {
                    if f.volatile != 'v' {
                        return pg_err!(code::FEATURE_NOT_SUPPORTED, "{what} is not allowed in a non-volatile function");
                    }
                    if shared.is_read_only() && crate::engine::writes(stmt).is_some() {
                        return pg_err!("25006", "cannot execute {what} in a read-only transaction");
                    }
                    (ctx.rows.execute(stmt, args, &types, &info)?.rows, result)
                }
            };
            let Some(shape) = result else { return Ok(vec![]) };
            let mut vals = Vec::with_capacity(rows.len());
            for row in &rows {
                vals.push(match shape {
                    Shape::Value(BExpr::Column(0)) => row[0].clone(),
                    Shape::Value(e) => eval(e, row, &inner, None)?,
                    Shape::Row(casts, desc) => {
                        let v = casts.iter().map(|e| eval(e, row, &inner, None)).collect::<PgResult<Vec<_>>>()?;
                        RecordVal::datum(v, desc.clone())
                    }
                });
                if let (DataType::Composite(o), Some(Datum::Record(r))) = (&call.ret, vals.last())
                    && r.typ != *o
                {
                    let r = RecordVal::of_type(r.vals.clone(), *o);
                    vals.pop();
                    vals.push(r);
                }
            }
            Ok(vals)
        })();
        // each statement of a volatile function sees what those before it did
        out = r.map_err(|e: PgError| if e.sqlstate == crate::storage::WAIT_SQLSTATE { e } else { e.with_context(format!("SQL function \"{}\" statement {}", f.name, i + 1)) })?;
    }
    Ok(out)
}

/// A step of a volatile function starts with a new command id
fn run_visible(call: &Call, args: &[Datum], ctx: &ExecCtx, first_only: bool) -> PgResult<Vec<Datum>> {
    let _path = names::keep();
    // track_functions
    let _counted = match ctx.session.setting("track_functions").as_deref() {
        Some("all") => true,
        Some("pl") => matches!(call.func.lang, Lang::PlPgSql),
        _ => false,
    }
    .then(|| crate::stats::InFunction::new(call.func.oid));
    if call.func.volatile != 'v' {
        return run(call, args, ctx, first_only);
    }
    let caller = ctx.rows.enter();
    let r = run(call, args, ctx, first_only);
    if let Some(c) = caller {
        ctx.rows.leave(c);
    }
    r
}

/// The value of a call in an expression
pub fn call_scalar(call: &Call, args: &[Datum], ctx: &ExecCtx) -> PgResult<Datum> {
    Ok(run_visible(call, args, ctx, true)?.into_iter().next().unwrap_or(Datum::Null))
}

/// The results of a call as a set: its values or records. A function that
/// does not return a set gives one
pub fn call_set(call: &Call, args: &[Datum], ctx: &ExecCtx) -> PgResult<Vec<Datum>> {
    let mut v = run_visible(call, args, ctx, true)?;
    if !call.func.retset {
        v.truncate(1);
        if v.is_empty() {
            v.push(Datum::Null);
        }
    }
    Ok(v)
}

/// The rows of a call in FROM
pub fn call_rows(call: &Call, args: &[Datum], ctx: &ExecCtx) -> PgResult<Vec<Row>> {
    let mut out = Vec::new();
    for d in call_set(call, args, ctx)? {
        out.push(match (&call.columns, d) {
            (Some(want), Datum::Record(r)) => {
                if r.vals.len() != want.len() {
                    return Err(PgError::new(code::DATATYPE_MISMATCH, "function return row and query-specified return row do not match").with_detail(format!(
                        "Returned row contains {} attribute{}, but query expects {}.",
                        r.vals.len(),
                        if r.vals.len() == 1 { "" } else { "s" },
                        want.len()
                    )));
                }
                if let Some(i) = (0..want.len()).find(|&i| r.desc()[i].1.oid() != want[i].1.oid()) {
                    return Err(PgError::new(code::DATATYPE_MISMATCH, "function return row and query-specified return row do not match").with_detail(format!(
                        "Returned type {} at ordinal position {}, but query expects {}.",
                        pgcat::format_type_be(r.desc()[i].1.oid()),
                        i + 1,
                        pgcat::format_type_be(want[i].1.oid())
                    )));
                }
                r.vals.clone()
            }
            (Some(want), _) => vec![Datum::Null; want.len()],
            (None, d) => vec![d],
        });
    }
    Ok(out)
}

/// callcontext->atomic: a procedure with settings or privileges of its own
/// cannot end the transaction
pub(crate) fn may_end_transactions(f: &Function) -> bool {
    f.lang == Lang::PlPgSql && !f.secdef && f.config.is_empty()
}

/// ExecuteCallStmt(). The arguments include those for OUT parameters,
/// which are not looked at. `control`: it may end the transaction
pub(crate) fn call_procedure<'a>(call: &Call, args: &[Datum], ctx: &ExecCtx<'a>, control: Option<&'a dyn crate::engine::Transactions>) -> PgResult<ExecResult> {
    let mut rows = match control.filter(|_| may_end_transactions(&call.func)) {
        // (no statement goes on after it that must not see its changes)
        Some(c) => {
            let _path = names::keep();
            let _counted = matches!(ctx.session.setting("track_functions").as_deref(), Some("all" | "pl")).then(|| crate::stats::InFunction::new(call.func.oid));
            crate::plpgsql::call(call, args, ctx, Some(c))?
        }
        None => run_visible(call, args, ctx, true)?,
    };
    let mut r = ExecResult::command("CALL");
    if let Some(cols) = &call.columns {
        r.columns = Some(cols.iter().map(|(n, t)| OutputColumn { name: n.clone(), ty: t.clone(), table_oid: None, attnum: None, collation: Default::default() }).collect());
        rows.truncate(1);
        r.rows = vec![match rows.pop() {
            Some(Datum::Record(v)) => v.vals.clone(),
            _ => vec![Datum::Null; cols.len()],
        }];
    }
    Ok(r)
}

/// May the call be replaced by the body's expression (inline_function)?
/// With it, the expression
pub fn inline_body(f: &Function, args: &[(BExpr, DataType)]) -> Option<Expr> {
    if f.lang != Lang::Sql || f.procedure || f.retset || f.strict || f.secdef || !f.config.is_empty() || f.ret.oid == RECORDOID || f.ret.oid == VOIDOID {
        return None;
    }
    let mut stmts = statements(f).ok()?;
    let Some(Statement::Select(s)) = stmts.pop().filter(|_| stmts.is_empty()) else { return None };
    let [SelectItem::Expr { expr, .. }] = s.targets.as_slice() else { return None };
    if *s != (SelectStmt { targets: s.targets.clone(), ..Default::default() }) || crate::analyze::contains_agg(expr) || crate::analyze::contains_window(expr) || crate::analyze::contains_sublink(expr) {
        return None;
    }
    // a function that says it is less volatile than its body is not
    // inlined, nor are costly or volatile arguments used more than once
    let names = FnArgs { function: names::bare(&f.name).to_string(), names: f.inputs().map(|p| p.name.clone()).collect(), scope: None };
    let mut uses = vec![0usize; args.len()];
    let mut worst = 'i';
    crate::analyze::walk_expr(expr, &mut |e| match e {
        Expr::Param(n, _) => {
            if let Some(u) = uses.get_mut(n.wrapping_sub(1)) {
                *u += 1;
            }
        }
        Expr::ColumnRef(parts, _) => {
            if let Some(i) = names.find(parts) {
                uses[i] += 1;
            }
        }
        Expr::Func { name, .. } => {
            for p in pgcat::procs_named(name) {
                worst = match (worst, p.volatile) {
                    ('v', _) | (_, 'v') => 'v',
                    ('s', _) | (_, 's') => 's',
                    _ => 'i',
                };
            }
        }
        _ => {}
    });
    if (f.volatile == 'i' && worst != 'i') || (f.volatile == 's' && worst == 'v') {
        return None;
    }
    let cheap = |e: &BExpr| {
        let mut ok = true;
        e.transform(&mut |x| {
            ok &= !matches!(x, BExpr::UserFn { .. } | BExpr::SubLink { .. } | BExpr::Func { .. } | BExpr::Cat { .. } | BExpr::JsonConv { .. } | BExpr::SqlJson { .. });
            None
        });
        ok
    };
    if args.iter().zip(&uses).any(|((e, _), n)| *n > 1 && !cheap(e)) {
        return None;
    }
    Some(expr.clone())
}

// ----------------------------------------------------------------------
// How functions are shown (ruleutils.c)
// ----------------------------------------------------------------------

/// print_function_arguments(); with it, how many there are
fn arguments(cat: &Catalog, sess: &SessionInfo, f: &Function, table: bool, defaults: bool) -> (String, usize) {
    let mut out = Vec::new();
    for p in &f.params {
        if table != (p.mode == 't') {
            continue;
        }
        let mode = match p.mode {
            'i' if f.procedure => "IN ",
            'b' => "INOUT ",
            'o' => "OUT ",
            'v' => "VARIADIC ",
            _ => "",
        };
        let name = if p.name.is_empty() { String::new() } else { format!("{} ", quote_identifier(&p.name)) };
        let default = match &p.default {
            Some(d) if defaults => format!(" DEFAULT {}", default_text(cat, sess, d, p.ty.oid)),
            _ => String::new(),
        };
        out.push(format!("{mode}{name}{}{default}", p.ty.format()));
    }
    // the direct arguments of an ordered-set aggregate come first; a
    // variadic one is shown twice
    if let Some(a) = f.agg.as_ref().filter(|a| a.kind != 'n') {
        let direct = (a.direct as usize).min(out.len());
        let ordered = if direct == out.len() { out[direct.saturating_sub(1)..].to_vec() } else { out.split_off(direct) };
        let n = out.len() + ordered.len();
        return (format!("{}{}ORDER BY {}", out.join(", "), if out.is_empty() { "" } else { " " }, ordered.join(", ")), n);
    }
    (out.join(", "), out.len())
}

fn default_text(cat: &Catalog, sess: &SessionInfo, d: &Expr, ty: u32) -> String {
    crate::viewdef::argument_default(cat, sess, d, ty).unwrap_or_else(|| d.to_sql())
}

/// print_function_rettype()
fn result(cat: &Catalog, sess: &SessionInfo, f: &Function) -> String {
    if f.retset {
        let (args, n) = arguments(cat, sess, f, true, false);
        if n > 0 {
            return format!("TABLE({args})");
        }
    }
    format!("{}{}", if f.retset { "SETOF " } else { "" }, f.ret.format())
}

/// print_function_sqlbody()
pub fn sqlbody(cat: &Catalog, sess: &SessionInfo, f: &Function) -> Option<String> {
    let args: Vec<(String, DataType)> = f.inputs().map(|p| (p.name.clone(), data_type(p.ty.oid).unwrap_or(DataType::Unknown))).collect();
    match &f.body {
        Body::Text(_) => None,
        Body::Return(e, sql) => Some(format!("RETURN {}", crate::viewdef::body_expression(cat, sess, names::bare(&f.name), &args, e).unwrap_or_else(|| sql.clone()))),
        Body::Atomic(stmts) => {
            let mut s = String::from("BEGIN ATOMIC\n");
            for (stmt, sql) in stmts {
                let text = match stmt {
                    s @ (Statement::Select(_) | Statement::Insert(_) | Statement::Update(_) | Statement::Delete(_) | Statement::Merge(_)) => crate::viewdef::body_query(cat, sess, names::bare(&f.name), &args, s),
                    _ => None,
                };
                match text {
                    Some(t) => t.lines().for_each(|l| s.push_str(&format!("{l}\n"))),
                    None => s.push_str(&format!(" {sql}\n")),
                }
                s.pop();
                s.push_str(";\n");
            }
            s.push_str("END");
            Some(s)
        }
    }
}

/// pg_get_functiondef() and its relatives, by their C names
pub fn describe(cat: &Catalog, sess: &SessionInfo, what: &str, oid: u32, n: i64) -> PgResult<Option<String>> {
    let Some(f) = cat.functions.get(&oid) else {
        return match pgcat::proc_row(oid) {
            None => Ok(None),
            Some(p) if what == "pg_get_functiondef" && p.kind == 'a' => pg_err!(code::WRONG_OBJECT_TYPE, "\"{}\" is an aggregate function", p.name),
            Some(p) => builtin(p, what),
        };
    };
    if f.agg.is_some() && what == "pg_get_functiondef" {
        return pg_err!(code::WRONG_OBJECT_TYPE, "\"{}\" is an aggregate function", names::bare(&f.name));
    }
    Ok(Some(match what {
        "pg_get_function_arguments" => arguments(cat, sess, f, false, true).0,
        "pg_get_function_identity_arguments" => arguments(cat, sess, f, false, false).0,
        "pg_get_function_result" => {
            if f.procedure {
                return Ok(None);
            }
            result(cat, sess, f)
        }
        "pg_get_function_arg_default" => {
            let d = usize::try_from(n - 1).ok().and_then(|i| f.params.get(i));
            return Ok(d.and_then(|p| p.default.as_ref().map(|d| default_text(cat, sess, d, p.ty.oid))));
        }
        "pg_get_function_sqlbody" => return Ok(sqlbody(cat, sess, f)),
        _ => {
            let mut s = format!("CREATE OR REPLACE {} {}({})\n", f.kind().to_uppercase(), names::full(&f.name), arguments(cat, sess, f, false, true).0);
            if !f.procedure {
                s.push_str(&format!(" RETURNS {}\n", result(cat, sess, f)));
            }
            s.push_str(&format!(" LANGUAGE {}\n", f.lang.name()));
            let mut o = String::new();
            o.push_str(match f.volatile {
                'i' => " IMMUTABLE",
                's' => " STABLE",
                _ => "",
            });
            o.push_str(match f.parallel {
                's' => " PARALLEL SAFE",
                'r' => " PARALLEL RESTRICTED",
                _ => "",
            });
            o.push_str(if f.strict { " STRICT" } else { "" });
            o.push_str(if f.secdef { " SECURITY DEFINER" } else { "" });
            o.push_str(if f.leakproof { " LEAKPROOF" } else { "" });
            if f.cost != if f.lang == Lang::Internal { 1.0 } else { 100.0 } {
                o.push_str(&format!(" COST {}", f.cost));
            }
            if f.rows > 0.0 && f.rows != 1000.0 {
                o.push_str(&format!(" ROWS {}", f.rows));
            }
            if !o.is_empty() {
                s.push_str(&format!("{o}\n"));
            }
            for (name, v) in &f.config {
                s.push_str(&format!(" SET {} TO {}\n", quote_identifier(name), config_value(name, v)));
            }
            match (&f.body, sqlbody(cat, sess, f)) {
                (Body::Text(t), _) => {
                    let mut tag = f.kind().to_string();
                    while t.contains(&format!("${tag}")) {
                        tag.push('x');
                    }
                    s.push_str(&format!("AS ${tag}${t}${tag}$\n"));
                }
                (_, b) => s.push_str(&format!("{}\n", b.unwrap_or_default())),
            }
            s
        }
    }))
}

/// The value of SET in a definition: lists of names are quoted one by one
fn config_value(name: &str, v: &str) -> String {
    let list = ["search_path", "datestyle_list", "temp_tablespaces", "session_preload_libraries", "shared_preload_libraries", "local_preload_libraries", "unix_socket_directories"].contains(&name);
    let items: Vec<String> = if list { v.split(',').map(|x| x.trim().trim_matches('"').to_string()).collect() } else { vec![v.to_string()] };
    items.iter().map(|x| crate::sequence::quote_literal(x)).collect::<Vec<_>>().join(", ")
}

/// The same of a built-in function, as far as the catalog here knows it
fn builtin(p: &PgProc, what: &str) -> PgResult<Option<String>> {
    let types: Vec<String> = p.args.iter().map(|t| pgcat::format_type_be(*t)).collect();
    Ok(match what {
        "pg_get_function_identity_arguments" | "pg_get_function_arguments" if p.variadic == 0 && p.nargdefaults == 0 && pgcat::proc_argnames(p.oid).is_none() => Some(types.join(", ")),
        "pg_get_function_result" if !(p.retset && p.ret == RECORDOID) => Some(format!("{}{}", if p.retset { "SETOF " } else { "" }, pgcat::format_type_be(p.ret))),
        "pg_get_function_arg_default" | "pg_get_function_sqlbody" => None,
        _ => return pg_err!(code::FEATURE_NOT_SUPPORTED, "{what} of the built-in function {} is not implemented yet", p.name),
    })
}

/// format_procedure(), of any function
pub fn regprocedure_name(cat: &Catalog, oid: u32) -> Option<String> {
    match cat.functions.get(&oid) {
        Some(f) => {
            let types: Vec<String> = f.inputs().map(|p| p.ty.format()).collect();
            let name = if names::function_visible(&f.name, &f.input_types()) { quote_identifier(names::bare(&f.name)) } else { names::full(&f.name) };
            Some(format!("{name}({})", types.join(",")))
        }
        None => pgcat::proc_row(oid).map(|p| format!("{}({})", quote_identifier(p.name), p.args.iter().map(|t| pgcat::format_type_be(*t)).collect::<Vec<_>>().join(","))),
    }
}

/// regprocout(): the schema is given if the name alone is not enough
pub fn regproc_name(cat: &Catalog, oid: u32) -> Option<String> {
    let p = pgcat::proc_row(oid)?;
    let schema = cat.functions.get(&oid).map_or("pg_catalog", |f| names::schema_of(&f.name));
    let path = names::path();
    let found = pgcat::procs_named(p.name).into_iter().filter(|p| p.oid < pgcat::FIRST_NORMAL_OID || path.for_functions().any(|s| *s == pgcat::proc_schema(p.oid)));
    let alone = found.map(|p| p.oid).eq([oid]);
    Some(if alone { quote_identifier(p.name) } else { format!("{}.{}", quote_identifier(schema), quote_identifier(p.name)) })
}

/// regprocin() and regprocedurein()
pub fn regproc_in(cat: &Catalog, s: &str, with_args: bool) -> PgResult<u32> {
    let (name, args) = match s.split_once('(') {
        Some((n, a)) if with_args => (n, a.trim_end().strip_suffix(')').ok_or_else(|| PgError::new(code::INVALID_TEXT_REPRESENTATION, "expected a right parenthesis"))?),
        None if with_args => return pg_err!(code::INVALID_TEXT_REPRESENTATION, "expected a left parenthesis"),
        _ => (s, ""),
    };
    let name = names::from_text(name)?;
    let path = names::path();
    let schema = names::explicit(&name);
    // along the path, a function hides others with its arguments
    let place = |p: &PgProc| {
        let home = if p.oid < pgcat::FIRST_NORMAL_OID { "pg_catalog".into() } else { pgcat::proc_schema(p.oid) };
        match schema {
            Some(s) => (s == home || (s == names::TEMP && home == path.temp)).then_some(0),
            None if home == "pg_catalog" => Some(2 * path.system),
            None => path.schemas.iter().position(|s| *s == home && *s != path.temp).map(|i| 2 * i + 1),
        }
    };
    let mut found: Vec<(usize, &'static PgProc)> = pgcat::procs_named(names::bare(&name)).into_iter().filter_map(|p| Some((place(p)?, p))).collect();
    found.sort_by_key(|p| p.0);
    let mut seen: Vec<&[u32]> = vec![];
    found.retain(|(_, p)| !seen.contains(&p.args) && { seen.push(p.args); true });
    let found: Vec<&'static PgProc> = found.into_iter().map(|p| p.1).collect();
    let missing = || PgError::new(code::UNDEFINED_FUNCTION, format!("function \"{s}\" does not exist"));
    if !with_args {
        return match found.as_slice() {
            [] => Err(missing()),
            [p] => Ok(p.oid),
            _ => Err(PgError::new(code::AMBIGUOUS_FUNCTION, format!("more than one function named \"{s}\""))),
        };
    }
    let mut types = Vec::new();
    for a in crate::parser::split_type_list(args)? {
        types.push(resolve_type(Some(cat), &a, &mut vec![])?.oid);
    }
    let inputs = |p: &PgProc| cat.functions.get(&p.oid).map_or_else(|| p.args.to_vec(), |f| f.input_types());
    found.into_iter().find(|p| inputs(p) == types).map(|p| p.oid).ok_or_else(missing)
}
