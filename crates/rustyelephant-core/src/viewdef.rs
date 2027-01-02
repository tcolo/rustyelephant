//! pg_get_viewdef(): a view's query analyzed into the shape of
//! PostgreSQL's Query tree (range table entries with their reference names,
//! the join tree, target list, sort and group clauses), with every
//! expression transformed by parse_expr.rs, then printed by
//! ruleutils.rs's port of get_query_def().
//!
//! The analysis covers SELECT with joins, subqueries in FROM and in
//! expressions, set-returning functions, grouping, aggregates, window
//! functions, VALUES, set operations, ORDER BY, LIMIT and OFFSET. Anything else
//! (data-modifying WITH, ...) fails, and the caller falls back to the query text.
//!
//! Portions Copyright (c) 1996-2026, PostgreSQL Global Development Group
//! Portions Copyright (c) 1994, Regents of the University of California

pub mod rules;
pub use rules::ruledef;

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
    /// which item with a name each is of, by their order in FROM
    pub item_of: Vec<Option<usize>>,
    /// the items inside a join that has an alias, which only the text shows
    pub covered: std::collections::HashSet<usize>,
    /// context.varprefix: Vars are qualified
    pub varprefix: bool,
    pub recursive: bool,
    pub ctes: Vec<DCte>,
    /// the types of the output columns, which those of a set operation's
    /// first query may not have
    pub types: Vec<u32>,
    /// it is no query, but NOTIFY: its text
    pub notify: Option<String>,
    /// it is an INSERT, UPDATE or DELETE
    pub change: Option<Box<rules::DChange>>,
}

/// CommonTableExpr
#[derive(Debug, Clone)]
pub struct DCte {
    pub name: String,
    pub col_aliases: Vec<String>,
    pub materialized: Option<bool>,
    pub query: DQuery,
    pub search: Option<ast::SearchClause>,
    /// with its two values
    pub cycle: Option<(ast::CycleClause, Node, Node)>,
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
    Rel { name: String, cte: bool, only: bool, alias: Option<String>, col_aliases: Vec<String> },
    Sub { query: Box<DQuery>, alias: String, col_aliases: Vec<String>, lateral: bool },
    /// `defs`: the column definition list; `more`: ROWS FROM(...)
    Func { expr: Node, alias: Option<String>, col_aliases: Vec<String>, ordinality: bool, lateral: bool, defs: Vec<Named>, more: Vec<(Node, Vec<Named>)> },
    Values { rows: Vec<Vec<Node>>, alias: String },
    Join { kind: JoinKind, left: Box<DFrom>, right: Box<DFrom>, quals: Option<Node>, using: Vec<String>, alias: Option<(String, Vec<String>)>, using_alias: Option<String> },
}

type Named = (String, DataType);

/// One query level of the analysis: its columns, as Var indexes
#[derive(Default)]
struct Level {
    /// (reference name, column name, type); "" for a join's merged columns
    cols: Vec<(String, String, DataType)>,
    windows: Vec<DWindow>,
    named_windows: Vec<ast::WindowSpec>,
    /// the row types of the relations, by reference name
    row_types: Vec<(String, u32)>,
    /// the columns that a merged column stands for, which can be one itself:
    /// * leaves them out
    hidden: std::collections::HashSet<usize>,
    /// see DQuery
    item_of: std::collections::BTreeMap<usize, usize>,
    items: usize,
    covered: std::collections::HashSet<usize>,
}

pub struct Analyzer<'c> {
    cat: &'c Catalog,
    sess: &'c SessionInfo,
    levels: Vec<Level>,
    /// the WITH queries in scope, with their columns
    ctes: Vec<(String, Vec<Named>)>,
    /// for a query of a set operation: literals keep the type unknown
    keep_unknown: bool,
    /// how deeply the query being analyzed is nested (any kind of subquery)
    depth: usize,
    /// sublink queries, referenced by index from Node::SubLink
    pub subs: Vec<DQuery>,
    /// functions in FROM whose whole row is their one value
    scalars: Vec<String>,
    /// column references resolved at the innermost level so far
    local_refs: usize,
    /// how many levels there are where a query of a rule is that OLD and NEW
    /// belong to
    rule_top: usize,
    /// the function whose body this is
    args: Option<(crate::functions::FnArgs, Vec<DataType>)>,
    /// in an INSERT of MERGE
    in_merge: bool,
}

fn unsupported(what: &str) -> PgError {
    PgError::new(code::FEATURE_NOT_SUPPORTED, format!("deparsing {what} is not implemented yet"))
}

