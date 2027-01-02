//! Port of the expression deparser of src/backend/utils/adt/ruleutils.c
//! (PostgreSQL 19.0): get_rule_expr() and its helpers for the nodes in
//! nodes.rs — get_rule_expr_paren, isSimpleNode, appendContextKeyword,
//! get_oper_expr, get_func_expr, get_func_sql_syntax, get_coercion_expr,
//! get_const_expr, looks_like_function, generate_function_name and
//! generate_operator_name — and pg_get_expr()'s entry point.
//!
//! Portions Copyright (c) 1996-2026, PostgreSQL Global Development Group
//! Portions Copyright (c) 1994, Regents of the University of California

mod rules;
mod sqljson;

pub use rules::ruledef;

use crate::nodes::*;
use crate::viewdef::{DFrom, DQuery, DSetOp, DWindow};
use crate::pgcat::{self, quote_identifier};
use crate::types::Datum;

pub const PRETTYFLAG_PAREN: u32 = 0x1;
pub const PRETTYFLAG_INDENT: u32 = 0x2;
const PRETTYFLAG_SCHEMA: u32 = 0x4;
const PRETTYINDENT_STD: i32 = 8;
const PRETTYINDENT_VAR: i32 = 4;
const PRETTYINDENT_LIMIT: i32 = 40;

/// GET_PRETTY_FLAGS(): pg_get_expr(expr, rel) indents but adds every
/// parenthesis; pretty mode drops the redundant ones
pub fn pretty_flags(pretty: bool) -> u32 {
    if pretty { PRETTYFLAG_PAREN | PRETTYFLAG_INDENT | PRETTYFLAG_SCHEMA } else { PRETTYFLAG_INDENT }
}

/// deparse_expression_pretty() with no column context
pub fn deparse_expression(n: &Node, pretty_flags: u32, showimplicit: bool) -> String {
    deparse_expression_cols(n, pretty_flags, showimplicit, &[])
}

/// deparse_expression_pretty() with deparse_context_for() one relation:
/// Vars print as its column names
pub fn deparse_expression_cols(n: &Node, pretty_flags: u32, showimplicit: bool, cols: &[String]) -> String {
    let mut c = Ctx { buf: String::new(), flags: pretty_flags, indent: 0, cols: cols.to_vec(), ..Default::default() };
    c.rule_expr(n, showimplicit);
    c.buf
}

/// deparse_expression() for EXPLAIN: Vars index `vars` (reference name,
/// column name), and those of level 1 are always qualified
pub fn deparse_for_explain(n: &Node, vars: &[(String, String)], qualify: bool) -> String {
    let mut c = Ctx { levels: vec![vars.to_vec()], varprefix: qualify, explain: true, ..Default::default() };
    c.rule_expr(&inlined(n), false);
    c.buf
}

/// inline_function(): the planner puts the bodies of the SQL functions
/// anytextcat() and textanycat() in their places
fn inlined(n: &Node) -> Node {
    n.clone().map(&mut |x| {
        let Node::OpExpr { opno: opno @ (2779 | 2780), args, .. } = x else { return None };
        let any = (*opno == 2779) as usize;
        let mut args: Vec<Node> = args.iter().map(inlined).collect();
        if !matches!(args[any], Node::Const { .. }) {
            let arg = std::mem::replace(&mut args[any], Node::Raw(String::new(), crate::DataType::Text));
            args[any] = Node::CoerceViaIO { arg: Box::new(arg), ty: pgcat::TEXTOID, format: CoercionForm::ExplicitCast };
        }
        Some(Node::OpExpr { opno: 654, ret: pgcat::TEXTOID, args })
    })
}

/// A condition on the columns of several relations, always qualified
pub fn deparse_condition(n: &Node, vars: Vec<(String, String)>, flags: u32) -> String {
    let mut c = Ctx { levels: vec![vars], varprefix: true, flags, ..Default::default() };
    c.rule_expr(n, false);
    c.buf
}

/// An expression over one relation that may have subqueries: columns are
/// qualified only in these
pub fn deparse_with_subqueries(n: &Node, vars: Vec<(String, String)>, subs: Vec<DQuery>, flags: u32) -> String {
    let name = vars.first().map(|v| v.0.clone()).into_iter().collect();
    let mut c = Ctx { levels: vec![vars], used: vec![name], windows: vec![vec![]], flags, subs: std::rc::Rc::new(subs), ..Default::default() };
    c.rule_expr(n, false);
    c.buf
}

/// get_query_def() of an analyzed view query (viewdef.rs), with
/// wrapColumn WRAP_COLUMN_DEFAULT (0)
pub fn deparse_query(q: &DQuery, subs: Vec<DQuery>, pretty_flags: u32, result_names: Option<&[String]>) -> String {
    let mut c = Ctx { flags: pretty_flags, subs: std::rc::Rc::new(subs), ..Default::default() };
    c.query_def(q, true, result_names);
    c.buf
}

thread_local! {
    /// the function whose body is being deparsed, and its arguments' names
    static PARAM_NAMES: std::cell::RefCell<Option<(String, Vec<String>)>> = const { std::cell::RefCell::new(None) };
}

/// Deparse with the names of a function's arguments for its parameters
pub fn with_param_names<T>(func: &str, names: Vec<String>, f: impl FnOnce() -> T) -> T {
    PARAM_NAMES.with(|p| *p.borrow_mut() = Some((func.to_string(), names)));
    let r = f();
    PARAM_NAMES.with(|p| *p.borrow_mut() = None);
    r
}

/// A query in the body of a function: columns are always qualified
/// (print_function_sqlbody)
pub fn deparse_body_query(q: &mut DQuery, subs: Vec<DQuery>) -> String {
    q.varprefix = true;
    let mut c = Ctx { flags: pretty_flags(false), indent: 1, subs: std::rc::Rc::new(subs), ..Default::default() };
    c.query_def(q, false, None);
    c.buf
}

#[derive(Default)]
struct Ctx {
    buf: String,
    flags: u32,
    indent: i32,
    cols: Vec<String>,
    /// the (reference name, column name) of Vars, per query level
    levels: Vec<Vec<(String, String)>>,
    /// the reference names of the query levels
    used: Vec<Vec<String>>,
    /// the window definitions of the query levels
    windows: Vec<Vec<DWindow>>,
    /// and those of their WITH queries
    ctes: Vec<Vec<String>>,
    varprefix: bool,
    in_group_by: bool,
    /// the target list of the query level
    targets: std::rc::Rc<Vec<(Node, String)>>,
    subs: std::rc::Rc<Vec<DQuery>>,
    explain: bool,
    /// the next aggregate is printed as this function, with its options
    agg_as: Option<(&'static str, String)>,
}

const PRETTYINDENT_JOIN: i32 = 4;
const WRAP_COLUMN: usize = 0;

/// format_type_with_typemod()
fn fmt_type(t: u32, typmod: i32) -> String {
    crate::syscat::format_type(t, Some(typmod))
}

/// simple_quote_literal()
fn simple_quote_literal(buf: &mut String, val: &str) {
    buf.push('\'');
    for ch in val.chars() {
        if ch == '\'' {
            buf.push(ch);
        }
        buf.push(ch);
    }
    buf.push('\'');
}

/// looks_like_function()
pub fn looks_like_function(n: &Node) -> bool {
    match n {
        Node::FuncExpr { format, .. } => matches!(format, CoercionForm::ExplicitCall | CoercionForm::SqlSyntax),
        Node::CoalesceExpr { .. } | Node::MinMaxExpr { .. } | Node::NullIfExpr { .. } | Node::SqlValueFunction { .. } => true,
        Node::Json(j) => matches!(**j, crate::sqljson::JsonNode::Func(_)),
        Node::Collated { arg, .. } => looks_like_function(arg),
        _ => false,
    }
}

/// get_simple_binary_op_name(): a one-character binary operator's name
fn simple_binary_op_name(n: &Node) -> Option<&'static str> {
    if let Node::Collated { arg, .. } = n {
        return simple_binary_op_name(arg);
    }
    let Node::OpExpr { opno, args, .. } = n else { return None };
    if args.len() != 2 {
        return None;
    }
    let op = pgcat::oper_row(*opno)?;
    if op.name.len() == 1 { Some(op.name) } else { None }
}

fn parent_is_cast_or_sql_syntax(parent: &Node) -> Option<bool> {
    match parent {
        Node::Collated { arg, .. } => parent_is_cast_or_sql_syntax(arg),
        Node::FuncExpr { format, .. } => Some(matches!(format, CoercionForm::ExplicitCast | CoercionForm::ImplicitCast | CoercionForm::SqlSyntax)),
        _ => None,
    }
}

