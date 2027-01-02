//! Parse analysis + planning: turns the raw parse tree into a typed plan.
//! Corresponds to src/backend/parser/analyze.c, parse_expr.c, parse_func.c,
//! parse_agg.c, parse_coerce.c, parse_clause.c and parse_target.c, with a
//! deliberately simple planner folded in (seq scans, nested loops, sort/hash-free
//! aggregation) until the real optimizer is ported.
//!
//! Portions Copyright (c) 1996-2026, PostgreSQL Global Development Group
//! Portions Copyright (c) 1994, Regents of the University of California

use crate::names;
use crate::ast::{self, Expr, FromItem, JoinKind, Literal, Loc, SelectItem, SelectStmt, SetOp, WaitPolicy};
use crate::catalog::{Catalog, Table};
use crate::error::{PgError, PgResult, code};
use crate::pg_err;
use crate::datetime_ops::DtOp;
use crate::plan::*;
use crate::numeric::Numeric;
use crate::types::{DataType, Datum, can_coerce};
use crate::pgcat;
use crate::storage::LockStrength;

#[derive(Debug, Clone)]
struct ScopeCol {
    name: String,
    ty: DataType,
    /// hidden from unqualified lookup and `*` (right side of JOIN USING)
    hidden: bool,
    attnum: Option<i16>,
    /// where it is not the type's
    collation: crate::collate::State,
}

#[derive(Debug, Clone)]
struct RangeEntry {
    alias: String,
    table_oid: Option<u32>,
    cols: Vec<ScopeCol>,
    offset: usize,
    /// a function returning a scalar: its whole row is the value itself
    scalar: bool,
    /// on the nullable side of an outer join
    nullable: bool,
    /// the tables of this item whose rows are locked, with the places of
    /// their keys counted from `offset`
    marks: Vec<RowMark>,
    /// the composite type of a function's rows (0: none)
    row_type: u32,
    /// its place in Binder::needs
    perm: Option<usize>,
    /// a table that others inherit from: the place of the tableoid, counted
    /// from `offset`. usize::MAX: of the target of a statement
    oid_col: Option<usize>,
    /// what ctid is made of: the place of the row's key, counted from
    /// `offset`, or of its only column. usize::MAX: of a statement's target
    ctid: Option<usize>,
    /// the left side of a RIGHT or FULL join, for the right one
    bad_join: bool,
    /// a join's alias: how far before each column the one is that it is
    back: Vec<usize>,
    /// and its place in Trace::joins
    traced: Option<usize>,
}

/// The row locks a query level is asked for from above, for all its tables
#[derive(Debug, Clone, Copy)]
struct PushedLock {
    strength: LockStrength,
    wait: WaitPolicy,
    /// a query that PostgreSQL would pull up into the one that reads it: its
    /// rows are locked there, as those columns that follow its own
    up: bool,
}

impl RangeEntry {
    /// What EXPLAIN needs to know of a scan
    fn rel(&self, name: &str) -> std::sync::Arc<Rel> {
        Rel { alias: self.alias.clone(), name: name.into(), system: false, cte: false, cols: self.cols.iter().map(|c| (c.name.clone(), c.ty.clone())).collect(), barrier: false, pulled: 0, virt: None, keep: None, tlist: None, rule: false, parallel: 0, current: None }.into()
    }
}

/// ScopeCol::attnum of a column that * leaves out (p_dontexpand)
const NOT_IN_STAR: Option<i16> = Some(i16::MIN);

/// A WITH query in scope
#[derive(Debug, Clone)]
struct CteDef {
    name: String,
    columns: Vec<String>,
    query: SelectStmt,
    recursive: bool,
    loc: Loc,
    /// a data-modifying statement instead of the query, what it returns,
    /// and whether the statement is running, so that this has to be there
    dml: Option<Box<ast::Statement>>,
    result: Option<ast::CteResult>,
    running: bool,
    /// something refers to it
    used: bool,
    search: Option<ast::SearchClause>,
    cycle: Option<ast::CycleClause>,
    /// the columns that these add, at the end
    added: Vec<(String, DataType)>,
    /// they are in the query already
    rewritten: bool,
    /// what those who refer to it get: a scan of the query with that
    /// number, its columns, and the place of the scope of its clause
    bound: Option<(usize, Vec<OutputColumn>, usize)>,
    /// while its recursive term is being analyzed: the work table and the
    /// non-recursive term's columns (usize::MAX: while the non-recursive
    /// term is analyzed, where a reference is an error)
    worktable: Option<(usize, Vec<OutputColumn>)>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Mode {
    /// aggregates not allowed; `what` names the clause for the error
    NoAgg(&'static str),
    /// target list / HAVING / ORDER BY of an aggregated query
    PostAgg,
    /// target list of a query without aggregation: an aggregate of this
    /// level found in a subquery makes it an aggregated query
    Plain,
}

/// the error a subquery's outer-level aggregate raises to have the query
/// it belongs to bound again as an aggregated query
const FORCE_AGG: &str = "XXAGG";

/// the relation in the scope of MERGE's RETURNING that has merge_action()
pub const MERGE: &str = "\0merge";

#[derive(Debug, Clone)]
struct AggCtx {
    /// (with grouping sets, something that equals no expression comes last)
    group_exprs: Vec<BExpr>,
    sets: Vec<Vec<usize>>,
    aggs: Vec<AggSpec>,
}

#[derive(Debug, Clone)]
struct Scope {
    entries: Vec<RangeEntry>,
    /// relations of the statement that cannot be referenced here, for the
    /// hints of errors
    unseen: Vec<RangeEntry>,
    /// the FROM items before one that LATERAL would let it see
    siblings: Vec<RangeEntry>,
    /// p_lateral_active: in an item of FROM that is LATERAL
    lateral: bool,
    /// how many of the entries are relations of FROM: old, new and
    /// merge_action() of a RETURNING list come after them
    plain: usize,
    width: usize,
    agg: Option<AggCtx>,
    mode: Mode,
    /// bound again because a subquery holds an aggregate of this level
    force_agg: bool,
    /// bound again because something reads the ctid of its tables
    keys: bool,
    /// p_windowdefs: the WINDOW clause, then the OVER (...) clauses met
    windows: Vec<ast::WindowSpec>,
    /// the window functions of this query level
    win_funcs: Vec<WinFunc>,
    /// window functions are not allowed here (the clause, for the error)
    win_forbid: Option<&'static str>,
}

impl Scope {
    fn new() -> Self {
        Scope { entries: vec![], unseen: vec![], siblings: vec![], lateral: false, plain: usize::MAX, width: 0, agg: None, mode: Mode::NoAgg("this context"), force_agg: false, keys: false, windows: vec![], win_funcs: vec![], win_forbid: None }
    }
}

/// Session information visible to SQL functions.
#[derive(Debug, Clone, Default)]
pub struct SessionInfo {
    /// the name of the current role
    pub user: String,
    pub me: crate::acl::Me,
    pub database: String,
    /// run-time settings (GUCs) as of the statement, for current_setting()
    pub settings: std::sync::Arc<std::collections::BTreeMap<String, String>>,
    /// the session's random() generator (pseudorandomfuncs.c's prng_state),
    /// seeded on first use unless setseed() was called
    pub prng: std::sync::Arc<std::sync::Mutex<Option<crate::adt::pg_prng::PgPrngState>>>,
    /// the session's sequence state (currval/lastval) and storage access
    pub seq: Option<std::sync::Arc<crate::sequence::SeqSession>>,
    /// the pid sent to the client in BackendKeyData (0: none)
    pub pid: i32,
    /// settings changed by set_config() in the running statement; the
    /// session applies them when the statement ends
    pub set_config: std::sync::Arc<std::sync::Mutex<Vec<(String, String, bool)>>>,
    /// the running transaction's (oxid, snapshot), for pg_export_snapshot()
    pub txn_snapshot: Option<(u64, u64)>,
    /// in the body of a function: the names of its arguments
    pub fn_args: Option<std::sync::Arc<crate::functions::FnArgs>>,
    /// in a transaction block
    pub in_block: bool,
    /// what the functions called by the running statement share
    pub calls: std::sync::Arc<crate::functions::Calls>,
    /// its temporary relations
    pub temp: std::sync::Arc<names::Temporary>,
    /// how many cursors got a name ("<unnamed portal 1>")
    pub portals: std::sync::Arc<std::sync::atomic::AtomicU64>,
    /// what the session's temporary files take, in bytes
    pub temp_files: std::sync::Arc<std::sync::atomic::AtomicU64>,
    /// the transition tables of a trigger function
    pub transitions: std::sync::Arc<Vec<crate::trigger::Transition>>,
    /// the open cursors
    pub(crate) cursors: std::sync::Arc<std::sync::Mutex<crate::engine::Cursors>>,
    /// the prepared statements, of PREPARE and of the client's protocol
    pub prepared: std::sync::Arc<std::sync::Mutex<crate::engine::PreparedStatements>>,
    /// the query string that is running
    pub query: std::sync::Arc<str>,
    /// the client's portal that it runs in, with the extended protocol
    pub portal: Option<String>,
    /// what RESET sets the parameters to that are not at their defaults,
    /// and where that is from
    pub reset_to: std::sync::Arc<std::collections::BTreeMap<String, (String, &'static str)>>,
    /// what the transaction has read and changed
    pub counted: std::sync::Arc<std::sync::Mutex<crate::stats::Pending>>,
    /// what other sessions see of this one
    pub activity: std::sync::Arc<crate::interrupt::Activity>,
}

impl SessionInfo {
    /// ereport(WARNING) from a function
    pub fn warn(&self, messages: Vec<String>) {
        if !messages.is_empty() {
            self.calls.notices.lock().unwrap_or_else(|e| e.into_inner()).extend(messages.into_iter().map(|m| ("WARNING", m)));
        }
    }

    /// The value of a setting, which a function of the running statement may
    /// have changed
    pub fn setting(&self, name: &str) -> Option<String> {
        let changed = self.set_config.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(c) = changed.iter().rev().find(|c| c.0.eq_ignore_ascii_case(name)).filter(|c| c.1 != "default") {
            return Some(c.1.clone());
        }
        self.settings.get(name).or_else(|| self.settings.get(&name.to_lowercase())).cloned().or_else(|| crate::guc::default(name))
    }
}

#[derive(Clone)]
pub struct Binder<'a> {
    pub catalog: &'a Catalog,
    pub session: &'a SessionInfo,
    /// Resolved types of $1..$n (None = not yet known)
    pub params: Vec<Option<DataType>>,
    scopes: Vec<Scope>,
    /// arguments of the SQL-language functions being inlined ($n inside
    /// their bodies), innermost last
    inline_args: Vec<InlineArgs>,
    /// the user's functions being inlined (active_fns)
    inlining: Vec<u32>,
    /// what is analyzed is no part of a function's text: its variables
    /// mean nothing here
    pub no_vars: bool,
    /// EXPLAIN: what the call just inlined became
    inlined: Option<Node>,
    /// the privileges needed on the relations, where that matters
    pub needs: Vec<crate::acl::Need>,
    recording: bool,
    /// whose privileges count: the owner of the view being expanded
    as_role: Option<u32>,
    /// how many query levels the views being expanded are below
    below: usize,
    /// the tables whose primary key makes columns that are not in GROUP BY
    /// known (not those of views in the query)
    pub keyed: std::collections::BTreeSet<u32>,
    /// the user's functions called
    pub called: std::collections::BTreeSet<u32>,
    /// those of them that only operators call
    pub called_by_operator: std::collections::BTreeSet<u32>,
    /// the address of the call that may return a set, or that CALL runs
    set_at: Option<usize>,
    /// the set-returning functions met: how many, and where the last is
    srfs: (usize, Option<usize>),
    /// win_forbid outside the FILTER clauses being analyzed
    filters: Vec<Option<&'static str>>,
    /// a function in FROM is called
    pub no_inline: bool,
    /// a view that a statement changes is not looked into: it has rules
    pub no_below: bool,
    call_at: Option<usize>,
    /// the operand of the CASE being built (CaseTestExpr)
    case_test: Vec<Option<BExpr>>,
    /// the WITH queries in scope, innermost last
    ctes: Vec<CteDef>,
    /// the aggregation state set aside while an aggregate's arguments are
    /// analyzed
    agg_saved: Vec<(Mode, Option<AggCtx>)>,
    /// the scope (by position) whose query must be bound again as an
    /// aggregated query
    force_agg: Option<usize>,
    /// the scope that must be bound with the keys of its tables
    need_keys: Option<usize>,
    /// the levels of what is met in the arguments of an aggregate, while
    /// they are analyzed only for that
    levels: Option<std::cell::RefCell<Levels>>,
    /// what was found so for arguments with subqueries, by all copies of the
    /// binder: one inside the other, they would be analyzed again and again
    levels_of: std::sync::Arc<std::sync::Mutex<std::collections::HashMap<u64, Levels>>>,
    /// the next RecursiveUnion's work table number
    next_worktable: usize,
    /// WITH queries of the list being analyzed that are not visible yet
    /// (forward references), for the error's detail
    hidden_ctes: Vec<String>,
    /// the next WITH clause is that of the whole statement, which may have
    /// data-modifying queries
    pub modifying_with: bool,
    /// virtual generated columns stay columns (updatable views)
    pub keep_virtual: bool,
    /// the policies of the tables hold (the query is one to run)
    pub secure: bool,
    /// the tables whose policies, and the views whose queries, are being
    /// analyzed (activeRIRs)
    policies: Vec<u32>,
    /// CREATE VIEW: the place of each `*` in the text, and its columns
    pub stars: Option<Vec<(usize, usize, String)>>,
    /// what the names in the query refer to (see colrefs.rs)
    pub trace: Option<crate::colrefs::Trace>,
    /// the rows that a rule's action is for are being analyzed
    in_rule: bool,
    /// EXPLAIN: a record of the expressions
    pub explain: Option<crate::explain::Registry>,
    /// and what aggregates, window functions and constant expressions in
    /// them became
    became: Vec<(Node, Node)>,
    explain_depth: usize,
    /// binding a function in FROM that may see the FROM items before it
    /// views being expanded (rewriter recursion)
    view_depth: usize,
    /// the locking clauses of the query level whose FROM list is analyzed
    locking: Vec<ast::LockingClause>,
    /// row locks for the next query to be analyzed (transformLockingClause()
    /// with pushedDown)
    pushed_lock: Option<PushedLock>,
    /// the tables whose keys follow the columns of the query just analyzed
    marks_up: Vec<RowMark>,
    /// a subquery of the FROM list locks its rows itself: PostgreSQL has a
    /// LockRows for it nevertheless
    lock_node: bool,
}

type Typed = (BExpr, DataType);

/// check_agg_arguments_context: the lowest query levels in the arguments of
/// an aggregate, seen from the one it is written in
#[derive(Debug, Clone, Default)]
struct Levels {
    /// the place of that query's scope
    base: usize,
    var: Option<usize>,
    /// where the first column of that level is
    var_at: Option<usize>,
    agg: Option<usize>,
    /// where the first aggregate of that level is
    agg_at: Option<usize>,
    /// of a WITH query, and its name
    cte: Option<(usize, String)>,
    /// where the column being looked up is
    at: Option<usize>,
}

impl Levels {
    /// (levels of queries inside the arguments do not count)
    fn var(&mut self, scope: usize) {
        if let Some(l) = self.base.checked_sub(scope)
            && self.var.is_none_or(|v| l < v)
        {
            (self.var, self.var_at) = (Some(l), self.at);
        }
    }

    fn agg(&mut self, scope: usize, at: Option<usize>) {
        if let Some(l) = self.base.checked_sub(scope)
            && self.agg.is_none_or(|a| l < a)
        {
            (self.agg, self.agg_at) = (Some(l), at);
        }
    }

    fn cte(&mut self, scope: usize, name: &str) {
        if let Some(l) = self.base.checked_sub(scope)
            && self.cte.as_ref().is_none_or(|c| l < c.0)
        {
            self.cte = Some((l, name.to_string()));
        }
    }

    /// the aggregate's own
    fn level(&self) -> usize {
        self.var.into_iter().chain(self.agg).min().unwrap_or(0)
    }
}

/// The arguments of a function being inlined, the number of scopes at its
/// call, and its arguments' names
type InlineArgs = (Vec<Typed>, usize, Option<std::sync::Arc<crate::functions::FnArgs>>);

impl<'a> Binder<'a> {
    pub fn new(catalog: &'a Catalog, session: &'a SessionInfo, param_hints: &[Option<DataType>]) -> Self {
        Binder { catalog, session, params: param_hints.to_vec(), scopes: vec![Scope::new()], inline_args: Vec::new(), called_by_operator: Default::default(), inlining: Vec::new(), inlined: None, no_vars: false, needs: Vec::new(), recording: !catalog.sec.allows_all(session.me.role), as_role: None, below: 0, called: Default::default(), keyed: Default::default(), set_at: None, srfs: (0, None), filters: Vec::new(), no_inline: false, no_below: false, in_rule: false, call_at: None, case_test: Vec::new(), ctes: Vec::new(), agg_saved: Vec::new(), force_agg: None, need_keys: None, levels: None, levels_of: Default::default(), next_worktable: 0, hidden_ctes: Vec::new(), modifying_with: false, keep_virtual: false, secure: true, policies: Vec::new(), view_depth: 0, explain: None, became: Vec::new(), explain_depth: 0, stars: None, trace: None, locking: Vec::new(), pushed_lock: None, marks_up: Vec::new(), lock_node: false }
    }

    /// For the expressions and queries of the catalog
    pub fn plain(catalog: &'a Catalog, session: &'a SessionInfo) -> Self {
        Binder { no_vars: true, secure: false, ..Binder::new(catalog, session, &[]) }
    }

    /// The role that the queries of a view run as
    pub fn reads_as(&mut self, role: Option<u32>) {
        self.as_role = role;
    }

    /// Analyze the conditions of a table's policies. Those with subqueries
    /// must not lead back to the table
    pub fn in_policy<T>(&mut self, t: &Table, sublinks: bool, f: impl FnOnce(&mut Self) -> PgResult<T>) -> PgResult<T> {
        if !sublinks {
            return f(self);
        }
        if self.policies.contains(&t.oid) {
            return pg_err!("42P17", "infinite recursion detected in policy for relation \"{}\"", names::bare(&t.name));
        }
        self.policies.push(t.oid);
        let r = f(self);
        self.policies.pop();
        r
    }

    /// A built-in function that not everybody may call is checked like those
    /// of users
    fn calls_builtin(&mut self, oid: u32) {
        let sec = &self.catalog.sec;
        if oid < pgcat::FIRST_NORMAL_OID && self.recording && (sec.rights.contains_key(&(crate::acl::CLASS_PROC, oid)) || sec.initial(crate::acl::CLASS_PROC, oid).is_some()) {
            self.called.insert(oid);
        }
    }

    /// A condition of a policy of the table, over its row. The table is known
    /// as `called` in it; its subqueries read with the privileges of `role`
    pub fn bind_policy(&mut self, t: &Table, called: &str, e: &Expr, role: Option<u32>) -> PgResult<BExpr> {
        let mut inner = Binder::new(self.catalog, self.session, &[]);
        // (as for a view)
        inner.scopes.clear();
        inner.no_vars = true;
        inner.secure = self.secure;
        inner.recording = self.recording;
        inner.as_role = role;
        inner.below = self.below + self.scopes.len();
        inner.view_depth = self.view_depth + 1;
        inner.policies = std::mem::take(&mut self.policies);
        inner.next_worktable = self.next_worktable;
        inner.explain = self.explain.take();
        inner.trace = self.trace.take();
        inner.push_table_scope(t, Some(called));
        inner.set_expr_kind("policy expressions");
        let r = inner.bind_bool(e, "POLICY");
        self.explain = inner.explain;
        self.trace = inner.trace.take();
        self.policies = inner.policies;
        self.next_worktable = inner.next_worktable;
        let at = self.needs.len();
        self.needs.extend(inner.needs);
        debug_assert!(at <= self.needs.len());
        self.called_by_operator.extend(inner.called_by_operator);
        self.called.extend(inner.called);
        r.map_err(|e| PgError { position: None, ..e })
    }

    /// What the policies say about the rows of a scan
    fn row_security(&mut self, t: &Table, locked: bool, family: bool) -> PgResult<Option<BExpr>> {
        // (those of the table that an updatable view changes come later)
        if !self.secure || self.catalog.policies.is_empty() || self.keep_virtual && self.scopes.len() <= 2 && self.view_depth == 0 {
            return Ok(None);
        }
        let role = self.as_role;
        if !crate::policy::enabled(self.catalog, self.session, role, t, false)? {
            return Ok(None);
        }
        let commands: &[char] = if locked { &[crate::policy::UPDATE, crate::policy::SELECT] } else { &[crate::policy::SELECT] };
        let quals = crate::policy::quals(self, t, role, commands)?;
        let n = t.columns.len();
        let all = quals.into_iter().reduce(|a, b| BExpr::And(Box::new(a), Box::new(b)));
        Ok(all.map(|q| if family { crate::family::table_oid_column(&q, n) } else { crate::generated::in_table(&q, t.oid) }))
    }

    /// EXPLAIN: the conditions of the views above the table that a statement
    /// changes
    pub fn record_views(&mut self, rel: &crate::rewrite::TargetRel) -> PgResult<()> {
        let mut next = match rel {
            crate::rewrite::TargetRel::View(v) => Some(*v),
            _ => None,
        };
        while let Some(v) = next {
            let Some(reg) = self.explain.as_mut() else { return Ok(()) };
            let mut b = Binder::plain(self.catalog, self.session);
            b.keep_virtual = true;
            b.explain = Some(Default::default());
            b.bind_select(&v.query)?;
            if let Some(r) = b.explain.take() {
                reg.add_virtual(r, &[]);
            }
            next = match v.query.from.as_slice() {
                [FromItem::Table { name, .. }] => self.catalog.views.get(names::settle(name)),
                _ => None,
            };
        }
        Ok(())
    }

    /// The privileges that the statement needs on the table that it changes
    pub fn target_mode(&self, rel: u32) -> crate::acl::AclMode {
        self.needs.iter().rev().find(|n| n.oid == rel && n.target).map_or(crate::acl::SELECT, |n| n.mode)
    }

    /// EXPLAIN: how to print the expressions of a table's virtual columns
    pub fn record_virtual(&mut self, t: &Table) -> PgResult<()> {
        let Some(reg) = self.explain.as_mut() else { return Ok(()) };
        let mut b = Binder::plain(self.catalog, self.session);
        b.explain = Some(Default::default());
        let mut exprs = Vec::new();
        // the expressions of its indexes, which plans show
        for i in t.indexes.iter().filter(|i| !i.plain()) {
            b.push_table_scope(t, None);
            for e in i.exprs() {
                b.bind_scalar(e)?;
            }
            b.pop_scope();
        }
        // and of its statistics, which the estimates look for
        for s in crate::statext::of(self.catalog, t.oid).filter(|s| !s.exprs().is_empty()) {
            b.push_table_scope(t, None);
            for e in s.exprs() {
                let _ = b.bind_scalar(e);
            }
            b.pop_scope();
        }
        for (i, c) in t.columns.iter().enumerate() {
            if c.generated == Some(crate::generated::VIRTUAL) {
                exprs.push(crate::generated::bind_with(&mut b, t, i)?);
            }
        }
        if let Some(r) = b.explain.take() {
            reg.add_virtual(r, &exprs);
        }
        Ok(())
    }

    /// Final parameter types; unresolved ones default to text (as PG does
    /// when it has to pick a type for an otherwise unknown parameter).
    pub fn param_types(&self) -> Vec<DataType> {
        self.params
            .iter()
            .map(|p| match p {
                None | Some(DataType::Unknown) => DataType::Text,
                Some(t) => t.clone(),
            })
            .collect()
    }

    // ------------------------------------------------------------------
    // Privileges (RTEPermissionInfo)
    // ------------------------------------------------------------------

    /// ExecCheckPermissions() for the statement that has been analyzed
    pub fn check_rights(&self) -> PgResult<()> {
        if !self.recording {
            return Ok(());
        }
        crate::acl::check(self.catalog, self.session, &self.needs, &self.called)
    }

    /// ExecInitFunc()'s check, for the expressions of the catalog
    pub fn check_calls(&self) -> PgResult<()> {
        if self.called.is_empty() || !self.recording {
            return Ok(());
        }
        crate::acl::check(self.catalog, self.session, &[], &self.called)
    }

    /// The relation is read
    fn need(&mut self, oid: u32, key: &str, kind: crate::acl::Kind, columns: Vec<String>, locked: bool) -> Option<usize> {
        if !self.recording {
            return None;
        }
        let mode = crate::acl::SELECT | if locked { crate::acl::UPDATE } else { 0 };
        let mut n = crate::acl::Need::new(oid, key, kind, mode, columns);
        n.as_role = self.as_role;
        n.depth = self.below + self.scopes.len();
        n.inside = self.view_depth;
        self.needs.push(n);
        Some(self.needs.len() - 1)
    }

    /// The target of a statement, the only relation in the scope
    pub fn need_target(&mut self, rel: &crate::rewrite::TargetRel, mode: crate::acl::AclMode) {
        use crate::rewrite::TargetRel as T;
        let (oid, key, kind) = match rel {
            T::Table(t) => (t.oid, &t.name, crate::acl::table_kind(t)),
            T::View(v) => (v.oid, &v.name, crate::acl::Kind::View),
        };
        let columns = (0..rel.width()).map(|i| rel.column(i).0.to_string()).collect();
        let k = self.need(oid, key, kind, columns, false);
        if let Some(k) = k {
            self.needs[k].mode = mode;
            self.needs[k].target = true;
        }
        self.scope().entries[0].perm = k;
    }

    fn target_need(&mut self) -> Option<&mut crate::acl::Need> {
        // (an action of MERGE may not see it, and VALUES has a scope of its own)
        let hidden = |s: &Scope| s.entries.iter().chain(&s.unseen).find_map(|e| e.perm.filter(|k| self.needs[*k].target));
        let k = self.scopes.iter().rev().find_map(hidden)?;
        Some(&mut self.needs[k])
    }

    /// The columns of the target that get a value
    pub fn modifies<'n>(&mut self, mode: crate::acl::AclMode, columns: impl Iterator<Item = &'n str>) {
        if let Some(n) = self.target_need() {
            n.mode |= mode;
            let set = if mode == crate::acl::INSERT { &mut n.inserted } else { &mut n.updated };
            set.extend(columns.map(str::to_string));
        }
    }

    /// Columns of the target that are read
    pub fn reads<'n>(&mut self, columns: impl Iterator<Item = &'n str>) {
        if let Some(n) = self.target_need() {
            n.mode |= crate::acl::SELECT;
            n.selected.extend(columns.map(str::to_string));
        }
    }

    /// rewriteTargetView(): what a change of a view needs of the relations
    /// below it. The need of the view is the last one of its oid
    pub fn need_below(&mut self, rel: &crate::rewrite::TargetRel) -> PgResult<()> {
        use crate::acl::{DELETE, INSERT, UPDATE};
        use crate::rewrite::{Command, TargetRel, level};
        let TargetRel::View(mut v) = *rel else { return Ok(()) };
        if self.no_below {
            return Ok(());
        }
        let Some(mut need) = self.needs.iter().rev().find(|n| n.oid == v.oid && n.mode & (INSERT | UPDATE | DELETE) != 0).cloned() else { return Ok(()) };
        let cmd = if need.mode & UPDATE != 0 { Command::Update } else if need.mode & DELETE != 0 { Command::Delete } else { Command::Insert };
        let cat = self.catalog;
        loop {
            let role = v.reads_as(&cat.sec);
            let Some(l) = level(cat, self.session, v, cmd)? else {
                // the triggers get the view's rows
                if need.mode & (UPDATE | DELETE) != 0 {
                    let mut b = Binder::plain(cat, self.session);
                    b.bind_select(&v.query)?;
                    let deeper = |mut n: crate::acl::Need| {
                        n.as_role = if n.inside == 0 { role } else { n.as_role };
                        n.depth += need.depth;
                        n
                    };
                    self.needs.extend(b.needs.into_iter().map(deeper));
                }
                return Ok(());
            };
            let mut own = l.needs.into_iter().filter(|n| n.inside == 0);
            let Some(mut base) = own.next() else { return Ok(()) };
            self.needs.extend(own.map(|mut n| {
                n.as_role = role;
                n.depth += need.depth + 1;
                n
            }));
            let map = |set: &std::collections::BTreeSet<String>| {
                let at = |c: &String| need.columns.iter().position(|x| x == c).and_then(|i| l.columns.get(i));
                set.iter().filter_map(at).filter_map(|e| if let BExpr::Column(i) = e.0 { base.columns.get(i).cloned() } else { None }).collect()
            };
            (base.inserted, base.updated) = (map(&need.inserted), map(&need.updated));
            base.mode = need.mode;
            base.as_role = role;
            base.target = true;
            base.depth = need.depth + 1;
            self.needs.push(base.clone());
            need = base;
            match cat.views.get(&l.base) {
                Some(next) => v = next,
                None => return Ok(()),
            }
        }
    }

    /// markVarForSelectPriv(): a column of the scope `level` levels up, by
    /// its place in the row
    fn mark(&mut self, level: usize, index: usize) {
        if !self.recording {
            return;
        }
        let s = &self.scopes[self.scopes.len() - 1 - level];
        let Some(e) = s.entries.iter().rev().find(|e| index >= e.offset && index < e.offset + e.cols.len()) else { return };
        if let Some(b) = e.back.get(index - e.offset) {
            return self.mark(level, index - b);
        }
        let (Some(k), Some(n)) = (e.perm, e.cols[index - e.offset].attnum) else { return };
        self.mark_column(k, n as usize - 1);
    }

    fn mark_column(&mut self, k: usize, column: usize) {
        let n = &mut self.needs[k];
        n.mode |= crate::acl::SELECT;
        if let Some(c) = n.columns.get(column).cloned() {
            n.selected.insert(c);
        }
    }

    fn mark_system(&mut self, perm: Option<usize>, name: &str) {
        if let Some(k) = perm {
            self.needs[k].mode |= crate::acl::SELECT;
            self.needs[k].selected.insert(name.to_string());
        }
    }

    fn mark_whole(&mut self, e: &RangeEntry) {
        if let Some(k) = e.perm {
            self.needs[k].mode |= crate::acl::SELECT;
            self.needs[k].whole = true;
        }
    }

    fn scope(&mut self) -> &mut Scope {
        self.scopes.last_mut().unwrap()
    }

    // ------------------------------------------------------------------
    // Table-scope helpers used by INSERT/UPDATE/DELETE
    // ------------------------------------------------------------------

    pub fn lookup_table(&self, name: &str) -> PgResult<&'a Table> {
        self.catalog
            .tables
            .get(name)
            .ok_or_else(|| self.catalog.missing(name))
    }

    pub fn push_table_scope(&mut self, table: &Table, alias: Option<&str>) {
        let mut s = Scope::new();
        s.mode = Mode::NoAgg("DML statements");
        let mut e = table_entry(table, alias, 0);
        if has_children(self.catalog, table) {
            e.oid_col = Some(usize::MAX);
        }
        e.ctid = int_key(table).filter(|_| e.oid_col.is_none()).or((table.pk_columns().is_none() || e.oid_col.is_some()).then_some(usize::MAX));
        s.entries.push(e);
        s.width = table.columns.len();
        self.scopes.push(s);
    }

    /// The columns of a view that is the target of a statement
    pub fn push_view_scope(&mut self, v: &crate::catalog::View, alias: Option<&str>) {
        let mut s = Scope::new();
        s.mode = Mode::NoAgg("DML statements");
        s.entries.push(RangeEntry {
            alias: alias.unwrap_or(names::bare(&v.name)).to_string(),
            table_oid: Some(v.oid),
            cols: v.columns.iter().enumerate().map(|(i, (n, ty))| ScopeCol { name: n.clone(), ty: ty.clone(), hidden: false, attnum: Some(i as i16 + 1), collation: crate::collate::State::implicit(crate::collate::effective(ty, v.collations.get(i).copied().unwrap_or(0)), None) }).collect(),
            offset: 0,
            scalar: false,
            nullable: false,
            marks: vec![], row_type: 0, perm: None, oid_col: None, ctid: None, bad_join: false, back: vec![], traced: None,
        });
        s.width = v.columns.len();
        self.scopes.push(s);
    }

    /// OLD and NEW of a trigger's condition: two relations with the columns
    /// of the trigger's
    pub fn push_old_new(&mut self, rel: &crate::rewrite::TargetRel) {
        rel.push_scope(self, Some("old"));
        let s = self.scope();
        let mut e = s.entries[0].clone();
        e.alias = "new".into();
        e.offset = s.width;
        s.width *= 2;
        s.entries.push(e);
    }

    /// OLD and NEW for the parts of a rule. In its actions they are only for
    /// qualified names
    pub fn push_rule_scope(&mut self, rel: &crate::rewrite::TargetRel, old: bool, new: bool, plain: bool) {
        self.push_old_new(rel);
        let s = self.scope();
        s.entries.iter_mut().flat_map(|e| &mut e.cols).for_each(|c| c.hidden = !plain);
        let (seen, unseen) = std::mem::take(&mut s.entries).into_iter().partition(|e| if e.alias == "old" { old } else { new });
        (s.entries, s.unseen) = (seen, unseen);
    }

    /// ON CONFLICT: the row proposed for insertion, as a second relation
    /// next to the target, whose columns come first
    pub fn push_excluded(&mut self) {
        let s = self.scope();
        let mut e = s.unseen.pop().expect("mention_excluded() came first");
        e.offset = s.width;
        s.width *= 2;
        s.entries.push(e);
    }

    /// `excluded` is there, but cannot be referenced
    pub fn mention_excluded(&mut self) {
        let s = self.scope();
        let mut e = s.entries[0].clone();
        e.alias = "excluded".into();
        e.ctid = None;
        e.oid_col = None;
        e.perm = None;
        e.row_type = e.table_oid.map_or(0, crate::pgtype::row_type);
        e.table_oid = None;
        s.unseen.push(e);
    }

    pub fn pop_excluded(&mut self) {
        let s = self.scope();
        let e = s.entries.pop();
        s.unseen.extend(e);
        s.width /= 2;
    }

    /// transformReturningClause(). The list is evaluated on the scope's
    /// row (for MERGE followed by the action), the target's old row and
    /// whether there is one, and its new row and whether there is one.
    /// Target::on_returning() makes that the table's rows
    pub fn bind_returning(&mut self, r: &ast::Returning, merge: bool) -> PgResult<(Vec<BExpr>, Vec<OutputColumn>)> {
        let s = self.scope();
        let (saved, width) = (s.entries.clone(), s.width);
        s.plain = saved.len();
        let target = saved[0].clone();
        let outer: Vec<&str> = ["old", "new"].into_iter().filter(|n| self.scopes.iter().rev().skip(1).any(|s| s.entries.iter().any(|e| e.alias == *n))).collect();
        let result = (|| {
            let s = self.scope();
            let mut offset = width;
            if merge {
                // the source's columns come first in a *
                s.entries.rotate_left(1);
                let col = ScopeCol { name: "merge_action".into(), ty: DataType::Text, hidden: true, attnum: None, collation: Default::default() };
                s.entries.push(RangeEntry { alias: MERGE.into(), table_oid: None, cols: vec![col], offset, scalar: false, nullable: false, marks: vec![], row_type: 0, perm: None, oid_col: None, ctid: None, bad_join: false, back: vec![], traced: None });
                offset += 1;
            }
            // addNSItemForReturning(): only for qualified names
            let mut add = |alias: &str, new: bool| {
                let mut e = RangeEntry { alias: alias.into(), nullable: true, ..target.clone() };
                e.cols.iter_mut().for_each(|c| c.hidden = true);
                e.offset = offset + if new { target.cols.len() + 1 } else { 0 };
                s.entries.push(e);
            };
            let mut taken: Vec<&str> = saved.iter().map(|e| e.alias.as_str()).collect();
            let mut given = [false, false];
            for o in &r.options {
                let what = if o.new { "NEW" } else { "OLD" };
                if std::mem::replace(&mut given[o.new as usize], true) {
                    return Err(errpos(PgError::new(code::SYNTAX_ERROR, format!("{what} cannot be specified multiple times")), o.loc.get()));
                }
                if taken.contains(&o.alias.as_str()) {
                    return Err(errpos(PgError::new("42712", format!("table name \"{}\" specified more than once", o.alias)), o.loc.get()));
                }
                taken.push(&o.alias);
                add(&o.alias, o.new);
            }
            for (name, new) in [("old", false), ("new", true)] {
                // (those of a rule come first)
                if !given[new as usize] && !taken.contains(&name) && !outer.contains(&name) {
                    add(name, new);
                }
            }
            self.set_expr_kind("RETURNING");
            self.bind_target_list(&r.items)
        })();
        let s = self.scope();
        s.entries = saved;
        s.plain = usize::MAX;
        result
    }

    /// setNamespaceForMergeWhen(): with only the target, which is the first
    /// relation of the scope, or only the source to refer to, or both
    pub fn with_visible<T>(&mut self, target: bool, source: bool, f: impl FnOnce(&mut Self) -> PgResult<T>) -> PgResult<T> {
        let s = self.scope();
        let (saved, unseen) = (s.entries.clone(), s.unseen.len());
        if !source {
            let hidden = s.entries.split_off(1);
            s.unseen.extend(hidden);
        }
        if !target {
            let hidden = s.entries.remove(0);
            s.unseen.push(hidden);
        }
        let r = f(self);
        let s = self.scope();
        s.unseen.truncate(unseen);
        s.entries = saved;
        r
    }

    /// the ParseExprKind of the expressions bound next in the innermost
    /// scope: aggregates there are an error naming `what`
    pub fn set_expr_kind(&mut self, what: &'static str) {
        self.scope().mode = Mode::NoAgg(what);
    }

    pub fn push_empty_scope(&mut self, what: &'static str) {
        let mut s = Scope::new();
        s.mode = Mode::NoAgg(what);
        self.scopes.push(s);
    }

    pub fn pop_scope(&mut self) {
        self.scopes.pop();
    }

    /// Bind an expression in the current scope.
    pub fn bind_scalar(&mut self, e: &Expr) -> PgResult<Typed> {
        self.bind_expr(e)
    }

    pub fn bind_bool(&mut self, e: &Expr, what: &str) -> PgResult<BExpr> {
        let (b, t) = self.bind_expr(e)?;
        // coerce_to_boolean() reports at exprLocation()
        self.coerce_bool(b, &t, what).map_err(|er| errpos(er, e.location()))
    }

    /// Assignment coercion for INSERT/UPDATE targets (transformAssignedExpr).
    pub fn coerce_assign(&mut self, e: BExpr, from: &DataType, col: &str, to: &DataType) -> PgResult<BExpr> {
        if !can_coerce(from, to, true) {
            return Err(PgError::new(
                code::DATATYPE_MISMATCH,
                format!("column \"{col}\" is of type {} but expression is of type {}", pgcat::format_type_be(to.oid()), pgcat::format_type_be(from.oid())),
            )
            .with_hint("You will need to rewrite or cast the expression."));
        }
        self.coerce(e, from, to, false)
    }

    /// RETURNING / target list against the current scope.
    pub fn bind_target_list(&mut self, items: &[SelectItem]) -> PgResult<(Vec<BExpr>, Vec<OutputColumn>)> {
        let mut exprs = Vec::new();
        let mut cols = Vec::new();
        for item in items {
            for (e, c) in self.bind_target(item)? {
                exprs.push(e);
                cols.push(c);
            }
        }
        Ok((exprs, cols))
    }

    // ------------------------------------------------------------------
    // SELECT
    // ------------------------------------------------------------------

    /// Bind a SELECT; unknown-typed output columns are resolved to text
    /// (as PostgreSQL does for a complete query / subquery).
    pub fn bind_select(&mut self, s: &SelectStmt) -> PgResult<Query> {
        self.bind_query(s, true)
    }

    /// The query of INSERT ... SELECT: unknown literals take the types of
    /// the target columns
    pub fn bind_insert_select(&mut self, s: &SelectStmt) -> PgResult<Query> {
        self.bind_query(s, false)
    }

    fn bind_query(&mut self, s: &SelectStmt, resolve: bool) -> PgResult<Query> {
        let _level = crate::collate::enter_list();
        if let Some((_, loc)) = &s.into {
            return Err(errpos(PgError::new(code::SYNTAX_ERROR, "SELECT ... INTO is not allowed here"), loc.get()));
        }
        // transformWithClause(): the WITH queries are visible to the
        // statement (and, in WITH RECURSIVE, to each other)
        if let Some(w) = &s.with {
            let base = self.ctes.len();
            let lock = self.pushed_lock.take();
            let r = self.push_with(w);
            self.pushed_lock = lock.map(|l| PushedLock { up: false, ..l });
            let mut inner = s.clone();
            inner.with = None;
            let r = r.and_then(|()| self.bind_with(w, base, &inner, resolve));
            self.ctes.truncate(base);
            return r;
        }
        let mut q = self.bind_select_raw(s)?;
        for c in q.columns.iter_mut() {
            if resolve && c.ty == DataType::Unknown {
                c.ty = DataType::Text;
            }
        }
        Ok(q)
    }

    /// The queries of a WITH clause, and the one that has it. Each is
    /// analyzed once, whoever reads it; then SS_process_ctes(): one that is
    /// read once becomes a part of the query that reads it, if that does not
    /// show, and the others run once
    fn bind_with(&mut self, w: &ast::WithClause, base: usize, inner: &SelectStmt, resolve: bool) -> PgResult<Query> {
        if w.modifying().is_some() {
            return self.bind_query(inner, resolve);
        }
        let base = base + w.outer.as_ref().map_or(0, |o| o.ctes.len());
        static IDS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(1);
        let mut reads = crate::parse_cte::body_references(&ast::Statement::Select(Box::new(inner.clone())));
        w.ctes.iter().for_each(|c| reads.extend(crate::parse_cte::cte_references(c)));
        // (by one that is hidden by a later one of the same name in it, too)
        let order = if w.recursive { crate::parse_cte::sorted(w)?.0 } else { (0..w.ctes.len()).collect() };
        let owner = self.scopes.len();
        // number, query, how often it is read
        let mut bound: Vec<(usize, usize, Query, usize)> = Vec::new();
        for &i in &order {
            let k = base + i;
            let c = &w.ctes[i];
            let itself = w.recursive && crate::parse_cte::is_self_reference(&c.query, &c.name);
            let refs = reads.iter().filter(|n| **n == c.name).count() - if itself { 1 } else { 0 };
            let was = (self.needs.len(), self.called.clone(), self.called_by_operator.clone(), self.keyed.clone());
            self.scopes.push(Scope::new());
            let q = self.bind_cte(k);
            self.scopes.pop();
            let mut q = q?;
            if refs == 0 {
                // it does not run: its tables and functions need no
                // privileges
                self.needs.truncate(was.0);
                (self.called, self.called_by_operator, self.keyed) = (was.1, was.2, was.3);
            }
            let d = &self.ctes[k];
            if d.columns.len() > q.columns.len() {
                let e = PgError::new(code::INVALID_COLUMN_REFERENCE, format!("WITH query \"{}\" has {} columns available but {} columns specified", d.name, q.columns.len(), d.columns.len()));
                return Err(errpos(e, d.loc.get()));
            }
            // it is not inlined, as to its locks
            let mut p = &mut q.plan;
            while let Plan::Trim { input, .. } | Plan::Limit { input, .. } = p {
                p = input;
            }
            if let Plan::LockRows { alone, .. } = p {
                *alone = true;
            }
            let id = IDS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            self.ctes[k].bound = Some((id, q.columns.clone(), owner));
            bound.push((i, id, q, refs));
        }
        let mut main = self.bind_query(inner, resolve)?;
        let mut kept: Vec<crate::plan::WithQuery> = Vec::new();
        for n in 0..bound.len() {
            let (i, id, q, refs) = bound[n].clone();
            let c = &w.ctes[i];
            let t = crate::optimizer::traits(&q.plan);
            let itself = matches!(q.plan, Plan::RecursiveUnion { .. });
            if refs == 0 {
                continue;
            }
            let inline = (c.materialized == Some(false) || c.materialized.is_none() && refs == 1) && !itself && !t.locks && (refs == 1 || !t.worktable) && !t.volatile;
            let correlated = is_correlated(&q);
            let new: Box<dyn Fn(usize, &std::sync::Arc<Rel>) -> Plan> = if inline {
                let q = q.clone();
                Box::new(move |up, rel| Plan::SubqueryScan { query: Box::new(crate::rewrite::deeper(&q, up)), rel: Rel { cte: false, ..(**rel).clone() }.into() })
            } else {
                Box::new(move |up, rel| Plan::CteScan { id, up, correlated, rows: None, rel: rel.clone() })
            };
            main.plan = crate::rewrite::replace_scans(&main.plan, id, &*new);
            for b in &mut bound[n + 1..] {
                b.2.plan = crate::rewrite::replace_scans(&b.2.plan, id, &*new);
            }
            if !inline {
                kept.push(crate::plan::WithQuery {
                    id,
                    name: c.name.clone(),
                    query: std::sync::Arc::new(q),
                    correlated,
                    keep: refs > 1 || t.volatile || c.materialized == Some(true),
                    whole: refs > 1 && t.volatile && !t.recursive,
                });
            }
        }
        if !kept.is_empty() {
            main.plan = Plan::With { ctes: kept, input: Box::new(main.plan) };
        }
        Ok(main)
    }

    /// Bind without resolving unknown output columns (UNION arms).
    fn bind_select_raw(&mut self, s: &SelectStmt) -> PgResult<Query> {
        crate::stack::check_stack_depth()?;
        let lock = self.pushed_lock.take();
        self.marks_up.clear();
        if s.set_op.is_some() {
            if let Some(strength) = lock.map(|l| l.strength).or_else(|| arm_locking(s)) {
                return pg_err!(code::FEATURE_NOT_SUPPORTED, "{} is not allowed with UNION/INTERSECT/EXCEPT", strength.name());
            }
            return self.bind_set_op(s);
        }
        if !s.values.is_empty() {
            if let Some(l) = s.locking.first() {
                return pg_err!(code::FEATURE_NOT_SUPPORTED, "{} cannot be applied to VALUES", l.strength.name());
            }
            return self.bind_values(s, true);
        }
        // the parser turns VALUES with one row into a SELECT
        if let Some(l) = s.locking.first()
            && s.from.is_empty()
            && s.targets.iter().enumerate().all(|(i, t)| matches!(t, SelectItem::Expr { alias: Some(a), .. } if *a == format!("column{}", i + 1)))
            && !s.targets.is_empty()
        {
            return pg_err!(code::FEATURE_NOT_SUPPORTED, "{} cannot be applied to VALUES", l.strength.name());
        }
        self.bind_select_arm(s, true, lock)
    }

    /// A SELECT without its set operation. `tail`: with its ORDER BY and
    /// LIMIT, which belong to the whole when it is the left arm of a set
    /// operation (whose statement is not copied: chains can be long).
    fn bind_select_arm(&mut self, s: &SelectStmt, tail: bool, lock: Option<PushedLock>) -> PgResult<Query> {
        self.scopes.push(Scope::new());
        let me = self.scopes.len() - 1;
        let mut r = self.bind_select_core(s, tail, lock);
        self.scopes.pop();
        let (mut agg, mut keys) = (false, false);
        while r.is_err() && (self.force_agg == Some(me) && !agg || self.need_keys == Some(me) && !keys) {
            // parseCheckAggregates(): a subquery's aggregate belongs here
            agg |= self.force_agg.take_if(|x| *x == me).is_some();
            keys |= self.need_keys.take_if(|x| *x == me).is_some();
            let mut scope = Scope::new();
            (scope.force_agg, scope.keys) = (agg, keys);
            self.scopes.push(scope);
            r = self.bind_select_core(s, tail, lock);
            self.scopes.pop();
        }
        r.map(|q| Query { plan: crate::generated::expand(q.plan), ..q })
    }

    /// transformFromClause(): the join of a FROM list, whose columns become
    /// those of the scope
    fn bind_from_list(&mut self, from: &[FromItem]) -> PgResult<Plan> {
        let mut plan = Plan::Result;
        let mode = std::mem::replace(&mut self.scope().mode, Mode::NoAgg("FROM clause of their own query level"));
        for (i, item) in from.iter().enumerate() {
            let (p, entries, width) = self.bind_from_item(item)?;
            if i == 0 {
                plan = p;
                self.scope().entries = entries;
                self.scope().width = width;
            } else {
                let left_width = self.scope().width;
                let shifted = shift_entries(entries, left_width);
                check_duplicate_aliases(self.catalog, &self.scope().entries, &shifted)?;
                self.scope().entries.extend(shifted);
                self.scope().width += width;
                plan = join_items(JoinType::Inner, plan, p, may_be_lateral(item), None, 0, left_width, width);
            }
        }
        self.scope().mode = mode;

        Ok(plan)
    }

    /// The FROM list of UPDATE or the USING list of DELETE. The scope has
    /// the target; the columns of the list come after its own. Returns the
    /// list's plan and width
    pub fn bind_dml_from(&mut self, from: &[FromItem]) -> PgResult<(Plan, usize)> {
        // (the condition, which may want their ctid, is bound later)
        self.scope().keys = true;
        // subqueries and functions there cannot reference the target
        let s = self.scope();
        let target = std::mem::take(&mut s.entries);
        let width = std::mem::take(&mut s.width);
        s.unseen.extend(target.iter().cloned());
        let plan = self.bind_from_list(from);
        let s = self.scope();
        s.unseen.truncate(s.unseen.len() - target.len());
        let list = std::mem::replace(&mut s.entries, target);
        let list_width = std::mem::replace(&mut s.width, width);
        s.width += list_width;
        let plan = crate::generated::materialize(plan?);
        let list = shift_entries(list, width);
        check_duplicate_aliases(self.catalog, &self.scope().entries, &list)?;
        self.scope().entries.extend(list);
        Ok((plan, list_width))
    }

    /// The WITH clause of INSERT, UPDATE or DELETE, for the whole statement
    pub fn push_with(&mut self, w: &ast::WithClause) -> PgResult<()> {
        let top = std::mem::take(&mut self.modifying_with);
        let def = |c: &ast::Cte, recursive: bool| CteDef {
            name: c.name.clone(),
            columns: c.columns.clone(),
            query: (*c.query).clone(),
            recursive,
            loc: c.loc,
            dml: c.dml.clone(),
            result: c.result.clone(),
            running: c.result.is_some(),
            used: false,
            search: c.search.clone(),
            cycle: c.cycle.clone(),
            added: vec![],
            rewritten: false,
            bound: None,
            worktable: None,
        };
        if let Some(o) = &w.outer {
            self.ctes.extend(o.ctes.iter().map(|c| def(c, o.recursive)));
        }
        for (i, c) in w.ctes.iter().enumerate() {
            if w.ctes[..i].iter().any(|d| d.name == c.name) {
                return Err(errpos(PgError::new("42712", format!("WITH query name \"{}\" specified more than once", c.name)), c.loc.get()));
            }
        }
        let base = self.ctes.len();
        if w.recursive {
            self.ctes.extend(w.ctes.iter().map(|c| def(c, true)));
            crate::parse_cte::check_recursion(w)?;
        }
        for (i, c) in w.ctes.iter().enumerate() {
            if !w.recursive {
                self.ctes.push(def(c, false));
            }
            if c.dml.is_some() && c.result.is_none() {
                if self.ctes[base + i].result.is_none() {
                    self.describe_cte(base + i, &w.ctes[i + 1..])?;
                }
                // analyzeCTE()
                if !top {
                    let e = PgError::new(code::FEATURE_NOT_SUPPORTED, "WITH clause containing a data-modifying statement must be at the top level");
                    return Err(errpos(e, c.loc.get()));
                }
            }
        }
        Ok(())
    }

    /// The columns a data-modifying WITH query returns
    fn describe_cte(&mut self, k: usize, later: &[ast::Cte]) -> PgResult<()> {
        let explain = self.explain.take();
        let r = self.within_cte(k, later, |b, s| crate::engine::describe_statement(b, s));
        self.explain = explain;
        self.ctes[k].result = Some(ast::CteResult { columns: r?, rows: None });
        Ok(())
    }

    /// Analyze a data-modifying WITH query, which sees those before it (or
    /// all of a WITH RECURSIVE), but nothing else of the statement; `later`
    /// are those not known yet
    pub fn within_cte<T>(&mut self, k: usize, later: &[ast::Cte], f: impl FnOnce(&mut Self, &ast::Statement) -> PgResult<T>) -> PgResult<T> {
        let s = self.ctes[k].dml.clone().expect("a data-modifying query");
        let saved = if self.ctes[k].recursive { Vec::new() } else { self.ctes.split_off(k) };
        let (nhidden, nctes) = (self.hidden_ctes.len(), self.ctes.len());
        self.hidden_ctes.extend(saved.iter().map(|c| c.name.clone()).chain(later.iter().map(|c| c.name.clone())));
        let scopes = std::mem::replace(&mut self.scopes, vec![Scope::new()]);
        let r = f(self, &s);
        self.scopes = scopes;
        self.hidden_ctes.truncate(nhidden);
        self.ctes.truncate(nctes);
        self.ctes.extend(saved);
        r
    }

    /// The queries of the WITH clause of a statement that changes data (which
    /// has been pushed) that have to run once and before the rest: they have
    /// volatile functions. The columns of these
    /// (The others can run as often as something reads them. A recursion may
    /// have no end, but for what the reader wants)
    pub fn run_first(&mut self, w: &ast::WithClause) -> PgResult<Vec<Option<Vec<OutputColumn>>>> {
        let base = self.ctes.len() - w.ctes.len();
        let mut out = Vec::new();
        for (i, c) in w.ctes.iter().enumerate() {
            if c.dml.is_some() {
                out.push(None);
                continue;
            }
            self.scopes.push(Scope::new());
            let q = self.bind_cte(base + i);
            self.scopes.pop();
            let q = q?;
            let t = crate::optimizer::traits(&q.plan);
            out.push((t.volatile && !t.recursive).then_some(q.columns));
        }
        Ok(out)
    }

    /// What the data-modifying queries among the first WITH queries return
    pub fn cte_results(&self) -> Vec<Option<ast::CteResult>> {
        self.ctes.iter().map(|c| c.result.clone()).collect()
    }

    fn bind_select_core(&mut self, s: &SelectStmt, tail: bool, lock: Option<PushedLock>) -> PgResult<Query> {
        let order_by: &[ast::OrderItem] = if tail { &s.order_by } else { &[] };
        let mut locking = s.locking.clone();
        locking.extend(lock.map(|l| ast::LockingClause { strength: l.strength, rels: vec![], wait: l.wait }));
        let saved = std::mem::replace(&mut self.locking, locking);
        let outer_node = std::mem::replace(&mut self.lock_node, false);
        let from = self.bind_from_list(&s.from);
        let lock_node = std::mem::replace(&mut self.lock_node, outer_node);
        let locking = std::mem::replace(&mut self.locking, saved);
        let mut plan = from?;
        // WHERE
        if let Some(w) = &s.where_clause {
            self.scope().mode = Mode::NoAgg("WHERE");
            let q = self.bind_bool(w, "WHERE")?;
            plan = Plan::Filter { input: Box::new(plan), qual: q };
        }

        // the WINDOW clause starts p_windowdefs
        self.scope().windows = s.window.clone();

        // Is this an aggregate query?
        let has_agg = s.window.iter().any(|w| {
            let mut found = false;
            walk_window(w, &mut |x| {
                if let Expr::Func { name, within, .. } = x
                    && (*within || is_aggregate(name)) {
                        found = true;
                    }
            });
            found
        }) || self.scope().force_agg
            || !s.group_by.is_empty()
            || s.having.is_some()
            || s.targets.iter().any(|t| matches!(t, SelectItem::Expr { expr, .. } if self.has_own_agg(expr)))
            || order_by.iter().any(|o| self.has_own_agg(&o.expr));

        if has_agg {
            self.scope().mode = Mode::NoAgg("GROUP BY");
            let mut keys: Vec<BExpr> = Vec::new();
            let (items, grouping) = crate::grouping::flatten(&s.group_by)?;
            let mut sets = Vec::new();
            for g in &items {
                sets.push(g.map(&mut |g: &Expr| {
                    let ge = self.resolve_group_item(g, &s.targets)?;
                    let (b, t) = self.bind_expr(&ge)?;
                    check_sortable(&t, false, ge.location())?;
                    crate::collate::last().settled()?;
                    Ok(keys.iter().position(|k| *k == b).unwrap_or_else(|| {
                        keys.push(b);
                        keys.len() - 1
                    }))
                })?);
            }
            let mut sets = if grouping { crate::grouping::expand(&sets, s.group_distinct)? } else { vec![] };
            // one grouping set is an ordinary GROUP BY
            if sets.len() == 1 {
                sets.clear();
            }
            if !sets.is_empty() {
                keys.push(BExpr::SubValue(usize::MAX));
            }
            self.scope().agg = Some(AggCtx { group_exprs: keys, sets, aggs: vec![] });
            self.scope().mode = Mode::PostAgg;
        } else {
            self.scope().mode = Mode::Plain;
        }

        // Target list
        let mut exprs = Vec::new();
        let mut cols = Vec::new();
        if s.one_row {
            self.scope().mode = Mode::NoAgg("VALUES");
        }
        for t in &s.targets {
            for (e, c) in self.bind_target(t)? {
                exprs.push(e);
                cols.push(c);
            }
        }

        // HAVING
        self.scope().win_forbid = Some("HAVING");
        let having = match &s.having {
            Some(h) => Some(self.bind_bool(h, "HAVING")),
            None => None,
        };
        self.scope().win_forbid = None;
        let having = having.transpose()?;

        // ORDER BY (may add resjunk columns)
        let ntargets = exprs.len();
        let mut sort_keys = Vec::new();
        let mut order_idx = Vec::new();
        for o in order_by {
            let (idx, collation) = self.resolve_order_item(o, &s.targets, &cols, &mut exprs, s.distinct)?;
            if o.using.is_none() {
                let ty = if idx < cols.len() { cols[idx].ty.clone() } else { self.bind_expr(&o.expr)?.1 };
                check_sortable(&ty, true, o.expr.location())?;
            }
            if let Some(c) = cols.get(idx) {
                c.collation.settled()?;
            }
            order_idx.push(idx);
            let desc = if o.using.is_none() {
                o.desc
            } else {
                let ty = if idx < cols.len() { cols[idx].ty.clone() } else { self.bind_expr(&o.expr)?.1 };
                sort_desc(o, &ty)?
            };
            sort_keys.push(SortKey { expr: BExpr::Column(idx), desc, nulls_first: o.nulls_first.unwrap_or(desc), collation });
        }
        // transformDistinctOnClause(): the DISTINCT ON expressions (output
        // names and positions allowed, else resjunk columns) must match the
        // leading ORDER BY items; those not in ORDER BY are sorted after it
        let mut distinct_on = Vec::new();
        for e in &s.distinct_on {
            let item = ast::OrderItem { expr: e.clone(), desc: false, nulls_first: None, using: None };
            let (idx, _) = self.resolve_order_item(&item, &s.targets, &cols, &mut exprs, false).map_err(|mut err| {
                err.message = err.message.replace("ORDER BY", "DISTINCT ON");
                err
            })?;
            distinct_on.push((idx, e));
        }
        if !distinct_on.is_empty() {
            let keys: Vec<usize> = distinct_on.iter().map(|(i, _)| *i).collect();
            let lead = order_idx.len().min(keys.len());
            if let Some(bad) = order_idx[..lead].iter().position(|i| !keys.contains(i)) {
                let _ = bad;
                let loc = distinct_on.iter().find(|(i, _)| !order_idx[..lead].contains(i)).and_then(|(_, e)| e.location());
                return Err(errpos(
                    PgError::new(code::INVALID_COLUMN_REFERENCE, "SELECT DISTINCT ON expressions must match initial ORDER BY expressions"),
                    loc,
                ));
            }
            // (the planner sorts by the other ones after those)
        }

        // the window definitions, after the target list and ORDER BY
        let windows = if self.scope().windows.is_empty() { vec![] } else { self.transform_window_definitions()? };

        // transformLockingClause()
        for l in &locking {
            let what = if s.distinct || !s.distinct_on.is_empty() {
                "DISTINCT clause"
            } else if !s.group_by.is_empty() {
                "GROUP BY clause"
            } else if s.having.is_some() {
                "HAVING clause"
            } else if has_agg {
                "aggregate functions"
            } else if !self.scope().win_funcs.is_empty() {
                "window functions"
            } else if exprs.iter().any(crate::optimizer::has_set) {
                "set-returning functions in the target list"
            } else {
                self.check_locked_rels(l, &s.from)?;
                continue;
            };
            return pg_err!(code::FEATURE_NOT_SUPPORTED, "{} is not allowed with {what}", l.strength.name());
        }
        let mut marks: Vec<RowMark> = Vec::new();
        for e in &self.scopes.last().expect("the query's scope").entries {
            if e.marks.is_empty() {
                continue;
            }
            // make_outerjoininfo(), after reduce_outer_joins()
            if e.nullable && !matches!(&plan, Plan::Filter { qual, .. } if rejects_nulls(qual, e.offset..e.offset + e.cols.len())) {
                return pg_err!(code::FEATURE_NOT_SUPPORTED, "{} cannot be applied to the nullable side of an outer join", e.marks[0].strength.name());
            }
            marks.extend(e.marks.iter().map(|m| RowMark { key: m.key.iter().map(|k| k + e.offset).collect(), ..m.clone() }));
        }
        // the keys come after the columns
        let ncolumns = exprs.len();
        for m in marks.iter_mut() {
            for k in m.key.iter_mut() {
                exprs.push(BExpr::Column(*k));
                *k = exprs.len() - 1;
            }
        }
        // is_simple_subquery()
        let up = lock.is_some_and(|l| l.up)
            && s.locking.is_empty()
            && order_by.is_empty()
            && s.limit.is_none()
            && s.offset.is_none()
            && !exprs.iter().any(crate::optimizer::has_volatile);

        // Assemble the plan
        let group_count = self.scope().agg.as_ref().map(|a| a.group_exprs.len()).unwrap_or(0);
        let grouping_sets = self.scope().agg.as_ref().is_some_and(|a| !a.sets.is_empty());
        if has_agg {
            let mut agg = self.scope().agg.take().unwrap();
            // sets to group by are made below: their values come after the
            // columns
            if agg.group_exprs.iter().any(crate::optimizer::has_set) {
                let width = self.scope().width;
                let mut below: Vec<BExpr> = (0..width).map(BExpr::Column).collect();
                for k in agg.group_exprs.iter_mut().filter(|k| crate::optimizer::has_set(k)) {
                    below.push(std::mem::replace(k, BExpr::Column(below.len())));
                }
                plan = project_sets(plan, below);
            }
            plan = Plan::Agg { input: Box::new(plan), group_keys: agg.group_exprs, sets: agg.sets, aggs: agg.aggs, how: Default::default() };
            if let Some(h) = having {
                plan = Plan::Filter { input: Box::new(plan), qual: h };
            }
        }
        let funcs = std::mem::take(&mut self.scope().win_funcs);
        if !funcs.is_empty() {
            let sort_refs: Vec<BExpr> = order_idx.iter().map(|&i| exprs[i].clone()).chain((0..group_count - grouping_sets as usize).map(BExpr::Column)).collect();
            plan = window_agg_plan(plan, windows, funcs, sort_refs);
        }
        let mut junk = exprs.len() > ntargets && !up;
        debug_assert!(!up || ncolumns == ntargets);
        // make_sort_input_target(): sets that the rows are not sorted by are
        // made after that
        let set = crate::optimizer::has_set;
        let keyed = |i: &usize| set(&exprs[*i]);
        let late = !order_by.is_empty() && !s.distinct && exprs.iter().any(set) && !order_idx.iter().any(keyed) && !distinct_on.iter().any(|(i, _)| set(&exprs[*i]));
        let mut after = None;
        if late {
            // first the columns that are there already, then what the calls
            // read of the input
            let mut below: Vec<BExpr> = Vec::new();
            let mut place = vec![0; exprs.len()];
            for (i, e) in exprs.iter().enumerate().filter(|(_, e)| !set(e)) {
                place[i] = below.len();
                below.push(e.clone());
            }
            let top = exprs[..ntargets].iter().enumerate().map(|(i, e)| if set(e) { pass_leaves(e, &mut below) } else { BExpr::Column(place[i]) }).collect();
            for k in sort_keys.iter_mut() {
                k.expr = k.expr.map_columns(&|i| place[i]);
            }
            for (i, _) in distinct_on.iter_mut() {
                *i = place[*i];
            }
            exprs = below;
            after = Some(top);
        }
        plan = project_sets(plan, exprs);
        if s.distinct {
            for (i, c) in cols.iter().enumerate() {
                let loc = match s.targets.get(i) {
                    Some(SelectItem::Expr { expr, .. }) => expr.location(),
                    _ => None,
                };
                check_sortable(&c.ty, false, loc)?;
                c.collation.settled()?;
            }
            plan = Plan::Unique { input: Box::new(plan), width: ntargets };
        }
        if !sort_keys.is_empty() {
            plan = Plan::Sort { input: Box::new(plan), keys: sort_keys, presorted: 0, keep: None };
        }
        if !distinct_on.is_empty() {
            plan = Plan::DistinctOn { input: Box::new(plan), keys: distinct_on.iter().map(|(i, _)| *i).collect(), sorted: false };
        }
        if let Some(top) = after {
            plan = project_sets(plan, top);
            junk = false;
        }
        if up {
            self.marks_up = marks;
        } else if !marks.is_empty() || lock_node {
            plan = Plan::LockRows { input: Box::new(plan), marks, alone: false };
        }
        if tail {
            // LIMIT sees no columns of this query: its scope takes the place
            // of the query's own, as the executor evaluates it at that level
            let me = self.scopes.pop().expect("the query's scope");
            let r = self.bind_limit(plan, s);
            self.scopes.push(me);
            plan = r?;
        }
        if junk {
            plan = Plan::Trim { input: Box::new(plan), width: ntargets };
        }
        Ok(Query { plan, columns: cols })
    }

    /// The tables a locking clause names must be there, and be tables
    fn check_locked_rels(&mut self, l: &ast::LockingClause, from: &[FromItem]) -> PgResult<()> {
        // the range table: the name of each item, and what it is if its rows
        // cannot be locked
        fn walk(b: &Binder, f: &FromItem, out: &mut Vec<(String, Option<&'static str>)>) {
            match f {
                FromItem::Table { name, alias, .. } => {
                    let kind = if b.ctes.iter().any(|c| c.name == *name) {
                        Some("a WITH query")
                    } else if !b.no_vars && b.session.transitions.iter().any(|t| t.name == *name) {
                        Some("a named tuplestore")
                    } else {
                        None
                    };
                    out.push((alias.clone().unwrap_or_else(|| names::bare(name).to_string()), kind));
                }
                FromItem::Subquery { alias, .. } => {
                    if !alias.is_empty() {
                        out.push((alias.clone(), None));
                    }
                }
                FromItem::Function { name, alias, .. } => out.push((alias.clone().unwrap_or_else(|| names::of_call(name).1.to_string()), Some("a function"))),
                FromItem::JsonTable(t) => out.push((t.refname().to_string(), Some("a table function"))),
                FromItem::Join { left, right, alias, using_alias, .. } => {
                    walk(b, left, out);
                    walk(b, right, out);
                    out.extend(using_alias.iter().chain(alias.iter().map(|a| &a.0)).map(|u| (u.clone(), Some("a join"))));
                }
            }
        }
        let what = l.strength.name();
        let mut table = Vec::new();
        from.iter().for_each(|f| walk(self, f, &mut table));
        for (name, qualified, loc) in &l.rels {
            if *qualified {
                return Err(errpos(PgError::new(code::SYNTAX_ERROR, format!("{what} must specify unqualified relation names")), loc.get()));
            }
            match table.iter().find(|t| t.0 == *name) {
                None => return Err(errpos(PgError::new(code::UNDEFINED_TABLE, format!("relation \"{name}\" in {what} clause not found in FROM clause")), loc.get())),
                Some((_, Some(kind))) => return Err(errpos(PgError::new(code::FEATURE_NOT_SUPPORTED, format!("{what} cannot be applied to {kind}")), loc.get())),
                Some(_) => {}
            }
        }
        Ok(())
    }

    /// The row lock an item of the FROM list gets, by the name it goes by
    /// (applyLockingClause(): the strongest one)
    fn lock_of(&self, name: &str) -> Option<PushedLock> {
        let clauses = || self.locking.iter().filter(|l| l.rels.is_empty() || l.rels.iter().any(|r| r.0 == name && !r.1));
        Some(PushedLock { strength: clauses().map(|l| l.strength).max()?, wait: clauses().map(|l| l.wait).max()?, up: true })
    }

    fn bind_limit(&mut self, mut plan: Plan, s: &SelectStmt) -> PgResult<Plan> {
        if s.limit.is_none() && s.offset.is_none() {
            return Ok(plan);
        }
        self.push_empty_scope("LIMIT");
        let bind = |b: &mut Self, e: &Option<Expr>, what: &str| -> PgResult<Option<BExpr>> {
            match e {
                None => Ok(None),
                Some(e) => {
                    let (x, t) = b.bind_expr(e)?;
                    if !(t.is_integer() || t == DataType::Unknown || t.is_float()) {
                        return pg_err!(code::DATATYPE_MISMATCH, "argument of {what} must be type bigint, not type {}", t.name());
                    }
                    Ok(Some(b.coerce(x, &t, &DataType::Int8, false)?))
                }
            }
        };
        let limit = bind(self, &s.limit, "LIMIT");
        self.set_expr_kind("OFFSET");
        let offset = bind(self, &s.offset, "OFFSET");
        self.pop_scope();
        plan = Plan::Limit { input: Box::new(plan), limit: limit?, offset: offset? };
        Ok(plan)
    }

    /// GROUP BY items: ordinal, output alias, or input expression
    /// (findTargetlistEntrySQL92: input columns take precedence over aliases).
    fn resolve_group_item(&mut self, g: &Expr, targets: &[SelectItem]) -> PgResult<Expr> {
        if let Expr::Literal(Literal::Integer(n), at) = g {
            let n: usize = n.parse().unwrap_or(0);
            // (a star stands for its columns)
            let mut all: Vec<Expr> = Vec::new();
            for t in targets {
                match t {
                    SelectItem::Expr { expr, .. } => all.push(expr.clone()),
                    SelectItem::Star(qual, _) => {
                        for ent in self.scope().entries.clone() {
                            if qual.as_ref().is_some_and(|q| !self.is_entry(&ent, names::explicit(q), names::bare(q))) {
                                continue;
                            }
                            let own = ent.alias.is_empty() || ent.alias.starts_with('*');
                            let seen = ent.cols.iter().filter(|c| !(c.hidden && qual.is_none() || c.attnum == NOT_IN_STAR));
                            all.extend(seen.map(|c| Expr::ColumnRef(if own { vec![c.name.clone()] } else { vec![ent.alias.clone(), c.name.clone()] }, Loc::NONE)));
                        }
                    }
                }
            }
            return match all.into_iter().nth(n.wrapping_sub(1)) {
                Some(e) => Ok(e),
                _ => Err(errpos(PgError::new(code::INVALID_COLUMN_REFERENCE, format!("GROUP BY position {n} is not in select list")), at.get())),
            };
        }
        if let Expr::ColumnRef(parts, _) = g
            && parts.len() == 1 && self.find_column(&parts[0]).is_none() {
                for t in targets {
                    if let SelectItem::Expr { expr, alias: Some(a) } = t
                        && a == &parts[0] {
                            return Ok(expr.clone());
                        }
                }
            }
        Ok(g.clone())
    }

    /// ORDER BY items: ordinal, output column name, or expression
    /// (output names take precedence here, unlike GROUP BY).
    fn resolve_order_item(
        &mut self,
        o: &ast::OrderItem,
        targets: &[SelectItem],
        cols: &[OutputColumn],
        exprs: &mut Vec<BExpr>,
        distinct: bool,
    ) -> PgResult<(usize, crate::plan::SortCollation)> {
        let _ = targets;
        if let Expr::Literal(Literal::Integer(n), _) = &o.expr {
            let n: usize = n.parse().unwrap_or(0);
            if n == 0 || n > cols.len() {
                return Err(errpos(PgError::new(code::INVALID_COLUMN_REFERENCE, format!("ORDER BY position {n} is not in select list")), o.expr.location()));
            }
            return Ok((n - 1, cols[n - 1].collation.shown(&cols[n - 1].ty)));
        }
        if let Expr::ColumnRef(parts, _) = &o.expr
            && parts.len() == 1 {
                let matches: Vec<usize> = cols.iter().enumerate().filter(|(_, c)| c.name == parts[0]).map(|(i, _)| i).collect();
                if matches.len() > 1 {
                    // identical expressions are fine (e.g. SELECT a, a ... ORDER BY a)
                    let first = &exprs[matches[0]];
                    if !matches.iter().all(|&i| &exprs[i] == first) {
                        return pg_err!(code::AMBIGUOUS_COLUMN, "ORDER BY \"{}\" is ambiguous", parts[0]);
                    }
                }
                if let Some(&i) = matches.first() {
                    return Ok((i, cols[i].collation.shown(&cols[i].ty)));
                }
            }
        let (b, ty) = self.bind_expr(&o.expr)?;
        crate::collate::last().settled()?;
        let collation = crate::collate::last().shown(&ty);
        if let Some(i) = exprs.iter().position(|e| e == &b) {
            return Ok((i, collation));
        }
        if distinct {
            return pg_err!(code::INVALID_COLUMN_REFERENCE, "for SELECT DISTINCT, ORDER BY expressions must appear in select list");
        }
        exprs.push(b);
        Ok((exprs.len() - 1, collation))
    }

    fn bind_set_op(&mut self, s: &SelectStmt) -> PgResult<Query> {
        let Some((op, all, right_stmt)) = &s.set_op else { unreachable!() };
        let (op, all) = (*op, *all);
        let left = if s.values.is_empty() { self.bind_select_arm(s, false, None)? } else { self.bind_values(s, false)? };
        // (it may have a WITH clause of its own)
        let right = if right_stmt.with.is_some() { self.bind_query(right_stmt, false)? } else { self.bind_select_raw(right_stmt)? };
        let opname = match op {
            ast::SetOp::Union => "UNION",
            ast::SetOp::Intersect => "INTERSECT",
            ast::SetOp::Except => "EXCEPT",
        };
        if left.columns.len() != right.columns.len() {
            // transformSetOperationTree(): at exprLocation(rtargetlist)
            return Err(errpos(
                PgError::new(code::SYNTAX_ERROR, format!("each {opname} query must have the same number of columns")),
                target_expr(right_stmt, 0).and_then(|e| e.location()),
            ));
        }
        let mut types = Vec::new();
        let mut collations = Vec::new();
        for (i, (l, r)) in left.columns.iter().zip(&right.columns).enumerate() {
            let (le, re) = (arm_target_expr(s, i), target_expr(right_stmt, i));
            let t = select_common_type_at(&[l.ty.clone(), r.ty.clone()], opname, &[le.and_then(|e| e.location()), re.and_then(|e| e.location())])?;
            // an unknown literal arm is coerced at parse time, at its own location
            for (c, e) in [(l, le), (r, re)] {
                if let (DataType::Unknown, Some(Expr::Literal(Literal::String(v), loc))) = (&c.ty, e) {
                    if t != DataType::Unknown && t != DataType::Text {
                        self.coerce(BExpr::Const(Datum::Text(v.clone())), &DataType::Unknown, &t, false).map_err(|er| errpos(er, loc.get()))?;
                    }
                }
            }
            // select_common_collation()
            let mut state = l.collation;
            state.merge(r.collation)?;
            if !(op == ast::SetOp::Union && all) {
                state.settled()?;
            }
            collations.push(if state.strength == crate::collate::Strength::Conflict { state } else { crate::collate::State::implicit(state.of(&t), None) });
            types.push(t);
        }
        let cast_side = |q: Query, types: &[DataType]| -> PgResult<Plan> {
            if q.columns.iter().zip(types).all(|(c, t)| &c.ty == t) {
                return Ok(q.plan);
            }
            let exprs = q
                .columns
                .iter()
                .zip(types)
                .enumerate()
                .map(|(i, (c, t))| {
                    if &c.ty == t {
                        BExpr::Column(i)
                    } else {
                        BExpr::Cast { expr: Box::new(BExpr::Column(i)), from: c.ty.clone(), to: t.clone(), explicit: false }
                    }
                })
                .collect();
            Ok(Plan::Project { input: Box::new(q.plan), exprs })
        };
        let columns: Vec<OutputColumn> = left
            .columns
            .iter()
            .zip(types.iter().zip(collations))
            .map(|(c, (t, collation))| OutputColumn { name: c.name.clone(), ty: t.clone(), table_oid: None, attnum: None, collation })
            .collect();
        if !all {
            // the output columns are hashed or sorted
            for (i, t) in types.iter().enumerate() {
                let loc = match s.targets.get(i) {
                    Some(SelectItem::Expr { expr, .. }) => expr.location(),
                    _ => None,
                };
                check_sortable(t, false, loc)?;
            }
        }
        let lp = cast_side(left, &types)?;
        let rp = cast_side(right, &types)?;
        let can = |method: u32| types.iter().all(|t| has_method(self.catalog, t, method));
        let by = crate::plan::SetBy { width: types.len(), hash: can(crate::opclasscmds::HASH), sort: can(crate::opclasscmds::BTREE), sorted: false };
        let plan = Plan::SetOp { op, all, left: Box::new(lp), right: Box::new(rp), by };
        self.bind_result_order(plan, columns, s)
    }

    /// transformValuesClause() for several rows: a column's type is the
    /// common type of its expressions in all rows.
    fn bind_values(&mut self, s: &SelectStmt, tail: bool) -> PgResult<Query> {
        self.push_empty_scope("VALUES");
        let r = self.bind_values_lists(&s.values);
        self.pop_scope();
        let (rows, columns) = r?;
        let plan = Plan::ValuesScan { rows };
        if tail { self.bind_result_order(plan, columns, s) } else { Ok(Query { plan, columns }) }
    }

    /// transformExpressionList(): name.* and (row).* in a list of VALUES
    /// stand for the fields
    pub fn expand_stars(&mut self, items: &[Expr]) -> PgResult<Vec<Expr>> {
        let mut out = Vec::with_capacity(items.len());
        for i in items {
            let (row, vars) = match i {
                Expr::ColumnRef(p, loc) if is_star(i) => (Expr::ColumnRef(p[..p.len() - 1].to_vec(), *loc), Some(&p[..p.len() - 1])),
                Expr::Field { expr, .. } if is_star(i) => ((**expr).clone(), None),
                _ => {
                    out.push(i.clone());
                    continue;
                }
            };
            let of_variable = match (self.variables(), vars) {
                (Some(v), Some(p)) => v.fields(p)?.map(|f| f.into_iter().map(|x| x.0).collect::<Vec<_>>()),
                _ => None,
            };
            let names = match of_variable {
                Some(n) => n,
                None => match (crate::parse_expr::Transformer { ps: self }).expand_row(&row) {
                    Ok(f) => f.into_iter().map(|x| x.1).collect(),
                    // the reference itself has the better error
                    Err(_) if vars.is_some() => {
                        out.push(i.clone());
                        continue;
                    }
                    Err(e) => return Err(errpos(e, i.location())),
                },
            };
            out.extend(names.into_iter().map(|name| match &row {
                Expr::ColumnRef(p, loc) if vars.is_some() => Expr::ColumnRef(p.iter().cloned().chain([name]).collect(), *loc),
                r => Expr::Field { expr: Box::new(r.clone()), name, loc: Loc::NONE },
            }));
        }
        Ok(out)
    }

    fn bind_values_lists(&mut self, lists: &[Vec<Expr>]) -> PgResult<(Vec<Vec<BExpr>>, Vec<OutputColumn>)> {
        let expanded: Vec<Vec<Expr>>;
        let lists = if lists.iter().flatten().any(is_star) {
            expanded = lists.iter().map(|l| self.expand_stars(l)).collect::<PgResult<_>>()?;
            if expanded.iter().any(|l| l.len() != expanded[0].len()) {
                return pg_err!(code::SYNTAX_ERROR, "VALUES lists must all be the same length");
            }
            &expanded
        } else {
            lists
        };
        let mut rows = Vec::with_capacity(lists.len());
        let mut states: Vec<crate::collate::State> = vec![];
        for l in lists {
            let mut row: Vec<Typed> = Vec::with_capacity(l.len());
            for (c, e) in l.iter().enumerate() {
                row.push(self.bind_expr(e)?);
                match states.get_mut(c) {
                    Some(s) => crate::collate::State::merge(s, crate::collate::last())?,
                    None => states.push(crate::collate::last()),
                }
            }
            rows.push(row);
        }
        let mut out: Vec<Vec<BExpr>> = lists.iter().map(|l| Vec::with_capacity(l.len())).collect();
        let mut columns = Vec::new();
        for c in (0..lists[0].len()).rev() {
            // columns are taken off the end of each row
            let cells: Vec<Typed> = rows.iter_mut().map(|r| r.pop().expect("equal lengths")).collect();
            let types: Vec<DataType> = cells.iter().map(|x| x.1.clone()).collect();
            let locs: Vec<Option<usize>> = lists.iter().map(|l| l[c].location()).collect();
            let mut ty = select_common_type_at(&types, "VALUES", &locs)?;
            if ty == DataType::Unknown {
                ty = DataType::Text;
            }
            for (k, (e, from)) in cells.into_iter().enumerate() {
                let e = if from == ty { e } else { self.coerce(e, &from, &ty, false).map_err(|er| assign_errpos(er, &lists[k][c]))? };
                out[k].push(e);
            }
            columns.push(OutputColumn { name: format!("column{}", c + 1), ty, table_oid: None, attnum: None, collation: states[c] });
        }
        out.iter_mut().for_each(|r| r.reverse());
        columns.reverse();
        Ok((out, columns))
    }

    /// ORDER BY and LIMIT over the output columns of a set operation or
    /// VALUES
    fn bind_result_order(&mut self, mut plan: Plan, columns: Vec<OutputColumn>, s: &SelectStmt) -> PgResult<Query> {
        if !s.order_by.is_empty() {
            // ORDER BY over the set-op output columns
            let mut scope = Scope::new();
            scope.entries.push(RangeEntry {
                alias: String::new(),
                table_oid: None,
                cols: columns
                    .iter()
                    .map(|c| ScopeCol { name: c.name.clone(), ty: c.ty.clone(), hidden: false, attnum: None, collation: c.collation })
                    .collect(),
                offset: 0, scalar: false, nullable: false, marks: vec![], row_type: 0, perm: None, oid_col: None, ctid: None, bad_join: false, back: vec![], traced: None,
            });
            scope.width = columns.len();
            scope.mode = Mode::NoAgg("ORDER BY");
            self.scopes.push(scope);
            let mut keys = Vec::new();
            for o in &s.order_by {
                let (e, ty) = if let Expr::Literal(Literal::Integer(n), _) = &o.expr {
                    let n: usize = n.parse().unwrap_or(0);
                    if n == 0 || n > columns.len() {
                        self.scopes.pop();
                        return pg_err!(code::INVALID_COLUMN_REFERENCE, "ORDER BY position {n} is not in select list");
                    }
                    // (a column without a collation: the sort would fail)
                    if columns[n - 1].collation.strength == crate::collate::Strength::Conflict {
                        self.scopes.pop();
                        return Err(crate::collate::undetermined("string comparison"));
                    }
                    crate::collate::set_last(columns[n - 1].collation);
                    (BExpr::Column(n - 1), columns[n - 1].ty.clone())
                } else {
                    match self.bind_expr(&o.expr) {
                        Ok(e) => e,
                        Err(err) => {
                            self.scopes.pop();
                            return Err(err);
                        }
                    }
                };
                let desc = match crate::collate::last().settled().and_then(|()| sort_desc(o, &ty)) {
                    Ok(d) => d,
                    Err(err) => {
                        self.scopes.pop();
                        return Err(err);
                    }
                };
                keys.push(SortKey { expr: e, desc, nulls_first: o.nulls_first.unwrap_or(desc), collation: crate::collate::last().shown(&ty) });
            }
            self.scopes.pop();
            plan = Plan::Sort { input: Box::new(plan), keys, presorted: 0, keep: None };
        }
        plan = self.bind_limit(plan, s)?;
        Ok(Query { plan, columns })
    }

    /// CREATE VIEW: the text that says what a `*` stands for. Columns that
    /// have no name of their own (duplicates) leave it as it is
    fn note_star(&mut self, entries: &[RangeEntry], qual: Option<&str>, at: (Loc, Loc)) {
        let (Some(start), Some(end)) = (at.0.get(), at.1.get()) else { return };
        let mut names: Vec<(String, String)> = Vec::new();
        for ent in entries.iter().filter(|e| qual.is_none_or(|q| self.is_entry(e, names::explicit(q), names::bare(q)))) {
            for c in ent.cols.iter().filter(|c| (!c.hidden || qual.is_some()) && c.attnum != NOT_IN_STAR) {
                let alias = if ent.alias.starts_with('*') { String::new() } else { ent.alias.clone() };
                names.push((alias, c.name.clone()));
            }
        }
        let bare = |n: &str| entries.iter().flat_map(|e| &e.cols).filter(|c| c.name == n && !c.hidden).count();
        let unclear = names.iter().enumerate().any(|(i, n)| names[..i].contains(n) || (n.0.is_empty() && bare(&n.1) > 1));
        if unclear || names.is_empty() {
            return;
        }
        let q = crate::pgcat::quote_identifier;
        let list: Vec<String> = names.iter().map(|(a, n)| if a.is_empty() { q(n) } else { format!("{}.{}", q(a), q(n)) }).collect();
        if let Some(s) = &mut self.stars {
            s.push((start, end, list.join(", ")));
        }
    }

    fn bind_target(&mut self, t: &SelectItem) -> PgResult<Vec<(BExpr, OutputColumn)>> {
        match t {
            SelectItem::Star(qual, at) => {
                let entries = self.scopes.last().unwrap().entries.clone();
                if entries.is_empty() && qual.is_none() {
                    return pg_err!(code::SYNTAX_ERROR, "SELECT * with no tables specified is not valid");
                }
                let mut out = Vec::new();
                let mut found = false;
                for ent in &entries {
                    if let Some(q) = qual
                        && !self.is_entry(ent, names::explicit(q), names::bare(q)) {
                            continue;
                        }
                    found = true;
                    if let Some(k) = ent.perm {
                        self.needs[k].mode |= crate::acl::SELECT;
                    }
                    for (ci, c) in ent.cols.iter().enumerate() {
                        if c.hidden && qual.is_none() || c.attnum == NOT_IN_STAR {
                            continue;
                        }
                        if let (Some(k), Some(n)) = (ent.perm, c.attnum) {
                            self.mark_column(k, n as usize - 1);
                        }
                        if !ent.back.is_empty() {
                            self.mark(0, ent.offset + ci);
                        }
                        if self.scope().mode != Mode::PostAgg {
                            // by position: names may repeat (?column?, joined tables)
                            out.push((
                                BExpr::Column(ent.offset + ci),
                                OutputColumn { name: c.name.clone(), ty: c.ty.clone(), table_oid: ent.table_oid, attnum: c.attnum, collation: c.collation },
                            ));
                            continue;
                        }
                        // bind through a ColumnRef so GROUP BY checks apply
                        let cref = Expr::ColumnRef(vec![ent.alias.clone(), c.name.clone()], Loc::NONE);
                        let (e, ty) = if ent.alias.is_empty() || ent.alias.starts_with('*') {
                            self.bind_expr(&Expr::ColumnRef(vec![c.name.clone()], Loc::NONE))?
                        } else {
                            self.bind_expr(&cref)?
                        };
                        out.push((e, OutputColumn { name: c.name.clone(), ty, table_oid: ent.table_oid, attnum: c.attnum, collation: c.collation }));
                    }
                }
                if !found
                    && let Some(q) = qual
                    && let Some(vars) = self.variables()
                    && let Some(fields) = vars.fields(std::slice::from_ref(q))?
                {
                    return Ok(fields
                        .into_iter()
                        .map(|(name, i, ty)| {
                            self.variable_node(i, ty.clone());
                            (BExpr::Param(i), OutputColumn { name, ty, table_oid: None, attnum: None, collation: Default::default() })
                        })
                        .collect());
                }
                if !found
                    && let Some(q) = qual
                    && let Some(e) = self.scopes.iter().rev().skip(1).find_map(|s| s.entries.iter().find(|e| self.is_entry(e, names::explicit(q), names::bare(q)))).cloned()
                {
                    // a relation of an outer query
                    for c in &e.cols {
                        let (x, ty) = self.bind_expr(&Expr::ColumnRef(vec![names::bare(q).to_string(), c.name.clone()], Loc::NONE))?;
                        out.push((x, OutputColumn { name: c.name.clone(), ty, table_oid: e.table_oid, attnum: c.attnum, collation: c.collation }));
                    }
                    return Ok(out);
                }
                // an argument whose type is composite
                if !found
                    && let Some(q) = qual
                    && self.session.fn_args.is_some()
                    && let row = Expr::ColumnRef(vec![names::bare(q).to_string()], at.0)
                    && let Ok(nodes) = (crate::parse_expr::Transformer { ps: self }).expand_row(&row)
                {
                    let mut out = Vec::new();
                    for (n, name) in nodes {
                        let (e, ty) = self.exec_node(n)?;
                        out.push((e, OutputColumn { name, ty, table_oid: None, attnum: None, collation: Default::default() }));
                    }
                    return Ok(out);
                }
                if !found {
                    let q = qual.clone().unwrap_or_default();
                    return Err(errpos(self.missing_rte(&q), at.0.get()));
                }
                if self.stars.is_some() {
                    self.note_star(&entries, qual.as_deref(), *at);
                }
                Ok(out)
            }
            // ExpandRowReference()
            SelectItem::Expr { expr: Expr::Field { expr, name, loc }, .. } if name == "*" => {
                let nodes = crate::parse_expr::Transformer { ps: self }.expand_row(expr).map_err(|e| if e.position.is_none() { errpos(e, expr.location().or(loc.get())) } else { e })?;
                let mut out = Vec::new();
                for (n, name) in nodes {
                    let (e, ty) = self.exec_node(n)?;
                    out.push((e, OutputColumn { name, ty, table_oid: None, attnum: None, collation: Default::default() }));
                }
                Ok(out)
            }
            SelectItem::Expr { expr, alias } => {
                let (e, ty) = self.bind_expr(expr)?;
                let collation = crate::collate::last();
                // (a subquery has the name of its column, which * or VALUES
                // do not say)
                let below = match (expr, &e) {
                    (Expr::ScalarSubquery(q, _), BExpr::SubLink { plan, .. }) if !matches!(q.targets.first(), Some(SelectItem::Expr { .. })) => plan.columns.first().map(|c| c.name.clone()),
                    _ => None,
                };
                let name = alias.clone().or(below).unwrap_or_else(|| figure_colname(expr));
                let (table_oid, attnum) = self.column_origin(expr);
                Ok(vec![(e, OutputColumn { name, ty, table_oid, attnum, collation })])
            }
        }
    }

    fn column_origin(&self, e: &Expr) -> (Option<u32>, Option<i16>) {
        if let Expr::ColumnRef(parts, _) = e {
            let scope = self.scopes.last().unwrap();
            let (alias, name) = match parts.as_slice() {
                [n] => (None, n),
                [a, n] => (Some(a), n),
                _ => return (None, None),
            };
            for ent in &scope.entries {
                if alias.is_some_and(|a| a != &ent.alias) {
                    continue;
                }
                if let Some(c) = ent.cols.iter().find(|c| &c.name == name && (alias.is_some() || !c.hidden)) {
                    return (ent.table_oid, c.attnum);
                }
            }
        }
        (None, None)
    }

    // ------------------------------------------------------------------
    // FROM
    // ------------------------------------------------------------------

    /// Bind a query in FROM: without LATERAL, the FROM items before it
    /// cannot be referenced, and don't hide names of outer queries.
    fn without_siblings<T>(&mut self, f: impl FnOnce(&mut Self) -> T) -> T {
        let s = self.scope();
        let saved = std::mem::take(&mut s.entries);
        let active = std::mem::replace(&mut s.lateral, false);
        let hidden = std::mem::replace(&mut s.siblings, saved);
        let r = f(self);
        let s = self.scope();
        s.entries = std::mem::replace(&mut s.siblings, hidden);
        s.lateral = active;
        r
    }

    fn lateral_item<T>(&mut self, f: impl FnOnce(&mut Self) -> T) -> T {
        let active = std::mem::replace(&mut self.scope().lateral, true);
        let r = f(self);
        self.scope().lateral = active;
        r
    }

    fn bind_from_item(&mut self, item: &FromItem) -> PgResult<(Plan, Vec<RangeEntry>, usize)> {
        let mut r = self.any_from_item(item)?;
        if self.in_rule {
            let mut p = &mut r.0;
            while let Plan::Filter { input, .. } | Plan::Project { input, .. } = p {
                p = input;
            }
            match p {
                Plan::SeqScan { rel, .. } | Plan::Values { rel, .. } | Plan::FunctionScan { rel, .. } | Plan::CteScan { rel, .. } => std::sync::Arc::make_mut(rel).rule = true,
                Plan::Append(a) => std::sync::Arc::make_mut(&mut a.rel).rule = true,
                _ => {}
            }
        }
        Ok(r)
    }

    fn any_from_item(&mut self, item: &FromItem) -> PgResult<(Plan, Vec<RangeEntry>, usize)> {
        crate::stack::check_stack_depth()?;
        match item {
            FromItem::Table { name, alias, col_aliases, loc, .. } if self.ctes.iter().any(|c| &c.name == name) => {
                let k = self.ctes.iter().rposition(|c| &c.name == name).unwrap();
                self.ctes[k].used = true;
                let cte = self.ctes[k].clone();
                let up = cte.bound.as_ref().map_or(0, |b| self.scopes.len() - 1 - b.2);
                if let (Some(l), Some(b)) = (&self.levels, &cte.bound) {
                    l.borrow_mut().cte(b.2, name);
                }
                let (plan, mut cols) = match &cte.worktable {
                    Some((usize::MAX, _)) => {
                        return Err(errpos(
                            PgError::new(code::INVALID_RECURSION, format!("recursive reference to query \"{name}\" must not appear within its non-recursive term")),
                            loc.get(),
                        ));
                    }
                    // the recursive reference: the work table
                    Some((id, cols)) => (Plan::WorkTableScan { id: *id, rel: Default::default() }, cols.clone()),
                    None if cte.dml.is_some() || cte.result.is_some() => {
                        if cte.result.is_none() {
                            self.describe_cte(k, &[])?;
                        }
                        let result = self.ctes[k].result.clone().expect("described");
                        let Some(columns) = result.columns else {
                            return Err(errpos(PgError::new(code::FEATURE_NOT_SUPPORTED, format!("WITH query \"{name}\" does not have a RETURNING clause")), loc.get()));
                        };
                        if cte.running && result.rows.is_none() {
                            return pg_err!(code::INTERNAL_ERROR, "WITH query \"{name}\" has not run yet");
                        }
                        let rows = result.rows.map(|r| (*r).clone()).unwrap_or_default();
                        (Plan::Values { rows, rel: Default::default() }, columns)
                    }
                    None if let Some((id, cols, _)) = &cte.bound => (Plan::CteScan { id: *id, up, correlated: true, rows: None, rel: Default::default() }, cols.clone()),
                    None => {
                        let mut q = self.without_siblings(|b| b.bind_cte(k))?;
                        // it is not inlined
                        let mut p = &mut q.plan;
                        while let Plan::Trim { input, .. } | Plan::Limit { input, .. } = p {
                            p = input;
                        }
                        if let Plan::LockRows { alone, .. } = p {
                            *alone = true;
                        }
                        (Plan::SubqueryScan { query: Box::new(Query { plan: q.plan, columns: q.columns.clone() }), rel: Default::default() }, q.columns)
                    }
                };
                if cte.columns.len() > cols.len() {
                    return Err(errpos(
                        PgError::new(code::INVALID_COLUMN_REFERENCE, format!("WITH query \"{}\" has {} columns available but {} columns specified", cte.name, cols.len(), cte.columns.len())),
                        cte.loc.get(),
                    ));
                }
                for (c, n) in cols.iter_mut().zip(&cte.columns) {
                    c.name = n.clone();
                }
                // (in queries inside the one that has the WITH clause)
                let starred = if up > 0 || cte.worktable.is_some() { cols.len() - cte.added.len() } else { cols.len() };
                let scols: Vec<ScopeCol> = cols.iter().enumerate().map(|(i, c)| ScopeCol { name: c.name.clone(), ty: c.ty.clone(), hidden: false, attnum: if i < starred { None } else { NOT_IN_STAR }, collation: c.collation }).collect();
                let width = scols.len();
                let mut ent = RangeEntry { alias: alias.clone().unwrap_or_else(|| name.clone()), table_oid: None, cols: scols, offset: 0, scalar: false, nullable: false, marks: vec![], row_type: 0, perm: None, oid_col: None, ctid: None, bad_join: false, back: vec![], traced: None };
                apply_col_aliases(&mut ent, col_aliases)?;
                let mut plan = plan;
                if let Plan::WorkTableScan { rel, .. } | Plan::SubqueryScan { rel, .. } | Plan::CteScan { rel, .. } = &mut plan {
                    *rel = ent.rel(name);
                }
                if let Plan::Values { rel, .. } = &mut plan {
                    *rel = Rel { cte: true, ..(*ent.rel(name)).clone() }.into();
                }
                Ok((plan, vec![ent], width))
            }
            FromItem::Table { name, alias, col_aliases, .. } if self.session.transitions.iter().any(|t| t.name == *name) && !self.no_vars => {
                let t = self.session.transitions.iter().find(|t| t.name == *name).expect("found").clone();
                let cols: Vec<ScopeCol> = t.columns.iter().map(|(n, ty)| ScopeCol { name: n.clone(), ty: ty.clone(), hidden: false, attnum: None, collation: Default::default() }).collect();
                let width = cols.len();
                let mut ent = RangeEntry { alias: alias.clone().unwrap_or_else(|| name.clone()), table_oid: None, cols, offset: 0, scalar: false, nullable: false, marks: vec![], row_type: 0, perm: None, oid_col: None, ctid: None, bad_join: false, back: vec![], traced: None };
                apply_col_aliases(&mut ent, col_aliases)?;
                Ok((Plan::Values { rows: (*t.rows).clone(), rel: ent.rel(name) }, vec![ent], width))
            }
            FromItem::Table { name, alias, col_aliases, loc, only } => {
                let name = names::settle(name);
                if names::elsewhere(name) {
                    return Err(errpos(names::of_another(name), loc.get()));
                }
                // pg_catalog comes first on the search path, then public
                if let Some(def) = crate::syscat::lookup(name).filter(|d| d.sql.is_empty()) {
                    let cols = crate::syscat::columns(def);
                    let mut ent = RangeEntry {
                        alias: alias.clone().unwrap_or_else(|| def.name.to_string()),
                        table_oid: Some(def.oid),
                        cols: cols
                            .iter()
                            .enumerate()
                            .map(|(i, (n, ty))| ScopeCol { name: n.clone(), ty: ty.clone(), hidden: false, attnum: Some(i as i16 + 1), collation: Default::default() })
                            .collect(),
                        offset: 0, scalar: false, nullable: false, marks: vec![], row_type: 0, perm: None, oid_col: None, ctid: None, bad_join: false, back: vec![], traced: None,
                    };
                    apply_col_aliases(&mut ent, col_aliases)?;
                    ent.perm = self.need(def.oid, def.name, if def.kind == 'v' { crate::acl::Kind::View } else { crate::acl::Kind::Table }, cols.iter().map(|c| c.0.clone()).collect(), false);
                    let rel = Rel { system: true, ..(*ent.rel(def.name)).clone() };
                    // these are tables: nothing of them is in the catalog
                    if let Some(table) = crate::large::name_of(def.oid) {
                        let scan = Plan::SeqScan { table: table.to_string(), rel: rel.into() };
                        if def.oid == crate::large::CLASS {
                            return Ok((scan, vec![ent], cols.len()));
                        }
                        let acl = BExpr::Cat { func: crate::syscat::CatFunc::Large("lomacl"), args: vec![BExpr::Column(2)], ty: cols[2].1.clone() };
                        return Ok((Plan::Project { input: Box::new(scan), exprs: vec![BExpr::Column(0), BExpr::Column(1), acl] }, vec![ent], cols.len()));
                    }
                    let rows = crate::syscat::rows(def, self.catalog, self.session);
                    return Ok((Plan::Values { rows, rel: rel.into() }, vec![ent], cols.len()));
                }
                // parserOpenTable(): at the RangeVar
                // a view: its query, bound on its own (ApplyRetrieveRule)
                let system = match crate::syscat::lookup(name) {
                    Some(d) => system_view(self.catalog, d)?,
                    None => None,
                };
                if let Some(v) = system.as_deref().or_else(|| self.catalog.views.get(name)) {
                    if self.view_depth > 32 {
                        return pg_err!("42P17", "infinite recursion detected in rules for relation \"{name}\"");
                    }
                    if self.policies.contains(&v.oid) {
                        return pg_err!("42P17", "infinite recursion detected in rules for relation \"{}\"", names::bare(name));
                    }
                    let locked = self.lock_of(alias.as_deref().unwrap_or(names::bare(name))).is_some();
                    let perm = self.need(v.oid, name, crate::acl::Kind::View, v.columns.iter().map(|c| c.0.clone()).collect(), locked);
                    let reader = std::mem::replace(&mut self.as_role, v.reads_as(&self.catalog.sec));
                    let below = self.below;
                    self.below += self.scopes.len();
                    let saved_scopes = std::mem::replace(&mut self.scopes, vec![Scope::new()]);
                    let saved_ctes = std::mem::take(&mut self.ctes);
                    let saved_hidden = std::mem::take(&mut self.hidden_ctes);
                    self.view_depth += 1;
                    self.pushed_lock = self.lock_of(alias.as_deref().unwrap_or(names::bare(name)));
                    self.policies.push(v.oid);
                    let r = {
                        let _path = system.as_ref().map(|_| {
                            let kept = names::keep();
                            names::enter_system(names::explicit(name).unwrap_or("pg_catalog"));
                            kept
                        });
                        // (what CREATE VIEW notes is about its own text)
                        let stars = system.as_ref().and_then(|_| self.stars.take());
                        let trace = self.trace.take();
                        let above = std::mem::replace(&mut self.in_rule, false);
                        let r = self.bind_select(&v.query);
                        self.in_rule = above;
                        self.trace = trace;
                        if stars.is_some() {
                            self.stars = stars;
                        }
                        r
                    };
                    self.policies.pop();
                    self.pushed_lock = None;
                    let mut marks = std::mem::take(&mut self.marks_up);
                    self.lock_node |= marks.is_empty() && self.lock_of(alias.as_deref().unwrap_or(names::bare(name))).is_some() && matches!(&r, Ok(q) if locks_rows(&q.plan));
                    self.view_depth -= 1;
                    self.as_role = reader;
                    self.below = below;
                    self.scopes = saved_scopes;
                    self.ctes = saved_ctes;
                    self.hidden_ctes = saved_hidden;
                    let mut q = r.map_err(|mut e| {
                        e.position = None;
                        e
                    })?;
                    // the columns the view was created with, as it was created
                    let n = v.columns.len();
                    let exact = q.columns.len() == n && q.columns.iter().zip(&v.columns).all(|(c, (_, t))| c.ty == *t);
                    if !exact {
                        let mut exprs: Vec<BExpr> = (0..n)
                            .map(|i| {
                                let from = q.columns.get(i).map(|c| c.ty.clone()).unwrap_or(DataType::Unknown);
                                if from == v.columns[i].1 { BExpr::Column(i) } else { BExpr::Cast { expr: Box::new(BExpr::Column(i)), from, to: v.columns[i].1.clone(), explicit: false } }
                            })
                            .collect();
                        for k in marks.iter_mut().flat_map(|m| m.key.iter_mut()) {
                            exprs.push(BExpr::Column(*k));
                            *k = exprs.len() - 1;
                        }
                        let plan = std::mem::replace(&mut q.plan, Plan::Result);
                        q.plan = Plan::Project { input: Box::new(plan), exprs };
                        q.columns.truncate(n);
                    }
                    for (c, (vn, vt)) in q.columns.iter_mut().zip(&v.columns) {
                        c.name = vn.clone();
                        c.ty = vt.clone();
                    }
                    let mut ent = RangeEntry {
                        alias: alias.clone().unwrap_or_else(|| names::bare(name).to_string()),
                        table_oid: Some(v.oid),
                        cols: v.columns.iter().enumerate().map(|(i, (cn, ty))| ScopeCol { name: cn.clone(), ty: ty.clone(), hidden: false, attnum: Some(i as i16 + 1), collation: crate::collate::State::implicit(crate::collate::effective(ty, v.collations.get(i).copied().unwrap_or(0)), None) }).collect(),
                        offset: 0, scalar: false, nullable: false, marks: vec![], row_type: 0, perm: None, oid_col: None, ctid: None, bad_join: false, back: vec![], traced: None,
                    };
                    apply_col_aliases(&mut ent, col_aliases)?;
                    let width = n + marks.iter().map(|m| m.key.len()).sum::<usize>();
                    ent.marks = marks;
                    ent.perm = perm;
                    let rel = Rel { barrier: v.is_barrier(), system: system.is_some(), ..(*ent.rel(name)).clone() };
                    return Ok((Plan::SubqueryScan { query: Box::new(q), rel: rel.into() }, vec![ent], width));
                }
                // a sequence reads as its one data row
                if let Some(s) = self.catalog.sequences.get(name) {
                    if self.lock_of(alias.as_deref().unwrap_or(names::bare(name))).is_some() {
                        return pg_err!(code::WRONG_OBJECT_TYPE, "cannot lock rows in sequence \"{name}\"");
                    }
                    let cols = [("last_value", DataType::Int8), ("log_cnt", DataType::Int8), ("is_called", DataType::Bool)];
                    let mut ent = RangeEntry {
                        alias: alias.clone().unwrap_or_else(|| names::bare(name).to_string()),
                        table_oid: Some(s.oid),
                        cols: cols.iter().enumerate().map(|(i, (n, ty))| ScopeCol { name: n.to_string(), ty: ty.clone(), hidden: false, attnum: Some(i as i16 + 1), collation: Default::default() }).collect(),
                        offset: 0, scalar: false, nullable: false, marks: vec![], row_type: 0, perm: None, oid_col: None, ctid: None, bad_join: false, back: vec![], traced: None,
                    };
                    apply_col_aliases(&mut ent, col_aliases)?;
                    ent.perm = self.need(s.oid, name, crate::acl::Kind::Sequence, cols.iter().map(|c| c.0.to_string()).collect(), false);
                    let row = match &self.session.seq {
                        Some(ss) => crate::sequence::data_row(&ss.db.storage, s),
                        None => vec![Datum::Int8(s.params.start), Datum::Int8(0), Datum::Bool(false)],
                    };
                    return Ok((Plan::Values { rows: vec![row], rel: ent.rel(name) }, vec![ent], 3));
                }
                let hidden = self.hidden_ctes.iter().any(|h| names::explicit(name).is_none_or(|s| s == names::NOWHERE) && h == names::bare(name));
                let t = self.lookup_table(name).map_err(|e| {
                    let e = errpos(e, loc.get());
                    // a WITH query of the same list that is not visible yet
                    if hidden {
                        e.with_detail(format!("There is a WITH item named \"{name}\", but it cannot be referenced from this part of the query."))
                            .with_hint("Use WITH RECURSIVE, or re-order the WITH items to remove forward references.")
                    } else {
                        e
                    }
                })?;
                let mut width = t.columns.len();
                let mut ent = table_entry(t, alias.as_deref(), 0);
                apply_col_aliases(&mut ent, col_aliases)?;
                let locked = self.lock_of(&ent.alias).is_some();
                if locked && t.matview.is_some() {
                    // CheckValidRowMarkRel()
                    return pg_err!(code::WRONG_OBJECT_TYPE, "cannot lock rows in materialized view \"{}\"", names::bare(name));
                }
                ent.perm = self.need(t.oid, name, crate::acl::table_kind(t), t.columns.iter().map(|c| c.name.clone()).collect(), locked);
                let mut rel = ent.rel(name);
                if !self.keep_virtual {
                    let virt = crate::generated::of_scan(self.catalog, self.session, t, !*only && has_children(self.catalog, t))?;
                    self.record_virtual(t)?;
                    if virt.is_some() {
                        rel = Rel { virt, ..(*rel).clone() }.into();
                    }
                }
                let hidden = self.row_security(t, locked, !*only && has_children(self.catalog, t))?;
                let filtered = |p: Plan| match hidden {
                    Some(qual) => Plan::Filter { input: Box::new(p), qual },
                    None => p,
                };
                let mut table = name.to_string();
                if !*only && has_children(self.catalog, t) {
                    let lock = self.lock_of(&ent.alias);
                    let keys = self.scope().keys;
                    let tag = if lock.is_some() || keys { Tag::Key } else { Tag::Oid };
                    let plan = expand(self.catalog, self.session, t, &rel, tag)?;
                    ent.oid_col = Some(width);
                    if let Some(l) = &lock {
                        ent.marks.push(RowMark { table, oid: 0, key: vec![width, width + 1], unique: vec![], strength: l.strength, wait: l.wait });
                    }
                    if lock.is_some() || keys {
                        width += 1;
                        ent.ctid = Some(width);
                    }
                    return Ok((filtered(plan), vec![ent], width + 1));
                }
                ent.ctid = int_key(t);
                let lock = self.lock_of(&ent.alias);
                if lock.is_none() && self.scope().keys && t.pk_columns().is_none() && t.foreign.is_none() {
                    table.insert(0, crate::catalog::KEYED);
                    ent.ctid = Some(width);
                    width += 1;
                }
                if let Some(l) = lock {
                    let key = t.pk_columns().map(|c| c.to_vec()).unwrap_or_else(|| {
                        // the key comes with the row
                        table.insert(0, crate::catalog::KEYED);
                        ent.ctid = Some(width);
                        width += 1;
                        vec![width - 1]
                    });
                    let unique = t.key_columns();
                    ent.marks.push(RowMark { table: table.clone(), oid: t.oid, key, unique, strength: l.strength, wait: l.wait });
                }
                Ok((filtered(Plan::SeqScan { table, rel }), vec![ent], width))
            }
            FromItem::Function { name, args, alias, col_aliases, col_defs, ordinality, loc, more } => {
                // one of these becomes the FunctionScan; more of them are
                // its arguments, each behind the number of its columns
                let mut found = vec![self.function_in_from(name, args, col_defs, *loc, *ordinality || !more.is_empty())?];
                for f in more {
                    found.push(self.function_in_from(&f.name, &f.args, &f.col_defs, f.loc, true)?);
                }
                let first = names::of_call(name).1.to_string();
                let alias_name = alias.clone().unwrap_or_else(|| first.clone());
                let (func, bargs, composite, scalar, shown, mut cols);
                if more.is_empty() {
                    let f = found.remove(0);
                    scalar = f.cols.is_none() && !*ordinality;
                    cols = f.cols.unwrap_or_else(|| vec![(f.value_name.unwrap_or_else(|| alias_name.clone()), f.ty)]);
                    shown = match f.args.as_slice() {
                        [BExpr::UserFn { call, .. }] => names::bare(&call.func.name).to_string(),
                        _ => f.func.name(),
                    };
                    (func, bargs, composite) = (f.func, f.args, f.row_type);
                } else {
                    let called = std::iter::once(name).chain(more.iter().map(|f| &f.name));
                    let (mut all, mut list) = (Vec::new(), Vec::new());
                    for (f, name) in found.into_iter().zip(called) {
                        let c = f.cols.unwrap_or_else(|| vec![(f.value_name.unwrap_or_else(|| names::of_call(name).1.to_string()), f.ty)]);
                        list.push(BExpr::Const(Datum::Int4(c.len() as i32)));
                        list.push(match <[BExpr; 1]>::try_from(f.args) {
                            Ok([e @ BExpr::UserFn { .. }]) => e,
                            Ok([e]) => BExpr::SrfCall { func: f.func, args: vec![e] },
                            Err(args) => BExpr::SrfCall { func: f.func, args },
                        });
                        all.extend(c);
                    }
                    (func, bargs, composite, scalar, shown, cols) = (crate::syscat::Srf::RowsFrom, list, 0, false, alias_name.clone(), all);
                }
                if *ordinality {
                    cols.push(("ordinality".into(), DataType::Int8));
                }
                let width = cols.len();
                let cols = cols.into_iter().map(|(name, ty)| ScopeCol { collation: crate::collate::State::implicit(crate::pgtype::attribute_collation(composite, &name, &ty), None), name, ty, hidden: false, attnum: None }).collect();
                let mut ent = RangeEntry { alias: alias_name, table_oid: None, cols, offset: 0, scalar, nullable: false, marks: vec![], row_type: if *ordinality { 0 } else { composite }, perm: None, oid_col: None, ctid: None, bad_join: false, back: vec![], traced: None };
                apply_col_aliases(&mut ent, col_aliases)?;
                Ok((Plan::FunctionScan { func, args: bargs, ordinality: *ordinality, rel: ent.rel(&shown) }, vec![ent], width))
            }
            FromItem::JsonTable(t) => {
                let saved_mode = self.scope().mode;
                self.scope().mode = Mode::NoAgg("functions in FROM");
                let active = std::mem::replace(&mut self.scope().lateral, true);
                let bound = crate::parse_expr::Transformer { ps: self }.transform_json_table(t).and_then(|n| {
                    let cols: Vec<ScopeCol> = n.cols.iter().map(|(name, ty, _)| ScopeCol { name: name.clone(), ty: ty.clone(), hidden: false, attnum: None, collation: Default::default() }).collect();
                    Ok((cols, self.exec_node(Node::Json(Box::new(crate::sqljson::JsonNode::Table(n))))?.0))
                });
                self.scope().mode = saved_mode;
                self.scope().lateral = active;
                let (cols, call) = bound?;
                let width = cols.len();
                let mut ent = RangeEntry { alias: t.refname().to_string(), table_oid: None, cols, offset: 0, scalar: false, nullable: false, marks: vec![], row_type: 0, perm: None, oid_col: None, ctid: None, bad_join: false, back: vec![], traced: None };
                if t.col_aliases.len() > width {
                    return pg_err!(code::INVALID_COLUMN_REFERENCE, "JSON_TABLE function has {width} columns available but {} columns specified", t.col_aliases.len());
                }
                apply_col_aliases(&mut ent, &t.col_aliases)?;
                Ok((Plan::FunctionScan { func: crate::syscat::Srf::UnnestRows(width), args: vec![call], ordinality: false, rel: ent.rel(crate::sqljson::JsonTable::NAME) }, vec![ent], width))
            }
            FromItem::Subquery { query, alias, col_aliases, lateral } => {
                self.pushed_lock = self.lock_of(alias);
                let above = std::mem::replace(&mut self.in_rule, alias == crate::rules::ROWS);
                let q = if *lateral { self.lateral_item(|b| b.bind_select(query)) } else { self.without_siblings(|b| b.bind_select(query)) };
                self.in_rule = above;
                self.pushed_lock = None;
                let marks = std::mem::take(&mut self.marks_up);
                let q = q?;
                let locks_itself = marks.is_empty() && self.lock_of(alias).is_some() && locks_rows(&q.plan);
                let cols = q
                    .columns
                    .iter()
                    .map(|c| ScopeCol { name: c.name.clone(), ty: c.ty.clone(), hidden: false, attnum: None, collation: c.collation })
                    .collect::<Vec<_>>();
                let width = cols.len() + marks.iter().map(|m| m.key.len()).sum::<usize>();
                let mut ent = RangeEntry { alias: alias.clone(), table_oid: None, cols, offset: 0, scalar: false, nullable: false, marks, row_type: 0, perm: None, oid_col: None, ctid: None, bad_join: false, back: vec![], traced: None };
                apply_col_aliases(&mut ent, col_aliases)?;
                self.lock_node |= locks_itself;
                Ok((Plan::SubqueryScan { query: Box::new(q), rel: ent.rel("") }, vec![ent], width))
            }
            FromItem::Join { alias: Some((name, col_aliases, loc)), .. } => {
                let mut inner = item.clone();
                if let FromItem::Join { alias, .. } = &mut inner {
                    *alias = None;
                }
                let (plan, mut ents, width) = self.bind_from_item(&inner)?;
                // the join's columns once more, as those of the alias, which
                // hides everything in it
                let mut exprs: Vec<BExpr> = (0..width).map(BExpr::Column).collect();
                let mut ent = RangeEntry { alias: name.clone(), table_oid: None, cols: vec![], offset: width, scalar: false, nullable: false, marks: vec![], row_type: 0, perm: None, oid_col: None, ctid: None, bad_join: false, back: vec![], traced: None };
                let mut from = Vec::new();
                for (place, e) in ents.iter_mut().enumerate() {
                    for (i, c) in e.cols.iter_mut().enumerate().filter(|(_, c)| !c.hidden) {
                        from.push(match e.traced {
                            Some(k) => crate::colrefs::Origin::Join(k, i),
                            None => crate::colrefs::Origin::Column(place, e.table_oid, i),
                        });
                        ent.back.push(exprs.len() - (e.offset + i));
                        exprs.push(BExpr::Column(e.offset + i));
                        ent.cols.push(ScopeCol { attnum: None, ..c.clone() });
                        c.hidden = true;
                    }
                    if !e.alias.starts_with('\0') {
                        e.alias.insert(0, '\0');
                    }
                }
                let traced = self.trace.as_mut().map(|t| {
                    t.joins.push(crate::colrefs::JoinAlias { loc: loc.get(), names: ent.cols.iter().map(|c| c.name.clone()).collect(), from });
                    t.joins.len() - 1
                });
                if col_aliases.len() > ent.cols.len() {
                    return pg_err!(code::INVALID_COLUMN_REFERENCE, "join expression \"{name}\" has {} columns available but {} columns specified", ent.cols.len(), col_aliases.len());
                }
                apply_col_aliases(&mut ent, col_aliases)?;
                if let (Some(t), Some(k)) = (&mut self.trace, traced) {
                    ent.traced = Some(k);
                    t.joins[k].names = ent.cols.iter().map(|c| c.name.clone()).collect();
                }
                ents.insert(0, ent);
                let width = exprs.len();
                Ok((Plan::Project { input: Box::new(plan), exprs }, ents, width))
            }
            FromItem::Join { kind, left, right, on, using, natural, using_alias, .. } => {
                let (lp, mut lents, lw) = self.bind_from_item(left)?;
                // the right side sees what the join itself does, and its left
                // side (p_lateral_ok)
                let base = self.scope().width;
                let above = self.scope().entries.clone();
                let mut seen = shift_entries(lents.clone(), base);
                if matches!(kind, JoinKind::Right | JoinKind::Full) {
                    seen.iter_mut().for_each(|e| e.bad_join = true);
                }
                self.scope().entries.extend(seen);
                self.scope().width += lw;
                let bound = self.bind_from_item(right);
                self.scope().entries = above;
                self.scope().width = base;
                let (rp, rents, rw) = bound?;
                let mut rents = shift_entries(rents, lw);
                check_duplicate_aliases(self.catalog, &lents, &rents)?;
                if matches!(kind, JoinKind::Left | JoinKind::Full) {
                    rents.iter_mut().for_each(|e| e.nullable = true);
                }
                if matches!(kind, JoinKind::Right | JoinKind::Full) {
                    lents.iter_mut().for_each(|e| e.nullable = true);
                }
                // NATURAL: the column names both sides have, in the left
                // side's order (none: a cross join)
                let natural_cols: Vec<String>;
                let using: &Vec<String> = if natural.is_some() {
                    let visible = |ents: &[RangeEntry]| -> Vec<String> { ents.iter().flat_map(|e| e.cols.iter().filter(|c| !c.hidden).map(|c| c.name.clone())).collect() };
                    let rnames = visible(&rents);
                    natural_cols = visible(&lents).into_iter().filter(|n| rnames.contains(n)).collect();
                    &natural_cols
                } else {
                    using
                };
                let kind = if natural.is_some() && using.is_empty() && *kind == JoinKind::Inner { &JoinKind::Cross } else { kind };
                // Evaluate ON / USING against the combined scope.
                let saved = std::mem::replace(&mut self.scope().entries, lents.clone());
                let saved_w = self.scope().width;
                let saved_mode = self.scope().mode;
                self.scope().entries.extend(rents.clone());
                self.scope().width = lw + rw;
                self.scope().mode = Mode::NoAgg("JOIN conditions");
                // transformJoinUsingClause(): l.col = r.col for each column,
                // and the merged column the join exposes (the left value for
                // INNER and LEFT joins, the right one for RIGHT, COALESCE for FULL)
                let mut merged: Vec<(String, BExpr, DataType, crate::collate::State)> = Vec::new();
                let qual = (|| -> PgResult<Option<BExpr>> {
                    if let Some(on) = on {
                        return Ok(Some(self.bind_bool(on, "JOIN/ON")?));
                    }
                    let mut q: Option<BExpr> = None;
                    for (k, col) in using.iter().enumerate() {
                        if using[..k].contains(col) {
                            return pg_err!(code::DUPLICATE_COLUMN, "column name \"{col}\" appears more than once in USING clause");
                        }
                        let l = find_in_entries(&lents, col).map_err(|e| PgError { message: format!("common column name \"{col}\" appears more than once in left table"), ..e })?.ok_or_else(|| {
                            PgError::new(code::UNDEFINED_COLUMN, format!("column \"{col}\" specified in USING clause does not exist in left table"))
                        })?;
                        let r = find_in_entries(&rents, col).map_err(|e| PgError { message: format!("common column name \"{col}\" appears more than once in right table"), ..e })?.ok_or_else(|| {
                            PgError::new(code::UNDEFINED_COLUMN, format!("column \"{col}\" specified in USING clause does not exist in right table"))
                        })?;
                        self.mark(0, l.0);
                        self.mark(0, r.0);
                        if let Some(t) = &mut self.trace {
                            let loc = natural.and_then(Loc::get);
                            note(t, crate::colrefs::What::Join, &lents, (0, 0), l.0, col, None);
                            note(t, crate::colrefs::What::Join, &rents, (0, lents.len()), r.0, col, None);
                            t.refs.iter_mut().rev().take(2).for_each(|r| r.loc = loc);
                        }
                        let c = self.resolve_cmp(BExpr::Column(l.0), &l.1, BExpr::Column(r.0), &r.1, "=")?;
                        let common = select_common_type(&[l.1.clone(), r.1.clone()], "JOIN/USING")?;
                        let lc = self.coerce(BExpr::Column(l.0), &l.1, &common, false)?;
                        let rc = self.coerce(BExpr::Column(r.0), &r.1, &common, false)?;
                        let m = match kind {
                            JoinKind::Right => rc,
                            JoinKind::Full => BExpr::Func { func: ScalarFunc::Coalesce, args: vec![lc, rc], ty: common.clone() },
                            _ => lc,
                        };
                        let mut state = l.2;
                        state.merge(r.2)?;
                        merged.push((col.clone(), m, common, state));
                        q = Some(match q {
                            None => c,
                            Some(p) => BExpr::And(Box::new(p), Box::new(c)),
                        });
                    }
                    Ok(q)
                })();
                self.scope().entries = saved;
                self.scope().width = saved_w;
                self.scope().mode = saved_mode;
                let qual = qual?;
                // the USING columns of both sides are reachable only qualified
                for col in using {
                    for e in lents.iter_mut().chain(rents.iter_mut()) {
                        for c in e.cols.iter_mut() {
                            if &c.name == col {
                                c.hidden = true;
                            }
                        }
                    }
                }
                let join = match kind {
                    JoinKind::Inner | JoinKind::Cross => JoinType::Inner,
                    JoinKind::Left => JoinType::Left,
                    JoinKind::Right => JoinType::Right,
                    JoinKind::Full => JoinType::Full,
                };
                let plan = join_items(join, lp, rp, may_be_lateral(right), qual, base, lw, rw);
                if merged.is_empty() {
                    let mut ents = lents;
                    ents.extend(rents);
                    return Ok((plan, ents, lw + rw));
                }
                // the merged columns follow the two sides' columns in the row,
                // and come first in the join's column list (and in *)
                let n = merged.len();
                let mut exprs: Vec<BExpr> = (0..lw + rw).map(BExpr::Column).collect();
                let mut cols = Vec::new();
                for (name, e, ty, collation) in merged {
                    exprs.push(e);
                    cols.push(ScopeCol { name, ty, hidden: false, attnum: None, collation });
                }
                let mut ents = vec![RangeEntry { alias: String::new(), table_oid: None, cols, offset: lw + rw, scalar: false, nullable: false, marks: vec![], row_type: 0, perm: None, oid_col: None, ctid: None, bad_join: false, back: vec![], traced: None }];
                ents.extend(lents);
                ents.extend(rents);
                // the alias of USING has the merged columns, for those who
                // ask by its name
                if let Some(u) = using_alias {
                    let mut e = RangeEntry { alias: u.clone(), ..ents[0].clone() };
                    e.cols.iter_mut().for_each(|c| c.hidden = true);
                    check_duplicate_aliases(self.catalog, std::slice::from_ref(&e), &ents)?;
                    ents.push(e);
                }
                Ok((Plan::Project { input: Box::new(plan), exprs }, ents, lw + rw + n))
            }
        }
    }

    // ------------------------------------------------------------------
    // Column references
    // ------------------------------------------------------------------

    fn find_column(&self, name: &str) -> Option<(usize, DataType)> {
        let scope = self.scopes.last().unwrap();
        find_in_entries(&scope.entries, name).ok().flatten().map(|c| (c.0, c.1))
    }

    /// Is this what `name`, or schema.name, refers to?
    /// (refnameNamespaceItem())
    fn is_entry(&self, e: &RangeEntry, schema: Option<&str>, name: &str) -> bool {
        let schema = schema.map(|s| if s == names::TEMP { self.session.temp.schema.as_str() } else { s });
        e.alias == name && schema.is_none_or(|s| self.entry_relation(e).is_some_and(|k| k == names::key(s, name) || crate::syscat::lookup(&k).is_some_and(|d| d.schema == s)))
    }

    /// The relation an entry of the range table is, by its key
    fn entry_relation(&self, e: &RangeEntry) -> Option<String> {
        relation_of(self.catalog, e.table_oid?)
    }

    /// check_functional_grouping(): a column of a table whose primary key is
    /// in GROUP BY (in all the grouping sets) has one value in each group.
    /// Where it is in the grouped row
    fn dependent(&mut self, level: usize, idx: usize, ty: &DataType) -> PgResult<Option<usize>> {
        let at = self.scopes.len() - 1 - level;
        let scope = &self.scopes[at];
        let base = base_column(scope, idx);
        let Some(e) = scope.entries.iter().find(|e| base >= e.offset && base < e.offset + e.cols.len()) else { return Ok(None) };
        let Some(t) = e.table_oid.and_then(|o| self.catalog.table_by_oid(o)) else { return Ok(None) };
        let (Some(pk), Some(agg)) = (t.pk_columns(), &scope.agg) else { return Ok(None) };
        let grouped = |c: &usize| {
            let Some(i) = e.cols.iter().position(|x| x.attnum == Some(*c as i16 + 1)) else { return false };
            let key = |k: usize| matches!(agg.group_exprs[k], BExpr::Column(x) if base_column(scope, x) == e.offset + i);
            (0..agg.group_exprs.len()).any(|k| key(k) && agg.sets.iter().all(|s| s.contains(&k)))
        };
        if !pk.iter().all(grouped) {
            return Ok(None);
        }
        const ANY_VALUE: u32 = 6291;
        let Some(def) = crate::node_agg::agg_def(ANY_VALUE, std::slice::from_ref(ty))? else { return Ok(None) };
        let spec = AggSpec { split: Split::Column, def, direct: vec![], within: false, args: vec![BExpr::Column(idx)], distinct: false, filter: None, order: vec![], arg_type: ty.clone(), result_type: ty.clone() };
        let table = t.oid;
        if self.view_depth == 0 {
            self.keyed.insert(table);
        }
        self.mark(level, idx);
        let agg = self.scopes[at].agg.as_mut().expect("aggregated scope");
        let i = agg.aggs.iter().position(|a| *a == spec).unwrap_or_else(|| {
            agg.aggs.push(spec);
            agg.aggs.len() - 1
        });
        Ok(Some(agg.group_exprs.len() + i))
    }

    /// Does it have an aggregate (or GROUPING()) of this query level, not
    /// only those of a query around it?
    fn has_own_agg(&mut self, e: &Expr) -> bool {
        let mut calls = Vec::new();
        walk_expr(e, &mut |x| {
            if matches!(x, Expr::Func { name, within, .. } if *within || is_aggregate(name)) {
                calls.push(x.clone());
            }
        });
        calls.iter().any(|c| self.argument_levels(&aggregated(c)).level() == 0)
    }

    /// The query levels of the columns, aggregates and WITH queries in the
    /// arguments of an aggregate (check_agg_arguments_walker())
    fn argument_levels(&mut self, exprs: &[&Expr]) -> Levels {
        let base = self.scopes.len() - 1;
        let mut found = Levels { base, ..Levels::default() };
        let (mut calls, mut sublinks) = (Vec::new(), Vec::new());
        let mut more: Vec<Expr> = Vec::new();
        let mut walk = |this: &Self, e: &Expr, more: &mut Vec<Expr>| {
            walk_expr(e, &mut |x| match x {
                Expr::ColumnRef(parts, loc) => {
                    if let Some(l) = this.ref_level(parts) {
                        found.at = loc.get();
                        found.var(base - l);
                    }
                }
                Expr::Func { name, order_by, filter, within, .. } => {
                    more.extend(order_by.iter().map(|o| &o.expr).chain(filter.as_deref()).cloned());
                    if *within || is_aggregate(name) {
                        calls.push(x.clone());
                    }
                }
                x if is_sublink(x) => sublinks.push(x.clone()),
                _ => {}
            })
        };
        exprs.iter().for_each(|e| walk(self, e, &mut more));
        while let Some(e) = more.pop() {
            walk(self, &e, &mut more);
        }
        for c in &calls {
            let l = self.argument_levels(&aggregated(c)).level();
            found.agg(base - l, own_location(c));
        }
        // What the names in a subquery mean shows when it is analyzed, here
        // by a copy of the binder. (There are no levels above the first, and
        // none below 0.)
        if sublinks.is_empty() || base == 0 || found.var == Some(0) {
            return found;
        }
        let key = self.levels_key(exprs);
        if let Some(l) = self.levels_of.lock().unwrap_or_else(|e| e.into_inner()).get(&key) {
            return l.clone();
        }
        let explain = self.explain.take();
        let mut copy = self.clone();
        self.explain = explain;
        (copy.trace, copy.stars, copy.recording) = (None, None, false);
        for s in &mut copy.scopes {
            (s.mode, s.agg) = (Mode::NoAgg("aggregate function calls"), None);
        }
        copy.levels = Some(found.into());
        for s in &sublinks {
            let mut one = copy.clone();
            // (an error comes again when it is analyzed in its place)
            let _ = one.bind_expr(s);
            copy.levels = one.levels;
        }
        let found = copy.levels.expect("just set").into_inner();
        self.levels_of.lock().unwrap_or_else(|e| e.into_inner()).insert(key, found.clone());
        found
    }

    /// The expressions (with their places in the text), and all that the
    /// names in them can mean
    fn levels_key(&self, exprs: &[&Expr]) -> u64 {
        use std::hash::{Hash, Hasher};
        struct Hashed(std::hash::DefaultHasher);
        impl std::fmt::Write for Hashed {
            fn write_str(&mut self, s: &str) -> std::fmt::Result {
                s.hash(&mut self.0);
                Ok(())
            }
        }
        let mut h = Hashed(Default::default());
        let _ = std::fmt::write(&mut h, format_args!("{exprs:?}"));
        for s in &self.scopes {
            (s.entries.len(), s.plain).hash(&mut h.0);
            for e in &s.entries {
                (&e.alias, e.table_oid).hash(&mut h.0);
                e.cols.iter().for_each(|c| c.name.hash(&mut h.0));
            }
        }
        for c in &self.ctes {
            (&c.name, c.bound.as_ref().map(|b| (b.0, b.2))).hash(&mut h.0);
        }
        h.0.finish()
    }

    /// An aggregate of the query whose scope is that one
    fn aggregate_in(&mut self, ti: usize, e: &Expr) -> PgResult<Node> {
        let levels_up = self.scopes.len() - 1 - ti;
        let inner = self.scopes.split_off(ti + 1);
        let r = crate::parse_expr::Transformer { ps: self }.transform_expr(e).and_then(|n| self.exec_node(n));
        self.scopes.extend(inner);
        let (b, ty) = r?;
        match b {
            BExpr::Column(index) => Ok(Node::Var { index, levels_up, ty }),
            BExpr::Grouping { .. } => {
                let expr = b.transform(&mut |x| match x {
                    BExpr::Column(index) => Some(BExpr::OuterColumn { levels_up, index: *index }),
                    _ => None,
                });
                Ok(Node::Bound { expr, ty })
            }
            _ => pg_err!(code::INTERNAL_ERROR, "outer-level aggregate did not bind to a column"),
        }
    }

    /// A column of the query `level` levels up was met
    fn met_column(&self, level: usize) {
        if let Some(l) = &self.levels {
            l.borrow_mut().var(self.scopes.len() - 1 - level);
        }
    }

    fn resolve_column(&mut self, parts: &[String]) -> PgResult<Typed> {
        // (the key of a row, which its ctid is made of, has no type)
        match self.resolve_raw(parts)? {
            (e, DataType::Void) => Ok((tid_of(e), DataType::Basic(crate::adt::basic::BasicType::Tid))),
            r => Ok(r),
        }
    }

    fn resolve_raw(&mut self, parts: &[String]) -> PgResult<Typed> {
        let mut schema = None;
        let (qual, name) = match parts {
            [n] => (None, n.as_str()),
            [q, n] => (Some(q.as_str()), n.as_str()),
            [s, q, n] => {
                schema = Some(s.as_str());
                (Some(q.as_str()), n.as_str())
            }
            _ => return pg_err!(code::SYNTAX_ERROR, "improper qualified name (too many dotted names): {}", parts.join(".")),
        };
        let depth = self.scopes.len();
        for level in 0..depth {
            let scope = &self.scopes[depth - 1 - level];
            let found = match qual {
                None => find_in_entries(&scope.entries, name)?.map(|c| (c.0, c.1)),
                Some(q) => {
                    let Some(ent) = scope.entries.iter().find(|e| self.is_entry(e, schema, q)) else { continue };
                    if scope.entries.iter().filter(|e| self.is_entry(e, schema, q)).count() > 1 {
                        return pg_err!("42P09", "table reference \"{q}\" is ambiguous");
                    }
                    if ent.cols.iter().filter(|c| c.name == name).count() > 1 {
                        return pg_err!(code::AMBIGUOUS_COLUMN, "column reference \"{name}\" is ambiguous");
                    }
                    match ent.cols.iter().position(|c| c.name == name) {
                        Some(i) => Some((ent.offset + i, ent.cols[i].ty.clone())),
                        // of old or new: NULL if there is no such row
                        None if name == "tableoid" && ent.table_oid.is_some() && scope.entries.iter().skip(scope.plain).any(|e| e.alias == q) => {
                            let index = ent.offset + ent.cols.len();
                            let there = if level == 0 { BExpr::Column(index) } else { BExpr::OuterColumn { levels_up: level, index } };
                            let e = BExpr::Case { whens: vec![(there, BExpr::Const(Datum::Oid(ent.table_oid.unwrap())))], else_expr: None };
                            let perm = ent.perm;
                            self.met_column(level);
                            self.mark_system(perm, name);
                            return Ok((e, DataType::Oid));
                        }
                        None if name == "tableoid" && ent.oid_col.is_some() => match ent.oid_col {
                            Some(usize::MAX) => return Ok((BExpr::TableOid, DataType::Oid)),
                            c => Some((ent.offset + c.expect("just seen"), DataType::Oid)),
                        },
                        None if name == "tableoid" && ent.table_oid.is_some() => {
                            let (perm, oid) = (ent.perm, ent.table_oid.unwrap());
                            self.met_column(level);
                            self.mark_system(perm, name);
                            return Ok((BExpr::Const(Datum::Oid(oid)), DataType::Oid));
                        }
                        None if name == "ctid" && ent.ctid == Some(usize::MAX) => return Ok((BExpr::Ctid, DataType::Void)),
                        None if name == "ctid" && ent.ctid.is_some() => Some((ent.offset + ent.ctid.expect("just seen"), DataType::Void)),
                        None if name == "ctid" && ent.table_oid.and_then(|o| self.catalog.table_by_oid(o)).is_some_and(|t| t.pk_columns().is_none() || has_children(self.catalog, t)) && !scope.keys => {
                            // (the keys are read only if somebody wants them)
                            self.need_keys = Some(depth - 1 - level);
                            return Err(self.missing_column(Some(q), name));
                        }
                        None if name == "ctid" && ent.table_oid.and_then(|o| self.catalog.table_by_oid(o)).is_some_and(|t| t.pk_columns().is_some()) => {
                            return pg_err!(code::FEATURE_NOT_SUPPORTED, "the ctid of a table with this primary key is not implemented: its rows are found by the key");
                        }
                        None => return Err(self.missing_column(Some(q), name)),
                    }
                }
            };
            if let Some((idx, ty)) = found {
                self.met_column(level);
                if let Some(t) = &mut self.trace {
                    note(t, crate::colrefs::What::Column, &scope.entries, (level, 0), idx, name, Some(parts));
                }
                if let Some(e) = scope.entries.iter().find(|e| e.bad_join && idx >= e.offset && idx < e.offset + e.cols.len()) {
                    return Err(PgError::new(code::INVALID_COLUMN_REFERENCE, format!("invalid reference to FROM-clause entry for table \"{}\"", e.alias))
                        .with_detail("The combining JOIN type must be INNER or LEFT for a LATERAL reference."));
                }
                if level == 0 {
                    if scope.mode == Mode::PostAgg && ty == DataType::Void {
                        let want = tid_of(BExpr::Column(idx));
                        if let Some(k) = scope.agg.as_ref().and_then(|a| a.group_exprs.iter().position(|k| *k == want)) {
                            return Ok((BExpr::Column(k), DataType::Basic(crate::adt::basic::BasicType::Tid)));
                        }
                    }
                    if scope.mode == Mode::PostAgg {
                        let colname = grouped_name(scope, idx, name);
                        if let Some(k) = self.dependent(0, idx, &ty)? {
                            return Ok((BExpr::Column(k), ty));
                        }
                        return Err(PgError::new(
                            code::GROUPING_ERROR,
                            format!("column \"{colname}\" must appear in the GROUP BY clause or be used in an aggregate function"),
                        ));
                    }
                    self.mark(0, idx);
                    return Ok((BExpr::Column(idx), ty));
                }
                if scope.mode == Mode::PostAgg {
                    // check_ungrouped_columns(): an outer reference into an
                    // aggregated query sees its grouped row
                    let keys = &scope.agg.as_ref().expect("aggregated scope").group_exprs;
                    if let Some(k) = keys.iter().position(|k| *k == BExpr::Column(idx)) {
                        self.mark(level, idx);
                        return Ok((BExpr::OuterColumn { levels_up: level, index: k }, ty));
                    }
                    let colname = grouped_name(scope, idx, name);
                    if let Some(index) = self.dependent(level, idx, &ty)? {
                        return Ok((BExpr::OuterColumn { levels_up: level, index }, ty));
                    }
                    return pg_err!(code::GROUPING_ERROR, "subquery uses ungrouped column \"{colname}\" from outer query");
                }
                self.mark(level, idx);
                return Ok((BExpr::OuterColumn { levels_up: level, index: idx }, ty));
            }
        }
        // ctid, by its qualified name
        if name == "ctid" && qual.is_none() {
            for scope in self.scopes.iter().rev() {
                let mut hits = scope.entries.iter().take(scope.plain).filter(|e| e.table_oid.and_then(|o| self.catalog.table_by_oid(o)).is_some());
                if let Some(e) = hits.next() {
                    if hits.next().is_some() {
                        return pg_err!(code::AMBIGUOUS_COLUMN, "column reference \"ctid\" is ambiguous");
                    }
                    let q = e.alias.clone();
                    return self.resolve_raw(&[q, name.to_string()]);
                }
            }
        }
        // the system column tableoid: the relation's oid
        if name == "tableoid" {
            for (level, scope) in self.scopes.iter().rev().enumerate() {
                let hits: Vec<(u32, Option<usize>)> = scope.entries.iter().take(scope.plain).filter(|e| qual.is_none_or(|q| self.is_entry(e, schema, q))).filter_map(|e| Some((e.table_oid?, e.perm))).collect();
                if hits.len() == 1
                    && let Some(e) = scope.entries.iter().take(scope.plain).find(|e| e.oid_col.is_some())
                {
                    // by its qualified name
                    let q = e.alias.clone();
                    return self.resolve_column(&[q, name.to_string()]);
                }
                match hits.as_slice() {
                    [] => continue,
                    [(o, perm)] => {
                        self.met_column(level);
                        self.mark_system(*perm, name);
                        return Ok((BExpr::Const(Datum::Oid(*o)), DataType::Oid));
                    }
                    _ => return pg_err!(code::AMBIGUOUS_COLUMN, "column reference \"tableoid\" is ambiguous"),
                }
            }
        }
        match qual {
            Some(q) => Err(self.missing_rte(q)),
            None => Err(self.missing_column(None, name)),
        }
    }

    /// errorMissingRTE()
    fn missing_rte(&self, rel: &str) -> PgError {
        // searchRangeTableForRel(): by the relation meant, or by alias
        let oid = self.catalog.tables.get(rel).map(|t| t.oid).or_else(|| self.catalog.views.get(rel).map(|v| v.oid));
        let hit = self.scopes.iter().rev().find_map(|s| {
            // (those that a join's alias hides are there, but not visible)
            let of = |v: &'_ [RangeEntry]| v.iter().find(|e| (oid.is_some() && e.table_oid == oid) || e.alias.trim_start_matches('\0') == rel).map(|e| e.alias.clone());
            of(&s.entries).map(|a| if a.starts_with('\0') { (a.trim_start_matches('\0').to_string(), false) } else { (a, true) }).or_else(|| of(&s.siblings).or_else(|| of(&s.unseen)).map(|a| (a, false)))
        });
        // rte_visible_if_lateral()
        let lateral = self.scopes.iter().any(|s| s.siblings.iter().any(|e| e.alias == rel));
        let invalid = || PgError::new(code::UNDEFINED_TABLE, format!("invalid reference to FROM-clause entry for table \"{rel}\""));
        match hit {
            Some((alias, true)) if alias != rel => invalid().with_hint(format!("Perhaps you meant to reference the table alias \"{alias}\".")),
            // check_lateral_ref_ok(): the target of the statement
            Some((alias, _)) if self.scopes.iter().any(|s| s.lateral && s.unseen.iter().any(|e| e.alias == rel)) => {
                PgError::new(code::INVALID_COLUMN_REFERENCE, format!("invalid reference to FROM-clause entry for table \"{rel}\"")).with_hint(format!("There is an entry for table \"{alias}\", but it cannot be referenced from this part of the query."))
            }
            Some((alias, _)) => {
                let e = invalid().with_detail(format!("There is an entry for table \"{alias}\", but it cannot be referenced from this part of the query."));
                if lateral { e.with_hint("To reference that table, you must mark this subquery with LATERAL.") } else { e }
            }
            None => PgError::new(code::UNDEFINED_TABLE, format!("missing FROM-clause entry for table \"{rel}\"")),
        }
    }

    /// errorMissingColumn(), with searchRangeTableForCol() and
    /// updateFuzzyAttrMatchState()
    fn missing_column(&self, rel: Option<&str>, name: &str) -> PgError {
        const MAX_FUZZY_DISTANCE: usize = 3;
        let err = PgError::new(code::UNDEFINED_COLUMN, match rel {
            Some(q) => format!("column {q}.{name} does not exist"),
            None => format!("column \"{name}\" does not exist"),
        });
        let mut distance = MAX_FUZZY_DISTANCE + 1;
        let mut exact: Vec<&str> = Vec::new();
        let (mut first, mut second): (Option<(&str, &str)>, Option<(&str, &str)>) = (None, None);
        for e in self.scopes.iter().rev().flat_map(|s| s.entries.iter().take(s.plain).chain(&s.siblings).chain(&s.unseen)) {
            // joins duplicate the columns of other relations
            if e.alias.is_empty() {
                continue;
            }
            let penalty = rel.map_or(0, |q| levenshtein(q, &e.alias));
            if penalty == 0 && e.cols.iter().any(|c| c.name == name) {
                exact.push(&e.alias);
            }
            for c in &e.cols {
                if penalty > distance || c.name.is_empty() {
                    continue;
                }
                let d = levenshtein(&c.name, name);
                if d > name.len() / 2 {
                    continue;
                }
                let d = d + penalty;
                if d < distance {
                    distance = d;
                    first = Some((&e.alias, &c.name));
                    second = None;
                } else if d == distance {
                    if second.is_some() {
                        // too many at this distance
                        first = None;
                        second = None;
                    } else if first.is_some() {
                        second = Some((&e.alias, &c.name));
                    }
                }
            }
        }
        match (exact.as_slice(), first, second) {
            ([one], ..) => {
                let lateral = self.scopes.iter().any(|s| s.siblings.iter().any(|e| e.alias == *one));
                let err = err.with_detail(format!("There is a column named \"{name}\" in table \"{one}\", but it cannot be referenced from this part of the query."));
                if lateral { err.with_hint("To reference that column, you must mark this subquery with LATERAL.") } else { err }
            }
            ([_, _, ..], ..) => {
                let err = err.with_detail(format!("There are columns named \"{name}\", but they are in tables that cannot be referenced from this part of the query."));
                if rel.is_none() { err.with_hint("Try using a table-qualified name.") } else { err }
            }
            (_, Some((t, c)), None) => err.with_hint(format!("Perhaps you meant to reference the column \"{t}.{c}\".")),
            (_, Some((t, c)), Some((t2, c2))) => err.with_hint(format!("Perhaps you meant to reference the column \"{t}.{c}\" or the column \"{t2}.{c2}\".")),
            _ => err,
        }
    }

    /// the query level (0 = this one) a column reference resolves to
    fn ref_level(&self, parts: &[String]) -> Option<usize> {
        let (qual, name) = match parts {
            [n] => (None, n.as_str()),
            [q, n] => (Some(q.as_str()), n.as_str()),
            [_, q, n] => (Some(q.as_str()), n.as_str()),
            _ => return None,
        };
        for (level, scope) in self.scopes.iter().rev().enumerate() {
            let hit = match qual {
                None => matches!(find_in_entries(&scope.entries, name), Ok(Some(_)) | Err(_)) || scope.entries.iter().any(|e| e.alias == name),
                Some(q) => scope.entries.iter().any(|e| e.alias == q),
            };
            if hit {
                return Some(level);
            }
        }
        None
    }

    // ------------------------------------------------------------------
    // Expressions
    // ------------------------------------------------------------------

    /// Errors raised while binding a node point at the node's own
    /// location (parser_errposition), unless a more specific one was set.
    fn bind_expr(&mut self, e: &Expr) -> PgResult<Typed> {
        // transformExpr() builds the parse-analysis tree; the executor's
        // expression is made from it
        let node = crate::parse_expr::Transformer { ps: self }.transform_expr(e)?;
        let state = crate::collate::last();
        let r = self.exec_node(node).map_err(|err| errpos(err, own_location(e)));
        crate::collate::set_last(state);
        r
    }

    /// The call of CALL: a procedure and its arguments
    pub fn bind_call(&mut self, e: &Expr) -> PgResult<(std::sync::Arc<crate::functions::Call>, Vec<BExpr>)> {
        if let Expr::Func { name, args, loc, .. } = e
            && is_aggregate(name)
            && !pgcat::procs_called(name).iter().any(|p| p.kind == 'p')
        {
            let mut types = Vec::new();
            for a in args {
                let node = crate::parse_expr::Transformer { ps: self }.transform_expr(a)?;
                types.push(expr_type(&node));
            }
            return Err(errpos(PgError::new(code::WRONG_OBJECT_TYPE, format!("{} is not a procedure", pgcat::parse_func::func_signature_string(name, &types))).with_hint("To call a function, use SELECT."), loc.get()));
        }
        self.push_empty_scope("CALL arguments");
        self.call_at = Some(e as *const Expr as usize);
        let r = self.bind_expr(e);
        self.call_at = None;
        self.pop_scope();
        match r?.0 {
            BExpr::UserFn { call, args } => Ok((call, args)),
            _ => pg_err!(code::INTERNAL_ERROR, "CALL of something that is no procedure"),
        }
    }

    /// The default of an argument, of the argument's type
    pub fn bind_argument_default(&mut self, e: &Expr, oid: u32) -> PgResult<Typed> {
        self.push_empty_scope("DEFAULT expressions");
        let r = self.bind_scalar(e);
        self.pop_scope();
        let (b, from) = r.map_err(|e| if matches!(e.sqlstate, code::UNDEFINED_COLUMN | code::UNDEFINED_TABLE) && e.message.starts_with("missing FROM") { PgError::new("42P10", "cannot use table references in parameter default value") } else { e })?;
        let Some(to) = DataType::from_oid(oid).filter(|_| !pgcat::parse_coerce::is_polymorphic_type(oid)) else { return Ok((b, from)) };
        let b = self.coerce_assign(b, &from, "", &to).map_err(|x| {
            if is_input_error(&x) {
                return errpos(x, e.location());
            }
            errpos(PgError::new(code::DATATYPE_MISMATCH, format!("argument of DEFAULT must be type {}, not type {}", pgcat::format_type_be(oid), pgcat::format_type_be(from.oid()))), e.location())
        })?;
        Ok((b, to))
    }

    /// The types of a function's arguments
    pub fn params_from(&mut self, types: &[DataType]) {
        self.params = types.iter().cloned().map(Some).collect();
    }

    /// The variables of the PL/pgSQL function whose SQL this is
    fn variables(&self) -> Option<std::sync::Arc<dyn crate::functions::Names>> {
        if self.no_vars || self.view_depth > 0 || !self.inline_args.is_empty() {
            return None;
        }
        self.session.fn_args.as_ref()?.scope.clone()
    }

    /// The parameter that a variable of this name is
    pub fn variable_index(&self, name: &str) -> Option<usize> {
        self.variables()?.resolve(&[name.to_string()]).ok()?.map(|a| a.index)
    }

    /// plpgsql_pre_column_ref() and plpgsql_post_column_ref()
    fn variable_ref(&mut self, vars: &dyn crate::functions::Names, parts: &[String]) -> PgResult<Node> {
        use crate::plpgsql::gram::Conflict;
        let var = vars.resolve(parts);
        let known = match &var {
            Ok(None) => return self.table_ref(parts),
            Ok(Some(_)) => true,
            Err(_) => false,
        };
        if !(known && vars.conflict() == Conflict::Variable) {
            match self.table_ref(parts) {
                Ok(_) if known && vars.conflict() == Conflict::Error => {
                    return Err(PgError::new(code::AMBIGUOUS_COLUMN, format!("column reference \"{}\" is ambiguous", parts.join("."))).with_detail("It could refer to either a PL/pgSQL variable or a table column."));
                }
                Ok(n) => return Ok(n),
                Err(e) if !matches!(e.sqlstate, code::UNDEFINED_COLUMN | code::UNDEFINED_TABLE) => return Err(e),
                Err(_) => {}
            }
        }
        let a = var?.expect("found");
        Ok(self.variable_node(a.index, a.ty))
    }

    fn variable_node(&mut self, index: usize, ty: DataType) -> Node {
        if self.params.len() <= index {
            self.params.resize(index + 1, None);
        }
        self.params[index] = Some(ty.clone());
        Node::Param { index, ty }
    }

    /// sql_fn_post_column_ref(): the function's argument of this name
    fn fn_arg(&self, parts: &[String]) -> Option<usize> {
        if self.no_vars {
            return None;
        }
        match self.inline_args.last() {
            Some((_, _, names)) => names.as_ref()?.find(parts),
            None => self.session.fn_args.as_ref()?.find(parts),
        }
    }

    /// transformColumnRef(), without a function's variables
    fn table_ref(&mut self, parts: &[String]) -> PgResult<Node> {
        // name.*: the whole row, like the bare name
        let (parts, star) = match parts {
            [rel @ .., star] if star == "*" && !rel.is_empty() => (&rel[rel.len() - 1..], true),
            p => (p, false),
        };
        let resolved = if star {
            Err(PgError { sqlstate: code::UNDEFINED_COLUMN.into(), ..self.missing_rte(&parts[0]) })
        } else {
            self.resolve_column(parts)
        };
        let (b, ty) = match resolved {
            Ok(r) => r,
            // a bare relation name: the whole-row reference (a record of
            // its columns)
            Err(e) if parts.len() == 1 && e.sqlstate == code::UNDEFINED_COLUMN => {
                let depth = self.scopes.len();
                let hit = (0..depth).find_map(|l| self.scopes[depth - 1 - l].entries.iter().find(|en| en.alias == parts[0]).map(|en| (l, en.clone())));
                let Some((level, ent)) = hit else {
                    if let Some(i) = self.fn_arg(parts) {
                        let n = self.argument_ref(i + 1)?;
                        // (arg.*: a whole row, like that of a relation)
                        if !star || crate::pgtype::row_desc(crate::pgtype::base_oid(expr_type(&n))).is_some() {
                            return Ok(n);
                        }
                    }
                    return Err(if star { PgError { sqlstate: code::UNDEFINED_TABLE.into(), ..e } } else { e });
                };
                self.met_column(level);
                let grouped = self.scopes[depth - 1 - level].mode == Mode::PostAgg;
                if let Some(t) = &mut self.trace
                    && let Some(place) = self.scopes[depth - 1 - level].entries.iter().position(|e| e.alias == ent.alias)
                {
                    t.refs.push(crate::colrefs::Ref { what: crate::colrefs::What::Row, at: (level, place), rel: ent.table_oid, column: 0, alias: ent.alias.clone(), name: parts[0].clone(), qualified: false, loc: None, join: None });
                }
                self.mark_whole(&ent);
                if !ent.back.is_empty() {
                    (0..ent.cols.len()).for_each(|i| self.mark(level, ent.offset + i));
                }
                let (mut args, mut names) = (Vec::new(), Vec::new());
                for (i, c) in ent.cols.iter().enumerate() {
                    args.push(if grouped {
                        // each column goes through the GROUP BY checks
                        self.table_ref(&[ent.alias.clone(), c.name.clone()]).map_err(|mut err| {
                            err.message = err.message.replace(&format!("\"{}.{}\"", ent.alias, c.name), &format!("\"{}.*\"", ent.alias));
                            err
                        })?
                    } else {
                        Node::Var { index: ent.offset + i, levels_up: level, ty: c.ty.clone() }
                    });
                    names.push(c.name.clone());
                }
                if ent.scalar && args.len() == 1 {
                    return Ok(args.pop().unwrap());
                }
                // the whole row of a table or view has its type
                let ty = ent.table_oid.map(crate::pgtype::row_type).or((ent.row_type != 0).then_some(ent.row_type)).filter(|t| crate::pgtype::row_desc(*t).is_some_and(|d| d.len() == args.len() && d.iter().zip(&ent.cols).all(|(d, c)| d.1 == c.ty)));
                return Ok(Node::RowExpr { args, explicit: false, names, nullable: ent.nullable, ty: ty.unwrap_or(pgcat::RECORDOID), whole: (ent.table_oid.is_some() || ent.alias == "excluded").then(|| ent.alias.clone()) });
            }
            Err(e) => {
                if matches!(e.sqlstate, code::UNDEFINED_COLUMN | code::UNDEFINED_TABLE)
                    && let Some(i) = self.fn_arg(parts).filter(|_| !star)
                {
                    return self.argument_ref(i + 1);
                }
                // argument.field, function.argument.field
                if matches!(e.sqlstate, code::UNDEFINED_COLUMN | code::UNDEFINED_TABLE)
                    && !star
                    && parts.len() > 1
                    && let Some(i) = self.fn_arg(&parts[..parts.len() - 1])
                {
                    let row = self.argument_ref(i + 1)?;
                    let field = &parts[parts.len() - 1];
                    if !crate::pgtype::row_desc(crate::pgtype::base_oid(expr_type(&row))).is_some_and(|d| d.iter().any(|c| c.0 == *field)) {
                        return Err(e);
                    }
                    let whole = Expr::ColumnRef(parts[..parts.len() - 1].to_vec(), Loc::NONE);
                    return crate::parse_expr::Transformer { ps: self }.select_field(row, field, &whole);
                }
                return Err(e);
            }
        };
        Ok(match b {
            BExpr::Column(index) => Node::Var { index, levels_up: 0, ty },
            BExpr::OuterColumn { levels_up, index } => Node::Var { index, levels_up, ty },
            expr => Node::Bound { expr, ty },
        })
    }

    fn argument_ref(&mut self, n: usize) -> PgResult<Node> {
        if n == 0 {
            return pg_err!(code::UNDEFINED_PARAMETER, "there is no parameter $0");
        }
        let i = n - 1;
        // inline_function(): $n of a SQL function body is the argument
        if let Some((args, depth, _)) = self.inline_args.last() {
            let (expr, ty) = args.get(i).cloned().ok_or_else(|| PgError::new(code::UNDEFINED_PARAMETER, format!("there is no parameter ${n}")))?;
            // inside a sublink of the body, the caller's columns are outer
            let diff = self.scopes.len() - depth;
            let expr = if diff == 0 {
                expr
            } else {
                expr.transform(&mut |x| match x {
                    BExpr::Column(c) => Some(BExpr::OuterColumn { levels_up: diff, index: *c }),
                    BExpr::OuterColumn { levels_up, index } => Some(BExpr::OuterColumn { levels_up: levels_up + diff, index: *index }),
                    _ => None,
                })
            };
            return Ok(Node::Bound { expr, ty });
        }
        if self.params.len() <= i {
            if self.session.fn_args.is_some() {
                return pg_err!(code::UNDEFINED_PARAMETER, "there is no parameter ${n}");
            }
            self.params.resize(i + 1, None);
        }
        let ty = self.params[i].clone().unwrap_or(DataType::Unknown);
        Ok(Node::Param { index: i, ty })
    }

    /// A call of a user's function: the body's expression, if that is all
    /// it is (inline_function), or a FuncExpr
    fn user_call(&mut self, funcid: u32, mut args: Vec<Typed>, kept: Vec<Node>, ty: DataType) -> PgResult<Typed> {
        let Some(func) = self.catalog.functions.get(&funcid).cloned() else {
            return pg_err!(code::INTERNAL_ERROR, "cache lookup failed for function {funcid}");
        };
        self.called.insert(funcid);
        if func.procedure {
            // the arguments for OUT parameters are not evaluated
            let mut params = func.params.iter();
            args.retain(|_| params.next().is_some_and(|p| p.is_input()));
        }
        let args_const = args.iter().all(|(b, _)| matches!(b, BExpr::Const(_)));
        if !self.no_inline
            && !(func.volatile == 'i' && args_const)
            && !self.inlining.contains(&funcid)
            && let Some(body) = crate::functions::inline_body(&func, &args)
        {
            let names = func.inputs().map(|p| p.name.clone()).collect();
            // the body sees nothing of the calling query
            let scopes = std::mem::replace(&mut self.scopes, vec![Scope::new()]);
            let ctes = std::mem::take(&mut self.ctes);
            self.inline_args.push((args.clone(), 1, Some(std::sync::Arc::new(crate::functions::FnArgs { function: names::bare(&func.name).to_string(), names, scope: None }))));
            self.inlining.push(funcid);
            let node = crate::collate::apart(|| crate::parse_expr::Transformer { ps: self }.transform_expr(&body));
            let shown = self.explain.is_some().then(|| node.as_ref().ok().cloned()).flatten();
            let r = node.and_then(|n| self.exec_node(n));
            self.inlining.pop();
            self.inline_args.pop();
            self.scopes = scopes;
            self.ctes = ctes;
            // what does not work this way is found when the function runs
            if let Ok((e, t)) = r {
                if t.oid() == ty.oid() {
                    // the arguments' own nodes for the parameters
                    self.inlined = shown.map(|n| {
                        n.map(&mut |x| match x {
                            Node::Bound { expr, .. } => args.iter().position(|a| a.0 == *expr).and_then(|i| kept.get(i).cloned()),
                            _ => None,
                        })
                    });
                    return Ok((e, ty));
                }
                if let Ok(e) = self.coerce_assign(e, &t, "", &ty) {
                    return Ok((e, ty));
                }
            }
        }
        let (exprs, types): (Vec<BExpr>, Vec<DataType>) = args.into_iter().unzip();
        let types = types.into_iter().map(|t| DataType::from_oid(t.oid()).unwrap_or(t)).collect();
        let call = crate::functions::Call::new(self.catalog, func, types)?;
        Ok((BExpr::UserFn { call: std::sync::Arc::new(call), args: exprs }, ty))
    }

    /// A user's function in FROM, if the call is one
    /// A function in FROM. (`several`: its columns are not the only ones)
    fn function_in_from(&mut self, name: &String, args: &[Expr], col_defs: &[(String, ast::TypeName, Loc)], loc: Loc, several: bool) -> PgResult<InFrom> {
        let saved_mode = self.scope().mode;
        self.scope().mode = Mode::NoAgg("functions in FROM");
        let active = std::mem::replace(&mut self.scope().lateral, true);
        let bound = (|| -> PgResult<BoundSrf> {
            let mut defs = Vec::new();
            for (n, t, _) in col_defs {
                defs.push((n.clone(), t.resolve()?));
            }
            let bound = match self.bind_user_srf(name, args, loc, &defs) {
                Ok(Some(b)) => return Ok(b),
                Ok(None) => {
                    let (b, argnames) = self.bind_srf_args(args)?;
                    match self.bind_srf(name, b, &argnames, &defs) {
                        Ok(b @ BoundSrf { func: crate::syscat::Srf::Scalar(_), .. }) => {
                            let call = Expr::Func { name: name.clone(), args: args.to_vec(), star: false, distinct: false, filter: None, order_by: vec![], sql_syntax: false, within: false, loc };
                            let (e, ty) = self.bind_expr(&call)?;
                            return Ok(BoundSrf { args: vec![e], ty, ..b });
                        }
                        r => r,
                    }
                }
                Err(e) => Err(e),
            };
            bound.map_err(|e| {
                let lits: Vec<&Expr> = args.iter().filter(|a| matches!(a, Expr::Literal(Literal::String(_), _))).collect();
                let e = if is_input_error(&e) && lits.len() == 1 { errpos(e, lits[0].location()) } else { e };
                let e = match col_defs.first() {
                    Some(d) if e.message.starts_with("a column definition list") => errpos(e, d.2.get()),
                    _ => e,
                };
                errpos(e, loc.get())
            })
        })();
        self.scope().mode = saved_mode;
        self.scope().lateral = active;
        let BoundSrf { func, args, ty, cols, value_name } = bound?;
        // ROW(...) says nothing about the columns' names here
        let anonymous = matches!(func, crate::syscat::Srf::Json(crate::adt::json::JsonSrf::Record { populate: true, .. }))
            && col_defs.is_empty()
            && matches!(&args[0], BExpr::Row(_, info) if info.desc.iter().enumerate().all(|(i, d)| d.0 == format!("f{}", i + 1)));
        if anonymous || cols.as_ref().is_some_and(|c| c.is_empty()) {
            return Err(errpos(
                PgError::new(code::SYNTAX_ERROR, "a column definition list is required for functions returning \"record\""),
                loc.get(),
            ));
        }
        // the fields of a composite type are columns
        let row_type = match (&cols, &crate::pgtype::base_type(&ty)) {
            (None, DataType::Composite(o)) => *o,
            (Some(_), DataType::Composite(o)) if !several => *o,
            _ => 0,
        };
        let cols = if cols.is_none() && row_type != 0 { Some(crate::pgtype::row_desc(row_type).unwrap_or_default().to_vec()) } else { cols };
        let func = match (func, &cols) {
            (crate::syscat::Srf::Unnest, Some(c)) => crate::syscat::Srf::UnnestRows(c.len()),
            _ => func,
        };
        Ok(InFrom { func, args, ty, cols, value_name, row_type })
    }

    fn bind_user_srf(&mut self, name: &str, args: &[Expr], loc: Loc, col_defs: &[(String, DataType)]) -> PgResult<Option<BoundSrf>> {
        if !pgcat::procs_called(name).iter().any(|p| p.oid >= pgcat::FIRST_NORMAL_OID) {
            return Ok(None);
        }
        let e = Expr::Func { name: name.to_string(), args: args.to_vec(), star: false, distinct: false, filter: None, order_by: vec![], sql_syntax: false, within: false, loc };
        let saved = self.set_at.replace(&e as *const Expr as usize);
        let node = crate::parse_expr::Transformer { ps: self }.transform_expr(&e);
        self.set_at = saved;
        let node = node?;
        let Node::FuncExpr { funcid, args, .. } = &node else { return Ok(None) };
        if !pgcat::users_function(*funcid) {
            return Ok(None);
        }
        // the call itself is neither inlined nor evaluated in advance
        let ty = Self::node_type(&node)?;
        let bound = args.iter().map(|a| self.exec_node(a.clone())).collect::<PgResult<Vec<_>>>()?;
        self.no_inline = true;
        let r = self.user_call(*funcid, bound, vec![], ty);
        self.no_inline = false;
        let (e, ty) = r?;
        if let Some(reg) = self.explain.as_mut() {
            reg.record(&e, node, &self.became);
        }
        let BExpr::UserFn { call, args } = e else { return Ok(None) };
        let f = &call.func;
        let no_defs = |what: &str| if col_defs.is_empty() { Ok(()) } else { pg_err!(code::SYNTAX_ERROR, "a column definition list is {what}") };
        let mut call = (*call).clone();
        let mut value_name = None;
        if matches!(DataType::from_oid(f.ret.oid), Some(DataType::Composite(_))) {
            no_defs("redundant for a function returning a named composite type")?;
        } else if ty == DataType::Record && call.columns.is_some() {
            no_defs("redundant for a function with OUT parameters")?;
        } else if ty == DataType::Record {
            call.columns = Some(col_defs.to_vec());
        } else {
            no_defs("only allowed for functions returning \"record\"")?;
            value_name = call.value_name().map(str::to_string);
        }
        let cols = call.columns.clone();
        let args = vec![BExpr::UserFn { call: std::sync::Arc::new(call), args }];
        Ok(Some(BoundSrf { func: crate::syscat::Srf::User, args, ty, cols, value_name }))
    }

    /// The forms parse_expr.rs does not transform yet (ParseState::fallback)
    fn bind_expr_node(&mut self, e: &Expr) -> PgResult<Typed> {
        if let Expr::Assembled { ty, column, parts } = e {
            let ty = ty.resolve()?;
            let mut whole = BExpr::Const(Datum::Null);
            for (path, value) in parts {
                whole = if path.is_empty() {
                    let (v, vt) = self.bind_scalar(value)?;
                    self.coerce_assign(v, &vt, column, &ty).map_err(|e| assign_errpos(e, value))?
                } else {
                    self.assign_part(whole, &ty, path, value, column, None, None)?
                };
            }
            return Ok((whole, ty));
        }
        if let Expr::Assigned { expr, ty, column } = e {
            let (v, vt) = self.bind_scalar(expr)?;
            return Ok((self.coerce_assign(v, &vt, column, ty).map_err(|e| assign_errpos(e, expr))?, ty.clone()));
        }
        match e {
            Expr::Default => pg_err!(code::SYNTAX_ERROR, "DEFAULT is not allowed in this context"),
            // (cursors.rs finds the row)
            Expr::CurrentOf(_) => Ok((BExpr::Const(Datum::Bool(true)), DataType::Bool)),
            Expr::Variadic(_) => pg_err!(code::SYNTAX_ERROR, "VARIADIC is only allowed for the last argument of a function call"),
            Expr::Func { name, args, star, distinct, filter, order_by, within, .. } => self.bind_func_fallback(name, args, *star, *distinct, filter.as_deref(), order_by, *within),
            other => pg_err!(code::INTERNAL_ERROR, "the binder has no fallback for {}", other.to_sql()),
        }
    }


    /// The arguments of a set-returning function. NULL::table as the base
    /// of json_populate_record() and its kin is a record of NULLs with the
    /// table's columns (table row types are not types here otherwise).
    fn bind_srf_args(&mut self, args: &[Expr]) -> PgResult<(Vec<Typed>, Vec<String>)> {
        let (args, names) = crate::parse_expr::split_named(args);
        Ok((args.into_iter().map(|a| self.bind_expr(a)).collect::<PgResult<_>>()?, names))
    }

    /// The columns of a set-returning function: its OUT parameters, or
    /// the column definition list of a function returning record
    fn srf_result(&self, name: &str, func: crate::syscat::Srf, mut args: Vec<BExpr>, ty: DataType, col_defs: &[(String, DataType)]) -> PgResult<BoundSrf> {
        use crate::adt::json::JsonSrf;
        use crate::syscat::Srf;
        let mut value_name = None;
        let null_base = |d: &[(String, DataType)]| crate::types::RecordVal::datum(vec![Datum::Null; d.len()], std::sync::Arc::new(d.to_vec()));
        let no_defs = |what: &str| if col_defs.is_empty() { Ok(()) } else { pg_err!(code::SYNTAX_ERROR, "{what}") };
        const OUT_PARAMS: &str = "a column definition list is redundant for a function with OUT parameters";
        const NOT_RECORD: &str = "a column definition list is only allowed for functions returning \"record\"";
        let mut func = func;
        let cols = match func {
            Srf::Json(JsonSrf::Each { jsonb, text }) => {
                no_defs(OUT_PARAMS)?;
                Some(JsonSrf::each_desc(jsonb, text))
            }
            Srf::Json(JsonSrf::ArrayElements { .. }) => {
                no_defs(NOT_RECORD)?;
                value_name = Some("value");
                None
            }
            Srf::Json(JsonSrf::Record { populate: false, .. }) => {
                args.insert(0, BExpr::Const(null_base(col_defs)));
                Some(col_defs.to_vec())
            }
            Srf::Json(JsonSrf::Record { populate: true, .. }) => {
                if let (DataType::Domain(o), Srf::Json(JsonSrf::Record { domain, .. })) = (&ty, &mut func) {
                    *domain = *o;
                }
                if let DataType::Composite(o) = crate::pgtype::base_type(&ty) {
                    no_defs("a column definition list is redundant for a function returning a named composite type")?;
                    // NULL stands for a row of NULLs
                    let base = args[0].clone();
                    let nulls = Datum::Record(std::sync::Arc::new(crate::types::RecordVal::nulls(o)));
                    args[0] = BExpr::Case { whens: vec![(BExpr::IsNull { expr: Box::new(base.clone()), negated: false }, BExpr::Const(nulls))], else_expr: Some(Box::new(base)) };
                    args.truncate(2);
                    return Ok(BoundSrf { func, args, ty, cols: Some(crate::pgtype::row_desc(o).unwrap_or_default().to_vec()), value_name: None });
                }
                // the base record says what the columns are
                let desc = match &args[0] {
                    // an anonymous record's columns come from the list
                    BExpr::Row(_, info) if !col_defs.is_empty() => {
                        let mismatch = |d: String| Err(PgError::new(code::DATATYPE_MISMATCH, "function return row and query-specified return row do not match").with_detail(d));
                        let (n, want) = (info.desc.len(), col_defs.len());
                        if n != want {
                            let s = if n == 1 { "" } else { "s" };
                            return mismatch(format!("Returned row contains {n} attribute{s}, but query expects {want}."));
                        }
                        if let Some(i) = (0..n).find(|&i| info.desc[i].1.oid() != col_defs[i].1.oid()) {
                            return mismatch(format!("Returned type {} at ordinal position {}, but query expects {}.", info.desc[i].1.name(), i + 1, col_defs[i].1.name()));
                        }
                        args.truncate(2);
                        return Ok(BoundSrf { func, args, ty, cols: Some(col_defs.to_vec()), value_name: None });
                    }
                    BExpr::Row(_, info) => Some(info.desc.to_vec()),
                    BExpr::Const(Datum::Record(r)) => Some(r.desc().to_vec()),
                    _ if ty != DataType::Record => return pg_err!(code::DATATYPE_MISMATCH, "first argument of {name} must be a row type"),
                    _ => None,
                };
                match desc {
                    Some(d) => {
                        no_defs("a column definition list is redundant for a function returning a named composite type")?;
                        args.truncate(2);
                        Some(d)
                    }
                    None => {
                        args[0] = BExpr::Const(null_base(col_defs));
                        args.truncate(2);
                        Some(col_defs.to_vec())
                    }
                }
            }
            f => {
                if f == Srf::PgPartitionAncestors {
                    value_name = Some("relid");
                }
                let cs = crate::syscat::srf_columns(f);
                no_defs(if cs.is_some() { OUT_PARAMS } else { NOT_RECORD })?;
                cs.map(|c| c.into_iter().map(|(n, t)| (n.to_string(), t)).collect())
            }
        };
        Ok(BoundSrf { func, args, ty, cols, value_name: value_name.map(str::to_string) })
    }

    /// Set-returning functions allowed in FROM.
    /// Set-returning functions: resolved with func_get_detail() and
    /// dispatched by prosrc.
    fn bind_srf(&mut self, name: &str, mut b: Vec<Typed>, argnames: &[String], col_defs: &[(String, DataType)]) -> PgResult<BoundSrf> {
        use pgcat::parse_func::{FuncDetail, func_get_detail_named, func_lookup_error};
        let mut oids: Vec<u32> = b.iter().map(|x| x.1.oid()).collect();
        let mut m = match func_get_detail_named(name, &oids, argnames, false, true, true)? {
            FuncDetail::Found(m) => m,
            d @ (FuncDetail::NotFound { .. } | FuncDetail::Multiple) => return Err(func_lookup_error(name, &oids, &d)),
            FuncDetail::Coercion { .. } => return pg_err!(code::FEATURE_NOT_SUPPORTED, "function {name} in FROM is not implemented yet"),
        };
        // expand_function_arguments(): the arguments in the function's
        // order, and its defaults
        let total = m.proc.args.len();
        if m.argnumbers.is_some() || (b.len() < total && total - b.len() <= m.proc.defaults.len()) {
            let numbers = m.argnumbers.take().unwrap_or_else(|| (0..total).collect());
            for &k in &numbers[b.len()..] {
                let value = m.proc.defaults.len().checked_sub(total - k).and_then(|i| m.proc.defaults[i]);
                b.push((BExpr::Const(value.map_or(Datum::Null, |s| Datum::Text(s.into()))), DataType::Unknown));
            }
            let mut order: Vec<_> = numbers.into_iter().zip(b).collect();
            order.sort_by_key(|x| x.0);
            b = order.into_iter().map(|x| x.1).collect();
            oids = b.iter().map(|x| x.1.oid()).collect();
            m.true_typeids = m.proc.args.to_vec();
        }
        let mut declared = m.true_typeids.clone();
        let expected = pgcat::parse_coerce::enforce_generic_type_consistency(&oids, &mut declared, m.proc.ret, false)?;
        self.calls_builtin(m.proc.oid);
        let srf = match crate::sysfuncs::sql_function(m.proc.oid).map(crate::syscat::Srf::System).or_else(|| srf_of(m.proc.src)) {
            Some(f) => f,
            // (the call is evaluated like any other)
            None if !m.proc.retset && m.proc.ret != 2249 && m.proc.oid < pgcat::FIRST_NORMAL_OID => {
                let Some(ty) = DataType::from_oid(expected) else { return Err(func_not_implemented(name, &oids, &m)) };
                if !col_defs.is_empty() {
                    return pg_err!(code::SYNTAX_ERROR, "a column definition list is only allowed for functions returning \"record\"");
                }
                return Ok(BoundSrf { func: crate::syscat::Srf::Scalar(m.proc.oid), args: vec![], ty, cols: None, value_name: None });
            }
            None if !m.proc.retset => {
                return pg_err!(code::FEATURE_NOT_SUPPORTED, "function {name} in FROM is not implemented yet");
            }
            None => return Err(func_not_implemented(name, &oids, &m)),
        };
        let Some(ty) = DataType::from_oid(expected) else { return Err(func_not_implemented(name, &oids, &m)) };
        // make_fn_arguments()
        let mut out = Vec::new();
        for ((e, t), d) in b.into_iter().zip(declared.iter()) {
            if pgcat::parse_coerce::is_polymorphic_type(*d) {
                out.push(e);
                continue;
            }
            let Some(want) = DataType::from_oid(*d) else { return Err(func_not_implemented(name, &oids, &m)) };
            out.push(if want.oid() == t.oid() { e } else { self.coerce(e, &t, &want, false)? });
        }
        self.srf_result(name, srf, out, ty, col_defs)
    }

    // ------------------------------------------------------------------
    // Operators: make_op() of parse_oper.c. The operator is chosen by the
    // ported oper()/left_oper() over PostgreSQL 19.0's pg_operator; its
    // implementation function (oprcode's prosrc) picks the executor node.
    // ------------------------------------------------------------------

    /// The type an operand is coerced to for a declared argument type:
    /// the operand's own type when it already is that type (keeping its
    /// typmod), the other operand's type for an unknown literal that
    /// binary_oper_exact() matched to it, else the declared type.
    fn operand_type(actual: &DataType, other: Option<&DataType>, declared: u32) -> Option<DataType> {
        if *actual != DataType::Unknown && actual.oid() == declared {
            return Some(actual.clone());
        }
        if let Some(o) = other {
            if *o != DataType::Unknown && o.oid() == declared {
                return Some(o.clone());
            }
        }
        match DataType::from_oid(declared)? {
            // bpchar without a length: compare as text (no padding)
            DataType::Char(_) => Some(DataType::Text),
            t => Some(t),
        }
    }

    /// Look up an operator (oper() or left_oper()) and resolve its
    /// polymorphic argument and result types.
    fn lookup_op(&self, opname: &str, lt: Option<&DataType>, rt: &DataType) -> PgResult<ResolvedOp> {
        let name = opname.strip_prefix("pg_catalog.").map(|n| format!("pg_catalog.{n}")).unwrap_or_else(|| opname.to_string());
        let (op, mut actual, mut declared) = match lt {
            Some(lt) => {
                let op = pgcat::parse_oper::oper(&name, lt.oid(), rt.oid())?;
                (op, vec![lt.oid(), rt.oid()], vec![op.left, op.right])
            }
            None => {
                let op = pgcat::parse_oper::left_oper(&name, rt.oid())?;
                (op, vec![rt.oid()], vec![op.right])
            }
        };
        let result = pgcat::parse_coerce::enforce_generic_type_consistency(&actual, &mut declared, op.result, false)?;
        // make_fn_arguments(): an argument declared with a polymorphic type
        // keeps its own type
        for (d, a) in declared.iter_mut().zip(actual.iter_mut()) {
            if pgcat::parse_coerce::is_polymorphic_type(*d) {
                *d = *a;
            }
        }
        let proc = pgcat::proc_row(op.code);
        let src = proc.map(|p| p.src).unwrap_or("");
        let proname = proc.map(|p| p.name).unwrap_or("");
        Ok(ResolvedOp { op, declared, result, src, proname })
    }

    fn op_not_implemented(r: &ResolvedOp) -> PgError {
        let (l, rt) = if r.declared.len() == 2 { (r.declared[0], r.declared[1]) } else { (0, r.declared[0]) };
        PgError::new(
            code::FEATURE_NOT_SUPPORTED,
            format!("operator {} is not implemented yet", pgcat::parse_oper::op_signature_string(r.op.name, l, rt)),
        )
        .with_detail(format!("Its implementation function {} has not been ported.", r.proname))
    }

    /// The executor node for a resolved operator (ExecInitExpr of an
    /// OpExpr): chosen by the operator's implementation function
    fn build_op(&mut self, ro: ResolvedOp, l: Option<Typed>, r: Typed) -> PgResult<Typed> {
        let (r, rt) = r;
        let Some((l, lt)) = l else {
            let Some(target) = Self::operand_type(&rt, None, ro.declared[0]) else { return Err(Self::op_not_implemented(&ro)) };
            let e = self.coerce(r, &rt, &target, false)?;
            return match op_impl(&ro) {
                Some(OpImpl::Neg) if target == DataType::Interval => {
                    Ok((BExpr::Func { func: ScalarFunc::Dt(DtOp::IntervalNeg), args: vec![e], ty: DataType::Interval }, DataType::Interval))
                }
                Some(OpImpl::Neg) if target.is_numeric() => Ok((BExpr::Neg { ty: target.clone(), expr: Box::new(e) }, target)),
                Some(OpImpl::Plus) if target.is_numeric() => Ok((e, target)),
                Some(OpImpl::Builtin(func)) => {
                    let Some(rty) = DataType::from_oid(ro.result) else { return Err(Self::op_not_implemented(&ro)) };
                    Ok((BExpr::Func { func, args: vec![e], ty: rty.clone() }, rty))
                }
                // any other built-in function of the operator (int4abs for
                // @, dsqrt for |/ ...), called like the function itself
                _ => match (crate::fmgr::lookup(ro.src).map(|b| b.func), DataType::from_oid(ro.result)) {
                    (Some(crate::fmgr::Impl::Scalar(func)), Some(rty)) => Ok((BExpr::Func { func, args: vec![e], ty: rty.clone() }, rty)),
                    _ => Err(Self::op_not_implemented(&ro)),
                },
            };
        };
        let (Some(tl), Some(tr), Some(rty)) = (
            Self::operand_type(&lt, Some(&rt), ro.declared[0]),
            Self::operand_type(&rt, Some(&lt), ro.declared[1]),
            DataType::from_oid(ro.result),
        ) else {
            return Err(Self::op_not_implemented(&ro));
        };
        let Some(imp) = op_impl(&ro) else { return Err(Self::op_not_implemented(&ro)) };
        match imp {
            OpImpl::Cmp(cmp) => {
                let target = cmp_operand_type(&tl, &tr)?;
                // array_eq() and array_cmp() ask for them when they run
                if let DataType::Array(e) = crate::pgtype::base_type(&target)
                    && !has_order(&e)
                {
                    let what = if matches!(cmp, CmpOp::Eq | CmpOp::Ne) { "an equality operator" } else { "a comparison function" };
                    return pg_err!(code::UNDEFINED_FUNCTION, "could not identify {what} for type {}", e.name());
                }
                let l = self.coerce(l, &lt, &target, false)?;
                let r = self.coerce(r, &rt, &target, false)?;
                Ok((BExpr::Cmp { op: cmp, left: Box::new(l), right: Box::new(r) }, DataType::Bool))
            }
            OpImpl::Arith(aop) => {
                // cross-type operators (int48pl, float48mul, ...) compute
                // in the result type
                let l = self.coerce(l, &lt, &tl, false)?;
                let l = self.coerce(l, &tl, &rty, false)?;
                let r = self.coerce(r, &rt, &tr, false)?;
                let r = self.coerce(r, &tr, &rty, false)?;
                Ok((BExpr::Arith { op: aop, ty: rty.clone(), left: Box::new(l), right: Box::new(r) }, rty))
            }
            OpImpl::Datetime => {
                let l = self.coerce(l, &lt, &tl, false)?;
                let r = self.coerce(r, &rt, &tr, false)?;
                self.bind_datetime_arith(ro.op.name, l, &tl, r, &tr).map_err(|_| Self::op_not_implemented(&ro))
            }
            OpImpl::TextCat => {
                // textcat, and anytextcat/textanycat, which apply the other
                // operand's output function
                let l = self.coerce(l, &lt, &tl, false)?;
                let r = self.coerce(r, &rt, &tr, false)?;
                // anytextcat is "select $1::text || $2": the cast to text
                let l = self.coerce(l, &tl, &DataType::Text, true)?;
                let r = self.coerce(r, &tr, &DataType::Text, true)?;
                Ok((BExpr::Concat(Box::new(l), Box::new(r)), DataType::Text))
            }
            OpImpl::Array(func) => {
                let l = self.coerce(l, &lt, &tl, false)?;
                let r = self.coerce(r, &rt, &tr, false)?;
                Ok((BExpr::Cat { func, args: vec![l, r], ty: rty.clone() }, rty))
            }
            OpImpl::Regex { ci, negated } => {
                let l = self.coerce(l, &lt, &tl, false)?;
                let r = self.coerce(r, &rt, &tr, false)?;
                let l = self.coerce_to_text(l, &tl)?;
                let r = self.coerce_to_text(r, &tr)?;
                Ok((BExpr::Regex { expr: Box::new(l), pattern: Box::new(r), case_insensitive: ci, negated }, DataType::Bool))
            }
            OpImpl::Like { ci, negated } => {
                let l = self.coerce(l, &lt, &tl, false)?;
                let r = self.coerce(r, &rt, &tr, false)?;
                let l = self.coerce_to_text(l, &tl)?;
                let r = self.coerce_to_text(r, &tr)?;
                Ok((BExpr::Like { expr: Box::new(l), pattern: Box::new(r), case_insensitive: ci, negated }, DataType::Bool))
            }
            OpImpl::Builtin(func) => {
                let l = self.coerce(l, &lt, &tl, false)?;
                let r = self.coerce(r, &rt, &tr, false)?;
                Ok((BExpr::Func { func, args: vec![l, r], ty: rty.clone() }, rty))
            }
            OpImpl::Neg | OpImpl::Plus => Err(Self::op_not_implemented(&ro)),
        }
    }

    /// Date/time operators (the datetime rows of pg_operator).
    fn bind_datetime_arith(&mut self, op: &str, l: BExpr, lt: &DataType, r: BExpr, rt: &DataType) -> PgResult<Typed> {
        use DataType as T;
        use DtOp::*;
        let ts = T::Timestamp(None);
        let tz = T::TimestampTz(None);
        let iv = T::Interval;
        let ambiguous = || {
            PgError::new(code::AMBIGUOUS_FUNCTION, format!("operator is not unique: {} {op} {}", lt.name(), rt.name()))
                .with_hint("Could not choose a best candidate operator. You might need to add explicit type casts.")
        };
        // an unknown literal takes the type that makes the operator unique
        let (lt2, rt2) = match (lt, rt) {
            (T::Unknown, T::Unknown) => return Err(ambiguous()),
            (T::Unknown, o) | (o, T::Unknown) => {
                let other = match (op, o) {
                    ("-", _) => o.clone(),
                    ("+", T::Timestamp(_) | T::TimestampTz(_) | T::Interval) => iv.clone(),
                    ("*" | "/", T::Interval) => T::Float8,
                    _ => return Err(ambiguous()),
                };
                if matches!(lt, T::Unknown) { (other, rt.clone()) } else { (lt.clone(), other) }
            }
            _ => (lt.clone(), rt.clone()),
        };
        let kind = |t: &DataType| match t {
            T::Date => 'D',
            T::Time(_) => 'T',
            T::TimeTz(_) => 'E',
            T::Timestamp(_) => 'S',
            T::TimestampTz(_) => 'Z',
            T::Interval => 'I',
            t if t.is_integer() => 'N',
            t if t.is_numeric() => 'F',
            _ => '?',
        };
        let (a, b) = (kind(&lt2), kind(&rt2));
        // (operator, swap operands, left type, right type, result)
        let pick: Option<(DtOp, bool, DataType, DataType, DataType)> = match (op, a, b) {
            ("+", 'D', 'N') => Some((DateAddInt, false, T::Date, T::Int4, T::Date)),
            ("+", 'N', 'D') => Some((DateAddInt, true, T::Date, T::Int4, T::Date)),
            ("+", 'D', 'I') => Some((DateAddInterval, false, T::Date, iv.clone(), ts.clone())),
            ("+", 'I', 'D') => Some((DateAddInterval, true, T::Date, iv.clone(), ts.clone())),
            ("+", 'D', 'T') => Some((DateAddTime, false, T::Date, T::Time(None), ts.clone())),
            ("+", 'T', 'D') => Some((DateAddTime, true, T::Date, T::Time(None), ts.clone())),
            ("+", 'D', 'E') => Some((DateAddTimeTz, false, T::Date, T::TimeTz(None), tz.clone())),
            ("+", 'E', 'D') => Some((DateAddTimeTz, true, T::Date, T::TimeTz(None), tz.clone())),
            ("+", 'E', 'I') => Some((TimeAddInterval, false, T::TimeTz(None), iv.clone(), T::TimeTz(None))),
            ("+", 'I', 'E') => Some((TimeAddInterval, true, T::TimeTz(None), iv.clone(), T::TimeTz(None))),
            ("-", 'E', 'I') => Some((TimeSubInterval, false, T::TimeTz(None), iv.clone(), T::TimeTz(None))),
            ("+", 'S', 'I') => Some((TsAddInterval, false, ts.clone(), iv.clone(), ts.clone())),
            ("+", 'I', 'S') => Some((TsAddInterval, true, ts.clone(), iv.clone(), ts.clone())),
            ("+", 'Z', 'I') => Some((TstzAddInterval, false, tz.clone(), iv.clone(), tz.clone())),
            ("+", 'I', 'Z') => Some((TstzAddInterval, true, tz.clone(), iv.clone(), tz.clone())),
            ("+", 'T', 'I') => Some((TimeAddInterval, false, T::Time(None), iv.clone(), T::Time(None))),
            ("+", 'I', 'T') => Some((TimeAddInterval, true, T::Time(None), iv.clone(), T::Time(None))),
            ("+", 'I', 'I') => Some((IntervalAdd, false, iv.clone(), iv.clone(), iv.clone())),
            ("-", 'D', 'N') => Some((DateSubInt, false, T::Date, T::Int4, T::Date)),
            ("-", 'D', 'D') => Some((DateDiff, false, T::Date, T::Date, T::Int4)),
            ("-", 'D', 'I') => Some((DateSubInterval, false, T::Date, iv.clone(), ts.clone())),
            ("-", 'S' | 'D', 'S') | ("-", 'S', 'D') => Some((TsDiff, false, ts.clone(), ts.clone(), iv.clone())),
            ("-", 'Z', 'Z' | 'S' | 'D') | ("-", 'S' | 'D', 'Z') => Some((TstzDiff, false, tz.clone(), tz.clone(), iv.clone())),
            ("-", 'S', 'I') => Some((TsSubInterval, false, ts.clone(), iv.clone(), ts.clone())),
            ("-", 'Z', 'I') => Some((TstzSubInterval, false, tz.clone(), iv.clone(), tz.clone())),
            ("-", 'T', 'T') => Some((TimeDiff, false, T::Time(None), T::Time(None), iv.clone())),
            ("-", 'T', 'I') => Some((TimeSubInterval, false, T::Time(None), iv.clone(), T::Time(None))),
            ("-", 'I', 'I') => Some((IntervalSub, false, iv.clone(), iv.clone(), iv.clone())),
            ("*", 'I', 'N' | 'F') => Some((IntervalMul, false, iv.clone(), T::Float8, iv.clone())),
            ("*", 'N' | 'F', 'I') => Some((IntervalMul, true, iv.clone(), T::Float8, iv.clone())),
            ("/", 'I', 'N' | 'F') => Some((IntervalDiv, false, iv.clone(), T::Float8, iv.clone())),
            _ => None,
        };
        let Some((f, swap, want_l, want_r, ty)) = pick else {
            return Err(op_not_exist(&format!("{} {op} {}", lt.name(), rt.name())));
        };
        let (l, lt, r, rt) = if swap { (r, rt.clone(), l, lt.clone()) } else { (l, lt.clone(), r, rt.clone()) };
        let l = self.coerce(l, &lt, &want_l, false)?;
        let r = self.coerce(r, &rt, &want_r, false)?;
        Ok((BExpr::Func { func: ScalarFunc::Dt(f), args: vec![l, r], ty: ty.clone() }, ty))
    }

    /// The comparison of two columns that JOIN ... USING makes (oper() +
    /// make_op())
    fn resolve_cmp(&mut self, l: BExpr, lt: &DataType, r: BExpr, rt: &DataType, op: &str) -> PgResult<BExpr> {
        let ro = self.lookup_op(op, Some(lt), rt)?;
        if !matches!(op_impl(&ro), Some(OpImpl::Cmp(_) | OpImpl::Builtin(ScalarFunc::Geo(_)))) {
            return Err(Self::op_not_implemented(&ro));
        }
        Ok(self.build_op(ro, Some((l, lt.clone())), (r, rt.clone()))?.0)
    }

    fn coerce_bool(&mut self, e: BExpr, t: &DataType, what: &str) -> PgResult<BExpr> {
        match t {
            DataType::Bool => Ok(e),
            DataType::Unknown => self.coerce(e, t, &DataType::Bool, false),
            _ => pg_err!(code::DATATYPE_MISMATCH, "argument of {what} must be type boolean, not type {}", t.name()),
        }
    }

    fn coerce_to_text(&mut self, e: BExpr, t: &DataType) -> PgResult<BExpr> {
        if *t == DataType::Text {
            return Ok(e);
        }
        if *t == DataType::Unknown {
            return self.coerce(e, t, &DataType::Text, false);
        }
        // the output function, which differs from the cast for bool
        if *t == DataType::Bool {
            return Ok(BExpr::Func { func: ScalarFunc::Text(crate::adt::varlena::TextOp::Output), args: vec![e], ty: DataType::Text });
        }
        Ok(BExpr::Cast { expr: Box::new(e), from: t.clone(), to: DataType::Text, explicit: false })
    }

    /// coerce_type(): unknown literals and parameters take the target type
    /// directly; other types get a cast node.
    fn coerce(&mut self, e: BExpr, from: &DataType, to: &DataType, explicit: bool) -> PgResult<BExpr> {
        if from == to {
            return Ok(e);
        }
        // coerce_to_domain(): the constraints come after the cast. (A value
        // of the same composite type has passed them)
        if let (DataType::Unknown, BExpr::Const(Datum::Text(s))) = (from, &e)
            && !matches!(to, DataType::Domain(_))
            && crate::pgtype::has_domain(to)
        {
            return Ok(BExpr::Const(crate::literals::read(s, to, || crate::typecmds::input(self.catalog, self.session, s, to))?));
        }
        let checks = if crate::pgtype::has_domain(to) { crate::domains::Checks::new(self.catalog, self.session, to)? } else { None };
        let base = crate::pgtype::base_type(to);
        let e = if *from == base { e } else { self.coerce_plain(e, from, &base, explicit)? };
        Ok(match checks {
            Some(checks) => BExpr::Domain { expr: Box::new(e), checks },
            None => e,
        })
    }

    fn coerce_plain(&mut self, e: BExpr, from: &DataType, to: &DataType, explicit: bool) -> PgResult<BExpr> {
        if *from == DataType::Unknown {
            match &e {
                BExpr::Const(Datum::Text(s)) => return Ok(BExpr::Const(crate::literals::read(s, to, || crate::syscat::datum_in(self.catalog, self.session, s, to))?)),
                BExpr::Const(Datum::Null) => return Ok(e),
                BExpr::Param(i) => {
                    if let DataType::Reg(_) = to {
                        self.params[*i] = Some(DataType::Text);
                        return Ok(BExpr::Cast { expr: Box::new(e.clone()), from: DataType::Text, to: to.clone(), explicit: false });
                    }
                    self.params[*i] = Some(to.clone());
                    return Ok(e);
                }
                _ => {}
            }
        }
        if let BExpr::Const(Datum::Null) = e {
            return Ok(e);
        }
        // (CREATE CAST)
        match pgcat::user_cast(from.oid(), to.oid()) {
            Some(c) if c.method == 'f' => {
                let typmod = crate::syscat::typmod_of(to);
                let mut args = vec![Node::Bound { expr: e, ty: from.clone() }];
                let nargs = pgcat::proc_row(c.func).map_or(1, |p| p.args.len());
                if nargs >= 2 {
                    args.push(Node::Const { ty: DataType::Int4.oid(), typmod: -1, value: Datum::Int4(typmod) });
                }
                if nargs == 3 {
                    args.push(Node::Const { ty: pgcat::BOOLOID, typmod: -1, value: Datum::Bool(explicit) });
                }
                let format = if explicit { CoercionForm::ExplicitCast } else { CoercionForm::ImplicitCast };
                return Ok(self.exec_node(Node::FuncExpr { funcid: c.func, ret: c.target, variadic: false, format, args })?.0);
            }
            Some(c) if c.method == 'b' && crate::pgtype::form(from).same_base(&crate::pgtype::form(to)) => return Ok(e),
            _ => {}
        }
        Ok(BExpr::Cast { expr: Box::new(e), from: from.clone(), to: to.clone(), explicit })
    }

    // ------------------------------------------------------------------
    // Functions and aggregates
    // ------------------------------------------------------------------
    /// A WITH query's own analysis, with the WITH queries it may see: the
    /// earlier ones (all of its list in WITH RECURSIVE). A recursive query
    /// becomes a RecursiveUnion (transformSetOperationTree() on a
    /// self-referencing CTE)
    fn bind_cte(&mut self, k: usize) -> PgResult<Query> {
        let cte = self.ctes[k].clone();
        let self_ref = cte.recursive && crate::parse_cte::is_self_reference(&cte.query, &cte.name);
        let saved = if cte.recursive { Vec::new() } else { self.ctes.split_off(k) };
        let nhidden = self.hidden_ctes.len();
        self.hidden_ctes.extend(saved.iter().map(|c| c.name.clone()));
        let r = if cte.search.is_some() || cte.cycle.is_some() {
            self.bind_search_cycle(k, &cte, self_ref)
        } else if self_ref {
            self.bind_recursive_cte(k, &cte)
        } else {
            self.bind_select(&cte.query)
        };
        self.hidden_ctes.truncate(nhidden);
        self.ctes.extend(saved);
        r
    }

    /// The part of analyzeCTE() about SEARCH and CYCLE, and
    /// rewriteSearchAndCycle(): the columns that these add are made by
    /// queries around the two terms
    fn bind_search_cycle(&mut self, k: usize, cte: &CteDef, recursive: bool) -> PgResult<Query> {
        fn at<T>(e: PgError, loc: Loc) -> PgResult<T> {
            Err(errpos(e, loc.get()))
        }
        let syntax = |m: String| PgError::new(code::SYNTAX_ERROR, m);
        let rows = DataType::Array(Box::new(DataType::Record));
        let mut added: Vec<(String, DataType)> = Vec::new();
        if let Some(s) = &cte.search {
            added.push((s.seq.clone(), if s.breadth { DataType::Record } else { rows.clone() }));
        }
        let mut marks = None;
        if let Some(c) = &cte.cycle {
            let (v, d) = (self.bind_expr(&c.value)?.1, self.bind_expr(&c.default)?.1);
            let mut ty = select_common_type_at(&[v.clone(), d.clone()], "CYCLE", &[c.value.location(), c.default.location()])?;
            if ty == DataType::Unknown {
                ty = DataType::Text;
            }
            if !has_order(&ty) {
                return pg_err!(code::UNDEFINED_FUNCTION, "could not identify an equality operator for type {}", ty.name());
            }
            let cast = |e: &Expr, from: &DataType| -> PgResult<Expr> {
                if *from == ty {
                    return Ok(e.clone());
                }
                let loc = e.location().map_or(Loc::NONE, |l| Loc(l as i32));
                Ok(Expr::Cast { expr: Box::new(e.clone()), type_name: crate::parser::parse_type_name(&ty.name())?, loc })
            };
            let (value, default) = (cast(&c.value, &v)?, cast(&c.default, &d)?);
            self.bind_expr(&value)?;
            self.bind_expr(&default)?;
            marks = Some((value, default));
            added.push((c.mark.clone(), ty.clone()));
            added.push((c.path.clone(), rows));
        }
        // the query as it is written
        if !recursive {
            self.bind_select(&cte.query)?;
            return at(syntax("WITH query is not recursive".into()), cte.loc);
        }
        self.ctes[k].added = added.clone();
        let q = self.bind_recursive_cte(k, cte)?;
        let names: Vec<String> = q.columns.iter().enumerate().map(|(i, c)| cte.columns.get(i).unwrap_or(&c.name).clone()).collect();
        let Some((op, all, right)) = &cte.query.set_op else { return pg_err!(code::INTERNAL_ERROR, "a recursive query without UNION") };
        let several = |s: &SelectStmt| s.set_op.is_some() && s.with.is_none() && s.order_by.is_empty() && s.limit.is_none() && s.offset.is_none();
        if matches!(cte.query.from.as_slice(), [FromItem::Subquery { query, alias, .. }] if alias == "*SELECT*" && several(query)) {
            return pg_err!(code::FEATURE_NOT_SUPPORTED, "with a SEARCH or CYCLE clause, the left side of the UNION must be a SELECT");
        }
        if several(right) {
            return pg_err!(code::SYNTAX_ERROR, "with a SEARCH or CYCLE clause, the right side of the UNION must be a SELECT");
        }
        let check = |what: &str, columns: &[String], loc: Loc| -> PgResult<()> {
            for (i, c) in columns.iter().enumerate() {
                if !names.contains(c) {
                    return at(syntax(format!("{what} column \"{c}\" not in WITH query column list")), loc);
                }
                if columns[..i].contains(c) {
                    return at(PgError::new(code::DUPLICATE_COLUMN, format!("{what} column \"{c}\" specified more than once")), loc);
                }
            }
            Ok(())
        };
        let free = |what: &str, name: &str, loc: Loc| if names.iter().any(|n| n == name) { at(syntax(format!("{what} column name \"{name}\" already used in WITH query column list")), loc) } else { Ok(()) };
        if let Some(s) = &cte.search {
            check("search", &s.columns, s.loc)?;
            free("search sequence", &s.seq, s.loc)?;
        }
        if let Some(c) = &cte.cycle {
            check("cycle", &c.columns, c.loc)?;
            free("cycle mark", &c.mark, c.loc)?;
            free("cycle path", &c.path, c.loc)?;
            if c.mark == c.path {
                return at(syntax("cycle mark column name and cycle path column name are the same".into()), c.loc);
            }
            if let Some(s) = &cte.search {
                for (what, name) in [("mark", &c.mark), ("path", &c.path)] {
                    if s.seq == *name {
                        return at(syntax(format!("search sequence column name and cycle {what} column name are the same")), s.loc);
                    }
                }
            }
        }
        // the recursive reference, whose new columns the right side passes on
        fn reference(f: &FromItem, name: &str) -> Option<String> {
            match f {
                FromItem::Table { name: n, alias, .. } if n == name => Some(alias.clone().unwrap_or_else(|| n.clone())),
                FromItem::Join { left, right, .. } => reference(left, name).or_else(|| reference(right, name)),
                _ => None,
            }
        }
        let shadowed = right.with.iter().flat_map(|w| &w.ctes).any(|c| c.name == cte.name);
        let Some(called) = right.from.iter().find_map(|f| reference(f, &cte.name)).filter(|_| !shadowed) else {
            return pg_err!(code::FEATURE_NOT_SUPPORTED, "with a SEARCH or CYCLE clause, the recursive reference to WITH query \"{}\" must be at the top level of its right-hand SELECT", cte.name);
        };
        let column = |of: &str, name: &str| Expr::ColumnRef(vec![of.to_string(), name.to_string()], Loc::NONE);
        let func = |name: &str, args: Vec<Expr>| Expr::Func { name: format!("pg_catalog.{name}"), args, star: false, distinct: false, filter: None, order_by: vec![], sql_syntax: false, within: false, loc: Loc::NONE };
        let term = |query: SelectStmt, of: &str, again: bool| {
            let row = |columns: &[String], first: Option<Expr>| Expr::Row { items: first.into_iter().chain(columns.iter().map(|c| column(of, c))).collect(), explicit: true, loc: Loc::NONE };
            let path = |columns: &[String], path: &str| {
                let new = Expr::Array(vec![row(columns, None)], Loc::NONE);
                if again { func("array_cat", vec![column(of, path), new]) } else { new }
            };
            let mut exprs: Vec<(Expr, String)> = names.iter().map(|n| (column(of, n), n.clone())).collect();
            if let Some(s) = &cte.search {
                let e = if s.breadth {
                    let depth = if again {
                        func("int8inc", vec![Expr::Field { expr: Box::new(column(of, &s.seq)), name: crate::parse_expr::DEPTH.into(), loc: Loc::NONE }])
                    } else {
                        Expr::Cast { expr: Box::new(Expr::Literal(Literal::Integer("0".into()), Loc::NONE)), type_name: ast::TypeName { name: "int8".into(), typmod: None, scale: None, loc: Loc::NONE }, loc: Loc::NONE }
                    };
                    row(&s.columns, Some(depth))
                } else {
                    path(&s.columns, &s.seq)
                };
                exprs.push((e, s.seq.clone()));
            }
            let mut where_clause = None;
            if let (Some(c), Some((value, default))) = (&cte.cycle, &marks) {
                let mark = if again {
                    where_clause = Some(Expr::BinaryOp { op: "<>".into(), left: Box::new(column(of, &c.mark)), right: Box::new(value.clone()), loc: Loc::NONE });
                    let seen = Expr::AnyAll { op: "=".into(), left: Box::new(row(&c.columns, None)), right: Box::new(column(of, &c.path)), all: false, loc: Loc::NONE };
                    Expr::Case { operand: None, whens: vec![(seen, value.clone())], else_expr: Some(Box::new(default.clone())), loc: Loc::NONE }
                } else {
                    default.clone()
                };
                exprs.push((mark, c.mark.clone()));
                exprs.push((path(&c.columns, &c.path), c.path.clone()));
            }
            let all: Vec<String> = names.iter().cloned().chain(added.iter().filter(|_| again).map(|a| a.0.clone())).collect();
            SelectStmt {
                targets: exprs.into_iter().map(|(expr, n)| SelectItem::Expr { expr, alias: Some(n) }).collect(),
                from: vec![FromItem::Subquery { query: Box::new(query), alias: of.into(), col_aliases: all, lateral: false }],
                where_clause,
                ..Default::default()
            }
        };
        let mut left = cte.query.clone();
        left.set_op = None;
        let with = left.with.take();
        let mut right = (**right).clone();
        right.targets.extend(added.iter().map(|a| SelectItem::Expr { expr: column(&called, &a.0), alias: Some(a.0.clone()) }));
        let mut new = term(left, "*TLOCRN*", false);
        new.with = with;
        new.set_op = Some((*op, *all, Box::new(term(right, "*TROCRN*", true))));
        self.ctes[k].rewritten = true;
        let r = self.bind_recursive_cte(k, &CteDef { query: new, ..cte.clone() });
        self.ctes[k].rewritten = false;
        r
    }

    fn bind_recursive_cte(&mut self, k: usize, cte: &CteDef) -> PgResult<Query> {
        let name = &cte.name;
        let q = &cte.query;
        // parse_cte.rs has checked its form
        let Some((SetOp::Union, all, rec)) = &q.set_op else {
            return pg_err!(code::INVALID_RECURSION, "recursive query \"{name}\" does not have the form non-recursive-term UNION [ALL] recursive-term");
        };
        let mut nonrec = q.clone();
        nonrec.set_op = None;
        self.ctes[k].worktable = Some((usize::MAX, vec![]));
        let q1 = self.bind_select(&nonrec);
        self.ctes[k].worktable = None;
        let q1 = q1?;
        let id = self.next_worktable;
        self.next_worktable += 1;
        let mut columns = q1.columns.clone();
        if !self.ctes[k].rewritten {
            columns.extend(self.ctes[k].added.iter().map(|(n, t)| OutputColumn { name: n.clone(), ty: t.clone(), table_oid: None, attnum: None, collation: Default::default() }));
        }
        self.ctes[k].worktable = Some((id, columns));
        let r = self.bind_select(rec);
        self.ctes[k].worktable = None;
        let q2 = r?;
        if q1.columns.len() != q2.columns.len() {
            return pg_err!(code::SYNTAX_ERROR, "each UNION query must have the same number of columns");
        }
        // the non-recursive term decides the column types
        let mut casts = Vec::new();
        let mut need = false;
        for (i, (a, b)) in q1.columns.iter().zip(&q2.columns).enumerate() {
            let common = select_common_type(&[a.ty.clone(), b.ty.clone()], "UNION")?;
            if common.oid() != a.ty.oid() {
                let e = PgError::new(
                    code::DATATYPE_MISMATCH,
                    format!("recursive query \"{name}\" column {} has type {} in non-recursive term but type {} overall", i + 1, a.ty.name(), common.name()),
                )
                .with_hint("Cast the output of the non-recursive term to the correct type.");
                return Err(errpos(e, target_expr(&nonrec, i).and_then(|e| e.location())));
            }
            // (checkWellFormedRecursion() is followed by analyzeCTE(), which
            // compares the collations)
            let whole = |c: &OutputColumn| if c.collation.strength == crate::collate::Strength::None { crate::collate::State::implicit(c.collation.of(&c.ty), None) } else { c.collation };
            let mut state = whole(a);
            state.merge(whole(b))?;
            if state.strength != crate::collate::Strength::Conflict && state.collation != a.collation.of(&a.ty) {
                let e = PgError::new("42P21", format!("recursive query \"{name}\" column {} has collation \"{}\" in non-recursive term but collation \"{}\" overall", i + 1, crate::collate::name(a.collation.of(&a.ty)), crate::collate::name(state.collation)));
                return Err(errpos(e.with_hint("Use the COLLATE clause to set the collation of the non-recursive term."), target_expr(&nonrec, i).and_then(|e| e.location())));
            }
            need |= b.ty != a.ty;
            casts.push(self.coerce(BExpr::Column(i), &b.ty, &a.ty, false)?);
        }
        // generate_recursion_path(): UNION without ALL de-duplicates with a
        // hash table, so every column type needs a hash opclass
        if !*all && q1.columns.iter().any(|c| !type_is_hashable(&c.ty)) {
            return Err(PgError::new(code::FEATURE_NOT_SUPPORTED, "could not implement recursive UNION").with_detail("All column datatypes must be hashable."));
        }
        let rec_plan = if need { Plan::Project { input: Box::new(q2.plan), exprs: casts } } else { q2.plan };
        Ok(Query { plan: Plan::RecursiveUnion { id, all: *all, nonrec: Box::new(q1.plan), rec: Box::new(rec_plan) }, columns: q1.columns })
    }

    /// Function calls transformExpr() leaves to the binder: aggregates
    /// (Aggref is built here, with the Agg plan), the aggregate-only
    /// syntax used on plain functions, and window functions without OVER
    #[allow(clippy::too_many_arguments)]
    fn bind_func_fallback(&mut self, qualified: &str, args: &[Expr], star: bool, distinct: bool, filter: Option<&Expr>, order_by: &[ast::OrderItem], within: bool) -> PgResult<Typed> {
        let name = qualified.strip_prefix("pg_catalog.").unwrap_or(qualified);
        if within {
            // (what is sorted counts as arguments)
            let below = crate::parse_expr::ParseState::begin_aggregate(self).is_ok();
            let oids: PgResult<Vec<u32>> = args.iter().chain(order_by.iter().map(|o| &o.expr)).map(|a| Ok(self.bind_expr(a)?.1.oid())).collect();
            if below {
                crate::parse_expr::ParseState::end_aggregate(self);
            }
            let oids = oids?;
            use pgcat::parse_func::{FuncDetail, func_get_detail, func_lookup_error};
            return match func_get_detail(qualified, &oids, false, true, true)? {
                FuncDetail::Found(m) if m.proc.kind == 'w' => pg_err!(code::WRONG_OBJECT_TYPE, "window function {name} requires an OVER clause"),
                FuncDetail::Found(_) => pg_err!(code::WRONG_OBJECT_TYPE, "WITHIN GROUP specified, but {name} is not an aggregate function"),
                d => Err(func_lookup_error(qualified, &oids, &d)),
            };
        }
        if !order_by.is_empty() {
            return pg_err!(code::WRONG_OBJECT_TYPE, "ORDER BY specified, but {name} is not an aggregate function");
        }
        if filter.is_some() {
            return pg_err!("42809", "FILTER specified, but {name} is not an aggregate function");
        }
        if star {
            return Err(func_not_exist(name, &[]));
        }
        if distinct {
            return pg_err!(code::SYNTAX_ERROR, "DISTINCT specified, but {name} is not an aggregate function");
        }
        let mut oids = Vec::new();
        for a in args {
            let a = if let Expr::Variadic(x) = a { &**x } else { a };
            oids.push(self.bind_expr(a)?.1.oid());
        }
        use pgcat::parse_func::{FuncDetail, func_get_detail, func_lookup_error};
        let func_variadic = matches!(args.last(), Some(Expr::Variadic(_)));
        let unknown_const = args.len() == 1 && matches!(args[0], Expr::Literal(Literal::String(_), _));
        match func_get_detail(qualified, &oids, unknown_const, !func_variadic, true)? {
            FuncDetail::Found(m) if m.proc.kind == 'w' => pg_err!("42809", "window function {name} requires an OVER clause"),
            FuncDetail::Found(m) if m.proc.kind == 'a' => pg_err!(code::WRONG_OBJECT_TYPE, "WITHIN GROUP is required for ordered-set aggregate {name}"),
            FuncDetail::Found(m) => pg_err!(code::INTERNAL_ERROR, "function {} reached the binder's fallback", m.proc.name),
            d => Err(func_lookup_error(qualified, &oids, &d)),
        }
    }

}

// ----------------------------------------------------------------------
// helpers
// ----------------------------------------------------------------------

/// Does it call a set-returning function (not counting its subqueries)?
pub fn calls_set(e: &Expr) -> bool {
    let mut found = false;
    walk_expr(e, &mut |x| found |= matches!(x, Expr::Func { name, .. } if pgcat::procs_called(name).iter().any(|p| p.retset)));
    found
}

/// Can an item of FROM have references to those before it?
fn may_be_lateral(f: &FromItem) -> bool {
    match f {
        FromItem::Table { .. } => false,
        FromItem::Subquery { lateral, .. } => *lateral,
        FromItem::Function { args, more, .. } => !args.is_empty() || more.iter().any(|f| !f.args.is_empty()),
        FromItem::JsonTable(_) => true,
        FromItem::Join { left, right, .. } => may_be_lateral(left) || may_be_lateral(right),
    }
}

/// The join of two items of FROM: the right one is run for each row of the
/// left one if it reads them. `base`: the width of the row in front of the
/// left item's in what the right one sees
#[allow(clippy::too_many_arguments)]
fn join_items(join: JoinType, left: Plan, right: Plan, lateral: bool, qual: Option<BExpr>, base: usize, left_width: usize, right_width: usize) -> Plan {
    let (left, right) = (Box::new(left), Box::new(right));
    let used = if lateral { crate::rewrite::lateral_columns(&right) } else { Default::default() };
    if used.range(base..).next().is_none() {
        return Plan::NestLoop { join, left, right, qual, left_width, right_width, method: Default::default() };
    }
    match *right {
        Plan::FunctionScan { func, args, ordinality, rel } if used.iter().all(|&i| i >= base) && (base == 0 || !args.iter().any(contains_sublink_expr)) => {
            let args = args.iter().map(|a| a.map_columns(&|i| i - base)).collect();
            Plan::LateralFunction { left, func, args, ordinality, qual, outer: join == JoinType::Left, width: right_width, rel }
        }
        right => Plan::Lateral { join, left, right: Box::new(right), qual, base, left_width, right_width },
    }
}

/// The set-returning functions there are, by prosrc
/// A view of pg_catalog or information_schema: its definition
pub fn system_view(cat: &Catalog, def: &'static crate::syscat::RelDef) -> PgResult<Option<std::sync::Arc<crate::catalog::View>>> {
    static VIEWS: std::sync::LazyLock<std::sync::Mutex<std::collections::HashMap<u32, std::sync::Arc<crate::catalog::View>>>> = std::sync::LazyLock::new(Default::default);
    let sql = if def.sql.is_empty() { pgcat::sysviews::OTHERS.iter().find(|o| o.0 == def.oid).map_or("", |o| o.1) } else { def.sql };
    if sql.is_empty() {
        return Ok(None);
    }
    let mut views = VIEWS.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(v) = views.get(&def.oid) {
        return Ok(Some(v.clone()));
    }
    let Some(ast::Statement::Select(mut query)) = crate::parser::parse(sql)?.pop() else { return pg_err!(code::INTERNAL_ERROR, "{} is not a query", def.name) };
    let _path = names::keep();
    names::enter_system(def.schema);
    crate::resolve::system(cat, &mut query);
    let v = std::sync::Arc::new(crate::catalog::View {
        name: if def.schema == "pg_catalog" { def.name.to_string() } else { names::qualified(def.schema, def.name) },
        oid: def.oid,
        columns: crate::syscat::columns(def).to_vec(),
        collations: vec![],
        query: *query,
        query_sql: sql.to_string(),
        check_option: None,
        invoker: None,
        barrier: None,
        defaults: Default::default(),
        target: None,
        comments: Default::default(),
    });
    views.insert(def.oid, v.clone());
    Ok(Some(v))
}

fn srf_of(src: &str) -> Option<crate::syscat::Srf> {
    use crate::syscat::Srf;
    Some(match src {
        "generate_series_int4" | "generate_series_step_int4" | "generate_series_int8" | "generate_series_step_int8"
        | "generate_series_numeric" | "generate_series_step_numeric" => Srf::GenerateSeries,
        "generate_series_timestamp" | "generate_series_timestamptz" => Srf::GenerateSeriesTs,
        "array_unnest" | "multirange_unnest" => Srf::Unnest,
        "range_minus_multi" | "multirange_minus_multi" => Srf::RangeMinusMulti,
        "generate_subscripts" | "generate_subscripts_nodir" => Srf::GenerateSubscripts,
        "pg_partition_ancestors" => Srf::PgPartitionAncestors,
        "pg_partition_tree" => Srf::PgPartitionTree,
        "text_to_table" | "text_to_table_null" => Srf::TextToTable,
        "regexp_matches" | "regexp_matches_no_flags" => Srf::RegexpMatches,
        "regexp_split_to_table" | "regexp_split_to_table_no_flags" => Srf::RegexpSplitToTable,
        "pg_get_sequence_data" => Srf::PgGetSequenceData,
        "pg_options_to_table" => Srf::PgOptionsToTable,
        "aclexplode" => Srf::AclExplode,
        "pg_input_error_info" => Srf::InputErrorInfo,
        src => match crate::sysfuncs::record_function(src) {
            Some(o) => Srf::System(o),
            None => Srf::Json(crate::adt::json::JsonSrf::from_src(src)?),
        },
    })
}

/// The column that one of a join's alias is
fn base_column(scope: &Scope, mut idx: usize) -> usize {
    while let Some(b) = scope.entries.iter().find(|e| idx >= e.offset && idx < e.offset + e.cols.len()).and_then(|e| e.back.get(idx - e.offset)) {
        idx -= b;
    }
    idx
}

/// The name of a column in the errors about GROUP BY
fn grouped_name(scope: &Scope, idx: usize, name: &str) -> String {
    let at = base_column(scope, idx);
    let Some(e) = scope.entries.iter().find(|e| at >= e.offset && at < e.offset + e.cols.len()) else { return name.to_string() };
    let (alias, col) = (e.alias.trim_start_matches('\0'), &e.cols[at - e.offset].name);
    if alias.is_empty() || alias.starts_with('*') { col.clone() } else { format!("{alias}.{col}") }
}

/// Is it computed as a whole, where its input is?
fn is_leaf(e: &BExpr) -> bool {
    matches!(e, BExpr::Column(_) | BExpr::WindowRef(_) | BExpr::TableOid | BExpr::Ctid | BExpr::SubLink { .. })
}

/// The expression with what it reads of its input as columns of `leaves`
fn pass_leaves(e: &BExpr, leaves: &mut Vec<BExpr>) -> BExpr {
    e.transform(&mut |x| {
        if !is_leaf(x) {
            return None;
        }
        let at = leaves.iter().position(|l| l == x).unwrap_or_else(|| {
            leaves.push(x.clone());
            leaves.len() - 1
        });
        Some(BExpr::Column(at))
    })
}

/// How deep are the calls of set-returning functions nested in it?
fn srf_depth(e: &BExpr) -> usize {
    let mut depth = 0;
    e.transform(&mut |x| {
        let BExpr::SrfCall { args, .. } = x else { return None };
        if !x.returns_set() {
            return None;
        }
        // (a call of a user's function holds the call itself)
        let args = if let [BExpr::UserFn { call, args }] = &args[..] && call.func.retset { args } else { args };
        depth = depth.max(1 + args.iter().map(srf_depth).max().unwrap_or(0));
        Some(BExpr::Const(Datum::Null))
    });
    depth
}

/// split_pathtarget_at_srfs(): the target list over `input`. The calls of
/// set-returning functions that have no other one in their arguments run
/// together in a ProjectSet node, those that take what these return in the
/// next one, and what is around them is computed after that.
fn project_sets(mut input: Plan, mut exprs: Vec<BExpr>) -> Plan {
    loop {
        let depth = exprs.iter().map(srf_depth).max().unwrap_or(0);
        if depth == 0 || depth == 1 && exprs.iter().all(|e| e.returns_set() || srf_depth(e) == 0) {
            return Plan::Project { input: Box::new(input), exprs };
        }
        // (the columns that the sets become are marked, as they are none of
        // the input)
        let mut below = Vec::new();
        exprs = exprs.iter().map(|e| take_sets(e, &mut below)).collect();
        exprs = exprs.iter().map(|e| pass_leaves(e, &mut below)).collect();
        for e in exprs.iter_mut() {
            *e = e.transform(&mut |x| match x {
                BExpr::OuterColumn { levels_up: 0, index } => Some(BExpr::Column(*index)),
                _ => None,
            });
        }
        input = Plan::Project { input: Box::new(input), exprs: below };
    }
}

fn take_sets(e: &BExpr, sets: &mut Vec<BExpr>) -> BExpr {
    e.transform(&mut |x| {
        if !x.returns_set() || srf_depth(x) != 1 {
            return None;
        }
        let at = sets.iter().position(|s| s == x).unwrap_or_else(|| {
            sets.push(x.clone());
            sets.len() - 1
        });
        Some(BExpr::OuterColumn { levels_up: 0, index: at })
    })
}

fn contains_sublink_expr(e: &BExpr) -> bool {
    let mut found = false;
    e.transform(&mut |x| {
        found |= matches!(x, BExpr::SubLink { .. });
        None
    });
    found
}

/// Is there more to read than the table itself?
pub fn has_children(cat: &Catalog, t: &Table) -> bool {
    t.partitioned() || cat.children.contains_key(&t.oid)
}

/// expand_inherited_rtentry(): a table with those that inherit from it, or
/// its partitions
pub fn expand(cat: &Catalog, info: &SessionInfo, t: &Table, rel: &std::sync::Arc<Rel>, tag: Tag) -> PgResult<Plan> {
    let mut out = Append { parts: vec![], rel: rel.clone(), tag, steps: vec![], removed: 0, joined: None, order: vec![], merge: false, within: false, arms: false, parallel: 0, alone: 0, places: vec![] };
    if t.partitioned() {
        expand_partitions(cat, info, t, t, &mut out)?;
    } else {
        for c in cat.inheritors(t) {
            out.parts.push(append_part(t, c, &rel.alias, tag));
        }
    }
    Ok(Plan::Append(Box::new(out)))
}

/// expand_partitioned_rtentry(). The parts it added
fn expand_partitions(cat: &Catalog, info: &SessionInfo, root: &Table, t: &Table, out: &mut Append) -> PgResult<Vec<u32>> {
    let desc = crate::partition::desc(cat, info, t)?;
    let at = out.steps.len();
    out.steps.push(PruneStep { desc: desc.clone(), quals: vec![], map: root.map_to(t), below: vec![] });
    let mut all = Vec::new();
    for (oid, _) in &desc.parts {
        let mut mine = Vec::new();
        if let Some(c) = cat.table_by_oid(*oid) {
            if c.partitioned() {
                mine = expand_partitions(cat, info, root, c, out)?;
            } else {
                out.parts.push(append_part(root, c, &out.rel.alias.clone(), out.tag));
                mine.push(c.oid);
            }
        }
        all.extend(mine.iter().copied());
        out.steps[at].below.push(mine);
    }
    Ok(all)
}

fn append_part(root: &Table, c: &Table, alias: &str, tag: Tag) -> AppendPart {
    let mut cols: Vec<(String, DataType)> = crate::conflict::columns(c);
    let mut table = c.name.clone();
    let mut key = vec![];
    if tag == Tag::Key {
        key = c.pk_columns().map(<[usize]>::to_vec).unwrap_or_else(|| {
            table.insert(0, crate::catalog::KEYED);
            cols.push(("ctid".into(), DataType::Int8));
            vec![c.columns.len()]
        });
    }
    let rel = std::sync::Arc::new(Rel { alias: alias.to_string(), name: c.name.clone(), system: false, cte: false, cols, barrier: false, pulled: 0, virt: None, keep: None, tlist: None, rule: false, parallel: 0, current: None });
    AppendPart { plan: Plan::SeqScan { table, rel }, oid: c.oid, map: root.map_to(c), key }
}

fn table_entry(t: &Table, alias: Option<&str>, offset: usize) -> RangeEntry {
    RangeEntry {
        alias: alias.unwrap_or(names::bare(&t.name)).to_string(),
        table_oid: Some(t.oid),
        cols: t
            .columns
            .iter()
            .enumerate()
            .map(|(i, c)| ScopeCol { name: c.name.clone(), ty: c.ty.clone(), hidden: false, attnum: Some(i as i16 + 1), collation: crate::collate::State::implicit(c.collation(), None) })
            .collect(),
        offset, scalar: false, nullable: false, marks: vec![], row_type: 0, perm: None, oid_col: None, ctid: None, bad_join: false, back: vec![], traced: None,
    }
}

fn apply_col_aliases(ent: &mut RangeEntry, aliases: &[String]) -> PgResult<()> {
    if aliases.len() > ent.cols.len() {
        return pg_err!(
            code::INVALID_COLUMN_REFERENCE,
            "table \"{}\" has {} columns available but {} columns specified",
            ent.alias,
            ent.cols.len(),
            aliases.len()
        );
    }
    for (c, a) in ent.cols.iter_mut().zip(aliases) {
        c.name = a.clone();
    }
    Ok(())
}

/// Is a condition not true if all these columns are NULL?
/// (find_nonnullable_rels(), for the plain cases)
fn rejects_nulls(e: &BExpr, cols: std::ops::Range<usize>) -> bool {
    fn strict(e: &BExpr, cols: &std::ops::Range<usize>) -> bool {
        match e {
            BExpr::Column(i) => cols.contains(i),
            BExpr::Cast { expr, .. } | BExpr::Neg { expr, .. } => strict(expr, cols),
            BExpr::Arith { left, right, .. } | BExpr::Concat(left, right) => strict(left, cols) || strict(right, cols),
            _ => false,
        }
    }
    match e {
        BExpr::And(a, b) => rejects_nulls(a, cols.clone()) || rejects_nulls(b, cols),
        BExpr::Or(a, b) => rejects_nulls(a, cols.clone()) && rejects_nulls(b, cols),
        BExpr::Cmp { left, right, .. } => strict(left, &cols) || strict(right, &cols),
        BExpr::IsNull { expr, negated: true } | BExpr::InList { expr, .. } | BExpr::Like { expr, .. } | BExpr::ScalarArrayOp { left: expr, all: false, .. } => strict(expr, &cols),
        _ => false,
    }
}

/// Does the query lock rows (at its own level)?
fn locks_rows(p: &Plan) -> bool {
    match p {
        Plan::LockRows { .. } => true,
        Plan::Trim { input, .. } | Plan::Limit { input, .. } => locks_rows(input),
        _ => false,
    }
}

/// The strength of a locking clause in an arm of a set operation
fn arm_locking(s: &SelectStmt) -> Option<LockStrength> {
    let mut arm = Some(s);
    while let Some(a) = arm {
        if let Some(l) = a.locking.first() {
            return Some(l.strength);
        }
        // the parser's wrapper of an arm that has its own ORDER BY or LIMIT
        if let [FromItem::Subquery { query, alias, .. }] = a.from.as_slice()
            && alias == "*SELECT*"
            && let Some(l) = query.locking.first()
        {
            return Some(l.strength);
        }
        arm = a.set_op.as_ref().map(|o| &*o.2);
    }
    None
}

fn shift_entries(mut ents: Vec<RangeEntry>, by: usize) -> Vec<RangeEntry> {
    for e in ents.iter_mut() {
        e.offset += by;
    }
    ents
}

fn check_duplicate_aliases(cat: &Catalog, a: &[RangeEntry], b: &[RangeEntry]) -> PgResult<()> {
    // two tables of one name are fine if neither has an alias
    let own = |e: &RangeEntry| e.table_oid.and_then(|o| relation_of(cat, o)).is_some_and(|k| names::bare(&k) == e.alias);
    for x in a {
        if !x.alias.is_empty() && !x.alias.starts_with('\0') && b.iter().any(|y| y.alias == x.alias && !(x.table_oid != y.table_oid && own(x) && own(y))) {
            return pg_err!("42712", "table name \"{}\" specified more than once", x.alias);
        }
    }
    Ok(())
}

/// The key of a relation; that of a system relation has its schema
fn relation_of(cat: &Catalog, oid: u32) -> Option<String> {
    let tables = cat.tables.values().find(|t| t.oid == oid).map(|t| t.name.clone());
    let views = || cat.views.values().find(|v| v.oid == oid).map(|v| v.name.clone());
    let sequences = || cat.sequence_by_oid(oid).map(|s| s.name.clone());
    tables.or_else(views).or_else(sequences).or_else(|| crate::syscat::all_relations().iter().find(|d| d.oid == oid).map(|d| names::qualified(d.schema, d.name)))
}

/// The edit distance of two names, in characters
pub(crate) fn levenshtein(a: &str, b: &str) -> usize {
    let b: Vec<char> = b.chars().collect();
    let mut row: Vec<usize> = (0..=b.len()).collect();
    for (i, x) in a.chars().enumerate() {
        let mut diagonal = row[0];
        row[0] = i + 1;
        for (j, y) in b.iter().enumerate() {
            let d = (diagonal + (x != *y) as usize).min(row[j] + 1).min(row[j + 1] + 1);
            diagonal = std::mem::replace(&mut row[j + 1], d);
        }
    }
    row[b.len()]
}

/// A name was found: the column at `idx` of the row. `at`: the level, and
/// the number of entries before these
fn note(t: &mut crate::colrefs::Trace, what: crate::colrefs::What, entries: &[RangeEntry], at: (usize, usize), idx: usize, name: &str, parts: Option<&[String]>) {
    let Some((i, e)) = entries.iter().enumerate().find(|(_, e)| idx >= e.offset && idx < e.offset + e.cols.len()) else { return };
    // (what is looked up may not be what is written there)
    let loc = t.at.as_ref().filter(|a| parts.is_some_and(|p| *p == a.1)).and_then(|a| a.0.get());
    t.refs.push(crate::colrefs::Ref { what, at: (at.0, at.1 + i), rel: e.table_oid, column: idx - e.offset, alias: e.alias.clone(), name: name.to_string(), qualified: parts.is_some_and(|p| p.len() > 1), loc, join: e.traced });
}

fn find_in_entries(entries: &[RangeEntry], name: &str) -> PgResult<Option<(usize, DataType, crate::collate::State)>> {
    let mut found: Option<(usize, DataType, crate::collate::State)> = None;
    for e in entries {
        for (i, c) in e.cols.iter().enumerate() {
            if c.name == name && !c.hidden {
                if found.is_some() {
                    return pg_err!(code::AMBIGUOUS_COLUMN, "column reference \"{name}\" is ambiguous");
                }
                found = Some((e.offset + i, c.ty.clone(), crate::collate::State::implicit(c.collation.of(&c.ty), None)));
            }
        }
    }
    Ok(found)
}

/// parser_errposition(): attach a 0-based character location as the
/// error cursor, unless the error already has one
pub fn errpos(mut e: PgError, loc: Option<usize>) -> PgError {
    // enforce_generic_type_consistency() reports no position
    if e.position.is_none() && !e.message.starts_with("could not determine polymorphic type") && !e.message.starts_with("permission denied for function") {
        if let Some(l) = loc {
            e.position = Some(l + 1);
        }
    }
    e
}

/// The location a node's own errors report (the operator of an A_Expr,
/// the name of a FuncCall, the :: of a TypeCast, ...)
/// transformAssignedExpr(): a type mismatch reports at the expression; an
/// unknown literal's input error at the literal; length coercions (applied
/// at execution) report no position.
pub fn assign_errpos(err: PgError, e: &Expr) -> PgError {
    if err.sqlstate == code::DATATYPE_MISMATCH {
        errpos(err, e.location())
    } else if is_input_error(&err) && matches!(e, Expr::Literal(Literal::String(_), _)) {
        errpos(err, e.location())
    } else {
        err
    }
}

/// The i-th target expression of a plain SELECT (None after a `*`).
fn target_expr(s: &SelectStmt, i: usize) -> Option<&Expr> {
    if s.set_op.is_some() { None } else { arm_target_expr(s, i) }
}

/// The same, of the left arm when the SELECT has a set operation
pub(crate) fn arm_target_expr(s: &SelectStmt, i: usize) -> Option<&Expr> {
    if !s.values.is_empty() {
        return None;
    }
    let mut k = 0;
    for t in &s.targets {
        match t {
            SelectItem::Star(..) => return None,
            SelectItem::Expr { expr, .. } => {
                if k == i {
                    return Some(expr);
                }
                k += 1;
            }
        }
    }
    None
}

/// Location of the first aggregate call inside an expression.
pub fn first_agg_location(e: &Expr) -> Option<usize> {
    let mut found = None;
    walk_expr(e, &mut |x| {
        if found.is_none()
            && let Expr::Func { name, within, loc, .. } = x
            && (*within || is_aggregate(name))
        {
            found = loc.get();
        }
    });
    found
}

/// select_common_type() with the error at the conflicting input's
/// exprLocation(), as parser_errposition() does there.
pub fn select_common_type_at(types: &[DataType], context: &str, locs: &[Option<usize>]) -> PgResult<DataType> {
    select_common_type(types, context).map_err(|e| {
        let oids: Vec<u32> = types.iter().map(|t| t.oid()).collect();
        match crate::pgcat::parse_coerce::select_common_type_from_oids(&oids) {
            Err((_, b)) => {
                let i = oids.iter().skip(1).position(|o| *o == b).map(|i| i + 1);
                errpos(e, i.and_then(|i| locs.get(i).copied().flatten()))
            }
            Ok(_) => e,
        }
    })
}

/// The only unknown-literal argument of a node: a coercion of it that
/// fails reports at the literal (coerce_type() on a Const).
pub fn sole_literal_child(e: &Expr) -> Option<usize> {
    let kids: Vec<&Expr> = match e {
        Expr::BinaryOp { left, right, .. } => vec![left, right],
        Expr::UnaryOp { expr, .. } | Expr::Cast { expr, .. } | Expr::IsBool { expr, .. } => vec![expr],
        Expr::Func { args, .. } | Expr::Array(args, _) => args.iter().collect(),
        Expr::InList { expr, list, .. } => std::iter::once(&**expr).chain(list.iter()).collect(),
        Expr::Between { expr, low, high, .. } => vec![expr, low, high],
        Expr::IsDistinctFrom { left, right, .. } => vec![left, right],
        Expr::AnyAll { left, .. } => vec![left],
        _ => vec![],
    };
    let lits: Vec<&Expr> = kids.into_iter().filter(|k| matches!(k, Expr::Literal(Literal::String(_), _))).collect();
    match lits.as_slice() {
        [one] => one.location(),
        _ => None,
    }
}

/// Errors of a datatype's input function (as opposed to a length coercion
/// applied afterwards, which reports no position).
pub fn is_input_error(e: &PgError) -> bool {
    // 42P01: regclassin() of a missing relation
    (matches!(e.sqlstate, "22P02" | "22P05" | "2202E" | "22007" | "22008" | "22003" | "22015" | "22009" | "55P04") && !e.message.starts_with("numeric field overflow"))
        || (e.sqlstate == "42P01" && e.message.starts_with("relation \""))
        // regprocin() and regprocedurein()
        || (e.sqlstate == "42883" && e.message.starts_with("function \""))
        || (e.sqlstate == "42725" && e.message.starts_with("more than one function"))
        // regoperin() and regoperatorin()
        || (e.sqlstate == "42883" && e.message.strip_prefix("operator does not exist: ").is_some_and(|o| o.contains('(') || !o.contains(' ')))
        || (e.sqlstate == "42725" && e.message.starts_with("more than one operator named"))
        || (e.sqlstate == "42P02" && e.message == "missing argument")
        // tsvectorin(), tsqueryin(), regconfigin() and regdictionaryin()
        || (e.sqlstate == "42601" && ["syntax error in ts", "no operand in tsquery", "weight must be", "distance in phrase operator"].iter().any(|m| e.message.starts_with(m)))
        || (e.sqlstate == "54000" && ["word is too long", "operand is too long", "string is too long for ts"].iter().any(|m| e.message.starts_with(m)))
        || (e.sqlstate == "42704" && e.message.starts_with("collation \"") && e.message.ends_with("does not exist"))
        || (e.sqlstate == "42704" && e.message.starts_with("text search ") && e.message.ends_with("does not exist"))
        // array_in()
        || (e.sqlstate == "54000" && (e.message.starts_with("array ") || e.message.starts_with("number of array dimensions")))
        || (e.sqlstate == "54023" && e.message == "too many arguments")
        // the domains of an array, row or range in a literal
        || (matches!(e.sqlstate, "23514" | "23502") && (e.message.starts_with("value for domain ") || e.message.starts_with("domain ")))
        // range_in()
        || (e.sqlstate == "22000" && e.message.starts_with("range lower bound must be"))
        // regrolein(), aclitemin()
        || (e.sqlstate == "42704" && e.message.starts_with("role \""))
        // byteain()'s hex_decode_safe() reports 22023
        || (e.sqlstate == "22023" && e.message.starts_with("invalid hexadecimal"))
        // jsonpath_in()
        || (e.sqlstate == "42601" && (e.message.ends_with("of jsonpath input") || e.message == "invalid input syntax for type jsonpath" || e.message.starts_with("@ is not allowed in root") || e.message.starts_with("LAST is allowed only")))
        || (e.sqlstate == "0A000" && e.message.starts_with("XQuery \"x\" flag"))
        || e.sqlstate == "2201B"
        // DateTimeParseError(DTERR_BAD_TIMEZONE)
        || (e.sqlstate == "22023" && e.message.starts_with("time zone \"") && e.message.ends_with("not recognized"))
}

pub fn own_location(e: &Expr) -> Option<usize> {
    match e {
        Expr::Literal(_, l) | Expr::ColumnRef(_, l) | Expr::Param(_, l) | Expr::Array(_, l) => l.get(),
        Expr::BinaryOp { loc, .. }
        | Expr::UnaryOp { loc, .. }
        | Expr::IsNull { loc, .. }
        | Expr::IsBool { loc, .. }
        | Expr::IsDistinctFrom { loc, .. }
        | Expr::Between { loc, .. }
        | Expr::InList { loc, .. }
        | Expr::InSubquery { loc, .. }
        | Expr::Like { loc, .. }
        | Expr::Cast { loc, .. }
        | Expr::Case { loc, .. }
        | Expr::Func { loc, .. }
        | Expr::AnyAll { loc, .. }
        | Expr::AnyAllSubquery { loc, .. }
        | Expr::Collate { loc, .. } => loc.get(),
        Expr::Over { func, .. } => own_location(func),
        _ => None,
    }
}

/// make_const(): a literal's value and type
pub fn literal_datum(l: &Literal) -> (Datum, DataType) {
    match bind_literal(l) {
        (BExpr::Const(d), t) => (d, t),
        (_, t) => (Datum::Null, t),
    }
}

fn bind_literal(l: &Literal) -> Typed {
    match l {
        Literal::Null => (BExpr::Const(Datum::Null), DataType::Unknown),
        Literal::Bool(b) => (BExpr::Const(Datum::Bool(*b)), DataType::Bool),
        Literal::String(s) => (BExpr::Const(Datum::Text(s.clone())), DataType::Unknown),
        // transformExpr() runs bit_in() on these (with its error); this is
        // only reached for literals already checked
        Literal::BitString(s) => match crate::adt::varbit::bit_in(s, -1) {
            Ok(v) => (BExpr::Const(crate::adt::varbit::datum(v)), DataType::Bit(0)),
            Err(_) => (BExpr::Const(Datum::Null), DataType::Bit(0)),
        },
        Literal::Integer(s) => {
            if let Ok(v) = s.parse::<i32>() {
                (BExpr::Const(Datum::Int4(v)), DataType::Int4)
            } else if let Ok(v) = s.parse::<i64>() {
                (BExpr::Const(Datum::Int8(v)), DataType::Int8)
            } else {
                (BExpr::Const(Datum::Numeric(Numeric::parse(s).unwrap_or_else(|_| Numeric::nan()))), DataType::Numeric(None))
            }
        }
        // make_const() for a T_Float: an oversize integer becomes int8 if it
        // fits, otherwise the literal is numeric
        Literal::Float(s) => {
            if let Ok(v) = crate::adt::numutils::pg_strtoint64(s) {
                // it might actually fit in int32 (-2147483648 does)
                if let Ok(v32) = i32::try_from(v) {
                    return (BExpr::Const(Datum::Int4(v32)), DataType::Int4);
                }
                return (BExpr::Const(Datum::Int8(v)), DataType::Int8);
            }
            (BExpr::Const(Datum::Numeric(numeric_literal(s))), DataType::Numeric(None))
        }
    }
}

/// numeric_in() for a numeric literal: underscores between digits, and
/// (for oversize integers) a 0x / 0o / 0b prefix
fn numeric_literal(s: &str) -> Numeric {
    Numeric::parse(s).unwrap_or_else(|_| Numeric::nan())
}

/// The type without typmods (timestamp(3) -> timestamp).
fn base_type(t: &DataType) -> DataType {
    match t {
        DataType::Varchar(_) => DataType::Varchar(None),
        DataType::Numeric(_) => DataType::Numeric(None),
        DataType::Time(_) => DataType::Time(None),
        DataType::TimeTz(_) => DataType::TimeTz(None),
        DataType::Timestamp(_) => DataType::Timestamp(None),
        DataType::TimestampTz(_) => DataType::TimestampTz(None),
        other => other.clone(),
    }
}

/// select_common_type() from parse_coerce.c, simplified.
/// select_common_type() (ported in pgcat::parse_coerce) plus
/// select_common_typmod(): the typmod survives only when every input with
/// the chosen type has the same one.
pub fn select_common_type(types: &[DataType], context: &str) -> PgResult<DataType> {
    let oids: Vec<u32> = types.iter().map(|t| t.oid()).collect();
    let oid = crate::pgcat::parse_coerce::select_common_type_from_oids(&oids).map_err(|(a, b)| {
        PgError::new(
            code::DATATYPE_MISMATCH,
            format!("{context} types {} and {} cannot be matched", crate::syscat::format_type(a, None), crate::syscat::format_type(b, None)),
        )
    })?;
    let same: Vec<&DataType> = types.iter().filter(|t| t.oid() == oid).collect();
    if let Some(first) = same.first() {
        if same.iter().all(|t| t == first) && types.iter().all(|t| t.oid() == oid || *t == DataType::Unknown) {
            return Ok((*first).clone());
        }
        return Ok(base_type(first));
    }
    crate::syscat::type_by_oid(oid)
        .map(|t| base_type(&t))
        .ok_or_else(|| PgError::new(code::FEATURE_NOT_SUPPORTED, if matches!(oid, pgcat::TRIGGEROID | pgcat::EVENT_TRIGGEROID) { "trigger functions can only be called as triggers".to_string() } else { format!("type {} is not implemented yet", crate::syscat::format_type(oid, None)) }))
}

/// Is the name that of aggregates only (FUNCDETAIL_AGGREGATE)? A call with
/// WITHIN GROUP is one of an aggregate, too
pub fn is_aggregate(name: &str) -> bool {
    // (GROUPING() belongs where aggregates do)
    if name == crate::grouping::GROUPING {
        return true;
    }
    let name = name.strip_prefix("pg_catalog.").unwrap_or(name);
    let procs = pgcat::procs_called(name);
    !procs.is_empty() && procs.iter().all(|p| p.kind == 'a')
}

/// Does the expression contain an aggregate call at this query level?
pub fn contains_agg(e: &Expr) -> bool {
    let mut found = false;
    walk_expr(e, &mut |x| {
        if let Expr::Func { name, within, .. } = x
            && (*within || is_aggregate(name)) {
                found = true;
            }
    });
    found
}

/// What an aggregate is computed from: all but the direct arguments of an
/// ordered-set one
fn aggregated(call: &Expr) -> Vec<&Expr> {
    let Expr::Func { args, order_by, filter, within, .. } = call else { return vec![] };
    let args = if *within { &[][..] } else { args };
    args.iter().chain(order_by.iter().map(|o| &o.expr)).chain(filter.as_deref()).collect()
}

fn is_sublink(x: &Expr) -> bool {
    matches!(x, Expr::Exists { .. } | Expr::ScalarSubquery(..) | Expr::InSubquery { .. } | Expr::ArraySubquery(..) | Expr::AnyAllSubquery { .. })
}

pub fn contains_sublink(e: &Expr) -> bool {
    let mut found = false;
    walk_expr(e, &mut |x| {
        if is_sublink(x) {
            found = true;
        }
    });
    found
}

/// Visit an expression tree, not descending into subqueries.
pub fn walk_expr(e: &Expr, f: &mut dyn FnMut(&Expr)) {
    f(e);
    match e {
        Expr::BinaryOp { left, right, .. } | Expr::IsDistinctFrom { left, right, .. } => {
            walk_expr(left, f);
            walk_expr(right, f);
        }
        Expr::UnaryOp { expr, .. }
        | Expr::IsNull { expr, .. }
        | Expr::IsBool { expr, .. }
        | Expr::Cast { expr, .. }
        | Expr::InSubquery { expr, .. } => walk_expr(expr, f),
        Expr::Between { expr, low, high, .. } => {
            walk_expr(expr, f);
            walk_expr(low, f);
            walk_expr(high, f);
        }
        Expr::InList { expr, list, .. } => {
            walk_expr(expr, f);
            list.iter().for_each(|x| walk_expr(x, f));
        }
        Expr::Like { expr, pattern, .. } => {
            walk_expr(expr, f);
            walk_expr(pattern, f);
        }
        Expr::Case { operand, whens, else_expr, .. } => {
            if let Some(o) = operand {
                walk_expr(o, f);
            }
            for (w, t) in whens {
                walk_expr(w, f);
                walk_expr(t, f);
            }
            if let Some(x) = else_expr {
                walk_expr(x, f);
            }
        }
        Expr::Func { args, .. } | Expr::Array(args, _) => args.iter().for_each(|x| walk_expr(x, f)),
        // (the subquery is not walked)
        Expr::Json(j, _) => j.for_each_child(&mut |x| walk_expr(x, f)),
        Expr::Assembled { parts, .. } => {
            for (p, v) in parts {
                p.iter().for_each(|e| walk_expr(e, f));
                walk_expr(v, f);
            }
        }
        Expr::Field { expr, .. } | Expr::Assigned { expr, .. } => walk_expr(expr, f),
        Expr::Subscript { expr, subs } => {
            walk_expr(expr, f);
            subs.iter().flat_map(|s| s.each()).for_each(|e| walk_expr(e, f));
        }
        Expr::AnyAll { left, right, .. } => {
            walk_expr(left, f);
            walk_expr(right, f);
        }
        Expr::AnyAllSubquery { left, .. } => walk_expr(left, f),
        Expr::Collate { expr, .. } => walk_expr(expr, f),
        // the window function's arguments and window, not the call itself
        // (an aggregate there is a window aggregate)
        Expr::Over { func, window, .. } => {
            if let Expr::Func { args, filter, .. } = &**func {
                args.iter().for_each(|x| walk_expr(x, f));
                if let Some(x) = filter {
                    walk_expr(x, f);
                }
            }
            if let Some(w) = window {
                walk_window(w, f);
            }
        }
        _ => {}
    }
}

fn walk_window(w: &ast::WindowSpec, f: &mut dyn FnMut(&Expr)) {
    w.partition_by.iter().for_each(|x| walk_expr(x, f));
    w.order_by.iter().for_each(|o| walk_expr(&o.expr, f));
    // frame offsets are their own expression kind (window ROWS etc.):
    // aggregates there do not make an aggregated query
}

/// Does the expression contain a window function call at this level?
pub fn contains_window(e: &Expr) -> bool {
    first_window_location(e).is_some() || {
        let mut found = false;
        walk_expr(e, &mut |x| {
            if matches!(x, Expr::Over { window: Some(_), .. }) {
                found = true;
            }
        });
        found
    }
}

/// locate_windowfunc(): the first window function call's location
pub fn first_window_location(e: &Expr) -> Option<usize> {
    let mut found = None;
    walk_expr(e, &mut |x| {
        if found.is_none()
            && let Expr::Over { func, window: Some(_), .. } = x
        {
            found = func.location().or(Some(0));
        }
    });
    found
}

/// select_active_windows(): the windows that have functions, sorted so
/// that windows needing the same sort are adjacent and stronger sorts come
/// first (common_prefix_cmp(), with tleSortGroupRef assigned in the order
/// ORDER BY, GROUP BY, window clauses); each becomes a WindowAgg step
fn window_agg_plan(input: Plan, windows: Vec<WindowClause>, mut funcs: Vec<WinFunc>, mut refs: Vec<BExpr>) -> Plan {
    let mut active: Vec<(usize, Vec<(usize, bool, bool)>)> = Vec::new();
    let ref_of = |e: &BExpr, refs: &mut Vec<BExpr>| match refs.iter().position(|r| r == e) {
        Some(i) => i + 1,
        None => {
            refs.push(e.clone());
            refs.len()
        }
    };
    for (i, w) in windows.iter().enumerate() {
        let mut uo: Vec<(usize, bool, bool)> = Vec::new();
        for p in &w.partition {
            let item = (ref_of(p, &mut refs), false, false);
            if !uo.contains(&item) {
                uo.push(item);
            }
        }
        for k in &w.order {
            let item = (ref_of(&k.expr, &mut refs), k.desc, k.nulls_first);
            if !uo.contains(&item) {
                uo.push(item);
            }
        }
        if funcs.iter().any(|f| f.winref == i) {
            active.push((i, uo));
        }
    }
    active.sort_by(|(_, a), (_, b)| {
        for (x, y) in a.iter().zip(b) {
            let c = y.0.cmp(&x.0).then(y.1.cmp(&x.1)).then(y.2.cmp(&x.2));
            if c != std::cmp::Ordering::Equal {
                return c;
            }
        }
        b.len().cmp(&a.len())
    });
    let order: Vec<usize> = active.iter().map(|(i, _)| *i).collect();
    for f in funcs.iter_mut() {
        f.winref = order.iter().position(|&i| i == f.winref).unwrap();
    }
    let mut ws: Vec<Option<WindowClause>> = windows.into_iter().map(Some).collect();
    let windows = order.iter().map(|&i| ws[i].take().unwrap()).collect();
    Plan::WindowAgg { input: Box::new(input), windows, funcs, sorted: false }
}

/// Does a bound expression reference the current input row?
fn refs_current_row(e: &BExpr) -> bool {
    match e {
        BExpr::Column(_) | BExpr::WindowRef(_) => true,
        BExpr::TableOid | BExpr::Ctid | BExpr::Const(_) | BExpr::Param(_) | BExpr::OuterColumn { .. } | BExpr::SubValue(_) => false,
        // (it stands for the grouping sets of this query level)
        BExpr::Grouping { .. } => true,
        BExpr::Context { expr, .. } | BExpr::Collated { expr, .. } => refs_current_row(expr),
        BExpr::Arith { left, right, .. }
        | BExpr::Cmp { left, right, .. }
        | BExpr::IsDistinct { left, right, .. }
        | BExpr::Concat(left, right)
        | BExpr::And(left, right)
        | BExpr::Or(left, right)
        | BExpr::Like { expr: left, pattern: right, .. } => refs_current_row(left) || refs_current_row(right),
        BExpr::Neg { expr, .. } | BExpr::Not(expr) | BExpr::IsNull { expr, .. } | BExpr::IsBool { expr, .. } | BExpr::Secure { expr, .. } | BExpr::Domain { expr, .. } | BExpr::Field { expr, .. } | BExpr::RowIsNull { expr, .. } | BExpr::Cast { expr, .. } => {
            refs_current_row(expr)
        }
        BExpr::InList { expr, list, .. } => refs_current_row(expr) || list.iter().any(refs_current_row),
        BExpr::Case { whens, else_expr } => {
            whens.iter().any(|(a, b)| refs_current_row(a) || refs_current_row(b)) || else_expr.as_ref().is_some_and(|x| refs_current_row(x))
        }
        BExpr::Func { args, .. } | BExpr::UserFn { args, .. } | BExpr::Cat { args, .. } | BExpr::ArrayCons { items: args, .. } | BExpr::SrfCall { args, .. } | BExpr::JsonConv { args, .. } | BExpr::SqlJson { args, .. } | BExpr::Row(args, _) => args.iter().any(refs_current_row),
        BExpr::RowCompare { eqs, ops, .. } => eqs.iter().chain(ops).any(refs_current_row),
        BExpr::ElementStore { expr, index, value, .. } => refs_current_row(expr) || refs_current_row(index) || refs_current_row(value),
        BExpr::Subscript { expr: left, index: right }
        | BExpr::FieldStore { expr: left, value: right, .. }
        | BExpr::ScalarArrayOp { left, right, .. }
        | BExpr::ArrayTest { left, right, .. }
        | BExpr::Regex { expr: left, pattern: right, .. } => refs_current_row(left) || refs_current_row(right),
        BExpr::SubLink { .. } => true,
    }
}

/// FigureColname(): the output column name for an unnamed target.
pub(crate) fn figure_colname(e: &Expr) -> String {
    let (name, _) = figure_colname_internal(e);
    name.unwrap_or_else(|| "?column?".into())
}

/// Returns (name, strength): 2 = from a column/function name, 1 = from a
/// type or keyword, 0 = nothing useful (FigureColnameInternal()).
fn figure_colname_internal(e: &Expr) -> (Option<String>, u8) {
    match e {
        Expr::ColumnRef(parts, _) => (parts.iter().rfind(|p| *p != "*").cloned(), 2),
        Expr::Row { .. } => (Some("row".into()), 2),
        Expr::Func { name, .. } => (Some(names::of_call(name).1.trim_start_matches('\0').to_string()), 2),
        Expr::Over { func, .. } => figure_colname_internal(func),
        Expr::Json(j, _) => j.colname().map_or((None, 0), |n| (Some(n.into()), 2)),
        Expr::Cast { expr, type_name, .. } => {
            let (n, strength) = figure_colname_internal(expr);
            if strength <= 1
                && let Ok(t) = type_name.resolve() {
                    // the last name of the type as written: int[] labels "int4"
                    let t = match t {
                        DataType::Array(e) => *e,
                        other => other,
                    };
                    return (Some(t.typname().to_string()), 1);
                }
            (n, strength)
        }
        Expr::Case { else_expr, .. } => {
            // the name of the ELSE result if it has a strong one, else "case"
            if let Some(el) = else_expr {
                let (n, s) = figure_colname_internal(el);
                if s == 2 {
                    return (n, 2);
                }
            }
            (Some("case".into()), 1)
        }
        Expr::Exists { negated: true, .. } => (None, 0),
        Expr::Exists { .. } => (Some("exists".into()), 2),
        Expr::ScalarSubquery(q, _) => match q.targets.first() {
            Some(SelectItem::Expr { alias: Some(a), .. }) => (Some(a.clone()), 2),
            Some(SelectItem::Expr { expr, .. }) => {
                let (n, s) = figure_colname_internal(expr);
                (n, s.max(if s > 0 { 2 } else { 0 }))
            }
            _ => (None, 0),
        },
        Expr::Array(_, _) | Expr::ArraySubquery(..) => (Some("array".into()), 2),
        // the field selection's name is the last one
        Expr::Field { name, .. } if name != "*" => (Some(name.clone()), 2),
        Expr::Subscript { expr, .. } | Expr::Collate { expr, .. } => figure_colname_internal(expr),
        _ => (None, 0),
    }
}

/// The subscripts as the arguments of a function: the lower bounds that are
/// given, and the upper ones
fn shape_of(subs: Vec<crate::ast::Sub<BExpr>>) -> (crate::adt::arrays::Shape, Vec<BExpr>) {
    let mut s = crate::adt::arrays::Shape { n: subs.len() as u8, slice: subs.iter().any(|s| s.slice), lower: 0, upper: 0 };
    let (mut lower, mut upper) = (vec![], vec![]);
    for (i, x) in subs.into_iter().enumerate() {
        s.lower |= (x.lower.is_some() as u8) << i;
        s.upper |= (x.upper.is_some() as u8) << i;
        lower.extend(x.lower);
        upper.extend(x.upper);
    }
    lower.extend(upper);
    (s, lower)
}

/// Has the type an operator class for btree? json, jsonpath and the geometric
/// types have none, nor have arrays of them
pub(crate) fn has_order(ty: &DataType) -> bool {
    match crate::pgtype::base_type(ty) {
        DataType::Json | DataType::Geo(_) => false,
        DataType::Basic(b) => b.has_order(),
        DataType::Array(e) => has_order(&e),
        t @ DataType::Base(_) => matches!(crate::opclasscmds::default_class(crate::opclasscmds::BTREE, t.oid()), Ok(Some(_))),
        _ => true,
    }
}

/// get_sort_group_operators(): json has no equality or ordering operator
/// The place of a primary key that is one integer
fn int_key(t: &Table) -> Option<usize> {
    match t.pk_columns() {
        Some([c]) if t.columns[*c].ty.is_integer() => Some(*c),
        _ => None,
    }
}

/// ctid, from the key of a row
pub(crate) fn tid_of(key: BExpr) -> BExpr {
    BExpr::Cat { func: crate::syscat::CatFunc::RowTid, args: vec![key], ty: DataType::Basic(crate::adt::basic::BasicType::Tid) }
}

/// addTargetToSortList(): does it sort downwards? The operator of USING must
/// be the "<" or ">" of a btree operator family for the sort type
pub(crate) fn sort_desc(o: &ast::OrderItem, ty: &DataType) -> PgResult<bool> {
    let Some((op, loc)) = &o.using else { return Ok(o.desc) };
    let at = |e: PgError| errpos(e, loc.get());
    match crate::opclasscmds::ordering(pgcat::parse_oper::oper(op, ty.oid(), ty.oid()).map_err(at)?.oid) {
        Some((desc, true)) => Ok(desc),
        Some(_) => Err(at(PgError::new(code::FEATURE_NOT_SUPPORTED, "sorting by the comparison function of another operator class is not implemented yet"))),
        None => Err(at(PgError::new(code::WRONG_OBJECT_TYPE, format!("operator {} is not a valid ordering operator", names::bare(op)))
            .with_hint("Ordering operators must be \"<\" or \">\" members of btree operator families."))),
    }
}

pub(crate) fn check_sortable(ty: &DataType, ordering: bool, loc: Option<usize>) -> PgResult<()> {
    if has_order(ty) || !ordering && matches!(crate::pgtype::base_type(ty), t @ DataType::Basic(_) if type_is_hashable(&t)) {
        return Ok(());
    }
    let what = if ordering { "ordering" } else { "equality" };
    let e = PgError::new(code::UNDEFINED_FUNCTION, format!("could not identify an {what} operator for type {}", ty.name()));
    Err(errpos(if ordering { e.with_hint("Use an explicit ordering operator or modify the query.") } else { e }, loc))
}

/// A set-returning function call
/// A function of FROM
struct InFrom {
    func: crate::syscat::Srf,
    args: Vec<BExpr>,
    ty: DataType,
    /// None: it returns values
    cols: Option<Vec<(String, DataType)>>,
    value_name: Option<String>,
    /// the composite type of its rows
    row_type: u32,
}

struct BoundSrf {
    func: crate::syscat::Srf,
    args: Vec<BExpr>,
    ty: DataType,
    /// the columns of a function returning records
    cols: Option<Vec<(String, DataType)>>,
    /// the name of a single OUT parameter
    value_name: Option<String>,
}

/// An operator chosen by oper()/left_oper(), with its argument and
/// result types resolved by enforce_generic_type_consistency().
struct ResolvedOp {
    op: &'static pgcat::PgOperator,
    declared: Vec<u32>,
    result: u32,
    /// prosrc of the operator's implementation function
    src: &'static str,
    /// its name (SQL-language functions have SQL text as prosrc)
    proname: &'static str,
}

/// The executor node families, chosen by the implementation function.
#[derive(Debug, Clone, Copy)]
enum OpImpl {
    Cmp(CmpOp),
    Arith(ArithOp),
    Datetime,
    TextCat,
    Array(crate::syscat::CatFunc),
    Regex { ci: bool, negated: bool },
    Like { ci: bool, negated: bool },
    Neg,
    Plus,
    /// an operator whose implementation function is in the built-in table
    Builtin(ScalarFunc),
}

fn op_impl(r: &ResolvedOp) -> Option<OpImpl> {
    if let Some(crate::fmgr::Builtin { func: crate::fmgr::Impl::Scalar(f @ (ScalarFunc::Int(_) | ScalarFunc::Text(_) | ScalarFunc::Regexp(_) | ScalarFunc::Bit(_) | ScalarFunc::Bytea(_) | ScalarFunc::Json(_) | ScalarFunc::JsonPath(_) | ScalarFunc::Range(_) | ScalarFunc::Geo(_) | ScalarFunc::Array(_) | ScalarFunc::TsVector(_) | ScalarFunc::TsQuery(_))), .. }) =
        // (path @> point is a function in SQL)
        crate::fmgr::lookup(if r.src.starts_with("see ") { r.proname } else { r.src })
    {
        return Some(OpImpl::Builtin(f));
    }
    // the comparisons of the small types are those of their order
    if let Some(op) = crate::adt::basic::find(if r.src.starts_with("see ") { r.proname } else { r.src }) {
        if CmpOp::from_sql(r.op.name).is_none() || r.declared.len() != 2 || r.declared[0] != r.declared[1] {
            return Some(OpImpl::Builtin(ScalarFunc::Basic(op)));
        }
    }
    use pgcat::parse_coerce::type_category as cat;
    let src = r.src;
    // regular expression and LIKE operators: {text,name,bpchar}[ic]regex{eq,ne},
    // {text,name,bpchar}[ic][n]like
    for base in ["text", "name", "bpchar"] {
        if let Some(rest) = src.strip_prefix(base) {
            let (ci, rest) = match rest.strip_prefix("ic") {
                Some(x) => (true, x),
                None => (false, rest),
            };
            match rest {
                "regexeq" => return Some(OpImpl::Regex { ci, negated: false }),
                "regexne" => return Some(OpImpl::Regex { ci, negated: true }),
                "like" => return Some(OpImpl::Like { ci, negated: false }),
                "nlike" => return Some(OpImpl::Like { ci, negated: true }),
                _ => {}
            }
        }
    }
    match r.proname {
        "textcat" | "anytextcat" | "textanycat" => return Some(OpImpl::TextCat),
        "aclcontains" => return Some(OpImpl::Array(crate::syscat::CatFunc::AclContains)),
        "array_cat" => return Some(OpImpl::Array(crate::syscat::CatFunc::ArrayCat)),
        "array_append" => return Some(OpImpl::Array(crate::syscat::CatFunc::ArrayAppend)),
        "ts_match_tq" => return Some(OpImpl::Array(crate::syscat::CatFunc::TextSearch(crate::tsearch::Func::Match { words: false }))),
        "ts_match_tt" => return Some(OpImpl::Array(crate::syscat::CatFunc::TextSearch(crate::tsearch::Func::Match { words: true }))),
        "array_prepend" => return Some(OpImpl::Array(crate::syscat::CatFunc::ArrayPrepend)),
        "record_image_eq" => return Some(OpImpl::Array(crate::syscat::CatFunc::RecordImage('='))),
        "record_image_ne" => return Some(OpImpl::Array(crate::syscat::CatFunc::RecordImage('n'))),
        "record_image_lt" => return Some(OpImpl::Array(crate::syscat::CatFunc::RecordImage('<'))),
        "record_image_gt" => return Some(OpImpl::Array(crate::syscat::CatFunc::RecordImage('>'))),
        "record_image_le" => return Some(OpImpl::Array(crate::syscat::CatFunc::RecordImage('l'))),
        "record_image_ge" => return Some(OpImpl::Array(crate::syscat::CatFunc::RecordImage('g'))),
        _ => {}
    }
    let name = r.op.name;
    if r.declared.len() == 1 {
        return match name {
            "-" if src.ends_with("um") || src == "numeric_uminus" => Some(OpImpl::Neg),
            "+" if src.ends_with("up") || src == "numeric_uplus" => Some(OpImpl::Plus),
            _ => None,
        };
    }
    if r.result == pgcat::BOOLOID {
        if let Some(c) = CmpOp::from_sql(name) {
            return Some(OpImpl::Cmp(c));
        }
    }
    let cats = [cat(r.declared[0]), cat(r.declared[1]), cat(r.result)];
    if cats.iter().any(|c| *c == 'D' || *c == 'T') {
        return matches!(name, "+" | "-" | "*" | "/").then_some(OpImpl::Datetime);
    }
    if cats.iter().all(|c| *c == 'N') {
        return Some(OpImpl::Arith(match name {
            "+" => ArithOp::Add,
            "-" => ArithOp::Sub,
            "*" => ArithOp::Mul,
            "/" => ArithOp::Div,
            "%" => ArithOp::Mod,
            "^" => ArithOp::Pow,
            _ => return None,
        }));
    }
    None
}

/// The executor compares two values of one type: after coercion to the
/// operator's declared types, cross-type comparisons (int48eq,
/// date_lt_timestamp, texteqname, ...) compare in the common type, which
/// is exact for every such operator rustyelephant can hold values of.
fn cmp_operand_type(tl: &DataType, tr: &DataType) -> PgResult<DataType> {
    if tl == tr {
        return Ok(tl.clone());
    }
    match (tl, tr) {
        // record_eq() and the others take any rows
        (DataType::Composite(_) | DataType::Record, DataType::Composite(_) | DataType::Record) => Ok(DataType::Record),
        // char(n) with char(m): compare as text without trailing blanks
        (DataType::Char(_), DataType::Char(_)) => Ok(DataType::Text),
        (DataType::Array(a), DataType::Array(b)) if a.oid() == b.oid() => Ok(base_type(tl)),
        _ if tl.oid() == tr.oid() => Ok(base_type(tl)),
        _ => select_common_type(&[tl.clone(), tr.clone()], "operator"),
    }
}

fn op_not_exist(sig: &str) -> PgError {
    // a prefix operator signature has one argument ("- text")
    let unary = sig.split(' ').count() == 2;
    let e = PgError::new(code::UNDEFINED_FUNCTION, format!("operator does not exist: {sig}"));
    if unary {
        e.with_detail("No operator of that name accepts the given argument type.").with_hint("You might need to add an explicit type cast.")
    } else {
        e.with_detail("No operator of that name accepts the given argument types.").with_hint("You might need to add explicit type casts.")
    }
}

/// Built-in scalar functions and the argument counts they accept (an empty
/// list: any number), for PostgreSQL's "function does not exist" details.

/// ParseFuncOrColumn's error: the DETAIL says whether the name, the number
/// of arguments or their types failed to match.
/// The error for a call the binder cannot build: PostgreSQL's own "does
/// not exist" / "is not unique" report when func_get_detail() fails, else
/// a "not implemented yet" naming the function PostgreSQL would call.
fn func_not_exist(name: &str, types: &[DataType]) -> PgError {
    use pgcat::parse_func::{FuncDetail, func_get_detail, func_lookup_error, func_signature_string};
    let oids: Vec<u32> = types.iter().map(|t| t.oid()).collect();
    match func_get_detail(name, &oids, false, true, true) {
        Err(e) => e,
        Ok(d @ (FuncDetail::NotFound { .. } | FuncDetail::Multiple)) => func_lookup_error(name, &oids, &d),
        Ok(FuncDetail::Found(m)) => func_not_implemented(name, &oids, &m),
        Ok(FuncDetail::Coercion { target }) => PgError::new(
            code::FEATURE_NOT_SUPPORTED,
            format!("{} as a cast to {} is not implemented yet", func_signature_string(name, &oids), pgcat::format_type_be(target)),
        ),
    }
}

fn func_not_implemented(name: &str, oids: &[u32], m: &pgcat::parse_func::FuncMatch) -> PgError {
    use pgcat::parse_func::func_signature_string;
    let decl: Vec<u32> = m.true_typeids.clone();
    PgError::new(code::FEATURE_NOT_SUPPORTED, format!("function {} is not implemented yet", func_signature_string(name, oids)))
        .with_detail(format!(
            "PostgreSQL resolves the call to {}, implemented by {}, which has not been ported.",
            func_signature_string(m.proc.name, &decl[..m.proc.args.len().min(decl.len())]),
            m.proc.src
        ))
}

/// Is a query correlated, i.e. does it reference rows of queries outside it?
pub fn is_correlated(q: &Query) -> bool {
    plan_refs_outer(&q.plan, 0)
}

pub fn plan_refs_outer(p: &Plan, depth: usize) -> bool {
    plan_refs(p, depth, &|up, depth| up > depth)
}

pub fn expr_refs_outer(e: &BExpr, depth: usize) -> bool {
    expr_refs(e, depth, &|up, depth| up > depth)
}

/// Does the expression read the row it is evaluated on, itself or from a
/// subquery inside it?
pub fn reads_row(e: &BExpr) -> bool {
    e.columns_used().is_none_or(|c| !c.is_empty()) && {
        let mut found = false;
        e.transform(&mut |x| {
            found |= match x {
                BExpr::Column(_) | BExpr::WindowRef(_) => true,
                BExpr::SubLink { plan, .. } => plan_refs(&plan.plan, 1, &|up, depth| up == depth),
                _ => false,
            };
            None
        });
        found
    }
}

/// Does a plan have an outer reference that `hit` accepts, given its
/// levels up and the depth of the query it is in?
fn plan_refs(p: &Plan, depth: usize, hit: &dyn Fn(usize, usize) -> bool) -> bool {
    let e = |x: &BExpr| expr_refs(x, depth, hit);
    match p {
        Plan::Result | Plan::SeqScan { .. } | Plan::Values { .. } => false,
        Plan::Append(a) => a.parts.iter().any(|p| plan_refs(&p.plan, depth, hit)) || a.steps.iter().flat_map(|s| &s.quals).any(e),
        Plan::ValuesScan { rows } => rows.iter().flatten().any(e),
        // a work table changes every round: never an InitPlan
        Plan::WorkTableScan { .. } => true,
        Plan::CteScan { correlated, .. } => *correlated,
        Plan::With { ctes, input } => ctes.iter().any(|c| plan_refs(&c.query.plan, depth + 1, hit)) || plan_refs(input, depth, hit),
        // (but its own is a part of it)
        Plan::RecursiveUnion { id, nonrec, rec, .. } => {
            plan_refs(nonrec, depth, hit) || {
                let rec = crate::rewrite::rewrite_plans(rec, depth, &|_, _| None, &|p, _| matches!(p, Plan::WorkTableScan { id: i, .. } if i == id).then_some(Plan::Result));
                plan_refs(&rec, depth, hit)
            }
        }
        Plan::FunctionScan { args, .. } => args.iter().any(e),
        Plan::LateralFunction { left, args, qual, .. } => plan_refs(left, depth, hit) || args.iter().chain(qual).any(e),
        Plan::SubqueryScan { query, .. } => plan_refs(&query.plan, depth + 1, hit),
        Plan::NestLoop { left, right, qual, .. } | Plan::Lateral { left, right, qual, .. } => {
            plan_refs(left, depth, hit) || plan_refs(right, depth, hit) || qual.as_ref().is_some_and(e)
        }
        Plan::Filter { input, qual } | Plan::OneTimeFilter { input, qual } => plan_refs(input, depth, hit) || e(qual),
        Plan::Agg { input, group_keys, aggs, .. } => {
            plan_refs(input, depth, hit)
                || group_keys.iter().any(e)
                || aggs.iter().any(|a| a.direct.iter().chain(&a.args).any(e) || a.filter.as_ref().is_some_and(e) || a.order.iter().any(|k| e(&k.expr)))
        }
        Plan::Project { input, exprs } => plan_refs(input, depth, hit) || exprs.iter().any(e),
        Plan::WindowAgg { input, windows, funcs, .. } => {
            plan_refs(input, depth, hit)
                || windows.iter().any(|w| {
                    w.partition.iter().any(e)
                        || w.order.iter().any(|k| e(&k.expr))
                        || [&w.frame.start, &w.frame.end].iter().any(|b| matches!(b, FrameBoundSpec::Preceding(x) | FrameBoundSpec::Following(x) if e(x)))
                })
                || funcs.iter().any(|f| f.args.iter().any(e) || f.filter.as_ref().is_some_and(e))
        }
        Plan::Unique { input, .. } | Plan::Trim { input, .. } | Plan::DistinctOn { input, .. } | Plan::LockRows { input, .. } => plan_refs(input, depth, hit),
        Plan::Sort { input, keys, .. } => plan_refs(input, depth, hit) || keys.iter().any(|k| e(&k.expr)),
        Plan::Limit { input, limit, offset } => {
            plan_refs(input, depth, hit) || limit.as_ref().is_some_and(e) || offset.as_ref().is_some_and(e)
        }
        Plan::SetOp { left, right, .. } => plan_refs(left, depth, hit) || plan_refs(right, depth, hit),
        Plan::IndexScan { ranges, tree, .. } => ranges.iter().any(|r| r.exprs().any(e)) || tree.as_ref().is_some_and(|t| t.exprs().into_iter().any(e)),
        Plan::Gather(g) => plan_refs(&g.input, depth, hit),
        Plan::PartNestLoop(j) => plan_refs(&j.left, depth, hit) || plan_refs(&j.right.plan, depth + 1, hit) || j.given.iter().chain(&j.qual).chain(j.memo.iter().flat_map(|m| &m.keys)).any(e),
        Plan::IndexNestLoop { left, keys, lower, upper, search, own, memo, qual, .. } => {
            plan_refs(left, depth, hit)
                || keys.iter().flatten().any(e)
                || lower.iter().chain(upper).any(|(x, _)| e(x))
                || search.iter().any(|s| e(&s.value))
                || own.iter().chain(qual).any(e)
                || memo.iter().flat_map(|m| &m.keys).any(e)
        }
    }
}

fn expr_refs(e: &BExpr, depth: usize, hit: &dyn Fn(usize, usize) -> bool) -> bool {
    let r = |x: &BExpr| expr_refs(x, depth, hit);
    match e {
        BExpr::OuterColumn { levels_up, .. } => hit(*levels_up, depth),
        BExpr::TableOid | BExpr::Ctid | BExpr::Const(_) | BExpr::Param(_) | BExpr::Column(_) | BExpr::WindowRef(_) | BExpr::SubValue(_) => false,
        BExpr::Grouping { set, args, .. } => r(set) || args.iter().any(r),
        BExpr::Context { expr, .. } | BExpr::Collated { expr, .. } => r(expr),
        BExpr::Arith { left, right, .. }
        | BExpr::Cmp { left, right, .. }
        | BExpr::IsDistinct { left, right, .. }
        | BExpr::Concat(left, right)
        | BExpr::And(left, right)
        | BExpr::Or(left, right)
        | BExpr::Like { expr: left, pattern: right, .. } => r(left) || r(right),
        BExpr::Neg { expr, .. } | BExpr::Not(expr) | BExpr::IsNull { expr, .. } | BExpr::IsBool { expr, .. } | BExpr::Secure { expr, .. } | BExpr::Domain { expr, .. } | BExpr::Field { expr, .. } | BExpr::RowIsNull { expr, .. } | BExpr::Cast { expr, .. } => r(expr),
        BExpr::InList { expr, list, .. } => r(expr) || list.iter().any(r),
        BExpr::Case { whens, else_expr } => whens.iter().any(|(a, b)| r(a) || r(b)) || else_expr.as_ref().is_some_and(|x| r(x)),
        BExpr::Func { args, .. } | BExpr::UserFn { args, .. } | BExpr::Cat { args, .. } | BExpr::ArrayCons { items: args, .. } | BExpr::SrfCall { args, .. } | BExpr::JsonConv { args, .. } | BExpr::SqlJson { args, .. } | BExpr::Row(args, _) => args.iter().any(r),
        BExpr::RowCompare { eqs, ops, .. } => eqs.iter().chain(ops).any(r),
        BExpr::ElementStore { expr, index, value, .. } => r(expr) || r(index) || r(value),
        BExpr::Subscript { expr: left, index: right }
        | BExpr::FieldStore { expr: left, value: right, .. }
        | BExpr::ScalarArrayOp { left, right, .. }
        | BExpr::ArrayTest { left, right, .. }
        | BExpr::Regex { expr: left, pattern: right, .. } => r(left) || r(right),
        BExpr::SubLink { plan, test, .. } => test.as_ref().is_some_and(|t| r(t)) || plan_refs(&plan.plan, depth + 1, hit),
    }
}

/// May the node be evaluated in advance (its function, operator or cast
/// is immutable)? The operands are looked at when they are known
/// name.* or (row).*
pub fn is_star(e: &Expr) -> bool {
    match e {
        Expr::ColumnRef(p, _) => p.len() > 1 && p.last().is_some_and(|l| l == "*"),
        Expr::Field { name, .. } => name == "*",
        _ => false,
    }
}

/// contain_mutable_functions()
pub fn contains_mutable(n: &Node) -> bool {
    let mut found = false;
    n.clone().map(&mut |x| {
        found |= matches!(x, Node::FuncExpr { .. } | Node::OpExpr { .. } | Node::DistinctExpr { .. } | Node::CoerceViaIO { .. }) && !is_immutable(x);
        found |= matches!(x, Node::SqlValueFunction { .. });
        found |= matches!(x, Node::Json(j) if j.is_mutable());
        None
    });
    found
}

fn is_immutable(n: &Node) -> bool {
    let proc = |oid: u32| pgcat::proc_row(oid).is_some_and(|p| p.volatile == 'i' && !p.retset && p.kind == 'f');
    // the I/O functions of the other types depend on settings
    let plain = |t: u32| matches!(t, 16 | 18 | 19 | 20 | 21 | 23 | 25 | 114 | 700 | 701 | 1042 | 1043 | 1700 | 3802 | 4072);
    match n {
        // textanycat() and anytextcat(), whose bodies cast the other side
        Node::OpExpr { opno, args, .. } if oper_row(*opno).is_some_and(|o| matches!(o.code, 2003 | 2004)) => args.iter().all(|a| matches!(a, Node::Const { .. }) || plain(crate::nodes::expr_type(a))),
        Node::FuncExpr { funcid, .. } => proc(*funcid),
        Node::OpExpr { opno, .. } | Node::DistinctExpr { opno, .. } => oper_row(*opno).is_some_and(|o| proc(o.code)),
        Node::RelabelType { .. } => true,
        Node::Collated { arg, .. } => is_immutable(arg),
        Node::Json(j) => matches!(&**j, crate::sqljson::JsonNode::Value { formatted, .. } if matches!(formatted, Node::Const { .. }) || is_immutable(formatted)),
        Node::RowExpr { ty, .. } => *ty != pgcat::RECORDOID,
        Node::CoerceViaIO { arg, ty, .. } => plain(*ty) && plain(crate::nodes::expr_type(arg)),
        _ => false,
    }
}

// ----------------------------------------------------------------------
// The binder as parse_expr.rs's ParseState, and ExecInitExpr(): the
// executor's expressions built from the parse-analysis nodes
// ----------------------------------------------------------------------

use crate::nodes::{BoolOp, BoolTestType, CoercionForm, MinMaxOp, Node, SvfOp, expr_type, expr_typmod};

impl crate::parse_expr::ParseState for Binder<'_> {
    fn star(&mut self, parts: &[String]) -> PgResult<Option<Vec<Node>>> {
        let name = &parts[..parts.len() - 1];
        if self.scopes.iter().any(|s| s.entries.iter().any(|e| Some(&e.alias) == name.last())) {
            return Ok(None);
        }
        let Some(vars) = self.variables() else { return Ok(None) };
        let fields = vars.fields(name)?;
        Ok(fields.map(|f| f.into_iter().map(|(_, i, ty)| self.variable_node(i, ty)).collect()))
    }

    fn place_srf(&mut self, e: &Expr, loc: Option<usize>) -> PgResult<()> {
        if self.set_at == Some(e as *const Expr as usize) {
            return Ok(());
        }
        let s = self.scope();
        let what = match (s.win_forbid, s.mode) {
            (Some(what), _) => what,
            (None, Mode::Plain | Mode::PostAgg | Mode::NoAgg("GROUP BY" | "aggregate function calls")) => {
                self.srfs.0 += 1;
                self.srfs.1 = loc;
                return Ok(());
            }
            (None, Mode::NoAgg("functions in FROM")) => return pg_err!(code::FEATURE_NOT_SUPPORTED, "set-returning functions must appear at top level of FROM"),
            (None, Mode::NoAgg(what)) => match what {
                w if w.starts_with("window ") => "window definitions",
                "partition bound expressions" => "partition bound",
                w => w,
            },
        };
        pg_err!(code::FEATURE_NOT_SUPPORTED, "set-returning functions are not allowed in {what}")
    }
    fn last_srf(&self) -> (usize, Option<usize>) {
        self.srfs
    }
    fn begin_filter(&mut self) {
        let was = self.scope().win_forbid.replace("FILTER");
        self.filters.push(was);
    }
    fn end_filter(&mut self) {
        self.scope().win_forbid = self.filters.pop().flatten();
    }
    fn deparsing(&self) -> bool {
        false
    }
    fn is_call(&self, e: &Expr) -> bool {
        self.call_at == Some(e as *const Expr as usize)
    }
    fn at(&mut self, loc: Loc, parts: &[String]) {
        if let Some(t) = &mut self.trace {
            t.at = Some((loc, parts.to_vec()));
        }
        if let Some(l) = &self.levels {
            l.borrow_mut().at = loc.get();
        }
    }

    fn field_found(&mut self, row: &Node, field: usize, name: &str, loc: Loc) {
        if let Some(t) = &mut self.trace {
            let rel = crate::pgtype::relation_of(crate::pgtype::base_oid(expr_type(row)));
            t.refs.push(crate::colrefs::Ref { what: crate::colrefs::What::Field, at: (0, 0), rel, column: field, alias: String::new(), name: name.to_string(), qualified: true, loc: loc.get(), join: None });
        }
    }

    fn column_ref(&mut self, parts: &[String]) -> PgResult<Node> {
        match self.variables() {
            Some(v) => self.variable_ref(&*v, parts),
            None => self.table_ref(parts),
        }
    }

    fn param_ref(&mut self, n: usize) -> PgResult<Node> {
        // plpgsql_param_ref()
        if let Some(v) = self.variables() {
            return match v.resolve(&[format!("${n}")])? {
                Some(a) => Ok(self.variable_node(a.index, a.ty)),
                None => pg_err!(code::UNDEFINED_PARAMETER, "there is no parameter ${n}"),
            };
        }
        self.argument_ref(n)
    }

    fn coerce_param(&mut self, index: usize, target: &DataType) -> PgResult<Node> {
        if let DataType::Reg(_) = target {
            // $1::regclass: the parameter arrives as a name, resolved at run time
            self.params[index] = Some(DataType::Text);
            let expr = BExpr::Cast { expr: Box::new(BExpr::Param(index)), from: DataType::Text, to: target.clone(), explicit: false };
            return Ok(Node::Bound { expr, ty: target.clone() });
        }
        let target = if let DataType::Char(_) = target { DataType::Char(0) } else { target.clone() };
        self.params[index] = Some(target.clone());
        Ok(Node::Param { index, ty: target })
    }

    fn input_literal(&mut self, s: &str, ty: &DataType) -> PgResult<Datum> {
        // (CoerceToDomain checks a domain itself; its input function the
        // domains of an array or row)
        if matches!(ty, DataType::Domain(_)) { crate::syscat::datum_in(self.catalog, self.session, s, ty) } else { crate::typecmds::input(self.catalog, self.session, s, ty) }
    }

    fn record_fields(&self, n: &Node) -> Option<Vec<(String, DataType)>> {
        match n {
            Node::FuncExpr { funcid, .. } if *funcid < pgcat::FIRST_NORMAL_OID => match srf_of(pgcat::proc_row(*funcid)?.src)? {
                crate::syscat::Srf::Json(crate::adt::json::JsonSrf::Each { jsonb, text }) => Some(crate::adt::json::JsonSrf::each_desc(jsonb, text)),
                f => Some(crate::syscat::srf_columns(f)?.into_iter().map(|(n, t)| (n.to_string(), t)).collect()),
            },
            Node::FuncExpr { funcid, args, .. } => {
                let f = self.catalog.functions.get(funcid)?;
                let types = args.iter().map(|a| DataType::from_oid(expr_type(a)).unwrap_or(DataType::Unknown)).collect();
                crate::functions::Call::new(self.catalog, f.clone(), types).ok()?.columns
            }
            Node::Bound { expr: BExpr::Row(_, info), .. } => Some(info.desc.to_vec()),
            _ => None,
        }
    }

    fn fallback(&mut self, e: &Expr) -> PgResult<Node> {
        let (expr, ty) = self.bind_expr_node(e)?;
        Ok(Node::Bound { expr, ty })
    }

    fn subquery(&mut self, s: &SelectStmt) -> PgResult<Query> {
        let srfs = self.srfs;
        let r = self.bind_select(s);
        self.srfs = srfs;
        r
    }

    fn begin_aggregate(&mut self) -> PgResult<()> {
        match self.scope().mode {
            Mode::NoAgg(what) => return pg_err!(code::GROUPING_ERROR, "aggregate functions are not allowed in {what}"),
            Mode::Plain => return pg_err!(code::GROUPING_ERROR, "aggregate functions are not allowed in this context"),
            Mode::PostAgg => {}
        }
        // the arguments are evaluated below the Agg node
        let mode = std::mem::replace(&mut self.scope().mode, Mode::NoAgg("aggregate function calls"));
        let saved = self.scope().agg.take();
        self.agg_saved.push((mode, saved));
        Ok(())
    }

    fn begin_window(&mut self) -> PgResult<()> {
        if let Some(what) = self.scope().win_forbid {
            return pg_err!("42P20", "window functions are not allowed in {what}");
        }
        match self.scope().mode {
            Mode::NoAgg("aggregate function calls") => return pg_err!(code::GROUPING_ERROR, "aggregate function calls cannot contain window function calls"),
            Mode::NoAgg(what) => return pg_err!("42P20", "window functions are not allowed in {what}"),
            _ => {}
        }
        if let Some(what) = self.scope().win_forbid {
            return pg_err!("42P20", "window functions are not allowed in {what}");
        }
        Ok(())
    }

    fn window_ref(&mut self, w: &ast::WindowSpec) -> PgResult<usize> {
        let defs = &mut self.scope().windows;
        let plain_name = w.refname.is_none() && w.partition_by.is_empty() && w.order_by.is_empty() && w.frame.is_none();
        if let Some(name) = &w.name
            && plain_name {
                // OVER name: the WINDOW clause entry
                return match defs.iter().position(|d| d.name.as_ref() == Some(name)) {
                    Some(i) => Ok(i),
                    None => Err(errpos(PgError::new(code::UNDEFINED_OBJECT, format!("window \"{name}\" does not exist")), w.loc.get())),
                };
            }
        // a duplicate specification shares its window
        if let Some(i) = defs.iter().position(|d| d.refname == w.refname && d.partition_by == w.partition_by && d.order_by == w.order_by && d.frame == w.frame) {
            return Ok(i);
        }
        let mut d = w.clone();
        d.name = None;
        defs.push(d);
        Ok(defs.len() - 1)
    }

    fn grouping(&mut self, args: &[Expr], loc: Option<usize>) -> PgResult<Node> {
        if let Mode::NoAgg(what) = self.scope().mode {
            return Err(errpos(PgError::new(code::GROUPING_ERROR, format!("grouping operations are not allowed in {what}")), loc));
        }
        let mode = std::mem::replace(&mut self.scope().mode, Mode::NoAgg("GROUP BY"));
        let bound: PgResult<Vec<Typed>> = args.iter().map(|e| self.bind_expr(e)).collect();
        self.scope().mode = mode;
        let mut keys = Vec::new();
        let mut nodes = Vec::new();
        let agg = self.scope().agg.clone();
        for ((b, ty), e) in bound?.into_iter().zip(args) {
            let Some(i) = agg.as_ref().and_then(|a| a.group_exprs.iter().position(|k| *k == b)) else {
                return Err(errpos(PgError::new(code::GROUPING_ERROR, "arguments to GROUPING must be grouping expressions of the associated query level"), e.location()));
            };
            keys.push(i);
            nodes.push(Node::Bound { expr: BExpr::Column(i), ty });
        }
        let sets = agg.map(|a| a.sets).unwrap_or_default();
        // a bit for each argument, the last one's the lowest: is the column
        // left out of the grouping set?
        let mask = |s: &Vec<usize>| keys.iter().fold(0, |m, k| m << 1 | !s.contains(k) as i32);
        let set = (!sets.is_empty()).then(|| self.scope().agg.as_ref().expect("grouping sets").group_exprs.len() - 1);
        Ok(Node::GroupingFunc { args: nodes, set, masks: if sets.is_empty() { vec![0] } else { sets.iter().map(mask).collect() } })
    }

    fn end_aggregate(&mut self) {
        let (mode, saved) = self.agg_saved.pop().expect("begin_aggregate");
        self.scope().agg = saved;
        self.scope().mode = mode;
    }

    /// check_agg_arguments(): the query level the aggregate belongs to
    fn aggregate_level(&mut self, call: &Expr) -> PgResult<usize> {
        let l = self.argument_levels(&aggregated(call));
        let level = l.level();
        // (at this level, the analysis of the arguments finds it)
        if level > 0 && l.agg == Some(level) {
            return Err(errpos(PgError::new(code::GROUPING_ERROR, "aggregate function calls cannot be nested"), l.agg_at));
        }
        let nested = |l: &Levels| match &l.cte {
            Some((c, name)) if *c < level => {
                let e = PgError::new(code::FEATURE_NOT_SUPPORTED, "outer-level aggregate cannot use a nested CTE").with_detail(format!("CTE \"{name}\" is below the aggregate's semantic level."));
                Err(errpos(e, own_location(call)))
            }
            _ => Ok(()),
        };
        nested(&l)?;
        if level > 0
            && let Expr::Func { args, within: true, .. } = call
        {
            for a in args {
                let l = self.argument_levels(&[a]);
                if l.var.is_some_and(|v| v < level) {
                    let m = "outer-level aggregate cannot contain a lower-level variable in its direct arguments";
                    return Err(errpos(PgError::new(code::GROUPING_ERROR, m), l.var_at));
                }
                if l.agg.is_some_and(|v| v <= level) {
                    return Err(errpos(PgError::new(code::GROUPING_ERROR, "aggregate function calls cannot be nested"), l.agg_at));
                }
                nested(&l)?;
            }
        }
        Ok(level)
    }

    fn own_aggregate(&mut self, e: &Expr) -> bool {
        self.has_own_agg(e)
    }

    /// An aggregate of an outer query level: it is analyzed in that query
    /// (as an Aggref there) and referenced from here as an outer column
    fn outer_aggregate(&mut self, levels_up: usize, e: &Expr) -> PgResult<Node> {
        let ti = self.scopes.len() - 1 - levels_up;
        if let Some(l) = self.levels.as_ref().filter(|l| ti <= l.borrow().base) {
            // only its level matters, and that of its columns
            l.borrow_mut().agg(ti, own_location(e));
            let s = &mut self.scopes[ti];
            let saved = (std::mem::replace(&mut s.mode, Mode::PostAgg), s.agg.replace(AggCtx { group_exprs: vec![], sets: vec![], aggs: vec![] }));
            let r = self.aggregate_in(ti, e);
            (self.scopes[ti].mode, self.scopes[ti].agg) = saved;
            return r;
        }
        match self.scopes[ti].mode {
            // (with FILTER in it, the ParseExprKind of that query level)
            Mode::NoAgg(_) if self.scopes[ti].win_forbid == Some("FILTER") => return Err(errpos(PgError::new(code::GROUPING_ERROR, "aggregate functions are not allowed in FILTER"), own_location(e))),
            Mode::NoAgg("aggregate function calls") => return Err(errpos(PgError::new(code::GROUPING_ERROR, "aggregate function calls cannot be nested"), own_location(e))),
            Mode::NoAgg(what) => return pg_err!(code::GROUPING_ERROR, "aggregate functions are not allowed in {what}"),
            Mode::Plain => {
                self.force_agg = Some(ti);
                return pg_err!(FORCE_AGG, "aggregate of an outer query level");
            }
            Mode::PostAgg => {}
        }
        self.aggregate_in(ti, e)
    }

    /// In an aggregated query, a sub-expression that matches a GROUP BY
    /// key (or contains no column references at all) is computed below
    /// the Agg node and referenced by position.
    fn var_collation(&self, n: &Node) -> Option<u32> {
        let Node::Var { index, levels_up, ty } = n else { return None };
        let scope = self.scopes.iter().rev().nth(*levels_up)?;
        let of = |e: &&RangeEntry| (e.offset..e.offset + e.cols.len()).contains(index);
        let c = scope.entries.iter().find(of)?.cols.get(index - scope.entries.iter().find(of)?.offset)?;
        Some(c.collation.of(ty))
    }

    fn before_transform(&mut self, e: &Expr) -> Option<PgResult<Node>> {
        if self.scope().mode != Mode::PostAgg || contains_agg(e) || contains_window(e) || (contains_sublink(e) && !self.scope().agg.as_ref().is_some_and(|a| a.group_exprs.iter().any(contains_sublink_expr))) || (matches!(e, Expr::Literal(_, _)) && self.scope().agg.as_ref().is_none_or(|a| a.sets.is_empty())) {
            return None;
        }
        self.scope().mode = Mode::NoAgg("GROUP BY");
        let pre = self.bind_expr(e);
        self.scope().mode = Mode::PostAgg;
        if let Ok((b, ty)) = pre {
            let keys = &self.scopes.last().unwrap().agg.as_ref().unwrap().group_exprs;
            if let Some(i) = keys.iter().position(|k| k == &b) {
                return Some(Ok(Node::Bound { expr: BExpr::Column(i), ty }));
            }
            if !refs_current_row(&b) && !matches!(e, Expr::Literal(_, _)) && !contains_sublink(e) {
                return Some(Ok(Node::Bound { expr: b, ty }));
            }
        }
        None
    }
}

use pgcat::oper_row;

impl Binder<'_> {
    /// The binder's type for a node's type and typmod
    fn node_type(n: &Node) -> PgResult<DataType> {
        if let Node::Var { ty, .. } | Node::Param { ty, .. } | Node::Bound { ty, .. } = n {
            return Ok(ty.clone());
        }
        let oid = expr_type(n);
        match DataType::from_oid(oid) {
            Some(t) => Ok(crate::syscat::apply_typmod(t, expr_typmod(n))),
            // (the call says that they are not to be called)
            None if matches!(oid, pgcat::TRIGGEROID | pgcat::EVENT_TRIGGEROID) => Ok(DataType::Void),
            None => pg_err!(code::FEATURE_NOT_SUPPORTED, "type {} is not implemented yet", pgcat::format_type_be(oid)),
        }
    }

    /// ExecInitExpr(): the executor expression for a parse-analysis node
    fn exec_node(&mut self, n: Node) -> PgResult<Typed> {
        if let Some(new) = self.within_range(&n)? {
            let r = self.exec_node(new.clone())?;
            if self.explain.is_some() {
                self.became.push((n, new));
            }
            return Ok(r);
        }
        let fold = is_immutable(&n);
        // for EXPLAIN: what the expression came from
        let kept = if self.explain.is_some() { Some((n.clone(), self.became.len())) } else { None };
        if kept.is_some() {
            // each level keeps a copy of what is below it
            self.explain_depth += 1;
            if self.explain_depth > 1000 {
                return pg_err!("54001", "expression is nested too deeply for EXPLAIN");
            }
        }
        let r = self.exec_node_guts(n);
        self.explain_depth = self.explain_depth.saturating_sub(kept.is_some() as usize);
        let (mut e, ty) = r?;
        let mut folded = false;
        // (a constant for SQL/JSON, by its own node)
        folded |= fold && matches!((&e, &kept), (BExpr::Const(_), Some((Node::Json(_), _))));
        if fold && let Some(d) = self.fold(&e) {
            e = BExpr::Const(d);
            folded = true;
        }
        if let (Some((n, base)), Some(reg)) = (kept, self.explain.as_mut()) {
            if e.returns_set() {
                reg.record(&e, n.clone(), &self.became[base..]);
                self.became.push((n, Node::Bound { expr: e.clone(), ty: ty.clone() }));
            } else if matches!(n, Node::Aggref { .. } | Node::WindowFunc { .. }) {
                self.became.push((n, Node::Bound { expr: e.clone(), ty: ty.clone() }));
            } else if let (BExpr::Const(d), true) = (&e, folded) {
                let c = Node::Const { ty: crate::nodes::expr_type(&n), typmod: crate::nodes::expr_typmod(&n), value: d.clone() };
                reg.record(&e, c.clone(), &[]);
                self.became.push((n, c));
            } else if let Some(body) = self.inlined.take() {
                let body = match &e {
                    BExpr::Const(d) => Node::Const { ty: crate::nodes::expr_type(&n), typmod: -1, value: d.clone() },
                    _ => body,
                };
                reg.record(&e, body.clone(), &self.became[base..]);
                self.became.push((n, body));
            } else {
                reg.record(&e, n, &self.became[base..]);
            }
        }
        Ok((e, ty))
    }

    /// find_simplified_clause(), of range_contains_elem_support() and
    /// elem_contained_by_range_support(): being in a constant range, as
    /// comparisons with its bounds
    fn within_range(&mut self, n: &Node) -> PgResult<Option<Node>> {
        let Node::OpExpr { opno, args, .. } = n else { return Ok(None) };
        let (range, elem) = match (opno, args.as_slice()) {
            // @> and <@
            (3889, [r, e]) | (3891, [e, r]) => (r, e),
            _ => return Ok(None),
        };
        if !is_immutable(range) && !matches!(range, Node::Const { .. }) {
            return Ok(None);
        }
        // (its name, as EXPLAIN has it, is not needed)
        let (explain, became) = (self.explain.take(), self.became.len());
        let r = self.exec_node(range.clone());
        self.explain = explain;
        self.became.truncate(became);
        let Ok((BExpr::Const(Datum::Range(r)), _)) = r else { return Ok(None) };
        let constant = |b: bool| Node::Const { ty: pgcat::BOOLOID, typmod: -1, value: Datum::Bool(b) };
        let Some((lower, upper)) = &r.span else { return Ok(Some(constant(false))) };
        if lower.val.is_some() && upper.val.is_some() {
            // it would be evaluated twice
            let mut cost = 0;
            let mut twice = true;
            let _ = elem.clone().map(&mut |x| {
                match x {
                    Node::FuncExpr { funcid, .. } => {
                        cost += 1;
                        twice &= pgcat::proc_row(*funcid).is_some_and(|p| p.volatile != 'v' && p.lang == 'i');
                    }
                    Node::OpExpr { .. } | Node::CoerceViaIO { .. } => cost += 1,
                    Node::SubLink { .. } | Node::SubValue { .. } => twice = false,
                    _ => {}
                }
                None
            });
            if !twice || cost > 10 {
                return Ok(None);
            }
        }
        let sub = pgcat::get_range_subtype(r.oid);
        // (the operators of the pattern classes have names of their own)
        let pattern = crate::pgtype::get(r.oid).is_some_and(|t| t.range().is_some_and(|r| matches!(r.opclass, 4217..=4219)));
        let mut tests = Vec::new();
        for (b, ops) in [(lower, [">", ">="]), (upper, ["<", "<="])] {
            let Some(v) = &b.val else { continue };
            let name = ops[b.inc as usize];
            let name = if pattern { format!("~{name}~") } else { name.to_string() };
            let Ok(op) = pgcat::parse_oper::oper(&name, sub, sub) else { return Ok(None) };
            tests.push(Node::OpExpr { opno: op.oid, ret: pgcat::BOOLOID, args: vec![elem.clone(), Node::Const { ty: sub, typmod: -1, value: v.clone() }] });
        }
        Ok(Some(match tests.len() {
            0 => constant(true),
            1 => tests.remove(0),
            _ => Node::BoolExpr { op: BoolOp::And, args: tests },
        }))
    }

    /// evaluate_expr(): the value of an expression of constants. One that
    /// fails is left to fail when (and if) it runs
    fn fold(&mut self, e: &BExpr) -> Option<Datum> {
        let mut constant = !matches!(e, BExpr::Const(_));
        let mut top = true;
        e.transform(&mut |x| {
            constant &= std::mem::take(&mut top) || matches!(x, BExpr::Const(_) | BExpr::Cast { .. });
            // (it may raise notices)
            constant &= !matches!(x, BExpr::UserFn { call, .. } if call.func.lang != crate::functions::Lang::Sql);
            None
        });
        if !constant || matches!(e, BExpr::Column(_) | BExpr::OuterColumn { .. } | BExpr::Param(_) | BExpr::WindowRef(_) | BExpr::SubValue(_) | BExpr::SubLink { .. } | BExpr::SrfCall { .. }) {
            return None;
        }
        let ctx = crate::exec::ExecCtx::new(self.catalog, &crate::exec::NoRows, &[], self.session);
        crate::exec::eval(e, &vec![], &ctx, None).ok()
    }

    fn exec_node_guts(&mut self, n: Node) -> PgResult<Typed> {
        crate::stack::check_stack_depth()?;
        let ty = Self::node_type(&n)?;
        match n {
            Node::Const { value, .. } => Ok((BExpr::Const(value), ty)),
            Node::Var { index, levels_up: 0, .. } => Ok((BExpr::Column(index), ty)),
            Node::Var { index, levels_up, .. } => Ok((BExpr::OuterColumn { levels_up, index }, ty)),
            Node::Param { index, .. } => Ok((BExpr::Param(index), ty)),
            Node::Bound { expr, .. } => Ok((expr, ty)),
            Node::Raw(..) | Node::Below(_) | Node::Any(..) | Node::Call { .. } | Node::Over { .. } => pg_err!(code::INTERNAL_ERROR, "an EXPLAIN node in a query"),
            Node::Partial(x, _) => self.exec_node(*x),
            Node::Aggref { aggfnoid, name, direct, args, order, distinct, filter, declared, ret } => {
                let kept = self.explain.is_some().then(|| Node::Aggref {
                    aggfnoid,
                    name: name.clone(),
                    direct: direct.clone(),
                    args: args.clone(),
                    order: order.clone(),
                    distinct,
                    filter: filter.clone(),
                    declared: declared.clone(),
                    ret,
                });
                let r = self.exec_aggref(aggfnoid, &name, direct, args, order, distinct, filter, &declared, ret)?;
                if let (Some(n), BExpr::Column(i)) = (kept, &r.0) {
                    let spec = self.scope().agg.as_ref().and_then(|a| a.aggs.get(i - a.group_exprs.len()).cloned());
                    if let (Some(reg), Some(spec)) = (self.explain.as_mut(), spec) {
                        reg.record_agg(&spec, n);
                    }
                }
                Ok(r)
            }
            Node::WindowFunc { winfnoid, name, args, filter, winref, winagg, ignore_nulls, declared, ret } => {
                let kept = self.explain.is_some().then(|| Node::WindowFunc {
                    winfnoid,
                    name: name.clone(),
                    args: args.clone(),
                    filter: filter.clone(),
                    winref,
                    winagg,
                    ignore_nulls,
                    declared: declared.clone(),
                    ret,
                });
                let r = self.exec_window_func(winfnoid, &name, args, filter, winref, winagg, ignore_nulls, &declared, ret)?;
                if let (Some(n), BExpr::WindowRef(k)) = (kept, &r.0) {
                    let f = self.scope().win_funcs.get(*k).cloned();
                    if let (Some(reg), Some(f)) = (self.explain.as_mut(), f) {
                        reg.record_window(&f, n);
                    }
                }
                Ok(r)
            }
            Node::DomainValue(ty) => Ok((BExpr::Column(0), ty)),
            Node::Json(j) => self.exec_json(*j, ty),
            Node::FieldSelect { arg, field, ty, .. } => {
                let (e, _) = self.exec_node(*arg)?;
                Ok((
                    match e {
                        BExpr::Row(mut items, info) if !info.nullable && field < items.len() => items.swap_remove(field),
                        e => BExpr::Field { expr: Box::new(e), index: field },
                    },
                    ty,
                ))
            }
            Node::RowExpr { args, names, nullable, ty: row_ty, .. } => {
                let mut items = Vec::new();
                let mut desc = Vec::new();
                for (a, n) in args.into_iter().zip(names) {
                    let (b, t) = self.exec_node(a)?;
                    // an unknown literal field is text
                    let unknown = t == DataType::Unknown;
                    items.push(if unknown { self.coerce(b, &t, &DataType::Text, false)? } else { b });
                    desc.push((n, t));
                }
                let typ = if row_ty == pgcat::RECORDOID { 0 } else { row_ty };
                Ok((BExpr::Row(items, crate::plan::RowInfo { desc: std::sync::Arc::new(desc), nullable, typ }), if typ == 0 { DataType::Record } else { DataType::Composite(typ) }))
            }
            Node::RowCompare { op, eqs, ops } => {
                let mut e = Vec::new();
                for x in eqs {
                    e.push(self.exec_node(x)?.0);
                }
                let mut o = Vec::new();
                for x in ops {
                    o.push(self.exec_node(x)?.0);
                }
                Ok((BExpr::RowCompare { eqs: e, ops: o, or_equal: op == "<=" || op == ">=" }, DataType::Bool))
            }
            Node::SubscriptingRef { container, subs, .. } => {
                let (mut c, ct) = self.exec_node(*container)?;
                if ct == DataType::Jsonb {
                    for e in subs.into_iter().filter_map(|s| s.upper) {
                        let (i, it) = self.exec_node(e)?;
                        let i = self.coerce(i, &it, &DataType::Text, true)?;
                        c = BExpr::Func { func: ScalarFunc::Json(crate::adt::json::JsonOp::Subscript), args: vec![c, i], ty: ty.clone() };
                    }
                    return Ok((c, ty));
                }
                if let [crate::ast::Sub { slice: false, upper: Some(_), .. }] = &subs[..] {
                    let e = subs.into_iter().next().and_then(|s| s.upper).expect("matched above");
                    let (i, it) = self.exec_node(e)?;
                    let i = self.coerce(i, &it, &DataType::Int8, false)?;
                    return Ok((BExpr::Subscript { expr: Box::new(c), index: Box::new(i) }, ty));
                }
                let mut bound = vec![];
                for s in subs {
                    let mut one = |e: Option<Node>| e.map(|e| Ok::<_, PgError>(self.exec_node(e)?.0)).transpose();
                    bound.push(crate::ast::Sub { slice: s.slice, lower: one(s.lower)?, upper: one(s.upper)? });
                }
                let (shape, subs) = shape_of(bound);
                Ok((BExpr::Func { func: ScalarFunc::Array(crate::adt::arrays::ArrayOp::Fetch(shape)), args: std::iter::once(c).chain(subs).collect(), ty: ty.clone() }, ty))
            }
            Node::SubValue { index, .. } => Ok((BExpr::SubValue(index), ty)),
            Node::GroupingFunc { args, set, masks } => {
                let args = args.into_iter().map(|a| Ok(self.exec_node(a)?.0)).collect::<PgResult<Vec<_>>>()?;
                let set = Box::new(set.map_or(BExpr::Const(Datum::Int4(0)), BExpr::Column));
                Ok((BExpr::Grouping { set, masks: std::sync::Arc::new(masks), args }, DataType::Int4))
            }
            Node::SubLink { kind, test, query, .. } => {
                let test = match test {
                    Some(t) => Some(Box::new(self.exec_node(*t)?.0)),
                    None => None,
                };
                Ok((BExpr::SubLink { kind, plan: std::sync::Arc::new(*query), test, negated: false }, ty))
            }
            Node::BoolExpr { op, args } => {
                let mut args = args.into_iter().map(|a| Ok(self.exec_node(a)?.0)).collect::<PgResult<Vec<BExpr>>>()?;
                if op == BoolOp::Not {
                    return Ok((BExpr::Not(Box::new(args.pop().expect("NOT has an argument"))), DataType::Bool));
                }
                // ROW() IS [NOT] NULL has nothing to test
                if args.is_empty() {
                    return Ok((BExpr::Const(Datum::Bool(op == BoolOp::And)), DataType::Bool));
                }
                // pair neighbours until one is left: the operands keep their
                // order, and a long list makes a shallow tree
                while args.len() > 1 {
                    let mut next = Vec::with_capacity(args.len().div_ceil(2));
                    let mut it = args.into_iter();
                    while let Some(a) = it.next() {
                        next.push(match it.next() {
                            Some(b) if op == BoolOp::And => BExpr::And(Box::new(a), Box::new(b)),
                            Some(b) => BExpr::Or(Box::new(a), Box::new(b)),
                            None => a,
                        });
                    }
                    args = next;
                }
                Ok((args.pop().unwrap(), DataType::Bool))
            }
            // a row IS NULL when every field is; IS NOT NULL when none is
            Node::NullTest { arg, is_null, flat: false } if matches!(&*arg, Node::RowExpr { whole: None, .. }) => {
                let Node::RowExpr { args, .. } = *arg else { unreachable!() };
                // (a field that is a row itself is tested as one value)
                let mut tests: Vec<Node> = args.into_iter().map(|a| Node::NullTest { arg: Box::new(a), is_null, flat: true }).collect();
                // ROW() IS NULL and ROW() IS NOT NULL are both true
                if tests.is_empty() {
                    return Ok((BExpr::Const(Datum::Bool(true)), DataType::Bool));
                }
                let n = if tests.len() == 1 { tests.pop().unwrap() } else { Node::BoolExpr { op: BoolOp::And, args: tests } };
                self.exec_node(n)
            }
            Node::NullTest { arg, is_null, flat } => {
                let (b, t) = self.exec_node(*arg)?;
                if !flat && matches!(crate::pgtype::base_type(&t), DataType::Record | DataType::Composite(_)) {
                    return Ok((BExpr::RowIsNull { expr: Box::new(b), not: !is_null }, DataType::Bool));
                }
                Ok((BExpr::IsNull { expr: Box::new(b), negated: !is_null }, DataType::Bool))
            }
            Node::BooleanTest { arg, kind } => {
                let (b, _) = self.exec_node(*arg)?;
                let (value, negated) = match kind {
                    BoolTestType::IsTrue => (Some(true), false),
                    BoolTestType::IsNotTrue => (Some(true), true),
                    BoolTestType::IsFalse => (Some(false), false),
                    BoolTestType::IsNotFalse => (Some(false), true),
                    BoolTestType::IsUnknown => (None, false),
                    BoolTestType::IsNotUnknown => (None, true),
                };
                Ok((BExpr::IsBool { expr: Box::new(b), value, negated }, DataType::Bool))
            }
            Node::OpExpr { opno, ret, args } => self.exec_op(opno, ret, args),
            Node::DistinctExpr { opno, args } => {
                Ok((
                    match self.exec_equal(opno, args)? {
                        BExpr::Cmp { left, right, .. } => BExpr::IsDistinct { left, right, negated: false },
                        // ExecEvalDistinct(): not distinct if both are NULL,
                        // distinct if one is, else as the operator says
                        BExpr::Func { func, args, ty } => {
                            let null = |i: usize| Box::new(BExpr::IsNull { expr: Box::new(args[i].clone()), negated: false });
                            let whens = vec![(BExpr::And(null(0), null(1)), BExpr::Const(Datum::Bool(false))), (BExpr::Or(null(0), null(1)), BExpr::Const(Datum::Bool(true)))];
                            let equal = BExpr::Func { func, args: args.clone(), ty };
                            BExpr::Case { whens, else_expr: Some(Box::new(BExpr::Not(Box::new(equal)))) }
                        }
                        _ => unreachable!("exec_equal() gives one of them"),
                    },
                    DataType::Bool,
                ))
            }
            Node::NullIfExpr { opno, args, .. } => {
                // NULLIF(a, b): CASE WHEN a = b THEN NULL ELSE a END, with the
                // result in a's own type
                let first = self.exec_node(args[0].clone())?.0;
                let cond = match self.exec_equal(opno, args)? {
                    BExpr::Cmp { left, right, .. } => BExpr::Cmp { op: CmpOp::Eq, left, right },
                    c => c,
                };
                Ok((BExpr::Case { whens: vec![(cond, BExpr::Const(Datum::Null))], else_expr: Some(Box::new(first)) }, ty))
            }
            Node::ScalarArrayOpExpr { opno, use_or, args } => self.exec_saop(opno, use_or, args),
            Node::CaseExpr { arg, whens, defresult, .. } => {
                let test = match arg {
                    Some(a) => Some(self.exec_node(*a)?.0),
                    None => None,
                };
                self.case_test.push(test);
                let r = (|| {
                    let mut out = Vec::new();
                    for (c, v) in whens {
                        out.push((self.exec_node(c)?.0, self.exec_node(v)?.0));
                    }
                    let d = self.exec_node(*defresult)?.0;
                    Ok::<_, PgError>((out, d))
                })();
                self.case_test.pop();
                let (whens, d) = r?;
                let else_expr = if d == BExpr::Const(Datum::Null) { None } else { Some(Box::new(d)) };
                Ok((BExpr::Case { whens, else_expr }, ty))
            }
            Node::CaseTestExpr { .. } => match self.case_test.last() {
                Some(Some(b)) => Ok((b.clone(), ty)),
                _ => pg_err!(code::INTERNAL_ERROR, "CaseTestExpr outside a CASE"),
            },
            Node::CoerceViaIO { arg, format, .. } | Node::ArrayCoerceExpr { arg, format, .. } => {
                let (b, from) = self.exec_node(*arg)?;
                self.exec_cast(b, from, ty, format == CoercionForm::ExplicitCast)
            }
            Node::CoerceToDomain { arg, ty: to, .. } => {
                let (e, from) = self.exec_node(*arg)?;
                let to = DataType::Domain(to);
                let checks = crate::domains::Checks::new(self.catalog, self.session, &to)?;
                let e = if crate::pgtype::base_type(&from) == crate::pgtype::base_type(&to) { e } else { self.coerce_plain(e, &from, &crate::pgtype::base_type(&to), false)? };
                Ok((if let Some(checks) = checks { BExpr::Domain { expr: Box::new(e), checks } } else { e }, to))
            }
            Node::RelabelType { arg, format, .. } => {
                let (b, from) = self.exec_node(*arg)?;
                if from == ty || (from.oid() == ty.oid() && !matches!(ty, DataType::Varchar(Some(_)) | DataType::Char(_) | DataType::Numeric(Some(_)))) {
                    return Ok((b, ty));
                }
                self.exec_cast(b, from, ty, format == CoercionForm::ExplicitCast)
            }
            // (what is not folded: the node itself, whose collation it is)
            Node::Collated { what: "pg_collation_for", collation, .. } => Ok((BExpr::Const(if collation == 0 { Datum::Null } else { Datum::Text(crate::collate::shown(collation)) }), DataType::Text)),
            Node::Collated { arg, ctype, what, .. } => {
                let (b, t) = self.exec_node_guts(*arg)?;
                Ok((BExpr::Collated { expr: Box::new(b), ctype, what }, t))
            }
            Node::CollateExpr { arg, .. } => {
                // texts have one order: COLLATE alone changes nothing
                let (b, t) = self.exec_node(*arg)?;
                if t == DataType::Unknown {
                    return Ok((self.coerce(b, &t, &DataType::Text, false)?, DataType::Text));
                }
                Ok((b, t))
            }
            Node::ArrayExpr { elem_ty, elements, multidims, .. } => {
                let elem = match DataType::from_oid(elem_ty) {
                    Some(DataType::Unknown) | None if elem_ty == pgcat::UNKNOWNOID => DataType::Text,
                    Some(t) => t,
                    None => return pg_err!(code::FEATURE_NOT_SUPPORTED, "type {} is not implemented yet", pgcat::format_type_be(elem_ty)),
                };
                let mut items = Vec::new();
                for e in elements {
                    items.push(self.exec_node(e)?.0);
                }
                // (check_valid_oidvector() says so when it is printed)
                if items.is_empty() && matches!(ty, DataType::Int2Vector | DataType::OidVector) {
                    return pg_err!(code::DATATYPE_MISMATCH, "array is not a valid {}", ty.name());
                }
                let ty = DataType::Array(Box::new(elem.clone()));
                if multidims {
                    let func = ScalarFunc::Array(crate::adt::arrays::ArrayOp::OfArrays);
                    return Ok((BExpr::Func { func, args: items, ty: ty.clone() }, ty));
                }
                if items.iter().all(|x| matches!(x, BExpr::Const(_))) {
                    let vals = items.into_iter().map(|x| if let BExpr::Const(d) = x { d } else { unreachable!() }).collect();
                    return Ok((BExpr::Const(crate::types::ArrayVal::new(vals, &elem)), ty));
                }
                Ok((BExpr::ArrayCons { items, elem }, ty))
            }
            Node::CoalesceExpr { args, .. } | Node::MinMaxExpr { args, .. } if false => unreachable!("{args:?}"),
            Node::CoalesceExpr { args, .. } => self.exec_func_args(ScalarFunc::Coalesce, args, ty),
            Node::MinMaxExpr { op, args, .. } => {
                let f = if op == MinMaxOp::Greatest { ScalarFunc::Greatest } else { ScalarFunc::Least };
                self.exec_func_args(f, args, ty)
            }
            Node::SqlValueFunction { op, typmod, .. } => {
                use DataType as T;
                let (f, ty) = match op {
                    SvfOp::CurrentTimestamp => (ScalarFunc::Dt(DtOp::Now), T::TimestampTz(None)),
                    SvfOp::CurrentDate => (ScalarFunc::Dt(DtOp::CurrentDate), T::Date),
                    SvfOp::CurrentTime => (ScalarFunc::Dt(DtOp::CurrentTime), T::TimeTz(None)),
                    SvfOp::Localtime => (ScalarFunc::Dt(DtOp::LocalTime), T::Time(None)),
                    SvfOp::Localtimestamp => (ScalarFunc::Dt(DtOp::LocalTimestamp), T::Timestamp(None)),
                    SvfOp::CurrentRole | SvfOp::CurrentUser | SvfOp::User => (ScalarFunc::CurrentUser, T::Name),
                    SvfOp::SessionUser => (ScalarFunc::SessionUser, T::Name),
                    SvfOp::CurrentCatalog => (ScalarFunc::CurrentDatabase, T::Name),
                    SvfOp::CurrentSchema => (ScalarFunc::CurrentSchema, T::Name),
                };
                let e = BExpr::Func { func: f, args: vec![], ty: ty.clone() };
                let prec = u32::try_from(typmod).ok();
                let to = match ty {
                    T::Time(_) if prec.is_some() => T::Time(prec.map(|p| p as _)),
                    T::TimeTz(_) if prec.is_some() => T::TimeTz(prec.map(|p| p as _)),
                    T::Timestamp(_) if prec.is_some() => T::Timestamp(prec.map(|p| p as _)),
                    T::TimestampTz(_) if prec.is_some() => T::TimestampTz(prec.map(|p| p as _)),
                    _ => return Ok((e, ty)),
                };
                Ok((BExpr::Cast { expr: Box::new(e), from: ty, to: to.clone(), explicit: false }, to))
            }
            Node::FuncExpr { funcid, ret, variadic, args, format } => self.exec_func(funcid, ret, variadic, format, args, ty),
        }
    }

    /// An Aggref: the aggregate's transition input types decide the
    /// argument coercions; nodeAgg.c's definition (agg_def) runs it. The
    /// aggregate becomes a column of the Agg node's output
    #[allow(clippy::too_many_arguments)]
    fn exec_aggref(
        &mut self,
        aggfnoid: u32,
        name: &str,
        direct: Option<Vec<Node>>,
        args: Vec<Node>,
        order: Vec<(Node, bool, bool)>,
        distinct: bool,
        filter: Option<Box<Node>>,
        declared: &[u32],
        ret: u32,
    ) -> PgResult<Typed> {
        // (the direct arguments of an ordered-set aggregate are over the
        // grouped rows)
        let within = direct.is_some();
        let ndirect = direct.as_ref().map_or(0, Vec::len);
        let mut bound = Vec::new();
        for a in direct.into_iter().flatten().chain(args) {
            bound.push(self.exec_node(a)?);
        }
        let types: Vec<DataType> = bound.iter().map(|(_, t)| t.clone()).collect();
        let oids: Vec<u32> = types.iter().map(|t| t.oid()).collect();
        let proc = pgcat::proc_row(aggfnoid).expect("aggregate in pg_proc");
        let not_impl = || {
            PgError::new(code::FEATURE_NOT_SUPPORTED, format!("function {} is not implemented yet", pgcat::parse_func::func_signature_string(name, &oids)))
                .with_detail(format!(
                    "PostgreSQL resolves the call to {}, implemented by {}, which has not been ported.",
                    pgcat::parse_func::func_signature_string(proc.name, &declared[..proc.args.len().min(declared.len())]),
                    proc.src
                ))
        };
        let Some(result_type) = DataType::from_oid(ret) else { return Err(not_impl()) };
        let mut want = Vec::new();
        for (i, t) in types.iter().enumerate() {
            let d = declared[i];
            let w = if d == pgcat::ANYOID || pgcat::parse_coerce::is_polymorphic_type(d) {
                // "any" and polymorphic parameters keep the argument's type
                if *t == DataType::Unknown { DataType::Text } else { t.clone() }
            } else {
                match DataType::from_oid(d) {
                    Some(w) if w.oid() == t.oid() => t.clone(),
                    Some(DataType::Char(_)) => DataType::Text,
                    Some(w) => w,
                    None => return Err(not_impl()),
                }
            };
            want.push(w);
        }
        let Some(def) = self.agg_def(aggfnoid, &want, ndirect)? else { return Err(not_impl()) };
        let result_type = match (&result_type, want.get(ndirect)) {
            // min/max(char(n)) keep the typmod, as the argument does
            (DataType::Char(_), Some(w @ DataType::Char(_))) => w.clone(),
            _ => result_type,
        };
        let mut out = Vec::new();
        for ((b, t), w) in bound.into_iter().zip(want.iter()) {
            out.push(self.coerce(b, &t, w, false)?);
        }
        let direct: Vec<BExpr> = out.drain(..ndirect).collect();
        let mut sort = Vec::new();
        for (i, (o, desc, nulls_first)) in order.into_iter().enumerate() {
            let expr = if within { out[i].clone() } else { self.exec_node(o)?.0 };
            sort.push(SortKey { expr, desc, nulls_first, collation: Default::default() });
        }
        let filter = match filter {
            Some(f) => Some(self.exec_node(*f)?.0),
            None => None,
        };
        let spec = AggSpec { split: Split::Simple, def, direct, within, args: out, distinct, filter, order: sort, arg_type: want.get(ndirect).cloned().unwrap_or(DataType::Int8), result_type: result_type.clone() };
        let Some(ctx) = self.scope().agg.as_mut() else { return pg_err!(code::INTERNAL_ERROR, "Aggref outside an aggregated query") };
        let ngroups = ctx.group_exprs.len();
        let idx = match ctx.aggs.iter().position(|a| a == &spec) {
            Some(i) => i,
            None => {
                ctx.aggs.push(spec);
                ctx.aggs.len() - 1
            }
        };
        Ok((BExpr::Column(ngroups + idx), result_type))
    }

    /// ExecInitAgg(): the parts of an aggregate, with calls of its functions
    /// if a user made it
    /// A call of a support function of an operator class, on a row of its
    /// arguments
    pub fn support_call(&mut self, function: u32, types: &[DataType]) -> PgResult<BExpr> {
        let args = types.iter().enumerate().map(|(i, t)| Node::Bound { expr: BExpr::Column(i), ty: t.clone() }).collect();
        let ret = pgcat::proc_row(function).map_or(0, |p| p.ret);
        let saved = (self.called.clone(), self.called_by_operator.clone(), self.explain.take());
        let e = self.exec_node(Node::FuncExpr { funcid: function, ret, variadic: false, format: CoercionForm::ExplicitCall, args });
        (self.called, self.called_by_operator, self.explain) = saved;
        Ok(crate::optimizer::expr(e?.0, self.catalog, &crate::optimizer::Settings::default()))
    }

    fn agg_def(&mut self, oid: u32, input: &[DataType], direct: usize) -> PgResult<Option<crate::node_agg::AggDef>> {
        let Some((_, a)) = pgcat::user_aggregate(oid) else { return crate::node_agg::agg_def(oid, &input[direct..]) };
        self.called.insert(oid);
        if a.transtype == pgcat::INTERNALOID {
            return crate::node_agg::agg_def(oid, &input[direct..]);
        }
        // the owner of the aggregate may call them, and they are not what
        // the query depends on
        let saved = (self.called.clone(), self.called_by_operator.clone(), self.explain.take());
        let plain = self.aggregate_calls(oid, input, direct, [a.transfn, 0, a.finalfn, a.combinefn], a.finalextra, a.finalmodify, a.transtype, &a.init);
        // initialize_peragg()
        let moving = if a.minvtransfn != 0 && a.mtranstype != pgcat::INTERNALOID && !(a.mfinalmodify == 'w' && a.finalmodify != 'w') {
            self.aggregate_calls(oid, input, direct, [a.mtransfn, a.minvtransfn, a.mfinalfn, 0], a.mfinalextra, a.mfinalmodify, a.mtranstype, &a.minit).map(Some)
        } else {
            Ok(None)
        };
        (self.called, self.called_by_operator, self.explain) = saved;
        let Some((mut def, _)) = plain? else { return Ok(None) };
        if let (Some(Some((m, Some(inverse)))), Some(c)) = (moving?, &mut def.calls) {
            c.moving = Some((Box::new(m), inverse));
        }
        Ok(Some(def))
    }

    /// `functions`: the transition, inverse transition, final and combine
    /// function
    #[allow(clippy::too_many_arguments)]
    fn aggregate_calls(&mut self, oid: u32, input: &[DataType], direct: usize, functions: [u32; 4], extra: bool, modify: char, transtype: u32, init: &Option<String>) -> PgResult<Option<(crate::node_agg::AggDef, Option<BExpr>)>> {
        use pgcat::parse_coerce::{enforce_generic_type_consistency, is_polymorphic_type};
        let Some(proc) = pgcat::proc_row(oid) else { return Ok(None) };
        let oids: Vec<u32> = input.iter().map(DataType::oid).collect();
        // resolve_aggregate_transtype()
        let resolve = |t: u32| if is_polymorphic_type(t) { enforce_generic_type_consistency(&oids, &mut proc.args.to_vec(), t, false) } else { Ok(t) };
        let trans_type = resolve(transtype)?;
        let (Some(state), Some(result)) = (DataType::from_oid(trans_type), DataType::from_oid(resolve(proc.ret)?)) else { return Ok(None) };
        let [trans, inverse, finish, combine] = functions;
        let mut call = |f: u32, args: Vec<(BExpr, DataType)>, ret: &DataType| -> PgResult<BExpr> {
            let declared = pgcat::proc_row(f).map_or(&[][..], |p| p.args);
            let mut nodes = Vec::new();
            for (i, (e, t)) in args.into_iter().enumerate() {
                let want = declared.get(i).copied().filter(|d| *d != t.oid() && *d != pgcat::ANYOID && !is_polymorphic_type(*d)).and_then(DataType::from_oid);
                nodes.push(match want {
                    Some(w) => Node::Bound { expr: self.coerce(e, &t, &w, true)?, ty: w },
                    None => Node::Bound { expr: e, ty: t },
                });
            }
            let (e, t) = self.exec_node(Node::FuncExpr { funcid: f, ret: ret.oid(), variadic: false, format: CoercionForm::ExplicitCall, args: nodes })?;
            if t.oid() == ret.oid() { Ok(e) } else { self.coerce(e, &t, ret, true) }
        };
        let (direct, input) = input.split_at(direct);
        let mut args = vec![(BExpr::Column(0), state.clone())];
        args.extend(input.iter().enumerate().map(|(i, t)| (BExpr::Column(i + 1), t.clone())));
        let trans_call = call(trans, args.clone(), &state)?;
        let inverse = if inverse != 0 { Some(call(inverse, args, &state)?) } else { None };
        let mut last = vec![(BExpr::Column(0), state.clone())];
        last.extend(direct.iter().enumerate().map(|(i, t)| (BExpr::Column(i + 1), t.clone())));
        if extra {
            last.extend(input.iter().map(|t| (BExpr::Const(Datum::Null), t.clone())));
        }
        let combine_call = if combine != 0 { Some(call(combine, vec![(BExpr::Column(0), state.clone()), (BExpr::Column(1), state.clone())], &state)?) } else { None };
        let finish_call = if finish != 0 { Some(call(finish, last, &result)?) } else { None };
        let strict = |f: u32| pgcat::proc_row(f).is_some_and(|p| p.strict);
        let init = match init {
            Some(s) => Some(crate::typecmds::input(self.catalog, self.session, s, &state)?),
            None => None,
        };
        if strict(trans) && init.is_none() && !input.first().is_some_and(|t| t.oid() == trans_type || pgcat::parse_coerce::is_binary_coercible(t.oid(), trans_type)) {
            return pg_err!("42P13", "aggregate {oid} needs to have compatible input type and transition type");
        }
        let calls = crate::node_agg::Calls { trans: trans_call, finish: finish_call, combine: combine_call, writes: modify == 'w', moving: None };
        let def = crate::node_agg::AggDef { aggfnoid: oid, transfn: "", transfn_strict: strict(trans), finalfn: None, finalfn_strict: finish != 0 && strict(finish), trans_type, init, json: None, simple: None, set: None, combine: if combine != 0 { Some(("", strict(combine))) } else { None }, calls: Some(Box::new(calls)) };
        Ok(Some((def, inverse)))
    }

    /// A WindowFunc: its arguments coerced to the function's declared
    /// types (an aggregate's to its transition input types); the result
    /// is a column the WindowAgg node appends
    #[allow(clippy::too_many_arguments)]
    fn exec_window_func(
        &mut self,
        winfnoid: u32,
        name: &str,
        args: Vec<Node>,
        filter: Option<Box<Node>>,
        winref: usize,
        winagg: bool,
        ignore_nulls: Option<bool>,
        declared: &[u32],
        ret: u32,
    ) -> PgResult<Typed> {
        let mut bound = Vec::new();
        for a in args {
            bound.push(self.exec_node(a)?);
        }
        let types: Vec<DataType> = bound.iter().map(|(_, t)| t.clone()).collect();
        let oids: Vec<u32> = types.iter().map(|t| t.oid()).collect();
        let proc = pgcat::proc_row(winfnoid).expect("window function in pg_proc");
        let not_impl = || {
            PgError::new(code::FEATURE_NOT_SUPPORTED, format!("function {} is not implemented yet", pgcat::parse_func::func_signature_string(name, &oids)))
                .with_detail(format!(
                    "PostgreSQL resolves the call to {}, implemented by {}, which has not been ported.",
                    pgcat::parse_func::func_signature_string(proc.name, &declared[..proc.args.len().min(declared.len())]),
                    proc.src
                ))
        };
        let Some(mut result_type) = DataType::from_oid(ret) else { return Err(not_impl()) };
        let mut want = Vec::new();
        for (i, t) in types.iter().enumerate() {
            let d = declared[i];
            let w = if d == pgcat::ANYOID || pgcat::parse_coerce::is_polymorphic_type(d) {
                if winagg {
                    if *t == DataType::Unknown { DataType::Text } else { t.clone() }
                } else {
                    // lag/lead/first_value/...: the resolved anycompatible type
                    result_type.clone()
                }
            } else {
                match DataType::from_oid(d) {
                    Some(w) if w.oid() == t.oid() => t.clone(),
                    Some(DataType::Char(_)) => DataType::Text,
                    Some(w) => w,
                    None => return Err(not_impl()),
                }
            };
            want.push(w);
        }
        let kind = if winagg {
            let Some(def) = self.agg_def(winfnoid, &want, 0)? else { return Err(not_impl()) };
            if let (DataType::Char(_), Some(w @ DataType::Char(_))) = (&result_type, want.first()) {
                result_type = w.clone();
            }
            WinKind::Agg(Box::new(AggSpec { split: Split::Simple,
                direct: vec![],
                within: false,
                def,
                args: vec![],
                distinct: false,
                filter: None,
                order: vec![],
                arg_type: want.first().cloned().unwrap_or(DataType::Int8),
                result_type: result_type.clone(),
            }))
        } else {
            match proc.src {
                "window_row_number" => WinKind::RowNumber,
                "window_rank" => WinKind::Rank,
                "window_dense_rank" => WinKind::DenseRank,
                "window_percent_rank" => WinKind::PercentRank,
                "window_cume_dist" => WinKind::CumeDist,
                "window_ntile" => WinKind::Ntile,
                "window_lag" | "window_lag_with_offset" | "window_lag_with_offset_and_default" => WinKind::Lag,
                "window_lead" | "window_lead_with_offset" | "window_lead_with_offset_and_default" => WinKind::Lead,
                "window_first_value" => WinKind::FirstValue,
                "window_last_value" => WinKind::LastValue,
                "window_nth_value" => WinKind::NthValue,
                _ => return Err(not_impl()),
            }
        };
        let mut out = Vec::new();
        for ((b, t), w) in bound.into_iter().zip(want.iter()) {
            out.push(self.coerce(b, &t, w, false)?);
        }
        let filter = match filter {
            Some(f) => Some(self.exec_node(*f)?.0),
            None => None,
        };
        let wf = WinFunc { kind, winref, args: out, filter, ignore_nulls, ty: result_type.clone() };
        let funcs = &mut self.scope().win_funcs;
        let k = match funcs.iter().position(|f| f == &wf) {
            Some(k) => k,
            None => {
                funcs.push(wf);
                funcs.len() - 1
            }
        };
        Ok((BExpr::WindowRef(k), result_type))
    }

    /// transformWindowDefinitions(): bind each window definition of this
    /// query level
    fn transform_window_definitions(&mut self) -> PgResult<Vec<WindowClause>> {
        struct Done {
            name: Option<String>,
            clause: WindowClause,
            has_frame: bool,
        }
        let specs = self.scope().windows.clone();
        let mut done: Vec<Done> = Vec::new();
        let saved_forbid = self.scope().win_forbid;
        let r = (|| -> PgResult<()> {
            for w in &specs {
                let at = w.loc.get();
                if let Some(n) = &w.name
                    && done.iter().any(|d| d.name.as_ref() == Some(n)) {
                        return Err(errpos(PgError::new("42P20", format!("window \"{n}\" is already defined")), at));
                    }
                let refwc = match &w.refname {
                    Some(r) => match done.iter().position(|d| d.name.as_ref() == Some(r)) {
                        Some(i) => Some(i),
                        None => return Err(errpos(PgError::new(code::UNDEFINED_OBJECT, format!("window \"{r}\" does not exist")), at)),
                    },
                    None => None,
                };
                self.scope().win_forbid = Some("window definitions");
                let mut order: Vec<SortKey> = Vec::new();
                for o in &w.order_by {
                    let (e, ty) = self.bind_expr(&o.expr)?;
                    crate::collate::last().settled()?;
                    let desc = sort_desc(o, &ty)?;
                    if !order.iter().any(|k| k.expr == e) {
                        order.push(SortKey { expr: e, desc, nulls_first: o.nulls_first.unwrap_or(desc), collation: crate::collate::last().shown(&ty) });
                    }
                }
                let mut partition: Vec<BExpr> = Vec::new();
                for p in &w.partition_by {
                    let (e, _) = self.bind_expr(p)?;
                    crate::collate::last().settled()?;
                    if !partition.contains(&e) {
                        partition.push(e);
                    }
                }
                let refname = w.refname.clone().unwrap_or_default();
                if let Some(ri) = refwc {
                    if !partition.is_empty() {
                        return Err(errpos(PgError::new("42P20", format!("cannot override PARTITION BY clause of window \"{refname}\"")), at));
                    }
                    partition = done[ri].clause.partition.clone();
                    if !order.is_empty() && !done[ri].clause.order.is_empty() {
                        return Err(errpos(PgError::new("42P20", format!("cannot override ORDER BY clause of window \"{refname}\"")), at));
                    }
                    if order.is_empty() {
                        order = done[ri].clause.order.clone();
                    }
                    if done[ri].has_frame {
                        let e = PgError::new("42P20", format!("cannot copy window \"{refname}\" because it has a frame clause"));
                        if w.name.is_some() || !w.order_by.is_empty() || w.frame.is_some() {
                            return Err(errpos(e, at));
                        }
                        return Err(errpos(e.with_hint("Omit the parentheses in this OVER clause."), at));
                    }
                }
                let frame = match &w.frame {
                    None => WindowFrame { mode: ast::FrameMode::Range, start: FrameBoundSpec::UnboundedPreceding, end: FrameBoundSpec::CurrentRow, exclude: ast::FrameExclude::NoOthers },
                    Some(f) => {
                        let has_offset = |b: &ast::FrameBound| matches!(b, ast::FrameBound::Preceding(_) | ast::FrameBound::Following(_));
                        let mut range_key = None;
                        if f.mode == ast::FrameMode::Range && (has_offset(&f.start) || has_offset(&f.end)) {
                            if order.len() != 1 {
                                return Err(errpos(PgError::new("42P20", "RANGE with offset PRECEDING/FOLLOWING requires exactly one ORDER BY column"), at));
                            }
                            // the type of the ORDER BY column
                            let first = w.order_by.first().map(|o| o.expr.clone()).or_else(|| refwc.and_then(|ri| specs.iter().find(|s| s.name == done[ri].name).and_then(|s| s.order_by.first().map(|o| o.expr.clone()))));
                            if let Some(e) = first {
                                range_key = Some(self.bind_expr(&e)?.1);
                            }
                        }
                        if f.mode == ast::FrameMode::Groups && order.is_empty() {
                            return Err(errpos(PgError::new("42P20", "GROUPS mode requires an ORDER BY clause"), at));
                        }
                        let start = self.frame_bound(&f.start, f.mode, range_key.as_ref())?;
                        let end = self.frame_bound(&f.end, f.mode, range_key.as_ref())?;
                        WindowFrame { mode: f.mode, start, end, exclude: f.exclude }
                    }
                };
                done.push(Done { name: w.name.clone(), clause: WindowClause { name: w.name.clone(), partition, order, frame, run: vec![] }, has_frame: w.frame.is_some() });
            }
            Ok(())
        })();
        self.scope().win_forbid = saved_forbid;
        r?;
        Ok(done.into_iter().map(|d| d.clause).collect())
    }

    /// transformFrameOffset()
    fn frame_bound(&mut self, b: &ast::FrameBound, mode: ast::FrameMode, range_key: Option<&DataType>) -> PgResult<FrameBoundSpec> {
        let (e, preceding) = match b {
            ast::FrameBound::UnboundedPreceding => return Ok(FrameBoundSpec::UnboundedPreceding),
            ast::FrameBound::CurrentRow => return Ok(FrameBoundSpec::CurrentRow),
            ast::FrameBound::UnboundedFollowing => return Ok(FrameBoundSpec::UnboundedFollowing),
            ast::FrameBound::Preceding(e) => (e, true),
            ast::FrameBound::Following(e) => (e, false),
        };
        let what = match mode {
            ast::FrameMode::Rows => "ROWS",
            ast::FrameMode::Range => "RANGE",
            ast::FrameMode::Groups => "GROUPS",
        };
        let kind: &'static str = match mode {
            ast::FrameMode::Rows => "window ROWS",
            ast::FrameMode::Range => "window RANGE",
            ast::FrameMode::Groups => "window GROUPS",
        };
        let saved = std::mem::replace(&mut self.scope().mode, Mode::NoAgg(kind));
        let r = self.bind_expr(e);
        self.scope().mode = saved;
        let (x, t) = r?;
        let target = match mode {
            ast::FrameMode::Rows | ast::FrameMode::Groups => DataType::Int8,
            ast::FrameMode::Range => {
                let key = range_key.cloned().unwrap_or(DataType::Int4);
                // the in_range support functions of the column's btree
                // opfamily, in pg_amproc order
                let cands: &[u32] = match key.oid() {
                    21 | 23 => &[20, 21, 23],
                    20 => &[20],
                    700 | 701 => &[701],
                    1700 => &[1700],
                    1082 | 1114 | 1184 | 1083 | 1266 | 1186 => &[1186],
                    _ => &[],
                };
                let pos = e.location();
                if cands.is_empty() {
                    return Err(errpos(
                        PgError::new(code::FEATURE_NOT_SUPPORTED, format!("RANGE with offset PRECEDING/FOLLOWING is not supported for column type {}", key.name())),
                        pos,
                    ));
                }
                let node_ty = t.oid();
                let preferred = if t == DataType::Unknown { key.oid() } else { node_ty };
                let mut selected = 0u32;
                let mut nmatches = 0;
                for &c in cands {
                    if !pgcat::parse_coerce::can_coerce_type(node_ty, c, pgcat::parse_coerce::CoercionContext::Implicit) {
                        continue;
                    }
                    nmatches += 1;
                    if selected != preferred {
                        selected = c;
                    }
                }
                if nmatches == 0 {
                    return Err(errpos(
                        PgError::new(
                            code::FEATURE_NOT_SUPPORTED,
                            format!("RANGE with offset PRECEDING/FOLLOWING is not supported for column type {} and offset type {}", key.name(), t.name()),
                        )
                        .with_hint("Cast the offset value to an appropriate type."),
                        pos,
                    ));
                }
                if nmatches != 1 && selected != preferred {
                    return Err(errpos(
                        PgError::new(
                            code::FEATURE_NOT_SUPPORTED,
                            format!("RANGE with offset PRECEDING/FOLLOWING has multiple interpretations for column type {} and offset type {}", key.name(), t.name()),
                        )
                        .with_hint("Cast the offset value to the exact intended type."),
                        pos,
                    ));
                }
                DataType::from_oid(selected).unwrap_or(DataType::Int8)
            }
        };
        // coerce_to_specific_type()
        if t != target && !can_coerce(&t, &target, false) {
            return Err(errpos(PgError::new(code::DATATYPE_MISMATCH, format!("argument of {what} must be type {}, not type {}", target.name(), t.name())), e.location()));
        }
        let x = self.coerce(x, &t, &target, false).map_err(|er| errpos(er, e.location()))?;
        // checkExprIsVarFree()
        let mut var = None;
        walk_expr(e, &mut |n| {
            if var.is_none()
                && let Expr::ColumnRef(parts, l) = n
                && self.ref_level(parts) == Some(0) {
                    var = Some(l.get());
                }
        });
        if let Some(l) = var {
            return Err(errpos(PgError::new(code::INVALID_COLUMN_REFERENCE, format!("argument of {what} must not contain variables")), l));
        }
        Ok(if preceding { FrameBoundSpec::Preceding(x) } else { FrameBoundSpec::Following(x) })
    }

    fn exec_func_args(&mut self, func: ScalarFunc, args: Vec<Node>, ty: DataType) -> PgResult<Typed> {
        let mut out = Vec::new();
        for a in args {
            out.push(self.exec_node(a)?.0);
        }
        Ok((BExpr::Func { func, args: out, ty: ty.clone() }, ty))
    }

    /// A coercion node: the cast the executor runs
    fn exec_cast(&mut self, b: BExpr, from: DataType, to: DataType, explicit: bool) -> PgResult<Typed> {
        if from == to {
            return Ok((b, to));
        }
        // (parse analysis allowed the cast)
        let explicit = explicit || pgcat::cast_row(from.oid(), to.oid()).is_some_and(|c| c.context == 'e');
        let e = self.coerce(b, &from, &to, explicit)?;
        Ok((e, to))
    }

    /// The ResolvedOp of an operator chosen at parse time; the declared
    /// argument types are those the arguments were coerced to
    fn resolved_op(opno: u32, ret: u32, args: &[Node]) -> PgResult<ResolvedOp> {
        let Some(op) = oper_row(opno) else { return pg_err!(code::INTERNAL_ERROR, "cache lookup failed for operator {opno}") };
        let proc = pgcat::proc_row(op.code);
        Ok(ResolvedOp {
            op,
            declared: args.iter().map(expr_type).collect(),
            result: ret,
            src: proc.map(|p| p.src).unwrap_or(""),
            proname: proc.map(|p| p.name).unwrap_or(""),
        })
    }

    fn exec_op(&mut self, opno: u32, ret: u32, args: Vec<Node>) -> PgResult<Typed> {
        if opno >= pgcat::FIRST_NORMAL_OID {
            // a user's operator is a call of its function
            let Some(op) = oper_row(opno) else { return pg_err!(code::INTERNAL_ERROR, "cache lookup failed for operator {opno}") };
            self.called.insert(opno);
            if op.code >= pgcat::FIRST_NORMAL_OID && !self.called.contains(&op.code) {
                self.called_by_operator.insert(op.code);
            }
            // (exec_node() goes on with the operator, for EXPLAIN)
            return self.exec_node_guts(Node::FuncExpr { funcid: op.code, ret, variadic: false, format: CoercionForm::ExplicitCall, args });
        }
        let ro = Self::resolved_op(opno, ret, &args)?;
        let mut it = args.into_iter();
        let a = self.exec_node(it.next().expect("operator argument"))?;
        match it.next() {
            Some(b) => {
                let b = self.exec_node(b)?;
                self.build_op(ro, Some(a), b)
            }
            None => self.build_op(ro, None, a),
        }
    }

    /// The equality of DistinctExpr and NullIfExpr: a comparison, or the
    /// function of an operator that is not the order of its type (whose
    /// arguments are read more than once)
    fn exec_equal(&mut self, opno: u32, args: Vec<Node>) -> PgResult<BExpr> {
        match self.exec_op(opno, pgcat::BOOLOID, args)?.0 {
            c @ BExpr::Cmp { .. } => Ok(c),
            c @ BExpr::Func { func: ScalarFunc::Geo(_), .. } if !crate::optimizer::has_volatile(&c) => Ok(c),
            _ => pg_err!(code::FEATURE_NOT_SUPPORTED, "this comparison operator is not implemented yet"),
        }
    }

    /// ScalarArrayOpExpr: `a op ANY/ALL (array)`, and IN lists
    fn exec_saop(&mut self, opno: u32, use_or: bool, mut args: Vec<Node>) -> PgResult<Typed> {
        let r = args.pop().expect("array operand");
        let l = args.pop().expect("scalar operand");
        let elem_oid = pgcat::get_element_type(expr_type(&r));
        let ro = Self::resolved_op(opno, pgcat::BOOLOID, &[l.clone(), Node::CaseTestExpr { ty: elem_oid, typmod: -1 }])?;
        let (lb, lt) = self.exec_node(l)?;
        let rtype = match DataType::from_oid(elem_oid) {
            Some(t) => t,
            None => return Err(Self::op_not_implemented(&ro)),
        };
        let (Some(tl), Some(tr)) = (Self::operand_type(&lt, Some(&rtype), ro.declared[0]), Self::operand_type(&rtype, Some(&lt), ro.declared[1])) else {
            return Err(Self::op_not_implemented(&ro));
        };
        let cmp = match op_impl(&ro) {
            Some(OpImpl::Cmp(cmp)) if opno < pgcat::FIRST_NORMAL_OID => cmp,
            // any other operator: the test of one element
            _ => {
                let lb = self.coerce(lb, &lt, &tl, false)?;
                let (rb, at) = self.exec_node(r)?;
                let rb = self.coerce(rb, &at, &DataType::Array(Box::new(tr.clone())), false)?;
                let args = vec![Node::Bound { expr: BExpr::Column(0), ty: tl }, Node::Bound { expr: BExpr::Column(1), ty: tr }];
                let (test, _) = self.exec_node(Node::OpExpr { opno, ret: pgcat::BOOLOID, args })?;
                return Ok((BExpr::ArrayTest { left: Box::new(lb), right: Box::new(rb), test: Box::new(test), all: !use_or }, DataType::Bool));
            }
        };
        let target = cmp_operand_type(&tl, &tr)?;
        let lb = self.coerce(lb, &lt, &target, false)?;
        // an IN list: the elements one by one
        if let Node::ArrayExpr { elements, multidims: false, .. } = &r
            && ((cmp == CmpOp::Eq && use_or) || (cmp == CmpOp::Ne && !use_or))
        {
            let mut list = Vec::new();
            for e in elements.clone() {
                let (b, t) = self.exec_node(e)?;
                list.push(self.coerce(b, &t, &target, false)?);
            }
            return Ok((BExpr::InList { expr: Box::new(lb), list, negated: !use_or }, DataType::Bool));
        }
        let (rb, at) = self.exec_node(r)?;
        let want = DataType::Array(Box::new(target));
        let rb = self.coerce(rb, &at, &want, false)?;
        Ok((BExpr::ScalarArrayOp { op: cmp, left: Box::new(lb), right: Box::new(rb), all: !use_or }, DataType::Bool))
    }

    /// FuncExpr: a cast function runs as the cast; pg_typeof is resolved
    /// here; SQL-language functions are inlined; internal ones dispatch by
    /// prosrc through fmgr
    /// UPDATE SET column[subscript]... = value, for jsonb columns
    /// (jsonb_subscript_assign); `prev` is the column's value after the
    /// assignments before this one
    pub fn bind_subscript_assign(&mut self, ci: usize, col: &str, ty: &DataType, subs: &[Expr], value: &Expr, prev: Option<BExpr>) -> PgResult<BExpr> {
        if matches!(value, Expr::Default) {
            return pg_err!(code::FEATURE_NOT_SUPPORTED, "cannot set {} to DEFAULT", if matches!(subs[0], Expr::Field { .. }) { "a subfield" } else { "an array element" });
        }
        if *ty != DataType::Jsonb {
            return self.assign_part(prev.unwrap_or(BExpr::Column(ci)), ty, subs, value, col, None, None);
        }
        let (v, vt) = self.bind_scalar(value)?;
        let v = self.coerce_assign(v, &vt, col, ty).map_err(|e| {
            let mut e = assign_errpos(e, value);
            if e.message.starts_with("column \"") {
                e.message = format!("subscripted assignment to \"{col}\" requires type jsonb but expression is of type {}", vt.name());
            }
            e
        })?;
        let mut args = vec![prev.unwrap_or(BExpr::Column(ci)), v];
        let mut array = false;
        let mut path = vec![];
        for s in subs {
            let Expr::Subscript { subs, .. } = s else {
                return pg_err!(code::DATATYPE_MISMATCH, "cannot assign to a field of column \"{col}\" because its type jsonb is not a composite type");
            };
            for s in subs {
                match (&s.upper, s.slice) {
                    (Some(e), false) => path.push(e),
                    (e, _) => return Err(errpos(PgError::new(code::DATATYPE_MISMATCH, "jsonb subscript does not support slices"), e.as_ref().or(s.lower.as_ref()).and_then(|e| e.location()))),
                }
            }
        }
        for (i, s) in path.into_iter().enumerate() {
            let (b, t) = self.bind_expr(s)?;
            if i == 0 {
                array = t.is_integer();
            }
            args.push(self.coerce(b, &t, &DataType::Text, true)?);
        }
        Ok(BExpr::Func { func: ScalarFunc::Json(crate::adt::json::JsonOp::SetElement { array }), args, ty: DataType::Jsonb })
    }

    /// transformAssignmentIndirection(): `whole` with `value` at the end of
    /// the path; `field`: the name of the field that is assigned to
    fn assign_part(&mut self, whole: BExpr, ty: &DataType, path: &[Expr], value: &Expr, col: &str, field: Option<(&str, Option<usize>)>, target: Option<usize>) -> PgResult<BExpr> {
        let base = crate::pgtype::base_type(ty);
        let mismatch = |m: String, at: Option<usize>| errpos(PgError::new(code::DATATYPE_MISMATCH, m), at);
        let new = match path {
            [] => {
                let (v, vt) = self.bind_scalar(value)?;
                if !crate::types::can_coerce(&vt, ty, true) {
                    let (want, got) = (pgcat::format_type_be(ty.oid()), pgcat::format_type_be(vt.oid()));
                    let m = match field {
                        Some((f, _)) => format!("subfield \"{f}\" is of type {want} but expression is of type {got}"),
                        None => format!("subscripted assignment to \"{col}\" requires type {want} but expression is of type {got}"),
                    };
                    return Err(mismatch(m, field.map_or(target, |f| f.1)).with_hint("You will need to rewrite or cast the expression."));
                }
                return self.coerce(v, &vt, ty, false).map_err(|e| assign_errpos(e, value));
            }
            [Expr::Field { name, loc, .. }, rest @ ..] => {
                let DataType::Composite(typ) = base else {
                    return Err(mismatch(format!("cannot assign to field \"{name}\" of column \"{col}\" because its type {} is not a composite type", ty.name()), loc.get()));
                };
                let desc = crate::pgtype::row_desc(typ).unwrap_or_default();
                let Some(index) = desc.iter().position(|c| c.0 == *name) else {
                    return Err(errpos(PgError::new(code::UNDEFINED_COLUMN, format!("cannot assign to field \"{name}\" of column \"{col}\" because there is no such column in data type {}", ty.name())), loc.get()));
                };
                let old = BExpr::Field { expr: Box::new(whole.clone()), index };
                let value = self.assign_part(old, &desc[index].1, rest, value, name, Some((name, loc.get())), None)?;
                BExpr::FieldStore { expr: Box::new(whole), index, value: Box::new(value), typ }
            }
            [Expr::Subscript { subs, expr: target }, rest @ ..] => {
                use crate::adt::arrays::{ArrayOp, MAXDIM};
                let point = if let DataType::Geo(g) = &base { crate::adt::geo::element_type(*g) } else { None };
                let elem = if let DataType::Array(e) = &base { Some(&**e) } else { point.as_ref() };
                let Some(elem) = elem else {
                    return Err(mismatch(format!("cannot subscript type {} because it does not support subscripting", ty.name()), None));
                };
                let slice = subs.iter().any(|s| s.slice);
                let mut bound = vec![];
                for s in subs {
                    let mut int = |e: &Expr| -> PgResult<BExpr> {
                        let (i, it) = self.bind_scalar(e)?;
                        if !crate::types::can_coerce(&it, &DataType::Int4, true) {
                            return Err(mismatch("array subscript must have type integer".into(), e.location()));
                        }
                        self.coerce(i, &it, &DataType::Int4, false).map_err(|x| if is_input_error(&x) { errpos(x, e.location()) } else { x })
                    };
                    let lower = match &s.lower {
                        Some(e) => Some(int(e)?),
                        None if slice && !s.slice => Some(BExpr::Const(Datum::Int4(1))),
                        None => None,
                    };
                    bound.push(crate::ast::Sub { slice, lower, upper: s.upper.as_ref().map(&mut int).transpose()? });
                }
                if subs.len() > MAXDIM {
                    return pg_err!(code::PROGRAM_LIMIT_EXCEEDED, "number of array dimensions ({}) exceeds the maximum allowed ({MAXDIM})", subs.len());
                }
                if let [crate::ast::Sub { slice: false, upper: Some(i), .. }] = &bound[..] {
                    let i = i.clone();
                    let old = BExpr::Subscript { expr: Box::new(whole.clone()), index: Box::new(i.clone()) };
                    let value = self.assign_part(old, elem, rest, value, col, None, target.location())?;
                    BExpr::ElementStore { expr: Box::new(whole), index: Box::new(i), value: Box::new(value), elem_oid: if point.is_some() { 0 } else { elem.oid() } }
                } else {
                    let (shape, subs) = shape_of(bound);
                    let part = if slice { base.clone() } else { elem.clone() };
                    let old = BExpr::Func { func: ScalarFunc::Array(ArrayOp::Fetch(shape)), args: std::iter::once(whole.clone()).chain(subs.iter().cloned()).collect(), ty: part.clone() };
                    let value = self.assign_part(old, &part, rest, value, col, None, target.location())?;
                    BExpr::Func { func: ScalarFunc::Array(ArrayOp::Store(shape)), args: [whole, value].into_iter().chain(subs).collect(), ty: base.clone() }
                }
            }
            _ => return pg_err!(code::INTERNAL_ERROR, "unexpected indirection"),
        };
        // the whole passes the constraints of its domain again
        if *ty == base { Ok(new) } else { self.coerce(new, &base, ty, false) }
    }

    /// ExecInitExpr() of the forms of SQL/JSON
    fn exec_json(&mut self, n: crate::sqljson::JsonNode, ty: DataType) -> PgResult<Typed> {
        use crate::adt::json::Conv;
        use crate::sqljson::*;
        let op = |op: JsonOp, args: Vec<BExpr>, ty: DataType| (BExpr::SqlJson { op: std::sync::Arc::new(op), args, ty: ty.clone() }, ty);
        let all = |b: &mut Self, v: Vec<Node>| v.into_iter().map(|n| b.exec_node(n)).collect::<PgResult<Vec<Typed>>>();
        match n {
            JsonNode::Value { formatted, .. } => self.exec_node(formatted),
            JsonNode::Is { arg, item, unique, base } => {
                let (e, _) = self.exec_node(arg)?;
                Ok(op(JsonOp::Is { item, unique, base }, vec![e], DataType::Bool))
            }
            JsonNode::Ctor { kind, args, func, coercion, returning, unique, absent, .. } => {
                let jsonb = returning.format.ty == FormatType::Jsonb;
                let json = if jsonb { DataType::Jsonb } else { DataType::Json };
                let conv = if jsonb { Conv::Jsonb } else { Conv::Json };
                let made = match func {
                    Some(f) => self.exec_node(f)?,
                    None => {
                        let mut bound = Vec::new();
                        for (b, t) in all(self, args)? {
                            bound.push(if t == DataType::Unknown { (self.coerce(b, &t, &DataType::Text, false)?, DataType::Text) } else { (b, t) });
                        }
                        let mut one = bound.clone().into_iter();
                        match kind {
                            CtorKind::Object | CtorKind::Array => {
                                let object = kind == CtorKind::Object;
                                let args = one.enumerate().map(|(i, (b, ty))| BExpr::JsonConv { conv: if object && i % 2 == 0 { Conv::Key } else { conv }, args: vec![b], ty }).collect();
                                op(if object { JsonOp::Object { jsonb, absent, unique } } else { JsonOp::Array { jsonb, absent } }, args, json)
                            }
                            CtorKind::Scalar => {
                                let (b, ty) = one.next().expect("an argument");
                                (BExpr::JsonConv { conv, args: vec![b], ty }, json)
                            }
                            // (EXPLAIN shows it)
                            CtorKind::Parse | CtorKind::Serialize if !unique && self.explain.is_some() => {
                                let (b, t) = one.next().expect("an argument");
                                op(JsonOp::Same, vec![b], t)
                            }
                            CtorKind::Parse if unique => op(JsonOp::Parse { jsonb }, vec![one.next().expect("an argument").0], json),
                            _ => one.next().expect("an argument"),
                        }
                    }
                };
                let Some(c) = coercion else { return Ok(made) };
                self.case_test.push(Some(made.0));
                let explain = self.explain.take();
                let r = self.exec_node(c);
                self.explain = explain;
                self.case_test.pop();
                r
            }
            JsonNode::Func(f) => {
                // (only an error or an empty result evaluates these)
                let domain = crate::pgtype::base_oid(f.returning.ty) != f.returning.ty;
                let mut args = vec![
                    match f.item {
                        Some(n) => self.exec_node(n)?.0,
                        None => BExpr::Const(Datum::Null),
                    },
                    self.exec_node(f.path)?.0,
                ];
                let mut vars = Vec::new();
                for (name, n) in f.passing {
                    let (b, t) = self.exec_node(n)?;
                    args.push(b);
                    vars.push((name, t));
                }
                let mut act = |b: &mut Self, n: BehaviorNode| -> PgResult<Act> {
                    let value = match n.expr {
                        Some(Node::Const { value: Datum::Null, .. }) if !domain => false,
                        Some(e) => {
                            let steady = !contains_mutable(&e);
                            let (mut x, _) = b.exec_node(e)?;
                            // eval_const_expressions(), whose errors nothing catches
                            if steady && !matches!(x, BExpr::Const(_)) && !matches!(x, BExpr::Domain { .. }) {
                                let ctx = crate::exec::ExecCtx::new(b.catalog, &crate::exec::NoRows, &[], b.session);
                                x = BExpr::Const(crate::exec::eval(&x, &vec![], &ctx, None)?);
                            }
                            args.push(x);
                            true
                        }
                        None => false,
                    };
                    Ok(Act { ty: n.ty, value, coerce: n.coerce })
                };
                let on_empty = match f.on_empty {
                    Some(n) => Some(act(self, n)?),
                    None => None,
                };
                let on_error = act(self, f.on_error)?;
                let spec = FuncSpec { op: f.op, vars, ty: ty.clone(), wrapper: f.wrapper, omit_quotes: f.omit_quotes, use_json: f.use_json, use_io: f.use_io, on_empty, on_error, column: f.column };
                Ok(op(JsonOp::Func(spec), args, ty))
            }
            JsonNode::Table(t) => {
                let mut args = vec![self.exec_node(t.item)?.0];
                let mut vars = Vec::new();
                for (name, n) in t.passing {
                    let (b, t) = self.exec_node(n)?;
                    args.push(b);
                    vars.push((name, t));
                }
                let mut cols = Vec::new();
                for (_, _, n) in t.cols {
                    cols.push(match n {
                        Some(n) => {
                            args.push(self.exec_node(n)?.0);
                            Some(args.len() - 1)
                        }
                        None => None,
                    });
                }
                Ok(op(JsonOp::Table(TableSpec { vars, error: t.on_error == BehaviorType::Error, cols, plan: t.plan }), args, DataType::Record))
            }
        }
    }

    /// The json functions whose "any" or polymorphic arguments become json:
    /// to_json(), row_to_json(), array_to_json(), json_build_*()
    fn json_call(&mut self, src: &str, variadic: bool, bound: &mut Vec<Typed>) -> PgResult<Option<BExpr>> {
        use crate::adt::json::{Conv, JsonOp};
        let (jsonb, base) = match src {
            "to_json" | "to_jsonb" | "row_to_json" | "row_to_json_pretty" | "array_to_json" | "array_to_json_pretty" => (src == "to_jsonb", "to"),
            "json_build_object" | "json_build_object_noargs" => (false, "object"),
            "jsonb_build_object" | "jsonb_build_object_noargs" => (true, "object"),
            "json_build_array" | "json_build_array_noargs" => (false, "array"),
            "jsonb_build_array" | "jsonb_build_array_noargs" => (true, "array"),
            _ => return Ok(None),
        };
        let mut args = Vec::new();
        for (b, t) in std::mem::take(bound) {
            args.push(if t == DataType::Unknown { (self.coerce(b, &t, &DataType::Text, false)?, DataType::Text) } else { (b, t) });
        }
        let conv = if jsonb { Conv::Jsonb } else { Conv::Json };
        if base == "to" {
            let ty = args[0].1.clone();
            return Ok(Some(BExpr::JsonConv { conv, args: args.into_iter().map(|a| a.0).collect(), ty }));
        }
        let object = base == "object";
        if variadic {
            let (b, ty) = args.pop().unwrap();
            return Ok(Some(BExpr::JsonConv { conv: Conv::Build { object, jsonb }, args: vec![b], ty }));
        }
        if object && args.len() % 2 == 1 {
            // reported before any key is looked at
            args.clear();
            args.push((BExpr::Const(Datum::Null), DataType::Text));
        }
        let args = args
            .into_iter()
            .enumerate()
            .map(|(i, (b, ty))| BExpr::JsonConv { conv: if object && i % 2 == 0 { Conv::Key } else { conv }, args: vec![b], ty })
            .collect();
        let op = if object { JsonOp::BuildObject { jsonb } } else { JsonOp::BuildArray { jsonb } };
        Ok(Some(BExpr::Func { func: ScalarFunc::Json(op), args, ty: if jsonb { DataType::Jsonb } else { DataType::Json } }))
    }

    fn exec_func(&mut self, funcid: u32, ret: u32, variadic: bool, format: CoercionForm, args: Vec<Node>, ty: DataType) -> PgResult<Typed> {
        let Some(proc) = pgcat::proc_row(funcid) else { return pg_err!(code::INTERNAL_ERROR, "cache lookup failed for function {funcid}") };
        let oids: Vec<u32> = args.iter().map(expr_type).collect();
        let not_implemented = |name: &str| {
            let decl: Vec<u32> = proc.args.to_vec();
            PgError::new(code::FEATURE_NOT_SUPPORTED, format!("function {} is not implemented yet", pgcat::parse_func::func_signature_string(name, &oids)))
                .with_detail(format!(
                    "PostgreSQL resolves the call to {}, implemented by {}, which has not been ported.",
                    pgcat::parse_func::func_signature_string(proc.name, &decl),
                    proc.src
                ))
        };
        // a cast or length-coercion function: the cast
        let is_cast = pgcat::data::CASTS.iter().any(|c| c.func == funcid && c.target == ret);
        if is_cast && !args.is_empty() {
            let explicit = match args.get(2) {
                Some(Node::Const { value: Datum::Bool(b), .. }) => *b,
                _ => matches!(format, CoercionForm::ExplicitCast | CoercionForm::ExplicitCall),
            };
            let mut it = args.into_iter();
            let (b, from) = self.exec_node(it.next().unwrap())?;
            return self.exec_cast(b, from, ty, explicit);
        }
        // pg_typeof is resolved at parse time: a regtype, printed without
        // the typmod as format_type(oid, NULL) prints it
        if proc.src == "pg_typeof" && args.len() == 1 {
            let oid = oids[0];
            let t = crate::syscat::format_type(oid, None);
            let ty = DataType::Reg(crate::types::RegKind::Type);
            let name = BExpr::Const(Datum::Reg(oid, crate::types::RegName::Shown(std::sync::Arc::from(t.as_str()))));
            // (a set is still one row for each of its values)
            if let Ok((arg, _)) = self.exec_node(args[0].clone())
                && srf_depth(&arg) > 0
            {
                let whens = vec![(BExpr::IsNull { expr: Box::new(arg), negated: false }, name.clone())];
                return Ok((BExpr::Case { whens, else_expr: Some(Box::new(name)) }, ty));
            }
            return Ok((name, ty));
        }
        let mut bound = Vec::new();
        let nargs = args.len();
        let kept = if self.explain.is_some() && pgcat::users_function(funcid) { args.clone() } else { vec![] };
        for a in args {
            bound.push(self.exec_node(a)?);
        }
        if pgcat::users_function(funcid) {
            return Ok(match self.user_call(funcid, bound, kept, ty)? {
                (e, ty) if matches!(&e, BExpr::UserFn { call, .. } if call.func.retset) => (BExpr::SrfCall { func: crate::syscat::Srf::User, args: vec![e] }, ty),
                r => r,
            });
        }
        if proc.retset || crate::adt::json::JsonSrf::from_src(proc.src).is_some() {
            let BoundSrf { func, args, ty, .. } = self.bind_srf(proc.name, bound, &[], &[])?;
            return Ok((BExpr::SrfCall { func, args }, ty));
        }
        // expand_function_arguments(): the default arguments, typed as
        // their parameters
        if nargs < proc.args.len() && proc.nargdefaults > 0 {
            let missing = proc.args.len() - nargs;
            if missing <= proc.defaults.len() {
                for (k, lit) in proc.defaults[proc.defaults.len() - missing..].iter().enumerate() {
                    let d = proc.args[nargs + k];
                    let (b, t) = match lit {
                        Some(s) => (BExpr::Const(Datum::Text(s.to_string())), DataType::Unknown),
                        None => (BExpr::Const(Datum::Null), DataType::Unknown),
                    };
                    let want = DataType::from_oid(d).ok_or_else(|| not_implemented(proc.name))?;
                    bound.push((self.coerce(b, &t, &want, false)?, want));
                }
            }
        }
        if proc.lang == 's' {
            let Some(body) = proc.sql_body else { return Err(not_implemented(proc.name)) };
            let args_const = bound.iter().all(|(b, _)| matches!(b, BExpr::Const(_)));
            let body = crate::parser::parse_expr(body)?;
            // inline_function(): substitute the arguments into the body;
            // locations in the body refer to the function's text
            self.inline_args.push((bound, self.scopes.len(), None));
            let r = self.bind_expr(&body).map_err(|mut e| {
                e.position = None;
                e
            });
            self.inline_args.pop();
            let (e, t) = r?;
            let e = if t.oid() != ty.oid() { self.coerce(e, &t, &ty, false)? } else { e };
            // eval_const_expressions(): an immutable function of constants
            // is run as a function (evaluate_function), not inlined, so its
            // errors name it
            let e = if proc.volatile == 'i' && args_const {
                BExpr::Context { expr: Box::new(e), context: format!("SQL function \"{}\" statement 1", proc.name) }
            } else {
                e
            };
            return Ok((e, ty));
        }
        // (a built-in function under another name, for a type that is like
        // one of its own)
        self.calls_builtin(proc.oid);
        if proc.oid >= pgcat::FIRST_NORMAL_OID && (matches!(ty, DataType::Base(_)) || bound.iter().any(|b| matches!(b.1, DataType::Base(_)))) {
            for (b, t) in &mut bound {
                *t = crate::pgtype::form(t);
                if let Some(want) = pgcat::data::PROCS.iter().find(|p| p.src == proc.src).and_then(|p| DataType::from_oid(*p.args.first()?))
                    && !want.same_base(t)
                    && proc.args.len() == 1
                {
                    *b = BExpr::Cast { expr: Box::new(b.clone()), from: t.clone(), to: want.clone(), explicit: true };
                    *t = want;
                }
            }
            let real = pgcat::data::PROCS.iter().find(|p| p.src == proc.src && p.args.len() == proc.args.len()).ok_or_else(|| not_implemented(proc.name))?;
            let format = CoercionForm::ExplicitCall;
            let args = bound.into_iter().map(|(expr, ty)| Node::Bound { expr, ty }).collect();
            let (e, t) = self.exec_node_guts(Node::FuncExpr { funcid: real.oid, ret: real.ret, variadic, format, args })?;
            return Ok((e, if matches!(ty, DataType::Base(_)) { ty } else { t }));
        }
        if let Some(e) = self.json_call(proc.src, variadic, &mut bound)? {
            return Ok((e, ty));
        }
        let Some(builtin) = (if proc.lang == 'i' { crate::fmgr::lookup(proc.src) } else { None }) else {
            // the function of an operator, called by its name
            if let Some(op) = pgcat::data::OPERATORS.iter().find(|o| (o.code == funcid || pgcat::proc_row(o.code).is_some_and(|p| p.src == proc.src)) && (o.left == 0) == (bound.len() == 1) && bound.len() <= 2) {
                let declared: Vec<u32> = [op.left, op.right].into_iter().filter(|t| *t != 0).collect();
                let ro = ResolvedOp { op, declared, result: op.result, src: proc.src, proname: proc.name };
                let r = bound.pop().ok_or_else(|| not_implemented(proc.name))?;
                let l = bound.pop();
                return self.build_op(ro, l, r).map_err(|e| if e.sqlstate == code::FEATURE_NOT_SUPPORTED { not_implemented(proc.name) } else { e });
            }
            if crate::node_agg::callable(proc) {
                let mut out = Vec::new();
                for ((b, t), d) in bound.into_iter().zip(proc.args) {
                    let want = DataType::from_oid(*d).filter(|w| w.oid() != t.oid()).unwrap_or_else(|| t.clone());
                    out.push(self.coerce(b, &t, &want, false)?);
                }
                return Ok((BExpr::Func { func: ScalarFunc::Transition(funcid), args: out, ty: ty.clone() }, ty));
            }
            return Err(not_implemented(proc.name));
        };
        // stats_fill_fcinfo_from_arg_pairs() looks at the types
        if let crate::fmgr::Impl::Cat(func @ crate::syscat::CatFunc::Statistics(_)) = builtin.func
            && proc.variadic == pgcat::ANYOID
        {
            let mut types = Vec::new();
            let mut out = Vec::new();
            for (b, t) in bound {
                let (b, t) = if t == DataType::Unknown { (self.coerce(b, &t, &DataType::Text, false)?, DataType::Text) } else { (b, t) };
                if variadic {
                    types.push(0);
                }
                types.push(if variadic { t.elem_type().map_or(0, |e| e.oid()) } else { t.oid() });
                out.push(b);
            }
            out.insert(0, BExpr::Const(Datum::Text(types.iter().map(u32::to_string).collect::<Vec<_>>().join(" "))));
            return Ok((BExpr::Cat { func, args: out, ty: ty.clone() }, ty));
        }
        // an explicit VARIADIC array for a VARIADIC "any" function
        if variadic && proc.variadic == pgcat::ANYOID {
            use crate::adt::misc::MiscOp;
            use crate::adt::varlena::TextOp;
            if let crate::fmgr::Impl::Scalar(ScalarFunc::Misc(MiscOp::NumNulls { nulls, .. })) = builtin.func {
                let args = bound.into_iter().map(|b| b.0).collect();
                return Ok((BExpr::Func { func: ScalarFunc::Misc(MiscOp::NumNulls { nulls, variadic: true }), args, ty: ty.clone() }, ty));
            }
            let func = match builtin.func {
                crate::fmgr::Impl::Scalar(ScalarFunc::Text(TextOp::Format { .. })) => TextOp::Format { variadic: true },
                crate::fmgr::Impl::Scalar(ScalarFunc::Concat) => TextOp::ConcatVariadic,
                crate::fmgr::Impl::Scalar(ScalarFunc::ConcatWs) => TextOp::ConcatWsVariadic,
                _ => return Err(not_implemented(proc.name)),
            };
            let (arr, _) = bound.pop().unwrap();
            let mut args = Vec::new();
            for (b, t) in bound {
                args.push(self.coerce_to_text(b, &t)?);
            }
            args.push(arr);
            return Ok((BExpr::Func { func: ScalarFunc::Text(func), args, ty: DataType::Text }, DataType::Text));
        }
        let mut out = Vec::new();
        for (i, (b, t)) in bound.into_iter().enumerate() {
            let d = proc.args.get(i).copied().unwrap_or(proc.variadic);
            if builtin.args == crate::fmgr::ArgMode::Text {
                out.push(self.coerce_to_text(b, &t)?);
            } else if t == DataType::Unknown && (d == pgcat::ANYOID || pgcat::parse_coerce::is_polymorphic_type(d) || d == 0) {
                // an unknown literal for an "any" parameter is passed as text
                out.push(self.coerce(b, &t, &DataType::Text, false)?);
            } else if let DataType::Char(_) = t {
                // bpchar arguments compute as text
                out.push(self.coerce(b, &t, &DataType::Text, false)?);
            } else {
                out.push(b);
            }
        }
        let e = match builtin.func {
            crate::fmgr::Impl::Scalar(func) => BExpr::Func { func, args: out, ty: ty.clone() },
            // these go by the argument's type
            crate::fmgr::Impl::Cat(func @ crate::syscat::CatFunc::EnumRange(_)) => {
                out.insert(0, BExpr::Const(Datum::Oid(ty.elem_type().as_ref().unwrap_or(&ty).oid())));
                BExpr::Cat { func, args: out, ty: ty.clone() }
            }
            crate::fmgr::Impl::Cat(func) => BExpr::Cat { func, args: out, ty: ty.clone() },
        };
        Ok((e, ty))
    }
}

/// Does the type have a hash opclass? (bit, varbit and json have none)
/// Can values of the type be hashed, or sorted (lookup_type_cache())?
fn has_method(cat: &Catalog, t: &DataType, method: u32) -> bool {
    match t {
        DataType::Array(e) => has_method(cat, e, method),
        // (cache_record_field_properties(): nobody knows what is in it)
        DataType::Record => method == crate::opclasscmds::BTREE,
        DataType::Composite(o) => cat.tables.values().find(|t| crate::pgtype::row_type(t.oid) == *o || t.oid == *o).is_none_or(|t| t.columns.iter().all(|c| has_method(cat, &c.ty, method))),
        DataType::Unknown => true,
        t => !matches!(crate::opclasscmds::default_class(method, t.oid()), Ok(None)),
    }
}

fn type_is_hashable(t: &DataType) -> bool {
    match t {
        DataType::Bit(_) | DataType::Varbit(_) | DataType::Json | DataType::JsonPath | DataType::TsVector | DataType::TsQuery | DataType::Range(_) | DataType::Multirange(_) | DataType::Geo(_) => false,
        DataType::Basic(b) => b.has_hash(),
        DataType::Base(o) => matches!(crate::opclasscmds::default_class(crate::opclasscmds::HASH, *o), Ok(Some(_))),
        DataType::Array(e) => type_is_hashable(e),
        _ => true,
    }
}
