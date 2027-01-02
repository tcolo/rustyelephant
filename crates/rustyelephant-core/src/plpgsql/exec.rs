//! pl_exec.c: running PL/pgSQL functions, and the run-time part of
//! pl_comp.c (what names in SQL stand for).
//!
//! The SQL in a function is analyzed once for each statement of the client
//! that calls the function, or again when the type of a variable in it or
//! the catalog has changed. A statement's rows are fetched before anything
//! is done with them.
//!
//! Portions Copyright (c) 1996-2026, PostgreSQL Global Development Group
//! Portions Copyright (c) 1994, Regents of the University of California

use super::gram::*;
use crate::analyze::{Binder, SessionInfo};
use crate::ast::{Expr, FetchDir, Statement};
use crate::catalog::{Catalog, Row};
use crate::engine::{Cursor, Database, ExecResult, Transactions, TxnRows};
use crate::error::{PgError, PgResult, code, intern_sqlstate, notice_text};
use crate::exec::{ExecCtx, RowSource, eval};
use crate::functions::{Call, Calls, FnArgs, Names, NamedArg};
use crate::pg_err;
use crate::pgcat;
use crate::datetime_ops::DtOp;
use crate::plan::{BExpr, OutputColumn, Query, ScalarFunc};
use crate::storage::{Storage, Txn, WAIT_SQLSTATE};
use crate::adt::arrays;
use crate::ast::Sub;
use crate::types::{ArrayVal, DataType, Datum, RecordVal, RowDesc};
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};

/// The value of a variable
#[derive(Debug, Clone)]
enum Val {
    Datum(Datum),
    /// None: no row was assigned
    Rec(Option<Arc<RecordVal>>),
    /// a Row, or a field
    Other,
}

/// What a parameter of the SQL in a function stands for
#[derive(Debug, Clone, PartialEq)]
enum Ref {
    Var(usize),
    Field(usize, String),
}

/// The names visible to a piece of SQL, and those it uses
#[derive(Debug)]
struct Scope {
    prog: Arc<Compiled>,
    cur: Option<usize>,
    /// the types of variables, and the columns of records
    types: Vec<VarType>,
    used: Mutex<Vec<(Ref, DataType)>>,
}

#[derive(Debug, Clone)]
enum VarType {
    Scalar(DataType),
    Rec(Option<RowDesc>),
    None,
}

impl Scope {
    fn param(&self, r: Ref, ty: DataType) -> (usize, DataType) {
        let mut used = self.used.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(i) = used.iter().position(|u| u.0 == r) {
            return (i, used[i].1.clone());
        }
        used.push((r, ty.clone()));
        (used.len() - 1, ty)
    }
    fn unassigned(&self, rec: usize) -> PgError {
        not_assigned(var_name(&self.prog.vars[rec]))
    }
    /// the record variable of a name, and how many of its parts that is
    fn record(&self, parts: &[String]) -> Option<(usize, usize)> {
        let get = |i: usize| parts.get(i).map(String::as_str);
        let (i, used) = ns_lookup(&self.prog.ns, self.cur, false, &parts[0], get(1), get(2))?;
        let item = &self.prog.ns[i];
        (item.kind == NsKind::Rec).then_some((item.no, used))
    }
}

fn not_assigned(name: &str) -> PgError {
    PgError::new(code::OBJECT_NOT_IN_PREREQUISITE_STATE, format!("record \"{name}\" is not assigned yet")).with_detail("The tuple structure of a not-yet-assigned record is indeterminate.")
}
fn about_record(e: &PgError) -> bool {
    e.message.starts_with("record \"") && (e.message.contains("\" has no field \"") || e.message.ends_with("\" is not assigned yet"))
}

fn no_field(name: &str, field: &str) -> PgError {
    PgError::new(code::UNDEFINED_COLUMN, format!("record \"{name}\" has no field \"{field}\""))
}
fn var_name(v: &Var) -> &str {
    match v {
        Var::Var { name, .. } | Var::Rec { name, .. } | Var::Field { name, .. } => name,
        Var::Row(_) => "(unnamed row)",
    }
}

impl Names for Scope {
    /// resolve_column_ref()
    fn resolve(&self, parts: &[String]) -> PgResult<Option<NamedArg>> {
        if parts.len() > 3 {
            return Ok(None);
        }
        let star = parts.last().is_some_and(|p| p == "*");
        let get = |i: usize| parts.get(i).map(String::as_str);
        let Some((i, used)) = ns_lookup(&self.prog.ns, self.cur, false, &parts[0], get(1), get(2)) else { return Ok(None) };
        let item = &self.prog.ns[i];
        match (&item.kind, &self.types[item.no]) {
            (NsKind::Var, VarType::Scalar(t)) if used == parts.len() => Ok(Some(self.param(Ref::Var(item.no), t.clone()).into())),
            (NsKind::Rec, VarType::Rec(d)) => {
                if used == parts.len() || (star && used + 1 == parts.len()) {
                    let mut a: NamedArg = self.param(Ref::Var(item.no), record_type(&self.prog.vars[item.no])).into();
                    a.columns = d.clone();
                    return Ok(Some(a));
                }
                if used + 1 != parts.len() {
                    return Ok(None);
                }
                let Some(d) = d else { return Err(self.unassigned(item.no)) };
                match d.iter().find(|c| c.0 == parts[used]) {
                    Some((_, t)) => Ok(Some(self.param(Ref::Field(item.no, parts[used].clone()), t.clone()).into())),
                    None => Err(no_field(var_name(&self.prog.vars[item.no]), &parts[used])),
                }
            }
            _ => Ok(None),
        }
    }

    /// record.*: its fields
    fn fields(&self, parts: &[String]) -> PgResult<Option<Vec<(String, usize, DataType)>>> {
        let Some((rec, used)) = self.record(parts) else { return Ok(None) };
        if used != parts.len() {
            return Ok(None);
        }
        let VarType::Rec(Some(d)) = &self.types[rec] else { return Err(self.unassigned(rec)) };
        Ok(Some(
            d.iter()
                .map(|(n, t)| {
                    let (i, t) = self.param(Ref::Field(rec, n.clone()), t.clone());
                    (n.clone(), i, t)
                })
                .collect(),
        ))
    }

    fn conflict(&self) -> Conflict {
        self.prog.conflict
    }
}

/// An analyzed piece of SQL
#[derive(Debug)]
struct Plan {
    row_security: Option<String>,
    generation: u64,
    kind: PlanKind,
    /// it can see the database: more than immutable functions
    looks: bool,
    /// the privileges it needs, and the functions it calls
    needs: Vec<crate::acl::Need>,
    called: std::collections::BTreeSet<u32>,
    /// who made it
    me: crate::acl::Me,
    used: Vec<(Ref, DataType)>,
    /// the search path it was made with
    path: Arc<crate::names::Path>,
}

#[derive(Debug)]
enum PlanKind {
    Scalar { expr: BExpr, ty: DataType, constant: bool },
    Query(Query),
}

/// A function compiled for the types of a call, with its plans
#[derive(Debug)]
pub struct Program {
    prog: Arc<Compiled>,
    signature: Arc<str>,
    plans: Vec<Mutex<Option<Arc<Plan>>>>,
    casts: Mutex<Vec<(DataType, DataType, Option<BExpr>)>>,
}

/// A running function, for GET DIAGNOSTICS ... PG_CONTEXT
struct Frame {
    signature: Arc<str>,
    line: Cell<usize>,
    at: Cell<&'static str>,
    /// what follows the name instead of "line N at X"
    text: Cell<Option<&'static str>>,
    /// the SQL that is running
    sql: RefCell<Option<Arc<str>>>,
}

impl Frame {
    /// plpgsql_exec_error_callback()
    fn context(&self) -> String {
        let (s, line) = (&self.signature, self.line.get());
        match self.text.get() {
            Some(t) if line > 0 => format!("PL/pgSQL function {s} line {line} {t}"),
            Some(t) => format!("PL/pgSQL function {s} {t}"),
            None if line > 0 => format!("PL/pgSQL function {s} line {line} at {}", self.at.get()),
            None => format!("PL/pgSQL function {s}"),
        }
    }
}

thread_local! {
    static STACK: RefCell<Vec<Rc<Frame>>> = const { RefCell::new(Vec::new()) };
}

/// GetErrorContextStack()
fn context_stack() -> String {
    STACK.with(|s| {
        let mut out = vec![];
        for f in s.borrow().iter().rev() {
            if let Some(q) = &*f.sql.borrow() {
                out.push(q.to_string());
            }
            out.push(f.context());
        }
        out.join("\n")
    })
}

struct Pop;
impl Drop for Pop {
    fn drop(&mut self) {
        STACK.with(|s| s.borrow_mut().pop());
    }
}

enum CatRef<'a> {
    Borrowed(&'a Catalog),
    Owned(Arc<Catalog>),
}
impl std::ops::Deref for CatRef<'_> {
    type Target = Catalog;
    fn deref(&self) -> &Catalog {
        match self {
            CatRef::Borrowed(c) => c,
            CatRef::Owned(c) => c,
        }
    }
}

#[derive(PartialEq)]
enum Rc_ {
    Ok,
    Exit(Option<String>),
    Continue(Option<String>),
    Return,
}

struct Exec<'a> {
    p: Arc<Program>,
    c: Arc<Compiled>,
    vals: Vec<Val>,
    /// types that differ from the declared ones (CASE's variables)
    retyped: HashMap<usize, DataType>,
    /// the columns of NEW and OLD where there is no such row
    empty: HashMap<usize, RowDesc>,
    storage: &'a Storage,
    txn: &'a Txn,
    db: Arc<Database>,
    cat: CatRef<'a>,
    info: SessionInfo,
    shared: Arc<Calls>,
    frame: Rc<Frame>,
    /// the result: its type and columns, None for void
    ret: Option<(DataType, Option<RowDesc>)>,
    retset: bool,
    volatile: bool,
    oid: u32,
    trigger: bool,
    retval: Option<Datum>,
    set: Vec<Datum>,
    rows: u64,
    error: Option<PgError>,
    /// it may end the transaction; its statements then have snapshots of
    /// their own, and wait and start over by themselves
    control: Option<&'a dyn Transactions>,
    /// Transactions::ended() as it knows it
    ended: u64,
    /// the next query is that of a cursor, and where its rows are from
    opening: Cell<bool>,
    places: RefCell<Option<crate::cursors::Places>>,
}

/// What a statement that starts over takes back
struct Before {
    mark: crate::storage::Mark,
    deferred: usize,
    generation: u64,
    set: usize,
    notices: usize,
    cursors: Vec<String>,
}

/// SPI_ERROR_TRANSACTION
const TRANSACTION_ERROR: &str = "unsupported transaction command in PL/pgSQL";

/// Must the client's statement run again? Such errors are no exceptions
fn restarts(e: &PgError, info: &SessionInfo) -> bool {
    e.sqlstate == WAIT_SQLSTATE
        || (e.sqlstate == code::SERIALIZATION_FAILURE && !e.is_raised() && info.settings.get("transaction_isolation").is_none_or(|l| l.starts_with("read")))
}

struct Output {
    /// the command of a dynamic query
    command: &'static str,
    columns: Option<Vec<OutputColumn>>,
    rows: Vec<Row>,
    /// SPI_processed; None for commands that have no count
    processed: Option<u64>,
    select: bool,
    changes: bool,
}

/// Compile a function for a call
fn program(cat: &Catalog, call: &Call, info: &SessionInfo) -> PgResult<Program> {
    let f = &call.func;
    let src = f.source();
    let mut types = call.arg_types.iter();
    let mut params = Vec::new();
    for p in &f.params {
        let ty = if p.is_input() { types.next().cloned() } else { call.output_type(p) };
        params.push((p.name.clone(), p.mode, Some(pl_type(cat, &p.ty, ty)?)));
    }
    let void = call.ret == DataType::Void;
    let sig = Signature {
        name: crate::names::bare(&f.name).to_string(),
        params,
        ret: if void { None } else { Some(pl_type(cat, &f.ret, Some(call.ret.clone()))?) },
        polymorphic_ret: pgcat::parse_coerce::is_polymorphic_type(f.ret.oid),
        retset: f.retset,
        procedure: f.procedure,
        trigger: f.ret.oid == pgcat::TRIGGEROID,
        event: f.ret.oid == pgcat::EVENT_TRIGGEROID,
    };
    let prog = compile(cat, src, &sig, default_conflict(info))?;
    Ok(new_program(prog, f.signature()))
}

fn new_program(prog: Compiled, signature: String) -> Program {
    Program { plans: (0..prog.exprs).map(|_| Mutex::new(None)).collect(), prog: Arc::new(prog), signature: signature.into(), casts: Mutex::new(vec![]) }
}

/// The type of a record variable: that of its rows, or record
fn record_type(v: &Var) -> DataType {
    match v {
        Var::Rec { ty: PlType::Rel(o, _), .. } if *o != 0 => DataType::from_oid(*o).unwrap_or(DataType::Record),
        _ => DataType::Record,
    }
}

fn row_of(vals: Vec<Datum>, typ: u32, desc: &RowDesc) -> RecordVal {
    if typ == 0 {
        return RecordVal::new(vals, desc.clone());
    }
    match RecordVal::of_type(vals, crate::pgtype::base_oid(typ)) {
        Datum::Record(r) => (*r).clone(),
        _ => unreachable!(),
    }
}

/// A row that a function returns, as a value of its type
fn returned_row(d: Datum, ty: &DataType) -> Datum {
    match (d, ty) {
        (Datum::Record(r), DataType::Composite(o)) if r.typ != *o => RecordVal::of_type(r.vals.clone(), *o),
        (d, _) => d,
    }
}

fn default_conflict(info: &SessionInfo) -> Conflict {
    match info.settings.get("plpgsql.variable_conflict").map(String::as_str) {
        Some("use_variable") => Conflict::Variable,
        Some("use_column") => Conflict::Column,
        _ => Conflict::Error,
    }
}

const COPY_ERROR: &str = "cannot COPY to/from client in PL/pgSQL";

fn pl_type(_cat: &Catalog, t: &crate::functions::FnType, actual: Option<DataType>) -> PgResult<PlType> {
    if let Some(DataType::Composite(o)) = actual.as_ref().map(crate::pgtype::base_type) {
        return Ok(PlType::Rel(actual.expect("just seen").oid(), crate::pgtype::row_desc(o).unwrap_or_default()));
    }
    if t.oid == pgcat::REFCURSOROID {
        return Ok(PlType::Cursor);
    }
    Ok(match actual {
        Some(DataType::Record) => PlType::Record,
        Some(t) => PlType::Scalar(t),
        None => PlType::Scalar(DataType::Unknown),
    })
}