/// isSimpleNode()
fn is_simple_node(node: &Node, parent: &Node, flags: u32) -> bool {
    if let Node::Collated { arg, .. } = parent {
        return is_simple_node(node, arg, flags);
    }
    match node {
        Node::Collated { arg, .. } => is_simple_node(arg, parent, flags),
        Node::Json(j) => match &**j {
            crate::sqljson::JsonNode::Value { raw, .. } => is_simple_node(raw, node, flags),
            crate::sqljson::JsonNode::Is { .. } => match parent_is_cast_or_sql_syntax(parent) {
                Some(b) => !b,
                None => matches!(parent, Node::BoolExpr { .. } | Node::ArrayExpr { .. } | Node::CoalesceExpr { .. } | Node::MinMaxExpr { .. } | Node::NullIfExpr { .. } | Node::CaseExpr { .. }),
            },
            _ => true,
        },
        Node::Const { .. } | Node::Var { .. } | Node::Param { .. } | Node::DomainValue(_) | Node::SubscriptingRef { .. } | Node::RowExpr { explicit: false, .. } => true,
        // (. has the highest precedence)
        Node::FieldSelect { .. } => !matches!(parent, Node::FieldSelect { .. }),
        Node::ArrayExpr { .. }
        | Node::CoalesceExpr { .. }
        | Node::MinMaxExpr { .. }
        | Node::SqlValueFunction { .. }
        | Node::NullIfExpr { .. }
        | Node::FuncExpr { .. }
        | Node::Aggref { .. }
        | Node::Partial(..)
        | Node::GroupingFunc { .. }
        | Node::WindowFunc { .. }
        | Node::CaseExpr { .. } => true,
        Node::RelabelType { arg, .. } | Node::CoerceViaIO { arg, .. } | Node::CoerceToDomain { arg, .. } | Node::ArrayCoerceExpr { arg, .. } => is_simple_node(arg, node, flags),
        Node::OpExpr { .. } | Node::SubLink { .. } | Node::NullTest { .. } | Node::BooleanTest { .. } | Node::DistinctExpr { .. } => {
            if let Node::OpExpr { .. } = node {
                if flags & PRETTYFLAG_PAREN != 0 && matches!(parent, Node::OpExpr { .. }) {
                    let Some(op) = simple_binary_op_name(node) else { return false };
                    let is_lopriop = "+-".contains(op);
                    let is_hipriop = "*/%".contains(op);
                    if !(is_lopriop || is_hipriop) {
                        return false;
                    }
                    let Some(pop) = simple_binary_op_name(parent) else { return false };
                    let is_lopriparent = "+-".contains(pop);
                    let is_hipriparent = "*/%".contains(pop);
                    if !(is_lopriparent || is_hipriparent) {
                        return false;
                    }
                    if is_hipriop && is_lopriparent {
                        return true;
                    }
                    if is_lopriop && is_hipriparent {
                        return false;
                    }
                    // same priority: only the left operand is simple
                    let Node::OpExpr { args, .. } = parent else { unreachable!() };
                    return std::ptr::eq(&args[0], node);
                }
            }
            if let Some(b) = parent_is_cast_or_sql_syntax(parent) {
                return !b;
            }
            matches!(
                parent,
                Node::BoolExpr { .. } | Node::ArrayExpr { .. } | Node::CoalesceExpr { .. } | Node::MinMaxExpr { .. } | Node::NullIfExpr { .. } | Node::CaseExpr { .. }
            )
        }
        Node::BoolExpr { op, .. } => match parent {
            Node::BoolExpr { op: pop, .. } => {
                if flags & PRETTYFLAG_PAREN != 0 {
                    match op {
                        BoolOp::Not | BoolOp::And => {
                            if matches!(pop, BoolOp::And | BoolOp::Or) {
                                return true;
                            }
                        }
                        BoolOp::Or => {
                            if *pop == BoolOp::Or {
                                return true;
                            }
                        }
                    }
                }
                false
            }
            Node::FuncExpr { .. } => !parent_is_cast_or_sql_syntax(parent).unwrap_or(false),
            Node::ArrayExpr { .. } | Node::CoalesceExpr { .. } | Node::MinMaxExpr { .. } | Node::NullIfExpr { .. } | Node::CaseExpr { .. } => true,
            _ => false,
        },
        _ => false,
    }
}

/// strip_implicit_coercions()
fn strip_implicit_coercions(n: &Node) -> &Node {
    match n {
        Node::FuncExpr { format: CoercionForm::ImplicitCast, args, .. } => strip_implicit_coercions(&args[0]),
        Node::RelabelType { format: CoercionForm::ImplicitCast, arg, .. }
        | Node::CoerceViaIO { format: CoercionForm::ImplicitCast, arg, .. }
        | Node::CoerceToDomain { format: CoercionForm::ImplicitCast, arg, .. }
        | Node::ArrayCoerceExpr { format: CoercionForm::ImplicitCast, arg, .. } => strip_implicit_coercions(arg),
        other => other,
    }
}

/// generate_operator_name(): unqualified when the name resolves back to
/// the operator for these argument types
fn generate_operator_name(opno: u32, arg1: u32, arg2: u32) -> String {
    let Some(op) = pgcat::oper_row(opno) else { return format!("OPERATOR({opno})") };
    let found = match op.kind {
        'b' => pgcat::parse_oper::oper(op.name, arg1, arg2).ok(),
        _ => pgcat::parse_oper::left_oper(op.name, arg2).ok(),
    };
    if found.is_some_and(|f| f.oid == opno) { op.name.to_string() } else { format!("OPERATOR({}.{})", quote_identifier(&pgcat::oper_schema(opno)), op.name) }
}

/// generate_function_name(): (name, use VARIADIC)
fn generate_function_name(funcid: u32, argtypes: &[u32], has_variadic: bool) -> (String, bool) {
    let Some(p) = pgcat::proc_row(funcid) else { return (format!("{funcid}"), false) };
    let use_variadic = has_variadic;
    let live = crate::names::qualified(crate::names::NOWHERE, p.name);
    let found = pgcat::parse_func::func_get_detail(&live, argtypes, false, !use_variadic, true).ok();
    let same = matches!(found, Some(pgcat::parse_func::FuncDetail::Found(ref m)) if m.proc.oid == funcid);
    let name = if same { quote_identifier(p.name) } else { format!("{}.{}", quote_identifier(&pgcat::proc_schema(funcid)), quote_identifier(p.name)) };
    (name, use_variadic)
}

impl Ctx {
    fn pretty_paren(&self) -> bool {
        self.flags & PRETTYFLAG_PAREN != 0
    }
    fn pretty_indent(&self) -> bool {
        self.flags & PRETTYFLAG_INDENT != 0
    }

    /// appendContextKeyword()
    fn context_keyword(&mut self, s: &str, indent_before: i32, indent_after: i32, indent_plus: i32) {
        if self.pretty_indent() {
            self.indent += indent_before;
            while self.buf.ends_with(' ') {
                self.buf.pop();
            }
            self.buf.push('\n');
            let amount = if self.indent < PRETTYINDENT_LIMIT {
                self.indent.max(0) + indent_plus
            } else {
                let a = PRETTYINDENT_LIMIT + (self.indent - PRETTYINDENT_LIMIT) / (PRETTYINDENT_STD / 2);
                a % PRETTYINDENT_LIMIT + indent_plus
            };
            self.buf.extend(std::iter::repeat_n(' ', amount.max(0) as usize));
            self.buf.push_str(s);
            self.indent += indent_after;
            if self.indent < 0 {
                self.indent = 0;
            }
        } else {
            self.buf.push_str(s);
        }
    }

    /// get_rule_expr_paren()
    fn rule_expr_paren(&mut self, n: &Node, showimplicit: bool, parent: &Node) {
        let need = self.pretty_paren() && !is_simple_node(n, parent, self.flags);
        if need {
            self.buf.push('(');
        }
        self.rule_expr(n, showimplicit);
        if need {
            self.buf.push(')');
        }
    }

    fn open(&mut self) {
        if !self.pretty_paren() {
            self.buf.push('(');
        }
    }
    fn close(&mut self) {
        if !self.pretty_paren() {
            self.buf.push(')');
        }
    }

    /// a List node: comma-separated
    fn rule_list(&mut self, l: &[Node], showimplicit: bool) {
        for (i, n) in l.iter().enumerate() {
            if i > 0 {
                self.buf.push_str(", ");
            }
            self.rule_expr(n, showimplicit);
        }
    }

