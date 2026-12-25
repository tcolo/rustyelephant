//! Printing of SQL/JSON: get_json_...() of ruleutils.c (PostgreSQL 19.0).
//!
//! Portions Copyright (c) 1996-2026, PostgreSQL Global Development Group
//! Portions Copyright (c) 1994, Regents of the University of California

use super::{Ctx, PRETTYINDENT_VAR, fmt_type};
use crate::nodes::Node;
use crate::pgcat::{self, quote_identifier};
use crate::sqljson::*;
use crate::types::Datum;

const JSONBOID: u32 = 3802;

/// get_json_returning()
fn returning(r: &Returning, format_by_default: bool) -> String {
    if r.ty == 0 {
        return String::new();
    }
    let natural = if r.ty == JSONBOID { FormatType::Jsonb } else { FormatType::Json };
    let format = if !format_by_default || r.format.ty != natural { r.format.to_sql() } else { String::new() };
    format!(" RETURNING {}{format}", fmt_type(r.ty, r.typmod))
}

/// get_json_constructor_options()
fn ctor_options(kind: CtorKind, r: &Returning, unique: bool, absent: bool) -> String {
    let mut s = String::new();
    if absent && matches!(kind, CtorKind::Object | CtorKind::ObjectAgg) {
        s.push_str(" ABSENT ON NULL");
    }
    if !absent && matches!(kind, CtorKind::Array | CtorKind::ArrayAgg) {
        s.push_str(" NULL ON NULL");
    }
    if unique {
        s.push_str(" WITH UNIQUE KEYS");
    }
    if !matches!(kind, CtorKind::Parse | CtorKind::Scalar) {
        s.push_str(&returning(r, true));
    }
    s
}

impl Ctx {
    pub(super) fn json_expr(&mut self, node: &Node, n: &JsonNode, showimplicit: bool) {
        match n {
            JsonNode::Value { raw, format, .. } => {
                self.rule_expr(raw, false);
                self.buf.push_str(&format.to_sql());
            }
            JsonNode::Is { arg, item, unique, .. } => {
                self.open();
                self.rule_expr_paren(arg, true, node);
                self.buf.push_str(" IS JSON");
                self.buf.push_str(item.name());
                if *unique {
                    self.buf.push_str(" WITH UNIQUE KEYS");
                }
                self.close();
            }
            // get_json_constructor()
            JsonNode::Ctor { kind, args, func, returning: r, unique, absent, format, .. } => {
                let options = ctor_options(*kind, r, *unique, *absent);
                let name = match kind {
                    CtorKind::ObjectAgg | CtorKind::ArrayAgg => {
                        self.agg_as = Some((if *kind == CtorKind::ObjectAgg { "JSON_OBJECTAGG" } else { "JSON_ARRAYAGG" }, options));
                        if let Some(f) = func {
                            self.rule_expr(f, showimplicit);
                        }
                        self.agg_as = None;
                        return;
                    }
                    CtorKind::ArrayQuery => {
                        self.buf.push_str("JSON_ARRAY(");
                        if let Some(Node::SubLink { query, .. }) = args.first()
                            && let Some(q) = crate::viewdef::sublink_id(query).and_then(|i| self.subs.clone().get(i).cloned())
                        {
                            self.query_def(&q, false, None);
                        }
                        self.buf.push_str(&format.to_sql());
                        self.buf.push_str(&options);
                        self.buf.push(')');
                        return;
                    }
                    CtorKind::Object => "JSON_OBJECT",
                    CtorKind::Array => "JSON_ARRAY",
                    CtorKind::Parse => "JSON",
                    CtorKind::Scalar => "JSON_SCALAR",
                    CtorKind::Serialize => "JSON_SERIALIZE",
                };
                self.buf.push_str(name);
                self.buf.push('(');
                for (i, a) in args.iter().enumerate() {
                    if i > 0 {
                        self.buf.push_str(if *kind == CtorKind::Object && i % 2 == 1 { " : " } else { ", " });
                    }
                    self.rule_expr(a, true);
                }
                self.buf.push_str(&options);
                self.buf.push(')');
            }
            JsonNode::Func(f) => {
                self.buf.push_str(f.op.name());
                self.buf.push('(');
                if let Some(i) = &f.item {
                    self.rule_expr(i, showimplicit);
                }
                self.buf.push_str(", ");
                self.json_path_spec(&f.path, showimplicit);
                if !f.passing.is_empty() {
                    self.buf.push_str(" PASSING ");
                    for (i, (n, v)) in f.passing.iter().enumerate() {
                        if i > 0 {
                            self.buf.push_str(", ");
                        }
                        self.rule_expr(v, showimplicit);
                        self.buf.push_str(&format!(" AS {}", quote_identifier(n)));
                    }
                }
                if f.op != FuncOp::Exists || f.returning.ty != pgcat::BOOLOID {
                    self.buf.push_str(&returning(&f.returning, f.op == FuncOp::Query));
                }
                self.json_options(f, if f.op == FuncOp::Exists { BehaviorType::False } else { BehaviorType::Null });
                self.buf.push(')');
            }
            JsonNode::Table(t) => self.json_table(t, showimplicit),
        }
    }

    /// get_json_path_spec()
    fn json_path_spec(&mut self, n: &Node, showimplicit: bool) {
        if matches!(n, Node::Const { .. }) { self.const_expr(n, -1) } else { self.rule_expr(n, showimplicit) }
    }

