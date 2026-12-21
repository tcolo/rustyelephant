//! Parse analysis + planning: turns the raw parse tree into a typed plan.
//! Corresponds to src/backend/parser/analyze.c, parse_expr.c, parse_func.c,
//! parse_agg.c, parse_coerce.c, parse_clause.c and parse_target.c, with a
//! deliberately simple planner folded in (seq scans, nested loops, sort/hash-free
//! aggregation) until the real optimizer is ported.

use crate::ast::{self, Expr, FromItem, JoinKind, Literal, SelectItem, SelectStmt};
use crate::catalog::{Catalog, Table};
use crate::error::{PgError, PgResult, code};
use crate::pg_err;
use crate::datetime_ops::DtOp;
use crate::plan::*;
use crate::numeric::Numeric;
use crate::types::{DataType, Datum, can_coerce, cast_datum};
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
}

pub struct Binder<'a> {
    pub catalog: &'a Catalog,
    pub session: &'a SessionInfo,
    /// Resolved types of $1..$n (None = not yet known)
    pub params: Vec<Option<DataType>>,
    scopes: Vec<Scope>,
}

type Typed = (BExpr, DataType);

impl<'a> Binder<'a> {
    pub fn new(catalog: &'a Catalog, session: &'a SessionInfo, param_hints: &[Option<DataType>]) -> Self {
        Binder { catalog, session, params: param_hints.to_vec(), scopes: vec![Scope::new()] }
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
        self.coerce_bool(b, &t, what)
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
        if let Expr::Literal(Literal::Integer(n)) = g {
            let n: usize = n.parse().unwrap_or(0);
            return match targets.get(n.wrapping_sub(1)) {
                Some(SelectItem::Expr { expr, .. }) => Ok(expr.clone()),
                _ => pg_err!(code::INVALID_COLUMN_REFERENCE, "GROUP BY position {n} is not in select list"),
            };
        }
        if let Expr::ColumnRef(parts) = g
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
        if let Expr::Literal(Literal::Integer(n)) = &o.expr {
            let n: usize = n.parse().unwrap_or(0);
            if n == 0 || n > cols.len() {
                return pg_err!(code::INVALID_COLUMN_REFERENCE, "ORDER BY position {n} is not in select list");
            }
            return Ok(n - 1);
        }
        if let Expr::ColumnRef(parts) = &o.expr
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
            return pg_err!(code::SYNTAX_ERROR, "each {opname} query must have the same number of columns");
        }
        let mut types = Vec::new();
        for (l, r) in left.columns.iter().zip(&right.columns) {
            types.push(select_common_type(&[l.ty.clone(), r.ty.clone()], opname)?);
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
                let e = if let Expr::Literal(Literal::Integer(n)) = &o.expr {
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
                        let cref = Expr::ColumnRef(vec![ent.alias.clone(), c.name.clone()]);
                        let (e, ty) = if ent.alias.is_empty() || ent.alias.starts_with('*') {
                            self.bind_expr(&Expr::ColumnRef(vec![c.name.clone()]))?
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
                if let Expr::Func { name, args, star: false, distinct: false, filter: None, order_by } = expr {
                    let n = name.strip_prefix("pg_catalog.").unwrap_or(name);
                    if order_by.is_empty() && matches!(n, "generate_series" | "unnest" | "generate_subscripts" | "pg_partition_ancestors") {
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
        if let Expr::ColumnRef(parts) = e {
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
            FromItem::Table { name, alias, col_aliases } => {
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
                if name.contains('.') {
                    return pg_err!(code::UNDEFINED_TABLE, "relation \"{name}\" does not exist");
                }
                let t = self.lookup_table(name)?;
                let width = t.columns.len();
                let mut ent = table_entry(t, alias.as_deref(), 0);
                apply_col_aliases(&mut ent, col_aliases)?;
                Ok((Plan::SeqScan { table: name.clone() }, vec![ent], width))
            }
            FromItem::Function { name, args, alias, col_aliases, ordinality } => {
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
                    self.bind_srf(name, b)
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

    fn bind_expr(&mut self, e: &Expr) -> PgResult<Typed> {
        // In an aggregated query, a sub-expression that matches a GROUP BY
        // key (or contains no column references at all) is computed below
        // the Agg node and referenced by position.
        if self.scope().mode == Mode::PostAgg && !contains_agg(e) && !contains_sublink(e) && !matches!(e, Expr::Literal(_)) {
            self.scope().mode = Mode::NoAgg("GROUP BY");
            let pre = self.bind_expr(e);
            self.scope().mode = Mode::PostAgg;
            if let Ok((b, ty)) = pre {
                let keys = &self.scopes.last().unwrap().agg.as_ref().unwrap().group_exprs;
                if let Some(i) = keys.iter().position(|k| k == &b) {
                    return Ok((BExpr::Column(i), ty));
                }
                if !refs_current_row(&b) {
                    return Ok((b, ty));
                }
            }
        }
        match e {
            Expr::Literal(l) => Ok(bind_literal(l)),
            Expr::ColumnRef(parts) => self.resolve_column(parts),
            Expr::Param(n) => {
                if *n == 0 {
                    return pg_err!(code::UNDEFINED_PARAMETER, "there is no parameter $0");
                }
                let i = n - 1;
                if self.params.len() <= i {
                    self.params.resize(i + 1, None);
                }
                let ty = self.params[i].clone().unwrap_or(DataType::Unknown);
                Ok((BExpr::Param(i), ty))
            }
            Expr::Default => pg_err!(code::SYNTAX_ERROR, "DEFAULT is not allowed in this context"),
            Expr::UnaryOp { op, expr } => {
                let (b, t) = self.bind_expr(expr)?;
                match op.as_str() {
                    "not" => Ok((BExpr::Not(Box::new(self.coerce_bool(b, &t, "NOT")?)), DataType::Bool)),
                    _ => self.make_op(op, None, (b, t)),
                }
            }
            Expr::BinaryOp { op, left, right } => self.bind_binary(op, left, right),
            Expr::IsNull { expr, negated } => {
                let (b, _) = self.bind_expr(expr)?;
                Ok((BExpr::IsNull { expr: Box::new(b), negated: *negated }, DataType::Bool))
            }
            Expr::IsBool { expr, value, negated } => {
                let (b, t) = self.bind_expr(expr)?;
                let b = self.coerce_bool(b, &t, "IS TRUE")?;
                Ok((BExpr::IsBool { expr: Box::new(b), value: *value, negated: *negated }, DataType::Bool))
            }
            Expr::IsDistinctFrom { left, right, negated } => {
                let (l, lt) = self.bind_expr(left)?;
                let (r, rt) = self.bind_expr(right)?;
                let (l, r) = self.resolve_cmp(l, &lt, r, &rt, "=")?;
                Ok((BExpr::IsDistinct { left: Box::new(l), right: Box::new(r), negated: *negated }, DataType::Bool))
            }
            Expr::Between { expr, low, high, negated } => {
                // transformAExprBetween: a BETWEEN x AND y  =>  a >= x AND a <= y
                let ge = Expr::BinaryOp { op: ">=".into(), left: expr.clone(), right: low.clone() };
                let le = Expr::BinaryOp { op: "<=".into(), left: expr.clone(), right: high.clone() };
                let both = Expr::BinaryOp { op: "and".into(), left: Box::new(ge), right: Box::new(le) };
                let (b, _) = self.bind_expr(&both)?;
                Ok((if *negated { BExpr::Not(Box::new(b)) } else { b }, DataType::Bool))
            }
            Expr::InList { expr, list, negated } => {
                let mut bound = vec![self.bind_expr(expr)?];
                for x in list {
                    bound.push(self.bind_expr(x)?);
                }
                let types: Vec<DataType> = bound.iter().map(|(_, t)| t.clone()).collect();
                let common = select_common_type(&types, "IN")?;
                let mut casted = Vec::new();
                for (b, t) in bound {
                    casted.push(self.coerce(b, &t, &common, false)?);
                }
                let first = casted.remove(0);
                Ok((BExpr::InList { expr: Box::new(first), list: casted, negated: *negated }, DataType::Bool))
            }
            Expr::Like { expr, pattern, case_insensitive, negated } => {
                let (l, lt) = self.bind_expr(expr)?;
                let (r, rt) = self.bind_expr(pattern)?;
                // transformAExprOp on the operator the grammar makes of LIKE
                let opname = match (*case_insensitive, *negated) {
                    (false, false) => "~~",
                    (false, true) => "!~~",
                    (true, false) => "~~*",
                    (true, true) => "!~~*",
                };
                self.make_op(opname, Some((l, lt)), (r, rt))
            }
            Expr::Array(_) | Expr::ArraySubquery(_) | Expr::Subscript { .. } | Expr::AnyAll { .. } | Expr::AnyAllSubquery { .. } | Expr::Collate { .. } => {
                self.bind_array_expr(e)
            }
            Expr::Cast { expr, type_name } => {
                let to = type_name.resolve()?;
                if let (Expr::Array(items), Some(elem)) = (&**expr, to.elem_type()) {
                    if items.is_empty() {
                        return Ok((BExpr::Const(crate::types::ArrayVal::new(vec![], &elem)), to));
                    }
                }
                let (b, from) = self.bind_expr(expr)?;
                // literal 'xyz'::type is folded at parse time, like PG
                if let (BExpr::Const(Datum::Text(s)), DataType::Unknown) = (&b, &from) {
                    let d = if matches!(to, DataType::Varchar(Some(_)) | DataType::Char(_)) {
                        cast_datum(Datum::Text(s.clone()), &DataType::Text, &to, true)?
                    } else {
                        crate::syscat::datum_in(self.catalog, self.session, s, &to)?
                    };
                    return Ok((BExpr::Const(d), to));
                }
                if let (BExpr::Param(i), DataType::Unknown) = (&b, &from) {
                    if let DataType::Reg(_) = to {
                        // $1::regclass: the parameter arrives as a name; resolve it at run time
                        self.params[*i] = Some(DataType::Text);
                        return Ok((BExpr::Cast { expr: Box::new(BExpr::Param(*i)), from: DataType::Text, to: to.clone(), explicit: true }, to));
                    }
                    self.params[*i] = Some(to.clone());
                    return Ok((BExpr::Param(*i), to));
                }
                if b == BExpr::Const(Datum::Null) {
                    return Ok((BExpr::Const(Datum::Null), to));
                }
                if from == to {
                    return Ok((b, to));
                }
                // explicit casts: whatever pg_cast allows in COERCION_EXPLICIT
                if !crate::types::can_coerce_ctx(&from, &to, crate::pgcat::parse_coerce::CoercionContext::Explicit) {
                    return pg_err!(code::CANNOT_COERCE, "cannot cast type {} to {}", from.name(), to.name());
                }
                Ok((BExpr::Cast { expr: Box::new(b), from, to: to.clone(), explicit: true }, to))
            }
            Expr::Case { operand, whens, else_expr } => {
                let mut conds = Vec::new();
                let mut results = Vec::new();
                let op = match operand {
                    Some(o) => Some(self.bind_expr(o)?),
                    None => None,
                };
                for (w, r) in whens {
                    let c = match &op {
                        Some((ob, ot)) => {
                            let (wb, wt) = self.bind_expr(w)?;
                            let (l, r) = self.resolve_cmp(ob.clone(), ot, wb, &wt, "=")?;
                            BExpr::Cmp { op: CmpOp::Eq, left: Box::new(l), right: Box::new(r) }
                        }
                        None => self.bind_bool(w, "CASE/WHEN")?,
                    };
                    conds.push(c);
                    results.push(self.bind_expr(r)?);
                }
                let else_b = match else_expr {
                    Some(e) => Some(self.bind_expr(e)?),
                    None => None,
                };
                // transformCaseExpr(): the ELSE result (a NULL when absent) comes
                // first, as "the most significant type in determining preferred type"
                let mut types: Vec<DataType> = vec![else_b.as_ref().map(|(_, t)| t.clone()).unwrap_or(DataType::Unknown)];
                types.extend(results.iter().map(|(_, t)| t.clone()));
                let ty = select_common_type(&types, "CASE")?;
                let mut out = Vec::new();
                for (c, (r, rt)) in conds.into_iter().zip(results) {
                    out.push((c, self.coerce(r, &rt, &ty, false)?));
                }
                let else_expr = match else_b {
                    Some((e, t)) => Some(Box::new(self.coerce(e, &t, &ty, false)?)),
                    None => None,
                };
                Ok((BExpr::Case { whens: out, else_expr }, ty))
            }
            Expr::Func { name, args, star, distinct, filter, order_by } => {
                if !order_by.is_empty() {
                    let n = name.strip_prefix("pg_catalog.").unwrap_or(name);
                    let Some(agg) = agg_by_name(n, *star, args.len()) else {
                        return pg_err!(code::WRONG_OBJECT_TYPE, "ORDER BY specified, but {n} is not an aggregate function");
                    };
                    return self.bind_agg_ordered(agg, n, args, *distinct, filter.as_deref(), order_by);
                }
                self.bind_func(name, args, *star, *distinct, filter.as_deref())
            }
            Expr::Exists { query, negated } => {
                let q = self.bind_subquery(query)?;
                Ok((BExpr::SubLink { kind: SubLinkKind::Exists, plan: Box::new(q), test: None, negated: *negated }, DataType::Bool))
            }
            Expr::ScalarSubquery(query) => {
                let q = self.bind_subquery(query)?;
                if q.columns.len() != 1 {
                    return pg_err!(code::SYNTAX_ERROR, "subquery must return only one column");
                }
                let ty = q.columns[0].ty.clone();
                Ok((BExpr::SubLink { kind: SubLinkKind::Scalar, plan: Box::new(q), test: None, negated: false }, ty))
            }
            Expr::InSubquery { expr, query, negated } => {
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
        }
    }

    /// Set-returning functions allowed in FROM.
    fn bind_srf(&mut self, name: &str, mut b: Vec<Typed>) -> PgResult<(crate::syscat::Srf, Vec<BExpr>, DataType)> {
        use crate::syscat::Srf;
        let types: Vec<DataType> = b.iter().map(|x| x.1.clone()).collect();
        match (name, b.len()) {
            ("generate_series", 2 | 3) => {
                let common = select_common_type(&types[..2], "generate_series")?;
                if common.datetime_rank().is_some() {
                    if b.len() != 3 || !matches!(types[2], DataType::Interval | DataType::Unknown) {
                        return Err(func_not_exist("generate_series", &types));
                    }
                    let ty = if matches!(common, DataType::Date) { DataType::Timestamp(None) } else { base_type(&common) };
                    let step = b.pop().unwrap();
                    let mut out = Vec::new();
                    for (e, t) in b {
                        out.push(self.coerce(e, &t, &ty, false)?);
                    }
                    out.push(self.coerce(step.0, &step.1, &DataType::Interval, false)?);
                    return Ok((Srf::GenerateSeriesTs, out, ty));
                }
                let all = select_common_type(&types, "generate_series")?;
                let ty = match all {
                    DataType::Int2 | DataType::Int4 | DataType::Unknown | DataType::Text if types.iter().all(|t| t.is_integer() || *t == DataType::Unknown) => {
                        if types.iter().any(|t| *t == DataType::Int8) { DataType::Int8 } else { DataType::Int4 }
                    }
                    DataType::Int8 => DataType::Int8,
                    DataType::Numeric(_) => DataType::Numeric(None),
                    _ => return Err(func_not_exist("generate_series", &types)),
                };
                let mut out = Vec::new();
                for (e, t) in b {
                    out.push(self.coerce(e, &t, &ty, false)?);
                }
                Ok((Srf::GenerateSeries, out, ty))
            }
            ("unnest", 1) => {
                let ty = types[0].elem_type().ok_or_else(|| {
                    if types[0] == DataType::Unknown {
                        PgError::new(code::DATATYPE_MISMATCH, "could not determine polymorphic type because input has type unknown")
                    } else {
                        func_not_exist("unnest", &types)
                    }
                })?;
                Ok((Srf::Unnest, vec![b.remove(0).0], ty))
            }
            ("pg_partition_ancestors", 1) => {
                let (e, t) = b.remove(0);
                let reg = DataType::Reg(crate::types::RegKind::Class);
                Ok((Srf::PartitionAncestors, vec![self.coerce(e, &t, &reg, false)?], reg))
            }
            ("generate_subscripts", 2 | 3) => {
                if !types[0].is_array() {
                    return Err(func_not_exist("generate_subscripts", &types));
                }
                let mut out = vec![b.remove(0).0];
                let (d, dt) = b.remove(0);
                out.push(self.coerce(d, &dt, &DataType::Int4, false)?);
                if let Some((r, rt)) = b.pop() {
                    out.push(self.coerce(r, &rt, &DataType::Bool, false)?);
                }
                Ok((Srf::GenerateSubscripts, out, DataType::Int4))
            }
            _ => {
                if crate::syscat::cat_func(name).is_some() || agg_by_name(name, false, b.len()).is_some() {
                    pg_err!(code::FEATURE_NOT_SUPPORTED, "function {name} in FROM is not implemented yet")
                } else {
                    Err(func_not_exist(name, &types))
                }
            }
        }
    }

    /// Catalog and array functions (syscat::CatFunc).
    fn bind_cat_func(&mut self, name: &str, display: &str, mut bound: Vec<Typed>) -> PgResult<Option<Typed>> {
        use crate::syscat::CatFunc as C;
        let Some((func, params, optional, result)) = crate::syscat::cat_func(name) else { return Ok(None) };
        let types: Vec<DataType> = bound.iter().map(|x| x.1.clone()).collect();
        let n = bound.len();
        if !matches!(func, C::JsonBuildObject | C::JsonBuildArray) && (n > params.len() || n + optional < params.len()) {
            return Err(func_not_exist(display, &types));
        }
        if matches!(func, C::JsonBuildObject | C::JsonBuildArray) {
            // variadic "any": unknown literals become text
            let mut args = Vec::new();
            for (e, t) in bound {
                args.push(if t == DataType::Unknown { self.coerce(e, &t, &DataType::Text, false)? } else { e });
            }
            return Ok(Some((BExpr::Cat { func, args, ty: DataType::Json }, DataType::Json)));
        }
        if matches!(func, C::AlwaysTrue | C::AlwaysNull | C::Description) {
            let args = bound.into_iter().map(|x| x.0).collect();
            return Ok(Some((BExpr::Cat { func, args, ty: result.clone().unwrap() }, result.unwrap())));
        }
        // anyarray arguments fix the element type
        let mut arr_ty: Option<DataType> = None;
        for (i, p) in params.iter().enumerate().take(n) {
            if p.is_none() {
                let t = &types[i];
                let at = match t {
                    DataType::Int2Vector | DataType::OidVector => DataType::Array(Box::new(t.elem_type().unwrap())),
                    t if t.is_array() => t.clone(),
                    DataType::Unknown => continue,
                    _ => return Err(func_not_exist(display, &types)),
                };
                if arr_ty.is_none() {
                    arr_ty = Some(at);
                }
            }
        }
        if params.iter().take(n).any(|p| p.is_none()) && arr_ty.is_none() {
            return pg_err!(code::DATATYPE_MISMATCH, "could not determine polymorphic type because input has type unknown");
        }
        let mut args = Vec::new();
        for (i, (e, t)) in bound.drain(..).enumerate() {
            let want = match &params[i] {
                None => arr_ty.clone().unwrap(),
                Some(DataType::Unknown) => arr_ty.as_ref().and_then(|a| a.elem_type()).unwrap_or(DataType::Text),
                Some(p) => p.clone(),
            };
            if t != want && !(t == DataType::Unknown || can_coerce(&t, &want, false)) {
                return Err(func_not_exist(display, &types));
            }
            args.push(self.coerce(e, &t, &want, false)?);
        }
        let ty = result.unwrap_or_else(|| arr_ty.clone().unwrap_or(DataType::Text));
        Ok(Some((BExpr::Cat { func, args, ty: ty.clone() }, ty)))
    }

    fn bind_array_expr(&mut self, e: &Expr) -> PgResult<Typed> {
        match e {
            Expr::Array(items) => {
                if items.is_empty() {
                    return Err(PgError::new(code::INDETERMINATE_DATATYPE, "cannot determine type of empty array")
                        .with_hint("Explicitly cast to the desired type, for example ARRAY[]::integer[]."));
                }
                let mut bound = Vec::new();
                for x in items {
                    bound.push(self.bind_expr(x)?);
                }
                let types: Vec<DataType> = bound.iter().map(|x| x.1.clone()).collect();
                let elem = match select_common_type(&types, "ARRAY")? {
                    DataType::Unknown => DataType::Text,
                    t => t,
                };
                if elem.is_array() {
                    return pg_err!(code::FEATURE_NOT_SUPPORTED, "multidimensional arrays are not implemented yet");
                }
                let mut out = Vec::new();
                for (b, t) in bound {
                    out.push(self.coerce(b, &t, &elem, false)?);
                }
                let ty = DataType::Array(Box::new(elem.clone()));
                if out.iter().all(|x| matches!(x, BExpr::Const(_))) {
                    let vals = out.into_iter().map(|x| if let BExpr::Const(d) = x { d } else { unreachable!() }).collect();
                    return Ok((BExpr::Const(crate::types::ArrayVal::new(vals, &elem)), ty));
                }
                Ok((BExpr::ArrayCons { items: out, elem }, ty))
            }
            Expr::ArraySubquery(q) => {
                let bq = self.bind_subquery(q)?;
                if bq.columns.len() != 1 {
                    return pg_err!(code::SYNTAX_ERROR, "subquery must return only one column");
                }
                let elem = bq.columns[0].ty.clone();
                let elem = if elem == DataType::Unknown { DataType::Text } else { elem };
                Ok((BExpr::SubLink { kind: SubLinkKind::Array, plan: Box::new(bq), test: None, negated: false }, DataType::Array(Box::new(elem))))
            }
            Expr::Subscript { expr, index } => {
                let (b, t) = self.bind_expr(expr)?;
                let Some(elem) = t.elem_type() else {
                    return pg_err!(code::DATATYPE_MISMATCH, "cannot subscript type {} because it does not support subscripting", t.name());
                };
                let (i, it) = self.bind_expr(index)?;
                if !(it.is_integer() || it == DataType::Unknown) {
                    return pg_err!(code::DATATYPE_MISMATCH, "array subscript must have type integer");
                }
                let i = self.coerce(i, &it, &DataType::Int8, false)?;
                Ok((BExpr::Subscript { expr: Box::new(b), index: Box::new(i) }, elem))
            }
            Expr::AnyAll { op, left, right, all } => {
                let (l, lt) = self.bind_expr(left)?;
                let (r, rt) = self.bind_expr(right)?;
                self.make_scalar_array_op(op, (l, lt), (r, rt), *all)
            }
            Expr::AnyAllSubquery { op, left, query, all } => {
                let negated = match (op.as_str(), all) {
                    ("=", false) => false,
                    ("<>", true) => true,
                    _ => return pg_err!(code::FEATURE_NOT_SUPPORTED, "{op} {} (subquery) is not implemented yet", if *all { "ALL" } else { "ANY" }),
                };
                self.bind_expr(&Expr::InSubquery { expr: left.clone(), query: query.clone(), negated })
            }
            Expr::Collate { expr, collation } => {
                let (b, t) = self.bind_expr(expr)?;
                if !matches!(collation.as_str(), "default" | "C" | "POSIX" | "ucs_basic") {
                    return pg_err!(code::UNDEFINED_OBJECT, "collation \"{collation}\" for encoding \"UTF8\" does not exist");
                }
                if !(t.is_string() || t == DataType::Unknown) {
                    return pg_err!(code::DATATYPE_MISMATCH, "collations are not supported by type {}", t.name());
                }
                // one byte-order collation: COLLATE changes nothing
                if t == DataType::Unknown {
                    return Ok((self.coerce(b, &t, &DataType::Text, false)?, DataType::Text));
                }
                Ok((b, t))
            }
            _ => unreachable!(),
        }
    }

    fn bind_subquery(&mut self, s: &SelectStmt) -> PgResult<Query> {
        self.bind_select(s)
    }

    fn bind_binary(&mut self, op: &str, left: &Expr, right: &Expr) -> PgResult<Typed> {
        let (l, lt) = self.bind_expr(left)?;
        let (r, rt) = self.bind_expr(right)?;
        match op {
            "and" | "or" => {
                let what = if op == "and" { "AND" } else { "OR" };
                let l = self.coerce_bool(l, &lt, what)?;
                let r = self.coerce_bool(r, &rt, what)?;
                let e = if op == "and" { BExpr::And(Box::new(l), Box::new(r)) } else { BExpr::Or(Box::new(l), Box::new(r)) };
                Ok((e, DataType::Bool))
            }
            _ => self.make_op(op, Some((l, lt)), (r, rt)),
        }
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

    /// make_op(): an operator expression. `l` is None for a prefix operator.
    fn make_op(&mut self, opname: &str, l: Option<Typed>, r: Typed) -> PgResult<Typed> {
        let (r, rt) = r;
        let Some((l, lt)) = l else {
            let ro = self.lookup_op(opname, None, &rt)?;
            let Some(target) = Self::operand_type(&rt, None, ro.declared[0]) else { return Err(Self::op_not_implemented(&ro)) };
            let e = self.coerce(r, &rt, &target, false)?;
            return match op_impl(&ro) {
                Some(OpImpl::Neg) if target == DataType::Interval => {
                    Ok((BExpr::Func { func: ScalarFunc::Dt(DtOp::IntervalNeg), args: vec![e], ty: DataType::Interval }, DataType::Interval))
                }
                Some(OpImpl::Neg) if target.is_numeric() => Ok((BExpr::Neg { ty: target.clone(), expr: Box::new(e) }, target)),
                Some(OpImpl::Plus) if target.is_numeric() => Ok((e, target)),
                _ => Err(Self::op_not_implemented(&ro)),
            };
        };
        let ro = self.lookup_op(opname, Some(&lt), &rt)?;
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
                let l = self.coerce_to_text(l, &tl)?;
                let r = self.coerce_to_text(r, &tr)?;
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
            OpImpl::Neg | OpImpl::Plus => Err(Self::op_not_implemented(&ro)),
        }
    }

    /// make_scalar_array_op(): `l op ANY/ALL (array)`.
    fn make_scalar_array_op(&mut self, opname: &str, l: Typed, r: Typed, all: bool) -> PgResult<Typed> {
        let ((l, lt), (r, at)) = (l, r);
        let rtype = if at == DataType::Unknown {
            DataType::Unknown
        } else {
            match at.elem_type() {
                Some(e) => e,
                None => return pg_err!(code::WRONG_OBJECT_TYPE, "op ANY/ALL (array) requires array on right side"),
            }
        };
        let ro = self.lookup_op(opname, Some(&lt), &rtype)?;
        if ro.result != pgcat::BOOLOID {
            return pg_err!(code::WRONG_OBJECT_TYPE, "op ANY/ALL (array) requires operator to yield boolean");
        }
        let (Some(tl), Some(tr), Some(OpImpl::Cmp(cmp))) = (
            Self::operand_type(&lt, Some(&rtype), ro.declared[0]),
            Self::operand_type(&rtype, Some(&lt), ro.declared[1]),
            op_impl(&ro),
        ) else {
            return Err(Self::op_not_implemented(&ro));
        };
        let target = cmp_operand_type(&tl, &tr)?;
        let l = self.coerce(l, &lt, &target, false)?;
        let want = DataType::Array(Box::new(target));
        let r = self.coerce(r, &at, &want, false)?;
        Ok((BExpr::ScalarArrayOp { op: cmp, left: Box::new(l), right: Box::new(r), all }, DataType::Bool))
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
        if let Some(agg) = agg_by_name(name, star, args.len()) {
            return self.bind_agg(agg, name, args, distinct, filter);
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
        let mut bound = Vec::new();
        for a in args {
            bound.push(self.bind_expr(a)?);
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
        let m = match func_get_detail(display, &oids, unknown_const, true, true)? {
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
        let mut declared = m.true_typeids.clone();
        let expected = pgcat::parse_coerce::enforce_generic_type_consistency(&oids, &mut declared, m.proc.ret, false)?;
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

    /// The hand-written builders for the scalar functions rustyelephant
    /// implements (to be replaced by prosrc dispatch).
    fn bind_scalar_func(&mut self, name: &str, display: &str, mut bound: Vec<Typed>) -> PgResult<Typed> {
        use ScalarFunc as F;
        let text = DataType::Text;
        let int4 = DataType::Int4;
        let f8 = DataType::Float8;
        let num = DataType::Numeric(None);

        if crate::syscat::cat_func(name).is_some() {
            if let Some(r) = self.bind_cat_func(name, display, bound.clone())? {
                return Ok(r);
            }
        }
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
            ("lower", 1) => Some((F::Lower, vec![text.clone()], text.clone())),
            ("upper", 1) => Some((F::Upper, vec![text.clone()], text.clone())),
            ("initcap", 1) => Some((F::InitCap, vec![text.clone()], text.clone())),
            ("length" | "char_length" | "character_length", 1) => Some((F::Length, vec![text.clone()], int4.clone())),
            ("reverse", 1) => Some((F::Reverse, vec![text.clone()], text.clone())),
            ("md5", 1) => Some((F::Md5, vec![text.clone()], text.clone())),
            ("ascii", 1) => Some((F::Ascii, vec![text.clone()], int4.clone())),
            ("chr", 1) => Some((F::Chr, vec![int4.clone()], text.clone())),
            ("btrim", 1 | 2) => Some((F::Btrim, vec![text.clone(); bound.len()], text.clone())),
            ("ltrim", 1 | 2) => Some((F::Ltrim, vec![text.clone(); bound.len()], text.clone())),
            ("rtrim", 1 | 2) => Some((F::Rtrim, vec![text.clone(); bound.len()], text.clone())),
            ("substr" | "substring", 2) => Some((F::Substr, vec![text.clone(), int4.clone()], text.clone())),
            ("substr" | "substring", 3) => Some((F::Substr, vec![text.clone(), int4.clone(), int4.clone()], text.clone())),
            ("replace", 3) => Some((F::Replace, vec![text.clone(); 3], text.clone())),
            ("strpos", 2) => Some((F::Strpos, vec![text.clone(); 2], int4.clone())),
            ("left", 2) => Some((F::Left, vec![text.clone(), int4.clone()], text.clone())),
            ("right", 2) => Some((F::Right, vec![text.clone(), int4.clone()], text.clone())),
            ("repeat", 2) => Some((F::Repeat, vec![text.clone(), int4.clone()], text.clone())),
            ("lpad", 2) => Some((F::Lpad, vec![text.clone(), int4.clone()], text.clone())),
            ("lpad", 3) => Some((F::Lpad, vec![text.clone(), int4.clone(), text.clone()], text.clone())),
            ("rpad", 2) => Some((F::Rpad, vec![text.clone(), int4.clone()], text.clone())),
            ("rpad", 3) => Some((F::Rpad, vec![text.clone(), int4.clone(), text.clone()], text.clone())),
            ("split_part", 3) => Some((F::SplitPart, vec![text.clone(), text.clone(), int4.clone()], text.clone())),
            // numeric variants win for numeric input; float8 is preferred otherwise
            ("round" | "trunc" | "floor" | "ceil" | "ceiling" | "sign", 1) => {
                let t = if types[0].is_decimal() { num.clone() } else { f8.clone() };
                let f = match name {
                    "round" => F::Round,
                    "trunc" => F::Trunc,
                    "floor" => F::Floor,
                    "sign" => F::Sign,
                    _ => F::Ceil,
                };
                Some((f, vec![t.clone()], t))
            }
            ("round", 2) => Some((F::Round, vec![num.clone(), int4.clone()], num.clone())),
            ("trunc", 2) => Some((F::Trunc, vec![num.clone(), int4.clone()], num.clone())),
            ("sqrt", 1) => Some((F::Sqrt, vec![f8.clone()], f8.clone())),
            ("exp", 1) => Some((F::Exp, vec![f8.clone()], f8.clone())),
            ("ln", 1) => Some((F::Ln, vec![f8.clone()], f8.clone())),
            ("log" | "log10", 1) => Some((F::Log10, vec![f8.clone()], f8.clone())),
            ("power" | "pow", 2) => Some((F::Power, vec![f8.clone(), f8.clone()], f8.clone())),
            ("random", 0) => Some((F::Random, vec![], f8.clone())),
            ("pi", 0) => Some((F::Pi, vec![], f8.clone())),
            ("version", 0) => Some((F::Version, vec![], text.clone())),
            ("current_user" | "session_user" | "user", 0) => Some((F::CurrentUser, vec![], DataType::Name)),
            ("current_database" | "current_catalog", 0) => Some((F::CurrentDatabase, vec![], DataType::Name)),
            ("current_schema", 0) => Some((F::CurrentSchema, vec![], DataType::Name)),
            ("abs", 1) => {
                let t = if types[0] == DataType::Unknown { f8.clone() } else { types[0].clone() };
                if !t.is_numeric() {
                    return Err(func_not_exist(name, &types));
                }
                Some((F::Abs, vec![t.clone()], t))
            }
            ("mod", 2) => {
                let t = select_common_type(&types, "mod").map_err(|_| func_not_exist(name, &types))?;
                let t = if t == DataType::Unknown || t == DataType::Text { int4.clone() } else { t };
                if !t.is_integer() {
                    return Err(func_not_exist(name, &types));
                }
                Some((F::Mod, vec![t.clone(), t.clone()], t))
            }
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
            ("concat", n) if n >= 1 => Some((F::Concat, vec![DataType::Text; n], text.clone())),
            ("concat_ws", n) if n >= 2 => Some((F::ConcatWs, vec![DataType::Text; n], text.clone())),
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
    fn bind_datetime_func(&mut self, name: &str, args: &mut Vec<Typed>) -> PgResult<Option<Typed>> {
        use DataType as T;
        use DtOp::*;
        let types: Vec<DataType> = args.iter().map(|(_, t)| t.clone()).collect();
        let n = args.len();
        let kind = |t: &DataType| -> Option<u8> {
            Some(match t {
                T::Date => 0,
                T::Time(_) => 1,
                T::Timestamp(_) => 2,
                T::TimestampTz(_) | T::Unknown => 3,
                T::Interval => 4,
                _ => return None,
            })
        };
        let typed_kind = |t: &DataType| match t {
            T::Date => T::Date,
            T::Time(_) => T::Time(None),
            T::Timestamp(_) => T::Timestamp(None),
            T::Interval => T::Interval,
            _ => T::TimestampTz(None),
        };
        let ts = T::Timestamp(None);
        let tz = T::TimestampTz(None);
        let (f, want, ty): (DtOp, Vec<DataType>, DataType) = match (name, n) {
            ("now" | "transaction_timestamp", 0) | ("current_timestamp", 0) => (Now, vec![], tz.clone()),
            ("statement_timestamp", 0) => (StatementTimestamp, vec![], tz.clone()),
            ("clock_timestamp", 0) => (ClockTimestamp, vec![], tz.clone()),
            ("current_date", 0) => (CurrentDate, vec![], T::Date),
            // current_time is time with time zone in PostgreSQL; plain time here
            ("current_time" | "localtime", 0) => (LocalTime, vec![], T::Time(None)),
            ("localtimestamp", 0) => (LocalTimestamp, vec![], ts.clone()),
            ("extract" | "date_part", 2) => {
                let k = kind(&types[1]).ok_or_else(|| func_not_exist(name, &types))?;
                let op = if name == "extract" { Extract(k) } else { DatePart(k) };
                let ty = if name == "extract" { T::Numeric(None) } else { T::Float8 };
                (op, vec![T::Text, typed_kind(&types[1])], ty)
            }
            ("date_trunc", 2) => match kind(&types[1]) {
                Some(2) => (DateTrunc(2), vec![T::Text, ts.clone()], ts.clone()),
                Some(4) => (DateTrunc(4), vec![T::Text, T::Interval], T::Interval),
                Some(0 | 3) => (DateTrunc(3), vec![T::Text, tz.clone()], tz.clone()),
                _ => return Err(func_not_exist(name, &types)),
            },
            ("date_trunc", 3) => (DateTruncZone, vec![T::Text, tz.clone(), T::Text], tz.clone()),
            ("age", 1) => match kind(&types[0]) {
                Some(2 | 0) => (Age1, vec![ts.clone()], T::Interval),
                Some(3) => (AgeTz1, vec![tz.clone()], T::Interval),
                _ => return Err(func_not_exist(name, &types)),
            },
            ("age", 2) => {
                if matches!(types[0], T::TimestampTz(_)) || matches!(types[1], T::TimestampTz(_)) || (types[0] == T::Unknown && types[1] == T::Unknown) {
                    (AgeTz2, vec![tz.clone(), tz.clone()], T::Interval)
                } else {
                    (Age2, vec![ts.clone(), ts.clone()], T::Interval)
                }
            }
            ("make_date", 3) => (MakeDate, vec![T::Int4; 3], T::Date),
            ("make_time", 3) => (MakeTime, vec![T::Int4, T::Int4, T::Float8], T::Time(None)),
            ("make_timestamp", 6) => (MakeTimestamp, vec![T::Int4, T::Int4, T::Int4, T::Int4, T::Int4, T::Float8], ts.clone()),
            ("make_timestamptz", 6 | 7) => {
                let mut w = vec![T::Int4, T::Int4, T::Int4, T::Int4, T::Int4, T::Float8];
                if n == 7 {
                    w.push(T::Text);
                }
                (MakeTimestampTz, w, tz.clone())
            }
            ("make_interval", 0..=7) => {
                let w = [T::Int4, T::Int4, T::Int4, T::Int4, T::Int4, T::Int4, T::Float8];
                (MakeInterval, w[..n].to_vec(), T::Interval)
            }
            ("justify_days", 1) => (JustifyDays, vec![T::Interval], T::Interval),
            ("justify_hours", 1) => (JustifyHours, vec![T::Interval], T::Interval),
            ("justify_interval", 1) => (JustifyInterval, vec![T::Interval], T::Interval),
            ("isfinite", 1) => {
                let k = kind(&types[0]).ok_or_else(|| func_not_exist(name, &types))?;
                (IsFinite(k), vec![typed_kind(&types[0])], T::Bool)
            }
            ("timezone", 2) => {
                let interval_zone = types[0] == T::Interval;
                match (kind(&types[1]), interval_zone) {
                    (Some(2), false) => (AtTimeZone(0), vec![T::Text, ts.clone()], tz.clone()),
                    (Some(2), true) => (AtTimeZone(2), vec![T::Interval, ts.clone()], tz.clone()),
                    (Some(0 | 3), false) => (AtTimeZone(1), vec![T::Text, tz.clone()], ts.clone()),
                    (Some(0 | 3), true) => (AtTimeZone(3), vec![T::Interval, tz.clone()], ts.clone()),
                    _ => return Err(func_not_exist(name, &types)),
                }
            }
            ("to_char", 2) => match kind(&types[0]) {
                Some(2) => (ToChar(2), vec![ts.clone(), T::Text], T::Text),
                Some(0 | 3) if types[0] != T::Unknown => (ToChar(3), vec![tz.clone(), T::Text], T::Text),
                Some(4) => (ToChar(4), vec![T::Interval, T::Text], T::Text),
                _ => return Ok(None),
            },
            ("to_timestamp", 1) => (ToTimestampEpoch, vec![T::Float8], tz.clone()),
            ("to_timestamp", 2) => (ToTimestampFmt, vec![T::Text, T::Text], tz.clone()),
            ("to_date", 2) => (ToDate, vec![T::Text, T::Text], T::Date),
            _ => return Ok(None),
        };
        let mut out = Vec::new();
        for ((b, t), w) in std::mem::take(args).into_iter().zip(want.iter()) {
            if !can_coerce(&t, w, false) {
                return Err(func_not_exist(name, &types));
            }
            out.push(self.coerce(b, &t, w, false)?);
        }
        Ok(Some((BExpr::Func { func: ScalarFunc::Dt(f), args: out, ty: ty.clone() }, ty)))
    }

    fn bind_agg(&mut self, func: AggFunc, name: &str, args: &[Expr], distinct: bool, filter: Option<&Expr>) -> PgResult<Typed> {
        self.bind_agg_ordered(func, name, args, distinct, filter, &[])
    }

    fn bind_agg_ordered(&mut self, func: AggFunc, name: &str, args: &[Expr], distinct: bool, filter: Option<&Expr>, order_by: &[ast::OrderItem]) -> PgResult<Typed> {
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
                err = Some(PgError::new(code::GROUPING_ERROR, "aggregate function calls cannot be nested"));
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
                    err = Some(PgError::new(code::GROUPING_ERROR, "aggregate function calls cannot be nested"));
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
        let arg_type = types.first().cloned().unwrap_or(DataType::Int8);
        let (result_type, want): (DataType, Vec<DataType>) = match func {
            AggFunc::CountStar => (DataType::Int8, vec![]),
            AggFunc::Count => (DataType::Int8, vec![if arg_type == DataType::Unknown { DataType::Text } else { arg_type.clone() }]),
            // int2/int4 -> int8; int8/numeric -> numeric; float -> float8 (as in pg_aggregate)
            AggFunc::Sum => match &arg_type {
                DataType::Int2 | DataType::Int4 => (DataType::Int8, vec![arg_type.clone()]),
                DataType::Int8 | DataType::Numeric(_) => (DataType::Numeric(None), vec![arg_type.clone()]),
                DataType::Float4 | DataType::Float8 | DataType::Unknown => (DataType::Float8, vec![DataType::Float8]),
                DataType::Interval => (DataType::Interval, vec![DataType::Interval]),
                _ => return Err(func_not_exist(name, &types)),
            },
            AggFunc::Avg => match &arg_type {
                DataType::Interval => (DataType::Interval, vec![DataType::Interval]),
                t if t.is_integer() || t.is_decimal() => (DataType::Numeric(None), vec![arg_type.clone()]),
                DataType::Float4 | DataType::Float8 | DataType::Unknown => (DataType::Float8, vec![DataType::Float8]),
                _ => return Err(func_not_exist(name, &types)),
            },
            AggFunc::Min | AggFunc::Max => {
                let t = if arg_type == DataType::Unknown { DataType::Text } else { arg_type.clone() };
                (t.clone(), vec![t])
            }
            AggFunc::BoolAnd | AggFunc::BoolOr => {
                if !(arg_type == DataType::Bool || arg_type == DataType::Unknown) {
                    return Err(func_not_exist(name, &types));
                }
                (DataType::Bool, vec![DataType::Bool])
            }
            AggFunc::StringAgg => {
                if !types.iter().all(|t| t.is_string() || *t == DataType::Unknown) {
                    return Err(func_not_exist(name, &types));
                }
                (DataType::Text, vec![DataType::Text, DataType::Text])
            }
            AggFunc::ArrayAgg => {
                let t = match &arg_type {
                    DataType::Unknown => DataType::Text,
                    DataType::Int2Vector | DataType::OidVector => return pg_err!(code::FEATURE_NOT_SUPPORTED, "array_agg of arrays is not implemented yet"),
                    t if t.is_array() => return pg_err!(code::FEATURE_NOT_SUPPORTED, "array_agg of arrays is not implemented yet"),
                    t => t.clone(),
                };
                (DataType::Array(Box::new(t.clone())), vec![t])
            }
        };
        let mut out = Vec::new();
        for ((b, t), w) in bound.into_iter().zip(want.iter()) {
            out.push(self.coerce(b, &t, w, false)?);
        }
        let spec = AggSpec {
            func,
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
        Literal::Float(s) => (BExpr::Const(Datum::Numeric(Numeric::parse(s).unwrap_or_else(|_| Numeric::nan()))), DataType::Numeric(None)),
    }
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

fn agg_by_name(name: &str, star: bool, nargs: usize) -> Option<AggFunc> {
    Some(match (name, star, nargs) {
        ("count", true, _) => AggFunc::CountStar,
        ("count", false, 1) => AggFunc::Count,
        ("sum", false, 1) => AggFunc::Sum,
        ("avg", false, 1) => AggFunc::Avg,
        ("min", false, 1) => AggFunc::Min,
        ("max", false, 1) => AggFunc::Max,
        ("bool_and" | "every", false, 1) => AggFunc::BoolAnd,
        ("bool_or", false, 1) => AggFunc::BoolOr,
        ("string_agg", false, 2) => AggFunc::StringAgg,
        ("array_agg", false, 1) => AggFunc::ArrayAgg,
        _ => return None,
    })
}

fn is_agg_name(name: &str) -> bool {
    let name = name.strip_prefix("pg_catalog.").unwrap_or(name);
    matches!(name, "count" | "sum" | "avg" | "min" | "max" | "bool_and" | "bool_or" | "every" | "string_agg" | "array_agg")
}

/// Does the expression contain an aggregate call at this query level?
pub fn contains_agg(e: &Expr) -> bool {
    let mut found = false;
    walk_expr(e, &mut |x| {
        if let Expr::Func { name, .. } = x
            && is_agg_name(name) {
                found = true;
            }
    });
    found
}

pub fn contains_sublink(e: &Expr) -> bool {
    let mut found = false;
    walk_expr(e, &mut |x| {
        if matches!(x, Expr::Exists { .. } | Expr::ScalarSubquery(_) | Expr::InSubquery { .. } | Expr::ArraySubquery(_) | Expr::AnyAllSubquery { .. }) {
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
        Expr::Case { operand, whens, else_expr } => {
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
        Expr::Func { args, .. } | Expr::Array(args) => args.iter().for_each(|x| walk_expr(x, f)),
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
        Expr::ColumnRef(parts) => (parts.last().cloned(), 2),
        Expr::Func { name, .. } => (Some(name.strip_prefix("pg_catalog.").unwrap_or(name).to_string()), 2),
        Expr::Cast { expr, type_name } => {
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
        Expr::ScalarSubquery(q) => match q.targets.first() {
            Some(SelectItem::Expr { alias: Some(a), .. }) => (Some(a.clone()), 2),
            Some(SelectItem::Expr { expr, .. }) => {
                let (n, s) = figure_colname_internal(expr);
                (n, s.max(if s > 0 { 2 } else { 0 }))
            }
            _ => (None, 0),
        },
        Expr::Literal(Literal::Bool(_)) => (Some("bool".into()), 1),
        Expr::Array(_) | Expr::ArraySubquery(_) => (Some("array".into()), 2),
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
}

fn op_impl(r: &ResolvedOp) -> Option<OpImpl> {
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