    /// get_rule_expr()
    fn rule_expr(&mut self, node: &Node, showimplicit: bool) {
        match node {
            Node::Const { .. } => self.const_expr(node, 0),
            // get_parameter(); Vars need the range table, which deparsing a
            // column default never has
            Node::Param { index, .. } => {
                let name = PARAM_NAMES.with(|p| {
                    let p = p.borrow();
                    let (func, names) = p.as_ref()?;
                    let n = names.get(*index).filter(|n| !n.is_empty())?;
                    let tables = self.levels.iter().any(|l| !l.is_empty());
                    Some(if tables { format!("{}.{}", crate::pgcat::quote_identifier(func), crate::pgcat::quote_identifier(n)) } else { crate::pgcat::quote_identifier(n) })
                });
                match name {
                    Some(n) => self.buf.push_str(&n),
                    None => self.buf.push_str(&format!("${}", index + 1)),
                }
            }
            Node::Var { index, levels_up, .. } if self.explain => {
                let saved = self.varprefix;
                self.varprefix |= *levels_up > 0;
                self.variable(*index, 0);
                self.varprefix = saved;
            }
            Node::Raw(s, _) => self.buf.push_str(s),
            // get_special_variable()
            Node::Below(x) => {
                self.buf.push('(');
                self.rule_expr(x, true);
                self.buf.push(')');
            }
            Node::Any(what, x) => {
                self.buf.push('(');
                self.buf.push_str(what);
                self.rule_expr(x, showimplicit);
                self.buf.push(')');
            }
            Node::Call { name, args } => {
                self.buf.push_str(&format!("{}(", quote_identifier(name)));
                self.rule_list(args, true);
                self.buf.push(')');
            }
            Node::Over { name, args, filter, window, .. } => {
                self.buf.push_str(&format!("{}(", quote_identifier(name)));
                if args.is_empty() && crate::analyze::is_aggregate(name) {
                    self.buf.push('*');
                }
                self.rule_list(args, true);
                self.buf.push(')');
                if let Some(f) = filter {
                    self.buf.push_str(" FILTER (WHERE ");
                    self.rule_expr(f, false);
                    self.buf.push(')');
                }
                self.buf.push_str(&format!(" OVER {}", quote_identifier(window)));
            }
            Node::Var { index, levels_up, .. } if !self.levels.is_empty() => {
                self.variable(*index, *levels_up);
            }
            Node::Var { index, .. } => match self.cols.get(*index) {
                Some(name) => self.buf.push_str(&quote_identifier(name)),
                None => self.buf.push_str(&format!("?column{}?", index + 1)),
            },
            Node::SubLink { kind, test, query, .. } if crate::viewdef::sublink_id(query).is_some() => {
                self.sublink_expr(node, *kind, test.as_deref(), crate::viewdef::sublink_id(query).unwrap());
            }
            Node::RowCompare { op, eqs, .. } => {
                // each pair of operands is that of its = operator
                let side = |k: usize| -> Vec<Node> { eqs.iter().filter_map(|e| if let Node::OpExpr { args, .. } = e { args.get(k).cloned() } else { None }).collect() };
                self.buf.push_str("(ROW(");
                self.rule_list(&side(0), true);
                self.buf.push_str(&format!(") {op} ROW("));
                self.rule_list(&side(1), true);
                self.buf.push_str("))");
            }
            Node::Bound { .. } | Node::SubLink { .. } | Node::SubValue { .. } => self.buf.push_str("?"),
            // get_windowfunc_expr()
            Node::WindowFunc { winfnoid, winagg, name, args, filter, .. } => {
                let special = self.agg_as.take();
                if let Some((f, _)) = &special {
                    self.buf.push_str(f);
                } else if *winfnoid >= pgcat::FIRST_NORMAL_OID {
                    let types: Vec<u32> = args.iter().map(expr_type).collect();
                    self.buf.push_str(&generate_function_name(*winfnoid, &types, false).0);
                } else {
                    self.buf.push_str(name);
                }
                self.buf.push('(');
                if args.is_empty() && *winagg {
                    self.buf.push('*');
                }
                for (i, a) in args.iter().enumerate() {
                    if i > 0 {
                        self.buf.push_str(if special.is_some() { " : " } else { ", " });
                    }
                    self.rule_expr(a, true);
                }
                if let Some((_, o)) = &special {
                    self.buf.push_str(o);
                }
                self.buf.push(')');
                if let Some(f) = filter {
                    self.buf.push_str(" FILTER (WHERE ");
                    self.rule_expr(f, false);
                    self.buf.push(')');
                }
                self.buf.push_str(" OVER ");
                let Node::WindowFunc { winref, .. } = node else { unreachable!() };
                let w = self.windows.last().and_then(|ws| ws.get(*winref)).cloned();
                match w {
                    Some(w) if w.name.is_some() => self.buf.push_str(&quote_identifier(w.name.as_ref().unwrap())),
                    Some(w) => self.window_spec(&w),
                    None => self.buf.push_str("(...)"),
                }
            }
            // get_agg_expr()
            Node::GroupingFunc { args, .. } => {
                self.buf.push_str("GROUPING(");
                self.rule_list(args, true);
                self.buf.push(')');
            }
            Node::Partial(x, _) => {
                self.buf.push_str("PARTIAL ");
                self.rule_expr(x, false);
            }
            Node::Aggref { aggfnoid, name, direct, args, distinct, order, filter, .. } => {
                let special = self.agg_as.take();
                if let Some((f, _)) = &special {
                    self.buf.push_str(f);
                } else if *aggfnoid >= pgcat::FIRST_NORMAL_OID {
                    let types: Vec<u32> = direct.iter().flatten().chain(args).map(expr_type).collect();
                    self.buf.push_str(&generate_function_name(*aggfnoid, &types, false).0);
                } else {
                    self.buf.push_str(name);
                }
                self.buf.push('(');
                if *distinct {
                    self.buf.push_str("DISTINCT ");
                }
                if let Some(direct) = direct {
                    for (i, a) in direct.iter().enumerate() {
                        if i > 0 {
                            self.buf.push_str(", ");
                        }
                        self.rule_expr(a, true);
                    }
                    self.buf.push_str(") WITHIN GROUP (ORDER BY ");
                    self.orderby(order, &[], false);
                } else {
                    if args.is_empty() {
                        self.buf.push('*');
                    }
                    for (i, a) in args.iter().enumerate() {
                        if i > 0 {
                            self.buf.push_str(if special.is_some() { " : " } else { ", " });
                        }
                        self.rule_expr(a, true);
                    }
                    if !order.is_empty() {
                        self.buf.push_str(" ORDER BY ");
                        self.orderby(order, &[], false);
                    }
                }
                if let Some((_, o)) = &special {
                    self.buf.push_str(o);
                }
                self.buf.push(')');
                if let Some(f) = filter {
                    self.buf.push_str(" FILTER (WHERE ");
                    self.rule_expr(f, false);
                    self.buf.push(')');
                }
            }
            // a whole-row Var (viewdef.rs)
            Node::RowExpr { args, explicit: false, names, .. } if args.is_empty() && names.len() == 3 => {
                let of = |i: usize| names[i].parse::<usize>().ok();
                let now = of(2).and_then(|up| self.levels.iter().rev().nth(up)).and_then(|l| l.get(of(1)?)).map(|n| n.0.clone());
                self.buf.push_str(&format!("{}.*", quote_identifier(&now.unwrap_or_else(|| names[0].clone()))));
            }
            Node::DomainValue(_) => self.buf.push_str("VALUE"),
            Node::FieldSelect { arg, name, .. } => {
                // needs parentheses unless it is another field or subscript
                let parens = !matches!(**arg, Node::FieldSelect { .. } | Node::SubscriptingRef { .. });
                if parens {
                    self.buf.push('(');
                }
                self.rule_expr(arg, true);
                if parens {
                    self.buf.push(')');
                }
                self.buf.push_str(&format!(".{}", quote_identifier(name)));
            }
            // the whole row of a relation, in EXPLAIN
            Node::RowExpr { whole: Some(rel), .. } => self.buf.push_str(&format!("{}.*", quote_identifier(rel))),
            Node::RowExpr { args, ty, .. } => {
                self.buf.push_str("ROW(");
                for (i, a) in args.iter().enumerate() {
                    if i > 0 {
                        self.buf.push_str(", ");
                    }
                    self.rule_expr(a, true);
                }
                self.buf.push(')');
                if *ty != crate::pgcat::RECORDOID {
                    self.buf.push_str(&format!("::{}", crate::pgcat::format_type_be(*ty)));
                }
            }
            Node::SubscriptingRef { container, subs, .. } => {
                // the container is parenthesized unless it is a Var
                let parens = !matches!(**container, Node::Var { .. });
                if parens {
                    self.buf.push('(');
                }
                self.rule_expr(container, showimplicit);
                if parens {
                    self.buf.push(')');
                }
                self.subscripts(subs);
            }
            Node::FuncExpr { .. } => self.func_expr(node, showimplicit),
            Node::OpExpr { opno, args, .. } => {
                self.open();
                if args.len() == 2 {
                    self.rule_expr_paren(&args[0], true, node);
                    let name = generate_operator_name(*opno, expr_type(&args[0]), expr_type(&args[1]));
                    self.buf.push_str(&format!(" {name} "));
                    self.rule_expr_paren(&args[1], true, node);
                } else {
                    let name = generate_operator_name(*opno, 0, expr_type(&args[0]));
                    self.buf.push_str(&format!("{name} "));
                    self.rule_expr_paren(&args[0], true, node);
                }
                self.close();
            }
            Node::DistinctExpr { args, .. } => {
                self.open();
                self.rule_expr_paren(&args[0], true, node);
                self.buf.push_str(" IS DISTINCT FROM ");
                self.rule_expr_paren(&args[1], true, node);
                self.close();
            }
            Node::NullIfExpr { args, .. } => {
                self.buf.push_str("NULLIF(");
                self.rule_list(args, true);
                self.buf.push(')');
            }
            Node::ScalarArrayOpExpr { opno, use_or, args } => {
                self.open();
                self.rule_expr_paren(&args[0], true, node);
                let name = generate_operator_name(*opno, expr_type(&args[0]), pgcat::get_element_type(expr_type(&args[1])));
                self.buf.push_str(&format!(" {name} {} (", if *use_or { "ANY" } else { "ALL" }));
                self.rule_expr_paren(&args[1], true, node);
                self.buf.push(')');
                self.close();
            }
            Node::BoolExpr { op, args } => {
                self.open();
                match op {
                    BoolOp::And | BoolOp::Or => {
                        let sep = if *op == BoolOp::And { " AND " } else { " OR " };
                        for (i, a) in args.iter().enumerate() {
                            if i > 0 {
                                self.buf.push_str(sep);
                            }
                            self.rule_expr_paren(a, false, node);
                        }
                    }
                    BoolOp::Not => {
                        self.buf.push_str("NOT ");
                        self.rule_expr_paren(&args[0], false, node);
                    }
                }
                self.close();
            }
            Node::RelabelType { arg, ty, typmod, format } => {
                if *format == CoercionForm::ImplicitCast && !showimplicit {
                    self.rule_expr_paren(arg, false, node);
                } else {
                    self.coercion_expr(arg, *ty, *typmod, node);
                }
            }
            Node::CoerceToDomain { arg, ty, format } | Node::CoerceViaIO { arg, ty, format } => {
                if *format == CoercionForm::ImplicitCast && !showimplicit {
                    self.rule_expr_paren(arg, false, node);
                } else {
                    self.coercion_expr(arg, *ty, -1, node);
                }
            }
            Node::ArrayCoerceExpr { arg, ty, typmod, format, .. } => {
                if *format == CoercionForm::ImplicitCast && !showimplicit {
                    self.rule_expr_paren(arg, false, node);
                } else {
                    self.coercion_expr(arg, *ty, *typmod, node);
                }
            }
            Node::Collated { arg, .. } => self.rule_expr(arg, showimplicit),
            // the planner leaves it at constants only (get_const_collation())
            Node::CollateExpr { arg, collation } if self.explain => {
                self.rule_expr(arg, showimplicit);
                if matches!(**arg, Node::Const { .. }) {
                    self.buf.push_str(&format!(" COLLATE {}", crate::collate::shown(crate::collate::oid_of(collation))));
                }
            }
            Node::CollateExpr { arg, collation } => {
                self.open();
                self.rule_expr_paren(arg, showimplicit, node);
                self.buf.push_str(&format!(" COLLATE {}", crate::collate::shown(crate::collate::oid_of(collation))));
                self.close();
            }
            Node::CaseExpr { arg, whens, defresult, .. } => {
                self.context_keyword("CASE", 0, PRETTYINDENT_VAR, 0);
                if let Some(a) = arg {
                    self.buf.push(' ');
                    self.rule_expr(a, true);
                }
                for (w, r) in whens {
                    let mut w = w;
                    if arg.is_some() {
                        // WHEN CaseTestExpr = value: print just the value
                        if let Node::OpExpr { args, .. } = w {
                            if args.len() == 2 && matches!(strip_implicit_coercions(&args[0]), Node::CaseTestExpr { .. }) {
                                w = &args[1];
                            }
                        }
                    }
                    if !self.pretty_indent() {
                        self.buf.push(' ');
                    }
                    self.context_keyword("WHEN ", 0, 0, 0);
                    self.rule_expr(w, false);
                    self.buf.push_str(" THEN ");
                    self.rule_expr(r, true);
                }
                if !self.pretty_indent() {
                    self.buf.push(' ');
                }
                self.context_keyword("ELSE ", 0, 0, 0);
                self.rule_expr(defresult, true);
                if !self.pretty_indent() {
                    self.buf.push(' ');
                }
                self.context_keyword("END", -PRETTYINDENT_VAR, 0, 0);
            }
            Node::Json(j) => self.json_expr(node, j, showimplicit),
            Node::CaseTestExpr { .. } => self.buf.push_str("CASE_TEST_EXPR"),
            Node::ArrayExpr { array_ty, elements, .. } => {
                self.buf.push_str("ARRAY[");
                self.rule_list(elements, true);
                self.buf.push(']');
                if elements.is_empty() {
                    self.buf.push_str(&format!("::{}", fmt_type(*array_ty, -1)));
                }
            }
            Node::CoalesceExpr { args, .. } => {
                self.buf.push_str("COALESCE(");
                self.rule_list(args, true);
                self.buf.push(')');
            }
            Node::MinMaxExpr { op, args, .. } => {
                self.buf.push_str(if *op == MinMaxOp::Greatest { "GREATEST(" } else { "LEAST(" });
                self.rule_list(args, true);
                self.buf.push(')');
            }
            Node::SqlValueFunction { op, typmod, .. } => {
                let s = match op {
                    SvfOp::CurrentDate => "CURRENT_DATE",
                    SvfOp::CurrentTime => "CURRENT_TIME",
                    SvfOp::CurrentTimestamp => "CURRENT_TIMESTAMP",
                    SvfOp::Localtime => "LOCALTIME",
                    SvfOp::Localtimestamp => "LOCALTIMESTAMP",
                    SvfOp::CurrentRole => "CURRENT_ROLE",
                    SvfOp::CurrentUser => "CURRENT_USER",
                    SvfOp::User => "USER",
                    SvfOp::SessionUser => "SESSION_USER",
                    SvfOp::CurrentCatalog => "CURRENT_CATALOG",
                    SvfOp::CurrentSchema => "CURRENT_SCHEMA",
                };
                self.buf.push_str(s);
                if *typmod >= 0 {
                    self.buf.push_str(&format!("({typmod})"));
                }
            }
            Node::NullTest { arg, is_null, flat } => {
                self.open();
                self.rule_expr_paren(arg, true, node);
                let row = |n: &Node| match n {
                    Node::RowExpr { .. } => true,
                    n => {
                        let t = expr_type(n);
                        t == pgcat::RECORDOID || pgcat::type_row(t).is_some_and(|t| t.typtype == 'c')
                    }
                };
                self.buf.push_str(match (*is_null, *flat && row(arg)) {
                    (true, false) => " IS NULL",
                    (false, false) => " IS NOT NULL",
                    (true, true) => " IS NOT DISTINCT FROM NULL",
                    (false, true) => " IS DISTINCT FROM NULL",
                });
                self.close();
            }
            Node::BooleanTest { arg, kind } => {
                self.open();
                self.rule_expr_paren(arg, false, node);
                self.buf.push_str(match kind {
                    BoolTestType::IsTrue => " IS TRUE",
                    BoolTestType::IsNotTrue => " IS NOT TRUE",
                    BoolTestType::IsFalse => " IS FALSE",
                    BoolTestType::IsNotFalse => " IS NOT FALSE",
                    BoolTestType::IsUnknown => " IS UNKNOWN",
                    BoolTestType::IsNotUnknown => " IS NOT UNKNOWN",
                });
                self.close();
            }
        }
    }

