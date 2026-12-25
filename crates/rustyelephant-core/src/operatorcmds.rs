//! Port of src/backend/commands/operatorcmds.c and
//! src/backend/catalog/pg_operator.c (PostgreSQL 19.0): CREATE, ALTER and
//! DROP OPERATOR.
//!
//! Portions Copyright (c) 1996-2026, PostgreSQL Global Development Group
//! Portions Copyright (c) 1994, Regents of the University of California
//!
//! An operator is a row of the catalog tree under its oid. What it does is
//! its function: the analysis puts a call of that in its place.

use crate::acl::{self, CLASS_OPERATOR, CLASS_PROC, EXECUTE, Kind, denied, not_owner};
use crate::analyze::SessionInfo;
use crate::ast::{AlterOperatorAction, DefArg, DefElem, OperatorRef, TypeName};
use crate::catalog::Catalog;
use crate::engine::{Database, ExecResult};
use crate::error::{PgError, PgResult, code};
use crate::names;
use crate::pg_err;
use crate::pgcat::{self, FIRST_NORMAL_OID, PgOperator, UserOper};
use crate::pgcat::namespace::{funcname_get_candidates, opername_get_oprid};
use crate::pgcat::parse_oper::op_signature_string;
use crate::pgtype::{pack, unpack};
use crate::storage::{CATALOG_TREE, Storage, Txn, WriteMode};
use crate::types::{DataType, Datum};
use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};

const BOOLOID: u32 = 16;
const INT2OID: u32 = 21;
const INT4OID: u32 = 23;
const OIDOID: u32 = 26;
const FLOAT8OID: u32 = 701;
const INTERNALOID: u32 = 2281;

// ----------------------------------------------------------------------
// How operators are stored
// ----------------------------------------------------------------------

fn catalog_key(oid: u32) -> String {
    format!("\u{4}{oid}")
}

fn definition(o: &UserOper) -> String {
    let r = o.row;
    let mut v = vec![o.key.clone()];
    v.extend([r.left, r.right, r.result, r.com, r.negate, r.code, o.rest, o.join].map(|n| n.to_string()));
    v.push([o.merges, o.hashes].map(|b| if b { 't' } else { 'f' }).iter().collect());
    v.extend(o.comment.clone());
    pack(&v)
}

/// The operator of a catalog row
pub fn load(oid: u32, text: &str) -> Option<UserOper> {
    let v = unpack(text)?;
    let n = |i: usize| v.get(i)?.parse::<u32>().ok();
    let flags = v.get(9)?.as_bytes();
    let o = Oper { oid, key: v[0].clone(), left: n(1)?, right: n(2)?, result: n(3)?, com: n(4)?, negate: n(5)?, code: n(6)?, rest: n(7)?, join: n(8)?, merges: flags.first() == Some(&b't'), hashes: flags.get(1) == Some(&b't'), comment: v.get(10).cloned() };
    Some(o.row())
}

/// The same, to be changed
struct Oper {
    oid: u32,
    key: String,
    left: u32,
    right: u32,
    result: u32,
    com: u32,
    negate: u32,
    code: u32,
    rest: u32,
    join: u32,
    merges: bool,
    hashes: bool,
    comment: Option<String>,
}

impl Oper {
    fn of(o: &UserOper) -> Oper {
        let r = o.row;
        Oper { oid: r.oid, key: o.key.clone(), left: r.left, right: r.right, result: r.result, com: r.com, negate: r.negate, code: r.code, rest: o.rest, join: o.join, merges: o.merges, hashes: o.hashes, comment: o.comment.clone() }
    }

    fn row(self) -> UserOper {
        // rows live as long as the server; the same one is not made twice
        type Mark = (u32, String, [u32; 6]);
        static ROWS: OnceLock<Mutex<HashMap<Mark, &'static PgOperator>>> = OnceLock::new();
        let mark = (self.oid, names::bare(&self.key).to_string(), [self.left, self.right, self.result, self.com, self.negate, self.code]);
        let mut rows = ROWS.get_or_init(Default::default).lock().unwrap_or_else(|e| e.into_inner());
        let row = *rows.entry(mark).or_insert_with_key(|m| {
            Box::leak(Box::new(PgOperator {
                oid: self.oid,
                name: Box::leak(m.1.clone().into_boxed_str()),
                kind: if self.left != 0 { 'b' } else { 'l' },
                left: self.left,
                right: self.right,
                result: self.result,
                com: self.com,
                negate: self.negate,
                code: self.code,
            }))
        });
        UserOper { row, key: self.key, rest: self.rest, join: self.join, merges: self.merges, hashes: self.hashes, comment: self.comment }
    }
}