/// plpgsql_validator()
pub fn validate(cat: &Catalog, info: &SessionInfo, call: &Call) -> PgResult<()> {
    program(cat, call, info).map(|_| ())
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// plpgsql_exec_function(): the result as in functions.rs
pub(crate) fn call<'a>(call: &Call, args: &[Datum], ctx: &ExecCtx<'a>, control: Option<&'a dyn Transactions>) -> PgResult<Vec<Datum>> {
    let f = &call.func;
    if f.strict && args.iter().any(Datum::is_null) {
        return Ok(vec![]);
    }
    if f.is_trigger() {
        // (do_compile())
        let e = PgError::new(code::FEATURE_NOT_SUPPORTED, "trigger functions can only be called as triggers");
        return Err(e.with_context(format!("compilation of PL/pgSQL function \"{}\" near line 1", f.name)));
    }
    let cat = current_catalog(ctx);
    let p = compiled(call, &cat, ctx)?;
    let ret = (call.ret != DataType::Void).then(|| (call.ret.clone(), call.columns.clone().map(Arc::new)));
    let mut x = Exec::new(p, ctx, cat, ret)?;
    (x.retset, x.volatile, x.oid) = (f.retset, f.volatile == 'v', f.oid);
    x.controlled_by(control);
    let info = call.info(ctx.catalog, ctx.session);
    (x.info.settings, x.info.me, x.info.user) = (info.settings, info.me, info.user);
    x.run(args)
}

/// The catalog, as functions called before have left it
fn current_catalog<'a>(ctx: &ExecCtx<'a>) -> CatRef<'a> {
    match &*lock(&ctx.session.calls.catalog) {
        Some(c) => CatRef::Owned(c.clone()),
        None => CatRef::Borrowed(ctx.catalog),
    }
}

/// plpgsql_compile(), once for each statement of the client
fn compiled(call: &Call, cat: &Catalog, ctx: &ExecCtx) -> PgResult<Arc<Program>> {
    let f = &call.func;
    let shared = &ctx.session.calls;
    let known = lock(&shared.programs).iter().find(|p| p.0 == *call).map(|p| p.1.clone());
    let p = match known {
        Some(p) => p,
        None => {
            let p = Arc::new(program(&cat, call, ctx.session).map_err(|e| match e.position {
                Some(p) if e.context.is_none() => {
                    let line = 1 + f.source().chars().take(p.saturating_sub(1)).filter(|c| *c == '\n').count();
                    to_query(e, f.source(), 0).with_context(format!("compilation of PL/pgSQL function \"{}\" near line {line}", f.name))
                }
                _ => e,
            })?);
            lock(&shared.programs).push((call.clone(), p.clone()));
            p
        }
    };
    Ok(p)
}

/// plpgsql_exec_trigger(): the row that a row trigger returns
pub fn call_trigger(func: &Arc<crate::functions::Function>, data: &crate::trigger::TriggerData, ctx: &ExecCtx) -> PgResult<Option<Row>> {
    let _path = crate::names::keep();
    let call = Call::new(ctx.catalog, func.clone(), vec![])?;
    let cat = current_catalog(ctx);
    let mut p = compiled(&call, &cat, ctx)?;
    if !data.transitions.is_empty() {
        // plans have the rows of their transition tables
        let n = p.plans.len();
        p = Arc::new(Program { plans: (0..n).map(|_| Mutex::new(None)).collect(), prog: p.prog.clone(), signature: p.signature.clone(), casts: Mutex::new(vec![]) });
    }
    let mut x = Exec::new(p, ctx, cat, Some((DataType::Record, None)))?;
    (x.volatile, x.oid, x.trigger) = (func.volatile == 'v', func.oid, true);
    let info = call.info(ctx.catalog, ctx.session);
    (x.info.settings, x.info.me, x.info.user) = (info.settings, info.me, info.user);
    x.info.transitions = Arc::new(data.transitions.clone());
    let d = &data.trigger.def;
    let text = |s: &str| Val::Datum(Datum::Text(s.to_string()));
    let record = |r: Option<&Row>| Val::Rec(r.map(|r| Arc::new(RecordVal::new(r.clone(), data.desc.clone()))));
    let argv = ArrayVal { lower: 0, items: d.args.iter().cloned().map(Datum::Text).collect(), elem_oid: DataType::Text.oid(), vector: false, dims: None };
    let values = [
        ("new", record(data.new)),
        ("old", record(data.old)),
        ("tg_name", text(&d.name)),
        ("tg_when", text(match d.timing {
            crate::ast::TriggerTiming::Before => "BEFORE",
            crate::ast::TriggerTiming::After => "AFTER",
            crate::ast::TriggerTiming::InsteadOf => "INSTEAD OF",
        })),
        ("tg_level", text(if d.row { "ROW" } else { "STATEMENT" })),
        ("tg_op", text(data.op.name())),
        ("tg_relid", Val::Datum(Datum::Oid(data.trigger.rel))),
        ("tg_relname", text(crate::names::bare(data.table))),
        ("tg_table_name", text(crate::names::bare(data.table))),
        ("tg_table_schema", text(crate::names::schema_of(data.table))),
        ("tg_nargs", Val::Datum(Datum::Int4(d.args.len() as i32))),
        ("tg_argv", Val::Datum(if d.args.is_empty() { Datum::Null } else { Datum::Array(Arc::new(argv)) })),
    ];
    for (name, v) in values {
        let i = x.c.vars.iter().position(|v| var_name(v) == name).expect("a variable of trigger functions");
        if matches!(v, Val::Rec(None)) {
            x.empty.insert(i, data.desc.clone());
        }
        x.vals[i] = v;
    }
    let r = x.run(&[])?.into_iter().next();
    Ok(match r {
        Some(Datum::Record(r)) if d.row => match x.convert(&r, data.desc, "returned row structure does not match the structure of the triggering table").map_err(|e| e.with_context(format!("PL/pgSQL function {} during function exit", x.p.signature)))? {
            Datum::Record(r) => Some(r.vals.clone()),
            _ => None,
        },
        _ => None,
    })
}

/// plpgsql_exec_event_trigger()
pub fn call_event_trigger(func: &Arc<crate::functions::Function>, event: &str, tag: &str, ctx: &ExecCtx) -> PgResult<()> {
    let _path = crate::names::keep();
    let call = Call::new(ctx.catalog, func.clone(), vec![])?;
    let cat = current_catalog(ctx);
    let p = compiled(&call, &cat, ctx)?;
    let mut x = Exec::new(p, ctx, cat, None)?;
    (x.volatile, x.oid) = (func.volatile == 'v', func.oid);
    let info = call.info(ctx.catalog, ctx.session);
    (x.info.settings, x.info.me, x.info.user) = (info.settings, info.me, info.user);
    for (name, v) in [("tg_event", event), ("tg_tag", tag)] {
        let i = x.c.vars.iter().position(|v| var_name(v) == name).expect("a variable of event trigger functions");
        x.vals[i] = Val::Datum(Datum::Text(v.to_string()));
    }
    x.run(&[]).map(|_| ())
}

/// plpgsql_inline_handler(): DO
pub(crate) fn run_inline<'a>(src: &str, ctx: &ExecCtx<'a>, control: Option<&'a dyn Transactions>) -> PgResult<()> {
    let _path = crate::names::keep();
    let cat = match &*lock(&ctx.session.calls.catalog) {
        Some(c) => CatRef::Owned(c.clone()),
        None => CatRef::Borrowed(ctx.catalog),
    };
    let sig = Signature { name: "inline_code_block".into(), ..Default::default() };
    let prog = compile(&cat, src, &sig, default_conflict(ctx.session))?;
    let mut x = Exec::new(Arc::new(new_program(prog, "inline_code_block".into())), ctx, cat, None)?;
    x.controlled_by(control);
    x.run(&[]).map(|_| ())
}

/// The position in `e` is one in this text
fn to_query(mut e: PgError, text: &str, shift: isize) -> PgError {
    if e.internal_query().is_none()
        && let Some(p) = e.position
    {
        e.position = Some((p as isize + shift).max(1) as usize);
        return e.with_query(text);
    }
    e
}

