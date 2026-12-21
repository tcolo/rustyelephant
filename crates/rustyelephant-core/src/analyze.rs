//! Parse analysis + planning: turns the raw parse tree into a typed plan.
//! Corresponds to src/backend/parser/analyze.c, parse_expr.c, parse_func.c,
//! parse_agg.c, parse_coerce.c, parse_clause.c and parse_target.c, with a
//! deliberately simple planner folded in (seq scans, nested loops, sort/hash-free
//! aggregation) until the real optimizer is ported.

use crate::ast::{self, Expr, FromItem, JoinKind, Literal, Loc, SelectItem, SelectStmt};
use crate::catalog::{Catalog, Table};
use crate::error::{PgError, PgResult, code};
use crate::pg_err;
use crate::datetime_ops::DtOp;
use crate::plan::*;
use crate::numeric::Numeric;
use crate::types::{DataType, Datum, can_coerce};
use crate::pgcat;

#[derive(Debug, Clone)]
struct ScopeCol {
    name: String,
    ty: DataType,
    /// hidden from unqualified lookup and `*` (right side of JOIN USING)
    hidden: bool,
    attnum: Option<i16>,
}

#[derive(Debug, Clone)]
struct RangeEntry {
    alias: String,
    table_oid: Option<u32>,
    cols: Vec<ScopeCol>,
    offset: usize,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Mode {
    /// aggregates not allowed; `what` names the clause for the error
    NoAgg(&'static str),
    /// target list / HAVING / ORDER BY of an aggregated query
    PostAgg,
}

#[derive(Debug, Clone)]
struct AggCtx {
    group_exprs: Vec<BExpr>,
    aggs: Vec<AggSpec>,
}

#[derive(Debug, Clone)]
struct Scope {
    entries: Vec<RangeEntry>,
    width: usize,
    agg: Option<AggCtx>,
    mode: Mode,
}

impl Scope {
    fn new() -> Self {
        Scope { entries: vec![], width: 0, agg: None, mode: Mode::NoAgg("this context") }
    }
}

/// Session information visible to SQL functions.
#[derive(Debug, Clone, Default)]
pub struct SessionInfo {
    pub user: String,
    pub database: String,
    /// run-time settings (GUCs) as of the statement, for current_setting()
    pub settings: std::sync::Arc<std::collections::BTreeMap<String, String>>,
    /// the session's random() generator (pseudorandomfuncs.c's prng_state),
    /// seeded on first use unless setseed() was called
    pub prng: std::sync::Arc<std::sync::Mutex<Option<crate::adt::pg_prng::PgPrngState>>>,
}

pub struct Binder<'a> {
    pub catalog: &'a Catalog,
    pub session: &'a SessionInfo,
    /// Resolved types of $1..$n (None = not yet known)
    pub params: Vec<Option<DataType>>,
    scopes: Vec<Scope>,
    /// arguments of the SQL-language functions being inlined ($n inside
    /// their bodies), innermost last
    inline_args: Vec<Vec<Typed>>,
    /// the operand of the CASE being built (CaseTestExpr)
    case_test: Vec<Option<BExpr>>,
    /// for the call being built: the location of each argument that is an
    /// unknown literal (coerce_type() reports its input errors there)
    arg_lits: Vec<Option<usize>>,
}

type Typed = (BExpr, DataType);

impl<'a> Binder<'a> {
    pub fn new(catalog: &'a Catalog, session: &'a SessionInfo, param_hints: &[Option<DataType>]) -> Self {
        Binder { catalog, session, params: param_hints.to_vec(), scopes: vec![Scope::new()], inline_args: Vec::new(), arg_lits: Vec::new(), case_test: Vec::new() }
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
            .ok_or_else(|| PgError::new(code::UNDEFINED_TABLE, format!("relation \"{name}\" does not exist")))
    }

    pub fn push_table_scope(&mut self, table: &Table, alias: Option<&str>) {
        let mut s = Scope::new();
        s.mode = Mode::NoAgg("DML statements");
        s.entries.push(table_entry(table, alias, 0));
        s.width = table.columns.len();
        self.scopes.push(s);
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
                format!("column \"{col}\" is of type {} but expression is of type {}", to.name(), from.name()),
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
        let mut q = self.bind_select_raw(s)?;
        for c in q.columns.iter_mut() {
            if c.ty == DataType::Unknown {
                c.ty = DataType::Text;
            }
        }
        Ok(q)
    }

    /// Bind without resolving unknown output columns (UNION arms).
    fn bind_select_raw(&mut self, s: &SelectStmt) -> PgResult<Query> {
        if s.set_op.is_some() {
            return self.bind_set_op(s);
        }
        self.scopes.push(Scope::new());
        let r = self.bind_select_core(s);
        self.scopes.pop();
        r
    }

    fn bind_select_core(&mut self, s: &SelectStmt) -> PgResult<Query> {
        // FROM
        let mut plan = Plan::Result;
        for (i, item) in s.from.iter().enumerate() {
            let (p, entries, width) = self.bind_from_item(item)?;
            if i == 0 {
                plan = p;
                self.scope().entries = entries;
                self.scope().width = width;
            } else {
                let left_width = self.scope().width;
                let shifted = shift_entries(entries, left_width);
                check_duplicate_aliases(&self.scope().entries, &shifted)?;
                self.scope().entries.extend(shifted);
                self.scope().width += width;
                plan = Plan::NestLoop {
                    join: JoinType::Inner,
                    left: Box::new(plan),
                    right: Box::new(p),
                    qual: None,
                    left_width,
                    right_width: width,
                };
            }
        }

        // WHERE
        if let Some(w) = &s.where_clause {
            self.scope().mode = Mode::NoAgg("WHERE");
            let q = self.bind_bool(w, "WHERE")?;
            plan = Plan::Filter { input: Box::new(plan), qual: q };
        }

        // Is this an aggregate query?
        let has_agg = !s.group_by.is_empty()
            || s.having.is_some()
            || s.targets.iter().any(|t| matches!(t, SelectItem::Expr { expr, .. } if contains_agg(expr)))
            || s.order_by.iter().any(|o| contains_agg(&o.expr));

        if has_agg {
            self.scope().mode = Mode::NoAgg("GROUP BY");
            let mut keys = Vec::new();
            for g in &s.group_by {
                let ge = self.resolve_group_item(g, &s.targets)?;
                let (b, _) = self.bind_expr(&ge)?;
                keys.push(b);
            }
            self.scope().agg = Some(AggCtx { group_exprs: keys, aggs: vec![] });
            self.scope().mode = Mode::PostAgg;
        } else {
            self.scope().mode = Mode::NoAgg("this context");
        }

        // Target list
        let mut exprs = Vec::new();
        let mut cols = Vec::new();
        for t in &s.targets {
            for (e, c) in self.bind_target(t)? {
                exprs.push(e);
                cols.push(c);
            }
        }

        // HAVING
        let having = match &s.having {
            Some(h) => Some(self.bind_bool(h, "HAVING")?),
            None => None,
        };

        // ORDER BY (may add resjunk columns)
        let ntargets = exprs.len();
        let mut sort_keys = Vec::new();
        for o in &s.order_by {
            let idx = self.resolve_order_item(o, &s.targets, &cols, &mut exprs, s.distinct)?;
            sort_keys.push(SortKey {
                expr: BExpr::Column(idx),
                desc: o.desc,
                nulls_first: o.nulls_first.unwrap_or(o.desc),
            });
        }

        // Assemble the plan
        if has_agg {
            let agg = self.scope().agg.take().unwrap();
            plan = Plan::Agg { input: Box::new(plan), group_keys: agg.group_exprs, aggs: agg.aggs };
            if let Some(h) = having {
                plan = Plan::Filter { input: Box::new(plan), qual: h };
            }
        }
        let junk = exprs.len() > ntargets;
        plan = Plan::Project { input: Box::new(plan), exprs };
        if s.distinct {
            plan = Plan::Unique { input: Box::new(plan), width: ntargets };
        }
        if !sort_keys.is_empty() {
            plan = Plan::Sort { input: Box::new(plan), keys: sort_keys };
        }
        plan = self.bind_limit(plan, s)?;
        if junk {
            plan = Plan::Trim { input: Box::new(plan), width: ntargets };
        }
        Ok(Query { plan, columns: cols })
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
        let offset = bind(self, &s.offset, "OFFSET");
        self.pop_scope();
        plan = Plan::Limit { input: Box::new(plan), limit: limit?, offset: offset? };
        Ok(plan)
    }