fn store(storage: &Storage, txn: &Txn, o: &UserOper, new: bool) -> PgResult<()> {
    if !new {
        delete(storage, txn, o.row.oid)?;
    }
    crate::engine::catalog_insert(storage, txn, &catalog_key(o.row.oid), o.row.oid, &definition(o), "operator")
}

fn delete(storage: &Storage, txn: &Txn, oid: u32) -> PgResult<()> {
    storage.write(txn, CATALOG_TREE, vec![Datum::Text(catalog_key(oid))], WriteMode::Delete, None)?;
    Ok(())
}

// ----------------------------------------------------------------------
// The parts of a definition (commands/define.c)
// ----------------------------------------------------------------------

fn invalid(m: impl Into<String>) -> PgError {
    PgError::new("42P13", m)
}

fn requires(d: &DefElem, what: &str) -> PgError {
    let what = match what {
        "" => format!("{} requires a parameter", d.name),
        w => format!("argument of {} must be a {w}", d.name),
    };
    PgError::new(code::SYNTAX_ERROR, what)
}

/// defGetString()
pub fn def_string(d: &DefElem) -> PgResult<String> {
    Ok(match &d.arg {
        None => return Err(requires(d, "")),
        Some(DefArg::Number(s) | DefArg::String(s) | DefArg::Word(s)) => s.clone(),
        Some(DefArg::Operator(o)) => names::dotted(o),
        Some(DefArg::Type { names, ty, .. }) => names.as_ref().map_or_else(|| ty.name.clone(), |n| names::dotted(n)),
    })
}

/// defGetBoolean()
pub fn def_bool(d: &DefElem) -> PgResult<bool> {
    if d.arg.is_none() {
        return Ok(true);
    }
    match (&d.arg, def_string(d)?.to_lowercase().as_str()) {
        (Some(DefArg::Number(n)), _) if n == "0" => Ok(false),
        (Some(DefArg::Number(n)), _) if n == "1" => Ok(true),
        (Some(DefArg::Number(_)), _) => pg_err!(code::SYNTAX_ERROR, "{} requires a Boolean value", d.name),
        (_, "true" | "on") => Ok(true),
        (_, "false" | "off") => Ok(false),
        _ => pg_err!(code::SYNTAX_ERROR, "{} requires a Boolean value", d.name),
    }
}

/// defGetInt32()
pub fn def_int(d: &DefElem) -> PgResult<i32> {
    match &d.arg {
        None => Err(requires(d, "")),
        Some(DefArg::Number(n)) if n.parse::<i32>().is_ok() => Ok(n.parse().unwrap_or(0)),
        _ => pg_err!(code::SYNTAX_ERROR, "{} requires an integer value", d.name),
    }
}

/// defGetTypeName()
pub fn def_type(d: &DefElem) -> PgResult<(TypeName, bool)> {
    match &d.arg {
        None => Err(requires(d, "")),
        Some(DefArg::Type { ty, setof, .. }) => Ok((ty.clone(), *setof)),
        Some(DefArg::String(s)) => Ok((TypeName { name: s.clone(), typmod: None, scale: None, loc: crate::ast::Loc::NONE }, false)),
        _ => Err(requires(d, "type name")),
    }
}

/// defGetQualifiedName(): of a function, to be found along the search path
pub fn def_function(d: &DefElem) -> PgResult<String> {
    let k = def_name(d)?;
    Ok(if names::explicit(&k).is_some() { k } else { names::qualified(names::NOWHERE, &k) })
}

pub fn def_name(d: &DefElem) -> PgResult<String> {
    match &d.arg {
        None => Err(requires(d, "")),
        Some(DefArg::Type { names: Some(k), .. } | DefArg::Operator(k) | DefArg::String(k)) => Ok(k.clone()),
        Some(DefArg::Type { ty, .. }) => Ok(ty.name.clone()),
        Some(DefArg::Word(w)) if w == "none" => Ok(w.clone()),
        _ => pg_err!(code::SYNTAX_ERROR, "argument of {} must be a name", d.name),
    }
}

/// defGetQualifiedName(), of an operator
pub fn def_operator(d: &DefElem) -> PgResult<String> {
    def_name(d)
}

/// typenameTypeId(NULL, ...)
pub fn type_id(cat: &Catalog, t: &TypeName) -> PgResult<u32> {
    let mut t = t.clone();
    crate::resolve::type_name(cat, &names::path(), &mut t);
    crate::functions::type_oid(cat, &t).map_err(|mut e| {
        e.position = None;
        e
    })
}

fn check_type(cat: &Catalog, info: &SessionInfo, oid: u32) -> PgResult<()> {
    DataType::from_oid(oid).map_or(Ok(()), |t| acl::check_type(cat, info, &t))
}

