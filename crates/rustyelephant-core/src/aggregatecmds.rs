//! Port of src/backend/commands/aggregatecmds.c and
//! src/backend/catalog/pg_aggregate.c (PostgreSQL 19.0): CREATE AGGREGATE.
//!
//! Portions Copyright (c) 1996-2026, PostgreSQL Global Development Group
//! Portions Copyright (c) 1994, Regents of the University of California
//!
//! An aggregate is a function (functions.rs) with this information more.
//! ALTER, DROP and COMMENT ON AGGREGATE are those of functions.

use crate::analyze::SessionInfo;
use crate::ast::{CreateAggregateStmt, DefArg, DefElem};
use crate::catalog::Catalog;
use crate::engine::ExecResult;
use crate::error::{PgError, PgResult, code};
use crate::functions::{Body, FnType, Function, Lang, Param};
use crate::names;
use crate::operatorcmds::{check_execute, def_bool, def_function, def_int, def_operator, def_string, def_type, type_id};
use crate::pg_err;
use crate::pgcat::parse_coerce::{enforce_generic_type_consistency, is_binary_coercible, is_polymorphic_type};
use crate::pgcat::parse_func::{FuncDetail, func_get_detail};
use crate::pgcat::{self, PgAggregate};
use crate::pgtype::{pack, unpack};
use crate::storage::{Storage, Txn};
use crate::types::DataType;
use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

const ANYOID: u32 = pgcat::ANYOID;
const INTERNALOID: u32 = pgcat::INTERNALOID;
const BYTEAOID: u32 = 17;

/// The pg_aggregate row of a user's aggregate
#[derive(Debug, Clone, PartialEq)]
pub struct Agg {
    /// 'n', 'o' (ordered set) or 'h' (hypothetical set)
    pub kind: char,
    pub direct: u32,
    pub transfn: u32,
    pub finalfn: u32,
    pub combinefn: u32,
    pub serialfn: u32,
    pub deserialfn: u32,
    pub mtransfn: u32,
    pub minvtransfn: u32,
    pub mfinalfn: u32,
    pub finalextra: bool,
    pub mfinalextra: bool,
    pub finalmodify: char,
    pub mfinalmodify: char,
    pub sortop: u32,
    pub transtype: u32,
    pub transspace: i32,
    pub mtranstype: u32,
    pub mtransspace: i32,
    pub init: Option<String>,
    pub minit: Option<String>,
}

impl Agg {
    pub fn functions(&self) -> [u32; 8] {
        [self.transfn, self.finalfn, self.combinefn, self.serialfn, self.deserialfn, self.mtransfn, self.minvtransfn, self.mfinalfn]
    }

    pub fn save(&self) -> String {
        let mut v: Vec<String> = vec![[self.kind, self.finalmodify, self.mfinalmodify, if self.finalextra { 't' } else { 'f' }, if self.mfinalextra { 't' } else { 'f' }].iter().collect()];
        v.extend(self.functions().iter().chain(&[self.direct, self.sortop, self.transtype, self.mtranstype]).map(u32::to_string));
        v.extend([self.transspace, self.mtransspace].map(|n| n.to_string()));
        v.extend([&self.init, &self.minit].map(|s| s.as_ref().map_or_else(String::new, |s| format!("={s}"))));
        pack(&v)
    }

    pub fn load(text: &str) -> Option<Agg> {
        let v = unpack(text)?;
        let c: Vec<char> = v.first()?.chars().collect();
        let n = |i: usize| v.get(i)?.parse::<u32>().ok();
        let s = |i: usize| v.get(i).and_then(|s| s.strip_prefix('=')).map(String::from);
        Some(Agg {
            kind: *c.first()?,
            finalmodify: *c.get(1)?,
            mfinalmodify: *c.get(2)?,
            finalextra: c.get(3) == Some(&'t'),
            mfinalextra: c.get(4) == Some(&'t'),
            transfn: n(1)?,
            finalfn: n(2)?,
            combinefn: n(3)?,
            serialfn: n(4)?,
            deserialfn: n(5)?,
            mtransfn: n(6)?,
            minvtransfn: n(7)?,
            mfinalfn: n(8)?,
            direct: n(9)?,
            sortop: n(10)?,
            transtype: n(11)?,
            mtranstype: n(12)?,
            transspace: v.get(13)?.parse().ok()?,
            mtransspace: v.get(14)?.parse().ok()?,
            init: s(15),
            minit: s(16),
        })
    }

