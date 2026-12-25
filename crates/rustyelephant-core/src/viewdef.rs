//! pg_get_viewdef(): a view's query analyzed into the shape of
//! PostgreSQL's Query tree (range table entries with their reference names,
//! the join tree, target list, sort and group clauses), with every
//! expression transformed by parse_expr.rs, then printed by
//! ruleutils.rs's port of get_query_def().
//!
//! The analysis covers SELECT with joins, subqueries in FROM and in
//! expressions, set-returning functions, grouping, aggregates, window
//! functions, VALUES, set operations, ORDER BY, LIMIT and OFFSET. Anything else
//! (WITH, ...) fails, and the caller falls back to the query text.
//!
//! Portions Copyright (c) 1996-2026, PostgreSQL Global Development Group
//! Portions Copyright (c) 1994, Regents of the University of California

use crate::analyze::SessionInfo;
use crate::ast::{self, Expr, FromItem, JoinKind, SelectItem, SelectStmt};
use crate::catalog::Catalog;
use crate::error::{code, PgError, PgResult};
use crate::nodes::{expr_type, Node};
use crate::parse_expr::{ParseState, Transformer};
use crate::pg_err;
use crate::types::{DataType, Datum};

/// A query level, as get_query_def() sees it
#[derive(Debug, Clone, Default)]
pub struct DQuery {
    /// output columns: expression and result name
    pub targets: Vec<(Node, String)>,
    /// None: no DISTINCT; Some(empty): DISTINCT; else DISTINCT ON
    pub distinct: Option<Vec<Node>>,
    pub from: Vec<DFrom>,
    /// it is no more than the VALUES in `from` (get_simple_values_rte())
    pub simple_values: bool,
    pub quals: Option<Node>,
    pub group: Vec<Node>,
    /// instead of `group`, if there are grouping sets
    pub group_sets: Vec<crate::grouping::Set<Node>>,
    pub group_distinct: bool,
    pub having: Option<Node>,
    /// expression, DESC, NULLS FIRST
    pub order: Vec<(Node, bool, bool)>,
    pub limit: Option<Node>,
    /// row locks: each table with the clause that applies
    pub locking: Vec<(String, ast::LockStrength, ast::WaitPolicy)>,
    pub offset: Option<Node>,
    pub setop: Option<DSetOp>,
    /// the windows of the query's window functions
    pub windows: Vec<DWindow>,
    /// the reference name and column name of each Var index
    pub names: Vec<(String, String)>,
    /// context.varprefix: Vars are qualified
    pub varprefix: bool,
}

#[derive(Debug, Clone)]
pub struct DWindow {
    /// OVER name: a window of the WINDOW clause
    pub name: Option<String>,
    pub partition: Vec<Node>,
    pub order: Vec<(Node, bool, bool)>,
    pub frame: Option<ast::WindowFrame>,
    pub frame_nodes: Vec<Node>,
}

#[derive(Debug, Clone)]
pub enum DSetOp {
    Leaf(Box<DQuery>),
    Op { op: ast::SetOp, all: bool, left: Box<DSetOp>, right: Box<DSetOp> },
}

#[derive(Debug, Clone)]
pub enum DFrom {
    /// a relation; `alias` when the reference name differs from it
    Rel { name: String, only: bool, alias: Option<String>, col_aliases: Vec<String> },
    Sub { query: Box<DQuery>, alias: String, col_aliases: Vec<String>, lateral: bool },
    Func { expr: Node, alias: Option<String>, col_aliases: Vec<String>, ordinality: bool, lateral: bool },
    Values { rows: Vec<Vec<Node>>, alias: String },
    Join { kind: JoinKind, left: Box<DFrom>, right: Box<DFrom>, quals: Option<Node>, using: Vec<String>, alias: Option<(String, Vec<String>)>, using_alias: Option<String> },
}

/// One query level of the analysis: its columns, as Var indexes
struct Level {
    /// (reference name, column name, type); "" for a join's merged columns
    cols: Vec<(String, String, DataType)>,
    windows: Vec<DWindow>,
    named_windows: Vec<ast::WindowSpec>,
    /// the row types of the relations, by reference name
    row_types: Vec<(String, u32)>,
}

pub struct Analyzer<'c> {
    cat: &'c Catalog,
    sess: &'c SessionInfo,
    levels: Vec<Level>,
    /// how deeply the query being analyzed is nested (any kind of subquery)
    depth: usize,
    /// sublink queries, referenced by index from Node::SubLink
    pub subs: Vec<DQuery>,
    /// functions in FROM whose whole row is their one value
    scalars: Vec<String>,
    /// column references resolved at the innermost level so far
    local_refs: usize,
    /// the function whose body this is
    args: Option<(crate::functions::FnArgs, Vec<DataType>)>,
}

fn unsupported(what: &str) -> PgError {
    PgError::new(code::FEATURE_NOT_SUPPORTED, format!("deparsing {what} is not implemented yet"))
}

impl<'c> Analyzer<'c> {
    pub fn new(cat: &'c Catalog, sess: &'c SessionInfo) -> Self {
        Analyzer { cat, sess, levels: Vec::new(), depth: 0, subs: Vec::new(), scalars: Vec::new(), local_refs: 0, args: None }
    }