/// LookupFuncName(): the function of exactly these argument types
pub fn lookup_function(name: &str, types: &[u32]) -> PgResult<Option<u32>> {
    let (list, _) = funcname_get_candidates(name, types.len(), &[], false, false)?;
    Ok(list.iter().find(|c| c.args == types).map(|c| c.oid).filter(|o| *o != 0))
}

pub fn no_function(name: &str, types: &[u32]) -> PgError {
    let types: Vec<String> = types.iter().map(|t| pgcat::format_type_be(*t)).collect();
    PgError::new(code::UNDEFINED_FUNCTION, format!("function {}({}) does not exist", names::dotted(name), types.join(", ")))
}

pub fn check_execute(cat: &Catalog, info: &SessionInfo, oid: u32, name: &str) -> PgResult<()> {
    if cat.sec.allows(Kind::Function, CLASS_PROC, oid, info.me.role, EXECUTE) { Ok(()) } else { Err(denied(Kind::Function, &names::dotted(name))) }
}

// ----------------------------------------------------------------------
// CREATE OPERATOR
// ----------------------------------------------------------------------

/// The operators as the command makes them: more than one can change
struct Change<'a> {
    storage: &'a Storage,
    txn: &'a Txn,
    cat: &'a Catalog,
    info: &'a SessionInfo,
    now: Vec<UserOper>,
}

impl Change<'_> {
    fn row(&self, oid: u32) -> Option<&'static PgOperator> {
        if oid < FIRST_NORMAL_OID { pgcat::oper_row(oid) } else { self.now.iter().find(|o| o.row.oid == oid).map(|o| o.row) }
    }

    fn opname(&self, oid: u32) -> Option<&'static str> {
        self.row(oid).map(|o| o.name)
    }

    fn put(&mut self, o: Oper, new: bool) -> PgResult<u32> {
        let o = o.row();
        let oid = o.row.oid;
        store(self.storage, self.txn, &o, new)?;
        self.now.retain(|x| x.row.oid != oid);
        self.now.push(o);
        pgcat::set_user_opers(Arc::new(self.now.clone()));
        if new && self.info.me.role != acl::BOOTSTRAP {
            crate::roles::own(self.storage, self.txn, self.cat, CLASS_OPERATOR, oid, self.info.me.role)?;
        }
        Ok(oid)
    }

    fn owns(&self, oid: u32) -> bool {
        // (the user has just made what is not in the catalog yet)
        (oid >= FIRST_NORMAL_OID && !self.cat.operators.iter().any(|o| o.row.oid == oid)) || self.cat.sec.owns(self.info.me.role, CLASS_OPERATOR, oid)
    }

    /// OperatorShellMake()
    fn shell(&mut self, key: String, left: u32, right: u32) -> PgResult<u32> {
        valid_name(names::bare(&key))?;
        let oid = self.storage.alloc_oid();
        self.put(Oper { oid, key, left, right, result: 0, com: 0, negate: 0, code: 0, rest: 0, join: 0, merges: false, hashes: false, comment: None }, true)
    }

    /// get_other_operator(): the commutator or negator, made as a shell if
    /// it is not there; 0 if it is the operator itself
    fn other(&mut self, name: &str, left: u32, right: u32, me: (&str, u32, u32)) -> PgResult<u32> {
        let oid = opername_get_oprid(name, left, right);
        if oid != 0 {
            return Ok(oid);
        }
        let key = names::to_create(self.cat, &names::path(), name)?;
        if (key.as_str(), left, right) == me {
            return Ok(0);
        }
        acl::check_create(self.cat, self.info, &key)?;
        self.shell(key, left, right)
    }

    /// OperatorUpd() / UpdateOperatorLinks(): the other operators point back
    fn links(&mut self, base: u32, com: u32, negate: u32, result: u32, gone: bool) -> PgResult<()> {
        for (other, what) in [(com, "commutator"), (negate, "negator")] {
            let Some(t) = self.row(other).filter(|_| other != 0) else { continue };
            let negator = what == "negator";
            let mut back = if negator { t.negate } else { t.com };
            let mut update = false;
            if gone && back != 0 {
                back = 0;
                update = true;
            } else if !gone && back != base {
                if back != 0 {
                    let third = self.opname(back).map_or_else(|| back.to_string(), str::to_string);
                    return Err(invalid(format!("{what} operator {} is already the {what} of operator {third}", t.name)));
                }
                back = base;
                update = true;
            }
            if back == base && result != 0 && t.result != 0 && result != t.result {
                return Err(invalid(format!("{what} operator {} does not return the same data type as operator {}", t.name, self.opname(base).unwrap_or_default())));
            }
            if update {
                let Some(o) = self.now.iter().find(|o| o.row.oid == other) else { continue };
                let mut o = Oper::of(o);
                *(if negator { &mut o.negate } else { &mut o.com }) = back;
                self.put(o, false)?;
            }
        }
        Ok(())
    }
}