    /// get_func_expr()
    fn func_expr(&mut self, node: &Node, showimplicit: bool) {
        let Node::FuncExpr { funcid, ret, variadic, format, args } = node else { unreachable!() };
        if *format == CoercionForm::ImplicitCast && !showimplicit {
            self.rule_expr_paren(&args[0], false, node);
            return;
        }
        if matches!(format, CoercionForm::ExplicitCast | CoercionForm::ImplicitCast) {
            let typmod = length_coercion_typmod(node).unwrap_or(-1);
            self.coercion_expr(&args[0], *ret, typmod, node);
            return;
        }
        if *format == CoercionForm::SqlSyntax && self.func_sql_syntax(node) {
            return;
        }
        let argtypes: Vec<u32> = args.iter().map(expr_type).collect();
        let (name, use_variadic) = generate_function_name(*funcid, &argtypes, *variadic);
        self.buf.push_str(&name);
        self.buf.push('(');
        for (i, a) in args.iter().enumerate() {
            if i > 0 {
                self.buf.push_str(", ");
            }
            if use_variadic && i + 1 == args.len() {
                self.buf.push_str("VARIADIC ");
            }
            self.rule_expr(a, true);
        }
        self.buf.push(')');
    }

    /// get_func_sql_syntax(): the grammar's own syntax for the function
    fn func_sql_syntax(&mut self, node: &Node) -> bool {
        let Node::FuncExpr { funcid, args, .. } = node else { return false };
        let Some(p) = pgcat::proc_row(*funcid) else { return false };
        let text_arg = |n: &Node| match n {
            Node::Const { value: Datum::Text(s), .. } => Some(s.clone()),
            _ => None,
        };
        match (p.name, args.len()) {
            ("timezone", 2) => {
                self.buf.push('(');
                self.rule_expr_paren(&args[1], false, node);
                self.buf.push_str(" AT TIME ZONE ");
                self.rule_expr_paren(&args[0], false, node);
                self.buf.push(')');
            }
            ("timezone", 1) => {
                self.buf.push('(');
                self.rule_expr_paren(&args[0], false, node);
                self.buf.push_str(" AT LOCAL)");
            }
            ("overlaps", 4) => {
                self.buf.push_str("((");
                self.rule_expr(&args[0], false);
                self.buf.push_str(", ");
                self.rule_expr(&args[1], false);
                self.buf.push_str(") OVERLAPS (");
                self.rule_expr(&args[2], false);
                self.buf.push_str(", ");
                self.rule_expr(&args[3], false);
                self.buf.push_str("))");
            }
            ("extract", 2) => {
                let Some(f) = text_arg(&args[0]) else { return false };
                self.buf.push_str("EXTRACT(");
                self.buf.push_str(&quote_identifier(&f));
                self.buf.push_str(" FROM ");
                self.rule_expr(&args[1], false);
                self.buf.push(')');
            }
            ("is_normalized", _) => {
                self.buf.push('(');
                self.rule_expr_paren(&args[0], false, node);
                self.buf.push_str(" IS");
                if args.len() == 2 {
                    let Some(f) = text_arg(&args[1]) else { return false };
                    self.buf.push_str(&format!(" {f}"));
                }
                self.buf.push_str(" NORMALIZED)");
            }
            ("pg_collation_for", 1) => {
                self.buf.push_str("COLLATION FOR (");
                self.rule_expr(&args[0], false);
                self.buf.push(')');
            }
            ("normalize", _) => {
                self.buf.push_str("NORMALIZE(");
                self.rule_expr(&args[0], false);
                if args.len() == 2 {
                    let Some(f) = text_arg(&args[1]) else { return false };
                    self.buf.push_str(&format!(", {f}"));
                }
                self.buf.push(')');
            }
            ("overlay", 3 | 4) => {
                self.buf.push_str("OVERLAY(");
                self.rule_expr(&args[0], false);
                self.buf.push_str(" PLACING ");
                self.rule_expr(&args[1], false);
                self.buf.push_str(" FROM ");
                self.rule_expr(&args[2], false);
                if args.len() == 4 {
                    self.buf.push_str(" FOR ");
                    self.rule_expr(&args[3], false);
                }
                self.buf.push(')');
            }
            ("position", 2) => {
                self.buf.push_str("POSITION((");
                self.rule_expr(&args[1], false);
                self.buf.push_str(") IN (");
                self.rule_expr(&args[0], false);
                self.buf.push_str("))");
            }
            ("substring", 2 | 3) if p.args.get(1) == Some(&23) => {
                self.buf.push_str("SUBSTRING(");
                self.rule_expr(&args[0], false);
                self.buf.push_str(" FROM ");
                self.rule_expr(&args[1], false);
                if args.len() == 3 {
                    self.buf.push_str(" FOR ");
                    self.rule_expr(&args[2], false);
                }
                self.buf.push(')');
            }
            ("substring", 3) if p.args == [25, 25, 25] => {
                self.buf.push_str("SUBSTRING(");
                self.rule_expr(&args[0], false);
                self.buf.push_str(" SIMILAR ");
                self.rule_expr(&args[1], false);
                self.buf.push_str(" ESCAPE ");
                self.rule_expr(&args[2], false);
                self.buf.push(')');
            }
            ("btrim" | "ltrim" | "rtrim", 1 | 2) => {
                let how = match p.name {
                    "btrim" => "BOTH",
                    "ltrim" => "LEADING",
                    _ => "TRAILING",
                };
                self.buf.push_str(&format!("TRIM({how}"));
                if args.len() == 2 {
                    self.buf.push(' ');
                    self.rule_expr(&args[1], false);
                }
                self.buf.push_str(" FROM ");
                self.rule_expr(&args[0], false);
                self.buf.push(')');
            }
            ("system_user", 0) => self.buf.push_str("SYSTEM_USER"),
            _ => return false,
        }
        true
    }

