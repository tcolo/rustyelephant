//! Port of the node-building half of parse analysis (PostgreSQL 19.0):
//! transformExpr() from src/backend/parser/parse_expr.c, make_const()
//! (parse_node.c), make_op() / make_scalar_array_op() (parse_oper.c),
//! ParseFuncOrColumn() and make_fn_arguments() (parse_func.c), and the
//! node builders of parse_coerce.c (coerce_to_target_type, coerce_type,
//! coerce_type_typmod, build_coercion_expression, coerce_to_boolean,
//! coerce_to_common_type), plus heap.c's cookDefault().
//!
//! Resolution itself (oper(), func_get_detail(), find_coercion_pathway(),
//! select_common_type()) is the pgcat port. The trees produced here are
//! what pg_get_expr() deparses and what the binder (analyze.rs) turns into
//! executable plan expressions.
//!
//! The ParseState supplies what transformExpr() gets from the
//! ParseState of a query: column references (transformColumnRef against
//! the range table), parameters (the variable-parameter hooks), the input
//! of literals (which needs the catalog and the session), and for the
//! forms not transformed here yet (aggregates, sublinks) the binder's own
//! code, whose result comes back as a Node::Bound. For a column default
//! there is no range table: such forms are errors.
//!
//! Portions Copyright (c) 1996-2026, PostgreSQL Global Development Group
//! Portions Copyright (c) 1994, Regents of the University of California

mod sqljson;

use crate::ast::{self, Expr, Literal};
use crate::error::{PgError, PgResult, code};
use crate::nodes::*;
use crate::pg_err;
use crate::pgcat::parse_coerce::{CoercionContext, CoercionPath, can_coerce_type, find_coercion_pathway};
use crate::pgcat::{self, BOOLOID, TEXTOID, UNKNOWNOID};
use crate::types::{DataType, Datum};

const INT4OID: u32 = 23;

/// The first field of the rows that SEARCH BREADTH FIRST makes: no name that
/// a query can have
pub const DEPTH: &str = "\0*DEPTH*";

/// What transformExpr() needs from the query being analyzed
pub trait ParseState {
    /// Is a column so many levels up one of the query itself? (OLD and NEW
    /// of a rule)
    fn of_own_level(&self, _levels_up: usize) -> bool {
        false
    }
    /// transformColumnRef(): a Var (or the error PostgreSQL reports)
    fn column_ref(&mut self, parts: &[String]) -> PgResult<Node>;
    /// column_ref() is next for this, and it is at `loc` in the text
    fn at(&mut self, _loc: ast::Loc, _parts: &[String]) {}
    /// The column that (relation).name is, where whole rows are only named
    fn field_of_relation(&mut self, _row: &Node, _name: &str) -> Option<Node> {
        None
    }
    /// (row).name was found
    fn field_found(&mut self, _row: &Node, _field: usize, _name: &str, _loc: ast::Loc) {}
    /// name.* where the name is a variable: its fields
    fn star(&mut self, _parts: &[String]) -> PgResult<Option<Vec<Node>>> {
        Ok(None)
    }
    /// transformParamRef(): $n (1-based)
    fn param_ref(&mut self, n: usize) -> PgResult<Node>;
    /// The collation of a column: what its table or subquery has for it
    fn var_collation(&self, _n: &Node) -> Option<u32> {
        None
    }
    /// variable_coerce_param_hook(): an unknown parameter takes the type it
    /// is first coerced to; the node that replaces it
    fn coerce_param(&mut self, index: usize, target: &DataType) -> PgResult<Node>;
    /// the input function for a literal of type `ty` (regclass names,
    /// time zones and the like need the catalog and the session)
    fn input_literal(&mut self, s: &str, ty: &DataType) -> PgResult<Datum>;
    /// a form transformExpr() does not handle here yet
    fn fallback(&mut self, e: &Expr) -> PgResult<Node>;
    /// The fields of an expression of type record
    fn record_fields(&self, _n: &Node) -> Option<Vec<(String, DataType)>> {
        None
    }
    /// set-returning functions become FuncExprs here (only for
    /// deparsing; the binder plans them itself)
    fn srf_as_funcexpr(&self) -> bool {
        false
    }
    /// check_srf_call_placement(): may this call return a set?
    fn place_srf(&mut self, _e: &Expr, _loc: Option<usize>) -> PgResult<()> {
        if self.srf_as_funcexpr() { Ok(()) } else { pg_err!(code::FEATURE_NOT_SUPPORTED, "set-returning functions are not allowed in DEFAULT expressions") }
    }
    /// p_last_srf: how many of them there were, and where the last one is
    fn last_srf(&self) -> (usize, Option<usize>) {
        (0, None)
    }
    /// The same call in FILTER: nothing there may return a set
    fn begin_filter(&mut self) {}
    fn end_filter(&mut self) {}
    /// only for deparsing: calls stay without their default arguments
    fn deparsing(&self) -> bool {
        true
    }
    /// is this the call that CALL runs?
    fn is_call(&self, _e: &Expr) -> bool {
        false
    }
    /// parse analysis of a sublink's subquery, one query level down
    fn subquery(&mut self, s: &ast::SelectStmt) -> PgResult<crate::plan::Query>;
    /// transformAggregateCall(): may an aggregate appear here? (the error
    /// names the clause that forbids it); its arguments are then analyzed
    /// below the aggregation, where aggregates cannot nest
    fn begin_aggregate(&mut self) -> PgResult<()>;
    fn end_aggregate(&mut self);
    /// GROUPING(): its arguments have to be expressions of GROUP BY
    fn grouping(&mut self, _args: &[Expr], loc: Option<usize>) -> PgResult<Node> {
        Err(crate::analyze::errpos(PgError::new(code::GROUPING_ERROR, "grouping operations are not allowed in DEFAULT expressions"), loc))
    }
    /// transformWindowFuncCall()'s ParseExprKind check
    fn begin_window(&mut self) -> PgResult<()> {
        pg_err!("42P20", "window functions are not allowed in DEFAULT expressions")
    }
    /// transformWindowFuncCall(): the window definition (p_windowdefs
    /// index) an OVER clause names or matches
    fn window_ref(&mut self, _w: &ast::WindowSpec) -> PgResult<usize> {
        Err(unsupported("a window function"))
    }
    /// the query level an aggregate (or GROUPING()) belongs to
    fn aggregate_level(&mut self, _call: &Expr) -> PgResult<usize> {
        Ok(0)
    }
    /// is there an aggregate of this query level in it?
    fn own_aggregate(&mut self, e: &Expr) -> bool {
        crate::analyze::contains_agg(e)
    }
    /// analyze an aggregate of an outer query level there
    fn outer_aggregate(&mut self, _levels_up: usize, _e: &Expr) -> PgResult<Node> {
        Err(unsupported("an outer-level aggregate"))
    }
    /// called before each expression is transformed: the binder's check of
    /// a grouped query's target list (sub-expressions that match a GROUP BY
    /// key become references to it)
    fn before_transform(&mut self, _e: &Expr) -> Option<PgResult<Node>> {
        None
    }
}

/// The ParseState of a column default: no range table, no parameters
struct DefaultState {
    /// relations of schema public are visible: names stay unqualified
    visible: bool,
}

impl ParseState for DefaultState {
    fn column_ref(&mut self, _parts: &[String]) -> PgResult<Node> {
        Err(unsupported("a column reference"))
    }
    fn param_ref(&mut self, _n: usize) -> PgResult<Node> {
        Err(unsupported("a parameter"))
    }
    fn coerce_param(&mut self, _index: usize, _target: &DataType) -> PgResult<Node> {
        Err(unsupported("a parameter"))
    }
    fn input_literal(&mut self, s: &str, ty: &DataType) -> PgResult<Datum> {
        // a stored default names relations as regclassout() prints them
        // (the default was checked against the catalog when it was set)
        if *ty == DataType::Reg(crate::types::RegKind::Class) && !s.trim().bytes().all(|b| b.is_ascii_digit()) {
            let name = crate::syscat::rel_name(crate::names::settle(&crate::names::from_text(s)?), self.visible);
            return Ok(Datum::Reg(0, crate::types::RegName::Shown(std::sync::Arc::from(name.as_str()))));
        }
        crate::types::datum_from_text(s, ty)
    }
    fn fallback(&mut self, _e: &Expr) -> PgResult<Node> {
        Err(unsupported("this expression"))
    }
    fn subquery(&mut self, _s: &ast::SelectStmt) -> PgResult<crate::plan::Query> {
        Err(unsupported("a subquery"))
    }
    fn begin_aggregate(&mut self) -> PgResult<()> {
        pg_err!(code::GROUPING_ERROR, "aggregate functions are not allowed in DEFAULT expressions")
    }
    fn end_aggregate(&mut self) {}
}

/// A CHECK constraint's ParseState: the table's columns are Vars
struct CheckState<'c> {
    table: &'c str,
    cols: &'c [(String, DataType)],
    collations: &'c [u32],
}

impl ParseState for CheckState<'_> {
    fn var_collation(&self, n: &Node) -> Option<u32> {
        if let Node::Var { index, .. } = n { self.collations.get(*index).copied() } else { None }
    }
    fn grouping(&mut self, _args: &[Expr], loc: Option<usize>) -> PgResult<Node> {
        Err(crate::analyze::errpos(PgError::new(code::GROUPING_ERROR, "grouping operations are not allowed in check constraints"), loc))
    }
    fn place_srf(&mut self, _e: &Expr, _loc: Option<usize>) -> PgResult<()> {
        pg_err!(code::FEATURE_NOT_SUPPORTED, "set-returning functions are not allowed in check constraints")
    }
    fn column_ref(&mut self, parts: &[String]) -> PgResult<Node> {
        let name = match parts {
            // replace_domain_constraint_value()
            [n] if self.table.is_empty() && n == "value" => return Ok(Node::DomainValue(self.cols[0].1.clone())),
            [n] => n,
            [q, n] if q == self.table => n,
            _ => return Err(unsupported("a column reference")),
        };
        match self.cols.iter().position(|(c, _)| c == name) {
            Some(i) => Ok(Node::Var { index: i, levels_up: 0, ty: self.cols[i].1.clone() }),
            None => pg_err!(code::UNDEFINED_COLUMN, "column \"{name}\" does not exist"),
        }
    }
    fn param_ref(&mut self, _n: usize) -> PgResult<Node> {
        Err(unsupported("a parameter"))
    }
    fn coerce_param(&mut self, _index: usize, _target: &DataType) -> PgResult<Node> {
        Err(unsupported("a parameter"))
    }
    fn input_literal(&mut self, s: &str, ty: &DataType) -> PgResult<Datum> {
        crate::types::datum_from_text(s, ty)
    }
    fn fallback(&mut self, _e: &Expr) -> PgResult<Node> {
        Err(unsupported("this expression"))
    }
    fn subquery(&mut self, _s: &ast::SelectStmt) -> PgResult<crate::plan::Query> {
        Err(unsupported("a subquery"))
    }
    fn begin_aggregate(&mut self) -> PgResult<()> {
        pg_err!(code::GROUPING_ERROR, "aggregate functions are not allowed in check constraints")
    }
    fn end_aggregate(&mut self) {}
}

/// The analyzed tree of a CHECK constraint (as conbin holds it)
pub fn cook_check(e: &Expr, table: &str, cols: &[(String, DataType)]) -> PgResult<Node> {
    let mut st = CheckState { table, cols, collations: &[] };
    let mut tx = Transformer { ps: &mut st };
    let n = tx.transform_expr(e)?;
    tx.coerce_to_boolean(n, "CHECK", None)
}

/// exprCollation() of an expression over a table's columns
pub fn collation_of(e: &Expr, t: &crate::catalog::Table) -> u32 {
    let cols: Vec<(String, DataType)> = t.columns.iter().map(|c| (c.name.clone(), c.ty.clone())).collect();
    let collations: Vec<u32> = t.columns.iter().map(|c| c.collation()).collect();
    let mut st = CheckState { table: &t.name, cols: &cols, collations: &collations };
    crate::collate::apart(|| {
        let n = Transformer { ps: &mut st }.transform_expr(e).ok()?;
        let state = crate::collate::last();
        Some(if state.strength == crate::collate::Strength::None { type_collation(expr_type(&n)) } else if state.strength == crate::collate::Strength::Conflict { 0 } else { state.collation })
    })
    .unwrap_or(0)
}

fn type_collation(t: u32) -> u32 {
    crate::collate::of_type(t)
}

/// An expression over a table's columns
pub fn cook_value(e: &Expr, table: &str, cols: &[(String, DataType)]) -> PgResult<Node> {
    let mut st = CheckState { table, cols, collations: &[] };
    Transformer { ps: &mut st }.transform_expr(e)
}

/// A field of a row: the node, where a literal is, and its collation
type Item = (Node, Option<usize>, crate::collate::State);

/// transformExpr() and the coercion builders, over a ParseState
pub struct Transformer<'a> {
    pub ps: &'a mut dyn ParseState,
}

/// expression_returns_set()
pub fn returns_set(n: &Node) -> bool {
    let mut found = false;
    n.clone().map(&mut |x| {
        found |= match x {
            Node::FuncExpr { funcid, .. } => pgcat::proc_row(*funcid).is_some_and(|p| p.retset),
            Node::Bound { expr, .. } => crate::optimizer::has_set(expr),
            _ => false,
        };
        None
    });
    found
}

fn unsupported(what: &str) -> PgError {
    PgError::new(code::FEATURE_NOT_SUPPORTED, format!("{what} cannot be transformed yet"))
}