impl<'c> Analyzer<'c> {
    pub fn new(cat: &'c Catalog, sess: &'c SessionInfo) -> Self {
        Analyzer { cat, sess, levels: Vec::new(), ctes: Vec::new(), keep_unknown: false, depth: 0, subs: Vec::new(), scalars: Vec::new(), local_refs: 0, rule_top: 0, args: None, in_merge: false }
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
        let start = cols.len();
        let first = self.levels.last().unwrap().items;
        let r = self.any_from_item(f, cols, rtes)?;
        let level = self.levels.last_mut().unwrap();
        let own = match f {
            FromItem::Join { alias: None, .. } => return Ok(r),
            FromItem::Join { .. } => {
                level.covered.extend(first..level.items);
                (start..cols.len()).find(|&i| !cols[i].0.starts_with('\u{1}')).unwrap_or(cols.len())
            }
            _ => start,
        };
        level.item_of.extend((own..cols.len()).map(|i| (i, level.items)));
        level.items += 1;
        Ok(r)
    }

    /// A function of FROM: the call, its columns and their definitions
    fn function_in_from(&mut self, name: &str, args: &[Expr], col_defs: &[(String, ast::TypeName, ast::Loc)], loc: ast::Loc, called: &str) -> PgResult<(Node, Vec<Named>, Vec<Named>)> {
        use crate::adt::json::JsonSrf;
        let call = Expr::Func { name: name.to_string(), args: args.to_vec(), star: false, distinct: false, filter: None, order_by: vec![], sql_syntax: false, within: false, loc };
        let node = self.transform(&call)?;
        let defs = col_defs.iter().map(|(n, t, _)| Ok((n.clone(), t.resolve()?))).collect::<PgResult<Vec<Named>>>()?;
        if !defs.is_empty() {
            return Ok((node, defs.clone(), defs));
        }
        let ty = DataType::from_oid(expr_type(&node)).unwrap_or(DataType::Unknown);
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
        let cols: Vec<Named> = match (JsonSrf::from_src(name), ty) {
            _ if user.as_ref().is_some_and(|c| c.columns.is_some()) => user.iter().flat_map(|c| c.columns.clone().unwrap_or_default()).collect(),
            (_, t) if user.as_ref().is_some_and(|c| c.value_name().is_some()) => vec![(user.as_ref().and_then(|c| c.value_name()).unwrap_or_default().to_string(), t)],
            (Some(JsonSrf::Each { jsonb, text }), _) => JsonSrf::each_desc(jsonb, text).into_iter().map(|(n, t)| (n.to_string(), t)).collect(),
            (_, DataType::Record) if system.is_some() => system.unwrap_or_default().iter().map(|(n, t)| (n.to_string(), t.clone())).collect(),
            (_, DataType::Record) => return Err(unsupported("a record-returning function in FROM")),
            (Some(JsonSrf::ArrayElements { .. }), t) => vec![("value".into(), t)],
            (_, t) => vec![(called.to_string(), t)],
        };
        Ok((node, cols, vec![]))
    }