    fn transform(&mut self, e: &Expr) -> PgResult<Node> {
        let mut t = Transformer { ps: self };
        t.transform_expr(e)
    }

    /// The columns of a relation named in FROM
    fn relation_columns(&self, name: &str) -> PgResult<Vec<(String, DataType)>> {
        if let Some(t) = self.cat.tables.get(name) {
            return Ok(t.columns.iter().map(|c| (c.name.clone(), c.ty.clone())).collect());
        }
        if let Some(v) = self.cat.views.get(name) {
            return Ok(v.columns.clone());
        }
        if self.cat.sequences.contains_key(name) {
            return Ok(vec![("last_value".into(), DataType::Int8), ("log_cnt".into(), DataType::Int8), ("is_called".into(), DataType::Bool)]);
        }
        if let Some(d) = crate::syscat::lookup(name) {
            return Ok(crate::syscat::columns(d).to_vec());
        }
        pg_err!(code::UNDEFINED_TABLE, "relation \"{}\" does not exist", crate::names::dotted(name))
    }

    /// One FROM item: its deparse form, its reference names' columns, and
    /// how many range table entries it makes
    fn from_item(&mut self, f: &FromItem, cols: &mut Vec<(String, String, DataType)>, rtes: &mut usize) -> PgResult<DFrom> {
        match f {
            FromItem::Table { name, alias, col_aliases, only, .. } => {
                *rtes += 1;
                let mut rc = self.relation_columns(name)?;
                for (c, a) in rc.iter_mut().zip(col_aliases) {
                    c.0 = a.clone();
                }
                let refname = alias.clone().unwrap_or_else(|| crate::names::bare(name).to_string());
                let oid = self.cat.tables.get(name).map(|t| t.oid).or_else(|| self.cat.views.get(name).map(|v| v.oid));
                if let (Some(oid), Some(l)) = (oid, self.levels.last_mut()) {
                    l.row_types.push((refname.clone(), crate::pgtype::row_type(oid)));
                }
                // set_relation_column_names(): print every column's name
                // when an alias renames any
                let real = self.relation_columns(name)?;
                let changed = rc.iter().zip(&real).any(|(a, r)| a.0 != r.0);
                let print: Vec<String> = if changed { rc.iter().map(|c| c.0.clone()).collect() } else { vec![] };
                let alias = if alias.is_some() || changed { Some(refname.clone()) } else { None };
                cols.extend(rc.into_iter().map(|(n, t)| (refname.clone(), n, t)));
                Ok(DFrom::Rel { name: name.clone(), only: *only, alias, col_aliases: print })
            }
            FromItem::Subquery { query, alias, col_aliases, lateral } => {
                *rtes += 1;
                // without LATERAL it sees only the enclosing queries
                let mut own = None;
                if let Some(l) = self.levels.last_mut() {
                    own = Some(std::mem::replace(&mut l.cols, if *lateral { cols.clone() } else { vec![] }));
                }
                let r = self.query(query, None);
                if let (Some(l), Some(own)) = (self.levels.last_mut(), own) {
                    l.cols = own;
                }
                let q = r?;
                let refname = if alias.is_empty() { "unnamed_subquery".to_string() } else { alias.clone() };
                let mut print = Vec::new();
                for (i, (_, n)) in q.targets.iter().enumerate() {
                    let name = col_aliases.get(i).cloned().unwrap_or_else(|| n.clone());
                    print.push(name.clone());
                    cols.push((refname.clone(), name, DataType::from_oid(expr_type(&q.targets[i].0)).unwrap_or(DataType::Unknown)));
                }
                if col_aliases.is_empty() {
                    print.clear();
                }
                Ok(DFrom::Sub { query: Box::new(q), alias: refname, col_aliases: print, lateral: *lateral })
            }
            FromItem::Function { name, args, alias, col_aliases, col_defs, ordinality, loc } => {
                use crate::adt::json::JsonSrf;
                if !col_defs.is_empty() {
                    return Err(unsupported("a column definition list"));
                }
                *rtes += 1;
                let call = Expr::Func { name: name.clone(), args: args.clone(), star: false, distinct: false, filter: None, order_by: vec![], sql_syntax: false, loc: *loc };
                // it sees the FROM items before it, inside a join too
                if let Some(l) = self.levels.last_mut() {
                    l.cols = cols.clone();
                }
                let refs = self.local_refs;
                let node = self.transform(&call)?;
                let lateral = self.local_refs > refs;
                let refname = alias.clone().unwrap_or_else(|| crate::names::bare(name).to_string());
                let ty = DataType::from_oid(expr_type(&node)).unwrap_or(DataType::Unknown);
                let named = |i: usize, n: &str| col_aliases.get(i).cloned().unwrap_or_else(|| n.to_string());
                let user = match &node {
                    Node::FuncExpr { funcid, args, .. } => self.cat.functions.get(funcid).map(|f| (f.clone(), args.iter().map(|a| DataType::from_oid(expr_type(a)).unwrap_or(DataType::Unknown)).collect::<Vec<_>>())),
                    _ => None,
                };
                let user = match user {
                    Some((f, types)) => Some(crate::functions::Call::new(self.cat, f, types)?),
                    None => None,
                };
                let system = match &node {
                    Node::FuncExpr { funcid, .. } => crate::sysfuncs::columns(*funcid),
                    _ => None,
                };
                let mut fcols: Vec<(String, DataType)> = match (JsonSrf::from_src(name), ty) {
                    _ if user.as_ref().is_some_and(|c| c.columns.is_some()) => user.iter().flat_map(|c| c.columns.clone().unwrap_or_default()).enumerate().map(|(i, (n, t))| (named(i, &n), t)).collect(),
                    (_, t) if user.as_ref().is_some_and(|c| c.value_name().is_some()) => vec![(named(0, user.as_ref().and_then(|c| c.value_name()).unwrap_or_default()), t)],
                    (Some(JsonSrf::Each { jsonb, text }), _) => JsonSrf::each_desc(jsonb, text).into_iter().enumerate().map(|(i, (n, t))| (named(i, &n), t)).collect(),
                    (_, DataType::Record) if system.is_some() => system.unwrap_or_default().iter().enumerate().map(|(i, (n, t))| (named(i, n), t.clone())).collect(),
                    (_, DataType::Record) => return Err(unsupported("a record-returning function in FROM")),
                    (Some(JsonSrf::ArrayElements { .. }), t) => vec![(named(0, "value"), t)],
                    (_, t) => vec![(named(0, &refname), t)],
                };
                if fcols.len() == 1 && !*ordinality {
                    self.scalars.push(refname.clone());
                }
                if *ordinality {
                    fcols.push((named(fcols.len(), "ordinality"), DataType::Int8));
                }
                // a function's column names are always printed
                let print: Vec<String> = fcols.iter().map(|c| c.0.clone()).collect();
                cols.extend(fcols.into_iter().map(|(n, t)| (refname.clone(), n, t)));
                Ok(DFrom::Func { expr: node, alias: Some(refname), col_aliases: print, ordinality: *ordinality, lateral })
            }
            FromItem::Join { kind, left, right, on, using, natural, alias, using_alias } => {
                *rtes += 1;
                let start = cols.len();
                let l = self.from_item(left, cols, rtes)?;
                let mid = cols.len();
                let r = self.from_item(right, cols, rtes)?;
                let using: Vec<String> = if *natural {
                    let rn: Vec<String> = cols[mid..].iter().map(|c| c.1.clone()).collect();
                    cols[start..mid].iter().map(|c| c.1.clone()).filter(|n| rn.contains(n)).collect()
                } else {
                    using.clone()
                };
                // the merged columns of USING come first, marked "\0"; they
                // print as the left input's column (the right's for RIGHT
                // JOIN), and unqualified for FULL JOIN
                let sides = cols.split_off(start);
                for u in &using {
                    let lc = sides[..mid - start].iter().find(|c| &c.1 == u);
                    let rc = sides[mid - start..].iter().find(|c| &c.1 == u);
                    let t = lc.map(|c| c.2.clone()).unwrap_or(DataType::Unknown);
                    let from = match kind {
                        JoinKind::Full => String::new(),
                        JoinKind::Right => rc.map(|c| c.0.trim_start_matches('\0').to_string()).unwrap_or_default(),
                        _ => lc.map(|c| c.0.trim_start_matches('\0').to_string()).unwrap_or_default(),
                    };
                    cols.push((format!("\0{from}"), u.clone(), t));
                }
                cols.extend(sides);
                let quals = match on {
                    Some(e) => {
                        self.levels.last_mut().unwrap().cols = cols.clone();
                        Some(self.transform(e)?)
                    }
                    None => None,
                };
                let kind = if *natural && using.is_empty() && *kind == JoinKind::Inner { JoinKind::Cross } else { *kind };
                if let Some(u) = using_alias {
                    let merged: Vec<_> = cols[start..start + using.len()].iter().map(|c| (format!("{u}\0"), c.1.clone(), c.2.clone())).collect();
                    cols.extend(merged);
                }
                let mut print = None;
                if let Some((name, given)) = alias {
                    // the join's own columns, once each; names that repeat
                    // get a number (set_join_column_names())
                    let all: Vec<_> = cols[start..].to_vec();
                    let mut own: Vec<(String, String, DataType)> = Vec::new();
                    let mut changed = !given.is_empty();
                    let shown: Vec<_> = all.iter().enumerate().filter(|(i, c)| !c.0.starts_with('\u{1}') && (c.0.starts_with('\0') || !c.0.ends_with('\0')) && (c.0.starts_with('\0') || !self.is_using_side(&all, *i))).map(|(_, c)| c.clone()).collect();
                    for (i, c) in shown.into_iter().enumerate() {
                        let was = given.get(i).unwrap_or(&c.1).clone();
                        let mut n = was.clone();
                        let mut k = 0;
                        while own.iter().any(|o| o.1 == n) {
                            k += 1;
                            n = format!("{was}_{k}");
                        }
                        changed |= n != c.1;
                        own.push((name.clone(), n, c.2));
                    }
                    // what is behind it keeps its place, out of sight
                    cols[start..].iter_mut().for_each(|c| c.0.insert(0, '\u{1}'));
                    print = Some((name.clone(), if changed { own.iter().map(|c| c.1.clone()).collect() } else { vec![] }));
                    cols.extend(own);
                }
                Ok(DFrom::Join { kind, left: Box::new(l), right: Box::new(r), quals, using, alias: print, using_alias: using_alias.clone() })
            }
        }
    }