    /// GROUP BY items: ordinal, output alias, or input expression
    /// (findTargetlistEntrySQL92: input columns take precedence over aliases).
    fn resolve_group_item(&mut self, g: &Expr, targets: &[SelectItem]) -> PgResult<Expr> {
        if let Expr::Literal(Literal::Integer(n), _) = g {
            let n: usize = n.parse().unwrap_or(0);
            return match targets.get(n.wrapping_sub(1)) {
                Some(SelectItem::Expr { expr, .. }) => Ok(expr.clone()),
                _ => pg_err!(code::INVALID_COLUMN_REFERENCE, "GROUP BY position {n} is not in select list"),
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
    ) -> PgResult<usize> {
        let _ = targets;
        if let Expr::Literal(Literal::Integer(n), _) = &o.expr {
            let n: usize = n.parse().unwrap_or(0);
            if n == 0 || n > cols.len() {
                return pg_err!(code::INVALID_COLUMN_REFERENCE, "ORDER BY position {n} is not in select list");
            }
            return Ok(n - 1);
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
                    return Ok(i);
                }
            }
        let (b, _) = self.bind_expr(&o.expr)?;
        if let Some(i) = exprs.iter().position(|e| e == &b) {
            return Ok(i);
        }
        if distinct {
            return pg_err!(code::INVALID_COLUMN_REFERENCE, "for SELECT DISTINCT, ORDER BY expressions must appear in select list");
        }
        exprs.push(b);
        Ok(exprs.len() - 1)
    }

    fn bind_set_op(&mut self, s: &SelectStmt) -> PgResult<Query> {
        let (op, all, right_stmt) = s.set_op.clone().unwrap();
        let mut left_stmt = s.clone();
        left_stmt.set_op = None;
        left_stmt.order_by.clear();
        left_stmt.limit = None;
        left_stmt.offset = None;
        let left = self.bind_select_raw(&left_stmt)?;
        let right = self.bind_select_raw(&right_stmt)?;
        let opname = match op {
            ast::SetOp::Union => "UNION",
            ast::SetOp::Intersect => "INTERSECT",
            ast::SetOp::Except => "EXCEPT",
        };
        if left.columns.len() != right.columns.len() {
            // transformSetOperationTree(): at exprLocation(rtargetlist)
            return Err(errpos(
                PgError::new(code::SYNTAX_ERROR, format!("each {opname} query must have the same number of columns")),
                target_expr(&right_stmt, 0).and_then(|e| e.location()),
            ));
        }
        let mut types = Vec::new();
        for (i, (l, r)) in left.columns.iter().zip(&right.columns).enumerate() {
            let (le, re) = (target_expr(&left_stmt, i), target_expr(&right_stmt, i));
            let t = select_common_type_at(&[l.ty.clone(), r.ty.clone()], opname, &[le.and_then(|e| e.location()), re.and_then(|e| e.location())])?;
            // an unknown literal arm is coerced at parse time, at its own location
            for (c, e) in [(l, le), (r, re)] {
                if let (DataType::Unknown, Some(Expr::Literal(Literal::String(v), loc))) = (&c.ty, e) {
                    if t != DataType::Unknown && t != DataType::Text {
                        self.coerce(BExpr::Const(Datum::Text(v.clone())), &DataType::Unknown, &t, false).map_err(|er| errpos(er, loc.get()))?;
                    }
                }
            }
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
            .zip(&types)
            .map(|(c, t)| OutputColumn { name: c.name.clone(), ty: t.clone(), table_oid: None, attnum: None })
            .collect();
        let lp = cast_side(left, &types)?;
        let rp = cast_side(right, &types)?;
        let mut plan = Plan::SetOp { op, all, left: Box::new(lp), right: Box::new(rp) };

        if !s.order_by.is_empty() {
            // ORDER BY over the set-op output columns
            let mut scope = Scope::new();
            scope.entries.push(RangeEntry {
                alias: String::new(),
                table_oid: None,
                cols: columns
                    .iter()
                    .map(|c| ScopeCol { name: c.name.clone(), ty: c.ty.clone(), hidden: false, attnum: None })
                    .collect(),
                offset: 0,
            });
            scope.width = columns.len();
            scope.mode = Mode::NoAgg("ORDER BY");
            self.scopes.push(scope);
            let mut keys = Vec::new();
            for o in &s.order_by {
                let e = if let Expr::Literal(Literal::Integer(n), _) = &o.expr {
                    let n: usize = n.parse().unwrap_or(0);
                    if n == 0 || n > columns.len() {
                        self.scopes.pop();
                        return pg_err!(code::INVALID_COLUMN_REFERENCE, "ORDER BY position {n} is not in select list");
                    }
                    BExpr::Column(n - 1)
                } else {
                    match self.bind_expr(&o.expr) {
                        Ok((e, _)) => e,
                        Err(err) => {
                            self.scopes.pop();
                            return Err(err);
                        }
                    }
                };
                keys.push(SortKey { expr: e, desc: o.desc, nulls_first: o.nulls_first.unwrap_or(o.desc) });
            }
            self.scopes.pop();
            plan = Plan::Sort { input: Box::new(plan), keys };
        }
        plan = self.bind_limit(plan, s)?;
        Ok(Query { plan, columns })
    }

    fn bind_target(&mut self, t: &SelectItem) -> PgResult<Vec<(BExpr, OutputColumn)>> {
        match t {
            SelectItem::Star(qual) => {
                let entries = self.scopes.last().unwrap().entries.clone();
                if entries.is_empty() {
                    return pg_err!(code::SYNTAX_ERROR, "SELECT * with no tables specified is not valid");
                }
                let mut out = Vec::new();
                let mut found = false;
                for ent in &entries {
                    if let Some(q) = qual
                        && &ent.alias != q {
                            continue;
                        }
                    found = true;
                    for (ci, c) in ent.cols.iter().enumerate() {
                        if c.hidden && qual.is_none() {
                            continue;
                        }
                        if self.scope().mode != Mode::PostAgg {
                            // by position: names may repeat (?column?, joined tables)
                            out.push((
                                BExpr::Column(ent.offset + ci),
                                OutputColumn { name: c.name.clone(), ty: c.ty.clone(), table_oid: ent.table_oid, attnum: c.attnum },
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
                        out.push((e, OutputColumn { name: c.name.clone(), ty, table_oid: ent.table_oid, attnum: c.attnum }));
                    }
                }
                if !found {
                    let q = qual.clone().unwrap_or_default();
                    return pg_err!(code::UNDEFINED_TABLE, "missing FROM-clause entry for table \"{q}\"");
                }
                Ok(out)
            }
            SelectItem::Expr { expr, alias } => {
                if let Expr::Func { name, args, star: false, distinct: false, filter: None, order_by, .. } = expr {
                    let n = name.strip_prefix("pg_catalog.").unwrap_or(name);
                    if order_by.is_empty() && matches!(
                            n,
                            "generate_series" | "unnest" | "generate_subscripts" | "pg_partition_ancestors" | "string_to_table" | "regexp_matches" | "regexp_split_to_table"
                        ) {
                        let mut b = Vec::new();
                        for a in args {
                            b.push(self.bind_expr(a)?);
                        }
                        let (func, bargs, ty) = self.bind_srf(n, b)?;
                        let name = alias.clone().unwrap_or_else(|| figure_colname(expr));
                        return Ok(vec![(BExpr::SrfCall { func, args: bargs }, OutputColumn { name, ty, table_oid: None, attnum: None })]);
                    }
                }
                let (e, ty) = self.bind_expr(expr)?;
                let name = alias.clone().unwrap_or_else(|| figure_colname(expr));
                let (table_oid, attnum) = self.column_origin(expr);
                Ok(vec![(e, OutputColumn { name, ty, table_oid, attnum })])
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

    fn bind_from_item(&mut self, item: &FromItem) -> PgResult<(Plan, Vec<RangeEntry>, usize)> {
        match item {
            FromItem::Table { name, alias, col_aliases, loc } => {
                // pg_catalog comes first on the search path, then public
                if let Some(def) = crate::syscat::lookup(name) {
                    let cols = crate::syscat::columns(def);
                    let mut ent = RangeEntry {
                        alias: alias.clone().unwrap_or_else(|| def.name.to_string()),
                        table_oid: Some(def.oid),
                        cols: cols
                            .iter()
                            .enumerate()
                            .map(|(i, (n, ty))| ScopeCol { name: n.clone(), ty: ty.clone(), hidden: false, attnum: Some(i as i16 + 1) })
                            .collect(),
                        offset: 0,
                    };
                    apply_col_aliases(&mut ent, col_aliases)?;
                    let rows = crate::syscat::rows(def, self.catalog, self.session);
                    return Ok((Plan::Values { rows }, vec![ent], cols.len()));
                }
                // parserOpenTable(): at the RangeVar
                if name.contains('.') {
                    return Err(errpos(PgError::new(code::UNDEFINED_TABLE, format!("relation \"{name}\" does not exist")), loc.get()));
                }
                let t = self.lookup_table(name).map_err(|e| errpos(e, loc.get()))?;
                let width = t.columns.len();
                let mut ent = table_entry(t, alias.as_deref(), 0);
                apply_col_aliases(&mut ent, col_aliases)?;
                Ok((Plan::SeqScan { table: name.clone() }, vec![ent], width))
            }
            FromItem::Function { name, args, alias, col_aliases, ordinality, loc } => {
                // arguments see enclosing queries, not sibling FROM items (no LATERAL)
                let saved = std::mem::take(&mut self.scope().entries);
                let saved_w = std::mem::replace(&mut self.scope().width, 0);
                let saved_mode = self.scope().mode;
                self.scope().mode = Mode::NoAgg("functions in FROM");
                let bound = (|| -> PgResult<(crate::syscat::Srf, Vec<BExpr>, DataType)> {
                    let mut b = Vec::new();
                    for a in args {
                        b.push(self.bind_expr(a)?);
                    }
                    self.bind_srf(name, b).map_err(|e| {
                        let lits: Vec<&Expr> = args.iter().filter(|a| matches!(a, Expr::Literal(Literal::String(_), _))).collect();
                        let e = if is_input_error(&e) && lits.len() == 1 { errpos(e, lits[0].location()) } else { e };
                        errpos(e, loc.get())
                    })
                })();
                self.scope().entries = saved;
                self.scope().width = saved_w;
                self.scope().mode = saved_mode;
                let (func, bargs, ty) = bound?;
                let alias_name = alias.clone().unwrap_or_else(|| name.clone());
                let mut cols = vec![ScopeCol { name: alias.clone().unwrap_or_else(|| name.clone()), ty, hidden: false, attnum: None }];
                if *ordinality {
                    cols.push(ScopeCol { name: "ordinality".into(), ty: DataType::Int8, hidden: false, attnum: None });
                }
                let width = cols.len();
                let mut ent = RangeEntry { alias: alias_name, table_oid: None, cols, offset: 0 };
                apply_col_aliases(&mut ent, col_aliases)?;
                Ok((Plan::FunctionScan { func, args: bargs, ordinality: *ordinality }, vec![ent], width))
            }
            FromItem::Subquery { query, alias, col_aliases } => {
                let q = self.bind_select(query)?;
                let cols = q
                    .columns
                    .iter()
                    .map(|c| ScopeCol { name: c.name.clone(), ty: c.ty.clone(), hidden: false, attnum: None })
                    .collect::<Vec<_>>();
                let width = cols.len();
                let mut ent = RangeEntry { alias: alias.clone(), table_oid: None, cols, offset: 0 };
                apply_col_aliases(&mut ent, col_aliases)?;
                Ok((Plan::SubqueryScan { query: Box::new(q) }, vec![ent], width))
            }
            FromItem::Join { kind, left, right, on, using } => {
                let (lp, lents, lw) = self.bind_from_item(left)?;
                let (rp, rents, rw) = self.bind_from_item(right)?;
                let mut rents = shift_entries(rents, lw);
                check_duplicate_aliases(&lents, &rents)?;
                // Evaluate ON / USING against the combined scope.
                let saved = std::mem::replace(&mut self.scope().entries, lents.clone());
                let saved_w = self.scope().width;
                let saved_mode = self.scope().mode;
                self.scope().entries.extend(rents.clone());
                self.scope().width = lw + rw;
                self.scope().mode = Mode::NoAgg("JOIN conditions");
                let qual = (|| -> PgResult<Option<BExpr>> {
                    if let Some(on) = on {
                        return Ok(Some(self.bind_bool(on, "JOIN/ON")?));
                    }
                    let mut q: Option<BExpr> = None;
                    for col in using {
                        let l = find_in_entries(&lents, col)?.ok_or_else(|| {
                            PgError::new(code::UNDEFINED_COLUMN, format!("column \"{col}\" specified in USING clause does not exist in left table"))
                        })?;
                        let r = find_in_entries(&rents, col)?.ok_or_else(|| {
                            PgError::new(code::UNDEFINED_COLUMN, format!("column \"{col}\" specified in USING clause does not exist in right table"))
                        })?;
                        let (le, re) = self.resolve_cmp(BExpr::Column(l.0), &l.1, BExpr::Column(r.0), &r.1, "=")?;
                        let c = BExpr::Cmp { op: CmpOp::Eq, left: Box::new(le), right: Box::new(re) };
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
                for col in using {
                    for e in rents.iter_mut() {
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
                let mut ents = lents;
                ents.extend(rents);
                Ok((
                    Plan::NestLoop { join, left: Box::new(lp), right: Box::new(rp), qual, left_width: lw, right_width: rw },
                    ents,
                    lw + rw,
                ))
            }
        }
    }

    // ------------------------------------------------------------------
    // Column references
    // ------------------------------------------------------------------

    fn find_column(&self, name: &str) -> Option<(usize, DataType)> {
        let scope = self.scopes.last().unwrap();
        find_in_entries(&scope.entries, name).ok().flatten()
    }

    fn resolve_column(&mut self, parts: &[String]) -> PgResult<Typed> {
        let (qual, name) = match parts {
            [n] => (None, n.as_str()),
            [q, n] => (Some(q.as_str()), n.as_str()),
            [_, q, n] => (Some(q.as_str()), n.as_str()),
            _ => return pg_err!(code::SYNTAX_ERROR, "improper qualified name (too many dotted names): {}", parts.join(".")),
        };
        let depth = self.scopes.len();
        for level in 0..depth {
            let scope = &self.scopes[depth - 1 - level];
            let found = match qual {
                None => find_in_entries(&scope.entries, name)?,
                Some(q) => {
                    let Some(ent) = scope.entries.iter().find(|e| e.alias == q) else { continue };
                    match ent.cols.iter().position(|c| c.name == name) {
                        Some(i) => Some((ent.offset + i, ent.cols[i].ty.clone())),
                        None => return pg_err!(code::UNDEFINED_COLUMN, "column {q}.{name} does not exist"),
                    }
                }
            };
            if let Some((idx, ty)) = found {
                if level == 0 {
                    if scope.mode == Mode::PostAgg {
                        let alias = scope.entries.iter().find(|e| idx >= e.offset && idx < e.offset + e.cols.len()).map(|e| e.alias.clone());
                        let colname = match alias {
                            Some(a) if !a.is_empty() && !a.starts_with('*') => format!("{a}.{name}"),
                            _ => name.to_string(),
                        };
                        return Err(PgError::new(
                            code::GROUPING_ERROR,
                            format!("column \"{colname}\" must appear in the GROUP BY clause or be used in an aggregate function"),
                        ));
                    }
                    return Ok((BExpr::Column(idx), ty));
                }
                return Ok((BExpr::OuterColumn { levels_up: level, index: idx }, ty));
            }
        }
        match qual {
            Some(q) => pg_err!(code::UNDEFINED_TABLE, "missing FROM-clause entry for table \"{q}\""),
            None => pg_err!(code::UNDEFINED_COLUMN, "column \"{name}\" does not exist"),
        }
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
        self.exec_node(node).map_err(|err| errpos(err, own_location(e)))
    }

    /// The forms parse_expr.rs does not transform yet (ParseState::fallback)
    fn bind_expr_node(&mut self, e: &Expr) -> PgResult<Typed> {
        match e {
            Expr::Default => pg_err!(code::SYNTAX_ERROR, "DEFAULT is not allowed in this context"),
            Expr::Variadic(_) => pg_err!(code::SYNTAX_ERROR, "VARIADIC is only allowed for the last argument of a function call"),
            Expr::ArraySubquery(..) | Expr::Subscript { .. } | Expr::AnyAllSubquery { .. } => {
                self.bind_array_expr(e)
            }
            Expr::Func { name, args, star, distinct, filter, order_by, .. } => {
                if !order_by.is_empty() {
                    let n = name.strip_prefix("pg_catalog.").unwrap_or(name);
                    if !is_aggregate(n) {
                        return pg_err!(code::WRONG_OBJECT_TYPE, "ORDER BY specified, but {n} is not an aggregate function");
                    }
                    return self.bind_agg_ordered(n, args, *distinct, filter.as_deref(), order_by);
                }
                self.bind_func(name, args, *star, *distinct, filter.as_deref())
            }
            Expr::Exists { query, negated, .. } => {
                let q = self.bind_subquery(query)?;
                Ok((BExpr::SubLink { kind: SubLinkKind::Exists, plan: Box::new(q), test: None, negated: *negated }, DataType::Bool))
            }
            Expr::ScalarSubquery(query, loc) => {
                let q = self.bind_subquery(query)?;
                if q.columns.len() != 1 {
                    return Err(errpos(PgError::new(code::SYNTAX_ERROR, "subquery must return only one column"), loc.get()));
                }
                let ty = q.columns[0].ty.clone();
                Ok((BExpr::SubLink { kind: SubLinkKind::Scalar, plan: Box::new(q), test: None, negated: false }, ty))
            }
            Expr::InSubquery { expr, query, negated, .. } => {
                let (l, lt) = self.bind_expr(expr)?;
                let mut q = self.bind_subquery(query)?;
                if q.columns.len() != 1 {
                    return pg_err!(code::SYNTAX_ERROR, "subquery has too many columns");
                }
                let st = q.columns[0].ty.clone();
                let common = select_common_type(&[lt.clone(), st.clone()], "IN")?;
                let l = self.coerce(l, &lt, &common, false)?;
                if st != common {
                    let plan = std::mem::replace(&mut q.plan, Plan::Result);
                    q.plan = Plan::Project {
                        input: Box::new(plan),
                        exprs: vec![BExpr::Cast { expr: Box::new(BExpr::Column(0)), from: st, to: common.clone(), explicit: false }],
                    };
                    q.columns[0].ty = common;
                }
                Ok((
                    BExpr::SubLink { kind: SubLinkKind::Any, plan: Box::new(q), test: Some(Box::new(l)), negated: *negated },
                    DataType::Bool,
                ))
            }
            other => pg_err!(code::INTERNAL_ERROR, "the binder has no fallback for {}", other.to_sql()),
        }
    }


    /// Set-returning functions allowed in FROM.
    /// Set-returning functions: resolved with func_get_detail() and
    /// dispatched by prosrc.
    fn bind_srf(&mut self, name: &str, b: Vec<Typed>) -> PgResult<(crate::syscat::Srf, Vec<BExpr>, DataType)> {
        use crate::syscat::Srf;
        use pgcat::parse_func::{FuncDetail, func_get_detail, func_lookup_error};
        let oids: Vec<u32> = b.iter().map(|x| x.1.oid()).collect();
        let m = match func_get_detail(name, &oids, false, true, true)? {
            FuncDetail::Found(m) => m,
            d @ (FuncDetail::NotFound { .. } | FuncDetail::Multiple) => return Err(func_lookup_error(name, &oids, &d)),
            FuncDetail::Coercion { .. } => return pg_err!(code::FEATURE_NOT_SUPPORTED, "function {name} in FROM is not implemented yet"),
        };
        let mut declared = m.true_typeids.clone();
        let expected = pgcat::parse_coerce::enforce_generic_type_consistency(&oids, &mut declared, m.proc.ret, false)?;
        let srf = match m.proc.src {
            "generate_series_int4" | "generate_series_step_int4" | "generate_series_int8" | "generate_series_step_int8"
            | "generate_series_numeric" | "generate_series_step_numeric" => Srf::GenerateSeries,
            "generate_series_timestamp" | "generate_series_timestamptz" => Srf::GenerateSeriesTs,
            "array_unnest" => Srf::Unnest,
            "generate_subscripts" | "generate_subscripts_nodir" => Srf::GenerateSubscripts,
            "pg_partition_ancestors" => Srf::PartitionAncestors,
            "text_to_table" | "text_to_table_null" => Srf::TextToTable,
            "regexp_matches" | "regexp_matches_no_flags" => Srf::RegexpMatches,
            "regexp_split_to_table" | "regexp_split_to_table_no_flags" => Srf::RegexpSplitToTable,
            _ if !m.proc.retset => {
                return pg_err!(code::FEATURE_NOT_SUPPORTED, "function {name} in FROM is not implemented yet");
            }
            _ => return Err(func_not_implemented(name, &oids, &m)),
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
        Ok((srf, out, ty))
    }

    fn bind_array_expr(&mut self, e: &Expr) -> PgResult<Typed> {
        match e {
            Expr::ArraySubquery(q, loc) => {
                let bq = self.bind_subquery(q)?;
                if bq.columns.len() != 1 {
                    return Err(errpos(PgError::new(code::SYNTAX_ERROR, "subquery must return only one column"), loc.get()));
                }
                let elem = bq.columns[0].ty.clone();
                let elem = if elem == DataType::Unknown { DataType::Text } else { elem };
                Ok((BExpr::SubLink { kind: SubLinkKind::Array, plan: Box::new(bq), test: None, negated: false }, DataType::Array(Box::new(elem))))
            }
            Expr::Subscript { expr, index } => {
                let (b, t) = self.bind_expr(expr)?;
                let Some(elem) = t.elem_type() else {
                    return Err(errpos(
                        PgError::new(code::DATATYPE_MISMATCH, format!("cannot subscript type {} because it does not support subscripting", t.name())),
                        expr.location(),
                    ));
                };
                let (i, it) = self.bind_expr(index)?;
                if !(it.is_integer() || it == DataType::Unknown) {
                    return pg_err!(code::DATATYPE_MISMATCH, "array subscript must have type integer");
                }
                let i = self.coerce(i, &it, &DataType::Int8, false)?;
                Ok((BExpr::Subscript { expr: Box::new(b), index: Box::new(i) }, elem))
            }
            Expr::AnyAllSubquery { op, left, query, all, .. } => {
                let negated = match (op.as_str(), all) {
                    ("=", false) => false,
                    ("<>", true) => true,
                    _ => return pg_err!(code::FEATURE_NOT_SUPPORTED, "{op} {} (subquery) is not implemented yet", if *all { "ALL" } else { "ANY" }),
                };
                self.bind_expr(&Expr::InSubquery { expr: left.clone(), query: query.clone(), negated, loc: Loc::NONE })
            }
            _ => unreachable!(),
        }
    }

    fn bind_subquery(&mut self, s: &SelectStmt) -> PgResult<Query> {
        self.bind_select(s)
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

    /// Resolve the operand types of a comparison operator (oper() +
    /// make_op()), for the places that build the comparison node themselves
    /// (IS DISTINCT FROM, USING joins, simple CASE).
    fn resolve_cmp(&mut self, l: BExpr, lt: &DataType, r: BExpr, rt: &DataType, op: &str) -> PgResult<(BExpr, BExpr)> {
        let ro = self.lookup_op(op, Some(lt), rt)?;
        let (Some(tl), Some(tr), Some(OpImpl::Cmp(_))) = (
            Self::operand_type(lt, Some(rt), ro.declared[0]),
            Self::operand_type(rt, Some(lt), ro.declared[1]),
            op_impl(&ro),
        ) else {
            return Err(Self::op_not_implemented(&ro));
        };
        let target = cmp_operand_type(&tl, &tr)?;
        Ok((self.coerce(l, lt, &target, false)?, self.coerce(r, rt, &target, false)?))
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
        if *from == DataType::Unknown {
            match &e {
                BExpr::Const(Datum::Text(s)) => return Ok(BExpr::Const(crate::syscat::datum_in(self.catalog, self.session, s, to)?)),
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
        Ok(BExpr::Cast { expr: Box::new(e), from: from.clone(), to: to.clone(), explicit })
    }

    // ------------------------------------------------------------------
    // Functions and aggregates
    // ------------------------------------------------------------------

    fn bind_func(&mut self, qualified: &str, args: &[Expr], star: bool, distinct: bool, filter: Option<&Expr>) -> PgResult<Typed> {
        let name = qualified.strip_prefix("pg_catalog.").unwrap_or(qualified);
        self.bind_func_named(name, qualified, args, star, distinct, filter)
    }

    fn bind_func_named(&mut self, name: &str, display: &str, args: &[Expr], star: bool, distinct: bool, filter: Option<&Expr>) -> PgResult<Typed> {
        if is_aggregate(name) {
            return self.bind_agg(name, args, distinct, filter);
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
        // f(..., VARIADIC arr): the array is the variadic argument itself
        let func_variadic = matches!(args.last(), Some(Expr::Variadic(_)));
        let mut bound = Vec::new();
        for a in args {
            let a = if let Expr::Variadic(x) = a { &**x } else { a };
            bound.push(self.bind_expr(a)?);
        }
        if func_variadic && is_aggregate(name) {
            return pg_err!(code::FEATURE_NOT_SUPPORTED, "VARIADIC in aggregate calls is not implemented yet");
        }
        // grammar constructs that reach here as calls are not pg_proc functions
        if matches!(
            name,
            "coalesce" | "greatest" | "least" | "nullif" | "current_date" | "current_time" | "current_timestamp" | "localtime" | "localtimestamp" | "current_catalog" | "current_user" | "user" | "session_user" | "current_role" | "system_user"
        ) {
            return self.bind_scalar_func(name, display, bound);
        }
        // func_get_detail(): PostgreSQL's choice of function decides whether
        // the call is valid, whether it is really a cast, and its result type
        use pgcat::parse_func::{FuncDetail, func_get_detail, func_lookup_error};
        let oids: Vec<u32> = bound.iter().map(|(_, t)| t.oid()).collect();
        let unknown_const = bound.len() == 1 && matches!(bound[0], (BExpr::Const(_), DataType::Unknown));
        let m = match func_get_detail(display, &oids, unknown_const, !func_variadic, true)? {
            d @ (FuncDetail::NotFound { .. } | FuncDetail::Multiple) => return Err(func_lookup_error(display, &oids, &d)),
            FuncDetail::Coercion { target } => {
                let (b, t) = bound.pop().unwrap();
                let Some(to) = DataType::from_oid(target) else { return Err(func_not_exist(display, &[t])) };
                let to = if let DataType::Char(_) = to { DataType::Char(1) } else { to };
                return Ok((self.coerce(b, &t, &to, true)?, to));
            }
            FuncDetail::Found(m) => m,
        };
        // a cast function called by name (float8(int4) is i4tod): the cast
        if bound.len() == 1 {
            if let Some(c) = pgcat::data::CASTS.iter().find(|c| c.func == m.proc.oid && c.target == m.proc.ret) {
                if let Some(to) = DataType::from_oid(c.target) {
                    let src = DataType::from_oid(c.source);
                    let (b, t) = bound.pop().unwrap();
                    let b = match src {
                        Some(ref s) if s.oid() != t.oid() => self.coerce(b, &t, s, false)?,
                        _ => b,
                    };
                    let from = src.unwrap_or(t);
                    return Ok((self.coerce(b, &from, &to, true)?, to));
                }
            }
        }
        if func_variadic {
            // ParseFuncOrColumn(): a VARIADIC "any" argument must be an array
            if m.proc.variadic == pgcat::ANYOID && !matches!(bound.last(), Some((_, DataType::Array(_)))) {
                return Err(errpos(PgError::new(code::DATATYPE_MISMATCH, "VARIADIC argument must be an array"), args.last().and_then(|a| a.location())));
            }
            return self.call_variadic(display, &oids, &m, bound);
        }
        let mut declared = m.true_typeids.clone();
        let expected = pgcat::parse_coerce::enforce_generic_type_consistency(&oids, &mut declared, m.proc.ret, false)?;
        self.arg_lits = args.iter().map(|a| if matches!(a, Expr::Literal(Literal::String(_), _)) { a.location() } else { None }).collect();
        if let Some(r) = self.call_builtin(display, &oids, &m, &declared, expected, &mut bound)? {
            return Ok(r);
        }
        let (e, ty) = self.bind_scalar_func(name, display, bound).map_err(|e| {
            if e.sqlstate == code::UNDEFINED_FUNCTION || e.sqlstate == code::AMBIGUOUS_FUNCTION { func_not_implemented(display, &oids, &m) } else { e }
        })?;
        // the hand-written builders must agree with the catalog
        if ty.oid() != expected && !(ty == DataType::Unknown || m.proc.retset) {
            return pg_err!(
                code::INTERNAL_ERROR,
                "rustyelephant computes {} for {}, but PostgreSQL's {} returns {}",
                ty.name(),
                pgcat::parse_func::func_signature_string(display, &oids),
                m.proc.name,
                pgcat::format_type_be(expected)
            );
        }
        Ok((e, ty))
    }

    /// A call with an explicit VARIADIC array: the "any"-variadic text
    /// functions take the array's elements as their arguments
    fn call_variadic(&mut self, display: &str, oids: &[u32], m: &pgcat::parse_func::FuncMatch, mut bound: Vec<Typed>) -> PgResult<Typed> {
        use crate::adt::varlena::TextOp;
        let func = match crate::fmgr::lookup(m.proc.src).map(|b| b.func) {
            Some(crate::fmgr::Impl::Scalar(ScalarFunc::Text(TextOp::Format { .. }))) => TextOp::Format { variadic: true },
            Some(crate::fmgr::Impl::Scalar(ScalarFunc::Concat)) => TextOp::ConcatVariadic,
            Some(crate::fmgr::Impl::Scalar(ScalarFunc::ConcatWs)) => TextOp::ConcatWsVariadic,
            _ => return Err(func_not_implemented(display, oids, m)),
        };
        let (arr, arr_ty) = bound.pop().unwrap();
        let mut args = Vec::new();
        for (b, t) in bound {
            args.push(if t == DataType::Unknown { self.coerce(b, &t, &DataType::Text, false)? } else { self.coerce_to_text(b, &t)? });
        }
        let _ = arr_ty;
        args.push(arr);
        Ok((BExpr::Func { func: ScalarFunc::Text(func), args, ty: DataType::Text }, DataType::Text))
    }

    /// Build a resolved call from the pg_proc row: inline a SQL-language
    /// function's body, or dispatch an internal one by prosrc through the
    /// built-in table (fmgr). None leaves the call to the remaining
    /// hand-written builders.
    fn call_builtin(
        &mut self,
        display: &str,
        oids: &[u32],
        m: &pgcat::parse_func::FuncMatch,
        declared: &[u32],
        expected: u32,
        bound: &mut Vec<Typed>,
    ) -> PgResult<Option<Typed>> {
        let proc = m.proc;
        let builtin = if proc.lang == 'i' { crate::fmgr::lookup(proc.src) } else { None };
        if proc.lang == 's' && proc.sql_body.is_none() {
            return Err(func_not_implemented(display, oids, m));
        }
        if proc.lang != 's' && builtin.is_none() {
            return Ok(None);
        }
        let Some(ret) = DataType::from_oid(expected) else { return Err(func_not_implemented(display, oids, m)) };
        // default arguments: the literals of proargdefaults, typed as their
        // parameters
        let mut args: Vec<Typed> = std::mem::take(bound);
        for lit in &m.argdefaults {
            args.push(match lit {
                Some(s) => (BExpr::Const(Datum::Text(s.to_string())), DataType::Unknown),
                None => (BExpr::Const(Datum::Null), DataType::Unknown),
            });
        }
        // make_fn_arguments(): coerce to the declared types (polymorphic and
        // "any" parameters keep the argument's type)
        let mode = builtin.map(|b| b.args).unwrap_or(crate::fmgr::ArgMode::Declared);
        let lits = std::mem::take(&mut self.arg_lits);
        let mut out: Vec<Typed> = Vec::new();
        for (i, (b, t)) in args.into_iter().enumerate() {
            let d = declared.get(i).copied().unwrap_or(0);
            if mode == crate::fmgr::ArgMode::Text {
                let b = if t == DataType::Unknown { self.coerce(b, &t, &DataType::Text, false)? } else { self.coerce_to_text(b, &t)? };
                out.push((b, DataType::Text));
                continue;
            }
            if pgcat::parse_coerce::is_polymorphic_type(d) || d == pgcat::ANYOID {
                // an unknown literal for an "any" parameter is passed as text
                if t == DataType::Unknown && d == pgcat::ANYOID {
                    out.push((self.coerce(b, &t, &DataType::Text, false)?, DataType::Text));
                } else {
                    out.push((b, t));
                }
                continue;
            }
            match DataType::from_oid(d) {
                None => return Err(func_not_implemented(display, oids, m)),
                Some(want) if want.oid() != t.oid() => {
                    let want = if let DataType::Char(_) = want { DataType::Text } else { want };
                    let lit = lits.get(i).copied().flatten();
                    out.push((self.coerce(b, &t, &want, false).map_err(|e| if is_input_error(&e) { errpos(e, lit) } else { e })?, want));
                }
                Some(_) => out.push((b, t)),
            }
        }
        if proc.lang == 's' {
            let args_const = out.iter().all(|(b, _)| matches!(b, BExpr::Const(_)));
            // inline_function(): substitute the arguments into the body
            let body = crate::parser::parse_expr(proc.sql_body.unwrap())?;
            self.inline_args.push(out);
            // locations in the body refer to the function's text
            let r = self.bind_expr(&body).map_err(|mut e| {
                e.position = None;
                e
            });
            self.inline_args.pop();
            let (e, t) = r?;
            let e = if t.oid() != ret.oid() { self.coerce(e, &t, &ret, false)? } else { e };
            // eval_const_expressions(): an immutable function of constants
            // is run as a function (evaluate_function), not inlined, so its
            // errors name it
            let e = if proc.volatile == 'i' && args_const {
                BExpr::Context { expr: Box::new(e), context: format!("SQL function \"{}\" statement 1", proc.name) }
            } else {
                e
            };
            return Ok(Some((e, ret)));
        }
        let args = out.into_iter().map(|(b, _)| b).collect();
        let e = match builtin.unwrap().func {
            crate::fmgr::Impl::Scalar(func) => BExpr::Func { func, args, ty: ret.clone() },
            crate::fmgr::Impl::Cat(func) => BExpr::Cat { func, args, ty: ret.clone() },
        };
        Ok(Some((e, ret)))
    }

    /// The hand-written builders for the scalar functions rustyelephant
    /// implements (to be replaced by prosrc dispatch).
    fn bind_scalar_func(&mut self, name: &str, display: &str, mut bound: Vec<Typed>) -> PgResult<Typed> {
        use ScalarFunc as F;

        if let Some(r) = self.bind_datetime_func(name, &mut bound).map_err(|e| {
            if display != name { PgError { message: e.message.replace(&format!("function {name}("), &format!("function {display}(")), ..e } } else { e }
        })? {
            return Ok(r);
        }
        let types: Vec<DataType> = bound.iter().map(|(_, t)| t.clone()).collect();

        // pg_typeof is resolved at parse time
        if name == "pg_typeof" && bound.len() == 1 {
            // a regtype: the type without its modifier, as format_type(oid, NULL) prints it
            let oid = types[0].oid();
            let t = crate::syscat::format_type(oid, None);
            let ty = DataType::Reg(crate::types::RegKind::Type);
            return Ok((BExpr::Const(Datum::Reg(oid, Some(std::sync::Arc::from(t.as_str())))), ty));
        }

        // (function, argument types (None = any), variadic last, result type)
        let sig: Option<(F, Vec<DataType>, DataType)> = match (name, bound.len()) {
            // SQLValueFunctions of the grammar (CURRENT_USER, CURRENT_CATALOG, ...)
            ("current_user" | "session_user" | "user" | "current_role", 0) => Some((F::CurrentUser, vec![], DataType::Name)),
            ("current_catalog", 0) => Some((F::CurrentDatabase, vec![], DataType::Name)),
            ("coalesce" | "greatest" | "least", n) if n >= 1 => {
                let t = select_common_type(&types, &name.to_uppercase())?;
                let f = match name {
                    "coalesce" => F::Coalesce,
                    "greatest" => F::Greatest,
                    _ => F::Least,
                };
                Some((f, vec![t.clone(); n], t))
            }
            ("nullif", 2) => {
                let t = select_common_type(&types, "NULLIF")?;
                Some((F::NullIf, vec![t.clone(), t.clone()], t))
            }
            _ => None,
        };
        let Some((func, arg_types, ty)) = sig else {
            return Err(func_not_exist(name, &types));
        };
        let mut out = Vec::new();
        for ((b, t), want) in bound.into_iter().zip(arg_types.iter()) {
            let implicit_ok = can_coerce(&t, want, false)
                // concat() and friends accept "any"
                || matches!(func, F::Concat | F::ConcatWs);
            if !implicit_ok {
                return Err(func_not_exist(name, &types));
            }
            if matches!(func, F::Concat | F::ConcatWs) {
                out.push(self.coerce_to_text(b, &t)?);
            } else {
                out.push(self.coerce(b, &t, want, false)?);
            }
        }
        Ok((BExpr::Func { func, args: out, ty: ty.clone() }, ty))
    }

    /// Date/time functions; None if `name` is not one of them.
    /// The date/time SQLValueFunctions of the grammar (CURRENT_DATE,
    /// LOCALTIMESTAMP, ...); called date/time functions go through fmgr.
    fn bind_datetime_func(&mut self, name: &str, args: &mut Vec<Typed>) -> PgResult<Option<Typed>> {
        use DataType as T;
        use DtOp::*;
        if !args.is_empty() {
            return Ok(None);
        }
        let (f, ty) = match name {
            "current_timestamp" => (Now, T::TimestampTz(None)),
            "current_date" => (CurrentDate, T::Date),
            // current_time is time with time zone in PostgreSQL; plain time here
            "current_time" | "localtime" => (LocalTime, T::Time(None)),
            "localtimestamp" => (LocalTimestamp, T::Timestamp(None)),
            _ => return Ok(None),
        };
        Ok(Some((BExpr::Func { func: ScalarFunc::Dt(f), args: vec![], ty: ty.clone() }, ty)))
    }

    fn bind_agg(&mut self, name: &str, args: &[Expr], distinct: bool, filter: Option<&Expr>) -> PgResult<Typed> {
        self.bind_agg_ordered(name, args, distinct, filter, &[])
    }

    fn bind_agg_ordered(&mut self, name: &str, args: &[Expr], distinct: bool, filter: Option<&Expr>, order_by: &[ast::OrderItem]) -> PgResult<Typed> {
        match self.scope().mode {
            Mode::NoAgg(what) => {
                return pg_err!(code::GROUPING_ERROR, "aggregate functions are not allowed in {what}");
            }
            Mode::PostAgg => {}
        }
        // Arguments are evaluated below the Agg node; nested aggregates are an error.
        self.scope().mode = Mode::NoAgg("aggregate function calls");
        let saved_agg = self.scope().agg.take();
        let mut bound = Vec::new();
        let mut err = None;
        for a in args {
            if contains_agg(a) {
                err = Some(errpos(PgError::new(code::GROUPING_ERROR, "aggregate function calls cannot be nested"), first_agg_location(a)));
                break;
            }
            match self.bind_expr(a) {
                Ok(b) => bound.push(b),
                Err(e) => {
                    err = Some(e);
                    break;
                }
            }
        }
        let mut order = Vec::new();
        if err.is_none() {
            for o in order_by {
                if contains_agg(&o.expr) {
                    err = Some(errpos(PgError::new(code::GROUPING_ERROR, "aggregate function calls cannot be nested"), first_agg_location(&o.expr)));
                    break;
                }
                match self.bind_expr(&o.expr) {
                    Ok((e, _)) => order.push(SortKey { expr: e, desc: o.desc, nulls_first: o.nulls_first.unwrap_or(o.desc) }),
                    Err(e) => {
                        err = Some(e);
                        break;
                    }
                }
            }
        }
        if err.is_none() && distinct && !order_by.is_empty() {
            // ORDER BY expressions of a DISTINCT aggregate must be among its arguments
            for o in order_by {
                if !args.contains(&o.expr) {
                    err = Some(PgError::new(code::INVALID_COLUMN_REFERENCE, "in an aggregate with DISTINCT, ORDER BY expressions must appear in argument list"));
                }
            }
        }
        let mut filter_b = None;
        if err.is_none()
            && let Some(f) = filter {
                if contains_agg(f) {
                    err = Some(PgError::new(code::GROUPING_ERROR, "aggregate functions are not allowed in FILTER"));
                } else {
                    match self.bind_bool(f, "FILTER") {
                        Ok(b) => filter_b = Some(b),
                        Err(e) => err = Some(e),
                    }
                }
            }
        self.scope().agg = saved_agg;
        self.scope().mode = Mode::PostAgg;
        if let Some(e) = err {
            return Err(e);
        }
        let types: Vec<DataType> = bound.iter().map(|(_, t)| t.clone()).collect();
        // func_get_detail(): the pg_aggregate entry decides the argument and
        // result types (count(*) is count())
        use pgcat::parse_func::{FuncDetail, func_get_detail, func_lookup_error};
        let qualified = name.to_string();
        let oids: Vec<u32> = types.iter().map(|t| t.oid()).collect();
        let m = match func_get_detail(&qualified, &oids, false, true, true)? {
            FuncDetail::Found(m) if m.proc.kind == 'a' => m,
            d @ (FuncDetail::NotFound { .. } | FuncDetail::Multiple) => return Err(func_lookup_error(&qualified, &oids, &d)),
            _ => return Err(func_not_exist(&qualified, &types)),
        };
        let mut declared = m.true_typeids.clone();
        let expected = pgcat::parse_coerce::enforce_generic_type_consistency(&oids, &mut declared, m.proc.ret, false)?;
        let not_impl = || func_not_implemented(&qualified, &oids, &m);
        let Some(result_type) = DataType::from_oid(expected) else { return Err(not_impl()) };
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
        // nodeAgg.c runs the pg_aggregate transition and final functions
        let Some(def) = crate::node_agg::agg_def(m.proc.oid, &want)? else { return Err(not_impl()) };
        let result_type = match (&result_type, want.first()) {
            // min/max(char(n)) keep the typmod, as the argument does
            (DataType::Char(_), Some(w @ DataType::Char(_))) => w.clone(),
            _ => result_type,
        };
        let mut out = Vec::new();
        for ((b, t), w) in bound.into_iter().zip(want.iter()) {
            out.push(self.coerce(b, &t, w, false)?);
        }
        let spec = AggSpec {
            def,
            args: out,
            distinct,
            filter: filter_b,
            order,
            arg_type: want.first().cloned().unwrap_or(DataType::Int8),
            result_type: result_type.clone(),
        };
        let ctx = self.scope().agg.as_mut().unwrap();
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
}

// ----------------------------------------------------------------------
// helpers
// ----------------------------------------------------------------------

fn table_entry(t: &Table, alias: Option<&str>, offset: usize) -> RangeEntry {
    RangeEntry {
        alias: alias.unwrap_or(&t.name).to_string(),
        table_oid: Some(t.oid),
        cols: t
            .columns
            .iter()
            .enumerate()
            .map(|(i, c)| ScopeCol { name: c.name.clone(), ty: c.ty.clone(), hidden: false, attnum: Some(i as i16 + 1) })
            .collect(),
        offset,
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

fn shift_entries(mut ents: Vec<RangeEntry>, by: usize) -> Vec<RangeEntry> {
    for e in ents.iter_mut() {
        e.offset += by;
    }
    ents
}

fn check_duplicate_aliases(a: &[RangeEntry], b: &[RangeEntry]) -> PgResult<()> {
    for x in a {
        if !x.alias.is_empty() && b.iter().any(|y| y.alias == x.alias) {
            return pg_err!("42712", "table name \"{}\" specified more than once", x.alias);
        }
    }
    Ok(())
}

fn find_in_entries(entries: &[RangeEntry], name: &str) -> PgResult<Option<(usize, DataType)>> {
    let mut found: Option<(usize, DataType)> = None;
    for e in entries {
        for (i, c) in e.cols.iter().enumerate() {
            if c.name == name && !c.hidden {
                if found.is_some() {
                    return pg_err!(code::AMBIGUOUS_COLUMN, "column reference \"{name}\" is ambiguous");
                }
                found = Some((e.offset + i, c.ty.clone()));
            }
        }
    }
    Ok(found)
}

/// parser_errposition(): attach a 0-based character location as the
/// error cursor, unless the error already has one
pub fn errpos(mut e: PgError, loc: Option<usize>) -> PgError {
    if e.position.is_none() {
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
    if s.set_op.is_some() {
        return None;
    }
    let mut k = 0;
    for t in &s.targets {
        match t {
            SelectItem::Star(_) => return None,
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
fn first_agg_location(e: &Expr) -> Option<usize> {
    let mut found = None;
    walk_expr(e, &mut |x| {
        if found.is_none()
            && let Expr::Func { name, loc, .. } = x
            && is_aggregate(name)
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
    matches!(e.sqlstate, "22P02" | "22007" | "22008" | "22003" | "22015" | "22009") && !e.message.starts_with("numeric field overflow")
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
        .ok_or_else(|| PgError::new(code::FEATURE_NOT_SUPPORTED, format!("type {} is not implemented yet", crate::syscat::format_type(oid, None))))
}

/// Is the name an aggregate (FUNCDETAIL_AGGREGATE)? Ordered-set and
/// hypothetical-set aggregates need WITHIN GROUP, which is not parsed.
pub fn is_aggregate(name: &str) -> bool {
    let name = name.strip_prefix("pg_catalog.").unwrap_or(name);
    let procs = pgcat::procs_named(name);
    !procs.is_empty() && procs.iter().all(|p| p.kind == 'a')
}

/// Does the expression contain an aggregate call at this query level?
pub fn contains_agg(e: &Expr) -> bool {
    let mut found = false;
    walk_expr(e, &mut |x| {
        if let Expr::Func { name, .. } = x
            && is_aggregate(name) {
                found = true;
            }
    });
    found
}

pub fn contains_sublink(e: &Expr) -> bool {
    let mut found = false;
    walk_expr(e, &mut |x| {
        if matches!(x, Expr::Exists { .. } | Expr::ScalarSubquery(..) | Expr::InSubquery { .. } | Expr::ArraySubquery(..) | Expr::AnyAllSubquery { .. }) {
            found = true;
        }
    });
    found
}

/// Visit an expression tree, not descending into subqueries.
fn walk_expr(e: &Expr, f: &mut dyn FnMut(&Expr)) {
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
        Expr::Subscript { expr, index } => {
            walk_expr(expr, f);
            walk_expr(index, f);
        }
        Expr::AnyAll { left, right, .. } => {
            walk_expr(left, f);
            walk_expr(right, f);
        }
        Expr::AnyAllSubquery { left, .. } => walk_expr(left, f),
        Expr::Collate { expr, .. } => walk_expr(expr, f),
        _ => {}
    }
}

/// Does a bound expression reference the current input row?
fn refs_current_row(e: &BExpr) -> bool {
    match e {
        BExpr::Column(_) => true,
        BExpr::Const(_) | BExpr::Param(_) | BExpr::OuterColumn { .. } => false,
        BExpr::Context { expr, .. } => refs_current_row(expr),
        BExpr::Arith { left, right, .. }
        | BExpr::Cmp { left, right, .. }
        | BExpr::IsDistinct { left, right, .. }
        | BExpr::Concat(left, right)
        | BExpr::And(left, right)
        | BExpr::Or(left, right)
        | BExpr::Like { expr: left, pattern: right, .. } => refs_current_row(left) || refs_current_row(right),
        BExpr::Neg { expr, .. } | BExpr::Not(expr) | BExpr::IsNull { expr, .. } | BExpr::IsBool { expr, .. } | BExpr::Cast { expr, .. } => {
            refs_current_row(expr)
        }
        BExpr::InList { expr, list, .. } => refs_current_row(expr) || list.iter().any(refs_current_row),
        BExpr::Case { whens, else_expr } => {
            whens.iter().any(|(a, b)| refs_current_row(a) || refs_current_row(b)) || else_expr.as_ref().is_some_and(|x| refs_current_row(x))
        }
        BExpr::Func { args, .. } | BExpr::Cat { args, .. } | BExpr::ArrayCons { items: args, .. } | BExpr::SrfCall { args, .. } => args.iter().any(refs_current_row),
        BExpr::Subscript { expr: left, index: right }
        | BExpr::ScalarArrayOp { left, right, .. }
        | BExpr::Regex { expr: left, pattern: right, .. } => refs_current_row(left) || refs_current_row(right),
        BExpr::SubLink { .. } => true,
    }
}

/// FigureColname(): the output column name for an unnamed target.
fn figure_colname(e: &Expr) -> String {
    let (name, _) = figure_colname_internal(e);
    name.unwrap_or_else(|| "?column?".into())
}

/// Returns (name, strength): 2 = from a column/function name, 1 = from a
/// type or keyword, 0 = nothing useful (FigureColnameInternal()).
fn figure_colname_internal(e: &Expr) -> (Option<String>, u8) {
    match e {
        Expr::ColumnRef(parts, _) => (parts.last().cloned(), 2),
        Expr::Func { name, .. } => (Some(name.strip_prefix("pg_catalog.").unwrap_or(name).to_string()), 2),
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
        Expr::Exists { .. } => (Some("exists".into()), 2),
        Expr::ScalarSubquery(q, _) => match q.targets.first() {
            Some(SelectItem::Expr { alias: Some(a), .. }) => (Some(a.clone()), 2),
            Some(SelectItem::Expr { expr, .. }) => {
                let (n, s) = figure_colname_internal(expr);
                (n, s.max(if s > 0 { 2 } else { 0 }))
            }
            _ => (None, 0),
        },
        Expr::Literal(Literal::Bool(_), _) => (Some("bool".into()), 1),
        Expr::Array(_, _) | Expr::ArraySubquery(..) => (Some("array".into()), 2),
        Expr::Subscript { expr, .. } | Expr::Collate { expr, .. } => figure_colname_internal(expr),
        _ => (None, 0),
    }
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
    if let Some(crate::fmgr::Builtin { func: crate::fmgr::Impl::Scalar(f @ (ScalarFunc::Int(_) | ScalarFunc::Text(_) | ScalarFunc::Regexp(_))), .. }) =
        crate::fmgr::lookup(r.src)
    {
        return Some(OpImpl::Builtin(f));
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
        "array_cat" => return Some(OpImpl::Array(crate::syscat::CatFunc::ArrayCat)),
        "array_append" => return Some(OpImpl::Array(crate::syscat::CatFunc::ArrayAppend)),
        "array_prepend" => return Some(OpImpl::Array(crate::syscat::CatFunc::ArrayPrepend)),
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

fn plan_refs_outer(p: &Plan, depth: usize) -> bool {
    let e = |x: &BExpr| expr_refs_outer(x, depth);
    match p {
        Plan::Result | Plan::SeqScan { .. } | Plan::Values { .. } => false,
        Plan::FunctionScan { args, .. } => args.iter().any(e),
        Plan::SubqueryScan { query } => plan_refs_outer(&query.plan, depth),
        Plan::NestLoop { left, right, qual, .. } => {
            plan_refs_outer(left, depth) || plan_refs_outer(right, depth) || qual.as_ref().is_some_and(e)
        }
        Plan::Filter { input, qual } => plan_refs_outer(input, depth) || e(qual),
        Plan::Agg { input, group_keys, aggs } => {
            plan_refs_outer(input, depth)
                || group_keys.iter().any(e)
                || aggs.iter().any(|a| a.args.iter().any(e) || a.filter.as_ref().is_some_and(e) || a.order.iter().any(|k| e(&k.expr)))
        }
        Plan::Project { input, exprs } => plan_refs_outer(input, depth) || exprs.iter().any(e),
        Plan::Unique { input, .. } | Plan::Trim { input, .. } => plan_refs_outer(input, depth),
        Plan::Sort { input, keys } => plan_refs_outer(input, depth) || keys.iter().any(|k| e(&k.expr)),
        Plan::Limit { input, limit, offset } => {
            plan_refs_outer(input, depth) || limit.as_ref().is_some_and(e) || offset.as_ref().is_some_and(e)
        }
        Plan::SetOp { left, right, .. } => plan_refs_outer(left, depth) || plan_refs_outer(right, depth),
        Plan::IndexScan { ranges, .. } => ranges.iter().any(|r| {
            r.prefix.iter().any(e)
                || r.lower.as_ref().is_some_and(|(x, _)| e(x))
                || r.upper.as_ref().is_some_and(|(x, _)| e(x))
        }),
        Plan::IndexNestLoop { left, keys, qual, .. } => {
            plan_refs_outer(left, depth) || keys.iter().any(e) || qual.as_ref().is_some_and(e)
        }
    }
}

fn expr_refs_outer(e: &BExpr, depth: usize) -> bool {
    let r = |x: &BExpr| expr_refs_outer(x, depth);
    match e {
        BExpr::OuterColumn { levels_up, .. } => *levels_up > depth,
        BExpr::Const(_) | BExpr::Param(_) | BExpr::Column(_) => false,
        BExpr::Context { expr, .. } => r(expr),
        BExpr::Arith { left, right, .. }
        | BExpr::Cmp { left, right, .. }
        | BExpr::IsDistinct { left, right, .. }
        | BExpr::Concat(left, right)
        | BExpr::And(left, right)
        | BExpr::Or(left, right)
        | BExpr::Like { expr: left, pattern: right, .. } => r(left) || r(right),
        BExpr::Neg { expr, .. } | BExpr::Not(expr) | BExpr::IsNull { expr, .. } | BExpr::IsBool { expr, .. } | BExpr::Cast { expr, .. } => r(expr),
        BExpr::InList { expr, list, .. } => r(expr) || list.iter().any(r),
        BExpr::Case { whens, else_expr } => whens.iter().any(|(a, b)| r(a) || r(b)) || else_expr.as_ref().is_some_and(|x| r(x)),
        BExpr::Func { args, .. } | BExpr::Cat { args, .. } | BExpr::ArrayCons { items: args, .. } | BExpr::SrfCall { args, .. } => args.iter().any(r),
        BExpr::Subscript { expr: left, index: right }
        | BExpr::ScalarArrayOp { left, right, .. }
        | BExpr::Regex { expr: left, pattern: right, .. } => r(left) || r(right),
        BExpr::SubLink { plan, test, .. } => test.as_ref().is_some_and(|t| r(t)) || plan_refs_outer(&plan.plan, depth + 1),
    }
}

// ----------------------------------------------------------------------
// The binder as parse_expr.rs's ParseState, and ExecInitExpr(): the
// executor's expressions built from the parse-analysis nodes
// ----------------------------------------------------------------------

use crate::nodes::{BoolOp, BoolTestType, CoercionForm, MinMaxOp, Node, SvfOp, expr_type, expr_typmod};

impl crate::parse_expr::ParseState for Binder<'_> {
    fn column_ref(&mut self, parts: &[String]) -> PgResult<Node> {
        let (b, ty) = self.resolve_column(parts)?;
        Ok(match b {
            BExpr::Column(index) => Node::Var { index, levels_up: 0, ty },
            BExpr::OuterColumn { levels_up, index } => Node::Var { index, levels_up, ty },
            expr => Node::Bound { expr, ty },
        })
    }

    fn param_ref(&mut self, n: usize) -> PgResult<Node> {
        if n == 0 {
            return pg_err!(code::UNDEFINED_PARAMETER, "there is no parameter $0");
        }
        let i = n - 1;
        // inline_function(): $n of a SQL function body is the argument
        if let Some(args) = self.inline_args.last() {
            let (expr, ty) = args.get(i).cloned().ok_or_else(|| PgError::new(code::UNDEFINED_PARAMETER, format!("there is no parameter ${n}")))?;
            return Ok(Node::Bound { expr, ty });
        }
        if self.params.len() <= i {
            self.params.resize(i + 1, None);
        }
        let ty = self.params[i].clone().unwrap_or(DataType::Unknown);
        Ok(Node::Param { index: i, ty })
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
        crate::syscat::datum_in(self.catalog, self.session, s, ty)
    }

    fn fallback(&mut self, e: &Expr) -> PgResult<Node> {
        let (expr, ty) = self.bind_expr_node(e)?;
        Ok(Node::Bound { expr, ty })
    }

    /// In an aggregated query, a sub-expression that matches a GROUP BY
    /// key (or contains no column references at all) is computed below
    /// the Agg node and referenced by position.
    fn before_transform(&mut self, e: &Expr) -> Option<PgResult<Node>> {
        if self.scope().mode != Mode::PostAgg || contains_agg(e) || contains_sublink(e) || matches!(e, Expr::Literal(_, _)) {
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
            if !refs_current_row(&b) {
                return Some(Ok(Node::Bound { expr: b, ty }));
            }
        }
        None
    }
}

/// SearchSysCache(OPEROID)
fn oper_row(oid: u32) -> Option<&'static pgcat::PgOperator> {
    use std::collections::HashMap;
    use std::sync::OnceLock;
    static IDX: OnceLock<HashMap<u32, &'static pgcat::PgOperator>> = OnceLock::new();
    IDX.get_or_init(|| pgcat::data::OPERATORS.iter().map(|o| (o.oid, o)).collect()).get(&oid).copied()
}

impl Binder<'_> {
    /// The binder's type for a node's type and typmod
    fn node_type(n: &Node) -> PgResult<DataType> {
        if let Node::Var { ty, .. } | Node::Param { ty, .. } | Node::Bound { ty, .. } = n {
            return Ok(ty.clone());
        }
        let oid = expr_type(n);
        match DataType::from_oid(oid) {
            Some(t) => Ok(crate::syscat::apply_typmod(t, expr_typmod(n))),
            None => pg_err!(code::FEATURE_NOT_SUPPORTED, "type {} is not implemented yet", pgcat::format_type_be(oid)),
        }
    }

    /// ExecInitExpr(): the executor expression for a parse-analysis node
    fn exec_node(&mut self, n: Node) -> PgResult<Typed> {
        let ty = Self::node_type(&n)?;
        match n {
            Node::Const { value, .. } => Ok((BExpr::Const(value), ty)),
            Node::Var { index, levels_up: 0, .. } => Ok((BExpr::Column(index), ty)),
            Node::Var { index, levels_up, .. } => Ok((BExpr::OuterColumn { levels_up, index }, ty)),
            Node::Param { index, .. } => Ok((BExpr::Param(index), ty)),
            Node::Bound { expr, .. } => Ok((expr, ty)),
            Node::BoolExpr { op, args } => {
                let mut it = args.into_iter();
                let first = self.exec_node(it.next().expect("BoolExpr has arguments"))?.0;
                if op == BoolOp::Not {
                    return Ok((BExpr::Not(Box::new(first)), DataType::Bool));
                }
                let mut acc = first;
                for a in it {
                    let b = self.exec_node(a)?.0;
                    acc = if op == BoolOp::And { BExpr::And(Box::new(acc), Box::new(b)) } else { BExpr::Or(Box::new(acc), Box::new(b)) };
                }
                Ok((acc, DataType::Bool))
            }
            Node::NullTest { arg, is_null } => {
                let (b, _) = self.exec_node(*arg)?;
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
                let (l, r) = self.exec_cmp_operands(opno, args)?;
                Ok((BExpr::IsDistinct { left: Box::new(l), right: Box::new(r), negated: false }, DataType::Bool))
            }
            Node::NullIfExpr { opno, args, .. } => {
                // NULLIF(a, b): CASE WHEN a = b THEN NULL ELSE a END, with the
                // result in a's own type
                let first = self.exec_node(args[0].clone())?.0;
                let (l, r) = self.exec_cmp_operands(opno, args)?;
                let cond = BExpr::Cmp { op: CmpOp::Eq, left: Box::new(l), right: Box::new(r) };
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
            Node::RelabelType { arg, format, .. } => {
                let (b, from) = self.exec_node(*arg)?;
                if from == ty || (from.oid() == ty.oid() && !matches!(ty, DataType::Varchar(Some(_)) | DataType::Char(_) | DataType::Numeric(Some(_)))) {
                    return Ok((b, ty));
                }
                self.exec_cast(b, from, ty, format == CoercionForm::ExplicitCast)
            }
            Node::CollateExpr { arg, .. } => {
                // one byte-order collation: COLLATE changes nothing
                let (b, t) = self.exec_node(*arg)?;
                if t == DataType::Unknown {
                    return Ok((self.coerce(b, &t, &DataType::Text, false)?, DataType::Text));
                }
                Ok((b, t))
            }
            Node::ArrayExpr { elem_ty, elements, multidims, .. } => {
                if multidims {
                    return pg_err!(code::FEATURE_NOT_SUPPORTED, "multidimensional arrays are not implemented yet");
                }
                let elem = match DataType::from_oid(elem_ty) {
                    Some(DataType::Unknown) | None if elem_ty == pgcat::UNKNOWNOID => DataType::Text,
                    Some(t) => t,
                    None => return pg_err!(code::FEATURE_NOT_SUPPORTED, "type {} is not implemented yet", pgcat::format_type_be(elem_ty)),
                };
                let mut items = Vec::new();
                for e in elements {
                    items.push(self.exec_node(e)?.0);
                }
                let ty = DataType::Array(Box::new(elem.clone()));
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
            Node::SqlValueFunction { op, .. } => {
                use DataType as T;
                let (f, ty) = match op {
                    SvfOp::CurrentTimestamp => (ScalarFunc::Dt(DtOp::Now), T::TimestampTz(None)),
                    SvfOp::CurrentDate => (ScalarFunc::Dt(DtOp::CurrentDate), T::Date),
                    // current_time is time with time zone in PostgreSQL; plain time here
                    SvfOp::CurrentTime | SvfOp::Localtime => (ScalarFunc::Dt(DtOp::LocalTime), T::Time(None)),
                    SvfOp::Localtimestamp => (ScalarFunc::Dt(DtOp::LocalTimestamp), T::Timestamp(None)),
                    SvfOp::CurrentRole | SvfOp::CurrentUser | SvfOp::User | SvfOp::SessionUser => (ScalarFunc::CurrentUser, T::Name),
                    SvfOp::CurrentCatalog => (ScalarFunc::CurrentDatabase, T::Name),
                    SvfOp::CurrentSchema => (ScalarFunc::CurrentSchema, T::Name),
                };
                Ok((BExpr::Func { func: f, args: vec![], ty: ty.clone() }, ty))
            }
            Node::FuncExpr { funcid, ret, variadic, args, format } => self.exec_func(funcid, ret, variadic, format, args, ty),
        }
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

    /// The operands of a comparison operator, coerced to the type the
    /// comparison runs in (DistinctExpr, NullIfExpr)
    fn exec_cmp_operands(&mut self, opno: u32, args: Vec<Node>) -> PgResult<(BExpr, BExpr)> {
        let (bool_oid, sig) = (pgcat::BOOLOID, args.iter().map(expr_type).collect::<Vec<_>>());
        let _ = sig;
        match self.exec_op(opno, bool_oid, args)? {
            (BExpr::Cmp { left, right, .. }, _) => Ok((*left, *right)),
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
        let (Some(tl), Some(tr), Some(OpImpl::Cmp(cmp))) = (
            Self::operand_type(&lt, Some(&rtype), ro.declared[0]),
            Self::operand_type(&rtype, Some(&lt), ro.declared[1]),
            op_impl(&ro),
        ) else {
            return Err(Self::op_not_implemented(&ro));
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
            let explicit = format == CoercionForm::ExplicitCast
                || format == CoercionForm::ExplicitCall
                || matches!(args.get(2), Some(Node::Const { value: Datum::Bool(true), .. }));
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
            return Ok((BExpr::Const(Datum::Reg(oid, Some(std::sync::Arc::from(t.as_str())))), ty));
        }
        let mut bound = Vec::new();
        let nargs = args.len();
        for a in args {
            bound.push(self.exec_node(a)?);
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
            self.inline_args.push(bound);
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
        let Some(builtin) = (if proc.lang == 'i' { crate::fmgr::lookup(proc.src) } else { None }) else {
            return Err(not_implemented(proc.name));
        };
        // an explicit VARIADIC array for a VARIADIC "any" function
        if variadic && proc.variadic == pgcat::ANYOID {
            use crate::adt::varlena::TextOp;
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
            crate::fmgr::Impl::Cat(func) => BExpr::Cat { func, args: out, ty: ty.clone() },
        };
        Ok((e, ty))
    }
}