/// The expression of a generated column, coerced to its type
pub fn cook_assigned(e: &Expr, table: &str, cols: &[(String, DataType)], to: &DataType) -> PgResult<Node> {
    let mut st = CheckState { table, cols, collations: &[] };
    let mut tx = Transformer { ps: &mut st };
    let n = tx.transform_expr(e)?;
    let ty = expr_type(&n);
    match tx.coerce_to_target_type(n, ty, to.oid(), crate::syscat::typmod_of(to), CoercionContext::Assignment, CoercionForm::ImplicitCast)? {
        Some(n) => Ok(n),
        None => pg_err!(code::DATATYPE_MISMATCH, "column is of type {} but generation expression is of type {}", pgcat::format_type_be(to.oid()), pgcat::format_type_be(ty)),
    }
}

/// cookDefault(): transform a column default and coerce it to the
/// column's type (assignment coercion, shown as an implicit cast)
pub fn cook_default(e: &Expr, col: &DataType) -> PgResult<Node> {
    cook_default_in(e, col, true)
}

/// cook_default() with relation names qualified unless `visible`
pub fn cook_default_in(e: &Expr, col: &DataType, visible: bool) -> PgResult<Node> {
    let mut st = DefaultState { visible };
    let mut tx = Transformer { ps: &mut st };
    let n = tx.transform_expr(e)?;
    let ty = expr_type(&n);
    let target = col.oid();
    let typmod = crate::syscat::typmod_of(col);
    match tx.coerce_to_target_type(n, ty, target, typmod, CoercionContext::Assignment, CoercionForm::ImplicitCast)? {
        Some(n) => Ok(n),
        None => pg_err!(
            code::DATATYPE_MISMATCH,
            "column is of type {} but default expression is of type {}",
            pgcat::format_type_be(target),
            pgcat::format_type_be(ty)
        ),
    }
}

/// exprSetInputCollation(): where a function or an operator has another
/// collation than the database's, and looks at it
fn mark_collation(n: Node, state: &crate::collate::State) -> PgResult<Node> {
    use crate::collate::{ctype, Ctype, Strength};
    let conflict = state.strength == Strength::Conflict;
    if let Node::FuncExpr { funcid: 3162, args, .. } = &n {
        // pg_collation_for()
        let t = args.first().map_or(0, expr_type);
        if !type_is_collatable(t) && t != UNKNOWNOID {
            return pg_err!(code::DATATYPE_MISMATCH, "collations are not supported by type {}", pgcat::format_type_be(t));
        }
        return Ok(Node::Collated { arg: Box::new(n), ctype: Ctype::default(), what: "pg_collation_for", collation: if conflict { 0 } else { state.collation } });
    }
    if !conflict && matches!(state.collation, 0 | crate::collate::DEFAULT) {
        return Ok(n);
    }
    let operator = |o: u32| pgcat::oper_row(o).map_or(0, |r| r.code);
    let (func, args) = match &n {
        Node::FuncExpr { funcid, args, .. } => (*funcid, args),
        Node::OpExpr { opno, args, .. } | Node::DistinctExpr { opno, args } | Node::NullIfExpr { opno, args, .. } | Node::ScalarArrayOpExpr { opno, args, .. } => (operator(*opno), args),
        _ => return Ok(n),
    };
    let Some(what) = pgcat::proc_row(func).and_then(|p| crate::collate::needed_for(p.src)) else { return Ok(n) };
    if conflict {
        return Ok(Node::Collated { arg: Box::new(n), ctype: Ctype::Unknown, what, collation: 0 });
    }
    // (an ICU collation cannot be used for anything)
    let c = ctype(state.collation)?;
    // a regular expression without classes, which is the usual case
    let plain = what == "regular expression" && !pgcat::proc_row(func).is_some_and(|p| p.src.contains("ic")) && matches!(args.get(1), Some(Node::Const { value: Datum::Text(p), .. }) if args.len() == 2 && p.is_ascii() && !p.contains("[:") && !p.contains("(?") && !p.contains("***") && !p.as_bytes().windows(2).any(|w| w[0] == b'\\' && w[1].is_ascii_alphabetic()));
    if c == Ctype::default() || !crate::collate::by_letters(what) || plain {
        return Ok(n);
    }
    // what is below it and has the database's has to say so
    let mut first = true;
    let n = n.map(&mut |x| {
        if std::mem::take(&mut first) {
            return None;
        }
        let func = match x {
            Node::Collated { .. } => return Some(x.clone()),
            Node::FuncExpr { funcid, .. } => *funcid,
            Node::OpExpr { opno, .. } => operator(*opno),
            _ => return None,
        };
        let what = pgcat::proc_row(func).and_then(|p| crate::collate::needed_for(p.src)).filter(|w| crate::collate::by_letters(w))?;
        Some(Node::Collated { arg: Box::new(x.clone()), ctype: Ctype::default(), what, collation: crate::collate::DEFAULT })
    });
    Ok(Node::Collated { arg: Box::new(n), ctype: c, what, collation: state.collation })
}

fn type_is_collatable(t: u32) -> bool {
    pgcat::type_row(t).is_some_and(|r| r.collation != 0)
}

/// find_typmod_coercion_function()
fn find_typmod_coercion_function(ty: u32) -> CoercionPath {
    let mut t = ty;
    let mut array = false;
    if let Some(row) = pgcat::type_row(ty) {
        if row.elem != 0 && row.len == -1 && row.name.starts_with('_') {
            t = row.elem;
            array = true;
        }
    }
    match pgcat::cast_row(t, t) {
        Some(c) if c.func != 0 => {
            if array {
                CoercionPath::ArrayCoerce
            } else {
                CoercionPath::Func(c.func)
            }
        }
        _ => CoercionPath::None,
    }
}

/// hide_coercion_node()
fn hide_coercion_node(n: Node) -> Node {
    match n {
        Node::FuncExpr { funcid, ret, variadic, args, .. } => Node::FuncExpr { funcid, ret, variadic, format: CoercionForm::ImplicitCast, args },
        Node::RelabelType { arg, ty, typmod, .. } => Node::RelabelType { arg, ty, typmod, format: CoercionForm::ImplicitCast },
        Node::CoerceViaIO { arg, ty, .. } => Node::CoerceViaIO { arg, ty, format: CoercionForm::ImplicitCast },
        Node::CoerceToDomain { arg, ty, .. } => Node::CoerceToDomain { arg, ty, format: CoercionForm::ImplicitCast },
        Node::ArrayCoerceExpr { arg, elem, ty, typmod, .. } => Node::ArrayCoerceExpr { arg, elem, ty, typmod, format: CoercionForm::ImplicitCast },
        other => other,
    }
}

/// applyRelabelType()
fn apply_relabel_type(mut n: Node, ty: u32, typmod: i32, format: CoercionForm) -> Node {
    while let Node::RelabelType { arg, .. } = n {
        n = *arg;
    }
    match n {
        Node::Const { value, .. } => Node::Const { ty, typmod, value },
        other if expr_type(&other) == ty && expr_typmod(&other) == typmod => other,
        other => Node::RelabelType { arg: Box::new(other), ty, typmod, format },
    }
}

/// The arguments of a call, and the names of the last ones
pub fn split_named(args: &[Expr]) -> (Vec<&Expr>, Vec<String>) {
    let mut names = Vec::new();
    let args = args
        .iter()
        .map(|a| {
            let a = if let Expr::Variadic(x) = a { &**x } else { a };
            match a {
                Expr::NamedArg { name, arg, .. } => {
                    names.push(name.clone());
                    &**arg
                }
                a => a,
            }
        })
        .collect();
    (args, names)
}