    fn any_from_item(&mut self, f: &FromItem, cols: &mut Vec<(String, String, DataType)>, rtes: &mut usize) -> PgResult<DFrom> {
        match f {
            FromItem::Table { name, alias, col_aliases, only, .. } => {
                *rtes += 1;
                let of_with = self.ctes.iter().rfind(|c| c.0 == *name).map(|c| c.1.clone());
                let (cte, name) = (of_with.is_some(), if of_with.is_some() { name } else { crate::names::settle(name) });
                let real = match of_with {
                    Some(columns) => columns,
                    None => self.relation_columns(name)?,
                };
                let mut rc = real.clone();
                for (c, a) in rc.iter_mut().zip(col_aliases) {
                    c.0 = a.clone();
                }
                let refname = alias.clone().unwrap_or_else(|| crate::names::bare(name).to_string());
                let oid = self.cat.tables.get(name).map(|t| t.oid).or_else(|| self.cat.views.get(name).map(|v| v.oid)).filter(|_| !cte);
                if let (Some(oid), Some(l)) = (oid, self.levels.last_mut()) {
                    l.row_types.push((refname.clone(), crate::pgtype::row_type(oid)));
                }
                // set_relation_column_names(): print every column's name
                // when an alias renames any
                let changed = rc.iter().zip(&real).any(|(a, r)| a.0 != r.0) || cte && !col_aliases.is_empty();
                let print: Vec<String> = if changed { rc.iter().map(|c| c.0.clone()).collect() } else { vec![] };
                // (`t t(a, b)` with the names that t has: colrefs.rs wrote it when
                // they were others)
                let idle = !changed && !col_aliases.is_empty() && refname == crate::names::bare(name);
                let alias = if (alias.is_some() || changed) && !idle { Some(refname.clone()) } else { None };
                cols.extend(rc.into_iter().map(|(n, t)| (refname.clone(), n, t)));
                Ok(DFrom::Rel { name: name.to_string(), cte, only: *only, alias, col_aliases: print })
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
                    cols.push((refname.clone(), name, DataType::from_oid(q.types[i]).unwrap_or(DataType::Unknown)));
                }
                if col_aliases.is_empty() {
                    print.clear();
                }
                Ok(DFrom::Sub { query: Box::new(q), alias: refname, col_aliases: print, lateral: *lateral })
            }
            FromItem::JsonTable(t) => {
                *rtes += 1;
                if let Some(l) = self.levels.last_mut() {
                    l.cols = cols.clone();
                }
                let refs = self.local_refs;
                let n = crate::parse_expr::Transformer { ps: self }.transform_json_table(t)?;
                let lateral = t.lateral || self.local_refs > refs;
                let named = |i: usize, n: &str| t.col_aliases.get(i).cloned().unwrap_or_else(|| n.to_string());
                let fcols: Vec<(String, DataType)> = n.cols.iter().enumerate().map(|(i, (n, ty, _))| (named(i, n), ty.clone())).collect();
                let print = if t.col_aliases.is_empty() { vec![] } else { fcols.iter().map(|c| c.0.clone()).collect() };
                let refname = t.refname().to_string();
                cols.extend(fcols.into_iter().map(|(n, ty)| (refname.clone(), n, ty)));
                Ok(DFrom::Func { expr: Node::Json(Box::new(crate::sqljson::JsonNode::Table(n))), alias: t.alias.clone(), col_aliases: print, ordinality: false, lateral, defs: vec![], more: vec![] })
            }
            FromItem::Function { name, args, alias, col_aliases, col_defs, ordinality, loc, more } => {
                *rtes += 1;
                // it sees the FROM items before it, inside a join too
                if let Some(l) = self.levels.last_mut() {
                    l.cols = cols.clone();
                }
                let refs = self.local_refs;
                let refname = alias.clone().unwrap_or_else(|| crate::names::bare(name).to_string());
                let (expr, mut fcols, defs) = self.function_in_from(name, args, col_defs, *loc, if more.is_empty() { &refname } else { crate::names::bare(name) })?;
                let mut others = Vec::new();
                for f in more {
                    let (e, c, d) = self.function_in_from(&f.name, &f.args, &f.col_defs, f.loc, crate::names::bare(&f.name))?;
                    fcols.extend(c);
                    others.push((e, d));
                }
                let lateral = self.local_refs > refs;
                if fcols.len() == 1 && !*ordinality {
                    self.scalars.push(refname.clone());
                }
                if *ordinality {
                    fcols.push(("ordinality".into(), DataType::Int8));
                }
                fcols.iter_mut().zip(col_aliases).for_each(|(c, a)| c.0 = a.clone());
                // a function's column names are always printed
                let print: Vec<String> = fcols.iter().map(|c| c.0.clone()).collect();
                cols.extend(fcols.into_iter().map(|(n, t)| (refname.clone(), n, t)));
                Ok(DFrom::Func { expr, alias: Some(refname), col_aliases: print, ordinality: *ordinality, lateral, defs, more: others })
            }
            FromItem::Join { kind, left, right, on, using, natural, alias, using_alias } => {
                *rtes += 1;
                let start = cols.len();
                let using: Vec<String> = if natural.is_some() {
                    // (what both sides have, to know how many)
                    let (mut trial, mut n) = (cols.clone(), *rtes);
                    let level = self.levels.last().unwrap();
                    let was = (level.hidden.clone(), level.item_of.clone(), level.items, level.covered.clone());
                    self.from_item(left, &mut trial, &mut n)?;
                    let mid = trial.len();
                    self.from_item(right, &mut trial, &mut n)?;
                    let shown = |r: std::ops::Range<usize>| -> Vec<String> { r.filter(|&i| !trial[i].0.starts_with('\u{1}') && !self.is_using_side(i)).map(|i| trial[i].1.clone()).collect() };
                    let rn = shown(mid..trial.len());
                    let both = shown(start..mid).into_iter().filter(|n| rn.contains(n)).collect();
                    let level = self.levels.last_mut().unwrap();
                    (level.hidden, level.item_of, level.items, level.covered) = was;
                    both
                } else {
                    using.clone()
                };
                // the merged columns of USING come first, marked "\0"; they
                // print as the left input's column (the right's for RIGHT
                // JOIN), and unqualified for FULL JOIN. Conditions in the two
                // sides count the columns: there is room for these already
                let own = start + using.len();
                cols.extend(using.iter().map(|_| ("\u{1}".to_string(), String::new(), DataType::Unknown)));
                let l = self.from_item(left, cols, rtes)?;
                let mid = cols.len();
                let r = self.from_item(right, cols, rtes)?;
                for (i, u) in using.iter().enumerate() {
                    let find = |r: std::ops::Range<usize>| r.into_iter().find(|&i| &cols[i].1 == u && !cols[i].0.starts_with('\u{1}') && !self.is_using_side(i));
                    let sides = (find(own..mid), find(mid..cols.len()));
                    self.levels.last_mut().unwrap().hidden.extend([sides.0, sides.1].into_iter().flatten());
                    let (lc, rc) = (sides.0.map(|i| &cols[i]), sides.1.map(|i| &cols[i]));
                    let types: Vec<u32> = [lc, rc].into_iter().flatten().map(|c| c.2.oid()).collect();
                    let common = crate::pgcat::parse_coerce::select_common_type_from_oids(&types).ok();
                    // (buildMergedJoinVar(): one that is cast to the common
                    // type is not that side's column)
                    let side = match kind {
                        JoinKind::Full => None,
                        JoinKind::Right => rc,
                        JoinKind::Inner if lc.is_some_and(|c| common != Some(c.2.oid())) => rc,
                        _ => lc,
                    }
                    .filter(|c| common == Some(c.2.oid()));
                    let from = side.map(|c| c.0.trim_start_matches('\0').to_string()).unwrap_or_default();
                    let t = side.map(|c| c.2.clone()).or_else(|| DataType::from_oid(common?)).unwrap_or(DataType::Unknown);
                    let of = side.and_then(|c| [sides.0, sides.1].into_iter().flatten().find(|&i| std::ptr::eq(&cols[i], c)));
                    let level = self.levels.last_mut().unwrap();
                    if let Some(k) = of.and_then(|i| level.item_of.get(&i).copied()) {
                        level.item_of.insert(start + i, k);
                    }
                    cols[start + i] = (format!("\0{from}"), u.clone(), t);
                }
                let quals = match on {
                    Some(e) => {
                        // (it sees no more than the join's own two sides)
                        let mut seen = cols.clone();
                        seen[..start].iter_mut().for_each(|c| c.0.insert(0, '\u{1}'));
                        self.levels.last_mut().unwrap().cols = seen;
                        Some(self.transform(e)?)
                    }
                    None => None,
                };
                let kind = if natural.is_some() && using.is_empty() && *kind == JoinKind::Inner { JoinKind::Cross } else { *kind };
                if let Some(u) = using_alias {
                    let merged: Vec<_> = cols[start..start + using.len()].iter().map(|c| (format!("{u}\0"), c.1.clone(), c.2.clone())).collect();
                    cols.extend(merged);
                }
                let mut print = None;
                if let Some((name, given, _)) = alias {
                    // the join's own columns, once each; names that repeat
                    // get a number (set_join_column_names())
                    let all: Vec<_> = cols[start..].to_vec();
                    let mut own: Vec<(String, String, DataType)> = Vec::new();
                    let mut changed = !given.is_empty();
                    let shown: Vec<_> = all.iter().enumerate().filter(|(i, c)| !c.0.starts_with('\u{1}') && (c.0.starts_with('\0') || !c.0.ends_with('\0')) && !self.is_using_side(start + *i)).map(|(_, c)| c.clone()).collect();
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

    /// Analyze one SELECT. `names`: the result column names (the view's),
    /// which its own clauses do not know
    pub fn query(&mut self, s: &SelectStmt, names: Option<&[String]>) -> PgResult<DQuery> {
        let _level = crate::collate::enter_list();
        let mut q = self.own_query(s)?;
        if let Some(n) = names {
            give_names(&mut q, n);
        }
        Ok(q)
    }

    fn own_query(&mut self, s: &SelectStmt) -> PgResult<DQuery> {
        let keep_unknown = std::mem::take(&mut self.keep_unknown);
        let outer = self.ctes.len();
        let nested = self.depth > 0;
        self.levels.push(Level { named_windows: s.window.clone(), ..Default::default() });
        self.depth += 1;
        let r = self.with_queries(s.with.as_ref()).and_then(|with| Ok((with, self.level_query(s, nested, keep_unknown)?)));
        self.depth -= 1;
        self.levels.pop();
        self.ctes.truncate(outer);
        let (ctes, mut q) = r?;
        q.recursive = s.with.as_ref().is_some_and(|w| w.recursive);
        q.ctes = ctes;
        Ok(q)
    }

    /// transformWithClause()
    fn with_queries(&mut self, w: Option<&ast::WithClause>) -> PgResult<Vec<DCte>> {
        let Some(w) = w else { return Ok(vec![]) };
        if w.modifying().is_some() {
            return Err(unsupported("a data-modifying WITH query"));
        }
        // PostgreSQL keeps WITH RECURSIVE in the order it was analyzed in
        let order = if w.recursive { crate::parse_cte::sorted(w)?.0 } else { (0..w.ctes.len()).collect() };
        let mut out = Vec::new();
        for c in order.into_iter().map(|k| &w.ctes[k]) {
            let columns = |q: &DQuery| -> Vec<Named> {
                let name = |(i, t): (usize, &(Node, String))| c.columns.get(i).unwrap_or(&t.1).clone();
                q.targets.iter().enumerate().map(name).zip(q.types.iter().map(|t| DataType::from_oid(*t).unwrap_or(DataType::Unknown))).collect()
            };
            // (the columns that SEARCH and CYCLE add)
            let rows = || DataType::Array(Box::new(DataType::Record));
            let mut added: Vec<Named> = c.search.iter().map(|s| (s.seq.clone(), if s.breadth { DataType::Record } else { rows() })).collect();
            let mut cycle = None;
            if let Some(y) = &c.cycle {
                use crate::pgcat::{TEXTOID, UNKNOWNOID, parse_coerce as pc};
                let (v, d) = (self.transform(&y.value)?, self.transform(&y.default)?);
                let ty = pc::select_common_type_from_oids(&[expr_type(&v), expr_type(&d)]).map_err(|_| unsupported("this CYCLE clause"))?;
                let ty = if ty == UNKNOWNOID { TEXTOID } else { ty };
                let mut t = Transformer { ps: self };
                let mut to = |n: Node| {
                    let from = expr_type(&n);
                    if from == ty { Ok(n) } else { t.coerce_type(n, from, ty, -1, pc::CoercionContext::Implicit, crate::nodes::CoercionForm::ImplicitCast) }
                };
                let (v, d) = (to(v)?, to(d)?);
                added.push((y.mark.clone(), DataType::from_oid(ty).unwrap_or(DataType::Unknown)));
                added.push((y.path.clone(), rows()));
                cycle = Some((y.clone(), v, d));
            }
            let with_added = |mut v: Vec<Named>| {
                v.extend(added.iter().cloned());
                v
            };
            let itself = w.recursive && crate::parse_cte::is_self_reference(&c.query, &c.name);
            if itself {
                // determineRecursiveColTypes(): by the non-recursive term
                let mut first = (*c.query).clone();
                first.set_op = None;
                let q = self.query(&first, None)?;
                self.ctes.push((c.name.clone(), with_added(columns(&q))));
            }
            let query = self.query(&c.query, None)?;
            if !itself {
                self.ctes.push((c.name.clone(), with_added(columns(&query))));
            }
            out.push(DCte { name: c.name.clone(), col_aliases: c.columns.clone(), materialized: c.materialized, query, search: c.search.clone(), cycle });
        }
        Ok(out)
    }

    /// A query without its WITH clause, in the level that is there for it
    fn level_query(&mut self, s: &SelectStmt, nested: bool, keep_unknown: bool) -> PgResult<DQuery> {
        if s.set_op.is_some() {
            let mut body = s.clone();
            body.with = None;
            body.order_by = vec![];
            body.limit = None;
            body.offset = None;
            let mut tree = self.setop_leaf(&body)?;
            let types = setop_types(self, &mut tree)?;
            let lq = leftmost(&tree).clone();
            let mut q = DQuery { targets: lq.targets.clone(), types, names: lq.names.clone(), varprefix: lq.varprefix, ..Default::default() };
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
            q.limit = s.limit.as_ref().map(|e| self.transform(e)).transpose()?;
            q.offset = s.offset.as_ref().map(|e| self.transform(e)).transpose()?;
            return Ok(q);
        }
        let mut cols = Vec::new();
        let mut rtes = 0;
        let mut q = self.query_body(s, &mut cols, &mut rtes, keep_unknown)?;
        let lvl = self.levels.last_mut().unwrap();
        q.windows = std::mem::take(&mut lvl.windows);
        q.names = cols.iter().map(|c| (c.0.trim_matches(['\0', '\u{1}']).to_string(), c.1.clone())).collect();
        q.item_of = (0..cols.len()).map(|i| lvl.item_of.get(&i).copied()).collect();
        q.covered = std::mem::take(&mut lvl.covered);
        q.types = q.targets.iter().map(|t| expr_type(&t.0)).collect();
        q.varprefix = nested || rtes != 1;
        Ok(q)
    }

    fn setop_leaf(&mut self, s: &SelectStmt) -> PgResult<DSetOp> {
        if let Some((op, all, right)) = &s.set_op
            && s.with.is_none()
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
                Some(inner) => self.setop_leaf(&inner)?,
                None => {
                    let mut left = s.clone();
                    left.set_op = None;
                    self.setop_leaf(&left)?
                }
            };
            let r = self.setop_leaf(right)?;
            return Ok(DSetOp::Op { op: *op, all: *all, left: Box::new(l), right: Box::new(r) });
        }
        // a leaf: a query nested in the set operation's
        self.keep_unknown = true;
        Ok(DSetOp::Leaf(Box::new(self.query(s, None)?)))
    }

    fn query_body(&mut self, s: &SelectStmt, cols: &mut Vec<(String, String, DataType)>, rtes: &mut usize, keep_unknown: bool) -> PgResult<DQuery> {
        let mut q = DQuery::default();
        for f in &s.from {
            let d = self.from_item(f, cols, rtes)?;
            self.levels.last_mut().unwrap().cols = cols.clone();
            q.from.push(d);
        }
        let values = s.one_row || !s.values.is_empty();
        if values {
            self.values_clause(s, cols, &mut q)?;
            *rtes += 1;
        }
        self.levels.last_mut().unwrap().cols = cols.clone();
        // the target list, with * expanded
        for t in s.targets.iter().filter(|_| !values) {
            match t {
                SelectItem::Star(..) => self.star_columns(t, cols, &mut q),
                SelectItem::Expr { expr, alias } => {
                    let mut n = self.transform(expr)?;
                    // resolveTargetListUnknowns(): unknown literals are text
                    if !keep_unknown && expr_type(&n) == crate::pgcat::UNKNOWNOID {
                        let mut t = Transformer { ps: self };
                        n = t.coerce_type(n, crate::pgcat::UNKNOWNOID, crate::pgcat::TEXTOID, -1, crate::pgcat::parse_coerce::CoercionContext::Implicit, crate::nodes::CoercionForm::ImplicitCast)?;
                    }
                    let name = alias.clone().unwrap_or_else(|| crate::analyze::figure_colname(expr));
                    q.targets.push((n, name));
                }
            }
        }
        if !s.distinct_on.is_empty() {
            let mut v = Vec::new();
            for e in &s.distinct_on {
                once(&mut v, self.sort_expr(e, &q.targets)?);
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
                crate::grouping::Set::Simple(one) if !sets => one.into_iter().for_each(|n| once(&mut q.group, n)),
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
            if !q.order.iter().any(|x| x.0 == n) {
                q.order.push((n, o.desc, o.nulls_first.unwrap_or(o.desc)));
            }
        }
        // applyLockingClause(): one for each table
        for l in &s.locking {
            fn names(f: &FromItem, out: &mut Vec<String>) {
                match f {
                    FromItem::Table { name, alias, .. } => out.push(alias.clone().unwrap_or_else(|| crate::names::bare(name).to_string())),
                    FromItem::Subquery { alias, .. } => out.push(if alias.is_empty() { "unnamed_subquery".into() } else { alias.clone() }),
                    FromItem::Function { .. } | FromItem::JsonTable(_) => {}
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

    /// ExpandColumnRefStar()
    fn star_columns(&self, t: &SelectItem, cols: &[(String, String, DataType)], q: &mut DQuery) {
        let SelectItem::Star(qual, _) = t else { return };
        let had = q.targets.len();
        for (i, (rn, cn, ty)) in cols.iter().enumerate() {
            if rn.starts_with('\u{1}') {
                continue;
            }
            if let Some(qn) = qual {
                if rn.trim_end_matches('\0') != qn {
                    continue;
                }
            } else if self.is_using_side(i) || rn.ends_with('\0') && rn.len() > 1 && !rn.starts_with('\0') {
                continue;
            }
            q.targets.push((Node::Var { index: i, levels_up: 0, ty: ty.clone() }, cn.clone()));
        }
        // a relation of a query around it
        let Some(qn) = qual.as_ref().filter(|_| q.targets.len() == had) else { return };
        for (up, l) in self.levels.iter().rev().enumerate().skip(1) {
            let of: Vec<_> = l.cols.iter().enumerate().filter(|(_, c)| c.0 == *qn).map(|(i, c)| (Node::Var { index: i, levels_up: up, ty: c.2.clone() }, c.1.clone())).collect();
            if !of.is_empty() {
                q.targets.extend(of);
                return;
            }
        }
    }

    /// transformValuesClause()
    fn values_clause(&mut self, s: &SelectStmt, cols: &mut Vec<(String, String, DataType)>, q: &mut DQuery) -> PgResult<()> {
        use crate::pgcat::{TEXTOID, UNKNOWNOID};
        let first: Vec<Expr> = s.targets.iter().filter_map(|t| if let SelectItem::Expr { expr, .. } = t { Some(expr.clone()) } else { None }).collect();
        let mut rows = Vec::new();
        for r in if s.one_row { std::slice::from_ref(&first) } else { &s.values } {
            rows.push(self.without_stars(r)?.iter().map(|e| self.transform(e)).collect::<PgResult<Vec<Node>>>()?);
        }
        const ALIAS: &str = "*VALUES*";
        for i in 0..rows.first().map_or(0, Vec::len) {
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
            q.targets.push((Node::Var { index: cols.len(), levels_up: 0, ty: ty.clone() }, column.clone()));
            cols.push((ALIAS.to_string(), column, ty));
        }
        q.simple_values = true;
        q.from.push(DFrom::Values { rows, alias: ALIAS.to_string() });
        Ok(())
    }

    /// is column i a non-merged copy of a USING column (the side columns
    /// that * leaves out)?
    fn is_using_side(&self, i: usize) -> bool {
        self.levels.last().is_some_and(|l| l.hidden.contains(&i))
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
            once(&mut partition, self.transform(e)?);
        }
        let mut order = Vec::new();
        for o in &w.order_by {
            let n = self.transform(&o.expr)?;
            if !order.iter().any(|x: &(Node, bool, bool)| x.0 == n) {
                order.push((n, o.desc, o.nulls_first.unwrap_or(o.desc)));
            }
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

/// targetIsInSortList(): each expression is in a clause once
fn once(list: &mut Vec<Node>, n: Node) {
    if !list.contains(&n) {
        list.push(n);
    }
}

/// constructSetOpTargetlist(): the common types, which literals of type
/// unknown get
fn setop_types(a: &mut Analyzer, s: &mut DSetOp) -> PgResult<Vec<u32>> {
    use crate::pgcat::UNKNOWNOID;
    let DSetOp::Op { left, right, .. } = s else {
        return Ok(if let DSetOp::Leaf(q) = s { q.types.clone() } else { vec![] });
    };
    let (l, r) = (setop_types(a, left)?, setop_types(a, right)?);
    if l.len() != r.len() {
        return Err(unsupported("a set operation of different columns"));
    }
    let common = l.iter().zip(&r).map(|(l, r)| crate::pgcat::parse_coerce::select_common_type_from_oids(&[*l, *r]).map(|t| if t == UNKNOWNOID { crate::pgcat::TEXTOID } else { t })).collect::<Result<Vec<u32>, _>>().map_err(|_| unsupported("a set operation of these types"))?;
    for side in [left, right] {
        let DSetOp::Leaf(q) = &mut **side else { continue };
        for (i, t) in common.iter().enumerate().filter(|(i, _)| q.types[*i] == UNKNOWNOID).map(|x| (x.0, *x.1)).collect::<Vec<_>>() {
            let mut to = Transformer { ps: &mut *a };
            q.targets[i].0 = to.coerce_type(q.targets[i].0.clone(), UNKNOWNOID, t, -1, crate::pgcat::parse_coerce::CoercionContext::Implicit, crate::nodes::CoercionForm::ImplicitCast)?;
            q.types[i] = t;
        }
    }
    Ok(common)
}

fn give_names(q: &mut DQuery, names: &[String]) {
    fn tree(s: &mut DSetOp, names: &[String]) {
        match s {
            DSetOp::Leaf(q) => give_names(q, names),
            DSetOp::Op { left, right, .. } => {
                tree(left, names);
                tree(right, names);
            }
        }
    }
    q.targets.iter_mut().zip(names).for_each(|(t, n)| t.1 = n.clone());
    q.simple_values &= q.targets.iter().enumerate().all(|(i, t)| t.1 == format!("column{}", i + 1));
    if let Some(s) = &mut q.setop {
        tree(s, names);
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
    fn of_own_level(&self, levels_up: usize) -> bool {
        self.levels.len() == self.rule_top && levels_up + 1 == self.levels.len()
    }
    fn grouping(&mut self, args: &[Expr], _loc: Option<usize>) -> PgResult<Node> {
        Ok(Node::GroupingFunc { args: args.iter().map(|a| self.transform(a)).collect::<PgResult<_>>()?, set: None, masks: vec![] })
    }
    fn field_of_relation(&mut self, row: &Node, name: &str) -> Option<Node> {
        match row {
            Node::RowExpr { args, explicit: false, names, ty, .. } if args.is_empty() && names.len() == 3 && *ty != crate::pgcat::RECORDOID => self.column_ref(&[names[0].clone(), name.to_string()]).ok(),
            _ => None,
        }
    }
    fn column_ref(&mut self, parts: &[String]) -> PgResult<Node> {
        if parts.len() == 2 && parts[0] == crate::analyze::MERGE {
            let i = self.levels.last().and_then(|l| l.cols.iter().position(|c| c.0 == parts[0])).ok_or_else(|| unsupported("MERGE_ACTION() here"))?;
            return Ok(Node::Var { index: i, levels_up: 0, ty: DataType::Text });
        }
        let (qual, name) = match parts {
            [n] => (None, n.as_str()),
            [q, n] => (Some(q.as_str()), n.as_str()),
            [_, q, n] => (Some(q.as_str()), n.as_str()),
            _ => return Err(unsupported("this column reference")),
        };
        for (up, lvl) in self.levels.iter().rev().enumerate() {
            let found = match qual {
                // (not the sides of a merged USING column)
                None => (0..lvl.cols.len()).find(|i| lvl.cols[*i].1 == name && !lvl.cols[*i].0.starts_with('\u{1}') && !lvl.hidden.contains(i)),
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
                // no fields: ruleutils.rs prints it as name.*, for which it
                // gets a column of it
                return Ok(Node::RowExpr { args: vec![], explicit: false, names: vec![r.to_string(), i.to_string(), up.to_string()], nullable: false, ty: lvl.row_types.iter().find(|t| t.0 == r).map_or(crate::pgcat::RECORDOID, |t| t.1), whole: None });
            }
            if let Some(mut i) = found {
                // the alias of USING: the merged column
                if lvl.cols[i].0.ends_with('\0') && !lvl.cols[i].0.starts_with('\0') {
                    i = (0..i).rev().find(|&j| lvl.cols[j].0.starts_with('\0') && lvl.cols[j].1 == name).unwrap_or(i);
                }
                // but for FULL JOIN that is the column of one side
                if let Some(from) = lvl.cols[i].0.strip_prefix('\0').filter(|f| !f.is_empty()) {
                    i = lvl.cols.iter().position(|c| c.0 == from && c.1 == name && c.2 == lvl.cols[i].2).unwrap_or(i);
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
            .zip(&q.types)
            .map(|((_, name), t)| crate::plan::OutputColumn { name: name.clone(), ty: DataType::from_oid(*t).unwrap_or(DataType::Unknown), table_oid: None, attnum: None, collation: Default::default() })
            .collect();
        self.subs.push(q);
        Ok(sublink_marker(self.subs.len() - 1, columns))
    }
    fn begin_aggregate(&mut self) -> PgResult<()> {
        Ok(())
    }
    fn end_aggregate(&mut self) {}
    /// (the view was accepted: those in an aggregate's arguments are of a
    /// query around it)
    fn own_aggregate(&mut self, _e: &Expr) -> bool {
        false
    }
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
    a.levels.push(Level { cols, windows: vec![], named_windows: vec![], row_types: vec![], hidden: Default::default(), item_of: Default::default(), items: 0, covered: Default::default() });
    match a.transform(e) {
        Ok(n) => crate::ruleutils::deparse_condition(&n, vars, crate::ruleutils::pretty_flags(pretty)),
        Err(_) => e.to_sql(),
    }
}

/// An expression over a table's row, as parse analysis leaves it
pub fn table_expression(cat: &Catalog, sess: &SessionInfo, name: &str, columns: &[(String, DataType)], e: &Expr) -> PgResult<Node> {
    let mut a = Analyzer::new(cat, sess);
    let cols: Vec<(String, String, DataType)> = columns.iter().map(|(n, t)| (name.to_string(), n.clone(), t.clone())).collect();
    let row_types = cat.tables.values().find(|t| crate::names::bare(&t.name) == name).map(|t| (name.to_string(), crate::pgtype::row_type(t.oid)));
    a.levels.push(Level { cols, windows: vec![], named_windows: vec![], row_types: row_types.into_iter().collect(), hidden: Default::default(), item_of: Default::default(), items: 0, covered: Default::default() });
    a.depth = 1;
    a.transform(e)
}

/// A condition of a policy on a table with these columns. It knows the table
/// as `called`; as `name` it is printed
pub fn policy_condition(cat: &Catalog, sess: &SessionInfo, called: &str, name: &str, columns: &[(String, DataType)], e: &Expr, pretty: bool) -> Option<String> {
    let mut a = Analyzer::new(cat, sess);
    let cols: Vec<(String, String, DataType)> = columns.iter().map(|(n, t)| (called.to_string(), n.clone(), t.clone())).collect();
    let vars = columns.iter().map(|c| (name.to_string(), c.0.clone())).collect();
    let row_types = cat.tables.values().find(|t| crate::names::bare(&t.name) == name).map(|t| (called.to_string(), crate::pgtype::row_type(t.oid)));
    a.levels.push(Level { cols, windows: vec![], named_windows: vec![], row_types: row_types.into_iter().collect(), hidden: Default::default(), item_of: Default::default(), items: 0, covered: Default::default() });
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
pub fn body_query(cat: &Catalog, sess: &SessionInfo, func: &str, args: &[(String, DataType)], s: &ast::Statement) -> Option<String> {
    let mut a = body_analyzer(cat, sess, func, args);
    let mut d = match a.action(s) {
        Ok(d) => d,
        Err(e) => {
            if std::env::var_os("RE_DEBUG_VIEWDEF").is_some() {
                eprintln!("the body of {func}: {e:?}");
            }
            return None;
        }
    };
    let subs = std::mem::take(&mut a.subs);
    let names = args.iter().map(|x| x.0.clone()).collect();
    Some(crate::ruleutils::with_param_names(func, names, || crate::ruleutils::deparse_body_query(&mut d, subs)))
}