impl<'a> Exec<'a> {
    fn new(p: Arc<Program>, ctx: &ExecCtx<'a>, cat: CatRef<'a>, ret: Option<(DataType, Option<RowDesc>)>) -> PgResult<Exec<'a>> {
        crate::stack::check_stack_depth()?;
        let (Some((storage, txn)), Some(seq)) = (ctx.rows.transaction(), &ctx.session.seq) else {
            return pg_err!(code::FEATURE_NOT_SUPPORTED, "a PL/pgSQL function cannot be called here");
        };
        let mut info = ctx.session.clone();
        info.fn_args = None;
        info.transitions = Default::default();
        let frame = Rc::new(Frame { signature: p.signature.clone(), line: Cell::new(0), at: Cell::new(""), text: Cell::new(None), sql: RefCell::new(None) });
        let c = p.prog.clone();
        let vals = c
            .vars
            .iter()
            .map(|v| match v {
                Var::Var { .. } => Val::Datum(Datum::Null),
                Var::Rec { .. } => Val::Rec(None),
                _ => Val::Other,
            })
            .collect();
        Ok(Exec {
            p,
            c,
            vals,
            retyped: HashMap::new(),
            empty: HashMap::new(),
            storage,
            txn,
            db: seq.db.clone(),
            cat,
            shared: info.calls.clone(),
            info,
            frame,
            ret,
            retset: false,
            volatile: true,
            oid: 0,
            trigger: false,
            retval: None,
            set: vec![],
            rows: 0,
            error: None,
            control: None,
            ended: 0,
            opening: Cell::new(false),
            places: RefCell::new(None),
        })
    }

    fn controlled_by(&mut self, control: Option<&'a dyn Transactions>) {
        self.control = control;
        self.ended = control.map_or(0, |c| c.ended());
    }

    /// What a CALL or DO in this place gets. In a subtransaction, it cannot
    /// end the transaction (IsTransactionBlock() in standard_ProcessUtility())
    fn control_for(&self, dynamic: bool) -> Option<&'a dyn Transactions> {
        self.control.filter(|_| !dynamic && self.shared.guarded.load(Ordering::Relaxed) == 0)
    }

    fn before(&self) -> Before {
        Before {
            mark: self.storage.mark(self.txn),
            deferred: lock(&self.shared.ri).deferred.len(),
            generation: self.shared.generation.load(Ordering::Relaxed),
            set: lock(&self.info.set_config).len(),
            notices: lock(&self.shared.notices).len(),
            cursors: lock(&self.info.cursors).keys().cloned().collect(),
        }
    }

    /// Undo what was done since then
    fn undo(&self, b: Before) -> PgResult<()> {
        self.storage.rollback_subxact(self.txn, b.mark)?;
        self.storage.undo_session_locks(self.txn);
        lock(&self.shared.ri).deferred.truncate(b.deferred);
        lock(&self.info.set_config).truncate(b.set);
        lock(&self.shared.notices).truncate(b.notices);
        lock(&self.info.cursors).retain(|n, _| b.cursors.contains(n));
        if self.shared.generation.load(Ordering::Relaxed) != b.generation {
            let now = self.db.catalog(self.txn, &self.info)?;
            self.shared.defined(&now);
        }
        Ok(())
    }

    /// Run a part of a procedure that may end transactions: what waits for
    /// others, or meets what they have just changed, starts over here and
    /// not with the client's statement, as there may be no way back to its
    /// beginning. `looks`: it needs a snapshot
    fn again<T>(&self, looks: bool, mut f: impl FnMut() -> PgResult<T>) -> PgResult<T> {
        let Some(control) = self.control else { return f() };
        let mut attempts = 0;
        loop {
            if looks {
                control.take_snapshot(self.txn, true)?;
            }
            self.storage.begin_statement(self.txn);
            let before = self.before();
            let r = match f() {
                Ok(_) if self.storage.commit_conflicts(self.txn, &before.mark) => pg_err!(code::SERIALIZATION_FAILURE, "could not serialize access due to concurrent update"),
                r => r,
            };
            match r {
                Err(e) if attempts < 1000 && restarts(&e, &self.info) => {
                    self.undo(before)?;
                    if e.sqlstate == WAIT_SQLSTATE {
                        self.storage.wait(self.txn)?;
                    } else {
                        attempts += 1;
                    }
                }
                r => return r,
            }
        }
    }

    /// What others have defined in the meantime
    fn look_around(&mut self) -> PgResult<()> {
        if let Some(c) = self.control {
            c.take_snapshot(self.txn, false)?;
            if let Some(now) = self.db.newer_catalog(self.txn, &self.info, &self.cat)? {
                self.shared.defined(&now);
                self.cat = CatRef::Owned(now);
            }
        }
        Ok(())
    }

    /// A procedure that was called may have ended the transaction
    fn renew(&mut self) {
        if let Some(c) = self.control
            && c.ended() != self.ended
        {
            self.ended = c.ended();
            c.show(self.txn, &mut self.info);
            self.refresh();
        }
    }

    /// exec_stmt_commit(), exec_stmt_rollback()
    fn end_transaction(&mut self, commit: bool, chain: bool) -> PgResult<()> {
        let Some(c) = self.control else {
            return pg_err!("2D000", "invalid transaction termination");
        };
        if self.shared.guarded.load(Ordering::Relaxed) > 0 {
            return pg_err!("2D000", "cannot {} while a subtransaction is active", if commit { "commit" } else { "roll back" });
        }
        // HoldPinnedPortals()
        if self.shared.writing_loops.load(Ordering::Relaxed) > 0 {
            return pg_err!("55000", "cannot perform transaction commands inside a cursor loop that is not read-only");
        }
        if let Some(e) = lock(&self.shared.broken).first() {
            return Err(e.clone());
        }
        let r = c.end(self.txn, &self.shared, commit, chain);
        self.renew();
        r
    }

    fn run(&mut self, args: &[Datum]) -> PgResult<Vec<Datum>> {
        STACK.with(|s| s.borrow_mut().push(self.frame.clone()));
        let _pop = Pop;
        let r = self.body(args);
        if let Ok(()) = &r
            && let CatRef::Owned(c) = &self.cat
        {
            // later calls see what this one defined
            *lock(&self.shared.catalog) = Some(c.clone());
        }
        r.map_err(|e| {
            if e.sqlstate == WAIT_SQLSTATE { e } else { e.with_context(self.frame.context()) }
        })?;
        if self.retset {
            return Ok(std::mem::take(&mut self.set));
        }
        Ok(vec![match (self.retval.take(), &self.ret) {
            (Some(v), _) => v,
            (None, None) => Datum::Text(String::new()),
            _ => Datum::Null,
        }])
    }

    fn body(&mut self, args: &[Datum]) -> PgResult<()> {
        let c = self.c.clone();
        self.frame.text.set(Some("while storing call arguments into local variables"));
        for (&no, v) in c.args.iter().zip(args) {
            self.vals[no] = match (&self.vals[no], v) {
                (Val::Rec(_), Datum::Record(r)) => Val::Rec(Some(r.clone())),
                (Val::Rec(_), _) => Val::Rec(None),
                _ => Val::Datum(v.clone()),
            };
        }
        self.frame.text.set(Some("during function entry"));
        self.vals[c.found] = Val::Datum(Datum::Bool(false));
        self.frame.text.set(None);
        self.frame.line.set(c.line);
        self.frame.at.set("statement block");
        let rc = self.block(&c.body)?;
        self.frame.line.set(0);
        let implicit = self.retset || self.ret.is_none() || c.out.is_some();
        if rc != Rc_::Return {
            if !implicit {
                return pg_err!("2F005", "control reached end of {} without RETURN", if self.trigger { "trigger procedure" } else { "function" });
            }
            if !self.retset {
                self.return_var(c.out)?;
            }
        }
        self.frame.text.set(Some("while casting return value to function's return type"));
        if let (Some(v), Some((ty, cols)), false) = (self.retval.take(), self.ret.clone(), self.retset) {
            self.retval = Some(match (&v, cols) {
                (Datum::Record(r), Some(want)) => returned_row(self.convert(r, &want, "returned record type does not match expected record type")?, &ty),
                _ => v,
            });
        }
        Ok(())
    }

    // ------------------------------------------------------------------
    // Variables
    // ------------------------------------------------------------------

    fn type_of(&self, no: usize) -> VarType {
        match (&self.c.vars[no], &self.vals[no]) {
            (Var::Var { ty, .. }, _) => VarType::Scalar(match (self.retyped.get(&no), ty) {
                (Some(t), _) | (None, PlType::Scalar(t)) => t.clone(),
                _ => DataType::Text,
            }),
            (Var::Rec { .. }, Val::Rec(Some(r))) => VarType::Rec(Some(r.desc())),
            (Var::Rec { ty: PlType::Rel(_, d), .. }, _) => VarType::Rec(Some(d.clone())),
            (Var::Rec { .. }, _) => VarType::Rec(self.empty.get(&no).cloned()),
            (Var::Field { rec, name }, _) => match self.type_of(*rec) {
                VarType::Rec(Some(d)) => d.iter().find(|c| c.0 == *name).map_or(VarType::None, |c| VarType::Scalar(c.1.clone())),
                _ => VarType::None,
            },
            _ => VarType::None,
        }
    }

    /// exec_eval_datum()
    fn fetch(&self, no: usize) -> PgResult<Datum> {
        match (&self.c.vars[no], &self.vals[no]) {
            (_, Val::Datum(d)) => Ok(d.clone()),
            (_, Val::Rec(r)) => Ok(r.as_ref().map_or(Datum::Null, |r| Datum::Record(r.clone()))),
            (Var::Field { rec, name }, _) => self.field(*rec, name),
            (Var::Row(list), _) => {
                let (mut vals, mut desc) = (vec![], vec![]);
                for (n, i) in list {
                    vals.push(self.fetch(*i)?);
                    let VarType::Scalar(t) = self.type_of(*i) else { return pg_err!(code::INTERNAL_ERROR, "a row of rows") };
                    desc.push((n.clone(), t));
                }
                Ok(RecordVal::datum(vals, Arc::new(desc)))
            }
            _ => Ok(Datum::Null),
        }
    }

    fn field(&self, rec: usize, name: &str) -> PgResult<Datum> {
        let rname = var_name(&self.c.vars[rec]);
        match &self.vals[rec] {
            Val::Rec(Some(r)) => match r.desc().iter().position(|c| c.0 == name) {
                // (an attribute that the type got since then is NULL)
                Some(i) => Ok(r.vals.get(i).cloned().unwrap_or(Datum::Null)),
                None => Err(no_field(rname, name)),
            },
            _ => match self.type_of(rec) {
                VarType::Rec(Some(d)) if d.iter().any(|c| c.0 == name) => Ok(Datum::Null),
                VarType::Rec(Some(_)) => Err(no_field(rname, name)),
                _ => Err(not_assigned(rname)),
            },
        }
    }

    /// exec_cast_value()
    fn cast(&self, v: Datum, from: &DataType, to: &DataType) -> PgResult<Datum> {
        if (v.is_null() && !matches!(to, DataType::Domain(_))) || (from == to) {
            return Ok(v);
        }
        if *from != DataType::Unknown {
            let known = lock(&self.p.casts).iter().find(|c| c.0 == *from && c.1 == *to).map(|c| c.2.clone());
            let e = match known {
                Some(e) => e,
                None => {
                    let mut b = Binder::new(&self.cat, &self.info, &[Some(from.clone())]);
                    let e = b.coerce_assign(BExpr::Param(0), from, "", to).ok();
                    lock(&self.p.casts).push((from.clone(), to.clone(), e.clone()));
                    e
                }
            };
            if let Some(e) = e {
                if e == BExpr::Param(0) {
                    return Ok(v);
                }
                let params = [v];
                let rows = TxnRows::new(self.storage, self.txn, &self.cat);
                return eval(&e, &vec![], &ExecCtx::new(&self.cat, &rows, &params, &self.info), None);
            }
        }
        if v.is_null() {
            if let Some(c) = crate::domains::Checks::new(&self.cat, &self.info, to)? {
                c.run_alone(&v, &self.cat, &self.info)?;
            }
            return Ok(v);
        }
        // through the output and input functions
        let s = v.to_text().unwrap_or_default();
        crate::typecmds::input(&self.cat, &self.info, &s, to).map_err(|e| PgError { position: None, ..e })
    }

    /// exec_assign_value()
    fn assign(&mut self, no: usize, v: Datum, from: &DataType) -> PgResult<()> {
        let c = self.c.clone();
        let refuse_null = |name: &str| PgError::new(code::NULL_VALUE_NOT_ALLOWED, format!("null value cannot be assigned to variable \"{name}\" declared NOT NULL"));
        match &c.vars[no] {
            Var::Var { name, not_null, .. } => {
                let VarType::Scalar(to) = self.type_of(no) else { unreachable!() };
                let v = self.cast(v, from, &to)?;
                if *not_null && v.is_null() {
                    return Err(refuse_null(name));
                }
                self.vals[no] = Val::Datum(v);
            }
            Var::Rec { name, not_null, .. } => match v {
                Datum::Null => {
                    if *not_null {
                        return Err(refuse_null(name));
                    }
                    self.vals[no] = Val::Rec(None);
                    self.check_record(no)?;
                }
                Datum::Record(r) => self.move_row(no, Some(&r.vals), &r.desc())?,
                _ => return pg_err!(code::DATATYPE_MISMATCH, "cannot assign non-composite value to a record variable"),
            },
            Var::Row(list) => match v {
                Datum::Null => {
                    for (_, i) in list {
                        self.assign(*i, Datum::Null, &DataType::Unknown)?;
                    }
                }
                Datum::Record(r) => self.move_row(no, Some(&r.vals), &r.desc())?,
                _ => return pg_err!(code::DATATYPE_MISMATCH, "cannot assign non-composite value to a row variable"),
            },
            Var::Field { rec, name } => {
                let rname = var_name(&c.vars[*rec]);
                let old = match (&self.vals[*rec], self.type_of(*rec)) {
                    (Val::Rec(Some(r)), _) => (**r).clone(),
                    (_, VarType::Rec(Some(d))) => match &c.vars[*rec] {
                        Var::Rec { ty: PlType::Rel(typ, _), .. } => row_of(vec![Datum::Null; d.len()], *typ, &d),
                        _ => RecordVal::new(vec![Datum::Null; d.len()], d),
                    },
                    _ => return Err(not_assigned(rname)),
                };
                let Some(i) = old.desc().iter().position(|c| c.0 == *name) else { return Err(no_field(rname, name)) };
                let v = self.cast(v, from, &old.desc()[i].1)?;
                let mut new = old;
                new.vals[i] = v;
                self.vals[*rec] = Val::Rec(Some(Arc::new(new)));
                self.check_record(*rec)?;
            }
        }
        Ok(())
    }

    /// A record variable of a domain: the constraints of the domain
    fn check_record(&self, no: usize) -> PgResult<()> {
        let ty = record_type(&self.c.vars[no]);
        if matches!(ty, DataType::Domain(_))
            && let Some(c) = crate::domains::Checks::new(&self.cat, &self.info, &ty)?
        {
            c.run_alone(&self.fetch(no)?, &self.cat, &self.info)?;
        }
        Ok(())
    }

    /// exec_move_row(): None is a row of NULLs
    fn move_row(&mut self, no: usize, row: Option<&Row>, desc: &RowDesc) -> PgResult<()> {
        let c = self.c.clone();
        let get = |i: usize| -> (Datum, DataType) {
            match (row.and_then(|r| r.get(i)), desc.get(i)) {
                (Some(v), Some(d)) => (v.clone(), d.1.clone()),
                _ => (Datum::Null, DataType::Unknown),
            }
        };
        match &c.vars[no] {
            Var::Rec { ty: PlType::Rel(typ, want), .. } => {
                let mut vals = Vec::with_capacity(want.len());
                for (i, (_, t)) in want.iter().enumerate() {
                    let (v, from) = get(i);
                    vals.push(self.cast(v, &from, t)?);
                }
                self.vals[no] = Val::Rec(Some(Arc::new(row_of(vals, *typ, want))));
                self.check_record(no)?;
            }
            Var::Rec { .. } => {
                let vals = row.cloned().unwrap_or_else(|| vec![Datum::Null; desc.len()]);
                self.vals[no] = Val::Rec(Some(Arc::new(RecordVal::new(vals, desc.clone()))));
            }
            Var::Row(list) => {
                for (i, (_, var)) in list.iter().enumerate() {
                    let (v, from) = get(i);
                    self.assign(*var, v, &from)?;
                }
            }
            _ => {
                let (v, from) = get(0);
                self.assign(no, v, &from)?;
            }
        }
        Ok(())
    }

    /// convert_tuples_by_position()
    fn convert(&self, r: &Arc<RecordVal>, want: &RowDesc, what: &str) -> PgResult<Datum> {
        if r.typ == 0 && Arc::ptr_eq(&r.desc(), want) {
            return Ok(Datum::Record(r.clone()));
        }
        for (i, ((_, a), (n, b))) in r.desc().iter().zip(want.iter()).enumerate() {
            if a.oid() != b.oid() {
                return Err(PgError::new(code::DATATYPE_MISMATCH, what).with_detail(format!("Returned type {} does not match expected type {} in column \"{n}\" (position {}).", a.name(), b.name(), i + 1)));
            }
        }
        if r.desc().len() != want.len() {
            return Err(PgError::new(code::DATATYPE_MISMATCH, what).with_detail(format!("Number of returned columns ({}) does not match expected column count ({}).", r.desc().len(), want.len())));
        }
        Ok(RecordVal::datum(r.vals.clone(), want.clone()))
    }

    // ------------------------------------------------------------------
    // SQL
    // ------------------------------------------------------------------

    fn scope(&self, ns: Option<usize>) -> Arc<Scope> {
        Arc::new(Scope { prog: self.c.clone(), cur: ns, types: (0..self.c.vars.len()).map(|i| self.type_of(i)).collect(), used: Mutex::new(vec![]) })
    }

    fn scoped(&self, scope: Arc<Scope>) -> SessionInfo {
        let mut info = self.info.clone();
        info.fn_args = Some(Arc::new(FnArgs { function: String::new(), names: vec![], scope: Some(scope) }));
        info
    }

    fn value(&self, r: &Ref) -> PgResult<Datum> {
        match r {
            Ref::Var(i) => self.fetch(*i),
            Ref::Field(i, n) => self.field(*i, n),
        }
    }

    /// Is a plan still right for the types of the variables?
    fn usable(&self, p: &Plan) -> bool {
        p.generation == self.shared.generation.load(Ordering::Relaxed)
            && p.me == self.info.me
            && p.row_security == self.info.settings.get("row_security").cloned()
            && *p.path == *crate::names::enter(&self.cat, &self.info)
            && p.used.iter().all(|(r, t)| match r {
                Ref::Var(i) => match self.type_of(*i) {
                    VarType::Scalar(x) => x == *t,
                    VarType::Rec(_) => true,
                    VarType::None => false,
                },
                Ref::Field(i, n) => matches!(self.type_of(*i), VarType::Rec(Some(d)) if d.iter().any(|c| c.0 == *n && c.1 == *t)),
            })
    }

    /// plpgsql's error contexts for its SQL (_SPI_error_callback)
    fn sql_error(&self, e: PgError, x: &PExpr) -> PgError {
        // SPI returns SPI_ERROR_COPY: the caller raises the error
        if e.sqlstate == WAIT_SQLSTATE || e.message == COPY_ERROR || e.message == TRANSACTION_ERROR {
            return e;
        }
        // not an error of the query, which is fine
        if e.position.is_some() && e.internal_query().is_none() && !about_record(&e) {
            return to_query(e, &x.text, x.shift);
        }
        PgError { position: if about_record(&e) { None } else { e.position }, ..e }.with_context(sql_context(x))
    }

    fn check_rights(&self, needs: &[crate::acl::Need], called: &std::collections::BTreeSet<u32>, kind: &PlanKind, x: &PExpr) -> PgResult<()> {
        // (a simple expression is not run by SPI, whose context an error of a query has)
        crate::acl::check(&self.cat, &self.info, needs, called).map_err(|e| if matches!(kind, PlanKind::Query(_)) { self.sql_error(e, x) } else { e })
    }

    /// exec_prepare_plan(), for an expression or a query without side
    /// effects. `to`: the type an expression is assigned to
    fn plan(&self, x: &PExpr, to: Option<&DataType>) -> PgResult<Arc<Plan>> {
        if let Some(p) = &*lock(&self.p.plans[x.id])
            && self.usable(p)
        {
            self.check_rights(&p.needs, &p.called, &p.kind, x)?;
            return Ok(p.clone());
        }
        let scope = self.scope(x.ns);
        let info = self.scoped(scope.clone());
        let path = crate::names::enter(&self.cat, &info);
        let mut parsed = x.parsed.clone();
        crate::resolve::written(&self.cat, &info, |w| match &mut parsed {
            Parsed::Scalar(e) => w.expr(e),
            Parsed::Sql(s) => w.statement(s),
        });
        let mut b = Binder::new(&self.cat, &info, &[]);
        let mut looks = true;
        let kind = (|| {
            Ok(match &parsed {
                Parsed::Scalar(e) => {
                    let (mut expr, mut ty) = b.bind_scalar(e)?;
                    if let Some(to) = to
                        && ty != DataType::Unknown
                        && ty != *to
                        && let Ok(c) = b.coerce_assign(expr.clone(), &ty, "", to)
                    {
                        (expr, ty) = (c, to.clone());
                    }
                    let mut constant = true;
                    expr.transform(&mut |x| {
                        constant &= !matches!(x, BExpr::Param(_) | BExpr::UserFn { .. } | BExpr::Cat { .. })
                            && !matches!(x, BExpr::Func { func, .. } if crate::optimizer::volatile(*func)
                                || matches!(func, ScalarFunc::Dt(DtOp::Now | DtOp::StatementTimestamp | DtOp::CurrentDate | DtOp::LocalTime | DtOp::LocalTimestamp)));
                        None
                    });
                    looks = crate::optimizer::has_sublink(&expr);
                    expr.transform(&mut |x| {
                        looks |= matches!(x, BExpr::UserFn { .. } | BExpr::Cat { .. })
                            || matches!(x, BExpr::Func { func, .. } if crate::optimizer::volatile(*func)
                                || matches!(func, ScalarFunc::Dt(DtOp::Now | DtOp::StatementTimestamp | DtOp::CurrentDate | DtOp::LocalTime | DtOp::LocalTimestamp)));
                        None
                    });
                    // (its subqueries are planned like others)
                    let expr = if crate::optimizer::has_sublink(&expr) { crate::optimizer::expr(expr, &self.cat, &crate::engine::planner_settings(&self.info.settings)) } else { expr };
                    PlanKind::Scalar { expr, ty, constant }
                }
                Parsed::Sql(stmt @ Statement::Select(s)) => {
                    if !self.volatile
                        && let Some(what) = crate::engine::writes(stmt)
                    {
                        return pg_err!(code::FEATURE_NOT_SUPPORTED, "{what} is not allowed in a non-volatile function");
                    }
                    let q = b.bind_select(s)?;
                    PlanKind::Query(crate::optimizer::optimize_query(q, &self.cat, &crate::engine::planner_settings(&self.info.settings)))
                }
                _ => return pg_err!(code::INTERNAL_ERROR, "a plan for a statement"),
            })
        })()
        .map_err(|e| self.sql_error(e, x))?;
        self.check_rights(&b.needs, &b.called, &kind, x)?;
        let used = std::mem::take(&mut *lock(&scope.used));
        let p = Arc::new(Plan { needs: std::mem::take(&mut b.needs), called: std::mem::take(&mut b.called), me: self.info.me, row_security: self.info.settings.get("row_security").cloned(), generation: self.shared.generation.load(Ordering::Relaxed), kind, looks, used, path });
        *lock(&self.p.plans[x.id]) = Some(p.clone());
        Ok(p)
    }

    fn params(&self, p: &Plan) -> PgResult<Vec<Datum>> {
        if self.volatile && !self.storage.sees_all(self.txn) {
            // a function that was called has changed something
            self.storage.next_statement(self.txn);
        }
        p.used.iter().map(|(r, _)| self.value(r)).collect()
    }

    /// Run with the SQL as part of the error context stack
    fn running<T>(&self, x: &PExpr, f: impl FnOnce() -> PgResult<T>) -> PgResult<T> {
        *self.frame.sql.borrow_mut() = Some(sql_context(x).into());
        let r = f();
        *self.frame.sql.borrow_mut() = None;
        r.map_err(|e| self.sql_error(e, x))
    }

    /// exec_eval_expr(): the value and its type
    fn eval(&self, x: &PExpr, to: Option<&DataType>) -> PgResult<(Datum, DataType)> {
        let p = self.plan(x, to)?;
        if self.control.is_some() && p.looks { self.again(true, || self.eval_plan(x, &p)) } else { self.eval_plan(x, &p) }
    }

    fn eval_plan(&self, x: &PExpr, p: &Plan) -> PgResult<(Datum, DataType)> {
        let params = self.params(p)?;
        let rows = TxnRows::new(self.storage, self.txn, &self.cat);
        let ctx = ExecCtx::new(&self.cat, &rows, &params, &self.info);
        match &p.kind {
            PlanKind::Scalar { expr, ty, constant } => {
                let v = eval(expr, &vec![], &ctx, None).map_err(|e| if *constant { self.sql_error(e, x) } else { e })?;
                Ok((v, ty.clone()))
            }
            PlanKind::Query(q) => {
                if q.columns.len() != 1 {
                    let n = q.columns.len();
                    if x.mode == Mode::Assign {
                        let e = PgError::new(code::SYNTAX_ERROR, format!("assignment source returned {n} column{}", if n == 1 { "" } else { "s" }));
                        return Err(self.sql_error(e, x));
                    }
                    return Err(PgError::new(code::SYNTAX_ERROR, format!("query returned {n} column{}", if n == 1 { "" } else { "s" })).with_context(format!("query: {}", x.text)));
                }
                let r = self.running(x, || crate::exec::exec_query(q, &ctx, None))?;
                if r.len() > 1 {
                    return Err(PgError::new(code::CARDINALITY_VIOLATION, "query returned more than one row").with_context(format!("query: {}", x.text)));
                }
                Ok((r.into_iter().next().and_then(|r| r.into_iter().next()).unwrap_or(Datum::Null), q.columns[0].ty.clone()))
            }
        }
    }

    fn eval_bool(&self, x: &PExpr) -> PgResult<Option<bool>> {
        let (v, t) = self.eval(x, Some(&DataType::Bool))?;
        Ok(match self.cast(v, &t, &DataType::Bool)? {
            Datum::Bool(b) => Some(b),
            _ => None,
        })
    }

    fn eval_int(&self, x: &PExpr) -> PgResult<Option<i32>> {
        let (v, t) = self.eval(x, Some(&DataType::Int4))?;
        Ok(match self.cast(v, &t, &DataType::Int4)? {
            Datum::Int4(n) => Some(n),
            _ => None,
        })
    }

    fn eval_text(&self, x: &PExpr) -> PgResult<Option<String>> {
        Ok(self.eval(x, None)?.0.to_text())
    }

    /// The columns and rows of an expression list, or of a query
    fn eval_row(&self, x: &PExpr) -> PgResult<(Row, RowDesc)> {
        let p = self.plan(x, None)?;
        let params = self.params(&p)?;
        let rows = TxnRows::new(self.storage, self.txn, &self.cat);
        let ctx = ExecCtx::new(&self.cat, &rows, &params, &self.info);
        match &p.kind {
            PlanKind::Scalar { .. } => {
                let (v, t) = self.eval(x, None)?;
                Ok((vec![v], Arc::new(vec![("?column?".to_string(), t)])))
            }
            PlanKind::Query(q) => {
                let r = self.again(true, || self.running(x, || crate::exec::exec_query(q, &ctx, None)))?;
                Ok((r.into_iter().next().unwrap_or_default(), row_desc(&q.columns)))
            }
        }
    }

    /// The rows of a query, which may be that of a cursor to open
    fn each_row(&self, q: &Query, ctx: &ExecCtx, f: &mut dyn FnMut(Row) -> PgResult<()>) -> PgResult<()> {
        if !self.opening.get() {
            return crate::exec::for_each_row(q, ctx, f);
        }
        *self.places.borrow_mut() = Some(crate::cursors::open(q, ctx, f)?);
        Ok(())
    }

    fn cursor_rows(&self, q: &Query, ctx: &ExecCtx) -> PgResult<Vec<Row>> {
        if !self.opening.get() {
            return crate::exec::exec_query(q, ctx, None);
        }
        let mut rows = vec![];
        self.each_row(q, ctx, &mut |r| {
            rows.push(r);
            Ok(())
        })?;
        Ok(rows)
    }

    /// Run the function's own SQL
    fn sql(&mut self, x: &PExpr) -> PgResult<Output> {
        self.sql_rows(x, None)
    }

    /// `broken`: for a loop, which does not need all rows at once. Where they
    /// cannot be had, it gets those before, and the error; `ahead`: a
    /// function fetches some at a time (exec_for_query())
    fn sql_rows(&mut self, x: &PExpr, broken: Option<(&mut Option<PgError>, bool)>) -> PgResult<Output> {
        let Parsed::Sql(stmt) = &x.parsed else {
            let (v, ty) = self.eval(x, None)?;
            let col = OutputColumn { name: "?column?".into(), ty, table_oid: None, attnum: None, collation: Default::default() };
            return Ok(Output { command: "", columns: Some(vec![col]), rows: vec![vec![v]], processed: Some(1), select: true, changes: false });
        };
        if let Statement::Select(s) = stmt
            && crate::ast::modifying(&s.with).is_none()
        {
            self.look_around()?;
            let p = self.plan(x, None)?;
            let PlanKind::Query(q) = &p.kind else { unreachable!() };
            let params = self.params(&p)?;
            let src = TxnRows::new(self.storage, self.txn, &self.cat);
            let ctx = ExecCtx::new(&self.cat, &src, &params, &self.info);
            let rows = match broken {
                None => self.again(true, || self.running(x, || self.cursor_rows(q, &ctx)))?,
                Some((broken, ahead)) => self.again(true, || {
                    let mut rows = vec![];
                    let mut raw = None;
                    let r = self.running(x, || {
                        self.each_row(q, &ctx, &mut |r| {
                            rows.push(r);
                            Ok(())
                        })
                        .inspect_err(|e| raw = Some(e.clone()))
                    });
                    if let Err(e) = r {
                        if restarts(&e, &self.info) || crate::interrupt::terminating() {
                            return Err(e);
                        }
                        if ahead && self.control.is_none() {
                            // 10 rows, then 50 at a time
                            let n = rows.len();
                            rows.truncate(if n < 10 { 0 } else { 10 + (n - 10) / 50 * 50 });
                        }
                        // (SPI's cursors do not name the query)
                        let e = raw.unwrap_or(e);
                        if rows.is_empty() {
                            return Err(e);
                        }
                        *broken = Some(e);
                    }
                    Ok(rows)
                })?,
            };
            return Ok(Output { command: "", columns: Some(q.columns.clone()), processed: Some(rows.len() as u64), rows, select: true, changes: false });
        }
        // the parameters of a statement that is analyzed when it runs: all
        // variables it can name
        let scope = self.scope(x.ns);
        let mut params = vec![];
        for (i, v) in self.c.vars.iter().enumerate() {
            match (v, &scope.types[i]) {
                (Var::Var { .. }, VarType::Scalar(t)) => drop(scope.param(Ref::Var(i), t.clone())),
                (Var::Rec { .. }, VarType::Rec(Some(d))) => {
                    scope.param(Ref::Var(i), record_type(v));
                    params.push(self.fetch(i)?);
                    for (n, t) in d.iter() {
                        scope.param(Ref::Field(i, n.clone()), t.clone());
                        params.push(self.field(i, n)?);
                    }
                    continue;
                }
                _ => continue,
            }
            params.push(self.fetch(i)?);
        }
        let types: Vec<Option<DataType>> = lock(&scope.used).iter().map(|u| Some(u.1.clone())).collect();
        let info = self.scoped(scope);
        let stmt = stmt.clone();
        *self.frame.sql.borrow_mut() = Some(sql_context(x).into());
        let r = self.statement(&stmt, &params, &types, &info, false);
        *self.frame.sql.borrow_mut() = None;
        r.map_err(|e| self.sql_error(e, x))
    }

    /// Any statement: SPI_execute_plan_extended(). `dynamic`: of EXECUTE,
    /// which does not allow it to end the transaction
    fn statement(&mut self, stmt: &Statement, params: &[Datum], types: &[Option<DataType>], info: &SessionInfo, dynamic: bool) -> PgResult<Output> {
        let alone = self.control_for(dynamic).is_some() && matches!(stmt, Statement::Call(_) | Statement::Do { .. });
        if self.control.is_none() || alone {
            return self.run_statement(stmt, params, types, info, dynamic);
        }
        self.look_around()?;
        // again(), for one that can change what this has
        let looks = crate::engine::takes_snapshot(stmt);
        let mut attempts = 0;
        loop {
            if let (true, Some(c)) = (looks, self.control) {
                c.take_snapshot(self.txn, true)?;
            }
            self.storage.begin_statement(self.txn);
            let before = self.before();
            let r = match self.run_statement(stmt, params, types, info, dynamic) {
                Ok(_) if self.storage.commit_conflicts(self.txn, &before.mark) => pg_err!(code::SERIALIZATION_FAILURE, "could not serialize access due to concurrent update"),
                r => r,
            };
            match r {
                Err(e) if attempts < 1000 && restarts(&e, &self.info) => {
                    self.undo(before)?;
                    self.refresh();
                    if e.sqlstate == WAIT_SQLSTATE {
                        self.storage.wait(self.txn)?;
                    } else {
                        attempts += 1;
                    }
                }
                r => return r,
            }
        }
    }

    fn run_statement(&mut self, stmt: &Statement, params: &[Datum], types: &[Option<DataType>], info: &SessionInfo, dynamic: bool) -> PgResult<Output> {
        let what = crate::engine::command_name(stmt);
        let writes = crate::engine::writes(stmt).is_some();
        if (writes || matches!(stmt, Statement::Notify { .. } | Statement::Listen { .. } | Statement::Unlisten { .. })) && !self.volatile {
            return pg_err!(code::FEATURE_NOT_SUPPORTED, "{what} is not allowed in a non-volatile function");
        }
        if writes && self.shared.is_read_only() && !crate::engine::only_temporary(&self.cat, info, stmt) {
            return pg_err!("25006", "cannot execute {what} in a read-only transaction");
        }
        if self.volatile {
            self.storage.next_statement(self.txn);
        }
        let nothing = Output { command: "", columns: None, rows: vec![], processed: None, select: false, changes: false };
        let stmt = &crate::resolve::ready(&self.cat, info, stmt)?;
        let rows = TxnRows::new(self.storage, self.txn, &self.cat);
        match stmt {
            Statement::Select(s) if crate::ast::modifying(&s.with).is_none() => {
                let mut b = Binder::new(&self.cat, info, types);
                let q = b.bind_select(s)?;
                b.check_rights()?;
                let q = crate::optimizer::optimize_select(q, &self.cat, &crate::engine::planner_settings(&info.settings));
                let r = self.cursor_rows(&q, &ExecCtx::new(&self.cat, &rows, params, info))?;
                Ok(Output { command: "", columns: Some(q.columns), processed: Some(r.len() as u64), rows: r, select: true, changes: false })
            }
            Statement::Select(_) | Statement::Insert(_) | Statement::Update(_) | Statement::Delete(_) | Statement::Merge(_) => {
                let r = rows.execute(stmt, params, types, info)?;
                let n = r.tag.rsplit(' ').next().and_then(|n| n.parse().ok()).unwrap_or(0);
                Ok(Output { command: "", columns: r.columns, rows: r.rows, processed: Some(n), select: matches!(stmt, Statement::Select(_)), changes: true })
            }
            Statement::Call(e) => {
                let mut b = Binder::new(&self.cat, info, types);
                let (call, args) = b.bind_call(e)?;
                b.check_rights()?;
                let ctx = ExecCtx::new(&self.cat, &rows, params, info);
                let vals = || args.iter().map(|a| eval(a, &vec![], &ctx, None)).collect::<PgResult<Vec<_>>>();
                let run = |control| crate::functions::call_procedure(&call, &vals()?, &ctx, control);
                let r = match self.control_for(dynamic) {
                    None => run(None),
                    Some(c) if crate::functions::may_end_transactions(&call.func) => {
                        let vals = self.again(true, vals)?;
                        crate::functions::call_procedure(&call, &vals, &ctx, Some(c))
                    }
                    Some(_) => self.again(true, || run(None)),
                };
                let r = match r {
                    Ok(r) => r,
                    Err(e) => {
                        self.renew();
                        return Err(e);
                    }
                };
                self.renew();
                self.refresh();
                Ok(Output { columns: r.columns, rows: r.rows, ..nothing })
            }
            Statement::Do { language, body, .. } => {
                crate::roles::check_language(&self.cat, info, language)?;
                let r = crate::functions::run_do(language, body, &ExecCtx::new(&self.cat, &rows, &[], info), self.control_for(dynamic));
                self.renew();
                r?;
                self.refresh();
                Ok(nothing)
            }
            Statement::Begin { .. } | Statement::Commit { .. } | Statement::Rollback { .. } | Statement::Savepoint { .. } | Statement::Release { .. } | Statement::RollbackTo { .. } => {
                pg_err!(code::FEATURE_NOT_SUPPORTED, "{TRANSACTION_ERROR}")
            }
            Statement::SetTransaction { session: false, modes } => {
                self.set_modes(info, modes)?;
                Ok(nothing)
            }
            Statement::Set { name, value } | Statement::SetLocal { name, value } if self.control.is_some() && is_mode(name) => {
                let name = name.to_lowercase();
                if value.eq_ignore_ascii_case("default") {
                    return Err(crate::engine::cannot_reset(&name));
                }
                self.set_modes(info, &[crate::engine::mode_setting(&name, value)?])?;
                Ok(nothing)
            }
            Statement::Set { name, value } | Statement::SetLocal { name, value } if crate::roles::is_identity(name) => {
                let v = crate::roles::check_identity(&self.cat, &self.info, name, value)?;
                self.become_role(name.to_lowercase(), v, matches!(stmt, Statement::SetLocal { .. }));
                Ok(nothing)
            }
            Statement::Reset { name: Some(name) } if crate::roles::is_identity(name) => {
                let v = crate::roles::check_identity(&self.cat, &self.info, name, "default")?;
                self.become_role(name.to_lowercase(), v, false);
                Ok(nothing)
            }
            Statement::Set { name, value } | Statement::SetLocal { name, value } => {
                let name = name.to_lowercase();
                let default = || crate::engine::default_settings().get(&name).cloned();
                let value = match value.eq_ignore_ascii_case("default").then(default).flatten() {
                    Some(v) => v,
                    None => crate::engine::check_setting(&name, value)?,
                };
                self.set(name, value, matches!(stmt, Statement::SetLocal { .. }));
                Ok(nothing)
            }
            Statement::Reset { name: Some(name) } if !name.eq_ignore_ascii_case("timezone") => {
                let name = name.to_lowercase();
                if !self.info.settings.contains_key(&name) {
                    return pg_err!(code::UNDEFINED_OBJECT, "unrecognized configuration parameter \"{name}\"");
                }
                let value = crate::engine::default_settings().remove(&name).unwrap_or_default();
                self.set(name, value, matches!(stmt, Statement::SetLocal { .. }));
                Ok(nothing)
            }
            Statement::Show { name } => {
                let Some(v) = self.info.settings.get(&name.to_lowercase()) else {
                    return pg_err!(code::UNDEFINED_OBJECT, "unrecognized configuration parameter \"{name}\"");
                };
                let col = OutputColumn { name: name.clone(), ty: DataType::Text, table_oid: None, attnum: None, collation: Default::default() };
                Ok(Output { command: "", columns: Some(vec![col]), rows: vec![vec![Datum::Text(v.clone())]], ..nothing })
            }
            Statement::Explain { options, stmt } => {
                let mut ri = lock(&self.shared.ri).nested();
                let r = crate::engine::explain_stmt(&self.db, self.txn, &self.cat, info, options, stmt, params, types, &crate::engine::planner_settings(&info.settings), &mut ri)?;
                lock(&self.shared.ri).deferred.append(&mut ri.deferred);
                lock(&self.shared.notices).extend(r.notices);
                Ok(Output { columns: r.columns, rows: r.rows, ..nothing })
            }
            Statement::Copy(c) if c.filename.is_some() => pg_err!(code::FEATURE_NOT_SUPPORTED, "COPY with a file in a PL/pgSQL function is not implemented yet"),
            Statement::Copy(_) => pg_err!(code::FEATURE_NOT_SUPPORTED, "{COPY_ERROR}"),
            Statement::Utility { .. } => Ok(nothing),
            Statement::Notify { .. } | Statement::Listen { .. } | Statement::Unlisten { .. } => {
                TxnRows::new(self.storage, self.txn, &self.cat).execute(stmt, params, types, info)?;
                Ok(nothing)
            }
            s if crate::engine::defines(s) || matches!(s, Statement::Lock { .. }) => {
                let mut ri = lock(&self.shared.ri).nested();
                let r = crate::engine::utility(&self.db, self.txn, &self.cat, info, s, params, types, &mut ri).expect("a command that defines something")?;
                lock(&self.shared.ri).deferred.append(&mut ri.deferred);
                lock(&self.shared.notices).extend(r.notices);
                // the rest of the function sees it
                let now = self.db.catalog(self.txn, &self.info)?;
                self.shared.defined(&now);
                self.cat = CatRef::Owned(now);
                let n = r.tag.strip_prefix("SELECT ").and_then(|n| n.parse().ok());
                Ok(Output { processed: n, ..nothing })
            }
            _ => pg_err!(code::FEATURE_NOT_SUPPORTED, "{what} in a PL/pgSQL function is not implemented yet"),
        }
    }

    /// SET TRANSACTION. A function runs after the transaction's snapshot was
    /// taken: there, most of it comes too late
    fn set_modes(&mut self, info: &SessionInfo, modes: &[crate::ast::TxnMode]) -> PgResult<()> {
        use crate::ast::TxnMode;
        if let Some(c) = self.control {
            return c.set_modes(self.txn, &self.shared, &mut self.info, modes);
        }
        let is = |n: &str, v: &str| info.settings.get(n).is_some_and(|x| x.eq_ignore_ascii_case(v));
        for m in modes {
            let late = match m {
                TxnMode::Isolation(l) if !is("transaction_isolation", l.name()) => "SET TRANSACTION ISOLATION LEVEL must be called before any query",
                TxnMode::ReadOnly(false) if is("transaction_read_only", "on") => "transaction read-write mode must be set before any query",
                TxnMode::ReadOnly(true) => {
                    self.set("transaction_read_only".into(), "on".into(), false);
                    self.shared.read_only.store(true, Ordering::Relaxed);
                    continue;
                }
                TxnMode::Deferrable(_) => "SET TRANSACTION [NOT] DEFERRABLE must be called before any query",
                _ => continue,
            };
            return pg_err!(code::ACTIVE_SQL_TRANSACTION, "{late}");
        }
        Ok(())
    }

    fn become_role(&mut self, name: String, value: String, local: bool) {
        if name == "session_authorization" {
            self.set("role".into(), "none".into(), local);
        }
        self.set(name, value, local);
        let of = |n: &str| self.info.settings.get(n).cloned().unwrap_or_default();
        self.info.me = crate::roles::identity(&self.cat, self.info.me, &of("session_authorization"), &of("role"));
        self.info.user = self.cat.sec.role_name(self.info.me.role);
    }

    /// The rest of the statement sees the setting; the session gets it when
    /// the statement ends
    fn set(&mut self, name: String, value: String, local: bool) {
        if let ("timezone", Ok(tz)) = (name.as_str(), crate::datetime::zone_from_setting(&value)) {
            crate::datetime::set_ctx(crate::datetime::Ctx { tz, ..crate::datetime::ctx() });
        }
        let mut s = (*self.info.settings).clone();
        s.insert(name.clone(), value.clone());
        self.info.settings = Arc::new(s);
        lock(&self.info.set_config).push((name, value, local));
    }

    /// A function that was called may have defined something
    fn refresh(&mut self) {
        if let Some(c) = &*lock(&self.shared.catalog) {
            self.cat = CatRef::Owned(c.clone());
        }
    }

    /// exec_dynquery_with_params() and the like: the text, and the values
    /// of USING
    fn dynamic(&mut self, query: &PExpr, using: &[PExpr], explain_into: bool) -> PgResult<(Output, String)> {
        let Some(text) = self.eval_text(query)? else {
            return pg_err!(code::NULL_VALUE_NOT_ALLOWED, "query string argument of EXECUTE is null");
        };
        let (mut params, mut types) = (vec![], vec![]);
        for u in using {
            let (v, t) = self.eval(u, None)?;
            params.push(v);
            types.push(Some(if t == DataType::Unknown { DataType::Text } else { t }));
        }
        let shown: Arc<str> = format!("SQL statement \"{text}\"").into();
        *self.frame.sql.borrow_mut() = Some(shown.clone());
        let r = (|| {
            let mut out = Output { command: "empty", columns: None, rows: vec![], processed: None, select: false, changes: false };
            for s in crate::parser::parse_written(&text)? {
                if explain_into && matches!(&s, Statement::CreateTableAs { select_into: true, .. }) {
                    return Err(PgError::new(code::FEATURE_NOT_SUPPORTED, "EXECUTE of SELECT ... INTO is not implemented").with_hint("You might want to use EXECUTE ... INTO or EXECUTE CREATE TABLE ... AS instead."));
                }
                if matches!(s, Statement::Begin { .. } | Statement::Commit { .. } | Statement::Rollback { .. } | Statement::Savepoint { .. } | Statement::Release { .. } | Statement::RollbackTo { .. }) {
                    return pg_err!(code::FEATURE_NOT_SUPPORTED, "EXECUTE of transaction commands is not implemented");
                }
                let info = self.info.clone();
                out = self.statement(&s, &params, &types, &info, true)?;
                out.command = crate::engine::command_name(&s);
            }
            Ok(out)
        })();
        *self.frame.sql.borrow_mut() = None;
        let own = |e: &PgError| e.sqlstate == code::FEATURE_NOT_SUPPORTED && (e.message.starts_with("EXECUTE of ") || e.message == COPY_ERROR);
        match r {
            Ok(o) => Ok((o, text)),
            Err(e) if e.sqlstate == WAIT_SQLSTATE || own(&e) => Err(e),
            Err(e) if e.position.is_some() && e.internal_query().is_none() => Err(to_query(e, &text, 0)),
            Err(e) => Err(e.with_context(shown.to_string())),
        }
    }

    fn found(&mut self, v: bool) {
        self.vals[self.c.found] = Val::Datum(Datum::Bool(v));
    }

    /// The end of exec_stmt_execsql() and exec_stmt_dynexecute()
    fn finish_sql(&mut self, out: Output, into: Option<usize>, strict: bool, dynamic: bool, params: impl Fn(&Self) -> Option<String>) -> PgResult<()> {
        self.rows = out.processed.unwrap_or(0);
        if let (Some(n), false) = (out.processed, dynamic) {
            self.found(n > 0);
        }
        let strict_params = self.c.strict_params.unwrap_or_else(|| self.info.settings.get("plpgsql.print_strict_params").is_some_and(|v| v == "on"));
        let detail = |e: PgError, x: &Self| match (strict_params, params(x)) {
            (true, Some(p)) => e.with_detail(format!("parameters: {p}")),
            _ => e,
        };
        let Some(target) = into else {
            if out.columns.is_some() && !dynamic {
                let e = PgError::new(code::SYNTAX_ERROR, "query has no destination for result data");
                return Err(if out.select && !out.changes { e.with_hint("If you want to discard the results of a SELECT, use PERFORM instead.") } else { e });
            }
            return Ok(());
        };
        let Some(cols) = &out.columns else {
            return pg_err!(code::SYNTAX_ERROR, "INTO used with a command that cannot return data");
        };
        let desc = row_desc(cols);
        match out.rows.first() {
            None => {
                if strict {
                    return Err(detail(PgError::new("P0002", "query returned no rows"), self));
                }
                self.move_row(target, None, &desc)?;
            }
            Some(r) => {
                if out.rows.len() > 1 && (strict || (out.changes && !dynamic)) {
                    let e = detail(PgError::new("P0003", "query returned more than one row"), self);
                    return Err(if dynamic { e } else { e.with_hint("Make sure the query returns a single row, or use LIMIT 1.") });
                }
                if out.select && !dynamic {
                    self.rows = 1;
                }
                self.move_row(target, Some(r), &desc)?;
            }
        }
        Ok(())
    }

    // ------------------------------------------------------------------
    // Statements
    // ------------------------------------------------------------------

    fn statements(&mut self, list: &[Stmt]) -> PgResult<Rc_> {
        for s in list {
            let saved = (self.frame.line.get(), self.frame.at.get());
            self.frame.line.set(s.line);
            self.frame.at.set(s.name());
            crate::interrupt::check_for_interrupts()?;
            let rc = self.one(s)?;
            self.frame.line.set(saved.0);
            self.frame.at.set(saved.1);
            if rc != Rc_::Ok {
                return Ok(rc);
            }
        }
        Ok(Rc_::Ok)
    }

    /// Assign an expression's value
    fn assign_expr(&mut self, no: usize, x: &PExpr) -> PgResult<()> {
        let to = match (&self.c.vars[no], self.type_of(no)) {
            (Var::Var { .. }, VarType::Scalar(t)) => Some(t),
            _ => None,
        };
        let (v, t) = self.eval(x, to.as_ref())?;
        match to {
            Some(to) => {
                let v = self.assigned(x, v, &t, &to)?;
                self.assign(no, v, &to)
            }
            None => self.assign(no, v, &t),
        }
    }

    /// The conversion of an assignment is part of its query
    /// (transformPLAssignStmt): a constant fails when that is planned
    fn assigned(&self, x: &PExpr, v: Datum, from: &DataType, to: &DataType) -> PgResult<Datum> {
        self.cast(v, from, to).map_err(|e| {
            let constant = lock(&self.p.plans[x.id]).as_ref().is_some_and(|p| matches!(p.kind, PlanKind::Scalar { constant: true, .. }));
            match &x.parsed {
                // (the constraints of a domain are checked at run time)
                Parsed::Scalar(s) if x.mode == Mode::Assign && constant && !matches!(e.sqlstate, "23502" | "23514") => {
                    let e = if *from == DataType::Unknown && crate::analyze::is_input_error(&e) { crate::analyze::errpos(e, s.location()) } else { e };
                    self.sql_error(e, x)
                }
                _ => e,
            }
        })
    }

    fn block(&mut self, b: &Block) -> PgResult<Rc_> {
        let c = self.c.clone();
        let line = self.frame.line.get();
        for &i in &b.init {
            self.frame.text.set(Some("during statement block local variable initialization"));
            self.frame.line.set(c.lines[i]);
            match &c.vars[i] {
                Var::Var { default, ty, .. } => {
                    self.vals[i] = Val::Datum(Datum::Null);
                    if let Some(d) = default {
                        self.assign_expr(i, d)?;
                    } else if matches!(ty, PlType::Scalar(DataType::Domain(_))) {
                        // a domain may reject NULLs
                        self.assign(i, Datum::Null, &DataType::Unknown)?;
                    }
                }
                Var::Rec { default, .. } => {
                    self.vals[i] = Val::Rec(None);
                    if let Some(d) = default {
                        self.assign_expr(i, d)?;
                    } else {
                        self.check_record(i)?;
                    }
                }
                _ => {}
            }
        }
        self.frame.line.set(line);
        self.frame.text.set(None);
        let rc = match &b.exceptions {
            None => self.statements(&b.body)?,
            Some(h) => self.guarded(b, h)?,
        };
        Ok(match rc {
            Rc_::Exit(Some(l)) if b.label.as_ref() == Some(&l) => Rc_::Ok,
            rc => rc,
        })
    }

    /// A block with an EXCEPTION clause: a subtransaction
    fn guarded(&mut self, b: &Block, h: &Exceptions) -> PgResult<Rc_> {
        let at = (self.frame.line.get(), self.frame.at.get());
        let mark = self.storage.mark(self.txn);
        let deferred = lock(&self.shared.ri).deferred.len();
        let generation = self.shared.generation.load(Ordering::Relaxed);
        let settings = (self.info.settings.clone(), lock(&self.info.set_config).len());
        let cursors: Vec<String> = lock(&self.info.cursors).keys().cloned().collect();
        self.shared.guarded.fetch_add(1, Ordering::Relaxed);
        let r = self.statements(&b.body);
        self.shared.guarded.fetch_sub(1, Ordering::Relaxed);
        let e = match r {
            Ok(rc) => return Ok(rc),
            Err(e) => e,
        };
        // OTHERS leaves out cancellation and failed assertions
        // (what ends the session cannot be caught)
        if crate::interrupt::terminating() {
            return Err(e);
        }
        let matches = |c: &Option<String>| match c {
            None => !matches!(e.sqlstate, "57014" | "P0004"),
            // a class: 'xx000'
            Some(c) => *c == e.sqlstate || (c.ends_with("000") && c[..2] == e.sqlstate[..2]),
        };
        if restarts(&e, &self.info) {
            return Err(e);
        }
        // PostgreSQL gives each statement of a volatile function a snapshot
        // of its own. Here they share the client's statement's: what comes
        // next would not see the row in the way, so all of it runs again
        // with a newer one ("update, else insert" in a loop would not end)
        if self.control.is_none() && e.sqlstate == code::UNIQUE_VIOLATION && !e.is_raised() && self.txn.read_committed() && self.storage.met_newer(self.txn) {
            return Err(PgError::new(code::SERIALIZATION_FAILURE, "could not serialize access due to concurrent update"));
        }
        self.storage.rollback_subxact(self.txn, mark)?;
        lock(&self.shared.ri).deferred.truncate(deferred);
        if self.shared.generation.load(Ordering::Relaxed) != generation {
            self.cat = CatRef::Owned(self.db.catalog(self.txn, &self.info)?);
            if let CatRef::Owned(c) = &self.cat {
                *lock(&self.shared.catalog) = Some(c.clone());
            }
            self.shared.generation.fetch_add(1, Ordering::Relaxed);
            lock(&self.shared.bodies).clear();
            lock(&self.shared.programs).clear();
        }
        self.info.settings = settings.0;
        lock(&self.info.set_config).truncate(settings.1);
        lock(&self.info.cursors).retain(|n, _| cursors.contains(n));
        let Some((_, action)) = h.list.iter().find(|(c, _)| c.iter().any(matches)) else { return Err(e) };
        // the error as its context stack was, for the handler
        let mut full = e;
        full.context = Some(match full.context.take().filter(|c| !c.is_empty()) {
            Some(c) if full.extra.as_ref().is_some_and(|x| x.complete) => c,
            Some(c) => format!("{c}\n{}", context_stack()),
            None => context_stack(),
        });
        full.extra().complete = true;
        self.frame.text.set(None);
        self.frame.line.set(at.0);
        self.frame.at.set(at.1);
        self.vals[h.sqlstate] = Val::Datum(Datum::Text(full.sqlstate.to_string()));
        self.vals[h.sqlerrm] = Val::Datum(Datum::Text(full.message.clone()));
        let outer = self.error.replace(full);
        let rc = self.statements(action);
        self.error = outer;
        rc
    }

    /// LOOP_RC_PROCESSING(): Some to leave the loop with it
    fn after_body(rc: Rc_, label: &Option<String>) -> Option<Rc_> {
        match rc {
            Rc_::Ok | Rc_::Continue(None) => None,
            Rc_::Exit(None) => Some(Rc_::Ok),
            Rc_::Exit(l) if l == *label => Some(Rc_::Ok),
            Rc_::Continue(l) if l == *label => None,
            rc => Some(rc),
        }
    }

    fn one(&mut self, s: &Stmt) -> PgResult<Rc_> {
        match &s.kind {
            Kind::Block(b) => return self.block(b),
            Kind::Assign { var, path, expr } if path.is_empty() => {
                self.assign_expr(*var, expr).map_err(|e| if about_record(&e) && e.context.is_none() { self.sql_error(e, expr) } else { e })?;
            }
            Kind::Assign { var, path, expr } => self.assign_part(*var, path, expr)?,
            Kind::If { arms, otherwise } => {
                for (c, body) in arms {
                    if self.eval_bool(c)? == Some(true) {
                        return self.statements(body);
                    }
                }
                return self.statements(otherwise);
            }
            Kind::Case { test, arms, otherwise } => {
                if let Some((x, var)) = test {
                    let (v, t) = self.eval(x, None)?;
                    let t = if t == DataType::Unknown { DataType::Text } else { t };
                    self.retyped.insert(*var, t);
                    self.vals[*var] = Val::Datum(v);
                }
                for (c, body) in arms {
                    if self.eval_bool(c)? == Some(true) {
                        if let Some((_, var)) = test {
                            self.vals[*var] = Val::Datum(Datum::Null);
                        }
                        return self.statements(body);
                    }
                }
                let Some(o) = otherwise else {
                    return Err(PgError::new("20000", "case not found").with_hint("CASE statement is missing ELSE part."));
                };
                return self.statements(o);
            }
            Kind::Loop { label, body } => loop {
                crate::interrupt::check_for_interrupts()?;
                if let Some(rc) = Self::after_body(self.statements(body)?, label) {
                    return Ok(rc);
                }
            },
            Kind::While { label, cond, body } => {
                while self.eval_bool(cond)? == Some(true) {
                    if let Some(rc) = Self::after_body(self.statements(body)?, label) {
                        return Ok(rc);
                    }
                }
            }
            Kind::ForInt { label, var, lower, upper, step, reverse, body } => {
                let null = |w: &str| PgError::new(code::NULL_VALUE_NOT_ALLOWED, format!("{w} of FOR loop cannot be null"));
                let mut i = self.eval_int(lower)?.ok_or_else(|| null("lower bound"))?;
                let end = self.eval_int(upper)?.ok_or_else(|| null("upper bound"))?;
                let by = match step {
                    None => 1,
                    Some(s) => {
                        let v = self.eval_int(s)?.ok_or_else(|| null("BY value"))?;
                        if v <= 0 {
                            return pg_err!(code::INVALID_PARAMETER_VALUE, "BY value of FOR loop must be greater than zero");
                        }
                        v
                    }
                };
                let mut found = false;
                let mut result = Rc_::Ok;
                while if *reverse { i >= end } else { i <= end } {
                    found = true;
                    self.vals[*var] = Val::Datum(Datum::Int4(i));
                    if let Some(rc) = Self::after_body(self.statements(body)?, label) {
                        result = rc;
                        break;
                    }
                    let Some(n) = (if *reverse { i.checked_sub(by) } else { i.checked_add(by) }) else { break };
                    i = n;
                }
                self.found(found);
                return Ok(result);
            }
            Kind::ForQuery { label, target, query, body } => {
                // it is a cursor in PostgreSQL
                self.info.portals.fetch_add(1, Ordering::Relaxed);
                let mut broken = None;
                let out = self.sql_rows(query, Some((&mut broken, true)))?;
                let reads = out.select && !out.changes;
                let Some(cols) = out.columns else {
                    return pg_err!(code::FEATURE_NOT_SUPPORTED, "cannot open {} query as cursor", command_of(query));
                };
                return self.loop_pinned(reads, broken, label, *target, out.rows, &row_desc(&cols), body, None);
            }
            Kind::ForDynamic { label, target, query, params, body } => {
                self.info.portals.fetch_add(1, Ordering::Relaxed);
                let (out, _) = self.dynamic(query, params, false)?;
                let reads = out.select && !out.changes;
                let Some(cols) = out.columns else {
                    return pg_err!("42P11", "cannot open this query as cursor");
                };
                return self.loop_pinned(reads, None, label, *target, out.rows, &row_desc(&cols), body, None);
            }
            Kind::ForCursor { label, target, cursor, args, body } => {
                let was = self.fetch(*cursor)?;
                let mut broken = None;
                let name = self.open(*cursor, &OpenQuery::Bound(args.clone()), Some((&mut broken, false)))?;
                let (rows, desc) = {
                    let mut c = lock(&self.info.cursors);
                    let c = c.get_mut(&name).expect("just opened");
                    c.pinned = true;
                    let rows = (0..c.rows.len()).map(|i| c.rows.get(i).cloned()).collect::<PgResult<Vec<Row>>>()?;
                    (rows, row_desc(&c.columns))
                };
                let rc = self.loop_pinned(true, broken, label, *target, rows, &desc, body, Some(&name))?;
                lock(&self.info.cursors).remove(&name);
                if was.is_null() {
                    self.vals[*cursor] = Val::Datum(Datum::Null);
                }
                return Ok(rc);
            }
            Kind::ForEach { label, var, slice, expr, body } => {
                let (v, t) = self.eval(expr, None)?;
                if v.is_null() {
                    return pg_err!(code::NULL_VALUE_NOT_ALLOWED, "FOREACH expression must not be null");
                }
                let (DataType::Array(elem), Datum::Array(a)) = (&t, &v) else {
                    return pg_err!(code::DATATYPE_MISMATCH, "FOREACH expression must yield an array, not type {}", t.name());
                };
                let dims = a.ndim() as i64;
                if *slice > dims {
                    return pg_err!(code::ARRAY_SUBSCRIPT_ERROR, "slice dimension ({slice}) is out of the valid range 0..{dims}");
                }
                let is_array = matches!(self.type_of(*var), VarType::Scalar(DataType::Array(_)));
                if *slice > 0 && !is_array {
                    return pg_err!(code::DATATYPE_MISMATCH, "FOREACH ... SLICE loop variable must be of an array type");
                }
                if *slice == 0 && is_array {
                    return pg_err!(code::DATATYPE_MISMATCH, "FOREACH loop variable must not be of an array type");
                }
                let items: Vec<Datum> = a.slices(*slice as usize);
                let ty = if *slice > 0 { t.clone() } else { (**elem).clone() };
                let mut result = Rc_::Ok;
                let mut found = false;
                for d in items {
                    found = true;
                    self.assign(*var, d, &ty)?;
                    if let Some(rc) = Self::after_body(self.statements(body)?, label) {
                        result = rc;
                        break;
                    }
                }
                self.found(found);
                return Ok(result);
            }
            Kind::Exit { is_exit, label, cond } => {
                if let Some(c) = cond
                    && self.eval_bool(c)? != Some(true)
                {
                    return Ok(Rc_::Ok);
                }
                return Ok(if *is_exit { Rc_::Exit(label.clone()) } else { Rc_::Continue(label.clone()) });
            }
            Kind::Return { expr, var } => {
                if self.retset {
                    return Ok(Rc_::Return);
                }
                match expr {
                    None => self.return_var(*var)?,
                    Some(x) => {
                        // (a domain's constraints are checked when the function ends)
                        let to = self.ret.as_ref().filter(|r| r.1.is_none() && !crate::pgtype::has_domain(&r.0)).map(|r| r.0.clone());
                        let (v, t) = self.eval(x, to.as_ref())?;
                        self.returned(v, &t)?;
                    }
                }
                return Ok(Rc_::Return);
            }
            Kind::ReturnNext { expr, var } => {
                let (ty, cols) = self.ret.clone().unwrap_or((DataType::Void, None));
                let (v, t) = match (expr, var) {
                    (None, Some(i)) => {
                        let t = match self.type_of(*i) {
                            VarType::Scalar(t) => t,
                            _ => DataType::Record,
                        };
                        if let (Var::Rec { name, .. }, Val::Rec(None)) = (&self.c.vars[*i], &self.vals[*i]) {
                            match self.type_of(*i) {
                                VarType::Rec(Some(d)) => (RecordVal::datum(vec![Datum::Null; d.len()], d), t),
                                _ => return Err(not_assigned(name)),
                            }
                        } else {
                            (self.fetch(*i)?, t)
                        }
                    }
                    (Some(x), _) => self.eval(x, cols.is_none().then_some(&ty))?,
                    _ => return pg_err!(code::SYNTAX_ERROR, "RETURN NEXT must have a parameter"),
                };
                let what = if var.is_some() && self.c.out.is_none() { "wrong record type supplied in RETURN NEXT" } else { "returned record type does not match expected record type" };
                let d = match (cols, v) {
                    (Some(want), Datum::Record(r)) => returned_row(self.convert(&r, &want, what)?, &ty),
                    (Some(want), Datum::Null) => returned_row(RecordVal::datum(vec![Datum::Null; want.len()], want), &ty),
                    (Some(_), _) if var.is_some() => return pg_err!(code::DATATYPE_MISMATCH, "wrong result type supplied in RETURN NEXT"),
                    (Some(_), _) => return pg_err!(code::DATATYPE_MISMATCH, "cannot return non-composite value from function returning composite type"),
                    (None, v) => self.cast(v, &t, &ty)?,
                };
                self.set.push(d);
            }
            Kind::ReturnQuery { query, dynamic } => {
                let (out, text) = match (query, dynamic) {
                    (Some(q), _) => (self.sql(q)?, String::new()),
                    (_, Some((q, p))) => self.dynamic(q, p, false)?,
                    _ => unreachable!(),
                };
                let Some(cols) = &out.columns else {
                    let none = |what: &str| PgError::new(code::SYNTAX_ERROR, format!("{what} query does not return tuples"));
                    return Err(match query {
                        Some(q) => self.sql_error(none(command_of(q)), q),
                        None => none(out.command).with_context(format!("SQL statement \"{text}\"")),
                    });
                };
                let have = row_desc(cols);
                let (ty, want) = self.ret.clone().unwrap_or((DataType::Void, None));
                let single = want.is_none();
                let row_ty = ty.clone();
                let want = want.unwrap_or_else(|| Arc::new(vec![(self.p.signature.split('(').next().unwrap_or("").to_string(), ty)]));
                let probe = Arc::new(RecordVal::new(vec![Datum::Null; have.len()], have.clone()));
                // unknown literals are text
                self.convert(&probe, &want, "structure of query does not match function result type")?;
                let n = out.rows.len();
                for mut r in out.rows {
                    self.set.push(if single { r.swap_remove(0) } else { returned_row(RecordVal::datum(r, want.clone()), &row_ty) });
                }
                self.rows = n as u64;
                self.found(n > 0);
            }
            Kind::Raise { .. } => self.raise(&s.kind)?,
            Kind::Assert { cond, message } => {
                if self.info.settings.get("plpgsql.check_asserts").is_some_and(|v| matches!(v.as_str(), "off" | "false" | "0")) {
                    return Ok(Rc_::Ok);
                }
                if self.eval_bool(cond)? != Some(true) {
                    let m = match message {
                        Some(m) => self.eval_text(m)?,
                        None => None,
                    };
                    let mut e = PgError::new("P0004", m.unwrap_or_else(|| "assertion failed".into()));
                    e.extra().raised = true;
                    return Err(e);
                }
            }
            Kind::Perform(q) => {
                let out = self.sql(q)?;
                let n = out.processed.unwrap_or(0);
                self.rows = n;
                self.found(n > 0);
            }
            Kind::Sql { query, into, strict } => {
                let out = self.sql(query)?;
                if out.processed.is_none() && into.is_none() && out.columns.is_none() {
                    self.rows = 0;
                    return Ok(Rc_::Ok);
                }
                self.finish_sql(out, *into, *strict, false, |x| x.used_values(query))?;
            }
            Kind::Execute { query, into, strict, params } => {
                let (out, _) = self.dynamic(query, params, true)?;
                self.finish_sql(out, *into, *strict, true, |x| {
                    let vals: Vec<String> = params.iter().enumerate().filter_map(|(i, p)| x.eval(p, None).ok().map(|v| format!("${} = {}", i + 1, shown(&v.0)))).collect();
                    (!vals.is_empty()).then(|| vals.join(", "))
                })?;
            }
            Kind::Call(x, _) => self.call_stmt(x)?,
            Kind::GetDiag { stacked, items } => self.diagnostics(*stacked, items)?,
            Kind::Open { cursor, query } => drop(self.open(*cursor, query, None)?),
            Kind::Fetch { cursor, dir, count, target, is_move } => self.fetch_stmt(*cursor, dir, count.as_ref(), *target, *is_move)?,
            Kind::Close(c) => {
                let name = self.cursor_name(*c)?;
                if lock(&self.info.cursors).remove(&name).is_none() {
                    return pg_err!("34000", "cursor \"{name}\" does not exist");
                }
            }
            Kind::Transaction { commit, chain } => self.end_transaction(*commit, *chain)?,
        }
        Ok(Rc_::Ok)
    }

    /// The variables a query uses and their values (format_expr_params)
    fn used_values(&self, x: &PExpr) -> Option<String> {
        let p = lock(&self.p.plans[x.id]).clone()?;
        // in the order of their declaration; fields get their number when
        // an expression first names them
        let mut used: Vec<&Ref> = p.used.iter().map(|(r, _)| r).collect();
        used.sort_by_key(|r| match r {
            Ref::Var(i) => *i,
            Ref::Field(..) => usize::MAX,
        });
        let list: Vec<String> = used
            .into_iter()
            .filter_map(|r| {
                let name = match r {
                    Ref::Var(i) => var_name(&self.c.vars[*i]).to_string(),
                    Ref::Field(_, n) => n.to_string(),
                };
                Some(format!("{name} = {}", shown(&self.value(r).ok()?)))
            })
            .collect();
        (!list.is_empty()).then(|| list.join(", "))
    }

    /// `reads`: over the rows of a SELECT, which are kept when the
    /// transaction ends. `broken`: the error that comes after the rows, or
    /// when all have to be fetched as the transaction ends
    #[allow(clippy::too_many_arguments)]
    fn loop_pinned(&mut self, reads: bool, broken: Option<PgError>, label: &Option<String>, target: usize, rows: Vec<Row>, desc: &RowDesc, body: &[Stmt], cursor: Option<&str>) -> PgResult<Rc_> {
        self.shared.writing_loops.fetch_add(!reads as usize, Ordering::Relaxed);
        let fails = broken.is_some();
        lock(&self.shared.broken).extend(broken);
        let (n, mut done) = (rows.len(), 0);
        let r = self.loop_rows(label, target, rows, desc, body, &mut done, cursor);
        self.shared.writing_loops.fetch_sub(!reads as usize, Ordering::Relaxed);
        match fails.then(|| lock(&self.shared.broken).pop()).flatten() {
            Some(e) if r.is_ok() && done == n => Err(e),
            _ => r,
        }
    }

    /// `done`: how many rows it has got through without leaving the loop;
    /// `cursor`: whose rows they are
    #[allow(clippy::too_many_arguments)]
    fn loop_rows(&mut self, label: &Option<String>, target: usize, rows: Vec<Row>, desc: &RowDesc, body: &[Stmt], done: &mut usize, cursor: Option<&str>) -> PgResult<Rc_> {
        let found = !rows.is_empty();
        if !found {
            // the variable is a row of NULLs
            self.move_row(target, None, desc)?;
        }
        let mut result = Rc_::Ok;
        for (i, r) in rows.iter().enumerate() {
            if let Some(name) = cursor
                && let Some(c) = lock(&self.info.cursors).get_mut(name)
            {
                c.pos = i + 1;
            }
            self.move_row(target, Some(r), desc)?;
            if let Some(rc) = Self::after_body(self.statements(body)?, label) {
                result = rc;
                break;
            }
            *done += 1;
        }
        self.found(found);
        Ok(result)
    }

    fn returned(&mut self, v: Datum, t: &DataType) -> PgResult<()> {
        let Some((ty, cols)) = self.ret.clone() else {
            self.retval = Some(Datum::Text(String::new()));
            return Ok(());
        };
        if matches!(ty, DataType::Record | DataType::Composite(_)) {
            if !matches!(v, Datum::Null | Datum::Record(_)) {
                return pg_err!(code::DATATYPE_MISMATCH, "cannot return non-composite value from function returning composite type");
            }
            let _ = cols;
            self.retval = Some(v);
            return Ok(());
        }
        let text = self.frame.text.replace(Some("while casting return value to function's return type"));
        let line = self.frame.line.replace(0);
        let v = self.cast(v, t, &ty)?;
        self.frame.text.set(text);
        self.frame.line.set(line);
        self.retval = Some(v);
        Ok(())
    }

    fn return_var(&mut self, var: Option<usize>) -> PgResult<()> {
        let Some(i) = var else {
            self.retval = None;
            return Ok(());
        };
        let v = self.fetch(i)?;
        let t = match self.type_of(i) {
            VarType::Scalar(t) => t,
            _ => DataType::Record,
        };
        // a procedure's single INOUT parameter is a row too
        self.returned(v, &t)
    }

    /// x[i] := ..., x.f[i] := ...
    /// The value `old` with that of `expr` at the end of the path
    fn store_part(&mut self, old: Datum, ty: &DataType, path: &[Step], expr: &PExpr, name: &str) -> PgResult<Datum> {
        let base = crate::pgtype::base_type(ty);
        let at = |e: PgError| to_query(PgError { position: Some(1), ..e }, &expr.text, 0);
        let new = match path {
            [] => {
                let (v, t) = self.eval(expr, Some(ty))?;
                return self.assigned(expr, v, &t, ty);
            }
            [Step::Field(f), rest @ ..] => {
                let DataType::Composite(typ) = base else {
                    return Err(at(PgError::new(code::DATATYPE_MISMATCH, format!("cannot assign to field \"{f}\" of column \"{name}\" because its type {} is not a composite type", ty.name()))));
                };
                let desc = crate::pgtype::row_desc(typ).unwrap_or_default();
                let Some(i) = desc.iter().position(|c| c.0 == *f) else {
                    return Err(at(PgError::new(code::UNDEFINED_COLUMN, format!("cannot assign to field \"{f}\" of column \"{name}\" because there is no such column in data type {}", ty.name()))));
                };
                let mut vals = match old {
                    Datum::Record(r) => r.vals.clone(),
                    _ => vec![Datum::Null; desc.len()],
                };
                let part = std::mem::replace(&mut vals[i], Datum::Null);
                vals[i] = self.store_part(part, &desc[i].1, rest, expr, f)?;
                RecordVal::of_type(vals, typ)
            }
            [Step::Index(subs), rest @ ..] => {
                let DataType::Array(elem) = &base else {
                    return Err(at(PgError::new(code::DATATYPE_MISMATCH, format!("cannot subscript type {} because it does not support subscripting", ty.name()))));
                };
                let (shape, bounds) = self.subscripts(subs)?;
                let part_ty = if shape.slice { base.clone() } else { (**elem).clone() };
                let mut args = vec![old];
                args.extend(bounds.iter().cloned());
                let part = if rest.is_empty() { Datum::Null } else { arrays::fetch(shape, &args)? };
                let v = self.store_part(part, &part_ty, rest, expr, name)?;
                args.insert(1, v);
                arrays::store(shape, &args, elem.oid())?
            }
        };
        if *ty == base { Ok(new) } else { self.cast(new, &base, ty) }
    }

    /// The subscripts of an assignment (array_subscript_transform())
    fn subscripts(&mut self, subs: &[Sub<PExpr>]) -> PgResult<(arrays::Shape, Vec<Datum>)> {
        if subs.len() > arrays::MAXDIM {
            return pg_err!(code::PROGRAM_LIMIT_EXCEEDED, "number of array dimensions ({}) exceeds the maximum allowed ({})", subs.len(), arrays::MAXDIM);
        }
        let slice = subs.iter().any(|s| s.slice);
        let mut shape = arrays::Shape { n: subs.len() as u8, slice, lower: 0, upper: 0 };
        let (mut lower, mut upper) = (vec![], vec![]);
        for (k, s) in subs.iter().enumerate() {
            let mut int = |e: &PExpr| Ok::<_, PgError>(self.eval_int(e)?.map_or(Datum::Null, Datum::Int4));
            let l = match &s.lower {
                Some(e) => Some(int(e)?),
                None if slice && !s.slice => Some(Datum::Int4(1)),
                None => None,
            };
            let u = s.upper.as_ref().map(&mut int).transpose()?;
            shape.lower |= (l.is_some() as u8) << k;
            shape.upper |= (u.is_some() as u8) << k;
            lower.extend(l);
            upper.extend(u);
        }
        lower.extend(upper);
        Ok((shape, lower))
    }

    fn assign_part(&mut self, var: usize, path: &[Step], expr: &PExpr) -> PgResult<()> {
        let ty = match self.type_of(var) {
            VarType::Scalar(t) => t,
            _ => {
                let e = PgError::new(code::DATATYPE_MISMATCH, "cannot subscript type record because it does not support subscripting");
                return Err(self.sql_error(e, expr));
            }
        };
        // one element
        let one: Option<Vec<&PExpr>> = match path {
            [Step::Index(s)] if s.len() <= arrays::MAXDIM && !s.iter().any(|s| s.slice) => s.iter().map(|s| s.upper.as_ref()).collect(),
            _ => None,
        };
        let (Some(at), Var::Var { .. }, DataType::Array(elem)) = (one, &self.c.vars[var], &ty) else {
            let old = self.fetch(var)?;
            let name = match &self.c.vars[var] {
                Var::Field { rec, .. } => var_name(&self.c.vars[*rec]).to_string(),
                v => var_name(v).to_string(),
            };
            let new = self.store_part(old, &ty, path, expr, &name)?;
            return self.assign(var, new, &ty);
        };
        let elem = elem.clone();
        let at = at.into_iter().map(|i| self.eval_int(i)).collect::<PgResult<Option<Vec<i32>>>>();
        let at = at?;
        let (v, t) = self.eval(expr, Some(&elem))?;
        let v = self.assigned(expr, v, &t, &elem)?;
        let Some(at) = at else {
            return pg_err!(code::NULL_VALUE_NOT_ALLOWED, "array subscript in assignment must not be null");
        };
        // the variable's own array changes: no copy for each element
        let old = match &mut self.vals[var] {
            Val::Datum(d) => std::mem::replace(d, Datum::Null),
            _ => Datum::Null,
        };
        let was = !old.is_null();
        let mut a = match old {
            Datum::Array(a) => a,
            _ => Arc::new(ArrayVal { lower: at[0], items: vec![], elem_oid: elem.oid(), vector: false, dims: None }),
        };
        // array_set_element_expanded(): several subscripts do not make what a
        // variable holds when it is empty, unlike a NULL
        let r = if at.len() > 1 && was && a.items.is_empty() && !a.vector { pg_err!("2202E", "array subscript out of range") } else { arrays::set_element(&mut a, &at, v) };
        self.vals[var] = Val::Datum(Datum::Array(a));
        r
    }

    fn raise(&mut self, k: &Kind) -> PgResult<()> {
        let Kind::Raise { level, condition, message, params, options, bare } = k else { unreachable!() };
        if *bare {
            return match &self.error {
                Some(e) => Err(e.clone()),
                None => pg_err!("0Z002", "RAISE without parameters cannot be used outside an exception handler"),
            };
        }
        let mut sqlstate: Option<String> = None;
        let mut condname = None;
        if let Some(c) = condition {
            sqlstate = Some(if is_sqlstate(c) { c.clone() } else { conditions(c)?[0].clone() });
            condname = Some(c.clone());
        }
        let mut msg = None;
        if let Some(m) = message {
            let mut out = String::new();
            let mut it = m.chars().peekable();
            let mut next = params.iter();
            while let Some(c) = it.next() {
                if c != '%' {
                    out.push(c);
                } else if it.peek() == Some(&'%') {
                    it.next();
                    out.push('%');
                } else if let Some(p) = next.next() {
                    out.push_str(&self.eval_text(p)?.unwrap_or_else(|| "<NULL>".into()));
                }
            }
            msg = Some(out);
        }
        let mut given: HashMap<&'static str, String> = HashMap::new();
        for (o, x) in options {
            let Some(v) = self.eval_text(x)? else {
                return pg_err!(code::NULL_VALUE_NOT_ALLOWED, "RAISE statement option cannot be null");
            };
            let twice = match *o {
                "ERRCODE" => sqlstate.is_some(),
                "MESSAGE" => msg.is_some(),
                o => given.contains_key(o),
            };
            if twice {
                return pg_err!(code::SYNTAX_ERROR, "RAISE option already specified: {o}");
            }
            match *o {
                "ERRCODE" => {
                    sqlstate = Some(if is_sqlstate(&v) { v.clone() } else { conditions(&v)?[0].clone() });
                    condname = Some(v);
                }
                "MESSAGE" => msg = Some(v),
                o => drop(given.insert(o, v)),
            }
        }
        let error = *level == "ERROR";
        if sqlstate.is_none() && error {
            sqlstate = Some("P0001".into());
        }
        let text = msg.or(condname).unwrap_or_else(|| sqlstate.clone().unwrap_or_else(|| "00000".into()));
        let mut e = PgError::new(intern_sqlstate(sqlstate.as_deref().unwrap_or(if *level == "WARNING" { "01000" } else { "00000" })), text);
        e.detail = given.remove("DETAIL");
        e.hint = given.remove("HINT");
        if error {
            let x = e.extra();
            x.raised = true;
            x.names = ["SCHEMA", "TABLE", "COLUMN", "DATATYPE", "CONSTRAINT"].map(|n| given.remove(n));
            return Err(e);
        }
        let ctx = context_stack();
        let severity = if *level == "DEBUG" { "DEBUG" } else { level };
        if crate::engine::client_wants(&self.info.settings, severity) {
            lock(&self.shared.notices).push((severity, notice_text(&e.message, e.detail.as_deref(), e.hint.as_deref(), e.sqlstate, Some(&ctx))));
        }
        Ok(())
    }

    fn diagnostics(&mut self, stacked: bool, items: &[(Diag, usize)]) -> PgResult<()> {
        if stacked && self.error.is_none() {
            return pg_err!("0Z002", "GET STACKED DIAGNOSTICS cannot be used outside an exception handler");
        }
        let e = self.error.clone();
        let name = |i: usize| e.as_ref().and_then(|e| e.extra.as_ref()?.names[i].clone()).unwrap_or_default();
        for (d, var) in items {
            let text = match d {
                Diag::RowCount => {
                    self.assign(*var, Datum::Int8(self.rows as i64), &DataType::Int8)?;
                    continue;
                }
                Diag::RoutineOid => {
                    self.assign(*var, Datum::Oid(self.oid), &DataType::Oid)?;
                    continue;
                }
                Diag::Context => context_stack(),
                Diag::ErrorContext => e.as_ref().and_then(|e| e.context.clone()).unwrap_or_default(),
                Diag::ErrorDetail => e.as_ref().and_then(|e| e.detail.clone()).unwrap_or_default(),
                Diag::ErrorHint => e.as_ref().and_then(|e| e.hint.clone()).unwrap_or_default(),
                Diag::Sqlstate => e.as_ref().map(|e| e.sqlstate.to_string()).unwrap_or_default(),
                Diag::Message => e.as_ref().map(|e| e.message.clone()).unwrap_or_default(),
                Diag::Schema => name(0),
                Diag::Table => name(1),
                Diag::Column => name(2),
                Diag::Datatype => name(3),
                Diag::Constraint => name(4),
            };
            self.assign(*var, Datum::Text(text), &DataType::Text)?;
        }
        Ok(())
    }

    /// CALL: the results go to the variables given for the output
    /// parameters (make_callstmt_target)
    fn call_stmt(&mut self, x: &PExpr) -> PgResult<()> {
        self.rows = 0;
        let Parsed::Sql(Statement::Call(e)) = &x.parsed else {
            // DO
            return self.sql(x).map(|_| ());
        };
        let Expr::Func { args, .. } = &**e else { return Ok(()) };
        let f = self.called_procedure(x, e)?;
        let mut targets = vec![];
        for (i, p) in f.params.iter().enumerate() {
            if !p.is_output() {
                continue;
            }
            let arg = args.iter().find(|a| matches!(a, Expr::NamedArg { name, .. } if *name == p.name)).or_else(|| args.get(i).filter(|a| !matches!(a, Expr::NamedArg { .. })));
            let arg = match arg {
                Some(Expr::NamedArg { arg, .. }) => Some(&**arg),
                a => a,
            };
            let get = |parts: &[String]| {
                let g = |i: usize| parts.get(i).map(String::as_str);
                let (k, used) = ns_lookup(&self.c.ns, x.ns, false, &parts[0], g(1), g(2))?;
                let no = self.c.ns[k].no;
                if used == parts.len() {
                    return Some(no);
                }
                self.c.vars.iter().position(|v| matches!(v, Var::Field { rec, name } if *rec == no && *name == parts[used]))
            };
            let var = match arg {
                Some(Expr::ColumnRef(parts, _)) => get(parts),
                Some(Expr::Param(n, _)) => get(&[format!("${n}")]),
                _ => None,
            };
            let Some(var) = var else {
                let what = if p.name.is_empty() { format!("procedure parameter {}", i + 1) } else { format!("procedure parameter \"{}\"", p.name) };
                return pg_err!(code::SYNTAX_ERROR, "{what} is an output parameter but corresponding argument is not writable");
            };
            if let Var::Var { name, constant: true, .. } | Var::Rec { name, constant: true, .. } = &self.c.vars[var] {
                return pg_err!("22005", "variable \"{name}\" is declared CONSTANT");
            }
            targets.push(var);
        }
        let out = self.sql(x)?;
        self.rows = 0;
        if let (Some(r), Some(cols)) = (out.rows.first(), &out.columns) {
            for ((var, v), c) in targets.into_iter().zip(r).zip(cols) {
                self.assign(var, v.clone(), &c.ty)?;
            }
        }
        Ok(())
    }

    fn called_procedure(&self, x: &PExpr, e: &Expr) -> PgResult<Arc<crate::functions::Function>> {
        let info = self.scoped(self.scope(x.ns));
        let mut b = Binder::new(&self.cat, &info, &[]);
        Ok(b.bind_call(e).map_err(|e| self.sql_error(e, x))?.0.func.clone())
    }

    // ------------------------------------------------------------------
    // Cursors
    // ------------------------------------------------------------------

    fn cursor_name(&self, no: usize) -> PgResult<String> {
        match self.fetch(no)? {
            Datum::Null => pg_err!(code::NULL_VALUE_NOT_ALLOWED, "cursor variable \"{}\" is null", var_name(&self.c.vars[no])),
            d => Ok(d.to_text().unwrap_or_default()),
        }
    }

    fn open(&mut self, no: usize, q: &OpenQuery, broken: Option<(&mut Option<PgError>, bool)>) -> PgResult<String> {
        let given = self.fetch(no)?.to_text();
        if let Some(n) = &given
            && lock(&self.info.cursors).contains_key(n)
        {
            return pg_err!("42P03", "cursor \"{n}\" already in use");
        }
        let c = self.c.clone();
        let mut text = String::new();
        self.places.take();
        let out = match q {
            OpenQuery::Bound(args) => {
                let Var::Var { cursor: Some(def), .. } = &c.vars[no] else { return pg_err!(code::INTERNAL_ERROR, "not a bound cursor") };
                match (args, &def.args) {
                    (Some(a), Some(vars)) => {
                        let (r, desc) = self.eval_row(a)?;
                        for (i, v) in vars.iter().enumerate() {
                            self.assign(*v, r.get(i).cloned().unwrap_or(Datum::Null), &desc[i].1)?;
                        }
                    }
                    (Some(_), None) => return pg_err!(code::SYNTAX_ERROR, "arguments given for cursor without arguments"),
                    (None, Some(_)) => return pg_err!(code::SYNTAX_ERROR, "arguments required for cursor"),
                    _ => {}
                }
                text.clone_from(&def.query.text);
                self.opening.set(true);
                let r = self.sql_rows(&def.query, broken);
                self.opening.set(false);
                r?
            }
            OpenQuery::Static(x) => {
                text.clone_from(&x.text);
                self.opening.set(true);
                let r = self.sql(x);
                self.opening.set(false);
                r?
            }
            OpenQuery::Dynamic(x, params) => {
                self.opening.set(true);
                let r = self.dynamic(x, params, false);
                self.opening.set(false);
                let r = r?;
                text = r.1;
                r.0
            }
        };
        let Some(columns) = out.columns else {
            return pg_err!("42P11", "cannot open this query as cursor");
        };
        // (a loop over rows before an error has fewer than were looked at)
        let places = self.places.take();
        let name = given.clone().unwrap_or_else(|| format!("<unnamed portal {}>", self.info.portals.fetch_add(1, Ordering::Relaxed) + 1));
        lock(&self.info.cursors).insert(name.clone(), Cursor { columns, rows: crate::spill::Store::of(out.rows), pos: 0, hold: false, in_txn: true, binary: false, scroll: true, forward: false, text: text.trim().into(), created: crate::datetime::ctx().stmt_start, pinned: false, places });
        if given.is_none() {
            if let Var::Var { name, constant: true, .. } = &c.vars[no] {
                return pg_err!("22005", "variable \"{name}\" is declared CONSTANT");
            }
            self.vals[no] = Val::Datum(Datum::Text(name.clone()));
        }
        Ok(name)
    }

    fn fetch_stmt(&mut self, cursor: usize, dir: &FetchDir, count: Option<&PExpr>, target: Option<usize>, is_move: bool) -> PgResult<()> {
        let name = self.cursor_name(cursor)?;
        let missing = || PgError::new("34000", format!("cursor \"{name}\" does not exist"));
        if !lock(&self.info.cursors).contains_key(&name) {
            return Err(missing());
        }
        let mut dir = dir.clone();
        if let Some(x) = count {
            let Some(n) = self.eval_int(x)? else {
                return pg_err!(code::NULL_VALUE_NOT_ALLOWED, "relative or absolute cursor position is null");
            };
            let n = n as i64;
            dir = match dir {
                FetchDir::Forward(_) => FetchDir::Forward(Some(n)),
                FetchDir::Backward(_) => FetchDir::Backward(Some(n)),
                FetchDir::Absolute(_) => FetchDir::Absolute(n),
                FetchDir::Relative(_) => FetchDir::Relative(n),
            };
        }
        let (rows, desc) = {
            let mut all = lock(&self.info.cursors);
            let c = all.get_mut(&name).ok_or_else(missing)?;
            let mut rows = Vec::new();
            c.fetch(&dir, &mut |r| {
                rows.push(r.clone());
                Ok(())
            })?;
            (rows, row_desc(&c.columns))
        };
        let n = rows.len();
        if !is_move && let Some(t) = target {
            self.move_row(t, rows.first(), &desc)?;
        }
        self.rows = n as u64;
        self.found(n > 0);
        Ok(())
    }
}

fn shown(d: &Datum) -> String {
    match d.to_text() {
        None => "NULL".into(),
        Some(s) => format!("'{}'", s.replace('\'', "''")),
    }
}

fn is_mode(name: &str) -> bool {
    crate::engine::TXN_SETTINGS.contains(&name.to_lowercase().as_str())
}

fn command_of(x: &PExpr) -> &'static str {
    match &x.parsed {
        Parsed::Sql(s) => crate::engine::command_name(s),
        _ => "SELECT",
    }
}

fn row_desc(cols: &[OutputColumn]) -> RowDesc {
    // unknown literals are text in a result
    Arc::new(cols.iter().map(|c| (c.name.clone(), if c.ty == DataType::Unknown { DataType::Text } else { c.ty.clone() })).collect())
}

fn sql_context(x: &PExpr) -> String {
    let what = match x.mode {
        Mode::Statement => "SQL statement",
        Mode::Expr => "PL/pgSQL expression",
        Mode::Assign => "PL/pgSQL assignment",
    };
    format!("{what} \"{}\"", x.text)
}

/// The result of a statement that DO or CALL is
pub fn done(tag: &str) -> ExecResult {
    ExecResult::command(tag)
}