impl Transformer<'_> {
    /// transformExprRecurse()
    /// transformExprRecurse(), with parser_errposition(): errors point at
    /// the node's own location unless a more specific one was set
    pub fn transform_expr(&mut self, e: &Expr) -> PgResult<Node> {
        use crate::analyze::{errpos, is_input_error, own_location, sole_literal_child};
        crate::stack::check_stack_depth()?;
        let level = crate::collate::enter();
        let n = match self.ps.before_transform(e) {
            Some(r) => r,
            None => self.transform_expr_node(e).map_err(|err| {
                let err = if is_input_error(&err) { errpos(err, sole_literal_child(e)) } else { err };
                errpos(err, own_location(e))
            }),
        }?;
        let below = level.state();
        let own = self.collation_state(e, &n, below);
        level.leave(own)?;
        // (the comparisons that IN stands for)
        match n {
            Node::BoolExpr { op, args } if matches!(e, Expr::InList { .. }) => Ok(Node::BoolExpr { op, args: args.into_iter().map(|a| mark_collation(a, &below)).collect::<PgResult<_>>()? }),
            n => mark_collation(n, &below),
        }
    }

    /// Where the collation of this does not count for what it is in
    fn transform_apart(&mut self, e: &Expr) -> PgResult<Node> {
        crate::collate::apart(|| self.transform_expr(e))
    }

    /// assign_collations_walker()
    fn collation_state(&self, e: &Expr, n: &Node, below: crate::collate::State) -> crate::collate::State {
        use crate::collate::{of_type, State, Strength, DEFAULT};
        let loc = e.location();
        match (e, n) {
            (Expr::Collate { loc, .. }, Node::CollateExpr { collation, .. }) => State { collation: crate::collate::oid_of(collation), strength: Strength::Explicit, loc: loc.get(), ..State::default() },
            (Expr::ColumnRef(..), _) if below.strength == Strength::None => State::implicit(self.ps.var_collation(n).unwrap_or_else(|| of_type(expr_type(n))), loc),
            (_, Node::FieldSelect { arg, name, ty, .. }) => State::implicit(crate::pgtype::attribute_collation(crate::pgtype::base_oid(expr_type(arg)), name, ty), loc),
            (Expr::Field { .. }, _) => State::implicit(self.ps.var_collation(n).unwrap_or_else(|| of_type(expr_type(n))), loc),
            (Expr::Row { .. }, _) => State::default(),
            (_, Node::SubLink { kind: crate::plan::SubLinkKind::Scalar | crate::plan::SubLinkKind::Array, query, .. }) => query.columns.first().map_or(State::default(), |c| State::implicit(c.collation.of(&c.ty), loc)),
            (_, Node::CoerceToDomain { ty, .. }) if !matches!(of_type(*ty), 0 | DEFAULT) => State::implicit(of_type(*ty), loc),
            _ => crate::collate::of_node(below, expr_type(n), loc),
        }
    }

    fn transform_expr_node(&mut self, e: &Expr) -> PgResult<Node> {
        match e {
            Expr::ColumnRef(parts, loc) => {
                self.ps.at(*loc, parts);
                match self.ps.column_ref(parts) {
                    Err(e) if e.sqlstate == code::UNDEFINED_COLUMN && parts.len() > 1 => self.function_of_row(parts).ok_or(e),
                    r => r,
                }
            }
            // make_const(): T_BitString through bit_in() with typmod -1
            Expr::Literal(Literal::BitString(s), _) => {
                let v = crate::adt::varbit::bit_in(s, -1)?;
                Ok(Node::Const { ty: 1560, typmod: -1, value: crate::adt::varbit::datum(v) })
            }
            Expr::Subscript { expr, subs } => self.transform_subscripts(expr, subs),
            Expr::Field { expr, name, loc } => {
                if name == "*" {
                    return Err(crate::analyze::errpos(PgError::new(code::FEATURE_NOT_SUPPORTED, "row expansion via \"*\" is not supported here"), loc.get()));
                }
                let row = self.transform_expr(expr)?;
                if name == DEPTH {
                    return Ok(Node::FieldSelect { arg: Box::new(row), field: 0, name: "*DEPTH*".into(), ty: DataType::Int8 });
                }
                if let Some(i) = self.fields_of(&row).and_then(|f| f.iter().position(|c| c.0 == *name)) {
                    self.ps.field_found(&row, i, name, *loc);
                }
                if let Some(n) = self.ps.field_of_relation(&row, name) {
                    return Ok(n);
                }
                self.select_field(row, name, expr)
            }
            Expr::Row { items, explicit, .. } => {
                let args: Vec<Node> = self.row_items(items)?.into_iter().map(|a| a.0).collect();
                let names = (1..=args.len()).map(|i| format!("f{i}")).collect();
                Ok(Node::RowExpr { args, explicit: *explicit, names, nullable: false, ty: pgcat::RECORDOID, whole: None })
            }
            // row comparisons: make_row_comparison_op()
            Expr::BinaryOp { op, left, right, .. } if matches!((&**left, &**right), (Expr::Row { .. }, Expr::Row { .. })) && op != "and" && op != "or" => {
                let (Expr::Row { items: l, .. }, Expr::Row { items: r, .. }) = (&**left, &**right) else { unreachable!() };
                let (l, r) = (self.row_items(l)?, self.row_items(r)?);
                self.row_comparison(op, l, r)
            }
            // (a, b) op (SELECT ...)
            Expr::BinaryOp { op, left, right, loc } if matches!((&**left, &**right), (Expr::Row { .. }, Expr::ScalarSubquery(..))) && op != "and" && op != "or" => {
                let Expr::ScalarSubquery(query, _) = &**right else { unreachable!() };
                self.transform_sublink_test(crate::plan::SubLinkKind::RowCompare, op, left, query, loc.get())
            }
            Expr::IsNull { expr, negated, .. } if matches!(&**expr, Expr::Row { .. }) => {
                // a row IS NULL when every field is; IS NOT NULL when none is
                let Expr::Row { items, .. } = &**expr else { unreachable!() };
                let args = self.row_items(items)?.into_iter().map(|a| a.0).collect();
                Ok(Node::NullTest { arg: Box::new(Node::RowExpr { args, explicit: true, names: vec![], nullable: false, ty: pgcat::RECORDOID, whole: None }), is_null: !negated, flat: false })
            }
            Expr::IsDistinctFrom { left, right, negated, .. } if matches!((&**left, &**right), (Expr::Row { .. }, Expr::Row { .. })) => {
                // make_row_distinct_op(): OR of the fields' IS DISTINCT FROM
                let (Expr::Row { items: l, .. }, Expr::Row { items: r, .. }) = (&**left, &**right) else { unreachable!() };
                let (l, r) = (self.row_items(l)?, self.row_items(r)?);
                if l.len() != r.len() {
                    return pg_err!(code::SYNTAX_ERROR, "unequal number of entries in row expressions");
                }
                let mut args = Vec::new();
                for ((a, ..), (b, ..)) in l.into_iter().zip(r) {
                    let Node::OpExpr { opno, ret, args: oa } = self.make_op("=", Some(a), b)? else { return Err(unsupported("IS DISTINCT FROM")) };
                    if ret != BOOLOID {
                        return pg_err!(code::DATATYPE_MISMATCH, "IS DISTINCT FROM requires = operator to yield boolean");
                    }
                    args.push(Node::DistinctExpr { opno, args: oa });
                }
                let d = if args.len() == 1 { args.pop().unwrap() } else { Node::BoolExpr { op: BoolOp::Or, args } };
                Ok(if *negated { Node::BoolExpr { op: BoolOp::Not, args: vec![d] } } else { d })
            }
            Expr::Exists { query, negated, .. } => {
                let q = self.ps.subquery(query)?;
                let s = Node::SubLink { kind: crate::plan::SubLinkKind::Exists, test: None, query: Box::new(q), ty: DataType::Bool };
                Ok(if *negated { Node::BoolExpr { op: BoolOp::Not, args: vec![s] } } else { s })
            }
            Expr::ScalarSubquery(query, loc) | Expr::ArraySubquery(query, loc) => {
                let q = self.ps.subquery(query)?;
                if q.columns.len() != 1 {
                    return Err(crate::analyze::errpos(PgError::new(code::SYNTAX_ERROR, "subquery must return only one column"), loc.get()));
                }
                let col = q.columns[0].ty.clone();
                let (kind, ty) = if matches!(e, Expr::ArraySubquery(..)) {
                    // (arrays make one with one more dimension)
                    let ty = match col {
                        DataType::Array(_) => col,
                        DataType::Unknown => DataType::Array(Box::new(DataType::Text)),
                        _ => DataType::Array(Box::new(col)),
                    };
                    (crate::plan::SubLinkKind::Array, ty)
                } else {
                    (crate::plan::SubLinkKind::Scalar, col)
                };
                Ok(Node::SubLink { kind, test: None, query: Box::new(q), ty })
            }
            Expr::InSubquery { expr, query, negated, loc } => {
                let s = self.transform_sublink_test(crate::plan::SubLinkKind::AnyTest, "=", expr, query, loc.get())?;
                Ok(if *negated { Node::BoolExpr { op: BoolOp::Not, args: vec![s] } } else { s })
            }
            Expr::AnyAllSubquery { op, left, query, all, loc } => {
                let kind = if *all { crate::plan::SubLinkKind::AllTest } else { crate::plan::SubLinkKind::AnyTest };
                self.transform_sublink_test(kind, op, left, query, loc.get())
            }
            Expr::Param(n, _) => self.ps.param_ref(*n),
            Expr::Literal(l, _) => Ok(self.make_const(l)),
            Expr::Cast { expr, type_name, .. } => self.transform_type_cast(expr, type_name),
            Expr::BinaryOp { op, left, right, .. } => match op.as_str() {
                "and" | "or" => {
                    let bop = if op == "and" { BoolOp::And } else { BoolOp::Or };
                    let ctx = if op == "and" { "AND" } else { "OR" };
                    // makeAndExpr()/makeOrExpr(): the grammar flattens a chain
                    // of the same operator on its left side
                    let mut items = vec![&**right];
                    let mut l = &**left;
                    while let Expr::BinaryOp { op: lop, left: ll, right: lr, .. } = l {
                        if lop != op {
                            break;
                        }
                        items.push(&**lr);
                        l = &**ll;
                    }
                    items.push(l);
                    items.reverse();
                    let mut args = Vec::new();
                    for x in items {
                        let n = self.transform_expr(x)?;
                        args.push(self.coerce_to_boolean(n, ctx, x.location())?);
                    }
                    Ok(Node::BoolExpr { op: bop, args })
                }
                _ => {
                    let l = self.transform_expr(left)?;
                    let r = self.transform_expr(right)?;
                    self.make_op(op, Some(l), r)
                }
            },
            Expr::UnaryOp { op, expr, .. } if op == "not" => {
                let n = self.transform_expr(expr)?;
                Ok(Node::BoolExpr { op: BoolOp::Not, args: vec![self.coerce_to_boolean(n, "NOT", expr.location())?] })
            }
            Expr::UnaryOp { op, expr, .. } => {
                let n = self.transform_expr(expr)?;
                self.make_op(op, None, n)
            }
            Expr::IsNull { expr, negated, .. } => Ok(Node::NullTest { arg: Box::new(self.transform_expr(expr)?), is_null: !negated, flat: false }),
            Expr::IsBool { expr, value, negated, .. } => {
                let (kind, ctx) = match (value, negated) {
                    (Some(true), false) => (BoolTestType::IsTrue, "IS TRUE"),
                    (Some(true), true) => (BoolTestType::IsNotTrue, "IS NOT TRUE"),
                    (Some(false), false) => (BoolTestType::IsFalse, "IS FALSE"),
                    (Some(false), true) => (BoolTestType::IsNotFalse, "IS NOT FALSE"),
                    (None, false) => (BoolTestType::IsUnknown, "IS UNKNOWN"),
                    (None, true) => (BoolTestType::IsNotUnknown, "IS NOT UNKNOWN"),
                };
                let n = self.transform_expr(expr)?;
                Ok(Node::BooleanTest { arg: Box::new(self.coerce_to_boolean(n, ctx, expr.location())?), kind })
            }
            Expr::IsDistinctFrom { left, right, negated, .. } => {
                // transformAExprDistinct(): an = operator relabeled
                let (l, r) = (self.transform_expr(left)?, self.transform_expr(right)?);
                let Node::OpExpr { opno, ret, args } = self.make_op("=", Some(l), r)? else {
                    return Err(unsupported("IS DISTINCT FROM"));
                };
                if ret != BOOLOID {
                    return pg_err!(code::DATATYPE_MISMATCH, "IS DISTINCT FROM requires = operator to yield boolean");
                }
                let d = Node::DistinctExpr { opno, args };
                Ok(if *negated { Node::BoolExpr { op: BoolOp::Not, args: vec![d] } } else { d })
            }
            Expr::Between { expr, low, high, negated, symmetric, .. } => {
                // transformAExprBetween(): a >= b AND a <= c / a < b OR a > c;
                // SYMMETRIC adds the same with b and c swapped (OR / AND)
                let (o1, o2, bop) = if *negated { ("<", ">", BoolOp::Or) } else { (">=", "<=", BoolOp::And) };
                let ctx = match (*negated, *symmetric) {
                    (false, false) => "BETWEEN",
                    (true, false) => "NOT BETWEEN",
                    (false, true) => "BETWEEN SYMMETRIC",
                    (true, true) => "NOT BETWEEN SYMMETRIC",
                };
                let mut pair = |lo: &Expr, hi: &Expr| -> PgResult<Node> {
                    let mut one = |op: &str, y: &Expr| {
                        let _level = crate::collate::enter();
                        let (x, y) = (self.transform_expr(expr)?, self.transform_expr(y)?);
                        self.make_op(op, Some(x), y)
                    };
                    let (a1, a2) = (one(o1, lo)?, one(o2, hi)?);
                    Ok(Node::BoolExpr { op: bop, args: vec![self.coerce_to_boolean(a1, ctx, None)?, self.coerce_to_boolean(a2, ctx, None)?] })
                };
                let first = pair(low, high)?;
                if !*symmetric {
                    return Ok(first);
                }
                let second = pair(high, low)?;
                let outer = if *negated { BoolOp::And } else { BoolOp::Or };
                Ok(Node::BoolExpr { op: outer, args: vec![first, second] })
            }
            Expr::InList { expr, list, negated, .. } => self.transform_in(expr, list, *negated),
            // transformAExprOpAny() / transformAExprOpAll(): make_scalar_array_op()
            Expr::AnyAll { op, left, right, all, .. } => {
                let (l, r) = (self.transform_expr(left)?, self.transform_expr(right)?);
                self.make_scalar_array_op(op, !*all, l, r)
            }
            Expr::Like { expr, pattern, case_insensitive, negated, .. } => {
                let op = match (case_insensitive, negated) {
                    (false, false) => "~~",
                    (false, true) => "!~~",
                    (true, false) => "~~*",
                    (true, true) => "!~~*",
                };
                let (l, r) = (self.transform_expr(expr)?, self.transform_expr(pattern)?);
            self.make_op(op, Some(l), r)
            }
            Expr::Case { operand, whens, else_expr, .. } => self.transform_case(operand.as_deref(), whens, else_expr.as_deref()),
            Expr::Func { name, args, star, distinct, filter, order_by, sql_syntax, within, loc } => {
                if name == "merge_action" && args.is_empty() {
                    // transformMergeSupportFunc(): a column that only the
                    // RETURNING list of MERGE has
                    let col = Expr::ColumnRef(vec![crate::analyze::MERGE.into(), name.clone()], *loc);
                    return self.transform_expr(&col).map_err(|_| crate::analyze::errpos(PgError::new(code::SYNTAX_ERROR, "MERGE_ACTION() can only be used in the RETURNING list of a MERGE command"), loc.get()));
                }
                if name == crate::grouping::GROUPING {
                    // transformGroupingFunc()
                    if args.len() > 31 {
                        return Err(crate::analyze::errpos(PgError::new("54023", "GROUPING must have fewer than 32 arguments"), loc.get()));
                    }
                    let level = self.ps.aggregate_level(e)?;
                    return if level > 0 { self.ps.outer_aggregate(level, e) } else { self.ps.grouping(args, loc.get()) };
                }
                let base = name.strip_prefix("pg_catalog.").unwrap_or(name);
                if crate::analyze::is_aggregate(base) || *within && pgcat::procs_called(base).iter().any(|p| p.kind == 'a') {
                    let level = self.ps.aggregate_level(e)?;
                    if level > 0 {
                        return self.ps.outer_aggregate(level, e);
                    }
                    return self.transform_aggregate(name, args, *star, *distinct, filter.as_deref(), order_by, *within).map_err(|e| if e.position.is_none() { crate::analyze::errpos(e, loc.get()) } else { e });
                }
                // aggregate syntax on a plain function: the binder's errors
                if *star || *distinct || *within || filter.is_some() || !order_by.is_empty() {
                    return self.ps.fallback(e);
                }
                self.transform_func(e, name, args, *sql_syntax)
            }
            Expr::Over { func, window, ignore_nulls } => self.transform_window_call(func, window.as_deref(), *ignore_nulls),
            Expr::Array(items, _) => self.transform_array(items, 0, 0, -1),
            Expr::Json(j, loc) => self.transform_json(j, *loc),
            Expr::Collate { expr, collation, .. } => {
                let arg = self.transform_expr(expr)?;
                // transformCollateClause(): LookupCollation(), then the type check
                let Some(collation) = crate::collate::lookup(collation)? else { return Err(crate::collate::no_collation(collation)) };
                let t = expr_type(&arg);
                if t != UNKNOWNOID && !type_is_collatable(t) {
                    return pg_err!(code::DATATYPE_MISMATCH, "collations are not supported by type {}", pgcat::format_type_be(t));
                }
                Ok(Node::CollateExpr { arg: Box::new(arg), collation })
            }
            _ => self.ps.fallback(e),
        }
    }

    /// The fields of a row, if they are known here
    /// (get_expr_result_tupdesc(), expandRecordVariable())
    fn fields_of(&self, n: &Node) -> Option<Vec<(String, DataType)>> {
        match n {
            Node::RowExpr { args, names, ty: pgcat::RECORDOID, .. } => names.iter().zip(args).map(|(n, a)| Some((n.clone(), DataType::from_oid(expr_type(a))?))).collect(),
            _ => match crate::pgtype::base_oid(expr_type(n)) {
                pgcat::RECORDOID => self.ps.record_fields(n),
                t => crate::pgtype::row_desc(t).map(|d| d.to_vec()),
            },
        }
    }

    fn field_node(n: &Node, field: usize, name: &str, ty: &DataType) -> Node {
        match n {
            Node::RowExpr { args, nullable: false, .. } if field < args.len() => args[field].clone(),
            n => Node::FieldSelect { arg: Box::new(n.clone()), field, name: name.to_string(), ty: ty.clone() },
        }
    }

    /// ParseComplexProjection() and unknown_attribute(); `e`: the row
    pub fn select_field(&mut self, n: Node, name: &str, e: &Expr) -> PgResult<Node> {
        let fields = self.fields_of(&n);
        if let Some(i) = fields.as_ref().and_then(|f| f.iter().position(|c| c.0 == name)) {
            return Ok(Self::field_node(&n, i, name, &fields.expect("just seen")[i].1));
        }
        let t = expr_type(&n);
        let called = crate::names::along_path(name);
        let row = Expr::Func { name: called.clone(), args: vec![e.clone()], star: false, distinct: false, filter: None, order_by: vec![], sql_syntax: false, within: false, loc: ast::Loc::NONE };
        if !pgcat::procs_called(&called).is_empty()
            && let Ok(f) = self.transform_expr(&row)
        {
            return Ok(f);
        }
        let b = crate::pgtype::base_oid(t);
        Err(crate::analyze::errpos(
            if b == pgcat::RECORDOID {
                PgError::new(code::UNDEFINED_COLUMN, format!("could not identify column \"{name}\" in record data type"))
            } else if crate::pgtype::row_desc(b).is_some() {
                PgError::new(code::UNDEFINED_COLUMN, format!("column \"{name}\" not found in data type {}", pgcat::format_type_be(t)))
            } else {
                PgError::new(code::WRONG_OBJECT_TYPE, format!("column notation .{name} applied to type {}, which is not a composite type", pgcat::format_type_be(t)))
            },
            e.location(),
        ))
    }

    /// ExpandRowReference(): (row).*
    pub fn expand_row(&mut self, e: &Expr) -> PgResult<Vec<(Node, String)>> {
        let n = self.transform_expr(e)?;
        let Some(fields) = self.fields_of(&n) else {
            let t = expr_type(&n);
            if crate::pgtype::base_oid(t) == pgcat::RECORDOID {
                return pg_err!(code::FEATURE_NOT_SUPPORTED, "record type has not been registered");
            }
            return pg_err!(code::WRONG_OBJECT_TYPE, "type {} is not composite", pgcat::format_type_be(t));
        };
        Ok(fields.iter().enumerate().map(|(i, (name, ty))| (Self::field_node(&n, i, name, ty), name.clone())).collect())
    }

    /// rel.f where rel has no column f: f(rel)
    fn function_of_row(&mut self, parts: &[String]) -> Option<Node> {
        let (name, rel) = parts.split_last()?;
        let called = crate::names::along_path(name);
        if name == "*" || pgcat::procs_called(&called).is_empty() {
            return None;
        }
        let row = self.ps.column_ref(rel).ok()?;
        if crate::pgtype::row_desc(crate::pgtype::base_oid(expr_type(&row))).is_none() && expr_type(&row) != pgcat::RECORDOID {
            return None;
        }
        let call = Expr::Func { name: called, args: vec![Expr::ColumnRef(rel.to_vec(), ast::Loc::NONE)], star: false, distinct: false, filter: None, order_by: vec![], sql_syntax: false, within: false, loc: ast::Loc::NONE };
        self.transform_expr(&call).ok()
    }

    /// transformContainerSubscripts(): the subscripts of an array are
    /// coerced to int4
    fn transform_subscripts(&mut self, expr: &Expr, subs: &[crate::ast::Sub<Expr>]) -> PgResult<Node> {
        let c = self.transform_expr(expr)?;
        let ct = crate::pgtype::base_oid(expr_type(&c));
        // arrays, the int2vector/oidvector types, and name (a fixed-length
        // array of "char", typsubscript raw_array_subscript_handler)
        let elem_ty = if ct == 19 { Some(DataType::QChar) } else { DataType::from_oid(ct).and_then(|t| if let DataType::Geo(g) = t { crate::adt::geo::element_type(g) } else { t.elem_type() }) };
        // jsonb_subscript_transform(): int4 or text subscripts
        if ct == 3802 {
            let mut out = vec![];
            for sub in subs {
                if let Some(e) = sub.upper.as_ref().or(sub.lower.as_ref()).filter(|_| sub.slice) {
                    return Err(crate::analyze::errpos(PgError::new(code::DATATYPE_MISMATCH, "jsonb subscript does not support slices"), e.location()));
                }
                let Some(index) = &sub.upper else { return pg_err!(code::DATATYPE_MISMATCH, "jsonb subscript does not support slices") };
                let i = self.transform_apart(index)?;
                let it = expr_type(&i);
                let int = matches!(it, 21 | 23);
                let (want, ctx) = if int { (INT4OID, CoercionContext::Assignment) } else { (pgcat::TEXTOID, CoercionContext::Implicit) };
                let i = if it == want { Some(i) } else { self.coerce_to_target_type(i, it, want, -1, ctx, CoercionForm::ImplicitCast)? };
                let Some(i) = i else {
                    return Err(crate::analyze::errpos(
                        PgError::new(code::DATATYPE_MISMATCH, format!("subscript type {} is not supported", pgcat::format_type_be(it)))
                            .with_hint("jsonb subscript must be coercible to either integer or text."),
                        index.location(),
                    ));
                };
                out.push(crate::ast::Sub { slice: false, lower: None, upper: Some(i) });
            }
            return Ok(Node::SubscriptingRef { container: Box::new(c), subs: out, ty: DataType::Jsonb });
        }
        let Some(elem_ty) = elem_ty else {
            return Err(crate::analyze::errpos(
                PgError::new(code::DATATYPE_MISMATCH, format!("cannot subscript type {} because it does not support subscripting", pgcat::format_type_be(ct))),
                expr.location(),
            ));
        };
        // array_subscript_transform(): with a slice among them, [n] is [1:n]
        let slice = subs.iter().any(|s| s.slice);
        let mut int = |e: &Expr| -> PgResult<Node> {
            let i = self.transform_apart(e)?;
            let it = expr_type(&i);
            self.coerce_to_target_type(i, it, INT4OID, -1, CoercionContext::Assignment, CoercionForm::ImplicitCast)
                .map_err(|x| if crate::analyze::is_input_error(&x) { crate::analyze::errpos(x, e.location()) } else { x })?
                .ok_or_else(|| crate::analyze::errpos(PgError::new(code::DATATYPE_MISMATCH, "array subscript must have type integer"), e.location()))
        };
        let mut out = vec![];
        for s in subs {
            let lower = match &s.lower {
                Some(e) => Some(int(e)?),
                None if slice && !s.slice => Some(Node::Const { ty: INT4OID, typmod: -1, value: Datum::Int4(1) }),
                None => None,
            };
            out.push(crate::ast::Sub { slice, lower, upper: s.upper.as_ref().map(&mut int).transpose()? });
        }
        if subs.len() > crate::adt::arrays::MAXDIM {
            return pg_err!(code::PROGRAM_LIMIT_EXCEEDED, "number of array dimensions ({}) exceeds the maximum allowed ({})", subs.len(), crate::adt::arrays::MAXDIM);
        }
        // (that of a vector is an array)
        let ty = if !slice {
            elem_ty
        } else if matches!(ct, 22 | pgcat::OIDVECTOROID) {
            DataType::Array(Box::new(elem_ty))
        } else {
            DataType::from_oid(ct).unwrap_or(DataType::Text)
        };
        Ok(Node::SubscriptingRef { container: Box::new(c), subs: out, ty })
    }

    /// transformSubLink() for ANY, ALL and a row compared with a subquery:
    /// the test on a row of the subquery, whose columns are PARAM_SUBLINKs
    fn transform_sublink_test(&mut self, kind: crate::plan::SubLinkKind, op: &str, left: &Expr, query: &ast::SelectStmt, loc: Option<usize>) -> PgResult<Node> {
        use crate::analyze::errpos;
        use crate::plan::{BExpr, Plan, SubLinkKind};
        let mut q = self.ps.subquery(query)?;
        let l = match left {
            Expr::Row { items, .. } => self.row_items(items)?,
            e => vec![(self.transform_apart(e)?, if matches!(e, Expr::Literal(Literal::String(_), _)) { e.location() } else { None }, crate::collate::last())],
        };
        let (have, want) = (q.columns.len(), l.len());
        if have != want {
            return Err(errpos(PgError::new(code::SYNTAX_ERROR, format!("subquery has too {} columns", if have > want { "many" } else { "few" })), loc));
        }
        let right: Vec<Item> = q.columns.iter().enumerate().map(|(index, c)| (Node::SubValue { index, ty: c.ty.clone() }, None, if c.collation.strength == crate::collate::Strength::Conflict { Default::default() } else { crate::collate::State::implicit(c.collation.of(&c.ty), None) })).collect();
        let mixed = Self::row_collations(&l, &right)?;
        let test = self.row_comparison(op, l, right).map_err(|e| errpos(e, loc))?;
        // subplan_is_hashable(), testexpr_is_hashable(): columns that are
        // equal to values of their own type can be looked up
        if kind == SubLinkKind::AnyTest && op == "=" && !self.ps.deparsing() {
            let ops = match &test {
                Node::BoolExpr { args, .. } => args.clone(),
                n => vec![n.clone()],
            };
            let mut keys = Vec::new();
            let mut types = Vec::new();
            for ((o, c), mixed) in ops.iter().zip(&q.columns).zip(mixed) {
                let o = if let Node::Collated { arg, .. } = o { arg } else { o };
                let Node::OpExpr { args, .. } = o else { break };
                let (a, b) = (expr_type(&args[0]), expr_type(&args[1]));
                // int4 = int8 and the like: as the type that has both
                let common = if a == b { Some(a) } else { self.select_common_type(&args[..], "IN", &[]).ok() };
                let Some(ty) = common.and_then(DataType::from_oid) else { break };
                keys.push(if a == ty.oid() { args[0].clone() } else { self.coerce_to_common_type(args[0].clone(), ty.oid(), "IN")? });
                if mixed && let Some(k) = keys.pop() {
                    keys.push(Node::Collated { arg: Box::new(k), ctype: crate::collate::Ctype::Unknown, what: "string hashing", collation: 0 });
                }
                types.push(if c.ty.oid() == ty.oid() { c.ty.clone() } else { ty });
            }
            if keys.len() == have {
                if q.columns.iter().zip(&types).any(|(c, t)| c.ty != *t) {
                    let plan = std::mem::replace(&mut q.plan, Plan::Result);
                    let exprs = q
                        .columns
                        .iter()
                        .zip(&types)
                        .enumerate()
                        .map(|(i, (c, t))| if c.ty == *t { BExpr::Column(i) } else { BExpr::Cast { expr: Box::new(BExpr::Column(i)), from: c.ty.clone(), to: t.clone(), explicit: false } })
                        .collect();
                    q.plan = Plan::Project { input: Box::new(plan), exprs };
                    q.columns.iter_mut().zip(types).for_each(|(c, t)| c.ty = t);
                }
                let test = if have == 1 {
                    keys.pop().expect("one column")
                } else {
                    let names = (1..=have).map(|i| format!("f{i}")).collect();
                    Node::RowExpr { args: keys, explicit: true, names, nullable: false, ty: pgcat::RECORDOID, whole: None }
                };
                return Ok(Node::SubLink { kind: SubLinkKind::Any, test: Some(Box::new(test)), query: Box::new(q), ty: DataType::Bool });
            }
        }
        Ok(Node::SubLink { kind, test: Some(Box::new(test)), query: Box::new(q), ty: DataType::Bool })
    }

    /// make_row_comparison_op(): = is the AND of the fields' =, <> the OR of
    /// their <>, and the ordering operators a RowCompareExpr
    /// The fields of a row constructor (transformExpressionList: name.*
    /// stands for its columns), and where a literal among them is
    fn row_items(&mut self, items: &[Expr]) -> PgResult<Vec<Item>> {
        let mut out = Vec::new();
        for i in items {
            let star = matches!(i, Expr::ColumnRef(p, _) if p.len() > 1 && p.last().is_some_and(|l| l == "*"));
            // an argument whose type is composite
            if let Expr::ColumnRef(p, loc) = i
                && star
                && let row = Expr::ColumnRef(p[..p.len() - 1].to_vec(), *loc)
                && let Ok(n) = self.transform_expr(&row)
                && !matches!(n, Node::RowExpr { .. })
                && self.fields_of(&n).is_some()
            {
                out.extend(self.expand_row(&row)?.into_iter().map(|(n, _)| (n, None, Default::default())));
                continue;
            }
            if let Expr::ColumnRef(p, _) = i
                && star
                && let Some(fields) = self.ps.star(p)?
            {
                out.extend(fields.into_iter().map(|n| (n, None, Default::default())));
                continue;
            }
            if let Expr::Field { expr, name, .. } = i
                && name == "*"
            {
                out.extend(self.expand_row(expr)?.into_iter().map(|(n, _)| (n, None, Default::default())));
                continue;
            }
            match self.transform_apart(i)? {
                Node::RowExpr { args, explicit: false, .. } if star => out.extend(args.into_iter().map(|n| (n, None, Default::default()))),
                n => out.push((n, if matches!(i, Expr::Literal(Literal::String(_), _)) { i.location() } else { None }, crate::collate::last())),
            }
        }
        Ok(out)
    }

    /// The fields of two rows are compared by pairs, each with a collation of
    /// its own: has a pair none?
    fn row_collations(l: &[Item], r: &[Item]) -> PgResult<Vec<bool>> {
        l.iter()
            .zip(r)
            .map(|(a, b)| {
                let mut s = a.2;
                s.merge(b.2)?;
                Ok(s.strength == crate::collate::Strength::Conflict)
            })
            .collect()
    }

    fn row_comparison(&mut self, op: &str, l: Vec<Item>, r: Vec<Item>) -> PgResult<Node> {
        if l.len() != r.len() {
            return pg_err!(code::SYNTAX_ERROR, "unequal number of entries in row expressions");
        }
        if l.is_empty() {
            return pg_err!(code::FEATURE_NOT_SUPPORTED, "cannot compare rows of zero length");
        }
        let single = l.len() == 1;
        let mixed = Self::row_collations(&l, &r)?;
        let mut ops = Vec::new();
        let mut eqs = Vec::new();
        for (((x, a, _), (y, b, _)), mixed) in l.into_iter().zip(r).zip(mixed) {
            // a literal field fails its input at its own location
            let lit = a.or(b);
            let c = self
                .make_op(op, Some(x.clone()), y.clone())
                .map_err(|e| if crate::analyze::is_input_error(&e) { crate::analyze::errpos(e, lit) } else { e })?;
            if expr_type(&c) != BOOLOID {
                return pg_err!(code::DATATYPE_MISMATCH, "row comparison operator must yield type boolean, not type {}", pgcat::format_type_be(expr_type(&c)));
            }
            if returns_set(&c) {
                return pg_err!(code::DATATYPE_MISMATCH, "row comparison operator must not return a set");
            }
            // (the executor finds that out)
            let undecided = |n: Node| if mixed { Node::Collated { arg: Box::new(n), ctype: crate::collate::Ctype::Unknown, what: "string comparison", collation: 0 } } else { n };
            ops.push(undecided(c));
            if matches!(op, "<" | "<=" | ">" | ">=") && !single {
                eqs.push(undecided(self.make_op("=", Some(x), y)?));
            }
        }
        match op {
            _ if single => Ok(ops.pop().unwrap()),
            "=" => Ok(Node::BoolExpr { op: BoolOp::And, args: ops }),
            "<>" => Ok(Node::BoolExpr { op: BoolOp::Or, args: ops }),
            "<" | "<=" | ">" | ">=" => Ok(Node::RowCompare { op: op.to_string(), eqs, ops }),
            _ => Err(PgError::new(code::FEATURE_NOT_SUPPORTED, format!("could not determine interpretation of row comparison operator {op}"))
                .with_hint("Row comparison operators must be associated with btree operator families.")),
        }
    }

    /// ParseFuncOrColumn() for an aggregate and transformAggregateCall():
    /// an Aggref over the transformed arguments, ORDER BY items and FILTER
    #[allow(clippy::too_many_arguments)]
    fn transform_aggregate(&mut self, qualified: &str, args: &[Expr], star: bool, distinct: bool, filter: Option<&Expr>, order_by: &[ast::OrderItem], within: bool) -> PgResult<Node> {
        use crate::analyze::{errpos, first_agg_location};
        use pgcat::parse_func::{FuncDetail, func_get_detail, func_lookup_error};
        let name = qualified.strip_prefix("pg_catalog.").unwrap_or(qualified);
        self.ps.begin_aggregate()?;
        let srfs = self.ps.last_srf().0;
        // the direct arguments of an ordered-set aggregate are evaluated
        // once for each group, so they see what the select list sees
        let mut direct = Vec::new();
        let mut ungrouped = None;
        if within {
            self.ps.end_aggregate();
            for a in args {
                if crate::analyze::contains_window(a) {
                    return Err(errpos(PgError::new(code::GROUPING_ERROR, "aggregate function calls cannot contain window function calls"), crate::analyze::first_window_location(a)));
                }
                if self.ps.own_aggregate(a) {
                    return Err(errpos(PgError::new(code::GROUPING_ERROR, "aggregate function calls cannot be nested"), first_agg_location(a)));
                }
                // (that is found after what is wrong with the call)
                let n = match self.transform_expr(a) {
                    Err(e) if e.sqlstate == code::GROUPING_ERROR => {
                        ungrouped = Some(e);
                        self.ps.begin_aggregate()?;
                        let n = self.transform_expr(a);
                        self.ps.end_aggregate();
                        n?
                    }
                    n => n?,
                };
                direct.push(n);
            }
            self.ps.begin_aggregate()?;
        }
        let direct_args = args;
        let args = if within { &[] } else { args };
        let r = (|| -> PgResult<(Vec<Node>, Vec<(Node, bool, bool)>, Option<Box<Node>>)> {
            // check_agg_arguments(): no aggregate inside an aggregate
            let nested = |e: &Expr| errpos(PgError::new(code::GROUPING_ERROR, "aggregate function calls cannot be nested"), first_agg_location(e));
            let mut nodes = Vec::new();
            for a in args.iter().chain(order_by.iter().map(|o| &o.expr)) {
                if crate::analyze::contains_window(a) {
                    return Err(errpos(PgError::new(code::GROUPING_ERROR, "aggregate function calls cannot contain window function calls"), crate::analyze::first_window_location(a)));
                }
            }
            if let Some(f) = filter
                && crate::analyze::contains_window(f) {
                    return Err(errpos(PgError::new("42P20", "window functions are not allowed in FILTER"), crate::analyze::first_window_location(f)));
                }
            for a in args {
                if self.ps.own_aggregate(a) {
                    return Err(nested(a));
                }
                nodes.push(self.transform_expr(if let Expr::Variadic(x) = a { x } else { a })?);
            }
            let mut order = Vec::new();
            for o in order_by {
                if self.ps.own_aggregate(&o.expr) {
                    return Err(nested(&o.expr));
                }
                let n = self.transform_apart(&o.expr)?;
                crate::collate::last().settled()?;
                let desc = match DataType::from_oid(expr_type(&n)) {
                    Some(t) => crate::analyze::sort_desc(o, if t == DataType::Unknown { &DataType::Text } else { &t })?,
                    None => o.desc,
                };
                order.push((n, desc, o.nulls_first.unwrap_or(desc)));
            }
            if distinct
                && let Some(o) = order_by.iter().find(|o| !args.contains(&o.expr)) {
                    return Err(errpos(PgError::new(code::INVALID_COLUMN_REFERENCE, "in an aggregate with DISTINCT, ORDER BY expressions must appear in argument list"), o.expr.location()));
                }
            let f = match filter {
                Some(f) if self.ps.own_aggregate(f) => return Err(errpos(PgError::new(code::GROUPING_ERROR, "aggregate functions are not allowed in FILTER"), first_agg_location(f))),
                Some(f) => {
                    self.ps.begin_filter();
                    let n = self.transform_apart(f);
                    self.ps.end_filter();
                    Some(Box::new(self.coerce_to_boolean(n?, "FILTER", f.location())?))
                }
                None => None,
            };
            self.no_srf(srfs, "aggregate function calls cannot contain set-returning function calls".into())?;
            Ok((nodes, order, f))
        })();
        self.ps.end_aggregate();
        let (mut nodes, mut order, filter) = r?;
        let _ = star;
        let ndirect = direct.len();
        if within {
            nodes = direct.into_iter().chain(order.iter().map(|o| o.0.clone())).collect();
        }
        // func_get_detail(): the pg_aggregate entry decides the argument and
        // result types (count(*) is count())
        let mut oids: Vec<u32> = nodes.iter().map(expr_type).collect();
        let func_variadic = matches!(args.last(), Some(Expr::Variadic(_)));
        let m = match func_get_detail(name, &oids, false, !func_variadic, true)? {
            FuncDetail::Found(m) if m.proc.kind == 'a' => m,
            FuncDetail::Found(m) if m.proc.kind == 'w' => return pg_err!(code::WRONG_OBJECT_TYPE, "window function {name} requires an OVER clause"),
            d @ (FuncDetail::NotFound { .. } | FuncDetail::Multiple) => return Err(func_lookup_error(name, &oids, &d)),
            d => return Err(func_lookup_error(name, &oids, &d)),
        };
        let sortable = |n: &Node, ordering, loc| match DataType::from_oid(expr_type(n)) {
            Some(t) => crate::analyze::check_sortable(&t, ordering, loc),
            None => Ok(()),
        };
        check_within_group(name, &m, &oids, within, false, order.len())?;
        if let Some(e) = ungrouped {
            return Err(if e.message.contains("must appear in the GROUP BY clause") { e.with_detail("Direct arguments of an ordered-set aggregate must use only grouped columns.") } else { e });
        }
        // unify_hypothetical_args()
        if within && pgcat::aggregate(m.proc.oid).is_some_and(|a| a.kind == 'h') {
            for h in ndirect.saturating_sub(order.len())..ndirect {
                let a = h + order.len();
                if m.true_typeids[h] != pgcat::ANYOID {
                    continue;
                }
                let common = self.select_common_type(&[nodes[a].clone(), nodes[h].clone()], "WITHIN GROUP", &[order_by[a - ndirect].expr.location(), direct_args[h].location()])?;
                for i in [h, a] {
                    let taken = std::mem::replace(&mut nodes[i], Node::Const { ty: UNKNOWNOID, typmod: -1, value: Datum::Null });
                    let at = if i == h { direct_args[h].location() } else { order_by[a - ndirect].expr.location() };
                    nodes[i] = self.coerce_type(taken, oids[i], common, -1, CoercionContext::Implicit, CoercionForm::ImplicitCast).map_err(|e| if crate::analyze::is_input_error(&e) { errpos(e, at) } else { e })?;
                    oids[i] = common;
                }
            }
        }
        for ((n, ..), o) in order.iter_mut().zip(&nodes[ndirect..]).filter(|_| within) {
            *n = o.clone();
        }
        for ((n, ..), o) in order.iter().zip(order_by) {
            sortable(n, true, o.expr.location())?;
        }
        if distinct {
            for (n, a) in nodes.iter().zip(args) {
                sortable(n, false, a.location())?;
            }
        }
        let mut declared = m.true_typeids.clone();
        let ret = pgcat::parse_coerce::enforce_generic_type_consistency(&oids, &mut declared, m.proc.ret, false)?;
        // make_fn_arguments(): unknown literals become the declared type
        // (and exec_aggref() casts the others)
        if within {
            let lits: Vec<Option<usize>> = direct_args.iter().chain(order_by.iter().map(|o| &o.expr)).map(Expr::location).collect();
            nodes = self.make_fn_arguments(nodes, &oids, &declared, &lits)?;
        }
        for (i, n) in nodes.iter_mut().enumerate() {
            if oids[i] == UNKNOWNOID && declared.get(i).is_some_and(|d| *d != UNKNOWNOID && *d != pgcat::ANYOID) {
                let taken = std::mem::replace(n, Node::Const { ty: UNKNOWNOID, typmod: -1, value: Datum::Null });
                *n = self.coerce_type(taken, UNKNOWNOID, declared[i], -1, CoercionContext::Implicit, CoercionForm::ImplicitCast)?;
            }
        }
        // the variadic arguments become an array, except for VARIADIC "any"
        if !within && m.nvargs > 0 && m.vatype != pgcat::ANYOID && m.proc.oid >= pgcat::FIRST_NORMAL_OID {
            let start = nodes.len() - m.nvargs;
            let elem = declared.get(start).copied().filter(|d| !pgcat::parse_coerce::is_polymorphic_type(*d)).unwrap_or_else(|| expr_type(&nodes[start]));
            let elements = nodes.drain(start..).collect::<Vec<_>>();
            let actual: Vec<u32> = elements.iter().map(expr_type).collect();
            let elements = self.make_fn_arguments(elements, &actual, &vec![elem; actual.len()], &[])?;
            declared.truncate(start);
            declared.push(pgcat::get_array_type(elem));
            nodes.push(Node::ArrayExpr { array_ty: pgcat::get_array_type(elem), elem_ty: elem, elements, multidims: false });
        }
        let direct = within.then(|| nodes.drain(..ndirect).collect());
        for ((n, ..), a) in order.iter_mut().zip(&nodes).filter(|_| within) {
            *n = a.clone();
        }
        Ok(Node::Aggref { aggfnoid: m.proc.oid, name: name.to_string(), direct, args: nodes, order, distinct, filter, declared, ret })
    }

    /// ParseFuncOrColumn() for a call with OVER (or RESPECT/IGNORE NULLS)
    /// and transformWindowFuncCall()
    fn transform_window_call(&mut self, func: &Expr, window: Option<&ast::WindowSpec>, ignore_nulls: Option<bool>) -> PgResult<Node> {
        use crate::analyze::{contains_agg, contains_window, errpos, first_agg_location, first_window_location};
        use pgcat::parse_func::{FuncDetail, func_get_detail, func_lookup_error};
        let Expr::Func { name, args, star, distinct, filter, order_by, within, loc, .. } = func else {
            return Err(unsupported("OVER on this expression"));
        };
        let at = loc.get();
        let fname = name.strip_prefix("pg_catalog.").unwrap_or(name);
        let procs = pgcat::procs_called(name);
        if !procs.is_empty() && !procs.iter().any(|p| p.kind == 'w' || p.kind == 'a') {
            // a plain function: its own errors first, then the OVER one
            if *star || *distinct || *within || filter.is_some() || !order_by.is_empty() {
                return self.ps.fallback(func);
            }
            self.transform_expr(func)?;
            let msg = if window.is_some() {
                format!("OVER specified, but {fname} is not a window function nor an aggregate function")
            } else {
                format!("RESPECT/IGNORE NULLS specified, but {fname} is not a window function")
            };
            return Err(errpos(PgError::new(code::WRONG_OBJECT_TYPE, msg), at));
        }
        let mut nodes = Vec::new();
        let srfs = self.ps.last_srf().0;
        for a in args {
            if matches!(a, Expr::Variadic(_)) {
                return pg_err!(code::FEATURE_NOT_SUPPORTED, "VARIADIC in window function calls is not implemented yet");
            }
            nodes.push(self.transform_expr(a)?);
        }
        for o in order_by.iter().filter(|_| *within) {
            nodes.push(self.transform_expr(&o.expr)?);
        }
        // EXPR_KIND_FILTER
        let filter_node = match filter {
            Some(f) if contains_agg(f) => return Err(errpos(PgError::new(code::GROUPING_ERROR, "aggregate functions are not allowed in FILTER"), first_agg_location(f))),
            Some(f) if contains_window(f) => return Err(errpos(PgError::new("42P20", "window functions are not allowed in FILTER"), first_window_location(f))),
            Some(f) => {
                self.ps.begin_filter();
                let n = self.transform_apart(f);
                self.ps.end_filter();
                Some(Box::new(self.coerce_to_boolean(n?, "FILTER", f.location())?))
            }
            None => None,
        };
        let oids: Vec<u32> = nodes.iter().map(expr_type).collect();
        let m = match func_get_detail(fname, &oids, false, true, true)? {
            FuncDetail::Found(m) if m.proc.kind == 'w' || m.proc.kind == 'a' => m,
            d => return Err(func_lookup_error(fname, &oids, &d)),
        };
        let winagg = m.proc.kind == 'a';
        let werr = |c: &'static str, m: String| Err(errpos(PgError::new(c, m), at));
        if winagg {
            check_within_group(fname, &m, &oids, *within, window.is_some(), order_by.len()).map_err(|e| errpos(e, at))?;
        }
        if winagg && ignore_nulls.is_some() {
            return werr(code::WRONG_OBJECT_TYPE, "aggregate functions do not accept RESPECT/IGNORE NULLS".into());
        }
        let Some(window) = window else {
            return werr(code::WRONG_OBJECT_TYPE, format!("window function {fname} requires an OVER clause"));
        };
        if *within {
            return werr(code::WRONG_OBJECT_TYPE, format!("window function {fname} cannot have WITHIN GROUP"));
        }
        if *distinct {
            return werr(code::FEATURE_NOT_SUPPORTED, "DISTINCT is not implemented for window functions".into());
        }
        if winagg && nodes.is_empty() && !*star {
            return werr(code::WRONG_OBJECT_TYPE, format!("{fname}(*) must be used to call a parameterless aggregate function"));
        }
        if !order_by.is_empty() {
            return werr(code::FEATURE_NOT_SUPPORTED, "aggregate ORDER BY is not implemented for window functions".into());
        }
        if !winagg && filter.is_some() {
            return werr(code::FEATURE_NOT_SUPPORTED, "FILTER is not implemented for non-aggregate window functions".into());
        }
        self.no_srf(srfs, "window function calls cannot contain set-returning function calls".into())?;
        // transformWindowFuncCall()
        if let Some(inner) = args.iter().find(|a| contains_window(a)) {
            return Err(errpos(PgError::new("42P20", "window function calls cannot be nested"), first_window_location(inner)));
        }
        self.ps.begin_window().map_err(|e| errpos(e, at))?;
        let winref = self.ps.window_ref(window)?;
        let mut declared = m.true_typeids.clone();
        let ret = pgcat::parse_coerce::enforce_generic_type_consistency(&oids, &mut declared, m.proc.ret, false)?;
        Ok(Node::WindowFunc {
            winfnoid: m.proc.oid,
            name: fname.to_string(),
            args: nodes,
            filter: filter_node,
            winref,
            winagg,
            ignore_nulls,
            declared,
            ret,
        })
    }

    /// make_const()
    fn make_const(&mut self, l: &Literal) -> Node {
        let (d, ty) = crate::analyze::literal_datum(l);
        let oid = if ty == DataType::Unknown { UNKNOWNOID } else { ty.oid() };
        Node::Const { ty: oid, typmod: -1, value: d }
    }

    /// transformTypeCast()
    fn transform_type_cast(&mut self, arg: &Expr, tn: &ast::TypeName) -> PgResult<Node> {
        let target = tn.resolve().map_err(|e| crate::analyze::errpos(e, tn.loc.get()))?;
        let (toid, tmod) = (target.oid(), crate::syscat::typmod_of(&target));
        let base = crate::pgtype::base_type(&target);
        let expr = match (arg, base.elem_type()) {
            (Expr::Array(items, _), Some(elem)) => self.transform_array(items, base.oid(), elem.oid(), crate::syscat::typmod_of(&base))?,
            _ => self.transform_expr(arg)?,
        };
        let input = expr_type(&expr);
        if let (Expr::Row { items, .. }, pgcat::RECORDOID, Some(want)) = (arg, input, crate::pgtype::row_desc(toid)) {
            let locs: Vec<Option<usize>> = items.iter().map(|i| i.location()).collect();
            return self.coerce_record_to_complex(expr, toid, &want, CoercionContext::Explicit, if locs.len() == want.len() { &locs } else { &[] });
        }
        match self.coerce_to_target_type(expr, input, toid, tmod, CoercionContext::Explicit, CoercionForm::ExplicitCast)? {
            Some(n) => Ok(n),
            None => pg_err!(code::CANNOT_COERCE, "cannot cast type {} to {}", pgcat::format_type_be(input), pgcat::format_type_be(toid)),
        }
    }

    /// transformArrayExpr(); array_ty 0: from the elements
    fn transform_array(&mut self, items: &[Expr], array_ty: u32, elem_ty: u32, typmod: i32) -> PgResult<Node> {
        let locs: Vec<Option<usize>> = items.iter().map(|x| x.location()).collect();
        let mut multidims = false;
        let mut elems = Vec::new();
        for e in items {
            if let Expr::Array(sub, _) = e {
                elems.push(self.transform_array(sub, array_ty, elem_ty, typmod)?);
                multidims = true;
            } else {
                let n = self.transform_expr(e)?;
                let t = expr_type(&n);
                if !multidims && t != 22 && t != pgcat::OIDVECTOROID && pgcat::get_element_type(t) != 0 {
                    multidims = true;
                }
                elems.push(n);
            }
        }
        let (array_ty, elem_ty, coerce_to, hard) = if array_ty != 0 {
            (array_ty, elem_ty, if multidims { array_ty } else { elem_ty }, true)
        } else {
            if elems.is_empty() {
                return Err(PgError::new(code::INDETERMINATE_DATATYPE, "cannot determine type of empty array")
                    .with_hint("Explicitly cast to the desired type, for example ARRAY[]::integer[]."));
            }
            let common = self.select_common_type(&elems, "ARRAY", &locs)?;
            if multidims {
                (common, pgcat::get_element_type(common), common, false)
            } else {
                (pgcat::get_array_type(common), common, common, false)
            }
        };
        let mut out = Vec::new();
        for e in elems {
            let t = expr_type(&e);
            out.push(if hard {
                match self.coerce_to_target_type(e, t, coerce_to, typmod, CoercionContext::Explicit, CoercionForm::ExplicitCast)? {
                    Some(n) => n,
                    None => return pg_err!(code::CANNOT_COERCE, "cannot cast type {} to {}", pgcat::format_type_be(t), pgcat::format_type_be(coerce_to)),
                }
            } else {
                self.coerce_to_common_type(e, coerce_to, "ARRAY")?
            });
        }
        Ok(Node::ArrayExpr { array_ty, elem_ty, elements: out, multidims })
    }

    /// select_common_type() over nodes
    /// select_common_type() over nodes; the error points at the conflicting
    /// input (`locs` are the inputs' exprLocation())
    fn select_common_type(&mut self, nodes: &[Node], context: &str, locs: &[Option<usize>]) -> PgResult<u32> {
        let types: Vec<u32> = nodes.iter().map(expr_type).collect();
        pgcat::parse_coerce::select_common_type_from_oids(&types).map_err(|(a, b)| {
            let i = types.iter().skip(1).position(|o| *o == b).map(|i| i + 1);
            let e = PgError::new(code::DATATYPE_MISMATCH, format!("{context} types {} and {} cannot be matched", pgcat::format_type_be(a), pgcat::format_type_be(b)));
            crate::analyze::errpos(e, i.and_then(|i| locs.get(i).copied().flatten()))
        })
    }

    /// coerce_to_common_type()
    fn coerce_to_common_type(&mut self, n: Node, target: u32, context: &str) -> PgResult<Node> {
        let input = expr_type(&n);
        if input == target {
            return Ok(n);
        }
        if can_coerce_type(input, target, CoercionContext::Implicit) {
            self.coerce_type(n, input, target, -1, CoercionContext::Implicit, CoercionForm::ImplicitCast)
        } else {
            pg_err!(code::CANNOT_COERCE, "{context} could not convert type {} to {}", pgcat::format_type_be(input), pgcat::format_type_be(target))
        }
    }

    /// coerce_to_boolean()
    /// coerce_to_boolean(); `loc` is the argument's exprLocation()
    fn coerce_to_boolean(&mut self, n: Node, context: &str, loc: Option<usize>) -> PgResult<Node> {
        let input = expr_type(&n);
        if input == BOOLOID {
            if returns_set(&n) {
                return Err(crate::analyze::errpos(PgError::new(code::DATATYPE_MISMATCH, format!("argument of {context} must not return a set")), loc));
            }
            return Ok(n);
        }
        let r = match self.coerce_to_target_type(n, input, BOOLOID, -1, CoercionContext::Assignment, CoercionForm::ImplicitCast) {
            Ok(Some(n)) => Ok(n),
            Ok(None) => pg_err!(code::DATATYPE_MISMATCH, "argument of {context} must be type boolean, not type {}", pgcat::format_type_be(input)),
            Err(e) => Err(e),
        };
        r.map_err(|e| crate::analyze::errpos(e, loc))
    }

    /// coerce_to_target_type(): None when no coercion exists
    pub fn coerce_to_target_type(&mut self, n: Node, exprtype: u32, target: u32, typmod: i32, ccontext: CoercionContext, cformat: CoercionForm) -> PgResult<Option<Node>> {
        if !can_coerce_type(exprtype, target, ccontext) {
            return Ok(None);
        }
        // a COLLATE clause stays outermost
        if let Node::CollateExpr { arg, collation } = n {
            let inner = self.coerce_to_target_type(*arg, exprtype, target, typmod, ccontext, cformat)?;
            return Ok(inner.map(|i| if type_is_collatable(target) { Node::CollateExpr { arg: Box::new(i), collation } } else { i }));
        }
        let before = n.clone();
        let r = self.coerce_type(n, exprtype, target, typmod, ccontext, cformat)?;
        let hide = r != before && !matches!(r, Node::Const { .. });
        Ok(Some(self.coerce_type_typmod(r, target, typmod, ccontext, cformat, hide)?))
    }

    /// coerce_type()
    pub fn coerce_type(&mut self, n: Node, input: u32, target: u32, typmod: i32, ccontext: CoercionContext, cformat: CoercionForm) -> PgResult<Node> {
        use pgcat::*;
        if target == input {
            return Ok(n);
        }
        if matches!(target, ANYOID | ANYELEMENTOID | ANYNONARRAYOID | ANYCOMPATIBLEOID | ANYCOMPATIBLENONARRAYOID) {
            return Ok(n);
        }
        if matches!(target, ANYARRAYOID | ANYENUMOID | ANYRANGEOID | ANYMULTIRANGEOID | ANYCOMPATIBLEARRAYOID | ANYCOMPATIBLERANGEOID | ANYCOMPATIBLEMULTIRANGEOID)
            && input != UNKNOWNOID
        {
            return Ok(n);
        }
        // a domain: the base type, then the constraints
        let base = crate::pgtype::base_oid(target);
        if base != target && (input == UNKNOWNOID || (input == RECORDOID && crate::pgtype::row_desc(base).is_some()) || find_coercion_pathway(target, input, ccontext) != CoercionPath::None) {
            let ty = crate::pgtype::base_type(&DataType::Domain(target));
            let mut arg = if crate::pgtype::base_oid(input) == base { n } else { self.coerce_type(n, input, base, crate::syscat::typmod_of(&ty), ccontext, CoercionForm::ImplicitCast)? };
            arg = self.coerce_type_typmod(arg, base, crate::syscat::typmod_of(&ty), ccontext, CoercionForm::ImplicitCast, crate::pgtype::base_oid(input) != base)?;
            return Ok(Node::CoerceToDomain { arg: Box::new(arg), ty: target, format: cformat });
        }
        if input == UNKNOWNOID {
            if let Node::Param { index, .. } = &n {
                let Some(ty) = DataType::from_oid(target) else { return Err(unsupported("a parameter of this type")) };
                let ty = crate::syscat::apply_typmod(ty, typmod);
                return self.ps.coerce_param(*index, &ty);
            }
            if let Node::Const { value, .. } = &n {
                // the literal goes through the target type's input function
                let Some(ty) = DataType::from_oid(target) else { return Err(unsupported("a literal of this type")) };
                let inmod = if target == 1186 { typmod } else { -1 };
                let v = match value {
                    Datum::Null => Datum::Null,
                    d => {
                        let s = d.to_text().unwrap_or_default();
                        // bpcharin() with typmod -1 keeps the string as it is
                        let ty = if matches!(ty, DataType::Char(_)) { DataType::Text } else { ty };
                        crate::literals::read(&s, &ty, || self.ps.input_literal(&s, &ty))?
                    }
                };
                return Ok(Node::Const { ty: target, typmod: inmod, value: v });
            }
        }
        if let Node::CollateExpr { arg, collation } = n {
            let r = self.coerce_type(*arg, input, target, typmod, ccontext, cformat)?;
            return Ok(if type_is_collatable(target) { Node::CollateExpr { arg: Box::new(r), collation } } else { r });
        }
        match find_coercion_pathway(target, input, ccontext) {
            CoercionPath::None => {
                if input == RECORDOID && let Some(want) = crate::pgtype::row_desc(target) {
                    return self.coerce_record_to_complex(n, target, &want, ccontext, &[]);
                }
                // coercing a specific complex type to RECORD or record[]
                if target == RECORDOID || target == RECORDARRAYOID {
                    return Ok(n);
                }
                if crate::pgtype::is_row_of(crate::pgtype::base_oid(input), target) {
                    return Ok(Node::RelabelType { arg: Box::new(n), ty: target, typmod: -1, format: cformat });
                }
                pg_err!(code::INTERNAL_ERROR, "failed to find conversion function from {} to {}", format_type_be(input), format_type_be(target))
            }
            CoercionPath::RelabelType => Ok(Node::RelabelType { arg: Box::new(n), ty: target, typmod: -1, format: cformat }),
            path => self.build_coercion_expression(n, path, target, typmod, ccontext, cformat),
        }
    }

    /// coerce_record_to_complex()
    fn coerce_record_to_complex(&mut self, n: Node, target: u32, want: &[(String, DataType)], ccontext: CoercionContext, locs: &[Option<usize>]) -> PgResult<Node> {
        let cannot = |d: String| PgError::new(code::CANNOT_COERCE, format!("cannot cast type record to {}", pgcat::format_type_be(target))).with_detail(d);
        let Node::RowExpr { args, explicit, .. } = n else {
            return Err(PgError::new(code::CANNOT_COERCE, format!("cannot cast type record to {}", pgcat::format_type_be(target))));
        };
        if args.len() < want.len() {
            return Err(cannot("Input has too few columns.".into()));
        }
        if args.len() > want.len() {
            return Err(cannot("Input has too many columns.".into()));
        }
        let mut out = Vec::new();
        for (i, (a, (_, ty))) in args.into_iter().zip(want).enumerate() {
            let from = expr_type(&a);
            let at = locs.get(i).copied().flatten();
            match self.coerce_to_target_type(a, from, ty.oid(), crate::syscat::typmod_of(ty), ccontext, CoercionForm::ImplicitCast).map_err(|e| if crate::analyze::is_input_error(&e) { crate::analyze::errpos(e, at) } else { e })? {
                Some(x) => out.push(x),
                None => return Err(cannot(format!("Cannot cast type {} to {} in column {}.", pgcat::format_type_be(from), pgcat::format_type_be(ty.oid()), i + 1))),
            }
        }
        Ok(Node::RowExpr { args: out, explicit, names: want.iter().map(|c| c.0.clone()).collect(), nullable: false, ty: target, whole: None })
    }

    /// coerce_type_typmod()
    fn coerce_type_typmod(&mut self, n: Node, target: u32, typmod: i32, ccontext: CoercionContext, cformat: CoercionForm, hide: bool) -> PgResult<Node> {
        if expr_type(&n) == target && crate::pgtype::base_oid(target) != target {
            return Ok(n);
        }
        if typmod == expr_typmod(&n) {
            return Ok(n);
        }
        let n = if hide { hide_coercion_node(n) } else { n };
        let path = if typmod < 0 { CoercionPath::None } else { find_typmod_coercion_function(target) };
        if path != CoercionPath::None {
            self.build_coercion_expression(n, path, target, typmod, ccontext, cformat)
        } else {
            Ok(apply_relabel_type(n, target, typmod, cformat))
        }
    }

    /// build_coercion_expression()
    fn build_coercion_expression(&mut self, n: Node, path: CoercionPath, target: u32, typmod: i32, ccontext: CoercionContext, cformat: CoercionForm) -> PgResult<Node> {
        match path {
            CoercionPath::Func(funcid) => {
                let nargs = pgcat::proc_row(funcid).map(|p| p.args.len()).unwrap_or(1);
                let mut args = vec![n];
                if nargs >= 2 {
                    args.push(Node::Const { ty: INT4OID, typmod: -1, value: Datum::Int4(typmod) });
                }
                if nargs == 3 {
                    args.push(Node::Const { ty: BOOLOID, typmod: -1, value: Datum::Bool(ccontext == CoercionContext::Explicit) });
                }
                Ok(Node::FuncExpr { funcid, ret: target, variadic: false, format: cformat, args })
            }
            CoercionPath::ArrayCoerce => {
                let src = expr_type(&n);
                let src_mod = expr_typmod(&n);
                let elem_src = pgcat::get_element_type(src);
                let elem_target = pgcat::get_element_type(target);
                let ctest = Node::CaseTestExpr { ty: elem_src, typmod: src_mod };
                let Some(elem) = self.coerce_to_target_type(ctest, elem_src, elem_target, typmod, ccontext, cformat)? else {
                    return pg_err!(code::INTERNAL_ERROR, "failed to coerce array element type as expected");
                };
                let tm = expr_typmod(&elem);
                Ok(Node::ArrayCoerceExpr { arg: Box::new(n), elem: Box::new(elem), ty: target, typmod: tm, format: cformat })
            }
            CoercionPath::CoerceViaIo => Ok(Node::CoerceViaIO { arg: Box::new(n), ty: target, format: cformat }),
            _ => pg_err!(code::INTERNAL_ERROR, "unsupported pathtype in build_coercion_expression"),
        }
    }

    /// make_fn_arguments(): coerce each argument to its declared type
    /// `lits`: the location of each argument that is a literal (an input
    /// error in coerce_type() reports there)
    fn make_fn_arguments(&mut self, args: Vec<Node>, actual: &[u32], declared: &[u32], lits: &[Option<usize>]) -> PgResult<Vec<Node>> {
        let mut out = Vec::new();
        for (i, a) in args.into_iter().enumerate() {
            let (from, to) = (actual[i], declared.get(i).copied().unwrap_or(actual[i]));
            let lit = lits.get(i).copied().flatten();
            out.push(if from != to {
                self.coerce_type(a, from, to, -1, CoercionContext::Implicit, CoercionForm::ImplicitCast)
                    .map_err(|e| if crate::analyze::is_input_error(&e) { crate::analyze::errpos(e, lit) } else { e })?
            } else {
                a
            });
        }
        Ok(out)
    }

    /// make_op()
    fn make_op(&mut self, opname: &str, l: Option<Node>, r: Node) -> PgResult<Node> {
        let name = opname.strip_prefix("pg_catalog.").map(|n| format!("pg_catalog.{n}")).unwrap_or_else(|| opname.to_string());
        let rt = expr_type(&r);
        let (op, args, actual) = match l {
            Some(l) => {
                let lt = expr_type(&l);
                (pgcat::parse_oper::oper(&name, lt, rt)?, vec![l, r], vec![lt, rt])
            }
            None => (pgcat::parse_oper::left_oper(&name, rt)?, vec![r], vec![rt]),
        };
        // do we have a real operator, or only a shell?
        if op.code == 0 {
            return pg_err!(code::UNDEFINED_FUNCTION, "operator is only a shell: {}", pgcat::parse_oper::op_signature_string(&crate::names::dotted(opname), op.left, op.right));
        }
        let mut declared = if actual.len() == 2 { vec![op.left, op.right] } else { vec![op.right] };
        let ret = pgcat::parse_coerce::enforce_generic_type_consistency(&actual, &mut declared, op.result, false)?;
        for (d, a) in declared.iter_mut().zip(actual.iter()) {
            if pgcat::parse_coerce::is_polymorphic_type(*d) {
                *d = *a;
            }
        }
        let args = self.make_fn_arguments(args, &actual, &declared, &[])?;
        Ok(Node::OpExpr { opno: op.oid, ret, args })
    }

    /// make_scalar_array_op()
    fn make_scalar_array_op(&mut self, opname: &str, use_or: bool, l: Node, r: Node) -> PgResult<Node> {
        let lt = expr_type(&l);
        let at = expr_type(&r);
        let rt = if at == UNKNOWNOID { UNKNOWNOID } else { pgcat::get_element_type(at) };
        if rt == 0 {
            return pg_err!(code::WRONG_OBJECT_TYPE, "op ANY/ALL (array) requires array on right side");
        }
        let op = pgcat::parse_oper::oper(opname, lt, rt)?;
        let mut declared = vec![op.left, op.right];
        let actual = vec![lt, rt];
        let ret = pgcat::parse_coerce::enforce_generic_type_consistency(&actual, &mut declared, op.result, false)?;
        if ret != BOOLOID {
            return pg_err!(code::WRONG_OBJECT_TYPE, "op ANY/ALL (array) requires operator to yield boolean");
        }
        for (d, a) in declared.iter_mut().zip(actual.iter()) {
            if pgcat::parse_coerce::is_polymorphic_type(*d) {
                *d = *a;
            }
        }
        let arr_decl = pgcat::get_array_type(declared[1]);
        let args = self.make_fn_arguments(vec![l, r], &[lt, at], &[declared[0], arr_decl], &[])?;
        Ok(Node::ScalarArrayOpExpr { opno: op.oid, use_or, args })
    }

    /// transformAExprIn()
    fn transform_in(&mut self, expr: &Expr, list: &[Expr], negated: bool) -> PgResult<Node> {
        // a row: each element is a row comparison, ORed (ANDed for NOT IN)
        if let Expr::Row { items, .. } = expr {
            let op = if negated { "<>" } else { "=" };
            let mut args = Vec::new();
            for x in list {
                let Expr::Row { items: r, .. } = x else {
                    return pg_err!(code::FEATURE_NOT_SUPPORTED, "IN with a row and a non-row element is not implemented yet");
                };
                let (l, r) = (self.row_items(items)?, self.row_items(r)?);
                args.push(self.row_comparison(op, l, r)?);
            }
            return Ok(if args.len() == 1 { args.pop().unwrap() } else { Node::BoolExpr { op: if negated { BoolOp::And } else { BoolOp::Or }, args } });
        }
        let (opname, use_or) = if negated { ("<>", false) } else { ("=", true) };
        let lexpr = self.transform_expr(expr)?;
        let mut rexprs = Vec::new();
        for x in list {
            rexprs.push(self.transform_expr(x)?);
        }
        let mut result: Option<Node> = None;
        // contain_vars_of_level(): columns are compared one by one, so that
        // there can be an array of constants
        let ps = &self.ps;
        let is_var: Vec<bool> = rexprs
            .iter()
            .map(|n| {
                let mut found = false;
                n.clone().map(&mut |x| {
                    found |= match x {
                        Node::Var { levels_up, .. } => *levels_up == 0 || ps.of_own_level(*levels_up),
                        Node::Bound { expr, .. } => matches!(expr, crate::plan::BExpr::Column(_)),
                        _ => false,
                    };
                    None
                });
                found
            })
            .collect();
        if is_var.iter().filter(|v| !**v).count() > 1 {
            let mut all = vec![lexpr.clone()];
            all.extend(rexprs.iter().zip(&is_var).filter(|x| !*x.1).map(|x| x.0.clone()));
            if let Ok(scalar) = self.select_common_type(&all, "IN", &[]) {
                let ok = all.iter().all(|n| can_coerce_type(expr_type(n), scalar, CoercionContext::Implicit));
                let array_ty = if ok && scalar != pgcat::RECORDOID { pgcat::get_array_type(scalar) } else { 0 };
                if array_ty != 0 {
                    let mut elems = Vec::new();
                    let (vars, others): (Vec<_>, Vec<_>) = std::mem::take(&mut rexprs).into_iter().zip(is_var).partition(|x| x.1);
                    rexprs = vars.into_iter().map(|x| x.0).collect();
                    for (r, _) in others {
                        elems.push(self.coerce_to_common_type(r, scalar, "IN")?);
                    }
                    let a = Node::ArrayExpr { array_ty, elem_ty: scalar, elements: elems, multidims: false };
                    result = Some(self.make_scalar_array_op(opname, use_or, lexpr.clone(), a)?);
                }
            }
        }
        for r in rexprs {
            let c = self.make_op(opname, Some(lexpr.clone()), r)?;
            let cmp = self.coerce_to_boolean(c, "IN", None)?;
            result = Some(match result {
                None => cmp,
                Some(prev) => Node::BoolExpr { op: if use_or { BoolOp::Or } else { BoolOp::And }, args: vec![prev, cmp] },
            });
        }
        result.ok_or_else(|| unsupported("an empty IN list"))
    }

    /// transformCaseExpr()
    /// A set-returning function would have to run conditionally here, or
    /// where no more than one row can come from
    fn no_srf(&self, before: usize, msg: String) -> PgResult<()> {
        let (n, loc) = self.ps.last_srf();
        if n == before {
            return Ok(());
        }
        Err(crate::analyze::errpos(PgError::new(code::FEATURE_NOT_SUPPORTED, msg).with_hint("You might be able to move the set-returning function into a LATERAL FROM item."), loc))
    }

    fn transform_case(&mut self, operand: Option<&Expr>, whens: &[(Expr, Expr)], else_expr: Option<&Expr>) -> PgResult<Node> {
        let srfs = self.ps.last_srf().0;
        let arg = match operand {
            Some(o) => {
                let a = self.transform_apart(o)?;
                let t = expr_type(&a);
                Some(if t == UNKNOWNOID { self.coerce_type(a, UNKNOWNOID, TEXTOID, -1, CoercionContext::Implicit, CoercionForm::ImplicitCast)? } else { a })
            }
            None => None,
        };
        let placeholder = arg.as_ref().map(|a| Node::CaseTestExpr { ty: expr_type(a), typmod: expr_typmod(a) });
        let mut conds = Vec::new();
        let mut results = Vec::new();
        for (w, r) in whens {
            let c = self.transform_apart(w)?;
            let c = match &placeholder {
                // a literal WHEN value fails its input at its own location
                Some(p) => self.make_op("=", Some(p.clone()), c).map_err(|e| {
                    if crate::analyze::is_input_error(&e) && matches!(w, Expr::Literal(Literal::String(_), _)) { crate::analyze::errpos(e, w.location()) } else { e }
                })?,
                None => c,
            };
            conds.push(self.coerce_to_boolean(c, "CASE/WHEN", w.location())?);
            results.push(self.transform_expr(r)?);
        }
        let defresult = match else_expr {
            Some(e) => self.transform_expr(e)?,
            None => Node::Const { ty: UNKNOWNOID, typmod: -1, value: Datum::Null },
        };
        // the default result comes first in the type resolution
        let mut all = vec![defresult.clone()];
        all.extend(results.iter().cloned());
        let mut locs = vec![else_expr.and_then(|e| e.location())];
        locs.extend(whens.iter().map(|(_, r)| r.location()));
        let ptype = self.select_common_type(&all, "CASE", &locs)?;
        let defresult = self.coerce_to_common_type(defresult, ptype, "CASE/ELSE")?;
        let mut out = Vec::new();
        for (c, r) in conds.into_iter().zip(results) {
            out.push((c, self.coerce_to_common_type(r, ptype, "CASE/WHEN")?));
        }
        self.no_srf(srfs, "set-returning functions are not allowed in CASE".into())?;
        Ok(Node::CaseExpr { ty: ptype, arg: arg.map(Box::new), whens: out, defresult: Box::new(defresult) })
    }

    /// FuncCall: the grammar constructs that are not pg_proc calls, then
    /// ParseFuncOrColumn()
    fn transform_func(&mut self, e: &Expr, qualified: &str, args: &[Expr], sql_syntax: bool) -> PgResult<Node> {
        let name = qualified.strip_prefix("pg_catalog.").unwrap_or(qualified);
        let svf = |op: SvfOp, ty: u32| Ok(Node::SqlValueFunction { op, ty, typmod: -1 });
        if !sql_syntax && args.is_empty() && qualified == name {
            match name {
                "current_date" => return svf(SvfOp::CurrentDate, 1082),
                "current_time" => return svf(SvfOp::CurrentTime, 1266),
                "current_timestamp" => return svf(SvfOp::CurrentTimestamp, 1184),
                "localtime" => return svf(SvfOp::Localtime, 1083),
                "localtimestamp" => return svf(SvfOp::Localtimestamp, 1114),
                "current_role" => return svf(SvfOp::CurrentRole, 19),
                "current_user" => return svf(SvfOp::CurrentUser, 19),
                "user" => return svf(SvfOp::User, 19),
                "session_user" => return svf(SvfOp::SessionUser, 19),
                "current_catalog" => return svf(SvfOp::CurrentCatalog, 19),
                "current_schema" => return svf(SvfOp::CurrentSchema, 19),
                _ => {}
            }
        }
        // CURRENT_TIMESTAMP(3) and so on: only the grammar makes these names
        // with an argument (they are reserved)
        if let ([Expr::Literal(Literal::Integer(n), _)], true) = (args, qualified == name) {
            // anytimestamp_typmod_check()
            let typmod = n.parse::<i32>().unwrap_or(i32::MAX).min(6);
            let op = match name {
                "current_time" => Some((SvfOp::CurrentTime, 1266)),
                "current_timestamp" => Some((SvfOp::CurrentTimestamp, 1184)),
                "localtime" => Some((SvfOp::Localtime, 1083)),
                "localtimestamp" => Some((SvfOp::Localtimestamp, 1114)),
                _ => None,
            };
            if let Some((op, ty)) = op {
                return Ok(Node::SqlValueFunction { op, ty, typmod });
            }
        }
        if qualified == name {
            match name {
                "coalesce" | "greatest" | "least" => {
                    let mut nodes = Vec::new();
                    let srfs = self.ps.last_srf().0;
                    for a in args {
                        nodes.push(self.transform_expr(a)?);
                    }
                    let ctx = name.to_uppercase();
                    let ty = self.select_common_type(&nodes, &ctx, &[])?;
                    let mut out = Vec::new();
                    for n in nodes {
                        out.push(self.coerce_to_common_type(n, ty, &ctx)?);
                    }
                    if name == "coalesce" {
                        self.no_srf(srfs, "set-returning functions are not allowed in COALESCE".into())?;
                    }
                    return Ok(match name {
                        "coalesce" => Node::CoalesceExpr { ty, args: out },
                        "greatest" => Node::MinMaxExpr { ty, op: MinMaxOp::Greatest, args: out },
                        _ => Node::MinMaxExpr { ty, op: MinMaxOp::Least, args: out },
                    });
                }
                "nullif" if args.len() == 2 => {
                    let (l, r) = (self.transform_expr(&args[0])?, self.transform_expr(&args[1])?);
                    let Node::OpExpr { opno, ret, args } = self.make_op("=", Some(l), r)? else {
                        return Err(unsupported("NULLIF"));
                    };
                    if ret != BOOLOID {
                        return pg_err!(code::DATATYPE_MISMATCH, "NULLIF requires = operator to yield boolean");
                    }
                    let ty = expr_type(&args[0]);
                    return Ok(Node::NullIfExpr { opno, ret: ty, args });
                }
                _ => {}
            }
        }
        self.parse_func_or_column(e, qualified, args, sql_syntax)
    }

    /// reorder_function_arguments() and add_function_defaults(): the
    /// arguments in the function's order, with the defaults of a user's
    /// function, and with those of a built-in one if arguments have names
    fn default_arguments(&mut self, mut fargs: Vec<Node>, mut m: pgcat::parse_func::FuncMatch) -> PgResult<(Vec<Node>, pgcat::parse_func::FuncMatch)> {
        let user = m.proc.oid >= pgcat::FIRST_NORMAL_OID;
        let (n, total) = (fargs.len(), m.proc.args.len());
        if m.argnumbers.is_none() && !(user && n < total) {
            return Ok((fargs, m));
        }
        if m.argnumbers.is_none() && self.ps.deparsing() {
            m.true_typeids.truncate(n);
            return Ok((fargs, m));
        }
        let numbers = m.argnumbers.take().unwrap_or_else(|| (0..total).collect());
        for &k in &numbers[n..] {
            // counted from the end: the last arguments have the defaults
            let back = total - k;
            fargs.push(if user {
                let d = pgcat::proc_defaults(m.proc.oid);
                let e = d.len().checked_sub(back).map(|i| d[i].clone()).ok_or_else(|| PgError::new(code::INTERNAL_ERROR, "not enough default arguments"))?;
                let node = self.transform_expr(&e)?;
                let from = expr_type(&node);
                // coerced when the function was created
                self.coerce_to_target_type(node, from, m.proc.args[k], -1, CoercionContext::Assignment, CoercionForm::ImplicitCast)?
                    .ok_or_else(|| PgError::new(code::INTERNAL_ERROR, "a default argument has the wrong type"))?
            } else {
                let value = m.proc.defaults.len().checked_sub(back).and_then(|i| m.proc.defaults[i]);
                Node::Const { ty: UNKNOWNOID, typmod: -1, value: value.map_or(Datum::Null, |s| Datum::Text(s.into())) }
            });
        }
        let mut order: Vec<(usize, Node)> = numbers.into_iter().zip(fargs).collect();
        order.sort_by_key(|x| x.0);
        m.true_typeids = m.proc.args.to_vec();
        Ok((order.into_iter().map(|x| x.1).collect(), m))
    }

    /// ParseFuncOrColumn() for plain function calls
    fn parse_func_or_column(&mut self, e: &Expr, qualified: &str, args: &[Expr], sql_syntax: bool) -> PgResult<Node> {
        use pgcat::parse_func::{FuncDetail, func_get_detail_named, routine_lookup_error};
        let func_variadic = matches!(args.last(), Some(Expr::Variadic(_)));
        let (args, argnames) = split_named(args);
        let args = &args[..];
        let mut fargs = Vec::new();
        for a in args {
            fargs.push(self.transform_expr(a)?);
        }
        let actual: Vec<u32> = fargs.iter().map(expr_type).collect();
        let unknown_const = fargs.len() == 1 && matches!(fargs[0], Node::Const { ty: UNKNOWNOID, .. });
        let m = match func_get_detail_named(qualified, &actual, &argnames, unknown_const, !func_variadic, true)? {
            FuncDetail::Coercion { target } => {
                let a = fargs.pop().unwrap();
                return self.coerce_type(a, actual[0], target, -1, CoercionContext::Explicit, CoercionForm::ExplicitCall);
            }
            FuncDetail::Found(m) => m,
            // f(row): a field of the row
            _ if fargs.len() == 1 && argnames.is_empty() && !func_variadic && self.fields_of(&fargs[0]).is_some_and(|f| f.iter().any(|c| c.0 == qualified)) => {
                let row = fargs.pop().unwrap();
                return self.select_field(row, qualified, &args[0]);
            }
            d => return Err(routine_lookup_error(if self.ps.is_call(e) { "procedure" } else { "function" }, qualified, &actual, &argnames, &d)),
        };
        if self.ps.is_call(e) && m.proc.kind != 'p' {
            return Err(PgError::new(code::WRONG_OBJECT_TYPE, format!("{} is not a procedure", pgcat::parse_func::func_signature_string(qualified, &actual)))
                .with_hint("To call a function, use SELECT."));
        }
        if m.proc.kind == 'p' && !self.ps.is_call(e) {
            return Err(PgError::new(code::WRONG_OBJECT_TYPE, format!("{} is a procedure", pgcat::parse_func::func_signature_string(qualified, &actual)))
                .with_hint("To call a procedure, use CALL."));
        }
        if !matches!(m.proc.kind, 'f' | 'p') && !argnames.is_empty() {
            return pg_err!(code::FEATURE_NOT_SUPPORTED, "named arguments of {qualified} are not implemented yet");
        }
        if m.proc.retset {
            let loc = if let Expr::Func { loc, .. } = e { loc.get() } else { None };
            self.ps.place_srf(e, loc).map_err(|x| crate::analyze::errpos(x, loc))?;
        }
        let (fargs, m) = self.default_arguments(fargs, m)?;
        let actual: Vec<u32> = fargs.iter().map(expr_type).collect();
        // aggregates and window functions are still the binder's
        if !matches!(m.proc.kind, 'f' | 'p') {
            return self.ps.fallback(e);
        }
        // a VARIADIC "any" argument must be an array
        if func_variadic && m.proc.variadic == pgcat::ANYOID && pgcat::get_element_type(*actual.last().unwrap()) == 0 {
            let loc = args.last().and_then(|a| a.location());
            return Err(crate::analyze::errpos(PgError::new(code::DATATYPE_MISMATCH, "VARIADIC argument must be an array"), loc));
        }
        let mut declared = m.true_typeids.clone();
        let ret = pgcat::parse_coerce::enforce_generic_type_consistency(&actual, &mut declared, m.proc.ret, m.proc.oid < pgcat::FIRST_NORMAL_OID)?;
        // only unknown literals for anyelement (to_json('x')): no type to use
        const ANYELEMENTOID: u32 = 2283;
        if m.true_typeids.contains(&ANYELEMENTOID)
            && (m.proc.oid >= pgcat::FIRST_NORMAL_OID || !pgcat::parse_coerce::is_polymorphic_type(m.proc.ret))
            && m.true_typeids.iter().zip(&actual).all(|(d, a)| *d != ANYELEMENTOID || *a == UNKNOWNOID)
        {
            return pg_err!(code::DATATYPE_MISMATCH, "could not determine polymorphic type because input has type unknown");
        }
        for (d, a) in declared.iter_mut().zip(actual.iter()) {
            if pgcat::parse_coerce::is_polymorphic_type(*d) {
                *d = *a;
            }
        }
        let lits: Vec<Option<usize>> = args
            .iter()
            .map(|a| if matches!(a, Expr::Literal(Literal::String(_), _)) { a.location() } else { None })
            .collect();
        let mut fargs = self.make_fn_arguments(fargs, &actual, &declared, &lits)?;
        let mut variadic = func_variadic;
        // the variadic arguments become an array, except for VARIADIC "any"
        if m.nvargs > 0 && m.vatype != pgcat::ANYOID {
            let start = fargs.len() - m.nvargs;
            let elements: Vec<Node> = fargs.drain(start..).collect();
            let elem_ty = declared.get(start).copied().unwrap_or(m.vatype);
            fargs.push(Node::ArrayExpr { array_ty: pgcat::get_array_type(elem_ty), elem_ty, elements, multidims: false });
            variadic = true;
        }
        let format = if sql_syntax { CoercionForm::SqlSyntax } else { CoercionForm::ExplicitCall };
        Ok(Node::FuncExpr { funcid: m.proc.oid, ret, variadic, format, args: fargs })
    }

}