    /// get_coercion_expr()
    fn coercion_expr(&mut self, arg: &Node, ty: u32, typmod: i32, parent: &Node) {
        match arg {
            Node::Const { ty: cty, typmod: -1, .. } if *cty == ty => self.const_expr(arg, -1),
            _ => {
                self.open();
                self.rule_expr_paren(arg, false, parent);
                self.close();
            }
        }
        self.buf.push_str(&format!("::{}", fmt_type(ty, typmod)));
    }

    /// get_const_expr(): showtype -1 never labels, 0 labels when needed,
    /// 1 always labels
    fn const_expr(&mut self, n: &Node, showtype: i32) {
        let Node::Const { ty, typmod, value } = n else { unreachable!() };
        if value.is_null() {
            self.buf.push_str("NULL");
            if showtype >= 0 {
                self.buf.push_str(&format!("::{}", fmt_type(*ty, *typmod)));
            }
            return;
        }
        let ext = value.to_text().unwrap_or_default();
        let mut needlabel = false;
        match *ty {
            23 => {
                if !ext.starts_with('-') {
                    self.buf.push_str(&ext);
                } else {
                    self.buf.push_str(&format!("'{ext}'"));
                    needlabel = true;
                }
            }
            1700 => {
                if ext.starts_with(|c: char| c.is_ascii_digit()) && ext.contains(['e', 'E', '.']) {
                    self.buf.push_str(&ext);
                } else {
                    self.buf.push_str(&format!("'{ext}'"));
                    needlabel = true;
                }
            }
            16 => self.buf.push_str(if ext == "t" { "true" } else { "false" }),
            _ => simple_quote_literal(&mut self.buf, &ext),
        }
        if showtype < 0 {
            return;
        }
        match *ty {
            16 | 705 => needlabel = false,
            23 => {}
            1700 => needlabel |= *typmod >= 0,
            _ => needlabel = true,
        }
        if needlabel || showtype > 0 {
            self.buf.push_str(&format!("::{}", fmt_type(*ty, *typmod)));
        }
    }
}

// ----------------------------------------------------------------------
// get_query_def() and friends, for views
// ----------------------------------------------------------------------

impl Ctx {
    /// get_query_def(): a query level in a context of its own (its
    /// indentation is the caller's at this point)
    fn query_def(&mut self, q: &DQuery, col_names_visible: bool, result_names: Option<&[String]>) {
        let saved_indent = self.indent;
        let saved_prefix = self.varprefix;
        let renamed = self.unique_names(q);
        let q = renamed.as_ref().unwrap_or(q);
        self.levels.push(q.names.clone());
        self.windows.push(q.windows.clone());
        self.ctes.push(q.ctes.iter().map(|c| c.name.clone()).collect());
        self.varprefix = q.varprefix;
        let above = std::mem::replace(&mut self.targets, std::rc::Rc::new(q.targets.clone()));
        self.select_query_def(q, col_names_visible, result_names);
        self.targets = above;
        self.levels.pop();
        self.used.pop();
        self.windows.pop();
        self.ctes.pop();
        self.varprefix = saved_prefix;
        self.indent = saved_indent;
    }

    /// set_rtable_names(): a name that an outer query level has too gets a
    /// number, and one that is in this level twice (inside joins with an alias). The query with its new names, if there are any
    fn unique_names(&mut self, q: &DQuery) -> Option<DQuery> {
        fn walk(f: &mut DFrom, each: &mut dyn FnMut(&mut Option<String>, Option<&str>)) {
            match f {
                DFrom::Rel { name, alias, .. } => {
                    let real = crate::names::bare(name).to_string();
                    each(alias, Some(&real));
                }
                DFrom::Sub { alias, .. } | DFrom::Values { alias, .. } => {
                    let mut a = Some(std::mem::take(alias));
                    each(&mut a, None);
                    *alias = a.unwrap_or_default();
                }
                DFrom::Func { alias, .. } => each(alias, None),
                DFrom::Join { left, right, alias, .. } => {
                    walk(left, each);
                    walk(right, each);
                    if let Some((name, _)) = alias {
                        let mut a = Some(name.clone());
                        each(&mut a, None);
                        *name = a.expect("a name");
                    }
                }
            }
        }
        let mut new = q.clone();
        // (the relation that the query changes comes first)
        let mut mine: Vec<String> = q.change.iter().map(|c| c.alias.clone().unwrap_or_else(|| crate::names::bare(&c.table).to_string())).collect();
        // by its place in FROM: before and after
        let mut changed: std::collections::BTreeMap<usize, (String, String)> = Default::default();
        let mut at = 0;
        let outer = &self.used;
        new.from.iter_mut().for_each(|f| {
            walk(f, &mut |alias, real| {
                at += 1;
                let Some(name) = alias.clone().or_else(|| real.map(String::from)) else { return };
                let taken = |n: &String| outer.iter().flatten().any(|u| u == n) || mine.contains(n);
                if !taken(&name) {
                    mine.push(name);
                    return;
                }
                let to = (1..).map(|i| format!("{name}_{i}")).find(|n| !taken(n)).expect("a free number");
                mine.push(to.clone());
                *alias = Some(to.clone());
                changed.insert(at - 1, (name, to));
            })
        });
        self.used.push(mine);
        if changed.is_empty() {
            return None;
        }
        for (n, of) in new.names.iter_mut().zip(&new.item_of) {
            if let Some((_, to)) = of.and_then(|k| changed.get(&k)) {
                n.0 = to.clone();
            }
        }
        for l in &mut new.locking {
            if let Some((_, (_, to))) = changed.iter().find(|(k, c)| c.0 == l.0 && !new.covered.contains(k)) {
                l.0 = to.clone();
            }
        }
        Some(new)
    }