    /// Analyze one SELECT. `names`: the result column names (the view's)
    pub fn query(&mut self, s: &SelectStmt, names: Option<&[String]>) -> PgResult<DQuery> {
        if s.with.is_some() {
            return Err(unsupported("WITH"));
        }
        if let Some((op, all, right)) = &s.set_op {
            let _ = (op, all, right);
            let mut body = s.clone();
            body.order_by = vec![];
            body.limit = None;
            body.offset = None;
            let tree = self.setop_leaf(&body, names)?;
            let lq = leftmost(&tree).clone();
            let mut q = DQuery { targets: lq.targets.clone(), names: lq.names.clone(), varprefix: lq.varprefix, ..Default::default() };
            q.setop = Some(tree);
            // ORDER BY of a set operation: by output column
            for o in &s.order_by {
                let idx = match &o.expr {
                    Expr::Literal(ast::Literal::Integer(n), _) => n.parse::<usize>().ok().filter(|n| *n >= 1).map(|n| n - 1),
                    Expr::ColumnRef(p, _) if p.len() == 1 => q.targets.iter().position(|t| t.1 == p[0]),
                    _ => None,
                };
                let Some(i) = idx.filter(|i| *i < q.targets.len()) else { return Err(unsupported("this ORDER BY of a set operation")) };
                q.order.push((q.targets[i].0.clone(), o.desc, o.nulls_first.unwrap_or(o.desc)));
            }
            self.levels.push(Level { cols: vec![], windows: vec![], named_windows: vec![], row_types: vec![] });
            let lim = s.limit.as_ref().map(|e| self.transform(e)).transpose();
            let off = s.offset.as_ref().map(|e| self.transform(e)).transpose();
            self.levels.pop();
            q.limit = lim?;
            q.offset = off?;
            return Ok(q);
        }
        let mut cols = Vec::new();
        let mut rtes = 0;
        let nested = self.depth > 0;
        self.levels.push(Level { cols: vec![], windows: vec![], named_windows: s.window.clone(), row_types: vec![] });
        self.depth += 1;
        let r = self.query_body(s, names, &mut cols, &mut rtes);
        self.depth -= 1;
        let lvl = self.levels.pop().unwrap();
        let mut q = r?;
        q.windows = lvl.windows;
        q.names = cols.iter().map(|c| (c.0.trim_matches(['\0', '\u{1}']).to_string(), c.1.clone())).collect();
        q.varprefix = nested || rtes != 1;
        Ok(q)
    }