/// validOperatorName()
fn valid_name(name: &str) -> PgResult<()> {
    let end = name.ends_with(['+', '-']);
    let ok = !name.is_empty()
        && name.len() < 64
        && name.chars().all(|c| "~!@#^&|`?+-*/%<>=".contains(c))
        && !name.contains("/*")
        && !name.contains("--")
        && !(name.len() > 1 && end && !name[..name.len() - 1].contains(|c| "~!@#^&|`?%".contains(c)))
        && name != "!=";
    if ok { Ok(()) } else { pg_err!(code::INVALID_NAME, "\"{name}\" is not a valid operator name") }
}

/// OperatorValidateParams()
#[allow(clippy::too_many_arguments)]
fn validate(left: u32, right: u32, result: u32, com: bool, negate: bool, rest: bool, join: bool, merges: bool, hashes: bool) -> PgResult<()> {
    let first = |list: &[(bool, &str)]| list.iter().find(|x| x.0).map_or(Ok(()), |x| Err(invalid(format!("only {}", x.1))));
    if left == 0 || right == 0 {
        first(&[(com, "binary operators can have commutators"), (join, "binary operators can have join selectivity"), (merges, "binary operators can merge join"), (hashes, "binary operators can hash")])?;
    }
    if result != BOOLOID {
        first(&[
            (negate, "boolean operators can have negators"),
            (rest, "boolean operators can have restriction selectivity"),
            (join, "boolean operators can have join selectivity"),
            (merges, "boolean operators can merge join"),
            (hashes, "boolean operators can hash"),
        ])?;
    }
    Ok(())
}

/// ValidateRestrictionEstimator() and ValidateJoinEstimator()
fn estimator(cat: &Catalog, info: &SessionInfo, name: &str, join: bool) -> PgResult<u32> {
    let shown = names::dotted(name);
    let what = if join { "join" } else { "restriction" };
    let oid = if join {
        let types = [INTERNALOID, OIDOID, INTERNALOID, INT2OID, INTERNALOID];
        match (lookup_function(name, &types)?, lookup_function(name, &types[..4])?) {
            (Some(_), Some(_)) => return pg_err!(code::AMBIGUOUS_FUNCTION, "join estimator function {shown} has multiple matches"),
            (Some(o), _) | (_, Some(o)) => o,
            _ => return Err(no_function(name, &types)),
        }
    } else {
        let types = [INTERNALOID, OIDOID, INTERNALOID, INT4OID];
        lookup_function(name, &types)?.ok_or_else(|| no_function(name, &types))?
    };
    if pgcat::proc_row(oid).is_none_or(|p| p.ret != FLOAT8OID) {
        return pg_err!("42P17", "{what} estimator function {shown} must return type float8");
    }
    if oid >= FIRST_NORMAL_OID {
        if !cat.sec.is_superuser(info.me.role) {
            return pg_err!(code::INSUFFICIENT_PRIVILEGE, "must be superuser to specify a non-built-in {what} estimator function");
        }
    } else {
        check_execute(cat, info, oid, name)?;
    }
    Ok(oid)
}