    /// get_with_clause()
    fn with_clause(&mut self, q: &DQuery) {
        if q.ctes.is_empty() {
            return;
        }
        if self.pretty_indent() {
            self.indent += PRETTYINDENT_STD;
            self.buf.push(' ');
        }
        let mut sep = if q.recursive { "WITH RECURSIVE " } else { "WITH " };
        for c in &q.ctes {
            self.buf.push_str(sep);
            self.buf.push_str(&quote_identifier(&c.name));
            self.column_alias_list(&c.col_aliases);
            self.buf.push_str(" AS ");
            self.buf.push_str(match c.materialized {
                None => "",
                Some(true) => "MATERIALIZED ",
                Some(false) => "NOT MATERIALIZED ",
            });
            self.buf.push('(');
            if self.pretty_indent() {
                self.context_keyword("", 0, 0, 0);
            }
            self.query_def(&c.query, true, None);
            if self.pretty_indent() {
                self.context_keyword("", 0, 0, 0);
            }
            self.buf.push(')');
            let list = |v: &[String]| v.iter().map(|n| quote_identifier(n).to_string()).collect::<Vec<_>>().join(", ");
            if let Some(s) = &c.search {
                self.buf.push_str(&format!(" SEARCH {} FIRST BY {} SET {}", if s.breadth { "BREADTH" } else { "DEPTH" }, list(&s.columns), quote_identifier(&s.seq)));
            }
            if let Some((y, value, default)) = &c.cycle {
                self.buf.push_str(&format!(" CYCLE {} SET {}", list(&y.columns), quote_identifier(&y.mark)));
                let is = |n: &Node, b: bool| matches!(n, Node::Const { value: Datum::Bool(x), .. } if *x == b);
                if !(is(value, true) && is(default, false)) {
                    self.buf.push_str(" TO ");
                    self.rule_expr(value, false);
                    self.buf.push_str(" DEFAULT ");
                    self.rule_expr(default, false);
                }
                self.buf.push_str(&format!(" USING {}", quote_identifier(&y.path)));
            }
            sep = ", ";
        }
        if self.pretty_indent() {
            self.indent -= PRETTYINDENT_STD;
            self.context_keyword("", 0, 0, 0);
        } else {
            self.buf.push(' ');
        }
    }

    /// get_select_query_def()
    fn select_query_def(&mut self, q: &DQuery, col_names_visible: bool, result_names: Option<&[String]>) {
        self.with_clause(q);
        if let Some(d) = &q.change {
            return self.change(q, d, col_names_visible);
        }
        let force_colno = match &q.setop {
            Some(s) => {
                self.setop_query(s, col_names_visible, result_names);
                true
            }
            None => {
                self.basic_select(q, col_names_visible, result_names);
                false
            }
        };
        if !q.order.is_empty() {
            self.context_keyword(" ORDER BY ", -PRETTYINDENT_STD, PRETTYINDENT_STD, 1);
            self.orderby(&q.order, &q.targets, force_colno);
        }
        if let Some(o) = &q.offset {
            self.context_keyword(" OFFSET ", -PRETTYINDENT_STD, PRETTYINDENT_STD, 0);
            self.rule_expr(o, false);
        }
        if let Some(l) = &q.limit {
            self.context_keyword(" LIMIT ", -PRETTYINDENT_STD, PRETTYINDENT_STD, 0);
            if matches!(l, Node::Const { value: Datum::Null, .. }) {
                self.buf.push_str("ALL");
            } else {
                self.rule_expr(l, false);
            }
        }
        for (name, strength, wait) in &q.locking {
            self.context_keyword(&format!(" {}", strength.name()), -PRETTYINDENT_STD, PRETTYINDENT_STD, 0);
            self.buf.push_str(&format!(" OF {}", crate::pgcat::quote_identifier(name)));
            self.buf.push_str(match wait {
                crate::ast::WaitPolicy::Block => "",
                crate::ast::WaitPolicy::Skip => " SKIP LOCKED",
                crate::ast::WaitPolicy::Error => " NOWAIT",
            });
        }
    }

    /// get_basic_select_query()
    fn basic_select(&mut self, q: &DQuery, col_names_visible: bool, result_names: Option<&[String]>) {
        if self.pretty_indent() {
            self.indent += PRETTYINDENT_STD;
            self.buf.push(' ');
        }
        if let [DFrom::Values { rows, .. }] = q.from.as_slice()
            && q.simple_values
        {
            self.values_def(rows);
            return;
        }
        self.buf.push_str("SELECT");
        match &q.distinct {
            Some(on) if !on.is_empty() => {
                self.buf.push_str(" DISTINCT ON (");
                for (i, e) in on.iter().enumerate() {
                    if i > 0 {
                        self.buf.push_str(", ");
                    }
                    self.sortgroupclause(e, &q.targets, false);
                }
                self.buf.push(')');
            }
            Some(_) => self.buf.push_str(" DISTINCT"),
            None => {}
        }
        self.target_list(&q.targets, col_names_visible, result_names);
        self.from_clause(&q.from, " FROM ");
        if let Some(w) = &q.quals {
            self.context_keyword(" WHERE ", -PRETTYINDENT_STD, PRETTYINDENT_STD, 1);
            self.rule_expr(w, false);
        }
        if !q.group.is_empty() || !q.group_sets.is_empty() {
            self.context_keyword(" GROUP BY ", -PRETTYINDENT_STD, PRETTYINDENT_STD, 1);
            if q.group_distinct {
                self.buf.push_str("DISTINCT ");
            }
            let saved = std::mem::replace(&mut self.in_group_by, true);
            for (i, g) in q.group_sets.iter().enumerate() {
                if i > 0 {
                    self.buf.push_str(", ");
                }
                self.groupingset(g, &q.targets, true);
            }
            for (i, g) in q.group.iter().enumerate() {
                if i > 0 {
                    self.buf.push_str(", ");
                }
                self.sortgroupclause(g, &q.targets, false);
            }
            self.in_group_by = saved;
        }
        if let Some(h) = &q.having {
            self.context_keyword(" HAVING ", -PRETTYINDENT_STD, PRETTYINDENT_STD, 0);
            self.rule_expr(h, false);
        }
        // get_rule_windowclause(): the named windows
        let mut first = true;
        let mut seen: Vec<String> = Vec::new();
        for w in &q.windows {
            let Some(n) = &w.name else { continue };
            if seen.contains(n) {
                continue;
            }
            seen.push(n.clone());
            if first {
                self.context_keyword(" WINDOW ", -PRETTYINDENT_STD, PRETTYINDENT_STD, 1);
                first = false;
            } else {
                self.buf.push_str(", ");
            }
            self.buf.push_str(&format!("{} AS ", quote_identifier(n)));
            let mut anon = w.clone();
            anon.name = None;
            self.window_spec(&anon);
        }
    }

    /// get_variable(): the column's name, qualified when the context says
    fn variable(&mut self, index: usize, levels_up: usize) -> String {
        let lvl = self.levels.len().saturating_sub(1 + levels_up);
        let (refname, col) = self.levels.get(lvl).and_then(|l| l.get(index)).cloned().unwrap_or_else(|| (String::new(), format!("?column{}?", index + 1)));
        if refname == crate::analyze::MERGE.trim_start_matches('\0') && col == "merge_action" {
            self.buf.push_str("MERGE_ACTION()");
            return col;
        }
        if self.varprefix && !refname.is_empty() {
            self.buf.push_str(&quote_identifier(&refname));
            self.buf.push('.');
        }
        self.buf.push_str(&quote_identifier(&col));
        col
    }

    /// get_target_list()
    fn target_list(&mut self, targets: &[(Node, String)], col_names_visible: bool, result_names: Option<&[String]>) {
        let mut sep = " ";
        let mut last_was_multiline = false;
        for (colno, (e, resname)) in targets.iter().enumerate() {
            self.buf.push_str(sep);
            sep = ", ";
            let outer = std::mem::take(&mut self.buf);
            let attname = match e {
                Node::Var { index, levels_up, .. } => Some(self.variable(*index, *levels_up)),
                // a whole row at the top would be read as all its columns
                Node::RowExpr { args, explicit: false, names, ty, .. } if args.is_empty() && names.len() == 3 && *ty != crate::pgcat::RECORDOID => {
                    self.rule_expr(e, true);
                    self.buf.push_str(&format!("::{}", crate::pgcat::format_type_be(*ty)));
                    None
                }
                _ => {
                    self.rule_expr(e, true);
                    if col_names_visible { None } else { Some("?column?".to_string()) }
                }
            };
            let colname = result_names.and_then(|r| r.get(colno)).unwrap_or(resname);
            if attname.as_deref() != Some(colname.as_str()) {
                self.buf.push_str(&format!(" AS {}", quote_identifier(colname)));
            }
            let target = std::mem::replace(&mut self.buf, outer);
            if self.pretty_indent() {
                let leading_nl = target.starts_with('\n');
                if leading_nl {
                    while self.buf.ends_with(' ') {
                        self.buf.pop();
                    }
                } else {
                    let trailing = self.buf.rsplit('\n').next().unwrap_or("").len();
                    if colno > 0 && (trailing + target.len() > WRAP_COLUMN || last_was_multiline) {
                        self.context_keyword("", -PRETTYINDENT_STD, PRETTYINDENT_STD, PRETTYINDENT_VAR);
                    }
                }
                last_was_multiline = target[if leading_nl { 1 } else { 0 }..].contains('\n');
            }
            self.buf.push_str(&target);
        }
    }