    fn setop_leaf(&mut self, s: &SelectStmt, names: Option<&[String]>) -> PgResult<DSetOp> {
        if let Some((op, all, right)) = &s.set_op
            && s.order_by.is_empty()
            && s.limit.is_none()
            && s.offset.is_none()
        {
            // the parser's wrapper for a left side that is itself a set
            // operation: SELECT * FROM (left) "*SELECT*" op right
            let wrapped = match s.from.as_slice() {
                [FromItem::Subquery { query, alias, col_aliases, .. }]
                    if alias == "*SELECT*" && col_aliases.is_empty() && matches!(s.targets.as_slice(), [SelectItem::Star(None, _)]) && s.where_clause.is_none() && s.group_by.is_empty() && s.having.is_none() && s.distinct_on.is_empty() && !s.distinct =>
                {
                    Some(query.clone())
                }
                _ => None,
            };
            let l = match wrapped {
                Some(inner) => self.setop_leaf(&inner, names)?,
                None => {
                    let mut left = s.clone();
                    left.set_op = None;
                    self.setop_leaf(&left, names)?
                }
            };
            let r = self.setop_leaf(right, names)?;
            return Ok(DSetOp::Op { op: *op, all: *all, left: Box::new(l), right: Box::new(r) });
        }
        // a leaf: a query nested in the set operation's
        self.depth += 1;
        let q = self.query(s, names);
        self.depth -= 1;
        Ok(DSetOp::Leaf(Box::new(q?)))
    }