#[cfg(test)]
mod tests {
    use super::*;

    fn dflt(sql: &str, ty: DataType) -> String {
        let e = crate::parser::parse_expr(sql).unwrap();
        let n = cook_default(&e, &ty).unwrap();
        crate::ruleutils::deparse_expression(&n, crate::ruleutils::pretty_flags(false), false)
    }

    #[test]
    fn defaults() {
        assert_eq!(dflt("'x'", DataType::Char(3)), "'x'::bpchar");
        assert_eq!(dflt("1 + 2 * 3", DataType::Int4), "(1 + (2 * 3))");
    }
}

/// ParseFuncOrColumn(): does the aggregate go with WITHIN GROUP (over
/// `aggregated` columns), or without?
fn check_within_group(name: &str, m: &pgcat::parse_func::FuncMatch, oids: &[u32], within: bool, over: bool, aggregated: usize) -> PgResult<()> {
    let kind = pgcat::aggregate(m.proc.oid).map_or('n', |a| a.kind);
    if kind == 'n' {
        if within {
            return pg_err!(code::WRONG_OBJECT_TYPE, "{name} is not an ordered-set aggregate, so it cannot have WITHIN GROUP");
        }
        return Ok(());
    }
    if !within {
        return pg_err!(code::WRONG_OBJECT_TYPE, "WITHIN GROUP is required for ordered-set aggregate {name}");
    }
    if over {
        return pg_err!(code::FEATURE_NOT_SUPPORTED, "OVER is not supported for ordered-set aggregate {name}");
    }
    let declared = pgcat::direct_args(m.proc.oid);
    let direct = oids.len() - aggregated;
    let refuse = |hint: String| Err(PgError::new(code::UNDEFINED_FUNCTION, format!("function {} does not exist", pgcat::parse_func::func_signature_string(name, oids))).with_hint(hint));
    let s = if declared == 1 { "" } else { "s" };
    let args = oids.len() - m.nvargs.saturating_sub(1);
    if m.vatype == 0 || declared < args {
        // the direct arguments are not variadic
        if direct != declared {
            return refuse(format!("There is an ordered-set aggregate {name}, but it requires {declared} direct argument{s}, not {direct}."));
        }
    } else if kind == 'h' {
        if m.nvargs != 2 * aggregated {
            return refuse(format!("To use the hypothetical-set aggregate {name}, the number of hypothetical direct arguments (here {}) must match the number of ordering columns (here {aggregated}).", m.nvargs as i64 - aggregated as i64));
        }
    } else if m.nvargs <= aggregated {
        return refuse(format!("There is an ordered-set aggregate {name}, but it requires at least {declared} direct argument{s}."));
    }
    Ok(())
}