    /// The part of it that the analysis knows of built-in ones too; the
    /// rows live as long as the server
    pub fn row(&self, oid: u32) -> &'static PgAggregate {
        static ROWS: OnceLock<Mutex<HashMap<(u32, String), &'static PgAggregate>>> = OnceLock::new();
        let mut rows = ROWS.get_or_init(Default::default).lock().unwrap_or_else(|e| e.into_inner());
        rows.entry((oid, self.save())).or_insert_with(|| {
            Box::leak(Box::new(PgAggregate {
                func: oid,
                kind: self.kind,
                transfn: self.transfn,
                finalfn: self.finalfn,
                sortop: self.sortop,
                transtype: self.transtype,
                initval: self.init.clone().map(|s| &*Box::leak(s.into_boxed_str())),
            }))
        })
    }
}

fn invalid(m: impl Into<String>) -> PgError {
    PgError::new("42P13", m)
}

/// extractModify()
fn modify(d: &DefElem) -> PgResult<char> {
    Ok(match def_string(d)?.as_str() {
        "read_only" => 'r',
        "shareable" => 's',
        "read_write" => 'w',
        _ => return pg_err!(code::SYNTAX_ERROR, "parameter \"{}\" must be READ_ONLY, SHAREABLE, or READ_WRITE", d.name),
    })
}

struct Support<'a> {
    cat: &'a Catalog,
    info: &'a SessionInfo,
    variadic: u32,
}

impl Support<'_> {
    /// lookup_agg_function(): the function and its result type
    fn find(&self, name: &str, types: &[u32], variadic: bool) -> PgResult<(u32, u32)> {
        let signature = |t: &[u32]| format!("{}({})", names::dotted(name), t.iter().map(|t| pgcat::format_type_be(*t)).collect::<Vec<_>>().join(", "));
        let m = match func_get_detail(name, types, false, false, false)? {
            FuncDetail::Found(m) if m.proc.kind == 'f' => m,
            _ => return pg_err!(code::UNDEFINED_FUNCTION, "function {} does not exist", signature(types)),
        };
        if m.proc.retset {
            return pg_err!(code::DATATYPE_MISMATCH, "function {} returns a set", signature(types));
        }
        if variadic && self.variadic == ANYOID && m.proc.variadic != ANYOID {
            return pg_err!(code::DATATYPE_MISMATCH, "function {} must accept VARIADIC ANY to be used in this aggregate", signature(types));
        }
        let mut declared = m.true_typeids.clone();
        let ret = enforce_generic_type_consistency(types, &mut declared, m.proc.ret, true)?;
        // nodeAgg.c isn't prepared to deal with run-time coercion
        if types.iter().zip(&declared).any(|(a, d)| !is_binary_coercible(*a, *d)) {
            return pg_err!(code::DATATYPE_MISMATCH, "function {} requires run-time type coercion", signature(&declared));
        }
        check_execute(self.cat, self.info, m.proc.oid, m.proc.name)?;
        Ok((m.proc.oid, ret))
    }
}

fn strict(oid: u32) -> bool {
    pgcat::proc_row(oid).is_some_and(|p| p.strict)
}

/// DefineAggregate()
pub fn create(storage: &Storage, txn: &Txn, cat: &Catalog, info: &SessionInfo, c: &CreateAggregateStmt) -> PgResult<ExecResult> {
    let mut notices = Vec::new();
    let r = define(storage, txn, cat, info, c, &mut notices);
    r.map(|mut r: ExecResult| {
        r.notices = notices.clone();
        r
    })
    .map_err(|mut e| {
        e.extra().notices.extend(notices);
        e
    })
}