    fn query_body(&mut self, s: &SelectStmt, names: Option<&[String]>, cols: &mut Vec<(String, String, DataType)>, rtes: &mut usize) -> PgResult<DQuery> {
        let mut q = DQuery::default();
        for f in &s.from {
            let d = self.from_item(f, cols, rtes)?;
            self.levels.last_mut().unwrap().cols = cols.clone();
            q.from.push(d);
        }
        let values = s.one_row || !s.values.is_empty();
        if values {
            self.values_clause(s, names, cols, &mut q)?;
            *rtes += 1;
        }
        self.levels.last_mut().unwrap().cols = cols.clone();
        // the target list, with * expanded
        let mut k = 0;
        for t in s.targets.iter().filter(|_| !values) {
            match t {
                SelectItem::Star(qual, _) => {
                    // with USING joins, * shows each merged column once
                    let mut seen_merged: Vec<String> = Vec::new();
                    for (i, (rn, cn, ty)) in cols.iter().enumerate() {
                        if rn.starts_with('\u{1}') {
                            continue;
                        }
                        if let Some(qn) = qual {
                            if rn.trim_end_matches('\0') != qn {
                                continue;
                            }
                        } else if rn.starts_with('\0') {
                            seen_merged.push(cn.clone());
                        } else if seen_merged.contains(cn) && self.is_using_side(cols, i) {
                            continue;
                        }
                        let name = names.and_then(|n| n.get(k).cloned()).unwrap_or_else(|| cn.clone());
                        q.targets.push((Node::Var { index: i, levels_up: 0, ty: ty.clone() }, name));
                        k += 1;
                    }
                }
                SelectItem::Expr { expr, alias } => {
                    let mut n = self.transform(expr)?;
                    // resolveTargetListUnknowns(): unknown literals are text
                    if expr_type(&n) == crate::pgcat::UNKNOWNOID {
                        let mut t = Transformer { ps: self };
                        n = t.coerce_type(n, crate::pgcat::UNKNOWNOID, crate::pgcat::TEXTOID, -1, crate::pgcat::parse_coerce::CoercionContext::Implicit, crate::nodes::CoercionForm::ImplicitCast)?;
                    }
                    let name = names.and_then(|n| n.get(k).cloned()).or_else(|| alias.clone()).unwrap_or_else(|| crate::analyze::figure_colname(expr));
                    q.targets.push((n, name));
                    k += 1;
                }
            }
        }
        if !s.distinct_on.is_empty() {
            let mut v = Vec::new();
            for e in &s.distinct_on {
                v.push(self.sort_expr(e, &q.targets)?);
            }
            q.distinct = Some(v);
        } else if s.distinct {
            q.distinct = Some(vec![]);
        }
        if let Some(w) = &s.where_clause {
            q.quals = Some(self.transform(w)?);
        }
        q.group_distinct = s.group_distinct;
        let (items, sets) = crate::grouping::flatten(&s.group_by)?;
        for g in &items {
            let g = g.map(&mut |g: &Expr| self.group_expr(g, &q.targets))?;
            match g {
                crate::grouping::Set::Simple(mut one) if !sets => q.group.append(&mut one),
                g => q.group_sets.push(g),
            }
        }
        if let Some(h) = &s.having {
            q.having = Some(self.transform(h)?);
        }
        for o in &s.order_by {
            if o.using.is_some() {
                return Err(unsupported("ORDER BY ... USING"));
            }
            let n = self.sort_expr(&o.expr, &q.targets)?;
            q.order.push((n, o.desc, o.nulls_first.unwrap_or(o.desc)));
        }
        // applyLockingClause(): one for each table
        for l in &s.locking {
            fn names(f: &FromItem, out: &mut Vec<String>) {
                match f {
                    FromItem::Table { name, alias, .. } => out.push(alias.clone().unwrap_or_else(|| crate::names::bare(name).to_string())),
                    FromItem::Subquery { alias, .. } => out.push(if alias.is_empty() { "unnamed_subquery".into() } else { alias.clone() }),
                    FromItem::Function { .. } => {}
                    FromItem::Join { left, right, .. } => {
                        names(left, out);
                        names(right, out);
                    }
                }
            }
            let mut all = Vec::new();
            s.from.iter().for_each(|f| names(f, &mut all));
            for n in l.rels.iter().map(|r| r.0.clone()).chain(if l.rels.is_empty() { all } else { vec![] }) {
                match q.locking.iter_mut().find(|x| x.0 == n) {
                    Some(x) => (x.1, x.2) = (x.1.max(l.strength), x.2.max(l.wait)),
                    None => q.locking.push((n, l.strength, l.wait)),
                }
            }
        }
        if let Some(l) = &s.limit {
            q.limit = Some(self.transform(l)?);
        }
        if let Some(o) = &s.offset {
            q.offset = Some(self.transform(o)?);
        }
        Ok(q)
    }