    /// get_rule_sortgroupclause()
    /// get_rule_groupingset()
    fn groupingset(&mut self, g: &crate::grouping::Set<Node>, targets: &[(Node, String)], omit_parens: bool) {
        use crate::grouping::Set;
        let (list, omit) = match g {
            Set::Empty => return self.buf.push_str("()"),
            Set::Simple(v) => {
                let parens = !omit_parens || v.len() != 1;
                self.buf.push_str(if parens { "(" } else { "" });
                for (i, e) in v.iter().enumerate() {
                    self.buf.push_str(if i > 0 { ", " } else { "" });
                    self.sortgroupclause(e, targets, false);
                }
                self.buf.push_str(if parens { ")" } else { "" });
                return;
            }
            Set::Rollup(v) => {
                self.buf.push_str("ROLLUP(");
                (v, true)
            }
            Set::Cube(v) => {
                self.buf.push_str("CUBE(");
                (v, true)
            }
            Set::Sets(v) => {
                self.buf.push_str("GROUPING SETS (");
                (v, false)
            }
        };
        for (i, s) in list.iter().enumerate() {
            self.buf.push_str(if i > 0 { ", " } else { "" });
            self.groupingset(s, targets, omit);
        }
        self.buf.push(')');
    }

    fn sortgroupclause(&mut self, e: &Node, targets: &[(Node, String)], force_colno: bool) {
        if force_colno {
            let n = targets.iter().position(|t| &t.0 == e).map(|i| i + 1).unwrap_or(0);
            self.buf.push_str(&n.to_string());
            return;
        }
        match e {
            Node::Const { .. } => self.const_expr(e, 1),
            Node::Var { index, levels_up, .. } => {
                // the name alone would be that of a result column, which is
                // something else (context->varInOrderBy)
                let own = self.levels.len().checked_sub(1 + levels_up).and_then(|l| self.levels[l].get(*index)).map(|c| c.1.clone());
                let taken = !self.in_group_by && targets.iter().any(|t| Some(&t.1) == own.as_ref() && t.0 != *e);
                let saved = self.varprefix;
                self.varprefix |= taken;
                self.variable(*index, *levels_up);
                self.varprefix = saved;
            }
            _ => {
                let plain = if let Node::Collated { arg, .. } = e { arg } else { e };
                let need = self.pretty_paren() || matches!(plain, Node::FuncExpr { .. } | Node::Aggref { .. } | Node::WindowFunc { .. });
                if need {
                    self.buf.push('(');
                }
                self.rule_expr(e, true);
                if need {
                    self.buf.push(')');
                }
            }
        }
    }

    /// get_rule_orderby()
    fn orderby(&mut self, order: &[(Node, bool, bool)], targets: &[(Node, String)], force_colno: bool) {
        for (i, (e, desc, nulls_first)) in order.iter().enumerate() {
            if i > 0 {
                self.buf.push_str(", ");
            }
            self.sortgroupclause(e, targets, force_colno);
            if !desc {
                if *nulls_first {
                    self.buf.push_str(" NULLS FIRST");
                }
            } else {
                self.buf.push_str(" DESC");
                if !nulls_first {
                    self.buf.push_str(" NULLS LAST");
                }
            }
        }
    }

    /// get_rule_windowspec()
    fn window_spec(&mut self, w: &DWindow) {
        self.buf.push('(');
        let mut needspace = false;
        if !w.partition.is_empty() {
            self.buf.push_str("PARTITION BY ");
            for (i, e) in w.partition.iter().enumerate() {
                if i > 0 {
                    self.buf.push_str(", ");
                }
                self.sortgroupclause(e, &self.targets.clone(), false);
            }
            needspace = true;
        }
        if !w.order.is_empty() {
            if needspace {
                self.buf.push(' ');
            }
            self.buf.push_str("ORDER BY ");
            self.orderby(&w.order, &self.targets.clone(), false);
            needspace = true;
        }
        if let Some(f) = &w.frame {
            use crate::ast::{FrameBound as B, FrameExclude as X, FrameMode as M};
            if needspace {
                self.buf.push(' ');
            }
            let mut s = match f.mode {
                M::Range => "RANGE ",
                M::Rows => "ROWS ",
                M::Groups => "GROUPS ",
            }
            .to_string();
            if f.between {
                s.push_str("BETWEEN ");
            }
            self.buf.push_str(&s);
            let mut k = 0;
            let mut bound = |c: &mut Self, b: &B| match b {
                B::UnboundedPreceding => c.buf.push_str("UNBOUNDED PRECEDING "),
                B::UnboundedFollowing => c.buf.push_str("UNBOUNDED FOLLOWING "),
                B::CurrentRow => c.buf.push_str("CURRENT ROW "),
                B::Preceding(_) | B::Following(_) => {
                    if let Some(n) = w.frame_nodes.get(k) {
                        c.rule_expr(n, false);
                    }
                    k += 1;
                    c.buf.push_str(if matches!(b, B::Preceding(_)) { " PRECEDING " } else { " FOLLOWING " });
                }
            };
            bound(self, &f.start);
            if f.between {
                self.buf.push_str("AND ");
                bound(self, &f.end);
            }
            match f.exclude {
                X::CurrentRow => self.buf.push_str("EXCLUDE CURRENT ROW "),
                X::Group => self.buf.push_str("EXCLUDE GROUP "),
                X::Ties => self.buf.push_str("EXCLUDE TIES "),
                X::NoOthers => {}
            }
            self.buf.pop();
        }
        self.buf.push(')');
    }

    /// get_from_clause()
    fn from_clause(&mut self, from: &[DFrom], prefix: &str) {
        for (i, f) in from.iter().enumerate() {
            if i == 0 {
                self.context_keyword(prefix, -PRETTYINDENT_STD, PRETTYINDENT_STD, 2);
                self.from_item(f);
            } else {
                self.buf.push_str(", ");
                let outer = std::mem::take(&mut self.buf);
                self.from_item(f);
                let item = std::mem::replace(&mut self.buf, outer);
                if self.pretty_indent() {
                    if item.starts_with('\n') {
                        while self.buf.ends_with(' ') {
                            self.buf.pop();
                        }
                    } else {
                        let trailing = self.buf.rsplit('\n').next().unwrap_or("").len();
                        if trailing + item.len() > WRAP_COLUMN {
                            self.context_keyword("", -PRETTYINDENT_STD, PRETTYINDENT_STD, PRETTYINDENT_VAR);
                        }
                    }
                }
                self.buf.push_str(&item);
            }
        }
    }