fn define(storage: &Storage, txn: &Txn, cat: &Catalog, info: &SessionInfo, c: &CreateAggregateStmt, notices: &mut Vec<(&'static str, String)>) -> PgResult<ExecResult> {
    let key = names::to_create(cat, &names::path(), &c.name)?;
    crate::acl::check_create(cat, info, &key)?;
    let shown = names::bare(&key).to_string();
    let mut kind = if c.direct >= 0 { 'o' } else { 'n' };
    let direct = c.direct.max(0) as usize;
    let mut f: HashMap<&str, String> = HashMap::new();
    let (mut finalextra, mut mfinalextra, mut finalmodify, mut mfinalmodify) = (false, false, None, None);
    let (mut sortop, mut base, mut stype, mut mstype) = (None, None, None, None);
    let (mut space, mut mspace, mut init, mut minit, mut parallel) = (0, 0, None, None, None);
    for d in &c.defs {
        let name = match d.name.as_str() {
            "sfunc1" => "sfunc",
            "stype1" => "stype",
            "initcond1" => "initcond",
            n => n,
        };
        match name {
            "sfunc" | "finalfunc" | "combinefunc" | "serialfunc" | "deserialfunc" | "msfunc" | "minvfunc" | "mfinalfunc" | "support" => {
                f.insert(name, def_function(d)?);
            }
            "finalfunc_extra" => finalextra = def_bool(d)?,
            "mfinalfunc_extra" => mfinalextra = def_bool(d)?,
            "finalfunc_modify" => finalmodify = Some(modify(d)?),
            "mfinalfunc_modify" => mfinalmodify = Some(modify(d)?),
            "sortop" => sortop = Some(def_operator(d)?),
            "basetype" => base = Some((def_type(d)?.0, matches!(&d.arg, Some(DefArg::Word(_) | DefArg::String(_) | DefArg::Type { .. })))),
            "hypothetical" => {
                if def_bool(d)? {
                    if kind == 'n' {
                        return Err(invalid("only ordered-set aggregates can be hypothetical"));
                    }
                    kind = 'h';
                }
            }
            "stype" => stype = Some(def_type(d)?.0),
            "sspace" => space = def_int(d)?,
            "mstype" => mstype = Some(def_type(d)?.0),
            "msspace" => mspace = def_int(d)?,
            "initcond" => init = Some(def_string(d)?),
            "minitcond" => minit = Some(def_string(d)?),
            "parallel" => parallel = Some(def_string(d)?),
            n => notices.push(("WARNING", format!("aggregate attribute \"{n}\" not recognized"))),
        }
    }
    // make sure we have our required definitions
    let Some(stype) = stype else { return Err(invalid("aggregate stype must be specified")) };
    if !f.contains_key("sfunc") {
        return Err(invalid("aggregate sfunc must be specified"));
    }
    if mstype.is_some() {
        for n in ["msfunc", "minvfunc"] {
            if !f.contains_key(n) {
                return Err(invalid(format!("aggregate {n} must be specified when mstype is specified")));
            }
        }
    } else {
        let given = [("msfunc", f.contains_key("msfunc")), ("minvfunc", f.contains_key("minvfunc")), ("mfinalfunc", f.contains_key("mfinalfunc")), ("msspace", mspace != 0), ("minitcond", minit.is_some())];
        if let Some((n, _)) = given.iter().find(|x| x.1) {
            return Err(invalid(format!("aggregate {n} must not be specified without mstype")));
        }
    }
    let usual = if kind == 'n' { 'r' } else { 'w' };
    // look up the aggregate's input datatype(s)
    let mut params: Vec<Param> = Vec::new();
    let mut variadic = 0;
    match &c.args {
        None => {
            // old style: use basetype parameter
            let Some((base, _)) = base else { return Err(invalid("aggregate input type must be specified")) };
            if !base.name.eq_ignore_ascii_case("any") {
                params.push(Param { name: String::new(), mode: 'i', ty: FnType { oid: type_id(cat, &base)? }, default: None });
            }
        }
        Some(args) => {
            if base.is_some() {
                return Err(invalid("basetype is redundant with aggregate input type specification"));
            }
            for (i, p) in args.iter().enumerate() {
                let at = |e: PgError| crate::analyze::errpos(e, p.loc.get());
                let oid = type_id(cat, &p.ty).map_err(|e| at(if e.sqlstate == code::UNDEFINED_OBJECT { PgError { message: e.message.replace('"', ""), ..e } } else { e }))?;
                if crate::pgtype::get(oid).is_some_and(|t| t.kind == crate::pgtype::Kind::Shell) {
                    return Err(at(invalid(format!("aggregate cannot accept shell type {}", pgcat::format_type_be(oid)))));
                }
                if p.setof {
                    return Err(at(invalid("aggregates cannot accept set arguments")));
                }
                if matches!(p.mode, 'o' | 'b' | 't') {
                    return Err(at(PgError::new(code::FEATURE_NOT_SUPPORTED, "aggregates cannot have output arguments")));
                }
                if variadic != 0 {
                    return Err(at(invalid("VARIADIC parameter must be the last input parameter")));
                }
                if p.mode == 'v' {
                    variadic = match oid {
                        ANYOID => ANYOID,
                        pgcat::ANYARRAYOID => pgcat::ANYELEMENTOID,
                        pgcat::ANYCOMPATIBLEARRAYOID => pgcat::ANYCOMPATIBLEOID,
                        o => pgcat::get_element_type(o),
                    };
                    if variadic == 0 {
                        return Err(at(invalid("VARIADIC parameter must be an array")));
                    }
                }
                if !p.name.is_empty() && args[..i].iter().any(|q| q.name == p.name) {
                    return Err(at(invalid(format!("parameter name \"{}\" used more than once", p.name))));
                }
                params.push(Param { name: p.name.clone(), mode: p.mode, ty: FnType { oid }, default: None });
            }
        }
    }
    let types: Vec<u32> = params.iter().map(|p| p.ty.oid).collect();
    // look up the aggregate's transtype
    let pseudo = |t: u32| pgcat::type_row(t).is_some_and(|t| t.typtype == 'p');
    let superuser = cat.sec.is_superuser(info.me.role);
    let state = |t: u32| {
        if pseudo(t) && !is_polymorphic_type(t) && !(t == INTERNALOID && superuser) {
            return Err(invalid(format!("aggregate transition data type cannot be {}", pgcat::format_type_be(t))));
        }
        Ok(t)
    };
    let transtype = state(type_id(cat, &stype)?)?;
    match (f.contains_key("serialfunc"), f.contains_key("deserialfunc")) {
        (true, true) if transtype != INTERNALOID => {
            return Err(invalid("serialization functions may be specified only when the aggregate transition data type is internal"));
        }
        (true, false) | (false, true) => return Err(invalid("must specify both or neither of serialization and deserialization functions")),
        _ => {}
    }
    let mtranstype = match &mstype {
        Some(t) => state(type_id(cat, t)?)?,
        None => 0,
    };
    // if we have an initval, and it's not for a pseudotype, make sure it's
    // acceptable to the type's input function
    for (i, t) in [(&init, transtype), (&minit, mtranstype)] {
        if let (Some(s), false, Some(ty)) = (i, pseudo(t), DataType::from_oid(t)) {
            crate::typecmds::input(cat, info, s, &ty)?;
        }
    }
    let parallel = match parallel.as_deref() {
        None | Some("unsafe") => 'u',
        Some("safe") => 's',
        Some("restricted") => 'r',
        _ => return pg_err!(code::SYNTAX_ERROR, "parameter \"parallel\" must be SAFE, RESTRICTED, or UNSAFE"),
    };

    // AggregateCreate()
    let n = types.len();
    let determined = |t: u32, what: &str, state: &'static str| match crate::functions::undetermined_result(t, &types) {
        Some(d) => Err(PgError::new(state, format!("cannot determine {what} data type")).with_detail(d)),
        None => Ok(()),
    };
    determined(transtype, "transition", "42P13")?;
    if mtranstype != 0 {
        determined(mtranstype, "transition", "42P13")?;
    }
    if kind != 'n' && variadic != 0 && variadic != ANYOID {
        return pg_err!(code::FEATURE_NOT_SUPPORTED, "a variadic ordered-set aggregate must use VARIADIC type ANY");
    }
    if kind == 'h' && direct < n {
        // the last aggregated arguments have to match the direct ones
        let aggregated = n - direct;
        if variadic != 0 || direct < aggregated || types[direct - aggregated..direct] != types[direct..] {
            return Err(invalid("a hypothetical-set aggregate must have direct arguments matching its aggregated arguments"));
        }
    }
    let find = Support { cat, info, variadic };
    let returns = |what: &str, name: &str, got: u32, want: u32| {
        if got == want { Ok(()) } else { pg_err!(code::DATATYPE_MISMATCH, "return type of {what} function {} is not {}", names::dotted(name), pgcat::format_type_be(want)) }
    };
    // the arguments of the transition function: only the aggregated ones,
    // of an ordered set
    let fed: &[u32] = if kind == 'n' {
        &types
    } else if direct < n {
        &types[direct..]
    } else {
        &types[n - 1..]
    };
    let with = |t: u32, rest: &[u32]| [&[t], rest].concat();
    let trans = |name: &str, t: u32, init: &Option<String>| {
        let (oid, ret) = find.find(name, &with(t, fed), true)?;
        returns("transition", name, ret, t)?;
        // a strict one without an initial value takes the first input
        if strict(oid) && init.is_none() && !types.first().is_some_and(|a| is_binary_coercible(*a, t)) {
            return Err(invalid("must not omit initial value when transition function is strict and transition type is not compatible with input type"));
        }
        Ok(oid)
    };
    let transfn = trans(&f["sfunc"], transtype, &init)?;
    let mtransfn = f.get("msfunc").map(|n| trans(n, mtranstype, &minit)).transpose()?.unwrap_or(0);
    let mut minvtransfn = 0;
    if let Some(name) = f.get("minvfunc") {
        let (oid, ret) = find.find(name, &with(mtranstype, fed), true)?;
        returns("inverse transition", name, ret, mtranstype)?;
        if strict(oid) != strict(mtransfn) {
            return Err(invalid("strictness of aggregate's forward and inverse transition functions must match"));
        }
        minvtransfn = oid;
    }
    let finish = |name: Option<&String>, t: u32, extra: bool| -> PgResult<(u32, u32)> {
        let Some(name) = name else { return Ok((0, t)) };
        let args = if extra { with(t, &types) } else { with(t, &types[..direct]) };
        // (with fewer arguments, the variadic one is not among them)
        let r = find.find(name, &args, extra || direct >= n)?;
        if extra && strict(r.0) {
            return Err(invalid("final function with extra arguments must not be declared STRICT"));
        }
        Ok(r)
    };
    let (finalfn, ret) = finish(f.get("finalfunc"), transtype, finalextra)?;
    let internal = "internal";
    let mut combinefn = 0;
    if let Some(name) = f.get("combinefunc") {
        let (oid, r) = find.find(name, &[transtype, transtype], false)?;
        returns("combine", name, r, transtype)?;
        if transtype == INTERNALOID && strict(oid) {
            return Err(invalid(format!("combine function with transition type {internal} must not be declared STRICT")));
        }
        combinefn = oid;
    }
    let (mut serialfn, mut deserialfn) = (0, 0);
    if let Some(name) = f.get("serialfunc") {
        let (oid, r) = find.find(name, &[INTERNALOID], false)?;
        returns("serialization", name, r, BYTEAOID)?;
        serialfn = oid;
    }
    if let Some(name) = f.get("deserialfunc") {
        let (oid, r) = find.find(name, &[BYTEAOID, INTERNALOID], false)?;
        returns("deserialization", name, r, INTERNALOID)?;
        deserialfn = oid;
    }
    determined(ret, "result", code::DATATYPE_MISMATCH)?;
    if ret == INTERNALOID && !types.contains(&INTERNALOID) {
        return Err(invalid("unsafe use of pseudo-type \"internal\"").with_detail("A result of type internal requires at least one input of type internal."));
    }
    let mut mfinalfn = 0;
    if mtranstype != 0 {
        let (oid, r) = finish(f.get("mfinalfunc"), mtranstype, mfinalextra)?;
        if r != ret {
            return Err(invalid(format!("moving-aggregate implementation returns type {}, but plain implementation returns type {}", pgcat::format_type_be(r), pgcat::format_type_be(ret))));
        }
        mfinalfn = oid;
    }
    let mut sort = 0;
    if let Some(name) = &sortop {
        let [t] = types[..] else { return Err(invalid("sort operator can only be specified for single-argument aggregates")) };
        sort = pgcat::namespace::opername_get_oprid(name, t, t);
        if sort == 0 {
            return pg_err!(code::UNDEFINED_FUNCTION, "operator does not exist: {}", pgcat::parse_oper::op_signature_string(&names::dotted(name), t, t));
        }
    }
    if let Some(name) = f.get("support") {
        let (_, r) = find.find(name, &[INTERNALOID], false)?;
        returns("support", name, r, INTERNALOID)?;
        if !superuser {
            return pg_err!(code::INSUFFICIENT_PRIVILEGE, "must be superuser to specify a support function");
        }
    }
    // permission checks on used types
    for t in types.iter().chain(&[transtype, mtranstype, ret]).filter(|t| **t != 0) {
        if let Some(t) = DataType::from_oid(*t) {
            crate::acl::check_type(cat, info, &t)?;
        }
    }
    let agg = Agg {
        kind,
        direct: direct as u32,
        transfn,
        finalfn,
        combinefn,
        serialfn,
        deserialfn,
        mtransfn,
        minvtransfn,
        mfinalfn,
        finalextra,
        mfinalextra,
        finalmodify: finalmodify.unwrap_or(usual),
        mfinalmodify: mfinalmodify.unwrap_or(usual),
        sortop: sort,
        transtype,
        transspace: space,
        mtranstype,
        mtransspace: mspace,
        init,
        minit,
    };
    let new = Function {
        name: key,
        oid: 0,
        lang: Lang::Internal,
        procedure: false,
        params,
        ret: FnType { oid: ret },
        retset: false,
        body: Body::Text("aggregate_dummy".into()),
        volatile: 'i',
        strict: false,
        secdef: false,
        leakproof: false,
        parallel,
        cost: 1.0,
        rows: 0.0,
        config: vec![],
        comment: None,
        agg: Some(std::sync::Arc::new(agg)),
        row: &pgcat::data::PROCS[0],
    };
    crate::functions::define_aggregate(storage, txn, cat, info, new, c.or_replace, &shown)?;
    Ok(ExecResult::command("CREATE AGGREGATE"))
}