/// DefineOperator() and OperatorCreate()
pub fn create(storage: &Storage, txn: &Txn, cat: &Catalog, info: &SessionInfo, name: &str, defs: &[DefElem]) -> PgResult<ExecResult> {
    let key = names::to_create(cat, &names::path(), name)?;
    acl::check_create(cat, info, &key)?;
    let opname = names::bare(&key).to_string();
    let mut r = ExecResult::command("CREATE OPERATOR");
    let (mut merges, mut hashes) = (false, false);
    let (mut func, mut left, mut right, mut com, mut negate, mut rest, mut join) = (None, None, None, None, None, None, None);
    for d in defs {
        match d.name.as_str() {
            n @ ("leftarg" | "rightarg") => {
                let (t, setof) = def_type(d)?;
                if setof {
                    return Err(invalid("SETOF type not allowed for operator argument"));
                }
                *(if n == "leftarg" { &mut left } else { &mut right }) = Some(t);
            }
            "function" | "procedure" => func = Some(def_function(d)?),
            "commutator" => com = Some(def_operator(d)?),
            "negator" => negate = Some(def_operator(d)?),
            "restrict" => rest = Some(def_function(d)?),
            "join" => join = Some(def_function(d)?),
            "hashes" => hashes = def_bool(d)?,
            "merges" => merges = def_bool(d)?,
            // these obsolete options are taken as meaning canMerge
            "sort1" | "sort2" | "ltcmp" | "gtcmp" => merges = true,
            n => r.notices.push(("WARNING", format!("operator attribute \"{n}\" not recognized"))),
        }
    }
    // (what fails from here on has said this already)
    let warned = r.notices.clone();
    let done = || -> PgResult<()> {
        // make sure we have our required definitions
        let Some(func) = func else { return Err(invalid("operator function must be specified")) };
        let left = left.map(|t| type_id(cat, &t)).transpose()?.unwrap_or(0);
        let right = right.map(|t| type_id(cat, &t)).transpose()?.unwrap_or(0);
        if left == 0 && right == 0 {
            return Err(invalid("operator argument types must be specified"));
        }
        if right == 0 {
            return Err(invalid("operator right argument type must be specified").with_detail("Postfix operators are not supported."));
        }
        for t in [left, right].into_iter().filter(|t| *t != 0) {
            check_type(cat, info, t)?;
        }
        let types: Vec<u32> = [left, right].into_iter().filter(|t| *t != 0).collect();
        let code = lookup_function(&func, &types)?.ok_or_else(|| no_function(&func, &types))?;
        check_execute(cat, info, code, &func)?;
        let result = pgcat::proc_row(code).map_or(0, |p| p.ret);
        check_type(cat, info, result)?;
        let rest = rest.map(|n| estimator(cat, info, &n, false)).transpose()?.unwrap_or(0);
        let join = join.map(|n| estimator(cat, info, &n, true)).transpose()?.unwrap_or(0);

        // OperatorCreate()
        valid_name(&opname)?;
        let mut c = Change { storage, txn, cat, info, now: cat.operators.to_vec() };
        let old = c.now.iter().find(|o| o.key == key && o.row.left == left && o.row.right == right).cloned();
        if let Some(o) = &old {
            if o.row.code != 0 {
                return pg_err!("42723", "operator {opname} already exists");
            }
            if cat.sec.owner(CLASS_OPERATOR, o.row.oid) != info.me.role {
                return Err(not_owner(Kind::Operator, &opname));
            }
        }
        let oid = old.as_ref().map_or(0, |o| o.row.oid);
        let (old_com, old_negate) = old.as_ref().map_or((0, 0), |o| (o.row.com, o.row.negate));
        let me = (key.as_str(), left, right);
        let (mut own, mut com_id, mut negate_id) = (false, 0, 0);
        if let Some(n) = &com {
            // commutator has reversed arg types
            com_id = c.other(n, right, left, me)?;
            if com_id != 0 && !c.owns(com_id) {
                return Err(not_owner(Kind::Operator, &names::dotted(n)));
            }
            // self-linkage: it is fixed below
            own = com_id == 0;
        }
        if let Some(n) = &negate {
            negate_id = c.other(n, left, right, me)?;
            if negate_id != 0 && !c.owns(negate_id) {
                return Err(not_owner(Kind::Operator, &names::dotted(n)));
            }
            if negate_id == 0 || negate_id == oid {
                return Err(invalid("operator cannot be its own negator"));
            }
        }
        // links that the shell has already
        for (old, new, what) in [(old_com, &mut com_id, "commutator"), (old_negate, &mut negate_id, "negator")] {
            if old != 0 && *new == 0 {
                *new = old;
            } else if old != 0 && old != *new {
                let other = c.opname(old).map_or_else(|| old.to_string(), str::to_string);
                return Err(invalid(format!("{what} operator {other} is already the {what} of operator {opname}")));
            }
        }
        validate(left, right, result, com_id != 0, negate_id != 0, rest != 0, join != 0, merges, hashes)?;
        let new = oid == 0;
        let oid = if new { storage.alloc_oid() } else { oid };
        // (OperatorCreate() writes the row first, but that is not seen if
        // the links are refused)
        let comment = old.and_then(|o| o.comment);
        c.put(Oper { oid, key: key.clone(), left, right, result, com: com_id, negate: negate_id, code, rest, join, merges, hashes, comment }, new)?;
        if own {
            com_id = oid;
        }
        c.links(oid, com_id, negate_id, result, false)
    };
    let done = done();
    pgcat::set_user_opers(cat.operators.clone());
    done.map_err(|mut e| {
        e.extra().notices.extend(warned);
        e
    })?;
    Ok(r)
}

// ----------------------------------------------------------------------
// Finding the operator that a command names
// ----------------------------------------------------------------------