    /// transformValuesClause()
    fn values_clause(&mut self, s: &SelectStmt, names: Option<&[String]>, cols: &mut Vec<(String, String, DataType)>, q: &mut DQuery) -> PgResult<()> {
        use crate::pgcat::{TEXTOID, UNKNOWNOID};
        let first: Vec<Expr> = s.targets.iter().filter_map(|t| if let SelectItem::Expr { expr, .. } = t { Some(expr.clone()) } else { None }).collect();
        let mut rows = Vec::new();
        for r in if s.one_row { std::slice::from_ref(&first) } else { &s.values } {
            rows.push(r.iter().map(|e| self.transform(e)).collect::<PgResult<Vec<Node>>>()?);
        }
        const ALIAS: &str = "*VALUES*";
        for i in 0..first.len() {
            let types: Vec<u32> = rows.iter().filter_map(|r| r.get(i)).map(expr_type).collect();
            let ty = match crate::pgcat::parse_coerce::select_common_type_from_oids(&types) {
                Ok(UNKNOWNOID) => TEXTOID,
                Ok(t) => t,
                Err(_) => return Err(unsupported("VALUES of several types")),
            };
            for n in rows.iter_mut().filter_map(|r| r.get_mut(i)) {
                let from = expr_type(n);
                if from != ty {
                    let mut t = Transformer { ps: &mut *self };
                    *n = t.coerce_type(n.clone(), from, ty, -1, crate::pgcat::parse_coerce::CoercionContext::Implicit, crate::nodes::CoercionForm::ImplicitCast)?;
                }
            }
            let ty = DataType::from_oid(ty).ok_or_else(|| unsupported("VALUES of this type"))?;
            let column = format!("column{}", i + 1);
            let name = names.and_then(|n| n.get(i).cloned()).unwrap_or_else(|| column.clone());
            q.targets.push((Node::Var { index: cols.len(), levels_up: 0, ty: ty.clone() }, name));
            cols.push((ALIAS.to_string(), column, ty));
        }
        q.simple_values = q.targets.iter().enumerate().all(|(i, t)| t.1 == format!("column{}", i + 1));
        q.from.push(DFrom::Values { rows, alias: ALIAS.to_string() });
        Ok(())
    }

    /// is column i a non-merged copy of a USING column (the side columns
    /// that * leaves out)?
    fn is_using_side(&self, cols: &[(String, String, DataType)], i: usize) -> bool {
        !cols[i].0.starts_with('\0') && cols.iter().any(|c| c.0.starts_with('\0') && c.1 == cols[i].1)
    }

    /// ORDER BY / DISTINCT ON item: an output column name or number, or
    /// an expression (findTargetlistEntrySQL92)
    fn sort_expr(&mut self, e: &Expr, targets: &[(Node, String)]) -> PgResult<Node> {
        match e {
            Expr::Literal(ast::Literal::Integer(n), _) => {
                let i: usize = n.parse().unwrap_or(0);
                if i >= 1 && i <= targets.len() {
                    return Ok(targets[i - 1].0.clone());
                }
                self.transform(e)
            }
            Expr::ColumnRef(p, _) if p.len() == 1 && targets.iter().filter(|t| t.1 == p[0]).count() == 1 => {
                Ok(targets.iter().find(|t| t.1 == p[0]).unwrap().0.clone())
            }
            _ => self.transform(e),
        }
    }

    /// GROUP BY item: an input column first, then an output column name,
    /// or a number
    fn group_expr(&mut self, e: &Expr, targets: &[(Node, String)]) -> PgResult<Node> {
        match e {
            Expr::Literal(ast::Literal::Integer(n), _) => {
                let i: usize = n.parse().unwrap_or(0);
                if i >= 1 && i <= targets.len() {
                    return Ok(targets[i - 1].0.clone());
                }
                self.transform(e)
            }
            Expr::ColumnRef(p, _) if p.len() == 1 => {
                let lvl = self.levels.last().unwrap();
                if lvl.cols.iter().any(|c| c.1 == p[0]) {
                    return self.transform(e);
                }
                match targets.iter().find(|t| t.1 == p[0]) {
                    Some(t) => Ok(t.0.clone()),
                    None => self.transform(e),
                }
            }
            _ => self.transform(e),
        }
    }

    fn window_def(&mut self, w: &ast::WindowSpec) -> PgResult<DWindow> {
        let mut partition = Vec::new();
        for e in &w.partition_by {
            partition.push(self.transform(e)?);
        }
        let mut order = Vec::new();
        for o in &w.order_by {
            order.push((self.transform(&o.expr)?, o.desc, o.nulls_first.unwrap_or(o.desc)));
        }
        let mut frame_nodes = Vec::new();
        if let Some(f) = &w.frame {
            for b in [&f.start, &f.end] {
                if let ast::FrameBound::Preceding(e) | ast::FrameBound::Following(e) = b {
                    frame_nodes.push(self.transform(e)?);
                }
            }
        }
        Ok(DWindow { name: None, partition, order, frame: w.frame.clone(), frame_nodes })
    }
}

/// The leftmost leaf of a set operation (its column names)
pub fn leftmost(s: &DSetOp) -> &DQuery {
    match s {
        DSetOp::Leaf(q) => q,
        DSetOp::Op { left, .. } => leftmost(left),
    }
}

/// The marker of a sublink's query: its index in `Analyzer::subs`
pub fn sublink_marker(id: usize, columns: Vec<crate::plan::OutputColumn>) -> crate::plan::Query {
    crate::plan::Query { plan: crate::plan::Plan::Values { rows: vec![vec![Datum::Int8(id as i64)]], rel: Default::default() }, columns }
}

pub fn sublink_id(q: &crate::plan::Query) -> Option<usize> {
    match &q.plan {
        crate::plan::Plan::Values { rows, .. } => match rows.first().and_then(|r| r.first()) {
            Some(Datum::Int8(i)) => Some(*i as usize),
            _ => None,
        },
        _ => None,
    }
}