    /// get_json_behavior()
    fn json_behavior(&mut self, b: &BehaviorNode, on: &str) {
        self.buf.push(' ');
        self.buf.push_str(b.ty.name());
        if let (BehaviorType::Default, Some(e)) = (b.ty, &b.expr) {
            self.buf.push(' ');
            self.rule_expr(e, false);
        }
        self.buf.push_str(&format!(" ON {on}"));
    }

    /// get_json_expr_options()
    fn json_options(&mut self, f: &FuncNode, default: BehaviorType) {
        if f.op == FuncOp::Query {
            self.buf.push_str(match f.wrapper {
                Wrapper::Conditional => " WITH CONDITIONAL WRAPPER",
                Wrapper::Unconditional => " WITH UNCONDITIONAL WRAPPER",
                _ => " WITHOUT WRAPPER",
            });
            self.buf.push_str(if f.omit_quotes { " OMIT QUOTES" } else { " KEEP QUOTES" });
        }
        if let Some(b) = f.on_empty.as_ref().filter(|b| b.ty != default) {
            self.json_behavior(b, "EMPTY");
        }
        if f.on_error.ty != default {
            self.json_behavior(&f.on_error, "ERROR");
        }
    }

    fn path_const(&mut self, p: &std::sync::Arc<crate::adt::jsonpath::JsonPath>) {
        self.const_expr(&Node::Const { ty: 4072, typmod: -1, value: Datum::JsonPath(p.clone()) }, -1);
    }

    fn indented(&mut self, by: i32) {
        if self.pretty_indent() {
            self.indent += by;
        }
    }

    /// get_json_table()
    fn json_table(&mut self, t: &TableNode, showimplicit: bool) {
        self.buf.push_str("JSON_TABLE(");
        self.indented(PRETTYINDENT_VAR);
        self.context_keyword("", 0, 0, 0);
        self.rule_expr(&t.item, showimplicit);
        self.buf.push_str(", ");
        if let TablePlan::Scan { path, name, .. } = &t.plan {
            self.path_const(path);
            self.buf.push_str(&format!(" AS {}", quote_identifier(name)));
        }
        if !t.passing.is_empty() {
            self.buf.push(' ');
            self.context_keyword("PASSING ", 0, 0, 0);
            self.indented(PRETTYINDENT_VAR);
            for (i, (n, v)) in t.passing.iter().enumerate() {
                if i > 0 {
                    self.buf.push_str(", ");
                }
                self.context_keyword("", 0, 0, 0);
                self.rule_expr(v, false);
                self.buf.push_str(&format!(" AS {}", quote_identifier(n)));
            }
            self.indented(-PRETTYINDENT_VAR);
        }
        self.json_table_columns(t, &t.plan, showimplicit);
        if t.on_error == BehaviorType::Error || t.on_error == BehaviorType::Empty {
            self.buf.push_str(&format!(" {} ON ERROR", t.on_error.name()));
        }
        self.indented(-PRETTYINDENT_VAR);
        self.context_keyword(")", 0, 0, 0);
    }

    /// get_json_table_columns()
    fn json_table_columns(&mut self, t: &TableNode, plan: &TablePlan, showimplicit: bool) {
        let TablePlan::Scan { cols, child, .. } = plan else { return };
        self.buf.push(' ');
        self.context_keyword("COLUMNS (", 0, 0, 0);
        self.indented(PRETTYINDENT_VAR);
        for i in cols.0..cols.1 {
            let (name, ty, expr) = &t.cols[i];
            if i > cols.0 {
                self.buf.push_str(", ");
            }
            self.context_keyword("", 0, 0, 0);
            self.buf.push_str(&format!("{} ", quote_identifier(name)));
            let Some(Node::Json(n)) = expr else {
                self.buf.push_str("FOR ORDINALITY");
                continue;
            };
            let JsonNode::Func(f) = &**n else { continue };
            self.buf.push_str(&fmt_type(ty.oid(), crate::syscat::typmod_of(ty)));
            let mut default = BehaviorType::Null;
            if f.op == FuncOp::Exists {
                self.buf.push_str(" EXISTS");
                default = BehaviorType::False;
            } else if f.op == FuncOp::Query && pgcat::parse_coerce::type_category(ty.oid()) == 'S' {
                self.buf.push_str(if f.format.ty == FormatType::Jsonb { " FORMAT JSONB" } else { " FORMAT JSON" });
            }
            self.buf.push_str(" PATH ");
            self.json_path_spec(&f.path, showimplicit);
            self.json_options(f, default);
        }
        if let Some(c) = child {
            self.json_nested_columns(t, c, showimplicit, cols.1 > cols.0);
        }
        self.indented(-PRETTYINDENT_VAR);
        self.context_keyword(")", 0, 0, 0);
    }

    /// get_json_table_nested_columns()
    fn json_nested_columns(&mut self, t: &TableNode, plan: &TablePlan, showimplicit: bool, comma: bool) {
        match plan {
            TablePlan::Scan { path, name, .. } => {
                if comma {
                    self.buf.push(',');
                }
                self.buf.push(' ');
                self.context_keyword("NESTED PATH ", 0, 0, 0);
                self.path_const(path);
                self.buf.push_str(&format!(" AS {}", quote_identifier(name)));
                self.json_table_columns(t, plan, showimplicit);
            }
            TablePlan::Join(l, r) => {
                self.json_nested_columns(t, l, showimplicit, comma);
                self.json_nested_columns(t, r, showimplicit, true);
            }
        }
    }
}