/// LookupOperWithArgs()
pub fn lookup(cat: &Catalog, o: &OperatorRef) -> PgResult<u32> {
    if let Some(s) = names::explicit(&o.name)
        && !names::schema_exists(s)
    {
        return Err(names::no_schema(s));
    }
    let left = o.left.as_ref().map(|t| type_id(cat, t)).transpose()?.unwrap_or(0);
    let right = o.right.as_ref().map(|t| type_id(cat, t)).transpose()?.unwrap_or(0);
    match opername_get_oprid(&o.name, left, right) {
        0 if right == 0 => pg_err!(code::SYNTAX_ERROR, "postfix operators are not supported"),
        0 => pg_err!(code::UNDEFINED_FUNCTION, "operator does not exist: {}", op_signature_string(&names::dotted(&o.name), left, right)),
        oid => Ok(oid),
    }
}

fn users(cat: &Catalog, oid: u32) -> PgResult<&UserOper> {
    match cat.operators.iter().find(|o| o.row.oid == oid) {
        Some(o) => Ok(o),
        None => pg_err!(code::FEATURE_NOT_SUPPORTED, "changing a built-in operator is not implemented yet"),
    }
}

/// format_operator()
pub fn format(oid: u32) -> Option<String> {
    let o = pgcat::oper_row(oid)?;
    let ty = |t: u32| if t == 0 { "NONE".to_string() } else { pgcat::format_type_be(t) };
    let schema = if opername_get_oprid(o.name, o.left, o.right) == oid { String::new() } else { format!("{}.", pgcat::quote_identifier(&pgcat::oper_schema(oid))) };
    Some(format!("{schema}{}({},{})", o.name, ty(o.left), ty(o.right)))
}

/// regoperin() and regoperatorin()
pub fn reg_in(cat: &Catalog, s: &str, with_args: bool) -> PgResult<u32> {
    let missing = || PgError::new(code::UNDEFINED_FUNCTION, format!("operator does not exist: {s}"));
    let (name, args) = match s.split_once('(') {
        _ if !with_args => (s, ""),
        Some((n, a)) => (n, a.trim_end().strip_suffix(')').ok_or_else(|| PgError::new(code::INVALID_TEXT_REPRESENTATION, "expected a right parenthesis"))?),
        None => return pg_err!(code::INVALID_TEXT_REPRESENTATION, "expected a left parenthesis"),
    };
    let name = names::from_text(name)?;
    if !with_args {
        let (list, _) = pgcat::namespace::opername_get_candidates(&name, '\0')?;
        return match list.as_slice() {
            [] => Err(missing()),
            [o] => Ok(o.oid),
            _ => pg_err!(code::AMBIGUOUS_FUNCTION, "more than one operator named {s}"),
        };
    }
    let mut types = Vec::new();
    for t in crate::parser::split_type_list(args)? {
        types.push(if t.name.eq_ignore_ascii_case("none") { 0 } else { type_id(cat, &t)? });
    }
    match types.as_slice() {
        [_] => Err(PgError::new(code::UNDEFINED_PARAMETER, "missing argument").with_hint("Use NONE to denote the missing argument of a unary operator.")),
        [l, r] => match opername_get_oprid(&name, *l, *r) {
            0 => Err(missing()),
            o => Ok(o),
        },
        _ => Err(PgError::new("54023", "too many arguments").with_hint("Provide two argument types for operator.")),
    }
}

/// regoperout()
pub fn reg_name(oid: u32) -> Option<String> {
    let o = pgcat::oper_row(oid)?;
    let alone = pgcat::namespace::opername_get_candidates(o.name, '\0').is_ok_and(|(l, _)| matches!(l.as_slice(), [c] if c.oid == oid));
    Some(if alone { o.name.to_string() } else { format!("{}.{}", pgcat::quote_identifier(&pgcat::oper_schema(oid)), o.name) })
}

/// OperatorIsVisible()
pub fn visible(oid: u32) -> Option<bool> {
    let o = pgcat::oper_row(oid)?;
    Some(opername_get_oprid(o.name, o.left, o.right) == oid)
}

// ----------------------------------------------------------------------
// ALTER, DROP and COMMENT ON OPERATOR
// ----------------------------------------------------------------------