impl ParseState for Analyzer<'_> {
    fn grouping(&mut self, args: &[Expr], _loc: Option<usize>) -> PgResult<Node> {
        Ok(Node::GroupingFunc { args: args.iter().map(|a| self.transform(a)).collect::<PgResult<_>>()?, set: None, masks: vec![] })
    }
    fn column_ref(&mut self, parts: &[String]) -> PgResult<Node> {
        let (qual, name) = match parts {
            [n] => (None, n.as_str()),
            [q, n] => (Some(q.as_str()), n.as_str()),
            [_, q, n] => (Some(q.as_str()), n.as_str()),
            _ => return Err(unsupported("this column reference")),
        };
        for (up, lvl) in self.levels.iter().rev().enumerate() {
            let found = match qual {
                // a merged USING column wins over the sides' copies
                None => lvl.cols.iter().position(|c| c.0.starts_with('\0') && c.1 == name).or_else(|| lvl.cols.iter().position(|c| c.1 == name && !c.0.starts_with('\u{1}'))),
                Some(q) => lvl.cols.iter().position(|c| c.0.trim_end_matches('\0') == q && c.1 == name),
            };
            // a relation's name (or name.*) is its whole row
            let rel = if name == "*" { qual } else if qual.is_none() { Some(name) } else { None };
            let whole = match rel {
                Some(r) if found.is_none() => lvl.cols.iter().position(|c| c.0.trim_end_matches('\0') == r).map(|i| (r, i)),
                _ => None,
            };
            if up == 0 && (found.is_some() || whole.is_some()) {
                self.local_refs += 1;
            }
            if let Some((r, i)) = whole {
                if self.scalars.iter().any(|s| s == r) {
                    return Ok(Node::Var { index: i, levels_up: up, ty: lvl.cols[i].2.clone() });
                }
                // no fields: ruleutils.rs prints it as name.*
                return Ok(Node::RowExpr { args: vec![], explicit: false, names: vec![r.to_string()], nullable: false, ty: lvl.row_types.iter().find(|t| t.0 == r).map_or(crate::pgcat::RECORDOID, |t| t.1), whole: None });
            }
            if let Some(mut i) = found {
                // the alias of USING: the merged column
                if lvl.cols[i].0.ends_with('\0') && !lvl.cols[i].0.starts_with('\0') {
                    i = (0..i).rev().find(|&j| lvl.cols[j].0.starts_with('\0') && lvl.cols[j].1 == name).unwrap_or(i);
                }
                return Ok(Node::Var { index: i, levels_up: up, ty: lvl.cols[i].2.clone() });
            }
        }
        if let Some((f, types)) = &self.args
            && let Some(i) = f.find(parts)
        {
            return Ok(Node::Param { index: i, ty: types[i].clone() });
        }
        pg_err!(code::UNDEFINED_COLUMN, "column \"{name}\" does not exist")
    }
    fn param_ref(&mut self, n: usize) -> PgResult<Node> {
        match self.args.as_ref().and_then(|a| a.1.get(n.wrapping_sub(1))) {
            Some(ty) => Ok(Node::Param { index: n - 1, ty: ty.clone() }),
            None => Err(unsupported("a parameter")),
        }
    }
    fn coerce_param(&mut self, _index: usize, _target: &DataType) -> PgResult<Node> {
        Err(unsupported("a parameter"))
    }
    fn input_literal(&mut self, s: &str, ty: &DataType) -> PgResult<Datum> {
        crate::syscat::datum_in(self.cat, self.sess, s, ty)
    }
    fn fallback(&mut self, _e: &Expr) -> PgResult<Node> {
        Err(unsupported("this expression"))
    }
    fn srf_as_funcexpr(&self) -> bool {
        true
    }
    fn subquery(&mut self, s: &SelectStmt) -> PgResult<crate::plan::Query> {
        let q = self.query(s, None)?;
        let columns = q
            .targets
            .iter()
            .map(|(n, name)| crate::plan::OutputColumn { name: name.clone(), ty: DataType::from_oid(expr_type(n)).unwrap_or(DataType::Unknown), table_oid: None, attnum: None })
            .collect();
        self.subs.push(q);
        Ok(sublink_marker(self.subs.len() - 1, columns))
    }
    fn begin_aggregate(&mut self) -> PgResult<()> {
        Ok(())
    }
    fn end_aggregate(&mut self) {}
    fn begin_window(&mut self) -> PgResult<()> {
        Ok(())
    }
    fn window_ref(&mut self, w: &ast::WindowSpec) -> PgResult<usize> {
        // OVER name: a window of the WINDOW clause, printed by name
        if w.partition_by.is_empty() && w.order_by.is_empty() && w.frame.is_none() && w.refname.is_none() && w.name.is_some() {
            let name = w.name.clone().unwrap();
            let def = self.levels.last().unwrap().named_windows.iter().find(|x| x.name.as_deref() == Some(name.as_str())).cloned();
            let Some(def) = def else { return Err(unsupported("this window reference")) };
            let mut d = self.window_def(&def)?;
            d.name = Some(name);
            let lvl = self.levels.last_mut().unwrap();
            lvl.windows.push(d);
            return Ok(lvl.windows.len() - 1);
        }
        if w.refname.is_some() {
            return Err(unsupported("a window based on another window"));
        }
        let d = self.window_def(w)?;
        let lvl = self.levels.last_mut().unwrap();
        lvl.windows.push(d);
        Ok(lvl.windows.len() - 1)
    }
}