    /// get_from_clause_coldeflist()
    fn column_defs<'n>(&mut self, names: impl Iterator<Item = &'n String>, defs: &[(String, crate::types::DataType)]) {
        let list: Vec<String> = names.zip(defs).map(|(n, (_, t))| format!("{} {}", quote_identifier(n), t.name())).collect();
        self.buf.push_str(&format!("({})", list.join(", ")));
    }

    fn column_alias_list(&mut self, aliases: &[String]) {
        if aliases.is_empty() {
            return;
        }
        let v: Vec<String> = aliases.iter().map(|a| quote_identifier(a)).collect();
        self.buf.push_str(&format!("({})", v.join(", ")));
    }

    /// get_from_clause_item()
    fn from_item(&mut self, f: &DFrom) {
        match f {
            DFrom::Rel { name, cte, only, alias, col_aliases } => {
                if *only {
                    self.buf.push_str("ONLY ");
                }
                // generate_relation_name()
                let bare = crate::names::bare(name);
                let hidden = !cte && self.ctes.iter().flatten().any(|c| c == bare);
                self.buf.push_str(&match (*cte, hidden) {
                    (true, _) => quote_identifier(name).to_string(),
                    // (a WITH query has its name)
                    (_, true) => format!("{}.{}", quote_identifier(crate::names::schema_of(name)), quote_identifier(bare)),
                    _ => crate::names::deparsed(name, true),
                });
                // get_rte_alias()
                if let Some(a) = alias {
                    self.buf.push_str(&format!(" {}", quote_identifier(a)));
                }
                self.column_alias_list(col_aliases);
            }
            DFrom::Sub { query, alias, col_aliases, lateral } => {
                self.buf.push_str(if *lateral { "LATERAL (" } else { "(" });
                self.query_def(query, true, None);
                self.buf.push(')');
                self.buf.push_str(&format!(" {}", quote_identifier(alias)));
                self.column_alias_list(col_aliases);
            }
            DFrom::Values { rows, alias } => {
                self.buf.push('(');
                self.values_def(rows);
                self.buf.push_str(&format!(") {}", quote_identifier(alias)));
            }
            DFrom::Func { expr, alias, col_aliases, ordinality, lateral, defs, more } => {
                if *lateral {
                    self.buf.push_str("LATERAL ");
                }
                // (get_from_clause_item(): ROWS FROM() is left out for one
                // function, unless it has both a list and an ordinality)
                let one = more.is_empty() && (defs.is_empty() || !*ordinality);
                let unnest = |n: &Node| matches!(n, Node::FuncExpr { funcid, args, .. } if args.len() == 1 && crate::pgcat::proc_row(*funcid).is_some_and(|p| p.name == "unnest"));
                if one {
                    self.rule_expr(expr, true);
                } else if defs.is_empty() && unnest(expr) && more.iter().all(|f| f.1.is_empty() && unnest(&f.0)) {
                    self.buf.push_str("UNNEST(");
                    for (i, f) in std::iter::once(expr).chain(more.iter().map(|f| &f.0)).enumerate() {
                        if i > 0 {
                            self.buf.push_str(", ");
                        }
                        if let Node::FuncExpr { args, .. } = f {
                            self.rule_expr(&args[0], true);
                        }
                    }
                    self.buf.push(')');
                } else {
                    self.buf.push_str("ROWS FROM(");
                    for (i, (f, d)) in std::iter::once((expr, defs)).chain(more.iter().map(|f| (&f.0, &f.1))).enumerate() {
                        if i > 0 {
                            self.buf.push_str(", ");
                        }
                        self.rule_expr(f, true);
                        if !d.is_empty() {
                            self.buf.push_str(" AS ");
                            self.column_defs(d.iter().map(|c| &c.0), d);
                        }
                    }
                    self.buf.push(')');
                }
                if *ordinality {
                    self.buf.push_str(" WITH ORDINALITY");
                }
                // a function always gets its alias
                let refname = match (alias, expr) {
                    (Some(a), _) => a.clone(),
                    (None, Node::FuncExpr { funcid, .. }) => crate::pgcat::proc_row(*funcid).map(|p| p.name.to_string()).unwrap_or_default(),
                    _ => String::new(),
                };
                if !refname.is_empty() {
                    self.buf.push_str(&format!(" {}", quote_identifier(&refname)));
                }
                if one && !defs.is_empty() {
                    self.column_defs(col_aliases.iter(), defs);
                } else {
                    self.column_alias_list(col_aliases);
                }
            }
            DFrom::Join { kind, left, right, quals, using, alias, using_alias } => {
                use crate::ast::JoinKind as J;
                let need_paren_on_right = self.pretty_paren() && matches!(**right, DFrom::Join { alias: None, .. });
                if !self.pretty_paren() || alias.is_some() {
                    self.buf.push('(');
                }
                self.from_item(left);
                let kw = match kind {
                    J::Inner if quals.is_some() || !using.is_empty() => " JOIN ",
                    J::Inner | J::Cross => " CROSS JOIN ",
                    J::Left => " LEFT JOIN ",
                    J::Full => " FULL JOIN ",
                    J::Right => " RIGHT JOIN ",
                };
                self.context_keyword(kw, -PRETTYINDENT_STD, PRETTYINDENT_STD, PRETTYINDENT_JOIN);
                if need_paren_on_right {
                    self.buf.push('(');
                }
                self.from_item(right);
                if need_paren_on_right {
                    self.buf.push(')');
                }
                if !using.is_empty() {
                    let v: Vec<String> = using.iter().map(|u| quote_identifier(u)).collect();
                    self.buf.push_str(&format!(" USING ({})", v.join(", ")));
                    if let Some(u) = using_alias {
                        self.buf.push_str(&format!(" AS {}", quote_identifier(u)));
                    }
                } else if let Some(qu) = quals {
                    self.buf.push_str(" ON ");
                    if !self.pretty_paren() {
                        self.buf.push('(');
                    }
                    self.rule_expr(qu, false);
                    if !self.pretty_paren() {
                        self.buf.push(')');
                    }
                } else if !matches!(kind, J::Inner | J::Cross) {
                    self.buf.push_str(" ON TRUE");
                }
                if !self.pretty_paren() || alias.is_some() {
                    self.buf.push(')');
                }
                if let Some((name, cols)) = alias {
                    self.buf.push_str(&format!(" {}", quote_identifier(name)));
                    if !cols.is_empty() {
                        let v: Vec<String> = cols.iter().map(|c| quote_identifier(c)).collect();
                        self.buf.push_str(&format!("({})", v.join(", ")));
                    }
                }
            }
        }
    }

    /// get_setop_query()
    fn setop_query(&mut self, s: &DSetOp, col_names_visible: bool, result_names: Option<&[String]>) {
        match s {
            DSetOp::Leaf(q) => {
                let need_paren = !q.ctes.is_empty() || !q.locking.is_empty() || !q.order.is_empty() || q.limit.is_some() || q.offset.is_some() || q.setop.is_some();
                if need_paren {
                    self.buf.push('(');
                }
                self.query_def(q, col_names_visible, result_names);
                if need_paren {
                    self.buf.push(')');
                }
            }
            DSetOp::Op { op, all, left, right } => {
                let need_paren = match &**left {
                    DSetOp::Op { op: lop, all: lall, .. } => !(lop == op && lall == all),
                    DSetOp::Leaf(_) => false,
                };
                let mut subindent = 0;
                if need_paren {
                    self.buf.push('(');
                    subindent = PRETTYINDENT_STD;
                    self.context_keyword("", subindent, 0, 0);
                }
                self.setop_query(left, col_names_visible, result_names);
                if need_paren {
                    self.context_keyword(") ", -subindent, 0, 0);
                } else if self.pretty_indent() {
                    self.context_keyword("", -subindent, 0, 0);
                } else {
                    self.buf.push(' ');
                }
                self.buf.push_str(match op {
                    crate::ast::SetOp::Union => "UNION ",
                    crate::ast::SetOp::Intersect => "INTERSECT ",
                    crate::ast::SetOp::Except => "EXCEPT ",
                });
                if *all {
                    self.buf.push_str("ALL ");
                }
                let need_paren = matches!(&**right, DSetOp::Op { .. });
                let subindent = if need_paren {
                    self.buf.push('(');
                    PRETTYINDENT_STD
                } else {
                    0
                };
                self.context_keyword("", subindent, 0, 0);
                self.setop_query(right, false, result_names);
                if self.pretty_indent() {
                    self.indent -= subindent;
                }
                if need_paren {
                    self.context_keyword(")", 0, 0, 0);
                }
            }
        }
    }

    /// get_values_def()
    fn values_def(&mut self, rows: &[Vec<Node>]) {
        self.buf.push_str("VALUES ");
        for (i, r) in rows.iter().enumerate() {
            self.buf.push_str(if i > 0 { ", (" } else { "(" });
            for (k, n) in r.iter().enumerate() {
                if k > 0 {
                    self.buf.push(',');
                }
                self.rule_expr(n, false);
            }
            self.buf.push(')');
        }
    }

    /// get_sublink_expr()
    fn sublink_expr(&mut self, node: &Node, kind: crate::plan::SubLinkKind, test: Option<&Node>, id: usize) {
        use crate::plan::SubLinkKind as K;
        self.buf.push_str(if kind == K::Array { "ARRAY(" } else { "(" });
        // the left operands of the test, and the name of its (first) operator
        let mut opname = String::from("=");
        let mut operand = |n: &Node, first: bool| -> Option<Node> {
            let Node::OpExpr { opno, args, .. } = n else { return None };
            if first {
                opname = generate_operator_name(*opno, expr_type(&args[0]), expr_type(&args[1]));
            }
            args.first().cloned()
        };
        match test {
            Some(n @ Node::OpExpr { .. }) => {
                if let Some(l) = operand(n, true) {
                    self.rule_expr_paren(&l, true, node);
                }
            }
            Some(Node::BoolExpr { args: list, .. } | Node::RowCompare { ops: list, .. }) => {
                let left: Vec<Node> = list.iter().enumerate().filter_map(|(i, n)| operand(n, i == 0)).collect();
                self.buf.push('(');
                self.rule_list(&left, true);
                self.buf.push(')');
            }
            Some(t) => self.rule_expr_paren(t, true, node),
            None => {}
        }
        let need_paren = match kind {
            K::AnyTest if opname != "=" => {
                self.buf.push_str(&format!(" {opname} ANY "));
                true
            }
            K::AllTest => {
                self.buf.push_str(&format!(" {opname} ALL "));
                true
            }
            K::RowCompare => {
                self.buf.push_str(&format!(" {opname} "));
                true
            }
            K::Exists | K::HashExists => {
                self.buf.push_str("EXISTS ");
                true
            }
            K::Any | K::AnyTest => {
                self.buf.push_str(" IN ");
                true
            }
            K::Scalar | K::MinMax | K::Array => false,
        };
        if need_paren {
            self.buf.push('(');
        }
        let subs = self.subs.clone();
        if let Some(q) = subs.get(id) {
            self.query_def(q, false, None);
        }
        self.buf.push_str(if need_paren { "))" } else { ")" });
    }
}