/// AlterOperator(), AlterObjectOwner_internal() and
/// AlterObjectNamespace_internal()
pub fn alter(storage: &Storage, txn: &Txn, cat: &Catalog, info: &SessionInfo, op: &OperatorRef, action: &AlterOperatorAction) -> PgResult<ExecResult> {
    let oid = lookup(cat, op)?;
    let me = info.me.role;
    let Some(row) = pgcat::oper_row(oid) else { return pg_err!(code::INTERNAL_ERROR, "cache lookup failed for operator {oid}") };
    let owned = || if cat.sec.owns(me, CLASS_OPERATOR, oid) { Ok(()) } else { Err(not_owner(Kind::Operator, row.name)) };
    let r = ExecResult::command("ALTER OPERATOR");
    let mut c = Change { storage, txn, cat, info, now: cat.operators.to_vec() };
    let defs = match action {
        AlterOperatorAction::Owner(to) => {
            owned()?;
            let to = crate::roles::role_oid(cat, info, to)?;
            let o = users(cat, oid)?;
            if to != cat.sec.owner(CLASS_OPERATOR, oid) && !cat.sec.is_superuser(me) {
                cat.sec.check_can_set_role(me, to)?;
                acl::check_create(cat, &SessionInfo { me: acl::Me { role: to, ..info.me }, ..info.clone() }, &o.key)?;
            }
            crate::roles::own(storage, txn, cat, CLASS_OPERATOR, oid, to)?;
            return Ok(r);
        }
        AlterOperatorAction::Schema(s) => {
            owned()?;
            let o = users(cat, oid)?;
            if !cat.schemas.contains_key(s) {
                return Err(names::no_schema(s));
            }
            let key = names::key(s, row.name);
            crate::schema::check_move(names::schema_of(&o.key), s)?;
            acl::check_create(cat, info, &key)?;
            if key != o.key {
                if cat.operators.iter().any(|x| x.key == key && x.row.left == row.left && x.row.right == row.right) {
                    return pg_err!(code::UNIQUE_VIOLATION, "duplicate key value violates unique constraint \"pg_operator_oprname_l_r_n_index\"");
                }
                store(storage, txn, &Oper { key, ..Oper::of(o) }.row(), false)?;
                let moved = Some((row.name.to_string(), names::schema_of(&o.key).to_string(), s.clone()));
                let mut moves = crate::schema::Renames::default();
                moves.operator = moved;
                moves.apply(storage, txn, cat)?;
            }
            return Ok(r);
        }
        AlterOperatorAction::Set(d) => d,
    };
    let (mut rest, mut join, mut com, mut negate, mut merges, mut hashes) = (None, None, None, None, None, None);
    for d in defs {
        // NONE, or no value: it is taken away
        let function = || if d.arg.is_none() || matches!(&d.arg, Some(DefArg::Word(w)) if w == "none") { Ok(None) } else { def_function(d).map(Some) };
        match d.name.as_str() {
            "restrict" => rest = Some(function()?),
            "join" => join = Some(function()?),
            "commutator" => com = Some(def_operator(d)?),
            "negator" => negate = Some(def_operator(d)?),
            "merges" => merges = Some(def_bool(d)?),
            "hashes" => hashes = Some(def_bool(d)?),
            n @ ("leftarg" | "rightarg" | "function" | "procedure") => return pg_err!(code::SYNTAX_ERROR, "operator attribute \"{n}\" cannot be changed"),
            n => return pg_err!(code::SYNTAX_ERROR, "operator attribute \"{n}\" not recognized"),
        }
    }
    owned()?;
    let rest = rest.map(|n| n.map_or(Ok(0), |n| estimator(cat, info, &n, false))).transpose()?;
    let join = join.map(|n| n.map_or(Ok(0), |n| estimator(cat, info, &n, true))).transpose()?;
    // ValidateOperatorReference()
    let reference = |name: &str, l: u32, r: u32| {
        let signature = || op_signature_string(&names::dotted(name), l, r);
        match opername_get_oprid(name, l, r) {
            0 => pg_err!(code::UNDEFINED_FUNCTION, "operator does not exist: {}", signature()),
            o if pgcat::oper_row(o).is_none_or(|o| o.code == 0) => pg_err!(code::UNDEFINED_FUNCTION, "operator is only a shell: {}", signature()),
            o if !cat.sec.owns(me, CLASS_OPERATOR, o) => Err(not_owner(Kind::Operator, &names::dotted(name))),
            o => Ok(o),
        }
    };
    let com = com.map(|n| reference(&n, row.right, row.left)).transpose()?.unwrap_or(0);
    let negate = negate.map(|n| reference(&n, row.left, row.right)).transpose()?.unwrap_or(0);
    if negate == oid {
        return Err(invalid("operator cannot be its own negator"));
    }
    let o = users(cat, oid)?;
    let set = [
        (com != 0 && row.com != 0 && com != row.com, "commutator"),
        (negate != 0 && row.negate != 0 && negate != row.negate, "negator"),
        (merges == Some(false) && o.merges, "merges"),
        (hashes == Some(false) && o.hashes, "hashes"),
    ];
    if let Some((_, what)) = set.iter().find(|x| x.0) {
        return Err(invalid(format!("operator attribute \"{what}\" cannot be changed if it has already been set")));
    }
    validate(row.left, row.right, row.result, com != 0, negate != 0, rest.is_some_and(|r| r != 0), join.is_some_and(|j| j != 0), merges == Some(true), hashes == Some(true))?;
    let mut new = Oper::of(o);
    new.rest = rest.unwrap_or(new.rest);
    new.join = join.unwrap_or(new.join);
    new.merges = merges.unwrap_or(new.merges);
    new.hashes = hashes.unwrap_or(new.hashes);
    new.com = if com != 0 { com } else { new.com };
    new.negate = if negate != 0 { negate } else { new.negate };
    c.put(new, false)?;
    let done = c.links(oid, com, negate, row.result, false);
    pgcat::set_user_opers(cat.operators.clone());
    done.map(|_| r)
}