/// pg_get_viewdef() of a view: the deparsed query, or (if the deparser
/// cannot handle it) the query as written, both ending with ';'
pub fn viewdef(cat: &Catalog, sess: &SessionInfo, v: &crate::catalog::View, pretty: bool) -> String {
    let names: Vec<String> = v.columns.iter().map(|c| c.0.clone()).collect();
    let mut a = Analyzer::new(cat, sess);
    match a.query(&v.query, Some(&names)) {
        Ok(q) => {
            let subs = std::mem::take(&mut a.subs);
            let mut s = crate::ruleutils::deparse_query(&q, subs, crate::ruleutils::pretty_flags(pretty), Some(&names));
            s.push(';');
            s
        }
        Err(e) => {
            if std::env::var_os("RE_DEBUG_VIEWDEF").is_some() {
                eprintln!("viewdef {}: {:?}", v.name, e);
            }
            format!(" {};", v.query_sql)
        }
    }
}

/// The default of a function's argument, deparsed
pub fn argument_default(_cat: &Catalog, _sess: &SessionInfo, d: &Expr, ty: u32) -> Option<String> {
    Some(crate::syscat::deparse_default(d, &DataType::from_oid(ty)?, false, true))
}

/// The WHEN condition of a trigger on a relation with these columns
pub fn trigger_condition(cat: &Catalog, sess: &SessionInfo, columns: &[(String, DataType)], e: &Expr, pretty: bool) -> String {
    let mut a = Analyzer::new(cat, sess);
    let cols: Vec<(String, String, DataType)> = ["old", "new"].iter().flat_map(|r| columns.iter().map(|(n, t)| (r.to_string(), n.clone(), t.clone()))).collect();
    let vars = cols.iter().map(|c| (c.0.clone(), c.1.clone())).collect();
    a.levels.push(Level { cols, windows: vec![], named_windows: vec![], row_types: vec![] });
    match a.transform(e) {
        Ok(n) => crate::ruleutils::deparse_condition(&n, vars, crate::ruleutils::pretty_flags(pretty)),
        Err(_) => e.to_sql(),
    }
}

/// A condition of a policy on a table with these columns. It knows the table
/// as `called`; as `name` it is printed
pub fn policy_condition(cat: &Catalog, sess: &SessionInfo, called: &str, name: &str, columns: &[(String, DataType)], e: &Expr, pretty: bool) -> Option<String> {
    let mut a = Analyzer::new(cat, sess);
    let cols: Vec<(String, String, DataType)> = columns.iter().map(|(n, t)| (called.to_string(), n.clone(), t.clone())).collect();
    let vars = columns.iter().map(|c| (name.to_string(), c.0.clone())).collect();
    let row_types = cat.tables.values().find(|t| crate::names::bare(&t.name) == name).map(|t| (called.to_string(), crate::pgtype::row_type(t.oid)));
    a.levels.push(Level { cols, windows: vec![], named_windows: vec![], row_types: row_types.into_iter().collect() });
    a.depth = 1;
    let n = a.transform(e).ok()?;
    Some(crate::ruleutils::deparse_with_subqueries(&n, vars, std::mem::take(&mut a.subs), crate::ruleutils::pretty_flags(pretty)))
}

fn body_analyzer<'c>(cat: &'c Catalog, sess: &'c SessionInfo, func: &str, args: &[(String, DataType)]) -> Analyzer<'c> {
    let mut a = Analyzer::new(cat, sess);
    let names = args.iter().map(|x| x.0.clone()).collect();
    a.args = Some((crate::functions::FnArgs { function: func.to_string(), names, scope: None }, args.iter().map(|x| x.1.clone()).collect()));
    a
}

/// RETURN's expression, deparsed; None if that is not possible yet
pub fn body_expression(cat: &Catalog, sess: &SessionInfo, func: &str, args: &[(String, DataType)], e: &Expr) -> Option<String> {
    let mut a = body_analyzer(cat, sess, func, args);
    let n = a.transform(e).ok()?;
    if !a.subs.is_empty() {
        return None;
    }
    let names = args.iter().map(|x| x.0.clone()).collect();
    Some(crate::ruleutils::with_param_names(func, names, || crate::ruleutils::deparse_expression(&n, crate::ruleutils::pretty_flags(false), false)))
}

/// A query of BEGIN ATOMIC, deparsed
pub fn body_query(cat: &Catalog, sess: &SessionInfo, func: &str, args: &[(String, DataType)], q: &SelectStmt) -> Option<String> {
    let mut a = body_analyzer(cat, sess, func, args);
    let mut d = a.query(q, None).ok()?;
    let subs = std::mem::take(&mut a.subs);
    let names = args.iter().map(|x| x.0.clone()).collect();
    Some(crate::ruleutils::with_param_names(func, names, || crate::ruleutils::deparse_body_query(&mut d, subs)))
}
