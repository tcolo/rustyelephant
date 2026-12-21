//! Port of the expression deparser of src/backend/utils/adt/ruleutils.c
//! (PostgreSQL 19.0): get_rule_expr() and its helpers for the nodes in
//! nodes.rs — get_rule_expr_paren, isSimpleNode, appendContextKeyword,
//! get_oper_expr, get_func_expr, get_func_sql_syntax, get_coercion_expr,
//! get_const_expr, looks_like_function, generate_function_name and
//! generate_operator_name — and pg_get_expr()'s entry point.

use crate::nodes::*;
use crate::pgcat::{self, quote_identifier};
use crate::types::Datum;

const PRETTYFLAG_PAREN: u32 = 0x1;
const PRETTYFLAG_INDENT: u32 = 0x2;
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
    let mut c = Ctx { buf: String::new(), flags: pretty_flags, indent: 0, cols: cols.to_vec() };
    c.rule_expr(n, showimplicit);
    c.buf
}

struct Ctx {
    buf: String,
    flags: u32,
    indent: i32,
    cols: Vec<String>,
}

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

/// get_simple_binary_op_name(): a one-character binary operator's name
fn simple_binary_op_name(n: &Node) -> Option<&'static str> {
    let Node::OpExpr { opno, args, .. } = n else { return None };
    if args.len() != 2 {
        return None;
    }
    let op = pgcat::data::OPERATORS.iter().find(|o| o.oid == *opno)?;
    if op.name.len() == 1 { Some(op.name) } else { None }
}

fn parent_is_cast_or_sql_syntax(parent: &Node) -> Option<bool> {
    match parent {
        Node::FuncExpr { format, .. } => Some(matches!(format, CoercionForm::ExplicitCast | CoercionForm::ImplicitCast | CoercionForm::SqlSyntax)),
        _ => None,
    }
}

/// isSimpleNode()
fn is_simple_node(node: &Node, parent: &Node, flags: u32) -> bool {
    match node {
        Node::Const { .. } | Node::Var { .. } | Node::Param { .. } | Node::SubscriptingRef { .. } => true,
        Node::ArrayExpr { .. }
        | Node::CoalesceExpr { .. }
        | Node::MinMaxExpr { .. }
        | Node::SqlValueFunction { .. }
        | Node::NullIfExpr { .. }
        | Node::FuncExpr { .. }
        | Node::CaseExpr { .. } => true,
        Node::RelabelType { arg, .. } | Node::CoerceViaIO { arg, .. } | Node::ArrayCoerceExpr { arg, .. } => is_simple_node(arg, node, flags),
        Node::OpExpr { .. } | Node::NullTest { .. } | Node::BooleanTest { .. } | Node::DistinctExpr { .. } => {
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
        | Node::ArrayCoerceExpr { format: CoercionForm::ImplicitCast, arg, .. } => strip_implicit_coercions(arg),
        other => other,
    }
}

/// generate_operator_name(): unqualified when the name resolves back to
/// the operator for these argument types
fn generate_operator_name(opno: u32, arg1: u32, arg2: u32) -> String {
    let Some(op) = pgcat::data::OPERATORS.iter().find(|o| o.oid == opno) else { return format!("OPERATOR({opno})") };
    let found = match op.kind {
        'b' => pgcat::parse_oper::oper(op.name, arg1, arg2).ok(),
        _ => pgcat::parse_oper::left_oper(op.name, arg2).ok(),
    };
    if found.is_some_and(|f| f.oid == opno) { op.name.to_string() } else { format!("OPERATOR(pg_catalog.{})", op.name) }
}

/// generate_function_name(): (name, use VARIADIC)
fn generate_function_name(funcid: u32, argtypes: &[u32], has_variadic: bool) -> (String, bool) {
    let Some(p) = pgcat::proc_row(funcid) else { return (format!("{funcid}"), false) };
    let use_variadic = has_variadic;
    let found = pgcat::parse_func::func_get_detail(p.name, argtypes, false, !use_variadic, true).ok();
    let same = matches!(found, Some(pgcat::parse_func::FuncDetail::Found(ref m)) if m.proc.oid == funcid);
    let name = if same { quote_identifier(p.name) } else { format!("pg_catalog.{}", quote_identifier(p.name)) };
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
            Node::Param { index, .. } => self.buf.push_str(&format!("${}", index + 1)),
            Node::Var { index, .. } => match self.cols.get(*index) {
                Some(name) => self.buf.push_str(&quote_identifier(name)),
                None => self.buf.push_str(&format!("?column{}?", index + 1)),
            },
            Node::Bound { .. } | Node::SubLink { .. } | Node::RowCompare { .. } => self.buf.push_str("?"),
            // get_windowfunc_expr()
            Node::WindowFunc { name, args, .. } => {
                self.buf.push_str(name);
                self.buf.push('(');
                if args.is_empty() && name == "count" {
                    self.buf.push('*');
                }
                for (i, a) in args.iter().enumerate() {
                    if i > 0 {
                        self.buf.push_str(", ");
                    }
                    self.rule_expr(a, true);
                }
                self.buf.push_str(") OVER (...)");
            }
            // get_agg_expr()
            Node::Aggref { name, args, distinct, order, filter, .. } => {
                self.buf.push_str(name);
                self.buf.push('(');
                if *distinct {
                    self.buf.push_str("DISTINCT ");
                }
                if args.is_empty() && name == "count" {
                    self.buf.push('*');
                }
                for (i, a) in args.iter().enumerate() {
                    if i > 0 {
                        self.buf.push_str(", ");
                    }
                    self.rule_expr(a, true);
                }
                if !order.is_empty() {
                    self.buf.push_str(" ORDER BY ");
                    for (i, (o, desc, _)) in order.iter().enumerate() {
                        if i > 0 {
                            self.buf.push_str(", ");
                        }
                        self.rule_expr(o, true);
                        if *desc {
                            self.buf.push_str(" DESC");
                        }
                    }
                }
                self.buf.push(')');
                if let Some(f) = filter {
                    self.buf.push_str(" FILTER (WHERE ");
                    self.rule_expr(f, false);
                    self.buf.push(')');
                }
            }
            Node::RowExpr { args, explicit } => {
                self.buf.push_str(if *explicit { "ROW(" } else { "(" });
                for (i, a) in args.iter().enumerate() {
                    if i > 0 {
                        self.buf.push_str(", ");
                    }
                    self.rule_expr(a, true);
                }
                self.buf.push(')');
            }
            Node::SubscriptingRef { container, index, .. } => {
                // the container is parenthesized unless it is a Var
                let parens = !matches!(**container, Node::Var { .. });
                if parens {
                    self.buf.push('(');
                }
                self.rule_expr(container, showimplicit);
                if parens {
                    self.buf.push(')');
                }
                // printSubscripts()
                self.buf.push('[');
                self.rule_expr(index, showimplicit);
                self.buf.push(']');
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
            Node::CoerceViaIO { arg, ty, format } => {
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
            Node::CollateExpr { arg, collation } => {
                self.open();
                self.rule_expr_paren(arg, showimplicit, node);
                self.buf.push_str(&format!(" COLLATE {}", quote_identifier(collation)));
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
            Node::NullTest { arg, is_null } => {
                self.open();
                self.rule_expr_paren(arg, true, node);
                self.buf.push_str(if *is_null { " IS NULL" } else { " IS NOT NULL" });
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