/// RemoveObjects() for DROP OPERATOR
pub fn drop(db: &Database, txn: &Txn, cat: &Catalog, info: &SessionInfo, list: &[OperatorRef], if_exists: bool, cascade: bool, ri: &mut crate::ri::RiState) -> PgResult<ExecResult> {
    let mut r = ExecResult::command("DROP OPERATOR");
    let mut roots = Vec::new();
    for o in list {
        let oid = match lookup(cat, o) {
            Ok(oid) => oid,
            Err(e) if if_exists => {
                // does_not_exist_skipping()
                let schema = std::iter::once(&o.name).chain(o.left.iter().chain(&o.right).map(|t| &t.name)).find_map(|n| names::explicit(n).filter(|s| !names::schema_exists(s)));
                let ty = o.left.iter().chain(&o.right).find(|t| type_id(cat, t).is_err());
                r.notices.push(("NOTICE", match (schema, ty) {
                    (Some(s), _) => format!("schema \"{s}\" does not exist, skipping"),
                    (_, Some(t)) => format!("type \"{}\" does not exist, skipping", names::dotted(&t.name)),
                    _ if matches!(e.sqlstate, code::UNDEFINED_FUNCTION | code::SYNTAX_ERROR) => format!("operator {} does not exist, skipping", names::dotted(&o.name)),
                    _ => return Err(e),
                }));
                continue;
            }
            Err(e) => return Err(e),
        };
        let row = pgcat::oper_row(oid);
        let Some(u) = cat.operators.iter().find(|o| o.row.oid == oid) else {
            return pg_err!(code::DEPENDENT_OBJECTS_STILL_EXIST, "cannot drop operator {} because it is required by the database system", format(oid).unwrap_or_default());
        };
        let of_schema = cat.schemas.get(names::schema_of(&u.key)).is_some_and(|s| cat.sec.owns(info.me.role, acl::CLASS_SCHEMA, s.oid));
        if !cat.sec.owns(info.me.role, CLASS_OPERATOR, oid) && !of_schema {
            return Err(not_owner(Kind::Operator, row.map_or("", |r| r.name)));
        }
        roots.push(crate::schema::Object::Operator(oid));
    }
    roots.dedup();
    crate::schema::drop_objects(db, txn, cat, info, &roots, cascade, ri, &mut r.notices)?;
    Ok(r)
}

/// RemoveOperatorById()
pub fn remove(storage: &Storage, txn: &Txn, cat: &Catalog, info: &SessionInfo, oid: u32) -> PgResult<()> {
    let mut c = Change { storage, txn, cat, info, now: cat.operators.to_vec() };
    let Some(row) = c.row(oid) else { return Ok(()) };
    if row.com != 0 || row.negate != 0 {
        c.links(oid, row.com, row.negate, row.result, true)?;
    }
    delete(storage, txn, oid)
}

/// ALTER SCHEMA ... RENAME
pub fn schema_renamed(storage: &Storage, txn: &Txn, cat: &Catalog, from: &str, to: &str) -> PgResult<()> {
    for o in cat.operators.iter().filter(|o| names::schema_of(&o.key) == from) {
        store(storage, txn, &Oper { key: names::key(to, o.row.name), ..Oper::of(o) }.row(), false)?;
    }
    Ok(())
}

pub fn comment(storage: &Storage, txn: &Txn, cat: &Catalog, info: &SessionInfo, op: &OperatorRef, text: Option<String>) -> PgResult<ExecResult> {
    let oid = lookup(cat, op)?;
    if !cat.sec.owns(info.me.role, CLASS_OPERATOR, oid) {
        return Err(not_owner(Kind::Operator, &names::dotted(&op.name)));
    }
    let o = users(cat, oid)?;
    store(storage, txn, &UserOper { comment: text, ..o.clone() }, false)?;
    Ok(ExecResult::command("COMMENT"))
}
